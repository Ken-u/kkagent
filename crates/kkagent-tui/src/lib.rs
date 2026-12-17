pub mod app;
pub mod async_jobs;
pub mod chrome;
pub mod components;
pub mod composer_title;
pub mod controllers;
pub mod draft_store;
mod fold;
pub mod git_badge;
pub mod goal_judge_view;
pub mod i18n;
pub mod input;
pub mod input_history_store;
pub mod markdown;
pub mod mouse_mode;
pub mod panes;
pub mod panic_guard;
pub mod paste_placeholders;
pub mod pi;
pub mod platform_keys;
pub mod prompt_queue;
pub mod render_cache;
pub mod sanitize;
pub mod search;
pub mod selection;
pub mod session_view;
pub mod slash;
pub mod streaming;
pub mod subagents;
pub mod test_summary;
pub mod theme;
pub mod tool_renderers;
pub mod version_check;

pub use app::TuiApp;

// Keep unit tests out of the real ~/.kkagent home.
kkagent_config::install_test_home!();
