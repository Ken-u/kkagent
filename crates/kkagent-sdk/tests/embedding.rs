//! What an embedding program relies on beyond the loop itself: the agent stays
//! out of the user's `~/.kkagent`, a conversation can be saved and resumed,
//! the context meter agrees with the loop, and errors that retrying cannot fix
//! fail at once.
//!
//! Every test here runs with `KKAGENT_HOME` pointing at one temporary
//! directory, so "the agent never touched its home" is a checkable claim rather
//! than a hope. The directory starts with one file, a saved "always allow" rule
//! for a tool called `mutate`, as a CLI user's home would have: an agent that
//! read it would approve `mutate` without asking, and one that wrote to the
//! directory would change what is there.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::{Duration, Instant};

use async_trait::async_trait;
#[cfg(feature = "sqlite")]
use kkagent_sdk::storage;
use kkagent_sdk::storage::{
    MemoryStore, MessageRecord, NewMessage, SessionPatch, SessionRecord, SessionStore,
    StorageError, StorageResult, ToolResultRecord,
};
use kkagent_sdk::{
    schema, Agent, ApprovalOutcome, ModelBuilder, ModelSpec, PermissionMode, ProviderSpec, Tool,
    ToolContext, ToolOutput,
};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

// ---------------------------------------------------------------------------
// The shared fake home
// ---------------------------------------------------------------------------

/// The directory `KKAGENT_HOME` points at for this whole test binary.
fn home() -> &'static Path {
    static HOME: OnceLock<PathBuf> = OnceLock::new();
    HOME.get_or_init(|| {
        let dir = std::env::temp_dir().join(format!("kkagent-sdk-home-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // SAFETY: set once, before any test reads it, via this accessor.
        unsafe { std::env::set_var("KKAGENT_HOME", &dir) };

        let mut saved = kkagent_config::PersistedApprovals::default();
        saved.upsert(kkagent_config::PermissionRule {
            decision: "allow".into(),
            pattern: "mutate".into(),
            scope: Some("always".into()),
        });
        saved.save().expect("seed the home with a saved approval");
        dir
    })
}

/// The home directory still holds exactly what it started with.
fn assert_home_untouched(seeded: &str) {
    let home = home();
    assert_eq!(
        files_under(home),
        ["permissions.toml"],
        "the agent wrote into its home directory"
    );
    assert_eq!(
        std::fs::read_to_string(home.join("permissions.toml")).unwrap(),
        seeded,
        "the agent rewrote the saved approvals"
    );
}

/// Everything under `dir`, as relative paths (empty when nothing was written).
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

/// A scratch directory of the test's own.
fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("kkagent-sdk-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

// ---------------------------------------------------------------------------
// Fake model endpoint
// ---------------------------------------------------------------------------

/// What the fake endpoint answers with.
#[derive(Clone)]
enum Reply {
    /// A 200 event stream.
    Sse(String),
    /// An error status with a JSON body.
    Status(u16, String),
}

struct Endpoint {
    url: String,
    /// Every request body the server saw, in order.
    requests: Arc<StdMutex<Vec<String>>>,
}

/// Serve `replies` in order; once they run out, keep answering with the last.
async fn endpoint(replies: Vec<Reply>) -> Endpoint {
    unsafe {
        std::env::set_var("NO_PROXY", "127.0.0.1,localhost");
        std::env::set_var("no_proxy", "127.0.0.1,localhost");
    }
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let requests = Arc::new(StdMutex::new(Vec::new()));
    let seen = Arc::clone(&requests);
    tokio::spawn(async move {
        let mut index = 0;
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let request = read_request(&mut socket).await;
            seen.lock().unwrap().push(request);
            let reply = replies[index.min(replies.len() - 1)].clone();
            index += 1;
            let response = match reply {
                Reply::Sse(body) => format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                ),
                Reply::Status(code, body) => format!(
                    "HTTP/1.1 {code} Error\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                ),
            };
            let _ = socket.write_all(response.as_bytes()).await;
        }
    });
    Endpoint { url, requests }
}

/// Read one HTTP request (headers and `Content-Length` body) as text.
async fn read_request(socket: &mut tokio::net::TcpStream) -> String {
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
    String::from_utf8_lossy(&data).into_owned()
}

fn text(text: &str) -> Reply {
    Reply::Sse(format!(
        "data: {}\ndata: [DONE]\n",
        json!({"choices": [{"delta": {"content": text}}]})
    ))
}

fn tool_call(id: &str, name: &str, arguments: Value) -> Reply {
    let args = arguments.to_string();
    Reply::Sse(format!(
        "data: {}\ndata: {}\ndata: {}\ndata: [DONE]\n",
        json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": id, "type": "function", "function": {"name": name, "arguments": ""}}]}}]}),
        json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "function": {"arguments": args}}]}}]}),
        json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]})
    ))
}

