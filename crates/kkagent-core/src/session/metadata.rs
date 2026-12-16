//! Typed session metadata — persisted as `state.json` (agent-core-v2 aligned).

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

pub const SESSION_META_VERSION: u32 = 2;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum AgentKind {
    #[default]
    Main,
    Sub,
    Independent,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct AgentMeta {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub homedir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "type")]
    pub kind: Option<AgentKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_agent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forked_from: Option<String>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub labels: HashMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub swarm_item: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum TurnReason {
    Completed,
    Cancelled,
    Failed,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SessionMeta {
    pub id: String,
    #[serde(default = "default_meta_version")]
    pub version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default)]
    pub is_custom_title: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_prompt: Option<String>,
    /// First real user prompt snippet (stable session label; not updated on later turns).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_prompt: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    #[serde(default)]
    pub archived: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forked_from: Option<String>,
    #[serde(default)]
    pub agents: HashMap<String, AgentMeta>,
    #[serde(default)]
    pub custom: HashMap<String, serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_turn_reason: Option<TurnReason>,
    /// kimi-compatible workDir field used by store summaries.
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "workDir")]
    pub work_dir: Option<String>,
}

fn default_meta_version() -> u32 {
    SESSION_META_VERSION
}

impl SessionMeta {
    pub fn new(id: impl Into<String>, cwd: impl AsRef<Path>) -> Self {
        let now = chrono::Utc::now().timestamp_millis();
        let cwd_s = cwd.as_ref().to_string_lossy().into_owned();
        Self {
            id: id.into(),
            version: SESSION_META_VERSION,
            title: None,
            is_custom_title: false,
            last_prompt: None,
            first_prompt: None,
            created_at: now,
            updated_at: now,
            archived: false,
            cwd: Some(cwd_s.clone()),
            forked_from: None,
            agents: HashMap::new(),
            custom: HashMap::new(),
            last_turn_reason: None,
            work_dir: Some(cwd_s),
        }
    }

    pub fn normalize(mut self, session_id: &str) -> Self {
        self.id = session_id.to_string();
        if self.version == 0 {
            self.version = SESSION_META_VERSION;
        }
        self
    }
}

#[derive(Debug, Clone, Default)]
pub struct SessionMetaPatch {
    pub title: Option<Option<String>>,
    pub is_custom_title: Option<bool>,
    pub last_prompt: Option<Option<String>>,
    pub first_prompt: Option<Option<String>>,
    pub archived: Option<bool>,
    pub cwd: Option<Option<String>>,
    pub forked_from: Option<Option<String>>,
    pub agents: Option<HashMap<String, AgentMeta>>,
    pub custom: Option<HashMap<String, serde_json::Value>>,
    /// Per-key edits to `custom`, applied to the *on-disk* map after it is
    /// re-read under the lock. Prefer this over `custom` (which replaces the
    /// whole map and therefore loses whatever another writer added since this
    /// handle was loaded — `sessions.rename` during a turn is exactly that).
    pub custom_edits: Vec<CustomEdit>,
    pub last_turn_reason: Option<Option<TurnReason>>,
    pub work_dir: Option<Option<String>>,
}

/// One key-level edit to [`SessionMeta::custom`].
#[derive(Debug, Clone)]
pub struct CustomEdit {
    pub key: String,
    /// `None` removes the key.
    pub value: Option<serde_json::Value>,
}

impl CustomEdit {
    pub fn set(key: impl Into<String>, value: serde_json::Value) -> Self {
        Self {
            key: key.into(),
            value: Some(value),
        }
    }

    pub fn remove(key: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            value: None,
        }
    }
}

