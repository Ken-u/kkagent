//! OpenAI Chat Completions adapter, plus the Kimi dialect that rides on it
//! (message-level tool declarations and native video upload).

use reqwest::Client;
use serde_json::json;
use tokio::sync::mpsc;

use crate::first_token_gate::FirstTokenGate;
use crate::stream::common::{api_endpoint, drain_utf8, sse_data_payload};
use crate::types::{
    merge_message_level_tools, ChatContent, LlmRequest, StreamEvent, TokenUsage, ToolDef,
};

pub async fn openai_stream(
    client: &Client,
    base_url: &str,
    api_key: &str,
    request: LlmRequest,
    event_tx: mpsc::Sender<StreamEvent>,
) -> anyhow::Result<()> {
    chat_completions_stream(client, base_url, api_key, request, event_tx, false).await
}

pub async fn kimi_stream(
    client: &Client,
    base_url: &str,
    api_key: &str,
    request: LlmRequest,
    event_tx: mpsc::Sender<StreamEvent>,
) -> anyhow::Result<()> {
    chat_completions_stream(client, base_url, api_key, request, event_tx, true).await
}

/// Serialize a tool definition as an OpenAI-style `function` tool param.
fn function_tool_param(t: &ToolDef) -> serde_json::Value {
    json!({
        "type": "function",
        "function": {
            "name": &t.name,
            "description": &t.description,
            "parameters": &t.input_schema,
        }
    })
}

