use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use kkagent_host::{
    HostCapabilities, HostLlmBatch, HostLlmNext, HostLlmStart, HostLlmStarted, HostSessionMeta,
    HostStoreCapabilities, HostToolSpec, ToolReviewDecision, ToolReviewReply, ToolReviewRequest,
    HOST_META_KEY, HOST_PROTOCOL_VERSION, METHOD_HOST_LLM_CANCEL, METHOD_HOST_LLM_NEXT,
    METHOD_HOST_LLM_START, METHOD_HOST_TOOL_CALL, METHOD_HOST_TOOL_CANCEL, METHOD_HOST_TOOL_REVIEW,
    METHOD_STORE_PREFIX,
};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, oneshot, Mutex};
use tokio::task::AbortHandle;

use crate::store::{dispatch_store_request, HostStore};

#[derive(Debug, Clone, thiserror::Error)]
#[error("RPC error {code}: {message}")]
pub struct AcpRpcError {
    pub code: i64,
    pub message: String,
}

impl AcpRpcError {
    pub fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ToolCallRequest {
    pub session_id: String,
    pub tool_call_id: String,
    pub name: String,
    pub input: Value,
    pub cwd: String,
}

#[derive(Debug, Clone)]
pub struct ToolCallResult {
    pub content: Value,
    pub is_error: bool,
}

impl ToolCallResult {
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            content: Value::String(text.into()),
            is_error: false,
        }
    }

    pub fn error(message: impl Into<String>) -> Self {
        Self {
            content: Value::String(message.into()),
            is_error: true,
        }
    }

    fn to_wire(&self) -> Value {
        if self.is_error {
            json!({ "content": self.content, "isError": true })
        } else {
            json!({ "content": self.content })
        }
    }
}

#[derive(Debug, Clone)]
pub struct SessionUpdateEvent {
    pub session_id: String,
    pub update_type: String,
    pub text: Option<String>,
    pub raw: Value,
}

#[derive(Debug, Clone)]
pub struct InitializeResult {
    pub protocol_version: u32,
    pub agent_info: Value,
    pub agent_capabilities: Value,
    pub host_capabilities: Option<HostCapabilities>,
    pub raw: Value,
}

#[derive(Debug, Clone)]
pub struct PromptResult {
    pub stop_reason: String,
    pub text: String,
    pub updates: Vec<SessionUpdateEvent>,
    pub raw: Value,
}

pub type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send>>;
pub type ToolHandler = Arc<dyn Fn(ToolCallRequest) -> BoxFuture<ToolCallResult> + Send + Sync>;
pub type ReviewHandler = Arc<dyn Fn(ToolReviewRequest) -> BoxFuture<ToolReviewReply> + Send + Sync>;
pub type UpdateHandler = Arc<dyn Fn(SessionUpdateEvent) + Send + Sync>;

#[async_trait]
pub trait HostLlmHandler: Send + Sync {
    async fn start(&self, req: HostLlmStart) -> Result<HostLlmStarted, AcpRpcError>;
    async fn next(&self, req: HostLlmNext) -> Result<HostLlmBatch, AcpRpcError>;
    async fn cancel(&self, _stream_id: &str) {}
}

#[derive(Clone)]
pub struct AcpHostClientOptions {
    pub binary: String,
    pub config_path: Option<String>,
    pub role: Option<String>,
    pub storage: Option<String>,
    pub no_project_instructions: bool,
    pub no_hooks: bool,
    pub no_plugins: bool,
    pub extra_args: Vec<String>,
    pub env: HashMap<String, String>,
    pub cwd: Option<String>,
    pub client_name: String,
    pub client_version: String,
    pub store: Option<Arc<dyn HostStore>>,
    pub store_events: bool,
    pub llm: Option<Arc<dyn HostLlmHandler>>,
    pub on_tool_review: Option<ReviewHandler>,
    pub on_update: Option<UpdateHandler>,
}

