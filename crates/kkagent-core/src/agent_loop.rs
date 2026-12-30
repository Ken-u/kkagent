use crate::provider_factory::create_provider;
use kkagent_config::AppConfig;
use kkagent_llm::{ChatContent, ChatMessage, LlmRequest, StreamEvent, ThinkingParams, ToolDef};
use kkagent_protocol::goal::GoalManager;
use kkagent_protocol::{AgentEvent, SessionStatus};
use kkagent_tools::{infer_accesses, ToolContext, ToolOutput, ToolRegistry};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, Mutex};
use tokio::task::{AbortHandle, JoinHandle};

use crate::context_projector::{fold_old_media, project_owned, project_strict, ProjectOptions};
use crate::file_conflict::FileConflictTracker;
use crate::full_compaction::{
    compact_full, compact_full_async, observe_context_overflow, CompactionPolicy,
    CompactionStrategy, MAX_OVERFLOW_COMPACTION_ATTEMPTS,
};
use crate::model_capability::ModelCapability;
use crate::permission::{PermissionChain, PermissionDecision};
use crate::plan_review::{
    format_auto_approved_plan, resolve_exit_plan_approval, PlanReviewDisplay,
};
use crate::session::Session;
use crate::storage::{NewMessage, SessionPatch, SessionStore, SqliteSessionStore};
use crate::token_counting::TokenCountingStrategy;
use crate::tool_results::{TOOL_RESULT_MAX_CHARS, TOOL_RESULT_PREVIEW_CHARS};
use crate::tool_scheduler::{box_start, SchedulerStatus, ToolCallTask, ToolScheduler};
use crate::transcript::TranscriptDb;
use std::path::PathBuf;
use std::sync::OnceLock;

mod acp_turn;
#[cfg(test)]
mod allowlist_tests;

const STREAM_DELTA_FLUSH_INTERVAL: Duration = Duration::from_millis(16);
const STREAM_DELTA_FLUSH_BYTES: usize = 64;
const STREAM_INTERRUPT_POLL_INTERVAL: Duration = Duration::from_millis(100);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StreamDeltaKind {
    Message,
    Thinking,
}

#[derive(Debug, Default)]
struct StreamDeltaBuffer {
    kind: Option<StreamDeltaKind>,
    text: String,
    buffered_at: Option<Instant>,
}

impl StreamDeltaBuffer {
    /// Append a provider chunk. A kind change flushes the previous kind first
    /// so message/thinking/tool event ordering remains exact.
    fn push(&mut self, kind: StreamDeltaKind, text: String) -> Option<(StreamDeltaKind, String)> {
        let flushed = if self.kind.is_some_and(|current| current != kind) {
            self.take()
        } else {
            None
        };
        if self.text.is_empty() {
            self.kind = Some(kind);
            self.buffered_at = Some(Instant::now());
        }
        self.text.push_str(&text);
        if flushed.is_none() && self.text.len() >= STREAM_DELTA_FLUSH_BYTES {
            self.take()
        } else {
            flushed
        }
    }

    fn take(&mut self) -> Option<(StreamDeltaKind, String)> {
        let kind = self.kind.take()?;
        self.buffered_at = None;
        Some((kind, std::mem::take(&mut self.text)))
    }

    fn is_due(&self) -> bool {
        self.buffered_at
            .is_some_and(|started| started.elapsed() >= STREAM_DELTA_FLUSH_INTERVAL)
    }

    fn wait_duration(&self) -> Duration {
        let Some(started) = self.buffered_at else {
            return STREAM_INTERRUPT_POLL_INTERVAL;
        };
        STREAM_DELTA_FLUSH_INTERVAL
            .saturating_sub(started.elapsed())
            .min(STREAM_INTERRUPT_POLL_INTERVAL)
    }
}

async fn send_buffered_delta(
    event_tx: &mpsc::Sender<AgentEvent>,
    session_id: &str,
    delta: Option<(StreamDeltaKind, String)>,
) {
    let Some((kind, text)) = delta else {
        return;
    };
    let event = match kind {
        StreamDeltaKind::Message => AgentEvent::MessageDelta {
            session_id: session_id.to_owned(),
            text,
        },
        StreamDeltaKind::Thinking => AgentEvent::ThinkingDelta {
            session_id: session_id.to_owned(),
            text,
        },
    };
    let _ = event_tx.send(event).await;
}

async fn send_or_defer_delta(
    event_tx: &mpsc::Sender<AgentEvent>,
    session_id: &str,
    delta: Option<(StreamDeltaKind, String)>,
    deferred: &mut Vec<(StreamDeltaKind, String)>,
    defer: bool,
) {
    let Some(delta) = delta else {
        return;
    };
    if defer {
        deferred.push(delta);
    } else {
        send_buffered_delta(event_tx, session_id, Some(delta)).await;
    }
}

async fn flush_deferred_deltas(
    event_tx: &mpsc::Sender<AgentEvent>,
    session_id: &str,
    deferred: &mut Vec<(StreamDeltaKind, String)>,
) {
    for delta in deferred.drain(..) {
        send_buffered_delta(event_tx, session_id, Some(delta)).await;
    }
}

fn global_file_tracker() -> &'static FileConflictTracker {
    static TRACKER: OnceLock<FileConflictTracker> = OnceLock::new();
    TRACKER.get_or_init(FileConflictTracker::new)
}

/// Tools whose successful execution may rewrite arbitrary workspace files
/// without going through Read/Edit/Write, so all tracked file hashes must be
/// re-snapshotted afterwards to keep the stale-file gate accurate.
fn tool_may_mutate_workspace(name: &str) -> bool {
    match name {
        "Bash" => true,
        "Agent" | "AgentSwarm" => true,
        n => n.starts_with("mcp__"),
    }
}

pub struct AgentLoop {
    config: Arc<AppConfig>,
    headless_mode: bool,
    tools: Arc<ToolRegistry>,
    permission: Arc<Mutex<PermissionChain>>,
    event_tx: mpsc::Sender<AgentEvent>,
    abort_registry: Arc<Mutex<HashMap<String, AbortHandle>>>,
    /// Max LLM rounds per top-level run_turn (tool recursion counts); 0 is unlimited.
    max_rounds: u32,
    hooks: Option<Arc<kkagent_mcp::HookManager>>,
    goal_mgr: Option<Arc<GoalManager>>,
    /// Where oversized tool results are spilled. `None` keeps results inline
    /// (truncated with a notice) — used by subagent loops that share the
    /// parent's store instead of owning one.
    tool_result_store: Option<Arc<ToolResultStore>>,
    /// When attached, every complete message pushed during a turn is appended
    /// to the session store at once (never per stream chunk). Cuts the crash
    /// window from a whole turn down to the currently streaming/executing step.
    session_store: Option<Arc<dyn SessionStore>>,
    /// Vision-proxy description cache shared across turns (see `vision_proxy`).
    vision_cache: Arc<Mutex<crate::vision_proxy::VisionCache>>,
    /// Backends for sessions whose model is an `acp:<plugin>.<agent>` alias
    /// (see `acp_turn`). Without it such sessions fail with a readable error.
    acp_backends: Option<Arc<crate::acp_backend::AcpBackendHub>>,
    /// When set, approval ids are derived from this namespace (a durable task
    /// id) instead of random: the same task asking for the same thing again,
    /// for instance after a server restart re-ran it, gets the same id.
    approval_namespace: Option<String>,
    approval_counter: std::sync::atomic::AtomicU64,
    /// Live step counter for a delegated run: every round reports its step
    /// index back to the owning [`SubagentManager`], which is the only way
    /// `SubagentState::turns_used` can say "this agent is working" instead of
    /// staying at its spawn value (issues/subagent_issues.md #9).
    ///
    /// [`SubagentManager`]: kkagent_protocol::subagent::SubagentManager
    progress: Option<kkagent_protocol::subagent::SubagentProgressHandle>,
}

/// Await `future`, giving up after `limit_secs` (`None` waits without limit).
async fn wait_within<F: std::future::Future>(
    limit_secs: Option<u64>,
    future: F,
) -> Result<F::Output, tokio::time::error::Elapsed> {
    match limit_secs {
        Some(seconds) => {
            tokio::time::timeout(std::time::Duration::from_secs(seconds), future).await
        }
        None => Ok(future.await),
    }
}

/// An approval id that stays the same when the same durable task asks the same
/// question in the same order: `sha256(namespace | ordinal | tool | input)`.
fn stable_approval_id(
    namespace: &str,
    ordinal: u64,
    tool_name: &str,
    input: &serde_json::Value,
) -> String {
    let material = format!("{namespace}\0{ordinal}\0{tool_name}\0{input}");
    let digest = crate::workspace_registry::sha256_hex(material.as_bytes());
    format!("apr_{}", &digest[..32])
}

/// Spills oversized tool results to `<config_dir>/tool-results/` and, when a
/// transcript DB is attached, records the mapping for trash archival.
pub struct ToolResultStore {
    config_dir: PathBuf,
    db: Option<TranscriptDb>,
    /// When set (subagents), files are bucketed under this parent session id
    /// and no DB rows are written — the parent's trash sweep covers the files.
    bucket_override: Option<String>,
}

pub struct RecordedToolResult {
    pub file_path: PathBuf,
}

impl ToolResultStore {
    pub fn new(config_dir: PathBuf, db: Option<TranscriptDb>) -> Self {
        Self {
            config_dir,
            db,
            bucket_override: None,
        }
    }

    /// A store shared by a subagent run: oversized outputs spill into the
    /// parent session's bucket (no DB rows; `crate::trash` sweeps the whole
    /// directory when the parent session is deleted).
    pub fn for_subagent(config_dir: PathBuf, parent_session_id: String) -> Self {
        Self {
            config_dir,
            db: None,
            bucket_override: Some(parent_session_id),
        }
    }

