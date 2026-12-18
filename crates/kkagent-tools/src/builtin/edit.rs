use crate::path_policy::{detect_crlf, is_sensitive_path, restore_line_endings};
use crate::{Tool, ToolContext, ToolOutput};
use async_trait::async_trait;
use serde_json::{json, Value};

pub struct EditTool;

#[async_trait]
impl Tool for EditTool {
    fn name(&self) -> &str {
        "Edit"
    }
    fn description(&self) -> &str {
        "Replace exact string occurrences in a file. old_string must be unique unless replace_all is true. \
Preserves original CRLF/LF line endings."
    }
    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Path to the text file to edit. Relative paths resolve against the working directory; a path outside the working directory must be absolute."
                },
                "old_string": {"type": "string", "description": "Exact text to replace"},
                "new_string": {"type": "string", "description": "Replacement text"},
                "replace_all": {"type": "boolean", "description": "Replace all occurrences (default: false)"}
            },
            "required": ["path", "old_string", "new_string"]
        })
    }

    async fn execute(&self, input: Value, ctx: &ToolContext) -> anyhow::Result<ToolOutput> {
        let path_str = input
            .get("path")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow::anyhow!("Missing 'path'"))?;
        let old_string = input
            .get("old_string")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow::anyhow!("Missing 'old_string'"))?;
        let new_string = input
            .get("new_string")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow::anyhow!("Missing 'new_string'"))?;
        let replace_all = input
            .get("replace_all")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        let expanded = crate::path_policy::expand_tilde(path_str);
        let path = if expanded.is_absolute() {
            expanded
        } else {
            ctx.working_dir.join(expanded)
        };

        // S1-4: workspace directory constraint
        if let Err(reason) = ctx.check_path_guard(&path) {
            return Ok(ToolOutput::error(reason));
        }
        // S2-6: sensitive path check can be disabled via config
        if ctx.sensitive_check_enabled() && is_sensitive_path(&path) {
            return Ok(ToolOutput::error(format!(
                "Refusing to edit sensitive file `{}`.",
                path_str
            )));
        }

        let raw = tokio::fs::read(&path)
            .await
            .map_err(|e| anyhow::anyhow!("Failed to read: {}", e))?;
        let content = String::from_utf8_lossy(&raw).into_owned();
        let crlf = detect_crlf(&content);

        // Match against LF-normalized content so models can omit \r.
        let norm = content.replace("\r\n", "\n");
        let old_n = old_string.replace("\r\n", "\n");
        let new_n = new_string.replace("\r\n", "\n");

        let count = norm.matches(&old_n).count();
        if count == 0 {
            // Fuzzy hint: show nearby lines containing a short prefix
            let hint = fuzzy_hint(&norm, &old_n);
            return Ok(ToolOutput::error(format!(
                "old_string not found in {}.{}",
                path_str, hint
            )));
        }
        if count > 1 && !replace_all {
            return Ok(ToolOutput::error(format!(
                "Found {} matches in {}.{}",
                count,
                path_str,
                match_lines(&norm, &old_n, count)
            )));
        }
        // old == new means the target state already holds. Reporting an error
        // only sends the model into a pointless self-correction round, so this
        // is a no-op success — but only after the text is known to be present,
        // since otherwise the caller is editing something it never matched.
        if old_n == new_n {
            return Ok(ToolOutput::success(format!(
                "No change: {path_str} already contains that text; old_string and \
                 new_string are identical. If you meant to add something, put it in \
                 new_string; otherwise nothing needs to change."
            )));
        }

        let new_norm = if replace_all {
            norm.replace(&old_n, &new_n)
        } else {
            norm.replacen(&old_n, &new_n, 1)
        };
        let new_content = restore_line_endings(&new_norm, crlf);

        tokio::fs::write(&path, &new_content).await?;

        Ok(ToolOutput::success(format!(
            "Replaced {} occurrence(s) in {}",
            if replace_all { count } else { 1 },
            path_str
        ))
        .with_changes(vec![crate::diff::bounded_change(
            path_str,
            Some(content),
            new_content,
        )]))
    }
}

fn fuzzy_hint(haystack: &str, needle: &str) -> String {
    let preview: String = needle.chars().take(40).collect();
    if preview.is_empty() {
        return String::new();
    }
    for (i, line) in haystack.lines().enumerate() {
        if line.contains(preview.chars().take(12).collect::<String>().as_str()) {
            return format!(
                " Closest line {}: {}",
                i + 1,
                line.chars().take(120).collect::<String>()
            );
        }
    }
    String::new()
}

