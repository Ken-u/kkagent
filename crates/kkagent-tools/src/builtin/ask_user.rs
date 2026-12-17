use async_trait::async_trait;
use serde_json::{json, Value};

use crate::{Tool, ToolContext, ToolOutput};

/// Schema-only registration; AgentLoop intercepts execution to wait for the user.
pub struct AskUserQuestionTool;

#[async_trait]
impl Tool for AskUserQuestionTool {
    fn name(&self) -> &str {
        "AskUserQuestion"
    }

    fn description(&self) -> &str {
        "Ask the user a question with optional multiple-choice options. \
Use when you need a decision, preference, or clarification before continuing. \
Unavailable in auto mode."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "question": {
                    "type": "string",
                    "description": "The question to ask the user"
                },
                "options": {
                    "type": "array",
                    "description": "Optional choices. If omitted, free-text answer is expected.",
                    "items": {
                        "type": "object",
                        "properties": {
                            "id": {"type": "string"},
                            "label": {"type": "string"}
                        },
                        "required": ["id", "label"]
                    }
                },
                "allow_multiple": {
                    "type": "boolean",
                    "description": "Allow selecting multiple options (default false)"
                },
                "allow_free_text": {
                    "type": "boolean",
                    "description": "Allow a free-text answer in addition to options (default true if no options)"
                }
            },
            "required": ["question"]
        })
    }

    fn read_only(&self) -> bool {
        true
    }

    /// Repair the shapes models actually emit here.
    ///
    /// The common slip is serialising `options` as a string that runs past the
    /// array — `[{"id":…}], "question": "…"}` — so the question ends up *inside*
    /// the string and the top-level key is missing. The other is the Claude-Code
    /// `questions: [{header, question, multiSelect, options}]` envelope, also
    /// sent as a string. Both are recoverable: parse the leading JSON value,
    /// then fold the trailing `"question"` back in.
    ///
    /// Every step is a repair, never a deletion: a key is only rewritten when
    /// the replacement parses, so a call that already satisfies the schema
    /// comes back byte-identical.
    fn normalize_input(&self, mut input: Value) -> Value {
        let Some(obj) = input.as_object_mut() else {
            return input;
        };

        // `questions: "<json>"` or `questions: [...]` → top-level fields.
        let envelope = match obj.get("questions") {
            Some(Value::String(raw)) => promote_questions_envelope(raw),
            Some(Value::Array(_)) => obj
                .get("questions")
                .map(Value::to_string)
                .as_deref()
                .and_then(promote_questions_envelope),
            _ => None,
        };
        if let Some(promoted) = envelope {
            obj.remove("questions");
            for (key, value) in promoted {
                obj.entry(key).or_insert(value);
            }
        }

        // `options: "<array>, \"question\": \"…\"}"` → real array + question.
        let recovered = match obj.get("options") {
            Some(Value::String(raw)) => recover_option_string(raw),
            _ => None,
        };
        if let Some((options, question)) = recovered {
            obj.insert("options".into(), Value::Array(options));
            if let Some(question) = question {
                obj.entry("question".to_string())
                    .or_insert(Value::String(question));
            }
        }

        if let Some(multi) = obj.remove("multiSelect") {
            obj.entry("allow_multiple".to_string()).or_insert(multi);
        }

        // The schema requires `id` on every option; models routinely send a
        // label (often with a `description`) and nothing else. Synthesise one
        // from the label so the call is not rejected over a field the user
        // never sees.
        if let Some(Value::Array(options)) = obj.get_mut("options") {
            for option in options.iter_mut() {
                let Some(option_obj) = option.as_object_mut() else {
                    continue;
                };
                if option_obj
                    .get("id")
                    .and_then(Value::as_str)
                    .is_some_and(|id| !id.trim().is_empty())
                {
                    continue;
                }
                let Some(label) = option_obj.get("label").and_then(Value::as_str) else {
                    continue;
                };
                option_obj.insert("id".into(), Value::String(slug(label)));
            }
        }
        if !matches!(obj.get("question"), Some(Value::String(text)) if !text.trim().is_empty()) {
            if let Some(Value::String(header)) = obj.get("header").cloned() {
                if !header.trim().is_empty() {
                    obj.insert("question".into(), Value::String(header));
                }
            }
        }
        input
    }

    async fn execute(&self, _input: Value, _ctx: &ToolContext) -> anyhow::Result<ToolOutput> {
        // Reached only if AgentLoop failed to intercept — should not happen.
        Ok(ToolOutput::error(
            "AskUserQuestion must be handled by the agent loop",
        ))
    }
}

