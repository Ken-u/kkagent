use kkagent_protocol::{ApprovalResponse, Frame, PermissionMode};
use kkagent_rpc::{RpcClient, RpcConnectionState};
use tokio::sync::mpsc;

/// What `session.set_model` reports back about the switch.
#[derive(Debug, Clone, Default)]
pub struct ModelSwitch {
    /// The new primary equals the global `fallback_model`, so the inherited
    /// fallback resolves to nothing; the UI should ask for an explicit policy.
    pub fallback_conflict: bool,
    /// Capability warnings the server computed for this switch (`vision`,
    /// `tools`, context window). Shared with the TUI through
    /// `ModelCapability::precheck` so both sides report the same wording.
    pub precheck: Vec<String>,
    /// Effective context window of the model just switched to (`None` from
    /// servers that predate the field, or for a model with no declared
    /// window). The footer ring is sized from it, so the switch must not leave
    /// the previous model's window on screen.
    pub context_window: Option<u64>,
}

/// What `session.add_dir` reports back: the canonical path the server granted
/// and the session's full grant list after the call.
#[derive(Debug, Clone, Default)]
pub struct AddedDir {
    pub path: String,
    /// `false` when the root was already granted (idempotent re-add).
    pub added: bool,
    pub extra_dirs: Vec<String>,
}

/// Server-resolved facts about a freshly created session.
#[derive(Debug, Clone)]
pub struct CreatedSession {
    pub session_id: String,
    /// Model alias the session runs on (`None` from servers that predate the
    /// field; callers may then fall back to their own config copy).
    pub model: Option<String>,
    /// Effective thinking effort the first step will ask for.
    pub thinking_effort: Option<String>,
    /// Effective context window, in tokens.
    pub context_window: Option<u64>,
}

pub struct KkagentClient {
    rpc: RpcClient,
    pub event_rx: mpsc::Receiver<Frame>,
}

/// Cloneable request-only handle for RPC work that should not block the UI loop.
#[derive(Clone)]
pub struct KkagentRequester {
    rpc: RpcClient,
}

impl KkagentRequester {
    pub async fn rpc_call(
        &self,
        method: &str,
        params: Option<serde_json::Value>,
    ) -> anyhow::Result<serde_json::Value> {
        self.rpc
            .call(method, params)
            .await
            .map_err(|e| anyhow::anyhow!("{}", e))
    }
}

impl KkagentClient {
    pub fn new(rpc: RpcClient, event_rx: mpsc::Receiver<Frame>) -> Self {
        Self { rpc, event_rx }
    }

    pub fn requester(&self) -> KkagentRequester {
        KkagentRequester {
            rpc: self.rpc.clone(),
        }
    }

    pub fn connection_state(&self) -> RpcConnectionState {
        self.rpc.connection_state()
    }

    /// Create a session and return everything the server resolved for it —
    /// the model it runs on, the thinking effort the first step will ask for,
    /// and its context window — so a fresh session's indicators are right
    /// immediately without a second round trip or a client-side re-derivation
    /// from the client's own config copy.
    pub async fn create_session_resolved(
        &self,
        workspace: Option<&str>,
        permission: Option<PermissionMode>,
    ) -> anyhow::Result<CreatedSession> {
        let params = serde_json::json!({
            "workspace": workspace,
            "permission_mode": permission,
        });
        let result = self
            .rpc
            .call("sessions.create", Some(params))
            .await
            .map_err(|e| anyhow::anyhow!("{}", e))?;
        let session_id = result
            .get("session_id")
            .and_then(|v| v.as_str())
            .filter(|value| !value.is_empty())
            .ok_or_else(|| anyhow::anyhow!("sessions.create response has no session_id"))?
            .to_string();
        let model = result
            .get("model")
            .and_then(|v| v.as_str())
            .filter(|value| !value.is_empty())
            .map(str::to_string);
        let thinking_effort = result
            .get("thinking_effort")
            .and_then(|v| v.as_str())
            .map(str::to_string);
        let context_window = result.get("context_window").and_then(|v| v.as_u64());
        Ok(CreatedSession {
            session_id,
            model,
            thinking_effort,
            context_window,
        })
    }

    pub async fn create_session_with_effort(
        &self,
        workspace: Option<&str>,
        permission: Option<PermissionMode>,
    ) -> anyhow::Result<(String, Option<String>)> {
        self.create_session_resolved(workspace, permission)
            .await
            .map(|created| (created.session_id, created.thinking_effort))
    }

    pub async fn create_session(
        &self,
        workspace: Option<&str>,
        permission: Option<PermissionMode>,
    ) -> anyhow::Result<String> {
        self.create_session_resolved(workspace, permission)
            .await
            .map(|created| created.session_id)
    }

