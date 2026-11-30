//! ABI-level tests: drive the library exactly the way a C or Swift caller
//! does — through the exported functions, with JSON payloads and callbacks.
//!
//! A tiny OpenAI-compatible server stands in for the model, so the tests are
//! hermetic. They go through the library's built-in HTTP client, so they only
//! exist in a build that has it; `tests/transport.rs` covers the host-supplied
//! transport that a build without it relies on.
#![cfg(feature = "http")]

use std::ffi::{c_char, c_void, CStr, CString};
use std::sync::{Arc, Mutex};

use kkagent_ffi::*;
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

// ---------------------------------------------------------------------------
// Fake model endpoint
// ---------------------------------------------------------------------------

fn text_response(text: &str) -> String {
    format!(
        "data: {}\ndata: [DONE]\n",
        json!({"choices": [{"delta": {"content": text}}]})
    )
}

fn tool_call_response(id: &str, name: &str, arguments: Value) -> String {
    let args = arguments.to_string();
    format!(
        "data: {}\ndata: {}\ndata: {}\ndata: [DONE]\n",
        json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": id, "type": "function", "function": {"name": name, "arguments": ""}}]}}]}),
        json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "function": {"arguments": args}}]}}]}),
        json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]})
    )
}

/// Serve `bodies` in order, one per connection.
async fn fake_endpoint(bodies: Vec<String>) -> String {
    fake_endpoint_recording(bodies).await.0
}

