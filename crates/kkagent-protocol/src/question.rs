use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuestionResponse {
    pub question_id: String,
    /// Selected option ids (supports multi-select).
    #[serde(default)]
    pub selected_option_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub free_text: Option<String>,
    /// True when the user dismissed / interrupted the question.
    #[serde(default)]
    pub cancelled: bool,
}

impl QuestionResponse {
    /// The `question.respond` RPC params for this answer.
    ///
    /// One definition so every client sends the same shape — the TUI used to
    /// hand-build the JSON, which would silently drift from the struct's
    /// serde representation.
    pub fn rpc_params(&self, session_id: &str) -> serde_json::Value {
        let mut params = serde_json::to_value(self).unwrap_or_else(|_| serde_json::json!({}));
        if let Some(obj) = params.as_object_mut() {
            obj.insert("session_id".into(), serde_json::json!(session_id));
        }
        params
    }
}