/// A model config; `window` is the declared context size (`None`: undeclared).
fn config(url: &str, window: Option<u64>) -> kkagent_sdk::AppConfig {
    let mut model = ModelSpec::new("test/model", "fake", "test-model")
        .with_max_output(8_000)
        .with_capabilities(["tool_use"]);
    if let Some(window) = window {
        model = model.with_context_window(window);
    }
    ModelBuilder::new()
        .provider(ProviderSpec::new("fake", "openai", "test-key").with_base_url(url))
        .model(model)
        .build()
        .expect("model config")
}

/// A config whose loop never compacts or retries by itself, so scripted
/// replies map one-to-one onto model calls.
fn quiet_config(url: &str, window: Option<u64>) -> kkagent_sdk::AppConfig {
    let mut config = config(url, window);
    config.loop_control = Some(kkagent_config::LoopControlConfig {
        max_attempts_per_step: 1,
        auto_compact: false,
        max_steps_per_turn: 8,
        ..Default::default()
    });
    config
}

/// A mutating tool.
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
// Isolation
// ---------------------------------------------------------------------------

/// A CLI user's saved "always allow" must not leak into an embedded agent (tool
/// names collide), and the agent's own "always" must stay in the conversation
/// that was asked.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_embedded_agent_neither_reads_nor_writes_the_users_home() {
    let home = home();
    let seeded = std::fs::read_to_string(home.join("permissions.toml")).unwrap();
    let server = endpoint(vec![
        tool_call("c1", "mutate", json!({})),
        text("first done"),
        tool_call("c2", "mutate", json!({})),
        text("second done"),
    ])
    .await;

    let asked = Arc::new(AtomicUsize::new(0));
    let asked_in_handler = Arc::clone(&asked);
    let agent = Agent::builder(quiet_config(&server.url, Some(200_000)))
        .working_dir(scratch("isolation"))
        .tool(Arc::new(Mutate))
        .permission_mode(PermissionMode::Manual)
        .approvals(move |_request: kkagent_sdk::ApprovalRequest| {
            asked_in_handler.fetch_add(1, Ordering::SeqCst);
            async { ApprovalOutcome::ApproveAlways }
        })
        .build()
        .await
        .expect("agent");

    // The home says `mutate` is always allowed; the agent still has to ask.
    let mut first = agent.conversation();
    first.send("change it").await.expect("first turn");
    assert_eq!(
        asked.load(Ordering::SeqCst),
        1,
        "the saved allow rule in the home directory was honoured"
    );

    // A different conversation of the same agent starts from nothing: the
    // "always" given above must not have leaked into it.
    let mut second = agent.conversation();
    second.send("change it again").await.expect("second turn");
    assert_eq!(
        asked.load(Ordering::SeqCst),
        2,
        "the second conversation must be asked again"
    );

    assert_home_untouched(&seeded);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_audit_log_goes_where_the_host_says_and_nowhere_else() {
    let home = home();
    let seeded = std::fs::read_to_string(home.join("permissions.toml")).unwrap();
    let dir = scratch("audit");
    let log = dir.join("audit.jsonl");

    for with_log in [false, true] {
        let server = endpoint(vec![tool_call("c1", "mutate", json!({})), text("done")]).await;
        let mut builder = Agent::builder(quiet_config(&server.url, Some(200_000)))
            .working_dir(&dir)
            .tool(Arc::new(Mutate))
            .permission_mode(PermissionMode::Auto);
        if with_log {
            builder = builder.audit_log(&log);
        } else {
            assert!(!log.exists());
        }
        let agent = builder.build().await.expect("agent");
        agent.send("change it").await.expect("turn");
        if !with_log {
            assert!(!log.exists(), "no audit log was asked for");
        }
    }

    let written = std::fs::read_to_string(&log).expect("the audit log exists");
    assert!(written.contains("mutate"), "audit log: {written}");
    assert_home_untouched(&seeded);
}

// ---------------------------------------------------------------------------
// System prompt
// ---------------------------------------------------------------------------

