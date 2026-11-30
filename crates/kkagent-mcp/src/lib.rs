#[cfg(feature = "client")]
pub mod client;
pub mod config;
pub mod hooks;
#[cfg(feature = "client")]
pub mod oauth;
pub mod skills;
#[cfg(feature = "client")]
pub mod sse_client;
#[cfg(feature = "client")]
pub mod tls;
pub mod tool_bridge;

#[cfg(feature = "client")]
pub use client::{McpManager, McpServerStatus, McpStatusSnapshot, McpToolInfo};
pub use config::{McpServerConfig, McpTransportKind};
pub use hooks::{HookConfig as McpHookConfig, HookEvent, HookManager, HookOutcome};
pub use skills::SkillsManager;
pub use tool_bridge::{
    is_plugin_mcp_server, qualified_tool_name as qualify_namespaced_tool_name,
    qualify_mcp_tool_name, sanitize_mcp_name_part,
};
#[cfg(feature = "client")]
pub use tool_bridge::{register_mcp_tools, register_mcp_tools_where};

// Keep unit tests out of the real ~/.kkagent home.
// tools/mcp don't depend on kkagent-core; install via config.
kkagent_config::install_test_home!();
