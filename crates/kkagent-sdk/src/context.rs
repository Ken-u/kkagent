//! Context-window observability and compaction control.
//!
//! The loop compacts automatically when the conversation nears the model's
//! window. This module is how a host sees that happening and how it drives
//! compaction on its own terms:
//!
//! - [`ContextUsage`] — how full the window is, without compacting anything.
//! - [`AgentBuilder::compaction`] — auto-compaction policy (trigger ratio,
//!   blocking ratio, reserved output budget, on/off).
//! - [`Conversation::compact`] — manual compaction, with an optional
//!   instruction that steers what the summary keeps.

use kkagent_core::full_compaction::{compact_full_async, resolve_compaction_model_alias};
use kkagent_core::token_counting::TokenCounter;

use crate::agent::Conversation;

/// Raw numbers behind [`ContextUsage`], filled by the conversation.
#[derive(Debug, Clone, Copy)]
pub(crate) struct WindowSnapshot {
    pub used_tokens: u64,
    pub max_tokens: Option<u64>,
    pub reserved_output_tokens: u64,
}

/// How much of the model's context window the conversation occupies.
///
/// Cheap to compute: token counts are the same estimate the loop uses to decide
/// when to compact, so a host can render a "context full" indicator without
/// paying for a model call.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ContextUsage {
    /// Tokens used by the next request (system + history + tool schemas).
    pub used_tokens: u64,
    /// The model's configured context window, if it declares one.
    pub max_tokens: Option<u64>,
    /// Tokens kept free for the model's own reply.
    pub reserved_output_tokens: u64,
    /// `true` when `used_tokens` is a heuristic estimate rather than measured
    /// from a provider response.
    pub estimated: bool,
}

impl ContextUsage {
    /// Fraction of the usable window in use, in `0.0..=1.0`.
    ///
    /// `None` when the model does not declare a context window.
    pub fn fill_ratio(&self) -> Option<f64> {
        let max = self.max_tokens?;
        if max == 0 {
            return None;
        }
        let usable = max.saturating_sub(self.reserved_output_tokens).max(1);
        Some((self.used_tokens as f64 / usable as f64).clamp(0.0, 1.0))
    }

    /// Tokens left before the request no longer fits.
    pub fn remaining_tokens(&self) -> Option<u64> {
        let max = self.max_tokens?;
        Some(
            max.saturating_sub(self.reserved_output_tokens)
                .saturating_sub(self.used_tokens),
        )
    }
}

/// When and how the loop compacts history on its own.
///
/// Defaults match kkagent's own behavior: compact at 85% of the usable window,
/// block the turn at 92%, reserve 50k tokens for the reply.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CompactionPolicy {
    /// Let the loop compact automatically. `false` leaves history untouched
    /// until the host calls [`Conversation::compact`] — useful when the host
    /// wants to decide based on its own UI.
    pub auto: bool,
    /// Fraction of the window that triggers a compaction, e.g. `0.85`.
    pub trigger_ratio: f64,
    /// Fraction of the window at which the next request is refused until
    /// compaction succeeds. `None` reuses the trigger ratio.
    pub block_ratio: Option<f64>,
    /// Tokens withheld from the history budget for the model's reply.
    pub reserved_output_tokens: u64,
}

impl Default for CompactionPolicy {
    fn default() -> Self {
        Self {
            auto: true,
            trigger_ratio: kkagent_core::DEFAULT_TRIGGER_RATIO,
            block_ratio: None,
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

    /// Refuse the next request past `ratio` until compaction succeeds.
    pub fn with_block_ratio(mut self, ratio: f64) -> Self {
        self.block_ratio = Some(ratio);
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
    /// Current context-window usage, without compacting.
    ///
    /// This is the same estimate the automatic compaction uses, so it is safe
    /// and cheap to call after every turn (for a UI meter, say).
    pub fn context_usage(&self) -> ContextUsage {
        let usage = self.snapshot_usage();
        ContextUsage {
            used_tokens: usage.used_tokens,
            max_tokens: usage.max_tokens,
            reserved_output_tokens: usage.reserved_output_tokens,
            estimated: true,
        }
    }

    /// Compact the history now, optionally with an instruction that steers what
    /// the summary keeps (e.g. "keep the failing test names").
    ///
    /// Returns a report instead of an error when there was nothing to do, so a
    /// host can call this unconditionally.
    pub async fn compact(&mut self, instruction: Option<&str>) -> anyhow::Result<CompactionReport> {
        // Everything borrowed from `self` is resolved before the mutable borrow
        // of the history, so the two never overlap.
        let config = self.agent_config();
        let alias = self.model_alias();
        let summarizer = resolve_compaction_model_alias(&config, Some(&alias));

        let messages = self.session_messages_mut();
        if messages.is_empty() {
            return Ok(CompactionReport {
                dropped_messages: 0,
                kept_user_messages: 0,
                summary: String::new(),
                summarizer_model: None,
            });
        }
        let before = messages.len();

        let result = compact_full_async(config, messages, instruction, Some(&alias), None).await;
        let after = messages.len();

        // Compaction rewrites the transcript wholesale; anything that tracks
        // message indices must not assume the old numbering survives.
        self.mark_transcript_rewritten();

        Ok(CompactionReport {
            dropped_messages: before.saturating_sub(after),
            kept_user_messages: result.kept_user_message_count,
            summary: result.summary,
            summarizer_model: summarizer,
        })
    }

    /// Remaining budget in tokens before the window is full, using the same
    /// estimator as automatic compaction.
    pub fn context_remaining(&self) -> Option<u64> {
        self.context_usage().remaining_tokens()
    }

    /// Token count of the next request, without a provider call.
    pub fn estimated_request_tokens(&self) -> u64 {
        TokenCounter::estimate_messages(self.messages())
    }
}
