//! Parse common test runner output into a one-line **presentation** summary.
//!
//! This is a display-only convenience for the turn-end toast (`12 passed ·
//! 0 failed`). It is not an authoritative verdict and nothing downstream acts
//! on it: the server owns every real decision (the goal judge reads the actual
//! tool output, and `/doctor` gets its report from `runtime.doctor`). Keep it
//! that way — a heuristic that only formats a line must not grow into a second
//! source of truth.

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TestSummary {
    pub passed: u32,
    pub failed: u32,
    pub ignored: u32,
}

impl TestSummary {
    pub fn one_line(&self) -> String {
        let mut parts = Vec::new();
        if self.passed > 0 {
            parts.push(format!("{} passed", self.passed));
        }
        if self.failed > 0 {
            parts.push(format!("{} failed", self.failed));
        }
        if self.ignored > 0 {
            parts.push(format!("{} ignored", self.ignored));
        }
        if parts.is_empty() {
            "no tests parsed".into()
        } else {
            parts.join(" · ")
        }
    }
}

/// Best-effort parse of cargo / libtest / pytest-ish summaries.
pub fn parse_test_output(text: &str) -> Option<TestSummary> {
    let mut summary = TestSummary::default();
    let mut found = false;
    for line in text.lines() {
        let l = line.trim();
        // cargo: `test result: ok. 7 passed; 0 failed; 0 ignored; ...`
        if let Some(rest) = l.strip_prefix("test result:") {
            found = true;
            for part in rest.split(';') {
                let p = part.trim();
                if let Some(n) = p
                    .strip_suffix(" passed")
                    .and_then(|s| s.split_whitespace().last().and_then(|x| x.parse().ok()))
                {
                    summary.passed = n;
                } else if let Some(n) = p
                    .strip_suffix(" failed")
                    .and_then(|s| s.split_whitespace().last().and_then(|x| x.parse().ok()))
                {
                    summary.failed = n;
                } else if let Some(n) = p
                    .strip_suffix(" ignored")
                    .and_then(|s| s.split_whitespace().last().and_then(|x| x.parse().ok()))
                {
                    summary.ignored = n;
                }
            }
        }
    }
    found.then_some(summary)
}

/// OSC 8 hyperlink when the terminal likely supports it.
///
/// Gated on detected capabilities: an unsupported terminal would print the
/// raw sequence as text, and any line-wrap/truncation splitting the sequence
/// leaves the terminal in an unterminated-OSC state that corrupts later
/// output. When in doubt, return the plain label.
pub fn osc8_link(url: &str, label: &str) -> String {
    if !crate::pi::terminal_image::detect_capabilities().hyperlinks {
        return label.to_string();
    }
    // ESC ] 8 ; ; URL ST  label ESC ] 8 ; ; ST
    format!("\x1b]8;;{url}\x1b\\{label}\x1b]8;;\x1b\\")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_cargo_summary() {
        let out = "test result: ok. 7 passed; 0 failed; 0 ignored; 0 measured; 45 filtered out";
        let s = parse_test_output(out).unwrap();
        assert_eq!(s.passed, 7);
        assert_eq!(s.failed, 0);
        assert!(s.one_line().contains("7 passed"));
    }

    /// A failing run reports its counts; the individual test names stay in the
    /// tool output where the user can expand them. Nothing downstream acts on
    /// this line, so it carries no list of failure names.
    #[test]
    fn reports_failing_counts_without_collecting_names() {
        let out = "test result: FAILED. 3 passed; 2 failed; 1 ignored; 0 measured\n\
                   test app::test_a ... FAILED\n\
                   test app::test_b ... FAILED";
        let s = parse_test_output(out).unwrap();
        assert_eq!(s.passed, 3);
        assert_eq!(s.failed, 2);
        assert_eq!(s.ignored, 1);
        assert_eq!(s.one_line(), "3 passed · 2 failed · 1 ignored");
    }
}
