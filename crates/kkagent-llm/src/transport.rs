//! The HTTP seam under every provider.
//!
//! A provider builds a request (URL, headers, JSON body), sends it through an
//! [`HttpTransport`] and parses the response as a stream of bytes. Nothing in
//! the provider code knows which HTTP stack carries the bytes, which is what
//! lets a platform without a usable TLS / C toolchain (or a host that already
//! owns the network layer: `URLSession`, `OkHttp`, a corporate proxy client)
//! run the same providers.
//!
//! Two ways to get a transport:
//!
//! * the built-in one, behind the `reqwest` cargo feature
//!   ([`crate::ReqwestTransport`]) - rustls, no system TLS needed;
//! * your own: implement [`HttpTransport`] and install it with
//!   [`set_http_transport`]. It then carries every provider call of the
//!   process, including when the `reqwest` feature is off, in which case no
//!   HTTP client or TLS library is compiled in at all.

use std::pin::Pin;
use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use futures::Stream;
use http::header::{HeaderName, HeaderValue, AUTHORIZATION};
use http::{HeaderMap, StatusCode};

use crate::provider::ProviderSettings;

/// The response body, as it arrives.
pub type ByteStream = Pin<Box<dyn Stream<Item = Result<Bytes, TransportError>> + Send>>;

/// The request never produced a response, or the response body broke off.
///
/// `message` is the whole explanation, already flattened (cause chain, and the
/// `[kind=timeout]`-style flags the retry logic and bug reports rely on); a
/// transport owns the wording because only it knows what failed.
#[derive(Debug, Clone)]
pub struct TransportError {
    message: String,
}

impl TransportError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

impl std::fmt::Display for TransportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for TransportError {}

/// Deadlines the provider settings ask a transport to enforce.
///
/// Streaming responses can run for minutes, so there is no total deadline by
/// default; a stall is bounded by `read_idle` (no bytes for that long) and the
/// first-token gate instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HttpTimeouts {
    /// Time to establish the connection.
    pub connect: Duration,
    /// Longest silence between two chunks of the response; `None` = unbounded.
    pub read_idle: Option<Duration>,
    /// Whole-request deadline; `None` = unbounded.
    pub total: Option<Duration>,
}

impl Default for HttpTimeouts {
    /// 30 s to connect and 180 s of idle: some OpenAI-compatible gateways buffer
    /// a whole tool call (tens of KB of JSON) and emit it in one chunk, and a
    /// shorter idle bound aborted such healthy generations mid-stream.
    fn default() -> Self {
        Self {
            connect: Duration::from_secs(30),
            read_idle: Some(Duration::from_millis(180_000)),
            total: None,
        }
    }
}

impl HttpTimeouts {
    /// `read_timeout_ms` unset = the default idle bound, `0` = none;
    /// `request_timeout_ms` unset or `0` = no total deadline.
    pub fn from_settings(settings: &ProviderSettings) -> Self {
        let defaults = Self::default();
        Self {
            connect: defaults.connect,
            read_idle: match settings.read_timeout_ms {
                None => defaults.read_idle,
                Some(0) => None,
                Some(ms) => Some(Duration::from_millis(ms)),
            },
            total: settings
                .request_timeout_ms
                .filter(|ms| *ms > 0)
                .map(Duration::from_millis),
        }
    }
}

/// One POST. Every provider call is a POST of a JSON (or multipart) body.
#[derive(Debug, Clone)]
pub struct HttpRequest {
    pub url: String,
    pub headers: HeaderMap,
    pub body: Bytes,
    pub timeouts: HttpTimeouts,
}

/// The response head and a body that is read as it arrives.
pub struct HttpResponse {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: ByteStream,
}

impl std::fmt::Debug for HttpResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpResponse")
            .field("status", &self.status)
            .field("headers", &self.headers)
            .finish_non_exhaustive()
    }
}

/// Carries one HTTP request and streams the answer back.
///
/// Implementations must not buffer the whole body before returning: providers
/// stream server-sent events and surface tokens as they come. Redirects,
/// proxies and certificate checks are the transport's business.
#[async_trait]
pub trait HttpTransport: Send + Sync {
    async fn post(&self, request: HttpRequest) -> Result<HttpResponse, TransportError>;
}

fn installed() -> &'static RwLock<Option<Arc<dyn HttpTransport>>> {
    static INSTALLED: RwLock<Option<Arc<dyn HttpTransport>>> = RwLock::new(None);
    &INSTALLED
}

