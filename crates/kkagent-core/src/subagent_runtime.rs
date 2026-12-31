use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::{mpsc, Mutex};
use tokio::task::AbortHandle;

use kkagent_config::AppConfig;
use kkagent_protocol::{
    subagent::{allowed_subagents_for, stamp_child_depth, SubagentConfig, SubagentManager},
    AgentEvent, PermissionMode,
};
use kkagent_tools::{
    register_core_tools, register_subagent_tools, retain_profile_tools, ToolRegistry,
};

use crate::agent_loop::AgentLoop;
use crate::permission::PermissionChain;
use crate::session::Session;

/// Removes an ephemeral subagent session directory when dropped, ensuring
/// forced task cancellation (`AbortHandle::abort()`) still cleans up scratch
/// files (issues/subagent_issues.md #13).
pub(crate) struct RemoveDirOnDrop(pub(crate) PathBuf);

impl Drop for RemoveDirOnDrop {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Parent context used to mirror child agent events into the parent TUI.
#[derive(Clone)]
pub struct SubagentMirrorContext {
    pub parent_session_id: String,
    pub parent_tool_call_id: String,
    pub parent_event_tx: mpsc::Sender<AgentEvent>,
}

/// Run a focused subagent to completion and return its final assistant text.
pub async fn run_subagent(
    app_config: Arc<AppConfig>,
    sub_cfg: SubagentConfig,
    permission_mode: PermissionMode,
) -> anyhow::Result<String> {
    let web = Arc::new(kkagent_tools::WebServicesConfig::from_app(
        app_config.as_ref(),
    ));
    run_subagent_mirrored(app_config, web, sub_cfg, permission_mode, None, None).await
}

pub async fn run_subagent_mirrored(
    app_config: Arc<AppConfig>,
    web: Arc<kkagent_tools::WebServicesConfig>,
    sub_cfg: SubagentConfig,
    permission_mode: PermissionMode,
    mirror: Option<SubagentMirrorContext>,
    inherit_interrupt: Option<Arc<std::sync::atomic::AtomicBool>>,
) -> anyhow::Result<String> {
    run_subagent_mirrored_with_sandbox(
        app_config,
        web,
        sub_cfg,
        permission_mode,
        mirror,
        inherit_interrupt,
        None,
    )
    .await
}

/// Like [`run_subagent_mirrored`], but propagates the launching session's
/// effective [`SandboxPolicy`](kkagent_tools::sandbox::SandboxPolicy) (including
/// any per-session sandbox override and runtime workspace trust grants) into
/// this subagent and its nested children.
pub async fn run_subagent_mirrored_with_sandbox(
    app_config: Arc<AppConfig>,
    web: Arc<kkagent_tools::WebServicesConfig>,
    sub_cfg: SubagentConfig,
    permission_mode: PermissionMode,
    mirror: Option<SubagentMirrorContext>,
    inherit_interrupt: Option<Arc<std::sync::atomic::AtomicBool>>,
    sandbox: Option<kkagent_tools::sandbox::SandboxPolicy>,
) -> anyhow::Result<String> {
    run_subagent_mirrored_boxed(
        app_config,
        web,
        sub_cfg,
        permission_mode,
        mirror,
        inherit_interrupt,
        sandbox,
    )
    .await
}

/// Build the subagent's `BashTool` with the effective sandbox policy so
/// delegated shell commands never fall back to `SandboxMode::Process` when the
/// host configured workspace isolation.
pub(crate) fn build_subagent_bash_tool(
    app_config: &AppConfig,
    sandbox_override: Option<&kkagent_tools::sandbox::SandboxPolicy>,
) -> kkagent_tools::builtin::BashTool {
    let background_config = app_config.background.as_ref();
    let auto_background_on_timeout = background_config
        .and_then(|background| background.bash_auto_background_on_timeout)
        .unwrap_or(true);
    let default_timeout_s = background_config
        .and_then(|background| background.bash_task_timeout_s)
        .filter(|seconds| *seconds > 0)
        .unwrap_or(kkagent_tools::builtin::bash::DEFAULT_TIMEOUT_S);
    let sandbox = match sandbox_override {
        Some(policy) => policy.clone(),
        None => kkagent_tools::sandbox::SandboxPolicy::from_app_config(app_config).unwrap_or_else(
            |error| {
                tracing::warn!(
                    %error,
                    "failed to build subagent sandbox policy from config; falling back to default"
                );
                kkagent_tools::sandbox::SandboxPolicy::default()
            },
        ),
    };
    kkagent_tools::builtin::BashTool::new(
        Arc::new(kkagent_tools::builtin::BackgroundShellManager::new()),
        kkagent_tools::builtin::BashOptions {
            auto_background_on_timeout,
            sandbox,
            default_timeout_s,
            toolchain: app_config.toolchain.clone(),
            ..Default::default()
        },
    )
}

fn run_subagent_mirrored_boxed(
    app_config: Arc<AppConfig>,
    web: Arc<kkagent_tools::WebServicesConfig>,
    sub_cfg: SubagentConfig,
    permission_mode: PermissionMode,
    mirror: Option<SubagentMirrorContext>,
    inherit_interrupt: Option<Arc<std::sync::atomic::AtomicBool>>,
    sandbox: Option<kkagent_tools::sandbox::SandboxPolicy>,
) -> futures::future::BoxFuture<'static, anyhow::Result<String>> {
    Box::pin(async move {
        let profile = sub_cfg
            .profile
            .as_deref()
            .unwrap_or("general")
            .to_lowercase();

        let model = app_config.resolve_subagent_model(
            &profile,
            sub_cfg.model.as_deref(),
            sub_cfg.parent_model.as_deref(),
        );

        let mut session = Session::for_subagent(
            format!("sub-{}", sub_cfg.agent_id),
            PathBuf::from(&sub_cfg.working_dir),
            permission_mode,
            model.clone(),
        );
        let _session_dir_guard = RemoveDirOnDrop(session.session_dir().to_path_buf());
        // Interrupt propagation (#5): share the parent's interrupt flag so an
        // Esc at any ancestor stops this subagent (and, via the same
        // mechanism on its own children, the whole subtree) immediately.
        if let Some(parent_flag) = inherit_interrupt {
            session.inherit_interrupted(parent_flag);
        }
        session.image_config = app_config.image.clone();
        session.attach_workspace_concurrency_guard();
        // `/add-dir` grants follow delegated work: the child runs under the
        // same path policy as the session that launched it.
        session.services.workspace.set_extra_dirs(
            sub_cfg
                .extra_dirs
                .iter()
                .map(std::path::PathBuf::from)
                .collect(),
        );
        session.load_project_instructions = sub_cfg.load_project_instructions;
        session.inject_workspace_instructions().await;
        // Durable usage rows belong to the parent session: the child's
        // `sub-<agent_id>` id is ephemeral and would otherwise show up as a
        // phantom session in the dashboard (20 delegations = 20 ghost rows),
        // and the parent's own row would disagree with `/usage`.
        if let Some(parent_session_id) = sub_cfg.parent_session_id.as_deref() {
            session.usage.bind_session_id(parent_session_id.to_string());
        }
        let mut _change_guard = sub_cfg.parent_session_id.as_deref().map(|parent_id| {
            let (root_id, sink) = session.bind_checkpoint_parent(parent_id);
            DelegatedFileChangeGuard::new(session.id.clone(), root_id, sink)
        });
        session
            .system_prompt
            .push_str(&profile_system_addon(&profile));
        session.add_user_message(sub_cfg.prompt.clone());

        let permission_rules = app_config
            .permission
            .as_ref()
            .map(|p| p.rules.clone())
            .unwrap_or_default();
        let permission = PermissionChain::new(PermissionMode::Auto, permission_rules);

        let (event_tx, mut event_rx) = mpsc::channel(256);

        let mut tools = ToolRegistry::new();
        // Role ceiling inherited from the launching session. Applied before
        // anything is registered so every insertion path is filtered.
        if let Some(allowlist) = &sub_cfg.tool_allowlist {
            tools.set_allowlist(allowlist);
        }
        // The launching session's host review gate follows delegated work.
        if let Some(gate) = &sub_cfg.tool_gate {
            tools.set_gate(gate.0.clone());
        }
        register_core_tools(&mut tools);
        // Replace the default `BashTool` with one bound to the parent session's
        // effective sandbox policy (`bwrap` / `sandbox-exec` + toolchain).
        tools.register(Arc::new(build_subagent_bash_tool(
            &app_config,
            sandbox.as_ref(),
        )));
        let nested_manager = Arc::new(SubagentManager::new(
            app_config.subagent.effective_max_concurrent(),
        ));
        if let Some(progress) = &sub_cfg.progress {
            progress.register_child_manager(&nested_manager).await;
        }
        let mut cascade_guard =
            kkagent_protocol::subagent::CascadeStopOnAbort::new(nested_manager.clone());
        let launch_manager = nested_manager.clone();
        let launch_config = app_config.clone();
        let launch_event_tx = event_tx.clone();
        let launch_web = web.clone();
        let launch_sandbox = sandbox.clone();
        let max_depth = app_config.subagent.effective_max_depth();
        let parent_depth = sub_cfg.depth;
        let launch_allowlist = sub_cfg.tool_allowlist.clone();
        let launch_gate = sub_cfg.tool_gate.clone();
        let launch_load_instructions = sub_cfg.load_project_instructions;
        let launch_extra_dirs = sub_cfg.extra_dirs.clone();
        let nested_launch: kkagent_tools::builtin::task::SubagentLaunchFn =
            Arc::new(move |mut config, interrupt| {
                // Children can never exceed their parent's tool ceiling.
                config.tool_allowlist = kkagent_protocol::ToolAllowlist::narrow(
                    config.tool_allowlist.as_ref(),
                    launch_allowlist.as_ref(),
                );
                config.tool_gate = launch_gate.clone();
                config.load_project_instructions &= launch_load_instructions;
                // `/add-dir` grants reach the whole subtree, never just the
                // agent that was launched directly by the session.
                for dir in &launch_extra_dirs {
                    if !config.extra_dirs.contains(dir) {
                        config.extra_dirs.push(dir.clone());
                    }
                }
                let manager = launch_manager.clone();
                let app_config = launch_config.clone();
                let web = launch_web.clone();
                let agent_id = config.agent_id.clone();
                // This run's identity: the launch closure runs right after its
                // `spawn` / `resume`, so this binds to the sequence of the run
                // being launched. Everything the run reports — steps, abort
                // handle, terminal state — is checked against it, so a run
                // that was stopped and then resumed over cannot touch the
                // successor that replaced it.
                let progress = kkagent_protocol::subagent::SubagentProgressHandle::new(
                    manager,
                    agent_id.clone(),
                );
                // Depth budget, layer 2 (launch guard): stamp the child's
                // nesting depth; when the budget is exhausted, fail loudly so
                // the parent's TaskOutput surfaces the reason instead of
                // waiting on an agent that will never run.
                if let Err(reason) = stamp_child_depth(&mut config, parent_depth, max_depth) {
                    tracing::warn!("Rejected nested subagent {agent_id}: {reason}");
                    tokio::spawn(async move {
                        progress.fail(reason).await;
                    });
                    return;
                }
                let nested_mirror = match (
                    config.parent_session_id.clone(),
                    config.parent_tool_call_id.clone(),
                ) {
                    (Some(parent_session_id), Some(parent_tool_call_id)) => {
                        Some(SubagentMirrorContext {
                            parent_session_id,
                            parent_tool_call_id,
                            parent_event_tx: launch_event_tx.clone(),
                        })
                    }
                    _ => None,
                };
                config.progress = Some(progress.clone());
                let abort_progress = progress.clone();
                let nested_sandbox = launch_sandbox.clone();
                let join = tokio::spawn(async move {
                    match run_subagent_mirrored_boxed(
                        app_config,
                        web,
                        config,
                        PermissionMode::Auto,
                        nested_mirror,
                        Some(interrupt),
                        nested_sandbox,
                    )
                    .await
                    {
                        Ok(result) => progress.complete(result).await,
                        Err(error) => progress.fail(error.to_string()).await,
                    }
                });
                let abort = join.abort_handle();
                tokio::spawn(async move {
                    abort_progress.set_abort_handle(abort).await;
                });
            });
        let allowed_subagents = sub_cfg
            .subagents
            .clone()
            .or_else(|| allowed_subagents_for(&profile));
        register_subagent_tools(
            &mut tools,
            nested_manager,
            nested_launch,
            allowed_subagents,
            app_config.tools.clone(),
            Vec::new(),
        );
        // Web access for subagents: registered from the same config snapshot
        // as the parent turn (plugin overrides applied) and then kept only
        // where the profile allowlist lists "Web" (explore/general/coder do).
        if let Some(web_tool) = kkagent_tools::builtin::WebTool::try_new(web.clone()) {
            tools.register(Arc::new(web_tool));
        }
        retain_profile_tools(&mut tools, &profile);
        // Depth budget, layer 1 (schema pruning): a subagent already at the
        // depth cap cannot launch children within budget — remove the
        // delegation tools entirely so its schema never offers them.
        prune_delegation_tools_at_depth(&mut tools, sub_cfg.depth, max_depth);

        if let Some(m) = &mirror {
            let _ = m
                .parent_event_tx
                .send(AgentEvent::SubagentSpawned {
                    session_id: m.parent_session_id.clone(),
                    subagent_id: sub_cfg.agent_id.clone(),
                    subagent_name: profile.clone(),
                    parent_tool_call_id: m.parent_tool_call_id.clone(),
                    description: Some(sub_cfg.description.clone()),
                    model: Some(model.clone()),
                    run_in_background: sub_cfg.run_in_background,
                    prompt: Some(sub_cfg.prompt.clone()),
                })
                .await;
            let _ = m
                .parent_event_tx
                .send(AgentEvent::SubagentStarted {
                    session_id: m.parent_session_id.clone(),
                    subagent_id: sub_cfg.agent_id.clone(),
                })
                .await;
        }

        let mirror_for_drain = mirror.clone();
        let child_id = sub_cfg.agent_id.clone();
        // Store the JoinHandle so we can await it before sending SubagentCompleted,
        // preventing a race where the completion event arrives before the last
        // content event has been drained.
        let drain_handle: tokio::task::JoinHandle<()> = tokio::spawn(async move {
            while let Some(ev) = event_rx.recv().await {
                if let Some(m) = &mirror_for_drain {
                    // Forward ALL events — both content events (MessageDelta, etc.)
                    // and lifecycle events (SubagentSpawned, etc.) from grandchild
                    // agents. The previous 7-type filter silently dropped all
                    // grandchild lifecycle events, making 3-level nesting invisible.
                    let _ = m
                        .parent_event_tx
                        .send(AgentEvent::SubagentChildEvent {
                            session_id: m.parent_session_id.clone(),
                            subagent_id: child_id.clone(),
                            parent_tool_call_id: m.parent_tool_call_id.clone(),
                            event: Box::new(ev),
                        })
                        .await;
                }
            }
        });

        let abort_registry = Arc::new(Mutex::new(HashMap::<String, AbortHandle>::new()));
        // Round cap comes from `[subagent] max_rounds`; 0 (the default) means
        // a subagent runs until it finishes its task.
        let max_rounds = app_config.subagent.effective_max_rounds();
        let mut agent = AgentLoop::with_max_rounds(
            app_config,
            Arc::new(tools),
            Arc::new(Mutex::new(permission)),
            event_tx,
            abort_registry,
            max_rounds,
        )
        // Live step counter for the manager that owns this run: without it
        // `TaskOutput` reports `turns_used: 0` for a busy agent, which the
        // parent reads as "the launch failed" (issues/subagent_issues.md #9).
        .with_progress(sub_cfg.progress.clone());
        // Subagent oversized outputs spill into the parent session's bucket so
        // they are swept together when the parent session is deleted.
        if let Some(parent_session_id) = sub_cfg.parent_session_id.clone() {
            let store = crate::agent_loop::ToolResultStore::for_subagent(
                kkagent_config::default_config_dir(),
                parent_session_id,
            );
            agent = agent.with_tool_result_store(Arc::new(store));
        }

        let run_result = agent.run_turn(&mut session).await;
        cascade_guard.disarm();
        if let Some(guard) = _change_guard.as_mut() {
            guard.flush_and_disarm();
        }
        // Ephemeral subagent scratch dir (SessionCreateSource::Subagent) —
        // remove it on every exit path so temp storage never accumulates.
        let _ = std::fs::remove_dir_all(session.session_dir());

        // --- Fix #2: drain all pending events before signalling completion.
        //
        // The drain task pumps child events to the parent's event channel.
        // If we send `SubagentCompleted` immediately after `run_turn` returns,
        // the drain task may still have buffered events in `event_rx`, causing
        // content events to arrive *after* the completion event (TUI sees the
        // child finish before its last messages).
        //
        // Dropping `agent` releases its `event_tx` clone, which closes the
        // mpsc channel, causing the drain loop's `event_rx.recv()` to return
        // `None` and exit. We then join the drain handle to guarantee all
        // events have been forwarded before sending `SubagentCompleted`.
        drop(agent);
        let _ = drain_handle.await;

        // --- Fix #5: attach token usage to the completion event.
        let snap = session.usage.snapshot();
        let usage = kkagent_protocol::TokenUsage::from_buckets(
            snap.input_tokens,
            snap.output_tokens,
            snap.cache_creation_input_tokens,
            snap.cache_read_input_tokens,
            snap.input_includes_cache,
        );
        // The child's spend belongs to the parent's session totals too: a
        // session that delegates most of its work would otherwise report a
        // fraction of what it actually spent. Routed through the hub because
        // the parent's `Session` is inside the agent loop for the whole turn.
        report_delegated_usage(
            sub_cfg.parent_session_id.as_deref(),
            &model,
            snap.steps,
            &usage,
        );

        let outcome = match run_result {
            Ok(()) if session.is_interrupted() => {
                // A shared interrupt (parent Esc, `tasks.stop`) ends the turn
                // with `Ok(())`: the child produced partial text and a
                // cancelled turn reason, which is not a completion. Reporting
                // `SubagentCompleted` here painted a stopped run as finished.
                if let Some(m) = &mirror {
                    let _ = m
                        .parent_event_tx
                        .send(AgentEvent::SubagentCancelled {
                            session_id: m.parent_session_id.clone(),
                            subagent_id: sub_cfg.agent_id.clone(),
                            reason: Some("interrupted".into()),
                        })
                        .await;
                }
                Err(anyhow::anyhow!("subagent run was cancelled"))
            }
            Ok(()) => {
                let mut result = extract_final_assistant_text(&session);
                if session.step_limit_reached {
                    result.push_str(&step_limit_continuation_note(&sub_cfg.agent_id, max_rounds));
                }
                persist_subagent_output(&sub_cfg, &result).await;
                if let Some(m) = &mirror {
                    let summary: String = result.chars().take(400).collect();
                    let _ = m
                        .parent_event_tx
                        .send(AgentEvent::SubagentCompleted {
                            session_id: m.parent_session_id.clone(),
                            subagent_id: sub_cfg.agent_id.clone(),
                            result_summary: summary,
                            usage: Some(usage),
                            model: Some(model.clone()),
                        })
                        .await;
                }
                Ok(result)
            }
            Err(e) => {
                if let Some(m) = &mirror {
                    let _ = m
                        .parent_event_tx
                        .send(AgentEvent::SubagentFailed {
                            session_id: m.parent_session_id.clone(),
                            subagent_id: sub_cfg.agent_id.clone(),
                            error: e.to_string(),
                        })
                        .await;
                }
                Err(e)
            }
        };

        // Worktree lifecycle (issues/subagent_issues.md #2): now that the run
        // has fully finished and its output/events were emitted, dispose of
        // the disposable git worktree, if this run had one. Resumed agents
        // get a fresh worktree (created from HEAD) on relaunch.
        kkagent_tools::git_worktree::cleanup_worktree(std::path::Path::new(&sub_cfg.working_dir))
            .await;

        outcome
    })
}