/// Parse the leading JSON value out of `raw`, then fold any trailing object
/// members back in.
///
/// Models serialise the whole arguments object into the `options` string, so
/// the string reads `[{"id":…}], "question": "…"}`, or the Claude-Code
/// `[{"header":…, "question": "…"}]` envelope. Returns the array plus the
/// question text when the tail carried one.
fn recover_option_string(raw: &str) -> Option<(Vec<Value>, Option<String>)> {
    let trimmed = raw.trim_start();
    if !trimmed.starts_with('[') {
        return None;
    }
    let mut stream = serde_json::Deserializer::from_str(trimmed).into_iter::<Value>();
    let options = match stream.next()?.ok()? {
        Value::Array(items) => items,
        _ => return None,
    };
    let rest = trimmed[stream.byte_offset()..].trim_start();
    let mut question = None;
    if let Some(tail) = rest.strip_prefix(',') {
        let wrapped = format!("{{{}}}", tail.trim_end_matches('}'));
        let mut tail_stream = serde_json::Deserializer::from_str(&wrapped).into_iter::<Value>();
        if let Some(Value::Object(members)) = tail_stream.next().and_then(Result::ok) {
            if let Some(Value::String(text)) = members.get("question") {
                if !text.trim().is_empty() {
                    question = Some(text.clone());
                }
            }
        }
    }
    // `questions: [{header, question, options}]` sent as a string.
    if question.is_none() {
        question = options
            .first()
            .and_then(|first| first.get("question"))
            .and_then(Value::as_str)
            .map(str::to_owned);
    }
    Some((options, question))
}

/// Unwrap the Claude-Code `questions: [{header, question, multiSelect, options}]`
/// envelope, sent either as a JSON string or as an already-decoded array.
fn promote_questions_envelope(raw: &str) -> Option<Vec<(String, Value)>> {
    let parsed: Value = serde_json::from_str(raw.trim()).ok()?;
    let first = match parsed {
        Value::Array(items) => items.into_iter().next()?,
        _ => return None,
    };
    let obj = first.as_object()?;
    let mut out = Vec::new();
    // `question` may itself have been serialised into the options string.
    if let Some(text) = obj.get("question").and_then(Value::as_str) {
        if !text.trim().is_empty() {
            out.push(("question".to_string(), Value::String(text.to_string())));
        }
    }
    if let Some(Value::Array(options)) = obj.get("options") {
        let options: Vec<Value> = options
            .iter()
            .map(|option| {
                let mut option = option.clone();
                if let Some(obj) = option.as_object_mut() {
                    // The schema wants id + label; Claude Code sends label only.
                    let label = obj.get("label").and_then(Value::as_str).map(str::to_owned);
                    if !obj.contains_key("id") {
                        if let Some(label) = &label {
                            obj.insert("id".into(), Value::String(slug(label)));
                        }
                    }
                    obj.remove("description");
                }
                option
            })
            .collect();
        out.push(("options".to_string(), Value::Array(options)));
    }
    if let Some(multi) = obj.get("multiSelect").cloned() {
        out.push(("allow_multiple".to_string(), multi));
    }
    if let Some(header) = obj.get("header").and_then(Value::as_str) {
        if !header.trim().is_empty() && !out.iter().any(|(key, _)| key == "question") {
            out.push(("question".to_string(), Value::String(header.to_string())));
        }
    }
    Some(out)
}

