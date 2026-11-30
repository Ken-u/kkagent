//! Model configuration for the SDK.
//!
//! The agent loop resolves "which model" through `AppConfig`'s
//! `[providers]` / `[models]` tables. This module is the small builder that
//! fills them in, so an embedding program never has to write TOML or know the
//! schema.

use std::collections::HashMap;

use kkagent_config::{AppConfig, ModelConfig, ProviderConfig};

/// One model the agent may run.
#[derive(Debug, Clone)]
pub struct ModelSpec {
    /// Alias the loop uses to address this model (`session.model_alias`).
    pub alias: String,
    /// Upstream model id sent on the wire (e.g. `claude-opus-4-8`).
    pub model: String,
    /// Provider the model belongs to, as registered with [`ModelBuilder`].
    pub provider: String,
    /// Context window in tokens. Drives auto-compaction, so always set it:
    /// without it the loop assumes 200 000 tokens (and
    /// [`crate::ContextUsage::window_declared`] is `false`).
    pub max_context_size: Option<u64>,
    /// Max output tokens per request.
    pub max_output_size: Option<u64>,
    /// Capability hints (`tool_use`, `thinking`, `image_in`, `no_tools`, …).
    /// Empty means "tools enabled, no vision, no thinking".
    pub capabilities: Vec<String>,
}

impl ModelSpec {
    /// A model with the defaults that fit most chat-completion endpoints:
    /// tools on, nothing else declared.
    pub fn new(
        alias: impl Into<String>,
        provider: impl Into<String>,
        model: impl Into<String>,
    ) -> Self {
        Self {
            alias: alias.into(),
            model: model.into(),
            provider: provider.into(),
            max_context_size: None,
            max_output_size: None,
            capabilities: Vec::new(),
        }
    }

    pub fn with_context_window(mut self, tokens: u64) -> Self {
        self.max_context_size = Some(tokens);
        self
    }

    pub fn with_max_output(mut self, tokens: u64) -> Self {
        self.max_output_size = Some(tokens);
        self
    }

    /// Declare capabilities, e.g. `["tool_use", "thinking"]`.
    pub fn with_capabilities<I, S>(mut self, capabilities: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.capabilities = capabilities.into_iter().map(Into::into).collect();
        self
    }
}

/// How to reach one provider endpoint.
#[derive(Debug, Clone)]
pub struct ProviderSpec {
    /// Name used by [`ModelSpec::provider`].
    pub name: String,
    /// Provider dialect: `anthropic`, `openai`, `openai-responses`,
    /// `google`, `kimi`, or a type registered with [`crate::register_provider`]
    /// (register it first: [`ModelBuilder::build`] rejects unknown types).
    pub provider_type: String,
    pub api_key: Option<String>,
    pub base_url: Option<String>,
    pub custom_headers: HashMap<String, String>,
    /// Whole-request deadline in milliseconds; `None` or `Some(0)` disables it.
    pub request_timeout_ms: Option<u64>,
}

impl ProviderSpec {
    /// An endpoint that authenticates with an API key.
    pub fn new(
        name: impl Into<String>,
        provider_type: impl Into<String>,
        api_key: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            provider_type: provider_type.into(),
            api_key: Some(api_key.into()),
            base_url: None,
            custom_headers: HashMap::new(),
            request_timeout_ms: None,
        }
    }

    /// A provider that needs no key (a local gateway, a test double). Pairs
    /// with a provider type registered through [`crate::register_provider`].
    pub fn keyless(name: impl Into<String>, provider_type: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            provider_type: provider_type.into(),
            api_key: None,
            base_url: None,
            custom_headers: HashMap::new(),
            request_timeout_ms: None,
        }
    }

    pub fn with_base_url(mut self, url: impl Into<String>) -> Self {
        self.base_url = Some(url.into());
        self
    }

    pub fn with_header(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.custom_headers.insert(key.into(), value.into());
        self
    }

    pub fn with_request_timeout_ms(mut self, ms: u64) -> Self {
        self.request_timeout_ms = Some(ms);
        self
    }
}

