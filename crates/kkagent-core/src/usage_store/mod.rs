//! Durable, cross-session token usage history.
//!
//! Every LLM call lands in `usage_events` (one row per call) and is folded
//! into `usage_daily` (one row per `(day, model, location)`). The web
//! dashboard reads only `usage_daily` for the 30-day charts; `usage_events`
//! keeps session-level drill-down for the last 30 days and is trimmed by
//! [`UsageStore::cleanup_expired`] so the database cannot grow unbounded.
//!
//! Writes go through a process-wide sink ([`set_global`]) so every call
//! site — main turns, nested subagents, compaction summaries, the goal
//! judge — records without each having to thread a store handle through.
//! This mirrors the audit trail's global-writer pattern.
//!
//! Storage is behind [`UsageSink`]; the SQLite-backed `UsageStore` (cargo
//! feature `sqlite`) is the built-in one. With no sink installed nothing is
//! recorded, which is the default for an embedded agent.

use std::sync::Arc;
use std::sync::OnceLock;

use chrono::Datelike;
use serde::Serialize;

#[cfg(feature = "sqlite")]
mod sqlite;
#[cfg(feature = "sqlite")]
pub use sqlite::{cleanup_expired_global, global_snapshot, set_global, UsageStore};

/// Per-day retention for `usage_events` (drill-down rows). `usage_daily`
/// aggregates are kept forever — they are bounded by days × models × sites.
pub const EVENT_RETENTION_DAYS: i64 = 30;

/// One LLM call's token usage, attributed to a model at a call site.
#[derive(Debug, Clone, Serialize)]
pub struct UsageEvent {
    /// RFC 3339 timestamp of the call.
    pub ts: String,
    /// Local calendar day (`YYYY-MM-DD`) used for daily aggregation.
    pub day: String,
    pub session_id: String,
    pub model: String,
    /// `main` | `subagent` | `compaction` | `judge`.
    pub location: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_creation_input_tokens: u64,
    pub cache_read_input_tokens: u64,
}

/// One `(day, model, location)` aggregate as stored in / read from
/// `usage_daily`.
#[derive(Debug, Clone, Serialize)]
pub struct DailyUsage {
    pub day: String,
    pub model: String,
    pub location: String,
    pub calls: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_creation_input_tokens: u64,
    pub cache_read_input_tokens: u64,
}

impl DailyUsage {
    /// Provider-normalized effective input (cache buckets folded in).
    pub fn total_input_tokens(&self) -> u64 {
        // Anthropic-style rows (input excludes cache buckets) are detected
        // the same way as `TokenUsage`: a row never mixes semantics within
        // one model, and cache_creation > 0 implies Anthropic reporting.
        if self.cache_creation_input_tokens > 0 {
            self.input_tokens
                .saturating_add(self.cache_creation_input_tokens)
                .saturating_add(self.cache_read_input_tokens)
        } else {
            self.input_tokens
        }
    }

    pub fn total_tokens(&self) -> u64 {
        self.total_input_tokens().saturating_add(self.output_tokens)
    }
}

/// Per-session totals derived from the retention-bounded event table.
#[derive(Debug, Clone, Serialize)]
pub struct SessionUsage {
    pub session_id: String,
    pub calls: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_creation_input_tokens: u64,
    pub cache_read_input_tokens: u64,
}

/// Local calendar day for "now" — the dashboard's day boundaries follow the
/// user's clock, not UTC.
pub fn local_day_string() -> String {
    let now = chrono::Local::now();
    format!("{:04}-{:02}-{:02}", now.year(), now.month(), now.day())
}

/// Where usage events go. Installed once per process with
/// [`set_global_sink`]; a host on a platform without SQLite implements this
/// over whatever it has (or just forwards events to its own analytics).
pub trait UsageSink: Send + Sync {
    fn record(&self, event: &UsageEvent) -> anyhow::Result<()>;
}

// --- Process-wide sink -------------------------------------------------

static GLOBAL_SINK: OnceLock<Arc<dyn UsageSink>> = OnceLock::new();

/// Install the process-wide usage sink. Later calls are no-ops (first wins).
pub fn set_global_sink(sink: Arc<dyn UsageSink>) {
    let _ = GLOBAL_SINK.set(sink);
}

/// Record through the global sink when installed. Failures are logged and
/// swallowed; test builds never write (same policy as the audit trail).
pub fn try_record(event: UsageEvent) {
    if cfg!(test) {
        return;
    }
    let Some(sink) = GLOBAL_SINK.get() else {
        return;
    };
    if let Err(error) = sink.record(&event) {
        tracing::warn!("usage record failed: {error:#}");
    }
}
