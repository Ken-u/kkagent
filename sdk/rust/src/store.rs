use std::collections::HashMap;
use std::sync::Mutex;

use async_trait::async_trait;
use chrono::Utc;
use kkagent_host::{
    store_method, StoreEvent, StoreMessage, StoreNewMessage, StoreSession, StoreSessionPatch,
    StoreToolResult, ERROR_SESSION_EXISTS, ERROR_SESSION_NOT_FOUND,
};
use serde_json::{json, Value};

use crate::client::AcpRpcError;

/// Host-side storage trait serving `_kkagent/store/*` requests.
#[async_trait]
pub trait HostStore: Send + Sync {
    async fn create_session(
        &self,
        session_id: &str,
        model: &str,
        working_dir: &str,
    ) -> Result<(), AcpRpcError>;
    async fn get_session(&self, session_id: &str) -> Result<Option<StoreSession>, AcpRpcError>;
    async fn list_sessions(&self, limit: usize) -> Result<Vec<StoreSession>, AcpRpcError>;
    async fn update_session(
        &self,
        session_id: &str,
        patch: &StoreSessionPatch,
    ) -> Result<(), AcpRpcError>;
    async fn delete_session(&self, session_id: &str) -> Result<(), AcpRpcError>;
    async fn fork_session(
        &self,
        source_session_id: &str,
        session_id: &str,
        message_limit: Option<usize>,
    ) -> Result<(), AcpRpcError>;
    async fn append_messages(
        &self,
        session_id: &str,
        messages: &[StoreNewMessage],
    ) -> Result<(), AcpRpcError>;
    async fn replace_messages(
        &self,
        session_id: &str,
        messages: &[StoreNewMessage],
        summary: Option<&str>,
    ) -> Result<(), AcpRpcError>;
    async fn load_messages(&self, session_id: &str) -> Result<Vec<StoreMessage>, AcpRpcError>;
    async fn record_tool_result(&self, record: &StoreToolResult) -> Result<(), AcpRpcError>;
    async fn append_event(&self, session_id: &str, event: Value) -> Result<u64, AcpRpcError>;
    async fn events_since(
        &self,
        session_id: &str,
        after_seq: u64,
        limit: usize,
    ) -> Result<Vec<StoreEvent>, AcpRpcError>;
    async fn latest_event_seq(&self, session_id: &str) -> Result<u64, AcpRpcError>;
}

#[derive(Default)]
struct MemoryInner {
    sessions: HashMap<String, StoreSession>,
    messages: HashMap<String, Vec<StoreMessage>>,
    tool_results: HashMap<String, Vec<StoreToolResult>>,
    events: HashMap<String, Vec<StoreEvent>>,
    next_msg_id: i64,
    next_event_seq: u64,
}

/// Concurrency-safe in-memory [`HostStore`] reference implementation.
#[derive(Default)]
pub struct MemoryHostStore {
    inner: Mutex<MemoryInner>,
}

impl MemoryHostStore {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(MemoryInner {
                next_msg_id: 1,
                next_event_seq: 1,
                ..Default::default()
            }),
        }
    }
}

fn not_found(session_id: &str) -> AcpRpcError {
    AcpRpcError::new(
        ERROR_SESSION_NOT_FOUND,
        format!("session not found: {session_id}"),
    )
}

fn already_exists(session_id: &str) -> AcpRpcError {
    AcpRpcError::new(
        ERROR_SESSION_EXISTS,
        format!("session already exists: {session_id}"),
    )
}