/// Like [`fake_endpoint`], also returning every request body the server saw.
async fn fake_endpoint_recording(bodies: Vec<String>) -> (String, Arc<Mutex<Vec<String>>>) {
    unsafe {
        std::env::set_var("NO_PROXY", "127.0.0.1,localhost");
        std::env::set_var("no_proxy", "127.0.0.1,localhost");
    }
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let record = Arc::clone(&seen);
    tokio::spawn(async move {
        for body in bodies {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let request = read_request(&mut socket).await;
            record.lock().unwrap().push(request);
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = socket.write_all(response.as_bytes()).await;
        }
    });
    (format!("http://{addr}"), seen)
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

// ---------------------------------------------------------------------------
// Host-side callback state
// ---------------------------------------------------------------------------

#[derive(Default)]
struct HostState {
    events: Vec<Value>,
    tool_calls: Vec<(String, Value)>,
    approvals: Vec<Value>,
}

/// Tools the fake host exposes through the callback.
unsafe extern "C" fn tool_cb(
    user_data: *mut c_void,
    tool_name: *const c_char,
    input_json: *const c_char,
) -> *const c_char {
    let state = &*(user_data as *const Mutex<HostState>);
    let name = CStr::from_ptr(tool_name).to_string_lossy().into_owned();
    let input: Value =
        serde_json::from_str(&CStr::from_ptr(input_json).to_string_lossy()).unwrap_or(Value::Null);
    state.lock().unwrap().tool_calls.push((name.clone(), input));

    // Built the way a C host would: `kk_result_ok` owns the buffer, so there is
    // nothing to free after returning it.
    let answer = CString::new(format!("{name}:ok")).unwrap();
    kk_result_ok(answer.as_ptr())
}

unsafe extern "C" fn event_cb(user_data: *mut c_void, event_json: *const c_char) {
    let state = &*(user_data as *const Mutex<HostState>);
    let text = CStr::from_ptr(event_json).to_string_lossy();
    if let Ok(value) = serde_json::from_str::<Value>(&text) {
        state.lock().unwrap().events.push(value);
    }
}

unsafe extern "C" fn approval_cb(
    user_data: *mut c_void,
    request_json: *const c_char,
) -> *const c_char {
    let state = &*(user_data as *const Mutex<HostState>);
    let text = CStr::from_ptr(request_json).to_string_lossy();
    if let Ok(value) = serde_json::from_str::<Value>(&text) {
        state.lock().unwrap().approvals.push(value);
    }
    // A static string: the library reads it and never frees it.
    c"approve".as_ptr()
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn config_json(base_url: &str) -> CString {
    config_json_with_window(base_url, Some(200_000))
}

fn config_json_with_window(base_url: &str, window: Option<u64>) -> CString {
    let mut model = json!({
        "alias":"test/model","provider":"fake","model":"test-model",
        "max_output_size":8000,
        "capabilities":["tool_use"]
    });
    if let Some(window) = window {
        model["max_context_size"] = json!(window);
    }
    CString::new(
        json!({
            "providers": [{"name":"fake","type":"openai","api_key":"k","base_url":base_url}],
            "models": [model],
            "default_model":"test/model"
        })
        .to_string(),
    )
    .unwrap()
}

fn options_value(permission_mode: &str) -> Value {
    json!({
        "working_dir": std::env::temp_dir().to_string_lossy(),
        "permission_mode": permission_mode,
        "system_prompt": "Be terse.",
        "max_steps_per_turn": 8
    })
}

fn tools_json(tool_name: &str, read_only: bool) -> CString {
    CString::new(
        json!([{
            "name": tool_name,
            "description": "test tool",
            "parameters": {"type":"object","properties":{"text":{"type":"string"}}},
            "read_only": read_only
        }])
        .to_string(),
    )
    .unwrap()
}

fn take_string(ptr: *mut std::ffi::c_char) -> Option<String> {
    if ptr.is_null() {
        return None;
    }
    let text = unsafe { CStr::from_ptr(ptr) }
        .to_string_lossy()
        .into_owned();
    unsafe { kk_string_free(ptr) };
    Some(text)
}

fn last_error() -> String {
    take_string(kk_last_error()).unwrap_or_default()
}

/// A live agent plus the state its callbacks write to.
struct Harness {
    agent: *mut KkAgent,
    state: Arc<Mutex<HostState>>,
}

impl Drop for Harness {
    fn drop(&mut self) {
        unsafe { kk_agent_free(self.agent) };
    }
}

fn build_agent(base_url: &str, tool_name: &str, read_only: bool, mode: &str) -> Harness {
    build_agent_with(
        &config_json(base_url),
        &tools_json(tool_name, read_only),
        options_value(mode),
    )
}

/// Build an agent from explicit config, tools and options.
fn build_agent_with(config: &CString, tools: &CString, options: Value) -> Harness {
    let state = Arc::new(Mutex::new(HostState::default()));
    // `Arc::as_ptr` points at the `Mutex` the Arc owns, which is what the
    // callbacks expect. The harness keeps the Arc alive for as long as the
    // agent can call back.
    let raw = Arc::as_ptr(&state) as *mut c_void;
    let options = CString::new(options.to_string()).unwrap();
    let agent = unsafe {
        kk_agent_new(
            config.as_ptr(),
            tools.as_ptr(),
            options.as_ptr(),
            Some(tool_cb),
            raw,
            Some(event_cb),
            raw,
            Some(approval_cb),
            raw,
        )
    };
    assert!(!agent.is_null(), "kk_agent_new failed: {}", last_error());
    Harness { agent, state }
}

/// Run one turn and return its events.
fn send(h: &Harness, text: &str) -> (i32, Vec<Value>) {
    h.state.lock().unwrap().events.clear();
    let conversation = unsafe { kk_conversation_new(h.agent, std::ptr::null()) };
    assert!(!conversation.is_null(), "{}", last_error());
    let message = CString::new(text).unwrap();
    let code = unsafe { kk_conversation_send(conversation, message.as_ptr()) };
    let events = h.state.lock().unwrap().events.clone();
    unsafe { kk_conversation_free(conversation) };
    (code, events)
}

fn texts(events: &[Value]) -> String {
    events
        .iter()
        .filter(|event| event["type"] == "text")
        .filter_map(|event| event["text"].as_str())
        .collect()
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[test]
fn plain_turn_streams_text_and_ends_with_turn_end() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let base_url = runtime.block_on(fake_endpoint(vec![text_response("hello over the ABI")]));
    let h = build_agent(&base_url, "ping", true, "auto");

    assert_eq!(unsafe { kk_agent_tool_count(h.agent) }, 1);
    let default_model = take_string(unsafe { kk_agent_default_model(h.agent) });
    assert_eq!(default_model.as_deref(), Some("test/model"));

    let (code, events) = send(&h, "hi");
    assert_eq!(code, KK_OK, "{}", last_error());
    assert_eq!(texts(&events), "hello over the ABI");
    assert_eq!(
        events
            .last()
            .map(|event| event["type"].as_str().unwrap_or("")),
        Some("turn_end")
    );
}

#[test]
fn host_tool_is_dispatched_through_the_callback() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let base_url = runtime.block_on(fake_endpoint(vec![
        tool_call_response("call_1", "lookup", json!({"text": "abc"})),
        text_response("the tool answered"),
    ]));
    let h = build_agent(&base_url, "lookup", true, "auto");

    let (code, events) = send(&h, "look something up");
    assert_eq!(code, KK_OK, "{}", last_error());

    // The host callback saw the call with its arguments.
    let calls = h.state.lock().unwrap().tool_calls.clone();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, "lookup");
    assert_eq!(calls[0].1, json!({"text": "abc"}));

    // Its answer reached the model as the tool result.
    let result = events
        .iter()
        .find(|event| event["type"] == "tool_result")
        .expect("tool_result event");
    assert_eq!(result["output"], "lookup:ok");
    assert_eq!(result["is_error"], false);
    assert_eq!(texts(&events), "the tool answered");
}

