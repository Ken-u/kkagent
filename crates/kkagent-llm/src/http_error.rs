use std::time::{Duration, Instant, SystemTime};

use futures_util::StreamExt;
use http::header::RETRY_AFTER;
use http::{HeaderMap, StatusCode};

use crate::transport::{HttpResponse, TransportError};

const MAX_RETRY_AFTER: Duration = Duration::from_secs(300);
const MAX_ERROR_BODY_BYTES: usize = 16 * 1024;

#[derive(Debug, thiserror::Error)]
#[error("API returned HTTP {status}: {body}")]
pub struct LlmHttpError {
    pub status: StatusCode,
    pub body: String,
    pub retry_after: Option<Duration>,
}

impl LlmHttpError {
    pub fn is_rate_limited(&self) -> bool {
        self.status == StatusCode::TOO_MANY_REQUESTS
    }
}

/// Canonical error-message marker for first-token timeouts. All matching sites
/// (agent_loop classification, stream tests) must use this constant instead of
/// re-typing the literal, so the Display text and detection stay in lockstep.
pub const FIRST_TOKEN_TIMEOUT_MARKER: &str = "first token timeout:";

/// Streaming request did not receive a meaningful first content chunk in time.
#[derive(Debug, thiserror::Error)]
#[error("{FIRST_TOKEN_TIMEOUT_MARKER} no content received within {timeout_ms}ms for model {model}")]
pub struct FirstTokenTimeoutError {
    pub timeout_ms: u64,
    pub model: String,
}

impl FirstTokenTimeoutError {
    pub fn is_retryable(&self) -> bool {
        true
    }
}

/// Wall-clock timing for a streaming request, used to annotate transport
/// errors: `idle_ms` (time since the last received chunk) distinguishes a
/// mid-stream stall — typically sitting near the client's per-read idle
/// timeout (60 s) when an upstream or proxy stops sending data — from a late
/// failure of a long-lived stream (`elapsed_ms` large, `idle_ms` small).
pub struct StreamTimer {
    started: Instant,
    last_chunk: Instant,
}

impl StreamTimer {
    pub fn start() -> Self {
        let now = Instant::now();
        Self {
            started: now,
            last_chunk: now,
        }
    }

    /// Record that a chunk just arrived; resets the idle clock.
    pub fn tick(&mut self) {
        self.last_chunk = Instant::now();
    }

    /// Append idle/elapsed timing to an already-flattened transport error
    /// (see [`transport_error`]) so a `kind=decode, kind=timeout`
    /// failure can be classified from the message alone. First-token timeout
    /// errors are passed through untouched — they carry their own typed
    /// payload that callers downcast for.
    pub fn annotate(&self, error: anyhow::Error) -> anyhow::Error {
        if error.downcast_ref::<FirstTokenTimeoutError>().is_some() {
            return error;
        }
        anyhow::anyhow!(
            "{error} [stream idle_ms={} elapsed_ms={}]",
            self.last_chunk.elapsed().as_millis() as u64,
            self.started.elapsed().as_millis() as u64,
        )
    }
}

/// Convert a [`TransportError`] into an `anyhow::Error` carrying its flattened
/// detail chain, and log it so transport failures stay visible in traces.
pub fn transport_error(error: TransportError) -> anyhow::Error {
    tracing::warn!("LLM transport error: {error}");
    anyhow::anyhow!(error.message().to_string())
}

pub async fn response_error(response: HttpResponse) -> anyhow::Error {
    let status = response.status;
    let headers = response.headers;
    let body = truncate_body(read_error_body(response.body).await);
    let retry_after = retry_after_hint(&headers, &body, SystemTime::now());
    LlmHttpError {
        status,
        body,
        retry_after,
    }
    .into()
}

