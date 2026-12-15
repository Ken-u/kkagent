//! TUI event routing for the workspace tab strip.
//!
//! Every agent event goes through [`SessionEventRouter::on_event`] once, which
//! keeps each session's tab (existence, status, dirty flag) and the footer's
//! usage numbers in step. The active session's own status lives on `AppState`
//! and is handled by the interpreter in `app.rs`; this router deliberately does
//! not mirror it.
//!
//! (It used to also keep `status` / `last_error` / `turn_active` on itself,
//! written by both this router and `app.rs` and read by nobody — a third copy
//! of state the interpreter already owns.)

use kkagent_protocol::{AgentEvent, SessionStatus};

use crate::chrome::{StatusBarModel, TabStrip};

#[derive(Debug, Default)]
pub struct SessionEventRouter {}

impl SessionEventRouter {
    pub fn on_event(
        &mut self,
        ev: &AgentEvent,
        tabs: &mut TabStrip,
        status: &mut StatusBarModel,
        current_session_id: Option<&str>,
    ) {
        let sid = ev.session_id();
        let is_current = current_session_id == Some(sid);
        match ev {
            AgentEvent::StatusUpdate {
                session_id,
                status: s,
            } => {
                if s.is_busy() {
                    tabs.ensure_tab(session_id, "session");
                }
                tabs.set_status(session_id, *s);
                if is_current {
                    status.status = *s;
                }
            }
            AgentEvent::TurnStart { session_id } => {
                tabs.ensure_tab(session_id, "session");
                tabs.mark_dirty(session_id, true);
                tabs.set_status(session_id, SessionStatus::Thinking);
                if is_current {
                    status.status = SessionStatus::Thinking;
                }
            }
            AgentEvent::TurnEnd { session_id, .. } => {
                tabs.mark_dirty(session_id, false);
                tabs.set_status(session_id, SessionStatus::Idle);
                if is_current {
                    status.status = SessionStatus::Idle;
                }
            }
            AgentEvent::UsageUpdate { usage, .. } if is_current => {
                // Single-call context size — NOT a running total. (Mirrors the
                // `approx_tokens` assignment in app.rs; the value is re-synced
                // from `approx_tokens` every render frame via components.rs.)
                status.tokens = usage.context_size();
                // Provider semantics must ride along: with Anthropic data
                // (input excludes cache buckets) and the None heuristic, a
                // pure cache-read request (creation == 0, read >> input) makes
                // read/input blow past 1.0.
                status.cache_hit = usage.cache_hit_ratio();
            }
            _ => {}
        }
    }
}
