//! Agent harness abstraction.
//!
//! A `Harness` knows how to drive a particular agent CLI (today: Claude Code;
//! later: Goose, etc.) on top of a `Runtime`. Where the [`crate::runtime::Runtime`]
//! trait owns the windowing/worktree concerns (and there's exactly one per
//! workspace), there can be many harnesses live at once — one per task —
//! so harnesses are stored in a `HashMap<HarnessKind, Arc<dyn Harness<R>>>`
//! and accessed via dynamic dispatch.

use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::str::FromStr;

use anyhow::{Context, bail};
use clap::ValueEnum;
use rmcp::schemars;
use serde::{Deserialize, Serialize};

use crate::compound_bash::AgyPolicy;
use crate::runtime::{Runtime, SpawnResult};
use crate::skill::BaseTools;

/// Environment variable selecting the default agent harness (`claude` or `agy`).
pub const HARNESS_ENV: &str = "CLAT_HARNESS";

/// Environment variable overriding the `agy` model slug used for worker tasks.
pub const AGY_TASK_MODEL_ENV: &str = "CLAT_AGY_TASK_MODEL";

/// Environment variable overriding the `agy` model slug used for ExO & PM chats.
pub const AGY_ASSISTANT_MODEL_ENV: &str = "CLAT_AGY_ASSISTANT_MODEL";

/// Default `agy` model for spawned worker tasks (analogous to Claude's `sonnet`).
pub const DEFAULT_AGY_TASK_MODEL: &str = "gemini-4-hydrogen-high";

/// Default `agy` model for ExO and PM sessions (analogous to Claude's `opus`).
pub const DEFAULT_AGY_ASSISTANT_MODEL: &str = "gemini-4-neon-high";

/// Identifies which agent harness drives a task or assistant session.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    Serialize,
    Deserialize,
    Default,
    ValueEnum,
    schemars::JsonSchema,
)]
#[serde(rename_all = "lowercase")]
pub enum HarnessKind {
    #[default]
    Claude,
    Agy,
}

impl fmt::Display for HarnessKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Claude => f.write_str("claude"),
            Self::Agy => f.write_str("agy"),
        }
    }
}

impl FromStr for HarnessKind {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "claude" => Ok(Self::Claude),
            "agy" | "antigravity" => Ok(Self::Agy),
            other => bail!("unknown harness '{other}' (expected 'claude' or 'agy')"),
        }
    }
}

/// Read default harness from `CLAT_HARNESS`, if set and valid.
pub fn read_harness_env() -> Option<HarnessKind> {
    std::env::var(HARNESS_ENV)
        .ok()
        .and_then(|v| v.parse::<HarnessKind>().ok())
}

/// Resolve the `agy` task model slug (`CLAT_AGY_TASK_MODEL` or default).
pub fn agy_task_model() -> String {
    std::env::var(AGY_TASK_MODEL_ENV)
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_AGY_TASK_MODEL.to_string())
}

/// Resolve the `agy` ExO/PM assistant model slug (`CLAT_AGY_ASSISTANT_MODEL` or default).
pub fn agy_assistant_model() -> String {
    std::env::var(AGY_ASSISTANT_MODEL_ENV)
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_AGY_ASSISTANT_MODEL.to_string())
}

/// Inputs needed by [`Harness::launch_agent`] for a fresh task.
pub struct LaunchConfig<'a> {
    pub task_name: &'a str,
    pub session_id: &'a str,
    pub system_prompt: Option<&'a str>,
    pub work_dir: &'a Path,
    /// Some = Full mode (--system-prompt), None = Interactive (--append-system-prompt + idle prompt)
    pub user_prompt: Option<&'a str>,
    /// When true, pass `--dangerously-skip-permissions` to the underlying CLI.
    pub skip_permissions: bool,
    /// Role exported as `CC_SESSION_ROLE` in the launch script (e.g. skill name).
    pub session_role: Option<&'a str>,
}

/// Bundled permission info extracted from a skill's `[agent]` section.
/// Passed to harness setup so the correct tools are auto-approved.
pub struct SkillPermissions<'a> {
    pub allowed_tools: &'a [String],
    pub base_tools: &'a BaseTools,
    pub bash_patterns: &'a [String],
}

impl Default for SkillPermissions<'_> {
    fn default() -> Self {
        Self {
            allowed_tools: &[],
            base_tools: &BaseTools::Full,
            bash_patterns: &[],
        }
    }
}

/// Encapsulates the agent-CLI–specific behaviour: writing config files
/// (`.claude/`, `.goose/`, …), launching/resuming the CLI inside a runtime
/// pane, and detecting when the agent is idle.
///
/// Methods that need to spawn or interact with a tmux window receive the
/// runtime as `&R` so the runtime stays statically dispatched.
pub trait Harness<R: Runtime>: Send + Sync + 'static {
    /// Write the harness's per-worktree config (hooks, settings, MCP
    /// registration, …). Called after [`Runtime::create_worktree`],
    /// [`Runtime::recreate_worktree`], or [`Runtime::init_scratch_dir`],
    /// and also for `Existing` work-dir mode.
    fn setup_dir_config(
        &self,
        repo_root: &Path,
        work_dir: &Path,
        perms: &SkillPermissions,
        jwt_token: &str,
        task_name: Option<&str>,
    ) -> anyhow::Result<()>;

    /// Spawn a fresh agent for this task.
    fn launch_agent(&self, runtime: &R, config: LaunchConfig) -> anyhow::Result<SpawnResult>;

    /// Resume an existing agent session (called by `clat reopen`).
    fn resume_agent(
        &self,
        runtime: &R,
        task_name: &str,
        session_id: &str,
        work_dir: &Path,
        skip_permissions: bool,
    ) -> anyhow::Result<SpawnResult>;

    /// Re-run the most recent launch (legacy fallback when no session-id
    /// was recorded).
    fn relaunch_agent(
        &self,
        runtime: &R,
        task_name: &str,
        work_dir: &Path,
    ) -> anyhow::Result<SpawnResult>;

    /// Returns whether the captured pane output indicates the agent is idle
    /// (i.e. not actively working on a tool call).
    fn is_pane_idle(&self, pane_output: &str) -> bool;
}

// ---------------------------------------------------------------------------
// Claude harness — drives the `claude` CLI inside a tmux pane
// ---------------------------------------------------------------------------

/// Default harness: drives the Claude Code CLI.
pub struct ClaudeHarness;

impl ClaudeHarness {
    fn resolve_binary(name: &str) -> anyhow::Result<String> {
        let output = Command::new("which")
            .arg(name)
            .output()
            .with_context(|| format!("failed to find {name}"))?;

        if !output.status.success() {
            bail!("{name} not found in PATH");
        }

        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    }
}

impl<R: Runtime> Harness<R> for ClaudeHarness {
    fn setup_dir_config(
        &self,
        repo_root: &Path,
        work_dir: &Path,
        perms: &SkillPermissions,
        jwt_token: &str,
        task_name: Option<&str>,
    ) -> anyhow::Result<()> {
        setup_worktree_config(repo_root, work_dir, perms, jwt_token, task_name)?;
        merge_repo_settings(repo_root, work_dir)?;
        Ok(())
    }