impl Default for AcpHostClientOptions {
    fn default() -> Self {
        Self {
            binary: "kkagent".into(),
            config_path: None,
            role: None,
            storage: None,
            no_project_instructions: false,
            no_hooks: false,
            no_plugins: false,
            extra_args: Vec::new(),
            env: HashMap::new(),
            cwd: None,
            client_name: "kkagent-rust-sdk".into(),
            client_version: env!("CARGO_PKG_VERSION").into(),
            store: None,
            store_events: false,
            llm: None,
            on_tool_review: None,
            on_update: None,
        }
    }
}

struct RegisteredTool {
    spec: HostToolSpec,
    handler: ToolHandler,
}

struct SharedState {
    opts: AcpHostClientOptions,
    tools: Mutex<HashMap<String, RegisteredTool>>,
    pending: Mutex<HashMap<String, oneshot::Sender<Result<Value, AcpRpcError>>>>,
    inflight_req: Mutex<HashMap<String, AbortHandle>>,
    inflight_tool: Mutex<HashMap<String, AbortHandle>>,
    listeners: Mutex<HashMap<String, HashMap<u64, UpdateHandler>>>,
    stderr_lines: Mutex<Vec<String>>,
    running: AtomicBool,
}

/// Async bidirectional stdio JSON-RPC 2.0 client for `kkagent acp`.
pub struct AcpHostClient {
    shared: Arc<SharedState>,
    outgoing: Mutex<Option<mpsc::UnboundedSender<String>>>,
    child: Mutex<Option<Child>>,
    next_id: AtomicU64,
    next_listener_id: AtomicU64,
    closed: AtomicBool,
}

impl AcpHostClient {
    pub fn new(opts: AcpHostClientOptions) -> Self {
        Self {
            shared: Arc::new(SharedState {
                opts,
                tools: Mutex::new(HashMap::new()),
                pending: Mutex::new(HashMap::new()),
                inflight_req: Mutex::new(HashMap::new()),
                inflight_tool: Mutex::new(HashMap::new()),
                listeners: Mutex::new(HashMap::new()),
                stderr_lines: Mutex::new(Vec::new()),
                running: AtomicBool::new(false),
            }),
            outgoing: Mutex::new(None),
            child: Mutex::new(None),
            next_id: AtomicU64::new(1),
            next_listener_id: AtomicU64::new(1),
            closed: AtomicBool::new(false),
        }
    }

    pub async fn register_tool(&self, spec: HostToolSpec, handler: ToolHandler) {
        self.shared
            .tools
            .lock()
            .await
            .insert(spec.name.clone(), RegisteredTool { spec, handler });
    }

    pub fn is_running(&self) -> bool {
        self.shared.running.load(Ordering::SeqCst) && !self.closed.load(Ordering::SeqCst)
    }

    pub async fn start(&self) -> Result<(), AcpRpcError> {
        let mut child_guard = self.child.lock().await;
        if child_guard.is_some() {
            return Ok(());
        }
        let mut cmd = Command::new(&self.shared.opts.binary);
        if let Some(cfg) = &self.shared.opts.config_path {
            cmd.args(["--config", cfg]);
        }
        cmd.arg("acp");
        if let Some(role) = &self.shared.opts.role {
            cmd.args(["--role", role]);
        }
        if self.shared.opts.no_project_instructions {
            cmd.arg("--no-project-instructions");
        }
        if self.shared.opts.no_hooks {
            cmd.arg("--no-hooks");
        }
        if self.shared.opts.no_plugins {
            cmd.arg("--no-plugins");
        }
        if let Some(storage) = &self.shared.opts.storage {
            cmd.args(["--storage", storage]);
        }
        cmd.args(&self.shared.opts.extra_args);
        if let Some(cwd) = &self.shared.opts.cwd {
            cmd.current_dir(cwd);
        }
        for (k, v) in &self.shared.opts.env {
            cmd.env(k, v);
        }
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = cmd
            .spawn()
            .map_err(|e| AcpRpcError::new(-32000, format!("spawn kkagent acp failed: {e}")))?;
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| AcpRpcError::new(-32000, "missing child stdin"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| AcpRpcError::new(-32000, "missing child stdout"))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| AcpRpcError::new(-32000, "missing child stderr"))?;

        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        *self.outgoing.lock().await = Some(tx.clone());
        self.shared.running.store(true, Ordering::SeqCst);
        *child_guard = Some(child);