/// Stable option id derived from its label (`"用 worktree 隔离"` → `worktree`).
fn slug(label: &str) -> String {
    let mut out = String::new();
    let mut pending_separator = false;
    for ch in label.chars() {
        if ch.is_ascii_alphanumeric() {
            if pending_separator && !out.is_empty() {
                out.push('_');
            }
            pending_separator = false;
            out.push(ch.to_ascii_lowercase());
        } else {
            pending_separator = true;
        }
    }
    if out.is_empty() {
        // Non-ASCII labels have no slug; fall back to a positional-free hash.
        let mut hash = 0u32;
        for ch in label.chars() {
            hash = hash.wrapping_mul(31).wrapping_add(ch as u32);
        }
        out = format!("option_{:08x}", hash);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_does_not_offer_background_questions() {
        let schema = AskUserQuestionTool.parameters_schema();
        let properties = schema["properties"].as_object().unwrap();
        assert!(!properties.contains_key("background"));
    }

    fn normalize(input: Value) -> Value {
        AskUserQuestionTool.normalize_input(input)
    }

    #[test]
    fn options_string_with_trailing_question_is_recovered() {
        // Shape taken verbatim from a logged call: the whole arguments object
        // was serialised into `options`.
        let raw = "[{\"id\": \"only_baskbot\", \"label\": \"删 baskbot/\"}, {\"id\": \"keep_ref\", \"label\": \"保留参考图\"}], \"question\": \"要删哪些？\"}";
        let out = normalize(json!({ "options": raw }));
        assert_eq!(out["question"], "要删哪些？");
        assert_eq!(out["options"].as_array().unwrap().len(), 2);
        assert_eq!(out["options"][0]["id"], "only_baskbot");
    }

    #[test]
    fn claude_code_questions_envelope_is_promoted() {
        let raw = "[{\"header\": \"继续方式\", \"multiSelect\": true, \"options\": [{\"description\": \"x\", \"label\": \"用 worktree 隔离\"}, {\"label\": \"先暂停\"}], \"question\": \"接下来怎么处理？\"}]";
        let out = normalize(json!({ "questions": raw }));
        assert_eq!(out["question"], "接下来怎么处理？");
        assert_eq!(out["allow_multiple"], true);
        let options = out["options"].as_array().unwrap();
        assert_eq!(options.len(), 2);
        // Every option needs an id for the schema to accept it.
        assert_eq!(options[0]["id"], "worktree");
        assert_eq!(options[1]["id"], "option_013dd962");
        assert!(options[0].get("description").is_none());
    }

    #[test]
    fn options_missing_their_id_get_one_from_the_label() {
        let out = normalize(json!({
            "question": "选哪个？",
            "options": [
                {"description": "先小改再全跑", "label": "修 flaky 后一起提交(推荐)"},
                {"label": "只提交脚本"}
            ]
        }));
        let options = out["options"].as_array().unwrap();
        assert_eq!(options[0]["id"], "flaky");
        assert_eq!(options[1]["id"], "option_cd16d810");
    }

    #[test]
    fn a_well_formed_call_is_left_alone() {
        let input = json!({
            "question": "选哪个？",
            "options": [{"id": "a", "label": "A"}],
            "allow_multiple": false
        });
        assert_eq!(normalize(input.clone()), input);
    }

    #[test]
    fn an_unparseable_options_string_is_not_silently_dropped() {
        let out = normalize(json!({ "question": "q", "options": "not json at all" }));
        assert_eq!(out["options"], "not json at all");
    }

    #[test]
    fn options_as_a_proper_array_still_picks_up_a_stray_multi_select() {
        let out = normalize(json!({
            "question": "q",
            "options": [{"id": "a", "label": "A"}],
            "multiSelect": true
        }));
        assert_eq!(out["allow_multiple"], true);
    }
}
