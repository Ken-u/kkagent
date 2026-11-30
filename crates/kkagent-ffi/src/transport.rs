//! A host-supplied HTTP transport (`kk_set_http_transport`).
//!
//! The built-in HTTPS client (cargo feature `http`) drags a TLS library and a C
//! toolchain into the build. A host that already owns the network - `URLSession`
//! on iOS, `OkHttp` on Android, a corporate proxy client - can leave it out
//! (`--no-default-features`) and carry the model calls itself through this one
//! callback: the library builds the request and parses the answer, the host only
//! moves the bytes.
//!
//! The callback is synchronous and runs on a worker thread of the library, so
//! it may block until the exchange is over:
//!
//! 1. it performs the POST described by `request_json` and `body`;
//! 2. it calls [`kk_http_response_start`] once with the status and headers;
//! 3. it calls [`kk_http_response_chunk`] for every piece of the body as it
//!    arrives (streaming: tokens reach the agent as they are produced);
//! 4. it returns `0` once the body is complete, or non-zero on failure, with
//!    [`kk_http_response_fail`] saying why.
//!
//! The `KkHttpResponse` pointer is only valid until the callback returns, and
//! the three `kk_http_response_*` functions may be called from any thread while
//! the callback is still running (a `URLSession` delegate queue, say).

use std::ffi::{c_char, c_void, CStr, CString};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use bytes::Bytes;
use http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use kkagent_sdk::llm::{HttpRequest, HttpResponse, HttpTimeouts, HttpTransport, TransportError};
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot};
use tokio_stream::wrappers::ReceiverStream;

use crate::{guarded, KK_ERR_INVALID_ARGUMENT, KK_OK};

/// The library no longer wants this response (the turn was interrupted, or the
/// answer was already complete): stop sending and return from the callback.
pub const KK_ERR_CANCELLED: i32 = 6;

/// Carry one HTTP POST.
///
/// `request_json` is
/// `{"url": "...", "headers": {"name": "value", ...},
///   "timeouts": {"connect_ms": 30000, "read_idle_ms": 180000, "total_ms": null}}`
/// (`null` = no limit; enforce what you can). `body` / `body_len` is the request
/// body (JSON, or a multipart form for file uploads). Both are valid for the
/// duration of the call only.
///
/// Answer through `response` (see the module notes), then return `0` for a
/// complete response or non-zero for a failure. Redirects, proxies and
/// certificate checks are yours.
pub type KkHttpFn = Option<
    unsafe extern "C" fn(
        user_data: *mut c_void,
        request_json: *const c_char,
        body: *const u8,
        body_len: usize,
        response: *mut KkHttpResponse,
    ) -> i32,
>;

/// What the callback sends first: the status and headers, or why there are none.
type Head = Result<(StatusCode, HeaderMap), TransportError>;

/// The response being built; opaque to the host.
pub struct KkHttpResponse {
    head: Mutex<Option<oneshot::Sender<Head>>>,
    chunks: mpsc::Sender<Result<Bytes, TransportError>>,
    failure: Mutex<Option<String>>,
}

/// Send the status and headers. Call once, before any chunk.
///
/// `headers_json` is a JSON object, `{"content-type": "text/event-stream"}`; a
/// value may be a string or an array of strings. NULL means no headers.
///
/// Returns [`KK_OK`], [`KK_ERR_INVALID_ARGUMENT`] (bad status or headers, or
/// already started) or [`KK_ERR_CANCELLED`] (nobody is waiting any more).
///
/// # Safety
/// `response` must be the pointer this library handed to the callback, still
/// inside that callback; `headers_json` must be NUL-terminated UTF-8 or NULL.
#[no_mangle]
pub unsafe extern "C" fn kk_http_response_start(
    response: *mut KkHttpResponse,
    status: i32,
    headers_json: *const c_char,
) -> i32 {
    guarded(|| {
        let Some(response) = response.as_ref() else {
            return KK_ERR_INVALID_ARGUMENT;
        };
        let Some(status) = u16::try_from(status)
            .ok()
            .and_then(|code| StatusCode::from_u16(code).ok())
        else {
            return KK_ERR_INVALID_ARGUMENT;
        };
        let headers = match parse_headers(headers_json) {
            Ok(headers) => headers,
            Err(_) => return KK_ERR_INVALID_ARGUMENT,
        };
        let Some(head) = response
            .head
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        else {
            return KK_ERR_INVALID_ARGUMENT;
        };
        match head.send(Ok((status, headers))) {
            Ok(()) => KK_OK,
            Err(_) => KK_ERR_CANCELLED,
        }
    })
}

