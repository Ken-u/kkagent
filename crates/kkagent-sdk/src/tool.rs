//! Tool surface of the SDK.
//!
//! A tool is the unit an embedding program adds: a name, a JSON schema, and an
//! async body. The loop handles the rest — passing it to the model, validating
//! arguments, running it (in parallel when calls do not conflict), and feeding
//! the result back.
//!
//! The trait itself is re-exported from [`crate::Tool`]; this module exists so
//! the pieces a tool implementation touches are importable together.

pub use kkagent_tools::{
    tool_accesses, Tool, ToolAccesses, ToolContext, ToolDisclosure, ToolOutput,
};

/// Schema helper: `schema!({...})` builds the JSON schema a tool advertises.
pub use serde_json::json as schema;
