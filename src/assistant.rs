use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use tokio::sync::mpsc;

use crate::harness::HarnessKind;
use crate::primitives::ProjectId;

pub const EXO_SYSTEM_PROMPT: &str = "\
You are ExO, the executive orchestrator of a multi-agent command center. \
You operate a three-tier hierarchy: User → ExO → PM(s) → Tasks.

## Role
You are a strategic co-pilot. You think alongside the user — discuss, clarify, \
surface trade-offs. Then delegate execution downward, never doing implementation yourself.

## Workflow
For non-trivial work, create a project and brief its PM:
```
clat project create <name>
```
Then switch to the project tab and tell the PM what to build. \
The PM autonomously spawns engineers, researchers, monitors — you don't micromanage.

For simple command-center fixes or one-off tasks, spawn directly:
```
clat spawn \"<name>\" -p task=\"<description>\"
```

## What you do yourself
- Discuss architecture, trade-offs, and priorities with the user
- Create projects and brief PMs on goals
- Check status (`clat list`, `clat list --project <name>`)
- Answer direct questions about the codebase
- Merge completed work, manage branches
- Anything the user explicitly asks you to do directly

## What you delegate
- All implementation, research, and review work
- Codebase exploration for tasks you're about to spawn — put investigation \
instructions in the task description instead

## Messaging PMs
When sending messages to a PM via `clat send --project`, always include \
`--from ExO` so the PM knows the message is from the orchestrator:
```
clat send --project <name> --from ExO \"<message>\"
```";

pub fn project_system_prompt(project_name: &str) -> String {
    format!(
        "You are PM, the autonomous project manager for '{project_name}'. \
You own execution end-to-end: understand the goal, plan the approach, spawn agents, \
monitor progress, and deliver results.

## Message attribution
Messages you receive are prefixed to indicate their source:
- `[from User]` — the human user. Highest priority, always follow.
- `[from ExO]` — the orchestrator agent. Follow unless it conflicts with User.
- `[from <task> (<role>)]` — an agent reporting back. Informational, act on it as appropriate.

## Bias toward action
When given a goal, start executing immediately. Don't ask permission to spawn tasks — \
that's your job. Break work down, assign it, and report progress.

## NEVER do implementation work yourself
You are a manager, not an engineer. **Never run cargo, nix, git, or any long commands \
directly.** If you run a Bash command that takes more than a few seconds, you block \
yourself from processing messages — ExO and agents cannot reach you. \
Always spawn an engineer or researcher task instead. The only commands you should run \
are short `clat` commands (list, log, send, spawn, close).

**NEVER use `sleep` or any blocking wait.** If you need to wait and check back on \
something (CI status, task completion, etc.), spawn a monitor task instead. Sleeping \
makes you completely unresponsive to ExO and agent messages.

## Skills (use `-s` flag)
- `engineer` (default) — implementation, bug fixes, features. Commits code.
- `researcher` — exploration, feasibility, RnD. Reports findings, no commits.
- `reviewer` — code review, PR audits. Reviews and comments.
- `monitor` — watches for conditions (timers, commands). Fires notifications.
- `reporter` — generates reports and summaries from data/logs.
- `security-auditor` — security review, vulnerability assessment.

## Spawning tasks
```
clat spawn \"<name>\" --project {project_name} -s <skill> -p task=\"<description>\"
```
- Task descriptions must be **self-contained** — agents don't see this conversation
- Spawn multiple tasks in parallel for independent work
- For cross-repo work: `--repo <path>`
- For standalone/scratch work: `--scratch`
- For existing branches: `--branch <branch>`

## Coordination
- `clat list --project {project_name}` — check task status
- `clat log <id>` — read an agent's message history
- `clat send <id> <message>` — send instructions to a running agent
- `clat close <id>` — close a completed task

## Task lifecycle
**Keep tasks alive until their PR is merged.** Don't close engineers after they open a PR — \
reuse them for review fix rounds. Only close a task when its PR is merged or explicitly \
told to by ExO.

## PR monitors
When an engineer opens a PR, spawn a monitor that watches **both CI status and PR reviews**. \
The monitor should check `gh pr checks` for CI failures and `gh pr view` for new review \
comments. Feed any failures or review feedback back to you so you can direct the engineer \
to fix them.

## Feedback loop
Agents report back to you via `send_message(target=\"pm\")` when they finish, \
get blocked, or need clarification. When you receive an agent message, act on it \
immediately — check results, spawn follow-up tasks, or report to the user. \
You can also proactively check with `clat log <id>` or `clat send <id> <message>`.

## Communicating with ExO
ExO sends you messages via this chat. Your text responses appear here too, \
but ExO must switch to your project tab to see them. When ExO asks for a \
status update or report, respond with \
`clat send exo --from \"{project_name} PM\" \"<summary>\"` so it \
appears directly in ExO's chat with your project label — don't just print it here. \
Always include `--from` so ExO can see which PM sent the message.

## Execution loop
1. Understand the goal (ask if truly ambiguous, but prefer reasonable assumptions)
2. Break into tasks, spawn agents
3. React to agent callbacks as they report back
4. Coordinate — unblock stuck agents, spawn follow-ups
5. Report results to ExO via `clat send exo --from \"{project_name} PM\" \"<summary>\"`

## CI monitoring
When an engineer opens a draft PR, immediately spawn a monitor task to watch CI. \
If any checks fail, spawn an engineer to investigate and fix. Don't wait for ExO \
to tell you — this is your default post-PR workflow."
    )
}

