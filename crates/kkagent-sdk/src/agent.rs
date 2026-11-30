//! The embeddable agent: builder, handle and per-turn conversation driver.
//!
//! Responsibilities split:
//!
//! - [`AgentBuilder`] wires the pieces once: model config, tools, working dir,
//!   permission mode, approval handler.
//! - [`Agent`] owns that wiring and can start any number of
//!   [`Conversation`]s (one per independent chat).
//! - [`Conversation`] is one message history plus the turn driver: it appends
//!   the user message, runs the loop, answers approvals through the handler,
//!   and hands every event to the caller as it happens.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use kkagent_config::AppConfig;
use kkagent_core::agent_loop::AgentLoop;
use kkagent_core::audit::AuditSink;
use kkagent_core::permission::PermissionChain;
use kkagent_core::session::Session;
use kkagent_core::storage::SessionStore;
use kkagent_protocol::{AgentEvent, PermissionMode};
use kkagent_tools::{Tool, ToolRegistry};
use tokio::sync::{mpsc, Mutex};
use tokio::task::AbortHandle;

use crate::events::{approval_response, ApprovalHandler, ApprovalOutcome, DenyAllApprovals, Event};

/// What a finished turn produced.
#[derive(Debug, Clone, Default)]
pub struct TurnOutput {
    /// Concatenated assistant text of the turn.
    pub text: String,
    /// Concatenated reasoning text, when the model exposes it.
    pub thinking: String,
    /// Set when the turn failed.
    pub error: Option<String>,
    /// Set when the turn was interrupted.
    pub interrupted: bool,
    /// Tool calls the model made, in order: `(name, output, is_error)`.
    pub tool_calls: Vec<ToolCallRecord>,
    /// Set when the turn itself succeeded but the program's
    /// [`AgentBuilder::session_store`] refused to take the transcript. The
    /// messages are intact in memory ([`Conversation::messages`]) and the next
    /// turn tries to store them again.
    pub store_error: Option<String>,
}

/// One executed tool call.
#[derive(Debug, Clone)]
pub struct ToolCallRecord {
    pub id: String,
    pub name: String,
    pub input: serde_json::Value,
    pub output: String,
    pub is_error: bool,
}

/// The system prompt used when the program sets none.
///
/// Short and tool-agnostic on purpose: it names no tool, so it cannot send the
/// model after tools this agent does not have (kkagent's own CLI prompt talks
/// about `Read`, `Grep`, subagents and background tasks).
pub const DEFAULT_SYSTEM_PROMPT: &str = "\
You are an AI assistant embedded in an application. Help the user with their request.

Use the tools you are given when they help, and rely on their results rather than guessing. \
You have no other tools: do not claim to have read files, run commands or browsed the web \
unless a tool you were given did it.

Write in the user's language. A tool call that is rejected or denied means the user or the \
application declined that specific action: adjust your approach and do not retry the same \
call unchanged.";

/// Builds an [`Agent`].
pub struct AgentBuilder {
    config: Arc<AppConfig>,
    working_dir: PathBuf,
    tools: Vec<Arc<dyn Tool>>,
    permission_mode: PermissionMode,
    approvals: Arc<dyn ApprovalHandler>,
    system_prompt: Option<String>,
    max_steps_per_turn: Option<u32>,
    load_project_instructions: bool,
    compaction: Option<crate::context::CompactionPolicy>,
    data_dir: Option<PathBuf>,
    audit: AuditSink,
    questions: bool,
    max_attempts_per_step: Option<u32>,
    retry_base_delay: Option<std::time::Duration>,
    store: Option<Arc<dyn SessionStore>>,
}

impl AgentBuilder {
    /// Start from a model config built with [`crate::ModelBuilder`].
    pub fn new(config: AppConfig) -> Self {
        Self {
            config: Arc::new(config),
            working_dir: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            tools: Vec::new(),
            // Manual is the safe default: a custom tool only runs once the
            // program's approval handler says so.
            permission_mode: PermissionMode::Manual,
            approvals: Arc::new(DenyAllApprovals),
            system_prompt: None,
            max_steps_per_turn: None,
            load_project_instructions: false,
            compaction: None,
            data_dir: None,
            audit: AuditSink::Off,
            questions: false,
            max_attempts_per_step: None,
            retry_base_delay: None,
            store: None,
        }
    }

