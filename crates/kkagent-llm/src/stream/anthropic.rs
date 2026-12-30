//! Anthropic Messages API (`/v1/messages`) streaming adapter.

use reqwest::Client;
use serde_json::json;
use tokio::sync::mpsc;

use crate::first_token_gate::FirstTokenGate;
use crate::stream::common::{
    api_endpoint, drain_utf8, push_strict_provider_message, reject_video_inputs, sse_data_payload,
};
use crate::types::{
    merge_message_level_tools, ChatContent, LlmRequest, StreamEvent, ThinkingParams, TokenUsage,
};

const ANTHROPIC_FALLBACK_MAX_TOKENS: u32 = 128_000;

/// Resolve max_tokens for Anthropic with per-model ceiling.
fn resolve_anthropic_max_tokens(model: &str, override_: Option<u32>) -> Option<u32> {
    let ceiling = anthropic_model_ceiling(model).unwrap_or(ANTHROPIC_FALLBACK_MAX_TOKENS);
    Some(override_.map(|o| o.min(ceiling)).unwrap_or(ceiling))
}

/// Heuristic ceiling based on Anthropic model family/version.
fn anthropic_model_ceiling(model: &str) -> Option<u32> {
    let lower = model.to_ascii_lowercase();
    // Claude 4 series supports 64k+ outputs; treat as 128k for newer endpoints.
    if lower.contains("claude-opus-4")
        || lower.contains("claude-sonnet-4")
        || lower.contains("claude-haiku-4")
    {
        return Some(128_000);
    }
    // Claude 3.x series is generally limited to 8k output.
    if lower.contains("claude-3") {
        return Some(8_192);
    }
    // Older/unrecognized Anthropic models: rely on fallback.
    None
}

/// Anthropic prompt caching: annotate prefix breakpoints with
/// `cache_control` so agent turns reuse the stable prefix (system + tools)
/// and the growing conversation tail. Cache reads bill at ~10% of the base
/// input price, which typically cuts input cost by 80-90% for long
/// multi-step sessions. Anthropic allows at most 4 breakpoints per request;
/// we use exactly: system (1), last tool definition (1), and the last
/// content block of the final two messages (2). Marking the second-to-last
/// message keeps a fallback checkpoint that still hits when the final
/// message differs between retries.
fn apply_anthropic_cache_breakpoints(body: &mut serde_json::Value) {
    let mark = || json!({"type": "ephemeral"});
    // System: string form -> single cached text block (already-block form ->
    // mark the last block).
    if let Some(system) = body.get_mut("system") {
        if let Some(text) = system.as_str().map(str::to_string) {
            *system = json!([{
                "type": "text",
                "text": text,
                "cache_control": mark(),
            }]);
        } else if let Some(blocks) = system.as_array_mut() {
            if let Some(last) = blocks.last_mut() {
                last["cache_control"] = mark();
            }
        }
    }
    // Tools: cache the whole tool list by marking its final definition.
    if let Some(tools) = body.get_mut("tools").and_then(|t| t.as_array_mut()) {
        if let Some(last) = tools.last_mut() {
            last["cache_control"] = mark();
        }
    }
    // Messages: cache the conversation prefix by marking the last content
    // block of the final two messages.
    if let Some(messages) = body.get_mut("messages").and_then(|m| m.as_array_mut()) {
        let start = messages.len().saturating_sub(2);
        for message in &mut messages[start..] {
            if let Some(content) = message.get_mut("content").and_then(|c| c.as_array_mut()) {
                if let Some(block) = content.last_mut() {
                    block["cache_control"] = mark();
                }
            }
        }
    }
}

/// Add the thinking fields of an Anthropic request.
///
/// Adaptive mode lets the model decide how much to think and is steered only by
/// `output_config.effort`: it carries no `thinking.type = "enabled"` and no
/// `budget_tokens`, which newer Claude models reject. Anthropic's effort names
/// are `low` / `medium` / `high` / `xhigh` / `max`; of the two OpenAI-style
/// levels below them, `minimal` is the lowest Anthropic level (`low`) and
/// `none` means no thinking at all, so the request carries no `thinking` block.
/// The budget mode is the original `enabled` + `budget_tokens`.
fn apply_anthropic_thinking(body: &mut serde_json::Value, thinking: &ThinkingParams) {
    if !thinking.adaptive {
        body["thinking"] = json!({
            "type": "enabled",
            "budget_tokens": thinking.budget_tokens,
        });
        return;
    }
    let effort = thinking
        .effort
        .as_deref()
        .map(|effort| effort.trim().to_ascii_lowercase())
        .filter(|effort| !effort.is_empty());
    match effort.as_deref() {
        Some("none") => {}
        Some(effort) => {
            body["thinking"] = json!({"type": "adaptive"});
            let effort = if effort == "minimal" { "low" } else { effort };
            body["output_config"] = json!({"effort": effort});
        }
        None => body["thinking"] = json!({"type": "adaptive"}),
    }
}