#[test]
fn mutating_tool_goes_through_the_approval_callback() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let base_url = runtime.block_on(fake_endpoint(vec![
        tool_call_response("call_1", "mutate", json!({})),
        text_response("done"),
    ]));
    let h = build_agent(&base_url, "mutate", false, "manual");

    let (code, _events) = send(&h, "change something");
    assert_eq!(code, KK_OK, "{}", last_error());

    let approvals = h.state.lock().unwrap().approvals.clone();
    assert_eq!(approvals.len(), 1, "expected exactly one approval prompt");
    assert_eq!(approvals[0]["tool_name"], "mutate");
}

#[test]
fn auto_mode_never_asks_for_approval() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let base_url = runtime.block_on(fake_endpoint(vec![
        tool_call_response("call_1", "mutate", json!({})),
        text_response("done"),
    ]));
    let h = build_agent(&base_url, "mutate", false, "auto");

    let (code, _events) = send(&h, "change something");
    assert_eq!(code, KK_OK, "{}", last_error());
    assert!(h.state.lock().unwrap().approvals.is_empty());
}

#[test]
fn invalid_config_reports_through_last_error() {
    let bad = CString::new(r#"{"providers":[],"models":[]}"#).unwrap();
    let agent = unsafe {
        kk_agent_new(
            bad.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            None,
            std::ptr::null_mut(),
            None,
            std::ptr::null_mut(),
            None,
            std::ptr::null_mut(),
        )
    };
    assert!(agent.is_null());
    let message = last_error();
    assert!(
        message.contains("at least one model"),
        "unexpected error: {message}"
    );
}

#[test]
fn described_tools_require_a_callback() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let base_url = runtime.block_on(fake_endpoint(vec![]));
    let config = config_json(&base_url);
    let tools = tools_json("ghost", true);
    let agent = unsafe {
        kk_agent_new(
            config.as_ptr(),
            tools.as_ptr(),
            std::ptr::null(),
            None, // no callback
            std::ptr::null_mut(),
            None,
            std::ptr::null_mut(),
            None,
            std::ptr::null_mut(),
        )
    };
    assert!(agent.is_null());
    assert!(last_error().contains("no tool callback"));
}

#[test]
fn null_handles_are_rejected_without_crashing() {
    assert_eq!(
        unsafe { kk_conversation_send(std::ptr::null_mut(), std::ptr::null()) },
        KK_ERR_INVALID_ARGUMENT
    );
    assert_eq!(
        unsafe { kk_conversation_interrupt(std::ptr::null()) },
        KK_ERR_INVALID_ARGUMENT
    );
    assert!(unsafe { kk_conversation_usage(std::ptr::null()) }.is_null());
    assert!(unsafe { kk_conversation_messages(std::ptr::null()) }.is_null());
    assert!(unsafe { kk_agent_default_model(std::ptr::null()) }.is_null());
    // Freeing NULL must be a no-op, not a crash.
    unsafe {
        kk_agent_free(std::ptr::null_mut());
        kk_conversation_free(std::ptr::null_mut());
        kk_string_free(std::ptr::null_mut());
    }
}

#[test]
fn result_builders_produce_the_documented_shape_and_need_no_free() {
    let read = |ptr: *const c_char| -> Value {
        assert!(!ptr.is_null());
        serde_json::from_str(&unsafe { CStr::from_ptr(ptr) }.to_string_lossy()).unwrap()
    };

    let ok = CString::new("fine").unwrap();
    let first = unsafe { kk_result_ok(ok.as_ptr()) };
    assert_eq!(read(first), json!({"content": "fine", "is_error": false}));

    let bad = CString::new("broken").unwrap();
    let second = unsafe { kk_result_err(bad.as_ptr()) };
    assert_eq!(read(second), json!({"content": "broken", "is_error": true}));

    // The buffer is the library's: valid until the next builder call on this
    // thread, and never handed to `kk_string_free` by the caller. Building in a
    // loop must therefore not accumulate allocations.
    for index in 0..1000 {
        let text = CString::new(format!("result {index}")).unwrap();
        let ptr = unsafe { kk_result_ok(text.as_ptr()) };
        assert_eq!(read(ptr)["content"], format!("result {index}"));
    }
    // NULL content is an empty result, not a crash.
    assert_eq!(
        read(unsafe { kk_result_ok(std::ptr::null()) }),
        json!({"content": "", "is_error": false})
    );
}

