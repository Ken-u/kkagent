//! Per-session TUI view state that must not leak across session switches.

use crate::input::InputState;
use crate::search::SearchState;

#[derive(Debug, Clone)]
pub struct SessionViewState {
    pub draft: String,
    pub cursor: usize,
    pub scroll_up: u16,
    pub follow_bottom: bool,
    pub todos_expanded: bool,
    pub search: SearchState,
    pub highlight_message: Option<usize>,
}

impl Default for SessionViewState {
    fn default() -> Self {
        Self {
            draft: String::new(),
            cursor: 0,
            scroll_up: 0,
            follow_bottom: true,
            todos_expanded: false,
            search: SearchState::default(),
            highlight_message: None,
        }
    }
}

impl SessionViewState {
    pub fn capture(
        input: &InputState,
        scroll_up: u16,
        follow_bottom: bool,
        todos_expanded: bool,
        search: &SearchState,
        highlight_message: Option<usize>,
    ) -> Self {
        Self {
            draft: input.text.clone(),
            cursor: input.cursor,
            scroll_up,
            follow_bottom,
            todos_expanded,
            search: search.clone(),
            highlight_message,
        }
    }

    pub fn restore_into(
        self,
        input: &mut InputState,
        scroll_up: &mut u16,
        follow_bottom: &mut bool,
        todos_expanded: &mut bool,
        search: &mut SearchState,
        highlight_message: &mut Option<usize>,
    ) {
        input.set_text(self.draft);
        input.cursor = self.cursor.min(input.text.len());
        *scroll_up = self.scroll_up;
        *follow_bottom = self.follow_bottom;
        *todos_expanded = self.todos_expanded;
        *search = self.search;
        *highlight_message = self.highlight_message;
    }
}

/// Small LRU for `/sessions` preview payloads.
///
/// Each entry carries the session's `updated_at` as the server reported it in
/// the list that produced the row. A preview is only served while that version
/// still matches, so a session that changed (a new turn, `/compact`, undo) is
/// re-fetched instead of showing what it looked like the first time it was
/// browsed. A row without a version is not cached at all — better one extra
/// request than a preview that cannot be trusted to be current.
#[derive(Debug, Default)]
pub struct PreviewLru {
    entries: Vec<(String, String, serde_json::Value)>,
    cap: usize,
}

impl PreviewLru {
    pub fn new(cap: usize) -> Self {
        Self {
            entries: Vec::new(),
            cap: cap.max(1),
        }
    }

    /// The cached preview for `session_id`, only when it is still the version
    /// the server currently reports.
    pub fn get(&mut self, session_id: &str, version: &str) -> Option<serde_json::Value> {
        let idx = self
            .entries
            .iter()
            .position(|entry| entry.0 == session_id)?;
        if self.entries[idx].1 != version {
            // Stale: drop it so the next lookup after a re-fetch starts clean.
            self.entries.remove(idx);
            return None;
        }
        let entry = self.entries.remove(idx);
        let value = entry.2.clone();
        self.entries.push(entry);
        Some(value)
    }

    pub fn put(&mut self, session_id: String, version: String, value: serde_json::Value) {
        // No version means no way to tell whether the preview is still current;
        // caching it anyway would serve it forever.
        if version.is_empty() {
            self.forget(&session_id);
            return;
        }
        self.entries.retain(|entry| entry.0 != session_id);
        self.entries.push((session_id, version, value));
        while self.entries.len() > self.cap {
            self.entries.remove(0);
        }
    }

    /// Forget one session's preview (used when the session itself changes).
    pub fn forget(&mut self, session_id: &str) {
        self.entries.retain(|entry| entry.0 != session_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lru_evicts_oldest() {
        let mut lru = PreviewLru::new(2);
        lru.put("a".into(), "v1".into(), serde_json::json!(1));
        lru.put("b".into(), "v1".into(), serde_json::json!(2));
        lru.put("c".into(), "v1".into(), serde_json::json!(3));
        assert!(lru.get("a", "v1").is_none());
        assert!(lru.get("b", "v1").is_some());
        assert!(lru.get("c", "v1").is_some());
    }

    /// A preview is only served while the session is still the version the list
    /// reported. Otherwise a session that moved on (new turn, /compact, undo)
    /// keeps showing the first preview it ever had.
    #[test]
    fn a_changed_session_invalidates_its_preview() {
        let mut lru = PreviewLru::new(4);
        lru.put(
            "a".into(),
            "2026-01-01T00:00:00Z".into(),
            serde_json::json!(1),
        );

        assert!(lru.get("a", "2026-01-01T00:00:00Z").is_some());
        assert!(
            lru.get("a", "2026-01-02T00:00:00Z").is_none(),
            "a newer updated_at must not be served the old preview"
        );
        assert!(
            lru.get("a", "2026-01-02T00:00:00Z").is_none(),
            "the stale entry is dropped, not kept for the next lookup"
        );
        // A session we cannot date (empty version) is not cached at all: an
        // extra request beats a preview that may be wrong, and an empty version
        // would compare equal to itself and match forever.
        lru.put("b".into(), String::new(), serde_json::json!(2));
        assert!(lru.get("b", "").is_none());
        assert!(lru.get("b", "2026-01-01T00:00:00Z").is_none());
    }

    #[test]
    fn forget_drops_one_entry_only() {
        let mut lru = PreviewLru::new(4);
        lru.put("a".into(), "v1".into(), serde_json::json!(1));
        lru.put("b".into(), "v1".into(), serde_json::json!(2));
        lru.forget("a");
        assert!(lru.get("a", "v1").is_none());
        assert!(lru.get("b", "v1").is_some());
    }
}
