//! Provider adapters: one module per wire format.
//!
//! Each adapter owns its provider's request serialization and its streaming
//! response parsing; only the pieces every provider needs (SSE framing, UTF-8
//! chunk assembly, endpoint building, strict alternating-turn merge) live in
//! [`common`]. A change to one wire format therefore cannot reach another.

pub(crate) mod anthropic;
mod common;
pub(crate) mod google;
pub(crate) mod openai;
#[cfg(test)]
mod testkit;

pub use anthropic::anthropic_stream;
pub use google::google_stream;
pub use openai::{kimi_stream, openai_stream};

pub(crate) use common::{api_endpoint, drain_utf8, reject_video_inputs, sse_data_payload};
