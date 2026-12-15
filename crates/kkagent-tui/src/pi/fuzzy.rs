//! Fuzzy match — the shared implementation lives in `kkagent-protocol`.
//!
//! The server ranks `@` path candidates with the same function this crate uses
//! for slash-command and search filtering, so the two menus cannot disagree
//! about what matches.

pub use kkagent_protocol::fuzzy::{fuzzy_filter, fuzzy_match, FuzzyMatch};
