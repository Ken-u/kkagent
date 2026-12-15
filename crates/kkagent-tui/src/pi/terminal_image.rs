//! Terminal capability detection (pi-tui terminal-image).
//!
//! Only capability detection is used: the TUI never renders inline images, so
//! the Kitty / iTerm2 encoders that lived here were dead code (and the only
//! place in the TUI that read arbitrary files for rendering).

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageProtocol {
    Kitty,
    ITerm2,
}

#[derive(Debug, Clone)]
pub struct TerminalCapabilities {
    pub images: Option<ImageProtocol>,
    pub true_color: bool,
    pub hyperlinks: bool,
}

pub fn detect_capabilities() -> TerminalCapabilities {
    let term_program = std::env::var("TERM_PROGRAM")
        .unwrap_or_default()
        .to_lowercase();
    let term = std::env::var("TERM").unwrap_or_default().to_lowercase();
    let colorterm = std::env::var("COLORTERM")
        .unwrap_or_default()
        .to_lowercase();
    let true_color = colorterm == "truecolor" || colorterm == "24bit";

    if std::env::var_os("TMUX").is_some() || term.starts_with("tmux") {
        return TerminalCapabilities {
            images: None,
            true_color,
            hyperlinks: false,
        };
    }
    if term.starts_with("screen") {
        return TerminalCapabilities {
            images: None,
            true_color,
            hyperlinks: false,
        };
    }

    let images = if term_program.contains("iterm") || std::env::var_os("ITERM_SESSION_ID").is_some()
    {
        Some(ImageProtocol::ITerm2)
    } else if term_program.contains("kitty")
        || term.contains("kitty")
        || std::env::var_os("KITTY_WINDOW_ID").is_some()
        || term_program.contains("wezterm")
        || term.contains("wezterm")
        || term_program.contains("ghostty")
    {
        Some(ImageProtocol::Kitty)
    } else {
        None
    };

    TerminalCapabilities {
        images,
        true_color,
        hyperlinks: true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detect_does_not_panic() {
        let _ = detect_capabilities();
    }
}
