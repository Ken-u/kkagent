use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::Mutex;
use tokio::task::AbortHandle;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum SubagentStatus {
    Pending,
    Running,
    Complete,
    Failed,
    Cancelled,
}

impl SubagentStatus {
    /// Read a status back from the string a [`SubagentStore`] was given in
    /// [`SubagentStore::record_status`] (`pending`, `running`, `complete`,
    /// `failed`, `cancelled`). Anything else reads as `Failed`.
    pub fn from_stored(status: &str) -> Self {
        match status {
            "pending" => Self::Pending,
            "running" => Self::Running,
            "complete" => Self::Complete,
            "failed" => Self::Failed,
            "cancelled" => Self::Cancelled,
            _ => Self::Failed,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubagentConfig {
    pub agent_id: String,
    pub description: String,
    pub prompt: String,
    pub model: Option<String>,
    pub working_dir: String,
    /// Optional profile: explore | coder | general (default).
    #[serde(default)]
    pub profile: Option<String>,
    /// Profiles this agent may delegate to. `None` means unrestricted.
    #[serde(default)]
    pub subagents: Option<Vec<String>>,
    /// Parent session / tool call for TUI mirroring.
    #[serde(default)]
    pub parent_session_id: Option<String>,
    #[serde(default)]
    pub parent_tool_call_id: Option<String>,
    /// Whether the agent was launched in background (fire-and-forget) mode.
    #[serde(default)]
    pub run_in_background: bool,
    /// Nesting depth below the root agent (root-launched subagents are 1).
    /// Enforced against `[subagent] max_depth` to bound recursive delegation;
    /// older persisted configs deserialize as 0 (treated as root-launched).
    #[serde(default)]
    pub depth: u32,
    /// Parent session model alias, used to expand the symbolic `current`
    /// model token when resolving this subagent's model.
    #[serde(default)]
    pub parent_model: Option<String>,
    /// Tool-name ceiling inherited from the launching session's role. The
    /// launch closure stamps it (intersected with the parent's own ceiling)
    /// and the subagent runtime applies it to every registry it builds, so a
    /// restricted session cannot widen its tool surface by delegating.
    /// `None` means unrestricted (default; older persisted configs).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_allowlist: Option<crate::ToolAllowlist>,
    /// Whether the subagent may load project instruction files (`AGENTS.md`).
    /// Stamped from the launching session so `[extensions]` / host overrides
    /// also bind delegated work. Defaults to on (older persisted configs).
    #[serde(default = "default_true")]
    pub load_project_instructions: bool,
    /// Host review gate inherited from the launching session. Stamped by the
    /// launch closure like `tool_allowlist`, so delegated work is reviewed as
    /// well. Never serialized: a revived persisted config has no gate.
    #[serde(skip)]
    pub tool_gate: Option<crate::ToolGateHandle>,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubagentState {
    pub agent_id: String,
    pub description: String,
    pub status: SubagentStatus,
    pub result: Option<String>,
    pub error: Option<String>,
    pub turns_used: u32,
    #[serde(default)]
    pub profile: Option<String>,
    #[serde(default)]
    pub subagents: Option<Vec<String>>,
    /// Working directory the agent was launched with. Restored on resume so
    /// a cross-session/cross-directory resume keeps operating where the
    /// agent originally ran instead of the resume caller's cwd
    /// (issues/subagent_issues.md #7).
    #[serde(default)]
    pub working_dir: Option<String>,
    /// Parent session the agent was launched from; used to route completion
    /// notifications to the session that will consume them.
    #[serde(default)]
    pub parent_session_id: Option<String>,
}

/// Kimi-compatible delegation policy for built-in profiles.
pub fn allowed_subagents_for(profile: &str) -> Option<Vec<String>> {
    match profile.trim().to_ascii_lowercase().as_str() {
        "coder" => Some(vec!["coder".into(), "explore".into()]),
        "explore" => Some(Vec::new()),
        "agent" | "general" => None,
        _ => None,
    }
}

/// Stamp the nesting `depth` on a child config ahead of launch.
///
/// Depth counts nesting levels below the root agent: the main agent is 0,
/// its direct subagents 1, their subagents 2, and so on. Returns an error
/// (without mutating the config) when `parent_depth + 1` would exceed
/// `max_depth`, so callers can fail the launch loudly instead of dropping it.
pub fn stamp_child_depth(
    config: &mut SubagentConfig,
    parent_depth: u32,
    max_depth: u32,
) -> Result<(), String> {
    let child_depth = parent_depth + 1;
    if child_depth > max_depth {
        return Err(format!(
            "subagent nesting limit reached (depth {child_depth} > max {max_depth}); \
             finish the work directly instead of delegating further"
        ));
    }
    config.depth = child_depth;
    Ok(())
}

/// One background subagent reaching a terminal state, delivered to the
/// completion sink so the owning session can be notified without polling.
#[derive(Debug, Clone)]
pub struct SubagentCompletion {
    pub agent_id: String,
    pub parent_session_id: Option<String>,
    pub description: String,
    pub status: SubagentStatus,
    /// Result text (on complete) or error text (on fail / cancel).
    pub summary: Option<String>,
}

type CompletionSink = std::sync::Arc<dyn Fn(SubagentCompletion) + Send + Sync>;

/// Where subagent records survive a restart.
///
/// Optional: a [`SubagentManager`] without a store keeps its records in memory
/// only. The built-in implementation is [`crate::SqliteSubagentStore`] (cargo
/// feature `sqlite`); a host on a platform without SQLite implements this over
/// whatever storage it has. Calls are synchronous and short; implementations
/// that need I/O should keep it local (a file, an embedded database).
pub trait SubagentStore: Send + Sync {
    /// Called once when the store is attached. A run the previous process left
    /// `running` becomes `pending` (retryable) or `failed` (out of attempts);
    /// returns every record that is known afterwards.
    fn recover(&self) -> anyhow::Result<Vec<SubagentState>>;

    /// Configs of the `pending` runs that still have attempts left, oldest first.
    fn recoverable_configs(&self) -> anyhow::Result<Vec<SubagentConfig>>;

    /// A run was started: a new record in state `running` (attempt 1).
    fn record_spawn(&self, config: &SubagentConfig) -> anyhow::Result<()>;

    /// A run changed state. `result` is kept when `None`; `increment_attempts`
    /// is set when a recovered run is started again.
    fn record_status(
        &self,
        agent_id: &str,
        status: &str,
        result: Option<&str>,
        error: Option<&str>,
        increment_attempts: bool,
    ) -> anyhow::Result<()>;
}

pub struct SubagentManager {
    agents: Arc<Mutex<HashMap<String, SubagentState>>>,
    aborts: Arc<Mutex<HashMap<String, AbortHandle>>>,
    max_concurrent: usize,
    store: Option<Arc<dyn SubagentStore>>,
    /// Monotonic counter bumped on every state change so subscribers can react
    /// without polling at intervals.
    revision: tokio::sync::watch::Sender<u64>,
    /// Optional terminal-state sink (wired by the host to the task
    /// notification hub). Fired before the revision bump so synchronous
    /// waiters never observe a completion before its notification is queued.
    sink: std::sync::Mutex<Option<CompletionSink>>,
}

impl SubagentManager {
    pub fn new(max_concurrent: usize) -> Self {
        let (revision, _) = tokio::sync::watch::channel(0u64);
        Self {
            agents: Arc::new(Mutex::new(HashMap::new())),
            aborts: Arc::new(Mutex::new(HashMap::new())),
            max_concurrent,
            store: None,
            revision,
            sink: std::sync::Mutex::new(None),
        }
    }

    /// A manager whose records live in `store` and survive a restart: what the
    /// store already holds is loaded (see [`SubagentStore::recover`]).
    pub fn with_store(
        max_concurrent: usize,
        store: Arc<dyn SubagentStore>,
    ) -> anyhow::Result<Self> {
        let agents = store
            .recover()?
            .into_iter()
            .map(|state| (state.agent_id.clone(), state))
            .collect();
        Ok(Self {
            agents: Arc::new(Mutex::new(agents)),
            aborts: Arc::new(Mutex::new(HashMap::new())),
            max_concurrent,
            store: Some(store),
            revision: tokio::sync::watch::channel(0u64).0,
            sink: std::sync::Mutex::new(None),
        })
    }

    /// Persist to the SQLite file at `path`.
    #[cfg(feature = "sqlite")]
    pub fn new_persistent(max_concurrent: usize, path: &std::path::Path) -> anyhow::Result<Self> {
        Self::with_store(
            max_concurrent,
            Arc::new(crate::SqliteSubagentStore::open(path)?),
        )
    }

    /// Share an already-opened SQLite connection (e.g. with TranscriptDb / DurableHttpStore).
    #[cfg(feature = "sqlite")]
    pub fn from_shared(
        max_concurrent: usize,
        connection: Arc<std::sync::Mutex<rusqlite::Connection>>,
    ) -> anyhow::Result<Self> {
        Self::with_store(
            max_concurrent,
            Arc::new(crate::SqliteSubagentStore::from_shared(connection)?),
        )
    }

    /// Register the terminal-state sink. The host wires this to the task
    /// notification hub so background completions are pushed into the owning
    /// session instead of being discovered by polling.
    pub fn set_completion_sink(&self, sink: CompletionSink) {
        *self
            .sink
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(sink);
    }

    fn emit_completion(
        &self,
        agent_id: &str,
        description: &str,
        parent_session_id: Option<String>,
        status: SubagentStatus,
        summary: Option<String>,
    ) {
        let sink = self
            .sink
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if let Some(sink) = sink {
            sink(SubagentCompletion {
                agent_id: agent_id.to_string(),
                parent_session_id,
                description: description.to_string(),
                status,
                summary,
            });
        }
    }

    pub async fn spawn(&self, config: SubagentConfig) -> anyhow::Result<String> {
        let mut agents = self.agents.lock().await;
        let running = agents
            .values()
            .filter(|a| a.status == SubagentStatus::Running)
            .count();
        if running >= self.max_concurrent {
            anyhow::bail!(
                "Maximum concurrent subagents reached ({})",
                self.max_concurrent
            );
        }
        let state = SubagentState {
            agent_id: config.agent_id.clone(),
            description: config.description.clone(),
            status: SubagentStatus::Running,
            result: None,
            error: None,
            turns_used: 0,
            profile: config.profile.clone(),
            subagents: config.subagents.clone(),
            working_dir: Some(config.working_dir.clone()),
            parent_session_id: config.parent_session_id.clone(),
        };

        self.persist_spawn(&config)?;
        agents.insert(config.agent_id.clone(), state);
        self.notify();
        Ok(config.agent_id)
    }

    pub async fn recoverable_configs(&self) -> anyhow::Result<Vec<SubagentConfig>> {
        match &self.store {
            Some(store) => store.recoverable_configs(),
            None => Ok(Vec::new()),
        }
    }

    pub async fn resume(&self, agent_id: &str) -> anyhow::Result<()> {
        let mut agents = self.agents.lock().await;
        let running = agents
            .values()
            .filter(|agent| agent.status == SubagentStatus::Running)
            .count();
        if running >= self.max_concurrent {
            anyhow::bail!(
                "Maximum concurrent subagents reached ({})",
                self.max_concurrent
            );
        }
        let agent = agents
            .get_mut(agent_id)
            .ok_or_else(|| anyhow::anyhow!("Unknown task_id: {agent_id}"))?;
        if agent.status == SubagentStatus::Running {
            anyhow::bail!("Task {agent_id} is already running");
        }
        agent.status = SubagentStatus::Running;
        agent.error = None;
        drop(agents);
        self.persist_status(agent_id, "running", None, None, true)?;
        self.notify();
        Ok(())
    }

    pub async fn set_abort_handle(&self, agent_id: &str, handle: AbortHandle) {
        self.aborts
            .lock()
            .await
            .insert(agent_id.to_string(), handle);
    }

    pub async fn complete(&self, agent_id: &str, result: String) {
        let mut agents = self.agents.lock().await;
        let mut completion = None;
        if let Some(agent) = agents.get_mut(agent_id) {
            if agent.status == SubagentStatus::Running {
                agent.status = SubagentStatus::Complete;
                agent.result = Some(result.clone());
                completion = Some((agent.description.clone(), agent.parent_session_id.clone()));
            }
        }
        drop(agents);
        self.aborts.lock().await.remove(agent_id);
        let _ = self.persist_status(agent_id, "complete", Some(&result), None, false);
        // Queue the notification before the revision bump: a synchronous
        // waiter waking on the bump must never beat the hub push.
        if let Some((description, parent)) = completion {
            self.emit_completion(
                agent_id,
                &description,
                parent,
                SubagentStatus::Complete,
                Some(result.clone()),
            );
        }
        self.notify();
    }

    pub async fn fail(&self, agent_id: &str, error: String) {
        let mut agents = self.agents.lock().await;
        let mut completion = None;
        if let Some(agent) = agents.get_mut(agent_id) {
            if agent.status == SubagentStatus::Running {
                agent.status = SubagentStatus::Failed;
                agent.error = Some(error.clone());
                completion = Some((agent.description.clone(), agent.parent_session_id.clone()));
            }
        }
        drop(agents);
        self.aborts.lock().await.remove(agent_id);
        let _ = self.persist_status(agent_id, "failed", None, Some(&error), false);
        if let Some((description, parent)) = completion {
            self.emit_completion(
                agent_id,
                &description,
                parent,
                SubagentStatus::Failed,
                Some(error.clone()),
            );
        }
        self.notify();
    }

    /// Mark cancelled and abort the running tokio task if present.
    pub async fn stop(&self, agent_id: &str) -> anyhow::Result<SubagentState> {
        let mut agents = self.agents.lock().await;
        let agent = agents
            .get_mut(agent_id)
            .ok_or_else(|| anyhow::anyhow!("Unknown task_id: {agent_id}"))?;

        match agent.status {
            SubagentStatus::Running | SubagentStatus::Pending => {
                agent.status = SubagentStatus::Cancelled;
                agent.error = Some("Stopped by TaskStop".into());
                let snapshot = agent.clone();
                drop(agents);
                if let Some(handle) = self.aborts.lock().await.remove(agent_id) {
                    handle.abort();
                }
                let _ = self.persist_status(
                    agent_id,
                    "cancelled",
                    None,
                    Some("Stopped by TaskStop"),
                    false,
                );
                self.emit_completion(
                    agent_id,
                    &snapshot.description,
                    snapshot.parent_session_id.clone(),
                    SubagentStatus::Cancelled,
                    Some("Stopped by TaskStop".into()),
                );
                self.notify();
                Ok(snapshot)
            }
            other => Err(anyhow::anyhow!(
                "Task {agent_id} is not running (status={other:?})"
            )),
        }
    }

    pub async fn cancel(&self, agent_id: &str) {
        let _ = self.stop(agent_id).await;
    }

    pub async fn get_state(&self, agent_id: &str) -> Option<SubagentState> {
        self.agents.lock().await.get(agent_id).cloned()
    }

    pub async fn list_running(&self) -> Vec<SubagentState> {
        self.agents
            .lock()
            .await
            .values()
            .filter(|a| a.status == SubagentStatus::Running)
            .cloned()
            .collect()
    }

    pub async fn list_all(&self) -> Vec<SubagentState> {
        self.agents.lock().await.values().cloned().collect()
    }

    /// Subscribe to state-change notifications. The receiver receives a new
    /// value every time a subagent transitions (spawn / complete / fail / stop /
    /// resume), so callers can react instantly without 200 ms polling.
    pub fn subscribe(&self) -> tokio::sync::watch::Receiver<u64> {
        self.revision.subscribe()
    }

    /// Bump the revision counter to notify subscribers.
    fn notify(&self) {
        // Compute the next value in its own statement: the temporary `Ref`
        // returned by `borrow()` holds the watch's internal read lock until
        // the end of the full statement, and `send` takes the write lock —
        // evaluating both in one expression self-deadlocks.
        let next = self.revision.borrow().wrapping_add(1);
        // `send` errors only when all receivers are dropped — safe to ignore.
        let _ = self.revision.send(next);
    }

    /// Configured ceiling on concurrently running subagents.
    pub fn max_concurrent(&self) -> usize {
        self.max_concurrent
    }

    fn persist_spawn(&self, config: &SubagentConfig) -> anyhow::Result<()> {
        match &self.store {
            Some(store) => store.record_spawn(config),
            None => Ok(()),
        }
    }

    fn persist_status(
        &self,
        agent_id: &str,
        status: &str,
        result: Option<&str>,
        error: Option<&str>,
        increment_attempts: bool,
    ) -> anyhow::Result<()> {
        match &self.store {
            Some(store) => store.record_status(agent_id, status, result, error, increment_attempts),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn built_in_profiles_define_delegation_allowlists() {
        assert_eq!(
            allowed_subagents_for("coder"),
            Some(vec!["coder".into(), "explore".into()])
        );
        assert_eq!(allowed_subagents_for("explore"), Some(Vec::new()));
        assert_eq!(allowed_subagents_for("general"), None);
    }

    #[test]
    fn subagent_config_depth_defaults_to_zero_and_roundtrips() {
        let legacy: SubagentConfig = serde_json::from_value(serde_json::json!({
            "agent_id": "legacy",
            "description": "d",
            "prompt": "p",
            "model": null,
            "working_dir": "."
        }))
        .unwrap();
        assert_eq!(legacy.depth, 0);

        let deep: SubagentConfig = serde_json::from_value(serde_json::json!({
            "agent_id": "deep",
            "description": "d",
            "prompt": "p",
            "model": null,
            "working_dir": ".",
            "depth": 3
        }))
        .unwrap();
        assert_eq!(deep.depth, 3);
        let round: SubagentConfig =
            serde_json::from_value(serde_json::to_value(&deep).unwrap()).unwrap();
        assert_eq!(round.depth, 3);
    }

    #[test]
    fn stamp_child_depth_enforces_the_nesting_budget() {
        let mut config = SubagentConfig {
            agent_id: "child".into(),
            description: "d".into(),
            prompt: "p".into(),
            model: None,
            working_dir: ".".into(),
            profile: None,
            subagents: None,
            parent_session_id: None,
            parent_tool_call_id: None,
            run_in_background: false,
            depth: 0,
            parent_model: None,
            tool_allowlist: None,
            load_project_instructions: true,
            tool_gate: None,
        };
        stamp_child_depth(&mut config, 0, 2).unwrap();
        assert_eq!(config.depth, 1);
        stamp_child_depth(&mut config, 1, 2).unwrap();
        assert_eq!(config.depth, 2);
        let err = stamp_child_depth(&mut config, 2, 2).unwrap_err();
        assert!(err.contains("nesting limit"));
        // Rejected launches must not mutate the config.
        assert_eq!(config.depth, 2);
    }

    #[test]
    fn old_subagent_configs_default_to_no_explicit_allowlist() {
        let config: SubagentConfig = serde_json::from_value(serde_json::json!({
            "agent_id": "legacy",
            "description": "old config",
            "prompt": "continue",
            "model": null,
            "working_dir": ".",
            "profile": "explore"
        }))
        .unwrap();

        assert_eq!(config.subagents, None);
        assert_eq!(
            allowed_subagents_for(config.profile.as_deref().unwrap()),
            Some(Vec::new())
        );
    }

    #[tokio::test]
    async fn completion_sink_receives_terminal_states() {
        let manager = SubagentManager::new(2);
        let events: std::sync::Arc<std::sync::Mutex<Vec<SubagentCompletion>>> =
            std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink_events = events.clone();
        manager.set_completion_sink(std::sync::Arc::new(move |completion| {
            sink_events.lock().unwrap().push(completion);
        }));
        manager
            .spawn(SubagentConfig {
                agent_id: "agent-notify".into(),
                description: "notify me".into(),
                prompt: "p".into(),
                model: None,
                working_dir: ".".into(),
                profile: Some("coder".into()),
                subagents: allowed_subagents_for("coder"),
                parent_session_id: Some("session-1".into()),
                parent_tool_call_id: None,
                run_in_background: true,
                depth: 0,
                parent_model: None,
                tool_allowlist: None,
                load_project_instructions: true,
                tool_gate: None,
            })
            .await
            .unwrap();
        manager.complete("agent-notify", "done".into()).await;
        {
            let events = events.lock().unwrap();
            assert_eq!(events.len(), 1);
            let event = &events[0];
            assert_eq!(event.agent_id, "agent-notify");
            assert_eq!(event.parent_session_id.as_deref(), Some("session-1"));
            assert_eq!(event.status, SubagentStatus::Complete);
            assert_eq!(event.summary.as_deref(), Some("done"));
        }
        // Already-terminal agents emit nothing further on fail().
        manager.fail("agent-notify", "late".into()).await;
        assert_eq!(events.lock().unwrap().len(), 1);
    }

    /// A store that is just a vector: what a host on a platform without SQLite
    /// would write over its own storage. Shared between "process lifetimes".
    #[derive(Default)]
    struct VecStore {
        rows: std::sync::Mutex<Vec<(SubagentConfig, String, Option<String>)>>,
    }

    impl SubagentStore for VecStore {
        fn recover(&self) -> anyhow::Result<Vec<SubagentState>> {
            let mut rows = self.rows.lock().unwrap();
            for (_, status, _) in rows.iter_mut() {
                if status == "running" {
                    *status = "pending".into();
                }
            }
            Ok(rows
                .iter()
                .map(|(config, status, result)| SubagentState {
                    agent_id: config.agent_id.clone(),
                    description: config.description.clone(),
                    status: SubagentStatus::from_stored(status),
                    result: result.clone(),
                    error: None,
                    turns_used: 0,
                    profile: config.profile.clone(),
                    subagents: config.subagents.clone(),
                    working_dir: Some(config.working_dir.clone()),
                    parent_session_id: config.parent_session_id.clone(),
                })
                .collect())
        }

        fn recoverable_configs(&self) -> anyhow::Result<Vec<SubagentConfig>> {
            Ok(self
                .rows
                .lock()
                .unwrap()
                .iter()
                .filter(|(_, status, _)| status == "pending")
                .map(|(config, _, _)| config.clone())
                .collect())
        }

        fn record_spawn(&self, config: &SubagentConfig) -> anyhow::Result<()> {
            self.rows
                .lock()
                .unwrap()
                .push((config.clone(), "running".into(), None));
            Ok(())
        }

        fn record_status(
            &self,
            agent_id: &str,
            status: &str,
            result: Option<&str>,
            _error: Option<&str>,
            _increment_attempts: bool,
        ) -> anyhow::Result<()> {
            for (config, current, stored) in self.rows.lock().unwrap().iter_mut() {
                if config.agent_id == agent_id {
                    *current = status.to_string();
                    if let Some(result) = result {
                        *stored = Some(result.to_string());
                    }
                }
            }
            Ok(())
        }
    }

    fn sample_config(agent_id: &str) -> SubagentConfig {
        SubagentConfig {
            agent_id: agent_id.into(),
            description: "recover me".into(),
            prompt: "finish the task".into(),
            model: None,
            working_dir: ".".into(),
            profile: Some("coder".into()),
            subagents: allowed_subagents_for("coder"),
            parent_session_id: Some("session".into()),
            parent_tool_call_id: None,
            run_in_background: false,
            depth: 0,
            parent_model: None,
            tool_allowlist: None,
            load_project_instructions: true,
            tool_gate: None,
        }
    }

    /// The manager works against the trait alone: no SQLite involved.
    #[tokio::test]
    async fn a_custom_store_carries_subagents_across_a_restart() {
        let store = Arc::new(VecStore::default());
        {
            let manager = SubagentManager::with_store(2, store.clone()).unwrap();
            manager.spawn(sample_config("agent-1")).await.unwrap();
        }
        {
            let manager = SubagentManager::with_store(2, store.clone()).unwrap();
            let pending = manager.recoverable_configs().await.unwrap();
            assert_eq!(pending.len(), 1);
            assert_eq!(pending[0].prompt, "finish the task");
            manager.resume("agent-1").await.unwrap();
            manager.complete("agent-1", "done".into()).await;
        }
        let manager = SubagentManager::with_store(2, store).unwrap();
        assert!(manager.recoverable_configs().await.unwrap().is_empty());
        let state = manager.get_state("agent-1").await.unwrap();
        assert_eq!(state.status, SubagentStatus::Complete);
        assert_eq!(state.result.as_deref(), Some("done"));
        assert_eq!(state.profile.as_deref(), Some("coder"));
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn persistent_subagent_recovers_after_restart() {
        let path =
            std::env::temp_dir().join(format!("kkagent-subagent-{}.db", uuid::Uuid::new_v4()));
        let config = SubagentConfig {
            agent_id: "agent-1".into(),
            description: "recover me".into(),
            prompt: "finish the task".into(),
            model: None,
            working_dir: ".".into(),
            profile: Some("coder".into()),
            subagents: allowed_subagents_for("coder"),
            parent_session_id: Some("session".into()),
            parent_tool_call_id: None,
            run_in_background: false,
            depth: 0,
            parent_model: None,
            tool_allowlist: None,
            load_project_instructions: true,
            tool_gate: None,
        };
        {
            let manager = SubagentManager::new_persistent(2, &path).unwrap();
            manager.spawn(config.clone()).await.unwrap();
        }
        {
            let manager = SubagentManager::new_persistent(2, &path).unwrap();
            let pending = manager.recoverable_configs().await.unwrap();
            assert_eq!(pending.len(), 1);
            assert_eq!(pending[0].prompt, config.prompt);
            manager.resume("agent-1").await.unwrap();
            manager.complete("agent-1", "done".into()).await;
        }
        {
            let manager = SubagentManager::new_persistent(2, &path).unwrap();
            assert!(manager.recoverable_configs().await.unwrap().is_empty());
            let state = manager.get_state("agent-1").await.unwrap();
            assert_eq!(state.status, SubagentStatus::Complete);
            assert_eq!(state.result.as_deref(), Some("done"));
            assert_eq!(state.profile.as_deref(), Some("coder"));
            assert_eq!(state.subagents, allowed_subagents_for("coder"));
        }
        let _ = std::fs::remove_file(path);
    }
}