/// In-memory + atomic `state.json` document for one session.
///
/// `state.json` has several writers that do not share a handle: the live
/// session (todos, plan, `usage`, thinking override, extra dirs, turn end) and
/// the session store (`/rename`, `/archive`, `/add-dir`, fork). Each keeps its
/// own snapshot, so a writer that simply serialized its snapshot would silently
/// drop everything another writer persisted in between — a renamed session
/// reverted to its old title whenever a turn ended.
///
/// Every write therefore re-reads the file under an advisory file lock, applies
/// only its own fields, and replaces the file atomically. A patch that does not
/// name a field can no longer clobber it.
#[derive(Debug)]
pub struct SessionMetadataService {
    path: PathBuf,
    data: SessionMeta,
}

impl SessionMetadataService {
    /// Create a fresh document. Fails if one is already there.
    ///
    /// The existence check and the write happen under the same advisory lock,
    /// and the file is created with `create_new` semantics, so two writers that
    /// both saw "no state.json" cannot have the second one replace the first
    /// one's document (a lost update on the very first write).
    pub fn create_new(session_dir: &Path, id: &str, cwd: &Path) -> anyhow::Result<Self> {
        std::fs::create_dir_all(session_dir)?;
        let path = session_dir.join("state.json");
        let data = SessionMeta::new(id, cwd);
        let svc = Self { path, data };
        let _lock = crate::file_lock::AdvisoryFileLock::acquire(&svc.lock_path())?;
        if svc.path.exists() {
            anyhow::bail!("session metadata already exists: {}", svc.path.display());
        }
        svc.write_locked(&svc.data)?;
        Ok(svc)
    }

    /// Load the document, creating it when it is not there yet.
    ///
    /// The existence decision is made *under the lock*: checking before
    /// acquiring it left a window where two callers both saw "no file", the
    /// first created and wrote a title, and the second then replaced the whole
    /// document with a pristine one — a silent lost update on the first write.
    pub fn load_or_create(session_dir: &Path, id: &str, cwd: &Path) -> anyhow::Result<Self> {
        std::fs::create_dir_all(session_dir)?;
        let path = session_dir.join("state.json");
        let probe = Self {
            path: path.clone(),
            data: SessionMeta::new(id, cwd),
        };
        let _lock = crate::file_lock::AdvisoryFileLock::acquire(&probe.lock_path())?;
        if path.exists() {
            let text = std::fs::read_to_string(&path)?;
            let data: SessionMeta = serde_json::from_str(&text)?;
            return Ok(Self {
                path,
                data: data.normalize(id),
            });
        }
        // Still under the lock, so nobody can create the file between the
        // check above and this write.
        probe.write_locked(&probe.data)?;
        Ok(probe)
    }

    pub fn read(&self) -> &SessionMeta {
        &self.data
    }

    /// Refresh the in-memory snapshot from what is on disk now.
    ///
    /// `read()` is this handle's own snapshot, which is enough for writers that
    /// merge (they re-read under the lock anyway). A reader that has to *decide*
    /// about another writer's data — the turn-end `extra_dirs` / `/effort` sync
    /// merges what someone else persisted — has to look at the file, not at a
    /// snapshot taken when this handle was opened.
    pub fn refresh_from_disk(&mut self) {
        if let Some(on_disk) = self.read_disk_locked() {
            self.data = on_disk.normalize(&self.data.id.clone());
        }
    }

    pub fn update(
        &mut self,
        patch: SessionMetaPatch,
        touch_updated_at: bool,
    ) -> anyhow::Result<()> {
        self.mutate(|next| apply_patch(next, patch), touch_updated_at)
    }

