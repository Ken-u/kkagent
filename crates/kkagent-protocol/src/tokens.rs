//! The chars-per-token heuristic, shared by the server's context accounting and
//! the client's display fallbacks.
//!
//! One implementation because both sides estimate the same thing: the server
//! decides when to compact with it (via `kkagent_core::TokenCounter`), and the
//! TUI prints a fallback context percentage with it when no provider-measured
//! usage has arrived yet. Two copies drifted before — the TUI used byte length
//! (`str::len()`), which counts a CJK character as three bytes and so
//! overestimated a Chinese transcript by roughly 3x.

/// Rough token count for `text` (~4 characters per token).
///
/// Counts **characters**, not bytes, so CJK and emoji are not tripled. Never
/// returns 0 for non-empty text: a one-character message is still a token.
pub fn estimate_text_tokens(text: &str) -> u64 {
    let chars = text.chars().count() as u64;
    chars.div_ceil(4).max(1)
}

/// Rough token count for a slice of message texts.
///
/// The per-message floor of 1 token matches [`estimate_text_tokens`], so an
/// empty transcript sums to 0 while a transcript of one blank line does not.
pub fn estimate_message_tokens<'a>(texts: impl IntoIterator<Item = &'a str>) -> u64 {
    texts
        .into_iter()
        .filter(|text| !text.is_empty())
        .map(estimate_text_tokens)
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_characters_not_bytes() {
        // Four CJK characters: four bytes each in UTF-8, but one token here.
        assert_eq!(estimate_text_tokens("中文字符"), 1);
        // The byte-based estimate would have said 4.
        assert_ne!(
            estimate_text_tokens("中文字符"),
            "中文字符".len() as u64 / 4
        );
    }

    #[test]
    fn rounds_up_and_floors_non_empty_text_at_one_token() {
        assert_eq!(estimate_text_tokens("a"), 1);
        assert_eq!(estimate_text_tokens("abcd"), 1);
        assert_eq!(estimate_text_tokens("abcde"), 2);
        assert_eq!(estimate_text_tokens(""), 1, "a blank message is still 1");
    }

    #[test]
    fn a_slice_skips_empty_texts() {
        assert_eq!(estimate_message_tokens(["", ""]), 0);
        assert_eq!(estimate_message_tokens(std::iter::empty()), 0);
        assert_eq!(estimate_message_tokens(["abcd"]), 1);
        assert_eq!(estimate_message_tokens(["abcd", "efgh"]), 2);
    }
}
