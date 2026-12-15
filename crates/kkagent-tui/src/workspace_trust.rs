//! Workspace trust review — the terminal prompt only.
//!
//! What has to be asked, how the answers become a record, and where that
//! record is stored are all `kkagent_config::trust_review` / the `kkagent`
//! binary's business. Nothing about Git discovery or grant evaluation lives
//! here, so the process that starts the server makes the same decisions with or
//! without a terminal attached.

use anyhow::{Context, Result};
use crossterm::{
    event::{self, Event, KeyCode},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use kkagent_config::{TrustQuestion, TrustQuestionKind};
use ratatui::{
    backend::CrosstermBackend,
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span, Text},
    widgets::{Block, Borders, Clear, Paragraph, Wrap},
    Frame, Terminal,
};
use std::io;

/// Ask the questions of a trust review and return one answer per question.
///
/// The caller (the `kkagent` binary) owns the review itself and stores the
/// resulting record; this only renders the prompt. Esc cancels the whole review
/// — a partially answered review must not be mistaken for a completed one.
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
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = match Terminal::new(backend) {
        Ok(terminal) => terminal,
        Err(error) => {
            let _ = disable_raw_mode();
            return Err(error.into());
        }
    };

    let result = (|| -> Result<Vec<bool>> {
        let mut answers = Vec::with_capacity(questions.len());
        for question in questions {
            // Trust prompts fail closed: Enter keeps the narrower/blocked choice
            // unless the user explicitly selects the allow option.
            let mut selected = 1usize;
            let allowed = loop {
                terminal.draw(|frame| render_question(frame, question, selected))?;
                if let Event::Key(key) = event::read()? {
                    if !crate::platform_keys::is_actionable_key_event(&key) {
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
        let _ = execute!(terminal.backend_mut(), LeaveAlternateScreen);
    }
    let _ = terminal.show_cursor();
    result
}

fn render_question(frame: &mut Frame, question: &TrustQuestion, selected: usize) {
    let area = frame.area();
    if area.width == 0 || area.height == 0 {
        return;
    }
    let width = if area.width >= 16 {
        area.width.saturating_sub(4).min(88)
    } else {
        area.width
    }
    .max(1);

    let mut lines = vec![
        Line::from(Span::styled(
            question.summary.clone(),
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        )),
        Line::from(""),
    ];
    for detail in question.details.iter().take(12) {
        lines.push(Line::from(Span::styled(
            detail.clone(),
            Style::default().fg(Color::Gray),
        )));
    }
    lines.push(Line::from(""));
    for (index, label) in [&question.allow_label, &question.deny_label]
        .into_iter()
        .enumerate()
    {
        let style = if selected == index {
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::DarkGray)
        };
        lines.push(Line::from(vec![
            Span::styled(if selected == index { "> " } else { "  " }, style),
            Span::styled(format!("{}  {label}", index + 1), style),
        ]));
    }
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        if width < 40 {
            "↑↓ / 1·2 · Enter · Esc"
        } else {
            "↑↓ / 1·2 / Enter · Esc cancel"
        },
        Style::default().fg(Color::DarkGray),
    )));

    let inner_width = width.saturating_sub(2).max(1) as usize;
    let content_height = lines.iter().fold(0u16, |height, line| {
        let rows = line.width().max(1).div_ceil(inner_width) as u16;
        height.saturating_add(rows.max(1))
    });
    let height = content_height.saturating_add(2).max(4);
    let panel = centered_rect(area, width, height);
    frame.render_widget(Clear, panel);

    let block = Block::default()
        .title(format!(" {} ", question.title))
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Yellow));
    frame.render_widget(
        Paragraph::new(Text::from(lines))
            .block(block)
            .wrap(Wrap { trim: false }),
        panel,
    );
}

fn centered_rect(area: Rect, width: u16, height: u16) -> Rect {
    Rect::new(
        area.x + area.width.saturating_sub(width) / 2,
        area.y + area.height.saturating_sub(height) / 2,
        width.min(area.width),
        height.min(area.height),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{backend::TestBackend, Terminal};

    #[test]
    fn trust_prompt_keeps_its_border_and_choices_on_a_phone_terminal() {
        let backend = TestBackend::new(24, 50);
        let mut terminal = Terminal::new(backend).unwrap();
        let question = TrustQuestion {
            kind: TrustQuestionKind::Workspace,
            title: "Trust this workspace?".into(),
            summary: "Allow project instructions and commands in a narrow terminal".into(),
            details: vec![
                "Only trust repositories whose code and configuration you accept.".into(),
            ],
            allow_label: "Trust workspace".into(),
            deny_label: "Cancel".into(),
        };

        terminal
            .draw(|frame| render_question(frame, &question, 1))
            .unwrap();
        let buffer = terminal.backend().buffer();
        let rows = (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .filter_map(|x| buffer.cell((x, y)))
                    .map(|cell| cell.symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>();
        assert!(rows
            .iter()
            .any(|row| row.contains('┌') && row.contains('┐')));
        assert!(rows.join("\n").contains("Cancel"));
    }
}