/// Appended to a subagent's result when it stopped because `[subagent]
/// max_rounds` cut the run short — see
/// [`kkagent_protocol::subagent::step_limit_continuation_note`].
pub(crate) use kkagent_protocol::subagent::step_limit_continuation_note;

/// Hand a finished child's token spend to the session that owns it.
///
/// Every delegation path (built-in profile, internal plugin agent) ends the
/// same way: the child has its own `UsageService`, the parent's `Session` is
/// inside the agent loop for the whole turn, and the hub is the process-wide
/// session-keyed channel between them. Without this the parent's `/usage`
/// totals silently omitted everything the delegated runs spent.
///
/// A child with no parent session (a nested manager, a standalone run) has
/// nobody to report to — nothing to do.
pub(crate) fn report_delegated_usage(
    parent_session_id: Option<&str>,
    model: &str,
    calls: u64,
    usage: &kkagent_protocol::TokenUsage,
) {
    let Some(parent_session_id) = parent_session_id else {
        return;
    };
    kkagent_tools::task_notify::global_hub().report_delegated_usage(
        parent_session_id,
        kkagent_tools::task_notify::DelegatedUsage {
            model: model.to_string(),
            calls,
            model_usage: usage.clone(),
        },
    );
}

/// Ensures pre-change file snapshots recorded by a subagent are reported back
/// to the root owning session on normal completion, error, or mid-turn abort.
pub(crate) struct DelegatedFileChangeGuard {
    child_session_id: String,
    root_session_id: String,
    sink: Arc<std::sync::Mutex<Vec<crate::session::runtime::FileChange>>>,
    armed: bool,
}

