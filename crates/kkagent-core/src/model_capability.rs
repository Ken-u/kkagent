//! Model capability registry — re-exported from `kkagent-config`.
//!
//! The implementation lives in [`kkagent_config::ModelCapability`] so the TUI
//! (which does not depend on `kkagent-core`) reads a model's capabilities with
//! exactly the same keyword tables and precheck wording as the agent loop.

pub use kkagent_config::ModelCapability;