/// Send the next piece of the body. Blocks while the library is behind, so a
/// fast server cannot run away from a slow consumer.
///
/// Returns [`KK_OK`] to carry on, or [`KK_ERR_CANCELLED`] when the library has
/// stopped listening: abort the request and return from the callback.
///
/// # Safety
/// `response` must be the pointer this library handed to the callback, still
/// inside that callback; `data` must point to `len` readable bytes (it is
/// copied before this returns).
#[no_mangle]
pub unsafe extern "C" fn kk_http_response_chunk(
    response: *mut KkHttpResponse,
    data: *const u8,
    len: usize,
) -> i32 {
    guarded(|| {
        let Some(response) = response.as_ref() else {
            return KK_ERR_INVALID_ARGUMENT;
        };
        if len == 0 {
            return KK_OK;
        }
        if data.is_null() {
            return KK_ERR_INVALID_ARGUMENT;
        }
        let bytes = Bytes::copy_from_slice(std::slice::from_raw_parts(data, len));
        match response.chunks.blocking_send(Ok(bytes)) {
            Ok(()) => KK_OK,
            Err(_) => KK_ERR_CANCELLED,
        }
    })
}

/// Say why the request failed. Call it before returning non-zero from the
/// callback; the message ends up in the error the agent reports.
///
/// # Safety
/// `response` must be the pointer this library handed to the callback, still
/// inside that callback; `message` must be NUL-terminated UTF-8 or NULL.
#[no_mangle]
pub unsafe extern "C" fn kk_http_response_fail(
    response: *mut KkHttpResponse,
    message: *const c_char,
) {
    let _ = guarded(|| {
        let Some(response) = response.as_ref() else {
            return KK_ERR_INVALID_ARGUMENT;
        };
        let text = if message.is_null() {
            String::new()
        } else {
            CStr::from_ptr(message).to_string_lossy().into_owned()
        };
        *response
            .failure
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(text);
        KK_OK
    });
}

/// Carry every model call of this process through `callback` instead of the
/// built-in HTTPS client. Pass NULL to go back to the built-in client (when
/// the library was built with it).
///
/// Process-wide, and it applies to agents that already exist. `user_data`
/// must stay valid until the callback is replaced or cleared and no turn is
/// running.
///
/// # Safety
/// `callback` must follow the contract of [`KkHttpFn`].
#[no_mangle]
pub unsafe extern "C" fn kk_set_http_transport(callback: KkHttpFn, user_data: *mut c_void) -> i32 {
    guarded(|| {
        match callback {
            Some(callback) => kkagent_sdk::set_http_transport(Some(Arc::new(CallbackTransport {
                callback,
                user_data: user_data as usize,
            }))),
            None => kkagent_sdk::set_http_transport(None),
        }
        KK_OK
    })
}

struct CallbackTransport {
    callback: unsafe extern "C" fn(
        *mut c_void,
        *const c_char,
        *const u8,
        usize,
        *mut KkHttpResponse,
    ) -> i32,
    /// The host's pointer, kept as an integer so the transport is `Send + Sync`:
    /// the host promised it stays valid and usable from the callback's thread.
    user_data: usize,
}