impl DelegatedFileChangeGuard {
    pub(crate) fn new(
        child_session_id: String,
        root_session_id: String,
        sink: Arc<std::sync::Mutex<Vec<crate::session::runtime::FileChange>>>,
    ) -> Self {
        Self {
            child_session_id,
            root_session_id,
            sink,
            armed: true,
        }
    }

    pub(crate) fn flush_and_disarm(&mut self) {
        if !self.armed {
            return;
        }
        self.armed = false;
        let hub = kkagent_tools::task_notify::global_hub();
        hub.unregister_delegated_checkpoint_root(&self.child_session_id);
        let changes: Vec<_> = match self.sink.lock() {
            Ok(mut guard) => std::mem::take(&mut *guard),
            Err(poisoned) => std::mem::take(&mut *poisoned.into_inner()),
        }
        .iter()
        .map(Session::file_change_to_delegated)
        .collect();
        hub.report_delegated_file_changes(&self.root_session_id, changes);
    }
}

impl Drop for DelegatedFileChangeGuard {
    fn drop(&mut self) {
        self.flush_and_disarm();
    }
}

fn profile_system_addon(profile: &str) -> String {
    match profile {
        "explore" => "\n\n# Subagent profile: explore\n\
You are a read-only explorer. Prefer Glob/Grep/Read. Do not modify files. \
Produce a structured map of findings with paths."
            .into(),
        "coder" => "\n\n# Subagent profile: coder\n\
You are an implementation agent. Make focused changes to existing files with Edit. \
Keep changes focused. Delegate only through the Agent tools and profiles exposed to you."
            .into(),
        _ => "\n\n# Subagent mode\n\
You are a focused subagent. Complete the assigned task thoroughly, use tools as needed, \
then finish with a concise report. Do not ask the user clarifying questions."
            .into(),
    }
}

