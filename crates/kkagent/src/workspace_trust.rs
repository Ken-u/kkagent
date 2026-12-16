//! Workspace trust review — the terminal prompt only.
//!
//! What has to be asked, how the answers become a record, and where that
//! record is stored are all `kkagent_config::trust_review` / this binary's
//! business. Nothing about Git discovery or grant evaluation lives here, so the
//! process that starts the server makes the same decisions with or without a
//! terminal attached.
//!
//! This used to live in `kkagent-tui` and be reached as
//! `kkagent_tui::prompt_trust_questions`, which made the server's own startup
//! prompt depend on the TUI crate — `kkagent server`/`acp` linked the terminal
//! UI just to ask two questions. It is rendered with plain `crossterm` here:
//! the trust gate is not part of the TUI.

use anyhow::{Context, Result};
use crossterm::{
    event::{self, Event, KeyCode},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use kkagent_config::{TrustQuestion, TrustQuestionKind};
use std::io::{self, Write};

/// Ask the questions of a trust review and return one answer per question.
///
/// The caller owns the review itself and stores the resulting record; this only
/// renders the prompt. Esc cancels the whole review — a partially answered
/// review must not be mistaken for a completed one.
pub fn prompt_trust_questions(
    questions: &[TrustQuestion],
    use_alt_screen: bool,
) -> Result<Vec<bool>> {
    run_questions(questions, use_alt_screen)
}

fn run_questions(questions: &[TrustQuestion], use_alt_screen: bool) -> Result<Vec<bool>> {
    enable_raw_mode().context("Failed to enter raw mode for workspace trust review")?;
    let mut stdout = io::stdout();
    if use_alt_screen {
        if let Err(error) = execute!(stdout, EnterAlternateScreen) {
            let _ = disable_raw_mode();
            return Err(error.into());
        }
    }

    let result = (|| -> Result<Vec<bool>> {
        let mut answers = Vec::with_capacity(questions.len());
        for question in questions {
            let mut selected = default_selection();
            let allowed = loop {
                draw_question(&mut stdout, question, selected)?;
                if let Event::Key(key) = event::read()? {
                    // Key *release* events (Windows) must not answer twice.
                    if matches!(key.kind, event::KeyEventKind::Release) {
                        continue;
                    }
                    match key.code {
                        KeyCode::Up | KeyCode::Left => selected = selected.saturating_sub(1),
                        KeyCode::Down | KeyCode::Right => selected = (selected + 1).min(1),
                        KeyCode::Char('1') => break true,
                        KeyCode::Char('2') => break false,
                        KeyCode::Enter => break selected == 0,
                        KeyCode::Esc | KeyCode::Char('q') => {
                            anyhow::bail!("Workspace trust review cancelled")
                        }
                        _ => {}
                    }
                }
            };
            answers.push(allowed);
            if question.kind == TrustQuestionKind::Workspace && !allowed {
                break;
            }
        }
        Ok(answers)
    })();

    let _ = disable_raw_mode();
    if use_alt_screen {
        let _ = execute!(io::stdout(), LeaveAlternateScreen);
    }
    result
}

/// Which choice the prompt starts on.
///
/// Trust prompts fail closed: Enter keeps the narrower/blocked choice unless
/// the user explicitly selects the allow option. Named (not a literal in the
/// loop) so the panel test can assert the *real* default rather than a value
/// it passed in itself.
fn default_selection() -> usize {
    1
}

/// Columns the allow/deny choices reserve for their marker and number
/// (`"> 1  "` / `"     "`).
const LABEL_PREFIX_COLS: usize = 5;

/// The panel a trust question renders, as plain lines.
///
/// Split out from the terminal so the layout (border, both choices, the hint)
/// is testable without a terminal: reading a mangled prompt is how a user ends
/// up granting trust they did not mean to.
fn question_lines(question: &TrustQuestion, selected: usize, width: usize) -> Vec<String> {
    let width = width.clamp(16, 88);
    let inner = width.saturating_sub(4).max(1);
    let mut body: Vec<String> = Vec::new();
    for line in wrap(&question.summary, inner) {
        body.push(line);
    }
    body.push(String::new());
    for detail in question.details.iter().take(12) {
        for line in wrap(detail, inner) {
            body.push(line);
        }
    }
    body.push(String::new());
    for (index, label) in [&question.allow_label, &question.deny_label]
        .into_iter()
        .enumerate()
    {
        // Wrapped, not truncated: a clipped allow/deny label is how a user
        // grants trust they did not mean to.
        let marker = if selected == index { ">" } else { " " };
        // The prefix is `"> 1  "` — five columns (the marker, a space, the
        // number and two more spaces), and the continuation form is the same
        // five. Wrapping at `inner - 4` left a wrapped line one column too wide,
        // and the panel's hard truncation then dropped its last character —
        // on an allow/deny label, of all places.
        for (line_index, line) in wrap(label, inner.saturating_sub(LABEL_PREFIX_COLS).max(1))
            .into_iter()
            .enumerate()
        {
            if line_index == 0 {
                body.push(format!("{marker} {}  {line}", index + 1));
            } else {
                body.push(format!("{:width$}{line}", "", width = LABEL_PREFIX_COLS));
            }
        }
    }
    body.push(String::new());
    let hint = if width < 40 {
        "↑↓ / 1·2 · Enter · Esc"
    } else {
        "↑↓ / 1·2 / Enter · Esc cancel"
    };
    body.extend(wrap(hint, inner));

    let title = format!(" {} ", question.title);
    let title: String = title.chars().take(inner + 1).collect();
    let mut lines = Vec::with_capacity(body.len() + 2);
    lines.push(format!(
        "┌─{title}{}┐",
        "─".repeat((inner + 1).saturating_sub(title.chars().count()))
    ));
    for line in body {
        // Hard-truncate: a row wider than the panel would wrap and break the
        // border, which is exactly what made the narrow prompt unreadable.
        let line: String = line.chars().take(inner).collect();
        let pad = inner.saturating_sub(line.chars().count());
        lines.push(format!("│ {line}{} │", " ".repeat(pad)));
    }
    lines.push(format!("└{}┘", "─".repeat(inner + 2)));
    lines
}

/// Wrap on whitespace when possible; a long unbreakable token is hard-split so
/// it cannot run past the panel edge.
fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let mut current = String::new();
    for word in text.split_whitespace() {
        let mut word = word.to_string();
        loop {
            let current_len = current.chars().count();
            let word_len = word.chars().count();
            if current_len == 0 {
                if word_len <= width {
                    current = word;
                    break;
                }
                // Hard-split an overlong token.
                let head: String = word.chars().take(width).collect();
                lines.push(head);
                word = word.chars().skip(width).collect();
                if word.is_empty() {
                    break;
                }
                continue;
            }
            if current_len + 1 + word_len <= width {
                current.push(' ');
                current.push_str(&word);
                break;
            }
            lines.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        lines.push(current);
    }
    lines
}

fn draw_question(out: &mut impl Write, question: &TrustQuestion, selected: usize) -> Result<()> {
    let width = crossterm::terminal::size()
        .map(|(cols, _)| cols as usize)
        .unwrap_or(80);
    let lines = question_lines(question, selected, width);
    // Clear the screen each frame: without the alternate screen the previous
    // selection would still be drawn above the new one.
    execute!(
        out,
        crossterm::terminal::Clear(crossterm::terminal::ClearType::All),
        crossterm::cursor::MoveTo(0, 0)
    )?;
    let rows = crossterm::terminal::size()
        .map(|(_, rows)| rows)
        .unwrap_or(24);
    let top = (rows as usize).saturating_sub(lines.len()) / 2;
    for _ in 0..top {
        out.write_all(b"\r\n")?;
    }
    for line in lines {
        write_row(out, &line)?;
    }
    out.flush()?;
    Ok(())
}

/// Write one panel row and return the cursor to column 0.
///
/// Raw mode turns off the terminal's output post-processing, so a bare `\n`
/// moves down a row *without* returning to column 0: every line after the first
/// started at the column where the previous one ended, which is what made the
/// prompt a diagonal smear. `\r\n` is what a raw-mode writer has to emit.
fn write_row(out: &mut impl Write, line: &str) -> Result<()> {
    out.write_all(line.as_bytes())?;
    out.write_all(b"\r\n")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn question() -> TrustQuestion {
        TrustQuestion {
            kind: TrustQuestionKind::Workspace,
            title: "Trust this workspace?".into(),
            summary: "Allow project instructions and commands in a narrow terminal".into(),
            details: vec![
                "Only trust repositories whose code and configuration you accept.".into(),
            ],
            allow_label: "Trust workspace".into(),
            deny_label: "Cancel".into(),
        }
    }

    /// A narrow terminal must still show a border and both choices: a prompt
    /// whose "Cancel" is clipped is how a user grants trust they did not mean.
    #[test]
    fn trust_prompt_keeps_its_border_and_choices_on_a_phone_terminal() {
        let lines = question_lines(&question(), 1, 24);
        let joined = lines.join("\n");
        assert!(
            joined
                .lines()
                .any(|row| row.contains('┌') && row.contains('┐')),
            "the panel keeps its border: {joined}"
        );
        assert!(joined.contains("Cancel"), "the deny choice stays: {joined}");
        assert!(
            joined.contains("Trust workspace"),
            "the allow choice stays: {joined}"
        );
        // Nothing may run past the panel: every row is the same width.
        let widths: Vec<usize> = lines.iter().map(|l| l.chars().count()).collect();
        assert!(
            widths.windows(2).all(|w| w[0] == w[1]),
            "rows must not overflow the panel: {widths:?}\n{joined}"
        );
    }

    /// A label that wraps must not lose its last character.
    ///
    /// The payload wraps at `inner - 4` but the prefix (`"> 1  "`) and the
    /// continuation (`"     "`) both occupy five columns, so a wrapped line was
    /// one column too wide and the panel's hard truncation dropped its tail —
    /// on an allow/deny label.
    #[test]
    fn a_wrapped_choice_label_keeps_every_character() {
        let mut question = question();
        question.allow_label = "Trust this workspace and all of its subdirectories".into();
        question.deny_label = "Do not trust this workspace".into();
        // Narrow enough that both labels wrap: 16 columns is the panel's floor,
        // so `inner` is 12 and the label is wrapped to 7 columns.
        let lines = question_lines(&question, 1, 20);
        let width = lines[0].chars().count();
        assert!(
            lines.iter().all(|l| l.chars().count() == width),
            "every row is the panel width"
        );

        // Strip the panel chrome back off and reassemble each label from its
        // five-column-prefixed rows. A truncated tail shows up here immediately.
        let rows: Vec<String> = lines
            .iter()
            .map(|row| {
                row.strip_prefix('│')
                    .unwrap_or(row)
                    .strip_suffix('│')
                    .unwrap_or(row)
                    .strip_prefix(' ')
                    .unwrap_or(row)
                    .to_string()
            })
            .collect();
        // Walk the panel rows, remembering which label a five-column-prefixed
        // continuation belongs to (the allow rows come first).
        let mut allow = String::new();
        let mut deny = String::new();
        let mut current = 0u8;
        for row in &rows {
            if let Some(rest) = row
                .strip_prefix("  1  ")
                .or_else(|| row.strip_prefix("> 1  "))
            {
                current = 1;
                allow.push_str(rest);
            } else if let Some(rest) = row
                .strip_prefix("  2  ")
                .or_else(|| row.strip_prefix("> 2  "))
            {
                current = 2;
                deny.push_str(rest);
            } else if let Some(rest) = row.strip_prefix("     ") {
                match current {
                    1 => allow.push_str(rest),
                    2 => deny.push_str(rest),
                    _ => {}
                }
            } else if !row.trim().is_empty() {
                // A body row that is not a choice: the labels are done.
                current = 0;
            }
        }
        let squash = |text: &str| text.split_whitespace().collect::<String>();
        assert_eq!(
            squash(&allow),
            squash(&question.allow_label),
            "the wrapped allow label must survive whole (got {allow:?})"
        );
        assert_eq!(
            squash(&deny),
            squash(&question.deny_label),
            "the wrapped deny label must survive whole (got {deny:?})"
        );
    }

    /// Raw mode disables the terminal's output post-processing, so a `\n` alone
    /// does not return the cursor to column 0: every row after the first began
    /// where the previous one ended. Each row must end with CRLF.
    #[test]
    fn a_raw_mode_row_returns_to_column_zero() {
        let mut out: Vec<u8> = Vec::new();
        write_row(&mut out, "│ hello │").unwrap();
        write_row(&mut out, "│ world │").unwrap();
        let text = String::from_utf8(out).unwrap();
        assert_eq!(text, "│ hello │\r\n│ world │\r\n");
        assert!(
            !text.contains("\n\n") && !text.replace("\r\n", "").contains('\n'),
            "every newline is preceded by a carriage return: {text:?}"
        );
    }

    /// The default selection is the deny choice: the review fails closed.
    ///
    /// The old version passed `1` in as a parameter, so it only checked that
    /// `question_lines` draws the number it was handed — changing the
    /// production default (`selected = 0`) left it green. This one drives the
    /// real prompt path.
    #[test]
    fn the_default_selection_is_the_narrow_choice() {
        // The prompt's initial selection lives in `run_questions`; pin it by
        // asking the layout with no explicit selection (`None` = "what the
        // prompt starts with").
        let default_selected = default_selection();
        assert_eq!(
            default_selected, 1,
            "the trust prompt must start on the deny choice (index 1)"
        );
        let lines = question_lines(&question(), default_selected, 60);
        let deny_row = lines
            .iter()
            .find(|row| row.contains("Cancel"))
            .expect("deny row");
        assert!(deny_row.contains("> 2"), "deny is pre-selected: {deny_row}");
        let allow_row = lines
            .iter()
            .find(|row| row.contains("Trust workspace"))
            .expect("allow row");
        assert!(
            !allow_row
                .trim_start_matches('│')
                .trim_start()
                .starts_with('>'),
            "the allow choice must not be pre-selected: {allow_row}"
        );
    }
}
