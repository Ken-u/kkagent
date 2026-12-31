use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use kkagent_host::{HostSessionMeta, HostToolSpec};
use serde_json::Value;
use tokio::sync::{Mutex, OwnedSemaphorePermit, Semaphore};
use uuid::Uuid;

use crate::client::{
    AcpHostClient, AcpHostClientOptions, AcpRpcError, PromptResult, ToolHandler, UpdateHandler,
};

#[derive(Clone)]
pub struct AcpWorkerManagerOptions {
    pub client: AcpHostClientOptions,
    pub workspace_root: Option<PathBuf>,
    pub max_workers: usize,
    pub idle_timeout: Duration,
}

impl Default for AcpWorkerManagerOptions {
    fn default() -> Self {
        Self {
            client: AcpHostClientOptions::default(),
            workspace_root: None,
            max_workers: 32,
            idle_timeout: Duration::from_secs(300),
        }
    }
}

struct LiveWorker {
    client: AcpHostClient,
    _permit: OwnedSemaphorePermit,
}

pub struct ManagedSession {
    pub session_id: String,
    pub workspace: PathBuf,
    host_meta: Option<HostSessionMeta>,
    mcp_servers: Vec<Value>,
    worker: Mutex<Option<LiveWorker>>,
    last_active: Mutex<Instant>,
}

/// Multi-user, multi-session supervisor running one isolated `kkagent acp`
/// worker process per active session.
pub struct AcpWorkerManager {
    opts: AcpWorkerManagerOptions,
    workspace_root: Option<PathBuf>,
    semaphore: Arc<Semaphore>,
    tools: Mutex<Vec<(HostToolSpec, ToolHandler)>>,
    sessions: Mutex<HashMap<String, Arc<ManagedSession>>>,
}

impl AcpWorkerManager {
    pub fn new(mut opts: AcpWorkerManagerOptions) -> Result<Self, AcpRpcError> {
        if opts.client.storage.is_none() && opts.client.store.is_some() {
            opts.client.storage = Some("host".into());
        }
        let max_workers = opts.max_workers.max(1);
        let workspace_root = match &opts.workspace_root {
            Some(root) => {
                std::fs::create_dir_all(root)
                    .map_err(|e| AcpRpcError::new(-32000, e.to_string()))?;
                Some(
                    std::fs::canonicalize(root)
                        .map_err(|e| AcpRpcError::new(-32000, e.to_string()))?,
                )
            }
            None => None,
        };
        Ok(Self {
            opts,
            workspace_root,
            semaphore: Arc::new(Semaphore::new(max_workers)),
            tools: Mutex::new(Vec::new()),
            sessions: Mutex::new(HashMap::new()),
        })
    }

    pub async fn register_tool(&self, spec: HostToolSpec, handler: ToolHandler) {
        self.tools.lock().await.push((spec, handler));
    }

    fn allocate_workspace(
        &self,
        workspace: Option<&Path>,
        namespace: Option<&str>,
    ) -> Result<PathBuf, AcpRpcError> {
        if let Some(ws) = workspace {
            std::fs::create_dir_all(ws).map_err(|e| AcpRpcError::new(-32000, e.to_string()))?;
            let canon =
                std::fs::canonicalize(ws).map_err(|e| AcpRpcError::new(-32000, e.to_string()))?;
            if let Some(root) = &self.workspace_root {
                if !canon.starts_with(root) || &canon == root {
                    return Err(AcpRpcError::new(
                        -32602,
                        format!(
                            "workspace {} escapes workspace_root {}",
                            canon.display(),
                            root.display()
                        ),
                    ));
                }
            }
            return Ok(canon);
        }
        let root = self.workspace_root.as_ref().ok_or_else(|| {
            AcpRpcError::new(-32602, "either workspace or workspace_root must be set")
        })?;
        let mut base = root.clone();
        if let Some(ns) = namespace {
            let valid = !ns.is_empty()
                && ns.len() <= 128
                && ns
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
            if !valid {
                return Err(AcpRpcError::new(-32602, format!("unsafe namespace `{ns}`")));
            }
            base.push(ns);
        }
        let dir = base.join(Uuid::new_v4().simple().to_string());
        std::fs::create_dir_all(&dir).map_err(|e| AcpRpcError::new(-32000, e.to_string()))?;
        std::fs::canonicalize(&dir).map_err(|e| AcpRpcError::new(-32000, e.to_string()))
    }

