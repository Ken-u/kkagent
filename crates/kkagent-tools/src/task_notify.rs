//! Push-based background task notifications (the "task contract").
//!
//! Background tasks (`Agent` subagents, background Bash shells) must not be
//! discovered by polling: completions are pushed into the conversation as
//! `<task-notification>` blocks at the next model step, the same pattern
//! Claude Code uses (`enqueueTaskNotification` → message queue → next step).
//!
//! One process-global hub is keyed by session id, so it works as a completion
//! router for the `SubagentManager` sink (which only knows the parent session
//! id) without threading a per-session handle through every tool constructor:
//!
//! - tools call [`TaskNotificationHub::track`] when they launch a task;
//! - completion sinks call [`TaskNotificationHub::push_notification`]
//!   (or the typed helpers) when a task reaches a terminal state;
//! - a queued notification fires the host-registered wake hook
//!   ([`TaskNotificationHub::set_wake_hook`]) so an idle session is woken
//!   with a short turn that drains it — without the hook the notification
//!   would sit in the hub until the next unrelated user input;
//! - the agent loop drains a session's notifications before every model step;
//! - a synchronous result delivery (`Agent` sync wait, `TaskOutput` fetch)
//!   calls [`TaskNotificationHub::consume`] so the notification is not
//!   duplicated later.
//!
//! Notifications for a session that finishes while idle are kept until the
//! session's next turn starts (Claude Code's `later` priority) — they are
//! never dropped.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};

/// How much of a finished task's output rides along in the notification.
const SUMMARY_EXCERPT_CHARS: usize = 800;

/// Which tool family a tracked background task belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskKind {
    Agent,
    Bash,
}

impl TaskKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Agent => "agent",
            Self::Bash => "bash",
        }
    }
}

/// One delivered background-task completion.
#[derive(Debug, Clone)]
pub struct TaskNotification {
    pub task_id: String,
    pub kind: TaskKind,
    /// `completed` | `failed` | `timed_out`
    pub status: String,
    pub description: String,
    /// Trailing excerpt of the task output, when available.
    pub summary: Option<String>,
}

struct TrackedTask {
    session_id: String,
    kind: TaskKind,
    description: String,
    /// Set when the task reached a terminal state; cleared when the
    /// notification is drained or consumed.
    notification: Option<TaskNotification>,
}

/// Token spend reported by a delegated run (a subagent) that belongs to the
/// parent session's accounting.
///
/// A subagent owns its own `UsageService` and never sees the parent's — the
/// parent's `Session` sits in the agent loop for the whole turn. The hub is
/// already the process-wide, session-keyed channel back to the owner, so the
/// spend rides the same route the completion notification does.
///
/// `calls` is the child's LLM call count (its `steps`), not a hard-coded 1:
/// one subagent run is many calls, and `/usage` shows per-location call
/// counts.
#[derive(Debug, Clone)]
pub struct DelegatedUsage {
    pub model: String,
    pub calls: u64,
    pub model_usage: kkagent_protocol::TokenUsage,
}

/// Pre-change file snapshot metadata reported by a delegated run (subagent)
/// whose checkpoint blobs were written directly into the owning parent
/// session's checkpoint store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DelegatedFileChange {
    pub path: std::path::PathBuf,
    /// Content hash in the parent's checkpoint blob dir; `None` = file did not exist before.
    pub blob: Option<String>,
    /// Original file length in bytes.
    pub bytes: u64,
}

/// Host-registered callback fired whenever a notification is queued, so an
/// idle session can be woken to deliver it. The hub itself stays
/// runtime-agnostic and cannot depend on kkagent-core; the host (kkagent's
/// server state) installs the implementation. Receives the target session id.
pub type WakeHook = Arc<dyn Fn(&str) + Send + Sync>;

#[derive(Default)]
struct HubInner {
    tasks: HashMap<String, TrackedTask>,
    /// Secondary index so session-scoped lookups (`has_pending`,
    /// `drain_notifications`, `running_for`) don't scan every other
    /// session's entries too (issues/bash_background_issues.md #5).
    by_session: HashMap<String, HashSet<String>>,
    /// Sessions explicitly torn down (`forget_session`). A task finishing
    /// after its session was destroyed would otherwise re-register an
    /// entry nobody ever drains (`push_notification`'s fallback path);
    /// entries for forgotten sessions are dropped instead. Session ids are
    /// UUIDs and never reused, so this set never masks a live session.
    forgotten: HashSet<String>,
    /// See [`TaskNotificationHub::set_wake_hook`].
    wake_hook: Option<WakeHook>,
    /// See [`TaskNotificationHub::set_delegated_usage_hook`].
    usage_hook: Option<WakeHook>,
    /// Spend reported by delegated runs, waiting for the owning session's
    /// next drain. Separate from `tasks` because it is per session, not per
    /// task: the parent only needs a sum, and the child entry is gone by the
    /// time the parent gets to it.
    delegated_usage: HashMap<String, Vec<DelegatedUsage>>,
    /// Host-registered callback fired when delegated file changes arrive.
    file_changes_hook: Option<WakeHook>,
    /// Pre-change file snapshots reported by delegated runs, waiting for the
    /// owning root session's next drain.
    delegated_file_changes: HashMap<String, Vec<DelegatedFileChange>>,
    /// Maps an ephemeral subagent session id (`sub-<agent_id>`) to its root
    /// owner `(root_session_id, root_session_dir)` so nested subagents write
    /// checkpoint blobs directly into the root store and report straight to it.
    delegated_checkpoint_roots: HashMap<String, (String, std::path::PathBuf)>,
}

