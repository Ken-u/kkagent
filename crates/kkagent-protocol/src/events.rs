use crate::goal::GoalVerdict;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentEvent {
    /// Follow-up user guidance accepted by an already-running turn.
    SteerInput {
        session_id: String,
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        idempotency_key: Option<String>,
    },
    MessageDelta {
        session_id: String,
        text: String,
    },
    ThinkingDelta {
        session_id: String,
        text: String,
    },
    ToolCall {
        session_id: String,
        tool_call_id: String,
        tool_name: String,
        input: serde_json::Value,
    },
    /// Scheduler queue/start updates so the TUI can show `queued behind <tool>`
    /// instead of painting every pending tool as running.
    ToolExecutionStatus {
        session_id: String,
        tool_call_id: String,
        /// `queued` or `running`.
        status: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        queued_behind: Option<String>,
    },
    ToolResult {
        session_id: String,
        tool_call_id: String,
        tool_name: String,
        output: String,
        #[serde(default)]
        is_error: bool,
        /// Structured file changes so a client can render the edit without
        /// parsing the tool's prose. Empty for read-only tools and for tools
        /// that do not produce a diff (Bash, MCP, host tools).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        changes: Vec<FileChange>,
    },
    TurnStart {
        session_id: String,
    },
    TurnEnd {
        session_id: String,
    },
    /// Emitted after the standalone server has persisted the turn and checked
    /// the session back in. Clients that need durable transcript state (e.g.
    /// MCP `get_result`) must wait for this rather than `TurnEnd`.
    TurnCommitted {
        session_id: String,
    },
    StatusUpdate {
        session_id: String,
        status: SessionStatus,
    },
    /// Lightweight turn-liveness signal. Consumers should not persist or render it.
    Heartbeat {
        session_id: String,
    },
    /// A model request will be retried. Countdown updates reuse the same
    /// `retry_number` and set `initial` to false.
    LlmRetry {
        session_id: String,
        retry_number: u32,
        reason: String,
        wait_seconds: u64,
        remaining_seconds: u64,
        initial: bool,
    },
    UsageUpdate {
        session_id: String,
        usage: super::TokenUsage,
        /// Model alias (or provider model name when no alias is known) that
        /// this call actually ran on. Absent for legacy events.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        /// Effective context window of that model, in tokens. Absent when the
        /// config declares no `max_context_size` for it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        context_window: Option<u64>,
        /// Estimated per-part token breakdown of the request just sent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        context: Option<super::ContextBreakdownInfo>,
        /// Cumulative step count after this request (session totals).
        #[serde(default)]
        steps: u64,
        /// Cumulative turn count after this request (session totals).
        #[serde(default)]
        turns: u64,
        /// Cumulative per-model/per-location usage after this request.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        by_model: Vec<super::ModelUsageEntry>,
        /// Cumulative session totals after this request, in the same bucket
        /// shape as `usage`. `usage` above is **this call only** and never
        /// includes delegated work; `totals` is what the session has spent in
        /// total, subagent runs included.
        ///
        /// Absent for older servers — clients then fall back to accumulating
        /// `usage` themselves, which cannot see delegated spend.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        totals: Option<super::TokenUsage>,
    },
    /// The session's cumulative spend changed without a new LLM call of its
    /// own — a delegated (subagent) run finished and its tokens now count
    /// toward this session.
    ///
    /// Deliberately not a `UsageUpdate`: that event means "this call just
    /// happened", and clients derive the context indicator from its `usage`.
    /// A subagent's prompt is not the context the user is in, so there is no
    /// per-call number to report here — only the totals and the breakdown.
    SessionUsageTotals {
        session_id: String,
        /// Cumulative session totals, delegated spend included.
        totals: super::TokenUsage,
        /// Cumulative step count (session totals).
        #[serde(default)]
        steps: u64,
        /// Cumulative turn count (session totals).
        #[serde(default)]
        turns: u64,
        /// Cumulative per-model/per-location usage, delegated rows included.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        by_model: Vec<super::ModelUsageEntry>,
    },
    ApprovalRequested {
        session_id: String,
        request: super::ApprovalRequest,
    },
    QuestionAsked {
        session_id: String,
        question: QuestionPayload,
    },
    /// Terminal failure of the running turn: consumers treat it as "the turn
    /// is over" (the TUI drops back to idle, headless runs exit non-zero).
    /// For a warning that leaves the turn running use [`AgentEvent::Notice`].
    Error {
        session_id: String,
        message: String,
    },
    /// Non-terminal, human-readable warning (for example a cross-session file
    /// conflict). The turn keeps running: unlike [`AgentEvent::Error`] it must
    /// not change the session status, clear pending approvals or fail a
    /// headless run.
    Notice {
        session_id: String,
        message: String,
    },
    PlanModeChanged {
        session_id: String,
        enabled: bool,
    },
    /// Fired when the plan file was written/updated so the TUI can show full plan.
    PlanFileUpdated {
        session_id: String,
        path: String,
        content: String,
    },
    /// Live todo list for the sticky TUI panel (latest state).
    TodoUpdated {
        session_id: String,
        items: Vec<TodoItemEvent>,
    },
    /// Goal lifecycle snapshot for TUI / headless clients.
    GoalUpdated {
        session_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        goal: Option<serde_json::Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        budget: Option<serde_json::Value>,
        change: String,
    },
    /// Completion-judge verdict for a model-reported goal completion.
    /// Emitted only when `[goal] judge_enabled` is on.
    GoalJudge {
        session_id: String,
        /// The review outcome; `accepted_unreviewed` is a fail-open acceptance,
        /// never an approval.
        verdict: GoalVerdict,
        #[serde(default)]
        gaps: Vec<String>,
        /// Judge's one-or-two sentence rationale.
        summary: String,
        /// Model alias the judge ran on.
        model: String,
    },
    /// One judge-discussion exchange (user message answered by the judge
    /// persona). Emitted by the `session.goal` `discuss` action.
    GoalJudgeChat {
        session_id: String,
        /// Judge's conversational reply.
        text: String,
        /// Short note when the judge recorded a new acceptance criterion.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        criterion_note: Option<String>,
    },
    /// Subagent lifecycle mirrored onto the parent session/TUI.
    SubagentSpawned {
        session_id: String,
        subagent_id: String,
        subagent_name: String,
        parent_tool_call_id: String,
        description: Option<String>,
        model: Option<String>,
        run_in_background: bool,
        /// Delegation prompt — seeds the session-style subagent transcript.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prompt: Option<String>,
    },
    SubagentStarted {
        session_id: String,
        subagent_id: String,
    },
    SubagentCompleted {
        session_id: String,
        subagent_id: String,
        result_summary: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        usage: Option<super::TokenUsage>,
        /// Model alias the subagent ran on (absent for external agents).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
    },
    SubagentFailed {
        session_id: String,
        subagent_id: String,
        error: String,
    },
    /// A subagent run stopped deliberately (parent Esc, `tasks.stop`) rather
    /// than finishing or failing. Without it a stopped run was reported as
    /// `Failed` (or as `Complete` with a partial result) because the abort
    /// skips the runtime's normal exit path, so the strip painted a red failure
    /// for something the user asked to stop.
    SubagentCancelled {
        session_id: String,
        subagent_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    /// Nested child agent event (message/tool) mirrored under a parent tool call.
    SubagentChildEvent {
        session_id: String,
        subagent_id: String,
        parent_tool_call_id: String,
        event: Box<AgentEvent>,
    },
    /// `/btw` side-question streaming (does not touch the main transcript).
    BtwDelta {
        session_id: String,
        agent_id: String,
        text: String,
    },
    BtwThinkingDelta {
        session_id: String,
        agent_id: String,
        text: String,
    },
    BtwRetry {
        session_id: String,
        agent_id: String,
        retry_number: u32,
        reason: String,
        wait_seconds: u64,
        remaining_seconds: u64,
        initial: bool,
    },
    BtwEnd {
        session_id: String,
        agent_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// MCP OAuth authorization URL for the user to open.
    McpAuthRequired {
        session_id: String,
        server_name: String,
        authorization_url: String,
    },
    /// Manual `/compact` finished (async); TUI should replace transcript display.
    CompactCompleted {
        session_id: String,
        deleted: u64,
        kept_user_message_count: u64,
        messages: Vec<serde_json::Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
        /// Archived fork created before compaction (when available).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        archive_session_id: Option<String>,
        /// Pre-compaction messages so TUI can build a foldable history entry.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pre_compaction_messages: Option<Vec<serde_json::Value>>,
        /// Estimated request size (system prompt + tool schemas + messages) of
        /// the rewritten history.
        ///
        /// Compaction invalidates the last provider measurement — it described
        /// the pre-compaction prompt — so without this the client has nothing
        /// to show and the context indicator drops to `0`. It is an estimate
        /// from `TokenCounter`, not a provider number; the next LLM call
        /// replaces it with the measured one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        context_tokens: Option<u64>,
    },
    /// Auto-compaction completed inside the agent loop; TUI should build a
    /// foldable compaction history entry and replace its transcript display.
    AutoCompactCompleted {
        session_id: String,
        archive_session_id: String,
        compacted_count: u64,
        pre_compaction_messages: Vec<serde_json::Value>,
        post_compaction_messages: Vec<serde_json::Value>,
        /// See [`Self::CompactCompleted`]: the request size the rewritten
        /// history now estimates to, so the client is not left at `0`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        context_tokens: Option<u64>,
    },
    /// Skill loaded via `/skill:…` or the Skill tool (kimi `skill.activated`).
    SkillActivated {
        session_id: String,
        activation_id: String,
        skill_name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        skill_args: Option<String>,
        /// `user-slash` | `model-tool` | `nested-skill`
        trigger: String,
    },
    /// Session-scoped settings changed by any client (model / permission / plan / cwd).
    SessionConfigChanged {
        session_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        permission_mode: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        plan_mode: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        working_dir: Option<String>,
        /// Runtime thinking override chosen for this session
        /// (`session.set_thinking`): an effort level, `"off"` when the session
        /// turned thinking off, or `"default"` when the override was cleared
        /// and the model's `default_effort` / the global `[thinking]` apply.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        thinking: Option<String>,
        /// The effort the session will actually ask for, resolved server-side
        /// from the same inputs the agent loop uses (session override → model
        /// `default_effort` → global `[thinking]` → adaptive default). Clients
        /// display this instead of re-deriving it from config.
        ///
        /// `"off"` when the session asks for no thinking at all — spelled out
        /// rather than left absent, so a client can tell that apart from an
        /// event that simply does not touch thinking (those omit the field).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        thinking_effort: Option<String>,
        /// Directories this session was granted beyond its workspace root
        /// (`session.add_dir`, `/add-dir`), as absolute paths. Absent when the
        /// event does not touch them.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        extra_dirs: Option<Vec<String>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<String>,
    },
    /// A single long-running tool was cancelled without ending the turn.
    ToolCancelled {
        session_id: String,
        tool_call_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    /// What the external ACP agent behind an `acp:` model alias runs on.
    /// Sent when each of its turns starts, so clients can show the agent's
    /// own model and thinking level (kkagent's `[models]` and `/effort` do
    /// not apply to it; the level is asked for with an `acp:<id>#<level>`
    /// alias).
    AcpAgentState {
        session_id: String,
        /// Display name of the agent (`cursor`).
        agent: String,
        /// Model the agent reported, without variant parameters.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        /// Thinking level in effect.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        thought_level: Option<String>,
        /// Levels a client may ask for; empty when the agent offers no
        /// thinking-level setting.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        thought_levels: Vec<String>,
        /// A remark for the user, e.g. that the requested level was replaced
        /// by the closest one the agent offers.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
    },
    /// The session's next-turn prompt queue changed. The server owns the
    /// queue; this is the state snapshot every client mirrors. Sent on every
    /// mutation — enqueue, pop for flush, hold/release, edit, clear.
    PromptQueueUpdated {
        session_id: String,
        state: super::PromptQueueState,
    },
}

impl AgentEvent {
    pub fn session_id(&self) -> &str {
        match self {
            Self::SteerInput { session_id, .. }
            | Self::MessageDelta { session_id, .. }
            | Self::ThinkingDelta { session_id, .. }
            | Self::ToolCall { session_id, .. }
            | Self::ToolExecutionStatus { session_id, .. }
            | Self::ToolResult { session_id, .. }
            | Self::TurnStart { session_id, .. }
            | Self::TurnEnd { session_id, .. }
            | Self::TurnCommitted { session_id, .. }
            | Self::StatusUpdate { session_id, .. }
            | Self::Heartbeat { session_id, .. }
            | Self::LlmRetry { session_id, .. }
            | Self::UsageUpdate { session_id, .. }
            | Self::SessionUsageTotals { session_id, .. }
            | Self::ApprovalRequested { session_id, .. }
            | Self::QuestionAsked { session_id, .. }
            | Self::Error { session_id, .. }
            | Self::Notice { session_id, .. }
            | Self::PlanModeChanged { session_id, .. }
            | Self::PlanFileUpdated { session_id, .. }
            | Self::TodoUpdated { session_id, .. }
            | Self::GoalUpdated { session_id, .. }
            | Self::GoalJudge { session_id, .. }
            | Self::GoalJudgeChat { session_id, .. }
            | Self::SubagentSpawned { session_id, .. }
            | Self::SubagentStarted { session_id, .. }
            | Self::SubagentCompleted { session_id, .. }
            | Self::SubagentFailed { session_id, .. }
            | Self::SubagentCancelled { session_id, .. }
            | Self::SubagentChildEvent { session_id, .. }
            | Self::BtwDelta { session_id, .. }
            | Self::BtwThinkingDelta { session_id, .. }
            | Self::BtwRetry { session_id, .. }
            | Self::BtwEnd { session_id, .. }
            | Self::McpAuthRequired { session_id, .. }
            | Self::CompactCompleted { session_id, .. }
            | Self::AutoCompactCompleted { session_id, .. }
            | Self::SkillActivated { session_id, .. }
            | Self::SessionConfigChanged { session_id, .. }
            | Self::ToolCancelled { session_id, .. }
            | Self::AcpAgentState { session_id, .. }
            | Self::PromptQueueUpdated { session_id, .. } => session_id,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TodoItemEvent {
    pub id: String,
    pub content: String,
    pub status: String,
}

/// One file a tool call changed, in the shape clients render as a diff.
///
/// `path` is relative to the session working directory when the file is
/// inside it, otherwise absolute. `old_text` is `None` for a created file.
/// `truncated` says the diff was cut down before sending (very large edits);
/// `old_text`/`new_text` are then the head of the change only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileChange {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_text: Option<String>,
    pub new_text: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionStatus {
    Idle,
    Thinking,
    ToolExecuting,
    WaitingApproval,
    WaitingQuestion,
    Compacting,
    /// Interrupt requested; waiting for the turn to settle.
    Cancelling,
}

impl SessionStatus {
    /// A turn is in flight: the session cannot take a new prompt without
    /// queueing it, and the UI shows a spinner.
    ///
    /// One predicate for the whole client side. It was hand-written in six
    /// places, in three different shapes — some included `Cancelling`, some
    /// did not — so "is this session busy" had a different answer depending on
    /// which screen asked. `Cancelling` counts as busy: the turn is still
    /// settling and a prompt sent now would race the interrupt.
    pub fn is_busy(&self) -> bool {
        !matches!(self, Self::Idle)
    }

    /// Waiting on the user rather than on the model.
    pub fn awaits_user(&self) -> bool {
        matches!(self, Self::WaitingApproval | Self::WaitingQuestion)
    }

    /// Actively making progress (spinner, not waiting on a person).
    pub fn is_running(&self) -> bool {
        matches!(
            self,
            Self::Thinking | Self::ToolExecuting | Self::Compacting | Self::Cancelling
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuestionPayload {
    pub question_id: String,
    pub text: String,
    pub options: Vec<QuestionOption>,
    #[serde(default)]
    pub allow_free_text: bool,
    /// When true, options are multi-select checkboxes.
    #[serde(default)]
    pub allow_multiple: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuestionOption {
    pub id: String,
    pub label: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The busy / waiting / running split is one definition for every screen.
    /// It used to be hand-written in six places with three different shapes
    /// (some counted `Cancelling`, some did not), so "is this session busy"
    /// depended on which UI asked.
    #[test]
    fn session_status_predicates_partition_the_variants() {
        let all = [
            SessionStatus::Idle,
            SessionStatus::Thinking,
            SessionStatus::ToolExecuting,
            SessionStatus::WaitingApproval,
            SessionStatus::WaitingQuestion,
            SessionStatus::Compacting,
            SessionStatus::Cancelling,
        ];
        for status in all {
            // Only Idle is not busy.
            assert_eq!(
                status.is_busy(),
                status != SessionStatus::Idle,
                "{status:?}"
            );
            // Awaiting the user is a subset of busy, and never running.
            if status.awaits_user() {
                assert!(status.is_busy(), "{status:?}");
                assert!(!status.is_running(), "{status:?}");
            }
            // Running is busy, and the two never overlap.
            if status.is_running() {
                assert!(status.is_busy(), "{status:?}");
                assert!(!status.awaits_user(), "{status:?}");
            }
        }
        // `Cancelling` counts as busy: the turn is still settling, and a
        // prompt sent now would race the interrupt.
        assert!(SessionStatus::Cancelling.is_busy());
        assert!(SessionStatus::Cancelling.is_running());
        // Every busy status is either running or waiting on a person.
        for status in all.into_iter().filter(SessionStatus::is_busy) {
            assert!(
                status.is_running() || status.awaits_user(),
                "{status:?} is busy but neither running nor waiting"
            );
        }
    }
}
