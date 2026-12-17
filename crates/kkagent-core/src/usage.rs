//! Session usage tracker (tokens / cache / steps).

use std::collections::BTreeMap;

use kkagent_protocol::{ModelUsageEntry, TokenUsage};
use serde::{Deserialize, Serialize};

pub use kkagent_protocol::cache_hit_ratio_ex;

/// Well-known call-site labels for [`UsageService::record_labeled`].
pub mod usage_location {
    /// Primary conversation turns (any model, incl. mid-turn fallback switches).
    pub const MAIN: &str = "main";
    /// Auto/overflow compaction summary calls.
    pub const COMPACTION: &str = "compaction";
    /// Goal completion judge runs.
    pub const JUDGE: &str = "judge";
    /// Delegated subagent runs (incl. their nested turns).
    pub const SUBAGENT: &str = "subagent";
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageSnapshot {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_creation_input_tokens: u64,
    pub cache_read_input_tokens: u64,
    /// Provider semantics of `input_tokens` (`Some(false)` = Anthropic,
    /// `Some(true)` = OpenAI/Gemini, `None` = unknown/empty snapshot).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_includes_cache: Option<bool>,
    pub steps: u64,
    pub turns: u64,
}

impl UsageSnapshot {
    pub fn total_tokens(&self) -> u64 {
        self.input_tokens.saturating_add(self.output_tokens)
    }

    pub fn cache_hit_ratio(&self, input_includes_cache: Option<bool>) -> Option<f32> {
        cache_hit_ratio_ex(
            self.input_tokens,
            self.cache_creation_input_tokens,
            self.cache_read_input_tokens,
            input_includes_cache,
        )
    }

    /// The single provider call this snapshot describes, as a `TokenUsage`.
    /// Used to hand `last_step` to a client (resume payload) without the
    /// client having to know the bucket semantics.
    pub fn token_usage(&self) -> TokenUsage {
        TokenUsage::from_buckets(
            self.input_tokens,
            self.output_tokens,
            self.cache_creation_input_tokens,
            self.cache_read_input_tokens,
            self.input_includes_cache,
        )
    }
}

/// Everything a client needs to show `/usage` for a session: the running
/// totals, the last provider-measured step, and the per-model breakdown.
///
/// Persisted in `state.json` alongside todos/plan/thinking so a resumed
/// session reports the numbers the provider actually gave us instead of
/// zeros — or, worse, an estimate (see audit §4.27).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedUsage {
    #[serde(default)]
    pub total: UsageSnapshot,
    #[serde(default)]
    pub last_step: UsageSnapshot,
    #[serde(default)]
    pub by_model: Vec<ModelUsageEntry>,
    /// The provider-normalized lifetime spend (effective input + output, every
    /// call site and every delegated run).
    ///
    /// Persisted instead of recomputed because the summed buckets may come from
    /// more than one provider: `total.input_includes_cache` is the *latest*
    /// step's semantics, so re-deriving the figure from the buckets interpreted
    /// a mixed session under whichever provider ran last and produced a wrong
    /// per-turn delta baseline after a resume. `0` means "not recorded" (older
    /// `state.json`) and falls back to the bucket derivation.
    #[serde(default)]
    pub total_consumed: u64,
    /// Estimated size of the history after the last compaction, when no
    /// provider call has measured it yet.
    ///
    /// Compaction drops `last_step` (it described a history that no longer
    /// exists), which left a resumed session at `0` until the next LLM call.
    /// The estimate is the only number for that window, it is explicitly not a
    /// provider measurement, and the next primary call clears it.
    #[serde(default)]
    pub context_estimate: Option<u64>,
}

impl PersistedUsage {
    /// True when nothing was ever recorded — nothing worth writing.
    pub fn is_empty(&self) -> bool {
        self.total == UsageSnapshot::default()
            && self.by_model.is_empty()
            && self.context_estimate.is_none()
    }
}

#[derive(Debug, Default)]
pub struct UsageService {
    pub session: UsageSnapshot,
    pub last_step: UsageSnapshot,
    /// Last estimated context breakdown attached by the agent loop.
    pub last_context: Option<kkagent_protocol::ContextBreakdownInfo>,
    /// Estimated size of the history the last compaction left behind, valid
    /// only until a provider measurement arrives (see
    /// [`Self::set_context_estimate`]).
    pub context_estimate: Option<u64>,
    /// Cumulative usage keyed by `(model alias, call site)`.
    by_model: BTreeMap<(String, String), ModelUsageEntry>,
    /// Cumulative provider-normalized tokens (effective input + output).
    total_consumed: u64,
    /// `total_consumed` baseline captured at the current turn start; goal
    /// budgeting records the per-turn delta of this counter.
    turn_start_consumed: u64,
    /// Provider semantics of the recorded `input_tokens` (latest step wins).
    /// `None` until the first step with an explicit flag arrives.
    input_includes_cache: Option<bool>,
    /// Owning session, used to tag the durable `usage_events` rows so the
    /// dashboard's per-session drill-down can group by it. Empty for a
    /// detached service (tests, one-off trackers) — those rows are still
    /// aggregated by day, they just cannot be attributed to a session.
    session_id: String,
}

impl UsageService {
    pub fn new() -> Self {
        Self::default()
    }

