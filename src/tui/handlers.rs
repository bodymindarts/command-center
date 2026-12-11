use std::collections::{HashMap, HashSet};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use crossterm::event::KeyEvent;
use crossterm::event::{KeyCode, KeyModifiers};
use tokio::sync::mpsc;

use crate::app::ClatApp;
use crate::assistant::{AssistantEvent, AssistantSession, SessionKey};
use crate::permission::{HookEvent, HookProtocol, PermissionRequest};
use crate::primitives::{ChatId, ClaudeSessionId, MessageRole, ProjectId, TaskName, WindowId};
use crate::runtime::Runtime;

use super::ProjectContext;
use super::permissions::ActivePermission;
use super::state::{Focus, ScreenState};
use super::telegram;

const EXO_PERM_KEY: &str = "exo";

/// Default maximum time an `agy` `PreToolUse` permission waits in the dashboard
/// before cleanly handing off to `agy`'s native in-pane permission prompt.
/// Kept well below the hook's client read alarm (135s) and `agy` deadline (150s).
const DEFAULT_AGY_PERM_TTL_SECS: u64 = 120;
const AGY_PERM_TIMEOUT_ENV: &str = "CLAT_AGY_PERM_TIMEOUT_SECS";

fn agy_perm_ttl() -> Duration {
    let secs = std::env::var(AGY_PERM_TIMEOUT_ENV)
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|&s| s > 0)
        .unwrap_or(DEFAULT_AGY_PERM_TTL_SECS);
    Duration::from_secs(secs)
}

// ── Logging helper ──────────────────────────────────────────────────

/// Log a tool event to the JSONL permission log.
///
/// Resolves task name and skill/role from `cwd`, extracts the command
/// for Bash tool calls, and writes a `PermissionLogEntry`.
struct ToolEvent<'a> {
    cwd: &'a str,
    task_name_hint: Option<&'a str>,
    tool_name: &'a str,
    tool_input: Option<&'a serde_json::Value>,
    outcome: &'a str,
    auto_approved: Option<bool>,
    hook: Option<&'a str>,
}

fn log_tool_event(state: &ScreenState, event: &ToolEvent<'_>, data_dir: &std::path::Path) {
    let task_name = state.task_name_for_cwd_or_hint(
        event.cwd,
        event.task_name_hint,
        TaskName::from(EXO_PERM_KEY.to_string()),
    );
    let skill_name = state.global_task_skill(&task_name).map(|s| s.to_string());
    let role = skill_name.unwrap_or_else(|| task_name.to_string());
    let command = if event.tool_name == "Bash" {
        event
            .tool_input
            .and_then(|v| v.get("command"))
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
    } else if event.tool_name == "run_command" {
        event
            .tool_input
            .and_then(|v| v.get("CommandLine"))
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
    } else {
        None
    };
    let log_task_name = if role != "exo" {
        Some(task_name.to_string())
    } else {
        None
    };
    let entry = crate::permission_log::PermissionLogEntry {
        ts: chrono::Local::now().to_rfc3339(),
        role,
        task_name: log_task_name,
        tool: event.tool_name.to_string(),
        command,
        outcome: event.outcome.to_string(),
        auto_approved: event.auto_approved,
        hook: event.hook.map(|s| s.to_string()),
    };
    crate::permission_log::log_permission(data_dir, &entry);
}

// ── Helper functions ────────────────────────────────────────────────

pub(super) fn write_response_to_stream(
    mut stream: UnixStream,
    protocol: HookProtocol,
    allow: bool,
    permission_suggestions: Option<&[serde_json::Value]>,
) -> std::io::Result<()> {
    use std::io::Write;
    let response =
        crate::permission::make_response_json_for(protocol, allow, None, permission_suggestions);
    stream.write_all(response.as_bytes())?;
    stream.flush()
}

fn write_response_with_reason(
    mut stream: UnixStream,
    protocol: HookProtocol,
    allow: bool,
    reason: &str,
) -> std::io::Result<()> {
    use std::io::Write;
    let response = crate::permission::make_response_json_for(protocol, allow, Some(reason), None);
    stream.write_all(response.as_bytes())?;
    stream.flush()
}

fn write_askuser_response(
    mut stream: UnixStream,
    protocol: HookProtocol,
    answer: &str,
) -> std::io::Result<()> {
    use std::io::Write;
    let response = crate::permission::make_askuser_response_json(protocol, answer);
    stream.write_all(response.as_bytes())?;
    stream.flush()
}

pub(super) fn write_passthrough_to_stream(
    mut stream: UnixStream,
    protocol: HookProtocol,
) -> std::io::Result<()> {
    use std::io::Write;
    let response = crate::permission::make_passthrough_response_json(protocol);
    if !response.is_empty() {
        stream.write_all(response.as_bytes())?;
        stream.flush()?;
    }
    Ok(())
}

/// Write the PermissionRequest/PreToolUse response. Consumes the resolved struct.
fn write_resolved_response(resolved: ResolvedPermission) {
    let _ = write_response_to_stream(resolved.stream, resolved.protocol, resolved.allow, None);
}

/// Extract the first question and its options from an `AskUserQuestion` (Claude)
/// or `ask_question` (`agy`) tool_input.
fn parse_ask_user_options(
    tool_input: Option<&serde_json::Value>,
) -> Option<(String, Vec<(String, String)>)> {
    let input = tool_input?;
    let questions = input.get("questions")?.as_array()?;
    let first = questions.first()?;
    let question = first.get("question")?.as_str()?.to_string();
    let options = first.get("options")?.as_array()?;
    let parsed: Vec<(String, String)> = options
        .iter()
        .filter_map(|opt| {
            // `agy` `ask_question` uses plain strings for options.
            if let Some(s) = opt.as_str() {
                return Some((s.to_string(), String::new()));
            }
            // Claude Code `AskUserQuestion` uses `{label, description}` objects.
            let label = opt.get("label")?.as_str()?.to_string();
            let desc = opt
                .get("description")
                .and_then(|d| d.as_str())
                .unwrap_or("")
                .to_string();
            Some((label, desc))
        })
        .collect();
    if parsed.is_empty() {
        return None;
    }
    Some((question, parsed))
}

/// Info returned from a resolved permission — enough to write the response.
struct ResolvedPermission {
    stream: UnixStream,
    protocol: HookProtocol,
    task_name: TaskName,
    trust_key: Option<String>,
    allow: bool,
    permission_suggestions: Vec<serde_json::Value>,
    perm_id: u64,
}

/// Resolve and consume the active permission request.
fn resolve_permission(state: &mut ScreenState, allow: bool) -> Option<ResolvedPermission> {
    let perm_key = state.active_permission_key()?;
    let perm = state.permissions.take(&perm_key)?;
    Some(ResolvedPermission {
        stream: perm.stream,
        protocol: perm.protocol,
        task_name: perm.task_name,
        trust_key: perm.trust_key,
        allow,
        permission_suggestions: perm.permission_suggestions,
        perm_id: perm.perm_id,
    })
}

/// Notify Telegram that a permission was resolved (if the bot is active).
pub(super) fn notify_tg_resolved(
    tg_tx: Option<&mpsc::UnboundedSender<telegram::TgOutbound>>,
    perm_id: u64,
    outcome: &str,
) {
    if let Some(tx) = tg_tx {
        let _ = tx.send(telegram::TgOutbound::Resolved {
            perm_id,
            outcome: outcome.to_string(),
        });
    }
}

// ── Shared input editing ────────────────────────────────────────────

/// Handle common text-editing key events on an InputState.
/// Returns true if the key was consumed.
fn handle_input_editing(input: &mut super::input::InputState, key: &KeyEvent) -> bool {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    match key.code {
        KeyCode::Char('u') if ctrl => {
            input.kill_before();
            true
        }
        KeyCode::Char('w') if ctrl => {
            input.kill_word();
            true
        }
        KeyCode::Char('a') if ctrl => {
            input.home();
            true
        }
        KeyCode::Char('e') if ctrl => {
            input.end();
            true
        }
        KeyCode::Char(c) if !ctrl => {
            input.insert(c);
            true
        }
        KeyCode::Backspace => {
            input.backspace();
            true
        }
        KeyCode::Delete => {
            input.delete();
            true
        }
        KeyCode::Left => {
            input.left();
            true
        }
        KeyCode::Right => {
            input.right();
            true
        }
        KeyCode::Home => {
            input.home();
            true
        }
        KeyCode::End => {
            input.end();
            true
        }
        _ => false,
    }
}

// ── Paste handling ──────────────────────────────────────────────────

pub(super) fn handle_paste(state: &mut ScreenState, text: String) {
    state.accept_paste(text);
}

// ── Global key handler ──────────────────────────────────────────────