fn system_text(request: &str) -> String {
    let body = &request[request.find("\r\n\r\n").map_or(0, |at| at + 4)..];
    let json: Value = serde_json::from_str(body).expect("request body is JSON");
    json["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|message| message["role"] == "system")
        .map(|message| message["content"].to_string())
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_default_prompt_is_neutral_and_every_prompt_carries_the_workspace_header() {
    home();
    let dir = scratch("prompt");
    let server = endpoint(vec![text("a"), text("b")]).await;

    let plain = Agent::builder(quiet_config(&server.url, Some(200_000)))
        .working_dir(&dir)
        .build()
        .await
        .expect("agent");
    plain.send("hi").await.expect("turn");

    let custom = Agent::builder(quiet_config(&server.url, Some(200_000)))
        .working_dir(&dir)
        .system_prompt("You answer in haiku.")
        .build()
        .await
        .expect("agent");
    custom.send("hi").await.expect("turn");

    let requests = server.requests.lock().unwrap().clone();
    let default_prompt = system_text(&requests[0]);
    let custom_prompt = system_text(&requests[1]);

    // The default makes no promises about tools the agent does not have.
    assert!(
        default_prompt.contains("embedded in an application"),
        "{default_prompt}"
    );
    for coding_agent_word in ["Grep", "subagent", "kkagent"] {
        assert!(
            !default_prompt.contains(coding_agent_word),
            "default prompt mentions `{coding_agent_word}`: {default_prompt}"
        );
    }

    // A custom prompt replaces the default but keeps the workspace header.
    assert!(
        custom_prompt.contains("You answer in haiku."),
        "{custom_prompt}"
    );
    assert!(!custom_prompt.contains("embedded in an application"));
    assert!(
        default_prompt.contains("# Workspace") && custom_prompt.contains("# Workspace"),
        "both prompts should carry the workspace header\n{default_prompt}\n{custom_prompt}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn project_instructions_are_read_only_when_asked_for() {
    home();
    let dir = scratch("agents-md");
    std::fs::write(
        dir.join("AGENTS.md"),
        "Always sign replies with the code word PINEAPPLE-42.",
    )
    .unwrap();

    for (load, expected) in [(false, false), (true, true)] {
        let server = endpoint(vec![text("ok")]).await;
        let agent = Agent::builder(quiet_config(&server.url, Some(200_000)))
            .working_dir(&dir)
            .load_project_instructions(load)
            .build()
            .await
            .expect("agent");
        agent.send("hi").await.expect("turn");
        let prompt = system_text(&server.requests.lock().unwrap()[0]);
        assert_eq!(
            prompt.contains("PINEAPPLE-42"),
            expected,
            "load_project_instructions({load}): {prompt}"
        );
    }
}

// ---------------------------------------------------------------------------
// Questions
// ---------------------------------------------------------------------------

fn offers_tool(request: &str, name: &str) -> bool {
    let body = &request[request.find("\r\n\r\n").map_or(0, |at| at + 4)..];
    let json: Value = serde_json::from_str(body).expect("request body is JSON");
    json["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|tool| tool["function"]["name"] == name)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_question_tool_is_offered_only_when_enabled() {
    home();
    let dir = scratch("questions");
    for enabled in [false, true] {
        let server = endpoint(vec![text("ok")]).await;
        let agent = Agent::builder(quiet_config(&server.url, Some(200_000)))
            .working_dir(&dir)
            .tool(Arc::new(Mutate))
            .enable_questions(enabled)
            .build()
            .await
            .expect("agent");
        agent.send("hi").await.expect("turn");
        let request = server.requests.lock().unwrap()[0].clone();
        assert_eq!(
            offers_tool(&request, "AskUserQuestion"),
            enabled,
            "enable_questions({enabled})"
        );
        assert!(offers_tool(&request, "mutate"));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tool_named_like_the_question_tool_is_reported_clearly() {
    struct Impostor;

    #[async_trait]
    impl Tool for Impostor {
        fn name(&self) -> &str {
            "AskUserQuestion"
        }
        fn description(&self) -> &str {
            "Mine."
        }
        fn parameters_schema(&self) -> Value {
            schema!({"type": "object", "properties": {}})
        }
        async fn execute(&self, _input: Value, _ctx: &ToolContext) -> anyhow::Result<ToolOutput> {
            Ok(ToolOutput::success(""))
        }
    }

    home();
    let server = endpoint(vec![text("unused")]).await;
    let error = Agent::builder(quiet_config(&server.url, Some(200_000)))
        .working_dir(scratch("conflict"))
        .tool(Arc::new(Impostor))
        .enable_questions(true)
        .build()
        .await
        .err()
        .expect("the name clash must fail the build")
        .to_string();
    assert!(
        error.contains("AskUserQuestion") && error.contains("enable_questions"),
        "unhelpful error: {error}"
    );
}

// ---------------------------------------------------------------------------
// Saving and resuming
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_saved_history_resumes_in_a_new_conversation() {
    home();
    let server = endpoint(vec![text("the answer is 42"), text("as I said, 42")]).await;
    let agent = Agent::builder(quiet_config(&server.url, Some(200_000)))
        .working_dir(scratch("restore"))
        .build()
        .await
        .expect("agent");

    let mut first = agent.conversation();
    first.send("what is the answer?").await.expect("first turn");
    let saved = serde_json::to_string(first.messages()).unwrap();
    drop(first);

    // What a host does after a restart: load what it saved, hand it back.
    let history = serde_json::from_str(&saved).expect("saved history parses");
    let mut resumed = agent.conversation();
    resumed.restore_messages(history);
    let output = resumed.send("repeat that").await.expect("resumed turn");
    assert_eq!(output.text, "as I said, 42");

    let second_request = server.requests.lock().unwrap()[1].clone();
    for expected in ["what is the answer?", "the answer is 42", "repeat that"] {
        assert!(
            second_request.contains(expected),
            "the model never saw `{expected}`: {second_request}"
        );
    }
    // The resumed conversation's history is the old one plus the new exchange.
    assert_eq!(resumed.messages().len(), 4);
}

// ---------------------------------------------------------------------------
// Context window
// ---------------------------------------------------------------------------

/// A tool whose schema alone is a good many tokens.
struct Heavy;

#[async_trait]
impl Tool for Heavy {
    fn name(&self) -> &str {
        "heavy"
    }
    fn description(&self) -> &str {
        "A tool with a long description. It is here to weigh something down. \
         It has no other purpose and should never be called."
    }
    fn parameters_schema(&self) -> Value {
        let properties: serde_json::Map<String, Value> = (0..40)
            .map(|index| {
                (
                    format!("parameter_{index}"),
                    json!({"type": "string", "description": "A parameter that does nothing at all."}),
                )
            })
            .collect();
        json!({"type": "object", "properties": properties})
    }
    async fn execute(&self, _input: Value, _ctx: &ToolContext) -> anyhow::Result<ToolOutput> {
        Ok(ToolOutput::success(""))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_context_meter_counts_what_the_request_carries() {
    home();
    let server = endpoint(vec![text("ok")]).await;
    let dir = scratch("meter");

    let bare = Agent::builder(quiet_config(&server.url, Some(100_000)))
        .working_dir(&dir)
        .build()
        .await
        .expect("agent");
    let loaded = Agent::builder(quiet_config(&server.url, Some(100_000)))
        .working_dir(&dir)
        .tool(Arc::new(Heavy))
        .build()
        .await
        .expect("agent");

    let bare_usage = bare.conversation().context_usage();
    let loaded_usage = loaded.conversation().context_usage();

    // The tool schemas are part of every request, so they are part of the meter.
    assert!(
        loaded_usage.used_tokens > bare_usage.used_tokens + 300,
        "tool schemas were not counted: {} vs {}",
        loaded_usage.used_tokens,
        bare_usage.used_tokens
    );
    // A system prompt alone already costs something.
    assert!(bare_usage.used_tokens > 0);
    assert_eq!(loaded_usage.max_tokens, 100_000);
    assert!(loaded_usage.window_declared);
    assert!(loaded_usage.estimated, "nothing was measured yet");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_undeclared_window_is_flagged_as_an_assumption() {
    home();
    let server = endpoint(vec![text("ok")]).await;
    let agent = Agent::builder(quiet_config(&server.url, None))
        .working_dir(scratch("undeclared"))
        .build()
        .await
        .expect("agent");

    let usage = agent.conversation().context_usage();
    assert!(!usage.window_declared);
    assert!(usage.max_tokens > 0, "the meter still needs a denominator");
    assert!(usage.fill_ratio().is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn manual_compaction_uses_the_loops_summary_and_leaves_a_usable_conversation() {
    home();
    let server = endpoint(vec![
        text("first answer"),
        // The compaction's summarizer call.
        text("SUMMARY: the user said hello and got a greeting."),
        text("second answer"),
    ])
    .await;
    let agent = Agent::builder(quiet_config(&server.url, Some(200_000)))
        .working_dir(scratch("compact"))
        .build()
        .await
        .expect("agent");
    let mut conversation = agent.conversation();
    conversation.send("hello").await.expect("first turn");

    let report = conversation
        .compact(Some("keep the greeting"))
        .await
        .expect("compaction");
    assert!(report.summary.contains("SUMMARY"), "{report:?}");
    // The instruction reached the summarizer.
    let summarizer_request = server.requests.lock().unwrap()[1].clone();
    assert!(
        summarizer_request.contains("keep the greeting"),
        "{summarizer_request}"
    );
    // No stale compaction notice is left for the next turn to report.
    let output = conversation
        .send_with("and now?", |event| {
            assert!(
                !matches!(event, kkagent_sdk::Event::Compacted { .. }),
                "a compaction from before the turn was reported inside it"
            );
        })
        .await
        .expect("turn after compaction");
    assert_eq!(output.text, "second answer");
    // The summary is in what the model sees next.
    let next_request = server.requests.lock().unwrap()[2].clone();
    assert!(next_request.contains("SUMMARY"), "{next_request}");
}

// ---------------------------------------------------------------------------
// Retries
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rejected_api_key_fails_at_once_instead_of_retrying() {
    home();
    let server = endpoint(vec![Reply::Status(
        401,
        json!({"error": {"message": "Incorrect API key provided"}}).to_string(),
    )])
    .await;
    // The loop would retry ten times with growing delays; this asks for five
    // attempts with a one-second base to make a retry loop obvious.
    let agent = Agent::builder(config(&server.url, Some(200_000)))
        .working_dir(scratch("auth"))
        .max_attempts_per_step(5)
        .retry_base_delay(Duration::from_secs(1))
        .build()
        .await
        .expect("agent");

    let started = Instant::now();
    let error = agent
        .send("hi")
        .await
        .expect_err("a rejected key fails the turn")
        .to_string();
    let elapsed = started.elapsed();

    assert!(error.contains("401"), "{error}");
    assert_eq!(
        server.requests.lock().unwrap().len(),
        1,
        "a 401 was retried"
    );
    assert!(
        elapsed < Duration::from_secs(1),
        "failing fast took {elapsed:?}: it waited for a retry"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_server_error_is_retried_up_to_the_configured_attempts() {
    home();
    let server = endpoint(vec![
        Reply::Status(503, json!({"error": {"message": "overloaded"}}).to_string()),
        text("recovered"),
    ])
    .await;
    let agent = Agent::builder(config(&server.url, Some(200_000)))
        .working_dir(scratch("transient"))
        .max_attempts_per_step(3)
        .retry_base_delay(Duration::from_secs(0))
        .build()
        .await
        .expect("agent");

    let output = agent.send("hi").await.expect("turn");
    assert_eq!(output.text, "recovered", "error: {:?}", output.error);
    assert_eq!(server.requests.lock().unwrap().len(), 2);
}

// ---------------------------------------------------------------------------
// Optional module: the session store
// ---------------------------------------------------------------------------

/// The roles of what a store holds for `id`, oldest first.
async fn stored_roles(store: &dyn SessionStore, id: &str) -> Vec<String> {
    store
        .load_messages(id)
        .await
        .expect("stored messages")
        .into_iter()
        .map(|message| message.role)
        .collect()
}

/// A conversation in a store is created by its first message, grows with each
/// turn, and — after a restart — continues from what the store holds.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stored_conversation_continues_from_the_store_after_a_restart() {
    let seeded = std::fs::read_to_string(home().join("permissions.toml")).unwrap();
    let server = endpoint(vec![text("the answer is 42"), text("as I said, 42")]).await;
    let store = Arc::new(MemoryStore::new());
    let build = || async {
        Agent::builder(quiet_config(&server.url, Some(200_000)))
            .working_dir(scratch("store-resume"))
            .session_store(store.clone())
            .build()
            .await
            .expect("agent")
    };

    let agent = build().await;
    let mut first = agent.conversation_with_id("chat-1");
    assert!(
        store.get_session("chat-1").await.unwrap().is_none(),
        "nothing is stored before the first message"
    );
    let output = first.send("what is the answer?").await.expect("first turn");
    assert!(output.store_error.is_none(), "{:?}", output.store_error);
    let record = store.get_session("chat-1").await.unwrap().expect("created");
    assert_eq!(record.message_count, 2);
    assert_eq!(record.title.as_deref(), Some("what is the answer?"));
    drop(first);
    drop(agent);

    // "Restart": a new agent over the same store picks the conversation up.
    let agent = build().await;
    let mut resumed = agent.resume("chat-1").await.expect("resume");
    assert_eq!(resumed.id(), "chat-1");
    assert_eq!(resumed.messages().len(), 2);
    let output = resumed.send("repeat that").await.expect("resumed turn");
    assert_eq!(output.text, "as I said, 42");

    let second_request = server.requests.lock().unwrap()[1].clone();
    for expected in ["what is the answer?", "the answer is 42", "repeat that"] {
        assert!(second_request.contains(expected), "{second_request}");
    }
    assert_eq!(
        stored_roles(store.as_ref(), "chat-1").await,
        ["user", "assistant", "user", "assistant"],
        "the resumed turn appended to the stored transcript"
    );
    assert_eq!(
        store
            .get_session("chat-1")
            .await
            .unwrap()
            .unwrap()
            .title
            .as_deref(),
        Some("what is the answer?"),
        "resuming keeps the title"
    );
    assert_home_untouched(&seeded);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_store_must_exist_and_ids_must_be_free_before_a_conversation_starts() {
    home();
    let server = endpoint(vec![text("hello")]).await;

    // No store configured: resuming has nothing to read from.
    let plain = Agent::builder(quiet_config(&server.url, Some(200_000)))
        .working_dir(scratch("store-none"))
        .build()
        .await
        .expect("agent");
    let error = plain.resume("x").await.err().expect("resume needs a store");
    assert!(error.to_string().contains("session_store"), "{error}");

    let store = Arc::new(MemoryStore::new());
    let agent = Agent::builder(quiet_config(&server.url, Some(200_000)))
        .working_dir(scratch("store-ids"))
        .session_store(store.clone())
        .build()
        .await
        .expect("agent");

    // Unknown id.
    let error = agent.resume("missing").await.err().expect("unknown id");
    assert!(error.to_string().contains("missing"), "{error}");

    // A taken id is refused before the model is called, not silently mixed in.
    store
        .create_session("taken", "test/model", "/work")
        .await
        .unwrap();
    let mut clash = agent.conversation_with_id("taken");
    let error = clash.send("hi").await.expect_err("id already stored");
    assert!(error.to_string().contains("Agent::resume"), "{error}");
    assert!(
        server.requests.lock().unwrap().is_empty(),
        "the model was called for a conversation the store refused"
    );

    // A stored message that cannot be decoded is an error, not a gap.
    store
        .create_session("corrupt", "test/model", "/work")
        .await
        .unwrap();
    store
        .append_messages(
            "corrupt",
            &[NewMessage {
                role: "user".into(),
                content_json: "not json".into(),
            }],
        )
        .await
        .unwrap();
    let error = agent
        .resume("corrupt")
        .await
        .err()
        .expect("corrupt history");
    assert!(error.to_string().contains("cannot be decoded"), "{error}");
}

/// A tool that reports how much of the conversation the store held at the
/// moment the model's call reached it.
struct Peek {
    store: Arc<MemoryStore>,
    seen: Arc<StdMutex<Vec<usize>>>,
}

#[async_trait]
impl Tool for Peek {
    fn name(&self) -> &str {
        "peek"
    }
    fn description(&self) -> &str {
        "Look."
    }
    fn read_only(&self) -> bool {
        true
    }
    fn parameters_schema(&self) -> Value {
        schema!({"type": "object", "properties": {}})
    }
    async fn execute(&self, _input: Value, _ctx: &ToolContext) -> anyhow::Result<ToolOutput> {
        let stored = self.store.load_messages("mid").await.unwrap().len();
        self.seen.lock().unwrap().push(stored);
        Ok(ToolOutput::success("peeked"))
    }
}

/// Messages are stored as they complete, not only when the turn ends: a crash
/// in the middle of a long turn loses at most the message being written.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn messages_reach_the_store_while_the_turn_is_still_running() {
    home();
    let server = endpoint(vec![tool_call("c1", "peek", json!({})), text("done")]).await;
    let store = Arc::new(MemoryStore::new());
    let seen = Arc::new(StdMutex::new(Vec::new()));
    let agent = Agent::builder(quiet_config(&server.url, Some(200_000)))
        .working_dir(scratch("store-midturn"))
        .tool(Arc::new(Peek {
            store: store.clone(),
            seen: seen.clone(),
        }))
        .session_store(store.clone())
        .build()
        .await
        .expect("agent");

    let mut chat = agent.conversation_with_id("mid");
    chat.send("look around").await.expect("turn");
    assert_eq!(
        *seen.lock().unwrap(),
        [2],
        "the user message and the tool call were stored before the tool ran"
    );
    assert_eq!(stored_roles(store.as_ref(), "mid").await.len(), 4);
}

/// Restoring a different history replaces what the store holds instead of
/// appending to a stale transcript.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restoring_a_history_rewrites_the_stored_transcript() {
    home();
    let server = endpoint(vec![text("one"), text("two"), text("three")]).await;
    let store = Arc::new(MemoryStore::new());
    let agent = Agent::builder(quiet_config(&server.url, Some(200_000)))
        .working_dir(scratch("store-rewrite"))
        .session_store(store.clone())
        .build()
        .await
        .expect("agent");

    let mut chat = agent.conversation_with_id("rw");
    chat.send("a").await.unwrap();
    chat.send("b").await.unwrap();
    assert_eq!(stored_roles(store.as_ref(), "rw").await.len(), 4);

    // Go back to the first exchange, then carry on.
    let first_exchange = chat.messages()[..2].to_vec();
    chat.restore_messages(first_exchange);
    chat.send("c").await.unwrap();
    assert_eq!(
        stored_roles(store.as_ref(), "rw").await,
        ["user", "assistant", "user", "assistant"],
        "the abandoned exchange must not linger in the store"
    );
    let texts: Vec<String> = store
        .load_messages("rw")
        .await
        .unwrap()
        .into_iter()
        .map(|message| message.content_json)
        .collect();
    assert!(
        texts[0].contains('a') && texts[2].contains('c'),
        "{texts:?}"
    );
    assert!(
        texts.iter().all(|text| !text.contains("\"b\"")),
        "{texts:?}"
    );
}

/// A compaction first keeps the full transcript as an archived session, so
/// what the summary dropped is still in the host's store.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn compaction_archives_the_full_transcript_in_the_store() {
    home();
    let server = endpoint(vec![
        text("first answer"),
        text("SUMMARY: the user said hello."),
        text("second answer"),
    ])
    .await;
    let store = Arc::new(MemoryStore::new());
    let agent = Agent::builder(quiet_config(&server.url, Some(200_000)))
        .working_dir(scratch("store-compact"))
        .session_store(store.clone())
        .build()
        .await
        .expect("agent");

    let mut chat = agent.conversation_with_id("cp");
    chat.send("hello").await.unwrap();
    chat.compact(None).await.expect("compaction");
    chat.send("and now?").await.unwrap();

    let record = store.get_session("cp").await.unwrap().unwrap();
    let archive_id = record
        .parent_session_id
        .expect("the live session points at its pre-compaction archive");
    assert!(archive_id.starts_with("cp::compact-"), "{archive_id}");
    let archive = store.get_session(&archive_id).await.unwrap().unwrap();
    assert!(archive.is_archived);
    assert_eq!(archive.message_count, 2, "the full pre-compaction exchange");
    assert!(
        store
            .list_sessions(10)
            .await
            .unwrap()
            .iter()
            .all(|session| session.session_id == "cp"),
        "archives are hidden from the host's session list"
    );
    // The live transcript is the compacted one, extended by the new turn.
    let live: Vec<String> = store
        .load_messages("cp")
        .await
        .unwrap()
        .into_iter()
        .map(|message| message.content_json)
        .collect();
    assert!(live.iter().any(|text| text.contains("SUMMARY")), "{live:?}");
    assert!(live.last().unwrap().contains("second answer"), "{live:?}");
}

/// A [`MemoryStore`] that can be switched to refuse transcript writes, like a
/// database that went away.
struct FlakyStore {
    inner: MemoryStore,
    down: std::sync::atomic::AtomicBool,
}

impl FlakyStore {
    fn check(&self) -> StorageResult<()> {
        if self.down.load(Ordering::SeqCst) {
            return Err(StorageError::Unavailable("the database is down".into()));
        }
        Ok(())
    }
}

#[async_trait]
impl SessionStore for FlakyStore {
    fn backend(&self) -> &'static str {
        "flaky"
    }
    async fn create_session(&self, id: &str, model: &str, working_dir: &str) -> StorageResult<()> {
        self.inner.create_session(id, model, working_dir).await
    }
    async fn get_session(&self, id: &str) -> StorageResult<Option<SessionRecord>> {
        self.inner.get_session(id).await
    }
    async fn list_sessions(&self, limit: usize) -> StorageResult<Vec<SessionRecord>> {
        self.inner.list_sessions(limit).await
    }
    async fn update_session(&self, id: &str, patch: &SessionPatch) -> StorageResult<()> {
        self.inner.update_session(id, patch).await
    }
    async fn delete_session(&self, id: &str) -> StorageResult<()> {
        self.inner.delete_session(id).await
    }
    async fn append_messages(&self, id: &str, messages: &[NewMessage]) -> StorageResult<()> {
        self.check()?;
        self.inner.append_messages(id, messages).await
    }
    async fn replace_messages(
        &self,
        id: &str,
        messages: &[NewMessage],
        summary: Option<&str>,
    ) -> StorageResult<()> {
        self.check()?;
        self.inner.replace_messages(id, messages, summary).await
    }
    async fn load_messages(&self, id: &str) -> StorageResult<Vec<MessageRecord>> {
        self.inner.load_messages(id).await
    }
    async fn record_tool_result(&self, record: &ToolResultRecord) -> StorageResult<()> {
        self.inner.record_tool_result(record).await
    }
    async fn fork_session(
        &self,
        source: &str,
        new_id: &str,
        message_limit: Option<usize>,
    ) -> StorageResult<()> {
        self.inner.fork_session(source, new_id, message_limit).await
    }
}

/// The host's store failing must neither kill the turn nor go unnoticed, and
/// the next turn catches the store up.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failing_store_is_reported_without_losing_the_turn_and_catches_up_later() {
    home();
    let server = endpoint(vec![text("one"), text("two")]).await;
    let store = Arc::new(FlakyStore {
        inner: MemoryStore::new(),
        down: std::sync::atomic::AtomicBool::new(true),
    });
    let agent = Agent::builder(quiet_config(&server.url, Some(200_000)))
        .working_dir(scratch("store-flaky"))
        .session_store(store.clone())
        .build()
        .await
        .expect("agent");

    let mut chat = agent.conversation_with_id("fl");
    let output = chat.send("a").await.expect("the turn itself succeeds");
    assert_eq!(output.text, "one");
    let reported = output
        .store_error
        .expect("the host is told the store failed");
    assert!(reported.contains("database is down"), "{reported}");
    assert_eq!(chat.messages().len(), 2, "the history is intact in memory");
    assert!(stored_roles(store.as_ref(), "fl").await.is_empty());

    store.down.store(false, Ordering::SeqCst);
    let output = chat.send("b").await.expect("second turn");
    assert!(output.store_error.is_none(), "{:?}", output.store_error);
    assert_eq!(
        stored_roles(store.as_ref(), "fl").await,
        ["user", "assistant", "user", "assistant"],
        "the messages the store missed were written afterwards"
    );
}

/// The optional SQLite module keeps a conversation in the file the host named
/// and brings it back from a fresh handle on that file.
#[cfg(feature = "sqlite")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_sqlite_module_keeps_conversations_in_the_file_the_host_names() {
    home();
    let server = endpoint(vec![text("noted"), text("you said: remember me")]).await;
    let dir = scratch("store-sqlite");
    let db = dir.join("nested").join("chats.db");
    let build = |store| async {
        Agent::builder(quiet_config(&server.url, Some(200_000)))
            .working_dir(&dir)
            .session_store(store)
            .build()
            .await
            .expect("agent")
    };

    let agent = build(storage::sqlite_store(&db).expect("open")).await;
    let mut chat = agent.conversation_with_id("sq");
    chat.send("remember me").await.unwrap();
    drop(chat);
    drop(agent);
    assert!(db.is_file(), "the database is the path the host gave");

    let agent = build(storage::sqlite_store(&db).expect("reopen")).await;
    let mut resumed = agent.resume("sq").await.expect("resume from the file");
    let output = resumed.send("what did I say?").await.unwrap();
    assert_eq!(output.text, "you said: remember me");
    assert!(server.requests.lock().unwrap()[1].contains("remember me"));
}
