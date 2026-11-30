//! Embeddable agent SDK.
//!
//! Gives a program the agent loop, context management (projection, token
//! accounting, auto-compaction), permission handling and streaming events —
//! while the program itself decides which tools exist and which model to run.
//!
//! # Minimal use
//!
//! ```no_run
//! use kkagent_sdk::{Agent, ModelBuilder, ModelSpec, ProviderSpec};
//!
//! # async fn run() -> anyhow::Result<()> {
//! let config = ModelBuilder::new()
//!     .provider(ProviderSpec::new("openai", "openai", "sk-..."))
//!     .model(ModelSpec::new("gpt", "openai", "gpt-4o-mini").with_context_window(128_000))
//!     .build()?;
//!
//! let agent = Agent::builder(config).working_dir(".").build().await?;
//! agent.send("hello").await?;
//! # Ok(())
//! # }
//! ```
//!
//! # What the program supplies
//!
//! - **Tools**: implement [`Tool`] and register it with
//!   [`AgentBuilder::tool`]. Nothing from kkagent's own tool set is registered
//!   unless asked for.
//! - **Model**: describe it with [`ModelBuilder`]. A provider that is not an
//!   HTTP endpoint can be supplied through [`register_provider`].
//! - **Interaction**: read [`Event`]s from the stream returned by
//!   [`Agent::send`], and answer approvals by giving the builder a
//!   [`ApprovalHandler`].
//!
//! # What the SDK owns
//!
//! The agent loop itself (model round → tool calls → tool results → next
//! round), context projection and token accounting, automatic compaction when
//! the window fills, per-turn checkpoints, interruption, and the transcript
//! of the conversation.

mod agent;
pub mod context;
mod events;
mod model;
pub mod tool;

pub use agent::{
    Agent, AgentBuilder, Answerer, Approval, Conversation, Interruptor, ToolCallRecord, TurnOutput,
    DEFAULT_SYSTEM_PROMPT,
};
pub use events::{ApprovalHandler, ApprovalOutcome, Event, QuestionOption};

pub use context::{CompactionPolicy, CompactionReport, ContextUsage};
/// The tool call the program is asked to approve.
pub use kkagent_protocol::ApprovalRequest;
pub use model::{ModelBuilder, ModelSpec, ProviderSpec};
pub use tool::{
    schema, tool_accesses, Tool, ToolAccesses, ToolContext, ToolDisclosure, ToolOutput,
};

// Re-exported so a program can implement the traits without depending on the
// internal crates directly.
pub use kkagent_config::AppConfig;
pub use kkagent_llm::ProviderSettings;
pub use kkagent_protocol::{PermissionMode, TokenUsage};

/// The model-client pieces a program needs to supply its own provider (see
/// [`register_provider`]): implement [`llm::LlmProvider`], stream
/// [`llm::StreamEvent`]s for an [`llm::LlmRequest`].
pub mod llm {
    pub use kkagent_llm::{
        ChatContent, ChatMessage, LlmProvider, LlmRequest, ProviderFactory, ProviderSettings,
        StreamEvent, TokenUsage,
    };
}

/// Make `provider_type` a provider type this process can run.
///
/// This is the one call a program with its own model client needs: it
/// registers `factory` with the model client *and* tells configuration
/// validation about the name, so a [`ModelBuilder`] naming the type builds
/// instead of failing with "unsupported type". Registering the factory alone
/// (`kkagent_llm::register_provider_type`) is not enough for that.
///
/// The registry is process-wide: registering a name again replaces the earlier
/// factory, and built-in type names (`openai`, `anthropic`, …) cannot be
/// replaced.
pub fn register_provider(provider_type: &str, factory: llm::ProviderFactory) -> anyhow::Result<()> {
    kkagent_llm::register_provider_type(provider_type, factory)?;
    kkagent_config::register_extra_provider_type(provider_type);
    Ok(())
}

use kkagent_core::install_test_home;

install_test_home!();
