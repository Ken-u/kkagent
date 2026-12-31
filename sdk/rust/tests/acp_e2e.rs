use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use kkagent_host_sdk::{
    AcpHostClient, AcpHostClientOptions, AcpRpcError, AcpWorkerManager, AcpWorkerManagerOptions,
    ExtensionOverrides, HostLlmBatch, HostLlmEvent, HostLlmHandler, HostLlmNext, HostLlmStart,
    HostLlmStarted, HostLlmUsage, HostSessionMeta, HostToolApproval, HostToolSpec, MemoryHostStore,
    ToolCallRequest, ToolCallResult, ToolReviewDecision, ToolReviewMode, ToolReviewReply,
    ToolReviewSpec,
};
use serde_json::json;

fn find_kkagent_binary() -> Option<PathBuf> {
    if let Ok(env_bin) = std::env::var("KKAGENT_BIN") {
        let p = PathBuf::from(env_bin);
        if p.is_file() {
            return Some(p);
        }
    }
    let repo = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..");
    for rel in [
        "target/debug/kkagent",
        "target/debug/kkagent.exe",
        "target/release/kkagent",
        "target/release/kkagent.exe",
    ] {
        let p = repo.join(rel);
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

fn write_host_config(path: &Path, workspace_root: &Path) {
    let root_json = serde_json::to_string(&workspace_root.to_string_lossy().to_string()).unwrap();
    std::fs::write(
        path,
        format!(
            r#"default_model = "host-mock"
trusted_workspaces = [{root_json}]

[providers.host]
type = "host"

[models.host-mock]
provider = "host"
model = "mock-model"
max_context_size = 128000

[models.host-fast]
provider = "host"
model = "mock-fast"
max_context_size = 128000

[tools]
path_guard_mode = "strict"

[sandbox]
mode = "process"

[storage]
backend = "host"

[extensions]
load_project_instructions = false
load_hooks = false
load_plugins = false

[agent_roles.evaluator]
system_prompt = "You are a project evaluator."
prompt_mode = "replace"
tools = ["Read", "Write", "doclib_search"]
permission_mode = "auto"
"#
        ),
    )
    .unwrap();
}

struct ScriptedLlm {
    inner: Mutex<(u64, HashMap<String, Vec<HostLlmEvent>>)>,
}

impl ScriptedLlm {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new((1, HashMap::new())),
        })
    }
}

#[async_trait]
impl HostLlmHandler for ScriptedLlm {
    async fn start(&self, req: HostLlmStart) -> Result<HostLlmStarted, AcpRpcError> {
        let mut guard = self.inner.lock().unwrap();
        let id = guard.0;
        guard.0 += 1;
        let stream_id = format!("rs-stream-{id}");

        let last_blocks = req
            .messages
            .last()
            .and_then(|m| m.get("content"))
            .and_then(|c| c.as_array())
            .cloned()
            .unwrap_or_default();

        let mut tool_parts = Vec::new();
        let mut user_text = String::new();
        for b in &last_blocks {
            match b.get("type").and_then(|v| v.as_str()) {
                Some("tool_result") => {
                    let prefix = if b.get("is_error").and_then(|v| v.as_bool()).unwrap_or(false) {
                        "ERR"
                    } else {
                        "OK"
                    };
                    let content = b.get("content").and_then(|v| v.as_str()).unwrap_or("");
                    tool_parts.push(format!("{prefix}:{content}"));
                }
                Some("text") => {
                    if let Some(t) = b.get("text").and_then(|v| v.as_str()) {
                        user_text.push_str(t);
                    }
                }
                _ => {}
            }
        }

        let events = if !tool_parts.is_empty() {
            vec![
                HostLlmEvent::TextDelta {
                    text: format!("FINAL({})", tool_parts.join(" | ")),
                },
                HostLlmEvent::MessageEnd {
                    usage: HostLlmUsage {
                        input_tokens: 10,
                        output_tokens: 5,
                        ..Default::default()
                    },
                    stop_reason: Some("end_turn".into()),
                },
            ]
        } else if user_text.contains("HISTORY_CHECK") {
            vec![
                HostLlmEvent::TextDelta {
                    text: format!("HISTORY_LEN={}", req.messages.len()),
                },
                HostLlmEvent::MessageEnd {
                    usage: HostLlmUsage {
                        input_tokens: 10,
                        output_tokens: 4,
                        ..Default::default()
                    },
                    stop_reason: Some("end_turn".into()),
                },
            ]
        } else {
            let call_id = format!("call-{id}");
            let (name, args) = if user_text.contains("DENY_ME") {
                ("Write", json!({ "path": "blocked.txt", "content": "nope" }))
            } else {
                ("doclib_search", json!({ "query": user_text.trim() }))
            };
            vec![
                HostLlmEvent::ToolUseStart {
                    id: call_id.clone(),
                    name: name.into(),
                },
                HostLlmEvent::ToolUseInputDelta {
                    id: call_id.clone(),
                    delta: args.to_string(),
                },
                HostLlmEvent::ToolUseEnd { id: call_id },
                HostLlmEvent::MessageEnd {
                    usage: HostLlmUsage {
                        input_tokens: 10,
                        output_tokens: 8,
                        ..Default::default()
                    },
                    stop_reason: Some("tool_use".into()),
                },
            ]
        };

        guard.1.insert(stream_id.clone(), events);
        Ok(HostLlmStarted { stream_id })
    }

