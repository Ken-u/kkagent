//! End-to-end tests for the SDK: a real agent loop driven against a local fake
//! OpenAI-compatible endpoint. No network, no API key.

use std::sync::{Arc, Mutex as StdMutex};

use async_trait::async_trait;
use kkagent_sdk::{
    schema, Agent, ApprovalOutcome, Event, ModelBuilder, ModelSpec, PermissionMode, ProviderSpec,
    Tool, ToolContext, ToolOutput,
};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// A tool that echoes its argument and records it was called.
struct Echo {
    calls: Arc<StdMutex<Vec<String>>>,
}

#[async_trait]
impl Tool for Echo {
    fn name(&self) -> &str {
        "echo"
    }

    fn description(&self) -> &str {
        "Echo back the given text."
    }

    fn read_only(&self) -> bool {
        true
    }

    fn parameters_schema(&self) -> Value {
        schema!({
            "type": "object",
            "properties": {"text": {"type": "string"}},
            "required": ["text"]
        })
    }

    async fn execute(&self, input: Value, _ctx: &ToolContext) -> anyhow::Result<ToolOutput> {
        let text = input
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        self.calls.lock().unwrap().push(text.clone());
        Ok(ToolOutput::success(format!("echo:{text}")))
    }
}

/// Serves `responses` in order, one per accepted connection, then stops.
async fn fake_openai(responses: Vec<String>) -> String {
    // A system proxy (common on developer machines) would send the request for
    // a loopback address to the proxy instead of the test server. These tests
    // only ever talk to 127.0.0.1, so proxy bypass is safe and required for
    // them to be hermetic.
    unsafe {
        std::env::set_var("NO_PROXY", "127.0.0.1,localhost");
        std::env::set_var("no_proxy", "127.0.0.1,localhost");
    }

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        for body in responses {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0_u8; 16384];
            let _ = socket.read(&mut buf).await.unwrap();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = socket.write_all(response.as_bytes()).await;
        }
    });
    format!("http://{addr}")
}

/// An SSE body that emits plain assistant text.
fn text_response(text: &str) -> String {
    format!(
        "data: {}\ndata: [DONE]\n",
        json!({"choices": [{"delta": {"content": text}}]})
    )
}

/// An SSE body that emits one tool call, then finishes.
fn tool_call_response(id: &str, name: &str, arguments: Value) -> String {
    let args = arguments.to_string();
    format!(
        "data: {}\ndata: {}\ndata: {}\ndata: [DONE]\n",
        json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": id, "type": "function", "function": {"name": name, "arguments": ""}}]}}]}),
        json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "function": {"arguments": args}}]}}]}),
        json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]})
    )
}