async fn chat_completions_stream(
    client: &Client,
    base_url: &str,
    api_key: &str,
    request: LlmRequest,
    event_tx: mpsc::Sender<StreamEvent>,
    kimi: bool,
) -> anyhow::Result<()> {
    let url = api_endpoint(base_url, "chat/completions");
    // GLM uses reasoning_content for interleaved/preserved thinking, including
    // namespaced model IDs served by OpenAI-compatible gateways.
    let model_id = request
        .model
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    // Older GLM families do not all support preserved thinking.
    let glm = ["glm-4.7", "glm-5"].into_iter().any(|family| {
        model_id.strip_prefix(family).is_some_and(|suffix| {
            suffix.is_empty()
                || suffix.starts_with('.')
                || suffix.starts_with('-')
                || suffix.starts_with(':')
        })
    });
    let native_reasoning = kimi || glm;

    let mut messages: Vec<serde_json::Value> = Vec::new();
    if let Some(system) = &request.system {
        messages.push(json!({"role": "system", "content": system}));
    }
    for m in &request.messages {
        if m.is_schema_only() {
            // The Kimi dialect natively supports message-level tool
            // declarations (`messages[].tools`): keep schema-only messages in
            // place so a `SelectTools` load never rewrites the top-level
            // `tools[]` prefix (prompt-cache friendly). Other dialects have no
            // such field — their schemas are merged into the top-level array
            // below and the message itself is dropped.
            if kimi {
                let message_tools: Vec<serde_json::Value> = m
                    .tools
                    .as_deref()
                    .unwrap_or_default()
                    .iter()
                    .map(function_tool_param)
                    .collect();
                messages.push(json!({
                    "role": &m.role,
                    "tools": message_tools,
                }));
            }
            continue;
        }
        // Flatten content blocks into OpenAI-ish messages.
        let mut text_parts = Vec::new();
        let mut thinking_parts = Vec::new();
        let mut media_parts = Vec::new();
        let mut tool_calls = Vec::new();
        let mut tool_results = Vec::new();
        for c in &m.content {
            match c {
                ChatContent::Text { text } => text_parts.push(text.clone()),
                ChatContent::Image { media_type, data } => {
                    media_parts.push(json!({
                        "type": "image_url",
                        "image_url": {"url": format!("data:{media_type};base64,{data}")}
                    }));
                }
                ChatContent::Video {
                    media_type,
                    path,
                    filename,
                } => {
                    if !kimi {
                        anyhow::bail!("video input requires the Kimi provider");
                    }
                    let file_id =
                        upload_kimi_video(client, base_url, api_key, media_type, path, filename)
                            .await?;
                    media_parts.push(json!({
                        "type": "video_url",
                        "video_url": {"url": format!("ms://{file_id}"), "id": file_id}
                    }));
                }
                ChatContent::Thinking { thinking } if native_reasoning => {
                    thinking_parts.push(thinking.clone());
                }
                ChatContent::Thinking { thinking } => text_parts.push(thinking.clone()),
                ChatContent::ToolUse { id, name, input } => {
                    tool_calls.push(json!({
                        "id": id,
                        "type": "function",
                        "function": {
                            "name": name,
                            "arguments": input.to_string(),
                        }
                    }));
                }
                ChatContent::ToolResult {
                    tool_use_id,
                    content,
                    ..
                } => {
                    tool_results.push(json!({
                        "role": "tool",
                        "tool_call_id": tool_use_id,
                        "content": content,
                    }));
                }
            }
        }
        if m.role == "assistant" {
            let mut msg = json!({"role": "assistant", "content": text_parts.join("\n")});
            if !tool_calls.is_empty() {
                msg["tool_calls"] = json!(tool_calls);
            }
            if native_reasoning && !thinking_parts.is_empty() {
                // Preserve GLM reasoning verbatim, including whitespace.
                msg["reasoning_content"] = json!(if glm {
                    thinking_parts.concat()
                } else {
                    thinking_parts.join("\n")
                });
            }
            messages.push(msg);
        } else if m.role == "user" {
            for tr in tool_results {
                messages.push(tr);
            }
            if !media_parts.is_empty() {
                let mut content: Vec<serde_json::Value> = text_parts
                    .iter()
                    .map(|text| json!({"type": "text", "text": text}))
                    .collect();
                content.extend(media_parts);
                messages.push(json!({"role": "user", "content": content}));
            } else if !text_parts.is_empty() {
                messages.push(json!({"role": "user", "content": text_parts.join("\n")}));
            }
        } else {
            messages.push(json!({"role": &m.role, "content": text_parts.join("\n")}));
        }
    }

    // Kimi keeps loaded schemas on their history messages; every other
    // dialect folds them into the top-level array (see above).
    let tools: Vec<serde_json::Value> = if kimi {
        request.tools.iter().map(function_tool_param).collect()
    } else {
        merge_message_level_tools(&request)
            .iter()
            .map(function_tool_param)
            .collect()
    };

    let mut body = json!({
        "model": &request.model,
        "messages": messages,
        "stream": true,
        "stream_options": {"include_usage": true},
    });
    if kimi {
        if let Some(max_tokens) = request.max_tokens {
            body["max_completion_tokens"] = json!(max_tokens);
        }
        if request.thinking.is_some() {
            body["thinking"] = json!({"type": "enabled"});
        }
    } else if let Some(max_tokens) = request.max_tokens {
        // Cap at the catalog's per-model ceiling; unknown models pass the
        // configured value through and let the server validate it.
        let cap = crate::catalog::max_output_cap(&request.model, u64::from(u32::MAX));
        body["max_tokens"] = json!(u64::from(max_tokens).min(cap));
    }
    if !tools.is_empty() {
        body["tools"] = json!(tools);
    }
    if glm {
        // Coding tasks benefit from continuity across tool calls and turns.
        // GLM-5.3 requires thinking; do not use a disable flag to limit effort.
        body["thinking"] = json!({"type": "enabled", "clear_thinking": false});
    }
    if !kimi {
        if let Some(key) = &request.prompt_cache_key {
            body["prompt_cache_key"] = json!(key);
        }
        // Chat Completions reasoning models (OpenAI o-series, GPT-5.x and
        // compatible gateways) accept `reasoning_effort`. Only forward an
        // explicit effort; the legacy budget mapping stays Responses-only.
        if let Some(thinking) = &request.thinking {
            if let Some(effort) = &thinking.effort {
                body["reasoning_effort"] = json!(effort);
            }
        }
    }

    let resp = client
        .post(&url)
        .bearer_auth(api_key)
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
    // Track partial tool call argument deltas by index
    let mut tool_ids: std::collections::HashMap<usize, (String, String)> =
        std::collections::HashMap::new();
    let mut started: std::collections::HashSet<usize> = std::collections::HashSet::new();
    let mut usage = TokenUsage::default();
    let mut completed = false;
    // What the endpoint said ended the answer (`finish_reason`), in the names `MessageEnd` uses for every provider.
    let mut stop_reason: Option<String> = None;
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
            if data == "[DONE]" {
                for index in started.drain() {
                    if let Some((id, _)) = tool_ids.get(&index) {
                        let _ = event_tx
                            .send(StreamEvent::ToolUseEnd { id: id.clone() })
                            .await;
                    }
                }
                let _ = event_tx
                    .send(StreamEvent::MessageEnd { usage, stop_reason })
                    .await;
                return Ok(());
            }
            let event = serde_json::from_str::<serde_json::Value>(data)
                .map_err(|error| anyhow::anyhow!("invalid OpenAI SSE JSON: {error}"))?;
            if let Some(error) = event.get("error") {
                let message = error
                    .get("message")
                    .and_then(|value| value.as_str())
                    .unwrap_or("unknown OpenAI stream error");
                anyhow::bail!("OpenAI stream error: {message}");
            }
            if let Some(value) = event.get("usage").or_else(|| {
                event
                    .get("choices")
                    .and_then(|choices| choices.get(0))
                    .and_then(|choice| choice.get("usage"))
            }) {
                update_openai_usage(&mut usage, value);
            }
            let Some(choices) = event.get("choices").and_then(|c| c.as_array()) else {
                continue;
            };
            let Some(choice) = choices.first() else {
                continue;
            };
            if let Some(delta) = choice.get("delta") {
                if let Some(content) = delta.get("content").and_then(|v| v.as_str()) {
                    if !content.is_empty() {
                        first_token.mark_content();
                        let _ = event_tx
                            .send(StreamEvent::TextDelta(content.to_string()))
                            .await;
                    }
                }
                for key in ["reasoning_content", "reasoning_details", "reasoning"] {
                    if let Some(content) = delta.get(key).and_then(|v| v.as_str()) {
                        if !content.is_empty() {
                            first_token.mark_content();
                            let _ = event_tx
                                .send(StreamEvent::ThinkingDelta(content.to_string()))
                                .await;
                        }
                        break;
                    }
                }
                if let Some(tcs) = delta.get("tool_calls").and_then(|v| v.as_array()) {
                    for tc in tcs {
                        let idx = tc.get("index").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
                        if let Some(id) = tc.get("id").and_then(|v| v.as_str()) {
                            let name = tc
                                .get("function")
                                .and_then(|f| f.get("name"))
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string();
                            tool_ids.insert(idx, (id.to_string(), name.clone()));
                            if !started.contains(&idx) {
                                started.insert(idx);
                                first_token.mark_content();
                                let _ = event_tx
                                    .send(StreamEvent::ToolUseStart {
                                        id: id.to_string(),
                                        name,
                                    })
                                    .await;
                            }
                        }
                        if let Some(args) = tc
                            .get("function")
                            .and_then(|f| f.get("arguments"))
                            .and_then(|v| v.as_str())
                        {
                            if !args.is_empty() {
                                if let Some((id, _)) = tool_ids.get(&idx) {
                                    let _ = event_tx
                                        .send(StreamEvent::ToolUseInputDelta {
                                            id: id.clone(),
                                            delta: args.to_string(),
                                        })
                                        .await;
                                }
                            }
                        }
                    }
                }
            }
            if let Some(reason) = choice
                .get("finish_reason")
                .filter(|reason| !reason.is_null())
            {
                completed = true;
                stop_reason = reason.as_str().map(openai_stop_reason);
                for index in started.drain() {
                    if let Some((id, _)) = tool_ids.get(&index) {
                        let _ = event_tx
                            .send(StreamEvent::ToolUseEnd { id: id.clone() })
                            .await;
                    }
                }
            }
        }
    }
    if completed {
        let _ = event_tx
            .send(StreamEvent::MessageEnd { usage, stop_reason })
            .await;
        Ok(())
    } else {
        anyhow::bail!("OpenAI stream connection closed before [DONE] or finish_reason")
    }
}