/// What one session message becomes on the Anthropic wire.
struct AnthropicBlocks {
    /// Blocks for the message itself.
    blocks: Vec<serde_json::Value>,
    /// Images lifted out of tool results, for the gateway workaround
    /// (`LlmRequest::tool_result_images_as_user_message`).
    detached_images: Vec<serde_json::Value>,
}

/// Serialize one message's content for the Anthropic Messages API.
///
/// Image blocks that a tool returned follow its `tool_result` in the session
/// history (`agent_loop` appends them right after the result). Anthropic only
/// reads images nested inside `tool_result.content`: a sibling `image` block of
/// a `tool_result` is ignored, and with several parallel results the siblings
/// would also interleave with the results, breaking the rule that
/// `tool_result` blocks come first. Fold every image that directly follows a
/// result into that result's own content array. Results without images keep the
/// plain string form, so their wire bytes — and the prompt-cache prefix — stay
/// exactly as they were.
///
/// With `images_as_user_message` the tool-returned images are instead reported
/// in [`AnthropicBlocks::detached_images`], to be sent as a user message of
/// their own — see `LlmRequest::tool_result_images_as_user_message`.
fn anthropic_content_blocks(
    content: &[ChatContent],
    images_as_user_message: bool,
) -> AnthropicBlocks {
    fn image_block(media_type: &str, data: &str) -> serde_json::Value {
        json!({
            "type": "image",
            "source": {"type": "base64", "media_type": media_type, "data": data}
        })
    }

    let mut blocks: Vec<serde_json::Value> = Vec::with_capacity(content.len());
    let mut detached_images: Vec<serde_json::Value> = Vec::new();
    let mut index = 0;
    while index < content.len() {
        let block = match &content[index] {
            ChatContent::Text { text } => json!({"type": "text", "text": text}),
            ChatContent::Image { media_type, data } => image_block(media_type, data),
            ChatContent::Video { .. } => unreachable!("video inputs rejected above"),
            ChatContent::ToolUse { id, name, input } => {
                json!({"type": "tool_use", "id": id, "name": name, "input": input})
            }
            ChatContent::ToolResult {
                tool_use_id,
                content: text,
                is_error,
            } => {
                let images: Vec<serde_json::Value> = content[index + 1..]
                    .iter()
                    .take_while(|part| matches!(part, ChatContent::Image { .. }))
                    .map(|part| match part {
                        ChatContent::Image { media_type, data } => image_block(media_type, data),
                        _ => unreachable!("take_while keeps only images"),
                    })
                    .collect();
                index += images.len();
                if images.is_empty() {
                    json!({
                        "type": "tool_result",
                        "tool_use_id": tool_use_id,
                        "content": text,
                        "is_error": is_error,
                    })
                } else if images_as_user_message {
                    detached_images.extend(images);
                    json!({
                        "type": "tool_result",
                        "tool_use_id": tool_use_id,
                        "content": text,
                        "is_error": is_error,
                    })
                } else {
                    let mut nested: Vec<serde_json::Value> = Vec::with_capacity(images.len() + 1);
                    if !text.is_empty() {
                        nested.push(json!({"type": "text", "text": text}));
                    }
                    nested.extend(images);
                    json!({
                        "type": "tool_result",
                        "tool_use_id": tool_use_id,
                        "content": nested,
                        "is_error": is_error,
                    })
                }
            }
            ChatContent::Thinking { thinking } => json!({"type": "thinking", "thinking": thinking}),
        };
        blocks.push(block);
        index += 1;
    }
    AnthropicBlocks {
        blocks,
        detached_images,
    }
}

