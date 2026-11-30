//! Events the loop emits, and the handler that answers approvals.

use kkagent_protocol::{ApprovalDecision, ApprovalRequest, ApprovalScope};

pub use kkagent_protocol::AgentEvent;

/// Anything an embedding program may want to observe while a turn runs.
///
/// Deliberately a curated subset of [`AgentEvent`]: the full enum carries
/// kkagent-specific machinery (subagent fan-out, swarm batches, ACP state,
/// goal judging) that an SDK user does not act on.
#[derive(Debug, Clone)]
pub enum Event {
    /// A chunk of the assistant's visible answer.
    Text(String),
    /// A chunk of the assistant's reasoning, when the model exposes it.
    Thinking(String),
    /// The model asked for a tool, before it runs.
    ToolCall {
        id: String,
        name: String,
        input: serde_json::Value,
    },
    /// A tool finished. `output` is what the model sees.
    ToolResult {
        id: String,
        name: String,
        output: String,
        is_error: bool,
    },
    /// The turn was interrupted (see [`crate::Conversation::interruptor`]).
    Interrupted,
    /// Context was compacted because the window filled up.
    Compacted { dropped_messages: usize },
    /// Cumulative token usage after the latest model call.
    Usage(super::TokenUsage),
    /// The model is being retried after a rate limit or transient failure.
    Retrying {
        attempt: u32,
        reason: String,
        wait_seconds: u64,
    },
    /// The model asked the user a question and is waiting for the answer.
    ///
    /// Reply with [`crate::Answerer::answer`]; the turn resumes as soon as an
    /// answer arrives. `options` may be empty for a free-form question.
    QuestionAsked {
        question_id: String,
        text: String,
        options: Vec<QuestionOption>,
        allow_free_text: bool,
        allow_multiple: bool,
    },
    /// The turn finished normally.
    TurnEnd,
    /// The turn failed; the message is suitable for a log.
    Error(String),
}

/// One selectable answer to a [`Event::QuestionAsked`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuestionOption {
    pub id: String,
    pub label: String,
}

/// What the program decided about a tool call that needs approval.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApprovalOutcome {
    Approve,
    /// Approve this call and every later matching call in the session.
    ApproveAlways,
    Reject(String),
    /// Stop the turn.
    Cancel,
}

impl ApprovalOutcome {
    fn to_response(&self, approval_id: &str) -> kkagent_protocol::ApprovalResponse {
        match self {
            Self::Approve => kkagent_protocol::ApprovalResponse {
                approval_id: approval_id.to_string(),
                decision: ApprovalDecision::Approved,
                scope: Some(ApprovalScope::Once),
                feedback: None,
                selected_label: None,
            },
            Self::ApproveAlways => kkagent_protocol::ApprovalResponse {
                approval_id: approval_id.to_string(),
                decision: ApprovalDecision::Approved,
                scope: Some(ApprovalScope::Session),
                feedback: None,
                selected_label: None,
            },
            Self::Reject(reason) => kkagent_protocol::ApprovalResponse {
                approval_id: approval_id.to_string(),
                decision: ApprovalDecision::Rejected,
                scope: None,
                feedback: Some(reason.clone()),
                selected_label: None,
            },
            Self::Cancel => kkagent_protocol::ApprovalResponse {
                approval_id: approval_id.to_string(),
                decision: ApprovalDecision::Cancelled,
                scope: None,
                feedback: None,
                selected_label: None,
            },
        }
    }
}

/// Called whenever a tool needs the program's permission.
///
/// Only consulted in [`super::PermissionMode::Manual`]; `Yolo` and `Auto`
/// approve without asking. A program that never installs a handler gets the
/// safe default: every approval-required call is rejected with a message the
/// model can read.
#[async_trait::async_trait]
pub trait ApprovalHandler: Send + Sync {
    async fn approve(&self, request: &ApprovalRequest) -> ApprovalOutcome;
}

/// A closure is an approval handler.
#[async_trait::async_trait]
impl<F, Fut> ApprovalHandler for F
where
    F: Fn(ApprovalRequest) -> Fut + Send + Sync,
    Fut: std::future::Future<Output = ApprovalOutcome> + Send,
{
    async fn approve(&self, request: &ApprovalRequest) -> ApprovalOutcome {
        self(request.clone()).await
    }
}

/// Handler used when the program installed none: deny, but explain why so the
/// model can adapt instead of retrying blindly.
pub(crate) struct DenyAllApprovals;

#[async_trait::async_trait]
impl ApprovalHandler for DenyAllApprovals {
    async fn approve(&self, _request: &ApprovalRequest) -> ApprovalOutcome {
        ApprovalOutcome::Reject(
            "This tool requires approval, and the embedding program installed no \
             approval handler. Use a tool that does not need approval, or ask the \
             user to grant it."
                .into(),
        )
    }
}

/// Translate an [`ApprovalOutcome`] into the protocol response the loop waits for.
pub(crate) fn approval_response(
    approval_id: &str,
    outcome: ApprovalOutcome,
) -> kkagent_protocol::ApprovalResponse {
    outcome.to_response(approval_id)
}

/// Which tool events the loop produced, translated for the SDK.
pub(crate) fn translate(event: &AgentEvent) -> Option<Event> {
    match event {
        AgentEvent::MessageDelta { text, .. } => Some(Event::Text(text.clone())),
        AgentEvent::ThinkingDelta { text, .. } => Some(Event::Thinking(text.clone())),
        AgentEvent::ToolCall {
            tool_call_id,
            tool_name,
            input,
            ..
        } => Some(Event::ToolCall {
            id: tool_call_id.clone(),
            name: tool_name.clone(),
            input: input.clone(),
        }),
        AgentEvent::ToolResult {
            tool_call_id,
            tool_name,
            output,
            is_error,
            ..
        } => Some(Event::ToolResult {
            id: tool_call_id.clone(),
            name: tool_name.clone(),
            output: output.clone(),
            is_error: *is_error,
        }),
        AgentEvent::LlmRetry {
            retry_number,
            reason,
            wait_seconds,
            initial,
            ..
        } => {
            // Countdown updates reuse the retry number; announce each retry once.
            initial.then(|| Event::Retrying {
                attempt: *retry_number,
                reason: reason.clone(),
                wait_seconds: *wait_seconds,
            })
        }
        AgentEvent::UsageUpdate { usage, .. } => Some(Event::Usage(usage.clone())),
        AgentEvent::AutoCompactCompleted {
            compacted_count, ..
        } => Some(Event::Compacted {
            dropped_messages: *compacted_count as usize,
        }),
        AgentEvent::Error { message, .. } => {
            // A cancelled turn surfaces as an error carrying this text; report
            // it as an interrupt so callers do not treat it as a failure.
            if message == "Interrupted" {
                Some(Event::Interrupted)
            } else {
                Some(Event::Error(message.clone()))
            }
        }
        AgentEvent::QuestionAsked { question, .. } => Some(Event::QuestionAsked {
            question_id: question.question_id.clone(),
            text: question.text.clone(),
            options: question
                .options
                .iter()
                .map(|option| QuestionOption {
                    id: option.id.clone(),
                    label: option.label.clone(),
                })
                .collect(),
            allow_free_text: question.allow_free_text,
            allow_multiple: question.allow_multiple,
        }),
        AgentEvent::TurnEnd { .. } => Some(Event::TurnEnd),
        _ => None,
    }
}