    /// Bind the service to the session whose calls it records, so the durable
    /// `usage_events` rows carry a session id the dashboard can group by.
    pub fn with_session_id(mut self, session_id: impl Into<String>) -> Self {
        self.session_id = session_id.into();
        self
    }

    /// Rebind to another session (used by a subagent, whose ephemeral
    /// `sub-<agent_id>` id is not a session the dashboard can show).
    pub fn bind_session_id(&mut self, session_id: impl Into<String>) {
        self.session_id = session_id.into();
    }

    pub fn record(&mut self, usage: &TokenUsage) {
        self.record_labeled(usage, "", "");
    }

    /// Record a call's usage and attribute it to `model` at `location`.
    /// Empty `model`/`location` are displayed as `"?"` in the breakdown and
    /// skipped in event payloads only when the whole entry would be empty.
    ///
    /// Only the primary conversation call updates `last_step` — the "current
    /// context size" the client displays. A compaction summary is handed the
    /// *pre-compaction* history (routinely larger than the window, which is why
    /// the summarizer shrinks it) and a goal judge sees its own prompt; letting
    /// either overwrite `last_step` made the client report a context size the
    /// model was never in.
    ///
    /// The accumulated buckets are held under **one** provider semantics, fixed
    /// by the first call that declares one. A later call from the other
    /// provider (a model switch, a fallback, `/compact` on another alias) is
    /// rewritten to that flag before it is added: summing the raw buckets and
    /// reading the sum under whichever flag happened to come last dropped the
    /// cache buckets of the other provider entirely (or counted them twice).
    pub fn record_labeled(&mut self, usage: &TokenUsage, model: &str, location: &str) {
        if location == usage_location::MAIN {
            // `last_step` describes this single call, so it keeps the
            // provider's own numbers together with their flag.
            self.last_step = UsageSnapshot {
                input_tokens: usage.input_tokens,
                output_tokens: usage.output_tokens,
                cache_creation_input_tokens: usage.cache_creation_input_tokens,
                cache_read_input_tokens: usage.cache_read_input_tokens,
                input_includes_cache: usage.input_includes_cache,
                steps: 1,
                turns: 0,
            };
            // A measured number supersedes the post-compaction estimate.
            self.context_estimate = None;
        }
        // One semantics for every bucket this service holds: the first call
        // that declares one fixes it (a service that never learned its
        // provider falls back to the legacy heuristic downstream).
        let semantics = self.input_includes_cache.or(usage.input_includes_cache);
        self.input_includes_cache = semantics;
        let normalized = usage.normalized_to(semantics);
        let native = usage;
        let usage = &normalized;
        self.session.input_tokens = self.session.input_tokens.saturating_add(usage.input_tokens);
        self.session.output_tokens = self
            .session
            .output_tokens
            .saturating_add(usage.output_tokens);
        self.session.cache_creation_input_tokens = self
            .session
            .cache_creation_input_tokens
            .saturating_add(usage.cache_creation_input_tokens);
        self.session.cache_read_input_tokens = self
            .session
            .cache_read_input_tokens
            .saturating_add(usage.cache_read_input_tokens);
        self.session.steps = self.session.steps.saturating_add(1);
        self.total_consumed = self.total_consumed.saturating_add(
            usage
                .total_input_tokens()
                .saturating_add(usage.output_tokens),
        );
        if model.is_empty() && location.is_empty() {
            return;
        }
        let entry = self
            .by_model
            .entry((model.to_string(), location.to_string()))
            .or_default();
        entry.model = model.to_string();
        entry.location = location.to_string();
        entry.calls = entry.calls.saturating_add(1);
        entry.input_tokens = entry.input_tokens.saturating_add(usage.input_tokens);
        entry.output_tokens = entry.output_tokens.saturating_add(usage.output_tokens);
        entry.cache_creation_input_tokens = entry
            .cache_creation_input_tokens
            .saturating_add(usage.cache_creation_input_tokens);
        entry.cache_read_input_tokens = entry
            .cache_read_input_tokens
            .saturating_add(usage.cache_read_input_tokens);
        entry.input_includes_cache = usage.input_includes_cache;
        // Durable cross-session history (no-op when the global sink is not
        // installed or running under `cargo test`). The row keeps the
        // provider's own buckets: the store aggregates per model, and its
        // reader applies the same `cache_creation > 0` heuristic per row.
        crate::usage_store::try_record(self.usage_event(native, model, location));
    }

