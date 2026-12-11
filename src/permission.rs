use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;

use anyhow::Context;
use serde_json::Value;

/// Identifies which harness hook protocol originated a permission request,
/// so the dashboard serializes the matching response JSON back over the socket.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HookProtocol {
    #[default]
    Claude,
    Agy,
}

pub struct PermissionRequest {
    pub tool_name: String,
    pub tool_input: Option<Value>,
    pub tool_input_summary: String,
    pub cwd: String,
    pub permission_suggestions: Vec<Value>,
    /// Task name hint injected by hook scripts via `CC_TASK_NAME`.
    /// Used as a fallback when CWD-based task resolution fails
    /// (e.g. when the agent cd's outside its worktree).
    pub task_name_hint: Option<String>,
    /// Which hook protocol to use when writing the decision response.
    pub protocol: HookProtocol,
    /// Optional tool call ID (e.g. `agy` `toolCall.id`) used to correlate
    /// `PostToolUse` resolution events with the exact queued permission.
    pub tool_call_id: Option<String>,
}

impl<'de> serde::Deserialize<'de> for PermissionRequest {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(serde::Deserialize)]
        struct Raw {
            tool_name: String,
            tool_input: Option<Value>,
            #[serde(default)]
            cwd: String,
            #[serde(default)]
            permission_suggestions: Vec<Value>,
            #[serde(default, rename = "_task_name")]
            task_name_hint: Option<String>,
        }
        let raw = Raw::deserialize(deserializer)?;
        let tool_input_summary = summarize_tool_input(&raw.tool_name, raw.tool_input.as_ref());
        Ok(PermissionRequest {
            tool_name: raw.tool_name,
            tool_input: raw.tool_input,
            tool_input_summary,
            cwd: raw.cwd,
            permission_suggestions: raw.permission_suggestions,
            task_name_hint: raw.task_name_hint,
            protocol: HookProtocol::Claude,
            tool_call_id: None,
        })
    }
}

/// A parsed hook event arriving over the permission socket.
///
/// Deserialized from the raw JSON sent by Claude Code hooks.
/// The `UnixStream` for responding to permission requests is carried
/// separately through the channel — this enum is pure data.
pub enum HookEvent {
    Permission(PermissionRequest),
    /// `agy` PreToolUse hook event: fires before every tool call and acts as
    /// both active-status signal and blocking permission gate.
    AgyPreToolUse(PermissionRequest),
    /// `agy` SessionStart hook event: reports the harness-generated conversation ID.
    SessionStart {
        cwd: String,
        task_name_hint: Option<String>,
        conversation_id: String,
    },
    /// `agy` PreInvocation hook event: fires before each model call.
    PreInvocation {
        cwd: String,
        task_name_hint: Option<String>,
    },
    Resolved {
        cwd: String,
        task_name_hint: Option<String>,
        tool_call_id: Option<String>,
    },
    Idle {
        cwd: String,
        task_name_hint: Option<String>,
    },
    Active {
        cwd: String,
        task_name_hint: Option<String>,
    },
    PreToolUse {
        cwd: String,
        task_name_hint: Option<String>,
        payload: Value,
    },
    Stop {
        #[allow(dead_code)]
        cwd: String,
        #[allow(dead_code)]
        task_name_hint: Option<String>,
        /// Whether all background tasks are done (`fullyIdle` in `agy`; always `true` for Claude).
        fully_idle: bool,
        #[allow(dead_code)]
        payload: Value,
    },
    UserPromptSubmit {
        #[allow(dead_code)]
        cwd: String,
        #[allow(dead_code)]
        task_name_hint: Option<String>,
        #[allow(dead_code)]
        payload: Value,
    },
    SubagentStop {
        #[allow(dead_code)]
        cwd: String,
        #[allow(dead_code)]
        task_name_hint: Option<String>,
        #[allow(dead_code)]
        payload: Value,
    },
    /// A message sent from the CLI to a project's PM session.
    PmMessage {
        project: String,
        message: String,
    },
    /// A message sent from the CLI (or a PM) to the ExO session.
    ExoMessage {
        message: String,
    },
    /// Catch-all for hook messages we don't recognise.
    #[allow(dead_code)]
    Unknown(Value),
}

impl<'de> serde::Deserialize<'de> for HookEvent {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = Value::deserialize(deserializer)?;

        // Extract optional task name hint from all event types.
        let task_name_hint = value
            .get("_task_name")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());

        let is_agy = value.get("_harness").and_then(|v| v.as_str()) == Some("agy");

        // New-style events use a `_hook` discriminator field injected by the hook script.
        if let Some(hook_type) = value.get("_hook").and_then(|v| v.as_str()) {
            let cwd = value["cwd"].as_str().unwrap_or("").to_string();
            return match hook_type {
                "SessionStart" => {
                    let conversation_id = value
                        .get("conversationId")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    Ok(HookEvent::SessionStart {
                        cwd,
                        task_name_hint,
                        conversation_id,
                    })
                }
                "PreInvocation" => Ok(HookEvent::PreInvocation {
                    cwd,
                    task_name_hint,
                }),
                "PreToolUse" if is_agy => {
                    let tool_call = value.get("toolCall");
                    let tool_call_id = tool_call
                        .and_then(|tc| tc.get("id"))
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        .map(|s| s.to_string());
                    let tool_name = tool_call
                        .and_then(|tc| tc.get("name"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("unknown")
                        .to_string();
                    let tool_input = tool_call.and_then(|tc| tc.get("args")).cloned();
                    let tool_input_summary = summarize_tool_input(&tool_name, tool_input.as_ref());
                    let permission_suggestions =
                        agy_permission_suggestions(&tool_name, tool_input.as_ref());
                    Ok(HookEvent::AgyPreToolUse(PermissionRequest {
                        tool_name,
                        tool_input,
                        tool_input_summary,
                        cwd,
                        permission_suggestions,
                        task_name_hint,
                        protocol: HookProtocol::Agy,
                        tool_call_id,
                    }))
                }
                "PreToolUse" => Ok(HookEvent::PreToolUse {
                    cwd,
                    task_name_hint,
                    payload: value,
                }),
                "Stop" => {
                    let fully_idle = value
                        .get("fullyIdle")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(true);
                    Ok(HookEvent::Stop {
                        cwd,
                        task_name_hint,
                        fully_idle,
                        payload: value,
                    })
                }
                "UserPromptSubmit" => Ok(HookEvent::UserPromptSubmit {
                    cwd,
                    task_name_hint,
                    payload: value,
                }),
                "SubagentStop" => Ok(HookEvent::SubagentStop {
                    cwd,
                    task_name_hint,
                    payload: value,
                }),
                _ => Ok(HookEvent::Unknown(value)),
            };
        }

        // PM message from the CLI
        if value.get("_pm_message").and_then(|v| v.as_bool()) == Some(true) {
            let project = value["project"].as_str().unwrap_or("").to_string();
            let message = value["message"].as_str().unwrap_or("").to_string();
            return Ok(HookEvent::PmMessage { project, message });
        }

        // ExO message from the CLI or a PM
        if value.get("_exo_message").and_then(|v| v.as_bool()) == Some(true) {
            let message = value["message"].as_str().unwrap_or("").to_string();
            return Ok(HookEvent::ExoMessage { message });
        }

        // Legacy events: boolean flag discriminators
        if value.get("_resolved").and_then(|v| v.as_bool()) == Some(true) {
            let cwd = value["cwd"].as_str().unwrap_or("").to_string();
            let tool_call_id = value
                .get("_tool_call_id")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string());
            return Ok(HookEvent::Resolved {
                cwd,
                task_name_hint: task_name_hint.clone(),
                tool_call_id,
            });
        }
        if value.get("_idle").and_then(|v| v.as_bool()) == Some(true) {
            let cwd = value["cwd"].as_str().unwrap_or("").to_string();
            return Ok(HookEvent::Idle {
                cwd,
                task_name_hint: task_name_hint.clone(),
            });
        }
        if value.get("_active").and_then(|v| v.as_bool()) == Some(true) {
            let cwd = value["cwd"].as_str().unwrap_or("").to_string();
            return Ok(HookEvent::Active {
                cwd,
                task_name_hint,
            });
        }
        if value.get("tool_name").is_some() {
            let req: PermissionRequest =
                serde_json::from_value(value).map_err(serde::de::Error::custom)?;
            return Ok(HookEvent::Permission(req));
        }

        Ok(HookEvent::Unknown(value))
    }
}