/// Candidate lines for a multi-match failure, so the model can pick one by
/// widening `old_string` instead of guessing at `replace_all`.
///
/// The first line of a match is what identifies it; listing more than a
/// handful is noise, and the expandable alternative is `replace_all` anyway.
fn match_lines(haystack: &str, needle: &str, count: usize) -> String {
    const SHOWN: usize = 5;
    if count > SHOWN {
        return format!(
            " Use replace_all: true to replace all {count}, or include more context to pick one."
        );
    }
    let mut out = String::new();
    for (offset, _) in haystack.match_indices(needle) {
        let line_no = haystack[..offset].matches('\n').count() + 1;
        let line = haystack[offset..]
            .lines()
            .next()
            .unwrap_or_default()
            .chars()
            .take(120)
            .collect::<String>();
        out.push_str(&format!("\n  {line_no}: {}", line.trim_end()));
    }
    out.push_str("\nEither include more context so only one matches, or pass replace_all: true.");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multiple_matches_name_each_candidate_line() {
        let haystack = "fn a() {\n    call();\n}\n\nfn b() {\n    call();\n}\n";
        let hint = match_lines(haystack, "    call();\n", 2);
        assert!(hint.contains("2:     call();"), "{hint}");
        assert!(hint.contains("6:     call();"), "{hint}");
        assert!(hint.contains("replace_all: true"), "{hint}");
    }

    #[test]
    fn too_many_matches_fall_back_to_replace_all() {
        let haystack = "x\n".repeat(17);
        let hint = match_lines(&haystack, "x", 17);
        assert!(
            hint.contains("replace_all: true to replace all 17"),
            "{hint}"
        );
        // No line list: seventeen of them would bury the actual advice.
        assert!(!hint.contains("\n  1:"), "{hint}");
    }

    #[tokio::test]
    async fn refuses_sensitive_files_without_changing_them() {
        let dir = std::env::temp_dir().join(format!("kkagent-edit-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("client.key");
        std::fs::write(&path, "old secret").unwrap();
        let context = ToolContext {
            working_dir: dir.clone(),
            session_id: "edit-test".into(),
            turn_id: "test-turn".into(),
            plan_file_path: None,
            image: kkagent_config::ImageConfig::default(),
            tool_call_id: None,
            interrupted: None,
            tools_config: kkagent_config::ToolsConfig::default(),
            model_alias: None,
            steer_signal: None,
        };
        let output = EditTool
            .execute(
                json!({"path": "client.key", "old_string": "old", "new_string": "new"}),
                &context,
            )
            .await
            .unwrap();
        assert!(output.is_error);
        assert_eq!(std::fs::read_to_string(path).unwrap(), "old secret");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn identical_strings_are_a_no_op_success_only_when_present() {
        let dir = std::env::temp_dir().join(format!("kkagent-edit-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), "alpha\nbeta\n").unwrap();
        let context = ToolContext {
            working_dir: dir.clone(),
            session_id: "edit-test".into(),
            turn_id: "test-turn".into(),
            plan_file_path: None,
            image: kkagent_config::ImageConfig::default(),
            tool_call_id: None,
            interrupted: None,
            tools_config: kkagent_config::ToolsConfig::default(),
            model_alias: None,
            steer_signal: None,
        };
        let tool = EditTool;

        // Present and unchanged: success, and the file is left alone.
        let out = tool
            .execute(
                json!({"path": "a.txt", "old_string": "alpha", "new_string": "alpha"}),
                &context,
            )
            .await
            .unwrap();
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("No change"), "{}", out.content);
        assert_eq!(
            std::fs::read_to_string(dir.join("a.txt")).unwrap(),
            "alpha\nbeta\n"
        );

        // Not present at all: still an error, so a wrong old_string is not
        // silently reported as "already done".
        let out = tool
            .execute(
                json!({"path": "a.txt", "old_string": "missing", "new_string": "missing"}),
                &context,
            )
            .await
            .unwrap();
        assert!(out.is_error, "{}", out.content);
        assert!(
            out.content.contains("old_string not found"),
            "{}",
            out.content
        );

        std::fs::remove_dir_all(dir).unwrap();
    }
}
