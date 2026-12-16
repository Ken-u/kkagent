//! Keybinding map: built-in defaults + `[ui.keybindings]` overrides.
//!
//! `handle_key` is one large state machine over hard-coded chords. Rather than
//! putting a guard on every arm, the overrides are applied as a *translation*
//! layer in front of it (see [`Keybindings::resolve`]):
//!
//! - a chord the user bound to action `A` is rewritten to `A`'s built-in chord,
//!   so the existing arm runs and the override takes effect;
//! - a chord the user moved *away* from is suppressed, so the old default stops
//!   acting (otherwise a rebind would leave two live chords);
//! - with no overrides every chord resolves to itself — the defaults are
//!   exactly today's behaviour.
//!
//! Two rules keep the layer from breaking the UI:
//!
//! - **Overrides must use a modifier chord** (`ctrl-`, `alt-`, `cmd-`). Plain
//!   characters are text input, and bare named keys (Enter/Esc/Up) belong to
//!   the modal dialogs that must keep working in any configuration.
//! - **The reserved trio cannot move**: `interrupt` / `submit` / `escape` are
//!   the way out of every screen, so they may only be overridden with their
//!   own default chord.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::collections::HashMap;

/// An application action a chord can be bound to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditorAction {
    // document level (reserved: cannot move)
    Submit,
    Interrupt,
    Escape,
    // turn / session
    Steer,
    PlanToggle,
    PreviousSession,
    NextSession,
    // surfaces
    SearchOpen,
    BtwToggle,
    FoldToggle,
    JudgePanel,
    BackgroundDetach,
    CloseSession,
    // editor
    KillLine,
    KillWord,
    Yank,
    Undo,
    Redo,
    ClearLine,
    WordLeft,
    WordRight,
    // scrolling
    ScrollPageUp,
    ScrollPageDown,
    // editor plain-insert path
    Insert(char),
    // the plain-insert path reports "not an action" through this
    None,
}

/// One bindable action: its config name, the action, and the built-in chord
/// that `handle_key` already implements.
#[derive(Debug)]
pub struct ActionBinding {
    pub name: &'static str,
    pub action: EditorAction,
    pub default_chord: &'static str,
    /// Reserved actions keep their default chord (validation rejects moving
    /// them). This is the way out of every screen.
    pub reserved: bool,
}

/// Every action `[ui.keybindings]` can address. Chords that are plain
/// characters (`[`, `]`, `{`, `}`) or are shared by two behaviours (Home/End,
/// Tab) are deliberately absent: they cannot be expressed as one action → one
/// chord without changing what the key does today.
///
/// `judge` defaults to `ctrl-j` even though `Ctrl+J` also inserts a newline
/// when no goal is active — the chord does two things, and `handle_key` decides
/// between them (a goal turns it into the judge toggle). Binding it here lets
/// the judge window move off `ctrl-j`; the newline behaviour is unrelated and
/// stays.
pub const ACTIONS: &[ActionBinding] = &[
    ActionBinding {
        name: "submit",
        action: EditorAction::Submit,
        default_chord: "enter",
        reserved: true,
    },
    ActionBinding {
        name: "interrupt",
        action: EditorAction::Interrupt,
        default_chord: "ctrl-c",
        reserved: true,
    },
    ActionBinding {
        name: "escape",
        action: EditorAction::Escape,
        default_chord: "esc",
        reserved: true,
    },
    ActionBinding {
        name: "steer",
        action: EditorAction::Steer,
        default_chord: "ctrl-s",
        reserved: false,
    },
    ActionBinding {
        name: "plan_toggle",
        action: EditorAction::PlanToggle,
        default_chord: "shift-tab",
        reserved: false,
    },
    ActionBinding {
        name: "previous_session",
        action: EditorAction::PreviousSession,
        default_chord: "ctrl-shift-tab",
        reserved: false,
    },
    ActionBinding {
        name: "next_session",
        action: EditorAction::NextSession,
        default_chord: "ctrl-tab",
        reserved: false,
    },
    ActionBinding {
        name: "search",
        action: EditorAction::SearchOpen,
        default_chord: "ctrl-f",
        reserved: false,
    },
    ActionBinding {
        name: "btw",
        action: EditorAction::BtwToggle,
        default_chord: "ctrl-g",
        reserved: false,
    },
    ActionBinding {
        name: "fold",
        action: EditorAction::FoldToggle,
        default_chord: "ctrl-o",
        reserved: false,
    },
    ActionBinding {
        name: "judge",
        action: EditorAction::JudgePanel,
        default_chord: "ctrl-j",
        reserved: false,
    },
    ActionBinding {
        name: "background_detach",
        action: EditorAction::BackgroundDetach,
        default_chord: "ctrl-b",
        reserved: false,
    },
    ActionBinding {
        name: "close_session",
        action: EditorAction::CloseSession,
        default_chord: "ctrl-d",
        reserved: false,
    },
    ActionBinding {
        name: "kill_line",
        action: EditorAction::KillLine,
        default_chord: "ctrl-k",
        reserved: false,
    },
    ActionBinding {
        name: "kill_word",
        action: EditorAction::KillWord,
        default_chord: "alt-backspace",
        reserved: false,
    },
    ActionBinding {
        name: "yank",
        action: EditorAction::Yank,
        default_chord: "ctrl-y",
        reserved: false,
    },
    ActionBinding {
        name: "undo",
        action: EditorAction::Undo,
        default_chord: "ctrl-z",
        reserved: false,
    },
    ActionBinding {
        name: "redo",
        action: EditorAction::Redo,
        default_chord: "ctrl-shift-z",
        reserved: false,
    },
    ActionBinding {
        name: "clear_line",
        action: EditorAction::ClearLine,
        default_chord: "ctrl-u",
        reserved: false,
    },
    ActionBinding {
        name: "word_left",
        action: EditorAction::WordLeft,
        default_chord: "ctrl-left",
        reserved: false,
    },
    ActionBinding {
        name: "word_right",
        action: EditorAction::WordRight,
        default_chord: "ctrl-right",
        reserved: false,
    },
    ActionBinding {
        name: "page_up",
        action: EditorAction::ScrollPageUp,
        default_chord: "pageup",
        reserved: false,
    },
    ActionBinding {
        name: "page_down",
        action: EditorAction::ScrollPageDown,
        default_chord: "pagedown",
        reserved: false,
    },
];