/// Environment variable that spawned agents read to locate the permission socket.
pub const SOCKET_ENV: &str = "CC_PERM_SOCKET";

/// Environment variable embedded in hook commands so the dashboard can identify
/// the originating task even when the agent's CWD is outside its worktree.
pub const TASK_NAME_ENV: &str = "CC_TASK_NAME";

/// Breadcrumb file written by the dashboard so that CLI-spawned tasks
/// (which don't inherit the TUI's env) can discover the active socket.
const SOCKET_BREADCRUMB: &str = ".claude/perm-socket";

/// Per-instance socket breadcrumb inside `data_dir`.
const DATA_SOCKET_BREADCRUMB: &str = "perm-socket";

/// Write the active socket path to the instance's `data_dir` (and to
/// `.claude/perm-socket` for Claude backwards compatibility).
pub fn write_socket_breadcrumb_in(
    data_dir: &std::path::Path,
    project_root: &std::path::Path,
    harness: crate::harness::HarnessKind,
    sock: &std::path::Path,
) {
    let _ = std::fs::create_dir_all(data_dir);
    let _ = std::fs::write(
        data_dir.join(DATA_SOCKET_BREADCRUMB),
        sock.display().to_string(),
    );
    if harness == crate::harness::HarnessKind::Claude {
        let _ = std::fs::write(
            project_root.join(SOCKET_BREADCRUMB),
            sock.display().to_string(),
        );
    }
}

/// Remove the socket breadcrumb on shutdown.
pub fn remove_socket_breadcrumb_in(
    data_dir: &std::path::Path,
    project_root: &std::path::Path,
    harness: crate::harness::HarnessKind,
) {
    let _ = std::fs::remove_file(data_dir.join(DATA_SOCKET_BREADCRUMB));
    if harness == crate::harness::HarnessKind::Claude {
        let _ = std::fs::remove_file(project_root.join(SOCKET_BREADCRUMB));
    }
}

/// Read the socket path from env, instance `data_dir`, or (for Claude) `.claude/perm-socket`.
pub fn read_socket_breadcrumb_in(
    data_dir: &std::path::Path,
    project_root: &std::path::Path,
    harness: crate::harness::HarnessKind,
) -> Option<String> {
    if let Ok(sock) = std::env::var(SOCKET_ENV)
        && !sock.trim().is_empty()
    {
        return Some(sock);
    }
    if let Ok(s) = std::fs::read_to_string(data_dir.join(DATA_SOCKET_BREADCRUMB)) {
        let trimmed = s.trim().to_string();
        if !trimmed.is_empty() {
            return Some(trimmed);
        }
    }
    if harness == crate::harness::HarnessKind::Claude {
        return read_socket_breadcrumb(project_root);
    }
    None
}

