//! C ABI over [`kkagent_sdk`].
//!
//! Lets a non-Rust program (Swift, Objective-C, C, C++) embed the agent loop
//! without a Rust toolchain or a sidecar process — the library is linked into
//! the host binary, which is what makes this usable on iOS where spawning a
//! helper process is not allowed.
//!
//! # Design
//!
//! - **One opaque handle per object.** `kk_agent_*` and `kk_conversation_*`
//!   operate on pointers returned by a `*_new`; every one of them has a
//!   matching `*_free`. A conversation keeps the agent's runtime and callbacks
//!   alive by itself, so the two may be freed in either order, and freeing a
//!   conversation while a call on it is still running on another thread is
//!   safe. A handle must still never be *used* after it was freed, and never
//!   freed from inside a callback.
//! - **JSON at the boundary.** Task payloads (tool specs, model config, events,
//!   tool results, errors) cross as UTF-8 NUL-terminated JSON strings. Adding a
//!   field to an event does not change the ABI, so a Swift client built against
//!   an older header keeps working.
//! - **Callbacks are synchronous.** The host's tool and event callbacks run on
//!   a worker thread owned by the library; a tool callback must return before
//!   the turn continues. Blocking them stalls that turn only.
//! - **No panics across the boundary.** Every entry point wraps its body in
//!   `catch_unwind`; a panic becomes an error code, never unwinding into the
//!   caller's frame.
//!
//! # Threading
//!
//! A `kk_agent` is shareable: conversations may run on different threads. A
//! single `kk_conversation` must not run two turns at once (`kk_conversation_send`
//! returns [`KK_ERR_BUSY`] instead of blocking).
//!
//! While a turn runs, only the calls that touch a channel are available:
//! `kk_conversation_interrupt` and the question functions, from any thread and
//! from inside the event callback. Calls that read the conversation (`usage`,
//! `messages`, `context_usage`, `set_model`, `compact`) never wait for the turn
//! to finish; they report busy instead (NULL / [`KK_ERR_BUSY`], reason in
//! [`kk_last_error`]). Waiting would deadlock when made from the event
//! callback, which runs on the turn's own thread.

use std::ffi::{c_char, c_void, CStr, CString};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use kkagent_sdk::{Agent, AgentBuilder, ApprovalOutcome, Event, ToolOutput};
use serde_json::{json, Value};

pub mod transport;
pub use transport::*;

// ---------------------------------------------------------------------------
// Error codes
// ---------------------------------------------------------------------------

/// Success.
pub const KK_OK: i32 = 0;
/// A NULL pointer, invalid UTF-8, or a handle of the wrong kind was passed.
pub const KK_ERR_INVALID_ARGUMENT: i32 = 1;
/// Building the agent failed (bad model config, duplicate tool name, …).
pub const KK_ERR_BUILD: i32 = 2;
/// The turn failed: model error, tool error, or internal failure.
pub const KK_ERR_TURN: i32 = 3;
/// A turn is already running on this conversation.
pub const KK_ERR_BUSY: i32 = 4;
/// The library panicked. Nothing is corrupted, but the call did not complete.
pub const KK_ERR_PANIC: i32 = 5;

// ---------------------------------------------------------------------------
// Callback types
// ---------------------------------------------------------------------------

/// Execute a tool the host registered.
///
/// * `tool_name` and `input_json` are valid for the duration of the call only.
/// * Return a NUL-terminated UTF-8 JSON object:
///   `{"content":"…","is_error":false}`
///   or `{"content":"…","is_error":true}` to report a tool failure the model
///   should read. Returning NULL is treated as an empty successful result.
/// * The library reads the returned buffer as soon as the callback returns and
///   never frees it. Return a buffer from [`kk_result_ok`] / [`kk_result_err`]
///   (which owns it for you), a static string, or one of your own that stays
///   valid until the next callback on this thread.
/// * The callback runs on a library thread of its own, never on the thread
///   that drives the turn, so a slow tool delays that tool only. The turn
///   itself still waits for it to return.
pub type KkToolFn = Option<
    unsafe extern "C" fn(
        user_data: *mut c_void,
        tool_name: *const c_char,
        input_json: *const c_char,
    ) -> *const c_char,
>;

/// Observe what a turn produces.
///
/// `event_json` is one NUL-terminated UTF-8 JSON object with a `"type"` field:
/// `text`, `thinking`, `tool_call`, `tool_result`, `interrupted`, `compacted`,
/// `usage`, `retrying`, `turn_end`, `error`.
pub type KkEventFn =
    Option<unsafe extern "C" fn(user_data: *mut c_void, event_json: *const c_char)>;

/// Decide whether a tool may run.
///
/// `request_json` is `{"approval_id","tool_name","action","input"}`.
/// Return one of the [`ApprovalOutcome`] strings: `"approve"`,
/// `"approve_always"`, `"cancel"`, or `"reject:<reason>"`.
/// Returning NULL rejects with a generic reason.
pub type KkApprovalFn = Option<
    unsafe extern "C" fn(user_data: *mut c_void, request_json: *const c_char) -> *const c_char,
>;

// ---------------------------------------------------------------------------
// Helpers exported for hosts
// ---------------------------------------------------------------------------

/// Build a successful tool result, to return straight from a tool callback.
///
/// The buffer belongs to the library: it stays valid until the next
/// `kk_result_ok` / `kk_result_err` call on the same thread, which is long
/// enough because the library reads it the moment the callback returns. Do
/// **not** free it.
///
/// # Safety
/// `content` must be a NUL-terminated UTF-8 string or NULL.
#[no_mangle]
pub unsafe extern "C" fn kk_result_ok(content: *const c_char) -> *const c_char {
    tool_result_json(content, false)
}

/// Build a failed tool result (the model reads `content` as the error), to
/// return straight from a tool callback. Same ownership as [`kk_result_ok`].
///
/// # Safety
/// `content` must be a NUL-terminated UTF-8 string or NULL.
#[no_mangle]
pub unsafe extern "C" fn kk_result_err(content: *const c_char) -> *const c_char {
    tool_result_json(content, true)
}

// The last result built on this thread. Owning it here (rather than handing out
// a fresh allocation) is what lets a callback return it without anyone having to
// free it afterwards: by the time the callback returns, the library has nothing
// left to do but read it.
thread_local! {
    static RESULT_SLOT: std::cell::RefCell<Option<CString>> = const { std::cell::RefCell::new(None) };
}