impl HubInner {
    fn index_insert(&mut self, session_id: &str, task_id: &str) {
        self.by_session
            .entry(session_id.to_string())
            .or_default()
            .insert(task_id.to_string());
    }

    /// Remove `task_id` from whichever session bucket it's indexed under.
    /// Used when a task moves session (rare: fallback entries created by
    /// `push_notification` before `track`) or is removed entirely.
    fn index_remove(&mut self, session_id: &str, task_id: &str) {
        if let Some(bucket) = self.by_session.get_mut(session_id) {
            bucket.remove(task_id);
            if bucket.is_empty() {
                self.by_session.remove(session_id);
            }
        }
    }
}

/// Session-keyed registry of background tasks and their pending completion
/// notifications. Cheap to clone; use [`global_hub`] for the process-wide
/// instance.
#[derive(Clone, Default)]
pub struct TaskNotificationHub {
    inner: Arc<Mutex<HubInner>>,
}

impl TaskNotificationHub {
    /// Record a freshly launched background task so the turn-end reminder can
    /// report it while it runs. No-op for sessions torn down by
    /// [`TaskNotificationHub::forget_session`].
    pub fn track(&self, session_id: &str, task_id: &str, kind: TaskKind, description: &str) {
        let mut inner = match self.inner.lock() {
            Ok(inner) => inner,
            Err(poisoned) => poisoned.into_inner(),
        };
        if inner.forgotten.contains(session_id) {
            return;
        }
        inner.tasks.insert(
            task_id.to_string(),
            TrackedTask {
                session_id: session_id.to_string(),
                kind,
                description: description.to_string(),
                notification: None,
            },
        );
        inner.index_insert(session_id, task_id);
    }