/// Make `transport` carry every provider call of this process (`None` goes
/// back to the built-in transport, if the `reqwest` feature compiled it in).
///
/// The choice is read at call time, so it also applies to providers that were
/// created earlier.
pub fn set_http_transport(transport: Option<Arc<dyn HttpTransport>>) {
    *installed().write().unwrap_or_else(PoisonError::into_inner) = transport;
}

/// The transport installed with [`set_http_transport`], if any.
pub fn installed_http_transport() -> Option<Arc<dyn HttpTransport>> {
    installed()
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

/// What a provider holds: the settings' headers and deadlines, plus the
/// built-in transport when it exists. An installed transport wins.
#[derive(Clone)]
pub struct HttpClient {
    builtin: Option<Arc<dyn HttpTransport>>,
    headers: HeaderMap,
    timeouts: HttpTimeouts,
}

impl HttpClient {
    /// A client for `settings`. Fails only for settings that cannot become a
    /// request (a header name or value that is not valid HTTP); a build with no
    /// transport at all is reported when a call is made, so configuration can
    /// be validated and providers listed without one.
    pub fn from_settings(settings: &ProviderSettings) -> anyhow::Result<Self> {
        let mut headers = HeaderMap::new();
        for (name, value) in &settings.custom_headers {
            let name = HeaderName::from_bytes(name.as_bytes())?;
            let mut value = HeaderValue::from_str(value)?;
            value.set_sensitive(true);
            headers.insert(name, value);
        }
        let timeouts = HttpTimeouts::from_settings(settings);
        Ok(Self {
            builtin: builtin_transport(&timeouts)?,
            headers,
            timeouts,
        })
    }

    /// A client that always uses `transport`, ignoring the process-wide one.
    pub fn with_transport(transport: Arc<dyn HttpTransport>, settings: &ProviderSettings) -> Self {
        Self {
            builtin: Some(transport),
            headers: HeaderMap::new(),
            timeouts: HttpTimeouts::from_settings(settings),
        }
    }

    /// POST `body` to `url`. `headers` are added to (and win over) the
    /// settings' custom headers; credential headers are marked sensitive.
    pub async fn post(
        &self,
        url: &str,
        headers: &[(&str, String)],
        body: impl Into<Bytes>,
    ) -> anyhow::Result<HttpResponse> {
        let transport = installed_http_transport()
            .or_else(|| self.builtin.clone())
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "no HTTP transport: this build of kkagent-llm has no built-in client \
                     (cargo feature `reqwest`); install one with `set_http_transport`"
                )
            })?;
        let mut merged = self.headers.clone();
        for (name, value) in headers {
            let name = HeaderName::from_bytes(name.as_bytes())?;
            let mut value = HeaderValue::from_str(value)?;
            if is_credential(&name) {
                value.set_sensitive(true);
            }
            merged.insert(name, value);
        }
        let request = HttpRequest {
            url: url.to_string(),
            headers: merged,
            body: body.into(),
            timeouts: self.timeouts,
        };
        transport
            .post(request)
            .await
            .map_err(crate::http_error::transport_error)
    }
}

fn is_credential(name: &HeaderName) -> bool {
    name == AUTHORIZATION || name == "x-api-key" || name == "x-goog-api-key"
}

#[cfg(feature = "reqwest")]
fn builtin_transport(timeouts: &HttpTimeouts) -> anyhow::Result<Option<Arc<dyn HttpTransport>>> {
    Ok(Some(Arc::new(crate::ReqwestTransport::new(timeouts)?)))
}

#[cfg(not(feature = "reqwest"))]
fn builtin_transport(_timeouts: &HttpTimeouts) -> anyhow::Result<Option<Arc<dyn HttpTransport>>> {
    Ok(None)
}

/// `multipart/form-data` body: text fields, then one file part. Returns the
/// `Content-Type` header value (it carries the boundary) and the body.
pub(crate) fn multipart_form(
    fields: &[(&str, &str)],
    file_field: &str,
    file_name: &str,
    file_type: &str,
    file_bytes: &[u8],
) -> (String, Bytes) {
    let boundary = format!("kkagent-{}", uuid::Uuid::new_v4().simple());
    let mut body: Vec<u8> = Vec::with_capacity(file_bytes.len() + 512);
    for (name, value) in fields {
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"{}\"\r\n\r\n{value}\r\n",
                escape_quoted(name)
            )
            .as_bytes(),
        );
    }
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"{}\"; filename=\"{}\"\r\n\
             Content-Type: {file_type}\r\n\r\n",
            escape_quoted(file_field),
            escape_quoted(file_name)
        )
        .as_bytes(),
    );
    body.extend_from_slice(file_bytes);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    (
        format!("multipart/form-data; boundary={boundary}"),
        Bytes::from(body),
    )
}