unsafe fn tool_result_json(content: *const c_char, is_error: bool) -> *const c_char {
    let text = c_string(content).unwrap_or_default();
    let payload = json!({ "content": text, "is_error": is_error });
    let built = into_c_string(payload.to_string());
    RESULT_SLOT.with(|slot| {
        let mut slot = slot.borrow_mut();
        let held = slot.insert(built);
        held.as_ptr()
    })
}

/// Free a string the library returned (for example from [`kk_last_error`]).
///
/// # Safety
/// `ptr` must come from this library and must not be freed twice.
#[no_mangle]
pub unsafe extern "C" fn kk_string_free(ptr: *mut c_char) {
    if !ptr.is_null() {
        drop(CString::from_raw(ptr));
    }
}

// ---------------------------------------------------------------------------
// Internal utilities
// ---------------------------------------------------------------------------

unsafe fn c_string(ptr: *const c_char) -> Option<String> {
    if ptr.is_null() {
        return None;
    }
    CStr::from_ptr(ptr).to_str().ok().map(str::to_string)
}

fn into_c_string(value: String) -> CString {
    // A NUL inside the payload would truncate the string the host reads, so
    // strip it rather than hand over a silently-cut JSON document.
    let sanitized = value.replace('\0', "");
    CString::new(sanitized).unwrap_or_else(|_| CString::new("").expect("empty"))
}

/// Run `body`, converting a panic into [`KK_ERR_PANIC`].
fn guarded<F>(body: F) -> i32
where
    F: FnOnce() -> i32,
{
    match catch_unwind(AssertUnwindSafe(body)) {
        Ok(code) => code,
        Err(payload) => {
            let message = panic_message(&payload);
            tracing::error!("panic across the C ABI: {message}");
            KK_ERR_PANIC
        }
    }
}

fn panic_message(payload: &Box<dyn std::any::Any + Send>) -> String {
    if let Some(text) = payload.downcast_ref::<&str>() {
        (*text).to_string()
    } else if let Some(text) = payload.downcast_ref::<String>() {
        text.clone()
    } else {
        "unknown panic".into()
    }
}

/// Owns the tokio runtime that drives every turn.
///
/// The host never sees tokio: blocking entry points call `block_on` here, and
/// the runtime is shut down when the agent handle is freed.
pub(crate) struct Runtime {
    pub(crate) rt: tokio::runtime::Runtime,
}

impl Runtime {
    fn new() -> Result<Self, String> {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .thread_name("kkagent-ffi")
            .build()
            .map_err(|error| format!("could not start the async runtime: {error}"))?;
        Ok(Self { rt })
    }
}

// Last error message per thread, readable with `kk_last_error`.
// Thread-local rather than global: two conversations failing concurrently must
// not overwrite each other's diagnostics.
thread_local! {
    static LAST_ERROR: std::cell::RefCell<Option<CString>> = const { std::cell::RefCell::new(None) };
}

fn set_last_error(message: impl Into<String>) {
    let owned = into_c_string(message.into());
    LAST_ERROR.with(|slot| {
        *slot.borrow_mut() = Some(owned);
    });
}

/// The most recent error message on the calling thread, or NULL if none.
///
/// Free the returned pointer with [`kk_string_free`] when done.
#[no_mangle]
pub extern "C" fn kk_last_error() -> *mut c_char {
    LAST_ERROR.with(|slot| {
        slot.borrow()
            .as_ref()
            .map(|message| message.to_string_lossy().into_owned())
            .map(into_c_string)
            .map(CString::into_raw)
            .unwrap_or(std::ptr::null_mut())
    })
}

// ---------------------------------------------------------------------------
// Tool bridge
// ---------------------------------------------------------------------------

/// A tool implemented by the host, invoked through [`KkToolFn`].
struct CCallbackTool {
    name: String,
    description: String,
    schema: Value,
    read_only: bool,
    callback: unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char) -> *const c_char,
    user_data: *mut c_void,
}

// The host promises its `user_data` may be used from the threads the library
// calls back on; that is the same contract every C callback API has.
unsafe impl Send for CCallbackTool {}
unsafe impl Sync for CCallbackTool {}

/// One tool callback invocation, movable to a blocking-pool thread.
struct HostCall {
    callback: unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char) -> *const c_char,
    user_data: *mut c_void,
    name: String,
    input_json: String,
}

// Same contract as `CCallbackTool`: the host's `user_data` is usable from the
// library's callback threads.
unsafe impl Send for HostCall {}

impl HostCall {
    /// Call the host and copy its answer out before anything can reuse the buffer.
    fn run(self) -> String {
        let name = into_c_string(self.name);
        let input_json = into_c_string(self.input_json);
        // SAFETY: the callback and its user_data were provided by the host and
        // are valid until the agent and all its conversations are freed.
        let raw = unsafe {
            (self.callback)(
                self.user_data,
                name.as_ptr(),
                input_json.as_ptr() as *const c_char,
            )
        };
        unsafe { c_string(raw) }.unwrap_or_default()
    }
}

#[async_trait::async_trait]
impl kkagent_sdk::Tool for CCallbackTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn read_only(&self) -> bool {
        self.read_only
    }

    fn parameters_schema(&self) -> Value {
        self.schema.clone()
    }

    async fn execute(
        &self,
        input: Value,
        _ctx: &kkagent_sdk::ToolContext,
    ) -> anyhow::Result<ToolOutput> {
        // The host's callback is blocking C code. Calling it from this async
        // task would hold a runtime worker for as long as it runs, and the
        // runtime has only two: two slow tools in parallel would stall the model
        // stream too. A blocking-pool thread takes the call instead, and the
        // result is read there, on the thread that built it.
        let call = HostCall {
            callback: self.callback,
            user_data: self.user_data,
            name: self.name.clone(),
            input_json: input.to_string(),
        };
        let payload = tokio::task::spawn_blocking(move || call.run())
            .await
            .map_err(|error| {
                anyhow::anyhow!("tool `{}` callback did not finish: {error}", self.name)
            })?;
        if payload.trim().is_empty() {
            return Ok(ToolOutput::success(""));
        }
        let parsed: Value = serde_json::from_str(&payload).map_err(|error| {
            anyhow::anyhow!("tool `{}` returned invalid JSON: {error}", self.name)
        })?;
        let content = parsed
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let is_error = parsed
            .get("is_error")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        Ok(if is_error {
            ToolOutput::error(content)
        } else {
            ToolOutput::success(content)
        })
    }
}

