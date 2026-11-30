//! A host that owns the network carries the model calls through
//! `kk_set_http_transport`: no socket is opened by the library, the answer
//! streams in through `kk_http_response_*`, and the agent behaves as usual.
//!
//! Its own test binary: the transport is process-wide.

use std::ffi::{c_char, c_void, CStr, CString};
use std::sync::Mutex;

use kkagent_ffi::*;
use serde_json::{json, Value};

/// What the fake host saw and what it answers.
struct Host {
    requests: Mutex<Vec<(Value, String)>>,
    status: i32,
    /// Pieces of the body, delivered one `kk_http_response_chunk` each.
    chunks: Vec<String>,
}

unsafe extern "C" fn http_cb(
    user_data: *mut c_void,
    request_json: *const c_char,
    body: *const u8,
    body_len: usize,
    response: *mut KkHttpResponse,
) -> i32 {
    let host = &*(user_data as *const Host);
    let request: Value =
        serde_json::from_str(&CStr::from_ptr(request_json).to_string_lossy()).unwrap();
    let body = String::from_utf8_lossy(std::slice::from_raw_parts(body, body_len)).into_owned();
    host.requests.lock().unwrap().push((request, body));

    let headers = CString::new(r#"{"content-type":"text/event-stream"}"#).unwrap();
    assert_eq!(
        kk_http_response_start(response, host.status, headers.as_ptr()),
        KK_OK
    );
    // A second start is refused.
    assert_eq!(
        kk_http_response_start(response, host.status, headers.as_ptr()),
        KK_ERR_INVALID_ARGUMENT
    );
    for chunk in &host.chunks {
        assert_eq!(
            kk_http_response_chunk(response, chunk.as_ptr(), chunk.len()),
            KK_OK
        );
    }
    0
}

#[derive(Default)]
struct Events(Mutex<Vec<Value>>);

unsafe extern "C" fn event_cb(user_data: *mut c_void, event_json: *const c_char) {
    let events = &*(user_data as *const Events);
    if let Ok(value) = serde_json::from_str::<Value>(&CStr::from_ptr(event_json).to_string_lossy())
    {
        events.0.lock().unwrap().push(value);
    }
}

fn config() -> CString {
    CString::new(
        json!({
            "providers": [{
                "name":"fake","type":"openai","api_key":"sk-host",
                // Nothing listens here and the name does not resolve: a call that
                // reached the network instead of the host could not succeed.
                "base_url":"https://model.invalid/v1",
                "custom_headers": {"x-team": "blue"}
            }],
            "models": [{
                "alias":"test/model","provider":"fake","model":"test-model",
                "max_context_size":200000,"max_output_size":8000
            }],
            "default_model":"test/model"
        })
        .to_string(),
    )
    .unwrap()
}

/// One turn against a fresh agent; returns the send code and the events.
fn turn(text: &str) -> (i32, Vec<Value>) {
    let events = Events::default();
    let raw = &events as *const Events as *mut c_void;
    let config = config();
    let tools = CString::new("[]").unwrap();
    let options = CString::new(
        json!({
            "working_dir": std::env::temp_dir().to_string_lossy(),
            "permission_mode": "auto",
            "system_prompt": "Be terse.",
            "max_steps_per_turn": 4
        })
        .to_string(),
    )
    .unwrap();
    unsafe {
        let agent = kk_agent_new(
            config.as_ptr(),
            tools.as_ptr(),
            options.as_ptr(),
            None,
            std::ptr::null_mut(),
            Some(event_cb),
            raw,
            None,
            std::ptr::null_mut(),
        );
        assert!(!agent.is_null());
        let conversation = kk_conversation_new(agent, std::ptr::null());
        let message = CString::new(text).unwrap();
        let code = kk_conversation_send(conversation, message.as_ptr());
        kk_conversation_free(conversation);
        kk_agent_free(agent);
        let seen = events.0.lock().unwrap().clone();
        (code, seen)
    }
}

fn sse(parts: &[Value]) -> Vec<String> {
    let mut chunks: Vec<String> = parts
        .iter()
        .map(|part| format!("data: {part}\n\n"))
        .collect();
    chunks.push("data: [DONE]\n\n".to_string());
    chunks
}

#[test]
fn the_host_carries_the_model_call_and_streams_the_answer_back() {
    let mut chunks = sse(&[
        json!({"choices":[{"delta":{"content":"hel"}}]}),
        json!({"choices":[{"delta":{"content":"lo host"},"finish_reason":"stop"}]}),
    ]);
    // Split one event across two chunks: the byte stream, not the event, is what
    // the host forwards.
    let first = chunks.remove(0);
    let (head, tail) = first.split_at(10);
    chunks.insert(0, tail.to_string());
    chunks.insert(0, head.to_string());

    let host = Host {
        requests: Mutex::new(Vec::new()),
        status: 200,
        chunks,
    };
    assert_eq!(
        unsafe { kk_set_http_transport(Some(http_cb), &host as *const Host as *mut c_void) },
        KK_OK
    );

    let (code, events) = turn("hi");
    assert_eq!(code, KK_OK);
    let text: String = events
        .iter()
        .filter(|event| event["type"] == "text")
        .filter_map(|event| event["text"].as_str())
        .collect();
    assert_eq!(text, "hello host");

    let requests = host.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    let (request, body) = &requests[0];
    assert_eq!(request["url"], "https://model.invalid/v1/chat/completions");
    assert_eq!(request["headers"]["authorization"], "Bearer sk-host");
    assert_eq!(request["headers"]["x-team"], "blue");
    assert_eq!(request["headers"]["accept"], "text/event-stream");
    assert_eq!(request["timeouts"]["connect_ms"], 30_000);
    assert_eq!(request["timeouts"]["read_idle_ms"], 180_000);
    assert!(request["timeouts"]["total_ms"].is_null());
    let sent: Value = serde_json::from_str(body).unwrap();
    assert_eq!(sent["model"], "test-model");
    assert_eq!(sent["stream"], true);
    drop(requests);

    // The host's status is the model's status: a rejected key is reported as
    // such, with what the host returned as the reason, and not retried.
    let rejecting = Host {
        requests: Mutex::new(Vec::new()),
        status: 401,
        chunks: vec![r#"{"error":"bad key from the host"}"#.to_string()],
    };
    assert_eq!(
        unsafe { kk_set_http_transport(Some(http_cb), &rejecting as *const Host as *mut c_void) },
        KK_OK
    );
    let (code, events) = turn("hi again");
    assert_ne!(code, KK_OK);
    let reported = events
        .iter()
        .filter(|event| event["type"] == "error")
        .map(|event| event.to_string())
        .collect::<String>();
    assert!(
        reported.contains("401") && reported.contains("bad key from the host"),
        "{reported}"
    );
    assert_eq!(rejecting.requests.lock().unwrap().len(), 1);

    // Clearing it goes back to the built-in client (or, in a build without
    // one, to "no HTTP transport"); either way the host is no longer called.
    assert_eq!(
        unsafe { kk_set_http_transport(None, std::ptr::null_mut()) },
        KK_OK
    );
}

#[test]
fn response_calls_reject_bad_arguments() {
    unsafe {
        assert_eq!(
            kk_http_response_start(std::ptr::null_mut(), 200, std::ptr::null()),
            KK_ERR_INVALID_ARGUMENT
        );
        assert_eq!(
            kk_http_response_chunk(std::ptr::null_mut(), std::ptr::null(), 0),
            KK_ERR_INVALID_ARGUMENT
        );
        // Must not crash.
        kk_http_response_fail(std::ptr::null_mut(), std::ptr::null());
    }
}