    fn persist(
        &self,
        session: &Session,
        tool_name: &str,
        tool_call_id: &str,
        content: &str,
    ) -> Result<RecordedToolResult, String> {
        let bucket = self.bucket_override.as_deref().unwrap_or(&session.id);
        let persisted = crate::tool_results::persist(
            &self.config_dir,
            bucket,
            tool_name,
            tool_call_id,
            content,
        )?;
        if let (Some(db), None) = (&self.db, &self.bucket_override) {
            let record = crate::transcript::ToolResultRecord {
                id: uuid::Uuid::new_v4().to_string(),
                session_id: session.id.clone(),
                turn_id: None,
                tool_call_id: tool_call_id.to_string(),
                tool_name: tool_name.to_string(),
                file_path: persisted.path.display().to_string(),
                output_size_chars: persisted.output_size_chars,
                output_size_bytes: persisted.output_size_bytes,
                created_at: chrono::Utc::now().timestamp(),
            };
            if let Err(error) = db.record_tool_result(&record) {
                tracing::warn!("failed to record tool result in DB: {error}");
            }
        }
        Ok(RecordedToolResult {
            file_path: persisted.path,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TurnStep {
    Continue,
    Done,
}

const TURN_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(15);

struct TurnHeartbeat {
    task: JoinHandle<()>,
}

impl TurnHeartbeat {
    fn spawn(event_tx: mpsc::Sender<AgentEvent>, session_id: String) -> Self {
        Self::spawn_with_interval(event_tx, session_id, TURN_HEARTBEAT_INTERVAL)
    }

    fn spawn_with_interval(
        event_tx: mpsc::Sender<AgentEvent>,
        session_id: String,
        interval: Duration,
    ) -> Self {
        let task = tokio::spawn(async move {
            loop {
                tokio::time::sleep(interval).await;
                if event_tx
                    .send(AgentEvent::Heartbeat {
                        session_id: session_id.clone(),
                    })
                    .await
                    .is_err()
                {
                    break;
                }
            }
        });
        Self { task }
    }
}

impl Drop for TurnHeartbeat {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl AgentLoop {
    pub fn new(
        config: Arc<AppConfig>,
        tools: Arc<ToolRegistry>,
        permission: Arc<Mutex<PermissionChain>>,
        event_tx: mpsc::Sender<AgentEvent>,
        abort_registry: Arc<Mutex<HashMap<String, AbortHandle>>>,
    ) -> Self {
        let max = config
            .loop_control
            .as_ref()
            .map(|l| l.max_steps_per_turn)
            .unwrap_or(0);
        Self::with_max_rounds(config, tools, permission, event_tx, abort_registry, max)
    }

    pub fn with_hooks(mut self, hooks: Arc<kkagent_mcp::HookManager>) -> Self {
        self.hooks = Some(hooks);
        self
    }

    /// Like [`Self::with_hooks`], but `None` runs the loop without any hook
    /// (sessions that switched hooks off).
    pub fn with_optional_hooks(mut self, hooks: Option<Arc<kkagent_mcp::HookManager>>) -> Self {
        self.hooks = hooks;
        self
    }

    /// Enable headless defaults for experimental recovery behavior.
    pub fn with_headless_mode(mut self, headless_mode: bool) -> Self {
        self.headless_mode = headless_mode;
        self
    }

    pub fn with_goal_manager(mut self, goal_mgr: Arc<GoalManager>) -> Self {
        self.goal_mgr = Some(goal_mgr);
        self
    }

    /// Attach the hub that runs turns of `acp:` model aliases on external
    /// ACP agents.
    pub fn with_acp_backends(mut self, hub: Arc<crate::acp_backend::AcpBackendHub>) -> Self {
        self.acp_backends = Some(hub);
        self
    }

    async fn emit_goal_updated(&self, session: &Session, change: &str) {
        let Some(goal_mgr) = &self.goal_mgr else {
            return;
        };
        let (goal_json, budget_json) = match goal_mgr.snapshot_with_budget().await {
            Some((goal, budget)) => (
                Some(serde_json::to_value(&goal).unwrap_or(serde_json::Value::Null)),
                Some(serde_json::to_value(&budget).unwrap_or(serde_json::Value::Null)),
            ),
            None => (None, None),
        };
        let _ = self
            .event_tx
            .send(AgentEvent::GoalUpdated {
                session_id: session.id.clone(),
                goal: goal_json,
                budget: budget_json,
                change: change.to_string(),
            })
            .await;
    }

    /// Attach the oversized-tool-result store (and optional transcript DB).
    pub fn with_tool_result_store(mut self, store: Arc<ToolResultStore>) -> Self {
        self.tool_result_store = Some(store);
        self
    }

    /// Attach a transcript DB for per-message persistence within a turn.
    /// Without it, messages only reach disk when the turn ends (old behavior).
    pub fn with_transcript_db(self, db: TranscriptDb) -> Self {
        self.with_session_store(Arc::new(SqliteSessionStore::new(db)))
    }

    /// Attach any [`SessionStore`] (SQLite, memory, host-provided) for
    /// per-message persistence within a turn.
    pub fn with_session_store(mut self, store: Arc<dyn SessionStore>) -> Self {
        self.session_store = Some(store);
        self
    }

    /// Persist any not-yet-written messages at a complete-message boundary.
    /// Failures are logged but never abort the turn — same policy as the
    /// turn-end persistence path.
    async fn persist_step(&self, session: &mut Session) {
        let Some(store) = &self.session_store else {
            return;
        };
        if let Err(error) =
            crate::transcript::persist_session_delta_to_store(store.as_ref(), session).await
        {
            tracing::error!(
                session = %session.id,
                error = %error,
                "per-message transcript persist failed (non-fatal)"
            );
        }
    }

    /// Announce a fallback-driven model change so clients re-label the footer
    /// model and re-read the thinking level for the model that now runs.
    ///
    /// `source` says what caused it (`"fallback"`): the switch and the switch
    /// back both go through here, so a client sees the same shape for either
    /// direction. The level is resolved for the model just adopted — the
    /// session override still wins, exactly like the next step's request.
    async fn publish_model_switch(&self, session: &Session, model: &str, source: &str) {
        let effort = effective_thinking_effort_label(
            session.get_thinking_override().as_ref(),
            &self.config,
            Some(model),
        );
        let _ = self
            .event_tx
            .send(AgentEvent::SessionConfigChanged {
                session_id: session.id.clone(),
                permission_mode: None,
                model: Some(model.to_string()),
                plan_mode: None,
                working_dir: None,
                thinking: None,
                // `"off"` is spelled out rather than omitted: a client must be
                // able to tell "thinking turned off" from an event about
                // something else (see the protocol's field doc).
                thinking_effort: Some(effort.unwrap_or_else(|| "off".into())),
                extra_dirs: None,
                source: Some(source.to_string()),
            })
            .await;
    }

    pub fn with_max_rounds(
        config: Arc<AppConfig>,
        tools: Arc<ToolRegistry>,
        permission: Arc<Mutex<PermissionChain>>,
        event_tx: mpsc::Sender<AgentEvent>,
        abort_registry: Arc<Mutex<HashMap<String, AbortHandle>>>,
        max_rounds: u32,
    ) -> Self {
        Self {
            config,
            headless_mode: false,
            tools,
            permission,
            event_tx,
            abort_registry,
            max_rounds,
            hooks: None,
            goal_mgr: None,
            tool_result_store: None,
            session_store: None,
            vision_cache: Arc::new(Mutex::new(Default::default())),
            acp_backends: None,
            approval_namespace: None,
            approval_counter: std::sync::atomic::AtomicU64::new(0),
            progress: None,
        }
    }

    /// Report each round's step index to the manager that owns this run
    /// (issues/subagent_issues.md #9).
    pub fn with_progress(
        mut self,
        progress: Option<kkagent_protocol::subagent::SubagentProgressHandle>,
    ) -> Self {
        self.progress = progress;
        self
    }

    /// Derive approval ids from `namespace` (see `stable_approval_id`).
    pub fn with_approval_namespace(mut self, namespace: impl Into<String>) -> Self {
        self.approval_namespace = Some(namespace.into());
        self
    }

    /// Id for the next approval request of this loop.
    fn next_approval_id(&self, tool_name: &str, input: &serde_json::Value) -> String {
        match &self.approval_namespace {
            Some(namespace) => {
                let ordinal = self
                    .approval_counter
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                stable_approval_id(namespace, ordinal, tool_name, input)
            }
            None => uuid::Uuid::new_v4().to_string(),
        }
    }

    pub fn run_turn<'a>(
        &'a self,
        session: &'a mut Session,
    ) -> futures::future::BoxFuture<'a, anyhow::Result<()>> {
        Box::pin(async move {
            session.steer_mailbox.start_turn();
            session.step_limit_reached = false;
            let _heartbeat = TurnHeartbeat::spawn(self.event_tx.clone(), session.id.clone());
            let mut completed_rounds = 0_u32;
            let mut steps_started = 0_u32;
            let mut goal_continuations = 0_u32;
            const MAX_GOAL_CONTINUATIONS: u32 = 64;
            loop {
                // Tell the owning manager which step we are on before the
                // step runs, so a parent polling `TaskOutput` sees progress
                // instead of a `turns_used: 0` that reads as "never started"
                // (issues/subagent_issues.md #9). Counted per attempted
                // round, including the one that ends the turn: "it started
                // step N" is the fact the parent needs. Monotonic on purpose
                // — a goal continuation restarts `completed_rounds`, and a
                // step counter that went backwards would read as the run
                // having restarted.
                steps_started = steps_started.saturating_add(1);
                if let Some(progress) = &self.progress {
                    progress.report_steps(steps_started).await;
                }
                match self.run_turn_step(session).await? {
                    TurnStep::Done => {
                        self.sync_requested_plan_mode(session).await?;
                        // /goal runs on kkagent's own model loop; an ACP agent
                        // manages its own continuation.
                        if let Some(goal_mgr) = self
                            .goal_mgr
                            .as_ref()
                            .filter(|_| !acp_backed_session(session))
                        {
                            if goal_mgr.should_continue().await
                                && goal_continuations < MAX_GOAL_CONTINUATIONS
                                && !session.is_interrupted()
                            {
                                goal_continuations = goal_continuations.saturating_add(1);
                                tracing::info!(
                                    "Goal continuation {} for session {}",
                                    goal_continuations,
                                    session.id
                                );
                                session.add_user_message(format!(
                                    "<system-reminder>\n{}\n</system-reminder>",
                                    kkagent_protocol::goal::GOAL_CONTINUATION_PROMPT
                                ));
                                // The step that just "finished" closed the steer
                                // mailbox via finish_turn, but this loop is about
                                // to run another model step — reopen admission so
                                // steers still land before the next model call.
                                session.steer_mailbox.start_turn();
                                completed_rounds = 0;
                                continue;
                            }
                        }
                        return Ok(());
                    }
                    TurnStep::Continue
                        if self.max_rounds > 0
                            && completed_rounds.saturating_add(1) >= self.max_rounds
                            && !session.take_pending_final_response() =>
                    {
                        tracing::warn!("Agent turn limit reached for session {}", session.id);
                        self.finish_turn(session, true).await?;
                        self.sync_requested_plan_mode(session).await?;
                        // Step-cap: still allow goal continuation with a fresh turn budget.
                        if let Some(goal_mgr) = self
                            .goal_mgr
                            .as_ref()
                            .filter(|_| !acp_backed_session(session))
                        {
                            if goal_mgr.should_continue().await
                                && goal_continuations < MAX_GOAL_CONTINUATIONS
                                && !session.is_interrupted()
                            {
                                goal_continuations = goal_continuations.saturating_add(1);
                                session.add_user_message(format!(
                                    "<system-reminder>\nThe previous goal turn reached the per-turn step limit. \
{}\n</system-reminder>",
                                    kkagent_protocol::goal::GOAL_CONTINUATION_PROMPT
                                ));
                                // Same as the normal goal continuation: finish_turn
                                // already closed the steer mailbox, reopen it for the
                                // continuation steps that follow.
                                session.steer_mailbox.start_turn();
                                completed_rounds = 0;
                                continue;
                            }
                        }
                        session.step_limit_reached = true;
                        return Ok(());
                    }
                    TurnStep::Continue => {
                        completed_rounds = completed_rounds.saturating_add(1);
                        if self.max_rounds > 0 {
                            tracing::info!(
                                "Continuing turn ({} rounds left)",
                                self.max_rounds.saturating_sub(completed_rounds)
                            );
                        } else {
                            tracing::info!("Continuing turn (no step limit)");
                        }
                    }
                }
            }
        })
    }

    async fn run_turn_step(&self, session: &mut Session) -> anyhow::Result<TurnStep> {
        session.image_config = self.config.image.clone();
        let session_id = session.id.clone();
        self.sync_requested_plan_mode(session).await?;
        tracing::info!("Starting turn for session {}", session_id);

        if session.is_interrupted() {
            self.finish_interrupted(session).await?;
            return Ok(TurnStep::Done);
        }

        // A new step clears the overflow→compact loop guard once we get past it.
        session.consecutive_overflow_compacts = 0;

        let _ = self
            .event_tx
            .send(AgentEvent::TurnStart {
                session_id: session_id.clone(),
            })
            .await;

        let _ = self
            .event_tx
            .send(AgentEvent::StatusUpdate {
                session_id: session_id.clone(),
                status: SessionStatus::Thinking,
            })
            .await;

        // Keep permission chain in sync with session mode (/yolo /auto /permission)
        {
            let perm = self.permission.lock().await;
            perm.set_mode(session.get_permission_mode());
        }

        let model_alias = {
            let alias = session.get_model_alias();
            if alias.is_empty() {
                self.config
                    .default_model_alias()
                    .unwrap_or("default")
                    .to_string()
            } else {
                alias
            }
        };
        // `acp:<plugin>.<agent>` aliases run the whole step on an external ACP
        // agent instead of an LLM provider (see `acp_turn`).
        if let Some(agent_id) = kkagent_config::acp_agent_id(&model_alias) {
            // The external agent owns its tools, sandbox and MCP servers, so a
            // strict tool allowlist cannot bind it. Fail closed instead of
            // letting a model alias sidestep the role.
            if self.tools.allowlist().is_some() || self.tools.gate().is_some() {
                return self
                    .acp_fail(
                        session,
                        "ACP model aliases are not available while a strict tool allowlist \
                         or a host tool review is active; pick a regular model."
                            .to_string(),
                    )
                    .await;
            }
            let effort = kkagent_config::acp_alias_effort(&model_alias);
            return self.run_acp_turn_step(session, agent_id, effort).await;
        }
        let (primary_model_config, primary_provider_config) = self
            .config
            .resolve_model(&model_alias)
            .ok_or_else(|| anyhow::anyhow!("Model '{}' not found", model_alias))?;
        tracing::info!(
            "Using model alias={} id={}",
            model_alias,
            primary_model_config.model
        );
        let capability = ModelCapability::from_model(primary_model_config);

        // Sync token counting strategy from config.
        if let Some(lc) = &self.config.loop_control {
            session.token_counter.strategy = TokenCountingStrategy::parse(&lc.token_counting);
        }

        // Goal budget gate — stop the turn if exhausted.
        if let Some(goal_mgr) = &self.goal_mgr {
            if let Some(goal) = goal_mgr.get_goal().await {
                if goal.status == kkagent_protocol::goal::GoalStatus::Active
                    && goal.is_budget_exhausted()
                {
                    goal_mgr
                        .block_goal("Blocked after goal budget reached")
                        .await;
                    session.add_user_message(format!(
                        "<system-reminder>\n{}\n</system-reminder>",
                        kkagent_protocol::goal::GOAL_BUDGET_STOP_REMINDER
                    ));
                    let _ = self
                        .event_tx
                        .send(AgentEvent::Error {
                            session_id: session_id.clone(),
                            message: "Goal budget exhausted".into(),
                        })
                        .await;
                    self.emit_goal_updated(session, "budget_blocked").await;
                    self.finish_turn(session, false).await?;
                    return Ok(TurnStep::Done);
                }
                if goal.status == kkagent_protocol::goal::GoalStatus::Active
                    && !session_has_goal_reminder(session)
                {
                    session.add_user_message(goal.active_reminder());
                }
            }
        }

        session.usage.begin_turn();
        session.services.mark_turn_started();
        let is_turn_boundary = session.is_turn_boundary();
        session.begin_turn();

        let all_defs = self.tools.tool_definitions();

        // Visibility-filtered defs drive both the announcement ledger and the
        // SelectTools loadable set, so session-disabled tools are never
        // announced by name either.
        let model_profile = self.config.model_profile_for(&model_alias);
        let visible_defs: Vec<_> = all_defs
            .iter()
            .filter(|td| tool_allowed(session, &td.name))
            .filter(|td| model_profile.is_none_or(|profile| profile.exposes_tool(&td.name)))
            .cloned()
            .collect();

        // Progressive disclosure is native for message-level tool dialects,
        // and can be explicitly enabled for other model capabilities.
        let dynamic_tools_enabled = crate::dynamic_tools::dynamic_tools_enabled(
            self.config
                .tools
                .dynamic_loading_enabled(self.tools.allowlist().is_some()),
            capability.supports("dynamically_loaded_tools"),
            &primary_provider_config.provider_type,
        );

        // Turn-boundary incremental announcement. System prompt stays byte-stable;
        // loaded deferred schemas live on history messages (Phase 2).
        if dynamic_tools_enabled && is_turn_boundary {
            crate::dynamic_tools::inject_deferred_tools_diff(session, &visible_defs);
        }

        let vision_proxy_engaged = crate::vision_proxy::engaged(&self.config, capability.vision);
        // When dynamic loading is on, the request starts with the core set
        // (Inline only). Deferred schemas are loaded after SelectTools: Kimi
        // keeps them on messages, while other adapters merge them into the
        // top-level tools[] request. When off, all tools are sent in one batch.
        let mut tool_defs: Vec<ToolDef> = visible_defs
            .iter()
            .filter(|td| td.name != "ReadMediaFile" || capability.vision || vision_proxy_engaged)
            .filter(|td| {
                !dynamic_tools_enabled
                    || td.disclosure != kkagent_protocol::tools::ToolDisclosure::Deferred
            })
            .map(crate::dynamic_tools::to_llm_tool_def)
            .collect();
        // Per-model usage hints are resolved once per model, so the serialized
        // tools[] stays byte-stable for the provider prompt cache.
        if let Some(profile) = model_profile {
            for td in &mut tool_defs {
                if let Some(hint) = profile.hint_for(&td.name) {
                    td.description = format!("{}\n{hint}", td.description);
                }
            }
        }
        if !dynamic_tools_enabled {
            tool_defs.retain(|td| td.name != "SelectTools");
        }
        if !capability.tools {
            tool_defs.clear();
        }
        tracing::debug!("Sending {} core tools to LLM", tool_defs.len());

        // Todo reminder injection
        session.turns_since_todo = session.turns_since_todo.saturating_add(1);
        if session.turns_since_todo >= 8 {
            session.add_user_message(crate::system_reminder::todo_reminder());
            session.turns_since_todo = 0;
        }

        if let Some(hooks) = &self.hooks {
            let _ = hooks
                .fire(
                    kkagent_mcp::hooks::HookEvent::TurnStart,
                    &serde_json::json!({
                        "session_id": session_id,
                        "workspace": session.working_dir,
                    }),
                )
                .await;
        }

        if !capability.vision && !vision_proxy_engaged {
            let latest_has_image = session.messages.last().is_some_and(|message| {
                message
                    .content
                    .iter()
                    .any(|content| matches!(content, ChatContent::Image { .. }))
            });
            if latest_has_image {
                anyhow::bail!(
                    "current model does not declare image input support; add `image_in` to its capabilities or select a vision model"
                );
            }
            if fold_old_media(&mut session.messages, 1) > 0 {
                session.transcript_rewrite_required = true;
            }
        }

        let system_prompt = session.effective_system_prompt();
        // Early-trigger / blocking auto-compact (LLM summary + user retention).
        self.ensure_context_budget(session, &tool_defs, &system_prompt, false)
            .await?;
        let steers = session.drain_steers_into_messages()?;
        if steers > 0 {
            tracing::info!("Injected {steers} steer message(s) before the next model step");
        }
        if self.deliver_task_notifications(session).await? {
            tracing::info!("Delivered background task notification(s) before the next model step");
        }
        let mut messages = self.prepare_messages(session, &tool_defs, &system_prompt);
        tracing::debug!("Conversation has {} messages (projected)", messages.len());

        // Track per-part context size for `/usage` transparency. Recomputed on
        // every step so compact / tool-result growth is reflected promptly.
        {
            let reserved = self
                .config
                .loop_control
                .as_ref()
                .map(|l| l.reserved_context_size)
                .unwrap_or(8_192);
            let breakdown = crate::context_breakdown::ContextBreakdown::estimate(
                &system_prompt,
                &tool_defs,
                &messages,
                reserved,
            );
            session.usage.set_context(breakdown.into());
        }

        let max_attempts = self
            .config
            .loop_control
            .as_ref()
            .map(|l| l.max_attempts_per_step)
            .unwrap_or(3)
            .max(1);
        let rate_limit_retry_base = Duration::from_secs(
            self.config
                .loop_control
                .as_ref()
                .map(|control| control.rate_limit_retry_base_seconds)
                .unwrap_or(5),
        );
        let retry_base = Duration::from_secs(
            self.config
                .loop_control
                .as_ref()
                .map(|control| control.retry_base_seconds)
                .unwrap_or(1),
        );

        let mut assistant_text = String::new();
        let mut thinking_text = String::new();
        let mut tool_calls: Vec<PendingToolCall> = Vec::new();
        let mut interrupted = false;
        let mut terminal_stream_error: Option<String> = None;
        let mut rejected_tool_call_recovery: Option<ToolCallRollback> = None;
        let follows_tool_result = request_follows_tool_result(&messages);
        let mut active_model_alias = model_alias.clone();
        let fallback_model_alias = session.resolve_fallback_model(&self.config);
        let mut using_fallback = false;
        // True once the fallback has been tried; prevents ping-ponging between
        // primary and fallback forever — after switching back to the primary
        // once, its next failure is terminal.
        let mut fallback_used = false;
        // True after a mid-step switch back to the primary following a failed
        // fallback round; if that final primary round succeeds, the session
        // model is restored to the primary.
        let mut switched_back = false;
        let mut visible_empty_retry_limit = primary_model_config.experimental_visible_empty_retries;
        let mut visible_empty_retries = 0_u32;
        let mut bad_toolcall_retry_limit =
            primary_model_config.experimental_bad_toolcall_auto_retries;
        let mut bad_toolcall_retries = 0_u32;
        let mut failure_retries = 0_u32;
        let mut retry_notice_count = 0_u32;

        loop {
            assistant_text.clear();
            thinking_text.clear();
            tool_calls.clear();
            let mut stream_failed = false;
            let mut last_stream_error: Option<String> = None;
            let mut server_retry_after: Option<Duration> = None;
            let mut rate_limited = false;
            let mut stop_reason: Option<String> = None;

            let (model_config, provider_config) = self
                .config
                .resolve_model(&active_model_alias)
                .ok_or_else(|| anyhow::anyhow!("Model '{}' not found", active_model_alias))?;
            let retry_partial_stream_errors = model_config
                .experimental_retry_partial_stream_errors
                .unwrap_or(self.headless_mode);
            let active_capability = ModelCapability::from_model(model_config);
            if using_fallback
                && !active_capability.vision
                && !crate::vision_proxy::engaged(&self.config, active_capability.vision)
                && messages.iter().any(|message| {
                    message
                        .content
                        .iter()
                        .any(|content| matches!(content, ChatContent::Image { .. }))
                })
            {
                terminal_stream_error = Some(format!(
                    "Fallback model '{active_model_alias}' does not declare image input support"
                ));
                break;
            }
            // What to ask of the model's thinking this step; see
            // `resolve_thinking_params` for the rules.
            let provider_type = self
                .config
                .providers
                .get(&model_config.provider)
                .map_or("", |provider| provider.provider_type.as_str());
            let thinking = resolve_thinking_params(
                session.get_thinking_override().as_ref(),
                self.config.thinking.as_ref(),
                model_config,
                provider_type,
                active_capability.thinking,
            );

            // Non-vision primary model with a vision proxy configured: replace
            // image blocks with proxy-generated descriptions. The replacement is
            // permanent in session history (base64 dropped, text kept) to save
            // memory and context budget; the per-turn copy is mirrored so the
            // outgoing request matches. Original file paths remain in the
            // surrounding message text, so a vision model can re-read later.
            if crate::vision_proxy::engaged(&self.config, active_capability.vision) {
                let replaced = crate::vision_proxy::substitute_image_blocks(
                    &self.config,
                    &self.vision_cache,
                    &mut session.messages,
                    &mut messages,
                )
                .await?;
                if replaced > 0 {
                    tracing::info!(
                        replaced,
                        "vision proxy replaced image blocks with descriptions"
                    );
                    session.transcript_rewrite_required = true;
                }
            }

            let request = LlmRequest {
                model: model_config.model.clone(),
                messages: messages.clone(),
                tools: if active_capability.tools {
                    tool_defs.clone()
                } else {
                    Vec::new()
                },
                max_tokens: model_config.max_output_size.map(|v| v as u32),
                system: Some(system_prompt.clone()),
                thinking: thinking.clone(),
                prompt_cache_key: openai_prompt_cache_key(
                    provider_config,
                    &active_capability,
                    &model_config.model,
                    &system_prompt,
                    &tool_defs,
                ),
                first_token_timeout: kkagent_config::resolve_first_token_timeout(
                    model_config,
                    provider_config,
                ),
                tool_result_images_as_user_message: model_config
                    .experimental_tool_result_images_as_user_message,
            };

            let (stream_tx, mut stream_rx) = mpsc::channel::<StreamEvent>(256);
            let provider = create_provider(provider_config, model_config)?;
            let api_key_env = provider_config.api_key_env.clone();
            let stream_error_tx = stream_tx.clone();
            let stream_error_session_id = session_id.clone();
            let handle = tokio::spawn(async move {
                if let Err(e) = provider.stream_chat(request, stream_tx).await {
                    let e = with_provider_env_hint(e, api_key_env.as_deref());
                    // Include the session id so session-filtered debug exports
                    // (export_session_debug_bundle) capture this line.
                    tracing::error!(
                        session_id = %stream_error_session_id,
                        "LLM stream error: {}", e
                    );
                    let _ = stream_error_tx
                        .send(kkagent_llm::stream_error_event(&e))
                        .await;
                }
            });
            struct StreamAbortOnDrop(Option<tokio::task::AbortHandle>);
            impl Drop for StreamAbortOnDrop {
                fn drop(&mut self) {
                    if let Some(handle) = self.0.take() {
                        handle.abort();
                    }
                }
            }
            let mut stream_abort_guard = StreamAbortOnDrop(Some(handle.abort_handle()));
            self.abort_registry
                .lock()
                .await
                .insert(session_id.clone(), handle.abort_handle());

            let mut active_tools: HashMap<String, (PendingToolCall, String)> = HashMap::new();
            let mut got_message_end = false;
            let mut delta_buffer = StreamDeltaBuffer::default();
            let mut deferred_deltas = Vec::new();

            loop {
                if session.is_interrupted() {
                    interrupted = true;
                    if let Some(h) = self.abort_registry.lock().await.remove(&session_id) {
                        h.abort();
                    }
                    let pending = delta_buffer.take();
                    send_or_defer_delta(
                        &self.event_tx,
                        &session_id,
                        pending,
                        &mut deferred_deltas,
                        retry_partial_stream_errors,
                    )
                    .await;
                    flush_deferred_deltas(&self.event_tx, &session_id, &mut deferred_deltas).await;
                    break;
                }

                match tokio::time::timeout(delta_buffer.wait_duration(), stream_rx.recv()).await {
                    Ok(Some(event)) => match event {
                        StreamEvent::TextDelta(text) => {
                            assistant_text.push_str(&text);
                            let ready = delta_buffer.push(StreamDeltaKind::Message, text);
                            send_or_defer_delta(
                                &self.event_tx,
                                &session_id,
                                ready,
                                &mut deferred_deltas,
                                retry_partial_stream_errors,
                            )
                            .await;
                        }
                        StreamEvent::ThinkingDelta(text) => {
                            thinking_text.push_str(&text);
                            let ready = delta_buffer.push(StreamDeltaKind::Thinking, text);
                            send_or_defer_delta(
                                &self.event_tx,
                                &session_id,
                                ready,
                                &mut deferred_deltas,
                                retry_partial_stream_errors,
                            )
                            .await;
                        }
                        StreamEvent::ToolUseStart { id, name } => {
                            let pending = delta_buffer.take();
                            send_or_defer_delta(
                                &self.event_tx,
                                &session_id,
                                pending,
                                &mut deferred_deltas,
                                retry_partial_stream_errors,
                            )
                            .await;
                            tracing::info!("Tool use start: {} ({})", name, id);
                            active_tools.insert(
                                id.clone(),
                                (
                                    PendingToolCall {
                                        id,
                                        name,
                                        input: serde_json::Value::Null,
                                        input_error: None,
                                    },
                                    String::new(),
                                ),
                            );
                        }
                        StreamEvent::ToolUseInputDelta { id, delta } => {
                            let pending = delta_buffer.take();
                            send_or_defer_delta(
                                &self.event_tx,
                                &session_id,
                                pending,
                                &mut deferred_deltas,
                                retry_partial_stream_errors,
                            )
                            .await;
                            if let Some((_, input)) = active_tools.get_mut(&id) {
                                input.push_str(&delta);
                            } else {
                                tracing::warn!("tool input delta for unknown call {id}");
                            }
                        }
                        StreamEvent::ToolUseEnd { id } => {
                            let pending = delta_buffer.take();
                            send_or_defer_delta(
                                &self.event_tx,
                                &session_id,
                                pending,
                                &mut deferred_deltas,
                                retry_partial_stream_errors,
                            )
                            .await;
                            if let Some((mut tool, input)) = active_tools.remove(&id) {
                                (tool.input, tool.input_error) = parse_tool_arguments(&input);
                                tracing::info!(
                                    "Tool use collected: {} -> {}",
                                    tool.name,
                                    serde_json::to_string(&tool.input)
                                        .unwrap_or_default()
                                        .chars()
                                        .take(200)
                                        .collect::<String>()
                                );
                                tool_calls.push(tool);
                            } else {
                                tracing::warn!("tool end for unknown call {id}");
                            }
                        }
                        StreamEvent::MessageEnd {
                            usage,
                            stop_reason: reason,
                        } => {
                            let pending = delta_buffer.take();
                            send_or_defer_delta(
                                &self.event_tx,
                                &session_id,
                                pending,
                                &mut deferred_deltas,
                                retry_partial_stream_errors,
                            )
                            .await;
                            for (_, (mut tool, input)) in active_tools.drain() {
                                (tool.input, tool.input_error) = parse_tool_arguments(&input);
                                tool_calls.push(tool);
                            }
                            got_message_end = true;
                            stop_reason = reason;
                            tracing::debug!(
                                "Message end: in={} out={} stop_reason={}",
                                usage.input_tokens,
                                usage.output_tokens,
                                stop_reason.as_deref().unwrap_or("unknown")
                            );
                            let tu = kkagent_protocol::TokenUsage {
                                input_tokens: usage.input_tokens,
                                output_tokens: usage.output_tokens,
                                cache_creation_input_tokens: usage.cache_creation_input_tokens,
                                cache_read_input_tokens: usage.cache_read_input_tokens,
                                input_includes_cache: usage.input_includes_cache,
                            };
                            session
                                .token_counter
                                .record_measured(tu.total_input_tokens(), tu.output_tokens);
                            // Successful generate — overflow compact loop can reset.
                            session.consecutive_overflow_compacts = 0;
                            session.usage.record_labeled(
                                &tu,
                                &active_model_alias,
                                crate::usage::usage_location::MAIN,
                            );
                            let snap = session.usage.snapshot();
                            let by_model = session.usage.by_model_entries();
                            // Session totals, delegated spend included. The
                            // client shows this; `tu` stays "this call only".
                            let totals = snap.token_usage();
                            // The event names the model that actually ran
                            // (a fallback may have taken over) so a client
                            // never has to guess from the session config.
                            let used_model = active_model_alias.clone();
                            let context_window = self
                                .config
                                .resolve_model(&used_model)
                                .and_then(|(m, _)| m.max_context_size);
                            // LLM stream completed — refresh the workspace
                            // registry heartbeat so this session is always
                            // considered fresh between background ticks.
                            session.refresh_heartbeat();
                            let _ = self
                                .event_tx
                                .send(AgentEvent::UsageUpdate {
                                    session_id: session_id.clone(),
                                    usage: tu,
                                    model: Some(used_model),
                                    context_window,
                                    context: session.usage.last_context.clone(),
                                    steps: snap.steps,
                                    turns: snap.turns,
                                    by_model,
                                    totals: Some(totals),
                                })
                                .await;
                        }
                        StreamEvent::Error(msg) => {
                            let pending = delta_buffer.take();
                            send_or_defer_delta(
                                &self.event_tx,
                                &session_id,
                                pending,
                                &mut deferred_deltas,
                                retry_partial_stream_errors,
                            )
                            .await;
                            if msg.contains(kkagent_llm::FIRST_TOKEN_TIMEOUT_MARKER) {
                                tracing::warn!(
                                    model = %model_config.model,
                                    provider = %provider_config.provider_type,
                                    "first_token_timeout"
                                );
                            }
                            tracing::error!("Stream error: {}", msg);
                            last_stream_error = Some(msg);
                            stream_failed = true;
                        }
                        StreamEvent::RateLimited {
                            message,
                            retry_after,
                        } => {
                            let pending = delta_buffer.take();
                            send_or_defer_delta(
                                &self.event_tx,
                                &session_id,
                                pending,
                                &mut deferred_deltas,
                                retry_partial_stream_errors,
                            )
                            .await;
                            tracing::warn!(
                                retry_after_seconds = retry_after.map(|delay| delay.as_secs_f64()),
                                "LLM rate limited: {message}"
                            );
                            last_stream_error = Some(message);
                            server_retry_after = retry_after;
                            rate_limited = true;
                            stream_failed = true;
                        }
                    },
                    Ok(None) => {
                        let pending = delta_buffer.take();
                        send_or_defer_delta(
                            &self.event_tx,
                            &session_id,
                            pending,
                            &mut deferred_deltas,
                            retry_partial_stream_errors,
                        )
                        .await;
                        // `session.interrupt` aborts the stream task, which closes
                        // this channel. Re-read the flag so we don't treat the
                        // abort as an empty/incomplete stream and enter retry.
                        if session.is_interrupted() {
                            interrupted = true;
                        }
                        break;
                    }
                    Err(_) => {
                        if delta_buffer.is_due() {
                            let pending = delta_buffer.take();
                            send_or_defer_delta(
                                &self.event_tx,
                                &session_id,
                                pending,
                                &mut deferred_deltas,
                                retry_partial_stream_errors,
                            )
                            .await;
                        }
                        continue; // timeout — re-check interrupt
                    }
                }
            }

            stream_abort_guard.0 = None;
            self.abort_registry.lock().await.remove(&session_id);

            // Abort may win the race against the cooperative check above
            // (flag set + stream task aborted → Ok(None) without setting the
            // local `interrupted` latch). Re-check before any retry path.
            if session.is_interrupted() {
                interrupted = true;
            }

            if interrupted {
                break;
            }

            let empty =
                assistant_text.is_empty() && thinking_text.is_empty() && tool_calls.is_empty();
            let failed = stream_failed || !got_message_end;
            let retryable_failed_stream = failed && (empty || retry_partial_stream_errors);
            if !failed {
                flush_deferred_deltas(&self.event_tx, &session_id, &mut deferred_deltas).await;
            }
            let visible_empty = assistant_text.trim().is_empty() && tool_calls.is_empty();
            if !failed
                && follows_tool_result
                && visible_empty
                && visible_empty_retries < visible_empty_retry_limit
            {
                visible_empty_retries += 1;
                tracing::warn!(
                    model = %model_config.model,
                    stop_reason = stop_reason.as_deref().unwrap_or("unknown"),
                    thinking_len = thinking_text.len(),
                    retry = visible_empty_retries,
                    retry_limit = visible_empty_retry_limit,
                    "Experimental recovery retry for visible-empty response after tool result"
                );
                retry_notice_count += 1;
                send_llm_retry_notice(
                    &self.event_tx,
                    &session_id,
                    retry_notice_count,
                    "The model returned an empty response after a tool result".into(),
                    Duration::ZERO,
                    Duration::ZERO,
                    true,
                )
                .await;
                continue;
            }
            if failed && empty {
                if let Some(error) = last_stream_error
                    .as_deref()
                    .filter(|error| is_tool_call_arguments_object_error(error))
                {
                    if let Some(mut rollback) =
                        rollback_rejected_tool_call(&mut session.messages, &messages, error)
                    {
                        rollback.provider_error = error.to_string();
                        session.transcript_rewrite_required = true;
                        tracing::warn!(
                            tool_call_id = %rollback.tool_call_id,
                            removed_blocks = rollback.removed_blocks,
                            "Rolled back provider-rejected assistant tool call"
                        );

                        // Experimental: auto-retry after rollback instead of stopping.
                        if bad_toolcall_retries < bad_toolcall_retry_limit {
                            bad_toolcall_retries += 1;
                            retry_notice_count += 1;
                            messages = self.prepare_messages(session, &tool_defs, &system_prompt);
                            send_llm_retry_notice(
                                &self.event_tx,
                                &session_id,
                                retry_notice_count,
                                format!(
                                    "Model returned a malformed tool call (`{}`); rolled back that micro-step and retrying ({}/{})",
                                    rollback.tool_call_id,
                                    bad_toolcall_retries,
                                    bad_toolcall_retry_limit
                                ),
                                Duration::ZERO,
                                Duration::ZERO,
                                true,
                            )
                            .await;
                            continue;
                        }

                        // Retry budget exhausted (or feature disabled): stop and
                        // wait for the user to send `continue`, as before.
                        rejected_tool_call_recovery = Some(rollback);
                        break;
                    }
                }
            }
            if failed
                && empty
                && failure_retries + 1 < max_attempts
                && last_stream_error
                    .as_deref()
                    .is_some_and(is_request_too_large)
            {
                let folded = fold_old_media(&mut session.messages, 2);
                if folded > 0 {
                    session.transcript_rewrite_required = true;
                    messages = self.prepare_messages(session, &tool_defs, &system_prompt);
                    tracing::warn!(
                        "LLM request too large; folded {folded} older media block(s) before retry"
                    );
                    failure_retries += 1;
                    retry_notice_count += 1;
                    send_llm_retry_notice(
                        &self.event_tx,
                        &session_id,
                        retry_notice_count,
                        format!("Request was too large; folded {folded} older media block(s)"),
                        Duration::ZERO,
                        Duration::ZERO,
                        true,
                    )
                    .await;
                    continue;
                }
                // Overflow recovery: compact (user retention) then retry.
                session.consecutive_overflow_compacts =
                    session.consecutive_overflow_compacts.saturating_add(1);
                let max_overflow = self
                    .config
                    .loop_control
                    .as_ref()
                    .and_then(|l| l.compact_max_overflow_attempts)
                    .unwrap_or(MAX_OVERFLOW_COMPACTION_ATTEMPTS);
                if session.consecutive_overflow_compacts > max_overflow {
                    terminal_stream_error = Some(format!(
                        "Compaction failed to bring the context under the model window after {max_overflow} attempts."
                    ));
                    break;
                }
                let est = session
                    .token_counter
                    .request_size(&system_prompt, &tool_defs, &messages);
                let configured = self
                    .config
                    .resolve_model(&active_model_alias)
                    .and_then(|(m, _)| m.max_context_size)
                    .unwrap_or(200_000);
                session.observed_max_context = Some(observe_context_overflow(
                    est,
                    session.observed_max_context.unwrap_or(configured),
                ));
                if self
                    .ensure_context_budget(session, &tool_defs, &system_prompt, true)
                    .await
                    .is_ok()
                {
                    messages = self.prepare_messages(session, &tool_defs, &system_prompt);
                    tracing::warn!(
                        "LLM request too large; compacted history before retry (overflow attempt {})",
                        session.consecutive_overflow_compacts
                    );
                    failure_retries += 1;
                    retry_notice_count += 1;
                    send_llm_retry_notice(
                        &self.event_tx,
                        &session_id,
                        retry_notice_count,
                        "Request was too large; compacted conversation history".into(),
                        Duration::ZERO,
                        Duration::ZERO,
                        true,
                    )
                    .await;
                    continue;
                }
            }
            if retryable_failed_stream && failure_retries + 1 < max_attempts {
                failure_retries += 1;
                tracing::warn!(
                    "LLM step retry {}/{} ({})",
                    failure_retries,
                    max_attempts,
                    last_stream_error
                        .as_deref()
                        .unwrap_or("empty/incomplete stream")
                );
                let delay = retry_delay(
                    failure_retries,
                    server_retry_after,
                    rate_limited,
                    rate_limit_retry_base,
                    retry_base,
                );
                tracing::warn!(
                    retry_in_seconds = delay.as_secs_f64(),
                    server_directed = server_retry_after.is_some(),
                    "Waiting before LLM retry"
                );
                retry_notice_count += 1;
                let reason = last_stream_error
                    .clone()
                    .unwrap_or_else(|| "LLM returned an empty or incomplete stream".into());
                if !wait_for_llm_retry(
                    &self.event_tx,
                    session,
                    &session_id,
                    retry_notice_count,
                    reason,
                    delay,
                )
                .await
                {
                    flush_deferred_deltas(&self.event_tx, &session_id, &mut deferred_deltas).await;
                    interrupted = true;
                    break;
                }
                deferred_deltas.clear();
                continue;
            }
            if retryable_failed_stream && using_fallback {
                // The fallback also exhausted its retry budget: switch back to
                // the primary model for one final round before giving up. The
                // session model stays on the fallback so later turns resume
                // there instead of re-failing the primary every round.
                let reason = last_stream_error
                    .clone()
                    .unwrap_or_else(|| "LLM returned an empty or incomplete stream".into());
                tracing::warn!(
                    fallback_model = %active_model_alias,
                    primary_model = %model_alias,
                    attempts = max_attempts,
                    %reason,
                    "Fallback model exhausted retries; switching back to primary model"
                );
                retry_notice_count += 1;
                send_llm_retry_notice(
                    &self.event_tx,
                    &session_id,
                    retry_notice_count,
                    format!(
                        "Fallback model {active_model_alias} failed after {max_attempts} attempt(s); switching back to primary {model_alias}: {reason}"
                    ),
                    Duration::ZERO,
                    Duration::ZERO,
                    true,
                )
                .await;
                active_model_alias.clone_from(&model_alias);
                using_fallback = false;
                switched_back = true;
                failure_retries = 0;
                deferred_deltas.clear();
                visible_empty_retries = 0;
                visible_empty_retry_limit = primary_model_config.experimental_visible_empty_retries;
                bad_toolcall_retries = 0;
                bad_toolcall_retry_limit =
                    primary_model_config.experimental_bad_toolcall_auto_retries;
                continue;
            }
            if retryable_failed_stream && !using_fallback && !fallback_used {
                if let Some(fallback_alias) = fallback_model_alias.as_ref() {
                    let reason = last_stream_error
                        .clone()
                        .unwrap_or_else(|| "LLM returned an empty or incomplete stream".into());
                    tracing::warn!(
                        primary_model = %model_alias,
                        fallback_model = %fallback_alias,
                        attempts = max_attempts,
                        %reason,
                        "Primary model exhausted retries; switching to fallback model"
                    );
                    retry_notice_count += 1;
                    send_llm_retry_notice(
                        &self.event_tx,
                        &session_id,
                        retry_notice_count,
                        format!(
                            "Model {model_alias} failed after {max_attempts} attempt(s); switching to fallback {fallback_alias}: {reason}"
                        ),
                        Duration::ZERO,
                        Duration::ZERO,
                        true,
                    )
                    .await;
                    active_model_alias.clone_from(fallback_alias);
                    using_fallback = true;
                    fallback_used = true;
                    // Persist the fallback onto the session so subsequent turn
                    // steps (incl. goal-mode auto-continuations) keep using it
                    // instead of re-failing the primary model every round.
                    session.set_model_alias(fallback_alias.clone());
                    // The footer names the session's model and the level it will
                    // ask for; both just changed, so say so instead of leaving
                    // every client on the primary's values until the next
                    // resume/reload.
                    self.publish_model_switch(session, fallback_alias, "fallback")
                        .await;
                    failure_retries = 0;
                    deferred_deltas.clear();
                    visible_empty_retries = 0;
                    visible_empty_retry_limit = self
                        .config
                        .resolve_model(fallback_alias)
                        .map(|(model, _)| model.experimental_visible_empty_retries)
                        .unwrap_or(0);
                    bad_toolcall_retries = 0;
                    bad_toolcall_retry_limit = self
                        .config
                        .resolve_model(fallback_alias)
                        .map(|(model, _)| model.experimental_bad_toolcall_auto_retries)
                        .unwrap_or(0);
                    continue;
                }
            }
            if failed {
                terminal_stream_error = Some(last_stream_error.unwrap_or_else(|| {
                    if empty {
                        "LLM returned an empty or incomplete stream".into()
                    } else {
                        "LLM stream ended before completion".into()
                    }
                }));
            }
            break;
        }

        if interrupted {
            if !assistant_text.is_empty() || !thinking_text.is_empty() || !tool_calls.is_empty() {
                let mut content = Vec::new();
                if !thinking_text.is_empty() {
                    content.push(ChatContent::Thinking {
                        thinking: thinking_text,
                    });
                }
                if !assistant_text.is_empty() {
                    content.push(ChatContent::Text {
                        text: assistant_text,
                    });
                }
                for tc in &tool_calls {
                    content.push(ChatContent::ToolUse {
                        id: tc.id.clone(),
                        name: tc.name.clone(),
                        input: tc.input.clone(),
                    });
                }
                session.messages.push(ChatMessage {
                    role: "assistant".into(),
                    content,
                    tools: None,
                });
                self.persist_step(session).await;
            }
            self.finish_interrupted(session).await?;
            return Ok(TurnStep::Done);
        }

        if let Some(rollback) = rejected_tool_call_recovery {
            let message = format!(
                "Model rejected malformed tool call `{}`; discarded that micro-step and stopped{}. Send `continue` to resume. ({})",
                rollback.tool_call_id,
                if bad_toolcall_retry_limit > 0 {
                    format!(
                        " after {} auto-retr{}",
                        bad_toolcall_retry_limit,
                        if bad_toolcall_retry_limit == 1 { "y" } else { "ies" }
                    )
                } else {
                    String::new()
                },
                truncate_chars_for_event(&rollback.provider_error, 300)
            );
            self.finish_interrupted_with_message(session, message)
                .await?;
            return Ok(TurnStep::Done);
        }

        if let Some(error) = terminal_stream_error {
            anyhow::bail!(error);
        }

        // The switch back to the primary succeeded: persist the primary as
        // the session model again so later turns resume on it. A step that
        // succeeds on the fallback (without a switch-back) keeps the
        // fallback persisted.
        if switched_back {
            session.set_model_alias(&model_alias);
            self.publish_model_switch(session, &model_alias, "fallback")
                .await;
        }

        tracing::info!(
            "Stream done: text_len={} tool_calls={}",
            assistant_text.len(),
            tool_calls.len()
        );

        // Record assistant message
        let mut content = Vec::new();
        if !thinking_text.is_empty() {
            content.push(ChatContent::Thinking {
                thinking: thinking_text,
            });
        }
        if !assistant_text.is_empty() {
            content.push(ChatContent::Text {
                text: assistant_text,
            });
        }
        for tc in &tool_calls {
            content.push(ChatContent::ToolUse {
                id: tc.id.clone(),
                name: tc.name.clone(),
                input: tc.input.clone(),
            });
        }
        if !content.is_empty() {
            session.messages.push(ChatMessage {
                role: "assistant".into(),
                content,
                tools: None,
            });
            self.persist_step(session).await;
        }

        if !tool_calls.is_empty() {
            // AgentSwarm exclusivity (swarm domain).
            let names: Vec<String> = tool_calls.iter().map(|t| t.name.clone()).collect();
            if let Some(reason) = crate::swarm::SwarmService::veto_mixed_agent_swarm(&names) {
                for tc in &tool_calls {
                    session.messages.push(ChatMessage {
                        role: "user".into(),
                        content: vec![ChatContent::ToolResult {
                            tool_use_id: tc.id.clone(),
                            content: reason.clone(),
                            is_error: true,
                        }],
                        tools: None,
                    });
                    self.persist_step(session).await;
                    let _ = self
                        .event_tx
                        .send(AgentEvent::ToolResult {
                            session_id: session_id.clone(),
                            tool_call_id: tc.id.clone(),
                            tool_name: tc.name.clone(),
                            output: reason.clone(),
                            is_error: true,
                            changes: Vec::new(),
                        })
                        .await;
                }
                return Ok(TurnStep::Continue);
            }

            // Same-step + cross-turn tool dedupe.
            let call_pairs: Vec<(String, serde_json::Value)> = tool_calls
                .iter()
                .map(|t| (t.name.clone(), t.input.clone()))
                .collect();
            let dedupe = session.tool_dedupe.observe_step(&call_pairs);
            if !dedupe.skip_indices.is_empty() {
                tracing::info!(
                    "Tool dedupe skipped {} duplicate call(s)",
                    dedupe.skip_indices.len()
                );
            }
            let dedupe_reminder = dedupe.reminder.clone();
            let dedupe_force_stop = dedupe.force_stop;

            // If AskUserQuestion is present in this step, defer any ExitPlanMode
            // — answer the user's question first, then let the model regenerate.
            // The model will call ExitPlanMode again in the next turn if it still
            // wants to exit plan mode.
            let has_ask_user = tool_calls
                .iter()
                .any(|tc| tc.name == "AskUserQuestion" && self.tools.permits(&tc.name));

            let _ = self
                .event_tx
                .send(AgentEvent::StatusUpdate {
                    session_id: session_id.clone(),
                    status: SessionStatus::ToolExecuting,
                })
                .await;

            // Phase 1: permissions + interactive tools (serial). Phase 2: conflict-aware parallel exec.
            enum Prepared {
                Done(ToolOutput),
                Ready {
                    name: String,
                    input: serde_json::Value,
                },
            }
            let mut prepared: Vec<(String, String, Prepared)> = Vec::new();

            for (idx, tc) in tool_calls.iter().enumerate() {
                self.sync_requested_plan_mode(session).await?;
                if session.is_interrupted() {
                    self.finish_interrupted(session).await?;
                    return Ok(TurnStep::Done);
                }

                let _ = self
                    .event_tx
                    .send(AgentEvent::ToolCall {
                        session_id: session_id.clone(),
                        tool_call_id: tc.id.clone(),
                        tool_name: tc.name.clone(),
                        input: tc.input.clone(),
                    })
                    .await;

                if let Some(error) = &tc.input_error {
                    prepared.push((
                        tc.id.clone(),
                        tc.name.clone(),
                        Prepared::Done(ToolOutput::error(format!(
                            "Invalid arguments for tool `{}`: {error}",
                            tc.name
                        ))),
                    ));
                    continue;
                }

                // Role allowlist gate. Runs before the permission chain and
                // before every name-based interactive special case
                // (AskUserQuestion, ExitPlanMode, SelectTools, ...), which do
                // not go through `ToolRegistry::get`, so a hallucinated call
                // to a tool outside the allowlist can never execute.
                if !self.tools.permits(&tc.name) {
                    tracing::warn!(tool = %tc.name, "tool call rejected by role allowlist");
                    prepared.push((
                        tc.id.clone(),
                        tc.name.clone(),
                        Prepared::Done(ToolOutput::error(tool_not_permitted_message(&tc.name))),
                    ));
                    continue;
                }

                if dedupe.skip_indices.contains(&idx) {
                    prepared.push((
                        tc.id.clone(),
                        tc.name.clone(),
                        Prepared::Done(ToolOutput::success(
                            "Skipped: duplicate tool call in the same step (identical args).",
                        )),
                    ));
                    continue;
                }

                // Defer ExitPlanMode when AskUserQuestion is in the same step —
                // answer the user's question first; the model can call ExitPlanMode
                // again next turn after incorporating the answer.
                if has_ask_user && tc.name == "ExitPlanMode" {
                    tracing::info!(
                        "Deferring ExitPlanMode: AskUserQuestion is present in the same step"
                    );
                    prepared.push((
                        tc.id.clone(),
                        tc.name.clone(),
                        Prepared::Done(ToolOutput::success(
                            "Deferred: AskUserQuestion is present in this step. \
                             Answer the user's question first, then call ExitPlanMode \
                             again in the next turn if you still want to exit plan mode.",
                        )),
                    ));
                    continue;
                }

                let decision = {
                    let perm = self.permission.lock().await;
                    let (verdict, source) = perm.evaluate_sourced(
                        &tc.name,
                        &tc.input,
                        &session.working_dir,
                        session.plan_mode,
                        Some(&session.plan_file_path),
                    );
                    let verdict_str = match &verdict {
                        PermissionDecision::Approve => "approve",
                        PermissionDecision::Ask => "ask",
                        PermissionDecision::Deny(_) => "deny",
                    };
                    crate::audit::record(&crate::audit::AuditEvent::PermissionVerdict {
                        at: &crate::audit::now_rfc3339(),
                        session_id: &session.id,
                        tool: &tc.name,
                        verdict: verdict_str,
                        source,
                        detail: "",
                        permission_mode: &format!("{:?}", perm.current_mode()),
                    });
                    verdict
                };
                tracing::info!("Permission for {}: {:?}", tc.name, decision);

                let prep = match decision {
                    PermissionDecision::Approve => {
                        if tc.name == "AskUserQuestion" {
                            Prepared::Done(
                                self.execute_tool(
                                    session,
                                    &tc.name,
                                    &tc.input,
                                    &active_model_alias,
                                )
                                .await,
                            )
                        } else if tc.name == "ExitPlanMode" {
                            Prepared::Done(self.auto_exit_plan_mode(session, &tc.input).await)
                        } else {
                            if tc.name == "WritePlan" {
                                session
                                    .record_pre_change(session.plan_file_path.clone())
                                    .await;
                            } else if tc.name == "Write" || tc.name == "Edit" {
                                if let Some(path_str) =
                                    tc.input.get("path").and_then(|v| v.as_str())
                                {
                                    let path = if std::path::Path::new(path_str).is_absolute() {
                                        std::path::PathBuf::from(path_str)
                                    } else {
                                        session.working_dir.join(path_str)
                                    };
                                    session.record_pre_change(path).await;
                                }
                            }
                            Prepared::Ready {
                                name: tc.name.clone(),
                                input: tc.input.clone(),
                            }
                        }
                    }
                    PermissionDecision::Ask => {
                        if tc.name == "ExitPlanMode" {
                            Prepared::Done(
                                self.review_exit_plan_mode(session, &session_id, tc).await?,
                            )
                        } else {
                            let approval_id = self.next_approval_id(&tc.name, &tc.input);
                            let action = describe_tool_action(&tc.name, &tc.input);
                            let _ = self
                                .event_tx
                                .send(AgentEvent::ApprovalRequested {
                                    session_id: session_id.clone(),
                                    request: kkagent_protocol::ApprovalRequest {
                                        approval_id: approval_id.clone(),
                                        session_id: session_id.clone(),
                                        tool_call_id: tc.id.clone(),
                                        tool_name: tc.name.clone(),
                                        action,
                                        tool_input_display: Some(tc.input.clone()),
                                        created_at: chrono::Utc::now(),
                                    },
                                })
                                .await;

                            let _ = self
                                .event_tx
                                .send(AgentEvent::StatusUpdate {
                                    session_id: session_id.clone(),
                                    status: SessionStatus::WaitingApproval,
                                })
                                .await;

                            let approval_timeout = kkagent_config::approval_timeout_secs(
                                self.config.background.as_ref(),
                            );
                            let response = match wait_within(
                                approval_timeout,
                                session.wait_approval(&approval_id),
                            )
                            .await
                            {
                                Ok(response) => response,
                                Err(_) => kkagent_protocol::ApprovalResponse {
                                    approval_id: approval_id.clone(),
                                    decision: kkagent_protocol::ApprovalDecision::Rejected,
                                    scope: None,
                                    feedback: Some(format!(
                                        "approval timed out after {} seconds",
                                        approval_timeout.unwrap_or_default()
                                    )),
                                    selected_label: None,
                                },
                            };
                            match response.decision {
                                kkagent_protocol::ApprovalDecision::Approved => {
                                    crate::audit::record(
                                        &crate::audit::AuditEvent::ApprovalResponse {
                                            at: &crate::audit::now_rfc3339(),
                                            session_id: &session.id,
                                            tool: &tc.name,
                                            response: "approved",
                                            scope: &format!(
                                                "{:?}",
                                                response
                                                    .scope
                                                    .as_ref()
                                                    .map(|s| format!("{s:?}"))
                                                    .unwrap_or_else(|| "once".into())
                                            ),
                                        },
                                    );
                                    match response.scope {
                                        Some(kkagent_protocol::ApprovalScope::Session) => {
                                            let mut perm = self.permission.lock().await;
                                            perm.record_session_approval(&tc.name, &tc.input);
                                        }
                                        Some(kkagent_protocol::ApprovalScope::Turn) => {
                                            let mut perm = self.permission.lock().await;
                                            perm.record_turn_approval(&tc.name, &tc.input);
                                        }
                                        Some(kkagent_protocol::ApprovalScope::Always) => {
                                            let mut perm = self.permission.lock().await;
                                            perm.record_always_approval(&tc.name, &tc.input);
                                        }
                                        Some(kkagent_protocol::ApprovalScope::Once) | None => {}
                                    }
                                    if tc.name == "AskUserQuestion" {
                                        Prepared::Done(
                                            self.execute_tool(
                                                session,
                                                &tc.name,
                                                &tc.input,
                                                &active_model_alias,
                                            )
                                            .await,
                                        )
                                    } else {
                                        if tc.name == "Write" || tc.name == "Edit" {
                                            if let Some(path_str) =
                                                tc.input.get("path").and_then(|v| v.as_str())
                                            {
                                                let path = if std::path::Path::new(path_str)
                                                    .is_absolute()
                                                {
                                                    std::path::PathBuf::from(path_str)
                                                } else {
                                                    session.working_dir.join(path_str)
                                                };
                                                let conflicts = global_file_tracker()
                                                    .conflicts_for(
                                                        &session.id,
                                                        &path,
                                                        &session.working_dir,
                                                    );
                                                if !conflicts.is_empty() {
                                                    let others = conflicts.join(", ");
                                                    let _ = self
                                                        .event_tx
                                                        // A warning, not a failure: `Error`
                                                        // would flip the TUI to idle (and
                                                        // fail headless runs) mid-turn.
                                                        .send(AgentEvent::Notice {
                                                            session_id: session.id.clone(),
                                                            message: format!(
                                                                "File conflict warning: {} also touched by session(s) [{others}]. Continue, switch session, or use a separate worktree.",
                                                                path.display()
                                                            ),
                                                        })
                                                        .await;
                                                }
                                                global_file_tracker().record_write(
                                                    &session.id,
                                                    &path,
                                                    &session.working_dir,
                                                );
                                                session.record_pre_change(path).await;
                                            }
                                        }
                                        Prepared::Ready {
                                            name: tc.name.clone(),
                                            input: tc.input.clone(),
                                        }
                                    }
                                }
                                kkagent_protocol::ApprovalDecision::Cancelled => {
                                    self.finish_interrupted(session).await?;
                                    return Ok(TurnStep::Done);
                                }
                                other => {
                                    crate::audit::record(
                                        &crate::audit::AuditEvent::ApprovalResponse {
                                            at: &crate::audit::now_rfc3339(),
                                            session_id: &session.id,
                                            tool: &tc.name,
                                            response: &format!("{other:?}").to_lowercase(),
                                            scope: "once",
                                        },
                                    );
                                    Prepared::Done(ToolOutput::error(
                                        "Tool call was rejected by user",
                                    ))
                                }
                            }
                        } // end else non-ExitPlanMode Ask
                    }
                    PermissionDecision::Deny(reason) => {
                        Prepared::Done(ToolOutput::error(format!("Denied: {}", reason)))
                    }
                };
                prepared.push((tc.id.clone(), tc.name.clone(), prep));
            }

            // Final live re-gate: `/permission` may have switched to manual after an
            // earlier Approve under auto/yolo (including while waiting on another Ask).
            for prep_slot in prepared.iter_mut() {
                let (tool_call_id, tool_name, prep) = prep_slot;
                let Prepared::Ready { name, input } = prep else {
                    continue;
                };
                let decision = {
                    let perm = self.permission.lock().await;
                    perm.evaluate(
                        name,
                        input,
                        &session.working_dir,
                        session.plan_mode,
                        Some(&session.plan_file_path),
                    )
                };
                match decision {
                    PermissionDecision::Approve => {}
                    PermissionDecision::Deny(reason) => {
                        *prep = Prepared::Done(ToolOutput::error(format!("Denied: {reason}")));
                    }
                    PermissionDecision::Ask => {
                        let approval_id = self.next_approval_id(name, input);
                        let action = describe_tool_action(name, input);
                        let _ = self
                            .event_tx
                            .send(AgentEvent::ApprovalRequested {
                                session_id: session_id.clone(),
                                request: kkagent_protocol::ApprovalRequest {
                                    approval_id: approval_id.clone(),
                                    session_id: session_id.clone(),
                                    tool_call_id: tool_call_id.clone(),
                                    tool_name: tool_name.clone(),
                                    action,
                                    tool_input_display: Some(input.clone()),
                                    created_at: chrono::Utc::now(),
                                },
                            })
                            .await;
                        let _ = self
                            .event_tx
                            .send(AgentEvent::StatusUpdate {
                                session_id: session_id.clone(),
                                status: SessionStatus::WaitingApproval,
                            })
                            .await;
                        let approval_timeout =
                            kkagent_config::approval_timeout_secs(self.config.background.as_ref());
                        let response = match wait_within(
                            approval_timeout,
                            session.wait_approval(&approval_id),
                        )
                        .await
                        {
                            Ok(response) => response,
                            Err(_) => kkagent_protocol::ApprovalResponse {
                                approval_id: approval_id.clone(),
                                decision: kkagent_protocol::ApprovalDecision::Rejected,
                                scope: None,
                                feedback: Some(format!(
                                    "approval timed out after {} seconds",
                                    approval_timeout.unwrap_or_default()
                                )),
                                selected_label: None,
                            },
                        };
                        match response.decision {
                            kkagent_protocol::ApprovalDecision::Approved => match response.scope {
                                Some(kkagent_protocol::ApprovalScope::Session) => {
                                    let mut perm = self.permission.lock().await;
                                    perm.record_session_approval(name, input);
                                }
                                Some(kkagent_protocol::ApprovalScope::Turn) => {
                                    let mut perm = self.permission.lock().await;
                                    perm.record_turn_approval(name, input);
                                }
                                Some(kkagent_protocol::ApprovalScope::Always) => {
                                    let mut perm = self.permission.lock().await;
                                    perm.record_always_approval(name, input);
                                }
                                Some(kkagent_protocol::ApprovalScope::Once) | None => {}
                            },
                            kkagent_protocol::ApprovalDecision::Cancelled => {
                                self.finish_interrupted(session).await?;
                                return Ok(TurnStep::Done);
                            }
                            _ => {
                                *prep = Prepared::Done(ToolOutput::error(
                                    "Tool call was rejected by user",
                                ));
                            }
                        }
                    }
                }
            }

            // Server-side stale-file hard gate before Edit/Write execute.
            for prep_slot in prepared.iter_mut() {
                let (_id, _name, prep) = prep_slot;
                let Prepared::Ready { name, input } = prep else {
                    continue;
                };
                if name != "Edit" && name != "Write" {
                    continue;
                }
                let Some(path_str) = input.get("path").and_then(|v| v.as_str()) else {
                    continue;
                };
                let path = session.resolve_tracked_path(path_str);
                if let Some(err) = session.check_stale_before_write(&path) {
                    *prep = Prepared::Done(ToolOutput::error(err));
                }
            }

            let _ = self
                .event_tx
                .send(AgentEvent::StatusUpdate {
                    session_id: session_id.clone(),
                    status: SessionStatus::ToolExecuting,
                })
                .await;

            // Build scheduler tasks for Ready items; keep Done as-is.
            let mut ready_indices = Vec::new();
            let mut tasks = Vec::new();
            for (idx, (tool_call_id, _name, prep)) in prepared.iter().enumerate() {
                if let Prepared::Ready { name, input } = prep {
                    ready_indices.push(idx);
                    let accesses = infer_accesses(name, input, &session.working_dir);
                    let tools = Arc::clone(&self.tools);
                    let hooks = self.hooks.clone();
                    let working_dir = session.working_dir.clone();
                    let sid = session.id.clone();
                    let name = name.clone();
                    let input = input.clone();
                    let tool_call_id = tool_call_id.clone();
                    let interrupted = session.interrupted.clone();
                    let plan_file_path = session.plan_file_path.clone();
                    let image = self.config.image.clone();
                    let mut tools_config = self.config.tools.clone();
                    tools_config.merge_project_overrides(&session.working_dir);
                    // `/add-dir` grants are session state, not config: merge
                    // them into every tool call so the path guard allows them.
                    merge_session_extra_dirs(&mut tools_config, &session.extra_dirs());
                    tools_config.model_profile = self
                        .config
                        .model_profile_for(&active_model_alias)
                        .cloned()
                        .map(Arc::new);
                    let msg_count = session.messages.len();
                    // Propagate the actually-active model (may be the fallback
                    // mid-turn) so subagents with `model: "current"` inherit
                    // what the parent is really running, not the session default.
                    let model_alias = Some(active_model_alias.clone());
                    // A steer that lands mid-tool-call must not wait for a
                    // foreground Bash command to finish: the tool polls this
                    // counter and detaches instead.
                    let steer_signal = Some(session.steer_mailbox.signal());
                    let task_id = tool_call_id.clone();
                    let task_name = name.clone();
                    tasks.push(ToolCallTask {
                        tool_call_id: task_id,
                        tool_name: task_name,
                        accesses,
                        start: box_start(move || {
                            let tools = tools;
                            let hooks = hooks;
                            let working_dir = working_dir;
                            let sid = sid;
                            let name = name;
                            let input = input;
                            let tool_call_id = tool_call_id;
                            let tools_config = tools_config;
                            let msg_count = msg_count;
                            let model_alias = model_alias;
                            let steer_signal = steer_signal;
                            async move {
                                execute_tool_parallel(ParallelToolRequest {
                                    tools,
                                    hooks,
                                    working_dir,
                                    session_id: sid.clone(),
                                    turn_id: format!("{}:{}", sid, msg_count),
                                    image,
                                    name,
                                    input,
                                    tool_call_id: Some(tool_call_id),
                                    interrupted,
                                    plan_file_path,
                                    tools_config,
                                    model_alias,
                                    steer_signal,
                                })
                                .await
                            }
                        }),
                    });
                }
            }

            let parallel_outputs = if tasks.is_empty() {
                Vec::new()
            } else {
                let (status_tx, mut status_rx) = tokio::sync::mpsc::unbounded_channel();
                let event_tx = self.event_tx.clone();
                let status_session = session_id.clone();
                let status_forward = tokio::spawn(async move {
                    while let Some(status) = status_rx.recv().await {
                        let (tool_call_id, status_label, queued_behind) = match status {
                            SchedulerStatus::Queued {
                                tool_call_id,
                                behind,
                            } => (tool_call_id, "queued".to_string(), Some(behind)),
                            SchedulerStatus::Started { tool_call_id } => {
                                (tool_call_id, "running".to_string(), None)
                            }
                        };
                        let _ = event_tx
                            .send(AgentEvent::ToolExecutionStatus {
                                session_id: status_session.clone(),
                                tool_call_id,
                                status: status_label,
                                queued_behind,
                            })
                            .await;
                    }
                });
                let outputs = ToolScheduler::run_all_with_status(tasks, Some(status_tx)).await;
                // Drop the sender (end of run_all) then wait for the forwarder.
                let _ = status_forward.await;
                outputs
            };
            let mut parallel_iter = parallel_outputs.into_iter();
            let mut resolved: Vec<(String, String, Option<serde_json::Value>, ToolOutput)> =
                Vec::new();
            for (i, (id, name, prep)) in prepared.into_iter().enumerate() {
                let tc_input = tool_calls.get(i).map(|tc| tc.input.clone());
                let (input, output) = match prep {
                    Prepared::Done(o) => (tc_input, o),
                    Prepared::Ready { input, .. } => {
                        let _ = ready_indices.contains(&i);
                        let output = parallel_iter
                            .next()
                            .unwrap_or_else(|| Err("scheduler missing result".into()))
                            .unwrap_or_else(ToolOutput::error);
                        (Some(input), output)
                    }
                };
                resolved.push((id, name, input, output));
            }

            let mut tool_results = Vec::new();
            let mut pending_schema_loads: Vec<String> = Vec::new();
            // Harness reminders produced while tools run. They must be recorded
            // AFTER the tool_result message: a user message between an
            // assistant `tool_use` and its `tool_result` makes providers reject
            // every later request ("No tool output found for function call"),
            // and that order is persisted, so even a restart cannot recover.
            let mut pending_reminders: Vec<String> = Vec::new();
            for (id, name, input, mut output) in resolved {
                // ExitPlanMode / EnterPlanMode flip plan_mode inside their helpers /
                // execute paths; mirror to the TUI here.
                if name == "ExitPlanMode" {
                    let _ = self
                        .event_tx
                        .send(AgentEvent::PlanModeChanged {
                            session_id: session_id.clone(),
                            enabled: session.plan_mode,
                        })
                        .await;
                }
                if name == "EnterPlanMode" && !output.is_error {
                    match session.set_plan_mode_persisted(true) {
                        Ok(()) => {
                            output.content =
                                kkagent_tools::builtin::plan::entered_plan_mode_message();
                            let _ = self
                                .event_tx
                                .send(AgentEvent::PlanModeChanged {
                                    session_id: session_id.clone(),
                                    enabled: true,
                                })
                                .await;
                        }
                        Err(error) => {
                            output =
                                ToolOutput::error(format!("Failed to persist plan mode: {error}"));
                        }
                    }
                }
                if name == "SelectTools" {
                    let requested: Vec<String> = output
                        .data
                        .as_ref()
                        .and_then(|data| data.get("tools"))
                        .and_then(|v| v.as_array())
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|v| v.as_str().map(String::from))
                                .collect()
                        })
                        .unwrap_or_default();
                    let applied = crate::dynamic_tools::apply_select_tools(
                        session,
                        &self
                            .tools
                            .tool_definitions()
                            .into_iter()
                            .filter(|td| tool_allowed(session, &td.name))
                            .filter(|td| {
                                self.config
                                    .model_profile_for(&self.effective_model_alias(session))
                                    .is_none_or(|profile| profile.exposes_tool(&td.name))
                            })
                            .collect::<Vec<_>>(),
                        &requested,
                    );
                    output.content = applied.content;
                    output.is_error = applied.is_error;
                    let data = output.data.get_or_insert_with(|| serde_json::json!({}));
                    if let Some(obj) = data.as_object_mut() {
                        obj.insert("tools".into(), serde_json::json!(applied.loaded));
                    }
                    pending_schema_loads.extend(applied.loaded);
                }
                if (name == "Agent" || name == "AgentSwarm") && !output.is_error {
                    if let Some(reminder) =
                        session.swarm.enter(crate::swarm::SwarmModeTrigger::Tool)
                    {
                        pending_reminders.push(reminder.into());
                    }
                }

                // Goal lifecycle: mirror every successful Goal mutation to
                // clients so the TUI/indicator reflects complete/blocked/
                // paused immediately (not only at turn end accounting).
                if name == "Goal" && !output.is_error {
                    let change = match (
                        input
                            .as_ref()
                            .and_then(|v| v.get("action"))
                            .and_then(|v| v.as_str()),
                        input
                            .as_ref()
                            .and_then(|v| v.get("status"))
                            .and_then(|v| v.as_str()),
                    ) {
                        (Some("create"), _) => "created",
                        (Some("update"), Some("active")) => "resumed",
                        // A completion *claim* (judge mode) is not a state
                        // change; the judge gate emits the real transition.
                        (Some("update"), Some("complete")) => "",
                        (Some("update"), Some(status)) => status,
                        (Some("budget"), _) => "budget_updated",
                        _ => "",
                    };
                    if !change.is_empty() {
                        self.emit_goal_updated(session, change).await;
                    }
                }

                if !output.is_error {
                    if name == "Read" {
                        for (path_str, hash) in read_content_hashes(input.as_ref(), &output) {
                            let path = session.resolve_tracked_path(&path_str);
                            session.record_read_content_hash(&path, hash);
                        }
                    } else if name == "Edit" || name == "Write" {
                        if let Some(path_str) = input
                            .as_ref()
                            .and_then(|v| v.get("path"))
                            .and_then(|v| v.as_str())
                        {
                            let path = session.resolve_tracked_path(path_str);
                            session.refresh_tracked_file_hash(&path);
                        }
                    } else if tool_may_mutate_workspace(&name) {
                        // Bash / subagents / MCP tools may have rewritten any
                        // file this session previously Read; re-snapshot so
                        // the stale-file gate judges real external changes,
                        // not this session's own mutations.
                        session.refresh_all_tracked_hashes();
                    }
                }

                session.maybe_append_concurrent_write_reminder(&name, &mut output);

                let output = truncate_tool_output(
                    self.tool_result_store.as_deref(),
                    session,
                    &name,
                    &id,
                    output,
                );

                tracing::info!(
                    "Tool {} result: error={} len={}",
                    name,
                    output.is_error,
                    output.content.len()
                );

                // Commit the latest TodoList snapshot before any hook or UI
                // await so an app exit cannot strand a visibly completed update.
                let todo_items = if !output.is_error && name == "TodoList" {
                    session.turns_since_todo = 0;
                    let items = todo_items_from_output(&output);
                    if let Some(items) = items.as_ref() {
                        if let Err(error) = session.set_todos_persisted(items.clone()) {
                            tracing::warn!(%error, "failed to persist session todo list");
                        }
                    }
                    items
                } else {
                    None
                };

                if let Some(hooks) = &self.hooks {
                    let _ = hooks
                        .fire(
                            kkagent_mcp::hooks::HookEvent::PostToolCall,
                            &serde_json::json!({
                                "tool": name,
                                "tool_call_id": id,
                                "is_error": output.is_error,
                                "output_len": output.content.len(),
                                "workspace": session.working_dir,
                            }),
                        )
                        .await;
                    // Hooks may rewrite workspace files outside Read/Edit/Write
                    // tracking; re-snapshot so the stale gate stays truthful.
                    session.refresh_all_tracked_hashes();
                }

                let _ = self
                    .event_tx
                    .send(AgentEvent::ToolResult {
                        session_id: session_id.clone(),
                        tool_call_id: id.clone(),
                        tool_name: name.clone(),
                        // UI sees content only — note stays model-side.
                        output: output.content.clone(),
                        is_error: output.is_error,
                        // Structured edits, so clients need not parse the prose.
                        changes: output.changes.clone(),
                    })
                    .await;

                if let Some(items) = todo_items {
                    let _ = self
                        .event_tx
                        .send(AgentEvent::TodoUpdated {
                            session_id: session_id.clone(),
                            items,
                        })
                        .await;
                }

                if !output.is_error && name == "Skill" {
                    if let Some(evt) = skill_activated_from_output(&session_id, &output) {
                        let _ = self.event_tx.send(evt).await;
                    }
                }

                if !output.is_error && (name == "Write" || name == "Edit") {
                    // Reconstruct input from tool call list
                    if let Some(tc) = tool_calls.iter().find(|t| t.id == id) {
                        if let Some(content) = read_plan_file_if_matched(session, &tc.input).await {
                            let _ = self
                                .event_tx
                                .send(AgentEvent::PlanFileUpdated {
                                    session_id: session_id.clone(),
                                    path: session.plan_file_path.display().to_string(),
                                    content,
                                })
                                .await;
                        }
                    }
                }
                if !output.is_error && name == "WritePlan" {
                    if let Some(content) = output
                        .data
                        .as_ref()
                        .filter(|data| {
                            data.get("kind").and_then(|value| value.as_str()) == Some("plan_write")
                        })
                        .and_then(|data| data.get("content"))
                        .and_then(|content| content.as_str())
                    {
                        let _ = self
                            .event_tx
                            .send(AgentEvent::PlanFileUpdated {
                                session_id: session_id.clone(),
                                path: session.plan_file_path.display().to_string(),
                                content: content.to_string(),
                            })
                            .await;
                    }
                }

                tool_results.push((id, output));
            }

            // Append dedupe reminder to the last tool result when streak is high.
            if let Some(reminder) = dedupe_reminder {
                if let Some((_, output)) = tool_results.last_mut() {
                    output.content.push_str(&reminder);
                }
            }
            // Completion-judge gate: resolve a pending `Goal update complete`
            // claim (only produced when `[goal] judge_enabled` is on) by
            // running the independent judge agent. Rewrites the tool result
            // in place; with the judge disabled this is a no-op.
            self.run_goal_judge_gate(session, &mut tool_results).await;

            let mut result_content = Vec::new();
            let mut deliveries = Vec::new();
            for (id, output) in &tool_results {
                result_content.push(ChatContent::ToolResult {
                    tool_use_id: id.clone(),
                    content: output.model_content(),
                    is_error: output.is_error,
                });
                result_content.extend(output.images.iter().map(|image| ChatContent::Image {
                    media_type: image.media_type.clone(),
                    data: image.data.clone(),
                }));
                if let Some(delivery) = &output.delivery {
                    deliveries.push(delivery.message.clone());
                }
            }

            session.messages.push(ChatMessage {
                role: "user".into(),
                content: result_content,
                tools: None,
            });
            if !pending_schema_loads.is_empty() {
                crate::dynamic_tools::inject_loaded_tool_schemas(
                    session,
                    &self.tools.tool_definitions(),
                    &pending_schema_loads,
                );
            }
            self.persist_step(session).await;

            // Steer / delivery messages land after tool results (next model turn).
            let has_deliveries = !deliveries.is_empty();
            for msg in pending_reminders {
                session.add_user_message(msg);
            }
            for msg in deliveries {
                session.add_user_message(msg);
            }
            self.persist_step(session).await;

            if session.is_interrupted() {
                self.finish_interrupted(session).await?;
                return Ok(TurnStep::Done);
            }

            if dedupe_force_stop {
                tracing::warn!("Tool dedupe force-stop after repeated identical calls");
                self.finish_turn(session, true).await?;
                return Ok(TurnStep::Done);
            }

            if tool_results.iter().any(|(_, o)| o.stop_turn) {
                // A stop that also queued a delivery (e.g. Goal complete's
                // "summarize outcomes") must not swallow the summary: grant
                // exactly one extra model pass so the message gets answered,
                // then honor the stop the next time it is requested.
                if has_deliveries && !session.take_pending_final_response() {
                    session.pending_final_response = true;
                    return Ok(TurnStep::Continue);
                }
                session.pending_final_response = false;
                self.finish_turn(session, true).await?;
                return Ok(TurnStep::Done);
            }

            return Ok(TurnStep::Continue);
        }

        if session.finish_or_apply_steers()? {
            tracing::info!("Continuing turn for newly buffered steer input");
            return Ok(TurnStep::Continue);
        }
        // A background task finished while the model was finishing its reply:
        // deliver the completion now and grant one more model pass instead of
        // letting the result sit undelivered until the next user input.
        if self.deliver_task_notifications(session).await? {
            tracing::info!("Continuing turn for background task notification(s)");
            return Ok(TurnStep::Continue);
        }
        self.finish_turn(session, true).await?;
        Ok(TurnStep::Done)
    }