// ---------------------------------------------------------------------------
// Agent handle
// ---------------------------------------------------------------------------

/// What an agent handle and every conversation made from it share.
///
/// Each conversation holds its own reference, so the runtime, the agent and the
/// callbacks live until the *last* handle is freed: freeing the agent handle
/// before its conversations is safe (it used to leave them pointing at freed
/// memory).
struct AgentShared {
    agent: Arc<Agent>,
    runtime: Runtime,
    event_cb: KkEventFn,
    event_user_data: *mut c_void,
}

// SAFETY: the only non-thread-safe field is `event_user_data`, an opaque
// pointer the host handed us. It is never dereferenced here, only passed back
// to the host's callback, and the host promises (as with every C callback API)
// that the callback may run on a library thread.
unsafe impl Send for AgentShared {}
unsafe impl Sync for AgentShared {}

/// Opaque agent handle.
pub struct KkAgent {
    shared: Arc<AgentShared>,
}

/// Opaque conversation handle.
///
/// The handle is a counted reference (`Arc::into_raw`). Every entry point
/// takes its own reference for the duration of the call, so freeing the handle
/// while a call is still running on another thread cannot free the state under
/// it; the memory goes away when the last in-flight call returns.
///
/// The [`kkagent_sdk::Conversation`] itself lives behind a mutex because a turn needs `&mut`
/// and holds it for the whole turn. Calls that need the conversation
/// ([`kk_conversation_usage`], [`kk_conversation_messages`], …) therefore never
/// *wait* for that mutex — they `try_lock` it and report busy — because
/// waiting would deadlock when made from the event callback (same thread as
/// the turn) and would stall a UI thread otherwise. What a host needs *while* a
/// turn runs (interrupt, answering questions) goes through the lock-free
/// handles below.
pub struct KkConversation {
    shared: Arc<AgentShared>,
    conversation: std::sync::Mutex<kkagent_sdk::Conversation>,
    /// Lock-free handles, created once and valid for the conversation's life.
    interruptor: kkagent_sdk::Interruptor,
    answerer: kkagent_sdk::Answerer,
    running: AtomicBool,
}

/// Take a counted reference to the conversation behind `ptr`.
///
/// # Safety
/// `ptr` must be NULL or a handle from [`kk_conversation_new`] that has not
/// been freed.
unsafe fn conversation_ref(ptr: *const KkConversation) -> Option<Arc<KkConversation>> {
    if ptr.is_null() {
        return None;
    }
    Arc::increment_strong_count(ptr);
    Some(Arc::from_raw(ptr))
}

/// Lock the conversation if no turn (or compaction) is using it; otherwise
/// record why not and return `None`. Never blocks.
fn lock_if_idle(
    handle: &KkConversation,
) -> Option<std::sync::MutexGuard<'_, kkagent_sdk::Conversation>> {
    match handle.conversation.try_lock() {
        Ok(guard) => Some(guard),
        Err(std::sync::TryLockError::Poisoned(poisoned)) => Some(poisoned.into_inner()),
        Err(std::sync::TryLockError::WouldBlock) => {
            set_last_error(
                "a turn is running on this conversation; this call is only available \
                 between turns (events report progress while it runs)",
            );
            None
        }
    }
}

/// A conversation's event callback, holding the raw pointer for the duration of
/// the turn.
struct EventSink {
    cb: unsafe extern "C" fn(*mut c_void, *const c_char),
    user_data: *mut c_void,
}

impl EventSink {
    fn emit(&self, event: &Event) {
        let payload = into_c_string(event_to_json(event).to_string());
        unsafe { (self.cb)(self.user_data, payload.as_ptr()) };
    }
}

/// Render an [`Event`] as the JSON object the host parses.
fn event_to_json(event: &Event) -> Value {
    match event {
        Event::Text(text) => json!({"type": "text", "text": text}),
        Event::Thinking(text) => json!({"type": "thinking", "text": text}),
        Event::ToolCall { id, name, input } => {
            json!({"type": "tool_call", "id": id, "name": name, "input": input})
        }
        Event::ToolResult {
            id,
            name,
            output,
            is_error,
        } => json!({
            "type": "tool_result",
            "id": id,
            "name": name,
            "output": output,
            "is_error": is_error,
        }),
        Event::Interrupted => json!({"type": "interrupted"}),
        Event::Compacted { dropped_messages } => {
            json!({"type": "compacted", "dropped_messages": dropped_messages})
        }
        Event::Usage(usage) => json!({
            "type": "usage",
            "input_tokens": usage.input_tokens,
            "output_tokens": usage.output_tokens,
            "cache_creation_input_tokens": usage.cache_creation_input_tokens,
            "cache_read_input_tokens": usage.cache_read_input_tokens,
        }),
        Event::Retrying {
            attempt,
            reason,
            wait_seconds,
        } => json!({
            "type": "retrying",
            "attempt": attempt,
            "reason": reason,
            "wait_seconds": wait_seconds,
        }),
        Event::QuestionAsked {
            question_id,
            text,
            options,
            allow_free_text,
            allow_multiple,
        } => json!({
            "type": "question_asked",
            "question_id": question_id,
            "text": text,
            "options": options
                .iter()
                .map(|option| json!({"id": option.id, "label": option.label}))
                .collect::<Vec<_>>(),
            "allow_free_text": allow_free_text,
            "allow_multiple": allow_multiple,
        }),
        Event::TurnEnd => json!({"type": "turn_end"}),
        Event::Error(message) => json!({"type": "error", "message": message}),
    }
}

/// An approval handler that calls back into the host.
struct CApprovalHandler {
    cb: unsafe extern "C" fn(*mut c_void, *const c_char) -> *const c_char,
    user_data: *mut c_void,
}

unsafe impl Send for CApprovalHandler {}
unsafe impl Sync for CApprovalHandler {}