/// Handle global key shortcuts. Returns true if the key was consumed.
pub(super) async fn handle_global_keys<R: Runtime>(
    state: &mut ScreenState,
    key: KeyEvent,
    app: &ClatApp<R>,
    tg_tx: Option<&mpsc::UnboundedSender<telegram::TgOutbound>>,
) -> bool {
    let kb = &state.keybindings.global;

    if kb.quit.matches(&key) {
        state.request_quit();
        return true;
    }

    if kb.cycle_permissions.matches(&key) {
        return handle_cycle_permissions(state, app).await;
    }

    // Permission keys — global so they work regardless of focus (ChatInput, ChatHistory, TaskList)
    // while a task detail is showing. Guarded by show_detail + permissions.peek().
    let show_detail = state.is_detail_visible();

    if kb.perm_approve.matches(&key)
        && show_detail
        && state.permissions.peek(&state.focused_perm_key()).is_some()
    {
        if let Some(resolved) = resolve_permission(state, true) {
            let perm_id = resolved.perm_id;
            write_resolved_response(resolved);
            notify_tg_resolved(tg_tx, perm_id, "✅ Approved locally");
        }
        return true;
    }

    if kb.perm_trust.matches(&key)
        && show_detail
        && state.permissions.peek(&state.focused_perm_key()).is_some()
    {
        if let Some(resolved) = resolve_permission(state, true) {
            let perm_id = resolved.perm_id;
            if let Some(trust_key) = resolved.trust_key {
                state
                    .permissions
                    .add_trusted_rule(&resolved.task_name, trust_key);
            }
            let _ = write_response_to_stream(
                resolved.stream,
                resolved.protocol,
                resolved.allow,
                Some(&resolved.permission_suggestions),
            );
            notify_tg_resolved(tg_tx, perm_id, "✅ Trusted locally");
        }
        return true;
    }

    if kb.perm_deny.matches(&key)
        && show_detail
        && state.permissions.peek(&state.focused_perm_key()).is_some()
    {
        if let Some(resolved) = resolve_permission(state, false) {
            let perm_id = resolved.perm_id;
            write_resolved_response(resolved);
            notify_tg_resolved(tg_tx, perm_id, "❌ Denied locally");
        }
        return true;
    }

    // Number keys 1-4 answer an AskUser prompt (hardcoded — dynamic by nature)
    if matches!(key.code, KeyCode::Char('1'..='4'))
        && key.modifiers.is_empty()
        && show_detail
        && state
            .permissions
            .peek(&state.focused_perm_key())
            .is_some_and(|p| p.is_askuser())
    {
        handle_askuser_select(state, key, tg_tx);
        return true;
    }

    if kb.focus_exo.matches(&key) {
        if let Ok(tasks) = app.list_visible(None).await {
            state.switch_to_project(None, tasks, None);
        }
        return true;
    }

    if kb.cycle_projects.matches(&key) {
        handle_goto_project(state, app).await;
        return true;
    }

    false
}

async fn handle_cycle_permissions<R: Runtime>(state: &mut ScreenState, app: &ClatApp<R>) -> bool {
    let names = state.permissions.task_names_with_pending();
    if !names.is_empty() {
        let current = state.focused_perm_key();
        let idx = names
            .iter()
            .position(|n| n == &current)
            .map(|i| (i + 1) % names.len())
            .unwrap_or(0);
        let name = names[idx].clone();
        if name == EXO_PERM_KEY {
            // Navigate to ExO view
            if state.active_project_id.is_some() {
                if let Ok(tasks) = app.list_visible(None).await {
                    state.switch_to_project(None, tasks, None);
                }
            } else {
                state.hide_active_detail();
            }
        } else if let Some(pos) = state
            .active_state()
            .task_list
            .tasks
            .iter()
            .position(|t| t.name == name)
        {
            // Task is in the current project view
            state.open_task_detail(pos);
        } else {
            // Task is in a different project — switch to it
            let target_pid = state.global_task_project(&name).cloned().flatten();
            if let Some(pid) = target_pid {
                if let Ok(projects) = app.list_projects().await {
                    state.project_list.set_projects(projects);
                }
                let proj_name = state
                    .project_list
                    .projects()
                    .iter()
                    .find(|p| p.id == pid)
                    .map(|p| p.name.clone())
                    .unwrap_or_else(|| crate::primitives::ProjectName::from(pid.to_string()));
                if let Ok(tasks) = app.list_visible(Some(&pid)).await {
                    state.switch_to_project(Some((proj_name, pid)), tasks, Some(&name));
                }
            } else if let Ok(tasks) = app.list_visible(None).await {
                state.switch_to_project(None, tasks, Some(&name));
            }
        }
    } else if let Some(idx) = state.selected_task_index() {
        state.open_task_detail(idx);
    }
    true
}

fn handle_askuser_select(
    state: &mut ScreenState,
    key: KeyEvent,
    tg_tx: Option<&mpsc::UnboundedSender<telegram::TgOutbound>>,
) {
    let digit = match key.code {
        KeyCode::Char(c) => c.to_digit(10).unwrap_or(1) as usize,
        _ => 1,
    };
    let perm_key = state.focused_perm_key();
    if let Some(perm) = state.permissions.peek(&perm_key) {
        let idx = digit - 1;
        if idx < perm.askuser_options.len() {
            let label = perm.askuser_options[idx].0.clone();
            let perm_id = perm.perm_id;
            if let Some(perm) = state.permissions.take(&perm_key) {
                let _ = write_askuser_response(perm.stream, perm.protocol, &label);
                notify_tg_resolved(tg_tx, perm_id, &format!("✅ Selected: {label}"));
            }
        }
    }
}

async fn handle_goto_project<R: Runtime>(state: &mut ScreenState, app: &ClatApp<R>) {
    // If in a project's task detail, go back to PM chat
    if state.is_detail_visible() && state.active_project_id.is_some() {
        state.close_task_detail();
    // If in ExO view, restore last active project (or first project)
    } else if state.active_project_id.is_none() {
        if let Ok(projects) = app.list_projects().await {
            state.project_list.set_projects(projects);
        }
        // Try last_project_id first, then fall back to first project
        let target = state
            .last_project_id()
            .and_then(|pid| {
                state
                    .project_list
                    .projects()
                    .iter()
                    .find(|p| p.id == *pid)
                    .map(|p| (p.name.clone(), p.id))
            })
            .or_else(|| {
                state
                    .project_list
                    .projects()
                    .first()
                    .map(|p| (p.name.clone(), p.id))
            });
        if let Some((name, id)) = target
            && let Ok(tasks) = app.list_visible(Some(&id)).await
        {
            state.switch_to_project(Some((name, id)), tasks, None);
        }
    // If in a project PM view, cycle to next project
    } else if state.active_project_id.is_some() && !state.is_detail_visible() {
        if let Ok(projects) = app.list_projects().await {
            state.project_list.set_projects(projects);
        }
        if let Some((next_name, next_id)) = state.cycle_to_next_project()
            && let Ok(tasks) = app.list_visible(Some(&next_id)).await
        {
            state.switch_to_project(Some((next_name, next_id)), tasks, None);
        }
    }
}

// ── Per-focus key handlers ──────────────────────────────────────────

pub(super) async fn handle_focus_key<R: Runtime>(
    state: &mut ScreenState,
    key: KeyEvent,
    app: &ClatApp<R>,
    exo_session: &mut AssistantSession,
    project_contexts: &mut HashMap<ProjectId, ProjectContext>,
) {
    match state.current_focus() {
        Focus::TaskList => handle_task_list_key(state, key, app).await,
        Focus::ListSearch => handle_task_search_key(state, key),
        Focus::ProjectList => handle_project_list_key(state, key, app).await,
        Focus::ChatInput if state.is_detail_visible() => {
            handle_task_chat_input_key(state, key, app).await
        }
        Focus::ChatInput => {
            handle_chat_input_key(state, key, app, exo_session, project_contexts).await
        }
        Focus::ChatHistory => handle_chat_history_key(state, key),
        Focus::ConfirmDelete(_) => handle_confirm_delete_key(state, key, app).await,
        Focus::ConfirmCloseTask(_) => handle_confirm_close_task_key(state, key, app).await,
        Focus::ConfirmDeleteProject(_) => handle_confirm_delete_project_key(state, key, app).await,
        Focus::ConfirmCloseProject => {
            handle_confirm_close_project_key(state, key, app, project_contexts).await
        }
    }
}

async fn handle_task_list_key<R: Runtime>(
    state: &mut ScreenState,
    key: KeyEvent,
    app: &ClatApp<R>,
) {
    let kb = &state.keybindings.task_list;
    if kb.close_detail.matches(&key) {
        state.close_task_detail();
    } else if kb.navigate_down.matches(&key) {
        state.next_task_with_detail();
    } else if kb.navigate_up.matches(&key) {
        state.previous_task_with_detail();
    } else if kb.scroll_down.matches(&key) {
        state.scroll_down_tasks();
    } else if kb.scroll_up.matches(&key) {
        state.scroll_up_tasks();
    } else if kb.goto_window.matches(&key) {
        goto_task_window(state, app).await;
    } else if kb.open_detail.matches(&key) {
        state.open_selected_task();
    } else if kb.close_task.matches(&key) {
        state.confirm_close_selected_task();
    } else if kb.reopen_task.matches(&key) {
        reopen_task(state, app).await;
    } else if kb.delete_task.matches(&key) {
        state.confirm_delete_selected_task();
    } else if kb.search.matches(&key) {
        state.enter_search_mode();
    } else if kb.focus_chat.matches(&key) {
        state.focus_left();
    } else if kb.show_projects.matches(&key) {
        state.show_project_list(app.list_projects().await.unwrap_or_default());
    }
}