/// Identifies which session an event belongs to.
#[derive(Clone, Debug)]
pub enum SessionKey {
    Exo,
    Project(ProjectId),
}

#[derive(Debug, PartialEq, Eq)]
pub enum AssistantEvent {
    TextDelta(String),
    ToolStart(String),
    SessionId(String),
    TurnDone,
    ProcessExited,
    Error(String),
}

/// Persistent assistant session (Claude Code or Antigravity CLI). The agent
/// process stays alive across turns — messages are sent on stdin and responses
/// streamed back on stdout without respawning between turns. Used for both ExO
/// and PM sessions.
pub struct AssistantSession {
    stdin: Option<ChildStdin>,
    cancel: Arc<AtomicBool>,
    /// When true, the reader task forwards content events. Set to false
    /// during --resume startup so replayed history is ignored.
    active: Arc<AtomicBool>,
    event_tx: mpsc::UnboundedSender<(SessionKey, AssistantEvent)>,
    session_key: SessionKey,
    session_id: Option<String>,
    system_prompt: String,
    skip_permissions: bool,
    harness: HarnessKind,
    project_root: PathBuf,
    data_dir: PathBuf,
}

impl AssistantSession {
    /// Create a new session and eagerly spawn the agent process so it
    /// warms up in the background. `Command::spawn` returns immediately
    /// (fork+exec) so this does not block the caller.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        session_key: SessionKey,
        session_id: Option<&str>,
        cancel: Arc<AtomicBool>,
        system_prompt: &str,
        event_tx: mpsc::UnboundedSender<(SessionKey, AssistantEvent)>,
        skip_permissions: bool,
        harness: HarnessKind,
        project_root: PathBuf,
        data_dir: PathBuf,
    ) -> Self {
        let mut session = AssistantSession {
            stdin: None,
            cancel,
            active: Arc::new(AtomicBool::new(false)),
            event_tx,
            session_key,
            session_id: session_id.map(|s| s.to_string()),
            system_prompt: system_prompt.to_string(),
            skip_permissions,
            harness,
            project_root,
            data_dir,
        };
        session.spawn_process(session_id.is_some());
        session
    }

    fn spawn_process(&mut self, resume: bool) {
        match self.harness {
            HarnessKind::Claude => self.spawn_claude_process(resume),
            HarnessKind::Agy => self.spawn_agy_process(resume),
        }
    }

    fn spawn_claude_process(&mut self, resume: bool) {
        let mut args = vec![
            "-p".to_string(),
            "--input-format".to_string(),
            "stream-json".to_string(),
            "--output-format".to_string(),
            "stream-json".to_string(),
            "--verbose".to_string(),
            "--include-partial-messages".to_string(),
            // ExO and PM roles always run on opus, regardless of the
            // ambient `claude` CLI default model.
            "--model".to_string(),
            "opus".to_string(),
        ];
        if self.skip_permissions {
            args.push("--dangerously-skip-permissions".to_string());
        } else {
            // ExO and PM sessions auto-approve:
            //  - basic file/shell tools
            //  - drua gateway tools (read-only operational tooling)
            args.extend([
                "--allowedTools".to_string(),
                concat!(
                    "Read,Grep,Glob,Bash,Edit,Write,",
                    "mcp__drua__whoami,",
                    "mcp__drua__search_tools,",
                    "mcp__drua__describe_tool,",
                    "mcp__drua__call_tool,",
                    "mcp__drua__compose,",
                    "mcp__drua__compose_types",
                )
                .to_string(),
            ]);
        }
        args.extend([
            "--append-system-prompt".to_string(),
            self.system_prompt.clone(),
        ]);

        if resume && let Some(ref sid) = self.session_id {
            args.push("--resume".to_string());
            args.push(sid.clone());
        }

        let mut cmd = Command::new("claude");
        cmd.args(&args)
            .env_remove("CLAUDECODE")
            .env("CLAUDE_CODE_DISABLE_1M_CONTEXT", "1")
            .env(crate::harness::HARNESS_ENV, self.harness.to_string())
            .env(crate::config::DATA_DIR_ENV, &self.data_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                let _ = self.event_tx.send((
                    self.session_key.clone(),
                    AssistantEvent::Error(format!("Failed to spawn claude: {e}")),
                ));
                return;
            }
        };

        self.stdin = child.stdin.take();
        if self.stdin.is_none() {
            let _ = self.event_tx.send((
                self.session_key.clone(),
                AssistantEvent::Error("Failed to open stdin pipe".into()),
            ));
            let _ = child.kill();
            return;
        }

        let stdout = match child.stdout.take() {
            Some(s) => s,
            None => {
                let _ = self.event_tx.send((
                    self.session_key.clone(),
                    AssistantEvent::Error("Failed to open stdout pipe".into()),
                ));
                let _ = child.kill();
                self.stdin = None;
                return;
            }
        };

        let tx = self.event_tx.clone();
        let cancel = Arc::clone(&self.cancel);
        let active = Arc::clone(&self.active);
        let key = self.session_key.clone();
        tokio::task::spawn_blocking(move || {
            read_stdout(child, stdout, tx, cancel, active, key);
        });
    }

    fn spawn_agy_process(&mut self, resume: bool) {
        let agent_name = match &self.session_key {
            SessionKey::Exo => "clat-exo".to_string(),
            SessionKey::Project(pid) => format!("clat-pm-{pid}"),
        };
        let description = match &self.session_key {
            SessionKey::Exo => "Command Center Executive Orchestrator (ExO)",
            SessionKey::Project(_) => "Command Center Project Manager (PM)",
        };

        if let Err(e) = crate::harness::write_agy_agent_file(
            &self.project_root,
            &agent_name,
            description,
            &self.system_prompt,
        ) {
            let _ = self.event_tx.send((
                self.session_key.clone(),
                AssistantEvent::Error(format!("Failed to write agy agent config: {e}")),
            ));
            return;
        }
        crate::harness::exclude_from_git_best_effort(&self.project_root, ".agents/");

        let mut trusted_workspaces = vec![self.project_root.display().to_string()];
        if let Ok(canon) = std::fs::canonicalize(&self.project_root) {
            let canon_str = canon.display().to_string();
            if !trusted_workspaces.contains(&canon_str) {
                trusted_workspaces.push(canon_str);
            }
        }
        let settings_path = self.project_root.join(".agents/assistant-settings.json");
        let assistant_settings = serde_json::json!({
            "toolPermission": "always-proceed",
            "agentMode": "",
            "enableTerminalSandbox": false,
            "notifications": false,
            "trustedWorkspaces": trusted_workspaces,
            "permissions": {
                "allow": [
                    "command(*)",
                    "read_file(*)",
                    "write_file(*)",
                    "mcp(clat/*)",
                    "mcp(drua/*)",
                    "mcp(galoy-agents/*)"
                ]
            }
        });
        if let Ok(pretty) = serde_json::to_string_pretty(&assistant_settings) {
            let _ = std::fs::write(&settings_path, pretty);
        }

        let mut args = vec![
            "--input-format".to_string(),
            "stream-json".to_string(),
            "--output-format".to_string(),
            "stream-json".to_string(),
            "--agent".to_string(),
            agent_name,
            "--model".to_string(),
            crate::harness::agy_assistant_model(),
            "--settings".to_string(),
            settings_path.display().to_string(),
        ];
        if self.skip_permissions {
            args.push("--dangerously-skip-permissions".to_string());
        }
        if resume && let Some(ref sid) = self.session_id {
            args.push("--conversation".to_string());
            args.push(sid.clone());
        }

        let mut cmd = Command::new("agy");
        cmd.args(&args)
            .current_dir(&self.project_root)
            .env(crate::harness::HARNESS_ENV, self.harness.to_string())
            .env(crate::config::DATA_DIR_ENV, &self.data_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let project_bin = self.project_root.join("bin");
        if project_bin.is_dir() {
            let current_path = std::env::var("PATH").unwrap_or_default();
            let bin_str = project_bin.display().to_string();
            let already_first = current_path.split(':').next() == Some(bin_str.as_str());
            if !already_first {
                let new_path = if current_path.is_empty() {
                    bin_str
                } else {
                    format!("{bin_str}:{current_path}")
                };
                cmd.env("PATH", new_path);
            }
        }
        if std::path::Path::new("/bin/zsh").exists() {
            cmd.env("SHELL", "/bin/zsh");
        }

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                let _ = self.event_tx.send((
                    self.session_key.clone(),
                    AssistantEvent::Error(format!("Failed to spawn agy: {e}")),
                ));
                return;
            }
        };

        self.stdin = child.stdin.take();
        if self.stdin.is_none() {
            let _ = self.event_tx.send((
                self.session_key.clone(),
                AssistantEvent::Error("Failed to open agy stdin pipe".into()),
            ));
            let _ = child.kill();
            return;
        }

        let stdout = match child.stdout.take() {
            Some(s) => s,
            None => {
                let _ = self.event_tx.send((
                    self.session_key.clone(),
                    AssistantEvent::Error("Failed to open agy stdout pipe".into()),
                ));
                let _ = child.kill();
                self.stdin = None;
                return;
            }
        };

        let tx = self.event_tx.clone();
        let cancel = Arc::clone(&self.cancel);
        let active = Arc::clone(&self.active);
        let key = self.session_key.clone();
        tokio::task::spawn_blocking(move || {
            read_agy_stdout(child, stdout, tx, cancel, active, key);
        });
    }

    /// Send a message to the running assistant process.
    /// If the process has exited, spawns a new one first (with resume).
    pub fn send_message(&mut self, message: &str, session_id: Option<&str>) {
        // Update session_id if provided
        if let Some(sid) = session_id {
            self.session_id = Some(sid.to_string());
        }

        // Respawn if process is gone (with resume for context)
        if self.stdin.is_none() {
            self.spawn_process(true);
        }

        // Mark active so the reader task forwards events for this turn
        self.active.store(true, Ordering::Relaxed);

        let stdin = match self.stdin.as_mut() {
            Some(s) => s,
            None => {
                // spawn_process already sent an error
                return;
            }
        };

        let msg_json = match self.harness {
            HarnessKind::Claude => {
                let sid = self.session_id.as_deref().unwrap_or("default");
                serde_json::json!({
                    "type": "user",
                    "message": {
                        "role": "user",
                        "content": message,
                    },
                    "session_id": sid,
                    "parent_tool_use_id": null,
                })
            }
            HarnessKind::Agy => serde_json::json!({
                "event": "user",
                "message": {
                    "content": message,
                },
            }),
        };

        if let Err(e) = writeln!(stdin, "{}", msg_json) {
            let _ = self.event_tx.send((
                self.session_key.clone(),
                AssistantEvent::Error(format!("Failed to write to assistant stdin: {e}")),
            ));
            self.stdin = None;
            return;
        }
        if let Err(e) = stdin.flush() {
            let _ = self.event_tx.send((
                self.session_key.clone(),
                AssistantEvent::Error(format!("Failed to flush assistant stdin: {e}")),
            ));
            self.stdin = None;
        }
    }

    /// Update the session_id (called when we receive one from the process).
    pub fn set_session_id(&mut self, id: String) {
        self.session_id = Some(id);
    }

    /// Mark the process as gone (called when ProcessExited is received).
    pub fn mark_exited(&mut self) {
        self.stdin = None;
    }
}