pub async fn anthropic_stream(
    client: &Client,
    base_url: &str,
    api_key: &str,
    request: LlmRequest,
    event_tx: mpsc::Sender<StreamEvent>,
) -> anyhow::Result<()> {
    let url = api_endpoint(base_url, "messages");
    reject_video_inputs(&request, "Anthropic")?;

    let mut messages = Vec::new();
    for message in &request.messages {
        if message.is_schema_only() {
            continue;
        }
        let AnthropicBlocks {
            blocks: content,
            detached_images,
        } = anthropic_content_blocks(&message.content, request.tool_result_images_as_user_message);
        push_strict_provider_message(&mut messages, &message.role, "content", content, |part| {
            part.get("type").and_then(serde_json::Value::as_str) == Some("tool_result")
        });
        if !detached_images.is_empty() {
            // Pushed on its own, bypassing the merge: these images have to stay
            // out of the tool-result turn, which is the whole point of the
            // workaround the caller asked for.
            messages.push(json!({"role": "user", "content": detached_images}));
        }
    }

    let tools: Vec<serde_json::Value> = merge_message_level_tools(&request)
        .iter()
        .map(|t| {
            json!({
                "name": &t.name,
                "description": &t.description,
                "input_schema": &t.input_schema,
            })
        })
        .collect();

    let mut body = json!({
        "model": &request.model,
        "messages": messages,
        "stream": true,
    });
    if let Some(max_tokens) = resolve_anthropic_max_tokens(&request.model, request.max_tokens) {
        body["max_tokens"] = json!(max_tokens);
    }

    if let Some(system) = &request.system {
        body["system"] = json!(system);
    }

    if !tools.is_empty() {
        body["tools"] = json!(tools);
    }
    if let Some(thinking) = &request.thinking {
        apply_anthropic_thinking(&mut body, thinking);
    }

    apply_anthropic_cache_breakpoints(&mut body);

    tracing::debug!("LLM request URL: {}", url);
    tracing::debug!(
        "LLM request model: {}, tools: {}, thinking: {}",
        request.model,
        request.tools.len(),
        request.thinking.is_some()
    );

    let resp = client
        .post(&url)
        .header("x-api-key", api_key)
        .header("anthropic-version", "2023-06-01")
        .header("content-type", "application/json")
        .header("accept", "text/event-stream")
        .body(body.to_string())
        .send()
        .await
        .map_err(crate::http_error::reqwest_error)?;

    tracing::debug!("LLM response status: {}", resp.status());

    if !resp.status().is_success() {
        let status = resp.status();
        tracing::error!("LLM error: HTTP {}", status);
        return Err(crate::response_error(resp).await);
    }

    let mut stream = resp.bytes_stream();
    let mut buffer = String::new();
    let mut byte_buf: Vec<u8> = Vec::new();
    let mut chunk_count = 0u64;
    let mut tool_blocks = std::collections::HashMap::<u64, String>::new();
    let mut usage = TokenUsage::default();
    let mut stop_reason = None;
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
        chunk_count += 1;
        if chunk_count <= 3 {
            tracing::debug!("SSE chunk #{}: {} bytes", chunk_count, chunk.len());
        }
        buffer.push_str(&drain_utf8(&mut byte_buf, &chunk));

        while let Some(pos) = buffer.find('\n') {
            let line = buffer[..pos].to_string();
            buffer = buffer[pos + 1..].to_string();

            let line = line.trim();
            if line.is_empty() || line.starts_with(':') {
                continue;
            }
            if let Some(data) = sse_data_payload(line) {
                if data == "[DONE]" {
                    if completed {
                        return Ok(());
                    }
                    anyhow::bail!("Anthropic stream ended before message_stop");
                }
                let event = serde_json::from_str::<serde_json::Value>(data)
                    .map_err(|error| anyhow::anyhow!("invalid Anthropic SSE JSON: {error}"))?;
                if event.get("type").and_then(|value| value.as_str()) == Some("error") {
                    let message = event
                        .get("error")
                        .and_then(|error| error.get("message"))
                        .and_then(|message| message.as_str())
                        .unwrap_or("unknown Anthropic stream error");
                    anyhow::bail!("Anthropic stream error: {message}");
                }
                // Spec: content_block_start / content_block_delta count as first content.
                if matches!(
                    event.get("type").and_then(|value| value.as_str()),
                    Some("content_block_start") | Some("content_block_delta")
                ) {
                    first_token.mark_content();
                }
                if let Some(evt) =
                    parse_sse_event(&event, &mut tool_blocks, &mut usage, &mut stop_reason)
                {
                    completed |= matches!(evt, StreamEvent::MessageEnd { .. });
                    if event_tx.send(evt).await.is_err() {
                        return Ok(());
                    }
                }
            }
        }
    }

    if completed {
        Ok(())
    } else {
        anyhow::bail!("Anthropic stream connection closed before message_stop")
    }
}

