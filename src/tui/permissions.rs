use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use crate::permission::HookProtocol;
use crate::primitives::{ProjectId, TaskName};
use crate::project::Project;

pub struct ActivePermission {
    pub perm_id: u64,
    pub stream: UnixStream,
    pub task_name: TaskName,
    pub tool_name: String,
    pub tool_input_summary: String,
    pub permission_suggestions: Vec<serde_json::Value>,
    /// AskUser question text (set when tool_name == "AskUserQuestion" or "ask_question").
    pub askuser_question: Option<String>,
    /// AskUser options (label, description pairs).
    pub askuser_options: Vec<(String, String)>,
    /// Originating hook protocol (Claude PermissionRequest vs Agy PreToolUse).
    pub protocol: HookProtocol,
    /// Optional trust key remembered in `PermissionStore` when the user trusts (`Ctrl+T`).
    pub trust_key: Option<String>,
    /// Optional tool call ID (e.g. `agy` `toolCall.id`) for correlating `PostToolUse`.
    pub tool_call_id: Option<String>,
    /// Monotonic timestamp when this permission was enqueued (for TTL expiry).
    pub created_at: Instant,
}

impl ActivePermission {
    pub fn is_askuser(&self) -> bool {
        self.askuser_question.is_some()
    }
}

/// Manages pending permission requests keyed by task name.
pub struct PermissionStore {
    inner: HashMap<TaskName, VecDeque<ActivePermission>>,
    /// Per-task session-trusted rules (used for `agy` where `PreToolUse`
    /// evaluates trust locally in addition to returning `permissionOverrides`).
    trusted_rules: HashMap<TaskName, HashSet<String>>,
}

impl PermissionStore {
    pub fn new() -> Self {
        Self {
            inner: HashMap::new(),
            trusted_rules: HashMap::new(),
        }
    }

    pub fn add_trusted_rule(&mut self, task_name: &TaskName, key: String) {
        self.trusted_rules
            .entry(task_name.clone())
            .or_default()
            .insert(key);
    }

    pub fn is_trusted(&self, task_name: &TaskName, key: &str) -> bool {
        self.trusted_rules
            .get(task_name)
            .is_some_and(|set| set.contains(key))
    }

    pub fn add(&mut self, perm: ActivePermission) {
        self.inner
            .entry(perm.task_name.clone())
            .or_default()
            .push_back(perm);
    }

    pub fn take(&mut self, name: &TaskName) -> Option<ActivePermission> {
        let queue = self.inner.get_mut(name)?;
        let perm = queue.pop_front();
        if queue.is_empty() {
            self.inner.remove(name);
        }
        perm
    }

    /// Take the pending permission matching `tool_call_id` (when provided),
    /// or fall back to FIFO `take` when `tool_call_id` is `None`.
    ///
    /// When `tool_call_id` is `Some` and no queued entry matches it, returns
    /// `None` so a late `PostToolUse` for an already-released tool call never
    /// pops an unrelated pending permission.
    pub fn take_matching(
        &mut self,
        name: &TaskName,
        tool_call_id: Option<&str>,
    ) -> Option<ActivePermission> {
        let Some(id) = tool_call_id else {
            return self.take(name);
        };
        let queue = self.inner.get_mut(name)?;
        let pos = queue
            .iter()
            .position(|p| p.tool_call_id.as_deref() == Some(id))?;
        let perm = queue.remove(pos);
        if queue.is_empty() {
            self.inner.remove(name);
        }
        perm
    }

    /// Whether any `HookProtocol::Agy` permission is currently pending.
    pub fn has_pending_agy(&self) -> bool {
        self.inner
            .values()
            .any(|q| q.iter().any(|p| p.protocol == HookProtocol::Agy))
    }

    /// Remove and return all pending `HookProtocol::Agy` permissions for the
    /// given task names (used when the operator switches tmux focus to a task's
    /// pane so `agy` can display its native in-pane approval prompt).
    pub fn drain_agy_for_tasks(&mut self, tasks: &HashSet<TaskName>) -> Vec<ActivePermission> {
        let mut drained = Vec::new();
        for name in tasks {
            if let Some(queue) = self.inner.get_mut(name) {
                let mut remaining = VecDeque::with_capacity(queue.len());
                for perm in queue.drain(..) {
                    if perm.protocol == HookProtocol::Agy {
                        drained.push(perm);
                    } else {
                        remaining.push_back(perm);
                    }
                }
                if remaining.is_empty() {
                    self.inner.remove(name);
                } else {
                    *queue = remaining;
                }
            }
        }
        drained
    }