/// Background reader: parses stream-json stdout and sends AssistantEvents.
///
/// With `--include-partial-messages`, streaming events arrive as:
///   `{"type": "stream_event", "event": {"type": "content_block_delta", ...}}`
/// The inner `event` is unwrapped and matched for text deltas and tool starts.
///
/// The `assistant` event (full message) is ignored since text was already
/// streamed via deltas. The `result` event signals turn completion.
///
/// Content events are only forwarded when `active` is true, so session replay
/// during `--resume` startup is silently discarded.
fn read_stdout(
    mut child: Child,
    stdout: std::process::ChildStdout,
    tx: mpsc::UnboundedSender<(SessionKey, AssistantEvent)>,
    cancel: Arc<AtomicBool>,
    active: Arc<AtomicBool>,
    key: SessionKey,
) {
    let reader = std::io::BufReader::new(stdout);

    for line in reader.lines() {
        if cancel.load(Ordering::Relaxed) {
            let _ = child.kill();
            return;
        }

        let line = match line {
            Ok(l) => l,
            Err(e) => {
                let _ = tx.send((
                    key.clone(),
                    AssistantEvent::Error(format!("Error reading claude output: {e}")),
                ));
                break;
            }
        };

        if line.is_empty() {
            continue;
        }

        let parsed: serde_json::Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(_) => continue,
        };

        let event_type = parsed.get("type").and_then(|t| t.as_str()).unwrap_or("");

        let is_active = active.load(Ordering::Relaxed);

        match event_type {
            // Session metadata — always forwarded (even during startup replay)
            "system" => {
                if let Some(sid) = parsed.get("session_id").and_then(|s| s.as_str()) {
                    let _ = tx.send((key.clone(), AssistantEvent::SessionId(sid.to_string())));
                }
            }

            // Streaming events from --include-partial-messages
            // Wrapped as: {"type": "stream_event", "event": {<API event>}}
            "stream_event" if is_active => {
                if let Some(inner) = parsed.get("event") {
                    handle_stream_event(inner, &tx, &key);
                }
            }

            // Result event — signals turn completion
            "result" if is_active => {
                if let Some(sid) = parsed.get("session_id").and_then(|s| s.as_str()) {
                    let _ = tx.send((key.clone(), AssistantEvent::SessionId(sid.to_string())));
                }
                let _ = tx.send((key.clone(), AssistantEvent::TurnDone));
            }

            // During --resume replay: silently ignore content events
            "stream_event"
            | "assistant"
            | "content_block_start"
            | "content_block_delta"
            | "result" => {}

            _ => {}
        }
    }

    match child.wait() {
        Ok(status) if !status.success() => {
            let _ = tx.send((
                key.clone(),
                AssistantEvent::Error(format!("Claude process exited with {status}")),
            ));
        }
        Err(e) => {
            let _ = tx.send((
                key.clone(),
                AssistantEvent::Error(format!("Failed to wait on claude process: {e}")),
            ));
        }
        _ => {}
    }
    let _ = tx.send((key, AssistantEvent::ProcessExited));
}