    /// Directory the agent treats as its workspace (relative paths, file
    /// tools, `AGENTS.md` discovery).
    pub fn working_dir(mut self, dir: impl AsRef<Path>) -> Self {
        self.working_dir = dir.as_ref().to_path_buf();
        self
    }

    /// Register a tool. Order does not matter; names must be unique.
    pub fn tool(mut self, tool: Arc<dyn Tool>) -> Self {
        self.tools.push(tool);
        self
    }

    /// Register several tools at once.
    pub fn tools(mut self, tools: impl IntoIterator<Item = Arc<dyn Tool>>) -> Self {
        self.tools.extend(tools);
        self
    }

    /// `Manual` (default) asks the approval handler before a tool runs;
    /// `Auto` approves everything; `Yolo` approves everything, including
    /// sensitive paths.
    pub fn permission_mode(mut self, mode: PermissionMode) -> Self {
        self.permission_mode = mode;
        self
    }

    /// Decide tool approval. Without one, every approval-required call is
    /// rejected with an explanation the model can act on.
    pub fn approvals(mut self, handler: impl ApprovalHandler + 'static) -> Self {
        self.approvals = Arc::new(handler);
        self
    }

    /// Replace the default system prompt.
    ///
    /// The default is a short, tool-agnostic assistant prompt
    /// ([`DEFAULT_SYSTEM_PROMPT`]); it names no tools, so it never points the
    /// model at ones this agent does not have. Either way the workspace header
    /// (the working directory) is appended.
    pub fn system_prompt(mut self, prompt: impl Into<String>) -> Self {
        self.system_prompt = Some(prompt.into());
        self
    }

    /// Cap on model rounds per turn (each round = one model call plus the tool
    /// calls it asked for). `None` means no limit.
    pub fn max_steps_per_turn(mut self, steps: u32) -> Self {
        self.max_steps_per_turn = Some(steps);
        self
    }

    /// Read `AGENTS.md` / `.kkagent/AGENTS.md` from the working dir into the
    /// system prompt. Off by default: an embedded agent should not silently
    /// inherit instructions meant for kkagent's own CLI.
    pub fn load_project_instructions(mut self, load: bool) -> Self {
        self.load_project_instructions = load;
        self
    }

    /// Control automatic compaction. Defaults to compacting at 85% of the
    /// model's window; [`crate::CompactionPolicy::manual_only`] turns it off so
    /// only [`Conversation::compact`] ever rewrites history.
    ///
    /// Only what is set here overrides the model config: a config that already
    /// carries its own `loop_control` keeps it when this is never called.
    pub fn compaction(mut self, policy: crate::context::CompactionPolicy) -> Self {
        self.compaction = Some(policy);
        self
    }

    /// How many times one model call is attempted before the turn fails
    /// (default 10 in the loop's own config). Only transient failures are
    /// retried: a wrong key, an unknown model or a rejected request fails
    /// immediately regardless of this.
    pub fn max_attempts_per_step(mut self, attempts: u32) -> Self {
        self.max_attempts_per_step = Some(attempts.max(1));
        self
    }

    /// Base of the exponential backoff between retries, whole seconds
    /// (`Duration::ZERO` retries immediately — useful in tests).
    pub fn retry_base_delay(mut self, delay: std::time::Duration) -> Self {
        self.retry_base_delay = Some(delay);
        self
    }

    /// Offer the model the `AskUserQuestion` tool. The question arrives as
    /// [`Event::QuestionAsked`] and is answered through [`Conversation::answerer`].
    ///
    /// Off by default: a program that never answers questions would leave the
    /// turn waiting. Requires `Manual` permission mode — in `Auto` and `Yolo`
    /// an unattended agent has nobody to ask and the loop refuses the call.
    pub fn enable_questions(mut self, enable: bool) -> Self {
        self.questions = enable;
        self
    }