    /// Resolve a pending `Goal update complete` claim (only produced when
    /// `[goal] judge_enabled` is on) by running the independent judge agent.
    ///
    /// Failure semantics are fail-open: with the judge disabled, when no goal
    /// is active, on interrupt, or when the judge itself fails, the claim is
    /// accepted and the legacy complete output is produced. When the judge
    /// rejects, the claim's tool result is rewritten into gap feedback so the
    /// working model continues; after `judge_max_rejects` rejections the goal
    /// is blocked instead.
    async fn run_goal_judge_gate(
        &self,
        session: &mut Session,
        tool_results: &mut [(String, ToolOutput)],
    ) {
        const PENDING: &str = "pending_verification";
        let Some(index) = tool_results.iter().position(|(_, output)| {
            output
                .data
                .as_ref()
                .and_then(|d| d.get("goal_status"))
                .and_then(|v| v.as_str())
                == Some(PENDING)
        }) else {
            return;
        };

        let goal_state = match &self.goal_mgr {
            Some(goal_mgr) => goal_mgr.get_goal().await,
            None => None,
        };
        let Some(goal) = goal_state.filter(|g| {
            g.status == kkagent_protocol::goal::GoalStatus::Active && !session.is_interrupted()
        }) else {
            // Fail open: no judgeable goal context — accept the claim as-is
            // (recorded as unreviewed, never as a judge approval).
            self.resolve_judge_claim(
                session,
                tool_results,
                index,
                &crate::goal_judge::GoalJudgeRecord {
                    verdict: kkagent_protocol::GoalVerdict::AcceptedUnreviewed,
                    gaps: Vec::new(),
                    summary: "judge skipped (no active goal or interrupted)".into(),
                    model: String::new(),
                    usage: None,
                },
                true,
            )
            .await;
            return;
        };

        let evidence_tail: Vec<ChatMessage> = {
            let messages = session.build_messages();
            let skip = messages
                .len()
                .saturating_sub(crate::goal_judge::EVIDENCE_TAIL_MESSAGES * 2);
            messages.into_iter().skip(skip).collect()
        };
        let working_dir = session.working_dir.clone();
        let config = self.config.clone();
        let session_id = session.id.clone();

        // The judge runs its own tool loop, which the host's review gate does
        // not cover. Under a gate it therefore reads nothing beyond the
        // transcript tail instead of acting outside the host's sight.
        let judge_ceiling = if self.tools.gate().is_some() {
            Some(kkagent_protocol::ToolAllowlist::deny_all())
        } else {
            self.tools.allowlist().cloned()
        };
        let judge_result = crate::goal_judge::run_goal_judge(
            config,
            working_dir,
            &goal,
            &evidence_tail,
            judge_ceiling.as_ref(),
        )
        .await;
        let record = match judge_result {
            Ok(record) => record,
            Err(reason) => {
                tracing::warn!("goal judge failed, accepting claim: {reason}");
                crate::goal_judge::GoalJudgeRecord {
                    // Fail-open is NOT a review outcome: recorded as
                    // accepted_unreviewed so it never reads as judge approval.
                    verdict: kkagent_protocol::GoalVerdict::AcceptedUnreviewed,
                    gaps: Vec::new(),
                    summary: reason,
                    model: String::new(),
                    usage: None,
                }
            }
        };
        // Attribute the judge turn's tokens to (judge alias, "judge").
        if let (Some(usage), false) = (&record.usage, record.model.is_empty()) {
            session
                .usage
                .record_labeled(usage, &record.model, crate::usage::usage_location::JUDGE);
        }
        let _ = self
            .event_tx
            .send(AgentEvent::GoalJudge {
                session_id,
                verdict: record.verdict,
                gaps: record.gaps.clone(),
                summary: record.summary.clone(),
                model: record.model.clone(),
            })
            .await;

        let approved = record.verdict != kkagent_protocol::GoalVerdict::Reject;
        let max_rejects = self.config.goal.judge_max_rejects.max(1);
        let rejects = if approved {
            0
        } else if let Some(goal_mgr) = &self.goal_mgr {
            goal_mgr.record_judge_reject().await
        } else {
            0
        };
        let exhausted = !approved && rejects >= max_rejects;

        // Exhausted rejections produce a blocked notice (stop_turn), not the
        // approved-complete output — the goal is blocked, not completed.
        self.resolve_judge_claim(session, tool_results, index, &record, approved)
            .await;
        if exhausted {
            if let Some((_, output)) = tool_results.get_mut(index) {
                *output = ToolOutput::success(format!(
                    "Independent review rejected the completion claim {rejects} times. \
                     The goal is now blocked. Explain the reviewer's gaps and the current \
                     progress in one short message, then stop; the user can adjust the goal \
                     and resume it."
                ))
                .with_data(serde_json::json!({"goal_status": "blocked"}))
                .with_delivery(
                    "Goal blocked after repeated review rejections. Explain the reviewer's gaps and the current progress in one short message, then stop.",
                )
                .with_stop_turn();
            }
            if let Some(goal_mgr) = &self.goal_mgr {
                goal_mgr
                    .block_goal(&format!(
                        "completion rejected {rejects} times by independent review"
                    ))
                    .await;
            }
            self.emit_goal_updated(session, "blocked").await;
        }
    }

    /// Rewrite the pending-verification tool result into its final form.
    /// `accept` produces the legacy complete output (with the summary-pass
    /// delivery); otherwise the result becomes reject feedback the working
    /// model must act on, and the turn continues.
    async fn resolve_judge_claim(
        &self,
        session: &Session,
        tool_results: &mut [(String, ToolOutput)],
        index: usize,
        record: &crate::goal_judge::GoalJudgeRecord,
        accept: bool,
    ) {
        let session_id = session.id.clone();
        let Some((_, output)) = tool_results.get_mut(index) else {
            return;
        };
        if accept {
            // Actually complete the goal (clears current) — rewriting the
            // tool output alone would leave the goal Active and the goal
            // continuation loop would spin another turn.
            if let Some(goal_mgr) = &self.goal_mgr {
                goal_mgr.complete_goal("completed").await;
            }
            *output = ToolOutput::success(
                "Goal marked complete after independent review. Write a short final summary \
                 of the outcome for the user now, then stop.",
            )
            .with_data(serde_json::json!({"goal_status": "complete"}))
            .with_delivery(
                "Goal marked complete and cleared. Write a short final summary of the outcome for the user now, then stop.",
            )
            .with_stop_turn();
            if record.verdict.is_approval() {
                tracing::info!(
                    "Goal completion approved by judge for session {}",
                    session_id
                );
            }
            self.emit_goal_updated(session, "complete").await;
        } else {
            let mut feedback = String::from(
                "Completion rejected by independent review. The goal is NOT complete. \
                 Address every gap below with real work and evidence, then claim completion \
                 again when done:\n",
            );
            for (n, gap) in record.gaps.iter().enumerate() {
                feedback.push_str(&format!("{}. {gap}\n", n + 1));
            }
            if !record.summary.is_empty() {
                feedback.push_str(&format!("Reviewer rationale: {}", record.summary));
            }
            *output = ToolOutput::success(feedback)
                .with_data(serde_json::json!({"goal_status": "judge_rejected"}));
        }
    }

    async fn sync_requested_plan_mode(&self, session: &mut Session) -> anyhow::Result<()> {
        if session.sync_requested_plan_mode()? {
            let _ = self
                .event_tx
                .send(AgentEvent::PlanModeChanged {
                    session_id: session.id.clone(),
                    enabled: session.plan_mode,
                })
                .await;
        }
        Ok(())
    }

    /// Drain completed background-task notifications (subagents / background
    /// Bash jobs) and append them to the conversation as one harness-injected
    /// user message. Returns `true` when notifications were delivered, so the
    /// caller keeps the turn open for a model pass that reacts to them.
    async fn deliver_task_notifications(&self, session: &mut Session) -> anyhow::Result<bool> {
        // Absorb delegated spend first, unconditionally: a child may have
        // finished long ago and its notification already been consumed by a
        // synchronous `TaskOutput` fetch, but the tokens were still spent.
        let folded = self.absorb_delegated_usage(session);
        if folded > 0 {
            self.publish_usage_totals_if_folded(session, folded).await;
        }
        self.absorb_delegated_file_changes(session);
        let notifications =
            kkagent_tools::task_notify::global_hub().drain_notifications(&session.id);
        if notifications.is_empty() {
            return Ok(false);
        }
        let text = kkagent_tools::task_notify::format_notifications(&notifications);
        session.add_user_message(text);
        Ok(true)
    }

    /// Fold every delegated run's reported spend into this session's usage.
    ///
    /// Subagents own their own `UsageService` and report through the task
    /// hub (the only channel back to a parent whose `Session` sits in this
    /// loop). Without this the session totals reported only what the main
    /// conversation itself spent, so a delegating session showed a fraction
    /// of its real cost and `/usage` had no `subagent` row at all.
    fn absorb_delegated_usage(&self, session: &mut Session) -> usize {
        let reports = kkagent_tools::task_notify::global_hub().drain_delegated_usage(&session.id);
        let folded = reports.len();
        for report in reports {
            session
                .usage
                .record_delegated(&report.model_usage, &report.model, report.calls);
        }
        folded
    }

    /// Fold pre-change file snapshots reported by subagents into this
    /// session's undo history so `/undo` reverts their `Write`/`Edit` edits.
    fn absorb_delegated_file_changes(&self, session: &mut Session) -> usize {
        let reports =
            kkagent_tools::task_notify::global_hub().drain_delegated_file_changes(&session.id);
        if reports.is_empty() {
            return 0;
        }
        let changes = reports
            .into_iter()
            .map(Session::file_change_from_delegated)
            .collect();
        session.absorb_delegated_file_changes(changes)
    }

    /// Publish the session totals when a delegated absorb folded anything in.
    ///
    /// The absorb at the end of a turn happens after the last model step, so
    /// without this the client would keep showing the totals from before the
    /// subagent reported — a blocking `TaskOutput` fetch consumes the
    /// notification, so no `<task-notification>` pass follows either.
    async fn publish_usage_totals_if_folded(&self, session: &Session, folded: usize) {
        if folded == 0 {
            return;
        }
        let snap = session.usage.snapshot();
        let _ = self
            .event_tx
            .send(AgentEvent::SessionUsageTotals {
                session_id: session.id.clone(),
                totals: snap.token_usage(),
                steps: snap.steps,
                turns: snap.turns,
                by_model: session.usage.by_model_entries(),
            })
            .await;
    }

    /// Append the still-running reminder at turn end so the model knows
    /// pending background results will arrive as `<task-notification>` and
    /// must not be polled or scheduled.
    fn append_running_tasks_reminder(&self, session: &mut Session) -> anyhow::Result<()> {
        let running = kkagent_tools::task_notify::global_hub().running_for(&session.id);
        if running.is_empty() {
            return Ok(());
        }
        let text =
            crate::system_reminder::wrap(&kkagent_tools::task_notify::running_tasks_body(&running));
        session.add_user_message(text);
        Ok(())
    }

    async fn finish_interrupted(&self, session: &mut Session) -> anyhow::Result<()> {
        self.finish_interrupted_with_message(session, "Interrupted".into())
            .await
    }