#[test]
fn usage_and_messages_are_readable_as_json() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let base_url = runtime.block_on(fake_endpoint(vec![text_response("counted")]));
    let h = build_agent(&base_url, "ping", true, "auto");

    let conversation = unsafe { kk_conversation_new(h.agent, std::ptr::null()) };
    let message = CString::new("hi").unwrap();
    assert_eq!(
        unsafe { kk_conversation_send(conversation, message.as_ptr()) },
        KK_OK,
        "{}",
        last_error()
    );

    let usage: Value =
        serde_json::from_str(&take_string(unsafe { kk_conversation_usage(conversation) }).unwrap())
            .unwrap();
    assert!(usage.get("input_tokens").is_some());

    let messages: Value = serde_json::from_str(
        &take_string(unsafe { kk_conversation_messages(conversation) }).unwrap(),
    )
    .unwrap();
    let array = messages.as_array().expect("message array");
    assert!(array.iter().any(|message| message["role"] == "user"));

    unsafe { kk_conversation_free(conversation) };
}

// ---------------------------------------------------------------------------
// Context, compaction, questions, and the interrupt deadlock regression
// ---------------------------------------------------------------------------

#[test]
fn context_usage_reports_window_without_compacting() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let base_url = runtime.block_on(fake_endpoint(vec![text_response("hello")]));
    let h = build_agent(&base_url, "ping", true, "auto");

    let conversation = unsafe { kk_conversation_new(h.agent, std::ptr::null()) };
    let message = CString::new("hi").unwrap();
    assert_eq!(
        unsafe { kk_conversation_send(conversation, message.as_ptr()) },
        KK_OK,
        "{}",
        last_error()
    );

    let usage: Value = serde_json::from_str(
        &take_string(unsafe { kk_conversation_context_usage(conversation) }).unwrap(),
    )
    .unwrap();
    assert!(usage["used_tokens"].as_u64().unwrap() > 0);
    // The test model declares a 200k window.
    assert_eq!(usage["max_tokens"], 200_000);
    assert_eq!(usage["window_declared"], true);
    assert!(usage["fill_ratio"].as_f64().unwrap() < 1.0);
    assert!(usage["remaining_tokens"].as_u64().unwrap() > 0);

    unsafe { kk_conversation_free(conversation) };
}

#[test]
fn manual_compaction_reports_what_it_dropped() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    // Turn 1 answers with text; the compaction call then needs a summarizer
    // round (the fake endpoint serves it next).
    let base_url = runtime.block_on(fake_endpoint(vec![
        text_response("first answer"),
        // Summarizer response for the compaction call.
        text_response("summary of the conversation so far"),
    ]));
    let h = build_agent(&base_url, "ping", true, "auto");
    let conversation = unsafe { kk_conversation_new(h.agent, std::ptr::null()) };

    let message = CString::new("first question").unwrap();
    assert_eq!(
        unsafe { kk_conversation_send(conversation, message.as_ptr()) },
        KK_OK,
        "{}",
        last_error()
    );

    let mut report_ptr: *mut std::ffi::c_char = std::ptr::null_mut();
    let instruction = CString::new("keep the question").unwrap();
    let code =
        unsafe { kk_conversation_compact(conversation, instruction.as_ptr(), &mut report_ptr) };
    assert_eq!(code, KK_OK, "{}", last_error());
    let report: Value = serde_json::from_str(&take_string(report_ptr).expect("report")).unwrap();
    assert!(report.get("dropped_messages").is_some());

    unsafe { kk_conversation_free(conversation) };
}

#[test]
fn compaction_on_empty_history_is_a_noop_not_an_error() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let base_url = runtime.block_on(fake_endpoint(vec![]));
    let h = build_agent(&base_url, "ping", true, "auto");
    let conversation = unsafe { kk_conversation_new(h.agent, std::ptr::null()) };

    let mut report_ptr: *mut std::ffi::c_char = std::ptr::null_mut();
    let code = unsafe { kk_conversation_compact(conversation, std::ptr::null(), &mut report_ptr) };
    assert_eq!(code, KK_OK, "{}", last_error());
    let report: Value = serde_json::from_str(&take_string(report_ptr).unwrap()).unwrap();
    assert_eq!(report["dropped_messages"], 0);

    unsafe { kk_conversation_free(conversation) };
}

