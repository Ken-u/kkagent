//! Model capability registry derived from config `capabilities` lists.
//!
//! Lives in `kkagent-config` so every layer (agent loop, server RPCs, TUI) can
//! read a model's capabilities the same way without depending on `kkagent-core`.

use crate::{declares_image_input, ModelConfig};
use std::collections::HashSet;

#[derive(Debug, Clone, Default)]
pub struct ModelCapability {
    pub tools: bool,
    pub vision: bool,
    pub thinking: bool,
    pub audio: bool,
    pub video: bool,
    pub max_context: Option<u64>,
    pub max_output: Option<u64>,
    raw: HashSet<String>,
}

impl ModelCapability {
    /// Parse a model's capability list. The keyword tables live here and
    /// nowhere else.
    pub fn from_model(model: &ModelConfig) -> Self {
        let raw: HashSet<String> = model
            .capabilities
            .iter()
            .map(|c| c.to_lowercase())
            .collect();
        let has = |keys: &[&str]| keys.iter().any(|k| raw.contains(*k));
        // Default: tools enabled unless explicitly disabled.
        let tools = if raw.is_empty() {
            true
        } else {
            has(&["tools", "tool_use", "function_calling"]) || !has(&["no_tools"])
        };
        Self {
            tools,
            vision: declares_image_input(&model.capabilities),
            thinking: has(&["thinking", "reasoning", "extended_thinking"]),
            audio: has(&["audio", "audio_in"]),
            video: has(&["video", "video_in"]),
            max_context: model.max_context_size,
            max_output: model.max_output_size,
            raw,
        }
    }

    pub fn supports(&self, name: &str) -> bool {
        self.raw.contains(&name.to_lowercase())
    }

    pub fn usable_context(&self, reserved: u64) -> Option<u64> {
        self.max_context.map(|m| m.saturating_sub(reserved))
    }

    /// Everything worth warning about before switching a session to a model.
    ///
    /// Shared by the server (`session.set_model` response) and the TUI's local
    /// precheck, so both say the same thing. `has_images` is whether the
    /// transcript already carries images; `approx_tokens` is the current
    /// context size (0 when unknown); `reserved` is head-room kept for the
    /// reply. An undeclared `max_context_size` has nothing to compare against.
    pub fn precheck(
        model: &ModelConfig,
        has_images: bool,
        approx_tokens: u64,
        reserved: u64,
    ) -> Vec<String> {
        let capability = Self::from_model(model);
        let mut issues = Vec::new();
        if has_images && !capability.vision {
            issues.push("session has images but model lacks vision/image_in".to_string());
        }
        if !capability.tools {
            issues.push("model disables tool use — agent tools may fail".to_string());
        }
        if let Some(window) = capability.usable_context(reserved) {
            if approx_tokens > window {
                issues.push(format!(
                    "approx tokens {approx_tokens} may exceed context window {window}"
                ));
            }
        }
        issues
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model(capabilities: &[&str], max_context_size: Option<u64>) -> ModelConfig {
        ModelConfig {
            provider: "p".into(),
            model: "m".into(),
            max_context_size,
            max_output_size: None,
            capabilities: capabilities.iter().map(|c| c.to_string()).collect(),
            display_name: None,
            support_efforts: vec![],
            default_effort: None,
            pricing: None,
            adaptive_thinking: None,
            experimental_adaptive_thinking: false,
            experimental_vision_proxy: false,
            experimental_tool_result_images_as_user_message: false,
            experimental_visible_empty_retries: 0,
            experimental_bad_toolcall_auto_retries: 0,
            experimental_retry_partial_stream_errors: None,
            first_token_timeout_ms: None,
        }
    }

    #[test]
    fn parses_vision_and_thinking() {
        let c =
            ModelCapability::from_model(&model(&["vision", "thinking", "tools"], Some(200_000)));
        assert!(c.vision);
        assert!(c.thinking);
        assert!(c.tools);
        assert_eq!(c.max_context, Some(200_000));
    }

    #[test]
    fn parses_kimi_input_capability_names() {
        let c = ModelCapability::from_model(&model(&["image_in", "video_in", "audio_in"], None));
        assert!(c.vision);
        assert!(c.video);
        assert!(c.audio);
    }

    #[test]
    fn precheck_reports_the_same_issues_the_tui_used_to_compute() {
        let limited = model(&["no_tools"], Some(4_000));
        let issues = ModelCapability::precheck(&limited, true, 5_000, 0);
        assert_eq!(issues.len(), 3, "{issues:?}");
        assert!(issues.iter().any(|i| i.contains("lacks vision")));
        assert!(issues.iter().any(|i| i.contains("disables tool use")));
        assert!(issues.iter().any(|i| i.contains("context window")));

        // A capable model with room to spare reports nothing.
        let capable = model(&["vision", "tools"], Some(200_000));
        assert!(ModelCapability::precheck(&capable, true, 5_000, 0).is_empty());

        // An undeclared window has nothing to compare against.
        let unknown = model(&["vision", "tools"], None);
        assert!(ModelCapability::precheck(&unknown, false, 10_000_000, 0).is_empty());

        // The reserved head-room shrinks the usable window.
        let tight = model(&["vision", "tools"], Some(10_000));
        assert!(ModelCapability::precheck(&tight, true, 9_000, 2_048).len() == 1);
    }
}