        tokio::spawn(async move {
            while let Some(line) = rx.recv().await {
                if stdin.write_all(line.as_bytes()).await.is_err()
                    || stdin.write_all(b"\n").await.is_err()
                    || stdin.flush().await.is_err()
                {
                    break;
                }
            }
        });

        let stderr_shared = self.shared.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let mut buf = stderr_shared.stderr_lines.lock().await;
                buf.push(line);
                if buf.len() > 200 {
                    let drain = buf.len() - 200;
                    buf.drain(..drain);
                }
            }
        });

        let stdout_shared = self.shared.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
                    continue;
                };
                let has_method = msg.get("method").is_some();
                let id_opt = msg.get("id").filter(|v| !v.is_null()).cloned();
                if !has_method && id_opt.is_some() {
                    handle_response(&stdout_shared, &msg).await;
                } else if has_method && id_opt.is_none() {
                    let s = stdout_shared.clone();
                    tokio::spawn(async move {
                        handle_notification(&s, &msg).await;
                    });
                } else if let (true, Some(req_id)) = (has_method, id_opt) {
                    let s = stdout_shared.clone();
                    let tx_clone = tx.clone();
                    let key = id_key(&req_id);
                    let method = msg
                        .get("method")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let tool_key = if method == METHOD_HOST_TOOL_CALL {
                        let params = msg.get("params");
                        let sid = params
                            .and_then(|p| p.get("sessionId"))
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let tcid = params
                            .and_then(|p| p.get("toolCallId"))
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        Some(format!("{sid}:{tcid}"))
                    } else {
                        None
                    };
                    let handle_key = key.clone();
                    let handle_tool_key = tool_key.clone();
                    let s_for_task = s.clone();
                    let join = tokio::spawn(async move {
                        handle_incoming_request(&s_for_task, &tx_clone, req_id, msg).await;
                        s_for_task.inflight_req.lock().await.remove(&handle_key);
                        if let Some(tk) = handle_tool_key {
                            s_for_task.inflight_tool.lock().await.remove(&tk);
                        }
                    });
                    let abort = join.abort_handle();
                    s.inflight_req.lock().await.insert(key, abort.clone());
                    if let Some(tk) = tool_key {
                        s.inflight_tool.lock().await.insert(tk, abort);
                    }
                }
            }
            stdout_shared.running.store(false, Ordering::SeqCst);
            let tail = stdout_shared.stderr_lines.lock().await.join("\n");
            let mut pending = stdout_shared.pending.lock().await;
            for (_, tx) in pending.drain() {
                let _ = tx.send(Err(AcpRpcError::new(
                    -32000,
                    format!("kkagent acp exited: {tail}"),
                )));
            }
        });

        Ok(())
    }

    pub async fn initialize(
        &self,
        capabilities: Option<HostCapabilities>,
        timeout: Duration,
    ) -> Result<InitializeResult, AcpRpcError> {
        if !self.is_running() {
            self.start().await?;
        }
        let caps = match capabilities {
            Some(c) => c,
            None => HostCapabilities {
                tools: !self.shared.tools.lock().await.is_empty(),
                tool_review: self.shared.opts.on_tool_review.is_some(),
                llm: self.shared.opts.llm.is_some(),
                store: HostStoreCapabilities {
                    sessions: self.shared.opts.store.is_some(),
                    events: self.shared.opts.store.is_some() && self.shared.opts.store_events,
                },
                protocol_version: Some(HOST_PROTOCOL_VERSION),
            },
        };
        let raw = self
            .request(
                "initialize",
                json!({
                    "protocolVersion": 1,
                    "clientInfo": {
                        "name": self.shared.opts.client_name,
                        "version": self.shared.opts.client_version,
                    },
                    "_meta": { HOST_META_KEY: caps },
                }),
                Some(timeout),
            )
            .await?;
        let host_caps = raw
            .get("_meta")
            .and_then(|m| m.get(HOST_META_KEY))
            .and_then(|v| serde_json::from_value::<HostCapabilities>(v.clone()).ok());
        if let Some(expected) = caps.protocol_version {
            let got = host_caps.as_ref().and_then(|c| c.protocol_version);
            if got != Some(expected) {
                return Err(AcpRpcError::new(
                    -32000,
                    format!(
                        "kkagent binary did not echo host protocolVersion {expected} (got {got:?})"
                    ),
                ));
            }
        }
        Ok(InitializeResult {
            protocol_version: raw
                .get("protocolVersion")
                .and_then(Value::as_u64)
                .unwrap_or(1) as u32,
            agent_info: raw.get("agentInfo").cloned().unwrap_or(Value::Null),
            agent_capabilities: raw.get("agentCapabilities").cloned().unwrap_or(Value::Null),
            host_capabilities: host_caps,
            raw,
        })
    }

    pub async fn session_new(
        &self,
        cwd: &str,
        meta: Option<HostSessionMeta>,
        mcp_servers: Vec<Value>,
        timeout: Duration,
    ) -> Result<Value, AcpRpcError> {
        let params = self.build_session_params(cwd, meta, mcp_servers).await;
        self.request("session/new", params, Some(timeout)).await
    }

    pub async fn session_load(
        &self,
        session_id: &str,
        cwd: &str,
        meta: Option<HostSessionMeta>,
        mcp_servers: Vec<Value>,
        replay: bool,
        timeout: Duration,
    ) -> Result<Value, AcpRpcError> {
        let mut merged = meta.unwrap_or_default();
        if merged.replay.is_none() {
            merged.replay = Some(replay);
        }
        let mut params = self
            .build_session_params(cwd, Some(merged), mcp_servers)
            .await;
        if let Some(obj) = params.as_object_mut() {
            obj.insert("sessionId".into(), Value::String(session_id.to_string()));
        }
        self.request("session/load", params, Some(timeout)).await
    }

    pub async fn session_resume(
        &self,
        session_id: &str,
        cwd: &str,
        meta: Option<HostSessionMeta>,
        mcp_servers: Vec<Value>,
        timeout: Duration,
    ) -> Result<Value, AcpRpcError> {
        let mut params = self.build_session_params(cwd, meta, mcp_servers).await;
        if let Some(obj) = params.as_object_mut() {
            obj.insert("sessionId".into(), Value::String(session_id.to_string()));
        }
        self.request("session/resume", params, Some(timeout)).await
    }

    pub async fn session_list(
        &self,
        cwd: Option<&str>,
        timeout: Duration,
    ) -> Result<Value, AcpRpcError> {
        let params = match cwd {
            Some(c) => json!({ "cwd": c }),
            None => json!({}),
        };
        self.request("session/list", params, Some(timeout)).await
    }

    pub async fn session_close(
        &self,
        session_id: &str,
        timeout: Duration,
    ) -> Result<Value, AcpRpcError> {
        self.request(
            "session/close",
            json!({ "sessionId": session_id }),
            Some(timeout),
        )
        .await
    }

    pub async fn session_delete(
        &self,
        session_id: &str,
        timeout: Duration,
    ) -> Result<Value, AcpRpcError> {
        self.request(
            "session/delete",
            json!({ "sessionId": session_id }),
            Some(timeout),
        )
        .await
    }

    pub async fn session_set_mode(
        &self,
        session_id: &str,
        mode_id: &str,
        timeout: Duration,
    ) -> Result<Value, AcpRpcError> {
        self.request(
            "session/set_mode",
            json!({ "sessionId": session_id, "modeId": mode_id }),
            Some(timeout),
        )
        .await
    }

    pub async fn session_set_model(
        &self,
        session_id: &str,
        model_id: &str,
        timeout: Duration,
    ) -> Result<Value, AcpRpcError> {
        self.request(
            "session/set_model",
            json!({ "sessionId": session_id, "modelId": model_id }),
            Some(timeout),
        )
        .await
    }

    pub async fn session_set_config_option(
        &self,
        session_id: &str,
        config_id: &str,
        value: &str,
        timeout: Duration,
    ) -> Result<Value, AcpRpcError> {
        self.request(
            "session/set_config_option",
            json!({ "sessionId": session_id, "configId": config_id, "value": value }),
            Some(timeout),
        )
        .await
    }

    pub async fn models_list(&self, timeout: Duration) -> Result<Value, AcpRpcError> {
        self.request("models/list", json!({}), Some(timeout)).await
    }

    pub async fn session_cancel(&self, session_id: &str) -> Result<(), AcpRpcError> {
        self.notify("session/cancel", json!({ "sessionId": session_id }))
            .await
    }

    pub async fn session_prompt(
        &self,
        session_id: &str,
        text: &str,
        on_update: Option<UpdateHandler>,
        timeout: Option<Duration>,
    ) -> Result<PromptResult, AcpRpcError> {
        let captured = Arc::new(std::sync::Mutex::new((
            Vec::<SessionUpdateEvent>::new(),
            String::new(),
        )));
        let captured_clone = captured.clone();
        let listener_id = self.next_listener_id.fetch_add(1, Ordering::SeqCst);
        let listener: UpdateHandler = Arc::new(move |ev: SessionUpdateEvent| {
            {
                let mut guard = captured_clone.lock().unwrap_or_else(|e| e.into_inner());
                if ev.update_type == "agent_message_chunk" {
                    if let Some(txt) = &ev.text {
                        guard.1.push_str(txt);
                    }
                }
                guard.0.push(ev.clone());
            }
            if let Some(cb) = &on_update {
                cb(ev);
            }
        });
        self.shared
            .listeners
            .lock()
            .await
            .entry(session_id.to_string())
            .or_default()
            .insert(listener_id, listener);

        let res = self
            .request(
                "session/prompt",
                json!({
                    "sessionId": session_id,
                    "prompt": [{ "type": "text", "text": text }],
                }),
                timeout,
            )
            .await;

        {
            let mut map = self.shared.listeners.lock().await;
            if let Some(bucket) = map.get_mut(session_id) {
                bucket.remove(&listener_id);
                if bucket.is_empty() {
                    map.remove(session_id);
                }
            }
        }

        let raw = res?;
        let (updates, collected) = {
            let guard = captured.lock().unwrap_or_else(|e| e.into_inner());
            (guard.0.clone(), guard.1.clone())
        };
        let stop_reason = raw
            .get("stopReason")
            .and_then(Value::as_str)
            .unwrap_or("end_turn")
            .to_string();
        Ok(PromptResult {
            stop_reason,
            text: collected,
            updates,
            raw,
        })
    }

    pub async fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Option<Duration>,
    ) -> Result<Value, AcpRpcError> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let key = id.to_string();
        let (tx, rx) = oneshot::channel();
        self.shared.pending.lock().await.insert(key.clone(), tx);

        let line = serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }))
        .map_err(|e| AcpRpcError::new(-32603, e.to_string()))?;

        let send_res = {
            let guard = self.outgoing.lock().await;
            guard
                .as_ref()
                .ok_or_else(|| AcpRpcError::new(-32000, "client not started"))
                .and_then(|sender| {
                    sender
                        .send(line)
                        .map_err(|_| AcpRpcError::new(-32000, "outgoing channel closed"))
                })
        };
        if let Err(err) = send_res {
            self.shared.pending.lock().await.remove(&key);
            return Err(err);
        }

        let outcome = match timeout {
            Some(dur) => match tokio::time::timeout(dur, rx).await {
                Ok(res) => res,
                Err(_) => {
                    self.shared.pending.lock().await.remove(&key);
                    let _ = self.notify("$/cancel_request", json!({ "id": id })).await;
                    return Err(AcpRpcError::new(
                        -32000,
                        format!("ACP request `{method}` timed out"),
                    ));
                }
            },
            None => rx.await,
        };
        self.shared.pending.lock().await.remove(&key);
        outcome.map_err(|_| AcpRpcError::new(-32000, "connection closed before response"))?
    }

    pub async fn notify(&self, method: &str, params: Value) -> Result<(), AcpRpcError> {
        let line = serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        }))
        .map_err(|e| AcpRpcError::new(-32603, e.to_string()))?;
        let guard = self.outgoing.lock().await;
        let sender = guard
            .as_ref()
            .ok_or_else(|| AcpRpcError::new(-32000, "client not started"))?;
        sender
            .send(line)
            .map_err(|_| AcpRpcError::new(-32000, "outgoing channel closed"))
    }

    pub async fn close(&self) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        *self.outgoing.lock().await = None;
        for (_, h) in self.shared.inflight_req.lock().await.drain() {
            h.abort();
        }
        self.shared.inflight_tool.lock().await.clear();
        if let Some(mut child) = self.child.lock().await.take() {
            let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
            let _ = child.kill().await;
            let _ = child.wait().await;
        }
        self.shared.running.store(false, Ordering::SeqCst);
    }

    async fn build_session_params(
        &self,
        cwd: &str,
        meta: Option<HostSessionMeta>,
        mcp_servers: Vec<Value>,
    ) -> Value {
        let mut merged = meta.unwrap_or_default();
        let existing: std::collections::HashSet<String> =
            merged.host_tools.iter().map(|t| t.name.clone()).collect();
        for (name, entry) in self.shared.tools.lock().await.iter() {
            if !existing.contains(name) {
                merged.host_tools.push(entry.spec.clone());
            }
        }
        let mut params = json!({
            "cwd": cwd,
            "mcpServers": mcp_servers,
        });
        if let Ok(meta_val) = serde_json::to_value(&merged) {
            if meta_val
                .as_object()
                .is_some_and(|obj| obj.values().any(|v| !v.is_null() && v != &json!([])))
            {
                params["_meta"] = json!({ HOST_META_KEY: meta_val });
            }
        }
        params
    }
}