    fn launch_agent(&self, runtime: &R, config: LaunchConfig) -> anyhow::Result<SpawnResult> {
        let claude_bin = Self::resolve_binary("claude")?;

        let claude_dir = config.work_dir.join(".claude");
        std::fs::create_dir_all(&claude_dir)?;

        let mut script = "#!/bin/sh\nunset CLAUDECODE\n".to_string();
        if let Some(role) = config.session_role {
            script.push_str(&format!("export CC_SESSION_ROLE={role}\n"));
        }
        script.push_str(&format!("exec {claude_bin}"));
        if config.skip_permissions {
            script.push_str(" --dangerously-skip-permissions");
        }
        // Tasks always run on sonnet, regardless of the ambient `claude` CLI
        // default model. ExO and PM roles are pinned to opus separately
        // (see assistant.rs).
        script.push_str(" --model sonnet");
        script.push_str(&format!(" --session-id {}", config.session_id));

        if let Some(user_prompt) = config.user_prompt {
            // Full mode: write user prompt to file, use --system-prompt
            std::fs::write(claude_dir.join("prompt.txt"), user_prompt)?;
            script.push_str(" \"$(cat .claude/prompt.txt)\"");
            if let Some(sys) = config.system_prompt {
                std::fs::write(claude_dir.join("system-prompt.txt"), sys)?;
                script.push_str(" --system-prompt \"$(cat .claude/system-prompt.txt)\"");
            }
        } else {
            // Interactive mode: idle prompt, use --append-system-prompt
            std::fs::write(
                claude_dir.join("idle-prompt.txt"),
                "Await further instructions.",
            )?;
            script.push_str(" \"$(cat .claude/idle-prompt.txt)\"");
            if let Some(sys) = config.system_prompt {
                std::fs::write(claude_dir.join("system-prompt.txt"), sys)?;
                script.push_str(" --append-system-prompt \"$(cat .claude/system-prompt.txt)\"");
            }
        }

        let script_path = claude_dir.join("launch.sh");
        std::fs::write(&script_path, script)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o755))?;
        }

        runtime.launch_agent_window(config.task_name, config.work_dir, "sh .claude/launch.sh")
    }

    fn resume_agent(
        &self,
        runtime: &R,
        task_name: &str,
        session_id: &str,
        work_dir: &Path,
        skip_permissions: bool,
    ) -> anyhow::Result<SpawnResult> {
        let claude_bin = Self::resolve_binary("claude")?;
        let skip_flag = if skip_permissions {
            " --dangerously-skip-permissions"
        } else {
            ""
        };
        // No --model here: --resume should continue whatever model the
        // session was last on (the user may have switched it live via
        // /model), not reset it back to the launch-time default.
        let claude_cmd = format!("env -u CLAUDECODE {claude_bin}{skip_flag} --resume {session_id}");

        runtime.launch_agent_window(task_name, work_dir, &claude_cmd)
    }

    fn relaunch_agent(
        &self,
        runtime: &R,
        task_name: &str,
        work_dir: &Path,
    ) -> anyhow::Result<SpawnResult> {
        runtime.launch_agent_window(task_name, work_dir, "sh .claude/launch.sh")
    }

    /// A Claude pane is idle when its last non-empty line does NOT contain
    /// "esc" (case-insensitive); Claude Code shows "esc to interrupt" /
    /// "Esc to cancel" while actively working on a tool call.
    fn is_pane_idle(&self, pane_output: &str) -> bool {
        let last_line = pane_output
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("");
        !last_line.to_ascii_lowercase().contains("esc")
    }
}

// ---------------------------------------------------------------------------
// Claude config helpers — write `.claude/`, `.mcp.json`, etc.
// ---------------------------------------------------------------------------

/// Copy hooks config and write settings into a worktree's `.claude/` directory.
/// This is shared between initial creation and worktree recreation (reopen).
fn setup_worktree_config(
    repo_root: &Path,
    worktree_path: &Path,
    perms: &SkillPermissions,
    jwt_token: &str,
    task_name: Option<&str>,
) -> anyhow::Result<()> {
    let source_claude_dir = repo_root.join(".claude");
    let target_claude_dir = worktree_path.join(".claude");
    if source_claude_dir.is_dir() {
        std::fs::create_dir_all(&target_claude_dir)?;

        // Copy hooks directory
        let source_hooks = source_claude_dir.join("hooks");
        let target_hooks = target_claude_dir.join("hooks");
        if source_hooks.is_dir() {
            copy_dir_recursive(&source_hooks, &target_hooks)?;
        }

        // Write settings with hooks and base allowed tools.
        // Hooks route permission requests to the dashboard.
        // Base allowed tools let agents run common safe commands
        // (git, cargo, nix, etc.) without manual approval each time.
        let target_settings = target_claude_dir.join("settings.local.json");
        let mut settings = serde_json::json!({
            "hooks": hooks_json()
        });
        // Merge skill-level tools (Read, Glob, Edit, etc.) with base
        // Bash-pattern tools (nix develop, cargo fmt, etc.) into a single
        // permissions.allow list.  Claude Code reads this key from settings
        // files — "allowedTools" is only valid as a CLI flag.
        let mut allowed: Vec<String> = perms.allowed_tools.to_vec();
        for tool in base_tools_for(perms.base_tools) {
            allowed.push(tool.to_string());
        }
        for pattern in perms.bash_patterns {
            allowed.push(format!("Bash({pattern})"));
        }
        settings["permissions"] = serde_json::json!({"allow": allowed});
        // Embed CC_PERM_SOCKET into hook commands so agents connect
        // to this dashboard's session-scoped permission socket.
        // Try env var first (TUI process), then breadcrumb file (CLI spawns).
        let claude_data_dir = crate::config::resolve_data_dir(repo_root, HarnessKind::Claude);
        let sock_path = crate::permission::read_socket_breadcrumb_in(
            &claude_data_dir,
            repo_root,
            HarnessKind::Claude,
        );
        if let Some(sock_path) = sock_path {
            embed_env_in_hooks(&mut settings, &sock_path, task_name);
            // Write perm-socket breadcrumb into the worktree so that
            // send_pm_message / send_exo_message can discover the socket.
            let _ = std::fs::write(target_claude_dir.join("perm-socket"), &sock_path);
        }

        // Write .mcp.json at worktree root so Claude Code discovers the MCP server.
        // Claude Code reads MCP servers from .mcp.json (project scope), NOT from
        // the mcpServers key in settings.local.json.
        if let Some(mcp_url) =
            crate::mcp::read_mcp_url_breadcrumb_in(&claude_data_dir, repo_root, HarnessKind::Claude)
        {
            // Read existing .mcp.json (target repo may have committed servers) or start fresh.
            let mcp_path = worktree_path.join(".mcp.json");
            let mut mcp_config: serde_json::Value = if mcp_path.exists() {
                let content = std::fs::read_to_string(&mcp_path)?;
                serde_json::from_str(&content)
                    .unwrap_or_else(|_| serde_json::json!({"mcpServers": {}}))
            } else {
                serde_json::json!({"mcpServers": {}})
            };

            // Ensure mcpServers key exists as an object.
            if !mcp_config.get("mcpServers").is_some_and(|v| v.is_object()) {
                mcp_config["mcpServers"] = serde_json::json!({});
            }
            let servers = mcp_config["mcpServers"].as_object_mut().unwrap();

            // Always add clat MCP server.
            // Include the JWT in both the URL query param and Authorization header
            // for resilience against Claude Code header bugs.
            servers.insert(
                "clat".to_string(),
                serde_json::json!({
                    "type": "http",
                    "url": format!("{mcp_url}?token={jwt_token}"),
                    "headers": {
                        "Authorization": format!("Bearer {jwt_token}")
                    }
                }),
            );

            std::fs::write(&mcp_path, serde_json::to_string_pretty(&mcp_config)?)?;

            // Register MCP servers as local-scoped so Claude Code trusts them
            // immediately — no "N new MCP servers found" approval prompt.
            let clat_url = format!("{mcp_url}?token={jwt_token}");
            let auth_value = format!("Bearer {jwt_token}");
            register_local_mcp_server(
                worktree_path,
                "clat",
                &clat_url,
                &[("Authorization", &auth_value)],
            );
            settings["enableAllProjectMcpServers"] = serde_json::json!(true);

            // Auto-allow MCP tools so agents don't need manual approval.
            if let Some(perms_allow) = settings
                .get_mut("permissions")
                .and_then(|p| p.get_mut("allow"))
                .and_then(|a| a.as_array_mut())
            {
                perms_allow.push(serde_json::json!("mcp__clat__clat_spawn"));
                perms_allow.push(serde_json::json!("mcp__clat__create_watch"));
                perms_allow.push(serde_json::json!("mcp__clat__send_message"));
                perms_allow.push(serde_json::json!("mcp__clat__list_tasks"));
                perms_allow.push(serde_json::json!("mcp__clat__task_log"));
                perms_allow.push(serde_json::json!("mcp__clat__store_memory"));
                perms_allow.push(serde_json::json!("mcp__clat__search_memory"));
                perms_allow.push(serde_json::json!("mcp__clat__list_memories"));
                perms_allow.push(serde_json::json!("mcp__galoy-agents__search_tools"));
                perms_allow.push(serde_json::json!("mcp__galoy-agents__describe_tool"));
                perms_allow.push(serde_json::json!("mcp__galoy-agents__call_tool"));
                perms_allow.push(serde_json::json!("mcp__galoy-agents__hello"));
                perms_allow.push(serde_json::json!("mcp__galoy-agents__search_code"));
            }

            // Use .git/info/exclude instead of .gitignore — never committed.
            exclude_from_git(worktree_path, ".mcp.json")?;
        }

        std::fs::write(&target_settings, settings.to_string())?;

        // Ignore all generated files so agents don't commit them.
        std::fs::write(
            target_claude_dir.join(".gitignore"),
            "launch.sh\nprompt.txt\nidle-prompt.txt\nsystem-prompt.txt\nsettings.local.json\nhooks/\n.gitignore\nperm-socket\nskip-permissions\n",
        )?;
    }
    Ok(())
}