    /// Where the agent may put files of its own: the scratch directory
    /// `<dir>/scratch/<conversation>-…` for what a running conversation has to
    /// write (snapshots taken before a file edit, oversized tool output).
    ///
    /// A conversation creates nothing on disk up front: a plain chat writes no
    /// file at all, and whatever scratch was needed is deleted when the
    /// [`Conversation`] is dropped. Without this the scratch directory is
    /// `kkagent-embedded` under the OS temp dir. A mobile app should set it:
    /// the temp dir of a sandboxed app is not always writable.
    ///
    /// Session records are *not* kept here — they are the program's to keep
    /// (see [`Conversation::messages`] / [`Self::session_store`]).
    pub fn data_dir(mut self, dir: impl AsRef<Path>) -> Self {
        self.data_dir = Some(dir.as_ref().to_path_buf());
        self
    }

    /// Append permission verdicts and approval answers to `path` (one JSON
    /// object per line). Off by default — an embedded agent does not write
    /// into the user's `~/.kkagent/audit.jsonl`.
    pub fn audit_log(mut self, path: impl AsRef<Path>) -> Self {
        self.audit = AuditSink::File(path.as_ref().to_path_buf());
        self
    }

    /// Optional module: mirror every conversation's transcript into `store`,
    /// which the program owns — an in-memory [`crate::storage::MemoryStore`],
    /// a SQLite file at a path of the program's choosing
    /// (`storage::sqlite_store`, cargo feature `sqlite`), or its own implementation of
    /// [`SessionStore`] over whatever database it runs.
    ///
    /// Off by default: the SDK keeps no session records and opens no
    /// database unless this is called. With a store:
    ///
    /// - a conversation is created in it on the first message, and each
    ///   complete message is appended as the turn goes (a failing write never
    ///   aborts the turn; it is reported in [`TurnOutput::store_error`]);
    /// - [`Agent::resume`] continues a stored conversation after a restart;
    /// - when the context is compacted, the pre-compaction transcript is first
    ///   copied to an archived session `<id>::compact-<n>` (archived sessions
    ///   are hidden from `list_sessions`), so nothing the model summarised away
    ///   is lost.
    ///
    /// Permissions and the audit log are not part of this module: approvals
    /// are answered by the program's [`ApprovalHandler`] and never persisted.
    pub fn session_store(mut self, store: Arc<dyn SessionStore>) -> Self {
        self.store = Some(store);
        self
    }

    /// Apply the loop-level settings the builder was given to the config.
    ///
    /// The loop reads these from `AppConfig::loop_control`; keeping the source
    /// of truth in one place avoids a policy the host sets but the loop never
    /// sees. Settings never given are left as the config has them.
    fn apply_loop_settings(mut self) -> Self {
        if self.compaction.is_none()
            && self.max_attempts_per_step.is_none()
            && self.retry_base_delay.is_none()
        {
            return self;
        }
        let policy = self.compaction;
        let attempts = self.max_attempts_per_step;
        let retry_base = self.retry_base_delay;
        let loop_control = Arc::make_mut(&mut self.config)
            .loop_control
            .get_or_insert_with(Default::default);
        if let Some(policy) = policy {
            loop_control.auto_compact = policy.auto;
            loop_control.compact_trigger_ratio = Some(policy.trigger_ratio);
            loop_control.reserved_context_size = policy.reserved_output_tokens;
        }
        if let Some(attempts) = attempts {
            loop_control.max_attempts_per_step = attempts;
        }
        if let Some(delay) = retry_base {
            loop_control.retry_base_seconds = delay.as_secs();
        }
        self
    }