fn id_key(id: &Value) -> String {
    match id {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

async fn handle_response(shared: &SharedState, msg: &Value) {
    let Some(id) = msg.get("id") else {
        return;
    };
    let key = id_key(id);
    let tx = shared.pending.lock().await.remove(&key);
    let Some(tx) = tx else {
        return;
    };
    if let Some(err) = msg.get("error").filter(|v| !v.is_null()) {
        let code = err.get("code").and_then(Value::as_i64).unwrap_or(-32603);
        let message = err
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("unknown error")
            .to_string();
        let _ = tx.send(Err(AcpRpcError::new(code, message)));
    } else {
        let _ = tx.send(Ok(msg.get("result").cloned().unwrap_or(Value::Null)));
    }
}

async fn handle_notification(shared: &SharedState, msg: &Value) {
    let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
    let params = msg.get("params").cloned().unwrap_or(Value::Null);
    match method {
        "session/update" => {
            let sid = params
                .get("sessionId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let update = params.get("update").cloned().unwrap_or(Value::Null);
            let update_type = update
                .get("sessionUpdate")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let text = update.get("content").and_then(|c| {
                if c.get("type").and_then(Value::as_str) == Some("text") {
                    c.get("text").and_then(Value::as_str).map(str::to_string)
                } else {
                    None
                }
            });
            let ev = SessionUpdateEvent {
                session_id: sid.clone(),
                update_type,
                text,
                raw: update,
            };
            if let Some(cb) = &shared.opts.on_update {
                cb(ev.clone());
            }
            let listeners: Vec<UpdateHandler> = shared
                .listeners
                .lock()
                .await
                .get(&sid)
                .map(|m| m.values().cloned().collect())
                .unwrap_or_default();
            for cb in listeners {
                cb(ev.clone());
            }
        }
        METHOD_HOST_TOOL_CANCEL => {
            let sid = params
                .get("sessionId")
                .and_then(Value::as_str)
                .unwrap_or("");
            let tcid = params
                .get("toolCallId")
                .and_then(Value::as_str)
                .unwrap_or("");
            if let Some(h) = shared
                .inflight_tool
                .lock()
                .await
                .remove(&format!("{sid}:{tcid}"))
            {
                h.abort();
            }
        }
        METHOD_HOST_LLM_CANCEL => {
            if let Some(llm) = &shared.opts.llm {
                let sid = params.get("streamId").and_then(Value::as_str).unwrap_or("");
                llm.cancel(sid).await;
            }
        }
        "$/cancel_request" => {
            if let Some(id) = params.get("id") {
                if let Some(h) = shared.inflight_req.lock().await.remove(&id_key(id)) {
                    h.abort();
                }
            }
        }
        _ => {}
    }
}

async fn handle_incoming_request(
    shared: &SharedState,
    outgoing: &mpsc::UnboundedSender<String>,
    req_id: Value,
    msg: Value,
) {
    let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
    let params = msg.get("params").cloned().unwrap_or(Value::Null);
    let reply = match dispatch_incoming(shared, method, params).await {
        Ok(result) => json!({ "jsonrpc": "2.0", "id": req_id, "result": result }),
        Err(err) => json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "error": { "code": err.code, "message": err.message },
        }),
    };
    if let Ok(line) = serde_json::to_string(&reply) {
        let _ = outgoing.send(line);
    }
}

async fn dispatch_incoming(
    shared: &SharedState,
    method: &str,
    params: Value,
) -> Result<Value, AcpRpcError> {
    if method == METHOD_HOST_TOOL_CALL {
        let name = params
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let handler = shared
            .tools
            .lock()
            .await
            .get(&name)
            .map(|e| e.handler.clone());
        let Some(handler) = handler else {
            return Ok(ToolCallResult::error(format!("Unknown host tool: {name}")).to_wire());
        };
        let req = ToolCallRequest {
            session_id: params
                .get("sessionId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            tool_call_id: params
                .get("toolCallId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            name,
            input: params.get("input").cloned().unwrap_or_else(|| json!({})),
            cwd: params
                .get("cwd")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        };
        return Ok(handler(req).await.to_wire());
    }

    if method == METHOD_HOST_TOOL_REVIEW {
        let Some(reviewer) = &shared.opts.on_tool_review else {
            return Ok(serde_json::to_value(ToolReviewReply {
                decision: ToolReviewDecision::Deny,
                reason: Some("no tool reviewer configured".into()),
            })
            .unwrap());
        };
        let req: ToolReviewRequest = serde_json::from_value(params)
            .map_err(|e| AcpRpcError::new(-32602, format!("invalid review request: {e}")))?;
        let reply = reviewer(req).await;
        return serde_json::to_value(reply).map_err(|e| AcpRpcError::new(-32603, e.to_string()));
    }

    if method.starts_with(METHOD_STORE_PREFIX) {
        let Some(store) = &shared.opts.store else {
            return Err(AcpRpcError::new(-32601, "host store not configured"));
        };
        return dispatch_store_request(store.as_ref(), method, &params).await;
    }

    if method == METHOD_HOST_LLM_START {
        let Some(llm) = &shared.opts.llm else {
            return Err(AcpRpcError::new(-32601, "host llm not configured"));
        };
        let req: HostLlmStart = serde_json::from_value(params)
            .map_err(|e| AcpRpcError::new(-32602, format!("invalid llm start: {e}")))?;
        let started = llm.start(req).await?;
        return serde_json::to_value(started).map_err(|e| AcpRpcError::new(-32603, e.to_string()));
    }

    if method == METHOD_HOST_LLM_NEXT {
        let Some(llm) = &shared.opts.llm else {
            return Err(AcpRpcError::new(-32601, "host llm not configured"));
        };
        let req: HostLlmNext = serde_json::from_value(params)
            .map_err(|e| AcpRpcError::new(-32602, format!("invalid llm next: {e}")))?;
        let batch = llm.next(req).await?;
        return serde_json::to_value(batch).map_err(|e| AcpRpcError::new(-32603, e.to_string()));
    }

    if method == "session/request_permission" {
        return Ok(json!({ "outcome": { "outcome": "cancelled" } }));
    }

    if method == "session/request_input" {
        return Ok(json!({ "answers": {} }));
    }

    Err(AcpRpcError::new(
        -32601,
        format!("Method not found: {method}"),
    ))
}