    async fn spawn_worker(&self) -> Result<LiveWorker, AcpRpcError> {
        let permit = self
            .semaphore
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| AcpRpcError::new(-32000, "worker manager closed"))?;
        let client = AcpHostClient::new(self.opts.client.clone());
        for (spec, handler) in self.tools.lock().await.iter() {
            client.register_tool(spec.clone(), handler.clone()).await;
        }
        if let Err(err) = client.initialize(None, Duration::from_secs(30)).await {
            client.close().await;
            return Err(err);
        }
        Ok(LiveWorker {
            client,
            _permit: permit,
        })
    }

    pub async fn create_session(
        &self,
        workspace: Option<&Path>,
        namespace: Option<&str>,
        host_meta: Option<HostSessionMeta>,
        mcp_servers: Vec<Value>,
    ) -> Result<Arc<ManagedSession>, AcpRpcError> {
        let cwd = self.allocate_workspace(workspace, namespace)?;
        let worker = self.spawn_worker().await?;
        let res = match worker
            .client
            .session_new(
                &cwd.to_string_lossy(),
                host_meta.clone(),
                mcp_servers.clone(),
                Duration::from_secs(30),
            )
            .await
        {
            Ok(v) => v,
            Err(err) => {
                worker.client.close().await;
                return Err(err);
            }
        };
        let sid = res
            .get("sessionId")
            .and_then(Value::as_str)
            .ok_or_else(|| AcpRpcError::new(-32603, "missing sessionId"))?
            .to_string();
        let managed = Arc::new(ManagedSession {
            session_id: sid.clone(),
            workspace: cwd,
            host_meta,
            mcp_servers,
            worker: Mutex::new(Some(worker)),
            last_active: Mutex::new(Instant::now()),
        });
        self.sessions.lock().await.insert(sid, managed.clone());
        Ok(managed)
    }

    pub async fn prompt(
        &self,
        session_id: &str,
        text: &str,
        on_update: Option<UpdateHandler>,
        timeout: Option<Duration>,
    ) -> Result<PromptResult, AcpRpcError> {
        let managed = {
            let mut map = self.sessions.lock().await;
            if let Some(m) = map.get(session_id) {
                m.clone()
            } else {
                let store = self.opts.client.store.as_ref().ok_or_else(|| {
                    AcpRpcError::new(-32002, format!("unknown session {session_id}"))
                })?;
                let rec = store.get_session(session_id).await?.ok_or_else(|| {
                    AcpRpcError::new(-32002, format!("unknown session {session_id}"))
                })?;
                let m = Arc::new(ManagedSession {
                    session_id: session_id.to_string(),
                    workspace: PathBuf::from(rec.working_dir),
                    host_meta: None,
                    mcp_servers: Vec::new(),
                    worker: Mutex::new(None),
                    last_active: Mutex::new(Instant::now()),
                });
                map.insert(session_id.to_string(), m.clone());
                m
            }
        };

        let mut worker_guard = managed.worker.lock().await;
        let needs_spawn = worker_guard.as_ref().is_none_or(|w| !w.client.is_running());
        if needs_spawn {
            if let Some(old) = worker_guard.take() {
                old.client.close().await;
            }
            let live = self.spawn_worker().await?;
            if let Err(err) = live
                .client
                .session_load(
                    session_id,
                    &managed.workspace.to_string_lossy(),
                    managed.host_meta.clone(),
                    managed.mcp_servers.clone(),
                    false,
                    Duration::from_secs(30),
                )
                .await
            {
                live.client.close().await;
                return Err(err);
            }
            *worker_guard = Some(live);
        }
        *managed.last_active.lock().await = Instant::now();
        let res = worker_guard
            .as_ref()
            .expect("worker initialized")
            .client
            .session_prompt(session_id, text, on_update, timeout)
            .await;
        *managed.last_active.lock().await = Instant::now();
        res
    }

    pub async fn set_model(
        &self,
        session_id: &str,
        model_id: &str,
        timeout: Duration,
    ) -> Result<Value, AcpRpcError> {
        self.set_config_option(session_id, "model", model_id, timeout)
            .await
    }

    pub async fn set_mode(
        &self,
        session_id: &str,
        mode_id: &str,
        timeout: Duration,
    ) -> Result<Value, AcpRpcError> {
        self.set_config_option(session_id, "mode", mode_id, timeout)
            .await
    }

    pub async fn set_config_option(
        &self,
        session_id: &str,
        config_id: &str,
        value: &str,
        timeout: Duration,
    ) -> Result<Value, AcpRpcError> {
        let managed = self
            .sessions
            .lock()
            .await
            .get(session_id)
            .cloned()
            .ok_or_else(|| AcpRpcError::new(-32002, format!("unknown session {session_id}")))?;
        let mut guard = managed.worker.lock().await;
        let needs_spawn = guard.as_ref().is_none_or(|w| !w.client.is_running());
        if needs_spawn {
            if let Some(old) = guard.take() {
                old.client.close().await;
            }
            let live = self.spawn_worker().await?;
            if let Err(err) = live
                .client
                .session_load(
                    session_id,
                    &managed.workspace.to_string_lossy(),
                    managed.host_meta.clone(),
                    managed.mcp_servers.clone(),
                    false,
                    Duration::from_secs(30),
                )
                .await
            {
                live.client.close().await;
                return Err(err);
            }
            *guard = Some(live);
        }
        let res = guard
            .as_ref()
            .expect("worker initialized")
            .client
            .session_set_config_option(session_id, config_id, value, timeout)
            .await;
        *managed.last_active.lock().await = Instant::now();
        res
    }

    pub async fn models_list(
        &self,
        session_id: &str,
        timeout: Duration,
    ) -> Result<Value, AcpRpcError> {
        let managed = self
            .sessions
            .lock()
            .await
            .get(session_id)
            .cloned()
            .ok_or_else(|| AcpRpcError::new(-32002, format!("unknown session {session_id}")))?;
        let guard = managed.worker.lock().await;
        let live = guard
            .as_ref()
            .filter(|w| w.client.is_running())
            .ok_or_else(|| AcpRpcError::new(-32000, "worker is not running"))?;
        live.client.models_list(timeout).await
    }

    pub async fn suspend_worker(&self, session_id: &str) {
        let managed = self.sessions.lock().await.get(session_id).cloned();
        if let Some(m) = managed {
            let mut guard = m.worker.lock().await;
            if let Some(live) = guard.take() {
                if live.client.is_running() {
                    let _ = live
                        .client
                        .session_close(session_id, Duration::from_secs(5))
                        .await;
                }
                live.client.close().await;
            }
        }
    }

    pub async fn close_session(&self, session_id: &str, remove_workspace: bool) {
        let managed = self.sessions.lock().await.remove(session_id);
        if let Some(m) = managed {
            let mut guard = m.worker.lock().await;
            if let Some(live) = guard.take() {
                if live.client.is_running() {
                    let _ = live
                        .client
                        .session_close(session_id, Duration::from_secs(5))
                        .await;
                }
                live.client.close().await;
            }
            drop(guard);
            if remove_workspace {
                let _ = std::fs::remove_dir_all(&m.workspace);
            }
        }
    }

    pub async fn close_all(&self) {
        let ids: Vec<String> = self.sessions.lock().await.keys().cloned().collect();
        for sid in ids {
            self.close_session(&sid, false).await;
        }
    }
}
