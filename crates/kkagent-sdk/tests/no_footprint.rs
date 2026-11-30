//! The SDK core owns no peripherals: no session records, no database, no
//! permission rules, no audit log. Whatever it writes is an opt-in module at a
//! path the host chose, and a plain conversation writes nothing at all.
//!
//! This is checked by running whole conversations (a tool call through the
//! approval handler, a compaction, a history restore) with every place a
//! library might drop a file pointed at an empty directory of its own — the
//! home directory, the OS temp directory, `KKAGENT_HOME`, the XDG dirs and the
//! host's working directory — and asserting that all of them are still empty
//! afterwards. A single test: the environment is process-wide, so the
//! scenarios run one after another under it.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use kkagent_sdk::{
    schema, storage, Agent, ApprovalOutcome, CompactionPolicy, ModelBuilder, ModelSpec,
    PermissionMode, ProviderSpec, Tool, ToolContext, ToolOutput,
};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// Every directory a library could write into without being told to.
struct Sandbox {
    root: PathBuf,
    home: PathBuf,
    tmp: PathBuf,
    kkagent_home: PathBuf,
    xdg: PathBuf,
    work: PathBuf,
}

impl Sandbox {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("kkagent-footprint-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let dir = |name: &str| {
            let path = root.join(name);
            std::fs::create_dir_all(&path).unwrap();
            path
        };
        let sandbox = Self {
            home: dir("home"),
            tmp: dir("tmp"),
            kkagent_home: dir("kkagent-home"),
            xdg: dir("xdg"),
            work: dir("work"),
            root,
        };
        // SAFETY: called first thing in the only test of this binary, before
        // any thread other than the test harness's own exists.
        unsafe {
            for key in ["HOME", "USERPROFILE", "APPDATA", "LOCALAPPDATA"] {
                std::env::set_var(key, &sandbox.home);
            }
            for key in ["TMPDIR", "TMP", "TEMP"] {
                std::env::set_var(key, &sandbox.tmp);
            }
            std::env::set_var("KKAGENT_HOME", &sandbox.kkagent_home);
            for key in [
                "XDG_CONFIG_HOME",
                "XDG_DATA_HOME",
                "XDG_CACHE_HOME",
                "XDG_STATE_HOME",
            ] {
                std::env::set_var(key, &sandbox.xdg);
            }
            std::env::set_var("NO_PROXY", "127.0.0.1,localhost");
            std::env::set_var("no_proxy", "127.0.0.1,localhost");
        }
        sandbox
    }

    /// Everything the library was not told to write that exists now.
    fn stray_files(&self) -> Vec<String> {
        let mut found = Vec::new();
        for dir in [
            &self.home,
            &self.tmp,
            &self.kkagent_home,
            &self.xdg,
            &self.work,
        ] {
            for file in files_under(dir) {
                found.push(format!(
                    "{}/{file}",
                    dir.strip_prefix(&self.root).unwrap().display()
                ));
            }
        }
        found
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn files_under(dir: &Path) -> Vec<String> {
    fn walk(dir: &Path, root: &Path, out: &mut Vec<String>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            out.push(path.strip_prefix(root).unwrap().display().to_string());
            if path.is_dir() {
                walk(&path, root, out);
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, dir, &mut out);
    out.sort();
    out
}

// ---------------------------------------------------------------------------
// Fake model endpoint
// ---------------------------------------------------------------------------

/// Serve `bodies` (SSE event streams) in order, then repeat the last one.
async fn endpoint(bodies: Vec<String>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let mut index = 0;
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            read_request(&mut socket).await;
            let body = &bodies[index.min(bodies.len() - 1)];
            index += 1;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = socket.write_all(response.as_bytes()).await;
        }
    });
    url
}

async fn read_request(socket: &mut tokio::net::TcpStream) {
    let mut data = Vec::new();
    let mut chunk = [0_u8; 8192];
    while let Ok(read) = socket.read(&mut chunk).await {
        if read == 0 {
            break;
        }
        data.extend_from_slice(&chunk[..read]);
        let text = String::from_utf8_lossy(&data);
        let Some(split) = text.find("\r\n\r\n") else {
            continue;
        };
        let wanted = text[..split]
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().ok())?
            })
            .unwrap_or(0);
        if data.len() >= split + 4 + wanted {
            break;
        }
    }
}

fn text(text: &str) -> String {
    format!(
        "data: {}\ndata: [DONE]\n",
        json!({"choices": [{"delta": {"content": text}}]})
    )
}

fn tool_call(id: &str, name: &str) -> String {
    format!(
        "data: {}\ndata: {}\ndata: {}\ndata: [DONE]\n",
        json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": id, "type": "function", "function": {"name": name, "arguments": ""}}]}}]}),
        json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "function": {"arguments": "{}"}}]}}]}),
        json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]})
    )
}

