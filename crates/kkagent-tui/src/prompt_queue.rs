//! Next-turn prompt queue — the client's mirror of the server's queue.
//!
//! The queue itself lives on the server (`kkagent_protocol::PromptQueueState`):
//! the server appends, pauses, and flushes it, and publishes every change as
//! `AgentEvent::PromptQueueUpdated`. This module is only what the TUI needs to
//! *render* and *ask for edits*:
//!
//! - [`DeliveryState`] — how one displayed user message is doing (local UI
//!   state; the server knows nothing about "sending…").
//! - [`PromptQueue`] — the mirrored items plus the two pieces of client-only
//!   state that must not be shared: which row the user is on, and whether the
//!   "paused" hint was already shown for this hold.

use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryState {
    Draft,
    Queued,
    Sending,
    Sent,
    Failed,
    Cancelled,
}

impl DeliveryState {
    pub fn label(self) -> &'static str {
        match self {
            Self::Draft => "draft",
            Self::Queued => "queued",
            Self::Sending => "sending…",
            Self::Sent => "",
            Self::Failed => "failed — edit & retry",
            Self::Cancelled => "cancelled",
        }
    }
}

/// One queued prompt as the client mirrors it.
///
/// A mirror of `kkagent_protocol::QueuedPromptItem`: every field comes from the
/// server, and the queue is per-session there, so there is no session id here —
/// the mirror belongs to the session it was built from.
#[derive(Debug, Clone)]
pub struct QueuedPrompt {
    /// Server-assigned id (`QueuedPromptItem::id`): the handle every queue edit
    /// (`remove`, `move`) is addressed by.
    pub id: String,
    pub text: String,
    pub images: Vec<(String, String)>,
    /// Server's `as_steer` flag, carried purely so the row label can say
    /// `[steer]`. The decision to steer (or to start a turn) is the server's.
    pub as_steer: bool,
}

impl QueuedPrompt {
    /// A prompt waiting for its turn, with a fresh id for the enqueue request.
    /// Used when the client asks the server to queue something; the id the
    /// server echoes back is the one that sticks.
    pub fn next_turn(text: impl Into<String>) -> Self {
        Self {
            id: Uuid::new_v4().to_string(),
            text: text.into(),
            images: Vec::new(),
            as_steer: false,
        }
    }

    pub fn to_wire(&self) -> serde_json::Value {
        serde_json::json!({
            "id": self.id,
            "text": self.text,
            "images": self.images.iter().map(|(media_type, data)| {
                serde_json::json!({ "media_type": media_type, "data": data })
            }).collect::<Vec<_>>(),
            "as_steer": self.as_steer,
        })
    }
}

/// The client's mirror of one session's queue.
#[derive(Debug, Clone, Default)]
pub struct PromptQueue {
    pub items: Vec<QueuedPrompt>,
    /// Which row the user is on — pure client UI state, never sent.
    pub selected: usize,
    /// Mirrors the server's `held`: automatic flushing is paused after an
    /// interrupt. The value comes from the server; the client only displays it.
    pub held: bool,
    /// The "queue paused" hint was already shown for the current hold (client
    /// UI state — so two clients do not each show it once).
    pub held_notified: bool,
}

impl PromptQueue {
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    /// Replace the mirror with a server state snapshot.
    ///
    /// Only the server-owned fields are taken from `state`; `selected` and
    /// `held_notified` are the client's and survive the update (a
    /// `held_notified` flag resets when the hold is lifted or a new hold
    /// starts, so the hint appears once per pause).
    pub fn apply_server_state(&mut self, state: &kkagent_protocol::PromptQueueState) {
        let was_held = self.held;
        self.items = state
            .items
            .iter()
            .map(|item| QueuedPrompt {
                id: item.id.clone(),
                text: item.text.clone(),
                images: item.images.clone(),
                as_steer: item.as_steer,
            })
            .collect();
        self.held = state.held;
        if !state.held || !was_held {
            // Leaving a hold, or entering a fresh one: the hint may be shown again.
            self.held_notified = false;
        }
        // Keep the cursor on a real row.
        self.selected = if self.items.is_empty() {
            0
        } else {
            self.selected.min(self.items.len() - 1)
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wire_state(items: &[(&str, &str)], held: bool) -> kkagent_protocol::PromptQueueState {
        kkagent_protocol::PromptQueueState {
            items: items
                .iter()
                .map(|(id, text)| kkagent_protocol::QueuedPromptItem {
                    id: (*id).into(),
                    text: (*text).into(),
                    images: Vec::new(),
                    as_steer: false,
                })
                .collect(),
            held,
        }
    }

    #[test]
    fn apply_server_state_mirrors_items_and_keeps_client_cursor_valid() {
        let mut q = PromptQueue {
            selected: 7,
            ..PromptQueue::default()
        };
        q.apply_server_state(&wire_state(&[("a", "first"), ("b", "second")], false));
        assert_eq!(q.items.len(), 2);
        assert_eq!(q.items[0].id, "a");
        assert_eq!(
            q.selected, 1,
            "a cursor past the end is clamped to a real row"
        );

        q.apply_server_state(&wire_state(&[], false));
        assert!(q.is_empty());
        assert_eq!(q.selected, 0);
    }

    /// The paused hint is shown once per hold; a fresh hold (or leaving one)
    /// re-arms it, a repeated snapshot of the same hold does not.
    #[test]
    fn held_notified_is_rearmed_only_when_the_hold_changes() {
        let mut q = PromptQueue::default();
        q.apply_server_state(&wire_state(&[("a", "x")], true));
        assert!(q.held);
        assert!(!q.held_notified, "a new hold can show the hint");

        q.held_notified = true;
        q.apply_server_state(&wire_state(&[("a", "x")], true));
        assert!(
            q.held_notified,
            "another snapshot of the same hold must not re-arm the hint"
        );

        q.apply_server_state(&wire_state(&[("a", "x")], false));
        assert!(!q.held);
        assert!(!q.held_notified);

        q.apply_server_state(&wire_state(&[("a", "x")], true));
        assert!(!q.held_notified, "a fresh hold re-arms the hint");
    }

    /// The mirror has no way to change itself: only a server snapshot moves
    /// items. This is the invariant that keeps the TUI from sending a prompt
    /// the server still has queued.
    #[test]
    fn the_mirror_only_changes_through_a_server_snapshot() {
        let mut q = PromptQueue::default();
        q.apply_server_state(&wire_state(&[("a", "first"), ("b", "second")], false));
        // Applying a snapshot the server would send after a pop is what removes.
        q.apply_server_state(&wire_state(&[("b", "second")], false));
        assert_eq!(q.items.len(), 1);
        assert_eq!(q.items[0].text, "second");
        // A fresh id for an outgoing enqueue request is the only local creation,
        // and it is only a request: nothing enters the mirror from it.
        let outgoing = QueuedPrompt::next_turn("typed");
        assert!(!outgoing.id.is_empty());
        assert!(q.items.iter().all(|item| item.id != outgoing.id));
    }
}