/// Accumulates providers and models, then renders an [`AppConfig`].
#[derive(Debug, Default)]
pub struct ModelBuilder {
    providers: Vec<ProviderSpec>,
    models: Vec<ModelSpec>,
    default_model: Option<String>,
}

impl ModelBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn provider(mut self, provider: ProviderSpec) -> Self {
        self.providers.push(provider);
        self
    }

    pub fn model(mut self, model: ModelSpec) -> Self {
        self.models.push(model);
        self
    }

    /// Alias the first turn runs on when the session does not name one.
    /// Defaults to the first registered model.
    pub fn default_model(mut self, alias: impl Into<String>) -> Self {
        self.default_model = Some(alias.into());
        self
    }

    /// Validate and fold into an [`AppConfig`].
    ///
    /// Rejects the mistakes that would otherwise surface as a confusing
    /// runtime error: no model, a model pointing at an unknown provider, or a
    /// duplicate alias.
    pub fn build(self) -> anyhow::Result<AppConfig> {
        if self.models.is_empty() {
            anyhow::bail!("at least one model must be configured");
        }

        let mut config = AppConfig::default();
        for provider in &self.providers {
            if provider.name.trim().is_empty() {
                anyhow::bail!("provider name must not be empty");
            }
            if config.providers.contains_key(&provider.name) {
                anyhow::bail!("duplicate provider `{}`", provider.name);
            }
            config.providers.insert(
                provider.name.clone(),
                ProviderConfig {
                    provider_type: provider.provider_type.clone(),
                    api_key: provider.api_key.clone(),
                    api_key_env: None,
                    base_url: provider.base_url.clone(),
                    custom_headers: provider.custom_headers.clone(),
                    oauth: None,
                    first_token_timeout_ms: None,
                    request_timeout_ms: provider.request_timeout_ms,
                    read_timeout_ms: None,
                    extra_fields: Default::default(),
                },
            );
        }

        for model in &self.models {
            if model.alias.trim().is_empty() {
                anyhow::bail!("model alias must not be empty");
            }
            if !config.providers.contains_key(&model.provider) {
                anyhow::bail!(
                    "model `{}` refers to unknown provider `{}`",
                    model.alias,
                    model.provider
                );
            }
            if config.models.contains_key(&model.alias) {
                anyhow::bail!("duplicate model alias `{}`", model.alias);
            }
            config.models.insert(
                model.alias.clone(),
                ModelConfig {
                    provider: model.provider.clone(),
                    model: model.model.clone(),
                    max_context_size: model.max_context_size,
                    max_output_size: model.max_output_size,
                    capabilities: model.capabilities.clone(),
                    display_name: None,
                    support_efforts: Vec::new(),
                    default_effort: None,
                    pricing: None,
                    experimental_adaptive_thinking: false,
                    experimental_vision_proxy: false,
                    experimental_visible_empty_retries: 0,
                    experimental_bad_toolcall_auto_retries: 0,
                    experimental_retry_partial_stream_errors: None,
                    first_token_timeout_ms: None,
                },
            );
        }

        let default = self.default_model.unwrap_or_else(|| {
            self.models
                .first()
                .map(|model| model.alias.clone())
                .unwrap_or_default()
        });
        if !config.models.contains_key(&default) {
            anyhow::bail!("default model `{default}` is not a configured model");
        }
        config.default_model = Some(default);

        // Reject combinations the loop cannot run (unknown provider types,
        // missing default model). `host` is intentionally unsupported here:
        // it needs the ACP bridge, which an embedded program does not have.
        for provider in config.providers.values() {
            if provider.provider_type == "host" {
                anyhow::bail!(
                    "provider type `host` needs the ACP bridge; register a custom provider type instead"
                );
            }
        }
        config.validate()?;
        Ok(config)
    }
}
