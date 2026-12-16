//! Persist composer drafts across process restarts (session-scoped).
//!
//! Drafts live next to the config the process was started with (`--config`
//! moves them with it), not in the default home: a user who runs with
//! `--config /path/to/other.toml` does not expect their drafts to land in
//! `~/.kkagent`.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct DraftRecord {
    pub text: String,
    pub cursor: usize,
    pub updated_at_unix: u64,
}

/// Base directory for the client's own on-disk state (drafts, history).
///
/// Set by the binary from the config path it loaded. `None` (embedded use, or
/// a `TuiApp::new` that was never given a config path) keeps the historical
/// `default_config_dir()` behaviour.
static STATE_DIR: std::sync::RwLock<Option<PathBuf>> = std::sync::RwLock::new(None);

/// Point the client's own state at `dir`.
///
/// Called with the config file's directory, so `--config` keeps drafts and
/// history beside the config instead of in the default home.
pub fn set_state_dir(dir: PathBuf) {
    *STATE_DIR.write().unwrap_or_else(|e| e.into_inner()) = Some(dir);
}

/// The directory drafts and history live in.
///
/// A test may override it per thread: the process-wide value is shared by every
/// test in the binary, and a test that points it at a temp dir would otherwise
/// decide where another test's drafts go.
pub fn state_dir() -> PathBuf {
    #[cfg(test)]
    if let Some(dir) = TEST_STATE_DIR.with(|slot| slot.borrow().clone()) {
        return dir;
    }
    STATE_DIR
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
        .unwrap_or_else(kkagent_config::default_config_dir)
}

#[cfg(test)]
thread_local! {
    static TEST_STATE_DIR: std::cell::RefCell<Option<PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

fn drafts_dir() -> PathBuf {
    state_dir().join("drafts")
}

/// Drop draft files older than `max_age` (and any left over from sessions that
/// no longer exist). Drafts are convenience state: an unbounded pile of stale
/// files is not something the user asked for.
fn prune_old(dir: &std::path::Path, max_age: std::time::Duration) {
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
        if now.duration_since(modified).unwrap_or_default() > max_age {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// A draft nobody has touched for a week is not a draft anyone will resume.
const DRAFT_MAX_AGE: std::time::Duration = std::time::Duration::from_secs(7 * 24 * 60 * 60);

fn draft_path(session_id: &str) -> PathBuf {
    let safe: String = session_id
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .take(64)
        .collect();
    drafts_dir().join(format!("{safe}.json"))
}

pub fn save_draft(session_id: &str, text: &str, cursor: usize) -> std::io::Result<()> {
    let dir = drafts_dir();
    std::fs::create_dir_all(&dir)?;
    prune_old(&dir, DRAFT_MAX_AGE);
    let rec = DraftRecord {
        text: text.to_string(),
        cursor,
        updated_at_unix: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
    };
    let path = draft_path(session_id);
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(&rec).unwrap_or_default())?;
    std::fs::rename(tmp, path)?;
    Ok(())
}

pub fn load_draft(session_id: &str) -> Option<DraftRecord> {
    let path = draft_path(session_id);
    let bytes = std::fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

pub fn clear_draft(session_id: &str) {
    let _ = std::fs::remove_file(draft_path(session_id));
}

pub fn redact_sensitive_preview(text: &str) -> Option<String> {
    let lower = text.to_ascii_lowercase();
    let markers = [
        "api_key",
        "apikey",
        "secret",
        "private key",
        "begin rsa private",
        "begin openssh private",
        "password=",
        "authorization: bearer",
    ];
    if markers.iter().any(|m| lower.contains(m)) {
        Some("Possible secret detected in draft — review before send.".into())
    } else {
        None
    }
}

/// Run `f` with this thread's state directory pointed at a fresh temp dir,
/// then remove the temp dir.
///
/// The override is thread-local, so tests that move it cannot disturb the
/// drafts another test is saving. Other test modules that move the same
/// directory go through here.
#[cfg(test)]
pub(crate) fn with_state_dir<T>(f: impl FnOnce(&std::path::Path) -> T) -> T {
    let dir = std::env::temp_dir().join(format!("kk-state-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    TEST_STATE_DIR.with(|slot| *slot.borrow_mut() = Some(dir.clone()));
    let out = f(&dir);
    TEST_STATE_DIR.with(|slot| *slot.borrow_mut() = None);
    let _ = std::fs::remove_dir_all(&dir);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_draft() {
        let id = format!("test-{}", uuid::Uuid::new_v4());
        save_draft(&id, "hello", 2).unwrap();
        let loaded = load_draft(&id).unwrap();
        assert_eq!(loaded.text, "hello");
        assert_eq!(loaded.cursor, 2);
        clear_draft(&id);
        assert!(load_draft(&id).is_none());
    }

    #[test]
    fn detects_secretish() {
        assert!(redact_sensitive_preview("api_key=sk-abc").is_some());
        assert!(redact_sensitive_preview("hello world").is_none());
    }

    /// Drafts follow the config directory. `--config /other/kk.toml` used to
    /// keep writing them into `~/.kkagent` because the store asked for the
    /// default home instead of the config it was given.
    #[test]
    fn drafts_land_under_the_configured_state_dir() {
        with_state_dir(|dir| {
            assert_eq!(state_dir(), *dir);
            let id = format!("draft-{}", uuid::Uuid::new_v4());
            save_draft(&id, "hello", 1).unwrap();
            // `draft_path` sanitises the id, so assert via the store's own
            // path rather than guessing the file name.
            assert!(
                draft_path(&id).is_file(),
                "the draft must be written beside the config, not in the default home"
            );
            assert_eq!(
                draft_path(&id).parent().and_then(|p| p.parent()),
                Some(dir),
                "the draft lives under the configured state dir"
            );
            clear_draft(&id);
        });
    }

    /// Stale drafts are pruned: a week-old file is not a draft anyone resumes,
    /// and the directory would otherwise grow without bound.
    #[test]
    fn saving_prunes_drafts_past_their_expiry() {
        with_state_dir(|dir| {
            let drafts = dir.join("drafts");
            std::fs::create_dir_all(&drafts).unwrap();
            let stale = drafts.join("stale.json");
            let fresh = drafts.join("fresh.json");
            std::fs::write(&stale, b"{}").unwrap();
            std::fs::write(&fresh, b"{}").unwrap();
            // Backdate the stale file beyond the expiry window.
            let old =
                std::time::SystemTime::now() - DRAFT_MAX_AGE - std::time::Duration::from_secs(60);
            filetime_set(&stale, old);

            let id = format!("draft-{}", uuid::Uuid::new_v4());
            save_draft(&id, "hello", 0).unwrap();

            assert!(!stale.exists(), "a draft past its expiry is pruned");
            assert!(fresh.exists(), "a recent draft is kept");
            assert!(draft_path(&id).is_file());
            clear_draft(&id);
        });
    }

    /// Set a file's mtime without a platform-specific crate.
    fn filetime_set(path: &std::path::Path, when: std::time::SystemTime) {
        // `File::set_times` is stable; write the handle's mtime directly.
        let file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
        file.set_times(std::fs::FileTimes::new().set_modified(when))
            .unwrap();
    }
}