fn handle_task_search_key(state: &mut ScreenState, key: KeyEvent) {
    let kb = &state.keybindings.task_search;
    if kb.cancel.matches(&key) {
        state.exit_search();
    } else if kb.confirm.matches(&key) {
        state.confirm_search_selection();
    } else if kb.next.matches(&key) {
        state.search_next();
    } else if kb.prev.matches(&key) {
        state.search_prev();
    } else if handle_input_editing(&mut state.search_input, &key) {
        state.update_search_filter();
    }
}

async fn handle_project_list_key<R: Runtime>(
    state: &mut ScreenState,
    key: KeyEvent,
    app: &ClatApp<R>,
) {
    let kb = &state.keybindings.project_list;
    if kb.navigate_down.matches(&key) {
        state.next_project();
    } else if kb.navigate_up.matches(&key) {
        state.previous_project();
    } else if kb.search.matches(&key) {
        state.enter_search_mode();
    } else if kb.select.matches(&key) {
        if let Some(project) = state.selected_project() {
            let project_id = project.id;
            let project_name = project.name.clone();
            if let Ok(tasks) = app.list_visible(Some(&project_id)).await {
                state.switch_to_project(Some((project_name, project_id)), tasks, None);
            }
        }
    } else if kb.delete.matches(&key) {
        if let Some(project) = state.selected_project() {
            let name = project.name.clone();
            state.set_focus(Focus::ConfirmDeleteProject(name));
        }
    } else if kb.focus_chat.matches(&key) {
        state.focus_left();
    } else if kb.back.matches(&key) {
        state.focus_on_tasks();
    }
}

async fn handle_task_chat_input_key<R: Runtime>(
    state: &mut ScreenState,
    key: KeyEvent,
    app: &ClatApp<R>,
) {
    let kb = &state.keybindings.task_chat;
    if kb.close_detail.matches(&key) {
        state.close_task_detail();
    } else if kb.next_task.matches(&key) {
        state.cycle_next();
    } else if kb.prev_task.matches(&key) {
        state.cycle_prev();
    } else if kb.focus_history.matches(&key) {
        state.set_focus(Focus::ChatHistory);
    } else if kb.close_task.matches(&key) {
        if let Some(task) = state.selected_task()
            && task.status.is_running()
        {
            let id = task.id;
            state.set_focus(Focus::ConfirmCloseTask(id));
        }
    } else if kb.focus_tasks.matches(&key) {
        state.focus_right();
    } else if kb.goto_window.matches(&key) {
        goto_task_window(state, app).await;
    } else if kb.send.matches(&key) {
        if state.is_paste_keystream() {
            // Rapid Enter — part of a paste, not a deliberate send.
            state.active_state_mut().input.insert('\n');
        } else {
            let active = state.active_state_mut();
            if !active.input.is_empty() {
                let msg = active.input.take();
                if let Some(task) = active.task_list.selected_task() {
                    let task_id = task.id.to_string();
                    let pane = task.tmux_pane.clone();
                    match app.send(&task_id, &msg).await {
                        Ok(_) => {
                            if let Some(pane) = pane {
                                active.task_list.mark_pane_active(pane);
                            }
                        }
                        Err(e) => {
                            state.set_status_error(format!("send: {e}"));
                        }
                    }
                }
            }
        }
    } else {
        handle_input_editing(&mut state.active_state_mut().input, &key);
    }
}

async fn handle_chat_input_key<R: Runtime>(
    state: &mut ScreenState,
    key: KeyEvent,
    app: &ClatApp<R>,
    exo_session: &mut AssistantSession,
    project_contexts: &mut HashMap<ProjectId, ProjectContext>,
) {
    let kb = &state.keybindings.chat_input;
    if kb.cancel_streaming.matches(&key) {
        state.cancel_streaming();
    } else if kb.open_first_task.matches(&key) {
        state.cycle_next();
    } else if kb.open_last_task.matches(&key) {
        state.cycle_prev();
    } else if kb.focus_up.matches(&key) {
        state.move_focus_up();
    } else if kb.close_project.matches(&key) && state.is_project_selected() {
        state.confirm_close_project();
    } else if kb.focus_task_list.matches(&key) {
        state.focus_task_list_with_detail();
    } else if kb.send.matches(&key) {
        if state.is_paste_keystream() {
            // Rapid Enter — part of a paste, not a deliberate send.
            state.active_state_mut().input.insert('\n');
        } else {
            handle_chat_enter(state, app, exo_session, project_contexts).await;
        }
    } else {
        handle_input_editing(&mut state.active_state_mut().input, &key);
    }
}

async fn handle_chat_enter<R: Runtime>(
    state: &mut ScreenState,
    app: &ClatApp<R>,
    exo_session: &mut AssistantSession,
    project_contexts: &mut HashMap<ProjectId, ProjectContext>,
) {
    if let Some(pid) = state.active_project_id {
        let Some(ctx) = project_contexts.get_mut(&pid) else {
            state.set_status_error("PM session not initialized".to_string());
            return;
        };
        let ps = state.active_state_mut();
        let Some((msg, to_persist)) = ps.prepare_chat_send() else {
            return;
        };
        let session_id = ps.session_id().map(|s| s.to_string());
        if let Some((role, text)) = to_persist {
            let _ = app.insert_session_message(Some(&pid), role, &text).await;
        }
        let _ = app
            .insert_session_message(Some(&pid), MessageRole::User, &msg)
            .await;
        let attributed = format!("[from User] {msg}");
        ctx.session.send_message(&attributed, session_id.as_deref());
    } else {
        let ps = state.active_state_mut();
        let Some((msg, to_persist)) = ps.prepare_chat_send() else {
            return;
        };
        let session_id = ps.session_id().map(|s| s.to_string());
        if let Some((role, text)) = to_persist {
            let _ = app.insert_session_message(None, role, &text).await;
        }
        let _ = app
            .insert_session_message(None, MessageRole::User, &msg)
            .await;
        exo_session.send_message(&msg, session_id.as_deref());
    }
}

fn handle_chat_history_key(state: &mut ScreenState, key: KeyEvent) {
    let kb = &state.keybindings.chat_history;
    if kb.navigate_down.matches(&key) {
        state.navigate_focus_down();
    } else if kb.scroll_up.matches(&key) {
        state.scroll_chat_panel_up();
    } else if kb.scroll_down.matches(&key) {
        state.scroll_chat_panel_down();
    } else if kb.navigate_right.matches(&key) {
        state.navigate_focus_right();
    }
}

async fn handle_confirm_delete_key<R: Runtime>(
    state: &mut ScreenState,
    key: KeyEvent,
    app: &ClatApp<R>,
) {
    let task_id = match state.current_focus() {
        Focus::ConfirmDelete(id) => *id,
        _ => return,
    };
    match key.code {
        KeyCode::Char('y') => {
            let _ = app.delete(&task_id.to_string()).await;
            if let Ok(tasks) = app.list_visible(state.active_project_id.as_ref()).await {
                state.refresh_tasks(tasks);
            }
            state.focus_on_tasks();
        }
        KeyCode::Char('n') | KeyCode::Esc => {
            state.focus_on_tasks();
        }
        _ => {}
    }
}

async fn handle_confirm_close_task_key<R: Runtime>(
    state: &mut ScreenState,
    key: KeyEvent,
    app: &ClatApp<R>,
) {
    let task_id = match state.current_focus() {
        Focus::ConfirmCloseTask(id) => *id,
        _ => return,
    };
    match key.code {
        KeyCode::Char('y') => {
            let _ = app.close(&task_id.to_string()).await;
            if let Ok(tasks) = app.list_visible(state.active_project_id.as_ref()).await {
                state.refresh_tasks(tasks);
            }
            state.close_task_detail();
        }
        KeyCode::Char('n') | KeyCode::Esc => {
            let f = if state.is_detail_visible() {
                Focus::ChatInput
            } else {
                Focus::TaskList
            };
            state.set_focus(f);
        }
        _ => {}
    }
}

async fn handle_confirm_delete_project_key<R: Runtime>(
    state: &mut ScreenState,
    key: KeyEvent,
    app: &ClatApp<R>,
) {
    let project_name = match state.current_focus() {
        Focus::ConfirmDeleteProject(name) => name.clone(),
        _ => return,
    };
    match key.code {
        KeyCode::Char('y') => {
            let _ = app.delete_project(project_name.as_str()).await;
            if let Ok(projects) = app.list_projects().await {
                state.refresh_projects(projects);
            }
            state.set_focus(Focus::ProjectList);
        }
        KeyCode::Char('n') | KeyCode::Esc => {
            state.set_focus(Focus::ProjectList);
        }
        _ => {}
    }
}