#[async_trait]
impl HttpTransport for CallbackTransport {
    async fn post(&self, request: HttpRequest) -> Result<HttpResponse, TransportError> {
        let request_json = request_json(&request);
        let request_json = CString::new(request_json.replace('\0', ""))
            .map_err(|_| TransportError::new("request description contains a NUL byte"))?;
        let body = request.body;
        let (head_tx, head_rx) = oneshot::channel();
        let (chunk_tx, chunk_rx) = mpsc::channel(16);
        let callback = self.callback;
        let user_data = self.user_data;

        tokio::task::spawn_blocking(move || {
            let response = Box::into_raw(Box::new(KkHttpResponse {
                head: Mutex::new(Some(head_tx)),
                chunks: chunk_tx,
                failure: Mutex::new(None),
            }));
            let code = catch_unwind(AssertUnwindSafe(|| unsafe {
                callback(
                    user_data as *mut c_void,
                    request_json.as_ptr(),
                    body.as_ptr(),
                    body.len(),
                    response,
                )
            }));
            // The callback is over, so the host no longer holds the pointer.
            let response = unsafe { Box::from_raw(response) };
            let failure = response
                .failure
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take();
            let describe = |code: i32| match &failure {
                Some(message) if !message.is_empty() => message.clone(),
                _ => format!("host HTTP transport failed (code {code})"),
            };
            let started = response
                .head
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take();
            match (code, started) {
                // Returned without ever answering.
                (Ok(code), Some(head)) => {
                    let message = if code == 0 {
                        "host HTTP transport returned without sending a response".to_string()
                    } else {
                        describe(code)
                    };
                    let _ = head.send(Err(TransportError::new(message)));
                }
                (Err(_), Some(head)) => {
                    let _ = head.send(Err(TransportError::new(
                        "host HTTP transport callback panicked",
                    )));
                }
                // Answered, then failed part-way: the stream carries the error.
                (Ok(code), None) if code != 0 && code != KK_ERR_CANCELLED => {
                    let _ = response
                        .chunks
                        .blocking_send(Err(TransportError::new(describe(code))));
                }
                (Err(_), None) => {
                    let _ = response.chunks.blocking_send(Err(TransportError::new(
                        "host HTTP transport callback panicked",
                    )));
                }
                (Ok(_), None) => {}
            }
            // Dropping `response` closes the body stream.
        });

        let (status, headers) = head_rx.await.map_err(|_| {
            TransportError::new("host HTTP transport was dropped before it answered")
        })??;
        Ok(HttpResponse {
            status,
            headers,
            body: Box::pin(ReceiverStream::new(chunk_rx)),
        })
    }
}

fn request_json(request: &HttpRequest) -> String {
    let headers: serde_json::Map<String, Value> = request
        .headers
        .iter()
        .filter_map(|(name, value)| Some((name.as_str().to_string(), json!(value.to_str().ok()?))))
        .collect();
    json!({
        "url": request.url,
        "headers": headers,
        "timeouts": timeouts_json(&request.timeouts),
    })
    .to_string()
}

fn timeouts_json(timeouts: &HttpTimeouts) -> Value {
    json!({
        "connect_ms": timeouts.connect.as_millis() as u64,
        "read_idle_ms": timeouts.read_idle.map(|d| d.as_millis() as u64),
        "total_ms": timeouts.total.map(|d| d.as_millis() as u64),
    })
}

unsafe fn parse_headers(headers_json: *const c_char) -> Result<HeaderMap, String> {
    let mut headers = HeaderMap::new();
    if headers_json.is_null() {
        return Ok(headers);
    }
    let text = CStr::from_ptr(headers_json)
        .to_str()
        .map_err(|error| error.to_string())?;
    let value: Value = serde_json::from_str(text).map_err(|error| error.to_string())?;
    let object = value
        .as_object()
        .ok_or_else(|| "headers must be a JSON object".to_string())?;
    for (name, value) in object {
        let name = HeaderName::from_bytes(name.as_bytes()).map_err(|error| error.to_string())?;
        let values: Vec<&str> = match value {
            Value::String(text) => vec![text.as_str()],
            Value::Array(items) => items.iter().filter_map(Value::as_str).collect(),
            _ => return Err(format!("header `{name}` must be a string or an array")),
        };
        for value in values {
            headers.append(
                name.clone(),
                HeaderValue::from_str(value).map_err(|error| error.to_string())?,
            );
        }
    }
    Ok(headers)
}