/// The regression this ABI was reshaped for: interrupt must reach a turn that is
/// blocking in `kk_conversation_send` on another thread.
#[test]
fn interrupt_works_while_send_blocks_on_another_thread() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    // The fake server accepts and then never answers, so the turn stays in the
    // model call until it is interrupted.
    let base_url = runtime.block_on(hanging_endpoint());
    let h = build_agent(&base_url, "ping", true, "auto");
    let conversation = unsafe { kk_conversation_new(h.agent, std::ptr::null()) };

    let conversation_addr = conversation as usize;
    let sender = std::thread::spawn(move || {
        let text = CString::new("think forever").unwrap();
        unsafe { kk_conversation_send(conversation_addr as *mut KkConversation, text.as_ptr()) }
    });

    // Give the turn time to reach the model call, then interrupt from here.
    std::thread::sleep(std::time::Duration::from_millis(300));
    // While the turn runs, the history is not the host's to swap.
    let empty = CString::new("[]").unwrap();
    assert_eq!(
        unsafe { kk_conversation_restore_messages(conversation, empty.as_ptr()) },
        KK_ERR_BUSY
    );
    let interrupted = unsafe { kk_conversation_interrupt(conversation) };
    assert_eq!(interrupted, KK_OK);

    // Before the fix this hung forever: interrupt waited on the mutex held by
    // the blocking send.
    let code = sender.join().expect("send thread must not panic");
    assert!(
        code == KK_OK || code == KK_ERR_TURN,
        "unexpected send result: {code} ({})",
        last_error()
    );

    unsafe { kk_conversation_free(conversation) };
}

/// Accepts the request and never replies, keeping the turn in its model call.
async fn hanging_endpoint() -> String {
    unsafe {
        std::env::set_var("NO_PROXY", "127.0.0.1,localhost");
        std::env::set_var("no_proxy", "127.0.0.1,localhost");
    }
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let mut sockets = Vec::new();
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let mut buf = [0_u8; 65536];
            let _ = socket.read(&mut buf).await;
            // Hold the connection open without answering.
            sockets.push(socket);
        }
    });
    format!("http://{addr}")
}