async fn handle_confirm_close_project_key<R: Runtime>(
    state: &mut ScreenState,
    key: KeyEvent,
    app: &ClatApp<R>,
    project_contexts: &mut HashMap<ProjectId, ProjectContext>,
) {
    match key.code {
        KeyCode::Char('y') => {
            let closed_pid = state.active_project_id;
            if let Ok(tasks) = app.list_visible(None).await {
                state.switch_to_project(None, tasks, None);
                state.focus_on_tasks();
            }
            if let Some(pid) = closed_pid {
                super::cancel_project_context(project_contexts, state, &pid);
            }
        }
        KeyCode::Char('n') | KeyCode::Esc => {
            state.set_focus(Focus::ChatInput);
        }
        _ => {}
    }
}

/// Shared: go to the selected task's tmux window (or reopen if closed).
async fn goto_task_window<R: Runtime>(state: &mut ScreenState, app: &ClatApp<R>) {
    if let Some(task) = state.selected_task() {
        if task.status.is_running() {
            if let Some(window_id) = &task.tmux_window {
                app.goto_window(window_id);
            }
        } else {
            let id = task.id.to_string();
            match app.reopen(&id).await {
                Ok(window_id) => {
                    if let Ok(tasks) = app.list_visible(state.active_project_id.as_ref()).await {
                        state.refresh_tasks(tasks);
                    }
                    app.goto_window(&window_id);
                }
                Err(e) => {
                    state.set_status_error(format!("reopen: {e}"));
                }
            }
        }
    }
}

/// Shared: reopen a closed task.
async fn reopen_task<R: Runtime>(state: &mut ScreenState, app: &ClatApp<R>) {
    if let Some(task) = state.selected_task()
        && !task.status.is_running()
    {
        let id = task.id.to_string();
        match app.reopen(&id).await {
            Ok(_) => {
                if let Ok(tasks) = app.list_visible(state.active_project_id.as_ref()).await {
                    state.refresh_tasks(tasks);
                }
            }
            Err(e) => {
                state.set_status_error(format!("reopen: {e}"));
            }
        }
    }
}

// ── Channel draining ────────────────────────────────────────────────

/// Dispatch a single assistant event (from the shared channel) to the
/// appropriate session handler based on the session key.
pub(super) async fn dispatch_assistant_event<R: Runtime>(
    key: &SessionKey,
    event: AssistantEvent,
    state: &mut ScreenState,
    exo_session: &mut AssistantSession,
    project_contexts: &mut HashMap<ProjectId, ProjectContext>,
    app: &ClatApp<R>,
    tg_tx: Option<&mpsc::UnboundedSender<telegram::TgOutbound>>,
) {
    match key {
        SessionKey::Exo => {
            let is_exo_viewing = state.active_project_id.is_none();
            handle_session_event(
                app,
                &mut state.exo,
                is_exo_viewing,
                exo_session,
                None,
                tg_tx,
                event,
            )
            .await;
        }
        SessionKey::Project(pid) => {
            let is_viewing = state.active_project_id.as_ref() == Some(pid);
            if let Some(ctx) = project_contexts.get_mut(pid)
                && let Some(ps) = state.projects.get_mut(pid)
            {
                handle_session_event(
                    app,
                    ps,
                    is_viewing,
                    &mut ctx.session,
                    Some(pid),
                    tg_tx,
                    event,
                )
                .await;
            }
        }
    }
}

async fn handle_session_event<R: Runtime>(
    app: &ClatApp<R>,
    ps: &mut super::state::ProjectState,
    is_viewing: bool,
    session: &mut AssistantSession,
    project_id: Option<&ProjectId>,
    tg_tx: Option<&mpsc::UnboundedSender<telegram::TgOutbound>>,
    ev: AssistantEvent,
) {
    match ev {
        AssistantEvent::TextDelta(text) => {
            if ps.is_streaming() {
                ps.append_text(&text);
                if is_viewing {
                    ps.chat_view.reset_scroll();
                }
                if project_id.is_none()
                    && let Some(tx) = tg_tx
                {
                    let _ = tx.send(telegram::TgOutbound::ExoTextDelta { text: text.clone() });
                }
            }
        }
        AssistantEvent::ToolStart(name) => {
            if ps.is_streaming() {
                ps.add_tool_activity(name);
            }
        }
        AssistantEvent::SessionId(id) => {
            match project_id {
                None => app.write_exo_session_id(&id),
                Some(pid) => app.write_project_session_id(pid, &id),
            }
            ps.set_session_id(id.clone());
            session.set_session_id(id);
        }
        AssistantEvent::TurnDone => {
            if let Some(text) = ps.finish_streaming() {
                let _ = app
                    .insert_session_message(project_id, MessageRole::Assistant, &text)
                    .await;
            }
            if project_id.is_none()
                && let Some(tx) = tg_tx
            {
                let _ = tx.send(telegram::TgOutbound::ExoTurnDone);
            }
        }
        AssistantEvent::ProcessExited => {
            let label = if project_id.is_none() { "ExO" } else { "PM" };
            ps.mark_process_exited(label);
            session.mark_exited();
        }
        AssistantEvent::Error(e) => {
            ps.set_process_error();
            if let Some(text) = ps.add_error(&e) {
                let _ = app
                    .insert_session_message(project_id, MessageRole::Assistant, &text)
                    .await;
            }
        }
    }
}

/// Mutable state for tracking Telegram permission IDs.
pub(super) struct TgPermState {
    pub ids: HashSet<u64>,
    pub counter: u64,
}

/// Handle a single hook event from the permission socket.
#[allow(clippy::too_many_arguments)]
pub(super) async fn dispatch_hook_event<R: Runtime>(
    state: &mut ScreenState,
    project_contexts: &mut HashMap<ProjectId, ProjectContext>,
    exo_session: &mut AssistantSession,
    app: &ClatApp<R>,
    event: HookEvent,
    stream: UnixStream,
    tg_tx: Option<&mpsc::UnboundedSender<telegram::TgOutbound>>,
    tg_perm: &mut TgPermState,
    data_dir: &std::path::Path,
) {
    match event {
        HookEvent::Resolved {
            cwd,
            task_name_hint,
            tool_call_id,
        } => {
            handle_hook_resolved(
                state,
                &cwd,
                task_name_hint.as_deref(),
                tool_call_id.as_deref(),
                tg_tx,
                &mut tg_perm.ids,
            );
        }
        HookEvent::Idle {
            cwd,
            task_name_hint,
        } => {
            handle_hook_idle(state, &cwd, task_name_hint.as_deref(), tg_tx);
        }
        HookEvent::Active {
            cwd,
            task_name_hint,
        } => {
            handle_hook_active(state, &cwd, task_name_hint.as_deref(), tg_tx);
        }
        HookEvent::SessionStart {
            cwd,
            task_name_hint,
            conversation_id,
        } => {
            if let Ok(sid) = conversation_id.parse::<ClaudeSessionId>() {
                let task_name = state.task_name_for_cwd_or_hint(
                    &cwd,
                    task_name_hint.as_deref(),
                    TaskName::from(EXO_PERM_KEY.to_string()),
                );
                if task_name.as_str() != EXO_PERM_KEY {
                    let _ = app
                        .update_task_session_id_by_name(task_name.as_str(), sid)
                        .await;
                }
            }
            drop(stream);
        }
        HookEvent::PreInvocation {
            cwd,
            task_name_hint,
        } => {
            handle_hook_active(state, &cwd, task_name_hint.as_deref(), tg_tx);
            drop(stream);
        }
        HookEvent::AgyPreToolUse(request) => {
            handle_agy_pretool(
                state,
                stream,
                request,
                app.skip_permissions(),
                || app.focused_windows(),
                tg_tx,
                &mut tg_perm.ids,
                &mut tg_perm.counter,
                data_dir,
            );
        }
        HookEvent::Permission(request) => {
            handle_hook_permission(
                state,
                stream,
                request,
                tg_tx,
                &mut tg_perm.ids,
                &mut tg_perm.counter,
                data_dir,
            );
        }
        HookEvent::PreToolUse {
            cwd,
            task_name_hint,
            payload,
        } => {
            handle_hook_active(state, &cwd, task_name_hint.as_deref(), tg_tx);
            handle_pretool_bash(
                state,
                stream,
                &cwd,
                task_name_hint.as_deref(),
                &payload,
                data_dir,
            );
        }
        HookEvent::UserPromptSubmit {
            cwd,
            task_name_hint,
            ..
        }
        | HookEvent::SubagentStop {
            cwd,
            task_name_hint,
            ..
        } => {
            handle_hook_active(state, &cwd, task_name_hint.as_deref(), tg_tx);
        }
        HookEvent::Stop {
            cwd,
            task_name_hint,
            fully_idle,
            ..
        } => {
            if fully_idle {
                handle_hook_idle(state, &cwd, task_name_hint.as_deref(), tg_tx);
            }
            drop(stream);
        }
        HookEvent::PmMessage { project, message } => {
            handle_hook_pm_message(state, project_contexts, app, stream, &project, &message).await;
        }
        HookEvent::ExoMessage { message } => {
            handle_hook_exo_message(state, exo_session, app, stream, &message, tg_tx).await;
        }
        HookEvent::Unknown(_) => {}
    }
}