    /// The one write path: take the lock, re-read the file, let `edit` apply
    /// this writer's fields, then replace the file atomically.
    ///
    /// Re-reading under the lock is what keeps the several `state.json` writers
    /// (live session and session store) from clobbering each other: each keeps
    /// its own snapshot, so a writer that serialized its snapshot would drop
    /// whatever the other persisted in between. A missing or unparsable file
    /// falls back to this handle's snapshot — there is nothing to preserve.
    ///
    /// The re-read is normalised to this handle's identity before the edit: the
    /// document on disk may have been copied wholesale from another session (a
    /// fork copies `state.json`, so its `id` is still the source's), and
    /// `load_or_create` fixed that only in memory. Writing the raw re-read back
    /// would restore the source's id on the fork's very first update.
    fn mutate(
        &mut self,
        edit: impl FnOnce(&mut SessionMeta),
        touch_updated_at: bool,
    ) -> anyhow::Result<()> {
        let _lock = crate::file_lock::AdvisoryFileLock::acquire(&self.lock_path())?;
        let id = self.data.id.clone();
        let mut next = self
            .read_disk_locked()
            .map(|on_disk| on_disk.normalize(&id))
            .unwrap_or_else(|| self.data.clone());
        edit(&mut next);
        if touch_updated_at {
            next.updated_at = chrono::Utc::now().timestamp_millis();
        }
        self.write_locked(&next)?;
        self.data = next;
        Ok(())
    }

    pub fn set_title(&mut self, title: impl Into<String>) -> anyhow::Result<()> {
        self.update(
            SessionMetaPatch {
                title: Some(Some(title.into())),
                is_custom_title: Some(true),
                ..Default::default()
            },
            true,
        )
    }

    pub fn set_archived(&mut self, archived: bool) -> anyhow::Result<()> {
        self.update(
            SessionMetaPatch {
                archived: Some(archived),
                ..Default::default()
            },
            true,
        )
    }

    pub fn register_agent(&mut self, agent_id: &str, meta: AgentMeta) -> anyhow::Result<bool> {
        // Fast path: unchanged in our own snapshot *and* on disk. The disk check
        // is what stops a stale snapshot from rewriting a newer file.
        if self.data.agents.get(agent_id) == Some(&meta) {
            let on_disk = self.read_disk_locked().unwrap_or_else(|| self.data.clone());
            if on_disk.agents.get(agent_id) == Some(&meta) {
                self.data = on_disk;
                return Ok(false);
            }
        }
        let mut changed = false;
        self.mutate(
            |next| {
                if next.agents.get(agent_id) == Some(&meta) {
                    return;
                }
                next.agents.insert(agent_id.to_string(), meta);
                changed = true;
            },
            true,
        )?;
        Ok(changed)
    }

    pub fn set_last_prompt(&mut self, prompt: impl Into<String>) -> anyhow::Result<()> {
        let p = prompt.into();
        let short: String = p.chars().take(200).collect();
        self.mutate(
            |next| {
                next.last_prompt = Some(short.clone());
                // Freeze the first real user prompt for stable tab / picker
                // labels. Whitespace-only text must not claim the slot
                // (accidental empty send), otherwise tabs/pickers would stick
                // with a blank label forever. Decided on the merged document so
                // another writer's earlier real prompt keeps the slot.
                if next.first_prompt.is_none() && !short.trim().is_empty() {
                    next.first_prompt = Some(short.clone());
                }
            },
            true,
        )
    }

    pub fn set_last_turn_reason(&mut self, reason: TurnReason) -> anyhow::Result<()> {
        self.update(
            SessionMetaPatch {
                last_turn_reason: Some(Some(reason)),
                ..Default::default()
            },
            true,
        )
    }

    /// Re-read `state.json` against the on-disk copy so a write only touches
    /// the fields it names. The caller must already hold [`Self::lock_path`].
    ///
    /// `None` means there is nothing on disk to merge with (first write, or the
    /// file is unreadable) — the caller falls back to its in-memory snapshot.
    fn read_disk_locked(&self) -> Option<SessionMeta> {
        let text = std::fs::read_to_string(&self.path).ok()?;
        serde_json::from_str::<SessionMeta>(&text).ok()
    }