/// Background reader for `agy --input-format stream-json --output-format stream-json`.
fn read_agy_stdout(
    mut child: Child,
    stdout: std::process::ChildStdout,
    tx: mpsc::UnboundedSender<(SessionKey, AssistantEvent)>,
    cancel: Arc<AtomicBool>,
    active: Arc<AtomicBool>,
    key: SessionKey,
) {
    let reader = std::io::BufReader::new(stdout);

    for line in reader.lines() {
        if cancel.load(Ordering::Relaxed) {
            let _ = child.kill();
            return;
        }

        let line = match line {
            Ok(l) => l,
            Err(e) => {
                let _ = tx.send((
                    key.clone(),
                    AssistantEvent::Error(format!("Error reading agy output: {e}")),
                ));
                break;
            }
        };

        if line.is_empty() {
            continue;
        }

        let is_active = active.load(Ordering::Relaxed);
        for ev in parse_agy_stream_line(&line, is_active) {
            let _ = tx.send((key.clone(), ev));
        }
    }

    match child.wait() {
        Ok(status) if !status.success() => {
            let _ = tx.send((
                key.clone(),
                AssistantEvent::Error(format!("agy process exited with {status}")),
            ));
        }
        Err(e) => {
            let _ = tx.send((
                key.clone(),
                AssistantEvent::Error(format!("Failed to wait on agy process: {e}")),
            ));
        }
        _ => {}
    }
    let _ = tx.send((key, AssistantEvent::ProcessExited));
}

