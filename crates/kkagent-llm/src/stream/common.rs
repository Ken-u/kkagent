//! Pieces every provider adapter needs: SSE framing, UTF-8 chunk assembly,
//! endpoint building and the strict alternating-turn merge.

use serde_json::json;

use crate::types::{ChatContent, LlmRequest};

/// Parse the payload of an SSE `data:` line. Per the WHATWG SSE spec the
/// field name is followed by an optional single space; some providers emit
/// `data:{...}` without it, and that line is valid and must not be dropped.
pub(crate) fn sse_data_payload(line: &str) -> Option<&str> {
    line.strip_prefix("data:")
        .map(|rest| rest.strip_prefix(' ').unwrap_or(rest))
}

/// Append a raw byte chunk to the accumulator and return as much valid UTF-8
/// as possible. Incomplete multi-byte sequences at the tail are retained in
/// `byte_buf` so they can be completed by the next chunk — this prevents the
/// lossy replacement (`U+FFFD`) that [`String::from_utf8_lossy`] produces when
/// a network chunk boundary splits a character.
pub(crate) fn drain_utf8(byte_buf: &mut Vec<u8>, chunk: &[u8]) -> String {
    byte_buf.extend_from_slice(chunk);
    let mut out = String::new();
    loop {
        match std::str::from_utf8(byte_buf) {
            Ok(s) => {
                out.push_str(s);
                byte_buf.clear();
                return out;
            }
            Err(e) => {
                let valid_up_to = e.valid_up_to();
                // SAFETY: `from_utf8` confirmed `byte_buf[..valid_up_to]` is valid UTF-8.
                out.push_str(std::str::from_utf8(&byte_buf[..valid_up_to]).unwrap());
                match e.error_len() {
                    Some(error_len) => {
                        // Truly invalid byte(s) — replace and skip, like lossy.
                        out.push('\u{FFFD}');
                        byte_buf.drain(..valid_up_to + error_len);
                    }
                    None => {
                        // Incomplete multi-byte sequence at tail — keep for next chunk.
                        byte_buf.drain(..valid_up_to);
                        return out;
                    }
                }
            }
        }
    }
}

/// Anthropic and Gemini/Vertex require strictly alternating user/model turns.
/// Consecutive user turns naturally occur after compaction and when steer input
/// follows a tool result, so normalize them at the provider boundary while
/// preserving the provider-agnostic session history.
///
/// The merge is asymmetric like Kimi's: a tool-result-only user turn absorbs a
/// following user turn, and a text user turn absorbs another non-tool user turn.
/// A text turn never absorbs a following tool-result-only turn because that
/// result must remain adjacent to its preceding assistant tool use.
pub(crate) fn push_strict_provider_message(
    messages: &mut Vec<serde_json::Value>,
    role: &str,
    parts_key: &str,
    parts: Vec<serde_json::Value>,
    is_tool_result: impl Fn(&serde_json::Value) -> bool,
) {
    let current_is_tool_result_only = !parts.is_empty() && parts.iter().all(&is_tool_result);
    if role == "user" {
        if let Some(previous) = messages.last_mut().filter(|previous| {
            previous.get("role").and_then(serde_json::Value::as_str) == Some("user")
        }) {
            if let Some(previous_parts) = previous
                .get_mut(parts_key)
                .and_then(serde_json::Value::as_array_mut)
            {
                let previous_is_tool_result_only =
                    !previous_parts.is_empty() && previous_parts.iter().all(&is_tool_result);
                if previous_is_tool_result_only || !current_is_tool_result_only {
                    previous_parts.extend(parts);
                    return;
                }
            }
        }
    }
    messages.push(json!({"role": role, (parts_key): parts}));
}

pub(crate) fn api_endpoint(base_url: &str, resource: &str) -> String {
    let base = base_url.trim_end_matches('/');
    if base.ends_with(&format!("/{resource}")) {
        base.to_string()
    } else if base
        .rsplit('/')
        .next()
        .and_then(|segment| segment.strip_prefix('v'))
        .is_some_and(|version| !version.is_empty() && version.chars().all(|ch| ch.is_ascii_digit()))
    {
        format!("{base}/{resource}")
    } else {
        format!("{base}/v1/{resource}")
    }
}