/// A whole response body as text (lossy UTF-8).
pub async fn read_text(mut body: crate::transport::ByteStream) -> anyhow::Result<String> {
    let mut bytes: Vec<u8> = Vec::new();
    while let Some(chunk) = body.next().await {
        bytes.extend_from_slice(&chunk.map_err(transport_error)?);
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// The start of an error body: enough to explain the failure, never the whole
/// thing (a gateway can answer with a large HTML page).
async fn read_error_body(mut body: crate::transport::ByteStream) -> String {
    let mut bytes: Vec<u8> = Vec::new();
    while let Some(Ok(chunk)) = body.next().await {
        bytes.extend_from_slice(&chunk);
        if bytes.len() > MAX_ERROR_BODY_BYTES {
            break;
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

pub fn stream_error_event(error: &anyhow::Error) -> crate::types::StreamEvent {
    if let Some(http_error) = error.downcast_ref::<LlmHttpError>() {
        if http_error.is_rate_limited() {
            return crate::types::StreamEvent::RateLimited {
                message: error.to_string(),
                retry_after: http_error.retry_after,
            };
        }
    }
    crate::types::StreamEvent::Error(error.to_string())
}

fn retry_after_hint(headers: &HeaderMap, body: &str, now: SystemTime) -> Option<Duration> {
    let header_delay = headers
        .get(RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| parse_retry_after(value, now))
        .or_else(|| {
            ["x-ratelimit-reset-after", "ratelimit-reset-after"]
                .iter()
                .find_map(|name| header_seconds(headers, name))
        })
        .or_else(|| {
            ["x-ratelimit-reset", "ratelimit-reset"]
                .iter()
                .find_map(|name| header_reset(headers, name, now))
        });
    header_delay
        .or_else(|| json_retry_after(body))
        .map(|delay| delay.min(MAX_RETRY_AFTER))
}

fn parse_retry_after(value: &str, now: SystemTime) -> Option<Duration> {
    parse_seconds(value).or_else(|| {
        httpdate::parse_http_date(value.trim())
            .ok()
            .map(|deadline| deadline.duration_since(now).unwrap_or(Duration::ZERO))
    })
}

fn header_seconds(headers: &HeaderMap, name: &str) -> Option<Duration> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .and_then(parse_seconds)
}

fn header_reset(headers: &HeaderMap, name: &str, now: SystemTime) -> Option<Duration> {
    let value = headers
        .get(name)?
        .to_str()
        .ok()?
        .trim()
        .parse::<f64>()
        .ok()?;
    if !value.is_finite() || value < 0.0 {
        return None;
    }
    if value >= 1_000_000_000.0 {
        let deadline = SystemTime::UNIX_EPOCH + Duration::from_secs_f64(value);
        Some(deadline.duration_since(now).unwrap_or(Duration::ZERO))
    } else {
        Some(Duration::from_secs_f64(value))
    }
}

fn parse_seconds(value: &str) -> Option<Duration> {
    let seconds = value
        .trim()
        .trim_end_matches('s')
        .trim()
        .parse::<f64>()
        .ok()?;
    (seconds.is_finite() && seconds >= 0.0).then(|| Duration::from_secs_f64(seconds))
}

fn json_retry_after(body: &str) -> Option<Duration> {
    let value: serde_json::Value = serde_json::from_str(body).ok()?;
    find_json_retry_after(&value)
}

fn find_json_retry_after(value: &serde_json::Value) -> Option<Duration> {
    match value {
        serde_json::Value::Object(object) => {
            for (key, value) in object {
                let normalized = key.to_ascii_lowercase().replace(['-', '_'], "");
                if matches!(
                    normalized.as_str(),
                    "retryafter" | "retryafterseconds" | "retrydelay"
                ) {
                    let parsed = value
                        .as_f64()
                        .filter(|seconds| seconds.is_finite() && *seconds >= 0.0)
                        .map(Duration::from_secs_f64)
                        .or_else(|| value.as_str().and_then(parse_seconds));
                    if parsed.is_some() {
                        return parsed;
                    }
                }
            }
            object.values().find_map(find_json_retry_after)
        }
        serde_json::Value::Array(values) => values.iter().find_map(find_json_retry_after),
        _ => None,
    }
}

fn truncate_body(mut body: String) -> String {
    if body.len() <= MAX_ERROR_BODY_BYTES {
        return body;
    }
    let mut boundary = MAX_ERROR_BODY_BYTES;
    while !body.is_char_boundary(boundary) {
        boundary -= 1;
    }
    body.truncate(boundary);
    body.push('…');
    body
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::header::HeaderValue;

    #[test]
    fn retry_after_seconds_takes_precedence_over_json() {
        let mut headers = HeaderMap::new();
        headers.insert(RETRY_AFTER, HeaderValue::from_static("12"));
        let delay = retry_after_hint(
            &headers,
            r#"{"error":{"retry_after":30}}"#,
            SystemTime::UNIX_EPOCH,
        );
        assert_eq!(delay, Some(Duration::from_secs(12)));
    }

    #[test]
    fn parses_http_date_and_nested_provider_json() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let deadline = now + Duration::from_secs(20);
        let mut headers = HeaderMap::new();
        headers.insert(
            RETRY_AFTER,
            HeaderValue::from_str(&httpdate::fmt_http_date(deadline)).unwrap(),
        );
        assert_eq!(
            retry_after_hint(&headers, "", now),
            Some(Duration::from_secs(20))
        );
        assert_eq!(
            retry_after_hint(
                &HeaderMap::new(),
                r#"{"error":{"details":[{"retryDelay":"2.5s"}]}}"#,
                now,
            ),
            Some(Duration::from_millis(2_500))
        );
    }

    #[test]
    fn excessive_retry_delay_is_capped() {
        let mut headers = HeaderMap::new();
        headers.insert(RETRY_AFTER, HeaderValue::from_static("3600"));
        assert_eq!(
            retry_after_hint(&headers, "", SystemTime::UNIX_EPOCH),
            Some(MAX_RETRY_AFTER)
        );
    }

    #[test]
    fn rate_limit_error_becomes_structured_stream_event() {
        let error: anyhow::Error = LlmHttpError {
            status: StatusCode::TOO_MANY_REQUESTS,
            body: "limited".into(),
            retry_after: Some(Duration::from_secs(9)),
        }
        .into();

        assert!(matches!(
            stream_error_event(&error),
            crate::types::StreamEvent::RateLimited {
                retry_after: Some(delay),
                ..
            } if delay == Duration::from_secs(9)
        ));
    }

    #[test]
    fn first_token_timeout_display_and_detection() {
        let error: anyhow::Error = FirstTokenTimeoutError {
            timeout_ms: 1500,
            model: "demo".into(),
        }
        .into();
        assert_eq!(
            error.to_string(),
            "first token timeout: no content received within 1500ms for model demo"
        );
        assert!(matches!(
            stream_error_event(&error),
            crate::types::StreamEvent::Error(message)
                if message.contains(FIRST_TOKEN_TIMEOUT_MARKER)
        ));
    }

    #[test]
    fn stream_timer_annotates_error_with_idle_and_elapsed() {
        let mut timer = StreamTimer::start();
        std::thread::sleep(std::time::Duration::from_millis(20));
        timer.tick();
        std::thread::sleep(std::time::Duration::from_millis(10));
        let message = timer
            .annotate(anyhow::anyhow!(
                "error decoding response body [kind=decode, kind=timeout]"
            ))
            .to_string();
        assert!(
            message.starts_with("error decoding response body [kind=decode, kind=timeout]"),
            "{message}"
        );
        assert!(message.contains("stream idle_ms="), "{message}");
        assert!(message.contains("elapsed_ms="), "{message}");
        let idle: u64 = message
            .split("idle_ms=")
            .nth(1)
            .and_then(|rest| rest.split([' ', ']']).next())
            .and_then(|value| value.parse().ok())
            .expect("idle_ms should be numeric");
        let elapsed: u64 = message
            .split("elapsed_ms=")
            .nth(1)
            .and_then(|rest| rest.split([' ', ']']).next())
            .and_then(|value| value.parse().ok())
            .expect("elapsed_ms should be numeric");
        assert!(idle < elapsed, "idle {idle} should be < elapsed {elapsed}");
    }

    #[test]
    fn stream_timer_annotates_first_token_timeout_message() {
        // The agent loop classifies first-token timeouts by message marker;
        // the timing suffix must not break that detection.
        let error = FirstTokenTimeoutError {
            timeout_ms: 1500,
            model: "demo".into(),
        };
        let timer = StreamTimer::start();
        let message = timer.annotate(error.into()).to_string();
        assert!(message.contains(FIRST_TOKEN_TIMEOUT_MARKER), "{message}");
    }
}
