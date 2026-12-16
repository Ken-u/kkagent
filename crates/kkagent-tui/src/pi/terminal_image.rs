//! Terminal capability detection (pi-tui terminal-image).
//!
//! Only what the TUI actually asks about lives here: whether the terminal
//! understands OSC 8 hyperlinks. The Kitty / iTerm2 image encoders that this
//! module once carried were dead code — the TUI never renders inline images,
//! and they were the only place in the TUI that read arbitrary files for
//! rendering. The `images` / `true_color` probes went the same way: computed
//! and never read.

/// True when the terminal is expected to understand OSC 8 hyperlinks.
///
/// Under `tmux` and `screen` the sequence is passed through or swallowed
/// depending on configuration, so the plain label is safer than a link that
/// may print as raw escape text.
pub fn supports_hyperlinks() -> bool {
    let term = std::env::var("TERM").unwrap_or_default().to_lowercase();
    if std::env::var_os("TMUX").is_some() || term.starts_with("tmux") {
        return false;
    }
    !term.starts_with("screen")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detect_does_not_panic() {
        let _ = supports_hyperlinks();
    }
}