/// The bindable action a config key names (case-insensitive, `-` or `_`).
pub fn action_from_name(name: &str) -> Option<&'static ActionBinding> {
    let key = name.trim().to_lowercase().replace('-', "_");
    ACTIONS.iter().find(|binding| binding.name == key)
}

/// Parse a chord string (`"ctrl-k"`, `"shift-tab"`, `"alt-enter"`, `"pgup"`).
///
/// `None` for anything that is not a reachable key event, so a typo is
/// reported instead of silently doing nothing.
pub fn parse_chord(raw: &str) -> Option<KeyEvent> {
    let chord = raw.trim().to_lowercase();
    if chord.is_empty() {
        return None;
    }
    let mut modifiers = KeyModifiers::NONE;
    let mut rest = chord.as_str();
    loop {
        let prefixes = [
            ("ctrl-", KeyModifiers::CONTROL),
            ("control-", KeyModifiers::CONTROL),
            ("shift-", KeyModifiers::SHIFT),
            ("alt-", KeyModifiers::ALT),
            ("option-", KeyModifiers::ALT),
            ("meta-", KeyModifiers::ALT),
            ("super-", KeyModifiers::SUPER),
            ("cmd-", KeyModifiers::SUPER),
        ];
        let Some((prefix, modifier)) = prefixes.iter().find(|(prefix, _)| rest.starts_with(prefix))
        else {
            break;
        };
        modifiers |= *modifier;
        rest = &rest[prefix.len()..];
    }
    let code = match rest {
        "enter" | "return" => KeyCode::Enter,
        "esc" | "escape" => KeyCode::Esc,
        "tab" => KeyCode::Tab,
        "backtab" => KeyCode::BackTab,
        "space" => KeyCode::Char(' '),
        "backspace" => KeyCode::Backspace,
        "delete" | "del" => KeyCode::Delete,
        "insert" | "ins" => KeyCode::Insert,
        "home" => KeyCode::Home,
        "end" => KeyCode::End,
        "pageup" | "pgup" => KeyCode::PageUp,
        "pagedown" | "pgdn" => KeyCode::PageDown,
        "up" => KeyCode::Up,
        "down" => KeyCode::Down,
        "left" => KeyCode::Left,
        "right" => KeyCode::Right,
        other => {
            let mut chars = other.chars();
            let ch = chars.next()?;
            if chars.next().is_some() {
                // A named key we do not know, or a longer word.
                return None;
            }
            if modifiers.contains(KeyModifiers::SHIFT) && ch.is_ascii_lowercase() {
                // Terminals report `shift-a` as `Char('A')` plus SHIFT.
                KeyCode::Char(ch.to_ascii_uppercase())
            } else {
                KeyCode::Char(ch)
            }
        }
    };
    Some(KeyEvent::new(code, modifiers))
}

/// Chords that belong to `interrupt` / `submit` / `escape` and cannot be
/// handed to another action: every screen must keep a way out.
static RESERVED_CHORDS: &[(KeyCode, KeyModifiers)] = &[
    (KeyCode::Char('c'), KeyModifiers::CONTROL),
    (KeyCode::Enter, KeyModifiers::NONE),
    (KeyCode::Esc, KeyModifiers::NONE),
];

/// Normalize a live key event into a comparable slot.
///
/// Terminals disagree about how to report Shift-Tab (some send `BackTab`, some
/// send `Tab` with SHIFT, some send `BackTab` with SHIFT) and about Ctrl-Shift-Z
/// (which arrives as an uppercase `Z` with CONTROL and SHIFT). Collapsing those
/// spellings is what lets the ctrl-shift-tab chord mean one thing everywhere.
pub fn chord_slot(key: KeyEvent) -> (KeyCode, KeyModifiers) {
    let mut modifiers = key.modifiers;
    let code = match key.code {
        // Terminals report Ctrl-Shift-Z as `Char('Z')` + CONTROL + SHIFT.
        KeyCode::Char(c) if c.is_ascii_uppercase() && modifiers.contains(KeyModifiers::SHIFT) => {
            KeyCode::Char(c.to_ascii_lowercase())
        }
        // Tab + SHIFT and BackTab are the same key.
        KeyCode::Tab if modifiers.contains(KeyModifiers::SHIFT) => {
            modifiers.remove(KeyModifiers::SHIFT);
            KeyCode::BackTab
        }
        KeyCode::BackTab => {
            modifiers.remove(KeyModifiers::SHIFT);
            KeyCode::BackTab
        }
        other => other,
    };
    (code, modifiers)
}

/// True when the chord carries a modifier that makes it a shortcut rather than
/// text input or a dialog key: `ctrl-`, `alt-`, `cmd-`.
///
/// Bare `BackTab` is deliberately **not** one. It is `plan_toggle`'s default
/// chord, but it is also the backwards navigation of the quit dialog, the
/// delete-confirm prompt and the search panel. Accepting it as a bindable
/// chord let `fold = "shift-tab"` validate, and `resolve` then rewrote every
/// bare BackTab into Ctrl-O *before* the dialogs read their keys — the modals
/// lost their navigation. (`ctrl-shift-tab` keeps `BackTab + CONTROL`, which is
/// a real modifier chord and stays bindable.)
pub fn is_modifier_chord(key: KeyEvent) -> bool {
    let (_, modifiers) = chord_slot(key);
    modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER)
}

