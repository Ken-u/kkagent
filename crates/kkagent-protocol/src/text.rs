//! Small text helpers shared by every layer that displays an id or a label.

/// The first `chars` characters of `text`.
///
/// Session ids and resume queries come from a client, so slicing them by bytes
/// (`&id[..8.min(id.len())]`) panics on a multi-byte boundary — `/resume 日本語`
/// was enough. This takes characters, never bytes.
pub fn short_prefix(text: &str, chars: usize) -> String {
    text.chars().take(chars).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_prefix_counts_characters_not_bytes() {
        assert_eq!(short_prefix("abcdefghij", 8), "abcdefgh");
        assert_eq!(short_prefix("abc", 8), "abc");
        // Eight bytes would cut a 3-byte character in half.
        assert_eq!(short_prefix("日本語です", 8), "日本語です");
        assert_eq!(short_prefix("日本語です", 2), "日本");
        assert_eq!(short_prefix("", 8), "");
    }
}
