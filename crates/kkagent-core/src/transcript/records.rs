//! Plain record types shared by every transcript / session store backend.
//!
//! No database types in here: the SQLite implementation (`db`, cargo feature
//! `sqlite`), the in-memory store and a host-provided store all speak these.

#[derive(Debug, Clone)]
pub struct SessionRecord {
    pub session_id: String,
    pub title: Option<String>,
    pub model: String,
    /// `NULL` inherits global config, `""` disables fallback, otherwise an alias.
    pub fallback_model: Option<String>,
    pub working_dir: String,
    pub created_at: String,
    pub updated_at: String,
    pub message_count: u32,
    pub is_archived: bool,
    /// Points to an archived fork created before compaction. The archived
    /// session retains the full pre-compaction transcript so undo/fork can
    /// transparently reach earlier turns.
    pub parent_session_id: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct MessageRecord {
    pub id: i64,
    pub session_id: String,
    pub role: String,
    pub content_json: String,
    pub token_count: Option<u32>,
    pub created_at: String,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct SearchHit {
    pub session_id: String,
    pub role: String,
    pub preview: String,
    pub created_at: String,
    pub title: String,
    pub tool_name: String,
}

#[derive(Debug, Default, Clone)]
pub struct IntegrityReport {
    pub ok_sessions: Vec<String>,
    pub bad_sessions: Vec<String>,
    pub ok_messages: u64,
    pub isolated_messages: Vec<IsolatedMessage>,
    pub repaired: usize,
}

#[derive(Debug, Clone)]
pub struct IsolatedMessage {
    pub id: i64,
    pub session_id: String,
    pub reason: String,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct ToolResultRecord {
    pub id: String,
    pub session_id: String,
    pub turn_id: Option<String>,
    pub tool_call_id: String,
    pub tool_name: String,
    pub file_path: String,
    pub output_size_chars: usize,
    pub output_size_bytes: usize,
    /// Unix timestamp (seconds).
    pub created_at: i64,
}
