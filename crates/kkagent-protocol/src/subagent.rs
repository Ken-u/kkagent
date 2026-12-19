use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::Mutex;
use tokio::task::AbortHandle;

#[derive(Debug, Clone, Copy, Serialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum SubagentStatus {
    Pending,
    Running,
    Complete,
    Failed,
    Cancelled,
    /// A status string this build does not recognise.
    ///
    /// Never produced locally — it only comes from parsing a peer's payload (a
    /// newer or rolled-back server that renamed or added a state, or a resume
    /// snapshot with the field omitted). It is neither live nor finished: the
    /// old reading folded it into `Failed`, which set `finished_at`, dropped
    /// the entry off the strip after the grace window and lit the agents group
    /// up red for a run that was perfectly healthy.
    Unknown,
}

impl SubagentStatus {
    /// Parse a status string as sent over RPC / stored in SQLite.
    ///
    /// One definition for every consumer: [`parse_status`] used to map an
    /// unknown string to `Failed`, while the TUI compared raw strings and
    /// treated the same `unknown` as not-active — the same datum read two
    /// ways. An unrecognised value is now its own variant rather than a
    /// fabricated terminal state.
    pub fn from_wire(status: &str) -> Self {
        match status {
            "pending" => Self::Pending,
            "running" => Self::Running,
            "complete" => Self::Complete,
            "failed" => Self::Failed,
            "cancelled" => Self::Cancelled,
            _ => Self::Unknown,
        }
    }

    /// The wire string (what `subagent_id` events and the durable store carry).
    pub fn as_wire(&self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Complete => "complete",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Unknown => "unknown",
        }
    }

    /// A run that has not reached a terminal state.
    pub fn is_active(&self) -> bool {
        matches!(self, Self::Pending | Self::Running)
    }

    /// A run that has finished (successfully or not).
    pub fn is_terminal(&self) -> bool {
        matches!(self, Self::Complete | Self::Failed | Self::Cancelled)
    }

    /// Whether this status is the one whose completion is reported to the model
    /// as a `<task-notification>`.
    ///
    /// Split out so the notification path does not have to guess: `Complete` and
    /// `Failed` notify, the rest are silent (a deliberate cancel is not news,
    /// and an unrecognised status must not be reported as a failure).
    pub fn notifies_on_completion(&self) -> bool {
        matches!(self, Self::Complete | Self::Failed)
    }
}

/// Deserialization goes through [`SubagentStatus::from_wire`], so the typed
/// path reads a status exactly like the string path does.
///
/// The derive would have been a *second* authority: it rejects any unknown
/// string (`Err`), so a newer or rolled-back peer sending a status this build
/// does not know made the whole `SubagentState` record fail to parse — one
/// unrecognised run took the entire subagent mirror down. `from_wire` already
/// has a variant for exactly that case (`Unknown`), and Serde has to use it.
impl<'de> Deserialize<'de> for SubagentStatus {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        Ok(Self::from_wire(&raw))
    }
}

impl std::fmt::Display for SubagentStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_wire())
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
    /// Extra roots the launching session was granted with `/add-dir`
    /// (`session.add_dir`). Stamped by the launch closure so delegated work
    /// runs under the same path policy as its parent. Empty for older
    /// persisted configs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_dirs: Vec<String>,
    /// Live progress channel back to the [`SubagentManager`] that owns this
    /// run. Stamped by the launch closure and never serialized: a revived
    /// persisted config has nobody to report to.
    #[serde(skip)]
    pub progress: Option<SubagentProgressHandle>,
}

fn default_true() -> bool {
    true
}

/// Live progress channel from a running subagent back to the
/// [`SubagentManager`] that owns it.
///
/// The child runs in its own task with its own session, so the only thing
/// that can keep `SubagentState::turns_used` current is the run itself
/// reporting in. Without this the field stayed at its spawn value (`0`)
/// for the whole run, so `TaskOutput` could not tell "never started" from
/// "working for an hour" — a parent that read `turns_used: 0` off a busy
/// agent concluded the launch had failed and stopped it
/// (issues/subagent_issues.md #9).
///
/// It is also the run's identity: the handle is bound to the [`RunSeq`] that
/// was current when it was built, so every report it carries (steps, abort
/// handle, terminal state) is checked against the run it belongs to. A handle
/// from a run that was stopped and replaced can no longer touch its successor.
///
/// Stampable through [`SubagentConfig::progress`], never serialized.
#[derive(Clone)]
pub struct SubagentProgressHandle {
    manager: Arc<SubagentManager>,
    agent_id: String,
    seq: RunSeq,
}

impl std::fmt::Debug for SubagentProgressHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SubagentProgressHandle")
            .field("agent_id", &self.agent_id)
            .field("seq", &self.seq)
            .finish_non_exhaustive()
    }
}

impl SubagentProgressHandle {
    /// Bind to the agent's current run.
    ///
    /// Called by a launch closure right after its `spawn` / `resume` — the two
    /// happen without an await in between, so this reads the sequence of the
    /// very run being launched. A later run of the same id bumps the sequence
    /// and this handle goes stale, which is exactly the point.
    pub fn new(manager: Arc<SubagentManager>, agent_id: impl Into<String>) -> Self {
        let agent_id = agent_id.into();
        let seq = manager.current_run_seq(&agent_id);
        Self {
            manager,
            agent_id,
            seq,
        }
    }

    /// The agent id this handle reports for.
    pub fn agent_id(&self) -> &str {
        &self.agent_id
    }

    /// Record how many steps this run has started.
    ///
    /// Called from the agent loop's per-round hook; a no-op once the run is
    /// terminal so a late step cannot resurrect a stopped agent's counters.
    pub async fn report_steps(&self, steps: u32) {
        self.manager
            .set_turns_used_for(&self.agent_id, self.seq, steps)
            .await;
    }

    /// Register this run's abort handle (see [`SubagentManager::set_abort_handle`]).
    pub async fn set_abort_handle(&self, handle: AbortHandle) {
        self.manager
            .set_abort_handle_for(&self.agent_id, self.seq, handle)
            .await;
    }

    /// Mark this run complete. Ignored if the id now belongs to a later run.
    pub async fn complete(&self, result: String) {
        self.manager
            .complete_for(&self.agent_id, self.seq, result)
            .await;
    }

    /// Mark this run failed. Ignored if the id now belongs to a later run.
    pub async fn fail(&self, error: String) {
        self.manager.fail_for(&self.agent_id, self.seq, error).await;
    }

    /// Mark this run cancelled. Ignored if the id now belongs to a later run.
    pub async fn mark_cancelled(&self, reason: Option<String>) {
        self.manager
            .mark_cancelled_for(&self.agent_id, self.seq, reason)
            .await;
    }

