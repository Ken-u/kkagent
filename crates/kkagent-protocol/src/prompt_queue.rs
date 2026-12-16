//! Next-turn prompt queue — the server owns it, the client mirrors it.
//!
//! While a turn runs, extra prompts a user types are queued for the next turn.
//! The queue semantics (order, the pause after an interrupt, which item flushes
//! next) live here so every client — TUI, HTTP, web UI, MCP — agrees, and so a
//! queued prompt survives a client crash, a detach, or a second client
//! attaching. The server flushes the queue itself when a turn ends; a client
//! never decides that.

use serde::{Deserialize, Serialize};

/// One queued prompt.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct QueuedPromptItem {
    /// Stable id so a client can recognise the item across updates.
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub text: String,
    /// `(media_type, base64)` pairs attached to the prompt.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<(String, String)>,
    /// Send as a steer into the running turn instead of waiting for the next
    /// turn. A steer-marked item that is flushed while the session looks idle
    /// (a goal-continuation step boundary) must still take the steer path.
    #[serde(default)]
    pub as_steer: bool,
}

/// The whole queue for one session, as the server holds it.
///
/// Deliberately carries no client UI state (no selection, no scroll): those
/// belong to whichever client is looking, and putting them here would make two
/// attached clients fight over one row highlight.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct PromptQueueState {
    #[serde(default)]
    pub items: Vec<QueuedPromptItem>,
    /// Flushing is paused: the user interrupted the turn, and sending the
    /// queued prompt right away would start a request they never asked for.
    /// Released by a new prompt or by an explicit resume.
    #[serde(default)]
    pub held: bool,
}

impl PromptQueueState {
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_round_trips_through_json() {
        let state = PromptQueueState {
            items: vec![QueuedPromptItem {
                id: "q1".into(),
                text: "next".into(),
                images: vec![("image/png".into(), "AAA".into())],
                as_steer: true,
            }],
            held: true,
        };
        let json = serde_json::to_value(&state).unwrap();
        assert_eq!(json["items"][0]["as_steer"], true);
        assert_eq!(json["held"], true);
        let back: PromptQueueState = serde_json::from_value(json).unwrap();
        assert_eq!(back, state);
    }

    #[test]
    fn an_empty_queue_is_the_default_and_omits_nothing_required() {
        let back: PromptQueueState = serde_json::from_value(serde_json::json!({})).unwrap();
        assert!(back.is_empty());
        assert!(!back.held);
    }
}
