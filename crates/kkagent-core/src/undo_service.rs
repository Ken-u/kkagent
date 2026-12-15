//! Session-level undo coordination across participants.

use crate::session::Session;
use std::path::PathBuf;

/// What one undo / restore actually did.
#[derive(Debug, Clone)]
pub struct UndoResult {
    pub undone_turns: usize,
    pub message_count: usize,
    /// Files whose pre-turn content was restored, in restore order. Empty when
    /// the undone turns touched no file (or when the checkpoint predates a
    /// compaction and only messages were rewound).
    pub restored_files: Vec<PathBuf>,
    /// Things the undo could not revert (e.g. an external ACP agent's file
    /// changes). Empty when everything was restored.
    pub warnings: Vec<String>,
}

/// Undo up to `count` committed turns on the session (messages + files).
pub fn undo_turns(session: &mut Session, count: usize) -> UndoResult {
    let mut undone = 0usize;
    let mut message_count = session.messages.len();
    for _ in 0..count {
        match session.undo_last_turn() {
            Ok(n) => {
                message_count = n;
                undone += 1;
            }
            Err(_) => break,
        }
    }
    UndoResult {
        undone_turns: undone,
        message_count,
        restored_files: session.take_undo_restored_files(),
        warnings: session.take_undo_warnings(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kkagent_protocol::PermissionMode;
    use std::path::PathBuf;

    #[test]
    fn undo_empty() {
        let mut s = Session::new(
            "t".into(),
            PathBuf::from("/tmp"),
            PermissionMode::Manual,
            "m".into(),
        );
        let r = undo_turns(&mut s, 1);
        assert_eq!(r.undone_turns, 0);
        assert!(r.restored_files.is_empty());
    }
}
