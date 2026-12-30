//! Test doubles shared by the provider adapters' tests: a one-shot HTTP server
//! that captures the request it was sent.

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    sync::oneshot,
};

use crate::types::{ChatContent, ChatMessage, LlmRequest};

pub(crate) struct CapturedRequest {
    pub(crate) head: String,
    pub(crate) body: String,
}

pub(crate) async fn capture_request(socket: &mut tokio::net::TcpStream) -> CapturedRequest {
    let mut bytes = Vec::new();
    let mut expected = None;
    loop {
        let mut chunk = [0_u8; 4096];
        let count = socket.read(&mut chunk).await.unwrap();
        if count == 0 {
            break;
        }
        bytes.extend_from_slice(&chunk[..count]);
        if expected.is_none() {
            if let Some(end) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&bytes[..end]);
                let length = head
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                expected = Some(end + 4 + length);
            }
        }
        if expected.is_some_and(|length| bytes.len() >= length) {
            break;
        }
    }
    let header_end = bytes
        .windows(4)
        .position(|part| part == b"\r\n\r\n")
        .unwrap();
    CapturedRequest {
        head: String::from_utf8_lossy(&bytes[..header_end]).into_owned(),
        body: String::from_utf8_lossy(&bytes[header_end + 4..]).into_owned(),
    }
}

pub(crate) async fn serve_once(
    status: &str,
    content_type: &str,
    body: &str,
) -> (String, oneshot::Receiver<CapturedRequest>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let response = format!(
            "HTTP/1.1 {status}\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
    let (request_tx, request_rx) = oneshot::channel();
    tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let captured = capture_request(&mut socket).await;
        let _ = request_tx.send(captured);
        socket.write_all(response.as_bytes()).await.unwrap();
    });
    (format!("http://{address}"), request_rx)
}

pub(crate) fn request() -> LlmRequest {
    LlmRequest {
        model: "test-model".into(),
        messages: vec![ChatMessage {
            role: "user".into(),
            content: vec![ChatContent::Text {
                text: "hello".into(),
            }],
            tools: None,
        }],
        tools: Vec::new(),
        max_tokens: Some(128),
        system: Some("be helpful".into()),
        thinking: None,
        prompt_cache_key: None,
        first_token_timeout: None,
        tool_result_images_as_user_message: false,
    }
}

pub(crate) async fn serve_headers_then_stall(body_prefix: &'static str) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let _ = capture_request(&mut socket).await;
        let headers =
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n";
        socket.write_all(headers.as_bytes()).await.unwrap();
        if !body_prefix.is_empty() {
            let chunk = format!("{:x}\r\n{}\r\n", body_prefix.len(), body_prefix);
            socket.write_all(chunk.as_bytes()).await.unwrap();
        }
        // Hold the connection open without sending a content chunk.
        tokio::time::sleep(std::time::Duration::from_secs(30)).await;
    });
    format!("http://{address}")
}