#[async_trait]
impl HostStore for MemoryHostStore {
    async fn create_session(
        &self,
        session_id: &str,
        model: &str,
        working_dir: &str,
    ) -> Result<(), AcpRpcError> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.sessions.contains_key(session_id) {
            return Err(already_exists(session_id));
        }
        let now = Utc::now().to_rfc3339();
        inner.sessions.insert(
            session_id.to_string(),
            StoreSession {
                session_id: session_id.to_string(),
                title: None,
                model: model.to_string(),
                fallback_model: None,
                working_dir: working_dir.to_string(),
                created_at: now.clone(),
                updated_at: now,
                message_count: 0,
                is_archived: false,
                parent_session_id: None,
            },
        );
        inner.messages.insert(session_id.to_string(), Vec::new());
        inner
            .tool_results
            .insert(session_id.to_string(), Vec::new());
        Ok(())
    }

    async fn get_session(&self, session_id: &str) -> Result<Option<StoreSession>, AcpRpcError> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Ok(inner.sessions.get(session_id).cloned())
    }

    async fn list_sessions(&self, limit: usize) -> Result<Vec<StoreSession>, AcpRpcError> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut list: Vec<StoreSession> = inner
            .sessions
            .values()
            .filter(|s| !s.is_archived)
            .cloned()
            .collect();
        list.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
        list.truncate(limit);
        Ok(list)
    }

    async fn update_session(
        &self,
        session_id: &str,
        patch: &StoreSessionPatch,
    ) -> Result<(), AcpRpcError> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let sess = inner
            .sessions
            .get_mut(session_id)
            .ok_or_else(|| not_found(session_id))?;
        if let Some(title) = &patch.title {
            sess.title = Some(title.clone());
        }
        if let Some(model) = &patch.model {
            sess.model = model.clone();
        }
        if let Some(fallback) = &patch.fallback_model {
            sess.fallback_model = fallback.clone();
        }
        if let Some(archived) = patch.archived {
            sess.is_archived = archived;
        }
        if let Some(parent) = &patch.parent_session_id {
            sess.parent_session_id = Some(parent.clone());
        }
        sess.updated_at = Utc::now().to_rfc3339();
        Ok(())
    }

    async fn delete_session(&self, session_id: &str) -> Result<(), AcpRpcError> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.sessions.remove(session_id).is_none() {
            return Err(not_found(session_id));
        }
        inner.messages.remove(session_id);
        inner.tool_results.remove(session_id);
        Ok(())
    }

    async fn fork_session(
        &self,
        source_session_id: &str,
        session_id: &str,
        message_limit: Option<usize>,
    ) -> Result<(), AcpRpcError> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let src = inner
            .sessions
            .get(source_session_id)
            .cloned()
            .ok_or_else(|| not_found(source_session_id))?;
        if inner.sessions.contains_key(session_id) {
            return Err(already_exists(session_id));
        }
        let src_msgs = inner
            .messages
            .get(source_session_id)
            .cloned()
            .unwrap_or_default();
        let take = message_limit.unwrap_or(src_msgs.len()).min(src_msgs.len());
        let mut copied = Vec::with_capacity(take);
        for mut msg in src_msgs.into_iter().take(take) {
            msg.id = inner.next_msg_id;
            inner.next_msg_id += 1;
            copied.push(msg);
        }
        let now = Utc::now().to_rfc3339();
        inner.sessions.insert(
            session_id.to_string(),
            StoreSession {
                session_id: session_id.to_string(),
                title: src.title,
                model: src.model,
                fallback_model: src.fallback_model,
                working_dir: src.working_dir,
                created_at: now.clone(),
                updated_at: now,
                message_count: copied.len() as u32,
                is_archived: false,
                parent_session_id: Some(source_session_id.to_string()),
            },
        );
        inner.messages.insert(session_id.to_string(), copied);
        inner
            .tool_results
            .insert(session_id.to_string(), Vec::new());
        Ok(())
    }

    async fn append_messages(
        &self,
        session_id: &str,
        messages: &[StoreNewMessage],
    ) -> Result<(), AcpRpcError> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !inner.sessions.contains_key(session_id) {
            return Err(not_found(session_id));
        }
        let now = Utc::now().to_rfc3339();
        let mut appended = Vec::with_capacity(messages.len());
        for m in messages {
            let id = inner.next_msg_id;
            inner.next_msg_id += 1;
            appended.push(StoreMessage {
                id,
                role: m.role.clone(),
                content_json: m.content_json.clone(),
                token_count: None,
                created_at: now.clone(),
            });
        }
        let count = {
            let bucket = inner.messages.entry(session_id.to_string()).or_default();
            bucket.extend(appended);
            bucket.len() as u32
        };
        if let Some(sess) = inner.sessions.get_mut(session_id) {
            sess.message_count = count;
            sess.updated_at = now;
        }
        Ok(())
    }

    async fn replace_messages(
        &self,
        session_id: &str,
        messages: &[StoreNewMessage],
        _summary: Option<&str>,
    ) -> Result<(), AcpRpcError> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !inner.sessions.contains_key(session_id) {
            return Err(not_found(session_id));
        }
        let now = Utc::now().to_rfc3339();
        let mut replaced = Vec::with_capacity(messages.len());
        for m in messages {
            let id = inner.next_msg_id;
            inner.next_msg_id += 1;
            replaced.push(StoreMessage {
                id,
                role: m.role.clone(),
                content_json: m.content_json.clone(),
                token_count: None,
                created_at: now.clone(),
            });
        }
        let count = replaced.len() as u32;
        inner.messages.insert(session_id.to_string(), replaced);
        if let Some(sess) = inner.sessions.get_mut(session_id) {
            sess.message_count = count;
            sess.updated_at = now;
        }
        Ok(())
    }

    async fn load_messages(&self, session_id: &str) -> Result<Vec<StoreMessage>, AcpRpcError> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !inner.sessions.contains_key(session_id) {
            return Err(not_found(session_id));
        }
        Ok(inner.messages.get(session_id).cloned().unwrap_or_default())
    }

    async fn record_tool_result(&self, record: &StoreToolResult) -> Result<(), AcpRpcError> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !inner.sessions.contains_key(&record.session_id) {
            return Err(not_found(&record.session_id));
        }
        inner
            .tool_results
            .entry(record.session_id.clone())
            .or_default()
            .push(record.clone());
        Ok(())
    }

    async fn append_event(&self, session_id: &str, event: Value) -> Result<u64, AcpRpcError> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let seq = inner.next_event_seq;
        inner.next_event_seq += 1;
        inner
            .events
            .entry(session_id.to_string())
            .or_default()
            .push(StoreEvent { seq, event });
        Ok(seq)
    }

    async fn events_since(
        &self,
        session_id: &str,
        after_seq: u64,
        limit: usize,
    ) -> Result<Vec<StoreEvent>, AcpRpcError> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Ok(inner
            .events
            .get(session_id)
            .map(|evs| {
                evs.iter()
                    .filter(|e| e.seq > after_seq)
                    .take(limit)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default())
    }

    async fn latest_event_seq(&self, session_id: &str) -> Result<u64, AcpRpcError> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Ok(inner
            .events
            .get(session_id)
            .and_then(|evs| evs.last())
            .map(|e| e.seq)
            .unwrap_or(0))
    }
}