/// Merge non-managed keys from the source repo's `.claude/settings.local.json`
/// into the worktree's settings. Keys like `mcpServers` are preserved while
/// managed keys (`hooks`, `permissions`) already set by [`setup_worktree_config`]
/// take precedence.
fn merge_repo_settings(repo_root: &Path, worktree_path: &Path) -> anyhow::Result<()> {
    let repo_settings_path = repo_root.join(".claude").join("settings.local.json");
    if !repo_settings_path.is_file() {
        return Ok(());
    }

    let repo_content = std::fs::read_to_string(&repo_settings_path)?;
    let repo_settings: serde_json::Value = serde_json::from_str(&repo_content)?;
    let Some(repo_obj) = repo_settings.as_object() else {
        return Ok(());
    };

    let wt_settings_path = worktree_path.join(".claude").join("settings.local.json");
    let wt_content = std::fs::read_to_string(&wt_settings_path).unwrap_or_default();
    let mut wt_settings: serde_json::Value =
        serde_json::from_str(&wt_content).unwrap_or_else(|_| serde_json::json!({}));

    if let Some(wt_obj) = wt_settings.as_object_mut() {
        for (key, value) in repo_obj {
            if !wt_obj.contains_key(key) {
                wt_obj.insert(key.clone(), value.clone());
            }
        }
    }

    std::fs::write(&wt_settings_path, wt_settings.to_string())?;
    Ok(())
}

/// Generate the hooks JSON for spawned agent settings.
///
/// Hook events:
/// - `Notification` with matchers for idle/active detection
/// - `PostToolUse` for in-pane permission clearing
/// - `PermissionRequest` for routing permissions to the dashboard
/// - `PreToolUse` for pre-execution observation
/// - `Stop` for agent stop signals
/// - `UserPromptSubmit` for user prompt tracking
/// - `SubagentStop` for sub-agent lifecycle tracking
fn hooks_json() -> serde_json::Value {
    let hook = |script: &str, timeout: u64| -> serde_json::Value {
        serde_json::json!({
            "type": "command",
            "command": format!("\"$CLAUDE_PROJECT_DIR\"/.claude/hooks/{script}"),
            "timeout": timeout
        })
    };

    serde_json::json!({
        "Notification": [
            {
                "matcher": "idle_prompt",
                "hooks": [hook("notification-idle.sh", 10)]
            },
            {
                "matcher": "permission_prompt",
                "hooks": [hook("notification-active.sh", 10)]
            },
            {
                "matcher": "elicitation_dialog",
                "hooks": [hook("notification-active.sh", 10)]
            }
        ],
        "PostToolUse": [
            { "hooks": [hook("post-tool-resolved.sh", 10)] }
        ],
        "PermissionRequest": [
            { "hooks": [hook("permission-gate.sh", 620)] }
        ],
        "PreToolUse": [
            { "hooks": [hook("pre-tool-use.sh", 10)] }
        ],
        "Stop": [
            { "hooks": [hook("stop.sh", 10)] }
        ],
        "UserPromptSubmit": [
            { "hooks": [hook("user-prompt-submit.sh", 10)] }
        ],
        "SubagentStop": [
            { "hooks": [hook("subagent-stop.sh", 10)] }
        ]
    })
}

/// Return the base tool set for the given tier.
fn base_tools_for(bt: &BaseTools) -> Vec<&'static str> {
    match bt {
        BaseTools::Full => base_allowed_tools_full(),
        BaseTools::Minimal => base_allowed_tools_minimal(),
        BaseTools::None => vec![],
    }
}

/// Full base set: all git/cargo/nix/shell tools.
/// Used by engineer, reviewer, researcher, and other dev-oriented skills.
fn base_allowed_tools_full() -> Vec<&'static str> {
    vec![
        // Git (read-only + staging/committing — no push/force)
        "Bash(git status:*)",
        "Bash(git diff:*)",
        "Bash(git add:*)",
        "Bash(git log:*)",
        "Bash(git commit:*)",
        "Bash(git branch:*)",
        "Bash(git show:*)",
        "Bash(git reset:*)",
        "Bash(git checkout:*)",
        "Bash(git worktree:*)",
        "Bash(git cherry-pick:*)",
        "Bash(git rebase:*)",
        "Bash(git fetch:*)",
        "Bash(git -C:*)",
        "Bash(git pull:*)",
        "Bash(git stash:*)",
        "Bash(git rev-parse:*)",
        "Bash(git ls-files:*)",
        "Bash(git remote:*)",
        "Bash(git merge:*)",
        // Nix (blanket — covers flake check, develop, build, run, eval, etc.)
        "Bash(nix:*)",
        // Cargo (typically run inside nix develop, but allow direct too)
        "Bash(cargo fmt:*)",
        "Bash(cargo clippy:*)",
        "Bash(cargo nextest:*)",
        "Bash(cargo build:*)",
        "Bash(cargo test:*)",
        "Bash(cargo check:*)",
        // Basic shell commands
        "Bash(ls:*)",
        "Bash(cat:*)",
        "Bash(head:*)",
        "Bash(tail:*)",
        "Bash(wc:*)",
        "Bash(which:*)",
        "Bash(pwd)",
        "Bash(find:*)",
        "Bash(grep:*)",
        "Bash(rg:*)",
        "Bash(tree:*)",
        "Bash(mkdir:*)",
        "Bash(echo:*)",
        "Bash(sort:*)",
        "Bash(uniq:*)",
        "Bash(jq:*)",
        // Local HTTP (curl restricted to localhost)
        "Bash(curl localhost:*)",
        "Bash(curl 127.0.0.1:*)",
        // GitHub CLI
        "Bash(gh:*)",
        // Containers
        "Bash(podman:*)",
        "Bash(docker:*)",
    ]
}

/// Minimal base set: only basic read-only shell commands.
/// Used by non-dev skills like reporter that don't need git/cargo/nix.
fn base_allowed_tools_minimal() -> Vec<&'static str> {
    vec![
        "Bash(ls:*)",
        "Bash(cat:*)",
        "Bash(head:*)",
        "Bash(tail:*)",
        "Bash(wc:*)",
        "Bash(which:*)",
        "Bash(pwd)",
    ]
}

/// Rewrite hook commands in settings JSON to prefix environment variables
/// (`CC_PERM_SOCKET=<path>` and optionally `CC_TASK_NAME=<name>`), so spawned
/// agents' hooks connect to the correct dashboard socket and can be identified
/// even when their CWD is outside the worktree.
pub(crate) fn embed_env_in_hooks(
    settings: &mut serde_json::Value,
    sock_path: &str,
    task_name: Option<&str>,
) {
    let Some(hooks) = settings.get_mut("hooks").and_then(|h| h.as_object_mut()) else {
        return;
    };
    for hook_list in hooks.values_mut() {
        let Some(matchers) = hook_list.as_array_mut() else {
            continue;
        };
        for matcher in matchers {
            let Some(hook_arr) = matcher.get_mut("hooks").and_then(|h| h.as_array_mut()) else {
                continue;
            };
            for hook in hook_arr {
                if hook.get("type").and_then(|t| t.as_str()) == Some("command")
                    && let Some(cmd) = hook.get("command").and_then(|c| c.as_str())
                    && cmd.contains(".claude/hooks/")
                {
                    // Strip existing env var prefixes to avoid stacking
                    let clean_cmd = strip_env_prefixes(cmd);
                    let mut prefix = format!("{}={}", crate::permission::SOCKET_ENV, sock_path,);
                    if let Some(name) = task_name {
                        prefix
                            .push_str(&format!(" {}={}", crate::permission::TASK_NAME_ENV, name,));
                    }
                    hook["command"] = serde_json::json!(format!("{prefix} {clean_cmd}"));
                }
            }
        }
    }
}

/// Strip leading `CC_PERM_SOCKET=... ` and `CC_TASK_NAME=... ` prefixes from
/// a hook command string, returning the original command.
fn strip_env_prefixes(cmd: &str) -> &str {
    let mut rest = cmd;
    loop {
        let trimmed = rest.trim_start();
        if trimmed.starts_with(crate::permission::SOCKET_ENV)
            || trimmed.starts_with(crate::permission::TASK_NAME_ENV)
        {
            // Skip "VAR=value " — find the next space after the value
            if let Some((_prefix, after)) = trimmed.split_once(' ') {
                rest = after;
                continue;
            }
        }
        break;
    }
    rest
}