/// Chat Completions' `finish_reason` in the names the other providers' `MessageEnd` uses
/// (`end_turn`, `tool_use`, `max_tokens`); a reason this does not know is passed on as it came.
fn openai_stop_reason(reason: &str) -> String {
    match reason {
        "stop" => "end_turn",
        "tool_calls" | "function_call" => "tool_use",
        "length" => "max_tokens",
        other => other,
    }
    .to_string()
}

pub(crate) fn update_openai_usage(usage: &mut TokenUsage, value: &serde_json::Value) {
    usage.input_tokens = value
        .get("prompt_tokens")
        .or_else(|| value.get("input_tokens"))
        .and_then(|token| token.as_u64())
        .unwrap_or(usage.input_tokens);
    usage.output_tokens = value
        .get("completion_tokens")
        .or_else(|| value.get("output_tokens"))
        .and_then(|token| token.as_u64())
        .unwrap_or(usage.output_tokens);
    usage.cache_read_input_tokens = value
        .get("prompt_tokens_details")
        .or_else(|| value.get("input_tokens_details"))
        .and_then(|details| details.get("cached_tokens"))
        .and_then(|token| token.as_u64())
        // DeepSeek-style flat fields (no details object).
        .or_else(|| {
            value
                .get("prompt_cache_hit_tokens")
                .and_then(|token| token.as_u64())
        })
        .unwrap_or(usage.cache_read_input_tokens);
    usage.cache_creation_input_tokens = value
        .get("prompt_tokens_details")
        .or_else(|| value.get("input_tokens_details"))
        .and_then(|details| details.get("cache_write_tokens"))
        .and_then(|token| token.as_u64())
        .unwrap_or(usage.cache_creation_input_tokens);
    // OpenAI-compatible: prompt_tokens already includes cached tokens.
    usage.input_includes_cache = Some(true);
}