fn req_str<'a>(params: &'a Value, key: &str) -> Result<&'a str, AcpRpcError> {
    params
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| AcpRpcError::new(-32602, format!("`{key}` must be a string")))
}

/// Dispatch one `_kkagent/store/*` JSON-RPC request to a [`HostStore`].
pub async fn dispatch_store_request(
    store: &dyn HostStore,
    method: &str,
    params: &Value,
) -> Result<Value, AcpRpcError> {
    match method {
        store_method::SESSION_CREATE => {
            store
                .create_session(
                    req_str(params, "sessionId")?,
                    req_str(params, "model")?,
                    req_str(params, "workingDir")?,
                )
                .await?;
            Ok(json!({}))
        }
        store_method::SESSION_GET => {
            let sess = store.get_session(req_str(params, "sessionId")?).await?;
            Ok(json!({ "session": sess }))
        }
        store_method::SESSION_LIST => {
            let limit = params.get("limit").and_then(Value::as_u64).unwrap_or(100) as usize;
            let list = store.list_sessions(limit).await?;
            Ok(json!({ "sessions": list }))
        }
        store_method::SESSION_UPDATE => {
            let patch: StoreSessionPatch =
                serde_json::from_value(params.get("patch").cloned().unwrap_or(Value::Null))
                    .map_err(|e| AcpRpcError::new(-32602, format!("`patch`: {e}")))?;
            store
                .update_session(req_str(params, "sessionId")?, &patch)
                .await?;
            Ok(json!({}))
        }
        store_method::SESSION_DELETE => {
            store.delete_session(req_str(params, "sessionId")?).await?;
            Ok(json!({}))
        }
        store_method::SESSION_FORK => {
            let limit = params
                .get("messageLimit")
                .and_then(Value::as_u64)
                .map(|n| n as usize);
            store
                .fork_session(
                    req_str(params, "sourceSessionId")?,
                    req_str(params, "sessionId")?,
                    limit,
                )
                .await?;
            Ok(json!({}))
        }
        store_method::MESSAGES_APPEND => {
            let msgs: Vec<StoreNewMessage> =
                serde_json::from_value(params.get("messages").cloned().unwrap_or(Value::Null))
                    .map_err(|e| AcpRpcError::new(-32602, format!("`messages`: {e}")))?;
            store
                .append_messages(req_str(params, "sessionId")?, &msgs)
                .await?;
            Ok(json!({}))
        }
        store_method::MESSAGES_REPLACE => {
            let msgs: Vec<StoreNewMessage> =
                serde_json::from_value(params.get("messages").cloned().unwrap_or(Value::Null))
                    .map_err(|e| AcpRpcError::new(-32602, format!("`messages`: {e}")))?;
            let summary = params.get("summary").and_then(Value::as_str);
            store
                .replace_messages(req_str(params, "sessionId")?, &msgs, summary)
                .await?;
            Ok(json!({}))
        }
        store_method::MESSAGES_LOAD => {
            let msgs = store.load_messages(req_str(params, "sessionId")?).await?;
            Ok(json!({ "messages": msgs }))
        }
        store_method::TOOL_RESULT_RECORD => {
            let record: StoreToolResult =
                serde_json::from_value(params.get("record").cloned().unwrap_or(Value::Null))
                    .map_err(|e| AcpRpcError::new(-32602, format!("`record`: {e}")))?;
            store.record_tool_result(&record).await?;
            Ok(json!({}))
        }
        store_method::EVENTS_APPEND => {
            let seq = store
                .append_event(
                    req_str(params, "sessionId")?,
                    params.get("event").cloned().unwrap_or(Value::Null),
                )
                .await?;
            Ok(json!({ "seq": seq }))
        }
        store_method::EVENTS_SINCE => {
            let after_seq = params.get("afterSeq").and_then(Value::as_u64).unwrap_or(0);
            let limit = params.get("limit").and_then(Value::as_u64).unwrap_or(1000) as usize;
            let events = store
                .events_since(req_str(params, "sessionId")?, after_seq, limit)
                .await?;
            Ok(json!({ "events": events }))
        }
        store_method::EVENTS_LATEST_SEQ => {
            let seq = store
                .latest_event_seq(req_str(params, "sessionId")?)
                .await?;
            Ok(json!({ "seq": seq }))
        }
        other => Err(AcpRpcError::new(
            -32601,
            format!("Method not found: {other}"),
        )),
    }
}
