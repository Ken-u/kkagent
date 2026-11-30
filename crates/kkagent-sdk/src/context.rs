//! Context-window observability and compaction control.
//!
//! The loop compacts automatically when the conversation nears the model's
//! window. This module is how a host sees that happening and how it drives
//! compaction on its own terms:
//!
//! - [`ContextUsage`] — how full the window is, without compacting anything.
//! - [`crate::AgentBuilder::compaction`] — auto-compaction policy (trigger ratio,
//!   blocking ratio, reserved output budget, on/off).
//! - [`Conversation::compact`] — manual compaction, with an optional
//!   instruction that steers what the summary keeps.

use kkagent_core::full_compaction::resolve_compaction_model_alias;

use crate::agent::Conversation;

/// How much of the model's context window the conversation occupies.
///
/// Computed with the loop's own accounting (`AgentLoop::context_window`): the
/// size of the *next request* — system prompt, tool schemas and projected
/// history, raised to the provider's last measured count when that is larger —
/// against the window the compaction decision uses. A host can render a
/// "context full" indicator after every turn without a model call, and it will
/// move exactly when the automatic compaction's trigger does.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ContextUsage {
    /// Tokens the next request would use (system + tool schemas + history).
    pub used_tokens: u64,
    /// The window compaction is judged against. When the model declares none
    /// ([`Self::window_declared`] is `false`) this is the loop's assumed
    /// default of 200,000 tokens.
    pub max_tokens: u64,
    /// `false` when the model config sets no `max_context_size`, so
    /// `max_tokens` is an assumption rather than a fact about the model. A
    /// model with a smaller real window should declare it
    /// ([`crate::ModelSpec::with_context_window`]).
    pub window_declared: bool,
    /// Tokens kept free for the model's own reply.
    pub reserved_output_tokens: u64,
    /// `true` while `used_tokens` is the chars/4 heuristic; `false` once a
    /// provider response has supplied a measured count that the figure builds on.
    pub estimated: bool,
}

impl ContextUsage {
    /// Fraction of the usable window in use, in `0.0..=1.0`.
    ///
    /// `None` only for a zero-sized window.
    pub fn fill_ratio(&self) -> Option<f64> {
        if self.max_tokens == 0 {
            return None;
        }
        let usable = self
            .max_tokens
            .saturating_sub(self.reserved_output_tokens)
            .max(1);
        Some((self.used_tokens as f64 / usable as f64).clamp(0.0, 1.0))
    }

    /// Tokens left before the request no longer fits.
    pub fn remaining_tokens(&self) -> u64 {
        self.max_tokens
            .saturating_sub(self.reserved_output_tokens)
            .saturating_sub(self.used_tokens)
    }
}

/// When and how the loop compacts history on its own.
///
/// Defaults match kkagent's own behavior: compact at 85% of the usable window
/// and keep 50k tokens free for the reply. Compaction runs before the model
/// call it is making room for, so a turn never goes out over budget.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CompactionPolicy {
    /// Let the loop compact automatically. `false` leaves history untouched
    /// until the host calls [`Conversation::compact`] — useful when the host
    /// wants to decide based on its own UI.
    pub auto: bool,
    /// Fraction of the window that triggers a compaction, e.g. `0.85`.
    pub trigger_ratio: f64,
    /// Tokens withheld from the history budget for the model's reply.
    pub reserved_output_tokens: u64,
}

impl Default for CompactionPolicy {
    fn default() -> Self {
        Self {
            auto: true,
            trigger_ratio: kkagent_core::DEFAULT_TRIGGER_RATIO,
            reserved_output_tokens: 50_000,
        }
    }
}

impl CompactionPolicy {
    /// Never compact automatically; compact only when asked.
    pub fn manual_only() -> Self {
        Self {
            auto: false,
            ..Default::default()
        }
    }

    /// Trigger at a different fraction of the window.
    pub fn with_trigger_ratio(mut self, ratio: f64) -> Self {
        self.trigger_ratio = ratio;
        self
    }

    /// Withhold `tokens` from the history budget for the reply.
    pub fn with_reserved_output(mut self, tokens: u64) -> Self {
        self.reserved_output_tokens = tokens;
        self
    }
}

/// What a manual compaction did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactionReport {
    /// Messages removed from the history.
    pub dropped_messages: usize,
    /// User messages kept verbatim.
    pub kept_user_messages: usize,
    /// The summary that replaced the dropped history. Empty when nothing ran.
    pub summary: String,
    /// Model alias that produced the summary, when one was used.
    pub summarizer_model: Option<String>,
}

impl CompactionReport {
    /// True when nothing was dropped (empty history, or below the threshold).
    pub fn is_noop(&self) -> bool {
        self.dropped_messages == 0
    }
}

impl Conversation {
    /// Current context-window usage, without compacting or calling a model.
    ///
    /// Safe and cheap to call after every turn (for a UI meter, say); see
    /// [`ContextUsage`] for what it counts.
    pub fn context_usage(&self) -> ContextUsage {
        let window = self.build_loop().context_window(self.session_ref());
        ContextUsage {
            used_tokens: window.used_tokens,
            max_tokens: window.max_tokens,
            window_declared: window.window_declared,
            reserved_output_tokens: window.reserved_output_tokens,
            estimated: !window.measured,
        }
    }

    /// Compact the history now, optionally with an instruction that steers what
    /// the summary keeps (e.g. "keep the failing test names").
    ///
    /// Runs the same compaction the loop runs automatically — same summary
    /// model, same bookkeeping afterwards — so a manual compaction leaves the
    /// conversation in the state the loop expects.
    ///
    /// Returns a report instead of an error when there was nothing to do, so a
    /// host can call this unconditionally.
    pub async fn compact(&mut self, instruction: Option<&str>) -> anyhow::Result<CompactionReport> {
        let alias = self.session_ref().get_model_alias();
        let summarizer = resolve_compaction_model_alias(&self.agent_config(), Some(&alias));

        if self.messages().is_empty() {
            return Ok(CompactionReport {
                dropped_messages: 0,
                kept_user_messages: 0,
                summary: String::new(),
                summarizer_model: None,
            });
        }

        // With a session store the loop archives the pre-compaction transcript
        // there first, which needs the conversation to exist in it.
        self.ensure_stored().await?;
        let agent_loop = self.build_loop();
        let tools = agent_loop.request_tool_defs(self.session_ref());
        let system = self.session_ref().effective_system_prompt();
        let run = agent_loop
            .compact_now(self.session_mut(), &tools, &system, instruction)
            .await;
        // The loop reported its status and completion events into this
        // conversation's channel; they belong to no turn.
        self.discard_pending_events();

        Ok(CompactionReport {
            dropped_messages: run.messages_before.saturating_sub(run.messages_after),
            kept_user_messages: run.result.kept_user_message_count,
            summary: run.result.summary,
            summarizer_model: summarizer,
        })
    }

    /// Remaining budget in tokens before the window is full, in the loop's own
    /// accounting (see [`ContextUsage::remaining_tokens`]).
    pub fn context_remaining(&self) -> u64 {
        self.context_usage().remaining_tokens()
    }

    /// Token count of the next request, without a provider call: system
    /// prompt, tool schemas and history, as the loop counts it.
    pub fn estimated_request_tokens(&self) -> u64 {
        self.context_usage().used_tokens
    }
}