async fn persist_subagent_output(cfg: &SubagentConfig, result: &str) {
    let dir = PathBuf::from(&cfg.working_dir)
        .join(".kkagent")
        .join("tasks");
    let _ = tokio::fs::create_dir_all(&dir).await;
    let path = dir.join(format!("{}.md", cfg.agent_id));
    let body = format!(
        "# Task {}\n\n**description:** {}\n**profile:** {}\n\n---\n\n{}\n",
        cfg.agent_id,
        cfg.description,
        cfg.profile.as_deref().unwrap_or("general"),
        result
    );
    let _ = tokio::fs::write(path, body).await;
}

pub(crate) fn extract_final_assistant_text(session: &Session) -> String {
    for msg in session.messages.iter().rev() {
        if msg.role != "assistant" {
            continue;
        }
        let mut text = String::new();
        for block in &msg.content {
            if let kkagent_llm::ChatContent::Text { text: t } = block {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(t);
            }
        }
        if !text.trim().is_empty() {
            return text;
        }
    }
    "(subagent finished with no text output)".into()
}

/// Remove delegation tools when a subagent at `depth` has no remaining
/// nesting budget under `max_depth` (any child it launches would exceed
/// the cap). This is the schema-level layer of the depth budget; the
/// launch-closure stamp is the runtime backstop.
fn prune_delegation_tools_at_depth(tools: &mut ToolRegistry, depth: u32, max_depth: u32) {
    if depth >= max_depth {
        tools.remove("Agent");
        tools.remove("AgentSwarm");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kkagent_tools::{Tool, ToolContext, ToolOutput, ToolRegistry};
    use serde_json::Value;

    struct StubTool(&'static str);

    #[async_trait::async_trait]
    impl Tool for StubTool {
        fn name(&self) -> &str {
            self.0
        }

        fn description(&self) -> &str {
            "stub"
        }

        fn parameters_schema(&self) -> Value {
            serde_json::json!({"type": "object", "properties": {}})
        }

        async fn execute(&self, _input: Value, _ctx: &ToolContext) -> anyhow::Result<ToolOutput> {
            Ok(ToolOutput::success("stub"))
        }
    }

    fn registry_with_delegation_tools() -> ToolRegistry {
        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(StubTool("Agent")));
        registry.register(Arc::new(StubTool("AgentSwarm")));
        registry.register(Arc::new(StubTool("Read")));
        registry
    }

    fn names(registry: &ToolRegistry) -> Vec<String> {
        let mut names: Vec<String> = registry
            .list()
            .iter()
            .map(|t| t.name().to_string())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn step_limit_note_names_the_agent_and_the_resume_route() {
        let note = step_limit_continuation_note("abc-123", 24);
        assert!(note.contains("max_rounds = 24"));
        assert!(note.contains("\"resume\": \"abc-123\""));
        // The marker is what `strip_step_limit_note` keys on.
        assert!(note.starts_with(kkagent_protocol::subagent::STEP_LIMIT_NOTE_MARKER));
    }

    #[test]
    fn delegation_tools_survive_while_budget_remains() {
        let mut registry = registry_with_delegation_tools();
        // depth 1 with max_depth 2: may still launch depth-2 children.
        prune_delegation_tools_at_depth(&mut registry, 1, 2);
        assert_eq!(names(&registry), vec!["Agent", "AgentSwarm", "Read"]);
    }

    #[test]
    fn delegation_tools_pruned_at_the_depth_cap() {
        let mut registry = registry_with_delegation_tools();
        // depth 2 with max_depth 2: any child would be depth 3 > cap.
        prune_delegation_tools_at_depth(&mut registry, 2, 2);
        assert_eq!(names(&registry), vec!["Read"]);
    }

    #[test]
    fn max_depth_one_makes_every_subagent_a_leaf() {
        let mut registry = registry_with_delegation_tools();
        prune_delegation_tools_at_depth(&mut registry, 1, 1);
        assert_eq!(names(&registry), vec!["Read"]);
    }

    #[test]
    fn subagent_bash_tool_inherits_sandbox_policy() {
        let mut cfg = AppConfig::default();
        cfg.sandbox.mode = "disabled".into();
        let mut explicit = kkagent_tools::sandbox::SandboxPolicy::default();
        explicit.mode = kkagent_tools::sandbox::SandboxMode::Workspace;
        explicit.network = false;
        explicit.extra_read_paths = vec![PathBuf::from("/tmp")];

        let tool = build_subagent_bash_tool(&cfg, Some(&explicit));
        assert_eq!(
            tool.sandbox_policy().mode,
            kkagent_tools::sandbox::SandboxMode::Workspace
        );
        assert!(!tool.sandbox_policy().network);
        assert_eq!(
            tool.sandbox_policy().extra_read_paths,
            vec![PathBuf::from("/tmp")]
        );
    }
}