    /// Forget a task entirely (explicit stop / external cleanup) without
    /// delivering a notification.
    pub fn untrack(&self, task_id: &str) {
        let mut inner = match self.inner.lock() {
            Ok(inner) => inner,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(task) = inner.tasks.remove(task_id) {
            inner.index_remove(&task.session_id, task_id);
        }
    }

    /// Atomically remove `task_id` *only if* it has no undelivered
    /// notification. Returns `false` (leaving the entry intact) when a
    /// notification raced in between the caller's earlier `has_notification`
    /// filter and this call, so history eviction can never destroy a
    /// completion the owning session hasn't seen (issues/bash_background_issues.md #5).
    /// Absent ids count as removed and return `true`.
    pub fn untrack_if_no_pending(&self, task_id: &str) -> bool {
        let mut inner = match self.inner.lock() {
            Ok(inner) => inner,
            Err(poisoned) => poisoned.into_inner(),
        };
        match inner.tasks.get(task_id) {
            Some(task) if task.notification.is_some() => false,
            Some(_) => {
                let task = inner
                    .tasks
                    .remove(task_id)
                    .expect("entry checked present above");
                inner.index_remove(&task.session_id, task_id);
                true
            }
            None => true,
        }
    }

    /// Drop every entry (running or with an undelivered notification)
    /// belonging to `session_id`. Call this when a session is destroyed so
    /// its background-task bookkeeping doesn't live on forever in the hub
    /// (issues/bash_background_issues.md #5). The session is also marked
    /// forgotten, so tasks finishing *after* the teardown (their drivers may
    /// take a moment to observe cancellation) don't re-register entries.
    pub fn forget_session(&self, session_id: &str) {
        let mut inner = match self.inner.lock() {
            Ok(inner) => inner,
            Err(poisoned) => poisoned.into_inner(),
        };
        inner.forgotten.insert(session_id.to_string());
        if let Some(task_ids) = inner.by_session.remove(session_id) {
            for task_id in task_ids {
                inner.tasks.remove(&task_id);
            }
        }
        inner.delegated_usage.remove(session_id);
        inner.delegated_file_changes.remove(session_id);
        inner.delegated_checkpoint_roots.remove(session_id);
    }

    /// Report a delegated run's token spend to the session that owns it.
    ///
    /// Queued rather than applied directly: the parent's `Session` is inside
    /// the agent loop for the whole turn, so nothing but the loop itself may
    /// touch its `UsageService`. The loop drains this before every model step
    /// (same place it drains task notifications), which also keeps the
    /// numbers off the wire until there is an event to carry them.
    ///
    /// Dropped for a torn-down session, matching `push_notification`.
    ///
    /// Fires the host-registered usage hook (outside the hub lock) so an
    /// **idle** session absorbs the spend immediately. A busy session needs
    /// no hook — its agent loop drains the hub before every model step.
    pub fn report_delegated_usage(&self, session_id: &str, usage: DelegatedUsage) {
        let hook = {
            let mut inner = match self.inner.lock() {
                Ok(inner) => inner,
                Err(poisoned) => poisoned.into_inner(),
            };
            if inner.forgotten.contains(session_id) {
                return;
            }
            inner
                .delegated_usage
                .entry(session_id.to_string())
                .or_default()
                .push(usage);
            inner.usage_hook.clone()
        };
        if let Some(hook) = hook {
            hook(session_id);
        }
    }

    /// Take (and clear) every delegated-usage report queued for `session_id`.
    pub fn drain_delegated_usage(&self, session_id: &str) -> Vec<DelegatedUsage> {
        let mut inner = match self.inner.lock() {
            Ok(inner) => inner,
            Err(poisoned) => poisoned.into_inner(),
        };
        inner.delegated_usage.remove(session_id).unwrap_or_default()
    }

    /// Register a subagent session's resolved root owner and checkpoint dir so
    /// any nested grandchild resolves straight to the root session.
    pub fn register_delegated_checkpoint_root(
        &self,
        child_session_id: &str,
        root_session_id: String,
        root_session_dir: std::path::PathBuf,
    ) {
        let mut inner = match self.inner.lock() {
            Ok(inner) => inner,
            Err(poisoned) => poisoned.into_inner(),
        };
        inner.delegated_checkpoint_roots.insert(
            child_session_id.to_string(),
            (root_session_id, root_session_dir),
        );
    }

    /// Clear a finished subagent session's checkpoint-root mapping.
    pub fn unregister_delegated_checkpoint_root(&self, child_session_id: &str) {
        let mut inner = match self.inner.lock() {
            Ok(inner) => inner,
            Err(poisoned) => poisoned.into_inner(),
        };
        inner.delegated_checkpoint_roots.remove(child_session_id);
    }

    /// Resolve `session_id` to its root checkpoint owner `(root_id, root_dir)`
    /// if it is itself a registered subagent session.
    pub fn resolve_delegated_checkpoint_root(
        &self,
        session_id: &str,
    ) -> Option<(String, std::path::PathBuf)> {
        let inner = match self.inner.lock() {
            Ok(inner) => inner,
            Err(poisoned) => poisoned.into_inner(),
        };
        inner.delegated_checkpoint_roots.get(session_id).cloned()
    }

    /// Report pre-change file snapshots recorded by a delegated run so the
    /// owning root session can undo them alongside its own writes.
    ///
    /// Dropped for a torn-down session or empty list.
    pub fn report_delegated_file_changes(
        &self,
        session_id: &str,
        changes: Vec<DelegatedFileChange>,
    ) {
        if changes.is_empty() {
            return;
        }
        let hook = {
            let mut inner = match self.inner.lock() {
                Ok(inner) => inner,
                Err(poisoned) => poisoned.into_inner(),
            };
            if inner.forgotten.contains(session_id) {
                return;
            }
            inner
                .delegated_file_changes
                .entry(session_id.to_string())
                .or_default()
                .extend(changes);
            inner.file_changes_hook.clone()
        };
        if let Some(hook) = hook {
            hook(session_id);
        }
    }

    /// Take (and clear) every delegated file-change snapshot queued for `session_id`.
    pub fn drain_delegated_file_changes(&self, session_id: &str) -> Vec<DelegatedFileChange> {
        let mut inner = match self.inner.lock() {
            Ok(inner) => inner,
            Err(poisoned) => poisoned.into_inner(),
        };
        inner
            .delegated_file_changes
            .remove(session_id)
            .unwrap_or_default()
    }

    /// Install the callback fired whenever a delegated run reports file changes.
    pub fn set_delegated_file_changes_hook(&self, hook: Option<WakeHook>) {
        let mut inner = match self.inner.lock() {
            Ok(inner) => inner,
            Err(poisoned) => poisoned.into_inner(),
        };
        inner.file_changes_hook = hook;
    }
    /// Queue a completion notification. Delivers to the entry recorded by
    /// [`TaskNotificationHub::track`] when present, otherwise creates one
    /// (robust for tasks launched before tracking existed).
    ///
    /// Fires the host-registered wake hook (outside the hub lock) so an idle
    /// session is woken to drain the notification instead of waiting for the
    /// next user input.
    pub fn push_notification(&self, session_id: &str, notification: TaskNotification) {
        let wake = {
            let mut inner = match self.inner.lock() {
                Ok(inner) => inner,
                Err(poisoned) => poisoned.into_inner(),
            };
            let task_id = notification.task_id.clone();
            let previous_session = inner.tasks.get(&task_id).map(|t| t.session_id.clone());
            if inner.forgotten.contains(session_id)
                && previous_session
                    .as_deref()
                    .is_none_or(|prev| prev == session_id)
            {
                // The owning session was torn down (sessions.delete/discard)
                // after this task launched. Nobody will ever drain a
                // notification re-registered here, so drop it instead of
                // leaking a permanent entry (see `HubInner::forgotten`).
                return;
            }
            let entry = inner
                .tasks
                .entry(task_id.clone())
                .or_insert_with(|| TrackedTask {
                    session_id: session_id.to_string(),
                    kind: notification.kind,
                    description: notification.description.clone(),
                    notification: None,
                });
            entry.session_id = session_id.to_string();
            entry.notification = Some(notification);
            match previous_session {
                Some(prev) if prev != session_id => {
                    inner.index_remove(&prev, &task_id);
                    inner.index_insert(session_id, &task_id);
                }
                Some(_) => {}
                None => inner.index_insert(session_id, &task_id),
            }
            inner.wake_hook.clone()
        };
        // Fired after the lock is dropped: the hook spawns an async wake task
        // and returns immediately; it only re-enters the hub from that task.
        if let Some(wake) = wake {
            wake(session_id);
        }
    }

    /// Register the host-provided wake callback, fired from
    /// [`TaskNotificationHub::push_notification`] whenever a notification is
    /// queued. Replaces any previously registered hook; passing `None` only
    /// makes sense in tests (a server without the hook would never wake idle
    /// sessions for background results).
    pub fn set_wake_hook(&self, hook: Option<WakeHook>) {
        let mut inner = match self.inner.lock() {
            Ok(inner) => inner,
            Err(poisoned) => poisoned.into_inner(),
        };
        inner.wake_hook = hook;
    }

    /// Install the callback fired whenever a delegated run reports spend.
    ///
    /// The host uses it to absorb the reports into an **idle** session's
    /// `UsageService` and publish the new totals: while a turn is running the
    /// agent loop drains the hub itself, but an idle session has no loop and
    /// no event pump, so nothing else would ever pick the spend up until the
    /// user's next prompt.
    pub fn set_delegated_usage_hook(&self, hook: Option<WakeHook>) {
        let mut inner = match self.inner.lock() {
            Ok(inner) => inner,
            Err(poisoned) => poisoned.into_inner(),
        };
        inner.usage_hook = hook;
    }

    /// Whether `session_id` has at least one undelivered completion
    /// notification. The wake path re-checks this after acquiring the turn
    /// permit so a notification that was already consumed synchronously
    /// (`TaskOutput` fetch / sync `Agent` wait) does not spawn a no-op turn.
    pub fn has_pending(&self, session_id: &str) -> bool {
        let inner = match self.inner.lock() {
            Ok(inner) => inner,
            Err(poisoned) => poisoned.into_inner(),
        };
        inner.by_session.get(session_id).is_some_and(|task_ids| {
            task_ids.iter().any(|id| {
                inner
                    .tasks
                    .get(id)
                    .is_some_and(|task| task.notification.is_some())
            })
        })
    }

    /// Whether `task_id` currently has an undelivered notification. Callers
    /// evicting finished entries elsewhere (e.g. `BackgroundShellManager`'s
    /// history cap) must check this before `untrack`-ing a task: untracking
    /// one with a pending notification would silently destroy it before the
    /// owning session ever drains it (issues/bash_background_issues.md #5).
    pub fn has_notification(&self, task_id: &str) -> bool {
        let inner = match self.inner.lock() {
            Ok(inner) => inner,
            Err(poisoned) => poisoned.into_inner(),
        };
        inner
            .tasks
            .get(task_id)
            .is_some_and(|task| task.notification.is_some())
    }

    /// Typed entry point for the `SubagentManager` completion sink.
    pub fn on_subagent_completion(
        &self,
        parent_session_id: Option<&str>,
        agent_id: &str,
        description: &str,
        status: kkagent_protocol::subagent::SubagentStatus,
        summary: Option<String>,
    ) {
        use kkagent_protocol::subagent::SubagentStatus;
        let Some(session_id) = parent_session_id else {
            // Nowhere to deliver (e.g. nested manager without a parent
            // session): at least stop tracking so the reminder stays honest.
            self.untrack(agent_id);
            return;
        };
        match status {
            SubagentStatus::Complete => {
                self.push_notification(
                    session_id,
                    TaskNotification {
                        task_id: agent_id.to_string(),
                        kind: TaskKind::Agent,
                        status: "completed".into(),
                        description: description.to_string(),
                        summary: summary.map(|s| excerpt(&s, SUMMARY_EXCERPT_CHARS)),
                    },
                );
            }
            SubagentStatus::Failed => {
                self.push_notification(
                    session_id,
                    TaskNotification {
                        task_id: agent_id.to_string(),
                        kind: TaskKind::Agent,
                        status: "failed".into(),
                        description: description.to_string(),
                        summary: summary.map(|s| excerpt(&s, SUMMARY_EXCERPT_CHARS)),
                    },
                );
            }
            SubagentStatus::Cancelled => {
                // The model (or user) stopped it deliberately — no news.
                self.untrack(agent_id);
            }
            SubagentStatus::Pending | SubagentStatus::Running => {}
            SubagentStatus::Unknown => {
                // An unrecognised status is not a failure report: do not tell
                // the model a run failed when we simply cannot read the state.
                tracing::debug!(
                    agent_id,
                    "subagent finished with an unrecognised status; not notifying"
                );
                self.untrack(agent_id);
            }
        }
    }

    /// Typed entry point for `BackgroundShellManager::finish`.
    pub(crate) fn on_bash_finished(
        &self,
        session_id: &str,
        task_id: &str,
        description: &str,
        status: crate::builtin::bash::ShellStatus,
        exit_code: Option<i32>,
        output: &str,
    ) {
        use crate::builtin::bash::ShellStatus;
        match status {
            ShellStatus::Cancelled => {
                self.untrack(task_id);
                return;
            }
            ShellStatus::Running => return,
            ShellStatus::Complete | ShellStatus::Failed | ShellStatus::TimedOut => {}
        }
        let status_text = match status {
            ShellStatus::TimedOut => "timed_out",
            ShellStatus::Failed => "failed",
            _ => "completed",
        };
        let mut summary = excerpt(output, SUMMARY_EXCERPT_CHARS);
        if summary.is_empty() {
            summary = "(no output)".to_string();
        }
        if let Some(code) = exit_code {
            summary.push_str(&format!("\nexit code: {code}"));
        }
        self.push_notification(
            session_id,
            TaskNotification {
                task_id: task_id.to_string(),
                kind: TaskKind::Bash,
                status: status_text.into(),
                description: description.to_string(),
                summary: Some(summary),
            },
        );
    }

    /// Take (and remove) every pending notification for `session_id`.
    pub fn drain_notifications(&self, session_id: &str) -> Vec<TaskNotification> {
        let mut inner = match self.inner.lock() {
            Ok(inner) => inner,
            Err(poisoned) => poisoned.into_inner(),
        };
        let mut drained = Vec::new();
        let candidates: Vec<String> = inner
            .by_session
            .get(session_id)
            .map(|ids| ids.iter().cloned().collect())
            .unwrap_or_default();
        let done: Vec<String> = candidates
            .into_iter()
            .filter(|id| {
                inner
                    .tasks
                    .get(id)
                    .is_some_and(|task| task.notification.is_some())
            })
            .collect();
        for id in done {
            if let Some(task) = inner.tasks.remove(&id) {
                inner.index_remove(&task.session_id, &id);
                if let Some(notification) = task.notification {
                    drained.push(notification);
                }
            }
        }
        drained
    }

    /// Remove a task's pending notification because its result was already
    /// delivered through a synchronous path (sync `Agent` wait or a
    /// `TaskOutput` fetch). Returns the removed notification, if any. A
    /// terminal entry whose notification was consumed is dropped entirely so
    /// the running list stays accurate.
    pub fn consume(&self, task_id: &str) -> Option<TaskNotification> {
        let mut inner = match self.inner.lock() {
            Ok(inner) => inner,
            Err(poisoned) => poisoned.into_inner(),
        };
        let notification = inner.tasks.get_mut(task_id)?.notification.take()?;
        if let Some(task) = inner.tasks.remove(task_id) {
            inner.index_remove(&task.session_id, task_id);
        }
        Some(notification)
    }

    /// Tasks launched for `session_id` that have not reached a terminal state.
    /// Used by the turn-end reminder.
    pub fn running_for(&self, session_id: &str) -> Vec<(String, TaskKind, String)> {
        let inner = match self.inner.lock() {
            Ok(inner) => inner,
            Err(poisoned) => poisoned.into_inner(),
        };
        let mut running: Vec<(String, TaskKind, String)> = inner
            .by_session
            .get(session_id)
            .into_iter()
            .flatten()
            .filter_map(|id| {
                let task = inner.tasks.get(id)?;
                if task.notification.is_none() {
                    Some((id.clone(), task.kind, task.description.clone()))
                } else {
                    None
                }
            })
            .collect();
        running.sort_by(|a, b| a.0.cmp(&b.0));
        running
    }
}

/// Process-global hub instance.
pub fn global_hub() -> &'static TaskNotificationHub {
    static HUB: OnceLock<TaskNotificationHub> = OnceLock::new();
    HUB.get_or_init(TaskNotificationHub::default)
}