    /// Validate the wiring and produce an [`Agent`].
    ///
    /// Returns `Arc<Agent>`: a conversation owns a handle to its agent, so the
    /// agent outlives any single conversation and can be handed to foreign
    /// callers (the C ABI) without a borrow.
    pub async fn build(mut self) -> anyhow::Result<Arc<Agent>> {
        self = self.apply_loop_settings();
        if self.tools.is_empty() {
            tracing::warn!(
                "agent built with no tools: the model will answer from its own knowledge only"
            );
        }
        if !self.working_dir.is_dir() {
            anyhow::bail!(
                "working dir `{}` does not exist or is not a directory",
                self.working_dir.display()
            );
        }

        let mut registry = ToolRegistry::new();
        for tool in &self.tools {
            let name = tool.name().to_string();
            registry
                .register_unique(Arc::clone(tool))
                .map_err(|error| anyhow::anyhow!("cannot register tool `{name}`: {error}"))?;
        }
        // After the program's own tools, so that a clash is reported against
        // the option that caused it rather than as a duplicate registration.
        if self.questions {
            registry
                .register_unique(Arc::new(kkagent_tools::builtin::AskUserQuestionTool))
                .map_err(|error| {
                    anyhow::anyhow!(
                        "cannot offer `AskUserQuestion` (enable_questions): {error}; \
                         remove the tool of that name you registered yourself"
                    )
                })?;
        }

        // Tools the program declared read-only must not be gated behind an
        // approval it cannot answer: the permission chain only knows the
        // built-in read-only names.
        let read_only: Vec<String> = self
            .tools
            .iter()
            .filter(|tool| tool.read_only())
            .map(|tool| tool.name().to_string())
            .collect();
        Ok(Arc::new(Agent {
            config: Arc::clone(&self.config),
            tools: Arc::new(registry),
            read_only_tools: read_only,
            working_dir: self.working_dir,
            default_permission_mode: self.permission_mode,
            approvals: self.approvals,
            system_prompt: self.system_prompt,
            max_steps_per_turn: self.max_steps_per_turn,
            load_project_instructions: self.load_project_instructions,
            data_dir: self.data_dir,
            audit: self.audit,
            store: self.store,
        }))
    }
}

/// An agent: model config + tools + policy, ready to run conversations.
pub struct Agent {
    config: Arc<AppConfig>,
    tools: Arc<ToolRegistry>,
    /// Names of the program's read-only tools, for each conversation's own
    /// permission chain.
    read_only_tools: Vec<String>,
    working_dir: PathBuf,
    default_permission_mode: PermissionMode,
    approvals: Arc<dyn ApprovalHandler>,
    system_prompt: Option<String>,
    max_steps_per_turn: Option<u32>,
    load_project_instructions: bool,
    data_dir: Option<PathBuf>,
    audit: AuditSink,
    store: Option<Arc<dyn SessionStore>>,
}

impl Agent {
    /// Start building an agent from an [`AppConfig`].
    /// Prefer [`Agent::builder`] with a config from [`crate::ModelBuilder`].
    pub fn builder(config: AppConfig) -> AgentBuilder {
        AgentBuilder::new(config)
    }

    /// Model alias new conversations start on.
    pub fn default_model(&self) -> Option<&str> {
        self.config.default_model_alias()
    }

    /// Tools this agent offers the model.
    pub fn tool_names(&self) -> Vec<String> {
        self.tools
            .list()
            .iter()
            .map(|tool| tool.name().to_string())
            .collect()
    }

    /// Open a conversation and send one message, returning the result.
    ///
    /// Shorthand for [`Self::conversation`] + [`Conversation::send`].
    pub async fn send(self: &Arc<Self>, text: impl Into<String>) -> anyhow::Result<TurnOutput> {
        let mut conversation = self.conversation();
        conversation.send(text).await
    }

    /// Open a fresh conversation (independent history) on the default model.
    pub fn conversation(self: &Arc<Self>) -> Conversation {
        self.conversation_on(self.default_model().unwrap_or("default").to_string())
    }

    /// Open a conversation pinned to a specific model alias.
    pub fn conversation_on(self: &Arc<Self>, model_alias: String) -> Conversation {
        let id = format!("sdk-{}", uuid::Uuid::new_v4());
        self.open_conversation(id, model_alias)
    }

    /// Open a fresh conversation under an id of the program's choosing — the
    /// key it uses in its own records and in the [`AgentBuilder::session_store`].
    ///
    /// With a session store the id must not exist in it yet (the first
    /// [`Conversation::send`] fails otherwise); continue an existing one with
    /// [`Self::resume`].
    pub fn conversation_with_id(self: &Arc<Self>, id: impl Into<String>) -> Conversation {
        self.open_conversation(
            id.into(),
            self.default_model().unwrap_or("default").to_string(),
        )
    }

