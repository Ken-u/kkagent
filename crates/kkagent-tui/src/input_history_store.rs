//! Persist input history per workspace (not secrets).

use std::path::{Path, PathBuf};

const MAX_ENTRIES: usize = 200;

pub fn history_path(workspace: &Path) -> PathBuf {
    crate::draft_store::state_dir()
        .join("history")
        .join(format!("{}.json", history_key(workspace)))
}

/// The file-name key for one workspace.
///
/// Escaping is what makes it injective: `_` escapes itself and the three path
/// separators become `_s` / `_b` / `_c`, so no two paths can produce the same
/// key. The old `.replace(['/', '\\', ':'], "_")` was not injective —
/// `/tmp/project_a/b` and `/tmp/project/a_b` both became `_tmp_project_a_b`,
/// so the two workspaces shared one history file and each one's ↑ recalled the
/// other's commands.
fn history_key(workspace: &Path) -> String {
    let path = workspace
        .canonicalize()
        .unwrap_or_else(|_| workspace.to_path_buf());
    let mut key = String::with_capacity(path.as_os_str().len() + 8);
    for ch in path.to_string_lossy().chars() {
        match ch {
            '_' => key.push_str("__"),
            '/' => key.push_str("_s"),
            '\\' => key.push_str("_b"),
            ':' => key.push_str("_c"),
            other => key.push(other),
        }
    }
    key
}

/// The pre-injective key, still read as a fallback so an upgrade keeps the
/// history the user already had.
fn legacy_history_key(workspace: &Path) -> String {
    workspace
        .canonicalize()
        .unwrap_or_else(|_| workspace.to_path_buf())
        .to_string_lossy()
        .replace(['/', '\\', ':'], "_")
}

pub fn load(workspace: &Path) -> Vec<String> {
    load_in_dir(&crate::draft_store::state_dir(), workspace)
}

/// Read history for `workspace` from an explicit state directory.
///
/// `set_config_path` uses this so `--config /other/kk.toml` loads the history
/// that sits beside that config, rather than relying on the process-wide state
/// dir having already been switched.
pub fn load_in_dir(state_dir: &Path, workspace: &Path) -> Vec<String> {
    let dir = state_dir.join("history");
    let path = dir.join(format!("{}.json", history_key(workspace)));
    let raw = match std::fs::read_to_string(&path) {
        Ok(raw) => raw,
        // A workspace first written by an older build: adopt its history rather
        // than starting empty (the next `save` writes the new key).
        Err(_) => {
            let legacy = dir.join(format!("{}.json", legacy_history_key(workspace)));
            match std::fs::read_to_string(&legacy) {
                Ok(raw) => raw,
                Err(_) => return Vec::new(),
            }
        }
    };
    serde_json::from_str::<Vec<String>>(&raw).unwrap_or_default()
}

pub fn save(workspace: &Path, entries: &[String]) -> anyhow::Result<()> {
    let path = history_path(workspace);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
        prune_old_workspaces(parent);
    }
    let trimmed: Vec<&String> = entries.iter().rev().take(MAX_ENTRIES).collect();
    let ordered: Vec<&String> = trimmed.into_iter().rev().collect();
    let body = serde_json::to_string_pretty(&ordered)?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, body)?;
    #[cfg(windows)]
    if path.exists() {
        let _ = std::fs::remove_file(&path);
    }
    std::fs::rename(&tmp, &path)?;
    Ok(())
}

/// Drop history files for workspaces nobody has used for a while.
///
/// History is keyed by workspace path, so a machine that opens many checkouts
/// accumulates one file each forever. Age is the only signal available here —
/// the file *is* the record of when that workspace was last used.
const WORKSPACE_HISTORY_MAX_AGE: std::time::Duration =
    std::time::Duration::from_secs(90 * 24 * 60 * 60);

fn prune_old_workspaces(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let now = std::time::SystemTime::now();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let Ok(modified) = meta.modified() else {
            continue;
        };
        if now.duration_since(modified).unwrap_or_default() > WORKSPACE_HISTORY_MAX_AGE {
            let _ = std::fs::remove_file(path);
        }
    }
}

pub fn push(workspace: &Path, text: &str) -> Vec<String> {
    let t = text.trim();
    if t.is_empty() {
        return load(workspace);
    }
    let mut entries = load(workspace);
    if entries.last().map(|s| s.as_str()) != Some(t) {
        entries.push(t.to_string());
    }
    let _ = save(workspace, &entries);
    entries
}