/// Trailing excerpt of `text`, at most `max_chars` characters.
fn excerpt(text: &str, max_chars: usize) -> String {
    let text = text.trim();
    let total = text.chars().count();
    if total <= max_chars {
        return text.to_string();
    }
    let start = total - max_chars;
    let tail: String = text.chars().skip(start).collect();
    // Align to a char boundary that starts a line when possible.
    let tail = match tail.find('\n') {
        Some(idx) if idx + 1 < tail.len() => tail[idx + 1..].to_string(),
        _ => tail,
    };
    format!("…{tail}")
}

/// Render drained notifications as one harness-injected user message.
pub fn format_notifications(notifications: &[TaskNotification]) -> String {
    let mut body =
        String::from("Background task results (delivered automatically — no polling needed):");
    for note in notifications {
        body.push_str("\n<task-notification>\n");
        body.push_str(&format!("<task-id>{}</task-id>\n", note.task_id));
        body.push_str(&format!("<task-type>{}</task-type>\n", note.kind.as_str()));
        body.push_str(&format!("<status>{}</status>\n", note.status));
        body.push_str(&format!(
            "<description>{}</description>\n",
            note.description
        ));
        if let Some(summary) = &note.summary {
            body.push_str(&format!("<summary>\n{summary}\n</summary>\n"));
        }
        body.push_str("</task-notification>");
    }
    wrap_reminder(&body)
}