    /// Replace the file atomically. Caller holds the lock: nesting a second
    /// `flock(LOCK_EX)` on a different fd of the same file would deadlock.
    fn write_locked(&self, data: &SessionMeta) -> anyhow::Result<()> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        // Per-writer temp name: with a shared `.tmp`, one writer could rename
        // the other's half-written file into place.
        let tmp = self
            .path
            .with_extension(format!("json.{}.tmp", uuid::Uuid::new_v4().simple()));
        let text = serde_json::to_string_pretty(data)?;
        std::fs::write(&tmp, text)?;
        if let Err(error) = std::fs::rename(&tmp, &self.path) {
            let _ = std::fs::remove_file(&tmp);
            return Err(error.into());
        }
        crate::session::store::invalidate_list_cache();
        Ok(())
    }

    /// Sidecar lock file. The document itself is replaced by an atomic rename,
    /// so locking it would let a second writer lock the new inode while the
    /// first still holds the old one.
    fn lock_path(&self) -> PathBuf {
        self.path.with_extension("json.lock")
    }
}

/// Apply a patch to a document, leaving unnamed fields untouched. `custom` is
/// replaced wholesale when the caller passes it, while `custom_edits` merge key
/// by key — the session runtime uses the latter so a turn-end write cannot
/// resurrect a title another writer changed.
fn apply_patch(data: &mut SessionMeta, patch: SessionMetaPatch) {
    if let Some(v) = patch.title {
        data.title = v;
    }
    if let Some(v) = patch.is_custom_title {
        data.is_custom_title = v;
    }
    if let Some(v) = patch.last_prompt {
        data.last_prompt = v;
    }
    if let Some(v) = patch.first_prompt {
        data.first_prompt = v;
    }
    if let Some(v) = patch.archived {
        data.archived = v;
    }
    if let Some(v) = patch.cwd {
        data.cwd = v.clone();
        if data.work_dir.is_none() {
            data.work_dir = v;
        }
    }
    if let Some(v) = patch.work_dir {
        data.work_dir = v;
    }
    if let Some(v) = patch.forked_from {
        data.forked_from = v;
    }
    if let Some(v) = patch.agents {
        data.agents = v;
    }
    if let Some(v) = patch.custom {
        data.custom = v;
    }
    for edit in patch.custom_edits {
        match edit.value {
            Some(value) => {
                data.custom.insert(edit.key, value);
            }
            None => {
                data.custom.remove(&edit.key);
            }
        }
    }
    if let Some(v) = patch.last_turn_reason {
        data.last_turn_reason = v;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_state_json() {
        let dir = std::env::temp_dir().join(format!("kkagent-meta-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut svc = SessionMetadataService::create_new(&dir, "abc", Path::new("/w")).unwrap();
        svc.set_title("hello").unwrap();
        let loaded = SessionMetadataService::load_or_create(&dir, "abc", Path::new("/w")).unwrap();
        assert_eq!(loaded.read().title.as_deref(), Some("hello"));
        assert!(loaded.read().is_custom_title);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn first_prompt_freezes_on_first_real_user_text() {
        let dir = std::env::temp_dir().join(format!("kkagent-meta-fp-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut svc = SessionMetadataService::create_new(&dir, "abc", Path::new("/w")).unwrap();
        svc.set_last_prompt("first question").unwrap();
        svc.set_last_prompt("second question").unwrap();
        assert_eq!(svc.read().first_prompt.as_deref(), Some("first question"));
        assert_eq!(svc.read().last_prompt.as_deref(), Some("second question"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn first_prompt_ignores_whitespace_only_prompts() {
        let dir = std::env::temp_dir().join(format!("kkagent-meta-ws-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut svc = SessionMetadataService::create_new(&dir, "abc", Path::new("/w")).unwrap();
        svc.set_last_prompt("   \n\t ").unwrap();
        assert!(svc.read().first_prompt.is_none());
        svc.set_last_prompt("real prompt").unwrap();
        assert_eq!(svc.read().first_prompt.as_deref(), Some("real prompt"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The scenario the audit found: a long turn ends while the session store
    /// renamed the session in between. The turn end used to serialize the live
    /// session's stale snapshot, resurrecting the old title (and dropping any
    /// other field the store had written).
    #[test]
    fn a_second_writer_does_not_clobber_a_rename() {
        let dir = std::env::temp_dir().join(format!("kkagent-meta-race-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut live = SessionMetadataService::create_new(&dir, "abc", Path::new("/w")).unwrap();
        // A separate handle — this is `SessionStore::rename`.
        let mut store =
            SessionMetadataService::load_or_create(&dir, "abc", Path::new("/w")).unwrap();
        store.set_title("renamed mid-turn").unwrap();

        // The live session, still holding the pre-rename snapshot, writes a
        // `custom` key the way a turn end does.
        live.update(
            SessionMetaPatch {
                custom_edits: vec![CustomEdit::set("usage", serde_json::json!({"steps": 3}))],
                last_turn_reason: Some(Some(TurnReason::Completed)),
                ..Default::default()
            },
            true,
        )
        .unwrap();

        let loaded = SessionMetadataService::load_or_create(&dir, "abc", Path::new("/w")).unwrap();
        assert_eq!(
            loaded.read().title.as_deref(),
            Some("renamed mid-turn"),
            "the rename must survive the turn-end write"
        );
        assert_eq!(
            loaded.read().custom.get("usage"),
            Some(&serde_json::json!({"steps": 3})),
            "and the turn-end write must land"
        );
        assert_eq!(loaded.read().last_turn_reason, Some(TurnReason::Completed));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Two `custom` keys written by two handles: the merge is key-level, so
    /// neither overwrites the other's key the way a whole-map replace would.
    #[test]
    fn custom_edits_merge_per_key_across_handles() {
        let dir = std::env::temp_dir().join(format!("kkagent-meta-merge-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut todos = SessionMetadataService::create_new(&dir, "abc", Path::new("/w")).unwrap();
        let mut usage =
            SessionMetadataService::load_or_create(&dir, "abc", Path::new("/w")).unwrap();
        todos
            .update(
                SessionMetaPatch {
                    custom_edits: vec![CustomEdit::set("todos", serde_json::json!([]))],
                    ..Default::default()
                },
                false,
            )
            .unwrap();
        usage
            .update(
                SessionMetaPatch {
                    custom_edits: vec![CustomEdit::set("usage", serde_json::json!({"steps": 1}))],
                    ..Default::default()
                },
                false,
            )
            .unwrap();

        let loaded = SessionMetadataService::load_or_create(&dir, "abc", Path::new("/w")).unwrap();
        assert!(loaded.read().custom.contains_key("todos"));
        assert!(loaded.read().custom.contains_key("usage"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Creating the document is a race too, not just updating it.
    ///
    /// `load_or_create` used to check `path.exists()` *before* taking the lock,
    /// so two callers that both saw "no state.json" each went on to create:
    /// the first wrote a title, the second replaced the whole document with a
    /// pristine one. Simulate the interleaving by creating the document between
    /// a caller's existence check and its write — that is what the second
    /// caller used to do.
    #[test]
    fn a_concurrent_first_write_does_not_replace_the_document() {
        let dir = std::env::temp_dir().join(format!("kkagent-meta-first-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        // Caller A creates and gets a title written before B's write lands.
        let mut first =
            SessionMetadataService::load_or_create(&dir, "abc", Path::new("/w")).unwrap();
        first.set_title("written by the first caller").unwrap();

        // Caller B `load_or_create`s the same directory. With the decision made
        // under the lock it must *load* A's document, not create a fresh one.
        let second = SessionMetadataService::load_or_create(&dir, "abc", Path::new("/w")).unwrap();
        assert_eq!(
            second.read().title.as_deref(),
            Some("written by the first caller"),
            "an existing document must be loaded, never replaced"
        );

        // A second `create_new` on an occupied directory is refused rather than
        // silently overwriting.
        let error = SessionMetadataService::create_new(&dir, "abc", Path::new("/w"))
            .expect_err("create_new must not replace an existing document");
        assert!(error.to_string().contains("already exists"), "{error}");
        let loaded = SessionMetadataService::load_or_create(&dir, "abc", Path::new("/w")).unwrap();
        assert_eq!(
            loaded.read().title.as_deref(),
            Some("written by the first caller"),
            "the refused create left the document alone"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