    async fn finish_interrupted_with_message(
        &self,
        session: &mut Session,
        message: String,
    ) -> anyhow::Result<()> {
        let _ = session.close_and_apply_steers()?;
        let session_id = session.id.clone();
        // Attribute the cancellation when the caller recorded a source
        // (`tui-esc` / `mcp-stop` / `http` / …); empty otherwise.
        let source = session.take_interrupt_source();
        match &source {
            Some(src) => tracing::info!(
                "Turn interrupted for session {} (source: {})",
                session_id,
                src
            ),
            None => tracing::info!("Turn interrupted for session {}", session_id),
        }
        session.note_turn_cancelled();
        let _ = self
            .event_tx
            .send(AgentEvent::Error {
                session_id: session_id.clone(),
                message,
            })
            .await;
        let _ = self
            .event_tx
            .send(AgentEvent::StatusUpdate {
                session_id: session_id.clone(),
                status: SessionStatus::Idle,
            })
            .await;
        if let Some(hooks) = &self.hooks {
            let _ = hooks
                .fire(
                    kkagent_mcp::hooks::HookEvent::TurnEnd,
                    &serde_json::json!({
                        "session_id": session_id,
                        "workspace": session.working_dir,
                        "interrupted": true,
                        "interrupt_source": source,
                    }),
                )
                .await;
        }
        let _ = self.event_tx.send(AgentEvent::TurnEnd { session_id }).await;
        Ok(())
    }

    async fn finish_turn(&self, session: &mut Session, record_goal: bool) -> anyhow::Result<()> {
        let _ = session.close_and_apply_steers()?;
        {
            let mut perm = self.permission.lock().await;
            perm.clear_turn_approvals();
        }
        if let Some(reminder) = session.swarm.on_turn_end() {
            session.add_user_message(reminder.into());
        }
        let _ = self.append_running_tasks_reminder(session);
        // Last chance to fold delegated spend: a child may have reported after
        // the loop's final drain, and no further step will run to publish it.
        let folded = self.absorb_delegated_usage(session);
        self.publish_usage_totals_if_folded(session, folded).await;
        self.absorb_delegated_file_changes(session);
        let session_id = session.id.clone();
        if record_goal {
            if let Some(goal_mgr) = &self.goal_mgr {
                // Per-turn delta of provider-normalized tokens so multi-step
                // turns count every step (effective input + output), not just
                // the last measured one.
                goal_mgr.record_turn(session.usage.turn_tokens()).await;
                if let Some(goal) = goal_mgr.get_goal().await {
                    if goal.is_budget_exhausted()
                        && goal.status == kkagent_protocol::goal::GoalStatus::Active
                    {
                        goal_mgr
                            .block_goal("Blocked after goal budget reached")
                            .await;
                        self.emit_goal_updated(session, "budget_blocked").await;
                    } else {
                        // Routine per-turn usage accounting — clients keep
                        // their snapshot fresh but don't announce it.
                        self.emit_goal_updated(session, "turn_usage").await;
                    }
                }
            }
        }
        session.note_turn_completed();
        let _ = self
            .event_tx
            .send(AgentEvent::StatusUpdate {
                session_id: session_id.clone(),
                status: SessionStatus::Idle,
            })
            .await;
        if let Some(hooks) = &self.hooks {
            let _ = hooks
                .fire(
                    kkagent_mcp::hooks::HookEvent::TurnEnd,
                    &serde_json::json!({
                        "session_id": session_id,
                        "workspace": session.working_dir,
                    }),
                )
                .await;
        }
        let _ = self
            .event_tx
            .send(AgentEvent::TurnEnd {
                session_id: session_id.clone(),
            })
            .await;
        tracing::info!("Turn completed for session {}", session_id);
        Ok(())
    }

    /// Early-trigger / blocking compaction with LLM summary + user retention.
    /// `force` bypasses the "nothing new since last compact" guard (overflow path).
    async fn ensure_context_budget(
        &self,
        session: &mut Session,
        tools: &[ToolDef],
        system: &str,
        force: bool,
    ) -> anyhow::Result<()> {
        let auto_compact = self
            .config
            .loop_control
            .as_ref()
            .map(|l| l.auto_compact)
            .unwrap_or(true);
        if !auto_compact && !force {
            return Ok(());
        }

        let policy = self
            .config
            .loop_control
            .as_ref()
            .map(CompactionPolicy::from_loop_control)
            .unwrap_or_default();

        let configured_max = {
            let alias = session.get_model_alias();
            self.config
                .resolve_model(&alias)
                .and_then(|(m, _)| m.max_context_size)
                .unwrap_or(200_000)
        };
        let max_context = session
            .observed_max_context
            .map(|o| o.min(configured_max))
            .unwrap_or(configured_max);

        let projected = project_owned(session.build_messages(), &ProjectOptions::default());
        let used = session
            .token_counter
            .request_size_for_compaction(system, tools, &projected);

        // Nothing new since last compact — avoid nesting summaries.
        if !force {
            if let Some(floor) = session.last_compacted_tokens {
                if used <= floor {
                    return Ok(());
                }
            }
        }

        if !force && !policy.should_compact(max_context, used) {
            return Ok(());
        }
        // Blocking protection: when over block ratio we compact synchronously
        // before the LLM step (same as kimi block-on-compact).
        let _ = force || policy.should_block(max_context, used);

        let _ = self
            .event_tx
            .send(AgentEvent::StatusUpdate {
                session_id: session.id.clone(),
                status: SessionStatus::Compacting,
            })
            .await;

        // Snapshot pre-compaction messages for the TUI and archive fork.
        let pre_compaction_messages: Vec<serde_json::Value> = session
            .messages
            .iter()
            .filter_map(|m| serde_json::to_value(m).ok())
            .collect();
        let pre_count = session.messages.len();

        // Fork the current session to an archived copy so undo/fork can
        // transparently reach turns that existed before compaction.
        let archive_session_id = fork_before_compact(self.session_store.as_deref(), session)
            .await
            .unwrap_or_default();

        // Session model alias wins over the global default for auto compaction
        // summaries unless a dedicated compaction/secondary model is set.
        let session_model_alias = session.get_model_alias();
        let result = compact_full_async(
            self.config.clone(),
            &mut session.messages,
            None,
            Some(&session_model_alias),
            Some(&mut session.usage),
        )
        .await;
        session.transcript_rewrite_required = true;
        // Checkpoints survive compaction: file snapshots stay restorable,
        // transcript truncation for pre-compaction turns no longer applies.
        session.invalidate_undo_message_indices();
        // History is the ledger: compaction drops announcements/schemas, so
        // the next turn-boundary diff self-heals without a manual clear().
        crate::dynamic_tools::sync_deferred_tool_ledgers(session);
        let after = session
            .token_counter
            .request_size(system, tools, &session.build_messages());
        // The last-step measurement described the pre-compaction history.
        session.usage.clear_last_step();
        // Nothing measured the rewritten history yet. The estimate is what the
        // client shows until the next LLM call reports a real number —
        // without it the context indicator read `0%` right after compaction.
        session.usage.set_context_estimate(after);
        session.persist_usage();
        // The pre-compaction measurement no longer describes any request;
        // clamp it so the next compaction decision does not re-fire on the
        // shrunk transcript before a fresh measurement arrives.
        session.token_counter.clamp_measured_to(after);
        session.last_compacted_tokens = Some(after);
        tracing::info!(
            "Compacted session {}: kept_users={} summarizer_dropped={} est_tokens {}→{} archive={}",
            session.id,
            result.kept_user_message_count,
            result.summarizer_dropped_count,
            used,
            after,
            if archive_session_id.is_empty() {
                "-"
            } else {
                &archive_session_id
            },
        );

        // Notify TUI with both pre- and post-compaction messages so the
        // transcript can show a foldable compaction history entry.
        let post_compaction_messages: Vec<serde_json::Value> = session
            .messages
            .iter()
            .filter_map(|m| serde_json::to_value(m).ok())
            .collect();
        let _ = self
            .event_tx
            .send(AgentEvent::AutoCompactCompleted {
                session_id: session.id.clone(),
                archive_session_id: archive_session_id.clone(),
                compacted_count: pre_count.saturating_sub(session.messages.len()) as u64,
                pre_compaction_messages,
                post_compaction_messages,
                // The client shows an estimate of the rewritten history instead
                // of dropping to `0`; the next LLM call overwrites it with the
                // provider-measured number.
                context_tokens: Some(after),
            })
            .await;

        let _ = self
            .event_tx
            .send(AgentEvent::StatusUpdate {
                session_id: session.id.clone(),
                status: SessionStatus::Thinking,
            })
            .await;
        Ok(())
    }

    /// Project / auto-compact messages to fit model context budget.
    fn prepare_messages(
        &self,
        session: &mut Session,
        tools: &[ToolDef],
        system: &str,
    ) -> Vec<ChatMessage> {
        let policy = self
            .config
            .loop_control
            .as_ref()
            .map(CompactionPolicy::from_loop_control)
            .unwrap_or_default();
        let auto_compact = self
            .config
            .loop_control
            .as_ref()
            .map(|l| l.auto_compact)
            .unwrap_or(true);
        let keep_last = self
            .config
            .loop_control
            .as_ref()
            .map(|l| l.compact_keep_last as usize)
            .unwrap_or(8)
            .max(2);

        let configured_max = {
            let alias = session.get_model_alias();
            self.config
                .resolve_model(&alias)
                .and_then(|(m, _)| m.max_context_size)
                .unwrap_or(200_000)
        };
        let max_context = session
            .observed_max_context
            .map(|o| o.min(configured_max))
            .unwrap_or(configured_max);

        let opts = ProjectOptions::default();
        // contextMemory: drop vacuous noise + loop-event markers before project.
        let _ = crate::context_memory::fold_vacuous(&mut session.messages);
        let projected = crate::context_memory::fold_loop_events_owned(session.build_messages());
        let mut messages = project_owned(projected, &opts);
        let mut req = session
            .token_counter
            .request_size_for_compaction(system, tools, &messages);

        if policy.should_compact(max_context, req) {
            messages = project_strict(&session.build_messages(), &opts);
            req = session
                .token_counter
                .request_size_for_compaction(system, tools, &messages);
        }

        // Sync fallback if still over budget (e.g. LLM compact unavailable).
        if auto_compact
            && policy.should_compact(max_context, req)
            && session
                .last_compacted_tokens
                .map(|floor| req > floor)
                .unwrap_or(true)
        {
            let result = compact_full(
                &mut session.messages,
                keep_last,
                CompactionStrategy::KeepUsers,
            );
            session.transcript_rewrite_required = true;
            // See full compaction: keep file snapshots, drop stale indices.
            session.invalidate_undo_message_indices();
            // Same stale-measurement cleanup as the LLM compaction path.
            session.usage.clear_last_step();
            crate::dynamic_tools::sync_deferred_tool_ledgers(session);
            let after =
                session
                    .token_counter
                    .request_size(system, tools, &session.build_messages());
            // See full compaction: the client shows this estimate until the
            // next LLM call measures the rewritten history.
            session.usage.set_context_estimate(after);
            session.persist_usage();
            session.token_counter.clamp_measured_to(after);
            session.last_compacted_tokens = Some(after);
            tracing::info!(
                "Auto-compacted session {} (local digest): kept_users={} est_tokens={}->{}",
                session.id,
                result.kept_user_message_count,
                req,
                after
            );
            messages = project_owned(session.build_messages(), &opts);
        }

        messages
    }

    async fn auto_exit_plan_mode(
        &self,
        session: &mut Session,
        input: &serde_json::Value,
    ) -> ToolOutput {
        if !session.plan_mode {
            return ToolOutput::error(
                "ExitPlanMode can only be called while plan mode is active. Use EnterPlanMode (or /plan) first.",
            );
        }
        let plan = tokio::fs::read_to_string(&session.plan_file_path)
            .await
            .unwrap_or_default();
        if plan.trim().is_empty() {
            return ToolOutput::error(
                "No plan document found. Call WritePlan first, then call ExitPlanMode.",
            );
        }
        if let Err(error) = session.finalize_plan_filename(&plan) {
            return ToolOutput::error(error.to_string());
        }
        let path = session.plan_file_path.display().to_string();
        let _ = self
            .event_tx
            .send(AgentEvent::PlanFileUpdated {
                session_id: session.id.clone(),
                path: path.clone(),
                content: plan.clone(),
            })
            .await;
        let _ = input;
        if let Err(error) = session.set_plan_mode_persisted(false) {
            return ToolOutput::error(format!("Failed to persist plan mode: {error}"));
        }
        ToolOutput::success(format_auto_approved_plan(&plan, &path))
    }

    async fn review_exit_plan_mode(
        &self,
        session: &mut Session,
        session_id: &str,
        tc: &PendingToolCall,
    ) -> anyhow::Result<ToolOutput> {
        if !session.plan_mode {
            return Ok(ToolOutput::error(
                "ExitPlanMode can only be called while plan mode is active. Use EnterPlanMode (or /plan) first.",
            ));
        }
        let plan = tokio::fs::read_to_string(&session.plan_file_path)
            .await
            .unwrap_or_default();
        if plan.trim().is_empty() {
            return Ok(ToolOutput::error(
                "No plan document found. Call WritePlan first, then call ExitPlanMode.",
            ));
        }
        if let Err(error) = session.finalize_plan_filename(&plan) {
            return Ok(ToolOutput::error(error.to_string()));
        }
        let path = session.plan_file_path.display().to_string();

        let display = PlanReviewDisplay::from_tool_input(&tc.input, plan.clone(), path.clone());
        let _ = self
            .event_tx
            .send(AgentEvent::PlanFileUpdated {
                session_id: session_id.to_string(),
                path: path.clone(),
                content: plan,
            })
            .await;

        let approval_id = self.next_approval_id("ExitPlanMode", &tc.input);
        let request = kkagent_protocol::ApprovalRequest {
            approval_id: approval_id.clone(),
            session_id: session_id.to_string(),
            tool_call_id: tc.id.clone(),
            tool_name: "ExitPlanMode".into(),
            action: "Ready to build with this plan?".into(),
            tool_input_display: Some(display.to_display_json()),
            created_at: chrono::Utc::now(),
        };
        session.set_pending_plan_review(Some(request.clone()))?;
        let _ = self
            .event_tx
            .send(AgentEvent::ApprovalRequested {
                session_id: session_id.to_string(),
                request,
            })
            .await;
        let _ = self
            .event_tx
            .send(AgentEvent::StatusUpdate {
                session_id: session_id.to_string(),
                status: SessionStatus::WaitingApproval,
            })
            .await;

        let approval_timeout =
            kkagent_config::approval_timeout_secs(self.config.background.as_ref());
        let response =
            match wait_within(approval_timeout, session.wait_approval(&approval_id)).await {
                Ok(response) => response,
                Err(_) => kkagent_protocol::ApprovalResponse {
                    approval_id: approval_id.clone(),
                    decision: kkagent_protocol::ApprovalDecision::Rejected,
                    scope: None,
                    feedback: Some(format!(
                        "approval timed out after {} seconds",
                        approval_timeout.unwrap_or_default()
                    )),
                    selected_label: Some(crate::plan_review::LABEL_REVISE.into()),
                },
            };
        let _ = self
            .event_tx
            .send(AgentEvent::StatusUpdate {
                session_id: session_id.to_string(),
                status: SessionStatus::Thinking,
            })
            .await;

        session.set_pending_plan_review(None)?;

        if response.decision == kkagent_protocol::ApprovalDecision::Cancelled {
            return Ok(ToolOutput::success(
                "Plan approval dismissed. Plan mode remains active.",
            ));
        }

        let (output, exit) = resolve_exit_plan_approval(&response, &display);
        if exit {
            session.set_plan_mode_persisted(false)?;
        }
        Ok(output)
    }

    async fn execute_tool(
        &self,
        session: &mut Session,
        name: &str,
        input: &serde_json::Value,
        active_model_alias: &str,
    ) -> ToolOutput {
        if !self.tools.permits(name) {
            return ToolOutput::error(tool_not_permitted_message(name));
        }
        if name == "AskUserQuestion" {
            // Schema-checked like every other tool. The interceptor below
            // short-circuits before `execute_tool_parallel`, so without this a
            // malformed call only produced a bare "Missing 'question'" with no
            // hint about which field was wrong.
            let input = match self.tools.get(name) {
                Some(tool) => {
                    let input = tool.normalize_input(input.clone());
                    if let Err(e) = kkagent_tools::args_validator::validate_against_schema(
                        &tool.parameters_schema(),
                        &input,
                    ) {
                        return ToolOutput::error(e.message);
                    }
                    input
                }
                None => input.clone(),
            };
            return self.run_ask_user_question(session, &input).await;
        }
        if name == "Write" || name == "Edit" {
            if let Some(path_str) = input.get("path").and_then(|v| v.as_str()) {
                let path = if std::path::Path::new(path_str).is_absolute() {
                    std::path::PathBuf::from(path_str)
                } else {
                    session.working_dir.join(path_str)
                };
                session.record_pre_change(path).await;
            }
        }
        execute_tool_parallel(ParallelToolRequest {
            tools: Arc::clone(&self.tools),
            hooks: self.hooks.clone(),
            working_dir: session.working_dir.clone(),
            session_id: session.id.clone(),
            turn_id: format!("{}:{}", session.id, session.messages.len()),
            image: self.config.image.clone(),
            name: name.to_string(),
            input: input.clone(),
            tool_call_id: None,
            interrupted: session.interrupted.clone(),
            plan_file_path: session.plan_file_path.clone(),
            tools_config: {
                let mut tools_config = self.config.tools.clone();
                // `/add-dir` grants are session state, not config.
                merge_session_extra_dirs(&mut tools_config, &session.extra_dirs());
                tools_config.model_profile = self
                    .config
                    .model_profile_for(active_model_alias)
                    .cloned()
                    .map(Arc::new);
                tools_config
            },
            model_alias: Some(active_model_alias.to_string()),
            steer_signal: Some(session.steer_mailbox.signal()),
        })
        .await
    }

    /// The session's model alias, falling back to the configured default.
    fn effective_model_alias(&self, session: &Session) -> String {
        let alias = session.get_model_alias();
        if alias.is_empty() {
            self.config
                .default_model_alias()
                .unwrap_or("default")
                .to_string()
        } else {
            alias
        }
    }

