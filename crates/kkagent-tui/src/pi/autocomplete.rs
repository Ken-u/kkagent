//! Fuzzy autocomplete for slash commands and `@` file paths.
//!
//! The `@` candidate list is no longer computed here: it comes from the
//! `files.complete` RPC, because the walk belongs where the workspace is and
//! must go through the server's path guards (workspace confinement, sensitive
//! paths, effective heavy dirs). This module only extracts the `@` token,
//! parses the reply, and formats the insertion.

use super::fuzzy::fuzzy_match;

/// One completion candidate.
#[derive(Debug, Clone)]
pub struct CompletionItem {
    pub label: String,
    pub insert: String,
    pub detail: Option<String>,
    pub is_directory: bool,
}

impl CompletionItem {
    pub fn file(
        label: impl Into<String>,
        insert: impl Into<String>,
        detail: Option<String>,
    ) -> Self {
        Self {
            label: label.into(),
            insert: insert.into(),
            detail,
            is_directory: false,
        }
    }

    pub fn dir(
        label: impl Into<String>,
        insert: impl Into<String>,
        detail: Option<String>,
    ) -> Self {
        Self {
            label: label.into(),
            insert: insert.into(),
            detail,
            is_directory: true,
        }
    }

    /// Parse one item of a `files.complete` reply.
    ///
    /// The server sends workspace-relative, `/`-separated paths with no `@`
    /// attached; the cursor token owns the `@`.
    pub fn from_rpc(value: &serde_json::Value) -> Option<Self> {
        let insert = value
            .get("insert")
            .and_then(|v| v.as_str())
            .filter(|value| !value.is_empty())?
            .to_string();
        let is_directory = value
            .get("is_directory")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let label = value
            .get("label")
            .and_then(|v| v.as_str())
            .filter(|value| !value.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| {
                let name = insert.trim_end_matches('/');
                name.rsplit('/').next().unwrap_or(name).to_string()
            });
        Some(Self {
            label,
            detail: (!is_directory).then(|| insert.trim_end_matches('/').to_string()),
            insert,
            is_directory,
        })
    }
}

/// Parse a `files.complete` reply into menu items.
pub fn items_from_rpc(reply: &serde_json::Value) -> Vec<CompletionItem> {
    reply
        .get("items")
        .and_then(|v| v.as_array())
        .map(|items| items.iter().filter_map(CompletionItem::from_rpc).collect())
        .unwrap_or_default()
}

#[derive(Debug, Default)]
pub struct Autocomplete {
    pub items: Vec<CompletionItem>,
    pub selected: usize,
    pub active: bool,
    pub query: String,
}

impl Autocomplete {
    pub fn clear(&mut self) {
        self.items.clear();
        self.selected = 0;
        self.active = false;
        self.query.clear();
    }

    pub fn set_items(&mut self, items: Vec<CompletionItem>, query: impl Into<String>) {
        self.items = items;
        self.query = query.into();
        self.selected = 0;
        self.active = !self.items.is_empty();
    }

    pub fn next(&mut self) {
        if self.items.is_empty() {
            return;
        }
        self.selected = (self.selected + 1) % self.items.len();
    }

    pub fn prev(&mut self) {
        if self.items.is_empty() {
            return;
        }
        self.selected = if self.selected == 0 {
            self.items.len() - 1
        } else {
            self.selected - 1
        };
    }

    pub fn current(&self) -> Option<&CompletionItem> {
        self.items.get(self.selected)
    }

    pub fn visible(&self, max: usize) -> &[CompletionItem] {
        let n = self.items.len().min(max);
        &self.items[..n]
    }
}

/// Rank slash commands by fuzzy score (lower is better).
pub fn complete_slash(commands: &[(&str, &str)], prefix: &str) -> Vec<CompletionItem> {
    let q = prefix.trim_start_matches('/');
    let mut scored: Vec<(f64, CompletionItem)> = commands
        .iter()
        .filter_map(|(name, desc)| {
            let m = fuzzy_match(q, name);
            if !m.matches {
                return None;
            }
            Some((
                m.score,
                CompletionItem::file(
                    format!("/{name}"),
                    format!("/{name}"),
                    Some((*desc).to_string()),
                ),
            ))
        })
        .collect();
    scored.sort_by(|a, b| {
        a.0.partial_cmp(&b.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.1.label.cmp(&b.1.label))
    });
    scored.into_iter().map(|(_, i)| i).collect()
}

const PATH_DELIMITERS: &[char] = &[' ', '\t', '"', '\'', '=', '\n'];