#[async_trait::async_trait]
impl kkagent_sdk::ApprovalHandler for CApprovalHandler {
    async fn approve(&self, request: &kkagent_protocol::ApprovalRequest) -> ApprovalOutcome {
        let payload = json!({
            "approval_id": request.approval_id,
            "tool_name": request.tool_name,
            "action": request.action,
            "input": request.tool_input_display,
        });
        let payload = into_c_string(payload.to_string());
        let raw = unsafe { (self.cb)(self.user_data, payload.as_ptr()) };
        let answer = unsafe { c_string(raw) }.unwrap_or_default();
        parse_approval(&answer)
    }
}

fn parse_approval(answer: &str) -> ApprovalOutcome {
    let trimmed = answer.trim();
    if let Some(reason) = trimmed.strip_prefix("reject:") {
        return ApprovalOutcome::Reject(reason.to_string());
    }
    match trimmed {
        "approve" => ApprovalOutcome::Approve,
        "approve_always" => ApprovalOutcome::ApproveAlways,
        "cancel" => ApprovalOutcome::Cancel,
        // An unreadable answer must not silently grant permission.
        "" => ApprovalOutcome::Reject("the host did not answer the approval request".into()),
        other => ApprovalOutcome::Reject(format!("unrecognized approval answer: {other}")),
    }
}

/// Create an agent.
///
/// `config_json` is the model configuration:
/// ```json
/// {
///   "providers": [{"name":"openai","type":"openai","api_key":"sk-…","base_url":null}],
///   "models": [{"alias":"gpt","provider":"openai","model":"gpt-4o-mini",
///               "max_context_size":128000,"max_output_size":4096,
///               "capabilities":["tool_use"]}],
///   "default_model": "gpt"
/// }
/// ```
///
/// `tools_json` is an array of tool descriptions:
/// ```json
/// [{"name":"lookup","description":"…","parameters":{…},"read_only":true}]
/// ```
/// `parameters` is the JSON schema the model sees. Each tool is dispatched to
/// `tool_cb`.
///
/// `options_json`, when not NULL, may carry:
/// `{"working_dir":"/path","permission_mode":"auto",
///   "system_prompt":"…","max_steps_per_turn":16,
///   "load_project_instructions":false,
///   "data_dir":"/path","audit_log":"/path/audit.jsonl",
///   "enable_questions":false,"max_attempts_per_step":10,
///   "retry_base_delay_seconds":1,
///   "compaction":{"auto":true,"trigger_ratio":0.85,
///                 "reserved_output_tokens":50000}}`.
///
/// The library keeps no session records and opens no database: the host saves
/// `kk_conversation_messages` and hands the history back with
/// `kk_conversation_restore_messages`. A plain conversation writes no file
/// at all. `data_dir` is where the scratch files of a conversation that does
/// have to write (snapshots before a file edit, oversized tool output) go —
/// created on demand, deleted with the conversation; without it the OS temp
/// dir is used, so a mobile app should set it. Nothing is audited unless
/// `audit_log` names a file.
///
/// On success the returned pointer must be freed with [`kk_agent_free`].
/// On failure the return value is NULL and [`kk_last_error`] explains why.
///
/// # Safety
/// All string arguments must be NUL-terminated UTF-8 or NULL, and `tool_cb`
/// must stay callable until [`kk_agent_free`].
#[no_mangle]
pub unsafe extern "C" fn kk_agent_new(
    config_json: *const c_char,
    tools_json: *const c_char,
    options_json: *const c_char,
    tool_cb: KkToolFn,
    tool_user_data: *mut c_void,
    event_cb: KkEventFn,
    event_user_data: *mut c_void,
    approval_cb: KkApprovalFn,
    approval_user_data: *mut c_void,
) -> *mut KkAgent {
    let result = catch_unwind(AssertUnwindSafe(|| {
        let config = c_string(config_json)
            .ok_or_else(|| "config_json must be a UTF-8 JSON string".to_string())?;
        let tools = c_string(tools_json).unwrap_or_else(|| "[]".to_string());
        let options = c_string(options_json).unwrap_or_else(|| "{}".to_string());

        let runtime = Runtime::new()?;
        let agent = runtime
            .rt
            .block_on(build_agent(
                &config,
                &tools,
                &options,
                tool_cb,
                tool_user_data,
                approval_cb,
                approval_user_data,
            ))
            .map_err(|error| error.to_string())?;
        Ok::<KkAgent, String>(KkAgent {
            shared: Arc::new(AgentShared {
                agent,
                runtime,
                event_cb,
                event_user_data,
            }),
        })
    }));

    match result {
        Ok(Ok(agent)) => Box::into_raw(Box::new(agent)),
        Ok(Err(message)) => {
            set_last_error(message);
            std::ptr::null_mut()
        }
        Err(payload) => {
            set_last_error(panic_message(&payload));
            std::ptr::null_mut()
        }
    }
}

