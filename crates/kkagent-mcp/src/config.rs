//! MCP server configuration: plain data, no connection code.
//!
//! This is what plugin loading and session setup read and write. Connecting to
//! a server (`McpManager`, behind the `client` cargo feature) is a separate
//! concern that needs the MCP SDK and an HTTP stack.

use std::collections::HashMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpTransportKind {
    Stdio,
    Sse,
    Http,
}

#[derive(Debug, Clone)]
pub struct McpServerConfig {
    pub name: String,
    pub enabled: bool,
    pub transport: McpTransportKind,
    pub command: Option<String>,
    pub args: Vec<String>,
    pub env: HashMap<String, String>,
    pub cwd: Option<String>,
    pub url: Option<String>,
    pub headers: HashMap<String, String>,
    pub oauth: Option<kkagent_config::McpOAuthConfig>,
    pub timeout_ms: Option<u64>,
    /// Optional short namespace used to qualify exposed tool names
    /// (`mcp__<tool_namespace>__<tool>`). Runtime identity (name, disabled
    /// state, OAuth store) keeps using `name`, so shortening is display-only.
    pub tool_namespace: Option<String>,
}

impl McpServerConfig {
    pub fn from_app(name: String, cfg: &kkagent_config::McpServerConfig) -> Self {
        let transport = match cfg
            .transport_type
            .as_deref()
            .unwrap_or_else(|| if cfg.url.is_some() { "http" } else { "stdio" })
            .to_ascii_lowercase()
            .as_str()
        {
            "sse" => McpTransportKind::Sse,
            "http" | "streamable-http" | "streamable_http" => McpTransportKind::Http,
            _ => McpTransportKind::Stdio,
        };
        Self {
            name,
            enabled: cfg.enabled.unwrap_or(true),
            transport,
            command: cfg.command.clone(),
            args: cfg.args.clone(),
            env: cfg.env.clone(),
            cwd: cfg.cwd.clone(),
            url: cfg.url.clone(),
            headers: cfg.headers.clone(),
            oauth: cfg.oauth.clone(),
            timeout_ms: cfg.timeout_ms,
            tool_namespace: None,
        }
    }
}