    pub async fn list_sessions(&self, limit: usize) -> anyhow::Result<Vec<serde_json::Value>> {
        let params = serde_json::json!({"limit": limit});
        let result = self
            .rpc
            .call("sessions.list", Some(params))
            .await
            .map_err(|e| anyhow::anyhow!("{}", e))?;
        let sessions = result
            .get("sessions")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        Ok(sessions)
    }

    pub async fn send_prompt(&self, session_id: &str, text: &str) -> anyhow::Result<()> {
        self.send_prompt_with_images(session_id, text, &[]).await
    }

    pub async fn send_prompt_with_images(
        &self,
        session_id: &str,
        text: &str,
        images: &[(String, String)],
    ) -> anyhow::Result<()> {
        self.send_prompt_with_mode(session_id, text, images, false)
            .await
    }

    pub async fn send_headless_prompt(&self, session_id: &str, text: &str) -> anyhow::Result<()> {
        self.send_prompt_with_mode(session_id, text, &[], true)
            .await
    }

    async fn send_prompt_with_mode(
        &self,
        session_id: &str,
        text: &str,
        images: &[(String, String)],
        headless_mode: bool,
    ) -> anyhow::Result<()> {
        let params = serde_json::json!({
            "session_id": session_id,
            "text": text,
            "headless_mode": headless_mode,
            "images": images.iter().map(|(media_type, data)| serde_json::json!({
                "media_type": media_type,
                "data": data,
            })).collect::<Vec<_>>(),
        });
        self.rpc
            .call("session.prompt", Some(params))
            .await
            .map_err(|e| anyhow::anyhow!("{}", e))?;
        Ok(())
    }

    pub async fn steer(
        &self,
        session_id: &str,
        text: &str,
        images: &[(String, String)],
    ) -> anyhow::Result<()> {
        self.steer_with_mode(session_id, text, images, false).await
    }

    pub async fn steer_headless(&self, session_id: &str, text: &str) -> anyhow::Result<()> {
        self.steer_with_mode(session_id, text, &[], true).await
    }

    async fn steer_with_mode(
        &self,
        session_id: &str,
        text: &str,
        images: &[(String, String)],
        headless_mode: bool,
    ) -> anyhow::Result<()> {
        let params = serde_json::json!({
            "session_id": session_id,
            "text": text,
            "headless_mode": headless_mode,
            "images": images.iter().map(|(media_type, data)| serde_json::json!({
                "media_type": media_type,
                "data": data,
            })).collect::<Vec<_>>(),
        });
        self.rpc
            .call("session.steer", Some(params))
            .await
            .map_err(|e| anyhow::anyhow!("{}", e))?;
        Ok(())
    }

    pub async fn interrupt(&self, session_id: &str) -> anyhow::Result<()> {
        self.interrupt_with_source(session_id, "tui").await
    }

    /// `source` is a short caller identity (`tui-esc`, `tui-quit`, …) surfaced
    /// in the agent loop's "Turn interrupted" log and TurnEnd hook payload.
    ///
    /// Interrupts the running turn only: the session's background Bash jobs
    /// keep running (this is what Esc uses).
    pub async fn interrupt_with_source(
        &self,
        session_id: &str,
        source: &str,
    ) -> anyhow::Result<()> {
        self.interrupt_with_options(session_id, source, false).await
    }

    /// Interrupt the running turn **and** kill the session's background Bash
    /// jobs. For explicit teardown (terminate-and-quit, closing the tab,
    /// deleting the session), never for Esc.
    pub async fn interrupt_and_cancel_background(
        &self,
        session_id: &str,
        source: &str,
    ) -> anyhow::Result<()> {
        self.interrupt_with_options(session_id, source, true).await
    }

    async fn interrupt_with_options(
        &self,
        session_id: &str,
        source: &str,
        cancel_background: bool,
    ) -> anyhow::Result<()> {
        let mut params = serde_json::json!({"session_id": session_id, "source": source});
        if cancel_background {
            params["cancel_background"] = serde_json::Value::Bool(true);
        }
        self.rpc
            .call("session.interrupt", Some(params))
            .await
            .map_err(|e| anyhow::anyhow!("{}", e))?;
        Ok(())
    }