fn handle_hook_resolved(
    state: &mut ScreenState,
    cwd: &str,
    task_name_hint: Option<&str>,
    tool_call_id: Option<&str>,
    tg_tx: Option<&mpsc::UnboundedSender<telegram::TgOutbound>>,
    tg_perm_ids: &mut HashSet<u64>,
) {
    if let Some(perm) = state.resolve_permission(cwd, task_name_hint, tool_call_id) {
        match perm.protocol {
            HookProtocol::Agy => {
                let _ = write_passthrough_to_stream(perm.stream, perm.protocol);
            }
            HookProtocol::Claude => {
                let _ = write_response_to_stream(perm.stream, perm.protocol, false, None);
            }
        }
        if tg_perm_ids.remove(&perm.perm_id) {
            notify_tg_resolved(tg_tx, perm.perm_id, "✅ Resolved in pane");
        }
    }
}

fn handle_hook_idle(
    state: &mut ScreenState,
    cwd: &str,
    task_name_hint: Option<&str>,
    tg_tx: Option<&mpsc::UnboundedSender<telegram::TgOutbound>>,
) {
    if let Some(task_name) = state.mark_task_idle(cwd, task_name_hint)
        && let Some(tx) = tg_tx
    {
        let _ = tx.send(telegram::TgOutbound::Notify {
            text: format!("💤 Task idle: {task_name}"),
        });
    }
}

fn handle_hook_active(
    state: &mut ScreenState,
    cwd: &str,
    task_name_hint: Option<&str>,
    tg_tx: Option<&mpsc::UnboundedSender<telegram::TgOutbound>>,
) {
    if let Some(task_name) = state.mark_task_active(cwd, task_name_hint)
        && let Some(tx) = tg_tx
    {
        let _ = tx.send(telegram::TgOutbound::Notify {
            text: format!("⚡ Task active: {task_name}"),
        });
    }
}