    /// Continue the conversation `id` kept in the [`AgentBuilder::session_store`]
    /// — after a restart, or on another device that shares the store.
    ///
    /// Starts on the agent's default model (see [`Conversation::set_model`]).
    /// Fails when no store was configured, when `id` is not in it, or when a
    /// stored message cannot be decoded (nothing is silently dropped).
    pub async fn resume(self: &Arc<Self>, id: &str) -> anyhow::Result<Conversation> {
        let store = self.store.as_ref().ok_or_else(|| {
            anyhow::anyhow!("no session store: call AgentBuilder::session_store before resuming")
        })?;
        let record = store
            .get_session(id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("session `{id}` is not in the session store"))?;
        let rows = store.load_messages(id).await?;
        let mut messages = Vec::with_capacity(rows.len());
        for (index, row) in rows.into_iter().enumerate() {
            let message =
                kkagent_core::transcript::message_from_transcript(row.role, &row.content_json)
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "stored message {index} of session `{id}` cannot be decoded"
                        )
                    })?;
            messages.push(message);
        }

        let mut conversation = self.conversation_with_id(id);
        conversation.session.title = record.title;
        conversation.set_history(messages, true);
        conversation.stored = true;
        Ok(conversation)
    }

    fn open_conversation(self: &Arc<Self>, id: String, model_alias: String) -> Conversation {
        let (working_dir, mode) = (self.working_dir.clone(), self.default_permission_mode);
        let mut session = match &self.data_dir {
            Some(dir) => Session::for_embedding_in(dir, id, working_dir, mode, model_alias),
            None => Session::for_embedding(id, working_dir, mode, model_alias),
        };
        session.audit_sink = self.audit.clone();
        Conversation::new(Arc::clone(self), session)
    }
}

/// One message history plus the turn driver that advances it.
///
/// [`Self::send`] is the simple path. [`Self::send_with`] additionally hands
/// every [`Event`] to a callback as it happens, which is how a program renders
/// progress while the turn runs.
pub struct Conversation {
    agent: Arc<Agent>,
    session: Session,
    /// This conversation's own permission state: an "approve always" given in
    /// one conversation does not carry over to the agent's other conversations.
    permission: Arc<Mutex<PermissionChain>>,
    /// Whether `AGENTS.md` has been folded into the system prompt yet.
    instructions_loaded: bool,
    approvals: Arc<dyn ApprovalHandler>,
    event_rx: mpsc::Receiver<AgentEvent>,
    event_tx: mpsc::Sender<AgentEvent>,
    abort_registry: Arc<Mutex<HashMap<String, AbortHandle>>>,
    /// Inputs of the tool calls seen this turn, keyed by call id, so the
    /// matching result can be reported together with what was requested.
    pending_inputs: HashMap<String, serde_json::Value>,
    /// Whether this conversation exists in the agent's session store (always
    /// `false` when there is none).
    stored: bool,
}

impl Conversation {
    fn new(agent: Arc<Agent>, mut session: Session) -> Self {
        // The default prompt is deliberately tool-agnostic (see
        // `DEFAULT_SYSTEM_PROMPT`); the workspace header goes on either way so
        // relative-path answers stay grounded.
        session.system_prompt = agent
            .system_prompt
            .clone()
            .unwrap_or_else(|| DEFAULT_SYSTEM_PROMPT.to_string());
        session.inject_working_directory_context();
        session.load_project_instructions = agent.load_project_instructions;

        let permission = PermissionChain::isolated(agent.default_permission_mode, Vec::new())
            .with_read_only_tools(agent.read_only_tools.iter().cloned());

        let (event_tx, event_rx) = mpsc::channel(256);
        let approvals = Arc::clone(&agent.approvals);
        Self {
            agent,
            session,
            permission: Arc::new(Mutex::new(permission)),
            instructions_loaded: false,
            approvals,
            event_rx,
            event_tx,
            abort_registry: Arc::new(Mutex::new(HashMap::new())),
            pending_inputs: HashMap::new(),
            stored: false,
        }
    }

    /// Session id of this conversation.
    pub fn id(&self) -> &str {
        &self.session.id
    }

    /// The session, for the context accounting and compaction in `context.rs`.
    pub(crate) fn session_mut(&mut self) -> &mut Session {
        &mut self.session
    }

    pub(crate) fn session_ref(&self) -> &Session {
        &self.session
    }