    /// Remove and return all pending `HookProtocol::Agy` permissions whose age
    /// has reached or exceeded `ttl`.
    pub fn drain_expired_agy(&mut self, ttl: Duration) -> Vec<ActivePermission> {
        let mut drained = Vec::new();
        let mut empty_keys = Vec::new();
        for (name, queue) in &mut self.inner {
            let mut remaining = VecDeque::with_capacity(queue.len());
            for perm in queue.drain(..) {
                if perm.protocol == HookProtocol::Agy && perm.created_at.elapsed() >= ttl {
                    drained.push(perm);
                } else {
                    remaining.push_back(perm);
                }
            }
            if remaining.is_empty() {
                empty_keys.push(name.clone());
            } else {
                *queue = remaining;
            }
        }
        for key in empty_keys {
            self.inner.remove(&key);
        }
        drained
    }

    pub fn peek(&self, name: &TaskName) -> Option<&ActivePermission> {
        self.inner.get(name)?.front()
    }

    /// Sorted list of task names that have pending permissions.
    pub fn task_names_with_pending(&self) -> Vec<TaskName> {
        let mut names: Vec<TaskName> = self.inner.keys().cloned().collect();
        names.sort_by(|a, b| a.as_str().cmp(b.as_str()));
        names
    }

    /// Remove and return all permissions for task names that don't correspond
    /// to any globally running task. The "exo" key is always preserved.
    pub fn drain_stale(&mut self, all_running_names: &HashSet<TaskName>) -> Vec<ActivePermission> {
        let stale_keys: Vec<TaskName> = self
            .inner
            .keys()
            .filter(|k| k.as_str() != "exo" && !all_running_names.contains(*k))
            .cloned()
            .collect();

        let mut stale = Vec::new();
        for key in stale_keys {
            if let Some(queue) = self.inner.remove(&key) {
                stale.extend(queue);
            }
        }
        stale
    }

    /// Drain all permissions (used on shutdown).
    pub fn drain_all(
        &mut self,
    ) -> impl Iterator<Item = (TaskName, VecDeque<ActivePermission>)> + '_ {
        self.inner.drain()
    }

    /// All perm IDs currently tracked.
    pub fn all_perm_ids(&self) -> HashSet<u64> {
        self.inner
            .values()
            .flat_map(|q| q.iter().map(|p| p.perm_id))
            .collect()
    }

    /// Count pending permissions only for tasks in the given project.
    /// "exo" key belongs to the default (no-project) scope.
    pub fn count_for_project(
        &self,
        current_pid: Option<&ProjectId>,
        global_task_projects: &HashMap<TaskName, Option<ProjectId>>,
    ) -> usize {
        self.inner
            .iter()
            .filter(|(task_name, _)| is_in_project(task_name, current_pid, global_task_projects))
            .map(|(_, queue)| queue.len())
            .sum()
    }

    /// Count pending AskUser permissions in the given project.
    pub fn askuser_count_for_project(
        &self,
        current_pid: Option<&ProjectId>,
        global_task_projects: &HashMap<TaskName, Option<ProjectId>>,
    ) -> usize {
        self.inner
            .iter()
            .filter(|(task_name, _)| is_in_project(task_name, current_pid, global_task_projects))
            .map(|(_, queue)| queue.iter().filter(|p| p.is_askuser()).count())
            .sum()
    }

    /// Count pending permissions for tasks NOT in the current project.
    /// Returns a vec of (project_name_or_default, count) for display.
    pub fn other_project_counts(
        &self,
        current_pid: Option<&ProjectId>,
        global_task_projects: &HashMap<TaskName, Option<ProjectId>>,
        projects: &[Project],
    ) -> Vec<(String, usize)> {
        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        for (task_name, queue) in &self.inner {
            let task_pid = global_task_projects
                .get(task_name)
                .and_then(|pid| pid.as_ref());
            if task_pid != current_pid {
                let label = if let Some(pid) = task_pid {
                    projects
                        .iter()
                        .find(|p| p.id == *pid)
                        .map(|p| p.name.as_str().to_string())
                        .unwrap_or_else(|| "?".to_string())
                } else {
                    "default".to_string()
                };
                *counts.entry(label).or_default() += queue.len();
            }
        }
        counts.into_iter().collect()
    }

    /// Direct access to the inner map (for iteration in Telegram handlers, widgets, etc.)
    pub fn get(&self, name: &TaskName) -> Option<&VecDeque<ActivePermission>> {
        self.inner.get(name)
    }

    /// Iterate over all task→queue pairs.
    pub fn iter(&self) -> impl Iterator<Item = (&TaskName, &VecDeque<ActivePermission>)> {
        self.inner.iter()
    }
}