fn config(url: &str) -> kkagent_sdk::AppConfig {
    ModelBuilder::new()
        .provider(ProviderSpec::new("fake", "openai", "test-key").with_base_url(url))
        .model(
            ModelSpec::new("test/model", "fake", "test-model")
                .with_max_output(8_000)
                .with_context_window(200_000)
                .with_capabilities(["tool_use"]),
        )
        .build()
        .expect("model config")
}

struct Mutate;

#[async_trait]
impl Tool for Mutate {
    fn name(&self) -> &str {
        "mutate"
    }
    fn description(&self) -> &str {
        "Change something."
    }
    fn parameters_schema(&self) -> Value {
        schema!({"type": "object", "properties": {}})
    }
    async fn execute(&self, _input: Value, _ctx: &ToolContext) -> anyhow::Result<ToolOutput> {
        Ok(ToolOutput::success("mutated"))
    }
}

// ---------------------------------------------------------------------------

/// One full conversation: a tool call through the approval handler, a
/// manual compaction, a history restore and a further turn.
async fn run_conversation(agent: &Arc<Agent>) {
    let mut chat = agent.conversation();
    let output = chat.send("change it").await.expect("first turn");
    assert_eq!(output.text, "done");
    assert!(output.store_error.is_none(), "{:?}", output.store_error);
    chat.compact(None).await.expect("compaction");
    let history = chat.messages().to_vec();
    chat.restore_messages(history);
    chat.send("and again").await.expect("turn after restore");
}

fn scripted_replies() -> Vec<String> {
    vec![
        tool_call("c1", "mutate"),
        text("done"),
        // The compaction's summarizer call.
        text("SUMMARY: a change was made."),
        text("again"),
    ]
}

fn agent_builder(url: &str, work: &Path) -> kkagent_sdk::AgentBuilder {
    Agent::builder(config(url))
        .working_dir(work)
        .tool(Arc::new(Mutate))
        .permission_mode(PermissionMode::Manual)
        .compaction(CompactionPolicy::manual_only())
        .approvals(|_request: kkagent_sdk::ApprovalRequest| async {
            ApprovalOutcome::ApproveAlways
        })
}

#[test]
fn a_conversation_writes_nothing_unless_the_host_opts_in_and_says_where() {
    let sandbox = Sandbox::new();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();

    runtime.block_on(async {
        // 1. Defaults: not a single file, anywhere.
        let url = endpoint(scripted_replies()).await;
        let agent = agent_builder(&url, &sandbox.work)
            .build()
            .await
            .expect("agent");
        run_conversation(&agent).await;
        drop(agent);
        assert_eq!(
            sandbox.stray_files(),
            Vec::<String>::new(),
            "the default configuration wrote files"
        );

        // 2. `data_dir` only says where scratch files would go; a conversation
        //    that needs none still leaves it uncreated.
        let url = endpoint(scripted_replies()).await;
        let data_dir = sandbox.root.join("data");
        let agent = agent_builder(&url, &sandbox.work)
            .data_dir(&data_dir)
            .build()
            .await
            .expect("agent");
        run_conversation(&agent).await;
        drop(agent);
        assert!(!data_dir.exists(), "data_dir was created for nothing");
        assert_eq!(sandbox.stray_files(), Vec::<String>::new());

        // 3. An in-memory session store is still just memory.
        let url = endpoint(scripted_replies()).await;
        let memory = Arc::new(storage::MemoryStore::new());
        let agent = agent_builder(&url, &sandbox.work)
            .session_store(memory.clone())
            .build()
            .await
            .expect("agent");
        run_conversation(&agent).await;
        drop(agent);
        assert_eq!(sandbox.stray_files(), Vec::<String>::new());
        let stored = storage::SessionStore::list_sessions(memory.as_ref(), 10)
            .await
            .unwrap();
        assert_eq!(stored.len(), 1, "the conversation reached the store");

        // 4. The SQLite module writes the file the host named, and only that
        //    file (plus the sidecars SQLite keeps next to it).
        #[cfg(feature = "sqlite")]
        {
            let url = endpoint(scripted_replies()).await;
            let store_dir = sandbox.root.join("host-owned").join("db");
            let store = storage::sqlite_store(store_dir.join("sessions.db")).expect("sqlite store");
            let agent = agent_builder(&url, &sandbox.work)
                .session_store(store)
                .build()
                .await
                .expect("agent");
            run_conversation(&agent).await;
            drop(agent);
            assert_eq!(
                sandbox.stray_files(),
                Vec::<String>::new(),
                "the sqlite module wrote outside the path it was given"
            );
            let written = files_under(&store_dir);
            assert!(
                written.iter().any(|name| name == "sessions.db"),
                "the database file was not created: {written:?}"
            );
            assert!(
                written.iter().all(|name| name.starts_with("sessions.")),
                "unexpected files next to the database: {written:?}"
            );
        }
    });
}