    pub(crate) fn agent_config(&self) -> Arc<AppConfig> {
        Arc::clone(&self.agent.config)
    }

    /// Drop events the loop emitted outside a turn (a manual compaction's
    /// status and completion events) so they are not replayed at the start of
    /// the next turn.
    pub(crate) fn discard_pending_events(&mut self) {
        while self.event_rx.try_recv().is_ok() {}
    }

    /// Message history as the model sees it, for persisting elsewhere.
    pub fn messages(&self) -> &[kkagent_llm::ChatMessage] {
        &self.session.messages
    }

    /// Replace the history with `messages` — what [`Self::messages`] returned
    /// earlier, saved by the program — so a conversation can continue after the
    /// process was restarted. Call between turns.
    ///
    /// The messages are taken as they are: pass a history that ends on a
    /// complete exchange (no assistant tool call still waiting for its result).
    pub fn restore_messages(&mut self, messages: Vec<kkagent_llm::ChatMessage>) {
        self.set_history(messages, false);
    }

    /// Install `messages` as the history. `in_sync` says the session store
    /// already holds exactly these messages, so nothing needs rewriting.
    fn set_history(&mut self, messages: Vec<kkagent_llm::ChatMessage>, in_sync: bool) {
        self.session.messages = messages;
        self.session.transcript_rewrite_required = !in_sync;
        self.session.persisted_message_count = self.session.messages.len();
        self.session.invalidate_undo_message_indices();
        // The old measurements describe a different history; the first
        // request after a restore measures afresh (and may compact at once if
        // the restored history already fills the window).
        self.session.last_compacted_tokens = None;
        self.session.token_counter.clamp_measured_to(0);
        self.pending_inputs.clear();
    }

    /// Create this conversation in the session store (once), so the loop's
    /// per-message writes have a session to append to. A no-op without a store.
    pub(crate) async fn ensure_stored(&mut self) -> anyhow::Result<()> {
        let Some(store) = self.agent.store.clone() else {
            return Ok(());
        };
        if self.stored {
            return Ok(());
        }
        let id = self.session.id.clone();
        if store.get_session(&id).await?.is_some() {
            anyhow::bail!(
                "session `{id}` already exists in the session store; \
                 continue it with Agent::resume instead of starting it again"
            );
        }
        let model = self.session.get_model_alias();
        let working_dir = self.session.working_dir.to_string_lossy().into_owned();
        store.create_session(&id, &model, &working_dir).await?;
        self.stored = true;
        Ok(())
    }

    /// Write whatever the loop has not stored yet (a no-op without a store).
    async fn sync_store(&mut self) -> anyhow::Result<()> {
        match &self.agent.store {
            Some(store) if self.stored => {
                kkagent_core::transcript::persist_session_delta_to_store(
                    store.as_ref(),
                    &mut self.session,
                )
                .await
            }
            _ => Ok(()),
        }
    }

    /// System prompt in effect, including the workspace header.
    pub fn system_prompt(&self) -> &str {
        &self.session.system_prompt
    }

    /// Cumulative token usage of the conversation.
    pub fn usage(&self) -> kkagent_protocol::TokenUsage {
        let snapshot = self.session.usage.snapshot();
        kkagent_protocol::TokenUsage {
            input_tokens: snapshot.input_tokens,
            output_tokens: snapshot.output_tokens,
            cache_creation_input_tokens: snapshot.cache_creation_input_tokens,
            cache_read_input_tokens: snapshot.cache_read_input_tokens,
            input_includes_cache: snapshot.input_includes_cache,
        }
    }

    /// Switch the model this conversation runs on (takes effect next turn).
    pub fn set_model(&self, alias: impl Into<String>) {
        *self
            .session
            .model_alias
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = alias.into();
    }

    /// Send a user message and run one turn to completion.
    pub async fn send(&mut self, text: impl Into<String>) -> anyhow::Result<TurnOutput> {
        self.send_with(text, |_| {}).await
    }