/// Helper: does this task name belong to the given project?
fn is_in_project(
    task_name: &TaskName,
    current_pid: Option<&ProjectId>,
    global_task_projects: &HashMap<TaskName, Option<ProjectId>>,
) -> bool {
    if task_name.as_str() == "exo" {
        current_pid.is_none()
    } else {
        let task_pid = global_task_projects
            .get(task_name)
            .and_then(|pid| pid.as_ref());
        task_pid == current_pid
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_perm(
        perm_id: u64,
        task: &str,
        protocol: HookProtocol,
        tool_call_id: Option<&str>,
        created_at: Instant,
    ) -> (ActivePermission, UnixStream) {
        let (a, b) = UnixStream::pair().unwrap();
        let perm = ActivePermission {
            perm_id,
            stream: a,
            task_name: TaskName::from(task.to_string()),
            tool_name: "run_command".to_string(),
            tool_input_summary: "ls".to_string(),
            permission_suggestions: Vec::new(),
            askuser_question: None,
            askuser_options: Vec::new(),
            protocol,
            trust_key: None,
            tool_call_id: tool_call_id.map(|s| s.to_string()),
            created_at,
        };
        (perm, b)
    }

    #[test]
    fn take_matching_correlates_tool_call_id_and_ignores_stale_ids() {
        let mut store = PermissionStore::new();
        let task = TaskName::from("eng".to_string());
        let (p1, _s1) = make_perm(1, "eng", HookProtocol::Agy, Some("c1"), Instant::now());
        let (p2, _s2) = make_perm(2, "eng", HookProtocol::Agy, Some("c2"), Instant::now());
        store.add(p1);
        store.add(p2);

        // Stale/unmatched ID must not pop anything
        assert!(store.take_matching(&task, Some("c0")).is_none());
        assert_eq!(store.get(&task).unwrap().len(), 2);

        // Matching c2 removes only c2
        let taken = store.take_matching(&task, Some("c2")).unwrap();
        assert_eq!(taken.perm_id, 2);
        assert_eq!(store.peek(&task).unwrap().perm_id, 1);

        // None falls back to FIFO
        let taken = store.take_matching(&task, None).unwrap();
        assert_eq!(taken.perm_id, 1);
        assert!(store.get(&task).is_none());
    }

    #[test]
    fn drain_agy_for_tasks_only_releases_focused_agy_permissions() {
        let mut store = PermissionStore::new();
        let (p_agy, _s1) = make_perm(1, "t1", HookProtocol::Agy, Some("c1"), Instant::now());
        let (p_claude, _s2) = make_perm(2, "t1", HookProtocol::Claude, None, Instant::now());
        let (p_other, _s3) = make_perm(3, "t2", HookProtocol::Agy, Some("c2"), Instant::now());
        store.add(p_agy);
        store.add(p_claude);
        store.add(p_other);

        let focused: HashSet<TaskName> = [TaskName::from("t1".to_string())].into_iter().collect();
        let drained = store.drain_agy_for_tasks(&focused);
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].perm_id, 1);

        // Claude perm on t1 and Agy perm on t2 remain untouched
        assert_eq!(
            store
                .peek(&TaskName::from("t1".to_string()))
                .unwrap()
                .perm_id,
            2
        );
        assert_eq!(
            store
                .peek(&TaskName::from("t2".to_string()))
                .unwrap()
                .perm_id,
            3
        );
    }

    #[test]
    fn drain_expired_agy_only_expires_old_agy_permissions() {
        let mut store = PermissionStore::new();
        let old = Instant::now() - Duration::from_secs(130);
        let fresh = Instant::now();
        let (p_old_agy, _s1) = make_perm(1, "t1", HookProtocol::Agy, Some("c1"), old);
        let (p_fresh_agy, _s2) = make_perm(2, "t1", HookProtocol::Agy, Some("c2"), fresh);
        let (p_old_claude, _s3) = make_perm(3, "t2", HookProtocol::Claude, None, old);
        store.add(p_old_agy);
        store.add(p_fresh_agy);
        store.add(p_old_claude);

        let drained = store.drain_expired_agy(Duration::from_secs(120));
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].perm_id, 1);
        assert_eq!(
            store
                .peek(&TaskName::from("t1".to_string()))
                .unwrap()
                .perm_id,
            2
        );
        assert_eq!(
            store
                .peek(&TaskName::from("t2".to_string()))
                .unwrap()
                .perm_id,
            3
        );
    }
}
