//! Google Generative Language (`streamGenerateContent`) streaming adapter.

use reqwest::Client;
use serde_json::json;
use tokio::sync::mpsc;

use crate::first_token_gate::FirstTokenGate;
use crate::stream::common::{
    drain_utf8, push_strict_provider_message, reject_video_inputs, sse_data_payload,
};
use crate::types::{merge_message_level_tools, ChatContent, LlmRequest, StreamEvent, TokenUsage};

pub async fn google_stream(
    client: &Client,
    base_url: &str,
    api_key: &str,
    request: LlmRequest,
    event_tx: mpsc::Sender<StreamEvent>,
) -> anyhow::Result<()> {
    // Google Generative Language API (streamGenerateContent)
    reject_video_inputs(&request, "Google GenAI")?;
    let base = base_url.trim_end_matches('/');
    let url = format!(
        "{}/v1beta/models/{}:streamGenerateContent?alt=sse&key={}",
        base, request.model, api_key
    );

    let tool_names: std::collections::HashMap<&str, &str> = request
        .messages
        .iter()
        .flat_map(|message| message.content.iter())
        .filter_map(|content| match content {
            ChatContent::ToolUse { id, name, .. } => Some((id.as_str(), name.as_str())),
            _ => None,
        })
        .collect();

    let mut contents = Vec::new();
    for m in &request.messages {
        if m.is_schema_only() {
            continue;
        }
        let role = if m.role == "assistant" {
            "model"
        } else {
            "user"
        };
        let mut parts = Vec::new();
        for c in &m.content {
            match c {
                ChatContent::Text { text } => parts.push(json!({"text": text})),
                ChatContent::Image { media_type, data } => parts.push(json!({
                    "inlineData": {"mimeType": media_type, "data": data}
                })),
                ChatContent::Video { .. } => unreachable!("video inputs rejected above"),
                ChatContent::Thinking { thinking } => parts.push(json!({"text": thinking})),
                ChatContent::ToolUse { id, name, input } => {
                    let mut part = json!({"functionCall": {"name": name, "args": input}});
                    if let Some(signature) = id.strip_prefix("google-sig:") {
                        part["thoughtSignature"] = json!(signature);
                    }
                    parts.push(part);
                }
                ChatContent::ToolResult {
                    tool_use_id,
                    content,
                    ..
                } => {
                    let name = tool_names
                        .get(tool_use_id.as_str())
                        .copied()
                        .unwrap_or("tool");
                    parts.push(json!({
                        "functionResponse": {
                            "name": name,
                            "response": {"result": content},
                        }
                    }));
                }
            }
        }
        if !parts.is_empty() {
            push_strict_provider_message(&mut contents, role, "parts", parts, |part| {
                part.get("functionResponse").is_some()
            });
        }
    }

    let merged_tools = merge_message_level_tools(&request);
    let tools: Vec<serde_json::Value> = if merged_tools.is_empty() {
        Vec::new()
    } else {
        let decls: Vec<_> = merged_tools
            .iter()
            .map(|t| {
                json!({
                    "name": &t.name,
                    "description": &t.description,
                    "parameters": &t.input_schema,
                })
            })
            .collect();
        vec![json!({"functionDeclarations": decls})]
    };

    let mut body = json!({
        "contents": contents,
    });
    if let Some(max_tokens) = request.max_tokens {
        body["generationConfig"] = json!({"maxOutputTokens": max_tokens.min(8_192)});
    }
    if let Some(system) = &request.system {
        body["systemInstruction"] = json!({"parts": [{"text": system}]});
    }
    if !tools.is_empty() {
        body["tools"] = json!(tools);
    }

    let resp = client
        .post(&url)
        .header("content-type", "application/json")
        .header("accept", "text/event-stream")
        .body(body.to_string())
        .send()
        .await
        .map_err(crate::http_error::reqwest_error)?;

    if !resp.status().is_success() {
        return Err(crate::response_error(resp).await);
    }

    let mut stream = resp.bytes_stream();
    let mut buffer = String::new();
    let mut byte_buf: Vec<u8> = Vec::new();
    let mut usage = TokenUsage::default();
    // Gemini reports thinking tokens separately from candidatesTokenCount;
    // tracked separately so cumulative usageMetadata chunks stay idempotent.
    let mut gemini_thought_tokens: u64 = 0;
    let mut completed = false;
    let mut first_token = FirstTokenGate::new(request.first_token_timeout, &request.model);
    let mut stream_timer = crate::http_error::StreamTimer::start();
    loop {
        let chunk = match first_token.next_chunk(&mut stream).await {
            Ok(Some(chunk)) => chunk,
            Ok(None) => break,
            Err(error) => return Err(stream_timer.annotate(error)),
        };
        stream_timer.tick();
        buffer.push_str(&drain_utf8(&mut byte_buf, &chunk));
        while let Some(pos) = buffer.find('\n') {
            let line = buffer[..pos].to_string();
            buffer = buffer[pos + 1..].to_string();
            let line = line.trim();
            if line.is_empty() || line.starts_with(':') {
                continue;
            }
            let Some(data) = sse_data_payload(line) else {
                continue;
            };
            let event = serde_json::from_str::<serde_json::Value>(data)
                .map_err(|error| anyhow::anyhow!("invalid Google SSE JSON: {error}"))?;
            if let Some(error) = event.get("error") {
                let message = error
                    .get("message")
                    .and_then(|value| value.as_str())
                    .unwrap_or("unknown Google stream error");
                anyhow::bail!("Google stream error: {message}");
            }
            if let Some(value) = event.get("usageMetadata") {
                usage.input_tokens = value
                    .get("promptTokenCount")
                    .and_then(|token| token.as_u64())
                    .unwrap_or(usage.input_tokens);
                let candidates = value
                    .get("candidatesTokenCount")
                    .and_then(|token| token.as_u64())
                    .unwrap_or_else(|| usage.output_tokens.saturating_sub(gemini_thought_tokens));
                // Thinking models bill thoughts as output tokens but report
                // them separately from candidatesTokenCount. usageMetadata may
                // arrive on multiple chunks with cumulative counts, so track
                // the bucket separately and sum idempotently.
                gemini_thought_tokens = value
                    .get("thoughtsTokenCount")
                    .and_then(|token| token.as_u64())
                    .unwrap_or(gemini_thought_tokens);
                usage.output_tokens = candidates.saturating_add(gemini_thought_tokens);
                usage.cache_read_input_tokens = value
                    .get("cachedContentTokenCount")
                    .and_then(|token| token.as_u64())
                    .unwrap_or(usage.cache_read_input_tokens);
                // Gemini: promptTokenCount already includes cached content.
                usage.input_includes_cache = Some(true);
            }
            let Some(cands) = event.get("candidates").and_then(|c| c.as_array()) else {
                continue;
            };
            let Some(candidate) = cands.first() else {
                continue;
            };
            completed |= candidate
                .get("finishReason")
                .and_then(|reason| reason.as_str())
                .is_some();
            let Some(parts) = candidate
                .get("content")
                .and_then(|c| c.get("parts"))
                .and_then(|p| p.as_array())
            else {
                continue;
            };
            for part in parts {
                if let Some(text) = part.get("text").and_then(|v| v.as_str()) {
                    if !text.is_empty() {
                        first_token.mark_content();
                        let _ = event_tx
                            .send(StreamEvent::TextDelta(text.to_string()))
                            .await;
                    }
                }
                if let Some(fc) = part.get("functionCall") {
                    let name = fc.get("name").and_then(|v| v.as_str()).unwrap_or("tool");
                    let args = fc.get("args").cloned().unwrap_or(json!({}));
                    let id = part
                        .get("thoughtSignature")
                        .and_then(|value| value.as_str())
                        .map(|signature| format!("google-sig:{signature}"))
                        .unwrap_or_else(|| format!("google-{}", uuid::Uuid::new_v4()));
                    first_token.mark_content();
                    let _ = event_tx
                        .send(StreamEvent::ToolUseStart {
                            id: id.clone(),
                            name: name.to_string(),
                        })
                        .await;
                    let _ = event_tx
                        .send(StreamEvent::ToolUseInputDelta {
                            id: id.clone(),
                            delta: args.to_string(),
                        })
                        .await;
                    let _ = event_tx.send(StreamEvent::ToolUseEnd { id }).await;
                }
            }
        }
    }
    if completed {
        let _ = event_tx
            .send(StreamEvent::MessageEnd {
                usage,
                stop_reason: None,
            })
            .await;
        Ok(())
    } else {
        anyhow::bail!("Google stream connection closed before finishReason")
    }
}