/// Same wrapper as kkagent-core's `system_reminder::wrap`, duplicated here
/// because kkagent-tools must not depend on kkagent-core.
pub fn wrap_reminder(body: &str) -> String {
    format!("<system-reminder>\n{body}\n</system-reminder>")
}

/// Body of the turn-end reminder listing still-running tasks (caller wraps it
/// in `<system-reminder>`).
pub fn running_tasks_body(running: &[(String, TaskKind, String)]) -> String {
    let mut body = String::from(
        "Background task(s) still running for this session. Their results will be \
         delivered automatically as <task-notification> when each finishes — do not \
         poll or schedule checks for them; end the turn normally if nothing else \
         is pending:",
    );
    for (id, kind, description) in running {
        body.push_str(&format!("\n- {id} [{}] {description}", kind.as_str()));
    }
    body
}

#[cfg(test)]
mod tests {
    use super::*;

    fn note(id: &str, status: &str) -> TaskNotification {
        TaskNotification {
            task_id: id.to_string(),
            kind: TaskKind::Bash,
            status: status.into(),
            description: format!("desc {id}"),
            summary: Some("out".into()),
        }
    }

    #[test]
    fn notifications_are_session_scoped() {
        let hub = TaskNotificationHub::default();
        hub.track("s1", "t1", TaskKind::Bash, "build");
        hub.push_notification("s1", note("t1", "completed"));
        assert!(hub.drain_notifications("s2").is_empty());
        let drained = hub.drain_notifications("s1");
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].task_id, "t1");
        // Drained once — not redelivered.
        assert!(hub.drain_notifications("s1").is_empty());
        assert!(hub.running_for("s1").is_empty());
    }

    #[test]
    fn consume_removes_pending_notification_once() {
        let hub = TaskNotificationHub::default();
        hub.push_notification("s1", note("t9", "failed"));
        assert!(hub.consume("t9").is_some());
        assert!(hub.consume("t9").is_none());
        assert!(hub.drain_notifications("s1").is_empty());
    }

    fn delegated(model: &str, input: u64, calls: u64) -> DelegatedUsage {
        DelegatedUsage {
            model: model.to_string(),
            calls,
            model_usage: kkagent_protocol::TokenUsage {
                input_tokens: input,
                output_tokens: 1,
                cache_creation_input_tokens: 0,
                cache_read_input_tokens: 0,
                input_includes_cache: Some(true),
            },
        }
    }

    /// A subagent cannot reach its parent's `Session` (the parent is inside
    /// the agent loop), so its spend is queued here and drained by the owner.
    #[test]
    fn delegated_usage_is_queued_per_session_and_drained_once() {
        let hub = TaskNotificationHub::default();
        hub.report_delegated_usage("s1", delegated("m", 500, 4));
        hub.report_delegated_usage("s1", delegated("m", 100, 1));
        hub.report_delegated_usage("s2", delegated("m", 7, 1));

        // Only the owner sees its own children.
        assert!(hub.drain_delegated_usage("s3").is_empty());
        let drained = hub.drain_delegated_usage("s1");
        assert_eq!(drained.len(), 2);
        assert_eq!(drained[0].model_usage.input_tokens, 500);
        assert_eq!(drained[0].calls, 4);
        // Drained once — a second drain must not double-count the spend.
        assert!(hub.drain_delegated_usage("s1").is_empty());
        assert_eq!(hub.drain_delegated_usage("s2").len(), 1);
    }

    /// A session torn down after its children launched must not accumulate
    /// spend nobody will ever read, matching `push_notification`.
    #[test]
    fn delegated_usage_for_a_forgotten_session_is_dropped() {
        let hub = TaskNotificationHub::default();
        hub.forget_session("s1");
        hub.report_delegated_usage("s1", delegated("m", 500, 4));
        assert!(hub.drain_delegated_usage("s1").is_empty());
    }

    /// Forget strands any spend already queued for the session, not just
    /// later arrivals.
    #[test]
    fn forget_session_clears_queued_delegated_usage() {
        let hub = TaskNotificationHub::default();
        hub.report_delegated_usage("s1", delegated("m", 500, 4));
        hub.forget_session("s1");
        assert!(hub.drain_delegated_usage("s1").is_empty());
    }

    /// An idle session has no agent loop to drain the queue, so the host is
    /// told the moment spend lands and absorbs it itself.
    #[test]
    fn delegated_usage_hook_fires_with_the_owning_session() {
        let hub = TaskNotificationHub::default();
        let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_for_hook = seen.clone();
        hub.set_delegated_usage_hook(Some(Arc::new(move |session_id: &str| {
            seen_for_hook.lock().unwrap().push(session_id.to_string());
        })));

        hub.report_delegated_usage("s1", delegated("m", 500, 4));
        hub.report_delegated_usage("s2", delegated("m", 7, 1));
        assert_eq!(
            *seen.lock().unwrap(),
            vec!["s1".to_string(), "s2".to_string()]
        );

        // A torn-down session is dropped before the hook runs — nobody is
        // left to absorb it.
        hub.forget_session("s1");
        hub.report_delegated_usage("s1", delegated("m", 500, 4));
        assert_eq!(seen.lock().unwrap().len(), 2);

        // Draining must not fire the hook again.
        let _ = hub.drain_delegated_usage("s2");
        assert_eq!(seen.lock().unwrap().len(), 2);
    }

    #[test]
    fn running_list_excludes_completed_and_other_sessions() {
        let hub = TaskNotificationHub::default();
        hub.track("s1", "r1", TaskKind::Agent, "running agent");
        hub.track("s1", "r2", TaskKind::Bash, "done bash");
        hub.track("s2", "r3", TaskKind::Bash, "other session");
        hub.push_notification("s1", note("r2", "completed"));
        let running = hub.running_for("s1");
        assert_eq!(
            running,
            vec![(
                "r1".to_string(),
                TaskKind::Agent,
                "running agent".to_string()
            )]
        );
    }

    #[test]
    fn untracked_completion_still_delivers_with_fallback_entry() {
        let hub = TaskNotificationHub::default();
        hub.push_notification("s1", note("late", "completed"));
        assert_eq!(hub.drain_notifications("s1").len(), 1);
    }

    #[test]
    fn untrack_if_no_pending_keeps_entries_with_undelivered_notifications() {
        let hub = TaskNotificationHub::default();
        hub.track("s1", "running", TaskKind::Bash, "still going");
        assert!(
            hub.untrack_if_no_pending("running"),
            "running entry removed"
        );

        hub.track("s1", "finished", TaskKind::Bash, "done");
        hub.push_notification("s1", note("finished", "completed"));
        assert!(
            !hub.untrack_if_no_pending("finished"),
            "entry with a pending notification must be kept"
        );
        assert!(
            hub.has_notification("finished"),
            "pending notification must survive the refused untrack"
        );
        // Once drained, the same call succeeds.
        hub.drain_notifications("s1");
        assert!(hub.untrack_if_no_pending("finished"));

        assert!(hub.untrack_if_no_pending("missing"), "absent id is fine");
    }

    #[test]
    fn forget_session_marks_session_so_late_completions_do_not_reregister() {
        let hub = TaskNotificationHub::default();
        hub.track("s1", "inflight", TaskKind::Bash, "cancelled by teardown");
        hub.forget_session("s1");

        // Task driver finishes after the teardown: the fallback entry must
        // not be re-created for the forgotten session.
        hub.push_notification("s1", note("inflight", "completed"));
        assert!(hub.drain_notifications("s1").is_empty());
        assert!(!hub.has_notification("inflight"));
        assert!(hub.running_for("s1").is_empty());

        // Same for tasks tracked *after* the teardown.
        hub.track("s1", "post-teardown", TaskKind::Bash, "no-op");
        assert!(hub.running_for("s1").is_empty());

        // A never-forgotten session still gets the fallback entry.
        hub.push_notification("s2", note("late", "completed"));
        assert_eq!(hub.drain_notifications("s2").len(), 1);
    }

    #[test]
    fn wake_hook_fires_once_per_push_with_session_id() {
        let hub = TaskNotificationHub::default();
        let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_for_hook = seen.clone();
        hub.set_wake_hook(Some(Arc::new(move |session_id: &str| {
            seen_for_hook.lock().unwrap().push(session_id.to_string());
        })));
        hub.track("s1", "t1", TaskKind::Bash, "build");
        hub.push_notification("s1", note("t1", "completed"));
        hub.push_notification("s1", note("t2", "failed"));
        assert_eq!(
            *seen.lock().unwrap(),
            vec!["s1".to_string(), "s1".to_string()]
        );
        // Draining or consuming must not fire the hook again.
        assert!(!hub.drain_notifications("s1").is_empty());
        assert_eq!(seen.lock().unwrap().len(), 2);
    }

    #[test]
    fn wake_hook_sessions_follow_the_push() {
        let hub = TaskNotificationHub::default();
        let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_for_hook = seen.clone();
        hub.set_wake_hook(Some(Arc::new(move |session_id: &str| {
            seen_for_hook.lock().unwrap().push(session_id.to_string());
        })));
        hub.push_notification("s2", note("t3", "completed"));
        assert_eq!(*seen.lock().unwrap(), vec!["s2".to_string()]);
        assert!(hub.has_pending("s2"));
        assert!(!hub.has_pending("s1"));
        hub.drain_notifications("s2");
        assert!(!hub.has_pending("s2"));
    }

    #[test]
    fn wake_hook_can_be_replaced_or_cleared() {
        let hub = TaskNotificationHub::default();
        hub.set_wake_hook(Some(Arc::new(|_| panic!("cleared hook fired"))));
        hub.set_wake_hook(None);
        hub.push_notification("s1", note("t4", "completed")); // must not panic
        assert_eq!(hub.drain_notifications("s1").len(), 1);
    }

    #[test]
    fn forget_session_drops_running_and_pending_entries_for_that_session_only() {
        let hub = TaskNotificationHub::default();
        hub.track("s1", "running", TaskKind::Bash, "still going");
        hub.push_notification("s1", note("finished", "completed"));
        hub.track("s2", "other", TaskKind::Bash, "untouched");

        hub.forget_session("s1");

        assert!(hub.running_for("s1").is_empty());
        assert!(hub.drain_notifications("s1").is_empty());
        assert!(!hub.has_notification("finished"));
        // s2 must survive.
        assert_eq!(hub.running_for("s2").len(), 1);
    }

    #[test]
    fn has_notification_reflects_pending_vs_delivered_state() {
        let hub = TaskNotificationHub::default();
        hub.track("s1", "t1", TaskKind::Bash, "build");
        assert!(
            !hub.has_notification("t1"),
            "still running, no notification yet"
        );

        hub.push_notification("s1", note("t1", "completed"));
        assert!(hub.has_notification("t1"), "notification is now pending");

        hub.drain_notifications("s1");
        assert!(
            !hub.has_notification("t1"),
            "drained notifications are gone"
        );

        hub.push_notification("s1", note("t2", "failed"));
        assert!(hub.has_notification("t2"));
        hub.consume("t2");
        assert!(
            !hub.has_notification("t2"),
            "consumed notifications are gone"
        );
    }

    #[test]
    fn bash_outcome_maps_status_and_appends_exit_code() {
        let hub = TaskNotificationHub::default();
        hub.on_bash_finished(
            "s1",
            "b1",
            "npm test",
            crate::builtin::bash::ShellStatus::Complete,
            Some(0),
            "all good",
        );
        let drained = hub.drain_notifications("s1");
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].status, "completed");
        assert!(drained[0]
            .summary
            .as_deref()
            .unwrap_or("")
            .contains("exit code: 0"));

        hub.on_bash_finished(
            "s1",
            "b2",
            "sleep",
            crate::builtin::bash::ShellStatus::Cancelled,
            None,
            "",
        );
        assert!(hub.drain_notifications("s1").is_empty());
    }

    #[test]
    fn excerpt_keeps_the_tail() {
        let long = (0..2000).map(|i| format!("line{i}\n")).collect::<String>();
        let out = excerpt(&long, 100);
        assert!(out.chars().count() <= 120);
        assert!(out.starts_with('…'));
        assert!(out.contains("line1999"));
    }

    #[test]
    fn formatted_message_wraps_notifications_in_a_system_reminder() {
        let text = format_notifications(&[note("t1", "completed")]);
        assert!(text.starts_with("<system-reminder>"));
        assert!(text.contains("<task-notification>"));
        assert!(text.contains("<task-id>t1</task-id>"));
        assert!(text.ends_with("</system-reminder>"));
    }

    #[test]
    fn running_body_lists_tasks() {
        let body = running_tasks_body(&[("a1".into(), TaskKind::Agent, "explore repo".into())]);
        assert!(body.contains("do not poll"));
        assert!(body.contains("- a1 [agent] explore repo"));
    }

    #[test]
    fn delegated_file_changes_are_queued_and_drained_once() {
        let hub = TaskNotificationHub::default();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_hook = seen.clone();
        hub.set_delegated_file_changes_hook(Some(Arc::new(move |session_id: &str| {
            seen_hook.lock().unwrap().push(session_id.to_string());
        })));

        hub.report_delegated_file_changes("s1", vec![]);
        assert!(seen.lock().unwrap().is_empty());

        hub.report_delegated_file_changes(
            "s1",
            vec![DelegatedFileChange {
                path: std::path::PathBuf::from("/tmp/a.rs"),
                blob: Some("deadbeef".into()),
                bytes: 12,
            }],
        );
        assert_eq!(*seen.lock().unwrap(), vec!["s1".to_string()]);

        let drained = hub.drain_delegated_file_changes("s1");
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].path, std::path::PathBuf::from("/tmp/a.rs"));
        assert!(hub.drain_delegated_file_changes("s1").is_empty());

        hub.forget_session("s1");
        hub.report_delegated_file_changes(
            "s1",
            vec![DelegatedFileChange {
                path: std::path::PathBuf::from("/tmp/b.rs"),
                blob: None,
                bytes: 0,
            }],
        );
        assert!(hub.drain_delegated_file_changes("s1").is_empty());
    }

    #[test]
    fn delegated_checkpoint_root_resolves_and_unregisters() {
        let hub = TaskNotificationHub::default();
        hub.register_delegated_checkpoint_root(
            "sub-1",
            "root-1".into(),
            std::path::PathBuf::from("/tmp/root-1"),
        );
        assert_eq!(
            hub.resolve_delegated_checkpoint_root("sub-1"),
            Some(("root-1".into(), std::path::PathBuf::from("/tmp/root-1")))
        );
        hub.unregister_delegated_checkpoint_root("sub-1");
        assert_eq!(hub.resolve_delegated_checkpoint_root("sub-1"), None);
    }
}