    /// Link a nested [`SubagentManager`] created by this run so stopping or
    /// aborting this parent run cascades to all of its descendants
    /// (issues/subagent_issues.md #11).
    pub async fn register_child_manager(&self, child: &Arc<SubagentManager>) {
        self.manager
            .register_child_manager_for(&self.agent_id, self.seq, child)
            .await;
    }
}

/// Drops a nested [`SubagentManager`]'s active runs if the enclosing parent
/// subagent future is aborted before finishing normally.
pub struct CascadeStopOnAbort {
    manager: Option<Arc<SubagentManager>>,
}

impl CascadeStopOnAbort {
    pub fn new(manager: Arc<SubagentManager>) -> Self {
        Self {
            manager: Some(manager),
        }
    }

    /// Disarm when the parent run reaches its normal exit path.
    pub fn disarm(&mut self) {
        self.manager = None;
    }
}

impl Drop for CascadeStopOnAbort {
    fn drop(&mut self) {
        if let Some(manager) = self.manager.take() {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    manager.stop_all().await;
                });
            }
        }
    }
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

/// Leading marker of the note appended to a subagent result when the round
/// cap (`[subagent] max_rounds`) cut its run short.
pub const STEP_LIMIT_NOTE_MARKER: &str =
    "\n\n<system-reminder>\nStopped at the subagent round limit";

/// Note appended to a subagent's result when `[subagent] max_rounds` cut the
/// run short. Tells the parent how to continue the same subagent instead of
/// treating the truncated text as a final answer.
///
/// Kept short on purpose: completion notifications carry only a trailing
/// excerpt of the result, so every character here displaces real output.
pub fn step_limit_continuation_note(agent_id: &str, max_rounds: u32) -> String {
    format!(
        "{STEP_LIMIT_NOTE_MARKER} ([subagent] max_rounds = {max_rounds}) — the work above \
         may be incomplete. Continue this same subagent with \
         Agent {{\"resume\": \"{agent_id}\", \"prompt\": \"<what to do next>\"}}, \
         or set max_rounds = 0 for no limit.\n</system-reminder>"
    )
}