async fn upload_kimi_video(
    client: &Client,
    base_url: &str,
    api_key: &str,
    media_type: &str,
    path: &str,
    filename: &str,
) -> anyhow::Result<String> {
    let bytes = tokio::fs::read(path).await?;
    let part = reqwest::multipart::Part::bytes(bytes)
        .file_name(filename.to_string())
        .mime_str(media_type)?;
    let response = client
        .post(api_endpoint(base_url, "files"))
        .bearer_auth(api_key)
        .multipart(
            reqwest::multipart::Form::new()
                .text("purpose", "video")
                .part("file", part),
        )
        .send()
        .await
        .map_err(crate::http_error::reqwest_error)?;
    if !response.status().is_success() {
        return Err(crate::response_error(response).await);
    }
    let body = response
        .text()
        .await
        .map_err(crate::http_error::reqwest_error)?;
    serde_json::from_str::<serde_json::Value>(&body)?
        .get("id")
        .and_then(|id| id.as_str())
        .filter(|id| !id.is_empty())
        .map(str::to_string)
        .ok_or_else(|| anyhow::anyhow!("Kimi video upload response did not contain a file id"))
}

#[cfg(test)]
mod tests {
    use super::{kimi_stream, openai_stream};
    use crate::stream::testkit::{capture_request, request, serve_headers_then_stall, serve_once};
    use crate::types::{ChatContent, ChatMessage, StreamEvent, ThinkingParams, ToolDef};
    use reqwest::Client;
    use serde_json::json;
    use tokio::{
        io::AsyncWriteExt,
        net::TcpListener,
        sync::{mpsc, oneshot},
    };