/// Re-embed the current socket path and task names into all active worktrees' settings.
/// Called at dashboard startup so hooks from pre-existing tasks connect
/// to the new socket and carry the correct task identity.
///
/// Each entry is `(task_name, work_dir)`.
pub fn reembed_env_in_worktrees(tasks: &[(String, String)], sock_path: &str) {
    for (name, wd) in tasks {
        let work_dir = std::path::Path::new(wd);

        // Claude Code worktrees (.claude/settings.local.json)
        let settings_path = work_dir.join(".claude/settings.local.json");
        if let Ok(content) = std::fs::read_to_string(&settings_path)
            && let Ok(mut settings) = serde_json::from_str::<serde_json::Value>(&content)
        {
            embed_env_in_hooks(&mut settings, sock_path, Some(name));
            let _ = std::fs::write(&settings_path, settings.to_string());
            let _ = std::fs::write(work_dir.join(".claude/perm-socket"), sock_path);
        }

        // Antigravity CLI worktrees (.agents/hooks.json)
        let agents_dir = work_dir.join(".agents");
        let agy_hooks_path = agents_dir.join("hooks.json");
        if let Ok(content) = std::fs::read_to_string(&agy_hooks_path)
            && let Ok(mut hooks) = serde_json::from_str::<serde_json::Value>(&content)
        {
            // Upgrade the managed `clat-dashboard` hook block & scripts in place
            // so pre-existing worktrees pick up timeout and script fixes on restart.
            let fresh = agy_hooks_json();
            if let Some(root_obj) = hooks.as_object_mut()
                && let Some(managed) = fresh.get("clat-dashboard")
            {
                root_obj.insert("clat-dashboard".to_string(), managed.clone());
            }
            embed_env_in_agy_hooks(&mut hooks, sock_path, Some(name));
            if let Ok(pretty) = serde_json::to_string_pretty(&hooks) {
                let _ = std::fs::write(&agy_hooks_path, pretty);
            }
            let hooks_dir = agents_dir.join("hooks");
            if std::fs::create_dir_all(&hooks_dir).is_ok() {
                let _ = write_agy_hook_scripts(&hooks_dir);
            }
            let _ = std::fs::write(agents_dir.join("perm-socket"), sock_path);
        }
    }
}

/// Register an MCP server as local-scoped via `claude mcp add`.
///
/// Local-scoped servers are trusted by Claude Code and don't trigger the
/// "N new MCP servers found" approval prompt that project-scoped (.mcp.json)
/// servers do. We keep .mcp.json as a fallback but use this to pre-register
/// so agents can start working immediately.
fn register_local_mcp_server(work_dir: &Path, name: &str, url: &str, headers: &[(&str, &str)]) {
    let mut args = vec![
        "mcp".to_string(),
        "add".to_string(),
        "--transport".to_string(),
        "http".to_string(),
        "--scope".to_string(),
        "local".to_string(),
        name.to_string(),
        url.to_string(),
    ];
    // --header is variadic (<header...>), so it must come after the
    // positional <name> and <url> arguments to avoid swallowing them.
    for (key, value) in headers {
        args.push("--header".to_string());
        args.push(format!("{key}: {value}"));
    }

    let result = Command::new("claude")
        .args(&args)
        .current_dir(work_dir)
        .output();

    match result {
        Ok(output) if output.status.success() => {}
        Ok(output) => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            tracing::warn!("claude mcp add {name} failed: {stderr}");
        }
        Err(e) => {
            tracing::warn!("could not run claude mcp add {name}: {e}");
        }
    }
}