/// Drop a trailing step-limit note from a carried-over result.
///
/// A resumed subagent gets its prior result as context; the note exists only
/// to steer the *parent*, and re-injecting it would tell the subagent to
/// resume itself.
pub fn strip_step_limit_note(result: &str) -> &str {
    match result.find(STEP_LIMIT_NOTE_MARKER) {
        Some(idx) => result[..idx].trim_end(),
        None => result,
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

/// Identifies one *run* of an agent id.
///
/// An `agent_id` cannot tell a run from its predecessor. The launch closure
/// spawns the run task and registers its abort handle separately, so the
/// handle, a step report, or a terminal state belonging to a run that was
/// stopped and then resumed over could land on the *new* run: the old task
/// kept burning tokens, `turns_used` jumped backwards, and the old run's
/// completion could mark the new one finished.
///
/// Every `spawn` / `resume` bumps the sequence, and every report a run makes
/// carries the sequence it was stamped with. A report whose sequence is no
/// longer current is dropped — and an abort handle whose sequence is stale is
/// aborted on arrival, which is what finally kills the old task.
pub type RunSeq = u64;

pub struct SubagentManager {
    agents: Arc<Mutex<HashMap<String, SubagentState>>>,
    aborts: Arc<Mutex<HashMap<String, (RunSeq, AbortHandle)>>>,
    /// Agents whose stop arrived before their abort handle was registered.
    ///
    /// Handles are registered asynchronously (the launch closure spawns the
    /// run task and only then hands its `AbortHandle` to the manager), so a
    /// `stop()` that lands in between found nothing to abort while still
    /// marking the run `Cancelled` — a run that reported cancelled but kept
    /// burning tokens with its handle nowhere to be found
    /// (issues/subagent_issues.md #10). The marker lets
    /// [`Self::set_abort_handle`] abort as soon as the handle shows up.
    ///
    /// The marker names the run it stopped: a `resume()` in between starts a
    /// new run with a new sequence, and this marker must not abort *that*.
    pending_aborts: Arc<Mutex<HashMap<String, RunSeq>>>,
    /// Sequence of each agent id's current run, and the counter feeding it.
    ///
    /// A `std` lock on purpose: launch closures are plain `Fn`s that cannot
    /// await, and they have to read the sequence of the run they were invoked
    /// for synchronously — asked asynchronously later they would read the
    /// sequence of whatever run replaced theirs.
    run_seqs: std::sync::Mutex<HashMap<String, RunSeq>>,
    next_run_seq: std::sync::atomic::AtomicU64,
    /// Nested managers owned by active runs of this manager, keyed by parent
    /// `agent_id`. Stored as `Weak` so finished parents never retain dead
    /// managers; stopping a parent drains and cascades into them.
    #[allow(clippy::type_complexity)]
    child_managers:
        std::sync::Mutex<HashMap<String, Vec<(RunSeq, std::sync::Weak<SubagentManager>)>>>,
    max_concurrent: usize,
    persistence: Option<Arc<std::sync::Mutex<Connection>>>,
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
            pending_aborts: Arc::new(Mutex::new(HashMap::new())),
            run_seqs: std::sync::Mutex::new(HashMap::new()),
            next_run_seq: std::sync::atomic::AtomicU64::new(0),
            child_managers: std::sync::Mutex::new(HashMap::new()),
            max_concurrent,
            persistence: None,
            revision,
            sink: std::sync::Mutex::new(None),
        }
    }

    pub fn new_persistent(max_concurrent: usize, path: &std::path::Path) -> anyhow::Result<Self> {
        let connection = Connection::open(path)?;
        connection.busy_timeout(std::time::Duration::from_secs(5))?;
        Self::from_shared(max_concurrent, Arc::new(std::sync::Mutex::new(connection)))
    }

    /// Share an already-opened SQLite connection (e.g. with TranscriptDb / DurableHttpStore).
    pub fn from_shared(
        max_concurrent: usize,
        connection: Arc<std::sync::Mutex<Connection>>,
    ) -> anyhow::Result<Self> {
        {
            let connection = connection
                .lock()
                .map_err(|_| anyhow::anyhow!("subagent store lock poisoned"))?;
            connection.execute_batch(
                "PRAGMA journal_mode = WAL;
             CREATE TABLE IF NOT EXISTS durable_subagents (
                agent_id TEXT PRIMARY KEY,
                config_json TEXT NOT NULL,
                description TEXT NOT NULL,
                status TEXT NOT NULL,
                result TEXT,
                error TEXT,
                turns_used INTEGER NOT NULL DEFAULT 0,
                attempts INTEGER NOT NULL DEFAULT 0,
                max_attempts INTEGER NOT NULL DEFAULT 3,
                updated_at TEXT NOT NULL
             );
             UPDATE durable_subagents SET status = 'pending',
                error = 'recovered after unclean shutdown', updated_at = datetime('now')
                WHERE status = 'running' AND attempts < max_attempts;
             UPDATE durable_subagents SET status = 'failed',
                error = 'retry limit exhausted after unclean shutdown', updated_at = datetime('now')
                WHERE status = 'running' AND attempts >= max_attempts;",
            )?;
        }
        let mut agents = HashMap::new();
        {
            let connection = connection
                .lock()
                .map_err(|_| anyhow::anyhow!("subagent store lock poisoned"))?;
            let mut statement = connection.prepare(
                "SELECT agent_id, description, status, result, error, turns_used, config_json FROM durable_subagents",
            )?;
            let rows = statement.query_map([], |row| {
                let status: String = row.get(2)?;
                let config = row
                    .get::<_, String>(6)
                    .ok()
                    .and_then(|json| serde_json::from_str::<SubagentConfig>(&json).ok());
                Ok(SubagentState {
                    agent_id: row.get(0)?,
                    description: row.get(1)?,
                    status: parse_status(&status),
                    result: row.get(3)?,
                    error: row.get(4)?,
                    turns_used: row.get(5)?,
                    profile: config.as_ref().and_then(|config| config.profile.clone()),
                    subagents: config.as_ref().and_then(|config| config.subagents.clone()),
                    working_dir: config.as_ref().map(|config| config.working_dir.clone()),
                    parent_session_id: config
                        .as_ref()
                        .and_then(|config| config.parent_session_id.clone()),
                })
            })?;
            for row in rows {
                let state = row?;
                agents.insert(state.agent_id.clone(), state);
            }
        }
        Ok(Self {
            agents: Arc::new(Mutex::new(agents)),
            aborts: Arc::new(Mutex::new(HashMap::new())),
            pending_aborts: Arc::new(Mutex::new(HashMap::new())),
            run_seqs: std::sync::Mutex::new(HashMap::new()),
            next_run_seq: std::sync::atomic::AtomicU64::new(0),
            child_managers: std::sync::Mutex::new(HashMap::new()),
            max_concurrent,
            persistence: Some(connection),
            revision: tokio::sync::watch::channel(0u64).0,
            sink: std::sync::Mutex::new(None),
        })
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
        // A brand-new run for this id: bump the sequence so the previous run's
        // leftovers cannot touch it, and drop any stop marker it left behind.
        // Cleared while still holding `agents` (lock order agents → run_seqs →
        // pending_aborts): releasing it first left a window where a concurrent
        // `stop()` wrote a legitimate marker that this line then deleted.
        self.begin_run(&config.agent_id);
        self.pending_aborts.lock().await.remove(&config.agent_id);
        drop(agents);
        self.notify();
        Ok(config.agent_id)
    }

    pub async fn recoverable_configs(&self) -> anyhow::Result<Vec<SubagentConfig>> {
        let Some(persistence) = &self.persistence else {
            return Ok(Vec::new());
        };
        let connection = persistence
            .lock()
            .map_err(|_| anyhow::anyhow!("subagent store lock poisoned"))?;
        let mut statement = connection.prepare(
            "SELECT config_json FROM durable_subagents WHERE status = 'pending' AND attempts < max_attempts ORDER BY updated_at",
        )?;
        let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
        let mut configs = Vec::new();
        for row in rows {
            configs.push(serde_json::from_str(&row?)?);
        }
        Ok(configs)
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
        // The counter describes *this* run. A resumed run reports steps 1, 2,
        // 3…, so leaving the previous run's 7 in place would make the first
        // report look like the counter going backwards — i.e. like the run
        // having restarted.
        agent.turns_used = 0;
        // A new run for this id: bump the sequence so everything the previous
        // run still has in flight — a late abort handle, a step report, a
        // terminal state — is recognised as stale and dropped instead of being
        // applied to the run that just started.
        self.begin_run(agent_id);
        // A stop that arrived before its handle was registered left a marker
        // for the *previous* task; honouring it here would abort the resumed
        // run the moment its handle showed up.
        let mut pending = self.pending_aborts.lock().await;
        pending.remove(agent_id);
        drop(pending);
        drop(agents);
        self.persist_status(agent_id, "running", None, None, true)?;
        self.notify();
        Ok(())
    }

    /// Start a new run for `agent_id` and return its sequence.
    ///
    /// Caller must hold `agents` (lock order: `agents` → `run_seqs`).
    fn begin_run(&self, agent_id: &str) -> RunSeq {
        let seq = self
            .next_run_seq
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            + 1;
        self.run_seqs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(agent_id.to_string(), seq);
        seq
    }

    /// The sequence of `agent_id`'s current run (`0` when it never ran).
    ///
    /// Synchronous on purpose: launch closures are plain `Fn`s and have to read
    /// this for the run they were just invoked for, before returning.
    pub fn current_run_seq(&self, agent_id: &str) -> RunSeq {
        self.run_seqs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(agent_id)
            .copied()
            .unwrap_or(0)
    }

    /// Whether `seq` still describes `agent_id`'s current run.
    fn is_current_run(&self, agent_id: &str, seq: RunSeq) -> bool {
        self.current_run_seq(agent_id) == seq
    }

    /// Register the abort handle for a run that is already going.
    ///
    /// Two orderings this has to survive:
    ///
    /// - `stop()` landed before the handle existed. It could not abort
    ///   anything, so it left a marker in `pending_aborts`; honouring that
    ///   marker here is what makes the stop actually stop the run
    ///   (issues/subagent_issues.md #10).
    /// - the run already finished. Storing a handle for a terminal agent kept
    ///   an entry nothing would ever remove, so a fast delegation leaked one
    ///   per launch.
    ///
    /// Lock order everywhere: `agents` → `run_seqs` → `aborts` → `pending_aborts`.
    pub async fn set_abort_handle(&self, agent_id: &str, handle: AbortHandle) {
        let seq = self.current_run_seq(agent_id);
        self.set_abort_handle_for(agent_id, seq, handle).await;
    }

    /// [`Self::set_abort_handle`] for one specific run.
    ///
    /// A handle whose run has been superseded is aborted on arrival: the old
    /// task is still alive (its abort was requested while the handle did not
    /// exist yet, and `resume()` has since cleared the marker), so this is the
    /// moment it can finally be killed. Without the sequence check that late
    /// handle was stored *as the new run's* handle, so a second `stop()`
    /// aborted the corpse while the live run kept going.
    pub async fn set_abort_handle_for(&self, agent_id: &str, seq: RunSeq, handle: AbortHandle) {
        let agents = self.agents.lock().await;
        let current = self.is_current_run(agent_id, seq);
        if !current {
            drop(agents);
            handle.abort();
            return;
        }
        let active = agents
            .get(agent_id)
            .is_some_and(|agent| agent.status.is_active());
        let mut aborts = self.aborts.lock().await;
        let mut pending = self.pending_aborts.lock().await;
        // The marker names the run that was stopped: one left by a different
        // run must not abort this one, and is stale either way (the old run's
        // handle, if it ever arrives, is killed by the sequence check above).
        let stopped_early = pending
            .remove(agent_id)
            .is_some_and(|stopped_seq| stopped_seq == seq);
        if !stopped_early && active {
            aborts.insert(agent_id.to_string(), (seq, handle));
            return;
        }
        // Either a stop is waiting for this very handle, or the run already
        // finished: in both cases the handle is not stored.
        drop(pending);
        drop(aborts);
        drop(agents);
        if stopped_early {
            handle.abort();
        }
    }

    /// Record how many steps a run has started, so `TaskOutput` can tell a
    /// live delegation from one that never started
    /// (issues/subagent_issues.md #9).
    ///
    /// Only a still-running agent is updated: a step report arriving after the
    /// run reached a terminal state must not revive its counters.
    #[deprecated(note = "use SubagentProgressHandle::report_steps or set_turns_used_for")]
    pub async fn set_turns_used(&self, agent_id: &str, turns: u32) {
        let seq = self.current_run_seq(agent_id);
        self.set_turns_used_for(agent_id, seq, turns).await;
    }

    /// [`Self::set_turns_used`] for one specific run: a report from a run that
    /// was stopped and replaced must not move the new run's counter.
    ///
    /// Monotonic within a run: a lower or equal count is ignored so out-of-order
    /// reports never rewind `turns_used` (`resume()` resets it to 0 for a new run).
    pub async fn set_turns_used_for(&self, agent_id: &str, seq: RunSeq, turns: u32) {
        let mut agents = self.agents.lock().await;
        if !self.is_current_run(agent_id, seq) {
            return;
        }
        let Some(agent) = agents.get_mut(agent_id) else {
            return;
        };
        if !agent.status.is_active() {
            return;
        }
        if turns <= agent.turns_used {
            return;
        }
        agent.turns_used = turns;
        drop(agents);
        self.notify();
    }

    pub async fn complete(&self, agent_id: &str, result: String) {
        let seq = self.current_run_seq(agent_id);
        self.complete_for(agent_id, seq, result).await;
    }

    /// [`Self::complete`] for one specific run: a superseded run finishing late
    /// must not mark its successor complete.
    pub async fn complete_for(&self, agent_id: &str, seq: RunSeq, result: String) {
        let mut agents = self.agents.lock().await;
        if !self.is_current_run(agent_id, seq) {
            return;
        }
        let mut completion = None;
        if let Some(agent) = agents.get_mut(agent_id) {
            if agent.status == SubagentStatus::Running {
                agent.status = SubagentStatus::Complete;
                agent.result = Some(result.clone());
                completion = Some((agent.description.clone(), agent.parent_session_id.clone()));
            }
        }
        drop(agents);
        // Only a transition that actually happened is persisted: a late
        // `complete` arriving after a `cancelled` used to overwrite the row.
        if completion.is_some() {
            self.forget_abort(agent_id, seq).await;
            let _ = self.persist_status_from(
                agent_id,
                "complete",
                Some(&result),
                None,
                false,
                Some("running"),
            );
        }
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

    /// Mark a run cancelled (the abort that a deliberate stop performs skips
    /// the runtime's exit path, so `fail` was the only thing callers could use
    /// — painting a stop the user asked for as a failure).
    pub async fn mark_cancelled(&self, agent_id: &str, reason: Option<String>) {
        let seq = self.current_run_seq(agent_id);
        self.mark_cancelled_for(agent_id, seq, reason).await;
    }

    /// [`Self::mark_cancelled`] for one specific run.
    pub async fn mark_cancelled_for(&self, agent_id: &str, seq: RunSeq, reason: Option<String>) {
        let mut agents = self.agents.lock().await;
        if !self.is_current_run(agent_id, seq) {
            return;
        }
        let mut completion = None;
        if let Some(agent) = agents.get_mut(agent_id) {
            if agent.status == SubagentStatus::Running {
                agent.status = SubagentStatus::Cancelled;
                agent.error = reason.clone();
                completion = Some((agent.description.clone(), agent.parent_session_id.clone()));
            }
        }
        drop(agents);
        let summary = reason.as_deref();
        if completion.is_some() {
            self.forget_abort(agent_id, seq).await;
            let _ = self.persist_status_from(
                agent_id,
                "cancelled",
                None,
                summary,
                false,
                Some("running"),
            );
        }
        if let Some((description, parent)) = completion {
            self.emit_completion(
                agent_id,
                &description,
                parent,
                SubagentStatus::Cancelled,
                reason,
            );
        }
        self.notify();
    }

    pub async fn fail(&self, agent_id: &str, error: String) {
        let seq = self.current_run_seq(agent_id);
        self.fail_for(agent_id, seq, error).await;
    }

    /// [`Self::fail`] for one specific run.
    pub async fn fail_for(&self, agent_id: &str, seq: RunSeq, error: String) {
        let mut agents = self.agents.lock().await;
        if !self.is_current_run(agent_id, seq) {
            return;
        }
        let mut completion = None;
        if let Some(agent) = agents.get_mut(agent_id) {
            if agent.status == SubagentStatus::Running {
                agent.status = SubagentStatus::Failed;
                agent.error = Some(error.clone());
                completion = Some((agent.description.clone(), agent.parent_session_id.clone()));
            }
        }
        drop(agents);
        if completion.is_some() {
            self.forget_abort(agent_id, seq).await;
            let _ = self.persist_status_from(
                agent_id,
                "failed",
                None,
                Some(&error),
                false,
                Some("running"),
            );
        }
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

    /// Drop `agent_id`'s abort handle, but only if it belongs to `seq`.
    ///
    /// A run reaching a terminal state must not take the *next* run's handle
    /// with it: that handle is the only thing a later `stop()` could abort.
    async fn forget_abort(&self, agent_id: &str, seq: RunSeq) {
        let mut aborts = self.aborts.lock().await;
        if aborts
            .get(agent_id)
            .is_some_and(|(handle_seq, _)| *handle_seq == seq)
        {
            aborts.remove(agent_id);
        }
    }

    /// Mark cancelled and abort the running tokio task if present.
    ///
    /// The abort handle may not be registered yet (the launch closure spawns
    /// the run task first and hands the handle over asynchronously), in which
    /// case there is nothing to abort right now: `pending_aborts` remembers the
    /// stop so [`Self::set_abort_handle`] aborts the run the moment the handle
    /// arrives. Without that marker a stop landing in the gap reported
    /// `Cancelled` while the run kept burning tokens, and no one could ever
    /// stop it (issues/subagent_issues.md #10).
    ///
    /// The `agents` lock is held across the handle bookkeeping on purpose:
    /// releasing it right after the status flip let `set_abort_handle` observe
    /// `Cancelled` (so it stored nothing) while the pending marker was not yet
    /// written (so nothing aborted either) — the same lost stop, one
    /// interleaving later.
    /// Register a nested [`SubagentManager`] owned by `(agent_id, seq)`.
    ///
    /// If that run was already stopped/cancelled before its runtime reached
    /// registration, the child manager is stopped immediately instead of
    /// registering it.
    pub async fn register_child_manager_for(
        &self,
        agent_id: &str,
        seq: RunSeq,
        child: &Arc<SubagentManager>,
    ) {
        let already_cancelled = {
            let agents = self.agents.lock().await;
            let pending = self.pending_aborts.lock().await;
            self.current_run_seq(agent_id) != seq
                || pending.get(agent_id) == Some(&seq)
                || agents
                    .get(agent_id)
                    .is_none_or(|a| matches!(a.status, SubagentStatus::Cancelled))
        };
        if already_cancelled {
            child.stop_all().await;
            return;
        }
        let mut children = self
            .child_managers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let entry = children.entry(agent_id.to_string()).or_default();
        entry.retain(|(_, w)| w.strong_count() > 0);
        entry.push((seq, Arc::downgrade(child)));
    }

    fn take_child_managers(&self, agent_id: &str) -> Vec<Arc<SubagentManager>> {
        let mut children = self
            .child_managers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(list) = children.remove(agent_id) else {
            return Vec::new();
        };
        list.into_iter()
            .filter_map(|(_, weak)| weak.upgrade())
            .collect()
    }

    async fn stop_single_with_children(
        &self,
        agent_id: &str,
    ) -> anyhow::Result<(SubagentState, Vec<Arc<SubagentManager>>)> {
        let mut agents = self.agents.lock().await;
        let agent = agents
            .get_mut(agent_id)
            .ok_or_else(|| anyhow::anyhow!("Unknown task_id: {agent_id}"))?;

        match agent.status {
            SubagentStatus::Running | SubagentStatus::Pending => {
                let previous = match agent.status {
                    SubagentStatus::Pending => "pending",
                    _ => "running",
                };
                agent.status = SubagentStatus::Cancelled;
                agent.error = Some("Stopped by TaskStop".into());
                let snapshot = agent.clone();
                // The marker belongs to the run being stopped. A `resume()`
                // before the handle arrives bumps the sequence, so the marker
                // must name *this* run or it would abort the resumed one.
                let seq = self.current_run_seq(agent_id);
                // Lock order everywhere: agents → run_seqs → aborts → pending_aborts.
                let mut aborts = self.aborts.lock().await;
                let mut pending = self.pending_aborts.lock().await;
                let handle = aborts.remove(agent_id).map(|(_, handle)| handle);
                if handle.is_none() {
                    pending.insert(agent_id.to_string(), seq);
                }
                drop(pending);
                drop(aborts);
                drop(agents);
                if let Some(handle) = handle {
                    handle.abort();
                }
                let children = self.take_child_managers(agent_id);
                let _ = self.persist_status_from(
                    agent_id,
                    "cancelled",
                    None,
                    Some("Stopped by TaskStop"),
                    false,
                    Some(previous),
                );
                self.emit_completion(
                    agent_id,
                    &snapshot.description,
                    snapshot.parent_session_id.clone(),
                    SubagentStatus::Cancelled,
                    Some("Stopped by TaskStop".into()),
                );
                self.notify();
                Ok((snapshot, children))
            }
            other => Err(anyhow::anyhow!(
                "Task {agent_id} is not running (status={other:?})"
            )),
        }
    }

    pub async fn stop(&self, agent_id: &str) -> anyhow::Result<SubagentState> {
        let (snapshot, mut queue) = self.stop_single_with_children(agent_id).await?;
        Self::drain_stop_queue(&mut queue).await;
        Ok(snapshot)
    }

    /// Stop every active run in this manager and cascade into all nested
    /// child managers.
    pub async fn stop_all(&self) {
        let active_ids: Vec<String> = {
            let agents = self.agents.lock().await;
            agents
                .iter()
                .filter(|(_, s)| {
                    matches!(s.status, SubagentStatus::Pending | SubagentStatus::Running)
                })
                .map(|(id, _)| id.clone())
                .collect()
        };
        let mut queue = Vec::new();
        for id in active_ids {
            if let Ok((_, children)) = self.stop_single_with_children(&id).await {
                queue.extend(children);
            }
        }
        Self::drain_stop_queue(&mut queue).await;
    }

    async fn drain_stop_queue(queue: &mut Vec<Arc<SubagentManager>>) {
        while let Some(mgr) = queue.pop() {
            let active_ids: Vec<String> = {
                let agents = mgr.agents.lock().await;
                agents
                    .iter()
                    .filter(|(_, s)| {
                        matches!(s.status, SubagentStatus::Pending | SubagentStatus::Running)
                    })
                    .map(|(id, _)| id.clone())
                    .collect()
            };
            for id in active_ids {
                if let Ok((_, children)) = mgr.stop_single_with_children(&id).await {
                    queue.extend(children);
                }
            }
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
        let Some(persistence) = &self.persistence else {
            return Ok(());
        };
        let connection = persistence
            .lock()
            .map_err(|_| anyhow::anyhow!("subagent store lock poisoned"))?;
        connection.execute(
            "INSERT INTO durable_subagents(agent_id, config_json, description, status, attempts, max_attempts, updated_at)
             VALUES (?1, ?2, ?3, 'running', 1, 3, ?4)",
            params![config.agent_id, serde_json::to_string(config)?, config.description, chrono::Utc::now().to_rfc3339()],
        )?;
        Ok(())
    }

    fn persist_status(
        &self,
        agent_id: &str,
        status: &str,
        result: Option<&str>,
        error: Option<&str>,
        increment_attempts: bool,
    ) -> anyhow::Result<()> {
        self.persist_status_from(agent_id, status, result, error, increment_attempts, None)
    }

    /// Write a status transition, optionally requiring the row to be in a
    /// particular state first.
    ///
    /// `from` is what makes a terminal transition idempotent: the in-memory
    /// state machine only moves out of `running`, but the unconditional UPDATE
    /// let a late `fail` overwrite a `cancelled` that had already been
    /// recorded (and vice versa), so reopening the store disagreed with what
    /// the process had just decided. `None` keeps the old behaviour for the
    /// `running` transition, which is also how a retried attempt re-arms a row.
    fn persist_status_from(
        &self,
        agent_id: &str,
        status: &str,
        result: Option<&str>,
        error: Option<&str>,
        increment_attempts: bool,
        from: Option<&str>,
    ) -> anyhow::Result<()> {
        let Some(persistence) = &self.persistence else {
            return Ok(());
        };
        let connection = persistence
            .lock()
            .map_err(|_| anyhow::anyhow!("subagent store lock poisoned"))?;
        match from {
            Some(expected) => connection.execute(
                "UPDATE durable_subagents SET status = ?1, result = COALESCE(?2, result),
                 error = ?3, attempts = attempts + ?4, updated_at = ?5
                 WHERE agent_id = ?6 AND status = ?7",
                params![
                    status,
                    result,
                    error,
                    i64::from(increment_attempts),
                    chrono::Utc::now().to_rfc3339(),
                    agent_id,
                    expected
                ],
            )?,
            None => connection.execute(
                "UPDATE durable_subagents SET status = ?1, result = COALESCE(?2, result), error = ?3,
                 attempts = attempts + ?4, updated_at = ?5 WHERE agent_id = ?6",
                params![
                    status,
                    result,
                    error,
                    i64::from(increment_attempts),
                    chrono::Utc::now().to_rfc3339(),
                    agent_id
                ],
            )?,
        };
        Ok(())
    }
}

fn parse_status(status: &str) -> SubagentStatus {
    SubagentStatus::from_wire(status)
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

    /// The typed (Serde) path must read a status exactly like `from_wire`.
    ///
    /// The derive was a second authority that *rejected* unknown strings, so a
    /// peer sending a status this build does not know made the whole
    /// `SubagentState` record fail to parse and took every other run in the
    /// mirror down with it.
    #[test]
    fn the_typed_path_reads_an_unknown_status_as_unknown() {
        for wire in ["pending", "running", "complete", "failed", "cancelled"] {
            let typed: SubagentStatus =
                serde_json::from_str(&format!("\"{wire}\"")).expect("known status parses");
            assert_eq!(typed, SubagentStatus::from_wire(wire), "{wire}");
        }

        // A status from a newer / rolled-back server: not an error, `Unknown`.
        let typed: SubagentStatus =
            serde_json::from_str("\"paused\"").expect("an unknown status must not fail");
        assert_eq!(typed, SubagentStatus::Unknown);
        assert_eq!(typed, SubagentStatus::from_wire("paused"));

        // The whole record still parses, so one unrecognised run cannot take
        // the rest of the mirror with it.
        let state: SubagentState = serde_json::from_str(
            r#"{
                "agent_id": "a1",
                "description": "d",
                "status": "paused",
                "result": null,
                "error": null,
                "turns_used": 2
            }"#,
        )
        .expect("the record must survive an unknown status");
        assert_eq!(state.status, SubagentStatus::Unknown);

        // Serializing still writes the wire string, and the round trip holds.
        assert_eq!(
            serde_json::to_string(&SubagentStatus::Unknown).unwrap(),
            "\"unknown\""
        );
        for status in [
            SubagentStatus::Pending,
            SubagentStatus::Running,
            SubagentStatus::Complete,
            SubagentStatus::Failed,
            SubagentStatus::Cancelled,
            SubagentStatus::Unknown,
        ] {
            let json = serde_json::to_string(&status).unwrap();
            let back: SubagentStatus = serde_json::from_str(&json).unwrap();
            assert_eq!(back, status, "{json}");
        }
    }

    /// One reading of the status wire strings, shared by the durable store and
    /// every client. `unknown` used to be "not active" in the TUI and "failed"
    /// in `parse_status` — the same datum interpreted two ways.
    #[test]
    fn subagent_status_has_one_wire_reading() {
        for (wire, expected) in [
            ("pending", SubagentStatus::Pending),
            ("running", SubagentStatus::Running),
            ("complete", SubagentStatus::Complete),
            ("failed", SubagentStatus::Failed),
            ("cancelled", SubagentStatus::Cancelled),
        ] {
            assert_eq!(SubagentStatus::from_wire(wire), expected);
            assert_eq!(parse_status(wire), expected, "store and wire agree");
            assert_eq!(expected.as_wire(), wire, "roundtrip");
        }
        // An unknown string is its own variant: neither live nor finished, so
        // it cannot invent a failure the peer never reported.
        let unknown = SubagentStatus::from_wire("unknown");
        assert_eq!(parse_status("unknown"), unknown);
        assert_eq!(unknown, SubagentStatus::Unknown);
        assert_eq!(unknown.as_wire(), "unknown", "roundtrip");
        assert!(!unknown.is_active(), "an unknown status is not active");
        assert!(
            !unknown.is_terminal(),
            "an unknown status must not be reported as a finished run"
        );
        assert!(
            !unknown.notifies_on_completion(),
            "an unreadable status is not a failure report"
        );
        // Active vs terminal still partition every *known* variant, and Unknown
        // sits outside both.
        for status in [
            SubagentStatus::Pending,
            SubagentStatus::Running,
            SubagentStatus::Complete,
            SubagentStatus::Failed,
            SubagentStatus::Cancelled,
        ] {
            assert_ne!(status.is_active(), status.is_terminal());
        }
        assert!(!unknown.is_active() && !unknown.is_terminal());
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
            extra_dirs: Vec::new(),
            progress: None,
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
                extra_dirs: Vec::new(),
                progress: None,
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

    /// A deliberate stop (`tasks.stop`, a parent interrupt) must record
    /// `Cancelled` — not `Failed`. The abort skips the runtime's exit path, so
    /// callers used `fail()` and the strip painted a red failure for something
    /// the user asked to stop.
    #[tokio::test]
    async fn a_stopped_run_is_cancelled_not_failed() {
        let manager = SubagentManager::new(2);
        let events: std::sync::Arc<std::sync::Mutex<Vec<SubagentCompletion>>> =
            std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink_events = events.clone();
        manager.set_completion_sink(std::sync::Arc::new(move |completion| {
            sink_events.lock().unwrap().push(completion);
        }));
        manager
            .spawn(SubagentConfig {
                agent_id: "agent-cancel".into(),
                description: "stopped".into(),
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
                extra_dirs: Vec::new(),
                progress: None,
            })
            .await
            .unwrap();
        manager
            .mark_cancelled("agent-cancel", Some("interrupted".into()))
            .await;

        let state = manager.get_state("agent-cancel").await.unwrap();
        assert_eq!(state.status, SubagentStatus::Cancelled);
        {
            let events = events.lock().unwrap();
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].status, SubagentStatus::Cancelled);
            assert_eq!(events[0].summary.as_deref(), Some("interrupted"));
        }
        // A cancelled run is terminal: a later failure report must not flip it.
        manager.fail("agent-cancel", "too late".into()).await;
        assert_eq!(
            manager.get_state("agent-cancel").await.unwrap().status,
            SubagentStatus::Cancelled
        );
    }

    /// The terminal transition must hold on disk too, not just in memory.
    ///
    /// `a_stopped_run_is_cancelled_not_failed` builds `SubagentManager::new(2)`
    /// (no persistence) and only reads memory, so the unconditional UPDATE that
    /// let a late `fail` overwrite a recorded `cancelled` was invisible. Reopen
    /// the store: it has to agree with what the process decided.
    #[tokio::test]
    async fn a_late_failure_does_not_overwrite_a_persisted_cancellation() {
        let path =
            std::env::temp_dir().join(format!("kkagent-subagent-{}.db", uuid::Uuid::new_v4()));
        let manager = SubagentManager::new_persistent(2, &path).unwrap();
        manager
            .spawn(SubagentConfig {
                agent_id: "agent-cancel".into(),
                description: "stopped".into(),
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
                extra_dirs: Vec::new(),
                progress: None,
            })
            .await
            .unwrap();
        manager
            .mark_cancelled("agent-cancel", Some("interrupted".into()))
            .await;
        manager.fail("agent-cancel", "too late".into()).await;
        manager
            .complete("agent-cancel", "also too late".into())
            .await;
        assert_eq!(
            manager.get_state("agent-cancel").await.unwrap().status,
            SubagentStatus::Cancelled,
            "in memory the first terminal transition wins"
        );

        // Reopen from disk: the row must still say cancelled, not failed.
        let reopened = SubagentManager::new_persistent(2, &path).unwrap();
        let state = reopened.get_state("agent-cancel").await.unwrap();
        assert_eq!(
            state.status,
            SubagentStatus::Cancelled,
            "the persisted row must not be overwritten by the late reports: {state:?}"
        );

        // And the reverse: a late cancellation must not replace a completion.
        manager
            .spawn(SubagentConfig {
                agent_id: "agent-done".into(),
                description: "finished".into(),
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
                extra_dirs: Vec::new(),
                progress: None,
            })
            .await
            .unwrap();
        manager.complete("agent-done", "the answer".into()).await;
        manager
            .mark_cancelled("agent-done", Some("late stop".into()))
            .await;
        let reopened = SubagentManager::new_persistent(2, &path).unwrap();
        let state = reopened.get_state("agent-done").await.unwrap();
        assert_eq!(state.status, SubagentStatus::Complete, "{state:?}");
        assert_eq!(state.result.as_deref(), Some("the answer"));
        drop(manager);
        drop(reopened);
        let _ = std::fs::remove_file(path);
    }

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
            extra_dirs: Vec::new(),
            progress: None,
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

    #[test]
    fn step_limit_note_round_trips_and_strips_for_resume() {
        let note = step_limit_continuation_note("agent-9", 16);
        let result = format!("Partial findings: {note}");
        // The parent sees the note; a resumed subagent gets its own output
        // back without being told to resume itself.
        assert!(result.contains("max_rounds = 16"));
        assert_eq!(
            strip_step_limit_note(&result),
            "Partial findings:",
            "the note itself is stripped, real output stays"
        );
        // Ordinary results pass through untouched.
        assert_eq!(strip_step_limit_note("all good"), "all good");
    }

    /// A step report is what makes `turns_used` trustworthy: it must land on
    /// the in-memory state (which `TaskOutput` reads) and survive a resume.
    /// Without it the field stayed at its spawn value `0` for the whole run,
    /// so a parent read a busy agent as "never started" and stopped it
    /// (issues/subagent_issues.md #9).
    #[tokio::test]
    async fn step_reports_reach_the_manager_state() {
        let manager = Arc::new(SubagentManager::new(2));
        manager
            .spawn(SubagentConfig {
                agent_id: "agent-steps".into(),
                description: "count me".into(),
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
                extra_dirs: Vec::new(),
                progress: None,
            })
            .await
            .unwrap();
        assert_eq!(
            manager.get_state("agent-steps").await.unwrap().turns_used,
            0,
            "a freshly spawned run has counted no step yet"
        );

        let handle = SubagentProgressHandle::new(Arc::clone(&manager), "agent-steps");
        handle.report_steps(1).await;
        assert_eq!(
            manager.get_state("agent-steps").await.unwrap().turns_used,
            1
        );
        handle.report_steps(7).await;
        assert_eq!(
            manager.get_state("agent-steps").await.unwrap().turns_used,
            7,
            "the counter is the run's latest step, not a delta"
        );

        // A terminal run keeps its final count: a late report (the loop's own
        // last round racing a stop) must not resurrect the counters.
        manager
            .mark_cancelled("agent-steps", Some("stopped".into()))
            .await;
        handle.report_steps(8).await;
        assert_eq!(
            manager.get_state("agent-steps").await.unwrap().turns_used,
            7
        );
    }

    /// A `stop()` that lands before the launch closure registers its abort
    /// handle must still stop the run once the handle shows up.
    ///
    /// The handle used to be registered asynchronously after the task was
    /// spawned, so this exact ordering marked the run `Cancelled` while the
    /// task kept running with nobody able to abort it
    /// (issues/subagent_issues.md #10).
    #[tokio::test]
    async fn a_stop_before_the_abort_handle_still_aborts_the_run() {
        let manager = SubagentManager::new(2);
        manager
            .spawn(SubagentConfig {
                agent_id: "agent-race".into(),
                description: "stop me".into(),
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
                extra_dirs: Vec::new(),
                progress: None,
            })
            .await
            .unwrap();

        // The run task: a future that only ever ends by being aborted.
        let join = tokio::spawn(async {
            std::future::pending::<()>().await;
        });

        // Stop first, register the handle afterwards — the ordering the old
        // code lost the handle to.
        manager.stop("agent-race").await.unwrap();
        assert_eq!(
            manager.get_state("agent-race").await.unwrap().status,
            SubagentStatus::Cancelled
        );
        manager
            .set_abort_handle("agent-race", join.abort_handle())
            .await;

        // The abort must take effect: the task has to end cancelled within the
        // timeout instead of running forever.
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(2), join).await;
        match outcome {
            Ok(Err(error)) => assert!(
                error.is_cancelled(),
                "the late handle must abort the run: {error:?}"
            ),
            Ok(Ok(())) => panic!("the run must not have run to completion"),
            Err(_) => panic!("a stop before the handle was registered never aborted the run"),
        }
    }

    /// The pending-stop marker belongs to the task that was stopped. Resuming
    /// the same agent id starts a new task, so a leftover marker must not abort
    /// it — and the step counter has to start over with it.
    #[tokio::test]
    async fn resuming_after_an_early_stop_starts_a_clean_run() {
        let manager = SubagentManager::new(2);
        manager
            .spawn(SubagentConfig {
                agent_id: "agent-resume".into(),
                description: "resume me".into(),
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
                extra_dirs: Vec::new(),
                progress: None,
            })
            .await
            .unwrap();
        // Work happened, then an early stop (no handle registered yet).
        let seq = manager.current_run_seq("agent-resume");
        manager.set_turns_used_for("agent-resume", seq, 7).await;
        // Out-of-order lower step count must not rewind turns_used within a run.
        manager.set_turns_used_for("agent-resume", seq, 3).await;
        assert_eq!(
            manager.get_state("agent-resume").await.unwrap().turns_used,
            7,
            "turns_used must be monotonic within a run"
        );
        manager.stop("agent-resume").await.unwrap();
        // Resume: the new run must not inherit the old marker or the old count.
        manager.resume("agent-resume").await.unwrap();
        let state = manager.get_state("agent-resume").await.unwrap();
        assert_eq!(state.status, SubagentStatus::Running);
        assert_eq!(state.turns_used, 0, "a resumed run counts its own steps");

        let live = Arc::new(manager);
        let progress = SubagentProgressHandle::new(Arc::clone(&live), "agent-resume");
        progress.report_steps(1).await;
        let join = tokio::spawn(async {
            std::future::pending::<()>().await;
        });
        live.set_abort_handle("agent-resume", join.abort_handle())
            .await;
        // If the stale marker had survived, registering the handle would have
        // aborted this brand-new run immediately.
        tokio::task::yield_now().await;
        assert!(
            !join.is_finished(),
            "a stale stop marker must not abort the resumed run"
        );
        assert_eq!(live.get_state("agent-resume").await.unwrap().turns_used, 1);
        join.abort();
    }

    /// A run stopped *before* its abort handle was registered, then replaced by
    /// a `resume()`, must not take the new run with it — and the old task has
    /// to actually die.
    ///
    /// The ordering: run A is spawned (its handle not yet registered) → `stop()`
    /// marks it `Cancelled` → `resume()` starts run B → B's handle arrives →
    /// A's handle finally arrives. Keyed only by `agent_id`, A's late handle was
    /// stored *as B's* handle, so a second `stop()` aborted the corpse while B
    /// kept running, and A — never aborted — went on burning tokens while also
    /// reporting its steps and its completion onto B.
    #[tokio::test]
    async fn a_late_handle_from_a_superseded_run_aborts_that_run_not_its_successor() {
        let manager = Arc::new(SubagentManager::new(2));
        let config = |agent_id: &str| SubagentConfig {
            agent_id: agent_id.into(),
            description: "raced".into(),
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
            extra_dirs: Vec::new(),
            progress: None,
        };

        // Run A: spawned, never able to finish on its own.
        manager.spawn(config("agent-old")).await.unwrap();
        let old_handle = SubagentProgressHandle::new(Arc::clone(&manager), "agent-old");
        let old_join = tokio::spawn(async {
            std::future::pending::<()>().await;
        });

        // Stop lands while A's abort handle is still unregistered.
        manager.stop("agent-old").await.unwrap();
        // Resume starts run B.
        manager.resume("agent-old").await.unwrap();
        let new_handle = SubagentProgressHandle::new(Arc::clone(&manager), "agent-old");

        // B registers its handle first, then A's late handle arrives.
        let new_join = tokio::spawn(async {
            std::future::pending::<()>().await;
        });
        new_handle.set_abort_handle(new_join.abort_handle()).await;
        old_handle.set_abort_handle(old_join.abort_handle()).await;

        // The stale handle must have been aborted on arrival: run A is dead.
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(2), old_join).await;
        match outcome {
            Ok(Err(error)) => assert!(
                error.is_cancelled(),
                "the stale run must be aborted: {error:?}"
            ),
            Ok(Ok(())) => panic!("the stale run must not have run to completion"),
            Err(_) => panic!("a superseded run's late handle must abort that run"),
        }
        // ...and run B must still be alive: its handle was not overwritten.
        assert!(
            !new_join.is_finished(),
            "the live run must not be aborted by its predecessor's late handle"
        );

        // A late step report and completion from the dead run must not touch B.
        old_handle.report_steps(9).await;
        old_handle.complete("stale result".into()).await;
        let state = manager.get_state("agent-old").await.unwrap();
        assert_eq!(
            state.status,
            SubagentStatus::Running,
            "a superseded run must not mark its successor complete"
        );
        assert_eq!(
            state.turns_used, 0,
            "a superseded run must not move its successor's step counter"
        );

        // A second stop must reach the *live* run, not the corpse.
        manager.stop("agent-old").await.unwrap();
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(2), new_join).await;
        match outcome {
            Ok(Err(error)) => assert!(
                error.is_cancelled(),
                "stop must abort the live run: {error:?}"
            ),
            Ok(Ok(())) => panic!("the live run must not have run to completion"),
            Err(_) => panic!("a stop after a resume+late handle must still abort the live run"),
        }
    }

    #[tokio::test]
    async fn stop_cascades_to_nested_child_managers() {
        let mgr_a = Arc::new(SubagentManager::new(4));
        let mgr_b = Arc::new(SubagentManager::new(4));
        let mgr_c = Arc::new(SubagentManager::new(4));

        let cfg = |id: &str| SubagentConfig {
            agent_id: id.into(),
            description: id.into(),
            prompt: "hold".into(),
            model: None,
            profile: None,
            subagents: None,
            working_dir: "/tmp".into(),
            parent_session_id: None,
            parent_tool_call_id: None,
            run_in_background: true,
            depth: 0,
            parent_model: None,
            tool_allowlist: None,
            tool_gate: None,
            load_project_instructions: true,
            extra_dirs: Vec::new(),
            progress: None,
        };

        mgr_a.spawn(cfg("a")).await.unwrap();
        let h_a = SubagentProgressHandle::new(mgr_a.clone(), "a");
        h_a.register_child_manager(&mgr_b).await;

        mgr_b.spawn(cfg("b")).await.unwrap();
        let h_b = SubagentProgressHandle::new(mgr_b.clone(), "b");
        h_b.register_child_manager(&mgr_c).await;

        mgr_c.spawn(cfg("c")).await.unwrap();
        let h_c = SubagentProgressHandle::new(mgr_c.clone(), "c");

        let join_a = tokio::spawn(async { std::future::pending::<()>().await });
        let join_b = tokio::spawn(async { std::future::pending::<()>().await });
        let join_c = tokio::spawn(async { std::future::pending::<()>().await });
        h_a.set_abort_handle(join_a.abort_handle()).await;
        h_b.set_abort_handle(join_b.abort_handle()).await;
        h_c.set_abort_handle(join_c.abort_handle()).await;

        mgr_a.stop("a").await.unwrap();

        let timeout = std::time::Duration::from_secs(2);
        assert!(tokio::time::timeout(timeout, join_a)
            .await
            .unwrap()
            .unwrap_err()
            .is_cancelled());
        assert!(tokio::time::timeout(timeout, join_b)
            .await
            .unwrap()
            .unwrap_err()
            .is_cancelled());
        assert!(tokio::time::timeout(timeout, join_c)
            .await
            .unwrap()
            .unwrap_err()
            .is_cancelled());

        assert_eq!(
            mgr_a.get_state("a").await.unwrap().status,
            SubagentStatus::Cancelled
        );
        assert_eq!(
            mgr_b.get_state("b").await.unwrap().status,
            SubagentStatus::Cancelled
        );
        assert_eq!(
            mgr_c.get_state("c").await.unwrap().status,
            SubagentStatus::Cancelled
        );
    }
}