fn config_for(base_url: &str) -> kkagent_sdk::AppConfig {
    let mut config = ModelBuilder::new()
        .provider(ProviderSpec::new("fake", "openai", "test-key").with_base_url(base_url))
        .model(
            ModelSpec::new("test/model", "fake", "test-model")
                .with_context_window(200_000)
                .with_max_output(8_000)
                .with_capabilities(["tool_use"]),
        )
        .build()
        .expect("model config");
    // Keep the tests focused on the loop: no auto-compaction summarizer round
    // (it would consume one of the scripted responses).
    config.loop_control = Some(kkagent_config::LoopControlConfig {
        max_attempts_per_step: 1,
        auto_compact: false,
        max_steps_per_turn: 8,
        ..Default::default()
    });
    config
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plain_text_turn_returns_the_answer() {
    let base_url = fake_openai(vec![text_response("hello from the model")]).await;
    let agent = Agent::builder(config_for(&base_url))
        .working_dir(std::env::temp_dir())
        .build()
        .await
        .expect("agent");

    let output = agent.send("hi").await.expect("turn");
    assert_eq!(output.text, "hello from the model");
    assert!(output.error.is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn custom_tool_is_offered_executed_and_its_result_reaches_the_model() {
    let calls = Arc::new(StdMutex::new(Vec::new()));
    let base_url = fake_openai(vec![
        tool_call_response("call_1", "echo", json!({"text": "ping"})),
        text_response("the tool said echo:ping"),
    ])
    .await;

    let agent = Agent::builder(config_for(&base_url))
        .working_dir(std::env::temp_dir())
        .tool(Arc::new(Echo {
            calls: Arc::clone(&calls),
        }))
        .permission_mode(PermissionMode::Auto)
        .build()
        .await
        .expect("agent");

    // The tool must be advertised, and nothing else: the SDK registers no
    // built-in tool set of its own.
    assert_eq!(agent.tool_names(), vec!["echo".to_string()]);

    let mut conversation = agent.conversation();
    let mut saw_result = None;
    let output = conversation
        .send_with("echo ping", |event| {
            if let Event::ToolResult { name, output, .. } = event {
                saw_result = Some((name.clone(), output.clone()));
            }
        })
        .await
        .expect("turn");

    assert_eq!(calls.lock().unwrap().as_slice(), ["ping".to_string()]);
    assert_eq!(
        saw_result,
        Some(("echo".to_string(), "echo:ping".to_string()))
    );
    assert_eq!(output.tool_calls.len(), 1);
    assert_eq!(output.tool_calls[0].name, "echo");
    assert_eq!(output.tool_calls[0].input, json!({"text": "ping"}));
    assert_eq!(output.text, "the tool said echo:ping");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn read_only_custom_tool_needs_no_approval_but_mutating_one_does() {
    /// A mutating tool: the permission chain must not treat it as read-only.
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

    // Read-only tool in manual mode: two rounds, no approval needed.
    let base_url = fake_openai(vec![
        tool_call_response("call_ro", "echo", json!({"text": "a"})),
        text_response("done"),
    ])
    .await;
    let agent = Agent::builder(config_for(&base_url))
        .working_dir(std::env::temp_dir())
        .tool(Arc::new(Echo {
            calls: Arc::new(StdMutex::new(Vec::new())),
        }))
        .permission_mode(PermissionMode::Manual)
        .build()
        .await
        .expect("agent");
    // The default handler denies; a read-only tool must still run.
    let output = agent.send("echo a").await.expect("turn");
    assert_eq!(output.tool_calls.len(), 1);
    assert!(
        !output.tool_calls[0].is_error,
        "read-only tool was rejected"
    );

    // Mutating tool in manual mode with the default (deny-all) handler.
    let base_url = fake_openai(vec![
        tool_call_response("call_mut", "mutate", json!({})),
        text_response("ok, I did not change anything"),
    ])
    .await;
    let agent = Agent::builder(config_for(&base_url))
        .working_dir(std::env::temp_dir())
        .tool(Arc::new(Mutate))
        .permission_mode(PermissionMode::Manual)
        .build()
        .await
        .expect("agent");
    let output = agent.send("mutate").await.expect("turn");
    assert_eq!(output.tool_calls.len(), 1);
    assert!(
        output.tool_calls[0].is_error,
        "a mutating tool must not run without approval"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn approval_handler_decides_and_its_decision_is_used() {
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

    let base_url = fake_openai(vec![
        tool_call_response("call_mut", "mutate", json!({})),
        text_response("changed"),
    ])
    .await;

    let seen = Arc::new(StdMutex::new(Vec::new()));
    let seen_in_handler = Arc::clone(&seen);
    let agent = Agent::builder(config_for(&base_url))
        .working_dir(std::env::temp_dir())
        .tool(Arc::new(Mutate))
        .permission_mode(PermissionMode::Manual)
        .approvals(move |request: kkagent_sdk::ApprovalRequest| {
            let seen = Arc::clone(&seen_in_handler);
            async move {
                seen.lock().unwrap().push(request.tool_name.clone());
                ApprovalOutcome::Approve
            }
        })
        .build()
        .await
        .expect("agent");

    let output = agent.send("mutate").await.expect("turn");
    assert_eq!(seen.lock().unwrap().as_slice(), ["mutate".to_string()]);
    assert_eq!(output.tool_calls.len(), 1);
    assert!(!output.tool_calls[0].is_error);
    assert_eq!(output.tool_calls[0].output, "mutated");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn conversations_keep_separate_histories() {
    let base_url = fake_openai(vec![
        text_response("first answer"),
        text_response("second answer"),
    ])
    .await;
    let agent = Agent::builder(config_for(&base_url))
        .working_dir(std::env::temp_dir())
        .build()
        .await
        .expect("agent");

    let mut a = agent.conversation();
    let mut b = agent.conversation();
    assert_ne!(a.id(), b.id());

    let first = a.send("one").await.expect("turn");
    let second = b.send("two").await.expect("turn");
    assert_eq!(first.text, "first answer");
    assert_eq!(second.text, "second answer");

    // Each history holds only its own user message.
    let user_texts = |conversation: &kkagent_sdk::Conversation| {
        conversation
            .messages()
            .iter()
            .filter(|message| message.role == "user")
            .filter_map(|message| {
                message.content.iter().find_map(|part| match part {
                    kkagent_llm::ChatContent::Text { text } => Some(text.clone()),
                    _ => None,
                })
            })
            .collect::<Vec<_>>()
    };
    assert!(user_texts(&a).iter().any(|text| text == "one"));
    assert!(!user_texts(&a).iter().any(|text| text == "two"));
    assert!(user_texts(&b).iter().any(|text| text == "two"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn duplicate_tool_names_are_rejected_at_build_time() {
    let base_url = fake_openai(vec![]).await;
    let error = Agent::builder(config_for(&base_url))
        .working_dir(std::env::temp_dir())
        .tool(Arc::new(Echo {
            calls: Arc::new(StdMutex::new(Vec::new())),
        }))
        .tool(Arc::new(Echo {
            calls: Arc::new(StdMutex::new(Vec::new())),
        }))
        .build()
        .await
        .err()
        .expect("duplicate tool name must fail");
    assert!(error.to_string().contains("echo"), "{error}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn model_config_validation_catches_obvious_mistakes() {
    let missing_provider = ModelBuilder::new()
        .model(ModelSpec::new("m", "nope", "x"))
        .build()
        .expect_err("unknown provider must fail");
    assert!(missing_provider.to_string().contains("unknown provider"));

    let no_models = ModelBuilder::new().build().expect_err("must fail");
    assert!(no_models.to_string().contains("at least one model"));

    let bad_default = ModelBuilder::new()
        .provider(ProviderSpec::new("p", "openai", "k"))
        .model(ModelSpec::new("m", "p", "x"))
        .default_model("other")
        .build()
        .expect_err("unknown default must fail");
    assert!(bad_default.to_string().contains("not a configured model"));
}

// ---------------------------------------------------------------------------
// Approval scope
// ---------------------------------------------------------------------------

/// A mutating tool that records the inputs it actually ran with.
struct Recorder {
    ran: Arc<StdMutex<Vec<Value>>>,
}

#[async_trait]
impl Tool for Recorder {
    fn name(&self) -> &str {
        "record"
    }

    fn description(&self) -> &str {
        "Record something."
    }

    fn parameters_schema(&self) -> Value {
        schema!({"type": "object", "properties": {"x": {"type": "string"}}})
    }

    async fn execute(&self, input: Value, _ctx: &ToolContext) -> anyhow::Result<ToolOutput> {
        self.ran.lock().unwrap().push(input);
        Ok(ToolOutput::success("recorded"))
    }
}

/// An SSE body with two tool calls in one model step.
fn two_tool_calls_response(first: (&str, Value), second: (&str, Value)) -> String {
    let call = |index: usize, id: &str, arguments: &Value| {
        let args = arguments.to_string();
        [
            json!({"choices": [{"delta": {"tool_calls": [{"index": index, "id": id, "type": "function", "function": {"name": "record", "arguments": ""}}]}}]}),
            json!({"choices": [{"delta": {"tool_calls": [{"index": index, "function": {"arguments": args}}]}}]}),
        ]
    };
    let mut chunks = Vec::new();
    chunks.extend(call(0, first.0, &first.1));
    chunks.extend(call(1, second.0, &second.1));
    chunks.push(json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]}));
    let mut body: String = chunks
        .iter()
        .map(|chunk| format!("data: {chunk}\n"))
        .collect();
    body.push_str("data: [DONE]\n");
    body
}

/// A "this call only" approval must cover exactly that call. It used to be
/// recorded as "this tool, for the rest of the turn", so the host's handler was
/// never asked about a later call to the same tool — whatever its arguments.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_one_time_approval_does_not_cover_later_calls_to_the_same_tool() {
    let base_url = fake_openai(vec![
        tool_call_response("c1", "record", json!({"x": "harmless"})),
        tool_call_response("c2", "record", json!({"x": "dangerous"})),
        text_response("done"),
    ])
    .await;

    let ran = Arc::new(StdMutex::new(Vec::new()));
    let asked = Arc::new(StdMutex::new(Vec::new()));
    let asked_in_handler = Arc::clone(&asked);
    let agent = Agent::builder(config_for(&base_url))
        .working_dir(std::env::temp_dir())
        .tool(Arc::new(Recorder {
            ran: Arc::clone(&ran),
        }))
        .permission_mode(PermissionMode::Manual)
        .approvals(move |request: kkagent_sdk::ApprovalRequest| {
            let asked = Arc::clone(&asked_in_handler);
            async move {
                asked.lock().unwrap().push(request.tool_input_display);
                ApprovalOutcome::Approve
            }
        })
        .build()
        .await
        .expect("agent");

    let output = agent.send("go").await.expect("turn");

    assert_eq!(
        asked.lock().unwrap().clone(),
        vec![
            Some(json!({"x": "harmless"})),
            Some(json!({"x": "dangerous"}))
        ],
        "the handler must be asked once per call"
    );
    assert_eq!(output.tool_calls.len(), 2);
    assert_eq!(ran.lock().unwrap().len(), 2);
}

/// Two calls in one step, answered differently: each answer must land on its
/// own call, and an approved call must not be asked about a second time.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn approvals_in_one_step_apply_to_their_own_call() {
    let base_url = fake_openai(vec![
        two_tool_calls_response(
            ("c1", json!({"x": "allowed"})),
            ("c2", json!({"x": "refused"})),
        ),
        text_response("done"),
    ])
    .await;

    let ran = Arc::new(StdMutex::new(Vec::new()));
    let asked = Arc::new(StdMutex::new(Vec::new()));
    let asked_in_handler = Arc::clone(&asked);
    let agent = Agent::builder(config_for(&base_url))
        .working_dir(std::env::temp_dir())
        .tool(Arc::new(Recorder {
            ran: Arc::clone(&ran),
        }))
        .permission_mode(PermissionMode::Manual)
        .approvals(move |request: kkagent_sdk::ApprovalRequest| {
            let asked = Arc::clone(&asked_in_handler);
            async move {
                let x = request
                    .tool_input_display
                    .as_ref()
                    .and_then(|input| input.get("x"))
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                asked.lock().unwrap().push(x.clone());
                if x == "allowed" {
                    ApprovalOutcome::Approve
                } else {
                    ApprovalOutcome::Reject("not this one".into())
                }
            }
        })
        .build()
        .await
        .expect("agent");

    let output = agent.send("go").await.expect("turn");

    assert_eq!(
        asked.lock().unwrap().clone(),
        vec!["allowed".to_string(), "refused".to_string()],
        "exactly one question per call, no re-asking after an approval"
    );
    assert_eq!(ran.lock().unwrap().clone(), vec![json!({"x": "allowed"})]);
    assert_eq!(output.tool_calls.len(), 2);
    let by_id = |id: &str| {
        output
            .tool_calls
            .iter()
            .find(|call| call.id == id)
            .unwrap_or_else(|| panic!("no tool call {id}"))
    };
    assert!(!by_id("c1").is_error);
    assert!(by_id("c2").is_error, "the refused call must not run");
}

// ---------------------------------------------------------------------------
// Custom provider
// ---------------------------------------------------------------------------

/// A model client that is not an HTTP endpoint: answers with fixed text.
struct Scripted {
    text: String,
}

#[async_trait]
impl kkagent_sdk::llm::LlmProvider for Scripted {
    async fn stream_chat(
        &self,
        _request: kkagent_sdk::llm::LlmRequest,
        event_tx: tokio::sync::mpsc::Sender<kkagent_sdk::llm::StreamEvent>,
    ) -> anyhow::Result<()> {
        use kkagent_sdk::llm::StreamEvent;
        let _ = event_tx
            .send(StreamEvent::TextDelta(self.text.clone()))
            .await;
        let _ = event_tx
            .send(StreamEvent::MessageEnd {
                usage: Default::default(),
                stop_reason: Some("end_turn".into()),
            })
            .await;
        Ok(())
    }
}

/// `register_provider` is the one call a program with its own model client
/// needs: afterwards `ModelBuilder` accepts the type and the loop runs it.
/// (Registering only with the model client left `build()` failing with
/// "unsupported type".)
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_registered_custom_provider_validates_and_runs_a_turn() {
    // Unknown types are still rejected, so a typo in a config is reported.
    let unknown = ModelBuilder::new()
        .provider(ProviderSpec::keyless("p", "sdk-test-never-registered"))
        .model(ModelSpec::new("m", "p", "x"))
        .build()
        .expect_err("an unregistered type must be rejected");
    assert!(
        unknown.to_string().contains("unsupported type"),
        "{unknown}"
    );

    kkagent_sdk::register_provider(
        "sdk-test-scripted",
        Arc::new(|_settings, model| {
            Ok(Box::new(Scripted {
                text: format!("from the custom provider ({model})"),
            }) as Box<dyn kkagent_sdk::llm::LlmProvider>)
        }),
    )
    .expect("register");

    let config = ModelBuilder::new()
        .provider(ProviderSpec::keyless("own", "sdk-test-scripted"))
        .model(ModelSpec::new("m", "own", "model-x").with_capabilities(["tool_use"]))
        .build()
        .expect("a registered type must validate");

    let agent = Agent::builder(config)
        .working_dir(std::env::temp_dir())
        .build()
        .await
        .expect("agent");
    let output = agent.send("hi").await.expect("turn");
    assert_eq!(output.text, "from the custom provider (model-x)");
    assert!(output.error.is_none(), "{:?}", output.error);
}

#[test]
fn built_in_provider_types_cannot_be_replaced() {
    let error = kkagent_sdk::register_provider(
        "openai",
        Arc::new(|_settings, _model| anyhow::bail!("nope")),
    )
    .expect_err("built-in types are not replaceable");
    assert!(error.to_string().contains("built-in"), "{error}");
}