    /// Fold a delegated run's usage (a subagent) into this session's totals
    /// and per-model breakdown.
    ///
    /// The child ran its own `UsageService` and already wrote its own
    /// `usage_events` rows under its own session id, so this deliberately
    /// does **not** record another one — the durable history would count the
    /// spend twice. What it fixes is the parent's own accounting: without
    /// it, a session that delegated most of its work reported a fraction of
    /// what it actually spent.
    ///
    /// `last_step` stays untouched. The child's prompt is not the context
    /// the user is sitting in — the same reason [`Self::record_labeled`]
    /// only lets the main conversation set it.
    pub fn record_delegated(&mut self, usage: &TokenUsage, model: &str, calls: u64) {
        // The child may have run under the other provider's cache semantics.
        // Folding its buckets into totals that are read under *this* service's
        // flag would miscount, so normalize to the flag the destination carries.
        let usage = &usage.normalized_to(self.input_includes_cache);
        self.session.input_tokens = self.session.input_tokens.saturating_add(usage.input_tokens);
        self.session.output_tokens = self
            .session
            .output_tokens
            .saturating_add(usage.output_tokens);
        self.session.cache_creation_input_tokens = self
            .session
            .cache_creation_input_tokens
            .saturating_add(usage.cache_creation_input_tokens);
        self.session.cache_read_input_tokens = self
            .session
            .cache_read_input_tokens
            .saturating_add(usage.cache_read_input_tokens);
        self.session.steps = self.session.steps.saturating_add(calls);
        self.total_consumed = self.total_consumed.saturating_add(
            usage
                .total_input_tokens()
                .saturating_add(usage.output_tokens),
        );
        let location = usage_location::SUBAGENT;
        let entry = self
            .by_model
            .entry((model.to_string(), location.to_string()))
            .or_default();
        entry.model = model.to_string();
        entry.location = location.to_string();
        entry.calls = entry.calls.saturating_add(calls);
        entry.input_tokens = entry.input_tokens.saturating_add(usage.input_tokens);
        entry.output_tokens = entry.output_tokens.saturating_add(usage.output_tokens);
        entry.cache_creation_input_tokens = entry
            .cache_creation_input_tokens
            .saturating_add(usage.cache_creation_input_tokens);
        entry.cache_read_input_tokens = entry
            .cache_read_input_tokens
            .saturating_add(usage.cache_read_input_tokens);
        if usage.input_includes_cache.is_some() {
            entry.input_includes_cache = usage.input_includes_cache;
        }
    }

    /// The `usage_events` row for one call. Tagged with the owning session so
    /// the dashboard's per-session drill-down can group by it; an unbound
    /// service leaves it empty rather than inventing an id.
    fn usage_event(
        &self,
        usage: &TokenUsage,
        model: &str,
        location: &str,
    ) -> crate::usage_store::UsageEvent {
        crate::usage_store::UsageEvent {
            ts: crate::audit::now_rfc3339(),
            day: crate::usage_store::local_day_string(),
            session_id: self.session_id.clone(),
            model: model.to_string(),
            location: location.to_string(),
            input_tokens: usage.input_tokens,
            output_tokens: usage.output_tokens,
            cache_creation_input_tokens: usage.cache_creation_input_tokens,
            cache_read_input_tokens: usage.cache_read_input_tokens,
        }
    }

    /// Sorted snapshot of the per-model/per-location breakdown.
    pub fn by_model_entries(&self) -> Vec<ModelUsageEntry> {
        self.by_model.values().cloned().collect()
    }

    /// Provider semantics of the recorded input totals; `None` = unknown
    /// (legacy data), consumers fall back to the heuristic.
    pub fn input_includes_cache(&self) -> Option<bool> {
        self.input_includes_cache
    }

    /// Forget the last-step measurement because the history it described was
    /// rewritten (undo / compaction). The next primary call reports a fresh one;
    /// until then the context size is unknown rather than stale — including the
    /// post-compaction estimate, which described the history being rewound.
    pub fn clear_last_step(&mut self) {
        self.last_step = UsageSnapshot::default();
        self.context_estimate = None;
    }

    /// Record an *estimated* size for the history compaction just produced.
    ///
    /// A provider measurement cannot exist yet (compaction only invalidated
    /// the previous one), so without this the client showed `0%` right after
    /// `/compact` and after any resume that followed. It is dropped by the
    /// next primary call, whose measured number is the one clients display.
    pub fn set_context_estimate(&mut self, tokens: u64) {
        self.context_estimate = (tokens > 0).then_some(tokens);
    }

    /// The estimate that stands in for a missing provider measurement, if any.
    pub fn context_estimate(&self) -> Option<u64> {
        self.context_estimate
    }

    pub fn begin_turn(&mut self) {
        self.session.turns = self.session.turns.saturating_add(1);
        self.turn_start_consumed = self.total_consumed;
    }

    /// Provider-normalized tokens consumed by the current turn so far
    /// (effective input + output across all steps of the turn).
    pub fn turn_tokens(&self) -> u64 {
        self.total_consumed.saturating_sub(self.turn_start_consumed)
    }

    pub fn set_context(&mut self, ctx: kkagent_protocol::ContextBreakdownInfo) {
        self.last_context = Some(ctx);
    }

    /// Session-running totals as a snapshot. Carries the provider semantics
    /// flag, which lives on the service (latest step wins) rather than on the
    /// accumulating totals — a client needs it to interpret the cache buckets,
    /// and it must survive `clear_last_step` (undo / compaction).
    pub fn snapshot(&self) -> UsageSnapshot {
        let mut snapshot = self.session.clone();
        snapshot.input_includes_cache = self.input_includes_cache;
        snapshot
    }

    /// Serializable form for `state.json`: totals, the last provider-measured
    /// step and the per-model breakdown. `last_context` is deliberately left
    /// out — it describes one request's composition and is recomputed by the
    /// next call.
    pub fn persisted(&self) -> PersistedUsage {
        let mut total = self.session.clone();
        total.input_includes_cache = self.input_includes_cache;
        PersistedUsage {
            total,
            last_step: self.last_step.clone(),
            by_model: self.by_model.values().cloned().collect(),
            total_consumed: self.total_consumed,
            context_estimate: self.context_estimate,
        }
    }

