//! Session workspace context — extra roots + trust + info.

use std::path::PathBuf;
use std::sync::{Arc, RwLock};

#[derive(Debug, Clone, Default)]
pub struct WorkspaceInfo {
    pub root: PathBuf,
    pub trusted: bool,
    pub git_branch: Option<String>,
    pub extra_dirs: Vec<PathBuf>,
}

/// Extra roots the user granted to one session with `/add-dir`
/// (`session.add_dir`). Reachable mid-turn through the shared handle, and
/// merged into every tool call's `tools.additional_dirs` so the path guard
/// allows them.
#[derive(Default)]
pub struct SessionWorkspaceContext {
    info: RwLock<WorkspaceInfo>,
    extra_dirs: Arc<RwLock<Vec<PathBuf>>>,
}

impl SessionWorkspaceContext {
    pub fn new(root: PathBuf, trusted: bool) -> Self {
        Self {
            info: RwLock::new(WorkspaceInfo {
                root,
                trusted,
                git_branch: None,
                extra_dirs: Vec::new(),
            }),
            extra_dirs: Arc::new(RwLock::new(Vec::new())),
        }
    }

    pub fn info(&self) -> WorkspaceInfo {
        let mut info = self.info.read().unwrap_or_else(|e| e.into_inner()).clone();
        info.extra_dirs = self.extra_dirs();
        info
    }

    /// Snapshot of the session's extra roots.
    pub fn extra_dirs(&self) -> Vec<PathBuf> {
        self.extra_dirs
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Shared handle — the server keeps one per session so `session.add_dir`
    /// still lands while the agent loop owns the `Session`.
    pub fn extra_dirs_handle(&self) -> Arc<RwLock<Vec<PathBuf>>> {
        Arc::clone(&self.extra_dirs)
    }

    /// Restore the roots a session persisted (`state.json`).
    pub fn set_extra_dirs(&self, dirs: Vec<PathBuf>) {
        *self.extra_dirs.write().unwrap_or_else(|e| e.into_inner()) = dirs;
    }

    /// Add a root. Returns `false` when it was already present.
    pub fn add_dir(&self, path: PathBuf) -> bool {
        let mut dirs = self.extra_dirs.write().unwrap_or_else(|e| e.into_inner());
        if dirs.contains(&path) {
            return false;
        }
        dirs.push(path);
        true
    }

    pub fn set_git_branch(&self, branch: Option<String>) {
        self.info
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .git_branch = branch;
    }

    pub fn set_trusted(&self, trusted: bool) {
        self.info.write().unwrap_or_else(|e| e.into_inner()).trusted = trusted;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn add_dir_dedupes_and_survives_info_snapshot() {
        let ctx = SessionWorkspaceContext::new(PathBuf::from("/ws"), true);
        assert!(ctx.add_dir(PathBuf::from("/extra")));
        assert!(!ctx.add_dir(PathBuf::from("/extra")));
        assert_eq!(ctx.extra_dirs(), vec![PathBuf::from("/extra")]);
        assert_eq!(ctx.info().extra_dirs, vec![PathBuf::from("/extra")]);
    }

    #[test]
    fn handle_is_shared_with_the_context() {
        let ctx = SessionWorkspaceContext::new(PathBuf::from("/ws"), true);
        let handle = ctx.extra_dirs_handle();
        handle.write().unwrap().push(PathBuf::from("/from-rpc"));
        assert_eq!(ctx.extra_dirs(), vec![PathBuf::from("/from-rpc")]);
    }
}