    async fn next(&self, req: HostLlmNext) -> Result<HostLlmBatch, AcpRpcError> {
        let mut guard = self.inner.lock().unwrap();
        let events = guard.1.remove(&req.stream_id).unwrap_or_default();
        Ok(HostLlmBatch { events, done: true })
    }
}

#[tokio::test]
async fn rust_acp_host_tools_review_and_storage_e2e() {
    let Some(binary) = find_kkagent_binary() else {
        eprintln!("skipping e2e: kkagent binary not built yet");
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let ws = root.join("ws-1");
    std::fs::create_dir_all(&ws).unwrap();
    let cfg = root.join("config.toml");
    write_host_config(&cfg, &root);

    let store = Arc::new(MemoryHostStore::new());
    let llm = ScriptedLlm::new();

    let mut env = HashMap::new();
    env.insert(
        "KKAGENT_HOME".into(),
        root.join("home").to_string_lossy().into_owned(),
    );
    let client = AcpHostClient::new(AcpHostClientOptions {
        binary: binary.to_string_lossy().into_owned(),
        config_path: Some(cfg.to_string_lossy().into_owned()),
        storage: Some("host".into()),
        env,
        store: Some(store),
        store_events: true,
        llm: Some(llm),
        on_tool_review: Some(Arc::new(|req| {
            Box::pin(async move {
                if req.name == "Write" {
                    ToolReviewReply {
                        decision: ToolReviewDecision::Deny,
                        reason: Some("blocked by rust host".into()),
                    }
                } else {
                    ToolReviewReply {
                        decision: ToolReviewDecision::Allow,
                        reason: None,
                    }
                }
            })
        })),
        ..Default::default()
    });

    client
        .register_tool(
            HostToolSpec {
                name: "doclib_search".into(),
                description: "Search docs".into(),
                input_schema: json!({"type": "object", "properties": {}}),
                read_only: true,
                approval: HostToolApproval::Host,
                timeout_secs: None,
            },
            Arc::new(|req: ToolCallRequest| {
                Box::pin(async move {
                    let q = req
                        .input
                        .get("query")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    let dir_name = Path::new(&req.cwd)
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("");
                    ToolCallResult::text(format!("rs-hit:{q}@{dir_name}"))
                })
            }),
        )
        .await;

    let init = client
        .initialize(None, Duration::from_secs(30))
        .await
        .unwrap();
    assert_eq!(
        init.host_capabilities
            .as_ref()
            .and_then(|c| c.protocol_version),
        Some(1)
    );

    let sess = client
        .session_new(
            &ws.to_string_lossy(),
            Some(HostSessionMeta {
                role: Some("evaluator".into()),
                tool_review: Some(ToolReviewSpec {
                    mode: ToolReviewMode::All,
                    timeout_secs: None,
                }),
                extensions: Some(ExtensionOverrides {
                    load_project_instructions: Some(false),
                    load_hooks: Some(false),
                    load_plugins: Some(false),
                }),
                ..Default::default()
            }),
            Vec::new(),
            Duration::from_secs(30),
        )
        .await
        .unwrap();
    let sid = sess["sessionId"].as_str().unwrap().to_string();

    let catalog = client.models_list(Duration::from_secs(10)).await.unwrap();
    assert!(
        catalog["models"].as_array().is_some_and(|m| m.len() >= 2),
        "expected >= 2 models: {catalog}"
    );
    let updated = client
        .session_set_config_option(&sid, "model", "host-fast", Duration::from_secs(10))
        .await
        .unwrap();
    assert!(updated["configOptions"].as_array().is_some_and(|opts| opts
        .iter()
        .any(|o| { o["category"] == "model" && o["currentValue"] == "host-fast" })));
    let thought = client
        .session_set_config_option(&sid, "thought_level", "high", Duration::from_secs(10))
        .await
        .unwrap();
    assert!(thought["configOptions"].as_array().is_some_and(|opts| opts
        .iter()
        .any(|o| { o["category"] == "thought_level" && o["currentValue"] == "high" })));

    let res = client
        .session_prompt(&sid, "proposal-rs", None, Some(Duration::from_secs(30)))
        .await
        .unwrap();
    assert_eq!(res.stop_reason, "end_turn");
    assert!(res.text.contains("rs-hit:proposal-rs@ws-1"), "{}", res.text);

    let denied = client
        .session_prompt(&sid, "DENY_ME", None, Some(Duration::from_secs(30)))
        .await
        .unwrap();
    assert!(!ws.join("blocked.txt").exists());
    assert!(
        denied.text.contains("blocked by rust host"),
        "{}",
        denied.text
    );

    client
        .session_close(&sid, Duration::from_secs(10))
        .await
        .unwrap();
    client.close().await;
}

#[tokio::test]
async fn rust_acp_worker_manager_isolation_and_reload() {
    let Some(binary) = find_kkagent_binary() else {
        eprintln!("skipping e2e: kkagent binary not built yet");
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let ws_root = root.join("workspaces");
    std::fs::create_dir_all(&ws_root).unwrap();
    let cfg = root.join("config.toml");
    write_host_config(&cfg, &ws_root);

    let store = Arc::new(MemoryHostStore::new());
    let llm = ScriptedLlm::new();
    let mut env = HashMap::new();
    env.insert(
        "KKAGENT_HOME".into(),
        root.join("home").to_string_lossy().into_owned(),
    );

    let mgr = AcpWorkerManager::new(AcpWorkerManagerOptions {
        client: AcpHostClientOptions {
            binary: binary.to_string_lossy().into_owned(),
            config_path: Some(cfg.to_string_lossy().into_owned()),
            env,
            store: Some(store),
            llm: Some(llm),
            ..Default::default()
        },
        workspace_root: Some(ws_root.clone()),
        max_workers: 4,
        ..Default::default()
    })
    .unwrap();

    mgr.register_tool(
        HostToolSpec {
            name: "doclib_search".into(),
            description: "Search docs".into(),
            input_schema: json!({"type": "object", "properties": {}}),
            read_only: true,
            approval: HostToolApproval::Host,
            timeout_secs: None,
        },
        Arc::new(|req: ToolCallRequest| {
            Box::pin(async move {
                let q = req
                    .input
                    .get("query")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let ns = Path::new(&req.cwd)
                    .parent()
                    .and_then(|p| p.file_name())
                    .and_then(|s| s.to_str())
                    .unwrap_or("");
                ToolCallResult::text(format!("ws={ns}:{q}"))
            })
        }),
    )
    .await;

    let meta = HostSessionMeta {
        role: Some("evaluator".into()),
        tool_allowlist: Some(vec!["Read".into(), "doclib_search".into()]),
        extensions: Some(ExtensionOverrides {
            load_project_instructions: Some(false),
            load_hooks: Some(false),
            load_plugins: Some(false),
        }),
        ..Default::default()
    };

    let (s_a, s_b) = tokio::try_join!(
        mgr.create_session(None, Some("user-a"), Some(meta.clone()), Vec::new()),
        mgr.create_session(None, Some("user-b"), Some(meta), Vec::new()),
    )
    .unwrap();
    assert_ne!(s_a.workspace, s_b.workspace);

    let (r_a, r_b) = tokio::try_join!(
        mgr.prompt(
            &s_a.session_id,
            "doc-A",
            None,
            Some(Duration::from_secs(30))
        ),
        mgr.prompt(
            &s_b.session_id,
            "doc-B",
            None,
            Some(Duration::from_secs(30))
        ),
    )
    .unwrap();
    assert!(r_a.text.contains("ws=user-a:doc-A"), "{}", r_a.text);
    assert!(r_b.text.contains("ws=user-b:doc-B"), "{}", r_b.text);

    mgr.suspend_worker(&s_a.session_id).await;
    let r_a2 = mgr
        .prompt(
            &s_a.session_id,
            "HISTORY_CHECK",
            None,
            Some(Duration::from_secs(30)),
        )
        .await
        .unwrap();
    assert!(r_a2.text.contains("HISTORY_LEN="), "{}", r_a2.text);

    mgr.close_session(&s_a.session_id, true).await;
    assert!(!s_a.workspace.exists());
    mgr.close_all().await;
}
