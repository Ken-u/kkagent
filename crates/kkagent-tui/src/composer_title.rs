//! Animated `kkagent` wordmark on the chat composer's border.
//!
//! The border used to be titled `message`, which named nothing the box does
//! not already say. It now carries the product wordmark: static at rest, and
//! rotating through a few animations while a turn is in flight so an idle
//! composer and a busy one cannot be confused at a glance.
//!
//! Every frame is a pure function of the UI tick, so the animation needs no
//! state of its own and no extra redraws: the composer repaints with the
//! spinner while a turn runs, and the title simply reads a later frame.
//!
//! `[ui] reduce_motion` holds the wordmark still. A busy turn then keeps it
//! lit (`theme.primary`) instead of animated, so the composer still says
//! whether it is working without anything moving.

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use crate::app::SPINNER_TICKS_PER_FRAME;
use crate::theme::Theme;

/// The wordmark rendered as the composer border title.
pub(crate) const WORDMARK: &str = "kkagent";

/// Cells the wordmark occupies. Every frame keeps exactly this many cells
/// (letters that have not landed yet render as spaces) so the border never
/// reflows mid-animation.
const CELLS: usize = 7;

/// Steps one animation keeps the title before rotating on. A step is
/// `SPINNER_TICKS_PER_FRAME` ticks — the cadence a running turn repaints at —
/// so a slot lasts about 2.4 s and a full rotation about 7.2 s.
const SLOT_FRAMES: usize = 12;

/// The animations played in order while a turn runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Animation {
    /// Letters land one at a time, each arrival flashing bright.
    FlyIn,
    /// A bright two-letter band sweeps left to right across the wordmark.
    Sweep,
    /// The wordmark dims to its base colour and a bright crest travels over it
    /// with a lighter halo on either side.
    Crest,
}

const ROTATION: [Animation; 3] = [Animation::FlyIn, Animation::Sweep, Animation::Crest];

/// The composer border title: a static wordmark at rest (or when the user
/// asked for reduced motion), one animation per slot while a turn runs.
pub(crate) fn title(tick: usize, busy: bool, reduce_motion: bool, theme: &Theme) -> Line<'static> {
    let letters: Vec<char> = WORDMARK.chars().collect();
    debug_assert_eq!(
        letters.len(),
        CELLS,
        "the wordmark must stay ASCII and {CELLS} cells wide"
    );

    let mut spans: Vec<Span<'static>> = Vec::with_capacity(CELLS + 2);
    spans.push(Span::raw(" "));
    if busy && !reduce_motion {
        let frame = tick / SPINNER_TICKS_PER_FRAME;
        let animation = ROTATION[(frame / SLOT_FRAMES) % ROTATION.len()];
        let local = frame % SLOT_FRAMES;
        spans.extend((0..CELLS).map(|index| {
            let (glyph, style) = animation.cell(index, local, letters[index], theme);
            Span::styled(glyph.to_string(), style)
        }));
    } else {
        // Reduced motion still has to say whether a turn is running, so a busy
        // turn keeps the wordmark lit in its base colour instead of animated.
        let color = if busy { theme.primary } else { theme.text_dim };
        spans.push(Span::styled(
            WORDMARK.to_string(),
            Style::default().fg(color),
        ));
    }
    spans.push(Span::raw(" "));
    Line::from(spans)
}