/// Extract the active `@path` token before the cursor.
/// Returns `(byte_start_of_at, query_without_at)`.
pub fn extract_at_token(text: &str, cursor: usize) -> Option<(usize, String)> {
    let cursor = cursor.min(text.len());
    let mut c = cursor;
    while c > 0 && !text.is_char_boundary(c) {
        c -= 1;
    }
    let before = &text[..c];
    // Prefer unclosed `@"...` quoted form.
    if let Some(qstart) = find_unclosed_at_quote(before) {
        let query = before[qstart + 2..].to_string();
        return Some((qstart, query));
    }
    let at = before.rfind('@')?;
    if at > 0 {
        let prev = before[..at].chars().next_back()?;
        if !PATH_DELIMITERS.contains(&prev) {
            return None;
        }
    }
    let after_at = &before[at + 1..];
    if after_at.contains(' ') || after_at.contains('\t') || after_at.contains('\n') {
        return None;
    }
    // Don't steal email-like tokens mid-word (a@b) — already guarded by delimiter.
    Some((at, after_at.to_string()))
}

fn find_unclosed_at_quote(before: &str) -> Option<usize> {
    // Find last `@"` that has no closing `"` after it.
    let bytes = before.as_bytes();
    let mut i = 0usize;
    let mut last = None;
    while i + 1 < bytes.len() {
        if bytes[i] == b'@' && bytes[i + 1] == b'"' {
            let token_ok = i == 0
                || before[..i]
                    .chars()
                    .next_back()
                    .map(|ch| PATH_DELIMITERS.contains(&ch))
                    .unwrap_or(true);
            if token_ok {
                last = Some(i);
            }
            i += 2;
            continue;
        }
        i += 1;
    }
    let start = last?;
    let rest = &before[start + 2..];
    if rest.contains('"') {
        return None;
    }
    Some(start)
}

/// Build the replacement string and whether to leave the menu open (directory).
pub fn format_at_completion(item: &CompletionItem, quoted: bool) -> (String, bool) {
    let path = item.insert.trim_start_matches('@');
    let needs_quotes = quoted || path.contains(' ');
    let value = if needs_quotes {
        format!("@\"{path}\"")
    } else {
        format!("@{path}")
    };
    let keep_open = item.is_directory;
    let value = if keep_open || value.ends_with(' ') {
        value
    } else {
        format!("{value} ")
    };
    (value, keep_open)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn slash_ranks_exact() {
        let cmds = [("help", "show help"), ("hello", "greet")];
        let items = complete_slash(&cmds, "/help");
        assert!(!items.is_empty());
        assert_eq!(items[0].label, "/help");
    }

    #[test]
    fn extract_at_basic() {
        let (start, q) = extract_at_token("see @src/fo", 11).unwrap();
        assert_eq!(start, 4);
        assert_eq!(q, "src/fo");
    }

    #[test]
    fn extract_at_rejects_email() {
        assert!(extract_at_token("a@b.com", 7).is_none());
    }

    /// The server sends workspace-relative paths without `@`; the cursor token
    /// owns the `@` and formatting adds it back.
    #[test]
    fn parses_the_server_reply() {
        let reply = json!({
            "workspace": "/repo",
            "items": [
                {"label": "src/", "insert": "src/", "is_directory": true},
                {"label": "README.md", "insert": "README.md", "is_directory": false}
            ]
        });
        let items = items_from_rpc(&reply);
        assert_eq!(items.len(), 2);
        assert!(items[0].is_directory);
        assert_eq!(items[0].insert, "src/");
        assert_eq!(items[1].label, "README.md");
        assert_eq!(items[1].detail.as_deref(), Some("README.md"));

        // Formatting restores the `@` and keeps the menu open for a directory.
        let (value, keep_open) = format_at_completion(&items[0], false);
        assert_eq!(value, "@src/");
        assert!(keep_open);
        let (value, keep_open) = format_at_completion(&items[1], false);
        assert_eq!(value, "@README.md ");
        assert!(!keep_open);
    }

    /// A path with a space is quoted, and its `@` is not doubled.
    #[test]
    fn quotes_a_path_with_a_space() {
        let item = CompletionItem::file("my file.rs", "my file.rs", None);
        let (value, keep_open) = format_at_completion(&item, false);
        assert_eq!(value, "@\"my file.rs\" ");
        assert!(!keep_open);
    }

    /// A malformed or empty reply is an empty menu, not a panic.
    #[test]
    fn tolerates_a_reply_without_items() {
        assert!(items_from_rpc(&json!({})).is_empty());
        assert!(items_from_rpc(&json!({"items": []})).is_empty());
        assert!(items_from_rpc(&json!({"items": [{"is_directory": true}]})).is_empty());
        let items = items_from_rpc(&json!({"items": [{"insert": "a/b.rs"}]}));
        assert_eq!(items.len(), 1);
        assert_eq!(
            items[0].label, "b.rs",
            "a missing label falls back to the name"
        );
    }
}
