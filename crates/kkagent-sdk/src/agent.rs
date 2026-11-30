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
use kkagent_core::permission::PermissionChain;
use kkagent_core::session::Session;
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
    ephemeral: bool,
    compaction: crate::context::CompactionPolicy,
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
            ephemeral: true,
            compaction: crate::context::CompactionPolicy::default(),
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

    /// Replace the built-in assistant persona.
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
    pub fn compaction(mut self, policy: crate::context::CompactionPolicy) -> Self {
        self.compaction = policy;
        self
    }

    /// Keep a persistent session directory under the kkagent home instead of a
    /// throwaway one under the temp dir. Off by default, so embedding the SDK
    /// never writes into the user's `~/.kkagent` session store.
    pub fn persist_sessions(mut self, persist: bool) -> Self {
        self.ephemeral = !persist;
        self
    }

    /// Apply the compaction policy to the loop configuration.
    ///
    /// The loop reads these from `AppConfig::loop_control`; keeping the source
    /// of truth in one place avoids a policy the host sets but the loop never
    /// sees.
    fn apply_compaction(mut self) -> Self {
        let policy = self.compaction;
        let loop_control = Arc::make_mut(&mut self.config)
            .loop_control
            .get_or_insert_with(Default::default);
        loop_control.auto_compact = policy.auto;
        loop_control.compact_trigger_ratio = Some(policy.trigger_ratio);
        loop_control.compact_block_ratio = Some(policy.block_ratio.unwrap_or(policy.trigger_ratio));
        loop_control.reserved_context_size = policy.reserved_output_tokens;
        self
    }

    /// Validate the wiring and produce an [`Agent`].
    ///
    /// Returns `Arc<Agent>`: a conversation owns a handle to its agent, so the
    /// agent outlives any single conversation and can be handed to foreign
    /// callers (the C ABI) without a borrow.
    pub async fn build(mut self) -> anyhow::Result<Arc<Agent>> {
        self = self.apply_compaction();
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

        // Tools the program declared read-only must not be gated behind an
        // approval it cannot answer: the permission chain only knows the
        // built-in read-only names.
        let read_only: Vec<String> = self
            .tools
            .iter()
            .filter(|tool| tool.read_only())
            .map(|tool| tool.name().to_string())
            .collect();
        let chain =
            PermissionChain::new(self.permission_mode, Vec::new()).with_read_only_tools(read_only);

        Ok(Arc::new(Agent {
            config: Arc::clone(&self.config),
            tools: Arc::new(registry),
            permission: Arc::new(Mutex::new(chain)),
            working_dir: self.working_dir,
            default_permission_mode: self.permission_mode,
            approvals: self.approvals,
            system_prompt: self.system_prompt,
            max_steps_per_turn: self.max_steps_per_turn,
            load_project_instructions: self.load_project_instructions,
            ephemeral: self.ephemeral,
            compaction: self.compaction,
        }))
    }
}

/// An agent: model config + tools + policy, ready to run conversations.
pub struct Agent {
    config: Arc<AppConfig>,
    tools: Arc<ToolRegistry>,
    permission: Arc<Mutex<PermissionChain>>,
    working_dir: PathBuf,
    default_permission_mode: PermissionMode,
    approvals: Arc<dyn ApprovalHandler>,
    system_prompt: Option<String>,
    max_steps_per_turn: Option<u32>,
    load_project_instructions: bool,
    ephemeral: bool,
    compaction: crate::context::CompactionPolicy,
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
        let session = if self.ephemeral {
            Session::for_embedding(
                id,
                self.working_dir.clone(),
                self.default_permission_mode,
                model_alias,
            )
        } else {
            Session::new(
                id,
                self.working_dir.clone(),
                self.default_permission_mode,
                model_alias,
            )
        };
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
    approvals: Arc<dyn ApprovalHandler>,
    event_rx: mpsc::Receiver<AgentEvent>,
    event_tx: mpsc::Sender<AgentEvent>,
    abort_registry: Arc<Mutex<HashMap<String, AbortHandle>>>,
    /// Inputs of the tool calls seen this turn, keyed by call id, so the
    /// matching result can be reported together with what was requested.
    pending_inputs: HashMap<String, serde_json::Value>,
}