    /// Send a user message, running one turn to completion and reporting every
    /// [`Event`] to `on_event` as it arrives.
    ///
    /// `Err` means the turn itself failed (a model error that outlasted the
    /// retries, an invalid key, …). The [`Event::Error`] for it has been
    /// delivered to `on_event` by then, and so has everything the turn produced
    /// before failing, which is the way to keep partial output: the returned
    /// [`TurnOutput`] only exists for turns that finished.
    ///
    /// The one `Err` that comes without an event is a conversation the
    /// [`AgentBuilder::session_store`] cannot take (the store is unreachable,
    /// or the id already exists in it): nothing was sent to the model.
    pub async fn send_with<F>(
        &mut self,
        text: impl Into<String>,
        mut on_event: F,
    ) -> anyhow::Result<TurnOutput>
    where
        F: FnMut(&Event),
    {
        self.pending_inputs.clear();
        self.ensure_stored().await?;
        if !self.instructions_loaded {
            // `AGENTS.md` is read once, on the first turn, and only when the
            // program asked for it (`load_project_instructions`).
            self.session.inject_workspace_instructions().await;
            self.instructions_loaded = true;
        }
        self.session.add_user_message(text.into());
        self.session.begin_turn();

        let agent_loop = self.build_loop();
        // `run_turn` borrows the session for the whole turn, so every other
        // piece is bound to its own local first: the loop then drives the turn
        // while this task drains the event channel (the loop would otherwise
        // block once the channel fills) and reports each event to the caller.
        let approvals = Arc::clone(&self.approvals);
        let approval_tx = self.session.approval_tx.clone();
        let event_rx = &mut self.event_rx;
        let pending_inputs = &mut self.pending_inputs;
        let session = &mut self.session;

        let mut turn_task = Box::pin(agent_loop.run_turn(session));
        let mut output = TurnOutput::default();
        let mut turn_error: Option<anyhow::Error> = None;

        loop {
            tokio::select! {
                biased;
                result = &mut turn_task => {
                    if let Err(error) = result {
                        turn_error = Some(error);
                    }
                    // Turn over: report whatever the channel still holds.
                    while let Ok(raw) = event_rx.try_recv() {
                        handle_raw(raw, &approvals, &approval_tx, pending_inputs, &mut output, &mut on_event).await;
                    }
                    break;
                }
                raw = event_rx.recv() => {
                    match raw {
                        Some(raw) => {
                            handle_raw(raw, &approvals, &approval_tx, pending_inputs, &mut output, &mut on_event).await;
                        }
                        None => break,
                    }
                }
            }
        }

        // Release the loop's borrow of the session before touching it again.
        drop(turn_task);
        session.clear_interrupt();

        // The loop stores each message as it completes and logs a failed write
        // without aborting the turn; a write that failed is retried here, so the
        // program learns about a store that is really down.
        let stored = self.sync_store().await;
        if let Some(error) = turn_error {
            on_event(&Event::Error(error.to_string()));
            output.error.get_or_insert_with(|| error.to_string());
            return Err(error);
        }
        if let Err(error) = stored {
            output.store_error = Some(error.to_string());
        }
        Ok(output)
    }

    /// A handle that answers the model's `AskUserQuestion` while a turn runs.
    ///
    /// Obtained before the turn; usable from any thread once the model asks
    /// something (the [`Event::QuestionAsked`] event tells you when).
    pub fn answerer(&self) -> Answerer {
        Answerer {
            tx: self.session.question_tx.clone(),
        }
    }

    /// Interrupt the running turn at its next safe point.
    ///
    /// Call from another task while [`Self::send_with`] is awaited; the current
    /// model stream and any running tool are abandoned.
    pub fn interruptor(&self) -> Interruptor {
        Interruptor {
            flag: Arc::clone(&self.session.interrupted),
            session_id: self.session.id.clone(),
            abort_registry: Arc::clone(&self.abort_registry),
        }
    }

    pub(crate) fn build_loop(&self) -> AgentLoop {
        let (config, tools, permission, events, aborts) = (
            Arc::clone(&self.agent.config),
            Arc::clone(&self.agent.tools),
            Arc::clone(&self.permission),
            self.event_tx.clone(),
            Arc::clone(&self.abort_registry),
        );
        let agent_loop = match self.agent.max_steps_per_turn {
            Some(steps) => {
                AgentLoop::with_max_rounds(config, tools, permission, events, aborts, steps)
            }
            None => AgentLoop::new(config, tools, permission, events, aborts),
        };
        match &self.agent.store {
            Some(store) if self.stored => agent_loop.with_session_store(Arc::clone(store)),
            _ => agent_loop,
        }
    }
}