/// Read the socket path from the legacy Claude breadcrumb file.
pub fn read_socket_breadcrumb(project_root: &std::path::Path) -> Option<String> {
    std::fs::read_to_string(project_root.join(SOCKET_BREADCRUMB))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Breadcrumb file written by the dashboard so that CLI-spawned tasks
/// inherit `--dangerously-skip-permissions` without the user re-passing the flag.
const SKIP_PERMS_BREADCRUMB: &str = ".claude/skip-permissions";
const DATA_SKIP_PERMS_BREADCRUMB: &str = "skip-permissions";

/// Write the skip-permissions breadcrumb when the dashboard starts with the flag.
pub fn write_skip_permissions_breadcrumb_in(
    data_dir: &std::path::Path,
    project_root: &std::path::Path,
    harness: crate::harness::HarnessKind,
) {
    let _ = std::fs::create_dir_all(data_dir);
    let _ = std::fs::write(data_dir.join(DATA_SKIP_PERMS_BREADCRUMB), "1");
    if harness == crate::harness::HarnessKind::Claude {
        let _ = std::fs::write(project_root.join(SKIP_PERMS_BREADCRUMB), "1");
    }
}

/// Remove the skip-permissions breadcrumb on shutdown.
pub fn remove_skip_permissions_breadcrumb_in(
    data_dir: &std::path::Path,
    project_root: &std::path::Path,
    harness: crate::harness::HarnessKind,
) {
    let _ = std::fs::remove_file(data_dir.join(DATA_SKIP_PERMS_BREADCRUMB));
    if harness == crate::harness::HarnessKind::Claude {
        let _ = std::fs::remove_file(project_root.join(SKIP_PERMS_BREADCRUMB));
    }
}

/// Check whether the instance's dashboard was started with `--dangerously-skip-permissions`.
pub fn read_skip_permissions_breadcrumb_in(
    data_dir: &std::path::Path,
    project_root: &std::path::Path,
    harness: crate::harness::HarnessKind,
) -> bool {
    if data_dir.join(DATA_SKIP_PERMS_BREADCRUMB).exists() {
        return true;
    }
    harness == crate::harness::HarnessKind::Claude
        && project_root.join(SKIP_PERMS_BREADCRUMB).exists()
}

/// Stable socket path for a dashboard instance, isolated per harness so Claude
/// and `agy` dashboards can run side-by-side without unlinking each other.
pub fn session_socket_path_for(harness: crate::harness::HarnessKind) -> PathBuf {
    match harness {
        crate::harness::HarnessKind::Claude => PathBuf::from("/tmp/cc-permissions.sock"),
        crate::harness::HarnessKind::Agy => PathBuf::from("/tmp/cc-permissions-agy.sock"),
    }
}

/// Per-instance socket path scoped to `data_dir` for `agy`, so dashboards in
/// different repositories/data directories never share a global socket or
/// hijack hooks from unrelated sessions.
///
/// Uses a deterministic 64-bit FNV-1a hash of the canonical `data_dir` path to
/// keep the Unix socket path short (well below macOS's 104-byte `sun_path` limit).
/// For Claude, preserves the legacy `/tmp/cc-permissions.sock` path.
pub fn session_socket_path_in(
    data_dir: &std::path::Path,
    harness: crate::harness::HarnessKind,
) -> PathBuf {
    match harness {
        crate::harness::HarnessKind::Claude => session_socket_path_for(harness),
        crate::harness::HarnessKind::Agy => {
            let canonical =
                std::fs::canonicalize(data_dir).unwrap_or_else(|_| data_dir.to_path_buf());
            let hash = fnv1a_64(canonical.to_string_lossy().as_bytes());
            PathBuf::from(format!("/tmp/cc-permissions-agy-{hash:016x}.sock"))
        }
    }
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

/// Default Claude socket path (preserved for legacy fallback).
pub fn session_socket_path() -> PathBuf {
    session_socket_path_for(crate::harness::HarnessKind::Claude)
}

pub fn make_response_json(
    allow: bool,
    message: Option<&str>,
    updated_permissions: Option<&[Value]>,
) -> String {
    make_response_json_for(HookProtocol::Claude, allow, message, updated_permissions)
}

/// Format a permission decision response matching the originating harness's hook schema.
///
/// - `Claude` (`PermissionRequest`): `{"hookSpecificOutput":{"hookEventName":"PermissionRequest","decision":{...}}}`
/// - `Agy` (`PreToolUse`, strict protojson): `{"decision":"auto_approve"|"deny","reason":...,"permissionOverrides":...}`
pub fn make_response_json_for(
    protocol: HookProtocol,
    allow: bool,
    message: Option<&str>,
    updated_permissions: Option<&[Value]>,
) -> String {
    match protocol {
        HookProtocol::Claude => {
            let behavior = if allow { "allow" } else { "deny" };
            let mut decision = serde_json::json!({ "behavior": behavior });
            if let Some(msg) = message {
                decision["message"] = Value::String(msg.to_string());
            }
            if allow
                && let Some(perms) = updated_permissions
                && !perms.is_empty()
            {
                decision["updatedPermissions"] = Value::Array(perms.to_vec());
            }
            serde_json::json!({
                "hookSpecificOutput": {
                    "hookEventName": "PermissionRequest",
                    "decision": decision
                }
            })
            .to_string()
        }
        HookProtocol::Agy => {
            let mut obj = serde_json::Map::new();
            obj.insert(
                "decision".to_string(),
                Value::String(if allow { "auto_approve" } else { "deny" }.to_string()),
            );
            if let Some(msg) = message {
                obj.insert("reason".to_string(), Value::String(msg.to_string()));
            }
            if allow && let Some(perms) = updated_permissions {
                let overrides: Vec<Value> = perms
                    .iter()
                    .filter_map(|v| v.as_str().map(|s| Value::String(s.to_string())))
                    .collect();
                if !overrides.is_empty() {
                    obj.insert("permissionOverrides".to_string(), Value::Array(overrides));
                }
            }
            Value::Object(obj).to_string()
        }
    }
}

/// Format a pass-through response that defers the permission decision to the
/// harness's native permission engine (e.g. `agy`'s `.agents/session-settings.json`
/// and interactive in-pane prompt).
///
/// - `Agy`: `{"decision":"allow"}` — allows `PreToolUse` to finish without
///   auto-approving or denying so `agy` evaluates its own permission engine.
/// - `Claude`: empty string — dropping the stream lets Claude fall through.
pub fn make_passthrough_response_json(protocol: HookProtocol) -> &'static str {
    match protocol {
        HookProtocol::Agy => r#"{"decision":"allow"}"#,
        HookProtocol::Claude => "",
    }
}

/// Format a response answering an `AskUserQuestion` / `ask_question` prompt.
pub fn make_askuser_response_json(protocol: HookProtocol, answer: &str) -> String {
    match protocol {
        HookProtocol::Claude => make_response_json_for(protocol, true, Some(answer), None),
        HookProtocol::Agy => {
            let reason = format!(
                "The user answered your question via the Command Center dashboard: \"{answer}\". \
                 Treat this as the user's answer and proceed without re-asking."
            );
            make_response_json_for(protocol, false, Some(&reason), None)
        }
    }
}

/// Derive a synthetic `permissionOverrides` rule string for an `agy` tool call,
/// used when the operator presses Trust (`Ctrl+T`) or Telegram "Trust".
pub fn agy_trust_key(tool_name: &str, tool_input: Option<&Value>) -> String {
    match tool_name {
        "run_command" => {
            let cmd = tool_input
                .and_then(|v| v.get("CommandLine"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            let prefix = command_trust_prefix(cmd);
            if prefix.is_empty() {
                "command(*)".to_string()
            } else {
                format!("command({prefix})")
            }
        }
        "call_mcp_tool" => {
            let server = tool_input
                .and_then(|v| v.get("ServerName"))
                .and_then(|v| v.as_str())
                .unwrap_or("*");
            let tool = tool_input
                .and_then(|v| v.get("ToolName"))
                .and_then(|v| v.as_str())
                .unwrap_or("*");
            format!("mcp({server}/{tool})")
        }
        name if name.starts_with("mcp_") => {
            // Eager MCP tool: mcp_<server>_<tool>
            format!("tool:{name}")
        }
        "read_url_content" => {
            let url = tool_input
                .and_then(|v| v.get("Url").or_else(|| v.get("url")))
                .and_then(|v| v.as_str())
                .unwrap_or("*");
            if let Some(host) = extract_url_host(url) {
                format!("read_url({host})")
            } else {
                "read_url(*)".to_string()
            }
        }
        other => format!("tool:{other}"),
    }
}

fn agy_permission_suggestions(tool_name: &str, tool_input: Option<&Value>) -> Vec<Value> {
    let key = agy_trust_key(tool_name, tool_input);
    // Only valid agy permission resource strings go into permissionOverrides.
    if key.starts_with("command(")
        || key.starts_with("mcp(")
        || key.starts_with("read_url(")
        || key.starts_with("read_file(")
        || key.starts_with("write_file(")
    {
        vec![Value::String(key)]
    } else {
        vec![]
    }
}

fn command_trust_prefix(cmd: &str) -> String {
    let mut parts = cmd.split_whitespace();
    let Some(first) = parts.next() else {
        return String::new();
    };
    match parts.next() {
        Some(second) if !second.starts_with('-') && !second.contains('/') => {
            format!("{first} {second}")
        }
        _ => first.to_string(),
    }
}

fn extract_url_host(url: &str) -> Option<&str> {
    let after_scheme = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))?;
    let host_port = after_scheme.split('/').next()?;
    let host = host_port.split(':').next()?;
    if host.is_empty() { None } else { Some(host) }
}

pub fn parse_request_json(json: &str) -> Option<PermissionRequest> {
    serde_json::from_str(json).ok()
}

pub fn gate_request() -> anyhow::Result<()> {
    let mut input = String::new();
    std::io::stdin()
        .read_to_string(&mut input)
        .context("failed to read request from stdin")?;

    let sock = std::env::var(SOCKET_ENV)
        .map(PathBuf::from)
        .unwrap_or_else(|_| session_socket_path());
    match UnixStream::connect(&sock) {
        Ok(mut stream) => {
            stream
                .write_all(input.as_bytes())
                .context("failed to write to socket")?;
            stream
                .shutdown(std::net::Shutdown::Write)
                .context("failed to shutdown write")?;
            let mut response = String::new();
            stream
                .read_to_string(&mut response)
                .context("failed to read response from socket")?;
            print!("{response}");
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => {
            let _ = std::fs::remove_file(&sock);
            popup_fallback(&input)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => popup_fallback(&input),
        Err(e) => Err(e).context("failed to connect to permission socket"),
    }
}

/// Send a message to a project's PM session via the instance's dashboard socket.
pub fn send_pm_message(
    data_dir: &std::path::Path,
    project_root: &std::path::Path,
    harness: crate::harness::HarnessKind,
    project: &str,
    message: &str,
) -> anyhow::Result<()> {
    let sock = read_socket_breadcrumb_in(data_dir, project_root, harness)
        .map(PathBuf::from)
        .unwrap_or_else(|| session_socket_path_in(data_dir, harness));

    let payload = serde_json::json!({
        "_pm_message": true,
        "project": project,
        "message": message,
    });

    let mut stream = UnixStream::connect(&sock).context("dashboard is not running")?;
    stream
        .write_all(payload.to_string().as_bytes())
        .context("failed to write to socket")?;
    stream
        .shutdown(std::net::Shutdown::Write)
        .context("failed to shutdown write")?;
    let mut response = String::new();
    stream
        .read_to_string(&mut response)
        .context("failed to read response from socket")?;

    // Check for error response
    if let Ok(val) = serde_json::from_str::<serde_json::Value>(&response)
        && let Some(err) = val.get("error").and_then(|v| v.as_str())
    {
        anyhow::bail!("{err}");
    }

    Ok(())
}

/// Send a message to the ExO session via the instance's dashboard socket.
pub fn send_exo_message(
    data_dir: &std::path::Path,
    project_root: &std::path::Path,
    harness: crate::harness::HarnessKind,
    message: &str,
) -> anyhow::Result<()> {
    let sock = read_socket_breadcrumb_in(data_dir, project_root, harness)
        .map(PathBuf::from)
        .unwrap_or_else(|| session_socket_path_in(data_dir, harness));

    let payload = serde_json::json!({
        "_exo_message": true,
        "message": message,
    });

    let mut stream = UnixStream::connect(&sock).context("dashboard is not running")?;
    stream
        .write_all(payload.to_string().as_bytes())
        .context("failed to write to socket")?;
    stream
        .shutdown(std::net::Shutdown::Write)
        .context("failed to shutdown write")?;
    let mut response = String::new();
    stream
        .read_to_string(&mut response)
        .context("failed to read response from socket")?;

    if let Ok(val) = serde_json::from_str::<serde_json::Value>(&response)
        && let Some(err) = val.get("error").and_then(|v| v.as_str())
    {
        anyhow::bail!("{err}");
    }

    Ok(())
}

fn popup_fallback(request_json: &str) -> anyhow::Result<()> {
    let Some(req) = parse_request_json(request_json) else {
        print!(
            "{}",
            make_response_json(false, Some("Invalid request JSON"), None)
        );
        return Ok(());
    };

    // Check if tmux is available
    let in_tmux = std::env::var("TMUX").is_ok();
    if !in_tmux {
        print!(
            "{}",
            make_response_json(false, Some("No approval UI available"), None)
        );
        return Ok(());
    }

    let exe = std::env::current_exe().context("failed to resolve current executable")?;
    let resp_file = std::env::temp_dir().join(format!("cc-perm-{}.resp", std::process::id()));

    let popup_cmd = format!(
        "{} agent permission-prompt --tool {} --input {} --response-file {}",
        shell_escape::unix::escape(exe.display().to_string().into()),
        shell_escape::unix::escape(req.tool_name.clone().into()),
        shell_escape::unix::escape(req.tool_input_summary.clone().into()),
        shell_escape::unix::escape(resp_file.display().to_string().into()),
    );

    let status = std::process::Command::new("tmux")
        .args(["display-popup", "-E", "-w", "70", "-h", "8", &popup_cmd])
        .status()
        .context("failed to run tmux display-popup")?;

    if status.success()
        && let Ok(response) = std::fs::read_to_string(&resp_file)
    {
        print!("{response}");
        let _ = std::fs::remove_file(&resp_file);
        return Ok(());
    }

    // Popup dismissed or failed — deny
    let _ = std::fs::remove_file(&resp_file);
    print!(
        "{}",
        make_response_json(false, Some("Popup dismissed or unavailable"), None)
    );
    Ok(())
}

pub fn prompt_request(tool: &str, input_summary: &str, response_file: &str) -> anyhow::Result<()> {
    use crossterm::event::{self, Event, KeyCode, KeyEventKind};

    crossterm::terminal::enable_raw_mode().context("failed to enable raw mode")?;

    // Print prompt info
    let mut stdout = std::io::stdout();
    write!(stdout, "\r\n  Tool:  {tool}\r\n")?;
    write!(stdout, "  Input: {input_summary}\r\n\r\n")?;
    write!(stdout, "  [y] approve   [n] deny\r\n")?;
    stdout.flush()?;

    let allow = loop {
        if event::poll(std::time::Duration::from_secs(300))? {
            if let Event::Key(key) = event::read()? {
                if key.kind != KeyEventKind::Press {
                    continue;
                }
                match key.code {
                    KeyCode::Char('y') | KeyCode::Char('Y') => break true,
                    KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => break false,
                    _ => {}
                }
            }
        } else {
            break false; // timeout
        }
    };

    crossterm::terminal::disable_raw_mode().context("failed to disable raw mode")?;

    let response = make_response_json(allow, None, None);
    std::fs::write(response_file, &response)
        .with_context(|| format!("failed to write response to {response_file}"))?;

    Ok(())
}

/// Extract the target path from a file-targeting tool_input.
///
/// Supports both Claude Code and `agy` tool names/parameter keys:
/// - Claude: `Read`/`Edit`/`Write` (`file_path`), `Grep`/`Glob` (`path`)
/// - Agy: `read_file`/`edit_file`/`write_file` (`Path`), legacy `view_file`/`write_to_file`/
///   `replace_file_content`/`multi_replace_file_content`/`sed_file` (`AbsolutePath`/`TargetFile`/`Path`),
///   `list_dir`/`find_by_name`/`grep_search` (`DirectoryPath`/`SearchDirectory`/`SearchPath`).
pub fn worktree_scope_target(tool_name: &str, tool_input: &Value) -> Option<String> {
    let keys: &[&str] = match tool_name {
        "Read" | "Edit" | "Write" => &["file_path"],
        "Grep" | "Glob" => &["path"],
        "read_file" | "edit_file" | "write_file" => &["Path", "path"],
        "view_file" => &["AbsolutePath", "Path"],
        "write_to_file" | "replace_file_content" | "multi_replace_file_content" | "sed_file" => {
            &["TargetFile", "Path"]
        }
        "list_dir" => &["DirectoryPath", "Path"],
        "find_by_name" => &["SearchDirectory", "Path"],
        "grep_search" => &["SearchPath", "Path"],
        _ => return None,
    };
    for key in keys {
        if let Some(s) = tool_input.get(*key).and_then(|v| v.as_str()) {
            return Some(s.to_string());
        }
    }
    None
}

/// Check whether `target` is outside the worktree rooted at `cwd`.
///
/// Relative `target` paths are resolved relative to `cwd` (not the dashboard
/// process's working directory). Both paths are canonicalized to handle
/// symlinks, walking up to the closest existing ancestor for non-existent
/// targets while normalizing `.` and `..` components.
pub fn is_outside_worktree(cwd: &str, target: &str) -> bool {
    use std::path::Path;

    let worktree = std::fs::canonicalize(cwd).unwrap_or_else(|_| PathBuf::from(cwd));
    let target_path = Path::new(target);
    let joined = if target_path.is_relative() {
        worktree.join(target_path)
    } else {
        target_path.to_path_buf()
    };
    let resolved = resolve_best_effort(&joined);

    !resolved.starts_with(&worktree)
}

/// Canonicalize as much of a path as possible.
///
/// If the full path doesn't exist (common for Write targets), walk up
/// until we find an ancestor that does exist, canonicalize it, then
/// re-append the remaining components (normalizing `.` and `..`).
fn resolve_best_effort(path: &std::path::Path) -> PathBuf {
    if let Ok(canon) = std::fs::canonicalize(path) {
        return canon;
    }

    // Collect trailing components that don't exist yet.
    let mut tail = Vec::new();
    let mut ancestor = path.to_path_buf();
    while !ancestor.exists() {
        match ancestor.file_name() {
            Some(name) => {
                tail.push(name.to_os_string());
                ancestor.pop();
            }
            None => {
                // Handle trailing `..` / `.` where file_name() returns None.
                if ancestor.ends_with("..") {
                    tail.push(std::ffi::OsString::from(".."));
                    ancestor.pop();
                } else if ancestor.ends_with(".") {
                    ancestor.pop();
                } else {
                    return path.to_path_buf(); // bail — can't walk further
                }
            }
        }
    }

    let mut resolved = std::fs::canonicalize(&ancestor).unwrap_or(ancestor);
    for component in tail.into_iter().rev() {
        if component == ".." {
            resolved.pop();
        } else if component != "." {
            resolved.push(component);
        }
    }
    resolved
}

fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        s.to_string()
    } else {
        format!("{}...", &s[..max])
    }
}

pub(crate) fn summarize_tool_input(tool_name: &str, input: Option<&Value>) -> String {
    let Some(input) = input else {
        return String::new();
    };

    let str_field = |key: &str| {
        input
            .get(key)
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string()
    };

    match tool_name {
        "Bash" => str_field("command"),
        "run_command" => str_field("CommandLine"),
        "Edit" | "Write" | "Read" => str_field("file_path"),
        "read_file" | "edit_file" | "write_file" => str_field("Path"),
        "view_file" => {
            let p = str_field("AbsolutePath");
            if p.is_empty() { str_field("Path") } else { p }
        }
        "write_to_file" | "replace_file_content" | "multi_replace_file_content" | "sed_file" => {
            let p = str_field("TargetFile");
            if p.is_empty() { str_field("Path") } else { p }
        }
        "NotebookEdit" => str_field("notebook_path"),
        "WebSearch" | "search_web" => str_field("query"),
        "WebFetch" => str_field("url"),
        "read_url_content" => {
            let u = str_field("Url");
            if u.is_empty() { str_field("url") } else { u }
        }
        "Glob" => str_field("pattern"),
        "Grep" => {
            let pattern = str_field("pattern");
            let path = str_field("path");
            if path.is_empty() {
                pattern
            } else {
                format!("{pattern} in {path}")
            }
        }
        "call_mcp_tool" => {
            let server = str_field("ServerName");
            let tool = str_field("ToolName");
            if server.is_empty() {
                tool
            } else {
                format!("{server}/{tool}")
            }
        }
        "ask_question" => input
            .get("questions")
            .and_then(|q| q.as_array())
            .and_then(|arr| arr.first())
            .and_then(|first| first.get("question"))
            .and_then(|v| v.as_str())
            .map(|s| truncate(s, 100))
            .unwrap_or_default(),
        "Agent" => truncate(&str_field("prompt"), 100),
        "invoke_subagent" => {
            let role = str_field("Role");
            let prompt = truncate(&str_field("Prompt"), 80);
            if role.is_empty() {
                prompt
            } else {
                format!("{role}: {prompt}")
            }
        }
        _ => {
            // Show the first string value found so there's always *something*
            if let Some(obj) = input.as_object() {
                for val in obj.values() {
                    if let Some(s) = val.as_str() {
                        return truncate(s, 100);
                    }
                }
            }
            String::new()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn summarize_bash_command() {
        let input = serde_json::json!({"command": "ls -la"});
        assert_eq!(summarize_tool_input("Bash", Some(&input)), "ls -la");
    }

    #[test]
    fn summarize_file_tools() {
        let input = serde_json::json!({"file_path": "/tmp/foo.rs"});
        assert_eq!(summarize_tool_input("Edit", Some(&input)), "/tmp/foo.rs");
        assert_eq!(summarize_tool_input("Write", Some(&input)), "/tmp/foo.rs");
        assert_eq!(summarize_tool_input("Read", Some(&input)), "/tmp/foo.rs");
    }

    #[test]
    fn summarize_web_search() {
        let input = serde_json::json!({"query": "rust async patterns"});
        assert_eq!(
            summarize_tool_input("WebSearch", Some(&input)),
            "rust async patterns"
        );
    }

    #[test]
    fn summarize_web_fetch() {
        let input = serde_json::json!({"url": "https://example.com/docs", "prompt": "summarize"});
        assert_eq!(
            summarize_tool_input("WebFetch", Some(&input)),
            "https://example.com/docs"
        );
    }

    #[test]
    fn summarize_grep_pattern_only() {
        let input = serde_json::json!({"pattern": "fn main"});
        assert_eq!(summarize_tool_input("Grep", Some(&input)), "fn main");
    }

    #[test]
    fn summarize_grep_with_path() {
        let input = serde_json::json!({"pattern": "fn main", "path": "src/"});
        assert_eq!(
            summarize_tool_input("Grep", Some(&input)),
            "fn main in src/"
        );
    }

    #[test]
    fn summarize_glob() {
        let input = serde_json::json!({"pattern": "**/*.rs"});
        assert_eq!(summarize_tool_input("Glob", Some(&input)), "**/*.rs");
    }

    #[test]
    fn summarize_notebook_edit() {
        let input = serde_json::json!({"notebook_path": "/tmp/analysis.ipynb", "new_source": "x"});
        assert_eq!(
            summarize_tool_input("NotebookEdit", Some(&input)),
            "/tmp/analysis.ipynb"
        );
    }

    #[test]
    fn summarize_agent_truncates() {
        let long_prompt = "a".repeat(150);
        let input = serde_json::json!({"prompt": long_prompt});
        let result = summarize_tool_input("Agent", Some(&input));
        assert_eq!(result.len(), 103); // 100 chars + "..."
        assert!(result.ends_with("..."));
    }

    #[test]
    fn summarize_agent_short_prompt() {
        let input = serde_json::json!({"prompt": "investigate the bug"});
        assert_eq!(
            summarize_tool_input("Agent", Some(&input)),
            "investigate the bug"
        );
    }

    #[test]
    fn summarize_unknown_tool_uses_first_string() {
        let input = serde_json::json!({"something": "useful context"});
        assert_eq!(
            summarize_tool_input("CustomTool", Some(&input)),
            "useful context"
        );
    }

    #[test]
    fn summarize_unknown_tool_truncates() {
        let long_val = "x".repeat(150);
        let input = serde_json::json!({"key": long_val});
        let result = summarize_tool_input("CustomTool", Some(&input));
        assert_eq!(result.len(), 103);
        assert!(result.ends_with("..."));
    }

    #[test]
    fn summarize_unknown_tool_no_strings() {
        let input = serde_json::json!({"count": 42, "flag": true});
        assert_eq!(summarize_tool_input("CustomTool", Some(&input)), "");
    }

    #[test]
    fn summarize_none_input() {
        assert_eq!(summarize_tool_input("Bash", None), "");
    }

    #[test]
    fn make_response_json_allow() {
        let json = make_response_json(true, None, None);
        let parsed: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(
            parsed["hookSpecificOutput"]["decision"]["behavior"]
                .as_str()
                .unwrap(),
            "allow"
        );
        assert!(parsed["hookSpecificOutput"]["decision"]["message"].is_null());
        assert!(parsed["hookSpecificOutput"]["decision"]["updatedPermissions"].is_null());
    }

    #[test]
    fn make_response_json_allow_with_updated_permissions() {
        let perms = vec![serde_json::json!({"type": "toolAlwaysAllow", "tool": "Bash"})];
        let json = make_response_json(true, None, Some(&perms));
        let parsed: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(
            parsed["hookSpecificOutput"]["decision"]["behavior"]
                .as_str()
                .unwrap(),
            "allow"
        );
        let updated = parsed["hookSpecificOutput"]["decision"]["updatedPermissions"]
            .as_array()
            .unwrap();
        assert_eq!(updated.len(), 1);
        assert_eq!(updated[0]["type"].as_str().unwrap(), "toolAlwaysAllow");
        assert_eq!(updated[0]["tool"].as_str().unwrap(), "Bash");
    }

    #[test]
    fn make_response_json_deny_ignores_permissions() {
        let perms = vec![serde_json::json!({"type": "toolAlwaysAllow", "tool": "Bash"})];
        let json = make_response_json(false, None, Some(&perms));
        let parsed: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(
            parsed["hookSpecificOutput"]["decision"]["behavior"]
                .as_str()
                .unwrap(),
            "deny"
        );
        assert!(parsed["hookSpecificOutput"]["decision"]["updatedPermissions"].is_null());
    }

    #[test]
    fn make_response_json_deny_with_message() {
        let json = make_response_json(false, Some("Timed out"), None);
        let parsed: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(
            parsed["hookSpecificOutput"]["decision"]["behavior"]
                .as_str()
                .unwrap(),
            "deny"
        );
        assert_eq!(
            parsed["hookSpecificOutput"]["decision"]["message"]
                .as_str()
                .unwrap(),
            "Timed out"
        );
    }

    #[test]
    fn parse_request_json_valid() {
        let json = r#"{"tool_name":"Bash","tool_input":{"command":"ls -la"},"cwd":"/home/user"}"#;
        let req = parse_request_json(json).unwrap();
        assert_eq!(req.tool_name, "Bash");
        assert_eq!(req.tool_input_summary, "ls -la");
        assert_eq!(req.cwd, "/home/user");
        assert!(req.permission_suggestions.is_empty());
    }

    #[test]
    fn parse_request_json_with_suggestions() {
        let json = r#"{"tool_name":"Bash","tool_input":{"command":"ls"},"cwd":"/tmp","permission_suggestions":[{"type":"toolAlwaysAllow","tool":"Bash"}]}"#;
        let req = parse_request_json(json).unwrap();
        assert_eq!(req.tool_name, "Bash");
        assert_eq!(req.permission_suggestions.len(), 1);
        assert_eq!(
            req.permission_suggestions[0]["type"].as_str().unwrap(),
            "toolAlwaysAllow"
        );
    }

    #[test]
    fn parse_request_json_invalid() {
        assert!(parse_request_json("not json {{{").is_none());
    }

    // -- HookEvent deserialization tests --

    fn deser(json: &str) -> HookEvent {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn hook_event_resolved() {
        let json = r#"{"_resolved": true, "cwd": "/home/user/project"}"#;
        assert!(
            matches!(deser(json), HookEvent::Resolved { cwd, .. } if cwd == "/home/user/project")
        );
    }

    #[test]
    fn hook_event_resolved_false_is_unknown() {
        let json = r#"{"_resolved": false, "cwd": "/home/user/project"}"#;
        assert!(matches!(deser(json), HookEvent::Unknown(_)));
    }

    #[test]
    fn hook_event_resolved_missing_cwd_defaults_empty() {
        let json = r#"{"_resolved": true}"#;
        assert!(matches!(deser(json), HookEvent::Resolved { cwd, .. } if cwd.is_empty()));
    }

    #[test]
    fn hook_event_active() {
        let json = r#"{"_active": true, "cwd": "/workspace"}"#;
        assert!(matches!(deser(json), HookEvent::Active { cwd, .. } if cwd == "/workspace"));
    }

    #[test]
    fn hook_event_active_false_is_unknown() {
        let json = r#"{"_active": false, "cwd": "/workspace"}"#;
        assert!(matches!(deser(json), HookEvent::Unknown(_)));
    }

    #[test]
    fn hook_event_idle() {
        let json = r#"{"_idle": true, "cwd": "/workspace"}"#;
        assert!(matches!(deser(json), HookEvent::Idle { cwd, .. } if cwd == "/workspace"));
    }

    #[test]
    fn hook_event_idle_false_is_unknown() {
        let json = r#"{"_idle": false, "cwd": "/workspace"}"#;
        assert!(matches!(deser(json), HookEvent::Unknown(_)));
    }

    #[test]
    fn hook_event_permission() {
        let json = r#"{"tool_name":"Bash","tool_input":{"command":"ls"},"cwd":"/tmp"}"#;
        let event = deser(json);
        match event {
            HookEvent::Permission(req) => {
                assert_eq!(req.tool_name, "Bash");
                assert_eq!(req.tool_input_summary, "ls");
                assert_eq!(req.cwd, "/tmp");
            }
            _ => panic!("expected Permission variant"),
        }
    }

    #[test]
    fn hook_event_unknown_for_unrecognised() {
        let json = r#"{"some_other_key": "value"}"#;
        assert!(matches!(deser(json), HookEvent::Unknown(_)));
    }

    #[test]
    fn hook_event_invalid_json_is_err() {
        assert!(serde_json::from_str::<HookEvent>("not json").is_err());
    }

    #[test]
    fn hook_event_pre_tool_use() {
        let json = r#"{"_hook":"PreToolUse","cwd":"/workspace","tool_name":"Bash"}"#;
        let event = deser(json);
        assert!(matches!(&event, HookEvent::PreToolUse { cwd, .. } if cwd == "/workspace"));
    }

    #[test]
    fn hook_event_stop() {
        let json = r#"{"_hook":"Stop","cwd":"/workspace"}"#;
        assert!(matches!(deser(json), HookEvent::Stop { cwd, .. } if cwd == "/workspace"));
    }

    #[test]
    fn hook_event_user_prompt_submit() {
        let json = r#"{"_hook":"UserPromptSubmit","cwd":"/workspace"}"#;
        assert!(
            matches!(deser(json), HookEvent::UserPromptSubmit { cwd, .. } if cwd == "/workspace")
        );
    }

    #[test]
    fn hook_event_subagent_stop() {
        let json = r#"{"_hook":"SubagentStop","cwd":"/workspace"}"#;
        assert!(matches!(deser(json), HookEvent::SubagentStop { cwd, .. } if cwd == "/workspace"));
    }

    #[test]
    fn hook_event_unknown_hook_type() {
        let json = r#"{"_hook":"FutureEvent","cwd":"/workspace"}"#;
        assert!(matches!(deser(json), HookEvent::Unknown(_)));
    }

    #[test]
    fn hook_event_pm_message() {
        let json = r#"{"_pm_message": true, "project": "lana", "message": "hello PM"}"#;
        let event = deser(json);
        match event {
            HookEvent::PmMessage { project, message } => {
                assert_eq!(project, "lana");
                assert_eq!(message, "hello PM");
            }
            _ => panic!("expected PmMessage variant"),
        }
    }

    #[test]
    fn hook_event_pm_message_false_is_unknown() {
        let json = r#"{"_pm_message": false, "project": "lana", "message": "hello"}"#;
        assert!(matches!(deser(json), HookEvent::Unknown(_)));
    }

    #[test]
    fn hook_event_exo_message() {
        let json = r#"{"_exo_message": true, "message": "hello ExO"}"#;
        let event = deser(json);
        match event {
            HookEvent::ExoMessage { message } => {
                assert_eq!(message, "hello ExO");
            }
            _ => panic!("expected ExoMessage variant"),
        }
    }

    #[test]
    fn hook_event_exo_message_false_is_unknown() {
        let json = r#"{"_exo_message": false, "message": "hello"}"#;
        assert!(matches!(deser(json), HookEvent::Unknown(_)));
    }

    #[test]
    fn hook_event_new_style_missing_cwd() {
        let json = r#"{"_hook":"Stop"}"#;
        assert!(matches!(deser(json), HookEvent::Stop { cwd, .. } if cwd.is_empty()));
    }

    #[test]
    fn hook_event_task_name_hint_extracted() {
        let json = r#"{"_idle": true, "cwd": "/workspace", "_task_name": "my-research-task"}"#;
        match deser(json) {
            HookEvent::Idle {
                cwd,
                task_name_hint,
            } => {
                assert_eq!(cwd, "/workspace");
                assert_eq!(task_name_hint.as_deref(), Some("my-research-task"));
            }
            _ => panic!("expected Idle variant"),
        }
    }

    #[test]
    fn hook_event_task_name_hint_in_permission() {
        let json = r#"{"tool_name":"Bash","tool_input":{"command":"ls"},"cwd":"/tmp","_task_name":"scratch-task"}"#;
        match deser(json) {
            HookEvent::Permission(req) => {
                assert_eq!(req.task_name_hint.as_deref(), Some("scratch-task"));
            }
            _ => panic!("expected Permission variant"),
        }
    }

    #[test]
    fn hook_event_task_name_hint_in_new_style() {
        let json = r#"{"_hook":"PreToolUse","cwd":"/workspace","tool_name":"Bash","_task_name":"my-task"}"#;
        match deser(json) {
            HookEvent::PreToolUse { task_name_hint, .. } => {
                assert_eq!(task_name_hint.as_deref(), Some("my-task"));
            }
            _ => panic!("expected PreToolUse variant"),
        }
    }

    #[test]
    fn hook_event_worktree_read_scope_now_unknown() {
        // WorktreeReadScope variant was removed; the discriminator now
        // falls through to Unknown.
        let json = r#"{"_hook":"WorktreeReadScope","cwd":"/workspace","tool_name":"Read","tool_input":{"file_path":"/etc/passwd"}}"#;
        let event = deser(json);
        assert!(matches!(event, HookEvent::Unknown(_)));
    }

    #[test]
    fn worktree_scope_target_read() {
        let input = serde_json::json!({"file_path": "/tmp/foo.rs"});
        assert_eq!(
            worktree_scope_target("Read", &input),
            Some("/tmp/foo.rs".to_string())
        );
    }

    #[test]
    fn worktree_scope_target_grep_with_path() {
        let input = serde_json::json!({"pattern": "TODO", "path": "/other/dir"});
        assert_eq!(
            worktree_scope_target("Grep", &input),
            Some("/other/dir".to_string())
        );
    }

    #[test]
    fn worktree_scope_target_grep_no_path() {
        let input = serde_json::json!({"pattern": "TODO"});
        assert_eq!(worktree_scope_target("Grep", &input), None);
    }

    #[test]
    fn worktree_scope_target_glob() {
        let input = serde_json::json!({"pattern": "**/*.rs", "path": "/src"});
        assert_eq!(
            worktree_scope_target("Glob", &input),
            Some("/src".to_string())
        );
    }

    #[test]
    fn worktree_scope_target_edit() {
        let input =
            serde_json::json!({"file_path": "/tmp/foo.rs", "old_string": "a", "new_string": "b"});
        assert_eq!(
            worktree_scope_target("Edit", &input),
            Some("/tmp/foo.rs".to_string())
        );
    }

    #[test]
    fn worktree_scope_target_write() {
        let input = serde_json::json!({"file_path": "/tmp/new.rs", "content": "fn main() {}"});
        assert_eq!(
            worktree_scope_target("Write", &input),
            Some("/tmp/new.rs".to_string())
        );
    }

    #[test]
    fn worktree_scope_target_unknown_tool() {
        let input = serde_json::json!({"file_path": "/tmp/foo"});
        assert_eq!(worktree_scope_target("Bash", &input), None);
    }

    #[test]
    fn is_outside_worktree_inside() {
        let dir = TempDir::new().unwrap();
        let inner = dir.path().join("src");
        std::fs::create_dir_all(&inner).unwrap();
        let file = inner.join("main.rs");
        std::fs::write(&file, "fn main() {}").unwrap();

        assert!(!is_outside_worktree(
            dir.path().to_str().unwrap(),
            file.to_str().unwrap()
        ));
    }

    #[test]
    fn is_outside_worktree_outside() {
        let dir = TempDir::new().unwrap();
        // /tmp always exists and is outside any tempdir
        assert!(is_outside_worktree(
            dir.path().to_str().unwrap(),
            "/etc/passwd"
        ));
    }

    #[test]
    fn is_outside_worktree_nonexistent_inside() {
        let dir = TempDir::new().unwrap();
        // File that doesn't exist yet but is under the worktree
        let new_file = dir.path().join("subdir").join("new-file.rs");
        assert!(!is_outside_worktree(
            dir.path().to_str().unwrap(),
            new_file.to_str().unwrap()
        ));
    }

    #[test]
    fn is_outside_worktree_nonexistent_target() {
        let dir = TempDir::new().unwrap();
        // Non-existent path outside the worktree
        assert!(is_outside_worktree(
            dir.path().to_str().unwrap(),
            "/nonexistent/path/file.rs"
        ));
    }

    #[test]
    fn socket_listener_roundtrip() {
        use std::os::unix::net::{UnixListener, UnixStream};

        let dir = TempDir::new().unwrap();
        let sock_path = dir.path().join("test.sock");

        let listener = UnixListener::bind(&sock_path).unwrap();
        listener.set_nonblocking(false).unwrap();

        let request_json =
            r#"{"tool_name":"Bash","tool_input":{"command":"echo hi"},"cwd":"/tmp"}"#;
        let req_json = request_json.to_string();

        let handle = std::thread::spawn(move || {
            let mut stream = UnixStream::connect(&sock_path).unwrap();
            std::io::Write::write_all(&mut stream, req_json.as_bytes()).unwrap();
            stream.shutdown(std::net::Shutdown::Write).unwrap();
            let mut resp = String::new();
            std::io::Read::read_to_string(&mut stream, &mut resp).unwrap();
            resp
        });

        let (mut stream, _) = listener.accept().unwrap();
        let mut buf = String::new();
        std::io::Read::read_to_string(&mut stream, &mut buf).unwrap();
        let req = parse_request_json(&buf).unwrap();
        assert_eq!(req.tool_name, "Bash");

        let response = make_response_json(true, None, None);
        std::io::Write::write_all(&mut stream, response.as_bytes()).unwrap();
        drop(stream);

        let client_resp = handle.join().unwrap();
        let parsed: Value = serde_json::from_str(&client_resp).unwrap();
        assert_eq!(
            parsed["hookSpecificOutput"]["decision"]["behavior"]
                .as_str()
                .unwrap(),
            "allow"
        );
    }

    // -- Agy hook protocol tests --

    #[test]
    fn deser_agy_session_start() {
        let json = r#"{"_harness":"agy","_hook":"SessionStart","_task_name":"fix-1","conversationId":"3fff7c60-f002-44f7-b1c0-b9c2e99f48da","cwd":"/wt/fix-1"}"#;
        match deser(json) {
            HookEvent::SessionStart {
                cwd,
                task_name_hint,
                conversation_id,
            } => {
                assert_eq!(cwd, "/wt/fix-1");
                assert_eq!(task_name_hint.as_deref(), Some("fix-1"));
                assert_eq!(conversation_id, "3fff7c60-f002-44f7-b1c0-b9c2e99f48da");
            }
            _ => panic!("expected SessionStart"),
        }
    }

    #[test]
    fn deser_agy_pre_tool_use_run_command() {
        let json = r#"{"_harness":"agy","_hook":"PreToolUse","_task_name":"eng","cwd":"/wt/eng","toolCall":{"id":"c1","name":"run_command","args":{"CommandLine":"git push origin main"}}}"#;
        match deser(json) {
            HookEvent::AgyPreToolUse(req) => {
                assert_eq!(req.protocol, HookProtocol::Agy);
                assert_eq!(req.tool_call_id.as_deref(), Some("c1"));
                assert_eq!(req.tool_name, "run_command");
                assert_eq!(req.tool_input_summary, "git push origin main");
                assert_eq!(req.task_name_hint.as_deref(), Some("eng"));
                assert_eq!(
                    req.permission_suggestions,
                    vec![serde_json::json!("command(git push)")]
                );
            }
            _ => panic!("expected AgyPreToolUse"),
        }
    }

    #[test]
    fn deser_agy_stop_respects_fully_idle() {
        let not_idle = r#"{"_harness":"agy","_hook":"Stop","cwd":"/wt/eng","fullyIdle":false}"#;
        assert!(matches!(
            deser(not_idle),
            HookEvent::Stop {
                fully_idle: false,
                ..
            }
        ));

        let idle = r#"{"_harness":"agy","_hook":"Stop","cwd":"/wt/eng","fullyIdle":true}"#;
        assert!(matches!(
            deser(idle),
            HookEvent::Stop {
                fully_idle: true,
                ..
            }
        ));
    }

    #[test]
    fn make_response_json_agy_protojson_contract() {
        let overrides = vec![serde_json::json!("command(git push)")];
        let allow_json = make_response_json_for(HookProtocol::Agy, true, None, Some(&overrides));
        let parsed: Value = serde_json::from_str(&allow_json).unwrap();
        assert_eq!(parsed["decision"], "auto_approve");
        assert_eq!(parsed["permissionOverrides"][0], "command(git push)");
        assert!(parsed.get("hookSpecificOutput").is_none());

        let deny_json = make_response_json_for(HookProtocol::Agy, false, Some("Blocked"), None);
        let parsed: Value = serde_json::from_str(&deny_json).unwrap();
        assert_eq!(parsed["decision"], "deny");
        assert_eq!(parsed["reason"], "Blocked");
    }

    #[test]
    fn make_askuser_response_agy_embeds_answer_in_deny_reason() {
        let json = make_askuser_response_json(HookProtocol::Agy, "Option A");
        let parsed: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["decision"], "deny");
        assert!(parsed["reason"].as_str().unwrap().contains("Option A"));
    }

    #[test]
    fn worktree_scope_target_supports_agy_tools() {
        let input = serde_json::json!({"Path": "/wt/src/main.rs"});
        assert_eq!(
            worktree_scope_target("read_file", &input).as_deref(),
            Some("/wt/src/main.rs")
        );
        assert_eq!(
            worktree_scope_target("edit_file", &input).as_deref(),
            Some("/wt/src/main.rs")
        );
        assert_eq!(
            worktree_scope_target("write_file", &input).as_deref(),
            Some("/wt/src/main.rs")
        );
    }

    #[test]
    fn deser_resolved_extracts_tool_call_id() {
        let json =
            r#"{"_resolved":true,"cwd":"/wt/eng","_task_name":"eng","_tool_call_id":"call-42"}"#;
        match deser(json) {
            HookEvent::Resolved {
                cwd,
                task_name_hint,
                tool_call_id,
            } => {
                assert_eq!(cwd, "/wt/eng");
                assert_eq!(task_name_hint.as_deref(), Some("eng"));
                assert_eq!(tool_call_id.as_deref(), Some("call-42"));
            }
            _ => panic!("expected Resolved"),
        }
    }

    #[test]
    fn session_socket_path_in_isolates_agy_by_data_dir() {
        let a = TempDir::new().unwrap();
        let b = TempDir::new().unwrap();
        let sock_a = session_socket_path_in(a.path(), crate::harness::HarnessKind::Agy);
        let sock_b = session_socket_path_in(b.path(), crate::harness::HarnessKind::Agy);
        assert_ne!(sock_a, sock_b);
        assert_eq!(
            sock_a,
            session_socket_path_in(a.path(), crate::harness::HarnessKind::Agy)
        );
        // Must stay comfortably below macOS's 104-byte Unix socket sun_path limit.
        assert!(sock_a.to_string_lossy().len() < 80);
    }

    #[test]
    fn make_passthrough_response_json_per_protocol() {
        let agy: Value =
            serde_json::from_str(make_passthrough_response_json(HookProtocol::Agy)).unwrap();
        assert_eq!(agy["decision"], "allow");
        assert_eq!(make_passthrough_response_json(HookProtocol::Claude), "");
    }

    #[test]
    fn is_outside_worktree_resolves_relative_paths_against_worktree() {
        let parent = TempDir::new().unwrap();
        let wt = parent.path().join("wt");
        std::fs::create_dir_all(wt.join("src")).unwrap();
        std::fs::write(wt.join("src/main.rs"), "").unwrap();
        let wt_str = wt.to_str().unwrap();

        // Relative existing & non-existing paths inside worktree
        assert!(!is_outside_worktree(wt_str, "src/main.rs"));
        assert!(!is_outside_worktree(wt_str, "src/new_file.rs"));
        assert!(!is_outside_worktree(wt_str, "./src/main.rs"));

        // Relative paths escaping worktree (existing & non-existing)
        assert!(is_outside_worktree(wt_str, "../secret.txt"));
        assert!(is_outside_worktree(wt_str, "nonexistent/../../secret.txt"));
    }
}