fn escape_quoted(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace(['\r', '\n'], " ")
}

/// A client on the built-in transport, for provider tests that talk to a local
/// server.
#[cfg(all(test, feature = "reqwest"))]
pub(crate) fn test_client() -> HttpClient {
    HttpClient::from_settings(&ProviderSettings::default()).expect("client")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timeouts_follow_the_settings() {
        let defaults = HttpTimeouts::from_settings(&ProviderSettings::default());
        assert_eq!(defaults.connect, Duration::from_secs(30));
        assert_eq!(defaults.read_idle, Some(Duration::from_secs(180)));
        assert_eq!(defaults.total, None);

        let custom = HttpTimeouts::from_settings(&ProviderSettings {
            read_timeout_ms: Some(5_000),
            request_timeout_ms: Some(60_000),
            ..ProviderSettings::default()
        });
        assert_eq!(custom.read_idle, Some(Duration::from_secs(5)));
        assert_eq!(custom.total, Some(Duration::from_secs(60)));

        let unbounded = HttpTimeouts::from_settings(&ProviderSettings {
            read_timeout_ms: Some(0),
            request_timeout_ms: Some(0),
            ..ProviderSettings::default()
        });
        assert_eq!(unbounded.read_idle, None);
        assert_eq!(unbounded.total, None);
    }

    #[test]
    fn multipart_body_has_fields_then_the_file() {
        let (content_type, body) = multipart_form(
            &[("purpose", "video")],
            "file",
            "clip \"1\".mp4",
            "video/mp4",
            b"\x00\x01binary",
        );
        let boundary = content_type
            .strip_prefix("multipart/form-data; boundary=")
            .expect("boundary in content type");
        let text = String::from_utf8_lossy(&body);
        assert!(text.starts_with(&format!("--{boundary}\r\n")));
        assert!(text.contains("name=\"purpose\"\r\n\r\nvideo\r\n"));
        assert!(text.contains("name=\"file\"; filename=\"clip \\\"1\\\".mp4\""));
        assert!(text.contains("Content-Type: video/mp4\r\n\r\n"));
        assert!(text.ends_with(&format!("\r\n--{boundary}--\r\n")));
        assert!(body.windows(8).any(|w| w == b"\x00\x01binary"));
    }

    struct Fixed(&'static str);

    #[async_trait]
    impl HttpTransport for Fixed {
        async fn post(&self, request: HttpRequest) -> Result<HttpResponse, TransportError> {
            let echoed = format!(
                "{}|{}",
                self.0,
                request
                    .headers
                    .get("x-test")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
            );
            Ok(HttpResponse {
                status: StatusCode::OK,
                headers: HeaderMap::new(),
                body: Box::pin(futures::stream::iter(vec![Ok(Bytes::from(echoed))])),
            })
        }
    }

    #[tokio::test]
    async fn an_explicit_transport_carries_the_call_and_credentials_are_sensitive() {
        use futures::StreamExt;
        let client = HttpClient::with_transport(Arc::new(Fixed("t")), &ProviderSettings::default());
        let mut response = client
            .post(
                "http://example.invalid/x",
                &[("x-test", "v".to_string())],
                Bytes::from_static(b"{}"),
            )
            .await
            .unwrap();
        assert_eq!(response.status, StatusCode::OK);
        let chunk = response.body.next().await.unwrap().unwrap();
        assert_eq!(&chunk[..], b"t|v");

        assert!(is_credential(&AUTHORIZATION));
        assert!(is_credential(&HeaderName::from_static("x-api-key")));
        assert!(!is_credential(&HeaderName::from_static("x-test")));
    }

    #[tokio::test]
    async fn a_client_with_no_transport_says_so_when_called() {
        // What a build without the `reqwest` feature holds (no process-wide
        // transport is installed by any test in this crate).
        let client = HttpClient {
            builtin: None,
            headers: HeaderMap::new(),
            timeouts: HttpTimeouts::default(),
        };
        let error = client
            .post("http://example.invalid/x", &[], Bytes::new())
            .await
            .unwrap_err();
        assert!(error.to_string().contains("no HTTP transport"), "{error}");
    }
}