#[cfg(test)]
mod tests {
    use super::google_stream;
    use crate::stream::testkit::{request, serve_headers_then_stall, serve_once};
    use crate::types::{ChatContent, ChatMessage, StreamEvent};
    use reqwest::Client;
    use tokio::sync::mpsc;

    #[tokio::test]
    async fn google_first_token_timeout_when_body_stalls() {
        let base_url = serve_headers_then_stall("").await;
        let (tx, _rx) = mpsc::channel(8);
        let mut request = request();
        request.first_token_timeout = Some(std::time::Duration::from_millis(80));
        let error = google_stream(&Client::new(), &base_url, "key", request, tx)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("first token timeout"));
    }
    #[tokio::test]
    async fn google_first_token_arrives_before_timeout() {
        let sse = concat!(
            "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"hello\"}]}}]}\n",
            "data: {\"candidates\":[{\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":5,\"candidatesTokenCount\":2}}\n"
        );
        let (base_url, _captured) = serve_once("200 OK", "text/event-stream", sse).await;
        let (tx, mut rx) = mpsc::channel(8);
        let mut request = request();
        request.first_token_timeout = Some(std::time::Duration::from_secs(5));
        google_stream(&Client::new(), &base_url, "key", request, tx)
            .await
            .unwrap();
        assert!(matches!(rx.recv().await, Some(StreamEvent::TextDelta(text)) if text == "hello"));
    }
    /// Thinking models report thoughts separately from candidatesTokenCount;
    /// output usage must include both. Cumulative usageMetadata chunks must
    /// stay idempotent (no double counting of the thoughts bucket).
    #[tokio::test]
    async fn google_usage_includes_thought_tokens() {
        let sse = concat!(
            "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"hi\"}]}}],\"usageMetadata\":{\"promptTokenCount\":10,\"candidatesTokenCount\":3,\"thoughtsTokenCount\":7}}\n",
            "data: {\"candidates\":[{\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":10,\"candidatesTokenCount\":3,\"thoughtsTokenCount\":7,\"cachedContentTokenCount\":6}}\n"
        );
        let (base_url, _captured) = serve_once("200 OK", "text/event-stream", sse).await;
        let (tx, mut rx) = mpsc::channel(8);
        let mut request = request();
        request.first_token_timeout = Some(std::time::Duration::from_secs(5));
        google_stream(&Client::new(), &base_url, "key", request, tx)
            .await
            .unwrap();
        let usage = loop {
            match rx.recv().await {
                Some(StreamEvent::MessageEnd { usage, .. }) => break usage,
                Some(_) => continue,
                None => panic!("stream ended without MessageEnd"),
            }
        };
        assert_eq!(usage.input_tokens, 10);
        assert_eq!(usage.output_tokens, 10); // 3 candidates + 7 thoughts
        assert_eq!(usage.cache_read_input_tokens, 6);
    }
    #[tokio::test]
    async fn google_usage_without_thought_tokens() {
        let sse =
            "data: {\"candidates\":[{\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":5,\"candidatesTokenCount\":2}}\n";
        let (base_url, _captured) = serve_once("200 OK", "text/event-stream", sse).await;
        let (tx, mut rx) = mpsc::channel(8);
        let mut request = request();
        request.first_token_timeout = Some(std::time::Duration::from_secs(5));
        google_stream(&Client::new(), &base_url, "key", request, tx)
            .await
            .unwrap();
        let usage = loop {
            match rx.recv().await {
                Some(StreamEvent::MessageEnd { usage, .. }) => break usage,
                Some(_) => continue,
                None => panic!("stream ended without MessageEnd"),
            }
        };
        assert_eq!(usage.output_tokens, 2);
    }
    /// Regression: Google may send `{"text": ""}` parts during thinking;
    /// these must NOT reset the first-token deadline.
    #[tokio::test]
    async fn google_first_token_timeout_ignores_empty_text() {
        let base_url = serve_headers_then_stall(
            "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"\"}]}}]}\n\n",
        )
        .await;
        let (tx, _rx) = mpsc::channel(8);
        let mut request = request();
        request.first_token_timeout = Some(std::time::Duration::from_millis(80));
        let error = google_stream(&Client::new(), &base_url, "key", request, tx)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("first token timeout"));
    }
    #[tokio::test]
    async fn google_requires_finish_reason_and_reports_usage() {
        let sse = concat!(
            "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"hello\"}]}}]}\n",
            "data: {\"candidates\":[{\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":5,\"candidatesTokenCount\":2}}\n"
        );
        let (base_url, captured) = serve_once("200 OK", "text/event-stream", sse).await;
        let mut request = request();
        request.messages.push(ChatMessage {
            role: "assistant".into(),
            content: vec![ChatContent::ToolUse {
                id: "google-sig:opaque-signature".into(),
                name: "Read".into(),
                input: serde_json::json!({"path": "README.md"}),
            }],
            tools: None,
        });
        request.messages.push(ChatMessage {
            role: "user".into(),
            content: vec![ChatContent::ToolResult {
                tool_use_id: "google-sig:opaque-signature".into(),
                content: "contents".into(),
                is_error: false,
            }],
            tools: None,
        });
        let (tx, mut rx) = mpsc::channel(8);
        google_stream(&Client::new(), &base_url, "google-key", request, tx)
            .await
            .unwrap();
        assert!(matches!(rx.recv().await, Some(StreamEvent::TextDelta(text)) if text == "hello"));
        assert!(
            matches!(rx.recv().await, Some(StreamEvent::MessageEnd { usage, .. }) if usage.input_tokens == 5 && usage.output_tokens == 2)
        );
        let captured = captured.await.unwrap();
        assert!(captured.head.starts_with(
            "POST /v1beta/models/test-model:streamGenerateContent?alt=sse&key=google-key HTTP/1.1"
        ));
        let body: serde_json::Value = serde_json::from_str(&captured.body).unwrap();
        assert_eq!(
            body["contents"][1]["parts"][0]["thoughtSignature"],
            "opaque-signature"
        );
        assert_eq!(
            body["contents"][2]["parts"][0]["functionResponse"]["name"],
            "Read"
        );
    }
    #[tokio::test]
    async fn google_rejects_truncated_streams() {
        let sse = "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"partial\"}]}}]}\n";
        let (base_url, _captured) = serve_once("200 OK", "text/event-stream", sse).await;
        let (tx, _rx) = mpsc::channel(8);
        let error = google_stream(&Client::new(), &base_url, "key", request(), tx)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("connection closed"));
    }
}