    #[tokio::test]
    async fn openai_mid_stream_stall_annotates_idle_timing() {
        // Content arrives first (opening the first-token gate), then the
        // upstream goes silent: the per-read idle timeout must surface as a
        // decode/timeout error annotated with idle/elapsed timing.
        let base_url =
            serve_headers_then_stall("data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n")
                .await;
        let (tx, _rx) = mpsc::channel(8);
        let client = Client::builder()
            .read_timeout(std::time::Duration::from_millis(100))
            .build()
            .unwrap();
        let mut request = request();
        request.first_token_timeout = Some(std::time::Duration::from_secs(5));
        let error = openai_stream(&client, &base_url, "token", request, tx)
            .await
            .unwrap_err();
        let message = error.to_string();
        assert!(message.contains("kind=timeout"), "{message}");
        assert!(message.contains("stream idle_ms="), "{message}");
        assert!(message.contains("elapsed_ms="), "{message}");
    }
    #[tokio::test]
    async fn openai_first_token_timeout_when_body_stalls() {
        let base_url = serve_headers_then_stall("").await;
        let (tx, _rx) = mpsc::channel(8);
        let mut request = request();
        request.first_token_timeout = Some(std::time::Duration::from_millis(80));
        let error = openai_stream(&Client::new(), &base_url, "token", request, tx)
            .await
            .unwrap_err();
        assert!(
            error
                .downcast_ref::<crate::FirstTokenTimeoutError>()
                .is_some(),
            "expected FirstTokenTimeoutError, got {error}"
        );
    }
    #[tokio::test]
    async fn openai_first_token_timeout_ignores_keepalive_comments() {
        let base_url = serve_headers_then_stall(": keep-alive\n\n").await;
        let (tx, _rx) = mpsc::channel(8);
        let mut request = request();
        request.first_token_timeout = Some(std::time::Duration::from_millis(80));
        let error = openai_stream(&Client::new(), &base_url, "token", request, tx)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("first token timeout"));
    }
    #[tokio::test]
    async fn openai_first_token_arrives_before_timeout() {
        let sse = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"hello\"}}]}\n",
            "data: [DONE]\n"
        );
        let (base_url, _captured) = serve_once("200 OK", "text/event-stream", sse).await;
        let (tx, mut rx) = mpsc::channel(8);
        let mut request = request();
        request.first_token_timeout = Some(std::time::Duration::from_secs(5));
        openai_stream(&Client::new(), &base_url, "token", request, tx)
            .await
            .unwrap();
        assert!(matches!(rx.recv().await, Some(StreamEvent::TextDelta(text)) if text == "hello"));
    }
    #[tokio::test]
    async fn openai_uses_bearer_auth_and_streams_events() {
        let sse = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"hello\"}}]}\n",
            "data: [DONE]\n"
        );
        let (base_url, captured) = serve_once("200 OK", "text/event-stream", sse).await;
        let (tx, mut rx) = mpsc::channel(8);
        openai_stream(&Client::new(), &base_url, "token", request(), tx)
            .await
            .unwrap();
        assert!(matches!(rx.recv().await, Some(StreamEvent::TextDelta(text)) if text == "hello"));
        assert!(matches!(
            rx.recv().await,
            Some(StreamEvent::MessageEnd { .. })
        ));
        let captured = captured.await.unwrap();
        assert!(captured
            .head
            .to_ascii_lowercase()
            .contains("authorization: bearer token"));
        assert!(captured
            .head
            .starts_with("POST /v1/chat/completions HTTP/1.1"));
    }
    /// `openai-chat` is a promise to a compatible gateway that only speaks chat completions:
    /// a model name that merely looks like a Responses-era one (`o…`, `gpt-5…`) must not
    /// change the endpoint. Only the automatic type picks by model.
    #[tokio::test]
    async fn an_explicit_chat_provider_never_switches_to_the_responses_api() {
        use crate::provider::{LlmProvider, OpenAiProvider, ProviderSettings};
        let sse = "data: [DONE]\n";
        for (forced, expected) in [
            (true, "POST /v1/chat/completions HTTP/1.1"),
            (false, "POST /v1/responses HTTP/1.1"),
        ] {
            let (base_url, captured) = serve_once("200 OK", "text/event-stream", sse).await;
            let settings = ProviderSettings {
                provider_type: if forced { "openai-chat" } else { "openai" }.into(),
                base_url: Some(base_url),
                api_key: Some("token".into()),
                ..ProviderSettings::default()
            };
            let provider = if forced {
                OpenAiProvider::new(&settings).unwrap()
            } else {
                OpenAiProvider::auto(&settings).unwrap()
            };
            let mut request = request();
            request.model = "o4-mini".into();
            let (tx, _rx) = mpsc::channel(8);
            let _ = provider.stream_chat(request, tx).await;
            let captured = captured.await.unwrap();
            assert!(
                captured.head.starts_with(expected),
                "forced chat = {forced}: {}",
                captured.head.lines().next().unwrap_or_default()
            );
        }
    }
    #[tokio::test]
    async fn openai_orders_tool_result_before_followup_image() {
        let sse = "data: [DONE]\n";
        let (base_url, captured) = serve_once("200 OK", "text/event-stream", sse).await;
        let mut request = request();
        request.messages.push(ChatMessage {
            role: "assistant".into(),
            content: vec![ChatContent::ToolUse {
                id: "call-image".into(),
                name: "ReadMediaFile".into(),
                input: serde_json::json!({"path":"screen.png"}),
            }],
            tools: None,
        });
        request.messages.push(ChatMessage {
            role: "user".into(),
            content: vec![
                ChatContent::ToolResult {
                    tool_use_id: "call-image".into(),
                    content: "Image attached.".into(),
                    is_error: false,
                },
                ChatContent::Image {
                    media_type: "image/jpeg".into(),
                    data: "AQID".into(),
                },
            ],
            tools: None,
        });
        let (tx, _rx) = mpsc::channel(8);
        openai_stream(&Client::new(), &base_url, "token", request, tx)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_str(&captured.await.unwrap().body).unwrap();
        assert_eq!(body["messages"][3]["role"], "tool");
        assert_eq!(body["messages"][4]["role"], "user");
        assert_eq!(body["messages"][4]["content"][0]["type"], "image_url");
    }
    #[tokio::test]
    async fn openai_merges_message_level_tools_and_drops_schema_only_messages() {
        let sse = "data: [DONE]\n";
        let (base_url, captured) = serve_once("200 OK", "text/event-stream", sse).await;
        let mut request = request();
        request.prompt_cache_key = Some("kkagent:stable".into());
        request.tools = vec![ToolDef {
            name: "SelectTools".into(),
            description: "load".into(),
            input_schema: serde_json::json!({"type": "object"}),
        }];
        request.messages.push(ChatMessage::schema(vec![ToolDef {
            name: "mcp__server__tool".into(),
            description: "an mcp tool".into(),
            input_schema: serde_json::json!({"type": "object"}),
        }]));
        let (tx, _rx) = mpsc::channel(8);
        openai_stream(&Client::new(), &base_url, "token", request, tx)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_str(&captured.await.unwrap().body).unwrap();
        let names: Vec<&str> = body["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["function"]["name"].as_str())
            .collect();
        assert_eq!(names, vec!["SelectTools", "mcp__server__tool"]);
        assert_eq!(body["prompt_cache_key"], "kkagent:stable");
        let roles: Vec<&str> = body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|m| m["role"].as_str())
            .collect();
        assert_eq!(roles, vec!["system", "user"]);
    }
    #[tokio::test]
    async fn openai_rejects_truncated_streams() {
        let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n";
        let (base_url, _captured) = serve_once("200 OK", "text/event-stream", sse).await;
        let (tx, _rx) = mpsc::channel(8);
        let error = openai_stream(&Client::new(), &base_url, "token", request(), tx)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("connection closed"));
    }
    #[tokio::test]
    async fn glm_preserves_reasoning_across_tool_calls_without_mixing_visible_text() {
        for model in [
            "glm-5.3",
            "glm-5.3-flash",
            "zai-org/GLM-5.3",
            "glm-5.2",
            "glm-5",
            "glm-4.7",
        ] {
            let (base_url, captured) =
                serve_once("200 OK", "text/event-stream", "data: [DONE]\n").await;
            let mut request = request();
            request.model = model.into();
            request.thinking = Some(ThinkingParams {
                budget_tokens: 10000,
                adaptive: false,
                effort: Some("high".into()),
            });
            request.messages.push(ChatMessage::new(
                "assistant",
                vec![
                    ChatContent::Thinking {
                        thinking: "  检查当前任务\n".into(),
                    },
                    ChatContent::Thinking {
                        thinking: "然后读取文件。  ".into(),
                    },
                    ChatContent::Text {
                        text: "Reading the file.".into(),
                    },
                    ChatContent::ToolUse {
                        id: "call-1".into(),
                        name: "Read".into(),
                        input: json!({"path": "Cargo.toml"}),
                    },
                ],
            ));
            request.messages.push(ChatMessage::new(
                "user",
                vec![ChatContent::ToolResult {
                    tool_use_id: "call-1".into(),
                    content: "file contents".into(),
                    is_error: false,
                }],
            ));
            request.messages.push(ChatMessage::new(
                "assistant",
                vec![
                    ChatContent::Thinking {
                        thinking: "Continue from the tool result.\n".into(),
                    },
                    ChatContent::ToolUse {
                        id: "call-2".into(),
                        name: "Read".into(),
                        input: json!({"path": "src/main.rs"}),
                    },
                ],
            ));
            request.messages.push(ChatMessage::new(
                "user",
                vec![ChatContent::ToolResult {
                    tool_use_id: "call-2".into(),
                    content: "more contents".into(),
                    is_error: false,
                }],
            ));
            let (tx, _rx) = mpsc::channel(8);
            openai_stream(&Client::new(), &base_url, "test-token", request, tx)
                .await
                .unwrap();
            let captured = captured.await.unwrap();
            let body: serde_json::Value = serde_json::from_str(&captured.body).unwrap();
            assert_eq!(body["model"], model);
            assert_eq!(
                body["thinking"],
                json!({"type": "enabled", "clear_thinking": false})
            );
            assert_eq!(body["reasoning_effort"], "high");
            assert_eq!(body["messages"][2]["content"], "Reading the file.");
            assert_eq!(
                body["messages"][2]["reasoning_content"],
                "  检查当前任务\n然后读取文件。  "
            );
            assert_eq!(body["messages"][2]["tool_calls"][0]["id"], "call-1");
            assert_eq!(body["messages"][3]["tool_call_id"], "call-1");
            assert_eq!(body["messages"][4]["content"], "");
            assert_eq!(
                body["messages"][4]["reasoning_content"],
                "Continue from the tool result.\n"
            );
            assert_eq!(body["messages"][4]["tool_calls"][0]["id"], "call-2");
            assert_eq!(body["messages"][5]["tool_call_id"], "call-2");
        }
    }
    #[tokio::test]
    async fn openai_other_models_do_not_receive_glm_thinking_options() {
        for model in ["test-model", "glm-4-plus", "glm-4-flash"] {
            let (base_url, captured) =
                serve_once("200 OK", "text/event-stream", "data: [DONE]\n").await;
            let mut request = request();
            request.model = model.into();
            let (tx, _rx) = mpsc::channel(8);
            openai_stream(&Client::new(), &base_url, "test-token", request, tx)
                .await
                .unwrap();
            let body: serde_json::Value =
                serde_json::from_str(&captured.await.unwrap().body).unwrap();
            assert!(body.get("thinking").is_none());
            assert!(body["messages"]
                .as_array()
                .unwrap()
                .iter()
                .all(|m| m.get("reasoning_content").is_none()));
        }
    }
    #[tokio::test]
    async fn kimi_uses_native_request_reasoning_and_usage_contract() {
        let sse = concat!(
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"think\"}}]}\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"answer\"},\"usage\":{\"prompt_tokens\":7,\"completion_tokens\":3}}]}\n",
            "data: [DONE]\n"
        );
        let (base_url, captured) = serve_once("200 OK", "text/event-stream", sse).await;
        let mut request = request();
        request.thinking = Some(ThinkingParams {
            budget_tokens: 32,
            adaptive: false,
            effort: None,
        });
        let (tx, mut rx) = mpsc::channel(8);
        kimi_stream(
            &Client::new(),
            &format!("{base_url}/v1"),
            "kimi-token",
            request,
            tx,
        )
        .await
        .unwrap();
        assert!(
            matches!(rx.recv().await, Some(StreamEvent::ThinkingDelta(text)) if text == "think")
        );
        assert!(matches!(rx.recv().await, Some(StreamEvent::TextDelta(text)) if text == "answer"));
        assert!(
            matches!(rx.recv().await, Some(StreamEvent::MessageEnd { usage, .. }) if usage.input_tokens == 7 && usage.output_tokens == 3)
        );
        let captured = captured.await.unwrap();
        assert!(captured
            .head
            .starts_with("POST /v1/chat/completions HTTP/1.1"));
        let body: serde_json::Value = serde_json::from_str(&captured.body).unwrap();
        assert_eq!(body["max_completion_tokens"], 128);
        assert!(body.get("max_tokens").is_none());
        assert_eq!(body["thinking"]["type"], "enabled");
        assert_eq!(body["stream_options"]["include_usage"], true);
    }
    #[tokio::test]
    async fn kimi_keeps_schema_only_messages_and_top_level_tools_stable() {
        let (base_url, captured) =
            serve_once("200 OK", "text/event-stream", "data: [DONE]\n").await;
        let mut request = request();
        request.tools = vec![tool_def("core_tool")];
        request
            .messages
            .push(ChatMessage::schema(vec![tool_def("loaded_tool")]));
        let (tx, _rx) = mpsc::channel(8);
        kimi_stream(
            &Client::new(),
            &format!("{base_url}/v1"),
            "kimi-token",
            request,
            tx,
        )
        .await
        .unwrap();
        let captured = captured.await.unwrap();
        let body: serde_json::Value = serde_json::from_str(&captured.body).unwrap();

        // Top-level `tools[]` stays the immutable core set — no merge, so the
        // serialized prefix is byte-stable across SelectTools loads.
        let wire_tools = body["tools"].as_array().unwrap();
        assert_eq!(wire_tools.len(), 1);
        assert_eq!(wire_tools[0]["function"]["name"], "core_tool");

        // The schema-only message survives in place with its own `tools`.
        let schema_msg = body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m.get("tools").is_some())
            .expect("schema-only message should be serialized for kimi");
        assert_eq!(schema_msg["role"], "system");
        assert!(schema_msg.get("content").is_none());
        let msg_tools = schema_msg["tools"].as_array().unwrap();
        assert_eq!(msg_tools.len(), 1);
        assert_eq!(msg_tools[0]["function"]["name"], "loaded_tool");
    }
    #[tokio::test]
    async fn openai_chat_merges_schema_messages_into_top_level_tools() {
        let (base_url, captured) =
            serve_once("200 OK", "text/event-stream", "data: [DONE]\n").await;
        let mut request = request();
        request.tools = vec![tool_def("core_tool")];
        request
            .messages
            .push(ChatMessage::schema(vec![tool_def("loaded_tool")]));
        let (tx, _rx) = mpsc::channel(8);
        openai_stream(
            &Client::new(),
            &format!("{base_url}/v1"),
            "key",
            request,
            tx,
        )
        .await
        .unwrap();
        let captured = captured.await.unwrap();
        let body: serde_json::Value = serde_json::from_str(&captured.body).unwrap();

        // Non-Kimi dialects fold loaded schemas into the top-level array…
        let names: Vec<&str> = body["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["function"]["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, vec!["core_tool", "loaded_tool"]);
        // …and drop the schema-only message entirely.
        assert!(!body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m.get("tools").is_some()));
    }
    fn tool_def(name: &str) -> ToolDef {
        ToolDef {
            name: name.into(),
            description: format!("description for {name}"),
            input_schema: serde_json::json!({"type": "object", "properties": {}}),
        }
    }
    #[tokio::test]
    async fn kimi_uploads_video_then_uses_ms_file_reference() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
        let (capture_tx, capture_rx) = oneshot::channel();
        tokio::spawn(async move {
            let (mut upload_socket, _) = listener.accept().await.unwrap();
            let upload = capture_request(&mut upload_socket).await;
            let upload_body = r#"{"id":"file-1"}"#;
            let upload_response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{upload_body}",
                upload_body.len()
            );
            upload_socket
                .write_all(upload_response.as_bytes())
                .await
                .unwrap();

            let (mut chat_socket, _) = listener.accept().await.unwrap();
            let chat = capture_request(&mut chat_socket).await;
            let sse = "data: [DONE]\n";
            let chat_response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{sse}",
                sse.len()
            );
            chat_socket
                .write_all(chat_response.as_bytes())
                .await
                .unwrap();
            let _ = capture_tx.send((upload, chat));
        });

        let video_path = std::env::temp_dir().join(format!("kkagent-{}.mp4", uuid::Uuid::new_v4()));
        std::fs::write(&video_path, b"fake-video-payload").unwrap();
        let mut request = request();
        request.messages[0].content.push(ChatContent::Video {
            media_type: "video/mp4".into(),
            path: video_path.to_string_lossy().into_owned(),
            filename: "clip.mp4".into(),
        });
        let (tx, _rx) = mpsc::channel(8);
        kimi_stream(&Client::new(), &base_url, "kimi-token", request, tx)
            .await
            .unwrap();
        let (upload, chat) = capture_rx.await.unwrap();
        assert!(upload.head.starts_with("POST /v1/files HTTP/1.1"));
        assert!(upload.body.contains("name=\"purpose\""));
        assert!(upload.body.contains("video"));
        assert!(upload.body.contains("fake-video-payload"));
        assert!(chat.head.starts_with("POST /v1/chat/completions HTTP/1.1"));
        let body: serde_json::Value = serde_json::from_str(&chat.body).unwrap();
        let content = body["messages"][1]["content"].as_array().unwrap();
        assert!(content.iter().any(|part| {
            part["type"] == "video_url" && part["video_url"]["url"] == "ms://file-1"
        }));
        std::fs::remove_file(video_path).unwrap();
    }
    #[tokio::test]
    async fn openai_preserves_ids_for_interleaved_parallel_tool_arguments() {
        let sse = concat!(
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"a\",\"function\":{\"name\":\"One\",\"arguments\":\"{\\\"x\\\":\"}},{\"index\":1,\"id\":\"b\",\"function\":{\"name\":\"Two\",\"arguments\":\"{\\\"y\\\":\"}}]}}]}\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":1,\"function\":{\"arguments\":\"2}\"}},{\"index\":0,\"function\":{\"arguments\":\"1}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n",
            "data: [DONE]\n"
        );
        let (base_url, _captured) = serve_once("200 OK", "text/event-stream", sse).await;
        let (tx, mut rx) = mpsc::channel(16);
        openai_stream(&Client::new(), &base_url, "token", request(), tx)
            .await
            .unwrap();
        let mut arguments = std::collections::HashMap::<String, String>::new();
        let mut ended = std::collections::HashSet::new();
        while let Some(event) = rx.recv().await {
            match event {
                StreamEvent::ToolUseInputDelta { id, delta } => {
                    arguments.entry(id).or_default().push_str(&delta);
                }
                StreamEvent::ToolUseEnd { id } => {
                    ended.insert(id);
                }
                _ => {}
            }
        }
        assert_eq!(arguments.get("a").map(String::as_str), Some("{\"x\":1}"));
        assert_eq!(arguments.get("b").map(String::as_str), Some("{\"y\":2}"));
        assert_eq!(
            ended,
            std::collections::HashSet::from(["a".into(), "b".into()])
        );
    }
    #[tokio::test]
    async fn openai_reports_why_the_answer_ended_in_the_names_other_providers_use() {
        for (finish, expected) in [
            ("tool_calls", "tool_use"),
            ("stop", "end_turn"),
            ("length", "max_tokens"),
            ("content_filter", "content_filter"),
        ] {
            let sse = format!(
                "data: {{\"choices\":[{{\"delta\":{{\"content\":\"x\"}}}}]}}\n\n\
                 data: {{\"choices\":[{{\"delta\":{{}},\"finish_reason\":\"{finish}\"}}]}}\n\n\
                 data: {{\"choices\":[],\"usage\":{{\"prompt_tokens\":4,\"completion_tokens\":2}}}}\n\n\
                 data: [DONE]\n\n"
            );
            let (base_url, _captured) = serve_once("200 OK", "text/event-stream", &sse).await;
            let (tx, mut rx) = mpsc::channel(32);
            openai_stream(&Client::new(), &base_url, "token", request(), tx)
                .await
                .unwrap();
            let mut ended = None;
            while let Some(event) = rx.recv().await {
                if let StreamEvent::MessageEnd { usage, stop_reason } = event {
                    ended = Some((usage.input_tokens, usage.output_tokens, stop_reason));
                }
            }
            assert_eq!(
                ended,
                Some((4, 2, Some(expected.to_string()))),
                "finish_reason {finish}"
            );
        }
    }
    #[tokio::test]
    async fn openai_max_tokens_capped_by_catalog_entry() {
        let sse = "data: [DONE]\n";
        let (base_url, captured) = serve_once("200 OK", "text/event-stream", sse).await;
        let mut request = request();
        request.model = "gpt-4.1".into();
        request.max_tokens = Some(100_000);
        let (tx, _rx) = mpsc::channel(8);
        openai_stream(&Client::new(), &base_url, "token", request, tx)
            .await
            .unwrap();
        let captured = captured.await.unwrap();
        let body: serde_json::Value = serde_json::from_str(&captured.body).unwrap();
        assert_eq!(
            body["max_tokens"], 32_768,
            "gpt-4.1 max_tokens must be capped at the catalog ceiling, not 16_384"
        );
    }
    #[tokio::test]
    async fn openai_max_tokens_unknown_model_passes_configured_value() {
        let sse = "data: [DONE]\n";
        let (base_url, captured) = serve_once("200 OK", "text/event-stream", sse).await;
        let mut request = request();
        request.max_tokens = Some(50_000);
        let (tx, _rx) = mpsc::channel(8);
        openai_stream(&Client::new(), &base_url, "token", request, tx)
            .await
            .unwrap();
        let captured = captured.await.unwrap();
        let body: serde_json::Value = serde_json::from_str(&captured.body).unwrap();
        assert_eq!(
            body["max_tokens"], 50_000,
            "unknown model must pass the configured value through"
        );
    }
}