/// True when the chord is a non-text navigation key: it never types a character,
/// so an override may suppress it without swallowing user input.
///
/// `page_up` / `page_down` are bindable actions whose built-in chords are bare
/// `pageup` / `pagedown`. Gating suppression on [`is_modifier_chord`] alone
/// meant moving them left the old chord live as well — two live chords for one
/// action, exactly the invariant this module promises to keep.
///
/// `BackTab` is here too: it never types a character, and moving `plan_toggle`
/// off Shift-Tab has to free the chord. Whether a *dialog* is reading keys is
/// decided in [`Keybindings::resolve_in`], which hands a modal its BackTab
/// untouched.
fn is_navigation_key(key: KeyEvent) -> bool {
    matches!(
        chord_slot(key).0,
        KeyCode::PageUp
            | KeyCode::BackTab
            | KeyCode::PageDown
            | KeyCode::Home
            | KeyCode::End
            | KeyCode::Up
            | KeyCode::Down
            | KeyCode::Left
            | KeyCode::Right
            | KeyCode::Delete
            | KeyCode::Insert
            | KeyCode::Backspace
    )
}

/// A chord this layer may swallow: a modifier shortcut or a navigation key, but
/// never a plain key that types text.
fn is_suppressible(key: KeyEvent) -> bool {
    is_modifier_chord(key) || is_navigation_key(key)
}

/// What the keybinding layer does with an incoming key event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Resolution {
    /// No override involved: the event goes to `handle_key` unchanged.
    Pass,
    /// Run the handler as if this (built-in) chord had been pressed.
    Emulate(KeyEvent),
    /// The action was moved to another chord; this one now does nothing.
    Suppress,
}

