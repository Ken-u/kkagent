//! Project instruction file discovery (`AGENTS.md` and friends).
//!
//! A session injects exactly one project instruction file into its system
//! prompt, and `/context` reports which one that is. Both go through this
//! module: a client must not re-derive the candidate list, or the "effective"
//! file it shows can differ from the one the model actually got.

use serde::{Deserialize, Serialize};
use std::path::Path;

/// Candidate instruction files in precedence order. The first one that exists
/// and is non-empty is the file a session injects; any later one is shadowed.
///
/// Only files listed here can ever be injected, so a scanner must not report
/// extra names (a `README.agents.md` shown as "shadowed" would be a lie — it is
/// not even a candidate).
pub const INSTRUCTION_CANDIDATES: &[&str] = &["AGENTS.md", ".kkagent/AGENTS.md", "CLAUDE.md"];

/// Maximum characters taken from an instruction file; the rest is dropped and
/// the injected block carries a truncation marker.
pub const MAX_INSTRUCTION_CHARS: usize = 80_000;

/// One candidate file as `/context` reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstructionSource {
    /// Absolute path of the candidate.
    pub path: String,
    /// File name (the last path component), for display.
    pub name: String,
    /// Whether the file could be read as UTF-8 text.
    pub readable: bool,
    /// Readable but blank: such a file is skipped rather than injected.
    pub empty: bool,
    /// Character count as read from disk (`0` when unreadable).
    pub chars: usize,
    /// Whether injection would truncate this file.
    pub truncated: bool,
    /// Whether this is the file a session injects.
    pub effective: bool,
    /// Why it is not effective, or why it cannot be used at all.
    pub note: Option<String>,
}

/// The instruction file a session would inject, plus its (possibly truncated)
/// body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InjectedInstruction {
    /// The winning candidate, with `effective == true`.
    pub source: InstructionSource,
    /// File body, trimmed and capped at [`MAX_INSTRUCTION_CHARS`].
    pub content: String,
}

/// Scan `cwd` for candidate instruction files and mark which one wins.
///
/// Every existing candidate is returned, in precedence order. Exactly one of
/// them is `effective` when a readable, non-empty one exists.
pub fn discover_workspace_instructions(cwd: &Path) -> Vec<InstructionSource> {
    let mut out = Vec::new();
    for rel in INSTRUCTION_CANDIDATES {
        let path = cwd.join(rel);
        if !path.exists() {
            continue;
        }
        out.push(source_for(rel, &path));
    }
    // The winner is the first readable, non-empty candidate — the same rule the
    // session runtime uses when it injects. Compare by position, not by name:
    // `AGENTS.md` and `.kkagent/AGENTS.md` share a file name.
    let winner = out.iter().position(|s| s.readable && !s.empty);
    let winner_name = winner.map(|i| out[i].path.clone());
    for (index, source) in out.iter_mut().enumerate() {
        if Some(index) == winner {
            source.effective = true;
            source.note = None;
        } else if source.readable && !source.empty {
            let shadow = winner_name
                .as_deref()
                .and_then(|path| Path::new(path).file_name())
                .and_then(|n| n.to_str())
                .unwrap_or("an earlier instruction file");
            source.note = Some(format!("shadowed by {shadow}"));
        }
    }
    out
}

/// The instruction file a session injects for `cwd`, with its body.
pub fn load_workspace_instruction(cwd: &Path) -> Option<InjectedInstruction> {
    for rel in INSTRUCTION_CANDIDATES {
        let path = cwd.join(rel);
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let trimmed = text.trim();
        if trimmed.is_empty() {
            continue;
        }
        let source = source_for(rel, &path);
        let content: String = trimmed.chars().take(MAX_INSTRUCTION_CHARS).collect();
        return Some(InjectedInstruction { source, content });
    }
    None
}

/// Describe one existing candidate. `read_text` is only called once per file
/// and only here, so the read/failure rules live in exactly one place.
fn source_for(rel: &str, path: &Path) -> InstructionSource {
    let name = Path::new(rel)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(rel)
        .to_string();
    let mut source = InstructionSource {
        path: path.display().to_string(),
        name,
        readable: false,
        empty: false,
        chars: 0,
        truncated: false,
        effective: false,
        note: None,
    };
    match std::fs::read_to_string(path) {
        Ok(text) => {
            let chars = text.chars().count();
            source.readable = true;
            source.empty = text.trim().is_empty();
            source.chars = chars;
            source.truncated = chars > MAX_INSTRUCTION_CHARS;
            if source.empty {
                source.note = Some("empty — skipped".into());
            }
        }
        Err(_) => source.note = Some("unreadable".into()),
    }
    source
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "kkagent-instr-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn first_non_empty_candidate_wins() {
        let dir = temp_dir("win");
        fs::write(dir.join("AGENTS.md"), "root").unwrap();
        fs::write(dir.join("CLAUDE.md"), "claude").unwrap();

        let items = discover_workspace_instructions(&dir);

        assert_eq!(items.len(), 2);
        assert_eq!(items[0].name, "AGENTS.md");
        assert!(items[0].effective, "first candidate must win");
        assert_eq!(items[1].name, "CLAUDE.md");
        assert!(!items[1].effective);
        assert_eq!(items[1].note.as_deref(), Some("shadowed by AGENTS.md"));
        // The same file is what a session injects.
        assert_eq!(
            load_workspace_instruction(&dir).unwrap().source.path,
            items[0].path
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_blank_candidate_is_skipped_not_effective() {
        // A whitespace-only AGENTS.md must not shadow a real CLAUDE.md — the
        // session injects the CLAUDE.md, so `/context` has to say so too.
        let dir = temp_dir("blank");
        fs::write(dir.join("AGENTS.md"), "   \n").unwrap();
        fs::write(dir.join("CLAUDE.md"), "claude").unwrap();

        let items = discover_workspace_instructions(&dir);

        assert!(items[0].empty && !items[0].effective);
        assert_eq!(items[0].note.as_deref(), Some("empty — skipped"));
        assert!(items[1].effective);
        assert_eq!(
            load_workspace_instruction(&dir).unwrap().source.name,
            "CLAUDE.md"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn nested_candidate_is_discovered_in_precedence_order() {
        let dir = temp_dir("nested");
        fs::create_dir_all(dir.join(".kkagent")).unwrap();
        fs::write(dir.join(".kkagent").join("AGENTS.md"), "nested").unwrap();

        let items = discover_workspace_instructions(&dir);

        assert_eq!(items.len(), 1);
        assert_eq!(items[0].name, "AGENTS.md");
        assert!(items[0].path.ends_with(".kkagent/AGENTS.md"), "{items:?}");
        assert!(items[0].effective);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn no_candidate_yields_nothing() {
        let dir = temp_dir("none");
        assert!(discover_workspace_instructions(&dir).is_empty());
        assert!(load_workspace_instruction(&dir).is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn oversized_instruction_is_flagged_and_capped() {
        let dir = temp_dir("big");
        let body = "x".repeat(MAX_INSTRUCTION_CHARS + 10);
        fs::write(dir.join("AGENTS.md"), &body).unwrap();

        let items = discover_workspace_instructions(&dir);
        assert!(items[0].truncated, "oversized file must be flagged");

        let injected = load_workspace_instruction(&dir).unwrap();
        assert!(injected.source.truncated);
        assert_eq!(injected.content.chars().count(), MAX_INSTRUCTION_CHARS);
        let _ = fs::remove_dir_all(&dir);
    }
}