async fn build_agent(
    config_json: &str,
    tools_json: &str,
    options_json: &str,
    tool_cb: KkToolFn,
    tool_user_data: *mut c_void,
    approval_cb: KkApprovalFn,
    approval_user_data: *mut c_void,
) -> anyhow::Result<Arc<Agent>> {
    use kkagent_sdk::{ModelBuilder, ModelSpec, ProviderSpec};

    let config: Value = serde_json::from_str(config_json)
        .map_err(|error| anyhow::anyhow!("config_json is not valid JSON: {error}"))?;

    let mut model_builder = ModelBuilder::new();
    for provider in config
        .get("providers")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let name = provider
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("every provider needs a `name`"))?;
        let provider_type = provider
            .get("type")
            .or_else(|| provider.get("provider_type"))
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("provider `{name}` needs a `type`"))?;
        let mut spec = match provider.get("api_key").and_then(Value::as_str) {
            Some(key) => ProviderSpec::new(name, provider_type, key),
            None => ProviderSpec::keyless(name, provider_type),
        };
        if let Some(url) = provider.get("base_url").and_then(Value::as_str) {
            spec = spec.with_base_url(url);
        }
        if let Some(headers) = provider.get("custom_headers").and_then(Value::as_object) {
            for (key, value) in headers {
                if let Some(value) = value.as_str() {
                    spec = spec.with_header(key.clone(), value);
                }
            }
        }
        if let Some(ms) = provider.get("request_timeout_ms").and_then(Value::as_u64) {
            spec = spec.with_request_timeout_ms(ms);
        }
        model_builder = model_builder.provider(spec);
    }

    for model in config
        .get("models")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let alias = model
            .get("alias")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("every model needs an `alias`"))?;
        let provider = model
            .get("provider")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("model `{alias}` needs a `provider`"))?;
        let upstream = model
            .get("model")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("model `{alias}` needs an upstream `model` id"))?;
        let mut spec = ModelSpec::new(alias, provider, upstream);
        if let Some(size) = model.get("max_context_size").and_then(Value::as_u64) {
            spec = spec.with_context_window(size);
        }
        if let Some(size) = model.get("max_output_size").and_then(Value::as_u64) {
            spec = spec.with_max_output(size);
        }
        if let Some(capabilities) = model.get("capabilities").and_then(Value::as_array) {
            spec = spec.with_capabilities(
                capabilities
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string),
            );
        }
        model_builder = model_builder.model(spec);
    }

    if let Some(default) = config.get("default_model").and_then(Value::as_str) {
        model_builder = model_builder.default_model(default);
    }

    let app_config = model_builder.build()?;

    let options: Value = serde_json::from_str(options_json)
        .map_err(|error| anyhow::anyhow!("options_json is not valid JSON: {error}"))?;
    let mut builder = AgentBuilder::new(app_config);

    if let Some(dir) = options.get("working_dir").and_then(Value::as_str) {
        builder = builder.working_dir(dir);
    }
    if let Some(prompt) = options.get("system_prompt").and_then(Value::as_str) {
        builder = builder.system_prompt(prompt);
    }
    if let Some(steps) = options.get("max_steps_per_turn").and_then(Value::as_u64) {
        builder = builder.max_steps_per_turn(steps as u32);
    }
    if let Some(load) = options
        .get("load_project_instructions")
        .and_then(Value::as_bool)
    {
        builder = builder.load_project_instructions(load);
    }
    if options.get("persist_sessions").and_then(Value::as_bool) == Some(true) {
        // Refuse rather than ignore: a host that believes its sessions are
        // being kept would otherwise lose them without a word.
        anyhow::bail!(
            "`persist_sessions` was removed: kkagent keeps no session records of its own. \
             Save kk_conversation_messages() after each turn and continue with \
             kk_conversation_restore_messages()"
        );
    }
    if let Some(dir) = options.get("data_dir").and_then(Value::as_str) {
        builder = builder.data_dir(dir);
    }
    if let Some(path) = options.get("audit_log").and_then(Value::as_str) {
        builder = builder.audit_log(path);
    }
    if let Some(enable) = options.get("enable_questions").and_then(Value::as_bool) {
        builder = builder.enable_questions(enable);
    }
    if let Some(attempts) = options.get("max_attempts_per_step").and_then(Value::as_u64) {
        builder = builder.max_attempts_per_step(attempts.min(u32::MAX as u64) as u32);
    }
    if let Some(seconds) = options
        .get("retry_base_delay_seconds")
        .and_then(Value::as_u64)
    {
        builder = builder.retry_base_delay(std::time::Duration::from_secs(seconds));
    }
    if let Some(callback) = approval_cb {
        // Without a handler the SDK denies every approval-required call; with
        // one, the host decides. Either way the loop never blocks on us.
        builder = builder.approvals(CApprovalHandler {
            cb: callback,
            user_data: approval_user_data,
        });
    }
    builder = builder.permission_mode(parse_permission_mode(
        options.get("permission_mode").and_then(Value::as_str),
    )?);
    if let Some(compaction) = options.get("compaction") {
        builder = builder.compaction(parse_compaction(compaction));
    }

    let tool_specs: Value = serde_json::from_str(tools_json)
        .map_err(|error| anyhow::anyhow!("tools_json is not valid JSON: {error}"))?;
    let tool_specs = tool_specs
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("tools_json must be a JSON array"))?;
    for spec in tool_specs {
        let name = spec
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("every tool needs a `name`"))?;
        let callback = match tool_cb {
            Some(callback) => callback,
            None => {
                return Err(anyhow::anyhow!(
                    "tool `{name}` was described but no tool callback was given"
                ))
            }
        };
        builder = builder.tool(Arc::new(CCallbackTool {
            name: name.to_string(),
            description: spec
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            schema: spec
                .get("parameters")
                .cloned()
                .unwrap_or_else(|| json!({"type": "object", "properties": {}})),
            read_only: spec
                .get("read_only")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            callback,
            user_data: tool_user_data,
        }));
    }

    builder.build().await
}

/// Read the optional `compaction` object, keeping SDK defaults for absent keys.
fn parse_compaction(value: &Value) -> kkagent_sdk::CompactionPolicy {
    let mut policy = kkagent_sdk::CompactionPolicy::default();
    if let Some(auto) = value.get("auto").and_then(Value::as_bool) {
        policy.auto = auto;
    }
    if let Some(ratio) = value.get("trigger_ratio").and_then(Value::as_f64) {
        policy.trigger_ratio = ratio;
    }
    if let Some(tokens) = value.get("reserved_output_tokens").and_then(Value::as_u64) {
        policy.reserved_output_tokens = tokens;
    }
    policy
}

fn parse_permission_mode(mode: Option<&str>) -> anyhow::Result<kkagent_sdk::PermissionMode> {
    match mode.map(str::trim) {
        None | Some("") | Some("manual") => Ok(kkagent_sdk::PermissionMode::Manual),
        Some("auto") => Ok(kkagent_sdk::PermissionMode::Auto),
        Some("yolo") => Ok(kkagent_sdk::PermissionMode::Yolo),
        Some(other) => Err(anyhow::anyhow!(
            "unknown permission_mode `{other}`; use manual, auto or yolo"
        )),
    }
}

/// Free an agent handle.
///
/// Conversations made from the agent keep what they need alive, so they may be
/// freed before or after this call. The host's callbacks and their `user_data`
/// must stay valid until the last of them is gone. Never call this from inside
/// a callback.
///
/// # Safety
/// `agent` must come from [`kk_agent_new`] and must not be used afterwards.
#[no_mangle]
pub unsafe extern "C" fn kk_agent_free(agent: *mut KkAgent) {
    if agent.is_null() {
        return;
    }
    // Dropping the last reference shuts the async runtime down; a panic there
    // must not unwind into the caller.
    let _ = catch_unwind(AssertUnwindSafe(|| drop(Box::from_raw(agent))));
}

