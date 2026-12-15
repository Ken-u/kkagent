//! TUI controllers — session events, streaming UI, tasks (kimi-code controllers).

use kkagent_protocol::{AgentEvent, SessionStatus};

use crate::chrome::{StatusBarModel, TabStrip};

#[derive(Debug)]
pub struct SessionEventRouter {
    pub status: SessionStatus,
    pub last_error: Option<String>,
    pub turn_active: bool,
}

impl Default for SessionEventRouter {
    fn default() -> Self {
        Self {
            status: SessionStatus::Idle,
            last_error: None,
            turn_active: false,
        }
    }
}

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
                if !matches!(s, SessionStatus::Idle) {
                    tabs.ensure_tab(session_id, "session");
                }
                tabs.set_status(session_id, *s);
                if is_current {
                    self.status = *s;
                    status.status = *s;
                    if matches!(s, SessionStatus::Idle | SessionStatus::Compacting) {
                        self.turn_active = false;
                    }
                }
            }
            AgentEvent::TurnStart { session_id } => {
                tabs.ensure_tab(session_id, "session");
                tabs.mark_dirty(session_id, true);
                tabs.set_status(session_id, SessionStatus::Thinking);
                if is_current {
                    self.turn_active = true;
                    status.status = SessionStatus::Thinking;
                }
            }
            AgentEvent::TurnEnd { session_id, .. } => {
                tabs.mark_dirty(session_id, false);
                tabs.set_status(session_id, SessionStatus::Idle);
                if is_current {
                    self.turn_active = false;
                    status.status = SessionStatus::Idle;
                    self.status = SessionStatus::Idle;
                }
            }
            AgentEvent::Error { message, .. } if is_current => {
                self.last_error = Some(message.clone());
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
                status.cache_hit = kkagent_protocol::cache_hit_ratio_ex(
                    usage.input_tokens,
                    usage.cache_creation_input_tokens,
                    usage.cache_read_input_tokens,
                    usage.input_includes_cache,
                );
            }
            _ => {}
        }
    }
}