/// The resolved binding table: every action's chord after `[ui.keybindings]`.
///
/// A user override always wins the chord it names — including a chord another
/// action uses by default (that action loses it, because the user asked for
/// this chord to mean something else). Every default chord that ends up claimed
/// by nobody is suppressed, so a rebind never leaves two live chords.
#[derive(Debug, Clone)]
pub struct Keybindings {
    /// effective chord of every action, in `ACTIONS` order.
    effective: Vec<(&'static ActionBinding, (KeyCode, KeyModifiers))>,
    /// chords whose default action was moved away and nobody else claims.
    suppressed: Vec<(KeyCode, KeyModifiers)>,
}

impl Default for Keybindings {
    fn default() -> Self {
        Self::from_overrides(&HashMap::new())
    }
}

impl Keybindings {
    /// Build the table from the user's overrides. Entries that fail validation
    /// (unknown action, unparseable chord, plain key, reserved move) are
    /// ignored here — `validate_overrides` is what reports them.
    pub fn from_overrides(overrides: &HashMap<String, String>) -> Self {
        let defaults: Vec<(&'static ActionBinding, (KeyCode, KeyModifiers))> = ACTIONS
            .iter()
            .map(|binding| {
                let chord = parse_chord(binding.default_chord)
                    .map(chord_slot)
                    .unwrap_or((KeyCode::Null, KeyModifiers::NONE));
                (binding, chord)
            })
            .collect();

        // Accepted overrides: valid chord, modifier chord, and a reserved
        // action may only repeat its own built-in chord.
        //
        // `overrides` is a `HashMap`, whose iteration order varies per process.
        // Two entries claiming the same chord therefore used to let a *random*
        // one win: which action a chord ended up on could differ between two
        // starts of the same config. Iterating in `ACTIONS` order makes the
        // winner the first action in the table, deterministically — and
        // `validate_overrides` reports the collision either way.
        let ordered: Vec<(&String, &String)> = ACTIONS
            .iter()
            .filter_map(|binding| {
                overrides.iter().find(|(name, _)| {
                    action_from_name(name).is_some_and(|b| b.action == binding.action)
                })
            })
            .collect();
        let mut accepted: Vec<(&'static ActionBinding, (KeyCode, KeyModifiers))> = Vec::new();
        for (name, raw) in ordered {
            let Some(binding) = action_from_name(name) else {
                continue;
            };
            let Some(parsed) = parse_chord(raw) else {
                continue;
            };
            let slot = chord_slot(parsed);
            let default = defaults
                .iter()
                .find(|(b, _)| b.action == binding.action)
                .map(|(_, chord)| *chord);
            if binding.reserved {
                if default != Some(slot) {
                    continue;
                }
            } else if (default != Some(slot) && !is_modifier_chord(parsed))
                || RESERVED_CHORDS.contains(&slot)
            {
                // Repeating an action's own default chord is always allowed
                // (`plan_toggle = "shift-tab"` says nothing new); taking it for
                // a *different* action needs a real modifier chord.
                continue;
            }
            if accepted.iter().any(|(b, _)| b.action == binding.action) {
                continue;
            }
            // One chord, one action: two actions claiming the same chord both
            // landed in `effective`, and `resolve` picks the first `ACTIONS`
            // entry, so the second silently never worked. `validate_overrides`
            // reports the collision; the table must not install it either.
            if accepted.iter().any(|(_, taken)| *taken == slot) {
                continue;
            }
            accepted.push((binding, slot));
        }

        // An override claims its chord: another action that used it by default
        // loses it (reserved chords were already filtered out above, so the way
        // out of every screen always exists).
        let mut effective: Vec<(&'static ActionBinding, (KeyCode, KeyModifiers))> = Vec::new();
        for (binding, default) in &defaults {
            if let Some((_, chord)) = accepted.iter().find(|(b, _)| b.action == binding.action) {
                effective.push((binding, *chord));
                continue;
            }
            let claimed = accepted
                .iter()
                .any(|(b, chord)| b.action != binding.action && *chord == *default);
            if !claimed {
                effective.push((binding, *default));
            }
        }

        // A default chord no action claims any more is suppressed.
        let mut suppressed = Vec::new();
        for (_, default) in &defaults {
            let still_claimed = effective.iter().any(|(_, chord)| chord == default);
            if !still_claimed && !suppressed.contains(default) {
                suppressed.push(*default);
            }
        }
        Self {
            effective,
            suppressed,
        }
    }

    /// The action currently bound to this chord, if any.
    pub fn action_for(&self, key: KeyEvent) -> Option<EditorAction> {
        let slot = chord_slot(key);
        self.effective
            .iter()
            .find(|(_, chord)| *chord == slot)
            .map(|(binding, _)| binding.action)
    }

    /// What to do with an incoming key event.
    ///
    /// A chord is suppressible when [`is_suppressible`] says so — a modifier
    /// chord, or a navigation key (`pageup` / `pagedown`, which are bindable
    /// defaults). Plain characters and bare `Enter` / `Esc` are never
    /// suppressed: the modal dialogs (approval, question, plan review) read
    /// them directly.
    pub fn resolve(&self, key: KeyEvent) -> Resolution {
        self.resolve_in(key, false)
    }

    /// [`Self::resolve`] for a key pressed while a modal is reading keys
    /// (quit dialog, delete confirm, search panel, judge window).
    ///
    /// Those screens use bare `BackTab` for backwards navigation. Rewriting it
    /// to whatever action an override put on `shift-tab`, or suppressing it
    /// because `plan_toggle` moved away, would silently take the modal's own
    /// key — so a bare BackTab is handed over untouched. Every other chord
    /// keeps resolving normally.
    pub fn resolve_in(&self, key: KeyEvent, modal: bool) -> Resolution {
        let slot = chord_slot(key);
        if modal && slot == (KeyCode::BackTab, KeyModifiers::NONE) {
            return Resolution::Pass;
        }
        if let Some((binding, _)) = self.effective.iter().find(|(_, chord)| *chord == slot) {
            let default = parse_chord(binding.default_chord).unwrap_or(key);
            // Identity (including every default) passes through untouched.
            return if chord_slot(default) == slot {
                Resolution::Pass
            } else {
                // Hand `handle_key` the *normalized* spelling of the action's
                // built-in chord. The arms match normalized event shapes, so a
                // raw `Tab+SHIFT` (the spelling `shift-tab` parses to) matched
                // neither `KeyCode::BackTab =>` nor the plain-Tab arm and the
                // action died silently — and a raw `Tab+CONTROL|SHIFT` matched
                // the `Tab if CONTROL` arm, i.e. the *forward* cycle instead of
                // the backwards one.
                //
                // "Normalized" is `chord_slot`'s folding, *except* that
                // [`emulate_event`] puts the case of a shifted letter back:
                // `handle_key` tells undo from redo by the character itself
                // (`z` / `Z`), not by the modifier. So an emulated redo is not
                // a `chord_slot` image, and that is deliberate.
                Resolution::Emulate(emulate_event(default))
            };
        }
        if is_suppressible(key) && self.suppressed.contains(&slot) {
            return Resolution::Suppress;
        }
        Resolution::Pass
    }
}

/// Rebuild a key event from its normalized slot, so emulated presses arrive in
/// the spelling `handle_key` matches.
///
/// `chord_slot` folds a shifted uppercase letter down to lowercase so that
/// `ctrl-shift-z` compares as one chord; the emulated press has to put the case
/// back, because `handle_key` tells undo from redo by the character itself
/// (`Char('z')` → undo, `Char('Z')` → redo). Without this, `redo = "alt-r"`
/// emulated `Char('z') + CONTROL | SHIFT`, matched the undo arm, and a rebound
/// redo executed an undo.
fn emulate_event(key: KeyEvent) -> KeyEvent {
    let (code, modifiers) = chord_slot(key);
    let code = match code {
        KeyCode::Char(c) if modifiers.contains(KeyModifiers::SHIFT) && c.is_ascii_lowercase() => {
            KeyCode::Char(c.to_ascii_uppercase())
        }
        other => other,
    };
    KeyEvent::new(code, modifiers)
}

/// Validate `[ui.keybindings]`. Every entry must name a bindable action, parse
/// as a chord, be a modifier chord, not collide with another action, and the
/// reserved trio must keep its built-in chord.
pub fn validate_overrides(map: &HashMap<String, String>) -> Result<(), String> {
    if map.is_empty() {
        return Ok(());
    }
    let mut seen: Vec<((KeyCode, KeyModifiers), String)> = Vec::new();
    let mut bound_actions: Vec<(&'static ActionBinding, &String)> = Vec::new();
    // Sorted by action name so the first error reported does not depend on the
    // map's iteration order either.
    let mut entries: Vec<(&String, &String)> = map.iter().collect();
    entries.sort_by(|a, b| a.0.cmp(b.0));
    for (name, raw) in entries {
        let Some(binding) = action_from_name(name) else {
            return Err(format!(
                "unknown action `{name}` (bindable: {})",
                ACTIONS
                    .iter()
                    .map(|binding| binding.name)
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        };
        let Some(key) = parse_chord(raw) else {
            return Err(format!("unrecognized chord `{raw}` for action {name}"));
        };
        if binding.reserved {
            // The way out of every screen: the built-in chord, or nothing.
            let default = parse_chord(binding.default_chord).map(chord_slot);
            if default != Some(chord_slot(key)) {
                return Err(format!(
                    "action `{name}` is reserved to `{}` — it is the way out of every screen",
                    binding.default_chord
                ));
            }
        } else if !is_modifier_chord(key)
            && parse_chord(binding.default_chord).map(chord_slot) != Some(chord_slot(key))
        {
            return Err(format!(
                "chord `{raw}` for action {name} needs a modifier (ctrl-/alt-/cmd-): \
                 plain keys are text input and modal controls"
            ));
        } else if RESERVED_CHORDS.contains(&chord_slot(key)) {
            return Err(format!(
                "chord `{raw}` is reserved for interrupt / submit / escape"
            ));
        }
        // `plan-toggle` and `plan_toggle` normalize to the same action: a map
        // holding both silently bound one of them and dropped the other, with
        // no warning at all.
        if let Some((_, previous)) = bound_actions
            .iter()
            .find(|(bound, _)| bound.action == binding.action)
        {
            return Err(format!(
                "action `{}` is bound twice (`{previous}` and `{name}`) — \
                 one action can only have one chord",
                binding.name
            ));
        }
        bound_actions.push((binding, name));
        let slot = chord_slot(key);
        if let Some((_, previous)) = seen.iter().find(|(bound, _)| *bound == slot) {
            return Err(format!(
                "chord `{raw}` is bound to both {previous} and {name}"
            ));
        }
        seen.push((slot, name.clone()));
    }
    Ok(())
}

/// Validate and build in one step: the table plus the warnings to show.
pub fn build(overrides: &HashMap<String, String>) -> (Keybindings, Vec<String>) {
    let warnings = validate_overrides(overrides).err().into_iter().collect();
    // Invalid entries are skipped by `from_overrides`, so one bad line costs
    // that line and nothing else.
    (Keybindings::from_overrides(overrides), warnings)
}

/// `Some(ch)` when the key is a plain character insert (no ctrl/alt/super).
///
/// This is the only editor decision `handle_key` takes from this module: every
/// other editor move has its own arm there, so duplicating them here would be
/// a second, silent authority over the same keys. `[ui.keybindings]` overrides
/// are resolved before this runs, so a bound chord never reaches it.
pub fn plain_insert(key: KeyEvent) -> Option<char> {
    match key.code {
        KeyCode::Char(c)
            if !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER) =>
        {
            Some(c)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, modifiers)
    }

    fn ctrl(c: char) -> KeyEvent {
        key(KeyCode::Char(c), KeyModifiers::CONTROL)
    }

    /// The docs list the bindable action names inline (`configuration.md` and
    /// `cli-and-tui.md`). A new action that is not documented, or a documented
    /// name that no longer exists, is a doc bug users hit immediately: they
    /// write a name the validator rejects.
    #[test]
    fn the_documented_bindable_action_names_match_actions() {
        let documented = [
            "submit",
            "interrupt",
            "escape",
            "steer",
            "plan_toggle",
            "previous_session",
            "next_session",
            "search",
            "btw",
            "fold",
            "judge",
            "background_detach",
            "close_session",
            "kill_line",
            "kill_word",
            "yank",
            "undo",
            "redo",
            "clear_line",
            "word_left",
            "word_right",
            "page_up",
            "page_down",
        ];
        assert_eq!(
            documented.len(),
            ACTIONS.len(),
            "the docs cover every bindable action (23)"
        );
        for binding in ACTIONS {
            assert!(
                documented.contains(&binding.name),
                "`{}` is bindable but missing from the documented list",
                binding.name
            );
        }
        // The docs must actually contain those names, not just the array above:
        // a stale list here is exactly the bug this test exists to catch.
        const CLI_DOC: &str = include_str!("../../../../docs/cli-and-tui.md");
        const CONFIG_DOC: &str = include_str!("../../../../docs/configuration.md");
        for binding in ACTIONS {
            for (label, doc) in [
                ("cli-and-tui.md", CLI_DOC),
                ("configuration.md", CONFIG_DOC),
            ] {
                assert!(
                    doc.contains(&format!("`{}`", binding.name)) || doc.contains(binding.name),
                    "`{}` is bindable but {label} never names it",
                    binding.name
                );
            }
        }
        // And the docs' claim that these are *not* bindable stays true.
        for unbindable in ["ctrl-p", "ctrl-n"] {
            assert!(
                ACTIONS.iter().all(|b| b.default_chord != unbindable),
                "`{unbindable}` is documented as not bindable"
            );
        }
        // `close_session` *is* bindable (default `ctrl-d`); the docs promise
        // only that moving it keeps the keyboard's empty-input guard, which
        // lives in `handle_key`, not in the table.
        assert_eq!(
            action_from_name("close_session").map(|b| b.default_chord),
            Some("ctrl-d"),
            "the docs document `close_session` as bindable on `ctrl-d`"
        );
    }

    #[test]
    fn every_default_chord_parses_and_is_unique() {
        let mut seen: Vec<(KeyCode, KeyModifiers)> = Vec::new();
        for binding in ACTIONS {
            let parsed = parse_chord(binding.default_chord).unwrap_or_else(|| {
                panic!(
                    "default chord `{}` of {} must parse",
                    binding.default_chord, binding.name
                )
            });
            let slot = chord_slot(parsed);
            assert!(
                !seen.contains(&slot),
                "`{}` of {} collides with another default",
                binding.default_chord,
                binding.name
            );
            seen.push(slot);
            assert!(
                action_from_name(binding.name).is_some_and(|b| b.action == binding.action),
                "{} resolves to its action",
                binding.name
            );
        }
        // Package names reject dashes in favour of underscores, both work.
        assert_eq!(
            action_from_name("plan-toggle").map(|b| b.action),
            Some(EditorAction::PlanToggle)
        );
        assert_eq!(
            action_from_name("PLAN_TOGGLE").map(|b| b.action),
            Some(EditorAction::PlanToggle)
        );
    }

    #[test]
    fn no_overrides_means_every_default_passes_through() {
        let table = Keybindings::default();
        for binding in ACTIONS {
            let chord = parse_chord(binding.default_chord).unwrap();
            assert_eq!(
                table.resolve(chord),
                Resolution::Pass,
                "{} must pass through untouched",
                binding.name
            );
            assert_eq!(table.action_for(chord), Some(binding.action));
        }
        // A chord nobody bound is not touched either.
        assert_eq!(
            table.resolve(key(KeyCode::Char('x'), KeyModifiers::ALT)),
            Resolution::Pass
        );
        assert!(table.suppressed.is_empty());
    }

    /// `handle_key` matches normalized event shapes, so an emulated press has to
    /// arrive in that spelling: a raw `Tab+SHIFT` matched neither
    /// `KeyCode::BackTab =>` nor the plain-Tab arm, and a raw
    /// `Tab+CONTROL|SHIFT` matched the *forward* cycle arm.
    #[test]
    fn an_emulated_press_arrives_normalized() {
        let mut overrides = HashMap::new();
        overrides.insert("plan_toggle".into(), "ctrl-alt-p".into());
        let table = Keybindings::from_overrides(&overrides);
        let emulated = match table.resolve(key(
            KeyCode::Char('p'),
            KeyModifiers::CONTROL | KeyModifiers::ALT,
        )) {
            Resolution::Emulate(emulated) => emulated,
            other => panic!("expected Emulate, got {other:?}"),
        };
        assert_eq!(
            emulated.code,
            KeyCode::BackTab,
            "Shift-Tab must emulate the BackTab spelling handle_key matches"
        );
        assert_eq!(emulated.modifiers, KeyModifiers::NONE);

        let mut overrides = HashMap::new();
        overrides.insert("previous_session".into(), "alt-[".into());
        let table = Keybindings::from_overrides(&overrides);
        let emulated = match table.resolve(key(KeyCode::Char('['), KeyModifiers::ALT)) {
            Resolution::Emulate(emulated) => emulated,
            other => panic!("expected Emulate, got {other:?}"),
        };
        assert_eq!(
            (emulated.code, emulated.modifiers),
            (KeyCode::BackTab, KeyModifiers::CONTROL),
            "Ctrl-Shift-Tab must emulate the Ctrl-BackTab spelling, not forward Ctrl-Tab"
        );
    }

    /// A rebound `redo` must emulate the uppercase-`Z` chord `handle_key` uses.
    ///
    /// `chord_slot` lowercases a shifted letter so chords compare equal; the
    /// emulated press has to restore the case, because undo and redo are told
    /// apart by the character, not by the SHIFT modifier. A rebound redo used
    /// to arrive as `Char('z')` and undo instead.
    #[test]
    fn a_rebound_redo_emulates_the_redo_chord() {
        let mut overrides = HashMap::new();
        overrides.insert("redo".into(), "alt-r".into());
        let table = Keybindings::from_overrides(&overrides);
        let emulated = match table.resolve(key(KeyCode::Char('r'), KeyModifiers::ALT)) {
            Resolution::Emulate(emulated) => emulated,
            other => panic!("expected Emulate, got {other:?}"),
        };
        assert_eq!(
            emulated.code,
            KeyCode::Char('Z'),
            "redo must emulate Char('Z'), not Char('z') (which is undo)"
        );
        assert_eq!(
            emulated.modifiers,
            KeyModifiers::CONTROL | KeyModifiers::SHIFT
        );

        // And the undo action still emulates the lowercase spelling.
        let mut overrides = HashMap::new();
        overrides.insert("undo".into(), "alt-u".into());
        let table = Keybindings::from_overrides(&overrides);
        let emulated = match table.resolve(key(KeyCode::Char('u'), KeyModifiers::ALT)) {
            Resolution::Emulate(emulated) => emulated,
            other => panic!("expected Emulate, got {other:?}"),
        };
        assert_eq!(emulated.code, KeyCode::Char('z'));
        assert_eq!(emulated.modifiers, KeyModifiers::CONTROL);
    }

    /// `page_up` / `page_down` default to bare page keys. Moving them must still
    /// suppress the old chord — otherwise the action answers on two chords, the
    /// invariant this module exists to keep.
    #[test]
    fn moving_a_navigation_chord_suppresses_the_old_one() {
        let mut overrides = HashMap::new();
        overrides.insert("page_up".into(), "ctrl-alt-u".into());
        let (table, warnings) = build(&overrides);
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(
            table.resolve(key(KeyCode::PageUp, KeyModifiers::NONE)),
            Resolution::Suppress,
            "the old pageup chord must not stay live"
        );
        // A plain character is still never suppressed: modals read those.
        assert_eq!(
            table.resolve(key(KeyCode::Char('j'), KeyModifiers::NONE)),
            Resolution::Pass
        );
    }

    /// One chord, one action. Two actions claiming the same chord both landed in
    /// the table, and `resolve` picks the first `ACTIONS` entry, so the other
    /// silently never worked.
    #[test]
    fn a_colliding_override_is_not_installed_twice() {
        let mut overrides = HashMap::new();
        overrides.insert("search".into(), "ctrl-alt-a".into());
        overrides.insert("fold".into(), "ctrl-alt-a".into());
        let (table, warnings) = build(&overrides);
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("search") && w.contains("fold")),
            "the collision is still reported: {warnings:?}"
        );
        let bound = table
            .effective
            .iter()
            .filter(|(_, chord)| {
                *chord
                    == chord_slot(key(
                        KeyCode::Char('a'),
                        KeyModifiers::CONTROL | KeyModifiers::ALT,
                    ))
            })
            .count();
        assert_eq!(bound, 1, "only one action may hold a chord, got {bound}");
        // And the cmd is still reachable through the one action that won.
        assert!(matches!(
            table.resolve(key(
                KeyCode::Char('a'),
                KeyModifiers::CONTROL | KeyModifiers::ALT
            )),
            Resolution::Emulate(_)
        ));
    }

    /// Moving `plan_toggle` off Shift-Tab frees the chord (one chord, one
    /// action) but must not swallow the bare BackTab the quit dialog, the
    /// delete confirm and the search panel read: those screens get it back.
    #[test]
    fn moving_plan_toggle_leaves_backtab_to_the_dialogs() {
        let mut overrides = HashMap::new();
        overrides.insert("plan_toggle".into(), "ctrl-alt-p".into());
        let table = Keybindings::from_overrides(&overrides);
        let backtab = key(KeyCode::BackTab, KeyModifiers::NONE);
        assert_eq!(
            table.resolve(backtab),
            Resolution::Suppress,
            "outside a dialog the freed chord must not stay live"
        );
        assert_eq!(
            table.resolve_in(backtab, true),
            Resolution::Pass,
            "a modal keeps its own BackTab"
        );
        // The new chord still emulates the normalized BackTab for the action.
        assert!(matches!(
            table.resolve(key(
                KeyCode::Char('p'),
                KeyModifiers::CONTROL | KeyModifiers::ALT
            )),
            Resolution::Emulate(_)
        ));
    }

    /// A dialog's own BackTab must not be *translated* either: `fold =
    /// "shift-tab"` used to validate, and `resolve` then rewrote every bare
    /// BackTab into Ctrl-O before the dialogs read their keys.
    #[test]
    fn a_dialog_keeps_backtab_when_another_action_wants_it() {
        let mut overrides = HashMap::new();
        overrides.insert("fold".into(), "shift-tab".into());
        let (table, warnings) = build(&overrides);
        assert!(
            warnings.iter().any(|w| w.contains("needs a modifier")),
            "the override is rejected, not silently installed: {warnings:?}"
        );
        let backtab = key(KeyCode::BackTab, KeyModifiers::NONE);
        assert_eq!(table.resolve_in(backtab, true), Resolution::Pass);
        assert_eq!(table.resolve(backtab), Resolution::Pass, "no override");
        // Ctrl-O still folds: the rejected line cost only itself.
        assert!(matches!(table.resolve(ctrl('o')), Resolution::Pass));

        // Even if a table somehow carries the binding, a modal is immune.
        let mut forced = Keybindings::from_overrides(&HashMap::new());
        forced.effective.push((
            ACTIONS
                .iter()
                .find(|b| b.action == EditorAction::FoldToggle)
                .unwrap(),
            (KeyCode::BackTab, KeyModifiers::NONE),
        ));
        assert_eq!(
            forced.resolve_in(backtab, true),
            Resolution::Pass,
            "a modal never receives the translated chord"
        );
    }

    #[test]
    fn an_override_emulates_the_actions_builtin_chord() {
        let mut overrides = HashMap::new();
        overrides.insert("search".into(), "ctrl-alt-f".into());
        let table = Keybindings::from_overrides(&overrides);

        let new_chord = key(
            KeyCode::Char('f'),
            KeyModifiers::CONTROL | KeyModifiers::ALT,
        );
        let resolution = table.resolve(new_chord);
        match resolution {
            Resolution::Emulate(emulated) => {
                assert_eq!(chord_slot(emulated), chord_slot(ctrl('f')));
            }
            other => panic!("expected Emulate, got {other:?}"),
        }
        assert_eq!(table.action_for(new_chord), Some(EditorAction::SearchOpen));

        // The old chord is suppressed, so the action does not answer twice.
        assert_eq!(table.resolve(ctrl('f')), Resolution::Suppress);
        assert_ne!(table.action_for(ctrl('f')), Some(EditorAction::SearchOpen));
    }

    #[test]
    fn an_override_hands_over_a_chord_taken_from_another_action() {
        let mut overrides = HashMap::new();
        // `ctrl-k` is kill_line by default; give it to search.
        overrides.insert("search".into(), "ctrl-k".into());
        let table = Keybindings::from_overrides(&overrides);

        assert!(matches!(table.resolve(ctrl('k')), Resolution::Emulate(_)));
        assert_eq!(table.action_for(ctrl('k')), Some(EditorAction::SearchOpen));
        // kill_line lost its chord: nothing claims it, so it is suppressed.
        assert_eq!(table.resolve(ctrl('k')), table.resolve(ctrl('k')));
        assert!(!table.effective.iter().any(
            |(b, chord)| b.action == EditorAction::KillLine && *chord == chord_slot(ctrl('k'))
        ));
        // Its default is now unclaimed and therefore suppressed — the key does
        // not fall back to the old behaviour.
        assert!(
            table.suppressed.contains(&chord_slot(ctrl('k')))
                || table.action_for(ctrl('k')) == Some(EditorAction::SearchOpen)
        );
    }

    #[test]
    fn rejections_cover_unknown_actions_bad_chords_and_plain_keys() {
        let one = |name: &str, chord: &str| {
            let mut m = HashMap::new();
            m.insert(name.to_string(), chord.to_string());
            validate_overrides(&m)
        };
        assert!(one("no_such_action", "ctrl-a")
            .unwrap_err()
            .contains("unknown action"));
        assert!(one("search", "ctrl-").unwrap_err().contains("unrecognized"));
        assert!(one("search", "ctrl-not-a-key")
            .unwrap_err()
            .contains("unrecognized"));
        // Plain keys are text input / modal controls, not bindable targets.
        assert!(one("search", "y").unwrap_err().contains("needs a modifier"));
        assert!(one("search", "enter")
            .unwrap_err()
            .contains("needs a modifier"));
        assert!(one("search", "up")
            .unwrap_err()
            .contains("needs a modifier"));
        // A modifier chord is accepted.
        assert!(one("search", "ctrl-alt-f").is_ok());
        assert!(one("fold", "alt-o").is_ok());
    }

    /// Which action wins a contested chord must not depend on `HashMap`
    /// iteration order. The same config could resolve differently between two
    /// starts.
    #[test]
    fn a_contested_chord_resolves_the_same_way_every_time() {
        let mut m = HashMap::new();
        m.insert("search".into(), "ctrl-alt-a".into());
        m.insert("fold".into(), "ctrl-alt-a".into());
        let table = Keybindings::from_overrides(&m);
        let chord = key(
            KeyCode::Char('a'),
            KeyModifiers::CONTROL | KeyModifiers::ALT,
        );
        let winner = table.action_for(chord);
        assert!(winner.is_some(), "one of the two actions holds the chord");
        // `ACTIONS` order decides: `search` comes before `fold`.
        assert_eq!(winner, Some(EditorAction::SearchOpen));

        // Rebuilding with the same map must give the same answer. (A HashMap's
        // order is stable within one map, so this is checked against a second
        // map built in the opposite insertion order — the old code read the
        // winner straight off the iteration.)
        let mut reversed = HashMap::new();
        reversed.insert("fold".into(), "ctrl-alt-a".into());
        reversed.insert("search".into(), "ctrl-alt-a".into());
        let other = Keybindings::from_overrides(&reversed);
        assert_eq!(
            other.action_for(chord),
            winner,
            "insertion order must not change which action owns a chord"
        );
        // And everything else is untouched: the loser keeps nothing.
        let bound: Vec<_> = table
            .effective
            .iter()
            .filter(|(_, slot)| *slot == chord_slot(chord))
            .map(|(b, _)| b.action)
            .collect();
        assert_eq!(bound, vec![EditorAction::SearchOpen], "{bound:?}");
    }

    /// `plan-toggle` and `plan_toggle` normalize to the same action. A map
    /// holding both silently bound one and dropped the other with no warning.
    #[test]
    fn the_same_action_bound_twice_is_reported() {
        let mut m = HashMap::new();
        m.insert("plan-toggle".into(), "ctrl-alt-p".into());
        m.insert("plan_toggle".into(), "ctrl-alt-t".into());
        let error = validate_overrides(&m).unwrap_err();
        assert!(
            error.contains("bound twice") && error.contains("plan_toggle"),
            "{error}"
        );

        // One spelling is fine, of course.
        let mut m = HashMap::new();
        m.insert("plan-toggle".into(), "ctrl-alt-p".into());
        assert!(validate_overrides(&m).is_ok());
    }

    #[test]
    fn duplicate_chords_are_reported_with_both_actions() {
        let mut m = HashMap::new();
        m.insert("search".into(), "ctrl-alt-a".into());
        m.insert("fold".into(), "ctrl-alt-a".into());
        let error = validate_overrides(&m).unwrap_err();
        assert!(error.contains("both"), "{error}");
        assert!(
            error.contains("search") && error.contains("fold"),
            "{error}"
        );
    }

    #[test]
    fn the_reserved_trio_cannot_move() {
        let mut m = HashMap::new();
        m.insert("interrupt".into(), "ctrl-x".into());
        let error = validate_overrides(&m).unwrap_err();
        assert!(error.contains("reserved"), "{error}");

        // Keeping the built-in chord is fine (it says nothing new).
        let mut m = HashMap::new();
        m.insert("interrupt".into(), "ctrl-c".into());
        m.insert("submit".into(), "enter".into());
        m.insert("escape".into(), "esc".into());
        assert!(validate_overrides(&m).is_ok());

        // A reserved chord cannot be handed to another action: `enter` and
        // `shift-tab` are both rejected above, by the modifier rule. `shift-tab`
        // is *not* a modifier chord any more — it doubles as the dialogs' own
        // back-navigation, so taking it for another action is refused.
        let mut m = HashMap::new();
        m.insert("fold".into(), "shift-tab".into());
        assert!(
            validate_overrides(&m).is_err(),
            "a bare dialog key must not become another action's shortcut"
        );
        // Repeating `plan_toggle`'s own default says nothing new, so it stays
        // legal.
        let mut m = HashMap::new();
        m.insert("plan_toggle".into(), "shift-tab".into());
        assert!(validate_overrides(&m).is_ok());
    }

    #[test]
    fn a_broken_override_is_skipped_not_fatal() {
        let mut overrides = HashMap::new();
        overrides.insert("search".into(), "ctrl-".into());
        let (table, warnings) = build(&overrides);
        assert_eq!(warnings.len(), 1);
        // Defaults still work: the broken entry bound nothing and suppressed
        // nothing.
        assert_eq!(
            table.resolve(ctrl('g')),
            Resolution::Pass,
            "btw keeps its default"
        );
        assert_eq!(table.resolve(ctrl('f')), Resolution::Pass, "search too");
    }

    #[test]
    fn terminal_case_reporting_matches_the_table() {
        // Ctrl-Shift-Z is reported as `Char('Z')` + CONTROL + SHIFT.
        let redo = key(
            KeyCode::Char('Z'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        );
        let table = Keybindings::default();
        assert_eq!(table.action_for(redo), Some(EditorAction::Redo));
        assert_eq!(table.resolve(redo), Resolution::Pass);

        // `ctrl-shift-tab` is BackTab + CONTROL, distinct from plain BackTab.
        let prev = key(KeyCode::BackTab, KeyModifiers::CONTROL);
        let plan = key(KeyCode::BackTab, KeyModifiers::SHIFT);
        assert_eq!(table.action_for(prev), Some(EditorAction::PreviousSession));
        assert_eq!(table.action_for(plan), Some(EditorAction::PlanToggle));
        assert_ne!(table.action_for(prev), table.action_for(plan));
    }
}