/// Number of tools the agent registered, or a negative error code.
///
/// # Safety
/// `agent` must be a live handle from [`kk_agent_new`].
#[no_mangle]
pub unsafe extern "C" fn kk_agent_tool_count(agent: *const KkAgent) -> i32 {
    if agent.is_null() {
        return -KK_ERR_INVALID_ARGUMENT;
    }
    wrapped(|| (&*agent).shared.agent.tool_names().len() as i32)
}

fn wrapped<F>(body: F) -> i32
where
    F: FnOnce() -> i32,
{
    match catch_unwind(AssertUnwindSafe(body)) {
        Ok(value) => value,
        Err(payload) => {
            set_last_error(panic_message(&payload));
            -KK_ERR_PANIC
        }
    }
}

/// The model alias the agent starts conversations on.
///
/// Free the result with [`kk_string_free`]. NULL on failure.
///
/// # Safety
/// `agent` must be a live handle from [`kk_agent_new`].
#[no_mangle]
pub unsafe extern "C" fn kk_agent_default_model(agent: *const KkAgent) -> *mut c_char {
    if agent.is_null() {
        return std::ptr::null_mut();
    }
    match catch_unwind(AssertUnwindSafe(|| {
        (&*agent)
            .shared
            .agent
            .default_model()
            .map(str::to_string)
            .map(into_c_string)
            .map(CString::into_raw)
    })) {
        Ok(Some(ptr)) => ptr,
        Ok(None) => std::ptr::null_mut(),
        Err(payload) => {
            set_last_error(panic_message(&payload));
            std::ptr::null_mut()
        }
    }
}

// ---------------------------------------------------------------------------
// Conversation handle
// ---------------------------------------------------------------------------

/// Start a conversation. Free it with [`kk_conversation_free`].
///
/// `model_alias` may be NULL to use the agent's default model.
///
/// The conversation keeps the agent's runtime and callbacks alive on its own:
/// it does not matter whether the agent handle or the conversation is freed
/// first.
///
/// # Safety
/// `agent` must be a live handle from [`kk_agent_new`].
#[no_mangle]
pub unsafe extern "C" fn kk_conversation_new(
    agent: *const KkAgent,
    model_alias: *const c_char,
) -> *mut KkConversation {
    if agent.is_null() {
        set_last_error("agent handle is NULL");
        return std::ptr::null_mut();
    }
    let result = catch_unwind(AssertUnwindSafe(|| {
        let shared = Arc::clone(&(&*agent).shared);
        let alias = c_string(model_alias)
            .filter(|alias| !alias.trim().is_empty())
            .unwrap_or_else(|| {
                shared
                    .agent
                    .default_model()
                    .unwrap_or("default")
                    .to_string()
            });
        let conversation = shared.agent.conversation_on(alias);
        // Grab the lock-free handles now: during a turn the conversation is
        // mutably borrowed, and reaching into it for these would mean waiting
        // on the very mutex the turn holds.
        let interruptor = conversation.interruptor();
        let answerer = conversation.answerer();
        Arc::new(KkConversation {
            shared,
            conversation: std::sync::Mutex::new(conversation),
            interruptor,
            answerer,
            running: AtomicBool::new(false),
        })
    }));
    match result {
        Ok(conversation) => Arc::into_raw(conversation) as *mut KkConversation,
        Err(payload) => {
            set_last_error(panic_message(&payload));
            std::ptr::null_mut()
        }
    }
}

/// Free a conversation.
///
/// A call still running on another thread keeps the conversation alive until
/// it returns, so this cannot pull state out from under it — but the handle
/// must not be *used* after this call, and must not be freed from inside a
/// callback.
///
/// # Safety
/// `conversation` must come from [`kk_conversation_new`] and must not be used
/// afterwards.
#[no_mangle]
pub unsafe extern "C" fn kk_conversation_free(conversation: *mut KkConversation) {
    if conversation.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| {
        drop(Arc::from_raw(conversation as *const KkConversation))
    }));
}

/// Send a user message and run the turn to completion, blocking the caller.
///
/// Every event is delivered to the agent's event callback before this returns;
/// the final [`Event::TurnEnd`] (or [`Event::Error`]) is always the last one.
///
/// The event callback runs on the calling thread while the turn is in
/// progress. It may call [`kk_conversation_interrupt`] and the question
/// functions; calls that read the conversation ([`kk_conversation_usage`],
/// [`kk_conversation_context_usage`], …) report busy from there, because the
/// turn is using it.
///
/// Returns [`KK_OK`], [`KK_ERR_BUSY`] if a turn is already running,
/// [`KK_ERR_TURN`] if the turn failed (see [`kk_last_error`]), or another
/// negative code.
///
/// # Safety
/// `conversation` must be a live handle and `text` a UTF-8 C string.
#[no_mangle]
pub unsafe extern "C" fn kk_conversation_send(
    conversation: *mut KkConversation,
    text: *const c_char,
) -> i32 {
    let Some(handle) = conversation_ref(conversation) else {
        set_last_error("conversation handle is NULL");
        return KK_ERR_INVALID_ARGUMENT;
    };
    let Some(text) = c_string(text) else {
        set_last_error("text must be a UTF-8 C string");
        return KK_ERR_INVALID_ARGUMENT;
    };

    if handle
        .running
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        set_last_error("a turn is already running on this conversation");
        return KK_ERR_BUSY;
    }

    let shared = &handle.shared;
    let sink = shared.event_cb.map(|cb| EventSink {
        cb,
        user_data: shared.event_user_data,
    });

    let result = catch_unwind(AssertUnwindSafe(|| {
        let mut guard = match handle.conversation.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        shared.runtime.rt.block_on(async {
            guard
                .send_with(text, |event| {
                    if let Some(sink) = &sink {
                        sink.emit(event);
                    }
                })
                .await
        })
    }));

    handle.running.store(false, Ordering::SeqCst);

    match result {
        Ok(Ok(_)) => KK_OK,
        Ok(Err(error)) => {
            set_last_error(error.to_string());
            KK_ERR_TURN
        }
        Err(payload) => {
            set_last_error(panic_message(&payload));
            KK_ERR_PANIC
        }
    }
}