#[test]
fn a_question_reaches_the_host_and_the_answer_resumes_the_turn() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    // Round 1: the model calls the built-in question tool. Round 2: it answers
    // with text once the host replied.
    let base_url = runtime.block_on(fake_endpoint(vec![
        tool_call_response(
            "call_q",
            "AskUserQuestion",
            json!({"question": "Which file?", "options": [{"id": "a", "label": "a.rs"}]}),
        ),
        text_response("using a.rs"),
    ]));

    // The host registers no tool of its own: `enable_questions` is the switch
    // that gives the model the built-in question tool. `manual` mode with a
    // read-only tool needs no approval, the configuration a mobile UI would use.
    let mut options = options_value("manual");
    options["enable_questions"] = json!(true);
    let h = build_agent_with(
        &config_json(&base_url),
        &CString::new("[]").unwrap(),
        options,
    );
    let conversation = unsafe { kk_conversation_new(h.agent, std::ptr::null()) };

    // Answer as soon as the question event shows up, from another thread: this
    // is exactly the shape a mobile UI takes.
    let conversation_addr = conversation as usize;
    let events = Arc::clone(&h.state);
    let answerer = std::thread::spawn(move || {
        for _ in 0..200 {
            let asked = {
                let state = events.lock().unwrap();
                state
                    .events
                    .iter()
                    .find(|event| event["type"] == "question_asked")
                    .and_then(|event| event["question_id"].as_str().map(str::to_string))
            };
            if let Some(question_id) = asked {
                let question_id = CString::new(question_id).unwrap();
                let selected = CString::new(r#"["a"]"#).unwrap();
                return unsafe {
                    kk_conversation_answer_question(
                        conversation_addr as *const KkConversation,
                        question_id.as_ptr(),
                        selected.as_ptr(),
                        std::ptr::null(),
                    )
                };
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        KK_ERR_INVALID_ARGUMENT
    });

    let text = CString::new("pick a file").unwrap();
    let code = unsafe { kk_conversation_send(conversation, text.as_ptr()) };
    assert_eq!(code, KK_OK, "{}", last_error());
    assert_eq!(
        answerer.join().unwrap(),
        KK_OK,
        "the host never saw the question"
    );

    // The model's follow-up shows the answer got back into the loop.
    let events = h.state.lock().unwrap().events.clone();
    assert_eq!(texts(&events), "using a.rs");

    unsafe { kk_conversation_free(conversation) };
}

// ---------------------------------------------------------------------------
// Options, restore, window declaration
// ---------------------------------------------------------------------------

fn send_on(conversation: *mut KkConversation, text: &str) -> i32 {
    let message = CString::new(text).unwrap();
    unsafe { kk_conversation_send(conversation, message.as_ptr()) }
}

#[test]
fn a_saved_history_continues_in_a_new_conversation() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let (base_url, requests) = runtime.block_on(fake_endpoint_recording(vec![
        text_response("the answer is 42"),
        text_response("as I said, 42"),
    ]));
    let h = build_agent(&base_url, "ping", true, "auto");

    // Session one: ask, then save the transcript the way a host would.
    let first = unsafe { kk_conversation_new(h.agent, std::ptr::null()) };
    assert_eq!(
        send_on(first, "what is the answer?"),
        KK_OK,
        "{}",
        last_error()
    );
    let saved = take_string(unsafe { kk_conversation_messages(first) }).unwrap();
    unsafe { kk_conversation_free(first) };

    // Session two (as after an app restart): restore, then continue.
    let second = unsafe { kk_conversation_new(h.agent, std::ptr::null()) };
    let saved_c = CString::new(saved).unwrap();
    assert_eq!(
        unsafe { kk_conversation_restore_messages(second, saved_c.as_ptr()) },
        KK_OK,
        "{}",
        last_error()
    );
    assert_eq!(send_on(second, "repeat that"), KK_OK, "{}", last_error());

    // The model's second request carried the restored exchange.
    let second_request = requests.lock().unwrap()[1].clone();
    assert!(
        second_request.contains("what is the answer?"),
        "{second_request}"
    );
    assert!(
        second_request.contains("the answer is 42"),
        "{second_request}"
    );
    assert!(second_request.contains("repeat that"), "{second_request}");

    unsafe { kk_conversation_free(second) };
}

#[test]
fn restoring_garbage_is_rejected_and_keeps_the_history() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let base_url = runtime.block_on(fake_endpoint(vec![text_response("kept")]));
    let h = build_agent(&base_url, "ping", true, "auto");
    let conversation = unsafe { kk_conversation_new(h.agent, std::ptr::null()) };
    assert_eq!(send_on(conversation, "hello"), KK_OK, "{}", last_error());

    for bad in ["not json", r#"{"role":"user"}"#, r#"[{"role":"nobody"}]"#] {
        let bad_c = CString::new(bad).unwrap();
        assert_eq!(
            unsafe { kk_conversation_restore_messages(conversation, bad_c.as_ptr()) },
            KK_ERR_INVALID_ARGUMENT,
            "{bad}"
        );
        assert!(last_error().contains("messages_json"), "{bad}");
    }
    let history = take_string(unsafe { kk_conversation_messages(conversation) }).unwrap();
    assert!(
        history.contains("hello") && history.contains("kept"),
        "{history}"
    );

    unsafe { kk_conversation_free(conversation) };
}

#[test]
fn an_undeclared_window_is_reported_as_assumed() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let base_url = runtime.block_on(fake_endpoint(vec![text_response("hi")]));
    let h = build_agent_with(
        &config_json_with_window(&base_url, None),
        &CString::new("[]").unwrap(),
        options_value("auto"),
    );
    let conversation = unsafe { kk_conversation_new(h.agent, std::ptr::null()) };
    assert_eq!(send_on(conversation, "hi"), KK_OK, "{}", last_error());

    let usage: Value = serde_json::from_str(
        &take_string(unsafe { kk_conversation_context_usage(conversation) }).unwrap(),
    )
    .unwrap();
    // Always a number, so a UI never has to special-case a missing field; the
    // flag says it is the loop's assumption rather than the model's window.
    assert!(usage["max_tokens"].as_u64().unwrap() > 0, "{usage}");
    assert_eq!(usage["window_declared"], false, "{usage}");
    assert!(usage["fill_ratio"].as_f64().is_some(), "{usage}");

    unsafe { kk_conversation_free(conversation) };
}