/// Write history for `workspace` into an explicit state directory.
///
/// [`save`] always resolves the directory through the process-wide state dir, so
/// a test (or the `--config` reload test) that needs to place history somewhere
/// specific has no way to do it. This is the directory-taking half of `save`.
pub fn save_in_dir(state_dir: &Path, workspace: &Path, entries: &[String]) -> anyhow::Result<()> {
    let key = history_key(workspace);
    let dir = state_dir.join("history");
    std::fs::create_dir_all(&dir)?;
    let trimmed: Vec<&String> = entries.iter().rev().take(MAX_ENTRIES).collect();
    let ordered: Vec<&String> = trimmed.into_iter().rev().collect();
    std::fs::write(
        dir.join(format!("{key}.json")),
        serde_json::to_string_pretty(&ordered)?,
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// History is keyed by workspace path, so a machine that opens many
    /// checkouts accumulates one file per workspace forever. Entries older than
    /// the window are dropped when the store next writes.
    #[test]
    fn saving_prunes_workspaces_past_their_expiry() {
        crate::draft_store::with_state_dir(|dir| {
            let history = dir.join("history");
            std::fs::create_dir_all(&history).unwrap();
            let stale = history.join("old-workspace.json");
            let fresh = history.join("recent-workspace.json");
            std::fs::write(&stale, b"[]").unwrap();
            std::fs::write(&fresh, b"[]").unwrap();
            let old = std::time::SystemTime::now()
                - WORKSPACE_HISTORY_MAX_AGE
                - std::time::Duration::from_secs(60);
            let file = std::fs::OpenOptions::new()
                .write(true)
                .open(&stale)
                .unwrap();
            file.set_times(std::fs::FileTimes::new().set_modified(old))
                .unwrap();

            let workspace = dir.join("work");
            std::fs::create_dir_all(&workspace).unwrap();
            push(&workspace, "first prompt");

            assert!(!stale.exists(), "history of an unused workspace is pruned");
            assert!(fresh.exists(), "recent workspace history is kept");
            assert_eq!(load(&workspace), vec!["first prompt".to_string()]);
        });
    }

    /// Two workspaces must never share one history file.
    ///
    /// `.replace(['/', '\\', ':'], "_")` was not injective: `/tmp/project_a/b`
    /// and `/tmp/project/a_b` both became `_tmp_project_a_b`, so ↑ in one
    /// workspace recalled the other's commands.
    #[test]
    fn two_workspaces_never_share_a_history_key() {
        let pairs = [
            ("/tmp/project_a/b", "/tmp/project/a_b"),
            ("/tmp/a_b", "/tmp/a/b"),
            ("/w/x:y", "/w/x_y"),
            ("/w/_s", "/w//"),
            ("/w/_b", "/w/\\"),
            ("/w/_c", "/w/:"),
        ];
        for (left, right) in pairs {
            let l = history_key(Path::new(left));
            let r = history_key(Path::new(right));
            assert_ne!(
                l, r,
                "{left} and {right} must not share a history file (both {l})"
            );
        }
        // The same path still maps to the same key, and the key is a usable
        // file name on every platform (no separators left).
        let a = history_key(Path::new("/tmp/project_a/b"));
        assert_eq!(a, history_key(Path::new("/tmp/project_a/b")));
        assert!(
            !a.contains('/') && !a.contains('\\') && !a.contains(':'),
            "{a}"
        );
    }

    /// A workspace written by an older build keeps its history: the new key
    /// falls back to the legacy file, and the next save adopts the new name.
    #[test]
    fn an_older_history_file_is_still_read() {
        crate::draft_store::with_state_dir(|dir| {
            let workspace = dir.join("work_a");
            std::fs::create_dir_all(&workspace).unwrap();
            // What the old build wrote.
            let legacy = dir
                .join("history")
                .join(format!("{}.json", legacy_history_key(&workspace)));
            std::fs::create_dir_all(legacy.parent().unwrap()).unwrap();
            std::fs::write(&legacy, r#"["from the old build"]"#).unwrap();

            assert_eq!(
                load(&workspace),
                vec!["from the old build".to_string()],
                "an upgrade must not lose the existing history"
            );

            // Writing adopts the new key.
            push(&workspace, "a new prompt");
            assert!(history_path(&workspace).is_file());
            assert_eq!(
                load(&workspace),
                vec!["from the old build".to_string(), "a new prompt".to_string()]
            );
        });
    }

    /// The history file follows the configured state dir, like drafts.
    #[test]
    fn history_follows_the_configured_state_dir() {
        crate::draft_store::with_state_dir(|dir| {
            let workspace = dir.join("work");
            std::fs::create_dir_all(&workspace).unwrap();
            push(&workspace, "a prompt");
            assert!(
                history_path(&workspace).starts_with(dir.join("history")),
                "history must be written beside the config"
            );
            assert!(history_path(&workspace).is_file());
        });
    }
}