/// Interrupt the running turn, or prepare to stop the next one.
///
/// Safe to call from any thread, including while [`kk_conversation_send`] is
/// blocking on another thread and from inside the event callback.
///
/// # Safety
/// `conversation` must be a live handle.
#[no_mangle]
pub unsafe extern "C" fn kk_conversation_interrupt(conversation: *const KkConversation) -> i32 {
    guarded(|| {
        let Some(handle) = conversation_ref(conversation) else {
            set_last_error("conversation handle is NULL");
            return KK_ERR_INVALID_ARGUMENT;
        };
        // No mutex: this must work while kk_conversation_send blocks elsewhere.
        handle.interruptor.interrupt();
        KK_OK
    })
}

/// Run `body` on a conversation no turn is using and return its result as a C
/// string.
///
/// Never waits: while a turn runs, the conversation is in use and this returns
/// NULL with the reason in [`kk_last_error`].
unsafe fn with_idle_conversation<F>(conversation: *const KkConversation, body: F) -> *mut c_char
where
    F: FnOnce(&kkagent_sdk::Conversation) -> String,
{
    let Some(handle) = conversation_ref(conversation) else {
        set_last_error("conversation handle is NULL");
        return std::ptr::null_mut();
    };
    match catch_unwind(AssertUnwindSafe(|| {
        lock_if_idle(&handle).map(|guard| body(&guard))
    })) {
        Ok(Some(payload)) => into_c_string(payload).into_raw(),
        Ok(None) => std::ptr::null_mut(),
        Err(payload) => {
            set_last_error(panic_message(&payload));
            std::ptr::null_mut()
        }
    }
}

/// Cumulative token usage of the conversation as JSON:
/// `{"input_tokens":…,"output_tokens":…,"cache_creation_input_tokens":…,
///   "cache_read_input_tokens":…}`.
///
/// Only available between turns: NULL (reason in [`kk_last_error`]) while a
/// turn is running. During a turn, the `usage` event carries the same numbers.
///
/// Free the result with [`kk_string_free`]. NULL on failure.
///
/// # Safety
/// `conversation` must be a live handle.
#[no_mangle]
pub unsafe extern "C" fn kk_conversation_usage(conversation: *const KkConversation) -> *mut c_char {
    with_idle_conversation(conversation, |guard| {
        let usage = guard.usage();
        json!({
            "input_tokens": usage.input_tokens,
            "output_tokens": usage.output_tokens,
            "cache_creation_input_tokens": usage.cache_creation_input_tokens,
            "cache_read_input_tokens": usage.cache_read_input_tokens,
        })
        .to_string()
    })
}

/// The conversation's message history as a JSON array of
/// `{"role":"…","content":[…]}` in the model's own shape.
///
/// Useful for persisting a transcript somewhere the SDK does not own.
/// Only available between turns: NULL (reason in [`kk_last_error`]) while a
/// turn is running.
///
/// Free the result with [`kk_string_free`]. NULL on failure.
///
/// # Safety
/// `conversation` must be a live handle.
#[no_mangle]
pub unsafe extern "C" fn kk_conversation_messages(
    conversation: *const KkConversation,
) -> *mut c_char {
    with_idle_conversation(conversation, |guard| {
        serde_json::to_string(guard.messages()).unwrap_or_else(|_| "[]".to_string())
    })
}

/// Replace the conversation's history with `messages_json` — a JSON array in
/// the shape [`kk_conversation_messages`] returns, saved by the host — so a
/// conversation can continue after the process was restarted.
///
/// Pass a history that ends on a complete exchange (no assistant tool call
/// still waiting for its result). Returns [`KK_OK`], [`KK_ERR_INVALID_ARGUMENT`]
/// for text that is not such an array (the history is left as it was), or
/// [`KK_ERR_BUSY`] while a turn is running.
///
/// # Safety
/// `conversation` must be a live handle and `messages_json` a UTF-8 C string.
#[no_mangle]
pub unsafe extern "C" fn kk_conversation_restore_messages(
    conversation: *mut KkConversation,
    messages_json: *const c_char,
) -> i32 {
    guarded(|| {
        let Some(handle) = conversation_ref(conversation) else {
            set_last_error("conversation handle is NULL");
            return KK_ERR_INVALID_ARGUMENT;
        };
        let Some(text) = c_string(messages_json) else {
            set_last_error("messages_json must be a UTF-8 JSON string");
            return KK_ERR_INVALID_ARGUMENT;
        };
        let messages: Vec<kkagent_sdk::llm::ChatMessage> = match serde_json::from_str(&text) {
            Ok(messages) => messages,
            Err(error) => {
                set_last_error(format!(
                    "messages_json is not a message array in the shape kk_conversation_messages returns: {error}"
                ));
                return KK_ERR_INVALID_ARGUMENT;
            }
        };
        let Some(mut guard) = lock_if_idle(&handle) else {
            return KK_ERR_BUSY;
        };
        guard.restore_messages(messages);
        KK_OK
    })
}

/// Switch the conversation's model alias (takes effect next turn).
///
/// Returns [`KK_ERR_BUSY`] while a turn is running.
///
/// # Safety
/// `conversation` must be a live handle and `alias` a UTF-8 C string.
#[no_mangle]
pub unsafe extern "C" fn kk_conversation_set_model(
    conversation: *mut KkConversation,
    alias: *const c_char,
) -> i32 {
    guarded(|| {
        let Some(handle) = conversation_ref(conversation) else {
            set_last_error("conversation handle is NULL");
            return KK_ERR_INVALID_ARGUMENT;
        };
        let Some(alias) = c_string(alias).filter(|alias| !alias.trim().is_empty()) else {
            set_last_error("model alias must be a non-empty UTF-8 C string");
            return KK_ERR_INVALID_ARGUMENT;
        };
        let Some(guard) = lock_if_idle(&handle) else {
            return KK_ERR_BUSY;
        };
        guard.set_model(alias);
        KK_OK
    })
}

// ---------------------------------------------------------------------------
// Context window and compaction
// ---------------------------------------------------------------------------

