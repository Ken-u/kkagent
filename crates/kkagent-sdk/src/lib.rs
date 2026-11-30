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
//! the window fills, interruption, and the in-memory transcript of each
//! conversation.
//!
//! # What stays with the program
//!
//! Everything peripheral is the program's to own, and the SDK writes nothing
//! on its own: no session records, no database, no permission rules, no audit
//! log, nothing under `~/.kkagent`. A plain conversation does not touch the
//! disk at all.
//!
//! - **Session records**: read [`Conversation::messages`] after a turn and
//!   hand them back with [`Conversation::restore_messages`] — or opt into the
//!   [`storage`] module and let [`AgentBuilder::session_store`] do it.
//! - **Permissions**: the program's [`ApprovalHandler`] decides each call; an
//!   "approve always" lasts for the conversation and is never persisted.
//! - **Paths**: every optional file is opt-in and at a path the program gives
//!   ([`AgentBuilder::data_dir`], [`AgentBuilder::audit_log`], the SQLite store's
//!   file).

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

/// Optional module: where a program keeps its conversations.
///
/// The SDK itself keeps no session records and opens no database. A program
/// that wants conversations stored hands the agent a [`storage::SessionStore`]
/// through [`AgentBuilder::session_store`] — and picks the backend:
///
/// - [`storage::MemoryStore`]: in-process, for tests and short-lived programs;
/// - `storage::sqlite_store` (cargo feature `sqlite`): a SQLite file at a path
///   you choose;
/// - your own `impl SessionStore` over the database you already run
///   ([`storage::conformance`] is the contract test for it).
pub mod storage {
    #[cfg(feature = "sqlite")]
    pub use kkagent_core::storage::SqliteSessionStore;
    pub use kkagent_core::storage::{
        conformance, MemoryStore, MessageRecord, NewMessage, SessionPatch, SessionRecord,
        SessionStore, StorageError, StorageResult, ToolResultRecord,
    };

    /// A [`SessionStore`] over the SQLite file at `path`, created (with its
    /// parent directories) when missing. SQLite's own sidecar files
    /// (`-wal`, `-shm`, `.mlock`) appear next to it; nothing else is written
    /// anywhere.
    ///
    /// Needs the crate's `sqlite` feature, which is off by default: without it
    /// the SDK links no database at all, and a platform without SQLite
    /// implements [`SessionStore`] over its own storage instead.
    #[cfg(feature = "sqlite")]
    pub fn sqlite_store(
        path: impl AsRef<std::path::Path>,
    ) -> anyhow::Result<std::sync::Arc<dyn SessionStore>> {
        let db = kkagent_core::transcript::TranscriptDb::open(path.as_ref())?;
        Ok(std::sync::Arc::new(SqliteSessionStore::new(db)))
    }
}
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
        ByteStream, ChatContent, ChatMessage, HttpRequest, HttpResponse, HttpTimeouts,
        HttpTransport, LlmProvider, LlmRequest, ProviderFactory, ProviderSettings, StreamEvent,
        TokenUsage, TransportError,
    };
}

/// Carry every model call of this process over `transport`, instead of the
/// built-in HTTPS client (`None` goes back to it).
///
/// The built-in client is the `http` cargo feature (on by default). A build
/// without it has no HTTP or TLS library at all and must install a transport
/// here, which is how a host that owns the network (`URLSession`, `OkHttp`, a
/// corporate proxy client) runs the stock providers: implement
/// [`llm::HttpTransport`] - one POST that returns the status, the headers and
/// the body as it streams in.
///
/// Process-wide, like [`register_provider`]; it applies to conversations
/// that already exist.
pub fn set_http_transport(transport: Option<std::sync::Arc<dyn llm::HttpTransport>>) {
    kkagent_llm::set_http_transport(transport);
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