    async fn run_ask_user_question(
        &self,
        session: &mut Session,
        input: &serde_json::Value,
    ) -> ToolOutput {
        let question_text = input
            .get("question")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        if question_text.is_empty() {
            return ToolOutput::error("Missing 'question'");
        }

        let options: Vec<kkagent_protocol::QuestionOption> = input
            .get("options")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|o| {
                        Some(kkagent_protocol::QuestionOption {
                            id: o.get("id")?.as_str()?.to_string(),
                            label: o.get("label")?.as_str()?.to_string(),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();

        let allow_multiple = input
            .get("allow_multiple")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let allow_free_text = input
            .get("allow_free_text")
            .and_then(|v| v.as_bool())
            .unwrap_or(options.is_empty());
        let question_id = uuid::Uuid::new_v4().to_string();
        let session_id = session.id.clone();

        let _ = self
            .event_tx
            .send(AgentEvent::QuestionAsked {
                session_id: session_id.clone(),
                question: kkagent_protocol::QuestionPayload {
                    question_id: question_id.clone(),
                    text: question_text.to_string(),
                    options: options.clone(),
                    allow_free_text,
                    allow_multiple,
                },
            })
            .await;
        let _ = self
            .event_tx
            .send(AgentEvent::StatusUpdate {
                session_id: session_id.clone(),
                status: SessionStatus::WaitingQuestion,
            })
            .await;

        let response = session.wait_question(&question_id).await;
        if response.cancelled || session.is_interrupted() {
            return ToolOutput::error("Question was cancelled");
        }

        let mut parts = Vec::new();
        if !response.selected_option_ids.is_empty() {
            let labels: Vec<String> = response
                .selected_option_ids
                .iter()
                .map(|id| {
                    options
                        .iter()
                        .find(|o| &o.id == id)
                        .map(|o| o.label.clone())
                        .unwrap_or_else(|| id.clone())
                })
                .collect();
            if allow_multiple {
                parts.push(format!("Selected: {}", labels.join(", ")));
            } else {
                parts.push(format!(
                    "Selected: {}",
                    labels.first().cloned().unwrap_or_default()
                ));
            }
        }
        if let Some(text) = response.free_text.filter(|t| !t.trim().is_empty()) {
            parts.push(format!("Answer: {}", text));
        }
        if parts.is_empty() {
            return ToolOutput::error("No answer provided");
        }
        ToolOutput::success(parts.join("\n"))
    }
}

fn is_request_too_large(error: &str) -> bool {
    let error = error.to_ascii_lowercase();
    error.contains("http 413")
        || error.contains("payload too large")
        || error.contains("request too large")
        || error.contains("request_too_large")
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ToolCallRollback {
    tool_call_id: String,
    removed_blocks: usize,
    provider_error: String,
}

fn request_follows_tool_result(messages: &[ChatMessage]) -> bool {
    messages
        .iter()
        .rev()
        .take_while(|message| message.role == "user")
        .flat_map(|message| &message.content)
        .any(|content| matches!(content, ChatContent::ToolResult { .. }))
}

fn is_tool_call_arguments_object_error(error: &str) -> bool {
    let lower = error.to_ascii_lowercase();
    lower.contains("assistant tool call")
        && lower.contains(".arguments must be a json object")
        && (lower.contains("status_code=400")
            || lower.contains("http 400")
            || lower.contains("400 bad request"))
}

fn rejected_tool_call_id(error: &str) -> Option<String> {
    const PREFIX: &str = "assistant tool call ";
    const SUFFIX: &str = ".arguments must be a json object";
    let lower = error.to_ascii_lowercase();
    let start = lower.find(PREFIX)? + PREFIX.len();
    let end = lower[start..].find(SUFFIX)? + start;
    let id = error[start..end]
        .trim()
        .trim_matches(|ch| matches!(ch, '\'' | '"' | '`'));
    (!id.is_empty()).then(|| id.to_string())
}

fn rollback_rejected_tool_call(
    messages: &mut Vec<ChatMessage>,
    projected_messages: &[ChatMessage],
    error: &str,
) -> Option<ToolCallRollback> {
    let requested_id = rejected_tool_call_id(error);
    let exact_exists = requested_id.as_deref().is_some_and(|id| {
        projected_messages.iter().any(|message| {
            message.content.iter().any(
                |part| matches!(part, ChatContent::ToolUse { id: candidate, .. } if candidate == id),
            )
        })
    });
    let tool_call_id = if exact_exists {
        requested_id?
    } else {
        projected_messages
            .iter()
            .rev()
            .find_map(|message| {
                message.content.iter().rev().find_map(|part| match part {
                    ChatContent::ToolUse { id, input, .. } if !input.is_object() => {
                        Some(id.clone())
                    }
                    _ => None,
                })
            })
            .or_else(|| latest_tool_call_id(projected_messages))?
    };

    let rollback_index = messages.iter().rposition(|message| {
        message
            .content
            .iter()
            .any(|part| matches!(part, ChatContent::ToolUse { id, .. } if id == &tool_call_id))
    })?;
    let removed_blocks = messages[rollback_index..]
        .iter()
        .map(|message| message.content.len())
        .sum();
    messages.truncate(rollback_index);
    (removed_blocks > 0).then(|| ToolCallRollback {
        tool_call_id,
        removed_blocks,
        provider_error: String::new(),
    })
}

fn latest_tool_call_id(messages: &[ChatMessage]) -> Option<String> {
    messages.iter().rev().find_map(|message| {
        message.content.iter().rev().find_map(|part| match part {
            ChatContent::ToolUse { id, .. } => Some(id.clone()),
            _ => None,
        })
    })
}

fn truncate_chars_for_event(value: &str, max_chars: usize) -> String {
    let mut chars = value.chars();
    let truncated: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{truncated}…")
    } else {
        truncated
    }
}

#[derive(Debug, Clone)]
struct PendingToolCall {
    id: String,
    name: String,
    input: serde_json::Value,
    input_error: Option<String>,
}

fn parse_tool_arguments(input: &str) -> (serde_json::Value, Option<String>) {
    if input.trim().is_empty() {
        return (serde_json::json!({}), None);
    }
    match serde_json::from_str::<serde_json::Value>(input) {
        Ok(value) if value.is_object() => (value, None),
        Ok(_) => (
            serde_json::Value::Null,
            Some("expected a JSON object".to_string()),
        ),
        Err(error) => (serde_json::Value::Null, Some(error.to_string())),
    }
}

async fn read_plan_file_if_matched(session: &Session, input: &serde_json::Value) -> Option<String> {
    let path_str = input.get("path").and_then(|v| v.as_str())?;
    let candidate = if std::path::Path::new(path_str).is_absolute() {
        std::path::PathBuf::from(path_str)
    } else {
        session.working_dir.join(path_str)
    };
    let plan = &session.plan_file_path;
    let same = match (
        tokio::fs::canonicalize(&candidate).await,
        tokio::fs::canonicalize(plan).await,
    ) {
        (Ok(a), Ok(b)) => a == b,
        _ => normalize_path_lex(&candidate) == normalize_path_lex(plan),
    };
    if !same {
        return None;
    }
    if let Ok(content) = tokio::fs::read_to_string(plan).await {
        return Some(content);
    }
    // File may be briefly unavailable — fall back to Write payload.
    input
        .get("contents")
        .or_else(|| input.get("content"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
}

fn normalize_path_lex(p: &std::path::Path) -> std::path::PathBuf {
    let mut out = std::path::PathBuf::new();
    for c in p.components() {
        match c {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn todo_items_from_output(output: &ToolOutput) -> Option<Vec<kkagent_protocol::TodoItemEvent>> {
    let data = output.data.as_ref()?;
    let arr = data.get("items")?.as_array()?;
    let items = arr
        .iter()
        .filter_map(|v| {
            Some(kkagent_protocol::TodoItemEvent {
                id: v.get("id")?.as_str()?.to_string(),
                content: v.get("content")?.as_str()?.to_string(),
                status: v.get("status")?.as_str()?.to_string(),
            })
        })
        .collect();
    Some(items)
}

fn skill_activated_from_output(session_id: &str, output: &ToolOutput) -> Option<AgentEvent> {
    let data = output.data.as_ref()?;
    if data.get("kind").and_then(|v| v.as_str()) != Some("skill_activation") {
        return None;
    }
    let skill_name = data.get("skill_name")?.as_str()?.to_string();
    let skill_args = data
        .get("skill_args")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let trigger = data
        .get("trigger")
        .and_then(|v| v.as_str())
        .unwrap_or("model-tool")
        .to_string();
    Some(AgentEvent::SkillActivated {
        session_id: session_id.to_string(),
        activation_id: uuid::Uuid::new_v4().to_string(),
        skill_name,
        skill_args,
        trigger,
    })
}

fn tool_allowed(session: &Session, name: &str) -> bool {
    if session
        .services
        .tool_policy_gate
        .session_policy
        .is_disabled(name)
    {
        return false;
    }
    // WritePlan / ExitPlanMode stay visible in every mode. Toggling them
    // with plan mode rewrites the serialized tools[] prefix (and the OpenAI
    // prompt_cache_key hashed from it), busting the provider prompt cache
    // for the whole conversation for ~590 tokens of schema savings.
    // Misuse outside plan mode is handled at execution time: permission.rs
    // `plan_mode_guard`, plan.rs `plan_file_path` check, and the explicit
    // not-in-plan-mode errors in auto/review_exit_plan_mode.
    // Note: session tool_policy changes below rewrite the tools[] prefix
    // the same way — treat mid-session policy changes as cache-busting.
    if !session.tool_policy.is_active(name) {
        // Always keep disclosure / interaction primitives available.
        if !matches!(
            name,
            "SelectTools"
                | "AskUserQuestion"
                | "TodoList"
                | "ExitPlanMode"
                | "EnterPlanMode"
                | "WritePlan"
        ) {
            return false;
        }
    }
    true
}

/// Thinking request for one model step.
///
/// Enablement: global `[thinking].enabled`, the model's
/// `capabilities = ["thinking"]`, a per-model `default_effort` (configuring one
/// implies reasoning should be requested), or `adaptive_thinking = true` written
/// on the model (adaptive thinking is something you turn on, so it asks for
/// thinking by itself). The provider default (adaptive thinking on for
/// `anthropic` providers) and the legacy `experimental_adaptive_thinking` only
/// shape the request: they do not turn thinking on.
///
/// Effort resolution, highest first: the session override chosen with
/// `/effort` (`session.thinking_override`), the per-model `default_effort`,
/// then the global `[thinking].effort` as a fallback for models that declare
/// no effort of their own. A session override with `enabled = false` turns
/// thinking off for the session. The value is forwarded as OpenAI Responses
/// `reasoning.effort`, Chat Completions `reasoning_effort`, and Anthropic
/// adaptive `output_config.effort`. With nothing configured it stays `None`
/// and each protocol applies its own default (Responses derives it from
/// `budget_tokens`); adaptive thinking always carries one, `high` by default.
///
/// `budget_tokens` only feeds the budget-based protocols (OpenAI Responses'
/// derived effort, Anthropic's `thinking.type = "enabled"`, which a model
/// gets with `adaptive_thinking = false`). With `adaptive` set the Anthropic
/// request does not send it at all.
fn resolve_thinking_params(
    session_override: Option<&kkagent_config::ThinkingConfig>,
    thinking_config: Option<&kkagent_config::ThinkingConfig>,
    model_config: &kkagent_config::ModelConfig,
    provider_type: &str,
    model_supports_thinking: bool,
) -> Option<ThinkingParams> {
    // `/effort off` for this session: no thinking at all, whatever the model
    // or the global config would otherwise ask for.
    if session_override.is_some_and(|t| !t.enabled) {
        return None;
    }
    let effort = session_override
        .and_then(|t| t.effort.clone())
        .or_else(|| model_config.default_effort.clone())
        .or_else(|| thinking_config.and_then(|t| t.effort.clone()));
    let requested = session_override.is_some_and(|t| t.enabled)
        || thinking_config.is_some_and(|t| t.enabled)
        || model_supports_thinking
        || effort.is_some()
        || model_config.adaptive_thinking_requested();
    if !requested {
        return None;
    }
    let adaptive = model_config.adaptive_thinking_enabled(provider_type);
    let effort = if adaptive {
        Some(effort.unwrap_or_else(|| "high".into()))
    } else {
        effort
    };
    Some(ThinkingParams {
        budget_tokens: 10000,
        adaptive,
        effort,
    })
}

/// The thinking effort that will actually be asked of a model on its next
/// step, as a short display label: the level (`"high"`, `"max"`, …), `"on"`
/// when thinking is requested without an explicit level, or `None` when
/// thinking is off for this session/model.
///
/// Resolves exactly like [`resolve_thinking_params`] (session override > model
/// `default_effort` > global `[thinking].effort` > the adaptive default), so a UI
/// indicator cannot disagree with what the agent loop sends. With no resolvable
/// model alias only the session override and the global `[thinking]` section can
/// speak for it.
///
/// An `acp:<plugin>.<agent>` alias is an external agent that runs the whole
/// session itself: kkagent's thinking settings never reach it, and the level it
/// reports comes back through the ACP backend instead.
pub fn effective_thinking_effort_label(
    session_override: Option<&kkagent_config::ThinkingConfig>,
    config: &AppConfig,
    model_alias: Option<&str>,
) -> Option<String> {
    if model_alias.is_some_and(kkagent_config::has_acp_alias_prefix) {
        return None;
    }
    if let Some((model_config, provider_config)) =
        model_alias.and_then(|alias| config.resolve_model(alias))
    {
        let capability = ModelCapability::from_model(model_config);
        return resolve_thinking_params(
            session_override,
            config.thinking.as_ref(),
            model_config,
            provider_config.provider_type.as_str(),
            capability.thinking,
        )
        .map(|params| params.effort.unwrap_or_else(|| "on".into()));
    }
    if session_override.is_some_and(|t| !t.enabled) {
        return None;
    }
    let thinking = session_override.or(config.thinking.as_ref())?;
    thinking
        .enabled
        .then(|| thinking.effort.clone().unwrap_or_else(|| "on".into()))
}

#[cfg(test)]
mod thinking_tests {
    use super::resolve_thinking_params;
    use kkagent_config::{ModelConfig, ThinkingConfig};
    use serde_json::json;

    fn model(extra: serde_json::Value) -> ModelConfig {
        let mut value = json!({"provider": "p", "model": "claude"});
        value
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        serde_json::from_value(value).unwrap()
    }

    fn global(enabled: bool, effort: Option<&str>) -> ThinkingConfig {
        ThinkingConfig {
            enabled,
            effort: effort.map(str::to_string),
            keep: None,
        }
    }

    /// Resolve with no session override (the pre-`/effort`-RPC shape).
    fn resolve(
        thinking_config: Option<&ThinkingConfig>,
        model_config: &ModelConfig,
        provider_type: &str,
        model_supports_thinking: bool,
    ) -> Option<super::ThinkingParams> {
        resolve_thinking_params(
            None,
            thinking_config,
            model_config,
            provider_type,
            model_supports_thinking,
        )
    }

    #[test]
    fn nothing_configured_means_no_thinking_even_on_anthropic() {
        for provider in ["anthropic", "openai"] {
            assert!(resolve(None, &model(json!({})), provider, false).is_none());
            assert!(resolve(
                Some(&global(false, None)),
                &model(json!({})),
                provider,
                false
            )
            .is_none());
        }
    }

    #[test]
    fn anthropic_providers_use_adaptive_thinking_by_default() {
        let params = resolve(
            Some(&global(true, None)),
            &model(json!({})),
            "anthropic",
            false,
        )
        .unwrap();
        assert!(params.adaptive);
        assert_eq!(params.effort.as_deref(), Some("high"));

        // A thinking-capable model gets it without any global switch.
        let by_capability = resolve(None, &model(json!({})), "anthropic", true).unwrap();
        assert!(by_capability.adaptive);
    }

    #[test]
    fn adaptive_thinking_false_keeps_the_budget_request() {
        let params = resolve(
            Some(&global(true, None)),
            &model(json!({"adaptive_thinking": false})),
            "anthropic",
            false,
        )
        .unwrap();
        assert!(!params.adaptive);
        assert_eq!(params.budget_tokens, 10000);
        assert_eq!(params.effort, None);
    }

    #[test]
    fn other_protocols_are_unchanged_by_the_default() {
        let params = resolve(
            Some(&global(true, Some("medium"))),
            &model(json!({})),
            "openai",
            false,
        )
        .unwrap();
        assert!(!params.adaptive);
        assert_eq!(params.effort.as_deref(), Some("medium"));
    }

    #[test]
    fn explicit_true_turns_thinking_on_by_itself_with_a_default_effort() {
        for provider in ["anthropic", "openai"] {
            let params = resolve(
                None,
                &model(json!({"adaptive_thinking": true})),
                provider,
                false,
            )
            .unwrap();
            assert!(params.adaptive, "{provider}");
            assert_eq!(params.effort.as_deref(), Some("high"));
        }
    }

    #[test]
    fn adaptive_thinking_follows_the_configured_effort() {
        let by_model = resolve(
            None,
            &model(json!({"default_effort": "medium"})),
            "anthropic",
            false,
        )
        .unwrap();
        assert_eq!(by_model.effort.as_deref(), Some("medium"));

        // The model's own default effort wins over the global fallback: a
        // global `[thinking].effort` must not silently override what a model
        // declares for itself.
        let by_global = resolve(
            Some(&global(true, Some("max"))),
            &model(json!({"default_effort": "medium"})),
            "anthropic",
            false,
        )
        .unwrap();
        assert_eq!(by_global.effort.as_deref(), Some("medium"));

        // A model without a default still inherits the global fallback.
        let fallback = resolve(
            Some(&global(true, Some("max"))),
            &model(json!({})),
            "anthropic",
            false,
        )
        .unwrap();
        assert_eq!(fallback.effort.as_deref(), Some("max"));
    }

    #[test]
    fn a_session_override_beats_the_model_and_the_global_fallback() {
        let session = global(true, Some("low"));
        // The `/effort` choice wins over both the model default and the global
        // setting, so a mid-session change reaches the request.
        let params = resolve_thinking_params(
            Some(&session),
            Some(&global(true, Some("max"))),
            &model(json!({"default_effort": "medium"})),
            "anthropic",
            false,
        )
        .unwrap();
        assert_eq!(params.effort.as_deref(), Some("low"));

        // An override without an effort does not erase the model's own default.
        let bare = global(true, None);
        let params = resolve_thinking_params(
            Some(&bare),
            Some(&global(true, Some("max"))),
            &model(json!({"default_effort": "medium"})),
            "anthropic",
            false,
        )
        .unwrap();
        assert_eq!(params.effort.as_deref(), Some("medium"));

        // A model with no effort still picks the override up on a non-adaptive
        // protocol.
        let params = resolve_thinking_params(
            Some(&global(true, Some("xhigh"))),
            None,
            &model(json!({})),
            "openai",
            false,
        )
        .unwrap();
        assert_eq!(params.effort.as_deref(), Some("xhigh"));
    }

    #[test]
    fn a_session_override_can_turn_thinking_off() {
        // `/effort off`: no thinking block at all, even for a thinking-capable
        // model on an anthropic provider.
        let off = global(false, Some("high"));
        assert!(resolve_thinking_params(
            Some(&off),
            Some(&global(true, Some("high"))),
            &model(json!({"default_effort": "max"})),
            "anthropic",
            true,
        )
        .is_none());
    }

    #[test]
    fn the_legacy_key_shapes_the_request_but_does_not_turn_thinking_on() {
        let legacy = model(json!({"experimental_adaptive_thinking": true}));
        assert!(resolve(None, &legacy, "openai", false).is_none());

        let params = resolve(Some(&global(true, None)), &legacy, "openai", false).unwrap();
        assert!(params.adaptive);
        assert_eq!(params.effort.as_deref(), Some("high"));
    }

    /// The label a UI shows must match what the request would carry, whichever
    /// layer produced the level — and it must not invent one for an external
    /// ACP agent that kkagent's thinking settings never reach.
    #[test]
    fn the_displayed_effort_follows_the_same_resolution_as_the_request() {
        use super::effective_thinking_effort_label;
        use kkagent_config::{AppConfig, ProviderConfig};

        let config = |thinking: Option<ThinkingConfig>, default_effort: Option<&str>| {
            let mut config = AppConfig {
                thinking,
                ..AppConfig::default()
            };
            config.providers.insert(
                "p".into(),
                ProviderConfig {
                    provider_type: "anthropic".into(),
                    ..serde_json::from_value(json!({"type": "anthropic"})).unwrap()
                },
            );
            let mut m = model(json!({}));
            m.default_effort = default_effort.map(str::to_string);
            config.models.insert("m".into(), m);
            config
        };

        // Model default wins over the global fallback, exactly like the request.
        let by_model = config(Some(global(true, Some("max"))), Some("medium"));
        assert_eq!(
            effective_thinking_effort_label(None, &by_model, Some("m")).as_deref(),
            Some("medium")
        );
        // No model default → the global `[thinking].effort` speaks.
        let by_global = config(Some(global(true, Some("max"))), None);
        assert_eq!(
            effective_thinking_effort_label(None, &by_global, Some("m")).as_deref(),
            Some("max")
        );
        // The session `/effort` override beats both.
        assert_eq!(
            effective_thinking_effort_label(Some(&global(true, Some("low"))), &by_model, Some("m"))
                .as_deref(),
            Some("low")
        );
        // `/effort off` reports nothing at all.
        assert_eq!(
            effective_thinking_effort_label(Some(&global(false, None)), &by_model, Some("m")),
            None
        );
        // Nothing configured: thinking is not requested, so there is no level.
        let quiet = config(None, None);
        assert_eq!(
            effective_thinking_effort_label(None, &quiet, Some("m")),
            None
        );
        // An external ACP agent owns its own thinking: kkagent's settings do
        // not describe it, so the label must not guess.
        assert_eq!(
            effective_thinking_effort_label(
                Some(&global(true, Some("max"))),
                &by_model,
                Some("acp:kk-cursor-agent.cursor")
            ),
            None
        );
    }
}

/// OpenAI prompt cache key derived from model + system + serialized tools.
///
/// The tools hash is intentional: tool visibility must stay stable for the
/// whole session (see `tool_allowed`), because any mid-session tools[]
/// change both breaks the byte-for-byte prefix match and rotates this key
/// onto a different cache shard. `prompt_cache_key` is shared by all
/// sessions of the same account — heavy parallel traffic through one
/// proxy account can evict entries independently of prefix stability.
fn openai_prompt_cache_key(
    provider: &kkagent_config::ProviderConfig,
    capability: &ModelCapability,
    model: &str,
    system: &str,
    tools: &[ToolDef],
) -> Option<String> {
    let openai_wire = matches!(
        provider.provider_type.as_str(),
        "openai"
            | "openai-chat"
            | "openai-legacy"
            | "openai-responses"
            | "openai_responses"
            | "responses"
    );
    if !openai_wire {
        return None;
    }
    let official_endpoint = provider.base_url.as_deref().is_none_or(|base| {
        base.strip_prefix("https://")
            .or_else(|| base.strip_prefix("http://"))
            .unwrap_or(base)
            .split('/')
            .next()
            .is_some_and(|host| host.eq_ignore_ascii_case("api.openai.com"))
    });
    if !official_endpoint && !capability.supports("prompt_cache_key") {
        return None;
    }

    let serialized_tools = serde_json::to_string(tools).unwrap_or_default();
    let material = format!("{model}\0{system}\0{serialized_tools}");
    let digest = crate::workspace_registry::sha256_hex(material.as_bytes());
    Some(format!("kkagent:{}", &digest[..32]))
}

/// Merge a session's `/add-dir` grants into the tool policy of one tool call.
///
/// `tools.additional_dirs` is config; the grants are session state, so they
/// must be applied per call (the config copy is shared by every session on
/// this server). Deduped: a root already configured is not repeated.
pub fn merge_session_extra_dirs(tools_config: &mut kkagent_config::ToolsConfig, extra: &[PathBuf]) {
    for dir in extra {
        if !tools_config.additional_dirs.contains(dir) {
            tools_config.additional_dirs.push(dir.clone());
        }
    }
}

struct ParallelToolRequest {
    tools: Arc<ToolRegistry>,
    hooks: Option<Arc<kkagent_mcp::HookManager>>,
    working_dir: std::path::PathBuf,
    session_id: String,
    turn_id: String,
    image: kkagent_config::ImageConfig,
    name: String,
    input: serde_json::Value,
    tool_call_id: Option<String>,
    interrupted: Arc<std::sync::atomic::AtomicBool>,
    plan_file_path: std::path::PathBuf,
    tools_config: kkagent_config::ToolsConfig,
    model_alias: Option<String>,
    steer_signal: Option<kkagent_tools::SteerSignal>,
}

/// Error text returned to the model when a call targets a tool outside the
/// session's strict allowlist.
fn tool_not_permitted_message(name: &str) -> String {
    format!("Tool `{name}` is not permitted by this session's role (tool allowlist).")
}

async fn execute_tool_parallel(request: ParallelToolRequest) -> ToolOutput {
    // Final gate at the single execution choke point, before any hook runs:
    // whatever path led here, a tool outside the allowlist never executes.
    if !request.tools.permits(&request.name) {
        return ToolOutput::error(tool_not_permitted_message(&request.name));
    }
    let ParallelToolRequest {
        tools,
        hooks,
        working_dir,
        session_id,
        turn_id,
        image,
        name,
        input,
        tool_call_id,
        interrupted,
        plan_file_path,
        tools_config,
        model_alias,
        steer_signal,
    } = request;

    let mut input = input;
    if let Some(hooks) = &hooks {
        match hooks
            .fire_with_control(
                kkagent_mcp::hooks::HookEvent::PreToolCall,
                &serde_json::json!({
                    "tool": name,
                    "input": input,
                    "session_id": session_id,
                    "workspace": working_dir,
                }),
            )
            .await
        {
            Ok(outcome) if outcome.block => {
                return ToolOutput::error(
                    outcome
                        .reason
                        .unwrap_or_else(|| "Blocked by PreToolCall hook".into()),
                );
            }
            Ok(outcome) => {
                if let Some(rw) = outcome.rewrite {
                    if let Some(new_input) = rw.get("input") {
                        input = new_input.clone();
                    }
                }
            }
            Err(e) => tracing::warn!("PreToolCall hook error: {e}"),
        }
    }

    let tool = match tools.get(&name) {
        Some(t) => t,
        None => return ToolOutput::error(format!("Unknown tool: {}", name)),
    };

    if let Some(profile) = &tools_config.model_profile {
        profile.apply_defaults(&name, &tool.parameters_schema(), &mut input);
    }
    let input = tool.normalize_input(input);
    if let Err(e) =
        kkagent_tools::args_validator::validate_against_schema(&tool.parameters_schema(), &input)
    {
        return ToolOutput::error(e.message);
    }

    // Host review, last: it sees the call exactly as it would run (after
    // hooks rewrote the input and defaults were applied), and a refusal here
    // is final whatever permission mode let the call this far.
    if let Some(gate) = tools.gate() {
        let read_only = tool.read_only();
        if gate.reviews(&name, read_only) {
            let review = kkagent_protocol::ToolCallReview {
                session_id: session_id.clone(),
                tool_call_id: tool_call_id.clone().unwrap_or_default(),
                name: name.clone(),
                input: input.clone(),
                cwd: working_dir.display().to_string(),
                read_only,
                interrupted: Some(interrupted.clone()),
            };
            if let kkagent_protocol::GateVerdict::Deny(reason) = gate.review(&review).await {
                return ToolOutput::error(reason);
            }
        }
    }

    let ctx = ToolContext {
        working_dir,
        session_id,
        turn_id,
        plan_file_path: Some(plan_file_path),
        image,
        tool_call_id,
        interrupted: Some(interrupted),
        tools_config,
        model_alias,
        steer_signal,
    };

    match tool.execute(input, &ctx).await {
        Ok(output) => output,
        Err(e) => ToolOutput::error(format!("Tool execution error: {}", e)),
    }
}

fn truncate_tool_output(
    store: Option<&ToolResultStore>,
    session: &Session,
    tool_name: &str,
    tool_call_id: &str,
    mut output: ToolOutput,
) -> ToolOutput {
    if output.content.chars().count() <= TOOL_RESULT_MAX_CHARS {
        return output;
    }
    let full_chars = output.content.chars().count();
    let full_bytes = output.content.len();
    let preview: String = output
        .content
        .chars()
        .take(TOOL_RESULT_PREVIEW_CHARS)
        .collect();
    let store = match store {
        Some(store) => store,
        None => {
            output.content = format!(
                "{preview}\n\n… tool result truncated ({tool_name}, {full_chars} chars). The full output could not be saved: transcript store unavailable"
            );
            return output;
        }
    };
    output.content = match store.persist(session, tool_name, tool_call_id, &output.content) {
        Ok(record) => format!(
            "{preview}\n\n… tool result truncated. Full output saved to disk.\ntool_name: {tool_name}\ntool_call_id: {tool_call_id}\noutput_size_chars: {full_chars}\noutput_size_bytes: {full_bytes}\noutput_path: {path}\nnext_step: use the Read tool on output_path to inspect the full result if needed.",
            path = record.file_path.display()
        ),
        Err(error) => format!(
            "{preview}\n\n… tool result truncated ({tool_name}, {full_chars} chars). The full output could not be saved: {error}"
        ),
    };
    output
}

fn session_has_goal_reminder(session: &Session) -> bool {
    session.messages.iter().rev().take(6).any(|m| {
        m.content.iter().any(|c| match c {
            ChatContent::Text { text } => {
                text.contains("Active goal:") || text.contains("<untrusted_objective>")
            }
            _ => false,
        })
    })
}

fn retry_delay(
    attempt: u32,
    server_retry_after: Option<Duration>,
    rate_limited: bool,
    rate_limit_base: Duration,
    retry_base: Duration,
) -> Duration {
    server_retry_after.unwrap_or_else(|| {
        let exponent = attempt.saturating_sub(1).min(5);
        let base = if rate_limited {
            rate_limit_base
        } else {
            retry_base
        };
        base.saturating_mul(1_u32 << exponent)
    })
}

async fn wait_for_llm_retry(
    event_tx: &mpsc::Sender<AgentEvent>,
    session: &Session,
    session_id: &str,
    retry_number: u32,
    reason: String,
    delay: Duration,
) -> bool {
    let deadline = tokio::time::Instant::now() + delay;
    let mut displayed_seconds = duration_ceil_seconds(delay);
    send_llm_retry_notice(
        event_tx,
        session_id,
        retry_number,
        reason.clone(),
        delay,
        delay,
        true,
    )
    .await;

    while tokio::time::Instant::now() < deadline {
        if session.is_interrupted() {
            return false;
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        tokio::time::sleep(remaining.min(Duration::from_millis(100))).await;
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let remaining_seconds = duration_ceil_seconds(remaining);
        if remaining_seconds != displayed_seconds {
            displayed_seconds = remaining_seconds;
            send_llm_retry_notice(
                event_tx,
                session_id,
                retry_number,
                reason.clone(),
                delay,
                remaining,
                false,
            )
            .await;
        }
    }
    !session.is_interrupted()
}

async fn send_llm_retry_notice(
    event_tx: &mpsc::Sender<AgentEvent>,
    session_id: &str,
    retry_number: u32,
    reason: String,
    delay: Duration,
    remaining: Duration,
    initial: bool,
) {
    let _ = event_tx
        .send(AgentEvent::LlmRetry {
            session_id: session_id.to_string(),
            retry_number,
            reason,
            wait_seconds: duration_ceil_seconds(delay),
            remaining_seconds: duration_ceil_seconds(remaining),
            initial,
        })
        .await;
}

fn duration_ceil_seconds(duration: Duration) -> u64 {
    let milliseconds = duration.as_millis();
    u64::try_from(milliseconds.saturating_add(999) / 1_000).unwrap_or(u64::MAX)
}

/// True while the session's model is an `acp:` alias (turns run on an
/// external ACP agent).
fn acp_backed_session(session: &Session) -> bool {
    kkagent_config::acp_agent_id(&session.get_model_alias()).is_some()
}

/// `(path, content_hash)` for every file a successful `Read` call returned:
/// the single-file form reports one hash in `data`, the batch form (`files`)
/// one per entry in `data.files`.
fn read_content_hashes(
    input: Option<&serde_json::Value>,
    output: &ToolOutput,
) -> Vec<(String, String)> {
    let Some(data) = output.data.as_ref() else {
        return Vec::new();
    };
    if let Some(files) = data.get("files").and_then(|v| v.as_array()) {
        return files
            .iter()
            .filter_map(|entry| {
                Some((
                    entry.get("path")?.as_str()?.to_string(),
                    entry.get("content_hash")?.as_str()?.to_string(),
                ))
            })
            .collect();
    }
    let path = data
        .get("path")
        .or_else(|| input.and_then(|v| v.get("path")))
        .and_then(|v| v.as_str());
    let hash = data.get("content_hash").and_then(|v| v.as_str());
    match (path, hash) {
        (Some(path), Some(hash)) => vec![(path.to_string(), hash.to_string())],
        _ => Vec::new(),
    }
}

fn describe_tool_action(name: &str, input: &serde_json::Value) -> String {
    match name {
        "Read" | "Write" | "Edit" => {
            let path = input.get("path").and_then(|v| v.as_str()).unwrap_or("?");
            format!("{}  {}", name, path)
        }
        "Bash" => {
            let cmd = input.get("command").and_then(|v| v.as_str()).unwrap_or("?");
            let short: String = cmd.chars().take(120).collect();
            format!("Bash  {}", short)
        }
        "Grep" => {
            let pat = input.get("pattern").and_then(|v| v.as_str()).unwrap_or("?");
            format!("Grep  {}", pat)
        }
        "Glob" => {
            let pat = input.get("pattern").and_then(|v| v.as_str()).unwrap_or("?");
            format!("Glob  {}", pat)
        }
        "Skill" => {
            let skill = input
                .get("name")
                .or_else(|| input.get("skill"))
                .and_then(|v| v.as_str())
                .unwrap_or("?");
            let args = input.get("args").and_then(|v| v.as_str()).unwrap_or("");
            if args.is_empty() {
                format!("invoke skill {skill}")
            } else {
                let short: String = args.chars().take(80).collect();
                format!("invoke skill {skill} ({short})")
            }
        }
        _ => {
            let pretty = serde_json::to_string_pretty(input).unwrap_or_default();
            let short: String = pretty.chars().take(200).collect();
            format!("{}  {}", name, short)
        }
    }
}

/// Fork the current session to an archived copy before compaction so that
/// undo/fork can transparently reach earlier turns. Returns the archive
/// session id on success, or an empty string when the transcript DB is
/// unavailable or the fork fails (non-fatal — compaction still proceeds).
async fn fork_before_compact(
    store: Option<&dyn SessionStore>,
    session: &Session,
) -> Option<String> {
    let store = store?;
    // Ensure the current transcript is fully persisted before forking.
    let serialized: Vec<NewMessage> = session
        .messages
        .iter()
        .filter_map(|m| {
            let json = serde_json::to_string(&m.content).ok()?;
            Some(NewMessage {
                role: m.role.clone(),
                content_json: json,
            })
        })
        .collect();
    if let Err(error) = store.replace_messages(&session.id, &serialized, None).await {
        tracing::warn!("pre-compact persist failed (fork skipped): {error}");
        return None;
    }

    let short_id = &uuid::Uuid::new_v4().to_string()[..8];
    let archive_id = format!("{}::compact-{}", session.id, short_id);
    if let Err(error) = store.fork_session(&session.id, &archive_id, None).await {
        tracing::warn!("pre-compact fork failed: {error}");
        return None;
    }
    let archive_patch = SessionPatch {
        archived: Some(true),
        ..Default::default()
    };
    if let Err(error) = store.update_session(&archive_id, &archive_patch).await {
        tracing::warn!("failed to archive compaction fork {archive_id}: {error}");
    }
    let parent_patch = SessionPatch {
        parent_session_id: Some(archive_id.clone()),
        ..Default::default()
    };
    if let Err(error) = store.update_session(&session.id, &parent_patch).await {
        tracing::warn!("failed to set parent_session_id on {}: {error}", session.id);
    }
    Some(archive_id)
}

// Put the actionable part first: MCP recent events truncate long provider errors.
fn with_provider_env_hint(error: anyhow::Error, name: Option<&str>) -> anyhow::Error {
    let Some(name) = name else { return error };
    if error
        .downcast_ref::<kkagent_llm::LlmHttpError>()
        .is_some_and(|e| e.status == reqwest::StatusCode::UNAUTHORIZED)
    {
        if let Err(reason) = kkagent_config::provider_env_key(name) {
            return error.context(format!(
                "HTTP 401: api_key_env={name:?} {reason}. {}",
                kkagent_config::provider_env_fix(name)
            ));
        }
    }
    error
}

#[cfg(test)]
mod retry_tests {
    use super::*;
    use kkagent_config::{LoopControlConfig, ModelConfig, ProviderConfig};
    use kkagent_protocol::PermissionMode;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    #[test]
    fn provider_env_hint_only_for_unauthorized_with_unresolved_key() {
        let error = |status| {
            anyhow::Error::new(kkagent_llm::LlmHttpError {
                status,
                body: "upstream body".into(),
                retry_after: None,
            })
        };
        let name = "KKAGENT_TEST_UNSET_AUTH_KEY_7C38";
        let unauthorized = reqwest::StatusCode::UNAUTHORIZED;
        let message = with_provider_env_hint(error(unauthorized), Some(name)).to_string();
        assert!(message.starts_with("HTTP 401"));
        assert!(
            message.contains(name)
                && message.contains("env_vars")
                && message.contains("kk server stop")
        );
        assert!(!message.contains("upstream body"));
        for (status, env) in [
            (unauthorized, None),
            (reqwest::StatusCode::BAD_REQUEST, Some(name)),
        ] {
            assert_eq!(
                with_provider_env_hint(error(status), env).to_string(),
                error(status).to_string()
            );
        }
    }

    #[test]
    fn read_content_hashes_cover_single_and_batch_reads() {
        // Single file: path from the data (or the call input), hash from data.
        let single = ToolOutput::success_with_data(
            "x",
            serde_json::json!({"path": "a.rs", "content_hash": "h1"}),
        );
        let input = serde_json::json!({"path": "a.rs"});
        assert_eq!(
            read_content_hashes(Some(&input), &single),
            vec![("a.rs".to_string(), "h1".to_string())]
        );
        // Older results without `data.path` fall back to the call input.
        let legacy = ToolOutput::success_with_data("x", serde_json::json!({"content_hash": "h2"}));
        assert_eq!(
            read_content_hashes(Some(&input), &legacy),
            vec![("a.rs".to_string(), "h2".to_string())]
        );
        // Batch: one baseline per file that was read; entries without a hash
        // (failed files are not listed at all) are ignored.
        let batch = ToolOutput::success_with_data(
            "x",
            serde_json::json!({"files": [
                {"path": "a.rs", "content_hash": "h1"},
                {"path": "b.rs", "content_hash": "h3"},
                {"path": "c.rs"}
            ]}),
        );
        assert_eq!(
            read_content_hashes(None, &batch),
            vec![
                ("a.rs".to_string(), "h1".to_string()),
                ("b.rs".to_string(), "h3".to_string())
            ]
        );
        assert!(read_content_hashes(None, &ToolOutput::success("no data")).is_empty());
    }

    #[tokio::test]
    async fn model_profile_defaults_fill_omitted_parameters_before_the_tool_runs() {
        struct EchoTool;
        #[async_trait::async_trait]
        impl kkagent_tools::Tool for EchoTool {
            fn name(&self) -> &str {
                "Echo"
            }
            fn description(&self) -> &str {
                "echoes its arguments"
            }
            fn parameters_schema(&self) -> serde_json::Value {
                serde_json::json!({
                    "type": "object",
                    "properties": {"limit": {"type": "integer"}, "text": {"type": "string"}}
                })
            }
            async fn execute(
                &self,
                input: serde_json::Value,
                _ctx: &kkagent_tools::ToolContext,
            ) -> anyhow::Result<ToolOutput> {
                Ok(ToolOutput::success(input.to_string()))
            }
        }
        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(EchoTool));
        let tools = Arc::new(registry);
        let profile: kkagent_config::ModelProfileConfig =
            serde_json::from_value(serde_json::json!({
                "defaults": {"Echo.limit": 400, "Echo.nope": true, "Other.limit": 1}
            }))
            .unwrap();
        let run = |input: serde_json::Value,
                   profile: Option<kkagent_config::ModelProfileConfig>| {
            let tools_config = kkagent_config::ToolsConfig {
                model_profile: profile.map(Arc::new),
                ..Default::default()
            };
            execute_tool_parallel(ParallelToolRequest {
                tools: Arc::clone(&tools),
                hooks: None,
                working_dir: std::env::temp_dir(),
                session_id: "s".into(),
                turn_id: "s:1".into(),
                image: kkagent_config::ImageConfig::default(),
                name: "Echo".into(),
                input,
                tool_call_id: None,
                interrupted: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                plan_file_path: std::path::PathBuf::new(),
                tools_config,
                model_alias: None,
                steer_signal: None,
            })
        };
        let echoed = |output: ToolOutput| -> serde_json::Value {
            assert!(!output.is_error, "{}", output.content);
            serde_json::from_str(&output.content).unwrap()
        };
        // The default fills the omitted parameter; undeclared keys never leak in.
        let filled = echoed(run(serde_json::json!({"text": "x"}), Some(profile.clone())).await);
        assert_eq!(filled, serde_json::json!({"text": "x", "limit": 400}));
        // A value the model chose wins; without a profile nothing is added.
        let chosen = echoed(run(serde_json::json!({"limit": 5}), Some(profile)).await);
        assert_eq!(chosen, serde_json::json!({"limit": 5}));
        let bare = echoed(run(serde_json::json!({"text": "x"}), None).await);
        assert_eq!(bare, serde_json::json!({"text": "x"}));
    }

    #[test]
    fn stream_delta_buffer_coalesces_same_kind_to_threshold() {
        let mut buffer = StreamDeltaBuffer::default();
        assert!(buffer
            .push(StreamDeltaKind::Message, "a".repeat(63))
            .is_none());
        let flushed = buffer
            .push(StreamDeltaKind::Message, "b".into())
            .expect("threshold should flush");
        assert_eq!(flushed.0, StreamDeltaKind::Message);
        assert_eq!(flushed.1.len(), STREAM_DELTA_FLUSH_BYTES);
        assert!(buffer.take().is_none());
    }

    #[test]
    fn stream_delta_buffer_flushes_before_kind_change() {
        let mut buffer = StreamDeltaBuffer::default();
        assert!(buffer
            .push(StreamDeltaKind::Thinking, "thought".into())
            .is_none());
        let flushed = buffer
            .push(StreamDeltaKind::Message, "answer".into())
            .expect("kind change should flush");
        assert_eq!(flushed, (StreamDeltaKind::Thinking, "thought".into()));
        assert_eq!(
            buffer.take(),
            Some((StreamDeltaKind::Message, "answer".into()))
        );
    }

    #[test]
    fn server_retry_after_overrides_exponential_backoff() {
        let rate_limit_base = Duration::from_secs(5);
        let retry_base = Duration::from_millis(200);
        assert_eq!(
            retry_delay(1, None, false, rate_limit_base, retry_base),
            Duration::from_millis(200)
        );
        assert_eq!(
            retry_delay(3, None, false, rate_limit_base, retry_base),
            Duration::from_millis(800)
        );
        // The exponent is capped at 5, so delays top out at 32x the base.
        assert_eq!(
            retry_delay(9, None, false, rate_limit_base, retry_base),
            Duration::from_millis(6_400)
        );
        assert_eq!(
            retry_delay(1, None, true, rate_limit_base, retry_base),
            Duration::from_secs(5)
        );
        assert_eq!(
            retry_delay(2, None, true, rate_limit_base, retry_base),
            Duration::from_secs(10)
        );
        assert_eq!(
            retry_delay(3, None, true, rate_limit_base, retry_base),
            Duration::from_secs(20)
        );
        assert_eq!(
            retry_delay(
                1,
                Some(Duration::from_secs(17)),
                true,
                rate_limit_base,
                retry_base
            ),
            Duration::from_secs(17)
        );
        assert_eq!(duration_ceil_seconds(Duration::from_millis(1)), 1);
        assert_eq!(duration_ceil_seconds(Duration::from_millis(1_001)), 2);
        assert_eq!(duration_ceil_seconds(Duration::ZERO), 0);
    }

    #[tokio::test]
    async fn turn_heartbeat_reports_liveness_until_dropped() {
        let (event_tx, mut event_rx) = mpsc::channel(4);
        let heartbeat = TurnHeartbeat::spawn_with_interval(
            event_tx.clone(),
            "heartbeat-session".into(),
            Duration::from_millis(10),
        );

        let event = tokio::time::timeout(Duration::from_millis(100), event_rx.recv())
            .await
            .expect("heartbeat should arrive")
            .expect("heartbeat channel should remain open");
        assert!(matches!(
            event,
            AgentEvent::Heartbeat { session_id } if session_id == "heartbeat-session"
        ));

        drop(heartbeat);
        while event_rx.try_recv().is_ok() {}
        assert!(
            tokio::time::timeout(Duration::from_millis(40), event_rx.recv())
                .await
                .is_err(),
            "dropping the heartbeat guard should stop future heartbeats"
        );
    }

    #[tokio::test]
    async fn retry_wait_emits_a_live_countdown() {
        let (event_tx, mut event_rx) = mpsc::channel(8);
        let session = Session::new(
            "countdown-session".into(),
            std::env::temp_dir(),
            PermissionMode::Auto,
            "test/model".into(),
        );

        assert!(
            wait_for_llm_retry(
                &event_tx,
                &session,
                "countdown-session",
                1,
                "rate limited".into(),
                Duration::from_millis(1_100),
            )
            .await
        );

        let mut remaining = Vec::new();
        while let Ok(event) = event_rx.try_recv() {
            if let AgentEvent::LlmRetry {
                remaining_seconds, ..
            } = event
            {
                remaining.push(remaining_seconds);
            }
        }
        assert_eq!(remaining.first(), Some(&2));
        assert!(remaining.contains(&1));
        assert_eq!(remaining.last(), Some(&0));
    }

    /// A subagent's spend belongs to the delegating session's totals. The
    /// child reports through the task hub (it cannot reach the parent's
    /// `Session`, which sits in this loop), and the loop folds it in before
    /// the next model step. Without this the session reported only what the
    /// main conversation spent and `/usage` had no `subagent` row.
    #[tokio::test]
    async fn delegated_usage_is_folded_into_the_session_totals() {
        let workspace =
            std::env::temp_dir().join(format!("kkagent-delegated-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&workspace).unwrap();
        let session_id = format!("delegated-usage-{}", uuid::Uuid::new_v4().simple());
        let mut session = Session::new(
            session_id.clone(),
            workspace.clone(),
            PermissionMode::Auto,
            "test/model".into(),
        );
        let config = Arc::new(AppConfig {
            default_model: Some("test/model".into()),
            ..AppConfig::default()
        });
        let (event_tx, _event_rx) = mpsc::channel(64);
        let loop_ = AgentLoop::new(
            config,
            Arc::new(ToolRegistry::new()),
            Arc::new(Mutex::new(PermissionChain::new(
                PermissionMode::Auto,
                Vec::new(),
            ))),
            event_tx,
            Arc::new(Mutex::new(HashMap::new())),
        );

        // A child that ran 7 calls and spent far more than the main thread.
        kkagent_tools::task_notify::global_hub().report_delegated_usage(
            &session_id,
            kkagent_tools::task_notify::DelegatedUsage {
                model: "test/model".into(),
                calls: 7,
                model_usage: kkagent_protocol::TokenUsage::from_buckets(
                    9_000,
                    400,
                    0,
                    0,
                    Some(true),
                ),
            },
        );

        // No notification is queued, yet the spend must still be absorbed —
        // otherwise a child whose result was consumed synchronously (a
        // blocking `TaskOutput`) would never be counted.
        assert!(!loop_
            .deliver_task_notifications(&mut session)
            .await
            .unwrap());

        assert_eq!(session.usage.snapshot().input_tokens, 9_000);
        assert_eq!(session.usage.snapshot().output_tokens, 400);
        assert_eq!(session.usage.snapshot().steps, 7);
        // Reporting twice would double-count; the hub drained it.
        let _ = loop_
            .deliver_task_notifications(&mut session)
            .await
            .unwrap();
        assert_eq!(session.usage.snapshot().input_tokens, 9_000);
        // The child's prompt is not the user's context.
        assert_eq!(session.usage.last_step.input_tokens, 0);

        let entries = session.usage.by_model_entries();
        let subagent = entries
            .iter()
            .find(|e| e.location == crate::usage::usage_location::SUBAGENT)
            .expect("a subagent row");
        assert_eq!(subagent.calls, 7);

        let _ = std::fs::remove_dir_all(&workspace);
    }

    #[tokio::test]
    async fn interrupt_abort_does_not_enter_llm_retry() {
        // Reproduces Esc/session.interrupt: set the cooperative flag and abort
        // the stream task. Without the post-stream interrupt re-check, the
        // closed channel looks like an empty failure and publishes LlmRetry.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0_u8; 8192];
            let _ = socket.read(&mut request).await.unwrap();
            // Hang until the client aborts — never emit MessageEnd.
            let _ = tokio::time::sleep(Duration::from_secs(30)).await;
        });

        let mut config = AppConfig {
            default_model: Some("test/model".into()),
            loop_control: Some(LoopControlConfig {
                max_attempts_per_step: 3,
                rate_limit_retry_base_seconds: 0,
                retry_base_seconds: 0,
                reserved_context_size: 1_000,
                max_steps_per_turn: 4,
                auto_compact: true,
                compact_keep_last: 4,
                token_counting: "estimated".into(),
                ..Default::default()
            }),
            ..AppConfig::default()
        };
        config.providers.insert(
            "test".into(),
            ProviderConfig {
                provider_type: "openai-chat".into(),
                api_key: Some("token".into()),
                api_key_env: None,
                base_url: Some(base_url),
                custom_headers: HashMap::new(),
                oauth: None,
                first_token_timeout_ms: Some(0),
                request_timeout_ms: None,
                read_timeout_ms: Some(0),
                extra_fields: Default::default(),
            },
        );
        config.models.insert(
            "test/model".into(),
            ModelConfig {
                provider: "test".into(),
                model: "test-model".into(),
                max_context_size: Some(16_000),
                max_output_size: Some(1_000),
                capabilities: Vec::new(),
                display_name: None,
                support_efforts: Vec::new(),
                default_effort: None,
                pricing: None,
                adaptive_thinking: None,
                experimental_adaptive_thinking: false,
                experimental_vision_proxy: false,
                experimental_tool_result_images_as_user_message: false,
                experimental_visible_empty_retries: 0,
                experimental_bad_toolcall_auto_retries: 0,
                experimental_retry_partial_stream_errors: None,
                first_token_timeout_ms: Some(0),
            },
        );
        let config = Arc::new(config);
        let (event_tx, mut event_rx) = mpsc::channel(64);
        let abort_registry: Arc<Mutex<HashMap<String, AbortHandle>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let loop_ = AgentLoop::new(
            config,
            Arc::new(ToolRegistry::new()),
            Arc::new(Mutex::new(PermissionChain::new(
                PermissionMode::Auto,
                Vec::new(),
            ))),
            event_tx,
            abort_registry.clone(),
        );
        let workspace =
            std::env::temp_dir().join(format!("kkagent-interrupt-abort-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&workspace).unwrap();
        let mut session = Session::new(
            "interrupt-abort-test".into(),
            workspace.clone(),
            PermissionMode::Auto,
            "test/model".into(),
        );
        session.add_user_message("hello".into());

        let interrupt_flag = session.interrupted.clone();
        let session_id = session.id.clone();
        let abort_for_interrupt = abort_registry.clone();
        tokio::spawn(async move {
            for _ in 0..200 {
                if abort_for_interrupt.lock().await.contains_key(&session_id) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            // Mirror session.interrupt: flag first, then abort the stream task.
            interrupt_flag.store(true, std::sync::atomic::Ordering::SeqCst);
            if let Some(handle) = abort_for_interrupt.lock().await.remove(&session_id) {
                handle.abort();
            }
        });

        loop_.run_turn(&mut session).await.unwrap();

        let mut errors = Vec::new();
        let mut retries = 0_u32;
        let mut turn_ends = 0_u32;
        while let Ok(event) = event_rx.try_recv() {
            match event {
                AgentEvent::Error { message, .. } => errors.push(message),
                AgentEvent::LlmRetry { .. } => retries += 1,
                AgentEvent::TurnEnd { .. } => turn_ends += 1,
                _ => {}
            }
        }
        assert_eq!(
            retries, 0,
            "abort+interrupt must finish as Interrupted, not enter LLM retry"
        );
        assert!(
            errors.iter().any(|message| message == "Interrupted"),
            "expected Interrupted error, got {errors:?}"
        );
        assert_eq!(turn_ends, 1);
        std::fs::remove_dir_all(workspace).unwrap();
    }

    #[test]
    fn tool_arguments_must_be_json_objects() {
        assert_eq!(parse_tool_arguments("").0, serde_json::json!({}));
        assert_eq!(
            parse_tool_arguments("{\"path\":\"a.rs\"}").0,
            serde_json::json!({"path": "a.rs"})
        );
        assert!(parse_tool_arguments("[1,2]").1.is_some());
        assert!(parse_tool_arguments("{broken").1.is_some());
    }

    #[test]
    fn rolls_back_to_before_the_rejected_tool_call_micro_step() {
        let bad_id = "functions.BadTool:0";
        let mut messages = vec![
            ChatMessage {
                role: "user".into(),
                content: vec![ChatContent::Text {
                    text: "work".into(),
                }],
                tools: None,
            },
            ChatMessage {
                role: "assistant".into(),
                content: vec![
                    ChatContent::Text {
                        text: "checking".into(),
                    },
                    ChatContent::ToolUse {
                        id: "functions.GoodTool:0".into(),
                        name: "GoodTool".into(),
                        input: serde_json::json!({"ok": true}),
                    },
                    ChatContent::ToolUse {
                        id: bad_id.into(),
                        name: "BadTool".into(),
                        input: serde_json::Value::Null,
                    },
                ],
                tools: None,
            },
            ChatMessage {
                role: "user".into(),
                content: vec![
                    ChatContent::ToolResult {
                        tool_use_id: "functions.GoodTool:0".into(),
                        content: "ok".into(),
                        is_error: false,
                    },
                    ChatContent::ToolResult {
                        tool_use_id: bad_id.into(),
                        content: "invalid arguments".into(),
                        is_error: true,
                    },
                ],
                tools: None,
            },
        ];
        let error = format!(
            "HTTP 400 Bad Request: status_code=400, Assistant tool call {bad_id}.arguments must be a JSON object."
        );
        assert!(is_tool_call_arguments_object_error(&error));
        let projected = messages.clone();
        let rollback = rollback_rejected_tool_call(&mut messages, &projected, &error).unwrap();
        assert_eq!(rollback.tool_call_id, bad_id);
        assert_eq!(rollback.removed_blocks, 5);
        assert_eq!(messages.len(), 1);
        assert!(matches!(
            &messages[0].content[0],
            ChatContent::Text { text } if text == "work"
        ));
    }

    #[test]
    fn masked_provider_id_falls_back_to_latest_non_object_tool_call() {
        let mut messages = vec![ChatMessage {
            role: "assistant".into(),
            content: vec![ChatContent::ToolUse {
                id: "actual-call".into(),
                name: "BadTool".into(),
                input: serde_json::json!([1, 2]),
            }],
            tools: None,
        }];
        let error = "status_code=400, Assistant tool call ***.arguments must be a JSON object.";
        let projected = messages.clone();
        let rollback = rollback_rejected_tool_call(&mut messages, &projected, error).unwrap();
        assert_eq!(rollback.tool_call_id, "actual-call");
        assert!(messages.is_empty());
    }

    #[test]
    fn masked_provider_id_uses_corruption_from_projected_request() {
        let mut messages = vec![
            ChatMessage {
                role: "user".into(),
                content: vec![ChatContent::Text {
                    text: "work".into(),
                }],
                tools: None,
            },
            ChatMessage {
                role: "assistant".into(),
                content: vec![ChatContent::ToolUse {
                    id: "functions.Edit:9".into(),
                    name: "Edit".into(),
                    input: serde_json::json!({"old_string": "x", "new_string": "y"}),
                }],
                tools: None,
            },
            ChatMessage {
                role: "user".into(),
                content: vec![ChatContent::ToolResult {
                    tool_use_id: "functions.Edit:9".into(),
                    content: "edited".into(),
                    is_error: false,
                }],
                tools: None,
            },
        ];
        let mut projected = messages.clone();
        let ChatContent::ToolUse { input, .. } = &mut projected[1].content[0] else {
            panic!("expected tool use");
        };
        *input = serde_json::Value::String("truncated arguments".into());

        let error = "status_code=400, Assistant tool call ***.arguments must be a JSON object.";
        let rollback = rollback_rejected_tool_call(&mut messages, &projected, error).unwrap();
        assert_eq!(rollback.tool_call_id, "functions.Edit:9");
        assert_eq!(messages.len(), 1);
    }

    #[test]
    fn truncates_oversized_output_with_metadata_notice() {
        let base = std::env::temp_dir().join(format!("kkagent-output-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&base).unwrap();
        let store = crate::agent_loop::ToolResultStore::new(base.clone(), None);
        let mut session = crate::session::Session::new(
            "sess-1".to_string(),
            base.clone(),
            kkagent_protocol::PermissionMode::Manual,
            "test-model".into(),
        );
        session.working_dir = base.clone();
        let big = "x".repeat(TOOL_RESULT_MAX_CHARS + 1);
        let output = truncate_tool_output(
            Some(&store),
            &session,
            "Bash",
            "call-1",
            kkagent_tools::ToolOutput::success(big),
        );
        assert!(output.content.contains("tool_name: Bash"));
        assert!(output.content.contains("tool_call_id: call-1"));
        assert!(output.content.contains("output_size_chars:"));
        assert!(output.content.contains("output_size_bytes:"));
        assert!(output.content.contains("output_path:"));
        assert!(output.content.contains("next_step:"));
        assert!(!output.is_error);
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn small_output_stays_inline() {
        let base =
            std::env::temp_dir().join(format!("kkagent-output-inline-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&base).unwrap();
        let store = crate::agent_loop::ToolResultStore::new(base.clone(), None);
        let mut session = crate::session::Session::new(
            "sess-1".to_string(),
            base.clone(),
            kkagent_protocol::PermissionMode::Manual,
            "test-model".into(),
        );
        session.working_dir = base.clone();
        // Multi-byte characters: char count below the threshold even though
        // the byte length exceeds it.
        let big = "汉".repeat(TOOL_RESULT_PREVIEW_CHARS + 1);
        assert!(big.len() > TOOL_RESULT_PREVIEW_CHARS * 3);
        let output = truncate_tool_output(
            Some(&store),
            &session,
            "Bash",
            "call-1",
            kkagent_tools::ToolOutput::success(big.clone()),
        );
        assert_eq!(output.content, big);
        assert!(!crate::tool_results::tool_results_root(&base)
            .join("sess-1")
            .exists());
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn subagent_store_buckets_into_parent_session() {
        let base =
            std::env::temp_dir().join(format!("kkagent-output-sub-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&base).unwrap();
        let store =
            crate::agent_loop::ToolResultStore::for_subagent(base.clone(), "parent-1".into());
        let mut session = crate::session::Session::new(
            "sub-1".to_string(),
            base.clone(),
            kkagent_protocol::PermissionMode::Manual,
            "test-model".into(),
        );
        session.working_dir = base.clone();
        let big = "y".repeat(TOOL_RESULT_MAX_CHARS + 1);
        let output = truncate_tool_output(
            Some(&store),
            &session,
            "Grep",
            "call-9",
            kkagent_tools::ToolOutput::success(big),
        );
        assert!(output.content.contains("output_path:"));
        // File lands in the parent session's bucket...
        assert!(crate::tool_results::tool_results_root(&base)
            .join("parent-1")
            .exists());
        // ...and no sub-1 bucket is created.
        assert!(!crate::tool_results::tool_results_root(&base)
            .join("sub-1")
            .exists());
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn automatic_compaction_marks_transcript_for_rewrite() {
        let config = Arc::new(AppConfig {
            loop_control: Some(LoopControlConfig {
                max_attempts_per_step: 1,
                reserved_context_size: 200_000,
                max_steps_per_turn: 4,
                auto_compact: true,
                compact_keep_last: 2,
                token_counting: "estimated".into(),
                ..Default::default()
            }),
            ..AppConfig::default()
        });
        let (event_tx, _) = mpsc::channel(4);
        let loop_ = AgentLoop::new(
            config,
            Arc::new(ToolRegistry::new()),
            Arc::new(Mutex::new(PermissionChain::new(
                PermissionMode::Auto,
                Vec::new(),
            ))),
            event_tx,
            Arc::new(Mutex::new(HashMap::new())),
        );
        let workspace =
            std::env::temp_dir().join(format!("kkagent-compact-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&workspace).unwrap();
        let mut session = Session::new(
            "compact-test".into(),
            workspace.clone(),
            PermissionMode::Auto,
            "missing/model".into(),
        );
        for index in 0..6 {
            session.add_user_message(format!("message {index}"));
        }

        let _ = loop_.prepare_messages(&mut session, &[], "system");

        assert!(session.transcript_rewrite_required);
        // KeepUsers compaction retains real user prompts + summary (no tools).
        assert!(session.messages.len() >= 2);
        assert!(session.messages.iter().any(|m| {
            m.content.iter().any(|c| match c {
                ChatContent::Text { text } => {
                    text.contains("compacted to free up context")
                        || text.contains("Earlier conversation digest")
                }
                _ => false,
            })
        }));
        assert!(session.last_compacted_tokens.is_some());
        std::fs::remove_dir_all(workspace).unwrap();
    }

    #[tokio::test]
    async fn retries_transient_empty_failures_without_publishing_early_error() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            for attempt in 1..=3 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = [0_u8; 8192];
                let _ = socket.read(&mut request).await.unwrap();
                let (status, content_type, body) = if attempt < 3 {
                    ("429 Too Many Requests", "application/json", "rate limited")
                } else {
                    (
                        "200 OK",
                        "text/event-stream",
                        "data: {\"choices\":[{\"delta\":{\"content\":\"recovered\"}}]}\n\
                         data: [DONE]\n",
                    )
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        });

        let mut config = AppConfig {
            default_model: Some("test/model".into()),
            loop_control: Some(LoopControlConfig {
                max_attempts_per_step: 3,
                rate_limit_retry_base_seconds: 0,
                reserved_context_size: 1_000,
                max_steps_per_turn: 4,
                auto_compact: true,
                compact_keep_last: 4,
                token_counting: "estimated".into(),
                ..Default::default()
            }),
            ..AppConfig::default()
        };
        config.providers.insert(
            "test".into(),
            ProviderConfig {
                provider_type: "openai-chat".into(),
                api_key: Some("token".into()),
                api_key_env: None,
                base_url: Some(base_url),
                custom_headers: HashMap::new(),
                oauth: None,
                first_token_timeout_ms: None,
                request_timeout_ms: None,
                read_timeout_ms: None,
                extra_fields: Default::default(),
            },
        );
        config.models.insert(
            "test/model".into(),
            ModelConfig {
                provider: "test".into(),
                model: "test-model".into(),
                max_context_size: Some(16_000),
                max_output_size: Some(1_000),
                capabilities: Vec::new(),
                display_name: None,
                support_efforts: Vec::new(),
                default_effort: None,
                pricing: None,
                adaptive_thinking: None,
                experimental_adaptive_thinking: false,
                experimental_vision_proxy: false,
                experimental_tool_result_images_as_user_message: false,
                experimental_visible_empty_retries: 0,
                experimental_bad_toolcall_auto_retries: 0,
                experimental_retry_partial_stream_errors: None,
                first_token_timeout_ms: None,
            },
        );
        let config = Arc::new(config);
        let (event_tx, mut event_rx) = mpsc::channel(64);
        let loop_ = AgentLoop::new(
            config,
            Arc::new(ToolRegistry::new()),
            Arc::new(Mutex::new(PermissionChain::new(
                PermissionMode::Auto,
                Vec::new(),
            ))),
            event_tx,
            Arc::new(Mutex::new(HashMap::new())),
        );
        let workspace =
            std::env::temp_dir().join(format!("kkagent-retry-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&workspace).unwrap();
        let mut session = Session::new(
            "retry-test".into(),
            workspace.clone(),
            PermissionMode::Auto,
            "test/model".into(),
        );
        session.add_user_message("hello".into());

        loop_.run_turn(&mut session).await.unwrap();
        let mut errors = Vec::new();
        let mut retries = Vec::new();
        while let Ok(event) = event_rx.try_recv() {
            match event {
                AgentEvent::Error { message, .. } => errors.push(message),
                AgentEvent::LlmRetry {
                    retry_number,
                    remaining_seconds,
                    initial,
                    ..
                } => retries.push((retry_number, remaining_seconds, initial)),
                _ => {}
            }
        }
        assert!(errors.is_empty());
        assert_eq!(retries, vec![(1, 0, true), (2, 0, true)]);
        assert!(session.messages.iter().any(|message| {
            message
                .content
                .iter()
                .any(|content| matches!(content, ChatContent::Text { text } if text == "recovered"))
        }));
        std::fs::remove_dir_all(workspace).unwrap();
    }

    #[tokio::test]
    async fn auto_retries_bad_toolcall_then_recovers_when_feature_enabled() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let bad_id = "functions.BadTool:0".to_string();
        let error_body = format!(
            "HTTP 400 Bad Request: status_code=400, Assistant tool call {bad_id}.arguments must be a JSON object."
        );
        tokio::spawn(async move {
            for attempt in 1..=2 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = [0_u8; 8192];
                let _ = socket.read(&mut request).await.unwrap();
                let (status, content_type, body) = if attempt == 1 {
                    ("400 Bad Request", "application/json", error_body.clone())
                } else {
                    (
                        "200 OK",
                        "text/event-stream",
                        "data: {\"choices\":[{\"delta\":{\"content\":\"recovered\"}}]}\n\
                         data: [DONE]\n"
                            .to_string(),
                    )
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        });

        let mut config = AppConfig {
            default_model: Some("test/model".into()),
            loop_control: Some(LoopControlConfig {
                max_attempts_per_step: 3,
                rate_limit_retry_base_seconds: 0,
                reserved_context_size: 1_000,
                max_steps_per_turn: 4,
                auto_compact: true,
                compact_keep_last: 4,
                token_counting: "estimated".into(),
                ..Default::default()
            }),
            ..AppConfig::default()
        };
        config.providers.insert(
            "test".into(),
            ProviderConfig {
                provider_type: "openai-chat".into(),
                api_key: Some("token".into()),
                api_key_env: None,
                base_url: Some(base_url),
                custom_headers: HashMap::new(),
                oauth: None,
                first_token_timeout_ms: None,
                request_timeout_ms: None,
                read_timeout_ms: None,
                extra_fields: Default::default(),
            },
        );
        config.models.insert(
            "test/model".into(),
            ModelConfig {
                provider: "test".into(),
                model: "test-model".into(),
                max_context_size: Some(16_000),
                max_output_size: Some(1_000),
                capabilities: Vec::new(),
                display_name: None,
                support_efforts: Vec::new(),
                default_effort: None,
                pricing: None,
                adaptive_thinking: None,
                experimental_adaptive_thinking: false,
                experimental_vision_proxy: false,
                experimental_tool_result_images_as_user_message: false,
                experimental_visible_empty_retries: 0,
                experimental_bad_toolcall_auto_retries: 1,
                experimental_retry_partial_stream_errors: None,
                first_token_timeout_ms: None,
            },
        );
        let config = Arc::new(config);
        let (event_tx, mut event_rx) = mpsc::channel(64);
        let loop_ = AgentLoop::new(
            config,
            Arc::new(ToolRegistry::new()),
            Arc::new(Mutex::new(PermissionChain::new(
                PermissionMode::Auto,
                Vec::new(),
            ))),
            event_tx,
            Arc::new(Mutex::new(HashMap::new())),
        );
        let workspace =
            std::env::temp_dir().join(format!("kkagent-badtoolcall-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&workspace).unwrap();
        let mut session = Session::new(
            "badtoolcall-test".into(),
            workspace.clone(),
            PermissionMode::Auto,
            "test/model".into(),
        );
        // Pre-populate the transcript with a malformed tool call so the rollback
        // path has something to roll back when the provider rejects it.
        session.messages = vec![
            ChatMessage {
                role: "user".into(),
                content: vec![ChatContent::Text {
                    text: "work".into(),
                }],
                tools: None,
            },
            ChatMessage {
                role: "assistant".into(),
                content: vec![
                    ChatContent::Text {
                        text: "checking".into(),
                    },
                    ChatContent::ToolUse {
                        id: bad_id.clone(),
                        name: "BadTool".into(),
                        input: serde_json::Value::Null,
                    },
                ],
                tools: None,
            },
            ChatMessage {
                role: "user".into(),
                content: vec![ChatContent::ToolResult {
                    tool_use_id: bad_id.clone(),
                    content: "invalid arguments".into(),
                    is_error: true,
                }],
                tools: None,
            },
        ];

        loop_.run_turn(&mut session).await.unwrap();

        let mut saw_retry_notice = false;
        let mut saw_error = false;
        let mut saw_text = false;
        while let Ok(event) = event_rx.try_recv() {
            match event {
                AgentEvent::LlmRetry { reason, .. } if reason.contains("malformed tool call") => {
                    saw_retry_notice = true;
                }
                AgentEvent::Error { .. } => saw_error = true,
                AgentEvent::MessageDelta { text, .. } if text.contains("recovered") => {
                    saw_text = true;
                }
                _ => {}
            }
        }
        assert!(
            saw_retry_notice,
            "expected a retry notice for the bad tool call"
        );
        assert!(!saw_error, "turn should not end in error after auto-retry");
        assert!(saw_text, "expected the recovered text after retry");
        std::fs::remove_dir_all(workspace).unwrap();
    }

    #[tokio::test]
    async fn falls_back_only_after_primary_and_fallback_retry_budgets() {
        let primary_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let primary_url = format!("http://{}", primary_listener.local_addr().unwrap());
        let primary_server = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut socket, _) = primary_listener.accept().await.unwrap();
                let mut request = [0_u8; 8192];
                let _ = socket.read(&mut request).await.unwrap();
                let body = "primary unavailable";
                let response = format!(
                    "HTTP/1.1 503 Service Unavailable\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        });

        let fallback_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let fallback_url = format!("http://{}", fallback_listener.local_addr().unwrap());
        let fallback_server = tokio::spawn(async move {
            for attempt in 1..=2 {
                let (mut socket, _) = fallback_listener.accept().await.unwrap();
                let mut request = [0_u8; 8192];
                let _ = socket.read(&mut request).await.unwrap();
                let (status, content_type, body) = if attempt == 1 {
                    (
                        "503 Service Unavailable",
                        "application/json",
                        "fallback retry",
                    )
                } else {
                    (
                        "200 OK",
                        "text/event-stream",
                        "data: {\"choices\":[{\"delta\":{\"content\":\"fallback recovered\"}}]}\n\
                         data: [DONE]\n",
                    )
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        });

        let mut config = AppConfig {
            default_model: Some("primary".into()),
            fallback_model: Some("fallback".into()),
            loop_control: Some(LoopControlConfig {
                max_attempts_per_step: 2,
                rate_limit_retry_base_seconds: 0,
                reserved_context_size: 1_000,
                max_steps_per_turn: 1,
                auto_compact: false,
                compact_keep_last: 4,
                token_counting: "estimated".into(),
                ..Default::default()
            }),
            ..AppConfig::default()
        };
        for (name, base_url) in [("primary", primary_url), ("fallback", fallback_url)] {
            config.providers.insert(
                name.into(),
                ProviderConfig {
                    provider_type: "openai-chat".into(),
                    api_key: Some("token".into()),
                    api_key_env: None,
                    base_url: Some(base_url),
                    custom_headers: HashMap::new(),
                    oauth: None,
                    first_token_timeout_ms: None,
                    request_timeout_ms: None,
                    read_timeout_ms: None,
                    extra_fields: Default::default(),
                },
            );
            config.models.insert(
                name.into(),
                ModelConfig {
                    provider: name.into(),
                    model: format!("{name}-model"),
                    max_context_size: Some(16_000),
                    max_output_size: Some(1_000),
                    capabilities: Vec::new(),
                    display_name: None,
                    support_efforts: Vec::new(),
                    default_effort: None,
                    pricing: None,
                    adaptive_thinking: None,
                    experimental_adaptive_thinking: false,
                    experimental_vision_proxy: false,
                    experimental_tool_result_images_as_user_message: false,
                    experimental_visible_empty_retries: 0,
                    experimental_bad_toolcall_auto_retries: 0,
                    experimental_retry_partial_stream_errors: None,
                    first_token_timeout_ms: None,
                },
            );
        }

        let (event_tx, mut event_rx) = mpsc::channel(64);
        let loop_ = AgentLoop::new(
            Arc::new(config),
            Arc::new(ToolRegistry::new()),
            Arc::new(Mutex::new(PermissionChain::new(
                PermissionMode::Auto,
                Vec::new(),
            ))),
            event_tx,
            Arc::new(Mutex::new(HashMap::new())),
        );
        let workspace =
            std::env::temp_dir().join(format!("kkagent-fallback-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&workspace).unwrap();
        let mut session = Session::new(
            "fallback-test".into(),
            workspace.clone(),
            PermissionMode::Auto,
            "primary".into(),
        );
        session.add_user_message("recover this step".into());

        loop_.run_turn(&mut session).await.unwrap();
        primary_server.await.unwrap();
        fallback_server.await.unwrap();
        let events: Vec<AgentEvent> = std::iter::from_fn(|| event_rx.try_recv().ok()).collect();
        let retry_reasons = events
            .iter()
            .filter_map(|event| match event {
                AgentEvent::LlmRetry {
                    reason, initial, ..
                } if *initial => Some(reason.clone()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(retry_reasons.len(), 3);
        assert!(retry_reasons[1].contains("switching to fallback fallback"));
        // The fallback recovered on its own retry, so the session model stays
        // on the fallback (the user's "switch and keep using it" semantics).
        assert_eq!(session.get_model_alias(), "fallback");
        // The switch is announced, so the footer names the model that actually
        // ran instead of the primary it was left on.
        let announced: Vec<(Option<String>, Option<String>)> = events
            .iter()
            .filter_map(|event| match event {
                AgentEvent::SessionConfigChanged {
                    model,
                    thinking_effort,
                    source,
                    ..
                } => {
                    assert_eq!(source.as_deref(), Some("fallback"));
                    Some((model.clone(), thinking_effort.clone()))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            announced,
            vec![(Some("fallback".to_string()), Some("off".to_string()))],
            "one announcement, for the fallback; the primary round that failed said nothing"
        );
        assert!(session.messages.iter().any(|message| {
            message.content.iter().any(
                |content| matches!(content, ChatContent::Text { text } if text == "fallback recovered"),
            )
        }));
        std::fs::remove_dir_all(workspace).unwrap();
    }

    #[tokio::test]
    async fn returns_error_only_after_fallback_also_fails() {
        // primary (1 attempt) -> fallback (1 attempt) -> primary final round
        // (1 attempt) -> terminal error.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            for body in ["primary failed", "fallback failed", "primary failed again"] {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = [0_u8; 8192];
                let _ = socket.read(&mut request).await.unwrap();
                let response = format!(
                    "HTTP/1.1 503 Service Unavailable\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        });

        let mut config = AppConfig {
            default_model: Some("primary".into()),
            fallback_model: Some("fallback".into()),
            loop_control: Some(LoopControlConfig {
                max_attempts_per_step: 1,
                max_steps_per_turn: 1,
                auto_compact: false,
                ..Default::default()
            }),
            ..AppConfig::default()
        };
        config.providers.insert(
            "test".into(),
            ProviderConfig {
                provider_type: "openai-chat".into(),
                api_key: Some("token".into()),
                api_key_env: None,
                base_url: Some(base_url),
                custom_headers: HashMap::new(),
                oauth: None,
                first_token_timeout_ms: None,
                request_timeout_ms: None,
                read_timeout_ms: None,
                extra_fields: Default::default(),
            },
        );
        for alias in ["primary", "fallback"] {
            config.models.insert(
                alias.into(),
                ModelConfig {
                    provider: "test".into(),
                    model: alias.into(),
                    max_context_size: Some(16_000),
                    max_output_size: Some(1_000),
                    capabilities: Vec::new(),
                    display_name: None,
                    support_efforts: Vec::new(),
                    default_effort: None,
                    pricing: None,
                    adaptive_thinking: None,
                    experimental_adaptive_thinking: false,
                    experimental_vision_proxy: false,
                    experimental_tool_result_images_as_user_message: false,
                    experimental_visible_empty_retries: 0,
                    experimental_bad_toolcall_auto_retries: 0,
                    experimental_retry_partial_stream_errors: None,
                    first_token_timeout_ms: None,
                },
            );
        }
        let (event_tx, _) = mpsc::channel(16);
        let loop_ = AgentLoop::new(
            Arc::new(config),
            Arc::new(ToolRegistry::new()),
            Arc::new(Mutex::new(PermissionChain::new(
                PermissionMode::Auto,
                Vec::new(),
            ))),
            event_tx,
            Arc::new(Mutex::new(HashMap::new())),
        );
        let workspace =
            std::env::temp_dir().join(format!("kkagent-fallback-error-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&workspace).unwrap();
        let mut session = Session::new(
            "fallback-error-test".into(),
            workspace.clone(),
            PermissionMode::Auto,
            "primary".into(),
        );
        session.add_user_message("fail only after both models".into());

        let error = loop_.run_turn(&mut session).await.unwrap_err();
        server.await.unwrap();
        assert!(error.to_string().contains("primary failed again"));
        // The session model stays on the fallback even after the final
        // primary round fails, so a later resume/continue skips the dead
        // primary's retry delay.
        assert_eq!(session.get_model_alias(), "fallback");
        std::fs::remove_dir_all(workspace).unwrap();
    }

    #[tokio::test]
    async fn switches_back_to_primary_after_fallback_exhausts() {
        // primary (1 attempt, fails) -> fallback (1 attempt, fails) ->
        // primary final round (1 attempt, recovers): the turn still succeeds.
        let primary_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let primary_url = format!("http://{}", primary_listener.local_addr().unwrap());
        let primary_server = tokio::spawn(async move {
            for attempt in 1..=2 {
                let (mut socket, _) = primary_listener.accept().await.unwrap();
                let mut request = [0_u8; 8192];
                let _ = socket.read(&mut request).await.unwrap();
                if attempt == 1 {
                    let body = "primary unavailable";
                    let response = format!(
                        "HTTP/1.1 503 Service Unavailable\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    socket.write_all(response.as_bytes()).await.unwrap();
                } else {
                    let body =
                        "data: {\"choices\":[{\"delta\":{\"content\":\"primary recovered\"}}]}\n\
                                data: [DONE]\n";
                    let response = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    socket.write_all(response.as_bytes()).await.unwrap();
                }
            }
        });

        let fallback_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let fallback_url = format!("http://{}", fallback_listener.local_addr().unwrap());
        let fallback_server = tokio::spawn(async move {
            let (mut socket, _) = fallback_listener.accept().await.unwrap();
            let mut request = [0_u8; 8192];
            let _ = socket.read(&mut request).await.unwrap();
            let body = "fallback unavailable";
            let response = format!(
                "HTTP/1.1 503 Service Unavailable\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        });

        let mut config = AppConfig {
            default_model: Some("primary".into()),
            fallback_model: Some("fallback".into()),
            loop_control: Some(LoopControlConfig {
                max_attempts_per_step: 1,
                rate_limit_retry_base_seconds: 0,
                reserved_context_size: 1_000,
                max_steps_per_turn: 1,
                auto_compact: false,
                compact_keep_last: 4,
                token_counting: "estimated".into(),
                ..Default::default()
            }),
            ..AppConfig::default()
        };
        for (name, base_url) in [("primary", primary_url), ("fallback", fallback_url)] {
            config.providers.insert(
                name.into(),
                ProviderConfig {
                    provider_type: "openai-chat".into(),
                    api_key: Some("token".into()),
                    api_key_env: None,
                    base_url: Some(base_url),
                    custom_headers: HashMap::new(),
                    oauth: None,
                    first_token_timeout_ms: None,
                    request_timeout_ms: None,
                    read_timeout_ms: None,
                    extra_fields: Default::default(),
                },
            );
            config.models.insert(
                name.into(),
                ModelConfig {
                    provider: name.into(),
                    model: format!("{name}-model"),
                    max_context_size: Some(16_000),
                    max_output_size: Some(1_000),
                    capabilities: Vec::new(),
                    display_name: None,
                    support_efforts: Vec::new(),
                    default_effort: None,
                    pricing: None,
                    adaptive_thinking: None,
                    experimental_adaptive_thinking: false,
                    experimental_vision_proxy: false,
                    experimental_tool_result_images_as_user_message: false,
                    experimental_visible_empty_retries: 0,
                    experimental_bad_toolcall_auto_retries: 0,
                    experimental_retry_partial_stream_errors: None,
                    first_token_timeout_ms: None,
                },
            );
        }

        let (event_tx, mut event_rx) = mpsc::channel(64);
        let loop_ = AgentLoop::new(
            Arc::new(config),
            Arc::new(ToolRegistry::new()),
            Arc::new(Mutex::new(PermissionChain::new(
                PermissionMode::Auto,
                Vec::new(),
            ))),
            event_tx,
            Arc::new(Mutex::new(HashMap::new())),
        );
        let workspace =
            std::env::temp_dir().join(format!("kkagent-fallback-recover-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&workspace).unwrap();
        let mut session = Session::new(
            "fallback-recover-test".into(),
            workspace.clone(),
            PermissionMode::Auto,
            "primary".into(),
        );
        session.add_user_message("recover on the final primary round".into());

        loop_.run_turn(&mut session).await.unwrap();
        primary_server.await.unwrap();
        fallback_server.await.unwrap();

        let mut saw_switch_back_notice = false;
        let mut saw_error = false;
        let mut saw_text = false;
        let mut model_announcements: Vec<(Option<String>, Option<String>)> = Vec::new();
        while let Ok(event) = event_rx.try_recv() {
            match event {
                AgentEvent::LlmRetry { reason, .. }
                    if reason.contains("switching back to primary") =>
                {
                    saw_switch_back_notice = true;
                }
                AgentEvent::Error { .. } => saw_error = true,
                AgentEvent::MessageDelta { text, .. } if text.contains("primary recovered") => {
                    saw_text = true;
                }
                AgentEvent::SessionConfigChanged {
                    model,
                    thinking_effort,
                    source,
                    ..
                } => {
                    assert_eq!(
                        source.as_deref(),
                        Some("fallback"),
                        "the switch names its own origin"
                    );
                    model_announcements.push((model, thinking_effort));
                }
                _ => {}
            }
        }
        assert!(
            saw_switch_back_notice,
            "expected a switch-back-to-primary notice"
        );
        assert!(!saw_error, "turn should succeed after the primary recovers");
        assert!(saw_text, "expected the recovered text from the primary");
        // The switch-back also persists: the primary that just succeeded
        // becomes the session model for later turns.
        assert_eq!(session.get_model_alias(), "primary");
        // Both directions are announced, so a client's footer never stays on a
        // model the session is no longer running.
        assert_eq!(
            model_announcements,
            vec![
                (Some("fallback".to_string()), Some("off".to_string())),
                (Some("primary".to_string()), Some("off".to_string())),
            ],
            "fallback and the switch back each announce model + resolved level"
        );
        std::fs::remove_dir_all(workspace).unwrap();
    }

    #[tokio::test]
    async fn steer_arriving_during_stream_continues_with_another_model_step() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let workspace =
            std::env::temp_dir().join(format!("kkagent-steer-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&workspace).unwrap();
        let mut session = Session::new(
            "steer-test".into(),
            workspace.clone(),
            PermissionMode::Auto,
            "test/model".into(),
        );
        session.add_user_message("start work".into());
        let mailbox = session.steer_mailbox.clone();

        let server = tokio::spawn(async move {
            for step in 0..2 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                loop {
                    let mut chunk = [0_u8; 8_192];
                    let read = socket.read(&mut chunk).await.unwrap();
                    if read == 0 {
                        break;
                    }
                    request.extend_from_slice(&chunk[..read]);
                    let Some(header_end) = request.windows(4).position(|w| w == b"\r\n\r\n") else {
                        continue;
                    };
                    let headers = String::from_utf8_lossy(&request[..header_end]);
                    let content_len = headers
                        .lines()
                        .find_map(|line| {
                            line.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .and_then(|value| value.trim().parse::<usize>().ok())
                        })
                        .unwrap_or(0);
                    if request.len() >= header_end + 4 + content_len {
                        break;
                    }
                }
                let request = String::from_utf8_lossy(&request);
                if step == 0 {
                    mailbox
                        .try_push(crate::session::SteerInput {
                            text: "focus on the failing test".into(),
                            images: Vec::new(),
                        })
                        .expect("the active turn should accept steer input");
                } else {
                    assert!(request.contains("focus on the failing test"));
                }
                let answer = if step == 0 { "initial" } else { "guided" };
                let body = format!(
                    "data: {{\"choices\":[{{\"delta\":{{\"content\":\"{answer}\"}}}}]}}\n\
                     data: [DONE]\n"
                );
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        });

        let mut config = AppConfig {
            default_model: Some("test/model".into()),
            loop_control: Some(LoopControlConfig {
                max_attempts_per_step: 1,
                reserved_context_size: 1_000,
                max_steps_per_turn: 4,
                auto_compact: false,
                compact_keep_last: 4,
                token_counting: "estimated".into(),
                ..Default::default()
            }),
            ..AppConfig::default()
        };
        config.providers.insert(
            "test".into(),
            ProviderConfig {
                provider_type: "openai-chat".into(),
                api_key: Some("token".into()),
                api_key_env: None,
                base_url: Some(base_url),
                custom_headers: HashMap::new(),
                oauth: None,
                first_token_timeout_ms: None,
                request_timeout_ms: None,
                read_timeout_ms: None,
                extra_fields: Default::default(),
            },
        );
        config.models.insert(
            "test/model".into(),
            ModelConfig {
                provider: "test".into(),
                model: "test-model".into(),
                max_context_size: Some(16_000),
                max_output_size: Some(1_000),
                capabilities: Vec::new(),
                display_name: None,
                support_efforts: Vec::new(),
                default_effort: None,
                pricing: None,
                adaptive_thinking: None,
                experimental_adaptive_thinking: false,
                experimental_vision_proxy: false,
                experimental_tool_result_images_as_user_message: false,
                experimental_visible_empty_retries: 0,
                experimental_bad_toolcall_auto_retries: 0,
                experimental_retry_partial_stream_errors: None,
                first_token_timeout_ms: None,
            },
        );
        let (event_tx, _) = mpsc::channel(64);
        let loop_ = AgentLoop::new(
            Arc::new(config),
            Arc::new(ToolRegistry::new()),
            Arc::new(Mutex::new(PermissionChain::new(
                PermissionMode::Auto,
                Vec::new(),
            ))),
            event_tx,
            Arc::new(Mutex::new(HashMap::new())),
        );

        loop_.run_turn(&mut session).await.unwrap();
        server.await.unwrap();
        assert!(!session.steer_mailbox.is_active());
        assert!(session.messages.iter().any(|message| {
            message
                .content
                .iter()
                .any(|content| matches!(content, ChatContent::Text { text } if text == "guided"))
        }));
        std::fs::remove_dir_all(workspace).unwrap();
    }

    #[tokio::test]
    async fn steer_during_goal_continuation_lands_before_the_next_model_step() {
        use kkagent_protocol::goal::GoalBudget;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let workspace =
            std::env::temp_dir().join(format!("kkagent-goal-steer-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&workspace).unwrap();
        let mut session = Session::new(
            "goal-steer-test".into(),
            workspace.clone(),
            PermissionMode::Auto,
            "test/model".into(),
        );
        session.add_user_message("start work".into());
        let mailbox = session.steer_mailbox.clone();
        let goal_mgr = Arc::new(kkagent_protocol::goal::GoalManager::new());
        goal_mgr
            .create_goal("keep going", GoalBudget::default())
            .await;

        let server_goal = goal_mgr.clone();
        let push_mailbox = mailbox.clone();
        let server = tokio::spawn(async move {
            for step in 0..4 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                loop {
                    let mut chunk = [0_u8; 8_192];
                    let read = socket.read(&mut chunk).await.unwrap();
                    if read == 0 {
                        break;
                    }
                    request.extend_from_slice(&chunk[..read]);
                    let Some(header_end) = request.windows(4).position(|w| w == b"\r\n\r\n") else {
                        continue;
                    };
                    let headers = String::from_utf8_lossy(&request[..header_end]);
                    let content_len = headers
                        .lines()
                        .find_map(|line| {
                            line.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .and_then(|value| value.trim().parse::<usize>().ok())
                        })
                        .unwrap_or(0);
                    if request.len() >= header_end + 4 + content_len {
                        break;
                    }
                }
                let request = String::from_utf8_lossy(&request);
                let answer = match step {
                    0 => "initial",
                    1 => {
                        // The continuation reopened steer admission: a steer
                        // pushed while the continuation step's request is in
                        // flight must be accepted and injected before the next
                        // model step.
                        let deadline =
                            tokio::time::Instant::now() + std::time::Duration::from_secs(5);
                        let pushed = loop {
                            match push_mailbox.try_push(crate::session::SteerInput {
                                text: "goal steer".into(),
                                images: Vec::new(),
                            }) {
                                Ok(()) => break true,
                                Err(_) if tokio::time::Instant::now() > deadline => break false,
                                Err(_) => {
                                    tokio::time::sleep(std::time::Duration::from_millis(1)).await
                                }
                            }
                        };
                        assert!(
                            pushed,
                            "steer admission must be reopened during goal continuations"
                        );
                        "working"
                    }
                    2 => {
                        assert!(
                            request.contains("goal steer"),
                            "the steer sent during the goal continuation must be \
                             injected before the next model step"
                        );
                        "working"
                    }
                    3 => {
                        server_goal.complete_goal("done").await;
                        "final"
                    }
                    _ => unreachable!("mock server only serves 4 steps"),
                };
                let body = format!(
                    "data: {{\"choices\":[{{\"delta\":{{\"content\":\"{answer}\"}}}}]}}\n\
                     data: [DONE]\n"
                );
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        });

        let mut config = AppConfig {
            default_model: Some("test/model".into()),
            loop_control: Some(LoopControlConfig {
                max_attempts_per_step: 1,
                reserved_context_size: 1_000,
                max_steps_per_turn: 8,
                auto_compact: false,
                compact_keep_last: 4,
                token_counting: "estimated".into(),
                ..Default::default()
            }),
            ..AppConfig::default()
        };
        config.providers.insert(
            "test".into(),
            ProviderConfig {
                provider_type: "openai-chat".into(),
                api_key: Some("token".into()),
                api_key_env: None,
                base_url: Some(base_url),
                custom_headers: HashMap::new(),
                oauth: None,
                first_token_timeout_ms: None,
                request_timeout_ms: None,
                read_timeout_ms: None,
                extra_fields: Default::default(),
            },
        );
        config.models.insert(
            "test/model".into(),
            ModelConfig {
                provider: "test".into(),
                model: "test-model".into(),
                max_context_size: Some(16_000),
                max_output_size: Some(1_000),
                capabilities: Vec::new(),
                display_name: None,
                support_efforts: Vec::new(),
                default_effort: None,
                pricing: None,
                adaptive_thinking: None,
                experimental_adaptive_thinking: false,
                experimental_vision_proxy: false,
                experimental_tool_result_images_as_user_message: false,
                experimental_visible_empty_retries: 0,
                experimental_bad_toolcall_auto_retries: 0,
                experimental_retry_partial_stream_errors: None,
                first_token_timeout_ms: None,
            },
        );
        let (event_tx, _) = mpsc::channel(64);
        let loop_ = AgentLoop::new(
            Arc::new(config),
            Arc::new(ToolRegistry::new()),
            Arc::new(Mutex::new(PermissionChain::new(
                PermissionMode::Auto,
                Vec::new(),
            ))),
            event_tx,
            Arc::new(Mutex::new(HashMap::new())),
        )
        .with_goal_manager(goal_mgr);

        loop_.run_turn(&mut session).await.unwrap();
        server.await.unwrap();
        assert!(!session.steer_mailbox.is_active());
        assert!(session.messages.iter().any(|message| {
            message
                .content
                .iter()
                .any(|content| matches!(content, ChatContent::Text { text } if text == "final"))
        }));
        std::fs::remove_dir_all(workspace).unwrap();
    }

    /// Shared harness for judge-gate integration tests: the mock server
    /// distinguishes judge requests from worker requests by whether the wire
    /// `tools[]` includes `GoalJudge`.
    fn judge_test_config(base_url: String, judge_enabled: bool, max_rejects: u32) -> AppConfig {
        let mut config = AppConfig {
            default_model: Some("test/model".into()),
            loop_control: Some(LoopControlConfig {
                max_attempts_per_step: 1,
                reserved_context_size: 1_000,
                max_steps_per_turn: 12,
                auto_compact: false,
                compact_keep_last: 4,
                token_counting: "estimated".into(),
                ..Default::default()
            }),
            ..AppConfig::default()
        };
        config.goal.judge_enabled = judge_enabled;
        config.goal.judge_max_rejects = max_rejects;
        config.goal.judge_timeout_secs = 20;
        config.providers.insert(
            "test".into(),
            ProviderConfig {
                provider_type: "openai-chat".into(),
                api_key: Some("token".into()),
                api_key_env: None,
                base_url: Some(base_url),
                custom_headers: HashMap::new(),
                oauth: None,
                first_token_timeout_ms: None,
                request_timeout_ms: None,
                read_timeout_ms: None,
                extra_fields: Default::default(),
            },
        );
        config.models.insert(
            "test/model".into(),
            ModelConfig {
                provider: "test".into(),
                model: "test-model".into(),
                max_context_size: Some(64_000),
                max_output_size: Some(1_000),
                capabilities: Vec::new(),
                display_name: None,
                support_efforts: Vec::new(),
                default_effort: None,
                pricing: None,
                adaptive_thinking: None,
                experimental_adaptive_thinking: false,
                experimental_vision_proxy: false,
                experimental_tool_result_images_as_user_message: false,
                experimental_visible_empty_retries: 0,
                experimental_bad_toolcall_auto_retries: 0,
                experimental_retry_partial_stream_errors: None,
                first_token_timeout_ms: None,
            },
        );
        config
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn judge_gate_rejects_then_approves_completion_claims() {
        use kkagent_protocol::goal::GoalBudget;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            // Worker step 1: claims completion via Goal update complete.
            // Judge request 1: rejects with gaps.
            // Worker step 2: claims completion again.
            // Judge request 2: approves.
            // Worker step 3: final summary text (delivery pass).
            for step in 0..5 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                loop {
                    let mut chunk = [0_u8; 16_384];
                    let read = socket.read(&mut chunk).await.unwrap();
                    if read == 0 {
                        break;
                    }
                    request.extend_from_slice(&chunk[..read]);
                    let Some(header_end) = request.windows(4).position(|w| w == b"\r\n\r\n") else {
                        continue;
                    };
                    let headers = String::from_utf8_lossy(&request[..header_end]);
                    let content_len = headers
                        .lines()
                        .find_map(|line| {
                            line.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .and_then(|value| value.trim().parse::<usize>().ok())
                        })
                        .unwrap_or(0);
                    if request.len() >= header_end + 4 + content_len {
                        break;
                    }
                }
                let request = String::from_utf8_lossy(&request);
                let is_judge = request.contains("\"GoalJudge\"");
                let body = if is_judge {
                    if step == 1 {
                        // Judge #1: reject with gaps.
                        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"j1\",\"function\":{\"name\":\"GoalJudge\",\"arguments\":\"{\\\"action\\\":\\\"reject\\\",\\\"gaps\\\":[\\\"test suite never ran\\\"],\\\"summary\\\":\\\"no test output in evidence\\\"}\"}}]}}]}\n\
                         data: [DONE]\n"
                    } else {
                        // Judge #2 (step 3): approve.
                        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"j2\",\"function\":{\"name\":\"GoalJudge\",\"arguments\":\"{\\\"action\\\":\\\"approve\\\",\\\"summary\\\":\\\"evidence covers the objective\\\"}\"}}]}}]}\n\
                         data: [DONE]\n"
                    }
                } else if step == 0 || step == 2 {
                    // Worker claims completion.
                    "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c\",\"function\":{\"name\":\"Goal\",\"arguments\":\"{\\\"action\\\":\\\"update\\\",\\\"status\\\":\\\"complete\\\"}\"}}]}}]}\n\
                     data: [DONE]\n"
                } else {
                    // Final summary after the approved stop_turn delivery.
                    "data: {\"choices\":[{\"delta\":{\"content\":\"final\"}}]}\n\
                     data: [DONE]\n"
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        });

        let goal_mgr = Arc::new(kkagent_protocol::goal::GoalManager::new());
        goal_mgr
            .create_goal("make the tests pass", GoalBudget::default())
            .await;
        let config = judge_test_config(base_url, true, 2);

        // The worker registry must NOT advertise GoalJudge — only the judge
        // agent's requests carry that tool, which is how the mock tells
        // judge requests from worker requests. GoalTool gets the same
        // judge_enabled as the config so `complete` produces the claim.
        let mut tools = ToolRegistry::new();
        tools.register(Arc::new(
            kkagent_tools::builtin::GoalTool::new(goal_mgr.clone())
                .with_judge_enabled(config.goal.judge_enabled),
        ));
        let (event_tx, mut event_rx) = mpsc::channel(128);
        let loop_ = AgentLoop::new(
            Arc::new(config),
            Arc::new(tools),
            Arc::new(Mutex::new(PermissionChain::new(
                PermissionMode::Auto,
                Vec::new(),
            ))),
            event_tx,
            Arc::new(Mutex::new(HashMap::new())),
        )
        .with_goal_manager(goal_mgr.clone());

        let workspace =
            std::env::temp_dir().join(format!("kkagent-judge-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&workspace).unwrap();
        let mut session = Session::new(
            "judge-test".into(),
            workspace.clone(),
            PermissionMode::Auto,
            "test/model".into(),
        );
        session.add_user_message("run the tests".into());

        let events = tokio::spawn(async move {
            let mut judge_events = Vec::new();
            while let Some(evt) = event_rx.recv().await {
                if let AgentEvent::GoalJudge { verdict, .. } = evt {
                    judge_events.push(verdict);
                }
            }
            judge_events
        });

        loop_.run_turn(&mut session).await.unwrap();
        drop(loop_); // close event_tx so the collector task can finish
        server.await.unwrap();
        let judge_events = events.await.unwrap();
        assert_eq!(
            judge_events,
            vec![
                kkagent_protocol::GoalVerdict::Reject,
                kkagent_protocol::GoalVerdict::Approve
            ]
        );

        // The reject feedback reached the working model between the claims.
        assert!(session.messages.iter().any(|m| {
            m.content.iter().any(|c| {
                matches!(
                    c,
                    ChatContent::ToolResult { content, .. }
                        if content.contains("test suite never ran")
                )
            })
        }));
        // The claim no longer sits pending; goal completed and cleared.
        assert!(!session.messages.iter().any(|m| {
            m.content.iter().any(|c| {
                matches!(
                    c,
                    ChatContent::ToolResult { content, .. }
                        if content.contains("pending_verification")
                )
            })
        }));
        assert!(goal_mgr.get_goal().await.is_none());
        // Summary pass output.
        assert!(session.messages.iter().any(|message| {
            message
                .content
                .iter()
                .any(|content| matches!(content, ChatContent::Text { text } if text == "final"))
        }));
        std::fs::remove_dir_all(workspace).unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn judge_gate_blocks_after_reaching_the_reject_limit() {
        use kkagent_protocol::goal::GoalBudget;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            // conn0: worker claim → judge (conn1) rejects → max_rejects=1
            // exhausted → goal blocked + stop_turn/delivery →
            // conn2: worker writes the blocked notice. 3 connections total.
            for step in 0..3 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                loop {
                    let mut chunk = [0_u8; 16_384];
                    let read = socket.read(&mut chunk).await.unwrap();
                    if read == 0 {
                        break;
                    }
                    request.extend_from_slice(&chunk[..read]);
                    let Some(header_end) = request.windows(4).position(|w| w == b"\r\n\r\n") else {
                        continue;
                    };
                    let headers = String::from_utf8_lossy(&request[..header_end]);
                    let content_len = headers
                        .lines()
                        .find_map(|line| {
                            line.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .and_then(|value| value.trim().parse::<usize>().ok())
                        })
                        .unwrap_or(0);
                    if request.len() >= header_end + 4 + content_len {
                        break;
                    }
                }
                let request = String::from_utf8_lossy(&request);
                let is_judge = request.contains("\"GoalJudge\"");
                let body = if is_judge {
                    "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"j\",\"function\":{\"name\":\"GoalJudge\",\"arguments\":\"{\\\"action\\\":\\\"reject\\\",\\\"gaps\\\":[\\\"still no evidence\\\"]}\"}}]}}]}\n\
                     data: [DONE]\n"
                } else if step == 0 {
                    "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c\",\"function\":{\"name\":\"Goal\",\"arguments\":\"{\\\"action\\\":\\\"update\\\",\\\"status\\\":\\\"complete\\\"}\"}}]}}]}\n\
                     data: [DONE]\n"
                } else {
                    "data: {\"choices\":[{\"delta\":{\"content\":\"blocked notice\"}}]}\n\
                     data: [DONE]\n"
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        });

        let goal_mgr = Arc::new(kkagent_protocol::goal::GoalManager::new());
        goal_mgr
            .create_goal("impossible goal", GoalBudget::default())
            .await;
        let config = judge_test_config(base_url, true, 1);

        // The worker registry must NOT advertise GoalJudge — only the judge
        // agent's requests carry that tool, which is how the mock tells
        // judge requests from worker requests.
        let mut tools = ToolRegistry::new();
        tools.register(Arc::new(
            kkagent_tools::builtin::GoalTool::new(goal_mgr.clone())
                .with_judge_enabled(config.goal.judge_enabled),
        ));
        let (event_tx, mut event_rx) = mpsc::channel(128);
        let loop_ = AgentLoop::new(
            Arc::new(config),
            Arc::new(tools),
            Arc::new(Mutex::new(PermissionChain::new(
                PermissionMode::Auto,
                Vec::new(),
            ))),
            event_tx,
            Arc::new(Mutex::new(HashMap::new())),
        )
        .with_goal_manager(goal_mgr.clone());

        let workspace =
            std::env::temp_dir().join(format!("kkagent-judge-cap-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&workspace).unwrap();
        let mut session = Session::new(
            "judge-cap-test".into(),
            workspace.clone(),
            PermissionMode::Auto,
            "test/model".into(),
        );
        session.add_user_message("do the impossible".into());

        let events = tokio::spawn(async move {
            let mut judge_events = Vec::new();
            while let Some(evt) = event_rx.recv().await {
                if let AgentEvent::GoalJudge { verdict, .. } = evt {
                    judge_events.push(verdict);
                }
            }
            judge_events
        });

        loop_.run_turn(&mut session).await.unwrap();
        drop(loop_); // close event_tx so the collector task can finish
        server.await.unwrap();
        let judge_events = events.await.unwrap();
        assert_eq!(judge_events, vec![kkagent_protocol::GoalVerdict::Reject]);

        let goal = goal_mgr
            .get_goal()
            .await
            .expect("blocked goal stays current");
        assert_eq!(goal.status, kkagent_protocol::goal::GoalStatus::Blocked);
        assert_eq!(goal_mgr.judge_rejects().await, 1);
        std::fs::remove_dir_all(workspace).unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn judge_disabled_completes_directly_without_a_judge_call() {
        use kkagent_protocol::goal::GoalBudget;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            // Step 1: claim; Step 2: summary. No judge request must arrive.
            for step in 0..2 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                loop {
                    let mut chunk = [0_u8; 16_384];
                    let read = socket.read(&mut chunk).await.unwrap();
                    if read == 0 {
                        break;
                    }
                    request.extend_from_slice(&chunk[..read]);
                    let Some(header_end) = request.windows(4).position(|w| w == b"\r\n\r\n") else {
                        continue;
                    };
                    let headers = String::from_utf8_lossy(&request[..header_end]);
                    let content_len = headers
                        .lines()
                        .find_map(|line| {
                            line.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .and_then(|value| value.trim().parse::<usize>().ok())
                        })
                        .unwrap_or(0);
                    if request.len() >= header_end + 4 + content_len {
                        break;
                    }
                }
                let body = if step == 0 {
                    "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c\",\"function\":{\"name\":\"Goal\",\"arguments\":\"{\\\"action\\\":\\\"update\\\",\\\"status\\\":\\\"complete\\\"}\"}}]}}]}\n\
                     data: [DONE]\n"
                } else {
                    "data: {\"choices\":[{\"delta\":{\"content\":\"final\"}}]}\n\
                     data: [DONE]\n"
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        });

        let goal_mgr = Arc::new(kkagent_protocol::goal::GoalManager::new());
        goal_mgr
            .create_goal("quick goal", GoalBudget::default())
            .await;
        let config = judge_test_config(base_url, false, 2);

        let mut tools = ToolRegistry::new();
        tools.register(Arc::new(kkagent_tools::builtin::GoalTool::new(
            goal_mgr.clone(),
        )));
        let (event_tx, mut event_rx) = mpsc::channel(64);
        let loop_ = AgentLoop::new(
            Arc::new(config),
            Arc::new(tools),
            Arc::new(Mutex::new(PermissionChain::new(
                PermissionMode::Auto,
                Vec::new(),
            ))),
            event_tx,
            Arc::new(Mutex::new(HashMap::new())),
        )
        .with_goal_manager(goal_mgr.clone());

        let workspace =
            std::env::temp_dir().join(format!("kkagent-nojudge-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&workspace).unwrap();
        let mut session = Session::new(
            "nojudge-test".into(),
            workspace.clone(),
            PermissionMode::Auto,
            "test/model".into(),
        );
        session.add_user_message("go".into());

        let events = tokio::spawn(async move {
            let mut judge_events = Vec::new();
            while let Some(evt) = event_rx.recv().await {
                if let AgentEvent::GoalJudge { .. } = evt {
                    judge_events.push(());
                }
            }
            judge_events
        });

        loop_.run_turn(&mut session).await.unwrap();
        drop(loop_); // close event_tx so the collector task can finish
        server.await.unwrap();
        assert!(events.await.unwrap().is_empty(), "no judge must run");
        assert!(
            goal_mgr.get_goal().await.is_none(),
            "legacy direct complete"
        );
        std::fs::remove_dir_all(workspace).unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn many_tool_steps_complete_without_recursive_stack_growth() {
        const TOOL_STEPS: usize = 32;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            for step in 0..=TOOL_STEPS {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = [0_u8; 16_384];
                let _ = socket.read(&mut request).await.unwrap();
                let body = if step < TOOL_STEPS {
                    format!(
                        "data: {{\"choices\":[{{\"delta\":{{\"tool_calls\":[{{\"index\":0,\"id\":\"call-{step}\",\"function\":{{\"name\":\"MissingTool\",\"arguments\":\"{{\\\"step\\\":{step}}}\"}}}}]}}}}]}}\n\
                         data: [DONE]\n"
                    )
                } else {
                    "data: {\"choices\":[{\"delta\":{\"content\":\"completed\"}}]}\n\
                     data: [DONE]\n"
                        .into()
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        });

        let mut config = AppConfig {
            default_model: Some("test/model".into()),
            loop_control: Some(LoopControlConfig {
                max_attempts_per_step: 1,
                reserved_context_size: 1_000,
                max_steps_per_turn: 40,
                auto_compact: false,
                compact_keep_last: 4,
                token_counting: "estimated".into(),
                ..Default::default()
            }),
            ..AppConfig::default()
        };
        config.providers.insert(
            "test".into(),
            ProviderConfig {
                provider_type: "openai-chat".into(),
                api_key: Some("token".into()),
                api_key_env: None,
                base_url: Some(base_url),
                custom_headers: HashMap::new(),
                oauth: None,
                first_token_timeout_ms: None,
                request_timeout_ms: None,
                read_timeout_ms: None,
                extra_fields: Default::default(),
            },
        );
        config.models.insert(
            "test/model".into(),
            ModelConfig {
                provider: "test".into(),
                model: "test-model".into(),
                max_context_size: Some(1_000_000),
                max_output_size: Some(1_000),
                capabilities: vec!["tool_use".into()],
                display_name: None,
                support_efforts: Vec::new(),
                default_effort: None,
                pricing: None,
                adaptive_thinking: None,
                experimental_adaptive_thinking: false,
                experimental_vision_proxy: false,
                experimental_tool_result_images_as_user_message: false,
                experimental_visible_empty_retries: 0,
                experimental_bad_toolcall_auto_retries: 0,
                experimental_retry_partial_stream_errors: None,
                first_token_timeout_ms: None,
            },
        );
        let (event_tx, _) = mpsc::channel(512);
        let loop_ = AgentLoop::new(
            Arc::new(config),
            Arc::new(ToolRegistry::new()),
            Arc::new(Mutex::new(PermissionChain::new(
                PermissionMode::Auto,
                Vec::new(),
            ))),
            event_tx,
            Arc::new(Mutex::new(HashMap::new())),
        );
        let workspace =
            std::env::temp_dir().join(format!("kkagent-many-steps-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&workspace).unwrap();
        let mut session = Session::new(
            "many-steps-test".into(),
            workspace.clone(),
            PermissionMode::Auto,
            "test/model".into(),
        );
        session.add_user_message("keep working".into());

        loop_.run_turn(&mut session).await.unwrap();
        server.await.unwrap();
        assert!(session.messages.iter().any(|message| {
            message
                .content
                .iter()
                .any(|content| matches!(content, ChatContent::Text { text } if text == "completed"))
        }));
        std::fs::remove_dir_all(workspace).unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn visible_empty_after_tool_result_is_retried_when_experimental_flag_is_enabled() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let bodies = [
                "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call-1\",\"function\":{\"name\":\"MissingTool\",\"arguments\":\"{}\"}}]}}]}\n\
                 data: [DONE]\n",
                "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"still thinking\"}}]}\n\
                 data: [DONE]\n",
                "data: {\"choices\":[{\"delta\":{\"content\":\"completed after retry\"}}]}\n\
                 data: [DONE]\n",
            ];
            for body in bodies {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = [0_u8; 16_384];
                let _ = socket.read(&mut request).await.unwrap();
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        });

        let mut config = AppConfig {
            default_model: Some("test/model".into()),
            loop_control: Some(LoopControlConfig {
                max_attempts_per_step: 1,
                reserved_context_size: 1_000,
                max_steps_per_turn: 4,
                auto_compact: false,
                compact_keep_last: 4,
                token_counting: "estimated".into(),
                ..Default::default()
            }),
            ..AppConfig::default()
        };
        config.providers.insert(
            "test".into(),
            ProviderConfig {
                provider_type: "openai-chat".into(),
                api_key: Some("token".into()),
                api_key_env: None,
                base_url: Some(base_url),
                custom_headers: HashMap::new(),
                oauth: None,
                first_token_timeout_ms: None,
                request_timeout_ms: None,
                read_timeout_ms: None,
                extra_fields: Default::default(),
            },
        );
        config.models.insert(
            "test/model".into(),
            ModelConfig {
                provider: "test".into(),
                model: "test-model".into(),
                max_context_size: Some(16_000),
                max_output_size: Some(1_000),
                capabilities: vec!["tool_use".into()],
                display_name: None,
                support_efforts: Vec::new(),
                default_effort: None,
                pricing: None,
                adaptive_thinking: None,
                experimental_adaptive_thinking: false,
                experimental_vision_proxy: false,
                experimental_tool_result_images_as_user_message: false,
                experimental_visible_empty_retries: 1,
                experimental_bad_toolcall_auto_retries: 0,
                experimental_retry_partial_stream_errors: None,
                first_token_timeout_ms: None,
            },
        );
        let (event_tx, _) = mpsc::channel(64);
        let loop_ = AgentLoop::new(
            Arc::new(config),
            Arc::new(ToolRegistry::new()),
            Arc::new(Mutex::new(PermissionChain::new(
                PermissionMode::Auto,
                Vec::new(),
            ))),
            event_tx,
            Arc::new(Mutex::new(HashMap::new())),
        );
        let workspace = std::env::temp_dir().join(format!(
            "kkagent-visible-empty-retry-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&workspace).unwrap();
        let mut session = Session::new(
            "visible-empty-retry-test".into(),
            workspace.clone(),
            PermissionMode::Auto,
            "test/model".into(),
        );
        session.add_user_message("use a tool, then finish".into());

        loop_.run_turn(&mut session).await.unwrap();
        server.await.unwrap();
        assert!(session.messages.iter().any(|message| {
            message.content.iter().any(
                |content| matches!(content, ChatContent::Text { text } if text == "completed after retry"),
            )
        }));
        assert!(!session.messages.iter().any(|message| {
            message.content.iter().any(
                |content| matches!(content, ChatContent::Thinking { thinking } if thinking == "still thinking"),
            )
        }));
        assert_eq!(
            session
                .messages
                .iter()
                .flat_map(|message| &message.content)
                .filter(|content| matches!(content, ChatContent::ToolResult { .. }))
                .count(),
            1,
            "the recovery retry must not execute the completed tool again"
        );
        std::fs::remove_dir_all(workspace).unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn retries_partial_stream_errors_by_default_in_headless_mode() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let partial =
                "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"partial thinking\"}}]}\n\n";
            let complete =
                "data: {\"choices\":[{\"delta\":{\"content\":\"recovered output\"}}]}\n\n\
                            data: [DONE]\n\n";
            for (body, truncated) in [(partial, true), (complete, false)] {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = [0_u8; 16_384];
                let _ = socket.read(&mut request).await.unwrap();
                let content_length = body.len() + if truncated { 128 } else { 0 };
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {content_length}\r\nconnection: close\r\n\r\n{body}"
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        });

        let mut config = AppConfig {
            default_model: Some("test/model".into()),
            loop_control: Some(LoopControlConfig {
                max_attempts_per_step: 2,
                retry_base_seconds: 0,
                reserved_context_size: 1_000,
                max_steps_per_turn: 4,
                auto_compact: false,
                compact_keep_last: 4,
                token_counting: "estimated".into(),
                ..Default::default()
            }),
            ..AppConfig::default()
        };
        config.providers.insert(
            "test".into(),
            ProviderConfig {
                provider_type: "openai-chat".into(),
                api_key: Some("token".into()),
                api_key_env: None,
                base_url: Some(base_url),
                custom_headers: HashMap::new(),
                oauth: None,
                first_token_timeout_ms: None,
                request_timeout_ms: None,
                read_timeout_ms: None,
                extra_fields: Default::default(),
            },
        );
        config.models.insert(
            "test/model".into(),
            ModelConfig {
                provider: "test".into(),
                model: "test-model".into(),
                max_context_size: Some(16_000),
                max_output_size: Some(1_000),
                capabilities: vec!["tool_use".into()],
                display_name: None,
                support_efforts: Vec::new(),
                default_effort: None,
                pricing: None,
                adaptive_thinking: None,
                experimental_adaptive_thinking: false,
                experimental_vision_proxy: false,
                experimental_tool_result_images_as_user_message: false,
                experimental_visible_empty_retries: 0,
                experimental_bad_toolcall_auto_retries: 0,
                experimental_retry_partial_stream_errors: None,
                first_token_timeout_ms: None,
            },
        );
        let (event_tx, mut event_rx) = mpsc::channel(64);
        let loop_ = AgentLoop::new(
            Arc::new(config),
            Arc::new(ToolRegistry::new()),
            Arc::new(Mutex::new(PermissionChain::new(
                PermissionMode::Auto,
                Vec::new(),
            ))),
            event_tx,
            Arc::new(Mutex::new(HashMap::new())),
        )
        .with_headless_mode(true);
        let workspace = std::env::temp_dir().join(format!(
            "kkagent-partial-stream-retry-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&workspace).unwrap();
        let mut session = Session::new(
            "partial-stream-retry-test".into(),
            workspace.clone(),
            PermissionMode::Auto,
            "test/model".into(),
        );
        session.add_user_message("finish the response".into());

        loop_.run_turn(&mut session).await.unwrap();
        server.await.unwrap();

        let events: Vec<_> = std::iter::from_fn(|| event_rx.try_recv().ok()).collect();
        assert!(events.iter().any(|event| matches!(
            event,
            AgentEvent::LlmRetry {
                retry_number: 1,
                ..
            }
        )));
        let message_deltas: String = events
            .iter()
            .filter_map(|event| match event {
                AgentEvent::MessageDelta { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(message_deltas, "recovered output");
        assert!(!events.iter().any(|event| matches!(
            event,
            AgentEvent::ThinkingDelta { text, .. } if text.contains("partial thinking")
        )));
        assert!(session.messages.iter().any(|message| {
            message.content.iter().any(
                |content| matches!(content, ChatContent::Text { text } if text == "recovered output"),
            )
        }));
        assert!(!session.messages.iter().any(|message| {
            message.content.iter().any(
                |content| matches!(content, ChatContent::Thinking { thinking } if thinking.contains("partial thinking")),
            )
        }));
        std::fs::remove_dir_all(workspace).unwrap();
    }

    #[tokio::test]
    async fn provider_argument_object_error_rolls_back_and_stops_without_retry() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0_u8; 8192];
            let _ = socket.read(&mut request).await.unwrap();
            let body = "status_code=400, Assistant tool call functions.BadTool:0.arguments must be a JSON object.";
            let response = format!(
                "HTTP/1.1 400 Bad Request\r\ncontent-type: text/plain\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        });

        let mut config = AppConfig {
            default_model: Some("test/model".into()),
            loop_control: Some(LoopControlConfig {
                max_attempts_per_step: 3,
                reserved_context_size: 1_000,
                max_steps_per_turn: 4,
                auto_compact: true,
                compact_keep_last: 4,
                token_counting: "estimated".into(),
                ..Default::default()
            }),
            ..AppConfig::default()
        };
        config.providers.insert(
            "test".into(),
            ProviderConfig {
                provider_type: "openai-chat".into(),
                api_key: Some("token".into()),
                api_key_env: None,
                base_url: Some(base_url),
                custom_headers: HashMap::new(),
                oauth: None,
                first_token_timeout_ms: None,
                request_timeout_ms: None,
                read_timeout_ms: None,
                extra_fields: Default::default(),
            },
        );
        config.models.insert(
            "test/model".into(),
            ModelConfig {
                provider: "test".into(),
                model: "test-model".into(),
                max_context_size: Some(16_000),
                max_output_size: Some(1_000),
                capabilities: vec!["tool_use".into()],
                display_name: None,
                support_efforts: Vec::new(),
                default_effort: None,
                pricing: None,
                adaptive_thinking: None,
                experimental_adaptive_thinking: false,
                experimental_vision_proxy: false,
                experimental_tool_result_images_as_user_message: false,
                experimental_visible_empty_retries: 0,
                experimental_bad_toolcall_auto_retries: 0,
                experimental_retry_partial_stream_errors: None,
                first_token_timeout_ms: None,
            },
        );
        let (event_tx, mut event_rx) = mpsc::channel(64);
        let loop_ = AgentLoop::new(
            Arc::new(config),
            Arc::new(ToolRegistry::new()),
            Arc::new(Mutex::new(PermissionChain::new(
                PermissionMode::Auto,
                Vec::new(),
            ))),
            event_tx,
            Arc::new(Mutex::new(HashMap::new())),
        );
        let workspace =
            std::env::temp_dir().join(format!("kkagent-tool-rollback-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&workspace).unwrap();
        let mut session = Session::new(
            "tool-rollback-test".into(),
            workspace.clone(),
            PermissionMode::Auto,
            "test/model".into(),
        );
        session.messages = vec![
            ChatMessage {
                role: "user".into(),
                content: vec![ChatContent::Text {
                    text: "do work".into(),
                }],
                tools: None,
            },
            ChatMessage {
                role: "assistant".into(),
                content: vec![ChatContent::ToolUse {
                    id: "functions.BadTool:0".into(),
                    name: "BadTool".into(),
                    input: serde_json::Value::Null,
                }],
                tools: None,
            },
            ChatMessage {
                role: "user".into(),
                content: vec![ChatContent::ToolResult {
                    tool_use_id: "functions.BadTool:0".into(),
                    content: "invalid arguments".into(),
                    is_error: true,
                }],
                tools: None,
            },
        ];

        loop_.run_turn(&mut session).await.unwrap();
        server.await.unwrap();
        assert_eq!(session.messages.len(), 1);
        assert!(session.transcript_rewrite_required);
        let mut recovery_errors = Vec::new();
        let mut saw_idle = false;
        let mut saw_turn_end = false;
        while let Ok(event) = event_rx.try_recv() {
            match event {
                AgentEvent::Error { message, .. } => recovery_errors.push(message),
                AgentEvent::StatusUpdate {
                    status: SessionStatus::Idle,
                    ..
                } => saw_idle = true,
                AgentEvent::TurnEnd { .. } => saw_turn_end = true,
                _ => {}
            }
        }
        assert_eq!(recovery_errors.len(), 1);
        assert!(recovery_errors[0].contains("discarded that micro-step"));
        assert!(saw_idle);
        assert!(saw_turn_end);
        std::fs::remove_dir_all(workspace).unwrap();
    }

    struct ProbingTool {
        probe: std::sync::Arc<dyn Fn() + Send + Sync>,
    }

    #[async_trait::async_trait]
    impl kkagent_tools::Tool for ProbingTool {
        fn name(&self) -> &str {
            "Probe"
        }
        fn description(&self) -> &str {
            "records a probe observation"
        }
        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({
                "type": "object",
                "properties": {},
            })
        }
        fn read_only(&self) -> bool {
            true
        }
        async fn execute(
            &self,
            _input: serde_json::Value,
            _ctx: &kkagent_tools::ToolContext,
        ) -> anyhow::Result<kkagent_tools::ToolOutput> {
            (self.probe)();
            Ok(kkagent_tools::ToolOutput::success("probed"))
        }
    }

    fn sse(body: &str) -> String {
        format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    struct StubAgentTool;

    #[async_trait::async_trait]
    impl kkagent_tools::Tool for StubAgentTool {
        fn name(&self) -> &str {
            "Agent"
        }
        fn description(&self) -> &str {
            "stub sub-agent launcher"
        }
        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object", "properties": {}})
        }
        fn read_only(&self) -> bool {
            true
        }
        async fn execute(
            &self,
            _input: serde_json::Value,
            _ctx: &kkagent_tools::ToolContext,
        ) -> anyhow::Result<kkagent_tools::ToolOutput> {
            Ok(kkagent_tools::ToolOutput::success("sub-agent started"))
        }
    }

    /// Regression: the swarm-mode reminder raised by the first `Agent` call was
    /// recorded BEFORE that call's tool_result, i.e. between the assistant
    /// `tool_use` and its result. Providers reject that order with HTTP 400
    /// "No tool output found for function call ...", and it was persisted, so
    /// the session never worked again.
    #[tokio::test]
    async fn swarm_reminder_is_recorded_after_the_agent_tool_result() {
        let round1 = sse(&[
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call-agent\",\"type\":\"function\",\"function\":{\"name\":\"Agent\",\"arguments\":\"{}\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: [DONE]\n\n",
        ]
        .concat());
        let round2 = sse(&[
            "data: {\"choices\":[{\"delta\":{\"content\":\"waiting for the sub-agent\"}}]}\n\n",
            "data: [DONE]\n\n",
        ]
        .concat());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut round = 0;
            while let Ok((mut socket, _)) = listener.accept().await {
                round += 1;
                let mut buf = vec![0u8; 16_384];
                let _ = tokio::time::timeout(std::time::Duration::from_secs(2), async {
                    use tokio::io::AsyncReadExt;
                    let _ = socket.read(&mut buf).await;
                })
                .await;
                let response = if round == 1 { &round1 } else { &round2 };
                use tokio::io::AsyncWriteExt;
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        });

        let mut config = AppConfig {
            default_model: Some("test/model".into()),
            loop_control: Some(kkagent_config::LoopControlConfig {
                max_attempts_per_step: 1,
                max_steps_per_turn: 10,
                auto_compact: false,
                ..Default::default()
            }),
            ..AppConfig::default()
        };
        config.providers.insert(
            "test".into(),
            ProviderConfig {
                provider_type: "openai-chat".into(),
                api_key: Some("token".into()),
                api_key_env: None,
                base_url: Some(format!("http://{addr}")),
                custom_headers: HashMap::new(),
                oauth: None,
                first_token_timeout_ms: None,
                request_timeout_ms: None,
                read_timeout_ms: None,
                extra_fields: Default::default(),
            },
        );
        config.models.insert(
            "test/model".into(),
            ModelConfig {
                provider: "test".into(),
                model: "test-model".into(),
                max_context_size: Some(16_000),
                max_output_size: Some(1_000),
                capabilities: vec!["tool_use".into()],
                display_name: None,
                support_efforts: Vec::new(),
                default_effort: None,
                pricing: None,
                adaptive_thinking: None,
                experimental_adaptive_thinking: false,
                experimental_vision_proxy: false,
                experimental_tool_result_images_as_user_message: false,
                experimental_visible_empty_retries: 0,
                experimental_bad_toolcall_auto_retries: 0,
                experimental_retry_partial_stream_errors: None,
                first_token_timeout_ms: None,
            },
        );
        let mut registry = kkagent_tools::ToolRegistry::new();
        registry.register(Arc::new(StubAgentTool));
        let (event_tx, _event_rx) = mpsc::channel(256);
        let loop_ = AgentLoop::new(
            Arc::new(config),
            Arc::new(registry),
            Arc::new(Mutex::new(PermissionChain::new(
                PermissionMode::Auto,
                Vec::new(),
            ))),
            event_tx,
            Arc::new(Mutex::new(HashMap::new())),
        );
        let workspace =
            std::env::temp_dir().join(format!("kkagent-swarm-order-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&workspace).unwrap();
        let mut session = Session::new(
            "swarm-order-test".into(),
            workspace.clone(),
            PermissionMode::Auto,
            "test/model".into(),
        );
        session.add_user_message("delegate this".into());

        loop_.run_turn(&mut session).await.unwrap();
        server.abort();

        let tool_use_at = session
            .messages
            .iter()
            .position(|message| {
                message.role == "assistant"
                    && message
                        .content
                        .iter()
                        .any(|block| matches!(block, ChatContent::ToolUse { .. }))
            })
            .expect("assistant tool_use recorded");
        let result_message = &session.messages[tool_use_at + 1];
        assert!(
            result_message.content.iter().any(|block| matches!(
                block,
                ChatContent::ToolResult { tool_use_id, .. } if tool_use_id == "call-agent"
            )),
            "the tool_result must directly follow its tool_use, got {result_message:?}"
        );
        let reminder = session
            .messages
            .get(tool_use_at + 2)
            .expect("swarm reminder recorded after the results");
        assert!(
            reminder.content.iter().any(|block| matches!(
                block,
                ChatContent::Text { text } if text.contains("Swarm mode is active")
            )),
            "reminder must follow the results, got {reminder:?}"
        );
        std::fs::remove_dir_all(workspace).unwrap();
    }

    /// Per-message persistence: within a running turn, every complete message
    /// (assistant step, tool result) must already be in the transcript DB at
    /// the moment the next step executes — the crash-recovery contract.
    #[tokio::test]
    async fn per_message_transcript_persistence_within_turn() {
        // Round 1: text + tool_use (chunked stream).
        let round1 = sse(&[
            "data: {\"choices\":[{\"delta\":{\"content\":\"running probe\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call-1\",\"type\":\"function\",\"function\":{\"name\":\"Probe\",\"arguments\":\"{}\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: [DONE]\n\n",
        ].concat());
        // Round 2: final text.
        let round2 = sse(&[
            "data: {\"choices\":[{\"delta\":{\"content\":\"all done\"}}]}\n\n",
            "data: [DONE]\n\n",
        ]
        .concat());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut round = 0;
            while let Ok((mut socket, _)) = listener.accept().await {
                round += 1;
                let mut buf = vec![0u8; 8192];
                let _ = tokio::time::timeout(std::time::Duration::from_secs(2), async {
                    use tokio::io::AsyncReadExt;
                    let _ = socket.read(&mut buf).await;
                })
                .await;
                let response = if round == 1 {
                    round1.clone()
                } else {
                    round2.clone()
                };
                use tokio::io::AsyncWriteExt;
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        });

        let mut config = AppConfig {
            default_model: Some("test/model".into()),
            loop_control: Some(kkagent_config::LoopControlConfig {
                max_attempts_per_step: 3,
                max_steps_per_turn: 10,
                auto_compact: false,
                ..Default::default()
            }),
            ..AppConfig::default()
        };
        config.providers.insert(
            "test".into(),
            ProviderConfig {
                provider_type: "openai-chat".into(),
                api_key: Some("token".into()),
                api_key_env: None,
                base_url: Some(format!("http://{addr}")),
                custom_headers: HashMap::new(),
                oauth: None,
                first_token_timeout_ms: None,
                request_timeout_ms: None,
                read_timeout_ms: None,
                extra_fields: Default::default(),
            },
        );
        config.models.insert(
            "test/model".into(),
            ModelConfig {
                provider: "test".into(),
                model: "test-model".into(),
                max_context_size: Some(16_000),
                max_output_size: Some(1_000),
                capabilities: vec!["tool_use".into()],
                display_name: None,
                support_efforts: Vec::new(),
                default_effort: None,
                pricing: None,
                adaptive_thinking: None,
                experimental_adaptive_thinking: false,
                experimental_vision_proxy: false,
                experimental_tool_result_images_as_user_message: false,
                experimental_visible_empty_retries: 0,
                experimental_bad_toolcall_auto_retries: 0,
                experimental_retry_partial_stream_errors: None,
                first_token_timeout_ms: None,
            },
        );
        let config = Arc::new(config);

        let db = crate::transcript::TranscriptDb::open_in_memory().unwrap();

        // Probe runs inside the tool-execution step: assert the DB already
        // contains the user prompt + the complete assistant step (with
        // thinking, text and tool_use) — chunk-level data never lands, but
        // complete messages do.
        let seen_in_db = Arc::new(std::sync::Mutex::new(Vec::<(String, usize)>::new()));
        let seen_clone = seen_in_db.clone();
        let db_for_probe = db.clone();
        let probe = Arc::new(move || {
            let records = db_for_probe
                .load_messages("persist-step-test")
                .expect("db read in probe");
            let summary: Vec<(String, usize)> = records
                .iter()
                .map(|r| (r.role.clone(), r.content_json.len()))
                .collect();
            *seen_clone.lock().unwrap() = summary;
        });

        let mut registry = kkagent_tools::ToolRegistry::new();
        registry.register(Arc::new(ProbingTool { probe }));

        let (event_tx, mut event_rx) = mpsc::channel(256);
        let loop_ = AgentLoop::new(
            config,
            Arc::new(registry),
            Arc::new(Mutex::new(PermissionChain::new(
                PermissionMode::Auto,
                Vec::new(),
            ))),
            event_tx,
            Arc::new(Mutex::new(HashMap::new())),
        )
        .with_transcript_db(db.clone());

        let workspace =
            std::env::temp_dir().join(format!("kkagent-persist-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&workspace).unwrap();
        db.create_session(
            "persist-step-test",
            "test/model",
            workspace.to_str().unwrap(),
        )
        .unwrap();
        let mut session = Session::new(
            "persist-step-test".into(),
            workspace.clone(),
            PermissionMode::Auto,
            "test/model".into(),
        );
        session.add_user_message("go".into());

        loop_.run_turn(&mut session).await.unwrap();
        server.abort();

        // Diagnostic: if the mid-turn probe never fired, dump the event log.
        let mut events: Vec<String> = Vec::new();
        while let Ok(event) = event_rx.try_recv() {
            let discriminant = match event {
                AgentEvent::ThinkingDelta { .. } => "ThinkingDelta",
                AgentEvent::MessageDelta { .. } => "MessageDelta",
                AgentEvent::ToolCall { ref tool_name, .. } => {
                    events.push(format!("ToolCall:{tool_name}"));
                    continue;
                }
                AgentEvent::ToolResult { .. } => "ToolResult",
                AgentEvent::TurnEnd { .. } => "TurnEnd",
                AgentEvent::Error { ref message, .. } => {
                    events.push(format!("Error:{message}"));
                    continue;
                }
                AgentEvent::StatusUpdate { .. } => "StatusUpdate",
                _ => "Other",
            };
            events.push(discriminant.into());
        }
        assert!(
            events.iter().any(|e| e.starts_with("ToolCall")),
            "probe tool was never called; events: {events:?}"
        );

        // During the tool step the DB held user + assistant(tool_use).
        let mid_turn = seen_in_db.lock().unwrap().clone();
        assert!(
            mid_turn.len() >= 2,
            "assistant step must be persisted before tool executes, got {mid_turn:?}"
        );
        assert_eq!(mid_turn[0].0, "user");
        assert_eq!(mid_turn[1].0, "assistant");
        assert!(
            mid_turn[1].1 > 50,
            "assistant step must contain full content, got len {}",
            mid_turn[1].1
        );

        // After the turn, DB also holds the tool result and final assistant.
        let final_records = db.load_messages("persist-step-test").unwrap();
        let roles: Vec<&str> = final_records.iter().map(|r| r.role.as_str()).collect();
        assert_eq!(roles, vec!["user", "assistant", "user", "assistant"]);
        assert!(final_records[1].content_json.contains("running probe"));
        assert!(final_records[1].content_json.contains("call-1"));
        assert!(final_records[1].content_json.contains("Probe"));
        assert!(final_records[2].content_json.contains("call-1"));
        assert!(final_records[3].content_json.contains("all done"));
        std::fs::remove_dir_all(workspace).unwrap();
    }

    #[test]
    fn plan_tools_are_always_visible_for_cache_stability() {
        use super::*;

        let workspace =
            std::env::temp_dir().join(format!("kkagent-plan-gate-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&workspace).unwrap();
        // Unique id: Session::new registers into the real session store, and a
        // fixed id would reuse metadata (plan_mode=true) left by a prior run.
        let mut session = Session::new(
            format!("plan-gate-{}", uuid::Uuid::new_v4()),
            workspace.clone(),
            PermissionMode::Auto,
            "missing/model".into(),
        );

        // Ordinary (non-plan) session: WritePlan / ExitPlanMode stay visible.
        // Toggling them with plan mode would rewrite the serialized tools[]
        // prefix (and the OpenAI prompt_cache_key) and bust the prompt cache.
        assert!(tool_allowed(&session, "WritePlan"));
        assert!(tool_allowed(&session, "ExitPlanMode"));
        assert!(tool_allowed(&session, "Read"));
        assert!(tool_allowed(&session, "SelectTools"));
        assert!(tool_allowed(&session, "EnterPlanMode"));

        // Plan mode must not change tool visibility at all.
        session.set_plan_mode_persisted(true).unwrap();
        assert!(tool_allowed(&session, "WritePlan"));
        assert!(tool_allowed(&session, "ExitPlanMode"));

        std::fs::remove_dir_all(workspace).unwrap();
    }

    #[test]
    fn prompt_cache_key_is_stable_and_limited_to_supported_openai_endpoints() {
        let official: kkagent_config::ProviderConfig = serde_json::from_value(
            serde_json::json!({"type": "openai", "base_url": "https://api.openai.com/v1"}),
        )
        .unwrap();
        let custom: kkagent_config::ProviderConfig = serde_json::from_value(
            serde_json::json!({"type": "openai", "base_url": "https://gateway.example/v1"}),
        )
        .unwrap();
        let anthropic: kkagent_config::ProviderConfig =
            serde_json::from_value(serde_json::json!({"type": "anthropic"})).unwrap();
        let plain_model: kkagent_config::ModelConfig =
            serde_json::from_value(serde_json::json!({"provider": "p", "model": "gpt-test"}))
                .unwrap();
        let opted_in_model: kkagent_config::ModelConfig =
            serde_json::from_value(serde_json::json!({
                "provider": "p",
                "model": "gpt-test",
                "capabilities": ["prompt_cache_key"]
            }))
            .unwrap();
        let plain = ModelCapability::from_model(&plain_model);
        let opted_in = ModelCapability::from_model(&opted_in_model);
        let tools = vec![ToolDef {
            name: "Read".into(),
            description: "Read a file".into(),
            input_schema: serde_json::json!({"type": "object"}),
        }];

        let first = openai_prompt_cache_key(&official, &plain, "gpt-test", "system", &tools)
            .expect("official OpenAI endpoint should get a cache key");
        let second = openai_prompt_cache_key(&official, &plain, "gpt-test", "system", &tools)
            .expect("same prefix should get a cache key");
        assert_eq!(first, second);
        assert!(first.starts_with("kkagent:"));
        assert_eq!(first.len(), "kkagent:".len() + 32);

        assert!(openai_prompt_cache_key(&custom, &plain, "gpt-test", "system", &tools).is_none());
        assert!(
            openai_prompt_cache_key(&custom, &opted_in, "gpt-test", "system", &tools).is_some()
        );
        assert!(
            openai_prompt_cache_key(&anthropic, &opted_in, "gpt-test", "system", &tools).is_none()
        );
        assert_ne!(
            first,
            openai_prompt_cache_key(&official, &plain, "gpt-test", "changed", &tools).unwrap()
        );
    }

    /// The `/effort` override chosen for a session must reach the request
    /// even when the model and the global config both declare something else.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_session_thinking_override_reaches_the_request() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let captured: Arc<std::sync::Mutex<Vec<String>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let captured_server = Arc::clone(&captured);
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0_u8; 16_384];
            let count = socket.read(&mut request).await.unwrap();
            let text = String::from_utf8_lossy(&request[..count]).to_string();
            captured_server.lock().unwrap().push(text);
            let body = "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\ndata: [DONE]\n";
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        });

        let mut config = AppConfig {
            default_model: Some("test/model".into()),
            ..Default::default()
        };
        config.thinking = Some(kkagent_config::ThinkingConfig {
            enabled: true,
            effort: Some("high".into()),
            keep: None,
        });
        config.providers.insert(
            "test".into(),
            ProviderConfig {
                provider_type: "openai-chat".into(),
                api_key: Some("token".into()),
                api_key_env: None,
                base_url: Some(base_url),
                custom_headers: HashMap::new(),
                oauth: None,
                first_token_timeout_ms: None,
                request_timeout_ms: None,
                read_timeout_ms: None,
                extra_fields: Default::default(),
            },
        );
        config.models.insert(
            "test/model".into(),
            ModelConfig {
                provider: "test".into(),
                model: "gpt-test".into(),
                max_context_size: Some(1_000_000),
                max_output_size: Some(1_000),
                capabilities: vec!["tool_use".into()],
                display_name: None,
                support_efforts: vec!["low".into(), "medium".into(), "max".into()],
                default_effort: Some("medium".into()),
                pricing: None,
                adaptive_thinking: None,
                experimental_adaptive_thinking: false,
                experimental_vision_proxy: false,
                experimental_tool_result_images_as_user_message: false,
                experimental_visible_empty_retries: 0,
                experimental_bad_toolcall_auto_retries: 0,
                experimental_retry_partial_stream_errors: None,
                first_token_timeout_ms: None,
            },
        );
        let (event_tx, _) = mpsc::channel(64);
        let loop_ = AgentLoop::new(
            Arc::new(config),
            Arc::new(ToolRegistry::new()),
            Arc::new(Mutex::new(PermissionChain::new(
                PermissionMode::Auto,
                Vec::new(),
            ))),
            event_tx,
            Arc::new(Mutex::new(HashMap::new())),
        );
        let workspace =
            std::env::temp_dir().join(format!("kkagent-effort-session-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&workspace).unwrap();
        let mut session = Session::new(
            "effort-session-test".into(),
            workspace.clone(),
            PermissionMode::Auto,
            "test/model".into(),
        );
        // The session override beats both the model default (`medium`) and the
        // global `[thinking].effort` (`high`).
        session.set_thinking_override(Some(kkagent_config::ThinkingConfig {
            enabled: true,
            effort: Some("max".into()),
            keep: None,
        }));
        session.add_user_message("hello".into());

        loop_.run_turn(&mut session).await.unwrap();
        server.await.unwrap();
        let captured = captured.lock().unwrap();
        let request = captured
            .last()
            .expect("server should have captured a request");
        assert!(
            request.contains("\"reasoning_effort\":\"max\""),
            "the session override must reach the request, got: {request}"
        );
        std::fs::remove_dir_all(workspace).unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn model_default_effort_enables_thinking_without_global_config() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let captured: Arc<std::sync::Mutex<Vec<String>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let captured_server = Arc::clone(&captured);
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0_u8; 16_384];
            let count = socket.read(&mut request).await.unwrap();
            let text = String::from_utf8_lossy(&request[..count]).to_string();
            captured_server.lock().unwrap().push(text);
            let body = "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\ndata: [DONE]\n";
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        });

        let mut config = AppConfig {
            default_model: Some("test/model".into()),
            ..Default::default()
        };
        config.providers.insert(
            "test".into(),
            ProviderConfig {
                provider_type: "openai-chat".into(),
                api_key: Some("token".into()),
                api_key_env: None,
                base_url: Some(base_url),
                custom_headers: HashMap::new(),
                oauth: None,
                first_token_timeout_ms: None,
                request_timeout_ms: None,
                read_timeout_ms: None,
                extra_fields: Default::default(),
            },
        );
        // No global `[thinking]` section and no `thinking` capability: the
        // per-model `default_effort` alone must enable reasoning.
        config.models.insert(
            "test/model".into(),
            ModelConfig {
                provider: "test".into(),
                model: "gpt-test".into(),
                max_context_size: Some(1_000_000),
                max_output_size: Some(1_000),
                capabilities: vec!["tool_use".into()],
                display_name: None,
                support_efforts: vec!["none".into(), "low".into(), "medium".into()],
                default_effort: Some("medium".into()),
                pricing: None,
                adaptive_thinking: None,
                experimental_adaptive_thinking: false,
                experimental_vision_proxy: false,
                experimental_tool_result_images_as_user_message: false,
                experimental_visible_empty_retries: 0,
                experimental_bad_toolcall_auto_retries: 0,
                experimental_retry_partial_stream_errors: None,
                first_token_timeout_ms: None,
            },
        );
        let (event_tx, _) = mpsc::channel(64);
        let loop_ = AgentLoop::new(
            Arc::new(config),
            Arc::new(ToolRegistry::new()),
            Arc::new(Mutex::new(PermissionChain::new(
                PermissionMode::Auto,
                Vec::new(),
            ))),
            event_tx,
            Arc::new(Mutex::new(HashMap::new())),
        );
        let workspace =
            std::env::temp_dir().join(format!("kkagent-effort-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&workspace).unwrap();
        let mut session = Session::new(
            "effort-test".into(),
            workspace.clone(),
            PermissionMode::Auto,
            "test/model".into(),
        );
        session.add_user_message("hello".into());

        loop_.run_turn(&mut session).await.unwrap();
        server.await.unwrap();
        let captured = captured.lock().unwrap();
        let request = captured
            .last()
            .expect("server should have captured a request");
        assert!(
            request.contains("\"reasoning_effort\":\"medium\""),
            "request should carry reasoning_effort=medium, got: {request}"
        );
        std::fs::remove_dir_all(workspace).unwrap();
    }

    /// A delegated run must tell its manager which step it is on.
    ///
    /// `turns_used` stayed at its spawn value `0` for the whole run, so
    /// `TaskOutput` could not tell a barely-started agent from one that had
    /// been working for an hour — a parent read `turns_used: 0` off a busy
    /// agent and stopped it (issues/subagent_issues.md #9).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_delegated_run_reports_its_step_count_as_it_goes() {
        const TOOL_STEPS: u32 = 3;
        let manager = Arc::new(kkagent_protocol::subagent::SubagentManager::new(2));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let manager_for_server = Arc::clone(&manager);
        let server = tokio::spawn(async move {
            // What the parent's `TaskOutput` poll would see, sampled at a
            // deterministic point: when round N's request reaches the model,
            // the loop has already entered that round.
            let mut seen_when_request_arrives = Vec::new();
            for step in 0..=TOOL_STEPS {
                let (mut socket, _) =
                    tokio::time::timeout(std::time::Duration::from_secs(5), listener.accept())
                        .await
                        .expect("timed out waiting for mock HTTP connection")
                        .unwrap();
                let mut req_buf = Vec::new();
                let mut chunk = [0_u8; 4096];
                let header_end = loop {
                    let n = tokio::time::timeout(
                        std::time::Duration::from_secs(5),
                        socket.read(&mut chunk),
                    )
                    .await
                    .expect("timed out reading mock HTTP request")
                    .unwrap();
                    if n == 0 {
                        break None;
                    }
                    req_buf.extend_from_slice(&chunk[..n]);
                    if let Some(pos) = req_buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        break Some(pos + 4);
                    }
                };
                if let Some(end) = header_end {
                    let headers = String::from_utf8_lossy(&req_buf[..end]);
                    let content_length = headers
                        .lines()
                        .find_map(|line| {
                            let (k, v) = line.split_once(':')?;
                            k.eq_ignore_ascii_case("content-length")
                                .then(|| v.trim().parse::<usize>().ok())
                                .flatten()
                        })
                        .unwrap_or(0);
                    while req_buf.len() < end + content_length {
                        let n = tokio::time::timeout(
                            std::time::Duration::from_secs(5),
                            socket.read(&mut chunk),
                        )
                        .await
                        .expect("timed out reading mock HTTP body")
                        .unwrap();
                        if n == 0 {
                            break;
                        }
                        req_buf.extend_from_slice(&chunk[..n]);
                    }
                }
                let state = manager_for_server
                    .get_state("agent-steps")
                    .await
                    .expect("agent still registered");
                seen_when_request_arrives.push(state.turns_used);
                let body = if step < TOOL_STEPS {
                    format!(
                        "data: {{\"choices\":[{{\"delta\":{{\"tool_calls\":[{{\"index\":0,\"id\":\"call-{step}\",\"function\":{{\"name\":\"MissingTool\",\"arguments\":\"{{\\\"step\\\":{step}}}\"}}}}]}}}}]}}\n\
                         data: [DONE]\n"
                    )
                } else {
                    "data: {\"choices\":[{\"delta\":{\"content\":\"done\"}}]}\n\
                     data: [DONE]\n"
                        .into()
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            }
            seen_when_request_arrives
        });

        let mut config = AppConfig {
            default_model: Some("test/model".into()),
            loop_control: Some(LoopControlConfig {
                max_attempts_per_step: 1,
                reserved_context_size: 1_000,
                max_steps_per_turn: 40,
                auto_compact: false,
                compact_keep_last: 4,
                token_counting: "estimated".into(),
                ..Default::default()
            }),
            ..AppConfig::default()
        };
        config.providers.insert(
            "test".into(),
            ProviderConfig {
                provider_type: "openai-chat".into(),
                api_key: Some("token".into()),
                api_key_env: None,
                base_url: Some(base_url),
                custom_headers: HashMap::new(),
                oauth: None,
                first_token_timeout_ms: None,
                request_timeout_ms: None,
                read_timeout_ms: None,
                extra_fields: Default::default(),
            },
        );
        config.models.insert(
            "test/model".into(),
            ModelConfig {
                provider: "test".into(),
                model: "test-model".into(),
                max_context_size: Some(1_000_000),
                max_output_size: Some(1_000),
                capabilities: vec!["tool_use".into()],
                display_name: None,
                support_efforts: Vec::new(),
                default_effort: None,
                pricing: None,
                adaptive_thinking: None,
                experimental_adaptive_thinking: false,
                experimental_vision_proxy: false,
                experimental_tool_result_images_as_user_message: false,
                experimental_visible_empty_retries: 0,
                experimental_bad_toolcall_auto_retries: 0,
                experimental_retry_partial_stream_errors: None,
                first_token_timeout_ms: None,
            },
        );

        manager
            .spawn(kkagent_protocol::subagent::SubagentConfig {
                agent_id: "agent-steps".into(),
                description: "count my steps".into(),
                prompt: "p".into(),
                model: None,
                working_dir: ".".into(),
                profile: Some("coder".into()),
                subagents: None,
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

        let (event_tx, _event_rx) = mpsc::channel(64);
        let progress = kkagent_protocol::subagent::SubagentProgressHandle::new(
            Arc::clone(&manager),
            "agent-steps",
        );
        let loop_ = AgentLoop::new(
            Arc::new(config),
            Arc::new(ToolRegistry::new()),
            Arc::new(Mutex::new(PermissionChain::new(
                PermissionMode::Auto,
                Vec::new(),
            ))),
            event_tx,
            Arc::new(Mutex::new(HashMap::new())),
        )
        .with_progress(Some(progress));

        let workspace =
            std::env::temp_dir().join(format!("kkagent-steps-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&workspace).unwrap();
        let mut session = Session::new(
            "steps-test".into(),
            workspace.clone(),
            PermissionMode::Auto,
            "test/model".into(),
        );
        session.add_user_message("work".into());

        loop_.run_turn(&mut session).await.unwrap();
        let seen = tokio::time::timeout(std::time::Duration::from_secs(10), server)
            .await
            .expect("timed out waiting for mock HTTP server task")
            .unwrap();

        // By the time round N's request reaches the model, step N has been
        // reported — that is exactly the gap the old code left open, where
        // `turns_used` stayed 0 for the whole run.
        assert_eq!(
            seen,
            (1..=TOOL_STEPS + 1).collect::<Vec<u32>>(),
            "one report per round entered, visible before that round calls the model"
        );
        let final_state = manager.get_state("agent-steps").await.unwrap();
        assert_eq!(
            final_state.turns_used,
            TOOL_STEPS + 1,
            "the counter keeps the last step after the run: {final_state:?}"
        );
        std::fs::remove_dir_all(workspace).unwrap();
    }
}