    /// Rebuild from `state.json`. This is the only way a resumed session gets
    /// numbers before its first provider call, so it must not invent any: an
    /// empty snapshot is ignored (nothing to report → client shows unknown)
    /// and the buckets are restored verbatim.
    pub fn restore(&mut self, persisted: PersistedUsage) {
        if persisted.is_empty() {
            return;
        }
        self.session = persisted.total;
        self.last_step = persisted.last_step;
        self.context_estimate = persisted.context_estimate;
        self.by_model = persisted
            .by_model
            .into_iter()
            .map(|entry| ((entry.model.clone(), entry.location.clone()), entry))
            .collect();
        self.input_includes_cache = self
            .session
            .input_includes_cache
            .or(self.last_step.input_includes_cache);
        // Prefer the persisted lifetime spend. Re-deriving it from the summed
        // buckets would interpret them under `input_includes_cache` — the
        // *latest* step's semantics — which is wrong as soon as the session
        // mixed providers (the reason the audit flagged a bad delta baseline).
        // A `state.json` written before the field existed falls back to the
        // bucket derivation.
        self.total_consumed = if persisted.total_consumed > 0 {
            persisted.total_consumed
        } else {
            self.session.token_usage().context_size()
        };
        // No turn is in flight right after a restore, so the per-turn delta
        // starts at zero instead of reporting the whole session as "this turn".
        self.turn_start_consumed = self.total_consumed;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accumulates() {
        let mut u = UsageService::new();
        u.record(&TokenUsage {
            input_tokens: 10,
            output_tokens: 5,
            cache_creation_input_tokens: 0,
            cache_read_input_tokens: 4,
            input_includes_cache: Some(true),
        });
        assert_eq!(u.session.total_tokens(), 15);
        assert!((u.session.cache_hit_ratio(Some(true)).unwrap() - 0.4).abs() < 0.01);
    }

    /// `last_step` is the "current context size" the client displays, so only
    /// the primary conversation call may set it. A compaction summary is handed
    /// the pre-compaction history (routinely over the window) and a judge has
    /// its own prompt — neither describes the context the user is in.
    #[test]
    fn only_main_calls_set_the_last_step_context_size() {
        let usage = |input: u64| TokenUsage {
            input_tokens: input,
            output_tokens: 10,
            cache_creation_input_tokens: 0,
            cache_read_input_tokens: 0,
            input_includes_cache: Some(true),
        };
        let mut u = UsageService::new();
        u.record_labeled(&usage(1_000), "m", usage_location::MAIN);
        assert_eq!(u.last_step.input_tokens, 1_000);

        u.record_labeled(&usage(699_000), "m", usage_location::COMPACTION);
        assert_eq!(
            u.last_step.input_tokens, 1_000,
            "a compaction summary must not become the context size"
        );
        u.record_labeled(&usage(50_000), "m", usage_location::JUDGE);
        u.record_labeled(&usage(30_000), "m", usage_location::SUBAGENT);
        assert_eq!(u.last_step.input_tokens, 1_000);

        // The primary path still tracks live.
        u.record_labeled(&usage(1_500), "m", usage_location::MAIN);
        assert_eq!(u.last_step.input_tokens, 1_500);
        // ... and every call still lands in the totals.
        assert_eq!(
            u.session.input_tokens,
            1_000 + 699_000 + 50_000 + 30_000 + 1_500
        );
    }

    /// A delegated run's spend belongs to the session that delegated it: a
    /// session that hands most of its work to subagents used to report a
    /// fraction of what it actually spent, and `/usage` had no `subagent` row.
    #[test]
    fn delegated_usage_lands_in_the_session_totals() {
        let mut u = UsageService::new();
        u.record_labeled(
            &TokenUsage {
                input_tokens: 100,
                output_tokens: 10,
                cache_creation_input_tokens: 0,
                cache_read_input_tokens: 0,
                input_includes_cache: Some(true),
            },
            "oai/glm-5.3",
            usage_location::MAIN,
        );
        u.record_delegated(
            &TokenUsage {
                input_tokens: 900,
                output_tokens: 150,
                cache_creation_input_tokens: 0,
                cache_read_input_tokens: 0,
                input_includes_cache: Some(true),
            },
            "oai/glm-5.3",
            7,
        );

        assert_eq!(u.session.input_tokens, 1_000, "the child's spend counts");
        assert_eq!(u.session.output_tokens, 160);
        assert_eq!(
            u.session.steps, 8,
            "a delegated run is as many steps as the child actually made"
        );
        // The child's prompt is not the context the user is in, so the
        // displayed context size must stay the main conversation's.
        assert_eq!(
            u.last_step.input_tokens, 100,
            "delegated work must not become the context size"
        );

        let entries = u.by_model_entries();
        let subagent = entries
            .iter()
            .find(|e| e.location == usage_location::SUBAGENT)
            .expect("a subagent row exists");
        assert_eq!(subagent.calls, 7);
        assert_eq!(subagent.input_tokens, 900);

        // Two children on the same alias merge into one row, not one per run.
        u.record_delegated(
            &TokenUsage {
                input_tokens: 100,
                output_tokens: 20,
                cache_creation_input_tokens: 0,
                cache_read_input_tokens: 0,
                input_includes_cache: Some(true),
            },
            "oai/glm-5.3",
            2,
        );
        let entries = u.by_model_entries();
        assert_eq!(
            entries
                .iter()
                .filter(|e| e.location == usage_location::SUBAGENT)
                .count(),
            1
        );
        let subagent = entries
            .iter()
            .find(|e| e.location == usage_location::SUBAGENT)
            .unwrap();
        assert_eq!(subagent.calls, 9);
        assert_eq!(subagent.input_tokens, 1_000);
    }

    /// A child measured under the other provider's cache semantics must be
    /// normalized to the destination's flag, or the folded buckets describe a
    /// different amount of input than the totals claim to hold.
    #[test]
    fn delegated_usage_is_normalized_across_provider_semantics() {
        // Main on OpenAI semantics: `input_tokens` already includes cached.
        let mut u = UsageService::new();
        u.record_labeled(
            &TokenUsage {
                input_tokens: 1_000,
                output_tokens: 0,
                cache_creation_input_tokens: 0,
                cache_read_input_tokens: 400,
                input_includes_cache: Some(true),
            },
            "oai/main",
            usage_location::MAIN,
        );
        // Child on Anthropic semantics: `input_tokens` excludes the cache
        // buckets, and the cache read dwarfs the uncached part.
        u.record_delegated(
            &TokenUsage {
                input_tokens: 2_000,
                output_tokens: 0,
                cache_creation_input_tokens: 3_000,
                cache_read_input_tokens: 95_000,
                input_includes_cache: Some(false),
            },
            "anthropic/cheap",
            1,
        );

        // Folded into OpenAI semantics: the child's cache buckets become part
        // of `input_tokens` so the session total is a true effective input.
        let snap = u.snapshot();
        assert_eq!(snap.input_tokens, 1_000 + 100_000);
        assert_eq!(
            snap.token_usage().total_input_tokens(),
            101_000,
            "the session total keeps the child's 100k cache read (the main's 400 is \
             already inside its own 1000)"
        );
        // The cache buckets survive the fold. They are now the cached *subset*
        // of `input_tokens`, but "part of the input" is not "does not exist":
        // zeroing them threw away the cache hit ratio and made the client bill
        // every cached token at the full input rate.
        assert_eq!(snap.cache_creation_input_tokens, 3_000);
        assert_eq!(snap.cache_read_input_tokens, 95_400);
        let ratio = snap
            .cache_hit_ratio(Some(true))
            .expect("the cache read is still measurable");
        assert!(
            (ratio - 95_400.0 / 101_000.0).abs() < 0.01,
            "hit ratio {ratio} must describe the real cache read"
        );
        // The per-model row carries the same normalization.
        let subagent = u
            .by_model_entries()
            .into_iter()
            .find(|e| e.location == usage_location::SUBAGENT)
            .expect("a subagent row");
        assert_eq!(subagent.input_tokens, 100_000);
        assert_eq!(subagent.cache_creation_input_tokens, 3_000);
        assert_eq!(subagent.cache_read_input_tokens, 95_000);
    }

    /// A session that ran on both providers must not lose the cache buckets of
    /// whichever one came first.
    ///
    /// The accumulated buckets are read under *one* flag, so every call is
    /// rewritten to it before being added. Summing the raw buckets and letting
    /// the latest flag decide made `total_input_tokens()` report 7k instead of
    /// 105k for an Anthropic turn (2k input + 98k cache read) followed by an
    /// OpenAI one (5k). A model switch, a fallback and `/compact` all trigger
    /// this within a single session.
    #[test]
    fn mixed_provider_sessions_keep_every_token() {
        let anthropic = TokenUsage {
            input_tokens: 2_000,
            output_tokens: 0,
            cache_creation_input_tokens: 0,
            cache_read_input_tokens: 98_000,
            input_includes_cache: Some(false),
        };
        let openai = TokenUsage {
            input_tokens: 5_000,
            output_tokens: 0,
            cache_creation_input_tokens: 0,
            cache_read_input_tokens: 0,
            input_includes_cache: Some(true),
        };

        let mut anthropic_first = UsageService::new();
        anthropic_first.record_labeled(&anthropic, "claude", usage_location::MAIN);
        anthropic_first.record_labeled(&openai, "oai/glm", usage_location::MAIN);
        assert_eq!(
            anthropic_first
                .snapshot()
                .token_usage()
                .total_input_tokens(),
            105_000,
            "the OpenAI turn must not hide the Anthropic cache read"
        );
        assert_eq!(
            anthropic_first.snapshot().input_includes_cache,
            Some(false),
            "the semantics is fixed by the first call that declares one"
        );
        // The single-call snapshot still describes the call it measured.
        assert_eq!(anthropic_first.last_step.input_tokens, 5_000);
        assert_eq!(anthropic_first.last_step.input_includes_cache, Some(true));

        let mut openai_first = UsageService::new();
        openai_first.record_labeled(&openai, "oai/glm", usage_location::MAIN);
        openai_first.record_labeled(&anthropic, "claude", usage_location::MAIN);
        assert_eq!(
            openai_first.snapshot().token_usage().total_input_tokens(),
            105_000,
            "and the other order must report the same total"
        );
        assert_eq!(openai_first.snapshot().input_includes_cache, Some(true));
    }

    /// The per-model rows keep the same one-semantics invariant: a row is read
    /// under its own flag, so a call from the other provider is folded in.
    #[test]
    fn a_model_row_holds_one_provider_semantics() {
        let mut u = UsageService::new();
        u.record_labeled(
            &TokenUsage {
                input_tokens: 2_000,
                output_tokens: 0,
                cache_creation_input_tokens: 0,
                cache_read_input_tokens: 98_000,
                input_includes_cache: Some(false),
            },
            "claude",
            usage_location::MAIN,
        );
        // Fallback: the same row, now measured by an OpenAI-style provider.
        u.record_labeled(
            &TokenUsage {
                input_tokens: 5_000,
                output_tokens: 0,
                cache_creation_input_tokens: 0,
                cache_read_input_tokens: 0,
                input_includes_cache: Some(true),
            },
            "claude",
            usage_location::MAIN,
        );

        let row = u
            .by_model_entries()
            .into_iter()
            .find(|e| e.model == "claude")
            .expect("one row per model+location");
        assert_eq!(
            row.total_input_tokens(),
            105_000,
            "the fallback call must be folded into the row's semantics"
        );
        assert_eq!(row.input_includes_cache, Some(false));
        assert_eq!(row.cache_read_input_tokens, 98_000);
    }

    /// The persisted snapshot is what a resumed session reports before its
    /// first provider call, so it must round-trip exactly — and an empty one
    /// must stay empty rather than invent zeros.
    #[test]
    fn persisted_usage_round_trips_through_state_json() {
        let mut u = UsageService::new();
        assert!(u.persisted().is_empty(), "nothing recorded yet");

        u.record_labeled(
            &TokenUsage {
                input_tokens: 400,
                output_tokens: 60,
                cache_creation_input_tokens: 0,
                cache_read_input_tokens: 0,
                input_includes_cache: Some(true),
            },
            "oai/glm-5.3",
            usage_location::MAIN,
        );
        u.record_labeled(
            &TokenUsage {
                input_tokens: 90,
                output_tokens: 20,
                cache_creation_input_tokens: 0,
                cache_read_input_tokens: 0,
                input_includes_cache: Some(true),
            },
            "oai/glm-5.3",
            usage_location::SUBAGENT,
        );

        let json = serde_json::to_string(&u.persisted()).unwrap();
        let restored_persisted: PersistedUsage = serde_json::from_str(&json).unwrap();
        let mut restored = UsageService::new();
        restored.restore(restored_persisted);

        assert_eq!(restored.snapshot().input_tokens, 490);
        assert_eq!(restored.snapshot().output_tokens, 80);
        assert_eq!(restored.snapshot().steps, 2);
        assert_eq!(
            restored.last_step.input_tokens, 400,
            "the last main call — not the running total — is the context size"
        );
        assert_eq!(restored.by_model_entries().len(), 2);
        assert_eq!(restored.input_includes_cache(), Some(true));
        assert_eq!(
            restored.turn_tokens(),
            0,
            "a restored session starts with no turn in flight"
        );

        // An empty snapshot must not overwrite a live service: "nothing
        // recorded" is not the same as "all zeros".
        let mut fresh = UsageService::new();
        fresh.restore(PersistedUsage::default());
        assert!(fresh.persisted().is_empty());
    }

    /// The durable history row must name its session — otherwise the
    /// dashboard's per-session panel groups every session under one empty id.
    #[test]
    fn usage_event_names_the_owning_session() {
        let call = TokenUsage {
            input_tokens: 300,
            output_tokens: 40,
            cache_creation_input_tokens: 0,
            cache_read_input_tokens: 0,
            input_includes_cache: Some(true),
        };
        let bound = UsageService::new().with_session_id("sess-42");
        let event = bound.usage_event(&call, "oai/glm-5.3", usage_location::MAIN);
        assert_eq!(event.session_id, "sess-42");
        assert_eq!(event.model, "oai/glm-5.3");
        assert_eq!(event.location, usage_location::MAIN);
        assert_eq!(event.input_tokens, 300);

        // A service nobody bound stays empty rather than inventing an id.
        let detached = UsageService::new();
        assert!(detached
            .usage_event(&call, "m", usage_location::MAIN)
            .session_id
            .is_empty());
    }

    /// `snapshot()` carries the provider semantics flag. A client cannot
    /// interpret the cache buckets without it, and it has to survive
    /// `clear_last_step` — undo / compaction wipe the last-step measurement
    /// but the session totals (and their semantics) are still history.
    #[test]
    fn snapshot_keeps_the_provider_flag_after_the_last_step_is_cleared() {
        let mut u = UsageService::new();
        u.record_labeled(
            &TokenUsage {
                input_tokens: 500,
                output_tokens: 40,
                cache_creation_input_tokens: 0,
                cache_read_input_tokens: 0,
                // Anthropic-style: input excludes the cache buckets.
                input_includes_cache: Some(false),
            },
            "claude",
            usage_location::MAIN,
        );
        assert_eq!(u.snapshot().input_includes_cache, Some(false));

        u.clear_last_step();
        assert!(
            u.last_step == UsageSnapshot::default(),
            "precondition: the measurement is gone"
        );
        assert_eq!(
            u.snapshot().input_includes_cache,
            Some(false),
            "the totals still need their provider semantics"
        );
        assert_eq!(
            u.persisted().total.input_includes_cache,
            Some(false),
            "and so does the persisted copy"
        );
    }

    /// A compaction leaves no provider measurement, and the client used to read
    /// `0%` until the next call. The estimate stands in for it — and must not
    /// outlive it.
    #[test]
    fn context_estimate_fills_the_gap_until_a_measurement_arrives() {
        let mut u = UsageService::new();
        u.set_context_estimate(12_000);
        assert_eq!(u.context_estimate(), Some(12_000));
        assert!(
            u.persisted().context_estimate == Some(12_000),
            "a resume before the next call must still show the compressed size"
        );
        assert!(
            !u.persisted().is_empty(),
            "an estimate alone is worth writing"
        );

        // The next primary call measures the history: its number is the one
        // clients display, so the estimate has to go.
        u.record_labeled(
            &TokenUsage {
                input_tokens: 9_000,
                output_tokens: 100,
                cache_creation_input_tokens: 0,
                cache_read_input_tokens: 0,
                input_includes_cache: Some(true),
            },
            "m",
            usage_location::MAIN,
        );
        assert_eq!(u.context_estimate(), None);

        // A second compaction replaces the estimate with the new size, and
        // undo (history rewound) drops it entirely.
        u.set_context_estimate(4_000);
        assert_eq!(u.context_estimate(), Some(4_000));
        u.clear_last_step();
        assert_eq!(u.context_estimate(), None);

        // Zero is not an estimate — it would read as an empty context.
        u.set_context_estimate(0);
        assert_eq!(u.context_estimate(), None);
    }

    #[test]
    fn labeled_records_group_by_model_and_location() {
        let mut u = UsageService::new();
        u.record_labeled(
            &TokenUsage {
                input_tokens: 100,
                output_tokens: 10,
                cache_creation_input_tokens: 0,
                cache_read_input_tokens: 0,
                input_includes_cache: Some(true),
            },
            "oai/glm-5.3",
            usage_location::MAIN,
        );
        u.record_labeled(
            &TokenUsage {
                input_tokens: 50,
                output_tokens: 5,
                cache_creation_input_tokens: 0,
                cache_read_input_tokens: 0,
                input_includes_cache: Some(true),
            },
            "oai/glm-5.3",
            usage_location::MAIN,
        );
        u.record_labeled(
            &TokenUsage {
                input_tokens: 2000,
                output_tokens: 300,
                cache_creation_input_tokens: 0,
                cache_read_input_tokens: 0,
                input_includes_cache: Some(true),
            },
            "glm-5.3-flash",
            usage_location::COMPACTION,
        );
        u.record_labeled(
            &TokenUsage {
                input_tokens: 700,
                output_tokens: 900,
                cache_creation_input_tokens: 0,
                cache_read_input_tokens: 0,
                input_includes_cache: Some(true),
            },
            "glm-5.3-flash",
            usage_location::SUBAGENT,
        );
        let entries = u.by_model_entries();
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].model, "glm-5.3-flash");
        assert_eq!(entries[0].location, usage_location::COMPACTION);
        assert_eq!(entries[0].calls, 1);
        assert_eq!(entries[0].total_tokens(), 2300);
        assert_eq!(entries[1].location, usage_location::SUBAGENT);
        assert_eq!(entries[2].model, "oai/glm-5.3");
        assert_eq!(entries[2].calls, 2);
        assert_eq!(entries[2].total_input_tokens(), 150);
        // Plain `record` (no labels) never lands in the breakdown.
        u.record(&TokenUsage {
            input_tokens: 1,
            output_tokens: 1,
            cache_creation_input_tokens: 0,
            cache_read_input_tokens: 0,
            input_includes_cache: None,
        });
        assert_eq!(u.by_model_entries().len(), 3);
    }

    #[test]
    fn cache_hit_ratio_openai_style() {
        // OpenAI: input_tokens already includes cached tokens.
        // 400 cached out of 1000 total input → 40%.
        let r = cache_hit_ratio_ex(1000, 0, 400, Some(true)).unwrap();
        assert!((r - 0.4).abs() < 0.01);
    }

    #[test]
    fn cache_hit_ratio_anthropic_style() {
        // Anthropic: input excludes cache; total = 100 + 400 + 500 = 1000,
        // cache_read = 500 → 50%.
        let r = cache_hit_ratio_ex(100, 400, 500, Some(false)).unwrap();
        assert!((r - 0.5).abs() < 0.01);

        // Steady-state hit: mostly cache reads.
        // total = 200 + 100 + 2700 = 3000, read = 2700 → 90%.
        let r = cache_hit_ratio_ex(200, 100, 2_700, Some(false)).unwrap();
        assert!((r - 0.9).abs() < 0.01);
    }

    #[test]
    fn cache_hit_ratio_semantics_mismatch_caps_at_one() {
        // Anthropic data + OpenAI math would give 500/100 = 5.0; the explicit
        // flag keeps the ratio in [0, 1].
        let r = cache_hit_ratio_ex(100, 0, 500, Some(false)).unwrap();
        assert!((r - 500.0 / 600.0).abs() < 0.01);
    }

    #[test]
    fn cache_hit_ratio_none_when_no_read() {
        assert!(cache_hit_ratio_ex(1000, 500, 0, None).is_none());
        assert!(cache_hit_ratio_ex(0, 0, 0, None).is_none());
        // All-cache edge: total = 0 + 0 + 10 → ratio 1.0, not None.
        let r = cache_hit_ratio_ex(0, 0, 10, Some(false)).unwrap();
        assert!((r - 1.0).abs() < 1e-6);
    }

    #[test]
    fn turn_tokens_across_multi_step_turn() {
        let mut u = UsageService::new();
        u.begin_turn();
        // Anthropic semantics: input excludes cache buckets.
        u.record(&TokenUsage {
            input_tokens: 100,
            output_tokens: 50,
            cache_creation_input_tokens: 400,
            cache_read_input_tokens: 0,
            input_includes_cache: Some(false),
        });
        u.record(&TokenUsage {
            input_tokens: 100,
            output_tokens: 30,
            cache_creation_input_tokens: 0,
            cache_read_input_tokens: 500,
            input_includes_cache: Some(false),
        });
        // Effective input: (100+400) + (100+500) = 1100, output: 80.
        assert_eq!(u.turn_tokens(), 1180);

        // Next turn starts a fresh baseline.
        u.begin_turn();
        assert_eq!(u.turn_tokens(), 0);
        u.record(&TokenUsage {
            input_tokens: 200,
            output_tokens: 10,
            cache_creation_input_tokens: 0,
            cache_read_input_tokens: 0,
            input_includes_cache: None,
        });
        assert_eq!(u.turn_tokens(), 210);
    }

    #[test]
    fn turn_tokens_openai_style_usage() {
        let mut u = UsageService::new();
        u.begin_turn();
        // OpenAI semantics: input_tokens already includes cached tokens;
        // effective input stays 1000 (no double counting).
        u.record(&TokenUsage {
            input_tokens: 1000,
            output_tokens: 200,
            cache_creation_input_tokens: 0,
            cache_read_input_tokens: 400,
            input_includes_cache: Some(true),
        });
        assert_eq!(u.turn_tokens(), 1200);
    }

    /// A session that used both providers must restore its lifetime spend
    /// rather than re-deriving it from the summed buckets under the *latest*
    /// step's semantics. With an Anthropic step followed by an OpenAI one, the
    /// bucket derivation reads the whole history as OpenAI-style and drops the
    /// Anthropic cache buckets — a wrong baseline makes the next turn's delta
    /// (and the goal budget) wrong.
    #[test]
    fn restore_keeps_the_lifetime_spend_of_a_mixed_provider_session() {
        let mut u = UsageService::new();
        u.begin_turn();
        // Anthropic step: 2k uncached + 3k written + 95k read = 100k input.
        u.record(&TokenUsage {
            input_tokens: 2_000,
            output_tokens: 1_000,
            cache_creation_input_tokens: 3_000,
            cache_read_input_tokens: 95_000,
            input_includes_cache: Some(false),
        });
        // OpenAI step: 5k input (already includes its 4k of cached), 500 out.
        u.record(&TokenUsage {
            input_tokens: 5_000,
            output_tokens: 500,
            cache_creation_input_tokens: 0,
            cache_read_input_tokens: 4_000,
            input_includes_cache: Some(true),
        });
        let before = u.turn_tokens();
        assert_eq!(before, 100_000 + 1_000 + 5_000 + 500);

        let mut restored = UsageService::new();
        restored.restore(u.persisted());
        assert_eq!(
            restored.turn_tokens(),
            0,
            "a restored session has no turn in flight"
        );
        // The next step's delta must measure from the true lifetime spend.
        restored.begin_turn();
        restored.record(&TokenUsage {
            input_tokens: 7_000,
            output_tokens: 100,
            cache_creation_input_tokens: 0,
            cache_read_input_tokens: 0,
            input_includes_cache: Some(true),
        });
        assert_eq!(
            restored.turn_tokens(),
            7_100,
            "the delta must not include history the buckets mis-attribute"
        );
    }

    /// `state.json` written before `total_consumed` existed still resumes: the
    /// bucket derivation is the fallback.
    #[test]
    fn restore_falls_back_to_the_buckets_for_a_legacy_snapshot() {
        let mut legacy = UsageService::new();
        legacy.record_labeled(
            &TokenUsage {
                input_tokens: 400,
                output_tokens: 60,
                cache_creation_input_tokens: 0,
                cache_read_input_tokens: 0,
                input_includes_cache: Some(true),
            },
            "oai/glm-5.3",
            usage_location::MAIN,
        );
        let mut json = serde_json::to_value(legacy.persisted()).unwrap();
        json.as_object_mut().unwrap().remove("total_consumed");
        let restored_persisted: PersistedUsage = serde_json::from_value(json).unwrap();
        assert_eq!(restored_persisted.total_consumed, 0);

        let mut restored = UsageService::new();
        restored.restore(restored_persisted);
        assert_eq!(restored.turn_tokens(), 0);
        restored.begin_turn();
        restored.record(&TokenUsage {
            input_tokens: 100,
            output_tokens: 10,
            cache_creation_input_tokens: 0,
            cache_read_input_tokens: 0,
            input_includes_cache: Some(true),
        });
        assert_eq!(restored.turn_tokens(), 110);
    }
}