/// Current context-window usage as JSON:
/// ```json
/// {"used_tokens":12000,"max_tokens":128000,"window_declared":true,
///  "reserved_output_tokens":50000,"remaining_tokens":66000,
///  "fill_ratio":0.15,"estimated":true}
/// ```
///
/// `used_tokens` is the size of the next request (system prompt, tool schemas
/// and history) in the loop's own accounting, and `max_tokens` the window the
/// loop's compaction decision uses, so this moves exactly when automatic
/// compaction would trigger. `window_declared` is false when the model config
/// sets no `max_context_size` and `max_tokens` is the loop's assumed 200000.
/// `estimated` is true until a provider response has supplied a measured count.
/// No provider call: safe to call after every turn.
///
/// Only available between turns: NULL (reason in [`kk_last_error`]) while a
/// turn is running.
///
/// Free with [`kk_string_free`]. NULL on failure.
///
/// # Safety
/// `conversation` must be a live handle.
#[no_mangle]
pub unsafe extern "C" fn kk_conversation_context_usage(
    conversation: *const KkConversation,
) -> *mut c_char {
    with_idle_conversation(conversation, |guard| {
        let usage = guard.context_usage();
        let mut payload = json!({
            "used_tokens": usage.used_tokens,
            "max_tokens": usage.max_tokens,
            "window_declared": usage.window_declared,
            "reserved_output_tokens": usage.reserved_output_tokens,
            "remaining_tokens": usage.remaining_tokens(),
            "estimated": usage.estimated,
        });
        if let Some(ratio) = usage.fill_ratio() {
            payload["fill_ratio"] = json!(ratio);
        }
        payload.to_string()
    })
}

/// Compact the conversation's history now.
///
/// `instruction` (may be NULL) steers what the summary keeps, e.g.
/// `"keep the failing test names and the files already edited"`.
///
/// Returns KK_OK and reports what happened as JSON through `report`: free it
/// with [`kk_string_free`]. NULL input for `report` is allowed when the caller
/// does not care.
///
/// ```json
/// {"dropped_messages":42,"kept_user_messages":3,
///  "summarizer_model":"fast","summary":"..."}
/// ```
///
/// Returns KK_ERR_BUSY when a turn is running (compaction rewrites the history a
/// turn is reading). An empty history is KK_OK with `dropped_messages: 0`.
///
/// # Safety
/// `conversation` must be a live handle; `instruction` must be UTF-8 or NULL.
#[no_mangle]
pub unsafe extern "C" fn kk_conversation_compact(
    conversation: *mut KkConversation,
    instruction: *const c_char,
    report: *mut *mut c_char,
) -> i32 {
    if !report.is_null() {
        *report = std::ptr::null_mut();
    }
    let Some(handle) = conversation_ref(conversation) else {
        set_last_error("conversation handle is NULL");
        return KK_ERR_INVALID_ARGUMENT;
    };
    let instruction = c_string(instruction).filter(|text| !text.trim().is_empty());

    if handle
        .running
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        set_last_error("cannot compact while a turn is running");
        return KK_ERR_BUSY;
    }

    let result = catch_unwind(AssertUnwindSafe(|| {
        let mut guard = match handle.conversation.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        handle
            .shared
            .runtime
            .rt
            .block_on(guard.compact(instruction.as_deref()))
    }));

    handle.running.store(false, Ordering::SeqCst);

    match result {
        Ok(Ok(done)) => {
            if !report.is_null() {
                let payload = json!({
                    "dropped_messages": done.dropped_messages,
                    "kept_user_messages": done.kept_user_messages,
                    "summarizer_model": done.summarizer_model,
                    "summary": done.summary,
                });
                *report = into_c_string(payload.to_string()).into_raw();
            }
            KK_OK
        }
        Ok(Err(error)) => {
            set_last_error(error.to_string());
            KK_ERR_TURN
        }
        Err(payload) => {
            set_last_error(panic_message(&payload));
            KK_ERR_PANIC
        }
    }
}

// ---------------------------------------------------------------------------
// Model questions
// ---------------------------------------------------------------------------

/// Answer the model's question, which arrives as a `question_asked` event.
///
/// Callable from any thread while [`kk_conversation_send`] blocks: it only
/// touches a channel, never the conversation mutex.
///
/// `selected_json` is a JSON array of option ids (`"[]"` or NULL for a
/// free-form answer). `free_text` may be NULL.
///
/// # Safety
/// `conversation` must be a live handle; strings must be UTF-8 or NULL.
#[no_mangle]
pub unsafe extern "C" fn kk_conversation_answer_question(
    conversation: *const KkConversation,
    question_id: *const c_char,
    selected_json: *const c_char,
    free_text: *const c_char,
) -> i32 {
    guarded(|| {
        let Some(handle) = conversation_ref(conversation) else {
            set_last_error("conversation handle is NULL");
            return KK_ERR_INVALID_ARGUMENT;
        };
        let Some(question_id) = c_string(question_id).filter(|id| !id.trim().is_empty()) else {
            set_last_error("question_id must be a non-empty UTF-8 C string");
            return KK_ERR_INVALID_ARGUMENT;
        };
        let selected: Vec<String> = c_string(selected_json)
            .and_then(|raw| serde_json::from_str::<Vec<String>>(&raw).ok())
            .unwrap_or_default();
        let free_text = c_string(free_text).filter(|text| !text.trim().is_empty());

        if handle.answerer.answer(question_id, selected, free_text) {
            KK_OK
        } else {
            set_last_error("the turn is not waiting for an answer (it may have moved on)");
            KK_ERR_INVALID_ARGUMENT
        }
    })
}

/// Dismiss the model's question; it is told the answer was cancelled.
///
/// Safe from any thread, like [`kk_conversation_answer_question`].
///
/// # Safety
/// `conversation` must be a live handle.
#[no_mangle]
pub unsafe extern "C" fn kk_conversation_cancel_question(
    conversation: *const KkConversation,
    question_id: *const c_char,
) -> i32 {
    guarded(|| {
        let Some(handle) = conversation_ref(conversation) else {
            set_last_error("conversation handle is NULL");
            return KK_ERR_INVALID_ARGUMENT;
        };
        let Some(question_id) = c_string(question_id).filter(|id| !id.trim().is_empty()) else {
            set_last_error("question_id must be a non-empty UTF-8 C string");
            return KK_ERR_INVALID_ARGUMENT;
        };
        if handle.answerer.cancel(question_id) {
            KK_OK
        } else {
            set_last_error("the turn is not waiting for an answer");
            KK_ERR_INVALID_ARGUMENT
        }
    })
}