#[test]
fn data_dir_and_audit_log_keep_what_the_agent_writes_where_the_host_says() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let base_url = runtime.block_on(fake_endpoint(vec![
        tool_call_response("call_1", "mutate", json!({})),
        text_response("done"),
    ]));
    let root = std::env::temp_dir().join(format!("kkagent-ffi-data-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let data_dir = root.join("data");
    let audit_log = root.join("audit.jsonl");

    let mut options = options_value("manual");
    options["data_dir"] = json!(data_dir.to_string_lossy());
    options["audit_log"] = json!(audit_log.to_string_lossy());
    let h = build_agent_with(
        &config_json(&base_url),
        &tools_json("mutate", false),
        options,
    );

    let (code, _events) = send(&h, "change something");
    assert_eq!(code, KK_OK, "{}", last_error());

    let audit = std::fs::read_to_string(&audit_log).expect("the audit log was written");
    assert!(audit.contains("mutate"), "audit log: {audit}");
    // The library keeps no records of its own: a turn that needs no scratch
    // file leaves the host's data directory untouched (not even created).
    assert!(!data_dir.exists(), "a plain turn wrote under data_dir");

    drop(h);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn the_removed_persist_sessions_option_is_refused_not_ignored() {
    let mut options = options_value("auto");
    options["persist_sessions"] = json!(true);

    let config = config_json("http://127.0.0.1:1");
    let tools = CString::new("[]").unwrap();
    let options = CString::new(options.to_string()).unwrap();
    let agent = unsafe {
        kk_agent_new(
            config.as_ptr(),
            tools.as_ptr(),
            options.as_ptr(),
            Some(tool_cb),
            std::ptr::null_mut(),
            Some(event_cb),
            std::ptr::null_mut(),
            None,
            std::ptr::null_mut(),
        )
    };
    assert!(agent.is_null(), "a host expecting persistence must be told");
    let error = last_error();
    assert!(error.contains("persist_sessions"), "{error}");
    assert!(
        error.contains("kk_conversation_restore_messages"),
        "{error}"
    );
}

// ---------------------------------------------------------------------------
// Re-entrancy and handle lifetime
// ---------------------------------------------------------------------------

/// State for the re-entrancy test: the event callback calls back into the
/// conversation it is running on.
struct ReentrantState {
    conversation: std::sync::atomic::AtomicUsize,
    /// `(call, result)` for every accessor the callback tried.
    attempts: Mutex<Vec<(&'static str, String)>>,
}

unsafe extern "C" fn reentrant_event_cb(user_data: *mut c_void, event_json: *const c_char) {
    let state = &*(user_data as *const ReentrantState);
    let text = CStr::from_ptr(event_json).to_string_lossy();
    // One round of attempts is enough: on the first event of the turn.
    if !state.attempts.lock().unwrap().is_empty() || !text.contains("\"type\"") {
        return;
    }
    let conversation =
        state.conversation.load(std::sync::atomic::Ordering::SeqCst) as *mut KkConversation;
    let mut attempts = Vec::new();

    // String-returning readers: NULL (busy), never a hang.
    for (name, ptr) in [
        ("usage", kk_conversation_usage(conversation)),
        ("messages", kk_conversation_messages(conversation)),
        ("context_usage", kk_conversation_context_usage(conversation)),
    ] {
        let outcome = if ptr.is_null() {
            format!("null: {}", last_error())
        } else {
            take_string(ptr);
            "value".to_string()
        };
        attempts.push((name, outcome));
    }

    let alias = CString::new("test/model").unwrap();
    attempts.push((
        "set_model",
        kk_conversation_set_model(conversation, alias.as_ptr()).to_string(),
    ));
    let empty = CString::new("[]").unwrap();
    attempts.push((
        "restore",
        kk_conversation_restore_messages(conversation, empty.as_ptr()).to_string(),
    ));
    attempts.push((
        "compact",
        kk_conversation_compact(conversation, std::ptr::null(), std::ptr::null_mut()).to_string(),
    ));
    // Interrupt is the call that must stay usable from here; the turn is
    // allowed to end as interrupted.
    attempts.push((
        "interrupt",
        kk_conversation_interrupt(conversation).to_string(),
    ));
    *state.attempts.lock().unwrap() = attempts;
}

/// Run `body` on a thread and fail instead of hanging if it does not finish.
fn within_seconds<T: Send + 'static>(seconds: u64, body: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(body());
    });
    rx.recv_timeout(std::time::Duration::from_secs(seconds))
        .expect("timed out: a call made from the event callback deadlocked")
}