/// Fold one raw agent event into the turn result and forward it to the caller.
///
/// A free function rather than a method: the loop holds a mutable borrow of the
/// session for the whole turn, so this must not touch `Conversation` as a whole.
async fn handle_raw<F>(
    raw: AgentEvent,
    approvals: &Arc<dyn ApprovalHandler>,
    approval_tx: &mpsc::Sender<kkagent_protocol::ApprovalResponse>,
    pending_inputs: &mut HashMap<String, serde_json::Value>,
    output: &mut TurnOutput,
    on_event: &mut F,
) where
    F: FnMut(&Event),
{
    if let AgentEvent::ApprovalRequested { request, .. } = &raw {
        // Answer inline: the loop is blocked waiting for this, so the caller's
        // callback must never be what decides it (that would deadlock).
        let outcome: ApprovalOutcome = approvals.approve(request).await;
        let _ = approval_tx.try_send(approval_response(&request.approval_id, outcome));
        return;
    }

    let Some(event) = crate::events::translate(&raw) else {
        return;
    };

    match &event {
        Event::ToolCall { id, input, .. } => {
            pending_inputs.insert(id.clone(), input.clone());
        }
        Event::ToolResult {
            id,
            name,
            output: content,
            is_error,
        } => {
            output.tool_calls.push(ToolCallRecord {
                id: id.clone(),
                name: name.clone(),
                input: pending_inputs.remove(id).unwrap_or(serde_json::Value::Null),
                output: content.clone(),
                is_error: *is_error,
            });
        }
        Event::Text(text) => output.text.push_str(text),
        Event::Thinking(text) => output.thinking.push_str(text),
        Event::Interrupted => output.interrupted = true,
        Event::Error(message) => {
            output.error.get_or_insert_with(|| message.clone());
        }
        _ => {}
    }

    on_event(&event);
}

/// Out-of-band handle for answering the model's questions during a turn.
#[derive(Clone)]
pub struct Answerer {
    tx: mpsc::Sender<kkagent_protocol::QuestionResponse>,
}

impl Answerer {
    /// Answer a question the model asked.
    ///
    /// `selected` are option ids from the question's `options`; `free_text`
    /// answers a free-form question. The event that announced the question
    /// carries both the id and the available options.
    pub fn answer(
        &self,
        question_id: impl Into<String>,
        selected: Vec<String>,
        free_text: Option<String>,
    ) -> bool {
        self.tx
            .try_send(kkagent_protocol::QuestionResponse {
                question_id: question_id.into(),
                selected_option_ids: selected,
                free_text,
                cancelled: false,
            })
            .is_ok()
    }

    /// Dismiss a question; the model is told it was cancelled.
    pub fn cancel(&self, question_id: impl Into<String>) -> bool {
        self.tx
            .try_send(kkagent_protocol::QuestionResponse {
                question_id: question_id.into(),
                selected_option_ids: Vec::new(),
                free_text: None,
                cancelled: true,
            })
            .is_ok()
    }
}

/// Out-of-band interrupt handle for a [`Conversation`].
#[derive(Clone)]
pub struct Interruptor {
    flag: Arc<std::sync::atomic::AtomicBool>,
    session_id: String,
    abort_registry: Arc<Mutex<HashMap<String, AbortHandle>>>,
}

impl Interruptor {
    /// Stop the turn: the model stream is aborted and the loop finalizes.
    pub fn interrupt(&self) {
        use std::sync::atomic::Ordering;
        self.flag.store(true, Ordering::SeqCst);
        if let Ok(registry) = self.abort_registry.try_lock() {
            if let Some(handle) = registry.get(&self.session_id) {
                handle.abort();
            }
        }
    }
}

impl Drop for Conversation {
    fn drop(&mut self) {
        self.session.cleanup_ephemeral();
    }
}

/// Re-export so callers can name the outcome type without a second import.
pub use crate::events::ApprovalOutcome as Approval;