pub(crate) fn reject_video_inputs(request: &LlmRequest, provider: &str) -> anyhow::Result<()> {
    if request.messages.iter().any(|message| {
        message
            .content
            .iter()
            .any(|content| matches!(content, ChatContent::Video { .. }))
    }) {
        anyhow::bail!("{provider} provider does not support local video uploads");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{api_endpoint, drain_utf8, push_strict_provider_message, sse_data_payload};
    use crate::stream::openai::update_openai_usage;
    use serde_json::json;

    #[test]
    fn openai_usage_parses_standard_and_deepseek_cache_fields() {
        let mut usage = crate::types::TokenUsage::default();

        // Standard OpenAI shape: cached_tokens inside prompt_tokens_details.
        update_openai_usage(
            &mut usage,
            &json!({
                "prompt_tokens": 1000,
                "completion_tokens": 200,
                "prompt_tokens_details": {"cached_tokens": 950, "cache_write_tokens": 25}
            }),
        );
        assert_eq!(usage.input_tokens, 1000);
        assert_eq!(usage.output_tokens, 200);
        assert_eq!(usage.cache_read_input_tokens, 950);
        assert_eq!(usage.cache_creation_input_tokens, 25);
        assert_eq!(usage.input_includes_cache, Some(true));

        // DeepSeek shape: flat prompt_cache_hit_tokens.
        let mut usage = crate::types::TokenUsage::default();
        update_openai_usage(
            &mut usage,
            &json!({
                "prompt_tokens": 1000,
                "completion_tokens": 200,
                "prompt_cache_hit_tokens": 950,
                "prompt_cache_miss_tokens": 50
            }),
        );
        assert_eq!(usage.cache_read_input_tokens, 950);
        assert_eq!(usage.input_includes_cache, Some(true));

        // No cache info at all → zero cache buckets, flag still set.
        let mut usage = crate::types::TokenUsage::default();
        update_openai_usage(
            &mut usage,
            &json!({"prompt_tokens": 100, "completion_tokens": 10}),
        );
        assert_eq!(usage.cache_read_input_tokens, 0);
        assert_eq!(usage.input_includes_cache, Some(true));
    }
    #[test]
    fn api_endpoint_preserves_versioned_and_complete_compatible_urls() {
        assert_eq!(
            api_endpoint("https://api.openai.com", "chat/completions"),
            "https://api.openai.com/v1/chat/completions"
        );
        assert_eq!(
            api_endpoint(
                "https://open.bigmodel.cn/api/coding/paas/v4",
                "chat/completions"
            ),
            "https://open.bigmodel.cn/api/coding/paas/v4/chat/completions"
        );
        assert_eq!(
            api_endpoint(
                "https://example.test/custom/chat/completions",
                "chat/completions"
            ),
            "https://example.test/custom/chat/completions"
        );
    }
    #[test]
    fn drain_utf8_reassembles_split_multibyte_across_chunks() {
        // "会话": 会=E4 BC 9A, 话=E8 AF 9D — split each char's bytes across chunks
        let mut buf = Vec::new();

        // chunk 1: first two bytes of "会"
        assert_eq!(drain_utf8(&mut buf, &[0xE4, 0xBC]), "");
        assert_eq!(buf, vec![0xE4, 0xBC]);

        // chunk 2: last byte of "会" + first byte of "话"
        assert_eq!(drain_utf8(&mut buf, &[0x9A, 0xE8]), "会");
        assert_eq!(buf, vec![0xE8]);

        // chunk 3: remaining bytes of "话"
        assert_eq!(drain_utf8(&mut buf, &[0xAF, 0x9D]), "话");
        assert!(buf.is_empty(), "buffer should be drained: {buf:?}");
    }
    #[test]
    fn drain_utf8_handles_pure_ascii_in_one_chunk() {
        let mut buf = Vec::new();
        assert_eq!(drain_utf8(&mut buf, b"data: hello\n"), "data: hello\n");
        assert!(buf.is_empty());
    }
    #[test]
    fn drain_utf8_replaces_truly_invalid_bytes() {
        // 0xFF is never a valid UTF-8 leading byte
        let mut buf = Vec::new();
        assert_eq!(drain_utf8(&mut buf, &[0xFF, b'a']), "\u{FFFD}a");
        assert!(buf.is_empty());
    }
    #[test]
    fn drain_utf8_handles_empty_chunk() {
        let mut buf = Vec::new();
        assert_eq!(drain_utf8(&mut buf, &[]), "");
        assert!(buf.is_empty());
    }
    #[test]
    fn sse_data_payload_accepts_spec_compliant_spacing() {
        assert_eq!(sse_data_payload("data: x"), Some("x"));
        assert_eq!(sse_data_payload("data:x"), Some("x"));
        assert_eq!(sse_data_payload("data:  two"), Some(" two"));
        assert_eq!(sse_data_payload("data:"), Some(""));
        assert_eq!(sse_data_payload("event: x"), None);
    }
    #[test]
    fn google_merges_steer_after_user_role_tool_result() {
        let mut contents = vec![json!({
            "role": "user",
            "parts": [{"functionResponse": {"name": "Read", "response": {"result": "ok"}}}],
        })];

        push_strict_provider_message(
            &mut contents,
            "user",
            "parts",
            vec![json!({"text": "steer guidance"})],
            |part| part.get("functionResponse").is_some(),
        );
        assert_eq!(contents.len(), 1);
        assert_eq!(contents[0]["parts"].as_array().unwrap().len(), 2);

        push_strict_provider_message(
            &mut contents,
            "model",
            "parts",
            vec![json!({"text": "done"})],
            |part| part.get("functionResponse").is_some(),
        );
        assert_eq!(contents.len(), 2);
    }
    #[test]
    fn anthropic_merges_steer_after_user_role_tool_result() {
        let mut messages = vec![json!({
            "role": "user",
            "content": [{"type": "tool_result", "tool_use_id": "tool-1", "content": "ok"}],
        })];

        push_strict_provider_message(
            &mut messages,
            "user",
            "content",
            vec![json!({"type": "text", "text": "steer guidance"})],
            |part| part.get("type").and_then(serde_json::Value::as_str) == Some("tool_result"),
        );
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0]["content"].as_array().unwrap().len(), 2);

        push_strict_provider_message(
            &mut messages,
            "assistant",
            "content",
            vec![json!({"type": "text", "text": "done"})],
            |part| part.get("type").and_then(serde_json::Value::as_str) == Some("tool_result"),
        );
        assert_eq!(messages.len(), 2);
    }
    #[test]
    fn strict_role_merge_does_not_move_tool_results_after_text() {
        let mut messages = vec![json!({
            "role": "user",
            "content": [{"type": "text", "text": "prompt"}],
        })];

        push_strict_provider_message(
            &mut messages,
            "user",
            "content",
            vec![json!({"type": "tool_result", "tool_use_id": "tool-1", "content": "ok"})],
            |part| part.get("type").and_then(serde_json::Value::as_str) == Some("tool_result"),
        );

        assert_eq!(messages.len(), 2);
    }
}