impl Conversation {
    fn new(agent: Arc<Agent>, mut session: Session) -> Self {
        // A workspace-provenance header keeps relative-path answers grounded
        // without imposing the CLI's persona.
        session.inject_working_directory_context();
        if let Some(prompt) = &agent.system_prompt {
            session.system_prompt = prompt.clone();
        }
        session.load_project_instructions = agent.load_project_instructions;

        let (event_tx, event_rx) = mpsc::channel(256);
        let approvals = Arc::clone(&agent.approvals);
        Self {
            agent,
            session,
            approvals,
            event_rx,
            event_tx,
            abort_registry: Arc::new(Mutex::new(HashMap::new())),
            pending_inputs: HashMap::new(),
        }
    }

    /// Session id of this conversation.
    pub fn id(&self) -> &str {
        &self.session.id
    }

    /// Message history, mutable: used by manual compaction.
    pub(crate) fn session_messages_mut(&mut self) -> &mut Vec<kkagent_llm::ChatMessage> {
        &mut self.session.messages
    }

    /// Model configuration, for the compaction summarizer.
    pub(crate) fn agent_config(&self) -> Arc<AppConfig> {
        Arc::clone(&self.agent.config)
    }

    /// The conversation's model alias.
    pub(crate) fn model_alias(&self) -> String {
        self.session.get_model_alias()
    }

    /// Tell the session its transcript was rewritten, so nothing downstream
    /// assumes the pre-compaction message numbering survived.
    pub(crate) fn mark_transcript_rewritten(&mut self) {
        self.session.transcript_rewrite_required = true;
        self.session.persisted_message_count = self.session.messages.len();
        self.session.last_compacted_tokens = Some(
            kkagent_core::token_counting::TokenCounter::estimate_messages(&self.session.messages),
        );
    }

    /// Window accounting used by [`Self::context_usage`].
    pub(crate) fn snapshot_usage(&self) -> crate::context::WindowSnapshot {
        let alias = self.session.get_model_alias();
        let max_tokens = self
            .agent
            .config
            .resolve_model(&alias)
            .and_then(|(model, _)| model.max_context_size);
        let reserved = self.agent.compaction.reserved_output_tokens;
        let used_tokens =
            kkagent_core::token_counting::TokenCounter::estimate_messages(&self.session.messages)
                .saturating_add(kkagent_core::token_counting::TokenCounter::estimate_text(
                    &self.session.system_prompt,
                ));
        crate::context::WindowSnapshot {
            used_tokens,
            max_tokens,
            reserved_output_tokens: reserved,
        }
    }

    /// Message history as the model sees it, for persisting elsewhere.
    pub fn messages(&self) -> &[kkagent_llm::ChatMessage] {
        &self.session.messages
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
    pub async fn send_with<F>(
        &mut self,
        text: impl Into<String>,
        mut on_event: F,
    ) -> anyhow::Result<TurnOutput>
    where
        F: FnMut(&Event),
    {
        self.pending_inputs.clear();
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
        if let Some(error) = turn_error {
            on_event(&Event::Error(error.to_string()));
            output.error.get_or_insert_with(|| error.to_string());
            return Err(error);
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

    fn build_loop(&self) -> AgentLoop {
        let (config, tools, permission, events, aborts) = (
            Arc::clone(&self.agent.config),
            Arc::clone(&self.agent.tools),
            Arc::clone(&self.agent.permission),
            self.event_tx.clone(),
            Arc::clone(&self.abort_registry),
        );
        match self.agent.max_steps_per_turn {
            Some(steps) => {
                AgentLoop::with_max_rounds(config, tools, permission, events, aborts, steps)
            }
            None => AgentLoop::new(config, tools, permission, events, aborts),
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
        if self.agent.ephemeral {
            self.session.cleanup_ephemeral();
        }
    }
}

/// Re-export so callers can name the outcome type without a second import.
pub use crate::events::ApprovalOutcome as Approval;