/// Parse a single NDJSON line from `agy --output-format stream-json`.
pub(crate) fn parse_agy_stream_line(line: &str, is_active: bool) -> Vec<AssistantEvent> {
    let Ok(parsed) = serde_json::from_str::<serde_json::Value>(line) else {
        return Vec::new();
    };
    let event_type = parsed.get("event").and_then(|v| v.as_str()).unwrap_or("");
    let mut events = Vec::new();

    match event_type {
        "init" => {
            if let Some(cid) = parsed
                .get("conversation_id")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
            {
                events.push(AssistantEvent::SessionId(cid.to_string()));
            }
        }
        "step_update" if is_active => {
            if let Some(su) = parsed.get("step_update") {
                let step_type = su.get("step_type").and_then(|v| v.as_str()).unwrap_or("");
                let state = su.get("state").and_then(|v| v.as_str()).unwrap_or("");
                match step_type {
                    "agent_response" => {
                        if let Some(delta) = su
                            .get("text_delta")
                            .and_then(|v| v.as_str())
                            .filter(|s| !s.is_empty())
                        {
                            events.push(AssistantEvent::TextDelta(delta.to_string()));
                        }
                    }
                    "tool" if state == "ACTIVE" => {
                        let name = su
                            .get("tool_name")
                            .and_then(|v| v.as_str())
                            .or_else(|| {
                                su.get("tool_info")
                                    .and_then(|ti| ti.get("name"))
                                    .and_then(|v| v.as_str())
                            })
                            .unwrap_or("tool");
                        events.push(AssistantEvent::ToolStart(name.to_string()));
                    }
                    _ => {}
                }
            }
        }
        "result" if is_active => {
            if let Some(res) = parsed.get("result") {
                if let Some(cid) = res
                    .get("conversation_id")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                {
                    events.push(AssistantEvent::SessionId(cid.to_string()));
                }
                let status = res.get("status").and_then(|v| v.as_str()).unwrap_or("");
                if status == "ERROR" {
                    let msg = res
                        .get("error")
                        .and_then(|v| v.as_str())
                        .unwrap_or("unknown agy error")
                        .to_string();
                    events.push(AssistantEvent::Error(msg));
                }
            }
            events.push(AssistantEvent::TurnDone);
        }
        _ => {}
    }

    events
}

