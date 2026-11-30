//! The built-in [`HttpTransport`]: `reqwest` over rustls (cargo feature
//! `reqwest`). Hosts that bring their own network stack leave the feature off
//! and install theirs with [`crate::set_http_transport`].

use std::error::Error as StdError;

use async_trait::async_trait;
use futures::TryStreamExt;

use crate::transport::{HttpRequest, HttpResponse, HttpTimeouts, HttpTransport, TransportError};

pub struct ReqwestTransport {
    client: reqwest::Client,
}

impl ReqwestTransport {
    pub fn new(timeouts: &HttpTimeouts) -> anyhow::Result<Self> {
        // No total deadline unless asked for: a whole-request deadline kills
        // healthy long generations mid-stream (surfacing as
        // `kind=decode, kind=timeout`). Stalls are bounded by the per-read idle
        // timeout and the first-token gate instead.
        let mut builder = reqwest::Client::builder()
            .connect_timeout(timeouts.connect)
            .pool_max_idle_per_host(0)
            .http1_only();
        if let Some(idle) = timeouts.read_idle {
            builder = builder.read_timeout(idle);
        }
        if let Some(total) = timeouts.total {
            builder = builder.timeout(total);
        }
        Ok(Self {
            client: builder.build()?,
        })
    }
}

#[async_trait]
impl HttpTransport for ReqwestTransport {
    async fn post(&self, request: HttpRequest) -> Result<HttpResponse, TransportError> {
        let response = self
            .client
            .post(&request.url)
            .headers(request.headers)
            .body(request.body)
            .send()
            .await
            .map_err(|error| TransportError::new(detailed_reqwest_error(&error)))?;
        Ok(HttpResponse {
            status: response.status(),
            headers: response.headers().clone(),
            body: Box::pin(
                response
                    .bytes_stream()
                    .map_err(|error| TransportError::new(detailed_reqwest_error(&error))),
            ),
        })
    }
}

/// Flatten a `reqwest::Error` into a single message that keeps the status,
/// error-kind flags and the full source chain. The bare Display text (e.g.
/// "error decoding response body") hides whether the response body was bad
/// JSON or the connection was cut mid-stream, so we unwrap it here.
pub fn detailed_reqwest_error(error: &reqwest::Error) -> String {
    let mut message = error.to_string();
    let mut details = Vec::new();
    if let Some(url) = error.url() {
        details.push(format!("url={url}"));
    }
    if let Some(status) = error.status() {
        details.push(format!("status={status}"));
    }
    let kinds = [
        (error.is_decode(), "decode"),
        (error.is_body(), "body"),
        (error.is_request(), "request"),
        (error.is_connect(), "connect"),
        (error.is_timeout(), "timeout"),
    ];
    details.extend(
        kinds
            .into_iter()
            .filter(|(flag, _)| *flag)
            .map(|(_, label)| format!("kind={label}")),
    );
    if !details.is_empty() {
        message.push_str(&format!(" [{}]", details.join(", ")));
    }
    let mut source = StdError::source(error);
    while let Some(err) = source {
        message.push_str(&format!(": {err}"));
        source = err.source();
    }
    message
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt;

    /// A minimal server that advertises a chunked body but closes the
    /// connection mid-transfer, which is what a cut stream looks like.
    fn server_that_cuts_the_body() -> std::net::SocketAddr {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf);
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n10\r\npartial",
                );
                // Dropping the socket here cuts the chunked body short.
            }
        });
        addr
    }

    #[tokio::test]
    async fn a_cut_body_surfaces_the_flattened_cause_chain() {
        let addr = server_that_cuts_the_body();
        let transport = ReqwestTransport::new(&HttpTimeouts::default()).unwrap();
        let mut response = transport
            .post(HttpRequest {
                url: format!("http://{addr}/"),
                headers: Default::default(),
                body: Default::default(),
                timeouts: HttpTimeouts::default(),
            })
            .await
            .unwrap();
        let mut error = None;
        while let Some(chunk) = response.body.next().await {
            if let Err(e) = chunk {
                error = Some(e);
                break;
            }
        }
        let message = error.expect("body error").to_string();
        assert!(message.contains("kind=decode"), "{message}");
    }

    #[tokio::test]
    async fn a_refused_connection_names_its_kind() {
        // Port 1 is never listening.
        let transport = ReqwestTransport::new(&HttpTimeouts::default()).unwrap();
        let error = transport
            .post(HttpRequest {
                url: "http://127.0.0.1:1/".to_string(),
                headers: Default::default(),
                body: Default::default(),
                timeouts: HttpTimeouts::default(),
            })
            .await
            .unwrap_err();
        assert!(error.message().contains("kind=connect"), "{error}");
    }
}