    /// Side-question (`/btw`) — streams `BtwDelta` / `BtwEnd` without touching main transcript.
    pub async fn start_btw(&self, session_id: &str, question: &str) -> anyhow::Result<String> {
        let params = serde_json::json!({
            "session_id": session_id,
            "text": question,
        });
        let result = self
            .rpc
            .call("session.btw", Some(params))
            .await
            .map_err(|e| anyhow::anyhow!("{}", e))?;
        Ok(result
            .get("agent_id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string())
    }

    pub async fn cancel_btw(&self, session_id: &str) -> anyhow::Result<()> {
        let params = serde_json::json!({"session_id": session_id});
        self.rpc
            .call("session.btw_cancel", Some(params))
            .await
            .map_err(|e| anyhow::anyhow!("{}", e))?;
        Ok(())
    }

    pub async fn delete_btw(&self, session_id: &str) -> anyhow::Result<()> {
        let params = serde_json::json!({"session_id": session_id});
        self.rpc
            .call("session.btw_delete", Some(params))
            .await
            .map_err(|e| anyhow::anyhow!("{}", e))?;
        Ok(())
    }

    /// Server-side auto-discard of an "empty" session. The server refuses the
    /// delete when the transcript DB or on-disk store still holds messages,
    /// so a fast exit before the transcript finished loading can no longer
    /// tombstone a session that is actually in use.
    ///
    /// `reason` is only recorded in the server log, so a session that later
    /// turns out to be missing can be traced back to the code path that
    /// discarded it.
    /// Returns whether the server's own config dir had an active-session marker
    /// pointing at the session. `false` means a marker on *this* machine can
    /// still exist and the caller has to clear it.
    pub async fn discard_session_record(
        &self,
        session_id: &str,
        reason: &str,
    ) -> anyhow::Result<bool> {
        let params = serde_json::json!({"session_id": session_id, "reason": reason});
        let reply = self
            .rpc
            .call("sessions.discard", Some(params))
            .await
            .map_err(|e| anyhow::anyhow!("{}", e))?;
        Ok(reply
            .get("marker_cleared")
            .and_then(|v| v.as_bool())
            .unwrap_or(false))
    }

    pub async fn fork_session(
        &self,
        session_id: &str,
        title: Option<&str>,
    ) -> anyhow::Result<serde_json::Value> {
        let mut params = serde_json::json!({"session_id": session_id});
        if let Some(title) = title {
            params["title"] = serde_json::json!(title);
        }
        self.rpc
            .call("sessions.fork", Some(params))
            .await
            .map_err(|e| anyhow::anyhow!("{}", e))
    }

    pub async fn set_permission_mode(
        &self,
        session_id: &str,
        mode: PermissionMode,
    ) -> anyhow::Result<()> {
        let params = serde_json::json!({
            "session_id": session_id,
            "mode": mode,
        });
        self.rpc
            .call("session.set_permission_mode", Some(params))
            .await
            .map_err(|e| anyhow::anyhow!("{}", e))?;
        Ok(())
    }

    pub async fn set_plan_mode(&self, session_id: &str, enabled: bool) -> anyhow::Result<()> {
        self.set_plan_mode_with(session_id, enabled, false).await
    }

    /// Change plan mode, optionally discarding the stored plan on the server.
    ///
    /// `clear_plan` is what makes `/plan clear` stick: the plan file is what a
    /// resume reads, so clearing only the client's copy would bring the plan
    /// back the next time the session is opened.
    pub async fn set_plan_mode_with(
        &self,
        session_id: &str,
        enabled: bool,
        clear_plan: bool,
    ) -> anyhow::Result<()> {
        let mut params = serde_json::json!({
            "session_id": session_id,
            "enabled": enabled,
        });
        if clear_plan {
            params["clear_plan"] = serde_json::json!(true);
        }
        self.rpc
            .call("session.set_plan_mode", Some(params))
            .await
            .map_err(|e| anyhow::anyhow!("{}", e))?;
        Ok(())
    }

    pub async fn respond_approval(
        &self,
        session_id: &str,
        response: ApprovalResponse,
    ) -> anyhow::Result<()> {
        let mut params = serde_json::to_value(&response)?;
        if let Some(obj) = params.as_object_mut() {
            obj.insert("session_id".into(), serde_json::json!(session_id));
        }
        self.rpc
            .call("approval.respond", Some(params))
            .await
            .map_err(|e| anyhow::anyhow!("{}", e))?;
        Ok(())
    }

    pub async fn respond_question(
        &self,
        session_id: &str,
        response: kkagent_protocol::QuestionResponse,
    ) -> anyhow::Result<()> {
        let params = response.rpc_params(session_id);
        self.rpc
            .call("question.respond", Some(params))
            .await
            .map_err(|e| anyhow::anyhow!("{}", e))?;
        Ok(())
    }

    /// Switch the session's model. The reply carries `fallback_conflict`: the
    /// new primary equals the global `fallback_model`, so the inherited
    /// fallback would be silently dropped and the user has to choose a policy.
    /// The server decides that (it is the one resolving the fallback), so a
    /// client never guesses from its own config copy. It also carries the new
    /// model's `context_window`, so the footer ring is resized by the switch
    /// itself instead of waiting for the next usage report.
    pub async fn set_model(&self, session_id: &str, model: &str) -> anyhow::Result<ModelSwitch> {
        let params = serde_json::json!({
            "session_id": session_id,
            "model": model,
        });
        let result = self
            .rpc
            .call("session.set_model", Some(params))
            .await
            .map_err(|e| anyhow::anyhow!("{}", e))?;
        Ok(ModelSwitch {
            fallback_conflict: result
                .get("fallback_conflict")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            precheck: result
                .get("precheck")
                .and_then(|v| v.as_array())
                .map(|issues| {
                    issues
                        .iter()
                        .filter_map(|issue| issue.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default(),
            context_window: result.get("context_window").and_then(|v| v.as_u64()),
        })
    }

    /// Set (or clear) the session's runtime thinking override: `/effort`,
    /// `"off"` to turn thinking off for this session, `None` to hand the
    /// decision back to the model's `default_effort` / the global config.
    pub async fn set_thinking(&self, session_id: &str, effort: Option<&str>) -> anyhow::Result<()> {
        let params = serde_json::json!({
            "session_id": session_id,
            "effort": effort,
        });
        self.rpc
            .call("session.set_thinking", Some(params))
            .await
            .map_err(|e| anyhow::anyhow!("{}", e))?;
        Ok(())
    }

    /// Grant the session access to one more directory (`/add-dir`). The path
    /// is resolved and validated by the server (it may be remote) — this only
    /// forwards the raw argument the user typed.
    pub async fn add_dir(&self, session_id: &str, path: &str) -> anyhow::Result<AddedDir> {
        let params = serde_json::json!({
            "session_id": session_id,
            "path": path,
        });
        let result = self
            .rpc
            .call("session.add_dir", Some(params))
            .await
            .map_err(|e| anyhow::anyhow!("{}", e))?;
        Ok(AddedDir {
            path: result
                .get("path")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string(),
            added: result
                .get("added")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            extra_dirs: result
                .get("extra_dirs")
                .and_then(|v| v.as_array())
                .map(|dirs| {
                    dirs.iter()
                        .filter_map(|dir| dir.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default(),
        })
    }

    pub async fn reload_config(&self) -> anyhow::Result<serde_json::Value> {
        self.rpc
            .call("config.reload", None)
            .await
            .map_err(|e| anyhow::anyhow!("{}", e))
    }

    pub async fn set_fallback_model(
        &self,
        session_id: &str,
        mode: &str,
        model: Option<&str>,
    ) -> anyhow::Result<()> {
        let params = serde_json::json!({
            "session_id": session_id,
            "mode": mode,
            "model": model,
        });
        self.rpc
            .call("session.set_fallback_model", Some(params))
            .await
            .map_err(|e| anyhow::anyhow!("{}", e))?;
        Ok(())
    }

    /// Whether the connected server currently has any in-flight agent turns.
    pub async fn has_active_turns(&self) -> anyhow::Result<bool> {
        let result = self
            .rpc
            .call("runtime.has_active_turns", None)
            .await
            .map_err(|e| anyhow::anyhow!("{}", e))?;
        Ok(result
            .get("active")
            .and_then(|value| value.as_bool())
            .unwrap_or(false))
    }

    /// List the server's cron jobs.
    ///
    /// `workspace` names which server's scheduler is meant: on a remote
    /// workspace the cron jobs live on the remote host, and without it the call
    /// answered from the local aggregator.
    pub async fn list_cron_jobs(
        &self,
        workspace: Option<&str>,
    ) -> anyhow::Result<serde_json::Value> {
        let params = workspace.map(|workspace| serde_json::json!({ "workspace": workspace }));
        self.rpc
            .call("cron.list", params)
            .await
            .map_err(|e| anyhow::anyhow!("{}", e))
    }

    pub async fn delete_cron_job(
        &self,
        id: &str,
        workspace: Option<&str>,
    ) -> anyhow::Result<serde_json::Value> {
        let mut params = serde_json::json!({ "id": id });
        if let Some(workspace) = workspace {
            params["workspace"] = serde_json::Value::String(workspace.to_string());
        }
        self.rpc
            .call("cron.delete", Some(params))
            .await
            .map_err(|e| anyhow::anyhow!("{}", e))
    }

    pub async fn rpc_call(
        &self,
        method: &str,
        params: Option<serde_json::Value>,
    ) -> anyhow::Result<serde_json::Value> {
        self.rpc
            .call(method, params)
            .await
            .map_err(|e| anyhow::anyhow!("{}", e))
    }
}