/// Regression: reading the conversation from the event callback used to
/// deadlock, because the turn holds the conversation's mutex on the same
/// thread the callback runs on.
#[test]
fn readers_called_from_the_event_callback_report_busy_instead_of_deadlocking() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let base_url = runtime.block_on(fake_endpoint(vec![text_response("hi")]));

    let attempts = within_seconds(30, move || {
        let state = Arc::new(ReentrantState {
            conversation: std::sync::atomic::AtomicUsize::new(0),
            attempts: Mutex::new(Vec::new()),
        });
        let raw = Arc::as_ptr(&state) as *mut c_void;
        let config = config_json(&base_url);
        let options = CString::new(options_value("auto").to_string()).unwrap();
        let agent = unsafe {
            kk_agent_new(
                config.as_ptr(),
                std::ptr::null(),
                options.as_ptr(),
                None,
                std::ptr::null_mut(),
                Some(reentrant_event_cb),
                raw,
                None,
                std::ptr::null_mut(),
            )
        };
        assert!(!agent.is_null(), "{}", last_error());
        let conversation = unsafe { kk_conversation_new(agent, std::ptr::null()) };
        state
            .conversation
            .store(conversation as usize, std::sync::atomic::Ordering::SeqCst);

        let text = CString::new("hello").unwrap();
        let code = unsafe { kk_conversation_send(conversation, text.as_ptr()) };
        assert!(
            code == KK_OK || code == KK_ERR_TURN,
            "send returned {code}: {}",
            last_error()
        );

        // Between turns the same readers work again.
        let usage = unsafe { kk_conversation_context_usage(conversation) };
        assert!(!usage.is_null(), "{}", last_error());
        take_string(usage);

        unsafe {
            kk_conversation_free(conversation);
            kk_agent_free(agent);
        }
        let attempts = state.attempts.lock().unwrap().clone();
        attempts
    });

    let by_name = |name: &str| {
        attempts
            .iter()
            .find(|(call, _)| *call == name)
            .unwrap_or_else(|| panic!("the callback never tried `{name}`: {attempts:?}"))
            .1
            .clone()
    };
    for reader in ["usage", "messages", "context_usage"] {
        let outcome = by_name(reader);
        assert!(
            outcome.starts_with("null: ") && outcome.contains("turn is running"),
            "{reader} from the callback should report busy, got {outcome:?}"
        );
    }
    assert_eq!(by_name("set_model"), KK_ERR_BUSY.to_string());
    assert_eq!(by_name("restore"), KK_ERR_BUSY.to_string());
    assert_eq!(by_name("compact"), KK_ERR_BUSY.to_string());
    assert_eq!(by_name("interrupt"), KK_OK.to_string());
}

/// A conversation must keep working after the agent handle was freed: it holds
/// its own reference to the runtime and callbacks.
#[test]
fn a_conversation_outlives_its_agent_handle() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let base_url = runtime.block_on(fake_endpoint(vec![text_response("still here")]));
    let mut h = build_agent(&base_url, "ping", true, "auto");

    let conversation = unsafe { kk_conversation_new(h.agent, std::ptr::null()) };
    assert!(!conversation.is_null(), "{}", last_error());

    // Free the agent first, the way an app that drops its `agent` variable does.
    unsafe { kk_agent_free(h.agent) };
    h.agent = std::ptr::null_mut();

    let text = CString::new("anyone there?").unwrap();
    let code = unsafe { kk_conversation_send(conversation, text.as_ptr()) };
    assert_eq!(code, KK_OK, "{}", last_error());
    let events = h.state.lock().unwrap().events.clone();
    assert_eq!(texts(&events), "still here");

    unsafe { kk_conversation_free(conversation) };
}

/// Freeing a conversation while a turn is still running on another thread must
/// not pull the state out from under that turn.
#[test]
fn freeing_a_conversation_during_a_turn_is_safe() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let base_url = runtime.block_on(hanging_endpoint());
    let mut h = build_agent(&base_url, "ping", true, "auto");
    let conversation = unsafe { kk_conversation_new(h.agent, std::ptr::null()) };

    let conversation_addr = conversation as usize;
    let sender = std::thread::spawn(move || {
        let text = CString::new("think forever").unwrap();
        unsafe { kk_conversation_send(conversation_addr as *mut KkConversation, text.as_ptr()) }
    });

    // Let the turn reach the model call, then drop every handle the host has
    // while it is still running. The turn only stops because it is interrupted
    // first; both the interrupt and the frees race with it.
    std::thread::sleep(std::time::Duration::from_millis(300));
    unsafe {
        kk_conversation_interrupt(conversation);
        kk_conversation_free(conversation);
        kk_agent_free(h.agent);
    }
    h.agent = std::ptr::null_mut();

    let code = within_seconds(30, move || {
        sender.join().expect("send thread must not panic")
    });
    assert!(
        code == KK_OK || code == KK_ERR_TURN,
        "unexpected send result: {code}"
    );
}
