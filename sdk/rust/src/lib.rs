//! Official Rust bidirectional ACP v1 + `_kkagent/*` host SDK.
//!
//! Built directly on top of the leaf wire crate [`kkagent_host`] without
//! pulling in the agent runtime (`kkagent-core` / `kkagent-acp`).

pub mod client;
pub mod store;
pub mod worker;

pub use client::{
    AcpHostClient, AcpHostClientOptions, AcpRpcError, HostLlmHandler, InitializeResult,
    PromptResult, SessionUpdateEvent, ToolCallRequest, ToolCallResult,
};
pub use kkagent_host::{
    store_method, ExtensionOverrides, HostCapabilities, HostLlmBatch, HostLlmEvent, HostLlmNext,
    HostLlmStart, HostLlmStarted, HostLlmThinking, HostLlmUsage, HostSessionMeta,
    HostStoreCapabilities, HostToolApproval, HostToolSpec, StoreEvent, StoreMessage,
    StoreNewMessage, StoreSession, StoreSessionPatch, StoreToolResult, ToolReviewDecision,
    ToolReviewMode, ToolReviewReply, ToolReviewRequest, ToolReviewSpec, ERROR_SESSION_EXISTS,
    ERROR_SESSION_NOT_FOUND, HOST_META_KEY, HOST_PROTOCOL_VERSION, METHOD_HOST_LLM_CANCEL,
    METHOD_HOST_LLM_NEXT, METHOD_HOST_LLM_START, METHOD_HOST_TOOL_CALL, METHOD_HOST_TOOL_CANCEL,
    METHOD_HOST_TOOL_REVIEW, METHOD_STORE_PREFIX,
};
pub use store::{dispatch_store_request, HostStore, MemoryHostStore};
pub use worker::{AcpWorkerManager, AcpWorkerManagerOptions, ManagedSession};