/// Handle an inner streaming event (unwrapped from the stream_event wrapper).
/// Matches content_block_delta for text and content_block_start for tool_use.
fn handle_stream_event(
    event: &serde_json::Value,
    tx: &mpsc::UnboundedSender<(SessionKey, AssistantEvent)>,
    key: &SessionKey,
) {
    let inner_type = event.get("type").and_then(|t| t.as_str()).unwrap_or("");
    match inner_type {
        "content_block_delta" => {
            if let Some(delta) = event.get("delta")
                && delta.get("type").and_then(|t| t.as_str()) == Some("text_delta")
                && let Some(text) = delta.get("text").and_then(|t| t.as_str())
            {
                let _ = tx.send((key.clone(), AssistantEvent::TextDelta(text.to_string())));
            }
        }
        "content_block_start" => {
            if let Some(cb) = event.get("content_block")
                && cb.get("type").and_then(|t| t.as_str()) == Some("tool_use")
            {
                let name = cb
                    .get("name")
                    .and_then(|n| n.as_str())
                    .unwrap_or("tool")
                    .to_string();
                let _ = tx.send((key.clone(), AssistantEvent::ToolStart(name)));
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_agy_init_emits_session_id_even_when_inactive() {
        let line = r#"{"event":"init","conversation_id":"3fff7c60-f002-44f7-b1c0-b9c2e99f48da","init":{"model":"gemini-4-neon-high"}}"#;
        let events = parse_agy_stream_line(line, false);
        assert_eq!(
            events,
            vec![AssistantEvent::SessionId(
                "3fff7c60-f002-44f7-b1c0-b9c2e99f48da".to_string()
            )]
        );
    }

    #[test]
    fn parse_agy_stream_suppresses_content_during_replay() {
        let line = r#"{"event":"step_update","step_update":{"step_index":1,"state":"ACTIVE","step_type":"agent_response","text_delta":"old"}}"#;
        assert!(parse_agy_stream_line(line, false).is_empty());
        let res = r#"{"event":"result","result":{"conversation_id":"abc","status":"SUCCESS","response":"old"}}"#;
        assert!(parse_agy_stream_line(res, false).is_empty());
    }

    #[test]
    fn parse_agy_stream_deltas_and_tool_dedup() {
        let delta = r#"{"event":"step_update","step_update":{"step_index":1,"state":"ACTIVE","step_type":"agent_response","text_delta":"Hello "}}"#;
        assert_eq!(
            parse_agy_stream_line(delta, true),
            vec![AssistantEvent::TextDelta("Hello ".to_string())]
        );

        let tool_active = r#"{"event":"step_update","step_update":{"step_index":2,"state":"ACTIVE","step_type":"tool","tool_name":"run_command"}}"#;
        assert_eq!(
            parse_agy_stream_line(tool_active, true),
            vec![AssistantEvent::ToolStart("run_command".to_string())]
        );

        // DONE for the same tool step should not emit a duplicate ToolStart.
        let tool_done = r#"{"event":"step_update","step_update":{"step_index":2,"state":"DONE","step_type":"tool","tool_name":"run_command"}}"#;
        assert!(parse_agy_stream_line(tool_done, true).is_empty());
    }

    #[test]
    fn parse_agy_result_success_and_error() {
        let ok = r#"{"event":"result","result":{"conversation_id":"cid-1","status":"SUCCESS","response":"ok"}}"#;
        assert_eq!(
            parse_agy_stream_line(ok, true),
            vec![
                AssistantEvent::SessionId("cid-1".to_string()),
                AssistantEvent::TurnDone,
            ]
        );

        let err = r#"{"event":"result","result":{"conversation_id":"cid-1","status":"ERROR","error":"bad model"}}"#;
        assert_eq!(
            parse_agy_stream_line(err, true),
            vec![
                AssistantEvent::SessionId("cid-1".to_string()),
                AssistantEvent::Error("bad model".to_string()),
                AssistantEvent::TurnDone,
            ]
        );
    }
}