fn parse_sse_event(
    event: &serde_json::Value,
    tool_blocks: &mut std::collections::HashMap<u64, String>,
    usage: &mut TokenUsage,
    stop_reason: &mut Option<String>,
) -> Option<StreamEvent> {
    let event_type = event.get("type")?.as_str()?;
    match event_type {
        "content_block_start" => {
            let block = event.get("content_block")?;
            let block_type = block.get("type")?.as_str()?;
            match block_type {
                "tool_use" => {
                    let id = block.get("id")?.as_str()?.to_string();
                    let name = block.get("name")?.as_str()?.to_string();
                    let index = event
                        .get("index")
                        .and_then(|value| value.as_u64())
                        .unwrap_or(0);
                    tool_blocks.insert(index, id.clone());
                    Some(StreamEvent::ToolUseStart { id, name })
                }
                _ => None,
            }
        }
        "content_block_delta" => {
            let delta = event.get("delta")?;
            let delta_type = delta.get("type")?.as_str()?;
            match delta_type {
                "text_delta" => {
                    let text = delta.get("text")?.as_str()?.to_string();
                    Some(StreamEvent::TextDelta(text))
                }
                "thinking_delta" => {
                    let text = delta.get("thinking")?.as_str()?.to_string();
                    Some(StreamEvent::ThinkingDelta(text))
                }
                "input_json_delta" => {
                    let delta = delta.get("partial_json")?.as_str()?.to_string();
                    let index = event
                        .get("index")
                        .and_then(|value| value.as_u64())
                        .unwrap_or(0);
                    let id = tool_blocks.get(&index)?.clone();
                    Some(StreamEvent::ToolUseInputDelta { id, delta })
                }
                _ => None,
            }
        }
        "content_block_stop" => {
            let index = event
                .get("index")
                .and_then(|value| value.as_u64())
                .unwrap_or(0);
            tool_blocks
                .remove(&index)
                .map(|id| StreamEvent::ToolUseEnd { id })
        }
        "message_delta" => {
            if let Some(reason) = event
                .get("delta")
                .and_then(|delta| delta.get("stop_reason"))
                .and_then(|reason| reason.as_str())
            {
                *stop_reason = Some(reason.to_string());
            }
            if let Some(value) = event.get("usage") {
                usage.input_tokens = value
                    .get("input_tokens")
                    .and_then(|value| value.as_u64())
                    .unwrap_or(usage.input_tokens);
                usage.output_tokens = value
                    .get("output_tokens")
                    .and_then(|value| value.as_u64())
                    .unwrap_or(usage.output_tokens);
                usage.cache_creation_input_tokens = value
                    .get("cache_creation_input_tokens")
                    .and_then(|value| value.as_u64())
                    .unwrap_or(usage.cache_creation_input_tokens);
                usage.cache_read_input_tokens = value
                    .get("cache_read_input_tokens")
                    .and_then(|value| value.as_u64())
                    .unwrap_or(usage.cache_read_input_tokens);
            }
            None
        }
        "message_stop" => Some(StreamEvent::MessageEnd {
            usage: usage.clone(),
            stop_reason: stop_reason.clone(),
        }),
        "message_start" => {
            let value = event.get("message")?.get("usage")?;
            usage.input_tokens = value
                .get("input_tokens")
                .and_then(|value| value.as_u64())
                .unwrap_or(usage.input_tokens);
            usage.cache_creation_input_tokens = value
                .get("cache_creation_input_tokens")
                .and_then(|value| value.as_u64())
                .unwrap_or(usage.cache_creation_input_tokens);
            usage.cache_read_input_tokens = value
                .get("cache_read_input_tokens")
                .and_then(|value| value.as_u64())
                .unwrap_or(usage.cache_read_input_tokens);
            // Anthropic: input_tokens excludes both cache buckets.
            usage.input_includes_cache = Some(false);
            None
        }
        "error" => None,
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::{anthropic_content_blocks, anthropic_stream, apply_anthropic_thinking};
    use crate::stream::testkit::{request, serve_headers_then_stall, serve_once};
    use crate::types::{ChatContent, ChatMessage, StreamEvent, ThinkingParams};
    use reqwest::Client;
    use serde_json::json;
    use tokio::sync::mpsc;

    #[tokio::test]
    async fn anthropic_first_token_timeout_when_body_stalls() {
        let base_url = serve_headers_then_stall("").await;
        let (tx, _rx) = mpsc::channel(8);
        let mut request = request();
        request.first_token_timeout = Some(std::time::Duration::from_millis(80));
        let error = anthropic_stream(&Client::new(), &base_url, "secret", request, tx)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("first token timeout"));
    }
    #[tokio::test]
    async fn anthropic_first_token_timeout_ignores_ping_events() {
        // Anthropic sends "ping" events as keep-alive; they must not reset the deadline.
        let base_url = serve_headers_then_stall("event: ping\ndata: {}\n\n").await;
        let (tx, _rx) = mpsc::channel(8);
        let mut request = request();
        request.first_token_timeout = Some(std::time::Duration::from_millis(80));
        let error = anthropic_stream(&Client::new(), &base_url, "secret", request, tx)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("first token timeout"));
    }
    #[tokio::test]
    async fn anthropic_first_token_arrives_before_timeout() {
        let sse = concat!(
            "event: message_start\ndata: {\"type\":\"message_start\"}\n\n",
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hello\"}}\n\n",
            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"
        );
        let (base_url, _captured) = serve_once("200 OK", "text/event-stream", sse).await;
        let (tx, mut rx) = mpsc::channel(8);
        let mut request = request();
        request.first_token_timeout = Some(std::time::Duration::from_secs(5));
        anthropic_stream(&Client::new(), &base_url, "secret", request, tx)
            .await
            .unwrap();
        assert!(matches!(rx.recv().await, Some(StreamEvent::TextDelta(text)) if text == "hello"));
    }
    #[test]
    fn anthropic_folds_tool_result_images_into_the_result_content() {
        let blocks = anthropic_content_blocks(
            &[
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
            false,
        )
        .blocks;

        assert_eq!(
            blocks.len(),
            1,
            "the image is nested, not a sibling: {blocks:?}"
        );
        let result = &blocks[0];
        assert_eq!(result["type"], "tool_result");
        assert_eq!(result["tool_use_id"], "call-image");
        let nested = result["content"].as_array().expect("content array");
        assert_eq!(nested.len(), 2);
        assert_eq!(
            nested[0],
            json!({"type": "text", "text": "Image attached."})
        );
        assert_eq!(
            nested[1],
            json!({
                "type": "image",
                "source": {"type": "base64", "media_type": "image/jpeg", "data": "AQID"}
            })
        );
    }
    #[test]
    fn anthropic_folds_every_image_of_parallel_tool_results_without_interleaving() {
        let blocks = anthropic_content_blocks(
            &[
                ChatContent::ToolResult {
                    tool_use_id: "call-1".into(),
                    content: "first".into(),
                    is_error: false,
                },
                ChatContent::Image {
                    media_type: "image/jpeg".into(),
                    data: "AQID".into(),
                },
                ChatContent::ToolResult {
                    tool_use_id: "call-2".into(),
                    content: "second".into(),
                    is_error: true,
                },
                ChatContent::Image {
                    media_type: "image/png".into(),
                    data: "BAUG".into(),
                },
            ],
            false,
        )
        .blocks;

        // Every block is a tool_result, and each one owns its own image.
        let kinds: Vec<&str> = blocks
            .iter()
            .map(|block| block["type"].as_str().unwrap_or_default())
            .collect();
        assert_eq!(kinds, vec!["tool_result", "tool_result"], "{blocks:?}");
        assert_eq!(blocks[0]["content"][1]["source"]["data"], "AQID");
        assert_eq!(blocks[1]["content"][1]["source"]["data"], "BAUG");
        assert_eq!(blocks[1]["is_error"], true);
    }
    #[test]
    fn anthropic_keeps_image_only_tool_results_as_an_image_array() {
        let blocks = anthropic_content_blocks(
            &[
                ChatContent::ToolResult {
                    tool_use_id: "call-1".into(),
                    content: String::new(),
                    is_error: false,
                },
                ChatContent::Image {
                    media_type: "image/jpeg".into(),
                    data: "AQID".into(),
                },
            ],
            false,
        )
        .blocks;

        // No empty text block: the array holds only the image.
        let nested = blocks[0]["content"].as_array().expect("content array");
        assert_eq!(nested.len(), 1);
        assert_eq!(nested[0]["type"], "image");
    }
    #[test]
    fn anthropic_keeps_image_less_tool_result_as_a_plain_string() {
        let blocks = anthropic_content_blocks(
            &[ChatContent::ToolResult {
                tool_use_id: "call-1".into(),
                content: "ok".into(),
                is_error: false,
            }],
            false,
        )
        .blocks;

        // Byte-stable with what earlier versions sent, so prompt caches hit.
        assert_eq!(
            blocks[0],
            json!({
                "type": "tool_result",
                "tool_use_id": "call-1",
                "content": "ok",
                "is_error": false,
            })
        );
    }
    #[test]
    fn anthropic_keeps_user_images_as_top_level_blocks() {
        let blocks = anthropic_content_blocks(
            &[
                ChatContent::Text {
                    text: "look".into(),
                },
                ChatContent::Image {
                    media_type: "image/jpeg".into(),
                    data: "AQID".into(),
                },
            ],
            false,
        )
        .blocks;

        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0], json!({"type": "text", "text": "look"}));
        assert_eq!(blocks[1]["type"], "image");
        assert_eq!(blocks[1]["source"]["data"], "AQID");
    }

    #[test]
    fn anthropic_detaches_tool_result_images_when_the_gateway_needs_it() {
        let parts = [
            ChatContent::ToolResult {
                tool_use_id: "call-1".into(),
                content: "Image attached.".into(),
                is_error: false,
            },
            ChatContent::Image {
                media_type: "image/jpeg".into(),
                data: "AQID".into(),
            },
        ];

        let detached = anthropic_content_blocks(&parts, true);
        // The result itself stays a plain string ...
        assert_eq!(
            detached.blocks,
            vec![json!({
                "type": "tool_result",
                "tool_use_id": "call-1",
                "content": "Image attached.",
                "is_error": false,
            })]
        );
        // ... and the image is reported separately for a user message of its own.
        assert_eq!(detached.detached_images.len(), 1);
        assert_eq!(detached.detached_images[0]["type"], "image");
        assert_eq!(detached.detached_images[0]["source"]["data"], "AQID");

        // Off, the same input nests them (the documented shape).
        let nested = anthropic_content_blocks(&parts, false);
        assert!(nested.detached_images.is_empty());
        assert_eq!(nested.blocks.len(), 1);
        assert!(nested.blocks[0]["content"].is_array());
    }

    #[test]
    fn anthropic_detaches_nothing_from_messages_without_tool_images() {
        // A plain user turn keeps its images where they are in either mode.
        let parts = [
            ChatContent::Text {
                text: "look".into(),
            },
            ChatContent::Image {
                media_type: "image/jpeg".into(),
                data: "AQID".into(),
            },
        ];
        let detached = anthropic_content_blocks(&parts, true);
        assert!(detached.detached_images.is_empty());
        assert_eq!(detached.blocks.len(), 2);
    }
    #[tokio::test]
    async fn anthropic_rejects_http_error_and_preserves_unicode() {
        let (base_url, captured) =
            serve_once("429 Too Many Requests", "application/json", "中文限流").await;
        let (tx, _rx) = mpsc::channel(8);
        let error = anthropic_stream(&Client::new(), &base_url, "secret", request(), tx)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("429"));
        assert!(error.to_string().contains("中文限流"));
        let captured = captured.await.unwrap();
        assert!(captured.head.starts_with("POST /v1/messages HTTP/1.1"));
        assert!(captured
            .head
            .to_ascii_lowercase()
            .contains("x-api-key: secret"));
    }
    #[test]
    fn anthropic_cache_breakpoints_mark_prefix_and_tail_within_four_limit() {
        let mut body = json!({
            "system": "be helpful",
            "tools": [
                {"name": "Read", "description": "read a file"},
                {"name": "Bash", "description": "run a command"}
            ],
            "messages": [
                {"role": "user", "content": [{"type": "text", "text": "m1"}]},
                {"role": "assistant", "content": [{"type": "text", "text": "m2"}]},
                {"role": "user", "content": [{"type": "text", "text": "m3"}]},
                {"role": "assistant", "content": [{"type": "text", "text": "m4"}]}
            ]
        });
        super::apply_anthropic_cache_breakpoints(&mut body);

        // System converted to a cached text block.
        assert_eq!(body["system"][0]["text"], "be helpful");
        assert_eq!(body["system"][0]["cache_control"]["type"], "ephemeral");

        // Last tool definition carries the breakpoint for the whole list.
        assert!(
            body["tools"][0].get("cache_control").is_none(),
            "only the final tool is marked"
        );
        assert_eq!(body["tools"][1]["cache_control"]["type"], "ephemeral");

        // Only the last two messages are marked, each on its final block.
        assert!(body["messages"][0]["content"][0]
            .get("cache_control")
            .is_none());
        assert!(body["messages"][1]["content"][0]
            .get("cache_control")
            .is_none());
        assert_eq!(
            body["messages"][2]["content"][0]["cache_control"]["type"],
            "ephemeral"
        );
        assert_eq!(
            body["messages"][3]["content"][0]["cache_control"]["type"],
            "ephemeral"
        );

        // Total breakpoints stay within Anthropic's limit of 4.
        let marks = serde_json::to_string(&body)
            .unwrap()
            .matches("ephemeral")
            .count();
        assert_eq!(marks, 4, "system(1) + tools(1) + last two messages(2)");
    }
    #[test]
    fn anthropic_cache_breakpoints_cope_with_single_message_and_no_tools() {
        let mut body = json!({
            "messages": [
                {"role": "user", "content": [{"type": "text", "text": "only"}]}
            ]
        });
        super::apply_anthropic_cache_breakpoints(&mut body);
        // No system/tools keys: only the final message gets marked, no panic.
        assert!(body.get("system").is_none());
        assert!(body.get("tools").is_none());
        assert_eq!(
            body["messages"][0]["content"][0]["cache_control"]["type"],
            "ephemeral"
        );
    }
    fn thinking_body(thinking: ThinkingParams) -> serde_json::Value {
        let mut body = json!({"model": "claude", "messages": [], "stream": true});
        apply_anthropic_thinking(&mut body, &thinking);
        body
    }
    #[test]
    fn adaptive_thinking_sends_no_budget_fields() {
        let body = thinking_body(ThinkingParams {
            budget_tokens: 10_000,
            adaptive: true,
            effort: Some("xhigh".into()),
        });
        assert_eq!(body["thinking"], json!({"type": "adaptive"}));
        assert_eq!(body["output_config"], json!({"effort": "xhigh"}));
        assert!(!body.to_string().contains("budget_tokens"), "{body}");
        assert!(!body.to_string().contains("enabled"), "{body}");
    }
    #[test]
    fn adaptive_thinking_without_an_effort_leaves_it_to_the_model() {
        let body = thinking_body(ThinkingParams {
            budget_tokens: 10_000,
            adaptive: true,
            effort: None,
        });
        assert_eq!(body["thinking"], json!({"type": "adaptive"}));
        assert!(body.get("output_config").is_none());
    }
    #[test]
    fn adaptive_effort_is_translated_to_the_anthropic_vocabulary() {
        let effort = |effort: &str| {
            thinking_body(ThinkingParams {
                budget_tokens: 10_000,
                adaptive: true,
                effort: Some(effort.into()),
            })
        };
        assert_eq!(effort("minimal")["output_config"]["effort"], "low");
        assert_eq!(effort(" HIGH ")["output_config"]["effort"], "high");
        assert_eq!(effort("max")["output_config"]["effort"], "max");
        // A blank effort is no effort.
        let blank = effort("  ");
        assert_eq!(blank["thinking"], json!({"type": "adaptive"}));
        assert!(blank.get("output_config").is_none());
    }
    #[test]
    fn adaptive_effort_none_means_no_thinking() {
        let body = thinking_body(ThinkingParams {
            budget_tokens: 10_000,
            adaptive: true,
            effort: Some("none".into()),
        });
        assert!(body.get("thinking").is_none(), "{body}");
        assert!(body.get("output_config").is_none(), "{body}");
    }
    #[test]
    fn budget_thinking_is_unchanged() {
        let body = thinking_body(ThinkingParams {
            budget_tokens: 4096,
            adaptive: false,
            effort: Some("high".into()),
        });
        assert_eq!(
            body["thinking"],
            json!({"type": "enabled", "budget_tokens": 4096})
        );
        assert!(body.get("output_config").is_none());
    }
    #[tokio::test]
    async fn anthropic_streams_text_tool_and_usage() {
        let sse = concat!(
            "data: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n",
            "data: {\"type\":\"content_block_start\",\"content_block\":{\"type\":\"tool_use\",\"id\":\"call-1\",\"name\":\"Read\"}}\n",
            "data: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{}\"}}\n",
            "data: {\"type\":\"content_block_stop\"}\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"input_tokens\":4,\"output_tokens\":2}}\n",
            "data: {\"type\":\"message_stop\"}\n"
        );
        let (base_url, captured) = serve_once("200 OK", "text/event-stream", sse).await;
        let (tx, mut rx) = mpsc::channel(16);
        let mut request = request();
        request.thinking = Some(ThinkingParams {
            budget_tokens: 10_000,
            adaptive: true,
            effort: Some("high".into()),
        });
        anthropic_stream(&Client::new(), &base_url, "secret", request, tx)
            .await
            .unwrap();
        let mut events = Vec::new();
        while let Some(event) = rx.recv().await {
            events.push(event);
        }
        assert!(matches!(&events[0], StreamEvent::TextDelta(text) if text == "hi"));
        assert!(events.iter().any(|event| matches!(event, StreamEvent::ToolUseStart { id, name } if id == "call-1" && name == "Read")));
        assert!(events.iter().any(|event| matches!(event, StreamEvent::MessageEnd { usage, stop_reason } if usage.input_tokens == 4 && usage.output_tokens == 2 && stop_reason.as_deref() == Some("tool_use"))));
        let captured = captured.await.unwrap();
        let body: serde_json::Value = serde_json::from_str(&captured.body).unwrap();
        // System becomes a cached text block via cache_control breakpoints.
        assert_eq!(body["system"][0]["text"], "be helpful");
        assert_eq!(body["system"][0]["cache_control"]["type"], "ephemeral");
        assert_eq!(body["messages"][0]["content"][0]["text"], "hello");
        assert_eq!(body["thinking"]["type"], "adaptive");
        assert_eq!(body["output_config"]["effort"], "high");
        assert!(body["thinking"].get("budget_tokens").is_none());
    }
    #[tokio::test]
    async fn anthropic_tool_result_image_placement_follows_the_gateway_switch() {
        let sse = "data: {\"type\":\"message_stop\"}\n";
        let tool_turn = || {
            vec![
                ChatMessage {
                    role: "user".into(),
                    content: vec![ChatContent::Text {
                        text: "read the screenshot".into(),
                    }],
                    tools: None,
                },
                ChatMessage {
                    role: "assistant".into(),
                    content: vec![ChatContent::ToolUse {
                        id: "call-1".into(),
                        name: "ReadMediaFile".into(),
                        input: json!({"path": "shot.png"}),
                    }],
                    tools: None,
                },
                ChatMessage {
                    role: "user".into(),
                    content: vec![
                        ChatContent::ToolResult {
                            tool_use_id: "call-1".into(),
                            content: "Image attached.".into(),
                            is_error: false,
                        },
                        ChatContent::Image {
                            media_type: "image/jpeg".into(),
                            data: "AQID".into(),
                        },
                    ],
                    tools: None,
                },
            ]
        };

        // Default: the image is nested inside the tool_result that produced it.
        let (base_url, captured) = serve_once("200 OK", "text/event-stream", sse).await;
        let mut nested_request = request();
        nested_request.messages = tool_turn();
        let (tx, _rx) = mpsc::channel(8);
        anthropic_stream(&Client::new(), &base_url, "secret", nested_request, tx)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_str(&captured.await.unwrap().body).unwrap();
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 3, "{messages:?}");
        assert_eq!(messages[2]["content"].as_array().unwrap().len(), 1);
        assert_eq!(messages[2]["content"][0]["type"], "tool_result");
        assert_eq!(messages[2]["content"][0]["content"][1]["type"], "image");

        // Switched on: the image becomes a user message of its own, after the
        // tool result, and is no longer inside it.
        let (base_url, captured) = serve_once("200 OK", "text/event-stream", sse).await;
        let mut gateway_request = request();
        gateway_request.messages = tool_turn();
        gateway_request.tool_result_images_as_user_message = true;
        let (tx, _rx) = mpsc::channel(8);
        anthropic_stream(&Client::new(), &base_url, "secret", gateway_request, tx)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_str(&captured.await.unwrap().body).unwrap();
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 4, "{messages:?}");
        assert_eq!(messages[2]["content"][0]["type"], "tool_result");
        assert_eq!(messages[2]["content"][0]["content"], "Image attached.");
        assert_eq!(messages[3]["role"], "user");
        assert_eq!(messages[3]["content"][0]["type"], "image");
        assert_eq!(messages[3]["content"][0]["source"]["data"], "AQID");
    }

    #[tokio::test]
    async fn anthropic_rejects_truncated_streams() {
        let sse = "data: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"partial\"}}\n";
        let (base_url, _captured) = serve_once("200 OK", "text/event-stream", sse).await;
        let (tx, _rx) = mpsc::channel(8);
        let error = anthropic_stream(&Client::new(), &base_url, "token", request(), tx)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("connection closed"));
    }
}