impl Animation {
    /// Glyph and style of cell `index` at step `local` of this animation.
    fn cell(self, index: usize, local: usize, glyph: char, theme: &Theme) -> (char, Style) {
        let bright = Style::default()
            .fg(theme.text_strong)
            .add_modifier(Modifier::BOLD);
        let base = Style::default().fg(theme.primary);
        let dim = Style::default().fg(theme.text_dim);
        match self {
            Animation::FlyIn => {
                let landed = local + 1;
                if index >= landed {
                    (' ', dim)
                } else if index + 1 == landed {
                    (glyph, bright)
                } else {
                    (glyph, base)
                }
            }
            Animation::Sweep => {
                let band = local as isize - 2;
                let position = index as isize;
                if position == band || position == band + 1 {
                    (glyph, bright)
                } else {
                    (glyph, base)
                }
            }
            Animation::Crest => {
                let crest = local as isize - 1;
                let halo = Style::default().fg(theme.accent);
                match (index as isize - crest).abs() {
                    0 => (glyph, bright),
                    1 => (glyph, halo),
                    _ => (glyph, dim),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Cells the tick shows as the title, one char per cell, spaces included.
    fn cells(tick: usize, busy: bool) -> Vec<String> {
        title(tick, busy, false, &Theme::default())
            .spans
            .iter()
            .map(|span| span.content.to_string())
            .collect()
    }

    /// The wordmark cells alone, without the padding spaces.
    fn word(tick: usize, busy: bool) -> String {
        let all = cells(tick, busy);
        all[1..all.len() - 1].concat()
    }

    #[test]
    fn the_wordmark_fits_its_cells() {
        assert_eq!(WORDMARK.chars().count(), CELLS);
        assert!(WORDMARK.is_ascii());
    }

    #[test]
    fn the_idle_title_is_the_static_wordmark() {
        let theme = Theme::default();
        let expected = title(0, false, false, &theme);
        for tick in [0, 3, 4, 97, 4000, 123_456] {
            assert_eq!(title(tick, false, false, &theme), expected, "tick {tick}");
        }
        assert_eq!(word(0, false), "kkagent");
        assert_eq!(cells(0, false).concat(), " kkagent ");
        // Idle is one span (no per-cell split), busy is one span per cell.
        assert_eq!(cells(0, false).len(), 3);
        assert_eq!(cells(0, true).len(), CELLS + 2);
    }

    #[test]
    fn reduced_motion_keeps_the_busy_title_static_but_lit() {
        let theme = Theme::default();
        let idle = title(0, false, false, &theme);
        // Still: the same picture at every tick of a busy turn.
        let calm_busy = title(0, true, true, &theme);
        for tick in [0, 4, 40, 480] {
            assert_eq!(title(tick, true, true, &theme), calm_busy, "tick {tick}");
        }
        // But not identical to idle: a running turn is still visible without
        // motion, lit in the base colour instead of the resting dim.
        assert_ne!(calm_busy, idle);
        let fg = |line: &Line<'_>| line.spans[1].style.fg;
        assert_eq!(fg(&calm_busy), Some(theme.primary));
        assert_eq!(fg(&idle), Some(theme.text_dim));
        // Both keep the whole wordmark on screen.
        for line in [&calm_busy, &idle] {
            let joined: String = line
                .spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect();
            assert_eq!(joined, " kkagent ");
        }
    }

    #[test]
    fn the_fly_in_reveals_one_letter_per_step() {
        // Slot 0 is the fly-in: step 0 lands the first letter only.
        let frame = |step: usize| step * SPINNER_TICKS_PER_FRAME;
        assert_eq!(word(frame(0), true), "k      ");
        assert_eq!(word(frame(1), true), "kk     ");
        assert_eq!(word(frame(2), true), "kka    ");
        // Once every letter has landed the wordmark stays whole for the rest
        // of the slot.
        for step in CELLS..SLOT_FRAMES {
            assert_eq!(word(frame(step), true), WORDMARK, "step {step}");
        }
    }

    #[test]
    fn the_sweep_band_travels_across_the_whole_wordmark() {
        // Slot 1 is the sweep. Track which cells are lit at each step.
        let slot = SLOT_FRAMES;
        let lit = |step: usize| -> Vec<usize> {
            let line = title(
                (slot + step) * SPINNER_TICKS_PER_FRAME,
                true,
                false,
                &Theme::default(),
            );
            let bold = Modifier::BOLD;
            line.spans
                .iter()
                .skip(1)
                .take(CELLS)
                .enumerate()
                .filter(|(_, span)| span.style.add_modifier.contains(bold))
                .map(|(index, _)| index)
                .collect()
        };
        // The band enters from the left, covers every cell in order, and
        // leaves on the right.
        let mut seen: Vec<usize> = Vec::new();
        for step in 0..SLOT_FRAMES {
            for index in lit(step) {
                if !seen.contains(&index) {
                    seen.push(index);
                }
            }
        }
        seen.sort_unstable();
        assert_eq!(seen, (0..CELLS).collect::<Vec<_>>());
        // It never jumps backwards: the leftmost lit cell only moves right.
        let leftmost: Vec<Option<usize>> = (0..SLOT_FRAMES)
            .map(|step| lit(step).first().copied())
            .collect();
        let present: Vec<usize> = leftmost.iter().flatten().copied().collect();
        assert!(
            present.windows(2).all(|pair| pair[0] <= pair[1]),
            "{leftmost:?}"
        );
    }

    #[test]
    fn every_frame_keeps_the_title_the_same_width() {
        let theme = Theme::default();
        for tick in 0..(SLOT_FRAMES * ROTATION.len() * SPINNER_TICKS_PER_FRAME * 2) {
            for busy in [false, true] {
                let width: usize = title(tick, busy, false, &theme)
                    .spans
                    .iter()
                    .map(|span| span.content.chars().count())
                    .sum();
                assert_eq!(width, CELLS + 2, "tick {tick} busy {busy}");
            }
        }
    }

    #[test]
    fn the_rotation_cycles_through_every_animation_and_restarts() {
        let theme = Theme::default();
        // Each slot renders a different picture at the same local step.
        let at_slot = |slot: usize, step: usize| {
            title(
                (slot * SLOT_FRAMES + step) * SPINNER_TICKS_PER_FRAME,
                true,
                false,
                &theme,
            )
        };
        let first = at_slot(0, 3);
        assert_ne!(first, at_slot(1, 3));
        assert_ne!(at_slot(1, 3), at_slot(2, 3));
        assert_ne!(at_slot(2, 3), at_slot(0, 3));
        // After one full rotation the same frame comes back, and ticks that
        // fall inside one animation step render identically.
        let period = SLOT_FRAMES * ROTATION.len();
        for step in 0..SLOT_FRAMES {
            let tick = step * SPINNER_TICKS_PER_FRAME;
            assert_eq!(
                at_slot(0, step),
                title(tick + period * SPINNER_TICKS_PER_FRAME, true, false, &theme)
            );
            for inner in 1..SPINNER_TICKS_PER_FRAME {
                assert_eq!(
                    at_slot(0, step),
                    title(
                        (step * SPINNER_TICKS_PER_FRAME) + inner,
                        true,
                        false,
                        &theme
                    ),
                    "step {step} inner {inner}"
                );
            }
        }
    }
}