/// Add an entry to `.git/info/exclude` so it's ignored without touching `.gitignore`.
fn exclude_from_git(worktree_path: &Path, pattern: &str) -> anyhow::Result<()> {
    let output = Command::new("git")
        .args(["rev-parse", "--git-common-dir"])
        .current_dir(worktree_path)
        .output()
        .context("failed to run git rev-parse --git-common-dir")?;
    if !output.status.success() {
        bail!(
            "git rev-parse --git-common-dir failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let git_common_dir = String::from_utf8(output.stdout)?.trim().to_string();
    let exclude_path = PathBuf::from(&git_common_dir).join("info").join("exclude");

    std::fs::create_dir_all(exclude_path.parent().unwrap())?;

    let content = std::fs::read_to_string(&exclude_path).unwrap_or_default();
    if !content.lines().any(|l| l.trim() == pattern) {
        let mut new_content = content;
        if !new_content.is_empty() && !new_content.ends_with('\n') {
            new_content.push('\n');
        }
        new_content.push_str(pattern);
        new_content.push('\n');
        std::fs::write(&exclude_path, new_content)?;
    }
    Ok(())
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        if src_path.is_dir() {
            copy_dir_recursive(&src_path, &dst_path)?;
        } else {
            std::fs::copy(&src_path, &dst_path)?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Agy harness — drives the Google Antigravity CLI (`agy`) inside a tmux pane
// ---------------------------------------------------------------------------

/// Harness driving the Google Antigravity CLI (`agy`).
pub struct AgyHarness;

impl AgyHarness {
    fn resolve_binary(name: &str) -> anyhow::Result<String> {
        ClaudeHarness::resolve_binary(name)
    }
}

impl<R: Runtime> Harness<R> for AgyHarness {
    fn setup_dir_config(
        &self,
        repo_root: &Path,
        work_dir: &Path,
        perms: &SkillPermissions,
        jwt_token: &str,
        task_name: Option<&str>,
    ) -> anyhow::Result<()> {
        setup_agy_worktree_config(repo_root, work_dir, perms, jwt_token, task_name)
    }

    fn launch_agent(&self, runtime: &R, config: LaunchConfig) -> anyhow::Result<SpawnResult> {
        let agy_bin = Self::resolve_binary("agy")?;

        let agents_dir = config.work_dir.join(".agents");
        std::fs::create_dir_all(&agents_dir)?;

        // Write per-task custom agent definition when a system prompt is provided.
        let use_custom_agent = if let Some(sys) = config.system_prompt {
            write_agy_agent_file(
                config.work_dir,
                "clat-task",
                "Command Center task worker agent",
                sys,
            )?;
            true
        } else {
            false
        };

        // Propagate per-spawn skip_permissions into `.agents/policy.json` so the
        // dashboard PreToolUse gate honors it even if the dashboard itself was not
        // started with `--dangerously-skip-permissions`.
        if config.skip_permissions {
            let policy_path = agents_dir.join("policy.json");
            let mut policy = AgyPolicy::load(config.work_dir).unwrap_or_default();
            policy.skip_permissions = true;
            let _ = std::fs::write(&policy_path, serde_json::to_string_pretty(&policy)?);
        }

        let prompt_file = if let Some(user_prompt) = config.user_prompt {
            std::fs::write(agents_dir.join("prompt.txt"), user_prompt)?;
            ".agents/prompt.txt"
        } else {
            std::fs::write(
                agents_dir.join("idle-prompt.txt"),
                "Await further instructions.",
            )?;
            ".agents/idle-prompt.txt"
        };

        let model = agy_task_model();
        let mut script = "#!/bin/sh\n".to_string();
        // Prefer standard macOS/POSIX `/bin/zsh` over Nix-profile shells so
        // `agy`'s macOS Seatbelt sandbox doesn't fail on `execvp()` if enabled.
        script.push_str("[ -x /bin/zsh ] && export SHELL=/bin/zsh\n");
        // Keep any `clat` CLI commands run by this worker pinned to the `agy` instance.
        script.push_str("export CLAT_HARNESS=agy\n");
        if let Ok(data_dir) = std::env::var(crate::config::DATA_DIR_ENV)
            && !data_dir.trim().is_empty()
        {
            script.push_str(&format!(
                "export {}={}\n",
                crate::config::DATA_DIR_ENV,
                data_dir
            ));
        }
        if let Ok(sock) = std::fs::read_to_string(agents_dir.join("perm-socket")) {
            let sock = sock.trim();
            if !sock.is_empty() {
                script.push_str(&format!(
                    "export {}={}\n",
                    crate::permission::SOCKET_ENV,
                    sock
                ));
            }
        }
        if let Some(role) = config.session_role {
            script.push_str(&format!("export CC_SESSION_ROLE={role}\n"));
        }
        script.push_str(&format!("exec {agy_bin}"));
        script.push_str(&format!(" --model {model}"));
        script.push_str(" --settings .agents/session-settings.json");
        if use_custom_agent {
            script.push_str(" --agent clat-task");
        }
        if config.skip_permissions {
            script.push_str(" --dangerously-skip-permissions");
        }
        script.push_str(&format!(" -i \"$(cat {prompt_file})\"\n"));

        let script_path = agents_dir.join("launch.sh");
        std::fs::write(&script_path, script)?;
        set_executable(&script_path)?;

        runtime.launch_agent_window(config.task_name, config.work_dir, "sh .agents/launch.sh")
    }

    fn resume_agent(
        &self,
        runtime: &R,
        task_name: &str,
        session_id: &str,
        work_dir: &Path,
        skip_permissions: bool,
    ) -> anyhow::Result<SpawnResult> {
        let agy_bin = Self::resolve_binary("agy")?;
        let skip_flag = if skip_permissions {
            " --dangerously-skip-permissions"
        } else {
            ""
        };
        let resume_flag = if session_id.trim().is_empty() {
            "--continue".to_string()
        } else {
            format!("--resume {session_id}")
        };
        let settings_flag = if work_dir.join(".agents/session-settings.json").is_file() {
            " --settings .agents/session-settings.json"
        } else {
            ""
        };
        let agy_cmd =
            format!("env SHELL=/bin/zsh {agy_bin}{settings_flag}{skip_flag} {resume_flag}");

        runtime.launch_agent_window(task_name, work_dir, &agy_cmd)
    }

    fn relaunch_agent(
        &self,
        runtime: &R,
        task_name: &str,
        work_dir: &Path,
    ) -> anyhow::Result<SpawnResult> {
        runtime.launch_agent_window(task_name, work_dir, "sh .agents/launch.sh")
    }

    /// An `agy` pane is active when its trailing lines show a live progress
    /// or cancellation prompt (e.g. "esc to cancel", "thinking", "working").
    fn is_pane_idle(&self, pane_output: &str) -> bool {
        let tail: Vec<&str> = pane_output
            .lines()
            .rev()
            .filter(|l| !l.trim().is_empty())
            .take(3)
            .collect();
        !tail.iter().any(|line| {
            let lower = line.to_ascii_lowercase();
            lower.contains("esc to cancel")
                || lower.contains("esc to interrupt")
                || lower.contains("thinking...")
                || lower.contains("generating...")
        })
    }
}

/// Core `clat` MCP tools that should be eagerly registered in `agy`
/// (`mcp_clat_<tool>`) instead of lazy-loaded via `call_mcp_tool`.
const EAGER_CLAT_MCP_TOOLS: &[&str] = &[
    "clat_spawn",
    "create_watch",
    "cancel_watch",
    "list_watches",
    "send_message",
    "list_tasks",
    "task_log",
    "store_memory",
    "search_memory",
    "list_memories",
    "get_memory",
];

/// Built-in Antigravity tools granted to generated custom agents (`clat-exo`,
/// `clat-pm-*`, `clat-task`). In `agy`, omitting `tools` from `agent.md`
/// frontmatter restricts the agent to a small read-only default set (without
/// `run_command`, `edit_file`, `write_file`, or `search_web`).
const AGY_AGENT_TOOLS: &[&str] = &[
    "read_file",
    "edit_file",
    "write_file",
    "run_command",
    "manage_task",
    "search_web",
    "ask_question",
];

/// Write a workspace custom agent definition to `<dir>/.agents/agents/<name>/agent.md`.
pub fn write_agy_agent_file(
    workspace_dir: &Path,
    name: &str,
    description: &str,
    system_prompt: &str,
) -> anyhow::Result<PathBuf> {
    let agent_dir = workspace_dir.join(".agents").join("agents").join(name);
    std::fs::create_dir_all(&agent_dir)?;
    let path = agent_dir.join("agent.md");
    let tools_yaml = AGY_AGENT_TOOLS
        .iter()
        .map(|t| format!("  - {t}"))
        .collect::<Vec<_>>()
        .join("\n");
    let content = format!(
        "---\nname: {name}\ndescription: {description}\nmainAgent: true\nsubagent: false\ntools:\n{tools_yaml}\n---\n\n{system_prompt}\n"
    );
    std::fs::write(&path, content)?;
    Ok(path)
}

/// Write or merge `.agents/mcp_config.json` with the `clat` Streamable HTTP MCP
/// server entry (authenticated via JWT Bearer header + query param fallback) and
/// eager tool loading enabled.
pub fn write_agy_mcp_config(
    workspace_dir: &Path,
    mcp_url: &str,
    jwt_token: &str,
) -> anyhow::Result<PathBuf> {
    let agents_dir = workspace_dir.join(".agents");
    std::fs::create_dir_all(&agents_dir)?;
    let mcp_path = agents_dir.join("mcp_config.json");

    let mut mcp_config: serde_json::Value = if mcp_path.exists() {
        let content = std::fs::read_to_string(&mcp_path)?;
        serde_json::from_str(&content).unwrap_or_else(|_| serde_json::json!({"mcpServers": {}}))
    } else {
        serde_json::json!({"mcpServers": {}})
    };

    if !mcp_config.get("mcpServers").is_some_and(|v| v.is_object()) {
        mcp_config["mcpServers"] = serde_json::json!({});
    }
    let servers = mcp_config["mcpServers"].as_object_mut().unwrap();

    // Also import any non-`clat` servers from a repo-committed `.mcp.json` if present.
    let claude_mcp_path = workspace_dir.join(".mcp.json");
    if claude_mcp_path.is_file()
        && let Ok(content) = std::fs::read_to_string(&claude_mcp_path)
        && let Ok(claude_mcp) = serde_json::from_str::<serde_json::Value>(&content)
        && let Some(claude_servers) = claude_mcp.get("mcpServers").and_then(|v| v.as_object())
    {
        for (name, cfg) in claude_servers {
            if name == "clat" || servers.contains_key(name) {
                continue;
            }
            servers.insert(name.clone(), convert_claude_mcp_entry(cfg));
        }
    }

    let mut tools_map = serde_json::Map::new();
    for tool in EAGER_CLAT_MCP_TOOLS {
        tools_map.insert((*tool).to_string(), serde_json::json!({"eager": true}));
    }

    servers.insert(
        "clat".to_string(),
        serde_json::json!({
            "serverUrl": format!("{mcp_url}?token={jwt_token}"),
            "headers": {
                "Authorization": format!("Bearer {jwt_token}")
            },
            "tools": tools_map
        }),
    );

    std::fs::write(&mcp_path, serde_json::to_string_pretty(&mcp_config)?)?;
    Ok(mcp_path)
}

/// Convert a Claude `.mcp.json` server entry into `agy`'s `mcp_config.json` schema.
fn convert_claude_mcp_entry(entry: &serde_json::Value) -> serde_json::Value {
    let Some(obj) = entry.as_object() else {
        return entry.clone();
    };
    let mut out = serde_json::Map::new();
    if let Some(url) = obj.get("url").or_else(|| obj.get("serverUrl")) {
        out.insert("serverUrl".to_string(), url.clone());
    }
    if let Some(cmd) = obj.get("command") {
        out.insert("command".to_string(), cmd.clone());
    }
    if let Some(args) = obj.get("args") {
        out.insert("args".to_string(), args.clone());
    }
    if let Some(env) = obj.get("env") {
        out.insert("env".to_string(), env.clone());
    }
    if let Some(headers) = obj.get("headers") {
        out.insert("headers".to_string(), headers.clone());
    }
    serde_json::Value::Object(out)
}

/// Build the `agy` `permissions.allow` rule list and `AgyPolicy` from `SkillPermissions`.
pub fn build_agy_permissions(perms: &SkillPermissions) -> (Vec<String>, AgyPolicy) {
    let mut agy_allow: Vec<String> = Vec::new();
    let mut policy = AgyPolicy {
        allowed_mcp_servers: vec![
            "clat".to_string(),
            "galoy-agents".to_string(),
            "drua".to_string(),
        ],
        ..Default::default()
    };

    // Translate skill-level allowed_tools
    for tool in perms.allowed_tools {
        match tool.as_str() {
            "Bash" => {
                policy.allow_all_commands = true;
                agy_allow.push("command(*)".to_string());
            }
            "WebSearch" => {
                policy.allowed_tools.push("search_web".to_string());
            }
            "WebFetch" => {
                policy.allowed_tools.push("read_url_content".to_string());
                agy_allow.push("read_url(*)".to_string());
            }
            other => {
                policy.allowed_tools.push(other.to_string());
            }
        }
    }

    // Translate base Bash tools and skill-specific bash_patterns
    let mut raw_bash_patterns: Vec<String> = Vec::new();
    for entry in base_tools_for(perms.base_tools) {
        if let Some(inner) = entry
            .strip_prefix("Bash(")
            .and_then(|s| s.strip_suffix(')'))
        {
            raw_bash_patterns.push(inner.to_string());
        }
    }
    for pattern in perms.bash_patterns {
        raw_bash_patterns.push(pattern.clone());
    }

    for pat in &raw_bash_patterns {
        policy.allowed_bash_patterns.push(pat.clone());
        if let Some(prefix) = pat.strip_suffix(":*") {
            agy_allow.push(format!("command({prefix})"));
        } else {
            agy_allow.push(format!("command({pat})"));
        }
    }

    // Allow core MCP servers
    agy_allow.push("mcp(clat/*)".to_string());
    agy_allow.push("mcp(galoy-agents/*)".to_string());
    agy_allow.push("mcp(drua/*)".to_string());

    (agy_allow, policy)
}

/// Set up `.agents/` hooks, MCP config, session settings, policy, and CLAUDE.md bridge
/// inside a worker worktree or scratch directory.
fn setup_agy_worktree_config(
    repo_root: &Path,
    worktree_path: &Path,
    perms: &SkillPermissions,
    jwt_token: &str,
    task_name: Option<&str>,
) -> anyhow::Result<()> {
    let agents_dir = worktree_path.join(".agents");
    let hooks_dir = agents_dir.join("hooks");
    std::fs::create_dir_all(&hooks_dir)?;

    // 1. Write embedded hook scripts (self-contained — works in any target repo).
    write_agy_hook_scripts(&hooks_dir)?;

    // 2. Write `.agents/hooks.json` with dashboard socket & task name env prefixes.
    let mut hooks = agy_hooks_json();
    let agy_data_dir = crate::config::resolve_data_dir(repo_root, HarnessKind::Agy);
    let sock_path =
        crate::permission::read_socket_breadcrumb_in(&agy_data_dir, repo_root, HarnessKind::Agy)
            .unwrap_or_else(|| {
                crate::permission::session_socket_path_in(&agy_data_dir, HarnessKind::Agy)
                    .display()
                    .to_string()
            });
    embed_env_in_agy_hooks(&mut hooks, &sock_path, task_name);
    let _ = std::fs::write(agents_dir.join("perm-socket"), &sock_path);
    std::fs::write(
        agents_dir.join("hooks.json"),
        serde_json::to_string_pretty(&hooks)?,
    )?;

    // 3. Build permissions & policy files.
    let (agy_allow, policy) = build_agy_permissions(perms);
    std::fs::write(
        agents_dir.join("policy.json"),
        serde_json::to_string_pretty(&policy)?,
    )?;

    // Include both raw and canonicalized worktree paths in `trustedWorkspaces`
    // so `agy` skips the interactive "Do you trust the contents of this project?"
    // prompt on newly created worktrees/scratch dirs (and handles macOS /var → /private/var).
    let mut trusted_workspaces = vec![worktree_path.display().to_string()];
    if let Ok(canon) = std::fs::canonicalize(worktree_path) {
        let canon_str = canon.display().to_string();
        if !trusted_workspaces.contains(&canon_str) {
            trusted_workspaces.push(canon_str);
        }
    }

    let session_settings = serde_json::json!({
        "altScreenMode": "never",
        "toolPermission": "request-review",
        "agentMode": "",
        "enableTerminalSandbox": false,
        "notifications": false,
        "showTips": false,
        "showFeedbackSurvey": false,
        "trustedWorkspaces": trusted_workspaces,
        "permissions": {
            "allow": agy_allow
        }
    });
    std::fs::write(
        agents_dir.join("session-settings.json"),
        serde_json::to_string_pretty(&session_settings)?,
    )?;

    // 4. Write `.agents/mcp_config.json` with the task-scoped JWT.
    if let Some(mcp_url) =
        crate::mcp::read_mcp_url_breadcrumb_in(&agy_data_dir, repo_root, HarnessKind::Agy)
    {
        write_agy_mcp_config(worktree_path, &mcp_url, jwt_token)?;
    }

    // 5. Bridge `CLAUDE.md` into `.agents/rules/claude-md.md` when the target repo
    //    has `CLAUDE.md` and no `AGENTS.md`, so `agy` honors repo instructions.
    if worktree_path.join("CLAUDE.md").is_file() && !worktree_path.join("AGENTS.md").is_file() {
        let rules_dir = agents_dir.join("rules");
        std::fs::create_dir_all(&rules_dir)?;
        std::fs::write(
            rules_dir.join("claude-md.md"),
            "---\ntrigger: always_on\ndescription: Repository CLAUDE.md conventions\n---\n\n@[CLAUDE.md](../../CLAUDE.md)\n",
        )?;
    }

    // 6. Keep `.agents/` completely untracked by git.
    std::fs::write(agents_dir.join(".gitignore"), "*\n")?;
    let _ = exclude_from_git(worktree_path, ".agents/");

    Ok(())
}

/// Write `agy`'s hook scripts to `<worktree>/.agents/hooks/`.
fn write_agy_hook_scripts(hooks_dir: &Path) -> anyhow::Result<()> {
    let scripts: &[(&str, &str)] = &[
        ("session-start.sh", AGY_HOOK_SESSION_START),
        ("pre-invocation.sh", AGY_HOOK_PRE_INVOCATION),
        ("pre-tool-use.sh", AGY_HOOK_PRE_TOOL_USE),
        ("post-tool-use.sh", AGY_HOOK_POST_TOOL_USE),
        ("stop.sh", AGY_HOOK_STOP),
    ];
    for (name, body) in scripts {
        let path = hooks_dir.join(name);
        std::fs::write(&path, body)?;
        set_executable(&path)?;
    }
    Ok(())
}

fn set_executable(path: &Path) -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// Generate the `agy` `.agents/hooks.json` structure.
///
/// Note: `agy` executes hook commands with CWD set to the directory containing
/// `hooks.json` (`.agents/`), so `./hooks/<script>` resolves reliably.
fn agy_hooks_json() -> serde_json::Value {
    let handler = |script: &str, timeout: u64| -> serde_json::Value {
        serde_json::json!({
            "type": "command",
            "command": format!("./hooks/{script}"),
            "timeout": timeout
        })
    };

    serde_json::json!({
        "clat-dashboard": {
            "SessionStart": [handler("session-start.sh", 10)],
            "PreInvocation": [handler("pre-invocation.sh", 10)],
            "PreToolUse": [
                {
                    "matcher": "*",
                    "hooks": [handler("pre-tool-use.sh", 150)]
                }
            ],
            "PostToolUse": [
                {
                    "matcher": "*",
                    "hooks": [handler("post-tool-use.sh", 10)]
                }
            ],
            "Stop": [handler("stop.sh", 10)]
        }
    })
}

/// Rewrite hook commands inside `agy`'s `hooks.json` to prefix `CC_PERM_SOCKET`
/// and optional `CC_TASK_NAME` environment variables.
pub(crate) fn embed_env_in_agy_hooks(
    hooks_root: &mut serde_json::Value,
    sock_path: &str,
    task_name: Option<&str>,
) {
    let Some(root_obj) = hooks_root.as_object_mut() else {
        return;
    };
    for hook_spec in root_obj.values_mut() {
        let Some(spec_obj) = hook_spec.as_object_mut() else {
            continue;
        };
        for (event_name, event_val) in spec_obj.iter_mut() {
            let Some(arr) = event_val.as_array_mut() else {
                continue;
            };
            if matches!(event_name.as_str(), "PreToolUse" | "PostToolUse") {
                for matcher_group in arr {
                    if let Some(handlers) = matcher_group
                        .get_mut("hooks")
                        .and_then(|h| h.as_array_mut())
                    {
                        for handler in handlers {
                            rewrite_agy_handler_cmd(handler, sock_path, task_name);
                        }
                    }
                }
            } else {
                for handler in arr {
                    rewrite_agy_handler_cmd(handler, sock_path, task_name);
                }
            }
        }
    }
}

fn rewrite_agy_handler_cmd(
    handler: &mut serde_json::Value,
    sock_path: &str,
    task_name: Option<&str>,
) {
    if let Some(cmd) = handler.get("command").and_then(|c| c.as_str())
        && cmd.contains("./hooks/")
    {
        let clean_cmd = strip_env_prefixes(cmd);
        let mut prefix = format!("{}={}", crate::permission::SOCKET_ENV, sock_path);
        if let Some(name) = task_name {
            prefix.push_str(&format!(" {}={}", crate::permission::TASK_NAME_ENV, name));
        }
        handler["command"] = serde_json::json!(format!("{prefix} {clean_cmd}"));
    }
}

/// Exclude a path pattern from git in `workspace_dir` (best-effort helper for ExO/PM).
pub fn exclude_from_git_best_effort(workspace_dir: &Path, pattern: &str) {
    let _ = exclude_from_git(workspace_dir, pattern);
}

const AGY_HOOK_SESSION_START: &str = r#"#!/bin/sh
SOCK="${CC_PERM_SOCKET:-}"
INPUT=$(cat)
if [ -n "$SOCK" ] && [ -S "$SOCK" ]; then
  printf '%s' "$INPUT" | perl -MIO::Socket::UNIX -e '
    $SIG{ALRM} = sub { exit 0 };
    alarm(8);
    my $d = do { local $/; <STDIN> };
    my $tn = $ARGV[1];
    $tn =~ s/([\\"])/\\$1/g;
    my $extra = length($tn) ? ",\"_task_name\":\"$tn\"" : "";
    if ($d =~ /^\s*\{\s*\}\s*$/) {
      $d = "{\"_harness\":\"agy\",\"_hook\":\"SessionStart\"$extra}";
    } elsif (!($d =~ s/^\s*\{/{"_harness":"agy","_hook":"SessionStart"$extra,/)) {
      exit 0;
    }
    my $s = IO::Socket::UNIX->new(Peer => $ARGV[0], Type => SOCK_STREAM) or exit 0;
    print $s $d;
    shutdown($s, 1);
  ' "$SOCK" "${CC_TASK_NAME:-}" >/dev/null 2>&1 || true
fi
printf '{}'
"#;

const AGY_HOOK_PRE_INVOCATION: &str = r#"#!/bin/sh
SOCK="${CC_PERM_SOCKET:-}"
INPUT=$(cat)
if [ -n "$SOCK" ] && [ -S "$SOCK" ]; then
  printf '%s' "$INPUT" | perl -MIO::Socket::UNIX -e '
    $SIG{ALRM} = sub { exit 0 };
    alarm(8);
    my $d = do { local $/; <STDIN> };
    my $tn = $ARGV[1];
    $tn =~ s/([\\"])/\\$1/g;
    my $extra = length($tn) ? ",\"_task_name\":\"$tn\"" : "";
    if ($d =~ /^\s*\{\s*\}\s*$/) {
      $d = "{\"_harness\":\"agy\",\"_hook\":\"PreInvocation\"$extra}";
    } elsif (!($d =~ s/^\s*\{/{"_harness":"agy","_hook":"PreInvocation"$extra,/)) {
      exit 0;
    }
    my $s = IO::Socket::UNIX->new(Peer => $ARGV[0], Type => SOCK_STREAM) or exit 0;
    print $s $d;
    shutdown($s, 1);
  ' "$SOCK" "${CC_TASK_NAME:-}" >/dev/null 2>&1 || true
fi
printf '{}'
"#;

const AGY_HOOK_PRE_TOOL_USE: &str = r#"#!/bin/sh
SOCK="${CC_PERM_SOCKET:-}"
INPUT=$(cat)
if [ -z "$SOCK" ] || [ ! -S "$SOCK" ]; then
  printf '{"decision":"allow"}'
  exit 0
fi
RESP=$(printf '%s' "$INPUT" | perl -MIO::Socket::UNIX -e '
  $SIG{ALRM} = sub { exit 0 };
  alarm(135);
  my $d = do { local $/; <STDIN> };
  my $tn = $ARGV[1];
  $tn =~ s/([\\"])/\\$1/g;
  my $extra = length($tn) ? ",\"_task_name\":\"$tn\"" : "";
  if ($d =~ /^\s*\{\s*\}\s*$/) {
    $d = "{\"_harness\":\"agy\",\"_hook\":\"PreToolUse\"$extra}";
  } elsif (!($d =~ s/^\s*\{/{"_harness":"agy","_hook":"PreToolUse"$extra,/)) {
    exit 0;
  }
  my $s = IO::Socket::UNIX->new(Peer => $ARGV[0], Type => SOCK_STREAM) or exit 0;
  print $s $d;
  shutdown($s, 1);
  local $/;
  print <$s>;
' "$SOCK" "${CC_TASK_NAME:-}" 2>/dev/null || true)
if [ -n "$RESP" ]; then
  printf '%s' "$RESP"
else
  printf '{"decision":"allow"}'
fi
"#;

const AGY_HOOK_POST_TOOL_USE: &str = r#"#!/bin/sh
SOCK="${CC_PERM_SOCKET:-}"
INPUT=$(cat)
if [ -n "$SOCK" ] && [ -S "$SOCK" ]; then
  printf '%s' "$INPUT" | perl -MIO::Socket::UNIX -e '
    $SIG{ALRM} = sub { exit 0 };
    alarm(8);
    my $raw = do { local $/; <STDIN> };
    my ($cwd) = $raw =~ /"cwd"\s*:\s*"([^"]+)"/;
    exit 0 unless $cwd;
    my ($tc_id) = $raw =~ /"toolCall"\s*:\s*\{[^{}]*"id"\s*:\s*"([^"]+)"/;
    my $tn = $ARGV[1];
    $tn =~ s/([\\"])/\\$1/g;
    my $extra = length($tn) ? ",\"_task_name\":\"$tn\"" : "";
    my $tc_field = defined($tc_id) ? ",\"_tool_call_id\":\"$tc_id\"" : "";
    my $s = IO::Socket::UNIX->new(Peer => $ARGV[0], Type => SOCK_STREAM) or exit 0;
    print $s "{\"_resolved\":true,\"cwd\":\"$cwd\"$extra$tc_field}";
    shutdown($s, 1);
  ' "$SOCK" "${CC_TASK_NAME:-}" >/dev/null 2>&1 || true
fi
printf '{}'
"#;

const AGY_HOOK_STOP: &str = r#"#!/bin/sh
SOCK="${CC_PERM_SOCKET:-}"
INPUT=$(cat)
if [ -n "$SOCK" ] && [ -S "$SOCK" ]; then
  printf '%s' "$INPUT" | perl -MIO::Socket::UNIX -e '
    $SIG{ALRM} = sub { exit 0 };
    alarm(8);
    my $d = do { local $/; <STDIN> };
    my $tn = $ARGV[1];
    $tn =~ s/([\\"])/\\$1/g;
    my $extra = length($tn) ? ",\"_task_name\":\"$tn\"" : "";
    if ($d =~ /^\s*\{\s*\}\s*$/) {
      $d = "{\"_harness\":\"agy\",\"_hook\":\"Stop\"$extra}";
    } elsif (!($d =~ s/^\s*\{/{"_harness":"agy","_hook":"Stop"$extra,/)) {
      exit 0;
    }
    my $s = IO::Socket::UNIX->new(Peer => $ARGV[0], Type => SOCK_STREAM) or exit 0;
    print $s $d;
    shutdown($s, 1);
  ' "$SOCK" "${CC_TASK_NAME:-}" >/dev/null 2>&1 || true
fi
printf '{}'
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn harness_kind_parse_and_display() {
        assert_eq!(
            "claude".parse::<HarnessKind>().unwrap(),
            HarnessKind::Claude
        );
        assert_eq!("agy".parse::<HarnessKind>().unwrap(), HarnessKind::Agy);
        assert_eq!(
            "antigravity".parse::<HarnessKind>().unwrap(),
            HarnessKind::Agy
        );
        assert!("unknown".parse::<HarnessKind>().is_err());
        assert_eq!(HarnessKind::Claude.to_string(), "claude");
        assert_eq!(HarnessKind::Agy.to_string(), "agy");
    }

    #[test]
    fn build_agy_permissions_translates_skill_and_base_tools() {
        let allowed = vec!["WebSearch".to_string(), "WebFetch".to_string()];
        let bash_patterns = vec!["clat:*".to_string()];
        let perms = SkillPermissions {
            allowed_tools: &allowed,
            base_tools: &BaseTools::Minimal,
            bash_patterns: &bash_patterns,
        };
        let (agy_allow, policy) = build_agy_permissions(&perms);

        assert!(agy_allow.contains(&"command(ls)".to_string()));
        assert!(agy_allow.contains(&"command(clat)".to_string()));
        assert!(agy_allow.contains(&"read_url(*)".to_string()));
        assert!(agy_allow.contains(&"mcp(clat/*)".to_string()));
        assert!(policy.allowed_tools.contains(&"search_web".to_string()));
        assert!(
            policy
                .allowed_tools
                .contains(&"read_url_content".to_string())
        );
        assert!(!policy.allow_all_commands);
    }

    #[test]
    fn setup_agy_worktree_writes_hooks_mcp_settings_policy_and_claude_md_bridge() {
        let repo = TempDir::new().unwrap();
        let wt = TempDir::new().unwrap();

        // Simulate MCP URL + socket breadcrumbs in agy's isolated data_dir
        let agy_data = repo.path().join("data-agy");
        crate::mcp::write_mcp_url_breadcrumb_in(
            &agy_data,
            repo.path(),
            HarnessKind::Agy,
            "http://127.0.0.1:9112/mcp",
        );
        crate::permission::write_socket_breadcrumb_in(
            &agy_data,
            repo.path(),
            HarnessKind::Agy,
            Path::new("/tmp/test-cc-perm-agy.sock"),
        );

        // Simulate target repo having CLAUDE.md
        std::fs::write(wt.path().join("CLAUDE.md"), "# Repo Rules\n").unwrap();

        let perms = SkillPermissions::default();
        setup_agy_worktree_config(repo.path(), wt.path(), &perms, "jwt-abc", Some("my-task"))
            .unwrap();

        // Hooks JSON + scripts
        let hooks_raw = std::fs::read_to_string(wt.path().join(".agents/hooks.json")).unwrap();
        let hooks: serde_json::Value = serde_json::from_str(&hooks_raw).unwrap();
        let pre_cmd = hooks["clat-dashboard"]["PreToolUse"][0]["hooks"][0]["command"]
            .as_str()
            .unwrap();
        assert!(pre_cmd.contains("CC_PERM_SOCKET="));
        assert!(pre_cmd.contains("CC_TASK_NAME=my-task"));
        assert!(pre_cmd.contains("./hooks/pre-tool-use.sh"));
        assert!(wt.path().join(".agents/hooks/session-start.sh").is_file());
        assert!(wt.path().join(".agents/hooks/stop.sh").is_file());

        // MCP config with eager tools + JWT
        let mcp_raw = std::fs::read_to_string(wt.path().join(".agents/mcp_config.json")).unwrap();
        let mcp: serde_json::Value = serde_json::from_str(&mcp_raw).unwrap();
        assert_eq!(
            mcp["mcpServers"]["clat"]["serverUrl"],
            "http://127.0.0.1:9112/mcp?token=jwt-abc"
        );
        assert_eq!(
            mcp["mcpServers"]["clat"]["headers"]["Authorization"],
            "Bearer jwt-abc"
        );
        assert_eq!(
            mcp["mcpServers"]["clat"]["tools"]["send_message"]["eager"],
            true
        );

        // Session settings include trustedWorkspaces and non-altscreen
        let settings_raw =
            std::fs::read_to_string(wt.path().join(".agents/session-settings.json")).unwrap();
        let settings: serde_json::Value = serde_json::from_str(&settings_raw).unwrap();
        assert_eq!(settings["altScreenMode"], "never");
        assert_eq!(settings["enableTerminalSandbox"], false);
        assert!(
            settings["trustedWorkspaces"]
                .as_array()
                .unwrap()
                .iter()
                .any(|v| v.as_str() == Some(wt.path().to_str().unwrap()))
        );

        // Policy file
        let policy = AgyPolicy::load(wt.path()).unwrap();
        assert!(policy.allowed_mcp_servers.contains(&"clat".to_string()));
        assert!(policy.allows_command("git status", wt.path()));

        // Custom agent file grants full native toolset (including run_command & edit_file)
        let agent_md = write_agy_agent_file(wt.path(), "clat-task", "Task", "Prompt").unwrap();
        let agent_raw = std::fs::read_to_string(agent_md).unwrap();
        assert!(agent_raw.contains("  - run_command"));
        assert!(agent_raw.contains("  - edit_file"));
        assert!(agent_raw.contains("  - write_file"));
        assert!(agent_raw.contains("  - ask_question"));

        // CLAUDE.md bridge rule
        let rule = std::fs::read_to_string(wt.path().join(".agents/rules/claude-md.md")).unwrap();
        assert!(rule.contains("trigger: always_on"));
        assert!(rule.contains("@[CLAUDE.md](../../CLAUDE.md)"));
    }

    #[test]
    fn reembed_env_updates_agy_hooks_without_stacking() {
        let wt = TempDir::new().unwrap();
        let agents_dir = wt.path().join(".agents");
        std::fs::create_dir_all(&agents_dir).unwrap();
        let mut hooks = agy_hooks_json();
        embed_env_in_agy_hooks(&mut hooks, "/tmp/old.sock", Some("task-a"));
        std::fs::write(
            agents_dir.join("hooks.json"),
            serde_json::to_string_pretty(&hooks).unwrap(),
        )
        .unwrap();

        reembed_env_in_worktrees(
            &[("task-a".to_string(), wt.path().display().to_string())],
            "/tmp/new.sock",
        );

        let updated: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(agents_dir.join("hooks.json")).unwrap())
                .unwrap();
        let cmd = updated["clat-dashboard"]["Stop"][0]["command"]
            .as_str()
            .unwrap();
        assert_eq!(
            cmd,
            "CC_PERM_SOCKET=/tmp/new.sock CC_TASK_NAME=task-a ./hooks/stop.sh"
        );
        // Also upgrades legacy PreToolUse timeout and writes fresh hook scripts
        assert_eq!(
            updated["clat-dashboard"]["PreToolUse"][0]["hooks"][0]["timeout"],
            150
        );
        assert!(agents_dir.join("hooks/pre-tool-use.sh").is_file());
    }

    #[test]
    fn agy_pre_tool_use_script_handles_missing_socket_and_live_socket() {
        use std::io::{Read, Write};
        use std::os::unix::net::UnixListener;
        use std::process::Stdio;

        let dir = TempDir::new().unwrap();
        let hooks_dir = dir.path().join("hooks");
        std::fs::create_dir_all(&hooks_dir).unwrap();
        write_agy_hook_scripts(&hooks_dir).unwrap();
        let pre_script = hooks_dir.join("pre-tool-use.sh");
        let post_script = hooks_dir.join("post-tool-use.sh");

        // 1. Unset CC_PERM_SOCKET → immediate pass-through {"decision":"allow"}
        let mut child = Command::new(&pre_script)
            .env_remove(crate::permission::SOCKET_ENV)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(br#"{"cwd":"/tmp","toolCall":{"id":"c1","name":"run_command"}}"#)
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success());
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            r#"{"decision":"allow"}"#
        );

        // Live-socket tests require `perl` with IO::Socket::UNIX (available on
        // macOS/Linux hosts, absent in the minimal Nix build sandbox).
        let has_perl = Command::new("perl")
            .args(["-MIO::Socket::UNIX", "-e", "1"])
            .output()
            .is_ok_and(|o| o.status.success());
        if !has_perl {
            eprintln!("skipping live-socket hook assertions: perl IO::Socket::UNIX unavailable");
            return;
        }

        // 2. Live socket with leading whitespace JSON → injects fields cleanly and relays response
        let sock_path = dir.path().join("test.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = String::new();
            stream.read_to_string(&mut buf).unwrap();
            stream.write_all(br#"{"decision":"auto_approve"}"#).unwrap();
            buf
        });

        let mut child = Command::new(&pre_script)
            .env(crate::permission::SOCKET_ENV, &sock_path)
            .env(crate::permission::TASK_NAME_ENV, "my-task")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(b"  \n{\"cwd\":\"/wt\",\"toolCall\":{\"id\":\"c1\",\"name\":\"run_command\",\"args\":{\"CommandLine\":\"ls -la\"}}}")
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success());
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            r#"{"decision":"auto_approve"}"#
        );

        let received = server.join().unwrap();
        let event: crate::permission::HookEvent = serde_json::from_str(&received).unwrap();
        match event {
            crate::permission::HookEvent::AgyPreToolUse(req) => {
                assert_eq!(req.tool_call_id.as_deref(), Some("c1"));
                assert_eq!(req.tool_name, "run_command");
                assert_eq!(req.task_name_hint.as_deref(), Some("my-task"));
            }
            _ => panic!("expected AgyPreToolUse, got: {received}"),
        }

        // 3. post-tool-use.sh forwards _tool_call_id
        let sock_path2 = dir.path().join("test2.sock");
        let listener2 = UnixListener::bind(&sock_path2).unwrap();
        let server2 = std::thread::spawn(move || {
            let (mut stream, _) = listener2.accept().unwrap();
            let mut buf = String::new();
            stream.read_to_string(&mut buf).unwrap();
            buf
        });
        let mut child = Command::new(&post_script)
            .env(crate::permission::SOCKET_ENV, &sock_path2)
            .env(crate::permission::TASK_NAME_ENV, "my-task")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(br#"{"cwd":"/wt","toolCall":{"id":"call-99","name":"run_command"}}"#)
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success());
        assert_eq!(String::from_utf8_lossy(&out.stdout), "{}");

        let received2 = server2.join().unwrap();
        let event2: crate::permission::HookEvent = serde_json::from_str(&received2).unwrap();
        assert!(matches!(
            event2,
            crate::permission::HookEvent::Resolved {
                ref cwd,
                ref task_name_hint,
                ref tool_call_id,
            } if cwd == "/wt"
                && task_name_hint.as_deref() == Some("my-task")
                && tool_call_id.as_deref() == Some("call-99")
        ));
    }

    #[test]
    fn agy_is_pane_idle_detects_active_vs_idle() {
        let h = AgyHarness;
        assert!(
            <AgyHarness as Harness<crate::runtime::TmuxRuntime>>::is_pane_idle(
                &h,
                "> Reply with PONG1\n  PONG1\n? for shortcuts   Gemini 4 Hydrogen · low\n"
            )
        );
        assert!(
            !<AgyHarness as Harness<crate::runtime::TmuxRuntime>>::is_pane_idle(
                &h,
                "Running command...\nesc to cancel · Gemini 4 Hydrogen · low\n"
            )
        );
    }
}
