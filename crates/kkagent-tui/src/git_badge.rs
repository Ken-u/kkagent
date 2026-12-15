//! Footer git status badge.
//!
//! The probe runs on the server (`workspace.git_status` RPC): in `--connect` /
//! SSH mode the TUI's `working_dir` is a remote path, so a local `git -C` would
//! either fail or inspect an unrelated local directory of the same name. The
//! TUI only renders the snapshot it was given.

#[derive(Debug, Clone, Default, PartialEq)]
pub struct GitBadge {
    pub branch: Option<String>,
    pub dirty: bool,
    pub ahead: u32,
    pub behind: u32,
}

impl GitBadge {
    pub fn render(&self) -> Option<String> {
        let branch = self.branch.as_ref()?;
        let mut s = format!("git:{branch}");
        if self.dirty {
            s.push('*');
        }
        if self.ahead > 0 {
            s.push_str(&format!("↑{}", self.ahead));
        }
        if self.behind > 0 {
            s.push_str(&format!("↓{}", self.behind));
        }
        Some(s)
    }

    /// Parse a `workspace.git_status` reply. `None` when the workspace is not a
    /// Git work tree (or Git metadata is blocked by the trust record), so the
    /// footer shows nothing rather than an empty badge.
    pub fn from_rpc(value: &serde_json::Value) -> Option<Self> {
        if !value.get("repo").and_then(|v| v.as_bool()).unwrap_or(false) {
            return None;
        }
        let branch = value
            .get("branch")
            .and_then(|v| v.as_str())
            .filter(|branch| !branch.is_empty())
            .map(str::to_string)?;
        Some(Self {
            branch: Some(branch),
            dirty: value
                .get("dirty")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            ahead: value.get("ahead").and_then(|v| v.as_u64()).unwrap_or(0) as u32,
            behind: value.get("behind").and_then(|v| v.as_u64()).unwrap_or(0) as u32,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_dirty() {
        let b = GitBadge {
            branch: Some("main".into()),
            dirty: true,
            ahead: 1,
            behind: 0,
        };
        assert_eq!(b.render().unwrap(), "git:main*↑1");
    }

    #[test]
    fn parses_the_rpc_reply() {
        let badge = GitBadge::from_rpc(&serde_json::json!({
            "repo": true, "branch": "main", "dirty": true, "ahead": 2, "behind": 1,
        }))
        .expect("badge");
        assert_eq!(badge.branch.as_deref(), Some("main"));
        assert_eq!(badge.render().unwrap(), "git:main*↑2↓1");

        // A directory that is not a work tree, or Git metadata the trust
        // record blocks, yields no badge.
        assert!(GitBadge::from_rpc(&serde_json::json!({"repo": false})).is_none());
        assert!(GitBadge::from_rpc(&serde_json::json!({
            "repo": false, "blocked": true
        }))
        .is_none());
        // A reply without a branch is unusable even if it claims a repo.
        assert!(GitBadge::from_rpc(&serde_json::json!({"repo": true, "branch": ""})).is_none());
    }
}