/// Check if a PreToolUse Bash command can be auto-approved.
///
/// Handles two cases:
/// 1. Compound commands (&&, ||, |, ;) where every sub-command matches
///    allowed patterns.
/// 2. Simple commands containing `#` (e.g. `nix run .#bats`) that Claude
///    Code would otherwise flag with a "mid-word # parsed differently"
///    warning, even though the command matches an allowed pattern.
fn handle_pretool_bash(
    state: &ScreenState,
    stream: UnixStream,
    cwd: &str,
    task_name_hint: Option<&str>,
    payload: &serde_json::Value,
    data_dir: &std::path::Path,
) {
    // Only process Bash tool calls
    let tool_name = payload.get("tool_name").and_then(|v| v.as_str());
    if tool_name != Some("Bash") {
        return;
    }

    let command = payload
        .get("tool_input")
        .and_then(|v| v.get("command"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if command.is_empty() {
        return;
    }

    // Resolve work_dir from cwd (or task name hint) — this is the worktree root
    let worktree_path = match state.work_dir_for_cwd(cwd, task_name_hint) {
        Some(wd) => std::path::PathBuf::from(wd),
        None => return,
    };

    let approved = if crate::compound_bash::should_approve(command, &worktree_path) {
        true
    } else if command.contains('#') {
        // Claude Code flags `#` in commands as a shell safety concern.
        // Check the command against allowed patterns to short-circuit.
        crate::compound_bash::matches_allowed_pattern(command, &worktree_path)
    } else {
        false
    };

    if approved {
        log_tool_event(
            state,
            &ToolEvent {
                cwd,
                task_name_hint,
                tool_name: "Bash",
                tool_input: Some(payload.get("tool_input").unwrap_or(payload)),
                outcome: "pretool_allow",
                auto_approved: None,
                hook: Some("PreToolUse"),
            },
            data_dir,
        );
        use std::io::Write;
        let response = crate::compound_bash::make_pretool_allow_response(
            "all sub-commands match allowed patterns",
        );
        let mut s = stream;
        let _ = s.write_all(response.as_bytes());
        let _ = s.flush();
    }
    // If not approved, stream is dropped — no response, Claude Code falls through.
}

async fn handle_hook_pm_message<R: Runtime>(
    state: &mut ScreenState,
    project_contexts: &mut HashMap<ProjectId, ProjectContext>,
    app: &ClatApp<R>,
    stream: UnixStream,
    project_name: &str,
    message: &str,
) {
    use std::io::Write;

    let project = match app.resolve_project(project_name).await {
        Ok(p) => p,
        Err(_) => {
            let resp = serde_json::json!({"error": format!("unknown project '{project_name}'")});
            let _ = write!(&stream, "{resp}");
            return;
        }
    };

    let pid = project.id;
    let Some(ctx) = project_contexts.get_mut(&pid) else {
        let resp = serde_json::json!({"error": format!("PM session not initialized for '{project_name}'")});
        let _ = write!(&stream, "{resp}");
        return;
    };

    let Some(ps) = state.projects.get_mut(&pid) else {
        let resp =
            serde_json::json!({"error": format!("project state not found for '{project_name}'")});
        let _ = write!(&stream, "{resp}");
        return;
    };

    if ps.is_streaming()
        && let Some(text) = ps.finish_streaming()
    {
        let _ = app
            .insert_session_message(Some(&pid), MessageRole::Assistant, &text)
            .await;
    }
    let _ = app
        .insert_session_message(Some(&pid), MessageRole::User, message)
        .await;
    let session_id = ps.session_id().map(|s| s.to_string());
    ps.add_user_message(message.to_string());
    ctx.session.send_message(message, session_id.as_deref());

    let resp = serde_json::json!({"ok": true});
    let _ = write!(&stream, "{resp}");
}

/// Inject a message into the ExO session chat + telegram. Does NOT write
/// to any hook stream — callers handle stream response separately.
async fn inject_exo_notification<R: Runtime>(
    state: &mut ScreenState,
    exo_session: &mut AssistantSession,
    app: &ClatApp<R>,
    message: &str,
    tg_tx: Option<&mpsc::UnboundedSender<telegram::TgOutbound>>,
) {
    let ps = &mut state.exo;
    if ps.is_streaming()
        && let Some(text) = ps.finish_streaming()
    {
        let _ = app
            .insert_session_message(None, MessageRole::Assistant, &text)
            .await;
    }
    let _ = app
        .insert_session_message(None, MessageRole::User, message)
        .await;
    let session_id = ps.session_id().map(|s| s.to_string());
    ps.add_user_message(message.to_string());
    exo_session.send_message(message, session_id.as_deref());

    if let Some(tx) = tg_tx {
        // Format: "[from task-name (role)] msg" → "📨 task-name: msg"
        let tg_text = if let Some(rest) = message.strip_prefix("[from ")
            && let Some(bracket) = rest.find("] ")
        {
            let inner = &rest[..bracket];
            let name = inner.rsplit_once(" (").map_or(inner, |(n, _)| n);
            let body = &rest[bracket + 2..];
            format!("📨 {name}: {body}")
        } else {
            format!("📨 {message}")
        };
        let _ = tx.send(telegram::TgOutbound::Notify { text: tg_text });
    }
}

async fn handle_hook_exo_message<R: Runtime>(
    state: &mut ScreenState,
    exo_session: &mut AssistantSession,
    app: &ClatApp<R>,
    stream: UnixStream,
    message: &str,
    tg_tx: Option<&mpsc::UnboundedSender<telegram::TgOutbound>>,
) {
    use std::io::Write;
    inject_exo_notification(state, exo_session, app, message, tg_tx).await;
    let resp = serde_json::json!({"ok": true});
    let _ = write!(&stream, "{resp}");
}

/// Handle an `agy` `PreToolUse` hook event.
///
/// Unlike Claude Code (which separates `PreToolUse` from `PermissionRequest`),
/// `agy` fires `PreToolUse` on every tool call before its permission engine.
/// - Untracked/foreign sessions immediately pass through (`{"decision":"allow"}`)
///   so they never block in an unrelated dashboard's `"exo"` queue.
/// - Allowed operations fast-path immediately (`{"decision":"auto_approve"}`).
/// - Skill-denied tools are blocked (`{"decision":"deny"}`).
/// - Unapproved tools hand off immediately (`{"decision":"allow"}`) to `agy`'s
///   native in-pane prompt if an attached tmux client is currently viewing that
///   task's window; otherwise they queue in the dashboard + Telegram UI (with
///   focus-release and TTL expiry handled in `tick_refresh`).
#[allow(clippy::too_many_arguments)]
fn handle_agy_pretool(
    state: &mut ScreenState,
    stream: UnixStream,
    req: PermissionRequest,
    global_skip_permissions: bool,
    focused_windows: impl FnOnce() -> HashSet<WindowId>,
    tg_tx: Option<&mpsc::UnboundedSender<telegram::TgOutbound>>,
    tg_perm_ids: &mut HashSet<u64>,
    perm_id_counter: &mut u64,
    data_dir: &std::path::Path,
) {
    let hint = req.task_name_hint.as_deref();
    let Some(worktree_root) = state.work_dir_for_cwd(&req.cwd, hint) else {
        // Untracked or foreign session (e.g. standalone `agy`, ExO/PM, closed task,
        // or a task belonging to another repository/dashboard). Never fall back to
        // an empty policy and block under "exo" — defer immediately to `agy`.
        let _ = write_passthrough_to_stream(stream, HookProtocol::Agy);
        return;
    };

    let task_name =
        state.task_name_for_cwd_or_hint(&req.cwd, hint, TaskName::from(EXO_PERM_KEY.to_string()));
    state.mark_task_active_by_name(&task_name);

    let policy = crate::compound_bash::AgyPolicy::load(std::path::Path::new(&worktree_root))
        .unwrap_or_default();

    // 1. Unrestricted mode (`--dangerously-skip-permissions`)
    if global_skip_permissions || policy.skip_permissions {
        let _ = write_response_to_stream(stream, HookProtocol::Agy, true, None);
        return;
    }

    // 2. Explicit skill-level deny list (e.g. write_file/edit_file for read-only skills)
    if policy.denied_tools.iter().any(|t| t == &req.tool_name) {
        log_tool_event(
            state,
            &ToolEvent {
                cwd: &req.cwd,
                task_name_hint: hint,
                tool_name: &req.tool_name,
                tool_input: req.tool_input.as_ref(),
                outcome: "denied",
                auto_approved: Some(false),
                hook: Some("PreToolUse"),
            },
            data_dir,
        );
        let _ = write_response_with_reason(
            stream,
            HookProtocol::Agy,
            false,
            &format!("Tool '{}' is denied by this skill's policy.", req.tool_name),
        );
        return;
    }

    // 3. Always-safe internal `agy` orchestration/status tools
    const SAFE_AGY_TOOLS: &[&str] = &[
        "update_steps",
        "list_resources",
        "read_resource",
        "manage_task",
        "command_status",
        "wait",
        "wait_5_seconds",
        "finish",
        "list_permissions",
        "manage_inbox",
    ];
    if SAFE_AGY_TOOLS.contains(&req.tool_name.as_str()) {
        let _ = write_response_to_stream(stream, HookProtocol::Agy, true, None);
        return;
    }

    // 4. Worktree-scope auto-approval for file-targeting tools
    const AGY_FILE_TOOLS: &[&str] = &[
        "read_file",
        "edit_file",
        "write_file",
        "view_file",
        "write_to_file",
        "replace_file_content",
        "multi_replace_file_content",
        "sed_file",
        "list_dir",
        "find_by_name",
        "grep_search",
    ];
    if AGY_FILE_TOOLS.contains(&req.tool_name.as_str()) {
        let target = req
            .tool_input
            .as_ref()
            .and_then(|input| crate::permission::worktree_scope_target(&req.tool_name, input));
        let is_outside = target
            .as_deref()
            .map(|t| crate::permission::is_outside_worktree(&worktree_root, t))
            .unwrap_or(false);
        if !is_outside {
            log_tool_event(
                state,
                &ToolEvent {
                    cwd: &req.cwd,
                    task_name_hint: hint,
                    tool_name: &req.tool_name,
                    tool_input: req.tool_input.as_ref(),
                    outcome: "auto_approved",
                    auto_approved: Some(true),
                    hook: Some("PreToolUse"),
                },
                data_dir,
            );
            let _ = write_response_to_stream(stream, HookProtocol::Agy, true, None);
            return;
        }
    }

    // 5. Skill-allowed tools & MCP servers
    if policy.allowed_tools.iter().any(|t| t == &req.tool_name)
        || policy.allows_mcp_call(&req.tool_name, req.tool_input.as_ref())
    {
        log_tool_event(
            state,
            &ToolEvent {
                cwd: &req.cwd,
                task_name_hint: hint,
                tool_name: &req.tool_name,
                tool_input: req.tool_input.as_ref(),
                outcome: "auto_approved",
                auto_approved: Some(true),
                hook: Some("PreToolUse"),
            },
            data_dir,
        );
        let _ = write_response_to_stream(stream, HookProtocol::Agy, true, None);
        return;
    }

    // 6. Allowed shell commands (`run_command`)
    if req.tool_name == "run_command" {
        let command = req
            .tool_input
            .as_ref()
            .and_then(|v| v.get("CommandLine"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let wt = std::path::Path::new(&worktree_root);
        if !command.is_empty() && policy.allows_command(command, wt) {
            log_tool_event(
                state,
                &ToolEvent {
                    cwd: &req.cwd,
                    task_name_hint: hint,
                    tool_name: &req.tool_name,
                    tool_input: req.tool_input.as_ref(),
                    outcome: "auto_approved",
                    auto_approved: Some(true),
                    hook: Some("PreToolUse"),
                },
                data_dir,
            );
            let _ = write_response_to_stream(stream, HookProtocol::Agy, true, None);
            return;
        }
    }

    // 7. Session-trusted rules (granted via Ctrl+T / Telegram Trust)
    let trust_key = crate::permission::agy_trust_key(&req.tool_name, req.tool_input.as_ref());
    if state.permissions.is_trusted(&task_name, &trust_key) {
        log_tool_event(
            state,
            &ToolEvent {
                cwd: &req.cwd,
                task_name_hint: hint,
                tool_name: &req.tool_name,
                tool_input: req.tool_input.as_ref(),
                outcome: "auto_approved",
                auto_approved: Some(true),
                hook: Some("PreToolUse"),
            },
            data_dir,
        );
        let _ = write_response_to_stream(stream, HookProtocol::Agy, true, None);
        return;
    }

    // 8. If an attached tmux client is currently viewing this task's window,
    //    hand off immediately to `agy`'s native in-pane approval prompt so the
    //    operator can approve right in the pane instead of seeing a hung UI.
    if let Some(win_id) = state.task_window(&task_name)
        && focused_windows().contains(win_id)
    {
        log_tool_event(
            state,
            &ToolEvent {
                cwd: &req.cwd,
                task_name_hint: hint,
                tool_name: &req.tool_name,
                tool_input: req.tool_input.as_ref(),
                outcome: "handoff_pane",
                auto_approved: None,
                hook: Some("PreToolUse"),
            },
            data_dir,
        );
        let _ = write_passthrough_to_stream(stream, HookProtocol::Agy);
        return;
    }

    // 9. Queue for operator approval in TUI + Telegram (including `ask_question`)
    enqueue_pending_permission(
        state,
        stream,
        req,
        task_name,
        Some(trust_key),
        tg_tx,
        tg_perm_ids,
        perm_id_counter,
        data_dir,
    );
}

fn handle_hook_permission(
    state: &mut ScreenState,
    stream: UnixStream,
    req: PermissionRequest,
    tg_tx: Option<&mpsc::UnboundedSender<telegram::TgOutbound>>,
    tg_perm_ids: &mut HashSet<u64>,
    perm_id_counter: &mut u64,
    data_dir: &std::path::Path,
) {
    let hint = req.task_name_hint.as_deref();
    let task_name =
        state.task_name_for_cwd_or_hint(&req.cwd, hint, TaskName::from(EXO_PERM_KEY.to_string()));
    state.mark_task_active_by_name(&task_name);

    // ── Worktree-scope auto-approval ──────────────────────────────
    // For file-targeting tools, auto-approve if the target is inside
    // the agent's worktree. Outside-worktree ops fall through to the
    // dashboard for operator approval.
    //
    // Use the registered worktree root (not raw cwd) so that agents
    // who cd into a subdirectory still get auto-approval for files
    // anywhere in the worktree.
    const SCOPE_TOOLS: &[&str] = &["Read", "Edit", "Write", "Glob", "Grep"];
    let worktree_root = state.work_dir_for_cwd(&req.cwd, hint);
    if SCOPE_TOOLS.contains(&req.tool_name.as_str()) {
        let target = req
            .tool_input
            .as_ref()
            .and_then(|input| crate::permission::worktree_scope_target(&req.tool_name, input));
        let scope_root = worktree_root.as_deref().unwrap_or(&req.cwd);
        let is_outside = target
            .as_deref()
            .map(|t| crate::permission::is_outside_worktree(scope_root, t))
            .unwrap_or(false); // no target = defaults to cwd = inside
        if !is_outside {
            log_tool_event(
                state,
                &ToolEvent {
                    cwd: &req.cwd,
                    task_name_hint: hint,
                    tool_name: &req.tool_name,
                    tool_input: req.tool_input.as_ref(),
                    outcome: "auto_approved",
                    auto_approved: Some(true),
                    hook: Some("PermissionRequest"),
                },
                data_dir,
            );
            let _ = write_response_to_stream(stream, req.protocol, true, None);
            return;
        }
    }

    // ── Allowed-tool auto-approval ───────────────────────────────
    // For non-file tools (MCP tools, etc.) that are explicitly in the
    // worktree's allowed permissions list, auto-approve them here.
    if let Some(ref wd) = worktree_root {
        let worktree_path = std::path::PathBuf::from(wd);
        if crate::compound_bash::is_tool_allowed(&req.tool_name, &worktree_path) {
            log_tool_event(
                state,
                &ToolEvent {
                    cwd: &req.cwd,
                    task_name_hint: hint,
                    tool_name: &req.tool_name,
                    tool_input: req.tool_input.as_ref(),
                    outcome: "auto_approved",
                    auto_approved: Some(true),
                    hook: Some("PermissionRequest"),
                },
                data_dir,
            );
            let _ = write_response_to_stream(stream, req.protocol, true, None);
            return;
        }
    }

    // ── Bash # auto-approval ────────────────────────────────────
    // Claude Code flags commands containing mid-word # (e.g.
    // `nix run .#bats`) as dangerous before PreToolUse even fires.
    // The PermissionRequest arrives here — auto-approve if the
    // command matches an allowed Bash pattern for the worktree.
    if req.tool_name == "Bash" {
        let command = req
            .tool_input
            .as_ref()
            .and_then(|v| v.get("command"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if command.contains('#')
            && let Some(ref wd) = worktree_root
        {
            let worktree_path = std::path::PathBuf::from(wd);
            if crate::compound_bash::matches_allowed_pattern(command, &worktree_path) {
                log_tool_event(
                    state,
                    &ToolEvent {
                        cwd: &req.cwd,
                        task_name_hint: hint,
                        tool_name: &req.tool_name,
                        tool_input: req.tool_input.as_ref(),
                        outcome: "auto_approved",
                        auto_approved: Some(true),
                        hook: Some("PermissionRequest"),
                    },
                    data_dir,
                );
                let _ = write_response_to_stream(stream, req.protocol, true, None);
                return;
            }
        }
    }

    enqueue_pending_permission(
        state,
        stream,
        req,
        task_name,
        None,
        tg_tx,
        tg_perm_ids,
        perm_id_counter,
        data_dir,
    );
}

#[allow(clippy::too_many_arguments)]
fn enqueue_pending_permission(
    state: &mut ScreenState,
    stream: UnixStream,
    req: PermissionRequest,
    task_name: TaskName,
    trust_key: Option<String>,
    tg_tx: Option<&mpsc::UnboundedSender<telegram::TgOutbound>>,
    tg_perm_ids: &mut HashSet<u64>,
    perm_id_counter: &mut u64,
    data_dir: &std::path::Path,
) {
    let hint = req.task_name_hint.as_deref();
    let hook_label = match req.protocol {
        HookProtocol::Claude => "PermissionRequest",
        HookProtocol::Agy => "PreToolUse",
    };
    let is_askuser_tool = matches!(req.tool_name.as_str(), "AskUserQuestion" | "ask_question");

    // Log the incoming permission request immediately.
    log_tool_event(
        state,
        &ToolEvent {
            cwd: &req.cwd,
            task_name_hint: hint,
            tool_name: &req.tool_name,
            tool_input: req.tool_input.as_ref(),
            outcome: "pending",
            auto_approved: None,
            hook: Some(hook_label),
        },
        data_dir,
    );
    *perm_id_counter += 1;
    let perm_id = *perm_id_counter;
    if let Some(tx) = tg_tx {
        if is_askuser_tool
            && let Some((question, options)) = parse_ask_user_options(req.tool_input.as_ref())
        {
            if let Err(e) = tx.send(telegram::TgOutbound::NewQuestion {
                perm_id,
                task_name: task_name.to_string(),
                question,
                options,
            }) {
                telegram::tg_log(&format!(
                    "WARN: question {perm_id} ({task_name}): failed to send to bot thread: {e}"
                ));
            }
        } else if let Err(e) = tx.send(telegram::TgOutbound::NewPermission {
            perm_id,
            task_name: task_name.to_string(),
            tool_name: req.tool_name.clone(),
            tool_input_summary: req.tool_input_summary.clone(),
        }) {
            telegram::tg_log(&format!(
                "WARN: permission {perm_id} ({task_name}): failed to send to bot thread: {e}"
            ));
        }
        tg_perm_ids.insert(perm_id);
    }
    let (askuser_question, askuser_options) = if is_askuser_tool
        && let Some((q, opts)) = parse_ask_user_options(req.tool_input.as_ref())
    {
        (Some(q), opts)
    } else {
        (None, Vec::new())
    };
    let perm = ActivePermission {
        perm_id,
        stream,
        task_name: task_name.clone(),
        tool_name: req.tool_name,
        tool_input_summary: req.tool_input_summary,
        permission_suggestions: req.permission_suggestions,
        askuser_question,
        askuser_options,
        protocol: req.protocol,
        trust_key,
        tool_call_id: req.tool_call_id,
        created_at: Instant::now(),
    };
    state.permissions.add(perm);
}

/// Handle a single telegram inbound event.
pub(super) async fn dispatch_telegram_event<R: Runtime>(
    state: &mut ScreenState,
    exo_session: &mut AssistantSession,
    app: &ClatApp<R>,
    tg_msg: telegram::TgInbound,
) {
    match tg_msg {
        telegram::TgInbound::PermissionDecision { perm_id, action } => {
            let task_name = state
                .permissions
                .iter()
                .find(|(_, queue)| queue.iter().any(|p| p.perm_id == perm_id))
                .map(|(name, _)| name.clone());
            if let Some(name) = task_name
                && state
                    .permissions
                    .peek(&name)
                    .is_some_and(|front| front.perm_id == perm_id)
                && let Some(perm) = state.permissions.take(&name)
            {
                let allow = !matches!(action, telegram::PermAction::Deny);
                let suggestions = if matches!(action, telegram::PermAction::Trust) {
                    if let Some(trust_key) = perm.trust_key {
                        state.permissions.add_trusted_rule(&name, trust_key);
                    }
                    Some(perm.permission_suggestions.clone())
                } else {
                    None
                };
                let _ = write_response_to_stream(
                    perm.stream,
                    perm.protocol,
                    allow,
                    suggestions.as_deref(),
                );
            }
        }
        telegram::TgInbound::QuestionAnswer { perm_id, answer } => {
            let task_name = state
                .permissions
                .iter()
                .find(|(_, queue)| queue.iter().any(|p| p.perm_id == perm_id))
                .map(|(name, _)| name.clone());
            if let Some(name) = task_name
                && state
                    .permissions
                    .peek(&name)
                    .is_some_and(|front| front.perm_id == perm_id)
                && let Some(perm) = state.permissions.take(&name)
            {
                let _ = write_askuser_response(perm.stream, perm.protocol, &answer);
            }
        }
        telegram::TgInbound::ExoMessage { text } => {
            let ps = &mut state.exo;
            if ps.is_streaming()
                && let Some(persist_text) = ps.finish_streaming()
            {
                let _ = app
                    .insert_session_message(None, MessageRole::Assistant, &persist_text)
                    .await;
            }
            let _ = app
                .insert_session_message(None, MessageRole::User, &text)
                .await;
            let session_id = ps.session_id().map(|s| s.to_string());
            ps.add_user_message(text.clone());
            exo_session.send_message(&text, session_id.as_deref());
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn tick_refresh<R: Runtime>(
    state: &mut ScreenState,
    project_contexts: &mut HashMap<ProjectId, ProjectContext>,
    app: &ClatApp<R>,
    tg_tx: Option<&mpsc::UnboundedSender<telegram::TgOutbound>>,
    tg_perm_ids: &mut HashSet<u64>,
    assistant_tx: &mpsc::UnboundedSender<(SessionKey, AssistantEvent)>,
    skip_permissions: bool,
) {
    // Initialize PM sessions for any newly created projects.
    if let Ok(projects) = app.list_projects().await {
        for project in &projects {
            if let std::collections::hash_map::Entry::Vacant(e) = project_contexts.entry(project.id)
            {
                let ctx = super::init_project_context(
                    state,
                    app,
                    &project.id,
                    project.name.as_str(),
                    assistant_tx.clone(),
                    skip_permissions,
                )
                .await;
                e.insert(ctx);
            }
        }
    }

    if let Ok(tasks) = app.list_visible(state.active_project_id.as_ref()).await {
        state.refresh_tasks(tasks);
    }
    // Update global task→project mapping and drain stale permissions.
    let all_active = app.list_active().await.unwrap_or_default();
    let all_running_names: HashSet<TaskName> = all_active.iter().map(|t| t.name.clone()).collect();
    let projects_map = all_active
        .iter()
        .map(|t| (t.name.clone(), t.project_id))
        .collect();
    let work_dirs = all_active
        .iter()
        .filter_map(|t| t.work_dir.as_ref().map(|wd| (t.name.clone(), wd.clone())))
        .collect();
    let skills_map = all_active
        .iter()
        .map(|t| (t.name.clone(), t.skill_name.clone()))
        .collect();
    let windows_map = all_active
        .iter()
        .filter_map(|t| t.tmux_window.as_ref().map(|w| (t.name.clone(), w.clone())))
        .collect();
    state.update_global_task_mappings(projects_map, work_dirs, skills_map, windows_map);
    for perm in state.permissions.drain_stale(&all_running_names) {
        if tg_perm_ids.remove(&perm.perm_id) {
            notify_tg_resolved(tg_tx, perm.perm_id, "⚪ Expired (task ended)");
        }
        let _ = write_response_to_stream(perm.stream, perm.protocol, false, None);
    }
    if state.permissions.has_pending_agy() {
        // 1. If the operator switched tmux focus to a task's window, immediately
        //    release its pending `agy` PreToolUse hook with pass-through so `agy`
        //    displays its native in-pane approval prompt.
        let focused_windows = app.focused_windows();
        if !focused_windows.is_empty() {
            let focused_tasks = state.task_names_for_windows(&focused_windows);
            for perm in state.permissions.drain_agy_for_tasks(&focused_tasks) {
                if tg_perm_ids.remove(&perm.perm_id) {
                    notify_tg_resolved(tg_tx, perm.perm_id, "👁 Handed off to pane");
                }
                let _ = write_passthrough_to_stream(perm.stream, perm.protocol);
            }
        }
        // 2. Expire any `agy` permissions older than TTL cleanly (pass-through
        //    to `agy`'s native prompt) well before `agy`'s hook deadline.
        for perm in state.permissions.drain_expired_agy(agy_perm_ttl()) {
            if tg_perm_ids.remove(&perm.perm_id) {
                notify_tg_resolved(tg_tx, perm.perm_id, "⏱ Timed out — handed off to pane");
            }
            let _ = write_passthrough_to_stream(perm.stream, perm.protocol);
        }
    }
    let active = state.active_state_mut();
    active.task_list.update_window_numbers(app.window_numbers());
    // Update selected messages and live output for detail view
    if let Some(task) = active.task_list.selected_task() {
        let chat = ChatId::Task(task.id);
        let is_running = task.status.is_running();
        let pane = task.tmux_pane.clone();
        if let Ok(messages) = app.messages(&chat).await {
            active.task_list.set_selected_messages(messages);
        }
        if is_running {
            active.task_list.set_live_output(
                pane.as_ref()
                    .map(|p| p.as_str())
                    .and_then(|p| app.capture_pane(p)),
            );
        } else {
            active.task_list.set_live_output(None);
        }
    } else {
        active.task_list.clear_selected_messages();
        active.task_list.set_live_output(None);
    }
}

pub(super) fn detect_vanished_perms(
    state: &ScreenState,
    tg_tx: Option<&mpsc::UnboundedSender<telegram::TgOutbound>>,
    tg_perm_ids: &mut HashSet<u64>,
) {
    if tg_perm_ids.is_empty() {
        return;
    }
    let still_pending = state.permissions.all_perm_ids();
    let vanished: Vec<u64> = tg_perm_ids
        .iter()
        .filter(|id| !still_pending.contains(id))
        .copied()
        .collect();
    for id in &vanished {
        notify_tg_resolved(tg_tx, *id, "✅ Resolved in pane");
        tg_perm_ids.remove(id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use tempfile::TempDir;

    fn test_screen_state() -> ScreenState {
        let exo = super::super::state::ProjectState::new(
            super::super::chat::AssistantChat::new(),
            Vec::new(),
        );
        ScreenState::new(exo, super::super::keybindings::Keybindings::default())
    }

    fn make_agy_req(
        cwd: &str,
        task_hint: Option<&str>,
        tool_name: &str,
        tool_input: serde_json::Value,
    ) -> PermissionRequest {
        PermissionRequest {
            tool_name: tool_name.to_string(),
            tool_input: Some(tool_input),
            tool_input_summary: String::new(),
            cwd: cwd.to_string(),
            permission_suggestions: Vec::new(),
            task_name_hint: task_hint.map(|s| s.to_string()),
            protocol: HookProtocol::Agy,
            tool_call_id: Some("call-1".to_string()),
        }
    }

    #[test]
    fn agy_pretool_passes_through_untracked_sessions_without_queuing() {
        let data_dir = TempDir::new().unwrap();
        let mut state = test_screen_state();
        let (server, mut client) = UnixStream::pair().unwrap();
        let mut tg_ids = HashSet::new();
        let mut counter = 0;

        let req = make_agy_req(
            "/some/unrelated/repo",
            None,
            "run_command",
            serde_json::json!({"CommandLine": "ls -la"}),
        );
        handle_agy_pretool(
            &mut state,
            server,
            req,
            false,
            HashSet::new,
            None,
            &mut tg_ids,
            &mut counter,
            data_dir.path(),
        );

        let mut resp = String::new();
        client.read_to_string(&mut resp).unwrap();
        assert_eq!(resp, r#"{"decision":"allow"}"#);
        assert!(state.permissions.task_names_with_pending().is_empty());
    }

    #[test]
    fn agy_pretool_hands_off_immediately_when_task_window_is_focused() {
        let wt = TempDir::new().unwrap();
        let data_dir = TempDir::new().unwrap();
        let mut state = test_screen_state();
        let task = TaskName::from("eng".to_string());
        let win = WindowId::from("@42".to_string());
        state.update_global_task_mappings(
            HashMap::new(),
            vec![(task.clone(), wt.path().display().to_string())],
            HashMap::new(),
            [(task.clone(), win.clone())].into_iter().collect(),
        );

        let (server, mut client) = UnixStream::pair().unwrap();
        let mut tg_ids = HashSet::new();
        let mut counter = 0;
        let req = make_agy_req(
            wt.path().to_str().unwrap(),
            Some("eng"),
            "run_command",
            serde_json::json!({"CommandLine": "perl -e 'print 1'"}),
        );
        handle_agy_pretool(
            &mut state,
            server,
            req,
            false,
            || [win.clone()].into_iter().collect(),
            None,
            &mut tg_ids,
            &mut counter,
            data_dir.path(),
        );

        let mut resp = String::new();
        client.read_to_string(&mut resp).unwrap();
        assert_eq!(resp, r#"{"decision":"allow"}"#);
        assert!(state.permissions.task_names_with_pending().is_empty());
    }

    #[test]
    fn agy_pretool_queues_when_task_window_is_not_focused() {
        let wt = TempDir::new().unwrap();
        let data_dir = TempDir::new().unwrap();
        let mut state = test_screen_state();
        let task = TaskName::from("eng".to_string());
        let win = WindowId::from("@42".to_string());
        state.update_global_task_mappings(
            HashMap::new(),
            vec![(task.clone(), wt.path().display().to_string())],
            HashMap::new(),
            [(task.clone(), win)].into_iter().collect(),
        );

        let (server, _client) = UnixStream::pair().unwrap();
        let mut tg_ids = HashSet::new();
        let mut counter = 0;
        let req = make_agy_req(
            wt.path().to_str().unwrap(),
            Some("eng"),
            "run_command",
            serde_json::json!({"CommandLine": "perl -e 'print 1'"}),
        );
        handle_agy_pretool(
            &mut state,
            server,
            req,
            false,
            || [WindowId::from("@0".to_string())].into_iter().collect(),
            None,
            &mut tg_ids,
            &mut counter,
            data_dir.path(),
        );

        let queued = state.permissions.peek(&task).unwrap();
        assert_eq!(queued.tool_call_id.as_deref(), Some("call-1"));
        assert_eq!(queued.protocol, HookProtocol::Agy);
    }

    #[test]
    fn agy_pretool_auto_approves_relative_file_read_inside_worktree() {
        let wt = TempDir::new().unwrap();
        std::fs::create_dir_all(wt.path().join("src")).unwrap();
        std::fs::write(wt.path().join("src/main.rs"), "fn main() {}").unwrap();
        let data_dir = TempDir::new().unwrap();
        let mut state = test_screen_state();
        let task = TaskName::from("eng".to_string());
        state.update_global_task_mappings(
            HashMap::new(),
            vec![(task.clone(), wt.path().display().to_string())],
            HashMap::new(),
            HashMap::new(),
        );

        let (server, mut client) = UnixStream::pair().unwrap();
        let mut tg_ids = HashSet::new();
        let mut counter = 0;
        let req = make_agy_req(
            wt.path().to_str().unwrap(),
            Some("eng"),
            "read_file",
            serde_json::json!({"Path": "src/main.rs"}),
        );
        handle_agy_pretool(
            &mut state,
            server,
            req,
            false,
            HashSet::new,
            None,
            &mut tg_ids,
            &mut counter,
            data_dir.path(),
        );

        let mut resp = String::new();
        client.read_to_string(&mut resp).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&resp).unwrap();
        assert_eq!(parsed["decision"], "auto_approve");
        assert!(state.permissions.task_names_with_pending().is_empty());
    }
}
