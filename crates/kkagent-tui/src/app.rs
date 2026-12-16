use crossterm::{
    event::{
        self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEvent, KeyModifiers,
        MouseButton, MouseEventKind,
    },
    execute,
    terminal::{
        disable_raw_mode, enable_raw_mode, BeginSynchronizedUpdate, EndSynchronizedUpdate,
        EnterAlternateScreen, LeaveAlternateScreen,
    },
};
use kkagent_client::{KkagentClient, RpcConnectionState};
use kkagent_config::AppConfig;
use kkagent_protocol::{AgentEvent, Frame, PermissionMode, SessionStatus};
use ratatui::{backend::CrosstermBackend, Terminal};
use std::collections::BTreeMap;
use std::io;
use std::path::PathBuf;

use crate::chrome::{StatusBarModel, TabStrip};
use crate::components;
use crate::controllers::SessionEventRouter;
use crate::input::InputState;
use crate::mouse_mode::MouseMode;
use crate::pi::{map_key, EditorAction};
use crate::search::SearchState;
use crate::slash::{
    build_skill_slash_commands, filter_slash_commands_with_extras, find_slash_command,
    is_slash_name_completion, parse_slash_input, SlashSuggestion,
};

pub const TOOL_EXPAND_TURNS: usize = 5;
pub(crate) const SPINNER_TICKS_PER_FRAME: usize = 4;
const STREAM_DRAW_INTERVAL: std::time::Duration = std::time::Duration::from_millis(50);

/// After this much idle time (no content/state changes), suppress the
/// periodic self-refresh redraws so a quiet terminal stays quiet instead
/// of looking like it keeps receiving notifications.
const IDLE_PERIODIC_REDRAW_CUTOFF: std::time::Duration = std::time::Duration::from_secs(60);

/// Default cadence for self-healing full repaints. Ratatui only rewrites cells
/// that differ from its own previous buffer, so once the physical terminal
/// diverges (torn frame over SSH, an injected escape byte, a dropped write) the
/// stale cells survive every later diff frame — "ghost" artifacts. Forcing a
/// clear + full repaint periodically resynchronizes the terminal with the
/// buffer model. The clear happens inside the synchronized-update window, so
/// compliant terminals never show an intermediate blank frame.
const DEFAULT_FULL_REPAINT_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);

/// `KKAGENT_FULL_REPAINT_SECS` overrides the full-repaint cadence; `0` disables
/// the periodic self-heal (Ctrl+L keeps working).
fn full_repaint_interval_from_env() -> std::time::Duration {
    std::env::var("KKAGENT_FULL_REPAINT_SECS")
        .ok()
        .as_deref()
        .map(parse_full_repaint_interval)
        .unwrap_or(DEFAULT_FULL_REPAINT_INTERVAL)
}

fn parse_full_repaint_interval(raw: &str) -> std::time::Duration {
    raw.trim()
        .parse::<u64>()
        .map(std::time::Duration::from_secs)
        .unwrap_or(DEFAULT_FULL_REPAINT_INTERVAL)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ServerEventRedraw {
    None,
    Stream,
    Immediate,
}

fn server_event_redraw(frame: &Frame) -> ServerEventRedraw {
    let Frame::Event { event, data, .. } = frame else {
        return ServerEventRedraw::None;
    };
    if event == "mcp.status" {
        return ServerEventRedraw::Immediate;
    }
    match data.get("type").and_then(serde_json::Value::as_str) {
        Some("message_delta" | "thinking_delta" | "btw_delta" | "btw_thinking_delta") => {
            ServerEventRedraw::Stream
        }
        Some("heartbeat") | None => ServerEventRedraw::None,
        Some(_) => ServerEventRedraw::Immediate,
    }
}

fn stream_redraw_due(
    pending: bool,
    last_draw_at: std::time::Instant,
    now: std::time::Instant,
) -> bool {
    pending && now.saturating_duration_since(last_draw_at) >= STREAM_DRAW_INTERVAL
}

pub struct TuiApp {
    config: AppConfig,
    config_path: PathBuf,
    client: KkagentClient,
    state: AppState,
    mouse_mode: MouseMode,
    jobs: crate::async_jobs::AsyncJobHub,
    use_alt_screen: bool,
    remote_connection: bool,
    /// Remote workspace key (e.g. "build01:/data/aosp") for remote session creation.
    remote_workspace: Option<String>,
    /// Standalone / --connect mode: Ctrl+B detaches without killing the server.
    allows_background_detach: bool,
    connection_alerted: bool,
    /// Wall-clock anchor for the fixed-rate tick counter.  Without this, bursts
    /// of input events (mouse movement, trackpad scrolling) spin the event loop
    /// faster and accelerate the spinner / loading animations.
    last_tick_at: std::time::Instant,
    /// Wall-clock timestamp of the last *content-driven* redraw (user input,
    /// server event, streaming token, git-badge update, …).  When the UI has
    /// been idle longer than `IDLE_PERIODIC_REDRAW_CUTOFF` we stop issuing the
    /// periodic self-refresh redraws so the terminal doesn't look like it
    /// keeps receiving notifications.
    last_content_at: std::time::Instant,
    /// Set by Ctrl+L (and after terminal-size changes): the next frame clears
    /// the screen and repaints every cell instead of diffing, healing any
    /// divergence between the terminal and ratatui's buffer model.
    force_full_redraw: bool,
}

fn tick_requires_redraw(
    previous: usize,
    current: usize,
    animation_active: bool,
    allow_periodic: bool,
) -> bool {
    allow_periodic
        && ((animation_active
            && previous / SPINNER_TICKS_PER_FRAME != current / SPINNER_TICKS_PER_FRAME)
            || previous / 80 != current / 80
            || previous / 100 != current / 100)
}

#[derive(Debug, Clone, PartialEq)]
pub enum AppMode {
    Normal,
    Shell,
    Plan,
    Btw,
}

pub struct AppState {
    pub messages: Vec<DisplayMessage>,
    pub input: InputState,
    pub status: SessionStatus,
    pub permission_mode: PermissionMode,
    pub plan_mode: bool,
    pub session_id: Option<String>,
    /// Workspace where this TUI was launched. Unlike `working_dir`, this does
    /// not change while viewing a cross-workspace session.
    pub primary_workspace: std::path::PathBuf,
    /// Server-authoritative working directory for the active session.
    pub working_dir: std::path::PathBuf,
    pub mode: AppMode,
    pub should_quit: bool,
    pub quit_confirm: bool,
    /// Shown when quitting while a turn is still running (standalone mode).
    pub quit_dialog: Option<QuitDialogState>,
    pub thinking_text: String,
    /// When the buffered `thinking_text` block started streaming.
    pub thinking_started_at: Option<std::time::Instant>,
    /// Assistant display message receiving deltas for the current model step.
    pub active_assistant_message: Option<usize>,
    /// 离底部向上滚动的行数；0 = 贴底跟随新消息
    pub scroll_up: u16,
    pub content_lines: u16,
    pub viewport_height: u16,
    /// When true, keep transcript pinned to the latest content.
    pub follow_bottom: bool,
    /// Previous-frame content height. When the user has scrolled up
    /// (`!follow_bottom`) and new content streams in at the bottom, we
    /// grow `scroll_up` by the delta so the user's viewport stays anchored
    /// on what they were reading instead of jumping. `None` means "next
    /// render should not compensate" (e.g. just after a session switch).
    pub prev_content_lines: Option<u16>,
    /// Line index (from top) where each `messages[i]` starts — updated each frame.
    pub message_line_starts: Vec<u16>,
    /// Global Ctrl-O display mode for expandable tool output.
    pub tool_output_expanded: bool,
    /// Expand/collapse hints rendered on the last transcript frame.
    pub tool_expand_hits: Vec<ToolExpandHit>,
    /// Keep a clicked tool hint at the same viewport row after its height changes.
    pub pending_tool_click_anchor: Option<(usize, u16)>,
    /// Last rendered transcript area (for mouse → cell mapping).
    pub transcript_area: ratatui::layout::Rect,
    /// Footer chrome area (status + session strip).
    pub footer_area: ratatui::layout::Rect,
    /// Absolute terminal hit boxes for footer session strip entries.
    pub session_strip_hits: Vec<crate::chrome::SessionStripHit>,
    /// Absolute column where the session strip text begins.
    pub session_strip_origin_x: u16,
    /// Pending mouse action on the session strip (processed after poll).
    pub pending_strip_action: Option<StripAction>,
    /// Hovered strip title shown in the tip line.
    pub strip_hover_title: Option<String>,
    /// Plain-text rows parallel to the last rendered transcript lines.
    pub select_rows: Vec<crate::selection::SelectRow>,
    /// In-app text selection (absolute visual line + display column).
    pub selection: Option<crate::selection::TextSelection>,
    /// True while left button is held for drag-select.
    pub selection_dragging: bool,
    /// Last mouse cell (terminal column/row) for scroll-during-drag updates.
    pub last_mouse: Option<(u16, u16)>,
    /// Recent click history for double/triple click word/line selection.
    pub click_history: Vec<ClickRecord>,
    /// Composer content geometry from the last frame, for mouse → byte mapping.
    pub input_area: ratatui::layout::Rect,
    /// Composer content width in columns (inner width minus mode prefix).
    pub input_content_width: u16,
    /// Vertical scroll applied to the composer content in the last frame.
    pub input_scroll: u16,
    /// True while a composer mouse drag-select is in progress.
    pub input_dragging: bool,
    /// Last composer click (byte, time, count) for double/triple click detection.
    pub composer_click: Option<(usize, std::time::Instant, u8)>,
    /// Context size of the last provider call: `total_input_tokens +
    /// output_tokens` from the LLM's own usage report (`UsageUpdate`, or
    /// `last_step_usage` on resume). `0` means no call has reported yet — the
    /// TUI never estimates this number, it shows "unknown" instead.
    pub approx_tokens: u64,
    pub approval_pending: Option<PendingApproval>,
    /// True while BTW hid a visible approval modal on entry so it can be
    /// restored on exit. Distinguishes a BTW-driven hide from a user Esc fold.
    pub btw_hid_approval: bool,
    /// Additional approvals waiting behind the active one (FIFO).
    pub approval_queue: std::collections::VecDeque<PendingApproval>,
    /// Approvals for sessions that are open in this window but not currently focused.
    pub parked_approvals: std::collections::HashMap<String, PendingApproval>,
    /// AskUserQuestion panel
    pub question_pending: Option<PendingQuestion>,
    /// Questions for background sessions in this window.
    pub parked_questions: std::collections::HashMap<String, PendingQuestion>,
    /// `/` command autocomplete popup
    pub slash_menu: Option<SlashMenuState>,
    /// Dynamic skill slash entries (`skill:name` / bare name).
    pub skill_slash_commands: Vec<SlashSuggestion>,
    /// Maps slash command name → skill name.
    pub skill_command_map: std::collections::HashMap<String, String>,
    /// Plugin-contributed slash entries (`plugin:<name>`).
    pub plugin_slash_commands: Vec<SlashSuggestion>,
    /// Maps `plugin:<command>` → rendered prompt template.
    pub plugin_command_templates: std::collections::HashMap<String, (String, Option<String>)>,
    /// ACP agents of enabled plugins, selectable in `/model` (`acp:<id>`).
    pub acp_agents: Vec<AcpAgentEntry>,
    /// The model and thinking level the external agent of an ACP session last
    /// reported (`AgentEvent::AcpAgentState`). `None` before its first turn
    /// and on ordinary models.
    pub acp_agent_info: Option<AcpAgentInfo>,
    /// `@` file path autocomplete popup
    pub file_menu: Option<FileMenuState>,
    /// Model / session list picker overlay
    pub list_picker: Option<ListPickerState>,
    /// Parents for nested pickers; Esc pops one level instead of closing all.
    pub list_picker_stack: Vec<ListPickerState>,
    /// Text entry shown inside the plugin manager (marketplace/source URL or path).
    pub plugin_prompt: Option<PluginPromptState>,
    /// Marketplace currently being browsed by the plugin picker.
    pub plugin_marketplace_source: Option<String>,
    /// Plugin currently being inspected by the plugin picker.
    pub plugin_selected_id: Option<String>,
    /// Cron job currently being inspected by the `/cron` picker.
    pub cron_selected_id: Option<String>,
    /// Background tasks browser overlay
    pub tasks_panel: Option<TasksPanelState>,
    /// Queued user prompt to send after a slash command (avoids async recursion)
    pub pending_prompt: Option<String>,
    /// Spinner / redraw tick (increments every poll)
    pub tick: usize,
    /// Submitted user prompts for ↑↓ recall
    pub input_history: Vec<String>,
    /// None = not browsing history; Some(i) = viewing history[i]
    pub history_index: Option<usize>,
    /// Draft saved when entering history browse
    pub history_draft: String,
    /// First Esc timestamp for opening history edit on double-Esc.
    pub pending_esc_ms: Option<u128>,
    /// Full prompts backing the history-edit picker.
    pub history_edit_turns: Vec<HistoryEditTurn>,
    /// One-shot composer text applied after the forked session finishes loading.
    pub pending_resume_prefill: Option<(String, String)>,
    /// One-shot notice printed after a session switch lands — a message sent
    /// before the resume is applied would be wiped by the transcript the reply
    /// replaces.
    pub pending_resume_notice: Option<(String, String)>,
    /// Sticky todo panel (above input), latest TodoList state.
    pub todos: Vec<TodoItem>,
    /// Expand sticky todo beyond the collapsed max rows.
    pub todos_expanded: bool,
    /// Live / recent subagents for the sticky strip + `/agents` panel.
    pub subagents: crate::subagents::SubagentStore,
    /// Overlay browser for subagent detail (`/agents`).
    pub subagents_panel: Option<crate::subagents::SubagentsPanelState>,
    /// When set, the message area renders this subagent's event log instead of
    /// the main session transcript. Activated by pressing Enter in the
    /// `/agents` panel; deactivated by switching back to the main tab.
    pub active_subagent_view: Option<String>,
    /// Toggleable full-screen BTW surface, advertised beside the git badge.
    pub btw: crate::panes::BtwPanelState,
    /// Active model alias (best-effort).
    pub model_alias: Option<String>,
    /// Effective context window of the active model, as reported by the server
    /// (`UsageUpdate.context_window` / session payload). The TUI never sizes
    /// the context ring from its own config copy when the server has spoken.
    pub context_window: Option<u64>,
    /// Git badge for `working_dir`, polled from `workspace.git_status`. The
    /// probe runs on the server so a remote workspace is measured where it
    /// lives rather than by a local `git -C` on a path that does not exist.
    pub git_badge: Option<crate::git_badge::GitBadge>,
    /// Workspace the cached badge describes; a change clears it.
    pub git_badge_workspace: Option<std::path::PathBuf>,
    /// The effective sandbox mode of the server running the session
    /// (`disabled` / `process` / `workspace`), as reported by `runtime.status`.
    ///
    /// The footer badge reads this instead of `config.sandbox.mode`: a
    /// `--connect` / SSH session is confined by the *server's* sandbox, and
    /// `auto` resolves differently per platform (`workspace` on unix,
    /// `process` on Windows) — a client-side copy would describe the client's
    /// machine, and would be wrong after a `/reload` that lowered the mode.
    pub sandbox_mode: Option<String>,
    /// The effort the session will actually ask for, as resolved by the server
    /// (session override → model `default_effort` → global `[thinking]` →
    /// adaptive default). `None` when thinking is off, or when the server has
    /// not reported yet; the TUI never re-derives it from its own config copy,
    /// which would drift after a reload or a model switch.
    pub thinking_effort: Option<String>,
    /// Directories the server granted this session beyond its workspace root
    /// (`session.add_dir` / `/add-dir`). Server-authoritative: the TUI never
    /// widens its own path policy.
    pub extra_dirs: Vec<String>,
    /// Current session goal snapshot (None = no goal). Drives the footer
    /// goal indicator; updated from GoalUpdated events + resume payloads.
    pub goal: Option<crate::chrome::GoalIndicator>,
    /// Completion-judge verdicts for the current session (newest last).
    pub goal_judge_records: Vec<crate::goal_judge_view::GoalJudgeRecordView>,
    pub judge_chat_log: Vec<crate::goal_judge_view::JudgeChatEntry>,
    pub judge_chat_input: String,
    pub judge_chat_pending: bool,
    /// Whether the judge-records popup is open.
    pub goal_judge_panel_open: bool,
    /// Click hit-rect of the footer goal chip: (row, start_col, end_col).
    /// Refreshed every footer render; None when no chip is drawn.
    pub footer_goal_chip: Option<(u16, u16, u16)>,
    /// Streaming cursor for live assistant deltas.
    pub stream_cursor: crate::streaming::StreamingCursor,
    /// Multi-session tab strip (chrome).
    pub tab_strip: TabStrip,
    /// Compact status model for chrome / footer sync.
    pub status_bar: StatusBarModel,
    /// Workspace sessions for footer strip + empty-input Tab cycling.
    pub workspace_sessions: crate::chrome::WorkspaceSessionStrip,
    /// Sessions whose tab was closed in this window (Ctrl-D). Guards against
    /// stale `sessions.list` responses (raced with the follow-up session
    /// switch) resurrecting the closed indicator in the footer strip.
    pub closed_tab_ids: std::collections::HashSet<String>,
    /// Ephemeral Tab group for this TUI window (`/new` siblings). Not persisted.
    pub open_session_group: Vec<String>,
    /// Preview pane while `/sessions` list is open.
    pub session_picker_preview: Option<SessionPickerPreview>,
    /// Unfiltered session records backing the current/all-workspace picker scopes.
    pub session_picker_entries: Vec<SessionPickerEntry>,
    /// False = current workspace only; true = sessions from every known workspace.
    pub session_picker_all_workspaces: bool,
    /// Pending delete confirmation inside `/sessions` (default = No).
    pub session_delete_confirm: Option<SessionDeleteConfirm>,
    /// When true, show the session picker on the first UI tick (used by `-r` without id).
    pub startup_session_picker: bool,
    /// In-flight non-blocking session switch context (last selection wins).
    pub resume_switch: Option<ResumeSwitchCtx>,
    /// Session event router (controllers).
    pub event_router: SessionEventRouter,
    /// Ctrl-F transcript search overlay.
    pub search: SearchState,
    /// Show activity side hints in footer when streaming.
    pub last_tool_name: Option<String>,
    /// Message index to highlight (from search).
    pub highlight_message: Option<usize>,
    /// Latest plan.md snapshot; while `plan_mode` is on, TUI locks scroll to this doc.
    pub plan_document: Option<PlanDocument>,
    /// Transcript plan.md block collapsed? Plan messages render as one summary
    /// line unless expanded (Ctrl-O / click), matching tool-output folding.
    pub plan_transcript_collapsed: bool,
    /// A click makes the plan block independent from the global Ctrl-O mode.
    pub plan_transcript_overridden: bool,
    /// Jump once to the top of the focused plan after it appears / is replaced.
    pub plan_scroll_to_top: bool,
    /// Wall-clock start of the active agent turn (for tool-history duration).
    pub turn_started_at: Option<std::time::Instant>,
    /// `approx_tokens` snapshot at turn start (for delta in tool-history).
    pub tokens_at_turn_start: u64,
    /// UI locale for overview strings (English today).
    pub locale: crate::i18n::Locale,
    /// Cached markdown/layout lines for completed transcript messages.
    pub render_cache: crate::render_cache::RenderCache,
    /// Cached stable transcript layout; streaming keeps the active tail separate.
    pub transcript_layout_cache: crate::render_cache::TranscriptLayoutCache,
    /// Older transcript pages still loading after a lazy resume.
    pub history_loading: bool,
    /// Absolute index of the oldest message currently shown (for prepend pages).
    pub history_oldest_index: Option<usize>,
    /// Total message count known from the last resume/history response.
    pub history_total: Option<usize>,
    /// Per-session draft / scroll / search state (survives switches).
    pub session_views: std::collections::HashMap<String, crate::session_view::SessionViewState>,
    /// Full runtime state for inactive sessions opened in this TUI.
    pub session_runtime_states: std::collections::HashMap<String, SessionRuntimeState>,
    /// Agent events received while their session is not focused.
    pub background_session_events:
        std::collections::HashMap<String, std::collections::VecDeque<AgentEvent>>,
    /// Serialized byte estimate parallel to `background_session_events`.
    pub background_session_event_bytes: std::collections::HashMap<String, usize>,
    /// Debounced `/sessions` preview target.
    pub preview_debounce: Option<PreviewDebounce>,
    /// Debounced `@` file completion request (avoids sync walks on every key).
    pub file_complete_debounce: Option<FileCompleteDebounce>,
    /// LRU cache of session.preview JSON payloads.
    pub preview_cache: crate::session_view::PreviewLru,
    /// Queued prompts waiting for the current turn to finish.
    pub prompt_queue: crate::prompt_queue::PromptQueue,
    /// When session is busy, Enter queues by default (Ctrl-S steers immediately).
    pub queue_when_busy: bool,
    /// Last session-switch latency samples (ms) for regression awareness.
    pub last_switch_metrics: Option<SessionSwitchMetrics>,
    /// Cumulative token usage for the active session (server-authoritative).
    pub usage_session: SessionUsageTotals,
    /// Server-authoritative per-model/per-location cumulative usage for the
    /// active session, keyed by `(model, location)`.
    pub usage_by_model: BTreeMap<(String, String), kkagent_protocol::ModelUsageEntry>,
    /// Recent per-turn usage samples for `/usage`.
    pub usage_turns: Vec<TurnUsageSample>,
    /// Most recent single LLM call's usage (context-size anchor + cache stats
    /// for the "Latest request" section in `/usage`).
    pub last_step_usage: Option<kkagent_protocol::TokenUsage>,
    /// Server-authoritative per-part context breakdown (system/tools/…) for
    /// the active session.
    pub context_breakdown: Option<kkagent_protocol::ContextBreakdownInfo>,
    /// Transient copy feedback shown for 1.5s after a successful copy.
    pub copy_toast: Option<CopyToast>,
}

#[derive(Debug, Clone)]
pub struct CopyToast {
    pub message: String,
    pub until: std::time::Instant,
}

#[derive(Debug, Clone, Copy)]
pub struct ClickRecord {
    pub at: crate::selection::CellPos,
    pub when: std::time::Instant,
    pub count: u8,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionUsageTotals {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_creation_tokens: u64,
    pub cache_read_tokens: u64,
    pub steps: u64,
    pub turns: u64,
    /// Provider semantics of `input_tokens`: `Some(false)` = Anthropic
    /// (excludes cache buckets), `Some(true)` = OpenAI/Gemini (includes them),
    /// `None` = unknown — use heuristic (`cache_creation > 0` → add buckets).
    pub input_includes_cache: Option<bool>,
}

#[derive(Debug, Clone)]
pub struct TurnUsageSample {
    pub model: Option<String>,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_creation_tokens: u64,
    pub cache_read_tokens: u64,
    /// Provider semantics of `input_tokens` for this turn's provider.
    pub input_includes_cache: Option<bool>,
    pub duration_ms: u64,
}

#[derive(Debug, Clone)]
pub struct SessionRuntimeState {
    pub messages: Vec<DisplayMessage>,
    pub status: SessionStatus,
    pub permission_mode: PermissionMode,
    pub plan_mode: bool,
    pub working_dir: std::path::PathBuf,
    pub mode: AppMode,
    pub thinking_text: String,
    pub thinking_started_at: Option<std::time::Instant>,
    pub active_assistant_message: Option<usize>,
    /// Last provider-reported context size; `0` until one arrives.
    pub approx_tokens: u64,
    pub approval_queue: std::collections::VecDeque<PendingApproval>,
    pub todos: Vec<TodoItem>,
    pub subagents: crate::subagents::SubagentStore,
    pub model_alias: Option<String>,
    pub context_window: Option<u64>,
    pub git_badge: Option<crate::git_badge::GitBadge>,
    pub git_badge_workspace: Option<std::path::PathBuf>,
    pub thinking_effort: Option<String>,
    pub extra_dirs: Vec<String>,
    pub acp_agent_info: Option<AcpAgentInfo>,
    pub goal: Option<crate::chrome::GoalIndicator>,
    pub last_tool_name: Option<String>,
    pub plan_document: Option<PlanDocument>,
    pub plan_scroll_to_top: bool,
    pub plan_transcript_collapsed: bool,
    pub plan_transcript_overridden: bool,
    pub turn_started_at: Option<std::time::Instant>,
    pub tokens_at_turn_start: u64,
    pub history_oldest_index: Option<usize>,
    pub history_total: Option<usize>,
    pub prompt_queue: crate::prompt_queue::PromptQueue,
    pub usage_session: SessionUsageTotals,
    pub usage_by_model: BTreeMap<(String, String), kkagent_protocol::ModelUsageEntry>,
    pub usage_turns: Vec<TurnUsageSample>,
    /// Most recent single LLM call's usage (server-authoritative snapshot
    /// `last_step_usage`); powers the "Latest request" section in `/usage`.
    pub last_step_usage: Option<kkagent_protocol::TokenUsage>,
    pub context_breakdown: Option<kkagent_protocol::ContextBreakdownInfo>,
    pub copy_toast: Option<CopyToast>,
    pub click_history: Vec<ClickRecord>,
}

impl SessionRuntimeState {
    fn capture(state: &AppState) -> Self {
        Self {
            messages: state.messages.clone(),
            status: state.status,
            permission_mode: state.permission_mode,
            plan_mode: state.plan_mode,
            working_dir: state.working_dir.clone(),
            mode: if state.mode == AppMode::Btw {
                if state.plan_mode {
                    AppMode::Plan
                } else {
                    AppMode::Normal
                }
            } else {
                state.mode.clone()
            },
            thinking_text: state.thinking_text.clone(),
            thinking_started_at: state.thinking_started_at,
            active_assistant_message: state.active_assistant_message,
            approx_tokens: state.approx_tokens,
            approval_queue: state.approval_queue.clone(),
            todos: state.todos.clone(),
            subagents: state.subagents.clone(),
            model_alias: state.model_alias.clone(),
            context_window: state.context_window,
            git_badge: state.git_badge.clone(),
            git_badge_workspace: state.git_badge_workspace.clone(),
            thinking_effort: state.thinking_effort.clone(),
            extra_dirs: state.extra_dirs.clone(),
            acp_agent_info: state.acp_agent_info.clone(),
            goal: state.goal.clone(),
            last_tool_name: state.last_tool_name.clone(),
            plan_document: state.plan_document.clone(),
            plan_scroll_to_top: state.plan_scroll_to_top,
            plan_transcript_collapsed: state.plan_transcript_collapsed,
            plan_transcript_overridden: state.plan_transcript_overridden,
            turn_started_at: state.turn_started_at,
            tokens_at_turn_start: state.tokens_at_turn_start,
            history_oldest_index: state.history_oldest_index,
            history_total: state.history_total,
            prompt_queue: state.prompt_queue.clone(),
            usage_session: state.usage_session.clone(),
            usage_by_model: state.usage_by_model.clone(),
            usage_turns: state.usage_turns.clone(),
            last_step_usage: state.last_step_usage.clone(),
            context_breakdown: state.context_breakdown.clone(),
            copy_toast: state.copy_toast.clone(),
            click_history: state.click_history.clone(),
        }
    }

    fn restore(self, state: &mut AppState) {
        state.messages = self.messages;
        state.status = self.status;
        state.permission_mode = self.permission_mode;
        state.plan_mode = self.plan_mode;
        state.working_dir = self.working_dir;
        state.mode = self.mode;
        state.thinking_text = self.thinking_text;
        state.thinking_started_at = self.thinking_started_at;
        state.active_assistant_message = self.active_assistant_message;
        state.approx_tokens = self.approx_tokens;
        state.approval_queue = self.approval_queue;
        state.todos = self.todos;
        state.subagents = self.subagents;
        state.model_alias = self.model_alias;
        state.context_window = self.context_window;
        state.git_badge = self.git_badge;
        state.git_badge_workspace = self.git_badge_workspace;
        state.thinking_effort = self.thinking_effort;
        state.extra_dirs = self.extra_dirs;
        state.acp_agent_info = self.acp_agent_info;
        state.goal = self.goal;
        state.last_tool_name = self.last_tool_name;
        state.plan_document = self.plan_document;
        state.plan_scroll_to_top = self.plan_scroll_to_top;
        state.plan_transcript_collapsed = self.plan_transcript_collapsed;
        state.plan_transcript_overridden = self.plan_transcript_overridden;
        state.turn_started_at = self.turn_started_at;
        state.tokens_at_turn_start = self.tokens_at_turn_start;
        state.history_loading = false;
        state.history_oldest_index = self.history_oldest_index;
        state.history_total = self.history_total;
        state.prompt_queue = self.prompt_queue;
        state.usage_session = self.usage_session;
        state.usage_by_model = self.usage_by_model;
        state.usage_turns = self.usage_turns;
        state.last_step_usage = self.last_step_usage;
        state.context_breakdown = self.context_breakdown;
        state.copy_toast = self.copy_toast;
        state.click_history = self.click_history;
        state.stream_cursor = crate::streaming::StreamingCursor::default();
        state.render_cache.invalidate_all();
        state.transcript_layout_cache.invalidate();
        state.status_bar.cache_hit = None;
        state.apply_tool_output_mode();
        state.tool_expand_hits.clear();
        state.pending_tool_click_anchor = None;
    }
}

#[derive(Debug, Clone)]
pub struct SessionSwitchMetrics {
    pub target: String,
    /// Time until footer “switching…” / job notice is visible.
    pub first_feedback_ms: u64,
    /// Time until target transcript is applied.
    pub visible_ms: u64,
}

#[derive(Debug, Clone)]
pub enum StripAction {
    Switch(String),
    Cycle(i8),
}

#[derive(Debug, Clone)]
pub struct PreviewDebounce {
    pub session_id: String,
    pub due_at: std::time::Instant,
}

#[derive(Debug, Clone)]
pub struct FileCompleteDebounce {
    pub token_start: usize,
    pub query: String,
    pub quoted: bool,
    pub due_at: std::time::Instant,
}

#[derive(Debug, Clone)]
pub struct PlanDocument {
    pub path: String,
    pub content: String,
}

#[derive(Debug, Clone)]
pub struct SlashMenuState {
    pub items: Vec<SlashSuggestion>,
    pub selected: usize,
}

#[derive(Debug, Clone)]
pub struct FileMenuState {
    pub items: Vec<crate::pi::autocomplete::CompletionItem>,
    pub selected: usize,
    /// Byte offset of the `@` that started this token.
    pub token_start: usize,
    pub query: String,
    pub quoted: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ListPickerKind {
    Model,
    /// Decide whether fallback remains enabled when primary equals global fallback.
    FallbackDecision,
    /// Select a session-specific fallback model.
    FallbackModel,
    Session,
    Permission,
    /// Toggle skills on/off (Enter toggles, Esc goes back).
    SkillManage,
    /// Toggle MCP servers on/off (Enter toggles, Esc goes back).
    McpManage,
    /// Top-level settings menu (`/config`).
    Config,
    /// Pick an LLM provider, then drill into its models (`/provider`).
    Provider,
    /// Thinking effort levels (`/effort`).
    Effort,
    /// Browse-only key/value rows (status / auth / flags / plugins / info).
    Browse,
    /// Session usage panel (`/usage`); `__turns__` row drills into per-turn detail.
    Usage,
    /// Per-turn usage detail (submenu of `/usage`).
    UsageTurns,
    /// Cross-session token history from the durable store (submenu of `/usage`).
    UsageHistory,
    /// Slash command catalogue (`/help`).
    Help,
    /// Prompt templates (`/prompts`).
    Prompts,
    /// Swarm mode actions (`/swarm`).
    Swarm,
    /// Select an earlier user prompt, fork before it, and edit the prompt.
    HistoryEdit,
    PluginHome,
    PluginInstalled,
    PluginInstalledDetail,
    PluginMarketplaces,
    PluginMarketplaceEntries,
    PluginMarketplaceDetail,
    PluginConfirm,
    /// Scheduled jobs (`/cron`).
    Cron,
    /// Single cron job details + delete action.
    CronDetail,
    /// Confirm deleting a cron job.
    CronConfirm,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginPromptKind {
    AddMarketplace,
    InstallSource,
}

#[derive(Debug, Clone)]
pub struct PluginPromptState {
    pub kind: PluginPromptKind,
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryEditTurn {
    pub turn_index: usize,
    pub message_index: usize,
    pub text: String,
    /// When set, this turn belongs to an archived parent session (pre-compaction).
    pub source_session_id: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ListPickerItem {
    pub id: String,
    pub label: String,
    pub detail: String,
}

#[derive(Debug, Clone)]
pub struct SessionPickerEntry {
    pub item: ListPickerItem,
    pub workspace: String,
    pub same_workspace: bool,
}

#[derive(Debug, Clone)]
pub struct SessionPickerPreview {
    pub session_id: String,
    /// Normal transcript bubbles shown in the main message area while browsing.
    pub messages: Vec<DisplayMessage>,
}

#[derive(Debug, Clone)]
pub struct SessionDeleteConfirm {
    pub session_id: String,
    pub label: String,
    /// 0 = No (default), 1 = Yes
    pub selected: usize,
    /// true = permanently delete history; false = close TUI tab only.
    pub permanent: bool,
    /// Session is currently busy (running / waiting).
    pub busy: bool,
}

/// Dialog when quitting while an agent turn is still running.
#[derive(Debug, Clone)]
pub struct QuitDialogState {
    /// 0 = Terminate, 1 = Background, 2 = Cancel
    pub selected: usize,
}

#[derive(Debug, Clone)]
pub struct ResumeSwitchCtx {
    pub target: String,
    pub leaving_id: Option<String>,
    /// A disposable blank session is removed only after the target has loaded.
    pub discard_leaving_id: Option<String>,
    pub started_at: std::time::Instant,
}

#[derive(Debug, Clone)]
pub struct ListPickerState {
    pub kind: ListPickerKind,
    pub title: String,
    pub items: Vec<ListPickerItem>,
    pub selected: usize,
    /// Optional fuzzy filter (used by `/sessions`).
    pub filter: String,
    /// Unfiltered source items for session search.
    pub all_items: Vec<ListPickerItem>,
}

#[derive(Debug, Clone)]
pub struct TaskInfo {
    pub task_id: String,
    pub description: String,
    pub command: String,
    /// Elapsed seconds as of `fetched_at` — combine with `fetched_at.elapsed()`
    /// at render time so the panel ticks instead of freezing between polls
    /// (issues/bash_background_issues.md #7 point 1).
    pub elapsed_secs: u64,
    pub fetched_at: std::time::Instant,
    /// `running` | `complete` | `failed` | `timedout` | `cancelled`
    pub status: String,
    pub running: bool,
}

impl TaskInfo {
    /// Live elapsed seconds, extrapolated from the last fetch using the
    /// client's own monotonic clock (no server round trip needed to tick).
    pub fn live_elapsed_secs(&self) -> u64 {
        if self.running {
            self.elapsed_secs + self.fetched_at.elapsed().as_secs()
        } else {
            self.elapsed_secs
        }
    }
}

#[derive(Debug, Clone)]
pub struct TaskDetailState {
    pub task_id: String,
    pub status: String,
    pub running: bool,
    pub exit_code: Option<i64>,
    pub description: String,
    pub command: String,
    pub elapsed_secs: u64,
    pub fetched_at: std::time::Instant,
    pub output: String,
    /// Absolute path of the on-disk append log (empty when unavailable).
    pub log_path: String,
    /// Lines scrolled down from the top of the wrapped output. Ignored while
    /// [`Self::follow_bottom`] is true (renderer pins to the end).
    pub scroll: u16,
    /// When true, the view stays pinned to the newest output on each
    /// refresh; cleared the moment the user scrolls up manually, and
    /// re-armed by scrolling all the way back down (issues/bash_background_issues.md #7 point 3).
    pub follow_bottom: bool,
}

impl TaskDetailState {
    pub fn live_elapsed_secs(&self) -> u64 {
        if self.running {
            self.elapsed_secs + self.fetched_at.elapsed().as_secs()
        } else {
            self.elapsed_secs
        }
    }

    /// Move the detail view by `delta` lines (negative = up). Resolves the
    /// follow-bottom pin to a real offset first so ↑ / PgUp actually leave
    /// the bottom instead of stuck on a `u16::MAX` sentinel.
    pub fn nudge_scroll(&mut self, delta: i32, max_scroll: u16) {
        let current = if self.follow_bottom {
            max_scroll
        } else {
            self.scroll.min(max_scroll)
        };
        let next = if delta <= 0 {
            current.saturating_sub(delta.unsigned_abs() as u16)
        } else {
            current.saturating_add(delta as u16).min(max_scroll)
        };
        self.scroll = next;
        self.follow_bottom = next >= max_scroll;
    }
}

#[derive(Debug, Clone)]
pub struct TasksPanelState {
    pub tasks: Vec<TaskInfo>,
    pub selected: usize,
    /// When set, the panel shows this job's scrolling output view.
    pub detail: Option<TaskDetailState>,
}

#[derive(Debug, Clone)]
pub struct DisplayMessage {
    pub role: MessageRole,
    pub content: String,
    pub thinking: Option<String>,
    /// Wall-clock time spent streaming `thinking` (summed over blocks); `None`
    /// for transcripts restored from disk.
    pub thinking_ms: Option<u64>,
    /// A mouse click makes this thinking block independent from the global
    /// Ctrl-O mode: `Some(true)` = expanded, `Some(false)` = collapsed.
    pub thinking_expanded: Option<bool>,
    /// Click overrides for auto-folded runs of adjacent foldable items that
    /// *start* in this message, keyed by the leader slot (see `fold::MemberSlot`).
    pub group_overrides: Vec<(usize, bool)>,
    /// Chronological assistant segments (text + tools interleaved by event order).
    pub parts: Vec<DisplayPart>,
    /// Legacy parallel list — kept empty for new assistant bubbles; resume may fill both.
    pub tool_calls: Vec<DisplayToolCall>,
    /// Delivery lifecycle for user prompts (ignored for other roles).
    pub delivery: crate::prompt_queue::DeliveryState,
    /// Client idempotency key used when sending this user prompt.
    pub idempotency_key: Option<String>,
}

#[derive(Debug, Clone)]
pub enum DisplayPart {
    Text(String),
    Tool(DisplayToolCall),
    /// Collapsed tool-call history between formal assistant outputs (after turn end).
    ToolHistory(ToolHistorySummary),
    /// kimi-style skill activation card (`▶ Activated skill: name`).
    SkillActivation {
        name: String,
        args: Option<String>,
    },
    /// Foldable compaction history entry — shows pre-compaction messages when expanded.
    CompactionHistory(CompactionHistorySummary),
}

#[derive(Debug, Clone)]
pub struct CompactionHistorySummary {
    pub compacted_count: u32,
    pub archive_session_id: Option<String>,
    pub expanded: bool,
    /// A mouse click makes this item independent from the global Ctrl-O mode.
    pub user_overridden: bool,
    pub messages: Vec<DisplayMessage>,
}

#[derive(Debug, Clone)]
pub struct ToolHistorySummary {
    pub tool_count: u32,
    pub duration_ms: u64,
    pub tokens: u64,
    pub expanded: bool,
    /// A mouse click makes this item independent from the global Ctrl-O mode.
    pub user_overridden: bool,
    pub tools: Vec<DisplayToolCall>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolExpandTarget {
    Part {
        message: usize,
        part: usize,
    },
    Legacy {
        message: usize,
        tool: usize,
    },
    /// Transcript plan.md block (summary line ↔ full document box).
    Plan {
        message: usize,
    },
    /// Compaction history fold/expand toggle.
    Compaction {
        message: usize,
        part: usize,
    },
    /// Finished thinking block (one-line summary ↔ full reasoning).
    Thinking {
        message: usize,
    },
    /// Header of an auto-folded run of adjacent foldable items. `expanded` is
    /// the state the header was drawn in, so a click flips exactly that.
    Group {
        message: usize,
        slot: usize,
        expanded: bool,
    },
    /// One tool inside an expanded tool-history overview.
    HistoryTool {
        message: usize,
        part: usize,
        tool: usize,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToolExpandHit {
    /// Absolute visual transcript line, before viewport scrolling.
    pub line: usize,
    pub target: ToolExpandTarget,
}

impl DisplayMessage {
    /// The user's click override for the fold group led by `slot`, if any.
    pub fn group_override(&self, slot: usize) -> Option<bool> {
        self.group_overrides
            .iter()
            .find(|(candidate, _)| *candidate == slot)
            .map(|(_, expanded)| *expanded)
    }

    pub fn set_group_override(&mut self, slot: usize, expanded: bool) {
        match self
            .group_overrides
            .iter_mut()
            .find(|(candidate, _)| *candidate == slot)
        {
            Some(entry) => entry.1 = expanded,
            None => self.group_overrides.push((slot, expanded)),
        }
    }

    /// Merge a flushed thinking block into this message, adding its streaming
    /// time to the running total used by the collapsed summary line.
    pub fn attach_thinking(&mut self, text: String, elapsed_ms: Option<u64>) {
        if text.is_empty() {
            return;
        }
        match self.thinking.as_mut() {
            Some(existing) => {
                if !existing.is_empty() && !existing.ends_with('\n') {
                    existing.push('\n');
                }
                existing.push_str(&text);
            }
            None => self.thinking = Some(text),
        }
        if let Some(ms) = elapsed_ms {
            self.thinking_ms = Some(self.thinking_ms.unwrap_or(0).saturating_add(ms));
        }
    }

    /// A fresh assistant bubble carrying the buffered thinking and how long it
    /// streamed.
    ///
    /// Both the main transcript and the subagent view open a new bubble this
    /// way; the eight-field literal (and the `thinking_ms` bookkeeping beside
    /// it) was repeated per event arm, which is how the subagent fold ended up
    /// without a `thinking_ms` at all.
    pub fn assistant(thinking: String, thinking_ms: Option<u64>) -> Self {
        let has_thinking = !thinking.is_empty();
        Self {
            role: MessageRole::Assistant,
            content: String::new(),
            thinking: has_thinking.then_some(thinking),
            thinking_ms: if has_thinking { thinking_ms } else { None },
            parts: Vec::new(),
            tool_calls: Vec::new(),
            delivery: crate::prompt_queue::DeliveryState::Sent,
            idempotency_key: None,
            thinking_expanded: None,
            group_overrides: Vec::new(),
        }
    }

    pub fn append_assistant_text(&mut self, text: &str) {
        if let Some(DisplayPart::Text(existing)) = self.parts.last_mut() {
            existing.push_str(text);
        } else {
            self.parts.push(DisplayPart::Text(text.to_string()));
        }
        // Keep content mirror for export / simple searches.
        self.content.push_str(text);
    }

    pub fn push_tool(&mut self, tc: DisplayToolCall) {
        self.parts.push(DisplayPart::Tool(tc));
    }

    pub fn find_tool_by_id_mut(&mut self, tool_call_id: &str) -> Option<&mut DisplayToolCall> {
        for part in self.parts.iter_mut().rev() {
            match part {
                DisplayPart::Tool(tc) if tc.id == tool_call_id => return Some(tc),
                DisplayPart::ToolHistory(hist) => {
                    if let Some(tc) = hist.tools.iter_mut().find(|t| t.id == tool_call_id) {
                        return Some(tc);
                    }
                }
                _ => {}
            }
        }
        self.tool_calls.iter_mut().find(|t| t.id == tool_call_id)
    }

    pub fn find_tool_for_result_mut(
        &mut self,
        tool_call_id: &str,
        tool_name: &str,
    ) -> Option<&mut DisplayToolCall> {
        #[derive(Clone, Copy)]
        enum Loc {
            Part(usize),
            Hist { part: usize, tool: usize },
            Legacy(usize),
        }
        let mut loc: Option<Loc> = None;
        if !tool_call_id.is_empty() {
            for (i, part) in self.parts.iter().enumerate().rev() {
                match part {
                    DisplayPart::Tool(tc) if tc.id == tool_call_id => {
                        loc = Some(Loc::Part(i));
                        break;
                    }
                    DisplayPart::ToolHistory(hist) => {
                        if let Some(j) = hist.tools.iter().position(|t| t.id == tool_call_id) {
                            loc = Some(Loc::Hist { part: i, tool: j });
                            break;
                        }
                    }
                    _ => {}
                }
            }
            if loc.is_none() {
                if let Some(i) = self.tool_calls.iter().position(|t| t.id == tool_call_id) {
                    loc = Some(Loc::Legacy(i));
                }
            }
        }
        if loc.is_none() {
            for (i, part) in self.parts.iter().enumerate().rev() {
                if let DisplayPart::Tool(tc) = part {
                    if tc.name == tool_name && tc.output.is_none() {
                        loc = Some(Loc::Part(i));
                        break;
                    }
                }
            }
        }
        if loc.is_none() {
            if let Some(i) = self
                .tool_calls
                .iter()
                .rposition(|t| t.name == tool_name && t.output.is_none())
            {
                loc = Some(Loc::Legacy(i));
            }
        }
        match loc? {
            Loc::Part(i) => match self.parts.get_mut(i)? {
                DisplayPart::Tool(tc) => Some(tc),
                _ => None,
            },
            Loc::Hist { part, tool } => match self.parts.get_mut(part)? {
                DisplayPart::ToolHistory(hist) => hist.tools.get_mut(tool),
                _ => None,
            },
            Loc::Legacy(i) => self.tool_calls.get_mut(i),
        }
    }

    pub fn find_pending_tool_mut(&mut self, name: &str) -> Option<&mut DisplayToolCall> {
        for part in self.parts.iter_mut().rev() {
            if let DisplayPart::Tool(tc) = part {
                if tc.name == name && tc.output.is_none() {
                    return Some(tc);
                }
            }
        }
        self.tool_calls
            .iter_mut()
            .rev()
            .find(|t| t.name == name && t.output.is_none())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum MessageRole {
    User,
    Assistant,
    System,
    /// Full plan.md contents shown after WritePlan in plan mode.
    Plan,
    /// Compact skill activation card (not a normal chat bubble).
    Skill,
}

#[derive(Debug, Clone)]
pub struct DisplayToolCall {
    pub id: String,
    pub name: String,
    pub input_summary: String,
    pub output: Option<String>,
    pub is_error: bool,
    /// Structured file changes the server reported for this call
    /// (`ToolResult.changes`). `None`/empty for tools that touch no files, and
    /// for transcript rows replayed without them — renderers then fall back to
    /// the prose output.
    pub changes: Vec<kkagent_protocol::FileChange>,
    pub collapsed: bool,
    /// A mouse click makes this item independent from the global Ctrl-O mode.
    pub user_overridden: bool,
    pub started_at: Option<std::time::Instant>,
    pub stopping: bool,
    /// When set, the scheduler has not started this tool yet.
    pub queued_behind: Option<String>,
}

#[derive(Debug, Clone)]
pub struct TodoItem {
    pub id: String,
    pub content: String,
    pub status: String,
}

impl TodoItem {
    pub(crate) fn is_finished(&self) -> bool {
        matches!(self.status.as_str(), "completed" | "done" | "cancelled")
    }
}

fn all_todos_finished(todos: &[TodoItem]) -> bool {
    !todos.is_empty() && todos.iter().all(TodoItem::is_finished)
}

#[derive(Debug, Clone)]
pub struct ApprovalChoice {
    pub label: String,
    pub decision: kkagent_protocol::ApprovalDecision,
    pub selected_label: String,
    pub requires_feedback: bool,
    pub scope: Option<kkagent_protocol::ApprovalScope>,
}

#[derive(Debug, Clone)]
pub struct PendingApproval {
    pub approval_id: String,
    /// Tool call this approval gates. Its `ToolResult` means the server is no
    /// longer waiting (answered elsewhere, timed out, interrupted).
    pub tool_call_id: String,
    pub tool_name: String,
    pub action: String,
    pub detail: String,
    pub selected: usize,
    pub choices: Vec<ApprovalChoice>,
    pub is_plan_review: bool,
    /// The plan review stays pending on the server while its modal is folded.
    /// This lets users inspect the transcript without accidentally cancelling it.
    pub hidden: bool,
    /// The original ExitPlanMode waiter disappeared with the previous process;
    /// submit through the restart-safe resolver instead of `approval.respond`.
    pub resumed_plan_review: bool,
    pub feedback_mode: bool,
    pub feedback: String,
}

impl PendingApproval {
    pub fn default_tool_choices() -> Vec<ApprovalChoice> {
        vec![
            ApprovalChoice {
                label: "allow once".into(),
                decision: kkagent_protocol::ApprovalDecision::Approved,
                selected_label: "allow once".into(),
                requires_feedback: false,
                scope: Some(kkagent_protocol::ApprovalScope::Once),
            },
            ApprovalChoice {
                label: "allow for turn".into(),
                decision: kkagent_protocol::ApprovalDecision::Approved,
                selected_label: "allow for turn".into(),
                requires_feedback: false,
                scope: Some(kkagent_protocol::ApprovalScope::Turn),
            },
            ApprovalChoice {
                label: "allow for session".into(),
                decision: kkagent_protocol::ApprovalDecision::Approved,
                selected_label: "allow for session".into(),
                requires_feedback: false,
                scope: Some(kkagent_protocol::ApprovalScope::Session),
            },
            ApprovalChoice {
                label: "always allow".into(),
                decision: kkagent_protocol::ApprovalDecision::Approved,
                selected_label: "always allow".into(),
                requires_feedback: false,
                scope: Some(kkagent_protocol::ApprovalScope::Always),
            },
            ApprovalChoice {
                label: "reject".into(),
                decision: kkagent_protocol::ApprovalDecision::Rejected,
                selected_label: "reject".into(),
                requires_feedback: false,
                scope: None,
            },
        ]
    }

    pub fn plan_review_choices(display: &serde_json::Value) -> Vec<ApprovalChoice> {
        let mut choices = Vec::new();
        let options = display
            .get("options")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        if options.len() >= 2 {
            for opt in options {
                let label = opt
                    .get("label")
                    .and_then(|v| v.as_str())
                    .unwrap_or("option")
                    .to_string();
                choices.push(ApprovalChoice {
                    label: label.clone(),
                    decision: kkagent_protocol::ApprovalDecision::Approved,
                    selected_label: label,
                    requires_feedback: false,
                    scope: None,
                });
            }
        } else {
            choices.push(ApprovalChoice {
                label: "执行".into(),
                decision: kkagent_protocol::ApprovalDecision::Approved,
                selected_label: "执行".into(),
                requires_feedback: false,
                scope: None,
            });
        }
        choices.push(ApprovalChoice {
            label: "修改意见".into(),
            decision: kkagent_protocol::ApprovalDecision::Rejected,
            selected_label: "修改意见".into(),
            requires_feedback: true,
            scope: None,
        });
        choices.push(ApprovalChoice {
            label: "拒绝".into(),
            decision: kkagent_protocol::ApprovalDecision::Rejected,
            selected_label: "拒绝".into(),
            requires_feedback: false,
            scope: None,
        });
        choices
    }
}

#[derive(Debug, Clone)]
pub struct PendingQuestion {
    pub question_id: String,
    pub text: String,
    pub options: Vec<(String, String)>, // id, label
    pub allow_free_text: bool,
    pub allow_multiple: bool,
    pub selected: usize,
    pub toggled: Vec<bool>,
    pub free_text: String,
    pub submitting: bool,
}

/// An ACP agent an enabled plugin declares (`transport: "acp"`); it can run a
/// whole session when picked in `/model` (alias `acp:<id>`). Mirrors the
/// `acp_agents` entries of the server's `plugins.list`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcpAgentEntry {
    /// `<plugin>.<name>`: the id inside the `acp:<id>` alias.
    pub id: String,
    /// Short display name, e.g. `cursor`.
    pub agent: String,
    pub description: String,
}

impl AcpAgentEntry {
    /// The model alias that selects this agent.
    pub fn alias(&self) -> String {
        kkagent_config::acp_alias(&self.id)
    }

    /// [`Self::alias`] asking the agent for a thinking level as well.
    pub fn alias_with_effort(&self, effort: Option<&str>) -> String {
        kkagent_config::acp_alias_with_effort(&self.id, effort)
    }
}

/// What the external agent behind an ACP session reported about itself on its
/// last turn (`AgentEvent::AcpAgentState`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AcpAgentInfo {
    /// The agent's display name, as the footer shows it (`cursor`).
    pub agent: String,
    /// The model it runs, as it names it (`claude-sonnet-5-5`).
    pub model: Option<String>,
    /// The thinking level it is on.
    pub thought_level: Option<String>,
    /// The thinking levels it lets a client choose from; empty when it does
    /// not let clients choose at all.
    pub thought_levels: Vec<String>,
}

/// What a thinking level means, for the picker of an ACP agent.
fn acp_effort_detail(level: &str) -> &'static str {
    match level {
        "none" => "no reasoning tokens",
        "minimal" => "barely any reasoning",
        "low" => "light reasoning",
        "medium" => "balanced",
        "high" => "deep reasoning",
        "xhigh" => "extra-deep reasoning",
        "max" => "maximum reasoning",
        _ => "",
    }
}

/// Why `/effort` can do nothing for an ACP agent that offers no thinking
/// level to choose from.
fn acp_no_thinking_choice(agent: &str, info: Option<&AcpAgentInfo>) -> String {
    let on = info
        .and_then(|info| info.thought_level.as_deref())
        .map(|level| format!(" (it is on '{level}')"))
        .unwrap_or_default();
    format!(
        "The {agent} agent does not let clients choose a thinking level{on}; \
         change it in the agent's own settings."
    )
}

/// The alias to use for a model the user picked: re-picking the ACP agent a
/// session already runs on keeps the thinking level asked of it.
fn keep_acp_effort(current: Option<&str>, picked: String) -> String {
    let Some(current) = current else {
        return picked;
    };
    let same_agent = matches!(
        (
            kkagent_config::acp_agent_id(current),
            kkagent_config::acp_agent_id(&picked)
        ),
        (Some(a), Some(b)) if a == b
    );
    match kkagent_config::acp_alias_effort(current) {
        Some(effort) if same_agent && kkagent_config::acp_alias_effort(&picked).is_none() => {
            kkagent_config::acp_alias_with_effort(
                kkagent_config::acp_agent_id(&picked).unwrap_or_default(),
                Some(effort),
            )
        }
        _ => picked,
    }
}

/// How the argument of `/model <arg>` resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ModelArg {
    /// A configured `[models]` alias.
    Configured(String),
    /// The alias (`acp:<id>`) of an ACP agent a plugin offers.
    Acp(String),
    /// A short agent name shared by several ACP agents (their aliases).
    Ambiguous(Vec<String>),
    Unknown,
}

/// Short display name of the ACP agent behind `alias` (`acp:kk-cursor-agent.cursor`
/// → `cursor`): the name the plugin lists it under, else the part of the id
/// after the plugin name. `None` when `alias` is not an ACP alias.
pub(crate) fn acp_agent_display_name(agents: &[AcpAgentEntry], alias: &str) -> Option<String> {
    let id = kkagent_config::acp_agent_id(alias)?;
    if let Some(agent) = agents.iter().find(|agent| agent.id == id) {
        return Some(agent.agent.clone());
    }
    Some(id.split_once('.').map_or(id, |(_, name)| name).to_string())
}

/// One-line blurb of an ACP agent for the model picker: the first sentence or
/// clause of the plugin's description (written for the delegating model, so
/// it tends to run long), at most 72 characters.
fn acp_agent_blurb(description: &str) -> String {
    const MAX_CHARS: usize = 72;
    let line = description.trim().lines().next().unwrap_or_default();
    let end = [". ", ": "]
        .iter()
        .filter_map(|separator| line.find(separator))
        .min()
        .unwrap_or(line.len());
    let clause = line[..end].trim().trim_end_matches('.');
    if clause.chars().count() <= MAX_CHARS {
        return clause.to_string();
    }
    let mut cut: String = clause.chars().take(MAX_CHARS - 1).collect();
    cut.push('…');
    cut
}

/// The ACP agents in a `plugins.list` result (disabled plugins list none).
fn acp_agents_from_plugins_list(data: &serde_json::Value) -> Vec<AcpAgentEntry> {
    let mut agents = Vec::new();
    let plugins = data.get("plugins").and_then(|v| v.as_array());
    for plugin in plugins.into_iter().flatten() {
        if !plugin
            .get("enabled")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        {
            continue;
        }
        let list = plugin
            .get("acp_agents")
            .or_else(|| plugin.get("acpAgents"))
            .and_then(|v| v.as_array());
        for entry in list.into_iter().flatten() {
            let text = |key: &str| {
                entry
                    .get(key)
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
            };
            let Some(id) = text("id") else {
                continue;
            };
            let agent = text("agent")
                .or_else(|| text("name"))
                .map(str::to_string)
                .or_else(|| acp_agent_display_name(&[], &kkagent_config::acp_alias(id)))
                .unwrap_or_else(|| id.to_string());
            agents.push(AcpAgentEntry {
                id: id.to_string(),
                agent,
                description: text("description").unwrap_or_default().to_string(),
            });
        }
    }
    agents.sort_by(|a, b| a.id.cmp(&b.id));
    agents.dedup_by(|a, b| a.id == b.id);
    agents
}

impl AppState {
    pub fn new(permission_mode: PermissionMode, plan_mode: bool) -> Self {
        let working_dir = std::env::current_dir()
            .ok()
            .and_then(|path| std::fs::canonicalize(path).ok())
            .unwrap_or_else(|| std::path::PathBuf::from("."));
        Self {
            messages: Vec::new(),
            input: InputState::new(),
            status: SessionStatus::Idle,
            permission_mode,
            plan_mode,
            session_id: None,
            primary_workspace: working_dir.clone(),
            working_dir: working_dir.clone(),
            mode: if plan_mode {
                AppMode::Plan
            } else {
                AppMode::Normal
            },
            should_quit: false,
            quit_confirm: false,
            quit_dialog: None,
            thinking_text: String::new(),
            thinking_started_at: None,
            active_assistant_message: None,
            scroll_up: 0,
            content_lines: 0,
            viewport_height: 0,
            follow_bottom: true,
            prev_content_lines: None,
            message_line_starts: Vec::new(),
            tool_output_expanded: false,
            tool_expand_hits: Vec::new(),
            pending_tool_click_anchor: None,
            transcript_area: ratatui::layout::Rect::default(),
            footer_area: ratatui::layout::Rect::default(),
            session_strip_hits: Vec::new(),
            session_strip_origin_x: 0,
            pending_strip_action: None,
            strip_hover_title: None,
            select_rows: Vec::new(),
            selection: None,
            selection_dragging: false,
            last_mouse: None,
            click_history: Vec::new(),
            input_area: ratatui::layout::Rect::default(),
            input_content_width: 0,
            input_scroll: 0,
            input_dragging: false,
            composer_click: None,
            approx_tokens: 0,
            approval_pending: None,
            btw_hid_approval: false,
            approval_queue: std::collections::VecDeque::new(),
            parked_approvals: std::collections::HashMap::new(),
            question_pending: None,
            parked_questions: std::collections::HashMap::new(),
            slash_menu: None,
            skill_slash_commands: Vec::new(),
            skill_command_map: std::collections::HashMap::new(),
            plugin_slash_commands: Vec::new(),
            plugin_command_templates: std::collections::HashMap::new(),
            acp_agents: Vec::new(),
            acp_agent_info: None,
            file_menu: None,
            list_picker: None,
            list_picker_stack: Vec::new(),
            plugin_prompt: None,
            plugin_marketplace_source: None,
            plugin_selected_id: None,
            cron_selected_id: None,
            tasks_panel: None,
            pending_prompt: None,
            tick: 0,
            input_history: crate::input_history_store::load(&working_dir),
            history_index: None,
            history_draft: String::new(),
            pending_esc_ms: None,
            history_edit_turns: Vec::new(),
            pending_resume_prefill: None,
            pending_resume_notice: None,
            todos: Vec::new(),
            todos_expanded: false,
            subagents: crate::subagents::SubagentStore::default(),
            subagents_panel: None,
            active_subagent_view: None,
            btw: crate::panes::BtwPanelState::default(),
            model_alias: None,
            context_window: None,
            git_badge: None,
            git_badge_workspace: None,
            sandbox_mode: None,
            thinking_effort: None,
            extra_dirs: Vec::new(),
            goal: None,
            goal_judge_records: Vec::new(),
            judge_chat_log: Vec::new(),
            judge_chat_input: String::new(),
            judge_chat_pending: false,
            goal_judge_panel_open: false,
            footer_goal_chip: None,
            stream_cursor: crate::streaming::StreamingCursor::default(),
            tab_strip: TabStrip::default(),
            status_bar: StatusBarModel {
                permission: permission_mode,
                plan_mode,
                ..Default::default()
            },
            workspace_sessions: crate::chrome::WorkspaceSessionStrip::default(),
            closed_tab_ids: std::collections::HashSet::new(),
            open_session_group: Vec::new(),
            session_picker_preview: None,
            session_picker_entries: Vec::new(),
            session_picker_all_workspaces: false,
            session_delete_confirm: None,
            startup_session_picker: false,
            resume_switch: None,
            event_router: SessionEventRouter::default(),
            search: SearchState::default(),
            last_tool_name: None,
            highlight_message: None,
            plan_document: None,
            plan_scroll_to_top: false,
            plan_transcript_collapsed: true,
            plan_transcript_overridden: false,
            turn_started_at: None,
            tokens_at_turn_start: 0,
            locale: crate::i18n::Locale::En,
            render_cache: crate::render_cache::RenderCache::new(),
            transcript_layout_cache: crate::render_cache::TranscriptLayoutCache::default(),
            history_loading: false,
            history_oldest_index: None,
            history_total: None,
            session_views: std::collections::HashMap::new(),
            session_runtime_states: std::collections::HashMap::new(),
            background_session_events: std::collections::HashMap::new(),
            background_session_event_bytes: std::collections::HashMap::new(),
            preview_debounce: None,
            file_complete_debounce: None,
            preview_cache: crate::session_view::PreviewLru::new(12),
            prompt_queue: crate::prompt_queue::PromptQueue::default(),
            queue_when_busy: true,
            last_switch_metrics: None,
            usage_session: SessionUsageTotals::default(),
            usage_by_model: BTreeMap::new(),
            usage_turns: Vec::new(),
            last_step_usage: None,
            context_breakdown: None,
            copy_toast: None,
        }
    }

    /// Plan mode + a written plan → transcript shows only the full plan and
    /// scroll cannot leave that document until the user exits plan mode.
    pub fn plan_focus_active(&self) -> bool {
        self.plan_mode
            && self
                .plan_document
                .as_ref()
                .is_some_and(|p| !p.content.trim().is_empty())
    }

    pub fn apply_plan_document(&mut self, path: String, content: String) {
        let first = self.plan_document.is_none();
        self.plan_document = Some(PlanDocument {
            path: path.clone(),
            content: content.clone(),
        });
        self.messages.retain(|m| m.role != MessageRole::Plan);
        // Fresh plan in transcript starts collapsed; plan-mode viewing goes
        // through the focus overlay, not the transcript block.
        self.plan_transcript_collapsed = true;
        self.plan_transcript_overridden = false;
        self.messages.push(DisplayMessage {
            role: MessageRole::Plan,
            content: format!("file: {}\n\n{}", path, content),
            thinking: None,
            parts: Vec::new(),
            tool_calls: Vec::new(),
            delivery: crate::prompt_queue::DeliveryState::Sent,
            idempotency_key: None,
            thinking_ms: None,
            thinking_expanded: None,
            group_overrides: Vec::new(),
        });
        if self.plan_mode {
            if first {
                self.plan_scroll_to_top = true;
                self.follow_bottom = false;
            } else {
                // Subsequent edits: keep the latest end of the plan in view.
                self.follow_bottom = true;
                self.scroll_up = 0;
            }
        }
    }

    /// Leave plan mode enabled, but stop the previous plan from replacing the
    /// transcript while the agent is working on revision feedback. The next
    /// PlanFileUpdated event restores focus with the updated document.
    pub fn dismiss_plan_focus(&mut self) {
        self.plan_document = None;
        self.plan_scroll_to_top = false;
        self.follow_bottom = true;
        self.scroll_up = 0;
    }

    pub fn on_plan_mode_changed(&mut self, enabled: bool) {
        self.plan_mode = enabled;
        self.mode = if enabled {
            AppMode::Plan
        } else {
            AppMode::Normal
        };
        self.status_bar.plan_mode = enabled;
        if enabled {
            if self.plan_document.is_some() {
                self.plan_scroll_to_top = true;
                self.follow_bottom = false;
            }
        } else {
            self.plan_scroll_to_top = false;
            self.follow_bottom = true;
            self.scroll_up = 0;
            // Leaving plan mode (shift-tab or plan execution): the transcript
            // plan block becomes collapsible and starts folded.
            self.plan_transcript_collapsed = true;
            self.plan_transcript_overridden = false;
        }
    }

    /// After a completed agent loop, fold tool calls between formal assistant
    /// outputs into a single overview line (expandable with Ctrl+O).
    pub fn collapse_completed_turn_tools(&mut self) {
        let duration_ms = self
            .turn_started_at
            .map(|t| t.elapsed().as_millis() as u64)
            .unwrap_or(0);
        let tokens = self.approx_tokens.saturating_sub(self.tokens_at_turn_start);
        self.turn_started_at = None;

        let start = self
            .messages
            .iter()
            .rposition(|m| m.role == MessageRole::User)
            .map(|i| i + 1)
            .unwrap_or(0);
        let end = self.messages.len();
        collapse_tools_in_turn(
            &mut self.messages,
            start,
            end,
            duration_ms,
            tokens,
            self.tool_output_expanded,
        );
    }

    /// Reset per-session context/usage statistics back to their fresh-session
    /// defaults. Called when switching to or starting a session so the footer
    /// context indicator reflects the *new* session instead of leaking the
    /// previous one's numbers until the next LLM usage event arrives.
    pub fn reset_context_usage_stats(&mut self) {
        self.approx_tokens = 0;
        self.tokens_at_turn_start = 0;
        self.usage_session = SessionUsageTotals::default();
        self.usage_by_model.clear();
        self.usage_turns.clear();
        self.last_step_usage = None;
        self.context_breakdown = None;
        self.context_window = None;
        self.status_bar.cache_hit = None;
    }

    /// Drain the buffered thinking block together with how long it streamed.
    /// The duration is `None` when nothing was buffered or no start was seen
    /// (e.g. a buffer restored from a server snapshot).
    pub fn take_pending_thinking(&mut self) -> (String, Option<u64>) {
        let text = std::mem::take(&mut self.thinking_text);
        let started = self.thinking_started_at.take();
        let elapsed_ms = if text.is_empty() {
            None
        } else {
            started.map(|started| started.elapsed().as_millis().min(u64::MAX as u128) as u64)
        };
        (text, elapsed_ms)
    }

    /// Apply the global tool-output mode to unmodified items in the most recent
    /// `TOOL_EXPAND_TURNS` user turns.
    pub fn apply_tool_output_mode(&mut self) {
        let cutoff = recent_turn_cutoff(&self.messages, TOOL_EXPAND_TURNS);
        for message in &mut self.messages[cutoff..] {
            for part in &mut message.parts {
                match part {
                    DisplayPart::Tool(tool) if !tool.user_overridden => {
                        tool.collapsed = !self.tool_output_expanded;
                    }
                    DisplayPart::ToolHistory(history) => {
                        if !history.user_overridden {
                            history.expanded = self.tool_output_expanded;
                        }
                        // Second level: the tools inside the overview.
                        for tool in &mut history.tools {
                            if !tool.user_overridden {
                                tool.collapsed = !self.tool_output_expanded;
                            }
                        }
                    }
                    DisplayPart::CompactionHistory(history) if !history.user_overridden => {
                        history.expanded = self.tool_output_expanded;
                    }
                    _ => {}
                }
            }
            for tool in &mut message.tool_calls {
                if !tool.user_overridden {
                    tool.collapsed = !self.tool_output_expanded;
                }
            }
        }
        // The transcript plan block is a single one-off block (not per-turn
        // tool output), so Ctrl-O applies globally, ignoring the turn cutoff.
        if !self.plan_transcript_overridden {
            self.plan_transcript_collapsed = !self.tool_output_expanded;
        }
    }

    pub fn max_scroll_up(&self) -> u16 {
        self.content_lines
            .saturating_sub(self.viewport_height.max(1))
    }

    /// Compensate `scroll_up` for content-height changes so the viewport
    /// stays anchored on what the user is reading while new output streams
    /// in at the bottom. Returns the previous-frame content height to
    /// cache for the next call.
    ///
    /// Only active when `!follow_bottom` (user scrolled up). When
    /// `prev_content_lines` is `None` (e.g. just after a session switch),
    /// no compensation is applied — we only record the current height.
    pub fn compensate_scroll_anchor(&mut self, new_content_height: u16) {
        if !self.follow_bottom {
            if let Some(prev) = self.prev_content_lines {
                if new_content_height > prev {
                    // Content grew: push the anchor down by the same amount,
                    // saturating instead of truncating through a u16 cast.
                    self.scroll_up = self.scroll_up.saturating_add(new_content_height - prev);
                } else if new_content_height < prev {
                    // Content shrank: pull the anchor back, never below 0.
                    self.scroll_up = self.scroll_up.saturating_sub(prev - new_content_height);
                }
            }
            let max = new_content_height.saturating_sub(self.viewport_height.max(1));
            self.scroll_up = self.scroll_up.min(max);
        }
        self.prev_content_lines = Some(new_content_height);
    }

    pub fn scroll_lines(&mut self, delta: i32) {
        let max = self.max_scroll_up();
        if delta > 0 {
            self.scroll_up = (self.scroll_up as i32 + delta).clamp(0, max as i32) as u16;
        } else if delta < 0 {
            self.scroll_up = self.scroll_up.saturating_sub((-delta) as u16);
        }
        // Content can shrink between frames; never leave scroll past the end.
        self.scroll_up = self.scroll_up.min(max);
        self.follow_bottom = self.scroll_up == 0;
    }

    pub fn push_input_history(&mut self, text: &str) {
        let t = text.trim();
        if t.is_empty() {
            return;
        }
        if self.input_history.last().map(|s| s.as_str()) != Some(t) {
            self.input_history.push(t.to_string());
        }
        self.history_index = None;
        self.history_draft.clear();
        self.input_history = crate::input_history_store::push(&self.working_dir, t);
    }

    pub fn history_prev(&mut self) {
        if self.input_history.is_empty() {
            return;
        }
        match self.history_index {
            None => {
                self.history_draft = self.input.text.clone();
                let i = self.input_history.len() - 1;
                self.history_index = Some(i);
                self.input.set_text(self.input_history[i].clone());
            }
            Some(0) => {}
            Some(i) => {
                let i = i - 1;
                self.history_index = Some(i);
                self.input.set_text(self.input_history[i].clone());
            }
        }
    }

    pub fn history_next(&mut self) {
        let Some(i) = self.history_index else {
            return;
        };
        if i + 1 >= self.input_history.len() {
            self.history_index = None;
            self.input.set_text(std::mem::take(&mut self.history_draft));
        } else {
            let i = i + 1;
            self.history_index = Some(i);
            self.input.set_text(self.input_history[i].clone());
        }
    }

    pub fn refresh_slash_menu(&mut self) {
        let text = self.input.text.clone();
        if !is_slash_name_completion(&text) {
            self.slash_menu = None;
            // Fall through to @ file completion when not in slash mode.
            self.refresh_file_menu();
            return;
        }
        self.file_menu = None;
        let mut extras: Vec<SlashSuggestion> = self.skill_slash_commands.clone();
        extras.extend(self.plugin_slash_commands.iter().cloned());
        let items = filter_slash_commands_with_extras(&text, &extras);
        if items.is_empty() {
            self.slash_menu = Some(SlashMenuState {
                items: Vec::new(),
                selected: 0,
            });
        } else {
            let selected = self
                .slash_menu
                .as_ref()
                .map(|m| m.selected.min(items.len().saturating_sub(1)))
                .unwrap_or(0);
            self.slash_menu = Some(SlashMenuState { items, selected });
        }
    }

    pub fn refresh_file_menu(&mut self) {
        if self.mode == AppMode::Shell {
            self.file_menu = None;
            self.file_complete_debounce = None;
            return;
        }
        let text = self.input.text.clone();
        let cursor = self.input.cursor.min(text.len());
        let Some((token_start, query)) = crate::pi::autocomplete::extract_at_token(&text, cursor)
        else {
            self.file_menu = None;
            self.file_complete_debounce = None;
            return;
        };
        let quoted = text[token_start..].starts_with("@\"");
        // Keep the previous menu visible while a new background scan runs, but
        // update the token metadata so Tab still applies against the live cursor.
        if let Some(menu) = self.file_menu.as_mut() {
            menu.token_start = token_start;
            menu.query = query.clone();
            menu.quoted = quoted;
        } else {
            self.file_menu = Some(FileMenuState {
                items: Vec::new(),
                selected: 0,
                token_start,
                query: query.clone(),
                quoted,
            });
        }
        self.file_complete_debounce = Some(FileCompleteDebounce {
            token_start,
            query,
            quoted,
            due_at: std::time::Instant::now() + std::time::Duration::from_millis(100),
        });
    }

    /// Display name of the external ACP agent this session runs on, `None`
    /// for sessions on ordinary models.
    pub fn acp_agent_name(&self) -> Option<String> {
        acp_agent_display_name(&self.acp_agents, self.model_alias.as_deref()?)
    }

    /// Point the session at `alias` (`None`: no model yet). What was learned
    /// about an external agent is dropped when the session leaves it; a
    /// thinking level asked of the same agent shows at once, and the agent
    /// confirms it (or says why not) when its next turn starts.
    pub fn adopt_model_alias(&mut self, alias: Option<String>) {
        let agent_of = |alias: &Option<String>| {
            alias
                .as_deref()
                .and_then(kkagent_config::acp_agent_id)
                .map(str::to_string)
        };
        let effort_of = |alias: &Option<String>| {
            alias
                .as_deref()
                .and_then(kkagent_config::acp_alias_effort)
                .map(str::to_ascii_lowercase)
        };
        let agent = agent_of(&alias);
        if agent.is_none() || agent != agent_of(&self.model_alias) {
            self.acp_agent_info = None;
        } else if let Some(info) = self.acp_agent_info.as_mut() {
            let asked = effort_of(&alias);
            if asked.is_some()
                && asked != effort_of(&self.model_alias)
                && !info.thought_levels.is_empty()
            {
                info.thought_level = asked;
            }
        }
        self.model_alias = alias;
    }

    /// The thinking level of an ACP session: the one its agent reported, or
    /// the one asked of it before it has reported any. `None` on ordinary
    /// models and for agents without a thinking level.
    pub fn acp_thought_level(&self) -> Option<String> {
        self.acp_agent_name()?;
        match &self.acp_agent_info {
            Some(info) => info.thought_level.clone(),
            None => self
                .model_alias
                .as_deref()
                .and_then(kkagent_config::acp_alias_effort)
                .map(str::to_ascii_lowercase),
        }
    }
}

impl TuiApp {
    pub fn new(config: AppConfig, client: KkagentClient) -> Self {
        let permission_mode = config
            .effective_permission_mode()
            .parse()
            .unwrap_or(PermissionMode::Manual);
        let plan_mode = config.default_plan_mode;
        let mouse_mode = MouseMode::resolve(config.mouse_mode.as_deref());

        Self {
            config,
            config_path: kkagent_config::default_config_path(),
            client,
            state: AppState::new(permission_mode, plan_mode),
            mouse_mode,
            jobs: crate::async_jobs::AsyncJobHub::new(),
            use_alt_screen: true,
            remote_connection: false,
            remote_workspace: None,
            allows_background_detach: false,
            connection_alerted: false,
            last_tick_at: std::time::Instant::now(),
            last_content_at: std::time::Instant::now(),
            force_full_redraw: false,
        }
    }

    pub fn set_use_alt_screen(&mut self, enabled: bool) {
        self.use_alt_screen = enabled;
    }

    pub fn set_remote_connection(&mut self, enabled: bool) {
        self.remote_connection = enabled;
    }

    /// Set a remote workspace key (e.g. "build01:/data/aosp" or
    /// "build01:2222:/data/aosp" with an explicit port) for session creation.
    /// When set, sessions are created targeting this remote workspace instead of
    /// the local working directory.  Also updates the displayed working directory
    /// to the remote path so the TUI chrome shows the correct location.
    pub fn set_remote_workspace(&mut self, workspace: Option<String>) {
        if let Some(ref ws) = workspace {
            // The remote path is everything after the LAST ':' — the host
            // part may itself contain a colon when a port is included.
            let remote_path = ws.rfind(':').map(|i| &ws[i + 1..]).unwrap_or(ws);
            let p = std::path::PathBuf::from(remote_path);
            self.state.working_dir = p.clone();
            self.state.primary_workspace = p;
        }
        self.remote_workspace = workspace;
    }

    /// Returns the workspace argument for `sessions.create`.  For remote
    /// workspaces this is the full `host:path` key so the server can route
    /// to the correct remote server; for local sessions it is the working
    /// directory path.
    fn effective_workspace(&self) -> String {
        self.remote_workspace
            .clone()
            .unwrap_or_else(|| self.state.working_dir.to_string_lossy().into_owned())
    }

    /// Read a clipboard image and store it through the server
    /// (`workspace.save_attachment`).
    ///
    /// The TUI used to create `<workspace>/.kkagent/attachments/` and write the
    /// PNG itself — a client write into the workspace that skipped the server's
    /// path checks, and in `--connect` / SSH mode landed on the client machine
    /// where the agent could never read it. Only the clipboard read stays
    /// local: it has to, the image comes from this machine's clipboard.
    async fn save_clipboard_image(&mut self) -> anyhow::Result<Option<String>> {
        let Some(bytes) = clipboard_png_bytes()? else {
            return Ok(None);
        };
        self.store_attachment(&bytes).await.map(Some)
    }

    /// Upload already-read attachment bytes and return the workspace-relative
    /// path the server stored them at.
    async fn store_attachment(&mut self, bytes: &[u8]) -> anyhow::Result<String> {
        use base64::Engine as _;
        let data = base64::engine::general_purpose::STANDARD.encode(bytes);
        let reply = self
            .client
            .rpc_call(
                "workspace.save_attachment",
                Some(serde_json::json!({
                    "workspace": self.effective_workspace(),
                    "data": data,
                })),
            )
            .await?;
        reply
            .get("path")
            .and_then(|value| value.as_str())
            .map(str::to_string)
            .ok_or_else(|| anyhow::anyhow!("attachment reply is missing 'path'"))
    }

    pub fn set_allows_background_detach(&mut self, enabled: bool) {
        self.allows_background_detach = enabled;
    }

    pub fn set_config_path(&mut self, path: PathBuf) {
        self.config_path = path;
    }

    /// New sessions inherit the global config default until `/model` overrides them.
    fn bind_config_default_model(&mut self) {
        self.state
            .adopt_model_alias(self.config.default_model_alias().map(|s| s.to_string()));
    }

    /// Adopt the server-resolved facts about a freshly created session: the
    /// model it runs on, its context window, and the thinking effort the first
    /// step will ask for. The local config copy is only consulted when the
    /// server does not report a model (older servers).
    fn adopt_created_session(&mut self, created: &kkagent_client::CreatedSession) {
        match created.model.clone() {
            Some(model) => self.state.adopt_model_alias(Some(model)),
            None => self.bind_config_default_model(),
        }
        if let Some(window) = created.context_window {
            self.state.context_window = Some(window);
        }
        self.state.thinking_effort = created.thinking_effort.clone();
    }

    /// Apply a user-triggered plan-mode change without letting a transient RPC
    /// failure tear down the TUI or leave its local state ahead of the server.
    async fn set_plan_mode_from_ui(&mut self, enabled: bool) -> bool {
        self.set_plan_mode_and_clear(enabled, false).await
    }

    /// [`Self::set_plan_mode_from_ui`], optionally asking the server to forget
    /// the stored plan as well.
    ///
    /// The server owns the plan file: it is what a resume reads, so `/plan
    /// clear` has to clear it there or the plan returns on the next resume.
    async fn set_plan_mode_and_clear(&mut self, enabled: bool, clear_plan: bool) -> bool {
        if self.state.resume_switch.is_some() {
            self.system_message(
                "Session switch is still loading; try plan mode again when it finishes.".into(),
            );
            return false;
        }
        let Some(session_id) = self.state.session_id.clone() else {
            self.system_message("Cannot change plan mode without an active session.".into());
            return false;
        };
        match self
            .client
            .set_plan_mode_with(&session_id, enabled, clear_plan)
            .await
        {
            Ok(()) => {
                self.state.on_plan_mode_changed(enabled);
                true
            }
            Err(error) => {
                self.system_message(format!("Plan mode change failed: {error}"));
                false
            }
        }
    }

    pub async fn run(mut self, resume: Option<Option<String>>) -> anyhow::Result<()> {
        let startup_started = std::time::Instant::now();

        // Enter the terminal immediately so the user sees the TUI while the
        // server finishes initialising (in-process mode) and the session RPC
        // completes. A panic in the event loop unwinds past the teardown at
        // the bottom of this function; the guard restores the terminal from
        // the panic hook so the shell stays usable.
        crate::panic_guard::install();
        crate::panic_guard::set_active(true);
        enable_raw_mode().map_err(|e| {
            anyhow::anyhow!(
                "Failed to enter raw mode (is stdin a TTY?): {}. \
                 Run kkagent in a real terminal, or use `kkagent -p \"...\"` for non-interactive mode.",
                e
            )
        })?;
        let mut stdout = io::stdout();
        if self.use_alt_screen {
            if let Err(e) = execute!(stdout, EnterAlternateScreen, EnableBracketedPaste) {
                let _ = disable_raw_mode();
                crate::panic_guard::set_active(false);
                return Err(e.into());
            }
        } else if let Err(e) = execute!(stdout, EnableBracketedPaste) {
            let _ = disable_raw_mode();
            crate::panic_guard::set_active(false);
            return Err(e.into());
        }
        if let Err(e) = self.mouse_mode.enable(&mut stdout) {
            if self.use_alt_screen {
                let _ = execute!(stdout, DisableBracketedPaste, LeaveAlternateScreen);
            } else {
                let _ = execute!(stdout, DisableBracketedPaste);
            }
            let _ = disable_raw_mode();
            crate::panic_guard::set_active(false);
            return Err(e.into());
        }
        let backend = CrosstermBackend::new(stdout);
        let mut terminal = match Terminal::new(backend) {
            Ok(t) => t,
            Err(e) => {
                let _ = disable_raw_mode();
                crate::panic_guard::set_active(false);
                return Err(e.into());
            }
        };
        tracing::info!(
            elapsed_ms = startup_started.elapsed().as_millis() as u64,
            alt_screen = self.use_alt_screen,
            "TUI terminal ready"
        );

        // Paint the loading frame so the user sees the TUI instantly, even if
        // the server is still initialising in the background.
        let _ = self.draw_frame(&mut terminal);

        // Session init + main loop. Extracted so terminal cleanup below
        // always executes regardless of whether init or the loop fails.
        let result = self
            .run_with_session(&mut terminal, resume, startup_started)
            .await;

        // --- cleanup (always runs) ---
        let sid = self.state.session_id.clone();
        let empty = !session_has_retained_io(&self.state.messages);

        if let Some(ref id) = sid {
            if !self.allows_background_detach {
                let _ = self
                    .client
                    .interrupt_and_cancel_background(id, "tui-exit")
                    .await;
            }
            if empty {
                let _ = self.discard_session_record(id, "tui-exit-empty").await;
            }
        }

        crate::panic_guard::set_active(false);
        let _ = disable_raw_mode();
        let _ = self.mouse_mode.disable(terminal.backend_mut());
        if self.use_alt_screen {
            let _ = execute!(
                terminal.backend_mut(),
                DisableBracketedPaste,
                LeaveAlternateScreen
            );
        } else {
            let _ = execute!(terminal.backend_mut(), DisableBracketedPaste);
        }
        let _ = terminal.show_cursor();

        if let Some(id) = sid {
            if !empty {
                println!();
                println!("Session: {}", id);
                println!("Resume:  kkagent --resume {}", id);
                println!();
            }
        }

        result
    }

    /// Session initialisation, startup checks, and the main event loop.
    ///
    /// Separated from [`run`] so terminal cleanup always executes after
    /// return, even when a server RPC (workspace trust, session creation)
    /// fails before the main loop starts.
    async fn run_with_session(
        &mut self,
        terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
        resume: Option<Option<String>>,
        startup_started: std::time::Instant,
    ) -> anyhow::Result<()> {
        // Remote mode: fetch models/providers/default_model from the remote
        // server so the TUI shows the correct model list for SSH sessions.
        if self.remote_connection {
            self.sync_remote_config().await;
        }

        // Workspace trust: the server needs this before sessions.create.
        // Skip for remote workspaces — trust is managed by the remote server.
        if self.remote_workspace.is_none() {
            let startup_trust = if self.config.sandbox.is_disabled() {
                None
            } else {
                self.config
                    .workspace_trust
                    .matching(&self.state.working_dir)
                    .cloned()
            };
            if let Some(trust) = startup_trust {
                self.client
                    .rpc_call("workspace.trust", Some(serde_json::to_value(trust)?))
                    .await?;
            }
        }

        let cwd = self.effective_workspace();
        match resume {
            Some(Some(id)) => {
                if let Err(e) = self.resume_session(&id).await {
                    self.system_message(format!(
                        "Resume failed ({}): {}. Starting a new session.",
                        id, e
                    ));
                    let created = self
                        .client
                        .create_session_resolved(Some(&cwd), Some(self.state.permission_mode))
                        .await?;
                    let session_id = created.session_id.clone();
                    self.state.tab_strip.ensure_active(&session_id, "main");
                    self.state.status_bar.session_id = Some(session_id.clone());
                    self.state.session_id = Some(session_id);
                    self.adopt_created_session(&created);
                }
            }
            Some(None) => {
                self.state.startup_session_picker = true;
                let created = self
                    .client
                    .create_session_resolved(Some(&cwd), Some(self.state.permission_mode))
                    .await?;
                let session_id = created.session_id.clone();
                self.state.tab_strip.ensure_active(&session_id, "main");
                self.state.status_bar.session_id = Some(session_id.clone());
                self.state.session_id = Some(session_id);
                self.adopt_created_session(&created);
            }
            None => {
                let created = self
                    .client
                    .create_session_resolved(Some(&cwd), Some(self.state.permission_mode))
                    .await?;
                let session_id = created.session_id.clone();
                self.state.tab_strip.ensure_active(&session_id, "main");
                self.state.status_bar.session_id = Some(session_id.clone());
                self.state.session_id = Some(session_id);
                self.adopt_created_session(&created);
            }
        }
        tracing::info!(
            elapsed_ms = startup_started.elapsed().as_millis() as u64,
            "TUI session ready"
        );

        if self.remote_workspace.is_none() {
            let cwd_path = std::path::PathBuf::from(&cwd);
            if !self.config.sandbox.is_disabled()
                && self.config.workspace_trust.matching(&cwd_path).is_none()
            {
                self.system_message(format!(
                    "Untrusted workspace {}. Restart kkagent and complete the workspace trust review.",
                    cwd_path.display()
                ));
            }
        }

        if let Err(e) = crate::pi::keybindings::validate_overrides(&self.config.ui.keybindings) {
            self.system_message(format!(
                "Keybinding config warning: {e} — defaults kept for interrupt/submit"
            ));
        }

        for notice in kkagent_config::take_startup_notices() {
            self.system_message(notice);
        }
        if self.config.ui.check_updates {
            self.jobs
                .spawn_version_check(self.client.requester(), false);
        }

        if self.state.plan_mode {
            if let Some(ref sid) = self.state.session_id.clone() {
                if let Err(e) = self.client.set_plan_mode(sid, true).await {
                    self.system_message(format!("Failed to enable plan mode: {e}"));
                }
            }
        }

        // Skills / sessions / MCP status are useful, but none are required for
        // the first interactive frame. Fetch on a request-only client so slow
        // disks or MCP handshakes never hold the alternate screen hostage.
        let requester = self.client.requester();
        // The footer's sandbox badge describes the sandbox that confines this
        // session — the server's, not the local config's. In `--connect` /
        // SSH mode those differ, and `auto` resolves per platform.
        self.jobs.spawn_rpc(
            requester.clone(),
            crate::async_jobs::JobChannel::RuntimeStatus,
            "runtime.status",
            None,
            None,
            true,
        );
        self.jobs.spawn_rpc(
            requester.clone(),
            crate::async_jobs::JobChannel::SkillsList,
            "skills.list",
            None,
            Some("Loading skills".into()),
            true,
        );
        self.jobs.spawn_rpc(
            requester.clone(),
            crate::async_jobs::JobChannel::SessionsList,
            "sessions.list",
            Some(serde_json::json!({"limit": 80, "include_archived": false})),
            Some("Loading sessions".into()),
            true,
        );
        if !self.config.mcp_servers.is_empty() {
            self.jobs.mcp.configured = true;
            self.jobs.mcp.total = self.config.mcp_servers.len();
            self.jobs.spawn_rpc(
                requester,
                crate::async_jobs::JobChannel::McpStatus,
                "mcp.status",
                None,
                Some("Connecting MCP".into()),
                true,
            );
        }

        self.main_loop(terminal).await
    }

    async fn main_loop(
        &mut self,
        terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    ) -> anyhow::Result<()> {
        self.jobs.refresh_busy_notices();
        self.state.status_bar.activity = self.jobs.active_notice_text();
        self.draw_frame(terminal)?;
        let mut last_draw_at = std::time::Instant::now();
        let mut last_full_redraw_at = std::time::Instant::now();
        let full_repaint_interval = full_repaint_interval_from_env();
        let mut stream_redraw_pending = false;

        loop {
            let mut redraw = false;
            let previous_activity = self.state.status_bar.activity.clone();
            self.jobs.refresh_busy_notices();
            // Expose async notice / MCP status to the renderer via status_bar activity.
            self.state.status_bar.activity = self.jobs.active_notice_text();
            redraw |= self.state.status_bar.activity != previous_activity;
            if self.state.startup_session_picker {
                self.state.startup_session_picker = false;
                let _ = self.open_session_picker().await;
                redraw = true;
            }

            // Drain the full event queue each frame so trackpad bursts stay in-app
            // (one-event-per-poll left a backlog that felt like lag / terminal scroll).
            let mut saw_event = false;
            let mut event_changed = false;
            let mut scroll_delta = 0i32;
            while event::poll(if saw_event {
                std::time::Duration::ZERO
            } else {
                std::time::Duration::from_millis(50)
            })? {
                saw_event = true;
                match event::read()? {
                    Event::Key(key) => {
                        self.flush_pending_scroll(&mut scroll_delta);
                        self.handle_key(key).await?;
                        event_changed = true;
                    }
                    Event::Mouse(mouse) if self.mouse_mode == MouseMode::Capture => {
                        event_changed |= self.collect_mouse(mouse, &mut scroll_delta);
                    }
                    Event::Paste(text) => {
                        self.flush_pending_scroll(&mut scroll_delta);
                        if let Some(prompt) = self.state.plugin_prompt.as_mut() {
                            prompt.value.push_str(&text.replace(['\r', '\n'], ""));
                        } else {
                            let fold = self.state.mode != AppMode::Shell;
                            self.state.input.paste_chunk(&text);
                            self.state.input.force_flush_paste(fold);
                            self.state.refresh_slash_menu();
                        }
                        event_changed = true;
                    }
                    Event::Resize(_, _) => {
                        // Repaint immediately on size change instead of waiting
                        // for the next event / idle tick: the terminal already
                        // reflowed its cells, so the stale diff model would
                        // otherwise keep ghost content on screen.
                        self.force_full_redraw = true;
                        event_changed = true;
                    }
                    _ => {}
                }
            }
            self.flush_pending_scroll(&mut scroll_delta);
            redraw |= event_changed;

            if let Some(action) = self.state.pending_strip_action.take() {
                redraw = true;
                self.apply_strip_action(action).await;
            }

            if !saw_event {
                // Debounced paste flush (pi-tui paste-burst)
                let fold = self.state.mode != AppMode::Shell;
                if self.state.input.flush_paste(fold) {
                    self.state.refresh_slash_menu();
                    redraw = true;
                }
            }

            if let Some(prompt) = self.state.pending_prompt.take() {
                self.state.input.set_text(prompt);
                self.submit_input().await?;
                redraw = true;
            }

            // Periodically persist the composer draft for the active session.
            if self.state.tick.is_multiple_of(20) {
                if let Some(sid) = self.state.session_id.clone() {
                    persist_composer_draft(&sid, &self.state.input);
                }
                // Safety net for queued steers that lost the race against a
                // goal-continuation step boundary (transient Idle while the
                // turn still holds its permit): retry the flush now that
                // later events may have arrived.
                self.retry_queued_prompts_if_idle();
            }

            redraw |= self.drain_job_results().await;
            let current_activity = self.jobs.active_notice_text();
            if self.state.status_bar.activity != current_activity {
                self.state.status_bar.activity = current_activity;
                redraw = true;
            }

            while let Ok(frame) = self.client.event_rx.try_recv() {
                match server_event_redraw(&frame) {
                    ServerEventRedraw::None => {}
                    ServerEventRedraw::Stream => stream_redraw_pending = true,
                    ServerEventRedraw::Immediate => redraw = true,
                }
                self.handle_server_event(frame);
            }
            self.start_next_btw_question().await;
            redraw |= self.refresh_connection_notice();
            if self
                .state
                .copy_toast
                .as_ref()
                .is_some_and(|t| std::time::Instant::now() >= t.until)
            {
                self.state.copy_toast = None;
                redraw = true;
            }

            let previous_tick = self.state.tick;
            // Tick advances at a fixed 50 ms wall-clock cadence, not per loop
            // iteration.  Without this guard, bursts of input events (mouse
            // movement, trackpad scrolling) spin the loop faster and accelerate
            // the spinner / loading animations.
            let now = std::time::Instant::now();
            if now.duration_since(self.last_tick_at) >= std::time::Duration::from_millis(50) {
                self.last_tick_at = now;
                self.state.tick = self.state.tick.wrapping_add(1);
                // Periodic background refresh — never await on the UI loop.
                if self.state.tick.is_multiple_of(100) {
                    self.enqueue_workspace_sessions_refresh();
                }
                // MCP readiness is pushed by the server when initialization
                // flips (see `publish_mcp_status`); the one-shot `mcp.status`
                // RPC at startup covers a push that lands before this client
                // subscribed. No polling: the handshake can take tens of
                // seconds, which used to mean a round trip every second.
                if self.state.tick.is_multiple_of(20) {
                    self.enqueue_git_status_poll();
                }
                if self.state.tick.is_multiple_of(10) {
                    self.state
                        .subagents
                        .prune_finished(std::time::Instant::now());
                    // A pruned entry can leave the view dangling — fall back
                    // to the main session transcript.
                    if let Some(viewing) = self.state.active_subagent_view.clone() {
                        if !self.state.subagents.entries.iter().any(|e| e.id == viewing) {
                            self.state.active_subagent_view = None;
                        }
                    }
                }
            }
            self.flush_preview_debounce();
            self.flush_file_complete_debounce();
            if matches!(
                self.state.status,
                SessionStatus::Thinking | SessionStatus::ToolExecuting
            ) {
                redraw |= self.state.stream_cursor.tick();
            }

            let animation_active = self.state.status.is_busy()
                || self
                    .state
                    .workspace_sessions
                    .entries
                    .iter()
                    .any(|entry| entry.status.is_busy())
                || self.state.subagents.any_active();

            // Determine whether any *content-driven* redraw is pending so we
            // can refresh the "last activity" timestamp.  Streaming deltas and
            // git-badge updates are content too, so evaluate them here.
            let stream_due = stream_redraw_due(stream_redraw_pending, last_draw_at, now);
            if redraw || stream_due {
                self.last_content_at = now;
            }

            // After the UI has been quiet for a while, suppress the periodic
            // self-refresh redraws (spinner frames, elapsed-time ticks and
            // self-heal full repaint) so the terminal doesn't look like it
            // keeps receiving notifications.  Real data updates (streaming
            // tokens, git-badge changes, user input, …) refresh
            // `last_content_at`, so the UI stays fully responsive while the
            // agent loop is actively producing output.
            let allow_periodic =
                now.saturating_duration_since(self.last_content_at) <= IDLE_PERIODIC_REDRAW_CUTOFF;

            redraw |= tick_requires_redraw(
                previous_tick,
                self.state.tick,
                animation_active,
                allow_periodic,
            );
            redraw |= stream_due;
            // Periodic self-heal: even without any local trigger, resync the
            // terminal with the buffer model so ghost cells from a torn SSH
            // frame or injected escape byte cannot outlive one interval.
            if allow_periodic
                && full_repaint_interval > std::time::Duration::ZERO
                && now.saturating_duration_since(last_full_redraw_at) >= full_repaint_interval
            {
                self.force_full_redraw = true;
            }
            redraw |= self.force_full_redraw;

            if self.state.should_quit {
                break;
            }
            if redraw {
                self.draw_frame(terminal)?;
                last_draw_at = std::time::Instant::now();
                stream_redraw_pending = false;
                if self.force_full_redraw {
                    self.force_full_redraw = false;
                    last_full_redraw_at = now;
                }
            }
        }
        Ok(())
    }

    fn draw_frame<W: io::Write>(
        &mut self,
        terminal: &mut Terminal<CrosstermBackend<W>>,
    ) -> anyhow::Result<()> {
        // Keep the panic-guard owner fresh: tokio may migrate this task to
        // another worker thread between awaits, and the guard only restores
        // the terminal for the thread that is actually driving the display.
        crate::panic_guard::note_owner_thread();
        // A forced frame clears the screen and repaints every cell. The clear
        // must be QUEUED (not executed) after BeginSynchronizedUpdate so that
        // `CSI 2J` shares one write burst with the full-cell repaint:
        // - terminals supporting synchronized updates (mode 2026) present the
        //   whole burst atomically — no blank flash, including over SSH;
        // - terminals without 2026 process the entire burst (clear + frame)
        //   before presenting, so no intermediate blank frame shows either.
        crossterm::queue!(terminal.backend_mut(), BeginSynchronizedUpdate)?;
        if self.force_full_redraw {
            // `Terminal::clear()` would execute! the clear — flushing `2J`
            // immediately OUTSIDE the synchronized-update window; that
            // momentary blank-then-repaint was the periodic screen flash.
            crossterm::queue!(
                terminal.backend_mut(),
                crossterm::terminal::Clear(crossterm::terminal::ClearType::All)
            )?;
            // Reproduce `Terminal::clear()`'s diff-base reset through the
            // public API: two swaps empty both buffers, so the upcoming
            // draw() diffs against an empty back buffer and re-sends every
            // cell instead of a sparse incremental diff.
            terminal.swap_buffers();
            terminal.swap_buffers();
        }
        let draw_result = terminal
            .draw(|frame| components::render_ui(frame, &mut self.state, &self.config))
            .map(|_| ());
        let end_result = execute!(terminal.backend_mut(), EndSynchronizedUpdate);
        draw_result?;
        end_result?;
        Ok(())
    }

    fn refresh_connection_notice(&mut self) -> bool {
        match self.client.connection_state() {
            RpcConnectionState::Connected => {
                self.connection_alerted = false;
                false
            }
            RpcConnectionState::Disconnected { reason } if !self.connection_alerted => {
                self.connection_alerted = true;
                self.system_message(connection_loss_message(self.remote_connection, &reason));
                true
            }
            RpcConnectionState::Disconnected { .. } => false,
        }
    }

    fn enqueue_workspace_sessions_refresh(&mut self) {
        if self
            .jobs
            .pending
            .contains_key(&crate::async_jobs::JobChannel::SessionsList)
        {
            return;
        }
        self.jobs.spawn_rpc(
            self.client.requester(),
            crate::async_jobs::JobChannel::SessionsList,
            "sessions.list",
            Some(serde_json::json!({"limit": 80, "include_archived": false})),
            Some("Refreshing sessions".into()),
            true,
        );
    }

    /// Ask the server for the workspace's git badge. Skipped while a poll for
    /// the same workspace is in flight, and when the cached badge already
    /// describes the current workspace and is still fresh.
    fn enqueue_git_status_poll(&mut self) {
        if self.state.git_badge_workspace.as_deref() != Some(self.state.working_dir.as_path()) {
            // Workspace switched: drop the old badge so the footer cannot show
            // another repository's branch.
            self.state.git_badge = None;
            self.state.git_badge_workspace = Some(self.state.working_dir.clone());
        }
        if self
            .jobs
            .pending
            .contains_key(&crate::async_jobs::JobChannel::GitStatus)
        {
            return;
        }
        let workspace = self.effective_workspace();
        self.jobs.spawn_rpc(
            self.client.requester(),
            crate::async_jobs::JobChannel::GitStatus,
            "workspace.git_status",
            Some(serde_json::json!({ "workspace": workspace })),
            None,
            true,
        );
    }

    /// One-shot `mcp.status` read, used when a prompt is sent while MCP is
    /// still connecting (the footer switches to the `waiting_for_prompt` hint
    /// immediately rather than waiting for the push).
    ///
    /// Not a poll: the server pushes the snapshot when initialization flips
    /// (`publish_mcp_status`), so nothing polls periodically any more.
    fn enqueue_mcp_status_poll(&mut self) {
        if self
            .jobs
            .pending
            .contains_key(&crate::async_jobs::JobChannel::McpStatus)
        {
            return;
        }
        self.jobs.spawn_rpc(
            self.client.requester(),
            crate::async_jobs::JobChannel::McpStatus,
            "mcp.status",
            None,
            Some("Connecting MCP".into()),
            true,
        );
    }

    async fn drain_job_results(&mut self) -> bool {
        let mut received = false;
        while let Some(outcome) = self.jobs.try_recv() {
            received = true;
            let may_finish_out_of_order = matches!(
                outcome.payload,
                crate::async_jobs::JobPayload::LocalShell { .. }
                    | crate::async_jobs::JobPayload::Prompt { .. }
                    | crate::async_jobs::JobPayload::QuestionReply { .. }
                    | crate::async_jobs::JobPayload::PluginAction { .. }
            );
            // Local shells and prompts from different sessions may complete out of
            // order; plugin actions are independent downloads that overlap when
            // the user queues another while one is running.
            if !may_finish_out_of_order
                && !self.jobs.is_current(outcome.channel, outcome.generation)
            {
                continue;
            }
            let channel = outcome.channel;
            let generation = outcome.generation;
            match outcome.payload {
                crate::async_jobs::JobPayload::Rpc { method, result } => {
                    self.jobs.mark_done(channel, generation);
                    match result {
                        Ok(data) => self.apply_rpc_job_ok(channel, &method, data),
                        Err(err) => self.apply_rpc_job_err(channel, generation, &method, err),
                    }
                }
                crate::async_jobs::JobPayload::SessionPreview { session_id, result } => {
                    self.jobs.mark_done(channel, generation);
                    match result {
                        Ok(data) => self.apply_session_preview_data(&session_id, data),
                        Err(err) => {
                            self.jobs.push_error(
                                Some(channel),
                                Some(generation),
                                format!("Preview failed: {err}"),
                                true,
                                0,
                            );
                        }
                    }
                }
                crate::async_jobs::JobPayload::SessionResume { query, result } => {
                    self.jobs.mark_done(channel, generation);
                    match result {
                        Ok(data) => {
                            if let Err(e) = self.apply_session_resume_data(&query, data).await {
                                self.clear_failed_resume(&query);
                                self.jobs.push_error(
                                    Some(channel),
                                    Some(generation),
                                    format!("Resume failed: {e}"),
                                    true,
                                    0,
                                );
                            }
                        }
                        Err(err) => {
                            self.clear_failed_resume(&query);
                            // If this was a startup resume and no session is
                            // active yet, create a fresh session so the user
                            // isn't left stranded with an empty TUI.
                            let needs_fallback = self.state.session_id.is_none();
                            if needs_fallback {
                                let ew = self.effective_workspace();
                                match self
                                    .client
                                    .create_session_resolved(
                                        Some(&ew),
                                        Some(self.state.permission_mode),
                                    )
                                    .await
                                {
                                    Ok(created) => {
                                        let session_id = created.session_id.clone();
                                        self.state.tab_strip.ensure_active(&session_id, "main");
                                        self.state.status_bar.session_id = Some(session_id.clone());
                                        self.state.session_id = Some(session_id);
                                        // A fresh session carries no `/effort` override;
                                        // its effort is whatever the server resolved.
                                        self.adopt_created_session(&created);
                                        // Clear the stale marker so the next
                                        // launch doesn't repeat this failure.
                                        kkagent_config::clear_active_session_if(&query);
                                        self.system_message(format!(
                                            "Previous session could not be resumed ({err}). Started a new session."
                                        ));
                                    }
                                    Err(create_err) => {
                                        self.jobs.push_error(
                                            Some(channel),
                                            Some(generation),
                                            format!("Resume failed: {err}; new session also failed: {create_err}"),
                                            true,
                                            0,
                                        );
                                    }
                                }
                            } else {
                                self.jobs.push_error(
                                    Some(channel),
                                    Some(generation),
                                    format!("Resume failed: {err}"),
                                    true,
                                    0,
                                );
                            }
                        }
                    }
                }
                crate::async_jobs::JobPayload::SessionHistory {
                    session_id,
                    before,
                    result,
                } => {
                    self.jobs.mark_done(channel, generation);
                    match result {
                        Ok(data) => self.apply_session_history_page(&session_id, before, data),
                        Err(err) => {
                            self.state.history_loading = false;
                            self.jobs.push_error(
                                Some(channel),
                                Some(generation),
                                format!("History load failed: {err}"),
                                true,
                                0,
                            );
                        }
                    }
                }
                crate::async_jobs::JobPayload::Prompt {
                    session_id,
                    idempotency_key,
                    as_steer,
                    text,
                    images,
                    result,
                } => {
                    self.jobs.mark_done(channel, generation);
                    let is_current = self.state.session_id.as_deref() == Some(&session_id);
                    match result {
                        Ok(()) => {
                            if !as_steer {
                                self.jobs.mcp.waiting_for_prompt =
                                    self.jobs.mcp.configured && !self.jobs.mcp.initialized;
                            }
                            let messages = if is_current {
                                Some(&mut self.state.messages)
                            } else {
                                self.state
                                    .session_runtime_states
                                    .get_mut(&session_id)
                                    .map(|runtime| &mut runtime.messages)
                            };
                            if let Some(messages) = messages {
                                for msg in messages.iter_mut().filter(|m| {
                                    m.role == MessageRole::User
                                        && m.idempotency_key.as_deref()
                                            == Some(idempotency_key.as_str())
                                }) {
                                    msg.delivery = crate::prompt_queue::DeliveryState::Sent;
                                }
                            }
                            self.enqueue_workspace_sessions_refresh();
                        }
                        Err(err) => {
                            if !as_steer {
                                self.jobs.mcp.waiting_for_prompt = false;
                            }
                            // A steer that lost the race against a starting /
                            // finishing turn reports transient "busy". Re-queue
                            // it so the input is not lost; the queue retry tick
                            // sends it as soon as the turn actually ends (or as
                            // a steer once the reopened mailbox admits it).
                            let busy_retry = as_steer && err.contains("busy with another turn");
                            if busy_retry {
                                self.requeue_failed_prompt(
                                    &session_id,
                                    text,
                                    images,
                                    is_current,
                                    &idempotency_key,
                                );
                                self.jobs.mark_done(channel, generation);
                                self.jobs.push_info(
                                    "Steer arrived as the turn was switching steps — \
                                     delivering it now as a new turn.",
                                );
                                // The usual reason a steer hits "busy" is that
                                // the turn just finished (mailbox closed first,
                                // permit released after). Deliver immediately
                                // instead of waiting for the periodic tick, so
                                // the input starts its own turn right away
                                // instead of visibly bouncing to the queue.
                                self.flush_prompt_queue_if_idle();
                                continue;
                            }
                            let failed_text = if is_current {
                                if !as_steer {
                                    self.state.status = SessionStatus::Idle;
                                }
                                let mut failed = Vec::new();
                                for msg in self.state.messages.iter_mut().filter(|msg| {
                                    msg.role == MessageRole::User
                                        && msg.idempotency_key.as_deref()
                                            == Some(idempotency_key.as_str())
                                }) {
                                    msg.delivery = crate::prompt_queue::DeliveryState::Failed;
                                    failed.push(msg.content.clone());
                                }
                                (!failed.is_empty()).then(|| failed.join("\n\n"))
                            } else {
                                self.state
                                    .session_runtime_states
                                    .get_mut(&session_id)
                                    .and_then(|runtime| {
                                        if !as_steer {
                                            runtime.status = SessionStatus::Idle;
                                        }
                                        let mut failed = Vec::new();
                                        for msg in runtime.messages.iter_mut().filter(|msg| {
                                            msg.role == MessageRole::User
                                                && msg.idempotency_key.as_deref()
                                                    == Some(idempotency_key.as_str())
                                        }) {
                                            msg.delivery =
                                                crate::prompt_queue::DeliveryState::Failed;
                                            failed.push(msg.content.clone());
                                        }
                                        (!failed.is_empty()).then(|| failed.join("\n\n"))
                                    })
                            };
                            if let Some(text) = failed_text {
                                if is_current {
                                    if self.state.input.is_empty() {
                                        self.state.input.set_text(text);
                                    }
                                } else {
                                    let view = self
                                        .state
                                        .session_views
                                        .entry(session_id.clone())
                                        .or_default();
                                    view.draft = text;
                                    view.cursor = view.draft.len();
                                }
                            }
                            self.jobs.push_error(
                                Some(channel),
                                Some(generation),
                                format!(
                                    "{} failed: {err}",
                                    if as_steer { "Steer" } else { "Send" }
                                ),
                                true,
                                0,
                            );
                            if is_current {
                                self.system_message(format!(
                                    "{} error: {err}",
                                    if as_steer { "Steer" } else { "Send" }
                                ));
                            } else if let Some(runtime) =
                                self.state.session_runtime_states.get_mut(&session_id)
                            {
                                runtime.messages.push(DisplayMessage {
                                    role: MessageRole::System,
                                    content: format!("Error: {err}"),
                                    thinking: None,
                                    parts: Vec::new(),
                                    tool_calls: Vec::new(),
                                    delivery: crate::prompt_queue::DeliveryState::Sent,
                                    idempotency_key: None,
                                    thinking_ms: None,
                                    thinking_expanded: None,
                                    group_overrides: Vec::new(),
                                });
                            }
                        }
                    }
                }
                crate::async_jobs::JobPayload::QuestionReply {
                    session_id,
                    response,
                    result,
                } => {
                    self.jobs.mark_done(channel, generation);
                    self.apply_question_reply(&session_id, response, result);
                }
                crate::async_jobs::JobPayload::LocalShell { command, result } => {
                    self.jobs.mark_done(channel, generation);
                    self.apply_local_shell_result(&command, result);
                }
                crate::async_jobs::JobPayload::PluginAction { job, result } => {
                    self.jobs.mark_done(channel, generation);
                    self.apply_plugin_action_result(job, result).await;
                }
                crate::async_jobs::JobPayload::VersionCheck { result } => {
                    self.jobs.mark_done(channel, generation);
                    self.apply_version_check(result);
                }
                crate::async_jobs::JobPayload::FileComplete {
                    token_start,
                    query,
                    quoted,
                    result,
                } => {
                    self.jobs.mark_done(channel, generation);
                    // A failed completion is an empty menu, not a notice: the
                    // menu is a keystroke-by-keystroke convenience.
                    let items = match result {
                        Ok(reply) => crate::pi::autocomplete::items_from_rpc(&reply),
                        Err(_) => Vec::new(),
                    };
                    // Drop stale results if the cursor left this `@` token.
                    let text = self.state.input.text.clone();
                    let cursor = self.state.input.cursor.min(text.len());
                    let Some((live_start, live_query)) =
                        crate::pi::autocomplete::extract_at_token(&text, cursor)
                    else {
                        self.state.file_menu = None;
                        continue;
                    };
                    if live_start != token_start || live_query != query {
                        continue;
                    }
                    let selected = self
                        .state
                        .file_menu
                        .as_ref()
                        .filter(|m| m.token_start == token_start)
                        .map(|m| {
                            if items.is_empty() {
                                0
                            } else {
                                m.selected.min(items.len() - 1)
                            }
                        })
                        .unwrap_or(0);
                    self.state.file_menu = Some(FileMenuState {
                        items,
                        selected,
                        token_start,
                        query,
                        quoted,
                    });
                }
            }
        }
        received
    }

    fn apply_local_shell_result(
        &mut self,
        command: &str,
        result: Result<crate::async_jobs::LocalShellResult, String>,
    ) {
        match result {
            Ok(r) => {
                let code = r
                    .exit_code
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "?".into());
                let status = if r.timed_out {
                    "timeout".into()
                } else {
                    format!("exit {code}")
                };
                let header = format!("$ {command}  · {status} · {}ms", r.duration_ms);
                let body = if r.output.trim().is_empty() {
                    header
                } else {
                    format!("{header}\n{}", r.output.trim_end())
                };
                self.state.messages.push(DisplayMessage {
                    role: MessageRole::System,
                    content: body,
                    thinking: None,
                    parts: Vec::new(),
                    tool_calls: Vec::new(),
                    delivery: crate::prompt_queue::DeliveryState::Sent,
                    idempotency_key: None,
                    thinking_ms: None,
                    thinking_expanded: None,
                    group_overrides: Vec::new(),
                });
            }
            Err(err) => {
                self.system_message(format!("$ {command} failed: {err}"));
            }
        }
        self.state.follow_bottom = true;
        self.state.scroll_up = 0;
    }

    /// Adopt a `workspace.git_status` reply: `None` when the workspace is not
    /// a Git work tree or the trust record blocks Git metadata.
    fn apply_git_status(&mut self, data: Option<serde_json::Value>) {
        self.state.git_badge = data.as_ref().and_then(crate::git_badge::GitBadge::from_rpc);
    }

    /// Adopt a `runtime.status` reply: the server's effective sandbox mode.
    ///
    /// The footer badge used to read `config.sandbox.mode` from the TUI's own
    /// config copy, which in `--connect` / SSH mode describes the client's
    /// machine and resolves `auto` by the client's platform. A server that
    /// does not report one leaves the badge as it was (older servers).
    ///
    /// In remote-workspace mode the TUI talks to a *local bridge* server and
    /// `runtime.status` answers for that bridge; the sandbox that confines the
    /// session comes from the remote config snapshot (`remote.config`), so the
    /// bridge's answer is ignored rather than allowed to overwrite it.
    fn apply_runtime_status(&mut self, data: &serde_json::Value) {
        if self.remote_connection {
            return;
        }
        if let Some(mode) = data
            .get("sandbox")
            .and_then(|sandbox| sandbox.get("mode"))
            .and_then(|mode| mode.as_str())
            .map(str::trim)
            .filter(|mode| !mode.is_empty())
        {
            self.state.sandbox_mode = Some(mode.to_string());
        }
    }

    /// Adopt a `runtime.version_check` reply. The server owns the fetch, the
    /// cache and the comparison; the TUI only prints the hint it sends.
    ///
    /// A failed check is silent — the update hint is decoration, not an error
    /// worth a startup notice (and an older server that does not implement the
    /// method must not look like a broken install).
    fn apply_version_check(&mut self, result: Result<serde_json::Value, String>) {
        let Ok(reply) = result else {
            return;
        };
        let Some(status) = crate::version_check::VersionStatus::from_rpc(&reply) else {
            return;
        };
        if let Some(notice) = status.notice() {
            self.system_message(notice);
        }
    }

    fn apply_rpc_job_ok(
        &mut self,
        channel: crate::async_jobs::JobChannel,
        #[allow(unused_variables)] method: &str,
        data: serde_json::Value,
    ) {
        match channel {
            crate::async_jobs::JobChannel::SessionsList => {
                self.apply_workspace_sessions_list(Some(data));
            }
            crate::async_jobs::JobChannel::SessionsPicker => {
                self.apply_session_picker_list(data);
            }
            crate::async_jobs::JobChannel::SkillsList => {
                self.apply_skills_list(Some(data));
            }
            crate::async_jobs::JobChannel::PluginsList => {
                self.apply_plugins_list(Some(data));
            }
            crate::async_jobs::JobChannel::GitStatus => {
                self.apply_git_status(Some(data));
            }
            crate::async_jobs::JobChannel::RuntimeStatus => {
                self.apply_runtime_status(&data);
            }
            crate::async_jobs::JobChannel::McpStatus | crate::async_jobs::JobChannel::McpList => {
                self.jobs.apply_mcp_status(&data);
                if channel == crate::async_jobs::JobChannel::McpList {
                    // Manager open path may still want the picker rebuilt — handled by callers.
                }
            }
            _ => {}
        }
    }

    fn apply_rpc_job_err(
        &mut self,
        channel: crate::async_jobs::JobChannel,
        generation: u64,
        method: &str,
        err: String,
    ) {
        // Background session refresh failures are soft — show retryable notice.
        let retryable = matches!(
            channel,
            crate::async_jobs::JobChannel::SessionsList
                | crate::async_jobs::JobChannel::SessionsPicker
                | crate::async_jobs::JobChannel::McpStatus
                | crate::async_jobs::JobChannel::GitStatus
                | crate::async_jobs::JobChannel::SkillsList
                | crate::async_jobs::JobChannel::SessionPreview
                | crate::async_jobs::JobChannel::SessionResume
                | crate::async_jobs::JobChannel::Prompt
        );
        if channel == crate::async_jobs::JobChannel::GitStatus {
            // The badge is decoration: a failed poll just hides it, with no
            // notice (the server may not implement the method, or the
            // workspace may not be a repository).
            self.state.git_badge = None;
            return;
        }
        self.jobs.push_error(
            Some(channel),
            Some(generation),
            format!("{method} failed: {err}"),
            retryable,
            self.jobs.retry_count_for(channel),
        );
        // A failure leaves the error visible; the user can press `r`, and the
        // next periodic poll for list/status channels retries once the pending
        // slot clears.
    }

    /// Close the topmost transient UI (menus / pickers / agent views / search / shell).
    /// Returns true if something was dismissed. Does not touch the agent turn.
    fn dismiss_transient_ui(&mut self) -> bool {
        if self.state.quit_dialog.take().is_some() {
            self.state.quit_confirm = false;
            return true;
        }
        if self.state.plugin_prompt.take().is_some() {
            return true;
        }
        if self.state.session_delete_confirm.take().is_some() {
            return true;
        }
        if self.state.subagents_panel.is_some() {
            let showing_detail = self
                .state
                .subagents_panel
                .as_ref()
                .is_some_and(|panel| panel.detail);
            if showing_detail {
                if let Some(panel) = self.state.subagents_panel.as_mut() {
                    panel.detail = false;
                }
            } else {
                self.state.subagents_panel = None;
            }
            return true;
        }
        if self.state.list_picker.is_some() {
            self.pop_list_picker_level();
            return true;
        }
        if self.state.tasks_panel.is_some() {
            let showing_detail = self
                .state
                .tasks_panel
                .as_ref()
                .is_some_and(|panel| panel.detail.is_some());
            if showing_detail {
                // Esc from detail returns to the task list, not the main UI.
                if let Some(panel) = self.state.tasks_panel.as_mut() {
                    panel.detail = None;
                }
            } else {
                self.state.tasks_panel = None;
                // Swarm (or similar) may have been pushed before opening the panel.
                if self.state.list_picker.is_none() {
                    if let Some(prev) = self.state.list_picker_stack.pop() {
                        self.state.list_picker = Some(prev);
                    }
                }
            }
            return true;
        }
        if self.state.search.active {
            self.state.search.close();
            self.state.highlight_message = None;
            return true;
        }
        if self.state.file_menu.take().is_some() {
            return true;
        }
        if self.state.slash_menu.take().is_some() {
            return true;
        }
        if self.state.active_subagent_view.take().is_some() {
            self.state.follow_bottom = true;
            self.state.scroll_up = 0;
            if let Some(current_id) = self.state.session_id.clone() {
                self.state.tab_strip.ensure_active(&current_id, "main");
            }
            return true;
        }
        if self.state.mode == AppMode::Shell {
            self.state.mode = AppMode::Normal;
            return true;
        }
        false
    }

    fn has_transient_ui(&self) -> bool {
        self.state.quit_dialog.is_some()
            || self.state.plugin_prompt.is_some()
            || self.state.session_delete_confirm.is_some()
            || self.state.subagents_panel.is_some()
            || self.state.list_picker.is_some()
            || self.state.tasks_panel.is_some()
            || self.state.search.active
            || self.state.file_menu.is_some()
            || self.state.slash_menu.is_some()
            || self.state.active_subagent_view.is_some()
            || self.state.mode == AppMode::Shell
    }

    fn persist_active_session_marker(&self) {
        if let Some(sid) = self.state.session_id.as_deref() {
            // Scoped to this workspace so detaching here never hides another
            // project's default session (and vice versa).
            if let Err(error) =
                kkagent_config::save_active_session_for_dir(&self.state.working_dir, sid)
            {
                tracing::warn!(%error, "failed to save active-session");
            }
        }
    }

    fn prompt_queue_items_json(&self) -> Vec<serde_json::Value> {
        self.state
            .prompt_queue
            .items
            .iter()
            .map(|item| {
                serde_json::json!({
                    "id": item.id,
                    "text": item.text,
                    "images": item.images.iter().map(|(media_type, data)| {
                        serde_json::json!({
                            "media_type": media_type,
                            "data": data,
                        })
                    }).collect::<Vec<_>>(),
                    "as_steer": item.as_steer,
                })
            })
            .collect()
    }

    /// Fire-and-forget sync so reconnect can restore the next-turn queue.
    fn enqueue_prompt_queue_sync(&self) {
        let Some(session_id) = self.state.session_id.clone() else {
            return;
        };
        if !self.allows_background_detach {
            return;
        }
        let items = self.prompt_queue_items_json();
        let selected = self.state.prompt_queue.selected;
        let held = self.state.prompt_queue.held;
        let requester = self.client.requester();
        tokio::spawn(async move {
            let _ = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                requester.rpc_call(
                    "session.set_prompt_queue",
                    Some(serde_json::json!({
                        "session_id": session_id,
                        "selected": selected,
                        "items": items,
                        "held": held,
                    })),
                ),
            )
            .await;
        });
    }

    async fn sync_prompt_queue(&self) {
        let Some(session_id) = self.state.session_id.clone() else {
            return;
        };
        if !self.allows_background_detach {
            return;
        }
        let items = self.prompt_queue_items_json();
        let selected = self.state.prompt_queue.selected;
        let held = self.state.prompt_queue.held;
        match tokio::time::timeout(
            std::time::Duration::from_secs(2),
            self.client
                .set_prompt_queue_json(&session_id, selected, items, held),
        )
        .await
        {
            Ok(Ok(())) => {}
            Ok(Err(error)) => tracing::warn!(%error, "failed to sync prompt queue"),
            Err(_) => tracing::warn!("timed out syncing prompt queue"),
        }
    }

    async fn has_server_active_turns(&self) -> bool {
        if session_status_has_active_agent_loop(self.state.status) {
            return true;
        }
        if self
            .state
            .workspace_sessions
            .entries
            .iter()
            .any(|entry| session_status_has_active_agent_loop(entry.status))
        {
            return true;
        }
        match self.client.has_active_turns().await {
            Ok(active) => active,
            Err(error) => {
                tracing::warn!(%error, "failed to query active turns");
                false
            }
        }
    }

    async fn apply_quit_dialog(&mut self, choice: usize) -> anyhow::Result<()> {
        self.state.quit_dialog = None;
        match choice {
            0 => {
                // Terminate: interrupt then exit (server stays up).
                if let Some(sid) = self.state.session_id.clone() {
                    if let Err(error) = self
                        .client
                        .interrupt_and_cancel_background(&sid, "tui-quit")
                        .await
                    {
                        self.system_message(format!("Failed to interrupt turn: {error}"));
                    } else {
                        self.state.status = SessionStatus::Cancelling;
                    }
                }
                self.sync_prompt_queue().await;
                self.state.should_quit = true;
            }
            1 => {
                // Background: keep turn, save session, exit.
                self.sync_prompt_queue().await;
                self.persist_active_session_marker();
                self.state.should_quit = true;
            }
            _ => {
                // Cancel: stay in TUI.
                self.state.quit_confirm = false;
            }
        }
        Ok(())
    }

    /// Esc: return to parent picker if any, otherwise close.
    fn pop_list_picker_level(&mut self) {
        let closing_history_edit = self
            .state
            .list_picker
            .as_ref()
            .is_some_and(|picker| picker.kind == ListPickerKind::HistoryEdit);
        self.state.session_picker_preview = None;
        self.state.session_delete_confirm = None;
        if let Some(prev) = self.state.list_picker_stack.pop() {
            self.state.list_picker = Some(prev);
        } else {
            self.state.list_picker = None;
        }
        if closing_history_edit {
            self.state.history_edit_turns.clear();
        }
    }

    fn clear_list_pickers(&mut self) {
        self.state.list_picker = None;
        self.state.list_picker_stack.clear();
        self.state.plugin_prompt = None;
        self.state.plugin_marketplace_source = None;
        self.state.plugin_selected_id = None;
        self.state.cron_selected_id = None;
        self.state.session_picker_preview = None;
        self.state.session_delete_confirm = None;
        self.state.history_edit_turns.clear();
    }

    /// Replace the active picker without touching the stack (refresh same surface).
    fn replace_list_picker(&mut self, next: ListPickerState) {
        self.state.session_picker_preview = None;
        self.state.session_delete_confirm = None;
        self.state.list_picker = Some(next);
    }

    /// Reset picker navigation before opening a slash-command root surface.
    fn begin_root_picker(&mut self) {
        self.state.list_picker_stack.clear();
        self.state.plugin_prompt = None;
        self.state.plugin_marketplace_source = None;
        self.state.plugin_selected_id = None;
        self.state.cron_selected_id = None;
        self.state.session_picker_preview = None;
        self.state.session_delete_confirm = None;
        self.state.history_edit_turns.clear();
    }

    fn flush_pending_scroll(&mut self, scroll_delta: &mut i32) {
        if *scroll_delta != 0 {
            let load_earlier = *scroll_delta > 0;
            self.state.scroll_lines(*scroll_delta);
            *scroll_delta = 0;
            // A scroll rewrites the whole transcript while the terminal's
            // physical cells may already have diverged from ratatui's buffer
            // model (torn wide-char writes over SSH, stale diff skips). A
            // sparse diff then leaves ghost text that only F5 could heal.
            // Repaint fully on every scroll instead — scrolls happen at human
            // speed, so the extra full-frame write is cheap and turns the
            // F5-recovery path into an automatic one.
            self.force_full_redraw = true;
            // While dragging, remap focus to the same screen cell under a new scroll.
            if self.state.selection_dragging {
                self.update_selection_focus_from_last_mouse();
            }
            if load_earlier {
                self.enqueue_earlier_history_if_at_top();
            }
        }
    }

    fn enqueue_earlier_history_if_at_top(&mut self) {
        if self.state.mode == AppMode::Btw
            || self.state.history_loading
            || self.state.scroll_up != self.state.max_scroll_up()
        {
            return;
        }
        let Some(oldest) = self.state.history_oldest_index.filter(|oldest| *oldest > 0) else {
            return;
        };
        let Some(session_id) = self.state.session_id.clone() else {
            return;
        };
        // Even when the currently loaded page fits in the viewport, scrolling
        // upward expresses an intent to read older content. Keep that anchor
        // instead of snapping back to the bottom when the page arrives.
        self.state.follow_bottom = false;
        self.state.history_loading = true;
        self.jobs
            .spawn_session_history(self.client.requester(), session_id, oldest, 40);
    }

    fn update_selection_focus_from_last_mouse(&mut self) {
        let Some((column, row)) = self.state.last_mouse else {
            return;
        };
        let fake = crossterm::event::MouseEvent {
            kind: MouseEventKind::Moved,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        };
        if let Some(pos) = self.mouse_to_cell(&fake) {
            if let Some(sel) = self.state.selection.as_mut() {
                sel.focus = pos;
            }
        }
    }

    /// Map a mouse event to an absolute transcript cell, if inside the pane.
    fn mouse_to_cell(
        &self,
        mouse: &crossterm::event::MouseEvent,
    ) -> Option<crate::selection::CellPos> {
        let area = self.state.transcript_area;
        if area.width == 0 || area.height == 0 {
            return None;
        }
        if mouse.column < area.x
            || mouse.row < area.y
            || mouse.column >= area.x.saturating_add(area.width)
            || mouse.row >= area.y.saturating_add(area.height)
        {
            return None;
        }
        let local_x = mouse.column.saturating_sub(area.x);
        let local_y = mouse.row.saturating_sub(area.y);
        let max_scroll = self.state.max_scroll_up();
        let scroll_from_top = max_scroll.saturating_sub(self.state.scroll_up);
        let line = scroll_from_top as usize + local_y as usize;
        Some(crate::selection::CellPos { line, col: local_x })
    }

    fn clear_selection(&mut self) {
        self.state.selection = None;
        self.state.selection_dragging = false;
        self.state.click_history.clear();
    }

    /// Classify a click as single/double/triple based on recent click history
    /// and return a selection matching the click count (word / line).
    fn classify_click(
        &mut self,
        pos: crate::selection::CellPos,
    ) -> (u8, crate::selection::TextSelection) {
        const MULTI_CLICK_MS: u64 = 500;
        let now = std::time::Instant::now();
        // Drop stale click history first.
        self.state
            .click_history
            .retain(|c| now.duration_since(c.when).as_millis() <= MULTI_CLICK_MS as u128 * 2);
        let last = self.state.click_history.last();
        let same_line = last.map(|c| c.at.line == pos.line).unwrap_or(false);
        let distance_ok = last
            .map(|c| c.at.line == pos.line && c.at.col.abs_diff(pos.col) <= 5)
            .unwrap_or(false);
        let count = match last {
            Some(c)
                if same_line
                    && distance_ok
                    && c.count == 1
                    && now.duration_since(c.when).as_millis() <= MULTI_CLICK_MS as u128 =>
            {
                2
            }
            Some(c)
                if same_line
                    && distance_ok
                    && c.count == 2
                    && now.duration_since(c.when).as_millis() <= MULTI_CLICK_MS as u128 =>
            {
                3
            }
            _ => 1,
        };
        (
            count,
            crate::selection::select_by_click(&self.state.select_rows, pos, count),
        )
    }

    /// Copy the composer's own selection to the clipboard with a toast.
    fn copy_composer_selection(&mut self) {
        let Some(text) = self.state.input.selected_text() else {
            return;
        };
        let (message, ok) = match copy_to_clipboard(&text) {
            Ok(()) => {
                let n = text.chars().count();
                (format!("Copied {n} chars."), true)
            }
            Err(e) => (format!("Copy failed: {e}"), false),
        };
        self.state.copy_toast = Some(CopyToast {
            message,
            until: std::time::Instant::now() + std::time::Duration::from_millis(1500),
        });
        if ok {
            self.state.input.clear_selection();
        }
    }

    fn selection_copy_text(&self) -> Option<String> {
        let sel = self.state.selection?;
        let text = crate::selection::extract_text(&self.state.select_rows, sel);
        if text.is_empty() {
            None
        } else {
            Some(text)
        }
    }

    fn copy_selection_or_msg(&mut self) -> bool {
        let Some(text) = self.selection_copy_text() else {
            return false;
        };
        match copy_to_clipboard(&text) {
            Ok(()) => {
                let n = text.chars().count();
                self.state.copy_toast = Some(CopyToast {
                    message: format!("Copied {n} chars."),
                    until: std::time::Instant::now() + std::time::Duration::from_millis(1500),
                });
                self.clear_selection();
                true
            }
            Err(e) => {
                self.state.copy_toast = Some(CopyToast {
                    message: format!("Copy failed: {e}"),
                    until: std::time::Instant::now() + std::time::Duration::from_millis(1500),
                });
                true // still consume the copy shortcut — selection was intentional
            }
        }
    }

    fn collect_mouse(
        &mut self,
        mouse: crossterm::event::MouseEvent,
        scroll_delta: &mut i32,
    ) -> bool {
        let previous_hover = self.state.strip_hover_title.clone();
        let previous_selection = self.state.selection;
        let previous_input_selection = self.state.input.selection;
        self.state.last_mouse = Some((mouse.column, mouse.row));

        let over_strip = self.mouse_over_session_strip(&mouse);
        if over_strip {
            self.state.strip_hover_title = self
                .hit_session_strip(mouse.column)
                .map(|h| h.full_title.clone());
        } else {
            self.state.strip_hover_title = None;
        }

        match mouse.kind {
            MouseEventKind::ScrollUp if over_strip => {
                self.state.pending_strip_action = Some(StripAction::Cycle(-1));
            }
            MouseEventKind::ScrollDown if over_strip => {
                self.state.pending_strip_action = Some(StripAction::Cycle(1));
            }
            MouseEventKind::ScrollUp => {
                if self.state.mode == AppMode::Btw {
                    self.state.btw.scroll_lines(3);
                } else {
                    *scroll_delta = scroll_delta.saturating_add(3);
                }
            }
            MouseEventKind::ScrollDown => {
                if self.state.mode == AppMode::Btw {
                    self.state.btw.scroll_lines(-3);
                } else {
                    *scroll_delta = scroll_delta.saturating_sub(3);
                }
            }
            MouseEventKind::Down(MouseButton::Left) if over_strip => {
                self.flush_pending_scroll(scroll_delta);
                if let Some(hit) = self.hit_session_strip(mouse.column) {
                    self.state.pending_strip_action =
                        Some(StripAction::Switch(hit.session_id.clone()));
                }
                self.clear_selection();
            }
            MouseEventKind::Down(MouseButton::Left) => {
                self.flush_pending_scroll(scroll_delta);
                // Goal chip click: toggle the judge-records popup.
                if let Some((row, x0, x1)) = self.state.footer_goal_chip {
                    if mouse.row == row && mouse.column >= x0 && mouse.column <= x1 {
                        self.state.goal_judge_panel_open = !self.state.goal_judge_panel_open;
                        self.clear_selection();
                        return true;
                    }
                }
                if self.state.goal_judge_panel_open {
                    self.state.goal_judge_panel_open = false;
                }
                if let Some(byte) = self.mouse_to_composer_byte(&mouse) {
                    // Composer click: a transcript selection loses its meaning.
                    self.clear_selection();
                    match self.classify_composer_click(byte) {
                        2 => self.state.input.select_word_at(byte),
                        3 => self.state.input.select_line_at(byte),
                        _ => self.state.input.begin_selection(byte),
                    }
                    self.state.input_dragging = true;
                } else if let Some(pos) = self.mouse_to_cell(&mouse) {
                    // Clicking the transcript drops the composer selection.
                    self.state.input.clear_selection();
                    if self.toggle_clicked_tool_output(pos.line) {
                        self.state.pending_tool_click_anchor = Some((
                            pos.line,
                            mouse.row.saturating_sub(self.state.transcript_area.y),
                        ));
                        self.clear_selection();
                        return true;
                    }
                    let (count, selection) = self.classify_click(pos);
                    self.state.selection = Some(selection);
                    self.state.selection_dragging = true;
                    self.state.click_history = vec![ClickRecord {
                        at: pos,
                        when: std::time::Instant::now(),
                        count,
                    }];
                } else {
                    // Click outside transcript clears selections.
                    self.clear_selection();
                    self.state.input.clear_selection();
                }
            }
            MouseEventKind::Drag(MouseButton::Left) if self.state.input_dragging => {
                if let Some(byte) = self.mouse_to_composer_byte(&mouse) {
                    self.state.input.update_selection(byte);
                }
            }
            MouseEventKind::Drag(MouseButton::Left) if self.state.selection_dragging => {
                // A drag is no longer part of a multi-click sequence. Keeping
                // this record would make the next click look like a double click.
                self.state.click_history.clear();
                if let Some(pos) = self.mouse_to_cell(&mouse) {
                    if let Some(sel) = self.state.selection.as_mut() {
                        sel.focus = pos;
                    }
                }
            }
            MouseEventKind::Up(MouseButton::Left) if self.state.input_dragging => {
                // A non-empty selection survives; a plain click leaves just the caret.
                self.state.input.end_selection();
                self.state.input_dragging = false;
            }
            MouseEventKind::Up(MouseButton::Left) if self.state.selection_dragging => {
                let click_count = self
                    .state
                    .click_history
                    .last()
                    .map(|click| click.count)
                    .unwrap_or(1);
                // Word/line selections already have exact boundaries. Only a
                // single-click drag should use the mouse-up cell as its focus.
                if click_count == 1 {
                    if let Some(pos) = self.mouse_to_cell(&mouse) {
                        if let Some(sel) = self.state.selection.as_mut() {
                            sel.focus = pos;
                        }
                    }
                }
                self.state.selection_dragging = false;
                // Only drop the selection if it is still empty after mouse up
                // (i.e. a plain click without drag or multi-click). Word/line
                // selections from double/triple click have non-empty ranges and
                // are kept.
                let drop = match self.state.selection {
                    Some(s) => s.is_empty(),
                    None => true,
                };
                if drop {
                    // Preserve the first click so the next one can be classified
                    // as a double click. Other clear paths intentionally reset it.
                    self.state.selection = None;
                }
            }
            _ => {}
        }

        match mouse.kind {
            MouseEventKind::Moved => previous_hover != self.state.strip_hover_title,
            MouseEventKind::Drag(MouseButton::Left) => {
                previous_hover != self.state.strip_hover_title
                    || previous_selection != self.state.selection
                    || previous_input_selection != self.state.input.selection
            }
            _ => true,
        }
    }

    /// Map a mouse event to a composer byte offset, if inside the composer
    /// content area. Rows scrolled out of view (via `input_scroll`) and clicks
    /// in the border/prefix chrome are ignored.
    fn mouse_to_composer_byte(&self, mouse: &crossterm::event::MouseEvent) -> Option<usize> {
        let area = self.state.input_area;
        if area.width == 0 || area.height == 0 {
            return None;
        }
        if mouse.column < area.x
            || mouse.row < area.y
            || mouse.column >= area.x.saturating_add(area.width)
            || mouse.row >= area.y.saturating_add(area.height)
        {
            return None;
        }
        let row = mouse.row.saturating_sub(area.y) + self.state.input_scroll;
        let col = mouse.column.saturating_sub(area.x);
        crate::components::byte_at_visual_cell(
            &self.state.input.text,
            self.state.input_content_width as usize,
            row,
            col,
        )
    }

    /// Classify a composer click as single/double/triple based on the previous
    /// click's byte position and recency.
    fn classify_composer_click(&mut self, byte: usize) -> u8 {
        const MULTI_CLICK_MS: u64 = 500;
        let now = std::time::Instant::now();
        let count = match self.state.composer_click {
            Some((at, when, count))
                if at.abs_diff(byte) <= 4
                    && count < 3
                    && now.duration_since(when).as_millis() <= MULTI_CLICK_MS as u128 =>
            {
                count + 1
            }
            _ => 1,
        };
        self.state.composer_click = Some((byte, now, count));
        count
    }

    fn mouse_over_session_strip(&self, mouse: &crossterm::event::MouseEvent) -> bool {
        let area = self.state.footer_area;
        if area.width == 0 || area.height < 2 {
            return false;
        }
        // Session strip lives on the second footer row.
        let strip_row = area.y.saturating_add(1);
        mouse.row == strip_row
            && mouse.column >= area.x
            && mouse.column < area.x.saturating_add(area.width)
            && !self.state.session_strip_hits.is_empty()
    }

    fn toggle_clicked_tool_output(&mut self, line: usize) -> bool {
        let Some(hit) = self
            .state
            .tool_expand_hits
            .iter()
            .find(|hit| hit.line == line)
            .copied()
        else {
            return false;
        };
        let global_expanded = self.state.tool_output_expanded;
        let Some(message) = self.state.messages.get_mut(match hit.target {
            ToolExpandTarget::Part { message, .. }
            | ToolExpandTarget::Legacy { message, .. }
            | ToolExpandTarget::Plan { message }
            | ToolExpandTarget::Compaction { message, .. }
            | ToolExpandTarget::Thinking { message }
            | ToolExpandTarget::Group { message, .. }
            | ToolExpandTarget::HistoryTool { message, .. } => message,
        }) else {
            return false;
        };
        match hit.target {
            ToolExpandTarget::Group { slot, expanded, .. } => {
                if message.role != MessageRole::Assistant {
                    return false;
                }
                message.set_group_override(slot, !expanded);
            }
            ToolExpandTarget::HistoryTool { part, tool, .. } => {
                let Some(DisplayPart::ToolHistory(history)) = message.parts.get_mut(part) else {
                    return false;
                };
                let Some(tool) = history.tools.get_mut(tool) else {
                    return false;
                };
                tool.collapsed = !tool.collapsed;
                tool.user_overridden = true;
            }
            ToolExpandTarget::Thinking { .. } => {
                if message.role != MessageRole::Assistant || message.thinking.is_none() {
                    return false;
                }
                let current = message.thinking_expanded.unwrap_or(global_expanded);
                message.thinking_expanded = Some(!current);
            }
            ToolExpandTarget::Plan { .. } => {
                if message.role != MessageRole::Plan {
                    return false;
                }
                self.state.plan_transcript_collapsed = !self.state.plan_transcript_collapsed;
                self.state.plan_transcript_overridden = true;
            }
            ToolExpandTarget::Compaction { part, .. } => {
                if let Some(DisplayPart::CompactionHistory(history)) = message.parts.get_mut(part) {
                    history.expanded = !history.expanded;
                    history.user_overridden = true;
                }
            }
            ToolExpandTarget::Part { part, .. } => match message.parts.get_mut(part) {
                Some(DisplayPart::Tool(tool)) => {
                    tool.collapsed = !tool.collapsed;
                    tool.user_overridden = true;
                }
                Some(DisplayPart::ToolHistory(history)) => {
                    history.expanded = !history.expanded;
                    history.user_overridden = true;
                }
                _ => return false,
            },
            ToolExpandTarget::Legacy { tool, .. } => {
                let Some(tool) = message.tool_calls.get_mut(tool) else {
                    return false;
                };
                tool.collapsed = !tool.collapsed;
                tool.user_overridden = true;
            }
        }
        true
    }

    fn hit_session_strip(&self, column: u16) -> Option<&crate::chrome::SessionStripHit> {
        let col = column as usize;
        self.state
            .session_strip_hits
            .iter()
            .find(|h| col >= h.x0 && col < h.x1)
    }

    async fn handle_key(&mut self, key: KeyEvent) -> anyhow::Result<()> {
        if !crate::platform_keys::is_actionable_key_event(&key) {
            return Ok(());
        }
        let key = crate::platform_keys::normalize_key_event(key);

        // F5: force a full repaint in any mode. Ratatui diffs against its own
        // buffer model, so ghost cells from a torn SSH frame or an injected
        // escape byte survive normal redraws; this resyncs the terminal.
        // (Ctrl+L stays bound to the editor's input-box ToggleExpand.)
        if key.code == KeyCode::F(5) {
            self.force_full_redraw = true;
            return Ok(());
        }

        // Quit dialog (turn still running): Terminate / Background / Cancel
        if self.state.quit_dialog.is_some() {
            match key.code {
                KeyCode::Up | KeyCode::BackTab | KeyCode::Left => {
                    if let Some(dialog) = self.state.quit_dialog.as_mut() {
                        dialog.selected = dialog.selected.saturating_sub(1);
                    }
                }
                KeyCode::Down | KeyCode::Tab | KeyCode::Right => {
                    if let Some(dialog) = self.state.quit_dialog.as_mut() {
                        dialog.selected = (dialog.selected + 1).min(2);
                    }
                }
                KeyCode::Char('t') | KeyCode::Char('T') => {
                    self.apply_quit_dialog(0).await?;
                }
                KeyCode::Char('b') | KeyCode::Char('B') => {
                    self.apply_quit_dialog(1).await?;
                }
                KeyCode::Esc => {
                    self.apply_quit_dialog(2).await?;
                }
                KeyCode::Enter => {
                    let selected = self
                        .state
                        .quit_dialog
                        .as_ref()
                        .map(|dialog| dialog.selected)
                        .unwrap_or(2);
                    self.apply_quit_dialog(selected).await?;
                }
                _ => {}
            }
            return Ok(());
        }

        // Ctrl+J: toggle the judge discussion window (goal chip alternative).
        if key.code == KeyCode::Char('j') && key.modifiers.contains(KeyModifiers::CONTROL) {
            self.state.goal_judge_panel_open = !self.state.goal_judge_panel_open;
            self.clear_selection();
            return Ok(());
        }

        // Goal judge window: capture all keys while open (chat composer).
        if self.state.goal_judge_panel_open {
            match key.code {
                KeyCode::Esc => {
                    self.state.goal_judge_panel_open = false;
                    return Ok(());
                }
                KeyCode::Enter if !key.modifiers.contains(KeyModifiers::SHIFT) => {
                    self.submit_judge_chat().await?;
                    return Ok(());
                }
                KeyCode::Backspace => {
                    self.state.judge_chat_input.pop();
                    return Ok(());
                }
                KeyCode::Char(c)
                    if !key.modifiers.contains(KeyModifiers::CONTROL)
                        && !key.modifiers.contains(KeyModifiers::ALT) =>
                {
                    self.state.judge_chat_input.push(c);
                    return Ok(());
                }
                _ => {}
            }
        }

        // Ctrl+B: background detach (standalone / --connect only)
        if key.code == KeyCode::Char('b')
            && key.modifiers.contains(KeyModifiers::CONTROL)
            && self.allows_background_detach
        {
            if self.state.mode != AppMode::Normal {
                return Ok(());
            }
            if self.has_transient_ui() {
                let _ = self.dismiss_transient_ui();
                return Ok(());
            }
            self.sync_prompt_queue().await;
            self.persist_active_session_marker();
            self.state.should_quit = true;
            return Ok(());
        }

        // Esc while a menu/overlay is open: only dismiss that UI — never interrupt
        // an in-flight turn. Ctrl-C still cancels the turn below.
        if matches!(key.code, KeyCode::Esc) && self.dismiss_transient_ui() {
            self.state.pending_esc_ms = None;
            self.state.quit_confirm = false;
            return Ok(());
        }

        if self.state.plugin_prompt.is_some() {
            match key.code {
                KeyCode::Enter => self.submit_plugin_prompt().await?,
                KeyCode::Backspace => {
                    if let Some(prompt) = self.state.plugin_prompt.as_mut() {
                        prompt.value.pop();
                    }
                }
                KeyCode::Char(c)
                    if !key.modifiers.contains(KeyModifiers::CONTROL)
                        && !key.modifiers.contains(KeyModifiers::ALT) =>
                {
                    if let Some(prompt) = self.state.plugin_prompt.as_mut() {
                        prompt.value.push(c);
                    }
                }
                _ => {}
            }
            return Ok(());
        }

        // Close/delete session confirm (Tab strip Ctrl-D or /sessions Ctrl-D).
        if self.state.session_delete_confirm.is_some() {
            match key.code {
                KeyCode::Up | KeyCode::BackTab | KeyCode::Left => {
                    if let Some(ref mut confirm) = self.state.session_delete_confirm {
                        confirm.selected = 0;
                    }
                }
                KeyCode::Down | KeyCode::Tab | KeyCode::Right => {
                    if let Some(ref mut confirm) = self.state.session_delete_confirm {
                        confirm.selected = 1;
                    }
                }
                KeyCode::Enter => {
                    let yes = self
                        .state
                        .session_delete_confirm
                        .as_ref()
                        .is_some_and(|c| c.selected == 1);
                    self.confirm_delete_session(yes).await?;
                }
                KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('N') => {
                    self.confirm_delete_session(false).await?;
                }
                KeyCode::Char('y') | KeyCode::Char('Y') => {
                    self.confirm_delete_session(true).await?;
                }
                _ => {}
            }
            return Ok(());
        }

        // Esc clears in-app selection before interrupt / other Esc handling.
        if matches!(key.code, KeyCode::Esc) && self.state.selection.is_some() {
            self.clear_selection();
            self.state.pending_esc_ms = None;
            self.state.quit_confirm = false;
            return Ok(());
        }
        // Same for a composer selection: Esc folds the selection without
        // falling through to interrupt / quit.
        if matches!(key.code, KeyCode::Esc) && self.state.input.selection_active() {
            self.state.input.clear_selection();
            self.state.pending_esc_ms = None;
            self.state.quit_confirm = false;
            return Ok(());
        }

        // Platform copy shortcut with a non-empty selection copies; otherwise
        // fall through to interrupt / quit. macOS prefers ⌘C but also accepts
        // Ctrl+C (stock Terminal.app does not forward ⌘C); other platforms
        // use Ctrl+C. The composer's own selection wins when active.
        if crate::platform_keys::is_copy_shortcut(&key) {
            if self.state.input.selection_active() {
                self.copy_composer_selection();
                self.state.quit_confirm = false;
                return Ok(());
            }
            if self.copy_selection_or_msg() {
                self.state.quit_confirm = false;
                return Ok(());
            }
        }

        // A plan review is a blocking approval, but Esc should only fold its modal.
        // Keep the server waiter alive so Enter can restore the same approval.
        // Ctrl+C uses the quit-confirm / dialog path below instead of interrupting here.
        let plan_review_pending = self
            .state
            .approval_pending
            .as_ref()
            .is_some_and(|approval| approval.is_plan_review);
        let visible_approval_pending = self
            .state
            .approval_pending
            .as_ref()
            .is_some_and(|approval| !approval.hidden);
        if plan_review_pending && matches!(key.code, KeyCode::Esc) {
            if let Some(approval) = self.state.approval_pending.as_mut() {
                if approval.feedback_mode {
                    approval.feedback_mode = false;
                    approval.feedback.clear();
                } else {
                    approval.hidden = true;
                }
            }
            self.state.pending_esc_ms = None;
            self.state.quit_confirm = false;
            return Ok(());
        }
        if matches!(key.code, KeyCode::Enter)
            && self
                .state
                .approval_pending
                .as_ref()
                .is_some_and(|approval| approval.is_plan_review && approval.hidden)
        {
            if let Some(approval) = self.state.approval_pending.as_mut() {
                approval.hidden = false;
            }
            self.state.pending_esc_ms = None;
            self.state.quit_confirm = false;
            return Ok(());
        }

        // Busy turn with no overlay: Esc interrupts and stays in the TUI.
        // Ctrl+C is intentionally not handled here — it drives quit confirm / dialog.
        if !matches!(self.state.status, SessionStatus::Idle)
            && matches!(key.code, KeyCode::Esc)
            && !visible_approval_pending
            && self.state.question_pending.is_none()
        {
            if let Some(sid) = self.state.session_id.clone() {
                match self.client.interrupt_with_source(&sid, "tui-esc").await {
                    Ok(()) => {
                        self.hold_prompt_queue_after_interrupt();
                        self.system_message("Interrupted — cancelling in-flight tools…".into());
                    }
                    Err(e) => {
                        self.system_message(format!("Interrupt failed: {e}"));
                    }
                }
            }
            self.state.pending_esc_ms = None;
            self.state.quit_confirm = false;
            self.jobs.mcp.waiting_for_prompt = false;
            return Ok(());
        }

        // Retry the latest failed background RPC when the composer is empty.
        if matches!(key.code, KeyCode::Char('r') | KeyCode::Char('R'))
            && self.state.input.is_empty()
            && self.state.list_picker.is_none()
            && self.state.tasks_panel.is_none()
            && self.state.slash_menu.is_none()
            && self.state.file_menu.is_none()
            && self.state.approval_pending.is_none()
            && self.state.question_pending.is_none()
        {
            if let Some((channel, _gen, method, params, retry_count)) =
                self.jobs.take_retryable_error()
            {
                if self.jobs.can_auto_retry(retry_count) {
                    // The retry carries the count forward, so a request that
                    // keeps failing eventually hits the cap instead of being
                    // retried forever.
                    self.jobs.spawn_rpc_with_retry(
                        self.client.requester(),
                        channel,
                        method,
                        params,
                        Some(format!("Retrying {}", channel.label())),
                        true,
                        retry_count + 1,
                    );
                } else {
                    self.jobs.push_error(
                        Some(channel),
                        None,
                        format!("{}: retry limit reached", channel.label()),
                        false,
                        retry_count,
                    );
                }
                return Ok(());
            }
        }

        // Transcript search overlay (Ctrl-F)
        if self.state.search.active {
            return self.handle_search_key(key).await;
        }

        // Ctrl+G (BTW toggle) punches through a visible approval / plan-review
        // modal. BTW is an independent side question that does not touch the
        // pending approval on the server, so entering it while the modal is up
        // is safe — `enter_btw_view` hides the modal (stack-like), and
        // `exit_btw_view` restores it so the user can resume the approval.
        if key.code == KeyCode::Char('g')
            && key.modifiers.contains(KeyModifiers::CONTROL)
            && self
                .state
                .approval_pending
                .as_ref()
                .is_some_and(|a| !a.hidden)
        {
            if self.state.mode == AppMode::Btw {
                self.exit_btw_view();
            } else {
                self.enter_btw_view();
            }
            return Ok(());
        }

        // Handle approval panel first (plan review / permission approval).
        // The agent loop ensures AskUserQuestion and ExitPlanMode never run in
        // the same step, so in practice only one is pending. If both somehow
        // exist (e.g. across turns), the approval modal takes precedence.
        // When BTW owns the surface `enter_btw_view` has already set
        // `approval.hidden = true`, so this branch is skipped and keystrokes
        // reach the BTW composer instead.
        if self
            .state
            .approval_pending
            .as_ref()
            .is_some_and(|approval| !approval.hidden)
        {
            let approval = self
                .state
                .approval_pending
                .as_mut()
                .expect("approval checked above");
            let n = approval.choices.len().max(1);
            if approval.feedback_mode {
                match key.code {
                    KeyCode::Esc => {
                        approval.feedback_mode = false;
                        approval.feedback.clear();
                    }
                    KeyCode::Enter => {
                        let feedback = approval.feedback.clone();
                        let choice = approval.choices.get(approval.selected).cloned();
                        if let Some(choice) = choice {
                            self.respond_approval_choice(choice, Some(feedback)).await?;
                        }
                    }
                    KeyCode::Backspace => {
                        approval.feedback.pop();
                    }
                    KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                        approval.feedback.push(c);
                    }
                    KeyCode::Up | KeyCode::Down => {
                        approval.feedback_mode = false;
                    }
                    _ => {}
                }
                return Ok(());
            }
            match key.code {
                KeyCode::Char(c) if c.is_ascii_digit() => {
                    let idx = (c as u8 - b'1') as usize;
                    if idx < approval.choices.len() {
                        let choice = approval.choices[idx].clone();
                        if choice.requires_feedback {
                            approval.selected = idx;
                            approval.feedback_mode = true;
                            approval.feedback.clear();
                        } else {
                            self.respond_approval_choice(choice, None).await?;
                        }
                    }
                }
                // Esc stops the turn, like everywhere else. It used to answer
                // `Rejected`, which only fails this one tool call: the model
                // got "rejected by user" and its next LLM request started at
                // once. Declining while letting the model carry on stays one
                // keypress away via the explicit reject choice.
                KeyCode::Esc => {
                    self.respond_approval_choice(
                        ApprovalChoice {
                            label: "cancel".into(),
                            decision: kkagent_protocol::ApprovalDecision::Cancelled,
                            selected_label: "cancel".into(),
                            requires_feedback: false,
                            scope: None,
                        },
                        None,
                    )
                    .await?;
                    self.hold_prompt_queue_after_interrupt();
                }
                KeyCode::Up if approval.selected > 0 => {
                    approval.selected -= 1;
                }
                KeyCode::Down if approval.selected + 1 < n => {
                    approval.selected += 1;
                }
                KeyCode::Enter => {
                    let choice = approval.choices.get(approval.selected).cloned();
                    if let Some(choice) = choice {
                        if choice.requires_feedback {
                            approval.feedback_mode = true;
                            approval.feedback.clear();
                        } else {
                            self.respond_approval_choice(choice, None).await?;
                        }
                    }
                }
                _ => {}
            }
            return Ok(());
        }

        // Ctrl+C must reach quit handling even while an answer is in flight.
        if self.state.question_pending.is_some()
            && !(key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL))
        {
            return self.handle_question_key(key);
        }

        // Subagents browser overlay (`/agents`)
        if self.state.subagents_panel.is_some() {
            match key.code {
                KeyCode::Up => {
                    if let Some(ref mut p) = self.state.subagents_panel {
                        if p.detail {
                            // no-op in detail for now
                        } else if p.selected > 0 {
                            p.selected -= 1;
                        }
                    }
                    return Ok(());
                }
                KeyCode::Down => {
                    if let Some(ref mut p) = self.state.subagents_panel {
                        if !p.detail && !self.state.subagents.entries.is_empty() {
                            p.selected = (p.selected + 1) % self.state.subagents.entries.len();
                        }
                    }
                    return Ok(());
                }
                KeyCode::Enter => {
                    // Open the selected child transcript. The footer keeps a
                    // single aggregate `agents` entry instead of one tab per
                    // child.
                    let entry = self
                        .state
                        .subagents
                        .entries
                        .get(self.state.subagents_panel.as_ref().map_or(0, |p| {
                            p.selected
                                .min(self.state.subagents.entries.len().saturating_sub(1))
                        }))
                        .cloned();
                    if let Some(entry) = entry {
                        // Close the overlay panel.
                        self.state.subagents_panel = None;
                        // Activate the subagent view: the message area renders
                        // this subagent's full transcript using the normal
                        // transcript renderer.
                        self.state.active_subagent_view = Some(entry.id.clone());
                        self.state.follow_bottom = true;
                        self.state.scroll_up = 0;
                    }
                    return Ok(());
                }
                KeyCode::Esc | KeyCode::Char('q') => {
                    if let Some(ref mut p) = self.state.subagents_panel {
                        if p.detail {
                            p.detail = false;
                        } else {
                            self.state.subagents_panel = None;
                        }
                    }
                    return Ok(());
                }
                _ => {}
            }
        }

        // Tasks browser overlay (`/tasks` and `/ps`)
        if self.state.tasks_panel.is_some() {
            // Detail view: scroll output, refresh, stop, or go back.
            let in_detail = self
                .state
                .tasks_panel
                .as_ref()
                .is_some_and(|p| p.detail.is_some());
            if in_detail {
                match key.code {
                    KeyCode::Up => {
                        self.nudge_task_detail_scroll(-1);
                        return Ok(());
                    }
                    KeyCode::Down => {
                        self.nudge_task_detail_scroll(1);
                        return Ok(());
                    }
                    KeyCode::PageUp => {
                        self.nudge_task_detail_scroll(-10);
                        return Ok(());
                    }
                    KeyCode::PageDown => {
                        self.nudge_task_detail_scroll(10);
                        return Ok(());
                    }
                    KeyCode::Char('g') | KeyCode::Home => {
                        if let Some(ref mut p) = self.state.tasks_panel {
                            if let Some(ref mut d) = p.detail {
                                d.scroll = 0;
                                d.follow_bottom = false;
                            }
                        }
                        return Ok(());
                    }
                    KeyCode::Char('G') | KeyCode::End => {
                        if let Some(ref mut p) = self.state.tasks_panel {
                            if let Some(ref mut d) = p.detail {
                                d.follow_bottom = true;
                            }
                        }
                        return Ok(());
                    }
                    KeyCode::Char('r') | KeyCode::Char('R') => {
                        if let Some(task_id) = self
                            .state
                            .tasks_panel
                            .as_ref()
                            .and_then(|p| p.detail.as_ref().map(|d| d.task_id.clone()))
                        {
                            self.fetch_task_detail(&task_id).await;
                        }
                        return Ok(());
                    }
                    KeyCode::Enter | KeyCode::Esc | KeyCode::Backspace => {
                        if let Some(ref mut p) = self.state.tasks_panel {
                            p.detail = None;
                        }
                        return Ok(());
                    }
                    KeyCode::Char('q') => {
                        self.state.tasks_panel = None;
                        return Ok(());
                    }
                    KeyCode::Char('x') | KeyCode::Char('s') | KeyCode::Char('S') => {
                        let id = self
                            .state
                            .tasks_panel
                            .as_ref()
                            .and_then(|p| p.detail.as_ref().map(|d| d.task_id.clone()));
                        if let Some(task_id) = id {
                            self.stop_background_task(&task_id, true).await;
                        }
                        return Ok(());
                    }
                    _ => {}
                }
                return Ok(());
            }

            match key.code {
                KeyCode::Up => {
                    if let Some(ref mut p) = self.state.tasks_panel {
                        if p.selected > 0 {
                            p.selected -= 1;
                        }
                    }
                    return Ok(());
                }
                KeyCode::Down => {
                    if let Some(ref mut p) = self.state.tasks_panel {
                        if !p.tasks.is_empty() {
                            p.selected = (p.selected + 1) % p.tasks.len();
                        }
                    }
                    return Ok(());
                }
                KeyCode::Char('r') | KeyCode::Char('R') => {
                    self.open_tasks_panel().await?;
                    return Ok(());
                }
                KeyCode::Enter => {
                    if let Some(task_id) = self
                        .state
                        .tasks_panel
                        .as_ref()
                        .and_then(|p| p.tasks.get(p.selected))
                        .map(|t| t.task_id.clone())
                    {
                        self.fetch_task_detail(&task_id).await;
                    }
                    return Ok(());
                }
                KeyCode::Char('x') | KeyCode::Char('s') | KeyCode::Char('S') => {
                    let id = self
                        .state
                        .tasks_panel
                        .as_ref()
                        .and_then(|p| p.tasks.get(p.selected))
                        .map(|t| t.task_id.clone());
                    if let Some(task_id) = id {
                        self.stop_background_task(&task_id, false).await;
                    }
                    return Ok(());
                }
                KeyCode::Esc | KeyCode::Char('q') => {
                    self.state.tasks_panel = None;
                    return Ok(());
                }
                _ => {}
            }
        }

        // List picker (model / sessions)
        if self.state.list_picker.is_some() {
            match key.code {
                KeyCode::Up => {
                    if let Some(ref mut p) = self.state.list_picker {
                        if p.selected > 0 {
                            p.selected -= 1;
                        } else if !p.items.is_empty() {
                            p.selected = p.items.len() - 1;
                        }
                    }
                    if self
                        .state
                        .list_picker
                        .as_ref()
                        .map(|p| p.kind == ListPickerKind::Session)
                        .unwrap_or(false)
                    {
                        self.refresh_session_picker_preview();
                    }
                    return Ok(());
                }
                KeyCode::Down => {
                    if let Some(ref mut p) = self.state.list_picker {
                        if !p.items.is_empty() {
                            p.selected = (p.selected + 1) % p.items.len();
                        }
                    }
                    if self
                        .state
                        .list_picker
                        .as_ref()
                        .map(|p| p.kind == ListPickerKind::Session)
                        .unwrap_or(false)
                    {
                        self.refresh_session_picker_preview();
                    }
                    return Ok(());
                }
                KeyCode::Enter => {
                    if let Some(picker) = self.state.list_picker.as_ref() {
                        if matches!(
                            picker.kind,
                            ListPickerKind::SkillManage | ListPickerKind::McpManage
                        ) {
                            self.toggle_manage_picker().await?;
                            return Ok(());
                        }
                    }
                    self.apply_list_picker().await?;
                    return Ok(());
                }
                KeyCode::Tab
                    if self
                        .state
                        .list_picker
                        .as_ref()
                        .is_some_and(|p| p.kind == ListPickerKind::Session) =>
                {
                    self.state.session_picker_all_workspaces =
                        !self.state.session_picker_all_workspaces;
                    self.apply_session_picker_filter();
                    self.refresh_session_picker_preview();
                    return Ok(());
                }
                KeyCode::Esc => {
                    self.pop_list_picker_level();
                    return Ok(());
                }
                KeyCode::Char('d') | KeyCode::Char('D')
                    if key.modifiers.contains(KeyModifiers::CONTROL)
                        && self
                            .state
                            .list_picker
                            .as_ref()
                            .map(|p| p.kind == ListPickerKind::Session)
                            .unwrap_or(false) =>
                {
                    if let Some(picker) = self.state.list_picker.as_ref() {
                        if let Some(item) = picker.items.get(picker.selected) {
                            let busy = self
                                .state
                                .tab_strip
                                .tabs
                                .iter()
                                .find(|t| t.id == item.id)
                                .is_some_and(|t| t.status.is_busy() || t.dirty);
                            self.state.session_delete_confirm = Some(SessionDeleteConfirm {
                                session_id: item.id.clone(),
                                label: item.label.clone(),
                                selected: 0, // default No
                                permanent: true,
                                busy,
                            });
                        }
                    }
                    return Ok(());
                }
                KeyCode::Backspace
                    if self
                        .state
                        .list_picker
                        .as_ref()
                        .is_some_and(|p| p.kind == ListPickerKind::Session) =>
                {
                    if let Some(ref mut p) = self.state.list_picker {
                        p.filter.pop();
                    }
                    self.apply_session_picker_filter();
                    self.refresh_session_picker_preview();
                    return Ok(());
                }
                KeyCode::Char(c)
                    if !key.modifiers.contains(KeyModifiers::CONTROL)
                        && !key.modifiers.contains(KeyModifiers::ALT)
                        && self
                            .state
                            .list_picker
                            .as_ref()
                            .is_some_and(|p| p.kind == ListPickerKind::Session) =>
                {
                    if let Some(ref mut p) = self.state.list_picker {
                        p.filter.push(c);
                    }
                    self.apply_session_picker_filter();
                    self.refresh_session_picker_preview();
                    return Ok(());
                }
                _ => {}
            }
        }

        // `@` file autocomplete popup
        if self.state.file_menu.is_some() && self.state.slash_menu.is_none() {
            match key.code {
                KeyCode::Up => {
                    if let Some(ref mut menu) = self.state.file_menu {
                        if menu.selected > 0 {
                            menu.selected -= 1;
                        } else if !menu.items.is_empty() {
                            menu.selected = menu.items.len() - 1;
                        }
                    }
                    return Ok(());
                }
                KeyCode::Down => {
                    if let Some(ref mut menu) = self.state.file_menu {
                        if !menu.items.is_empty() {
                            menu.selected = (menu.selected + 1) % menu.items.len();
                        }
                    }
                    return Ok(());
                }
                KeyCode::Tab => {
                    if self
                        .state
                        .file_menu
                        .as_ref()
                        .map(|m| !m.items.is_empty())
                        .unwrap_or(false)
                    {
                        self.apply_file_completion()?;
                    }
                    return Ok(());
                }
                KeyCode::Enter if !key.modifiers.contains(KeyModifiers::SHIFT) => {
                    if self
                        .state
                        .file_menu
                        .as_ref()
                        .map(|m| !m.items.is_empty())
                        .unwrap_or(false)
                    {
                        self.apply_file_completion()?;
                        return Ok(());
                    }
                    // No matches — dismiss menu and fall through to submit.
                    self.state.file_menu = None;
                }
                KeyCode::Esc => {
                    self.state.file_menu = None;
                    return Ok(());
                }
                _ => {}
            }
        }

        // Slash command autocomplete popup
        if self.state.slash_menu.is_some() {
            match key.code {
                KeyCode::Up => {
                    if let Some(ref mut menu) = self.state.slash_menu {
                        if menu.selected > 0 {
                            menu.selected -= 1;
                        } else if !menu.items.is_empty() {
                            menu.selected = menu.items.len() - 1;
                        }
                    }
                    return Ok(());
                }
                KeyCode::Down => {
                    if let Some(ref mut menu) = self.state.slash_menu {
                        if !menu.items.is_empty() {
                            menu.selected = (menu.selected + 1) % menu.items.len();
                        }
                    }
                    return Ok(());
                }
                KeyCode::Tab => {
                    self.apply_slash_completion(false).await?;
                    return Ok(());
                }
                KeyCode::Enter if !key.modifiers.contains(KeyModifiers::SHIFT) => {
                    // Complete then submit if command needs no args, else just complete
                    self.apply_slash_completion(true).await?;
                    return Ok(());
                }
                KeyCode::Esc => {
                    self.state.slash_menu = None;
                    return Ok(());
                }
                _ => {}
            }
        }

        // Caret movement collapses an active composer selection (mouse
        // selection has no shift-extend keyboard equivalent in most terminals).
        if self.state.input.selection_active()
            && matches!(
                key.code,
                KeyCode::Left
                    | KeyCode::Right
                    | KeyCode::Up
                    | KeyCode::Down
                    | KeyCode::Home
                    | KeyCode::End
            )
        {
            self.state.input.clear_selection();
        }

        match key.code {
            // Kimi-style media paste. Text paste still falls back to the platform clipboard.
            KeyCode::Char('v')
                if key.modifiers.contains(KeyModifiers::CONTROL)
                    || (cfg!(target_os = "windows")
                        && key.modifiers.contains(KeyModifiers::ALT)) =>
            {
                match self.save_clipboard_image().await {
                    Ok(Some(path)) => {
                        let mention = format!("@{path}");
                        self.state.input.insert_image_mention(&mention);
                        self.state.refresh_slash_menu();
                        self.system_message(format!(
                            "Attached clipboard image as [Pasted Image #{}] -> {path}",
                            self.state.input.pastes.next_image_id().saturating_sub(1),
                        ));
                    }
                    Ok(None) => {
                        if let Ok(text) = read_clipboard_text() {
                            let fold = self.state.mode != AppMode::Shell;
                            self.state.input.insert_paste(&text, fold);
                            self.state.refresh_slash_menu();
                        }
                    }
                    Err(error) => self.system_message(format!("Image paste failed: {error}")),
                }
            }
            // Ctrl-C: empty input uses double-tap quit. With an active turn the
            // second press opens Terminate / Background / Cancel (no interrupt yet).
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                if !self.state.input.is_empty() {
                    self.state.input.clear();
                    self.state.slash_menu = None;
                    self.state.file_menu = None;
                    self.state.list_picker = None;
                } else if self.state.quit_confirm {
                    if self.has_server_active_turns().await {
                        self.state.quit_dialog = Some(QuitDialogState { selected: 1 });
                        self.state.quit_confirm = false;
                    } else {
                        self.sync_prompt_queue().await;
                        self.persist_active_session_marker();
                        self.state.should_quit = true;
                    }
                } else {
                    let mut reasons = Vec::new();
                    if self.state.approval_pending.is_some()
                        || !self.state.approval_queue.is_empty()
                    {
                        reasons.push("approval");
                    }
                    if self.state.question_pending.is_some() {
                        reasons.push("question");
                    }
                    if session_status_has_active_agent_loop(self.state.status)
                        || self
                            .state
                            .workspace_sessions
                            .entries
                            .iter()
                            .any(|entry| session_status_has_active_agent_loop(entry.status))
                    {
                        reasons.push("running");
                    }
                    self.state.quit_confirm = true;
                    if !reasons.is_empty() {
                        self.system_message(format!(
                            "Quit? pending: {} — Ctrl-C again (Terminate / Background if a turn is running).",
                            reasons.join(", ")
                        ));
                    }
                }
            }
            // Ctrl-D in the virtual BTW workspace clears that workspace; the
            // fixed entry remains available for a fresh side conversation.
            KeyCode::Char('d')
                if key.modifiers.contains(KeyModifiers::CONTROL)
                    && self.state.input.is_empty()
                    && self.state.mode == AppMode::Btw =>
            {
                self.delete_btw_workspace().await;
            }
            // Ctrl-D: close current multi-session tab (with confirm), else quit if empty
            KeyCode::Char('d')
                if key.modifiers.contains(KeyModifiers::CONTROL) && self.state.input.is_empty() =>
            {
                if self.can_close_current_session_tab() {
                    if session_status_has_active_agent_loop(self.state.status) {
                        if let Some(sid) = self.state.session_id.clone() {
                            match self
                                .client
                                .interrupt_and_cancel_background(&sid, "tui-close-tab")
                                .await
                            {
                                Ok(()) => {
                                    self.state.status = SessionStatus::Cancelling;
                                    self.state.status_bar.status = SessionStatus::Cancelling;
                                    self.state
                                        .tab_strip
                                        .set_status(&sid, SessionStatus::Cancelling);
                                    self.system_message(
                                        "Stopping this session… press Ctrl-D again after it becomes idle to close it."
                                            .into(),
                                    );
                                }
                                Err(e) => {
                                    self.system_message(format!("Failed to stop session: {e}"));
                                }
                            }
                        }
                    } else {
                        self.begin_close_current_session_confirm();
                        self.confirm_delete_session(true).await?;
                    }
                } else if self.state.quit_confirm {
                    self.sync_prompt_queue().await;
                    self.persist_active_session_marker();
                    self.state.should_quit = true;
                } else {
                    self.state.quit_confirm = true;
                }
            }
            // Escape: dismiss overlays already handled above; here interrupt /
            // double-Esc history edit.
            KeyCode::Esc => {
                if self.state.status.is_busy() {
                    if let Some(sid) = &self.state.session_id {
                        self.state.status = SessionStatus::Cancelling;
                        self.client.interrupt_with_source(sid, "tui-esc").await?;
                        self.state.prompt_queue.hold();
                        self.system_message(
                            "Cancelling… partial output kept. After idle: edit & retry, or /fork."
                                .into(),
                        );
                    }
                    self.state.pending_esc_ms = None;
                } else {
                    // Idle: double-Esc within 600ms opens the prompt history
                    // selector. Selecting a turn forks before it, preserving
                    // the original session and workspace files.
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_millis())
                        .unwrap_or(0);
                    if let Some(prev) = self.state.pending_esc_ms {
                        if now.saturating_sub(prev) <= 600 {
                            self.state.pending_esc_ms = None;
                            self.open_history_edit_picker().await?;
                        } else {
                            self.state.pending_esc_ms = Some(now);
                            self.system_message(
                                "Press Esc again to browse earlier prompts and edit from one."
                                    .into(),
                            );
                        }
                    } else {
                        self.state.pending_esc_ms = Some(now);
                        self.system_message(
                            "Press Esc again to browse earlier prompts and edit from one.".into(),
                        );
                    }
                }
                self.state.quit_confirm = false;
            }
            // Ctrl+Shift-Tab: previous related session (real resume)
            KeyCode::BackTab if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.cycle_workspace_session(-1).await?;
            }
            // Shift-Tab: toggle plan mode
            KeyCode::BackTab => {
                let enabled = !self.state.plan_mode;
                if self.set_plan_mode_from_ui(enabled).await {
                    if enabled {
                        self.system_message(
                            "Plan mode ON — explore & write plan only. \
                             Source edits are denied until you ExitPlanMode. \
                             After a plan is written, scroll stays within the plan \
                             until you exit plan mode."
                                .into(),
                        );
                    } else {
                        self.system_message("Plan mode OFF.".into());
                    }
                }
            }
            // Enter: submit
            KeyCode::Enter if !key.modifiers.contains(KeyModifiers::SHIFT) => {
                // Enter on an empty prompt resumes a queue that was paused by
                // an interrupt; otherwise it is a normal submit.
                let resumed = self.resume_held_prompt_queue();
                if !resumed {
                    self.submit_input().await?;
                }
            }
            // Empty input Tab / ← →: cycle related sessions (/new or /fork group)
            KeyCode::Tab
                if !key.modifiers.contains(KeyModifiers::CONTROL)
                    && !key.modifiers.contains(KeyModifiers::SHIFT)
                    && !key.modifiers.contains(KeyModifiers::ALT)
                    && self.can_cycle_fork_sessions() =>
            {
                self.cycle_workspace_session(1).await?;
            }
            KeyCode::Left
                if !key.modifiers.contains(KeyModifiers::CONTROL)
                    && !key.modifiers.contains(KeyModifiers::ALT)
                    && self.can_cycle_fork_sessions() =>
            {
                self.cycle_workspace_session(-1).await?;
            }
            KeyCode::Right
                if !key.modifiers.contains(KeyModifiers::CONTROL)
                    && !key.modifiers.contains(KeyModifiers::ALT)
                    && self.can_cycle_fork_sessions() =>
            {
                self.cycle_workspace_session(1).await?;
            }
            // Shift-Enter inserts a newline. Steering deliberately uses Ctrl-S
            // because many terminals cannot distinguish Shift-Enter from Enter.
            KeyCode::Enter if key.modifiers.contains(KeyModifiers::SHIFT) => {
                self.state.input.insert_char('\n');
                self.state.refresh_slash_menu();
            }
            KeyCode::Char('j') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.state.input.insert_char('\n');
                self.state.refresh_slash_menu();
            }
            // Ctrl-S steers the active turn immediately.
            KeyCode::Char('s')
                if key.modifiers.contains(KeyModifiers::CONTROL)
                    && self.can_steer_current_turn()
                    && (!self.state.input.is_empty() || !self.state.prompt_queue.is_empty()) =>
            {
                self.submit_steer_input().await?;
            }
            // Ctrl-F / idle Ctrl-S: open transcript search
            KeyCode::Char('f') | KeyCode::Char('s')
                if key.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                self.state.search.open();
                self.state.slash_menu = None;
                self.state.file_menu = None;
                self.state.list_picker = None;
            }
            // Ctrl-G is the sole show/hide control for the BTW surface. BTW is
            // advertised beside the git badge, not as a session-strip entry.
            KeyCode::Char('g') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                if self.state.mode == AppMode::Btw {
                    self.exit_btw_view();
                } else {
                    self.enter_btw_view();
                }
            }
            // Ctrl-O: toggle tool output folding
            KeyCode::Char('o') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.toggle_tool_folding();
            }
            // Ctrl-P / Ctrl-N: input history (same as ↑↓ at line edges)
            KeyCode::Char('p') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.state.history_prev();
            }
            KeyCode::Char('n') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.state.history_next();
            }
            // Ctrl-T: expand/collapse sticky todo panel
            KeyCode::Char('t')
                if key.modifiers.contains(KeyModifiers::CONTROL)
                    && (self.state.todos.len() > 5 || all_todos_finished(&self.state.todos)) =>
            {
                self.state.todos_expanded = !self.state.todos_expanded;
            }
            KeyCode::Char('t') | KeyCode::Char('T')
                if key.modifiers.contains(KeyModifiers::CONTROL)
                    && key.modifiers.contains(KeyModifiers::SHIFT) =>
            {
                self.navigate_turns(-1, false);
                let stale = self
                    .state
                    .todos
                    .iter()
                    .filter(|t| t.status == "blocked" || t.status == "pending")
                    .count();
                self.system_message(format!(
                    "Todo jump · {} pending/blocked kept after session turns",
                    stale
                ));
            }
            // Emacs/pi-tui editor bindings (kill/yank/undo/word nav)
            KeyCode::Char('k') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.state.input.kill_line();
                self.state.refresh_slash_menu();
            }
            KeyCode::Char('w') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.state.input.kill_word();
                self.state.refresh_slash_menu();
            }
            KeyCode::Char('y') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.state.input.yank();
                self.state.refresh_slash_menu();
            }
            KeyCode::Char('z') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                let _ = self.state.input.undo_edit();
                self.state.refresh_slash_menu();
            }
            KeyCode::Char('Z') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                let _ = self.state.input.redo_edit();
                self.state.refresh_slash_menu();
            }
            KeyCode::Char('a') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.state.input.move_home();
            }
            KeyCode::Char('e') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.state.input.move_end();
            }
            KeyCode::Char('f') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.state.input.move_right();
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.state.input.clear();
                self.state.slash_menu = None;
            }
            KeyCode::Left
                if key.modifiers.contains(KeyModifiers::CONTROL)
                    || key.modifiers.contains(KeyModifiers::ALT) =>
            {
                self.state.input.move_word_left();
            }
            KeyCode::Right
                if key.modifiers.contains(KeyModifiers::CONTROL)
                    || key.modifiers.contains(KeyModifiers::ALT) =>
            {
                self.state.input.move_word_right();
            }
            KeyCode::Delete => {
                self.state.input.delete();
                self.state.refresh_slash_menu();
            }
            KeyCode::Tab if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.cycle_workspace_session(1).await?;
            }
            // Ctrl+Shift+N / Ctrl+N: jump to next session needing attention
            KeyCode::Char('n') | KeyCode::Char('N')
                if key.modifiers.contains(KeyModifiers::CONTROL) && self.state.input.is_empty() =>
            {
                self.cycle_attention_session().await?;
            }
            // Empty-input turn navigation: [ ] user turns, { } tool errors
            KeyCode::Char('[')
                if self.state.input.is_empty()
                    && !key.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                self.navigate_turns(-1, false);
            }
            KeyCode::Char(']')
                if self.state.input.is_empty()
                    && !key.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                self.navigate_turns(1, false);
            }
            KeyCode::Char('{') if self.state.input.is_empty() => {
                self.navigate_turns(-1, true);
            }
            KeyCode::Char('}') if self.state.input.is_empty() => {
                self.navigate_turns(1, true);
            }
            // Ctrl-X: cancel the latest running tool (stopping…) without full turn interrupt when possible
            KeyCode::Char('x') | KeyCode::Char('X')
                if key.modifiers.contains(KeyModifiers::CONTROL)
                    && matches!(
                        self.state.status,
                        SessionStatus::ToolExecuting | SessionStatus::Thinking
                    ) =>
            {
                if let Some(id) = self
                    .state
                    .messages
                    .iter()
                    .rev()
                    .flat_map(|m| m.parts.iter().rev())
                    .find_map(|p| match p {
                        DisplayPart::Tool(tc) if tc.output.is_none() && !tc.stopping => {
                            Some(tc.id.clone())
                        }
                        _ => None,
                    })
                {
                    self.cancel_running_tool(&id).await?;
                }
            }
            // Normal character input
            KeyCode::Char(c) => {
                self.state.pending_esc_ms = None;
                self.state.quit_confirm = false;
                // Shell mode trigger
                if c == '!' && self.state.input.is_empty() && self.state.mode == AppMode::Normal {
                    self.state.mode = AppMode::Shell;
                    self.state.slash_menu = None;
                } else {
                    // Prefer pi key map for plain inserts
                    if let EditorAction::Insert(ch) = map_key(key) {
                        self.state.input.insert_char(ch);
                        self.state.refresh_slash_menu();
                    }
                }
            }
            KeyCode::Backspace => {
                if self.state.input.is_empty() && self.state.mode == AppMode::Shell {
                    self.state.mode = AppMode::Normal;
                } else if key.modifiers.contains(KeyModifiers::ALT)
                    || key.modifiers.contains(KeyModifiers::CONTROL)
                {
                    self.state.input.kill_word();
                    self.state.refresh_slash_menu();
                } else {
                    self.state.input.backspace();
                    self.state.refresh_slash_menu();
                }
            }
            KeyCode::Left => self.state.input.move_left(),
            KeyCode::Right => self.state.input.move_right(),
            // ↑↓: multiline move first, otherwise input history
            KeyCode::Up => {
                let cursor = self.state.input.cursor.min(self.state.input.text.len());
                let cursor = {
                    let mut c = cursor;
                    while c > 0 && !self.state.input.text.is_char_boundary(c) {
                        c -= 1;
                    }
                    c
                };
                let at_first_line = !self.state.input.text[..cursor].contains('\n');
                if self.state.input.text.contains('\n') && !at_first_line {
                    self.state.input.move_up();
                } else {
                    self.state.history_prev();
                }
            }
            KeyCode::Down => {
                let cursor = self.state.input.cursor.min(self.state.input.text.len());
                let cursor = {
                    let mut c = cursor;
                    while c > 0 && !self.state.input.text.is_char_boundary(c) {
                        c -= 1;
                    }
                    c
                };
                let after = &self.state.input.text[cursor..];
                let at_last_line = !after.contains('\n');
                if self.state.input.text.contains('\n') && !at_last_line {
                    self.state.input.move_down();
                } else {
                    self.state.history_next();
                }
            }
            KeyCode::PageUp => {
                if self.state.mode == AppMode::Btw {
                    self.state.btw.scroll_lines(10);
                } else {
                    self.state.scroll_lines(10);
                    self.enqueue_earlier_history_if_at_top();
                }
            }
            KeyCode::PageDown => {
                if self.state.mode == AppMode::Btw {
                    self.state.btw.scroll_lines(-10);
                } else {
                    self.state.scroll_lines(-10);
                }
            }
            KeyCode::Home if self.state.input.is_empty() => {
                if self.state.mode == AppMode::Btw {
                    self.state.btw.scroll_offset = self.state.btw.max_scroll_offset();
                } else {
                    self.state.scroll_up = self.state.max_scroll_up();
                    self.state.follow_bottom = false;
                    self.enqueue_earlier_history_if_at_top();
                }
            }
            KeyCode::End if self.state.input.is_empty() => {
                if self.state.mode == AppMode::Btw {
                    self.state.btw.scroll_offset = 0;
                } else {
                    self.state.scroll_up = 0;
                    self.state.follow_bottom = true;
                }
            }
            // 输入非空时 Home / End 在编辑器内移动光标：开头 / 末尾
            KeyCode::Home => {
                self.state.input.move_buffer_home();
            }
            KeyCode::End => {
                self.state.input.move_buffer_end();
            }
            _ => {}
        }
        Ok(())
    }

    /// Apply selected `@` file suggestion into the input buffer.
    fn apply_file_completion(&mut self) -> anyhow::Result<()> {
        let Some(menu) = self.state.file_menu.as_ref() else {
            return Ok(());
        };
        if menu.items.is_empty() {
            return Ok(());
        }
        let item = menu.items[menu.selected.min(menu.items.len() - 1)].clone();
        let token_start = menu.token_start;
        let quoted = menu.quoted;
        let cursor = self.state.input.cursor.min(self.state.input.text.len());
        let (replacement, keep_open) = crate::pi::autocomplete::format_at_completion(&item, quoted);
        // For directories ending with `/`, drop trailing space from format helper when keep_open —
        // format_at_completion already omits space for dirs.
        self.state
            .input
            .replace_range(token_start, cursor, &replacement);
        if keep_open {
            self.state.refresh_file_menu();
        } else {
            self.state.file_menu = None;
        }
        Ok(())
    }

    /// Apply selected slash suggestion into the input buffer.
    /// If `submit_if_ready`, run the command immediately when it has no required args.
    async fn apply_slash_completion(&mut self, submit_if_ready: bool) -> anyhow::Result<()> {
        let Some(menu) = self.state.slash_menu.as_ref() else {
            return Ok(());
        };
        if menu.items.is_empty() {
            return Ok(());
        }
        let item = menu.items[menu.selected.min(menu.items.len() - 1)].clone();
        let needs_args = item.argument_hint.is_some();
        let opens_immediately = slash_command_opens_immediately(&item.name);

        if !submit_if_ready || (needs_args && !opens_immediately) {
            self.state.input.set_text(format!("/{} ", item.name));
            self.state.slash_menu = None;
            self.state.refresh_slash_menu();
            return Ok(());
        }

        // Enter accepted this suggestion as a command. Consume the composer
        // before any async work so partial text such as `/sess` cannot remain
        // visible or come back from a persisted draft while the picker opens.
        if let Some(session_id) = self.state.session_id.clone() {
            self.clear_session_composer_draft(&session_id);
        } else {
            self.state.input.clear();
            self.state.history_index = None;
            self.state.history_draft.clear();
        }
        self.state.slash_menu = None;

        if opens_immediately {
            self.state.list_picker_stack.clear();
            self.state.session_picker_preview = None;
            self.state.session_delete_confirm = None;
            match item.name.as_str() {
                "model" => self.open_model_picker().await,
                "sessions" | "resume" => self.open_session_picker().await?,
                "tasks" | "task" | "ps" => self.open_tasks_panel().await?,
                "cron" => self.open_cron_picker().await?,
                "agents" | "agent" => self.open_agents_panel(),
                "permission" => self.open_permission_picker(),
                "config" => self.open_config_picker(),
                "provider" | "providers" => self.open_provider_picker(),
                "effort" | "thinking" => self.open_effort_picker(),
                "auth" => self.open_auth_picker(),
                "help" | "h" | "?" => self.open_help_picker(),
                "info" | "status" => self.open_status_picker(),
                "usage" => self.open_usage_picker(),
                "doctor" => self.open_doctor_picker().await?,
                "prompts" | "prompt" => self.open_prompts_picker(),
                "experimental-flags" | "flags" => self.open_flags_picker(),
                "plugins" | "plugin" => self.open_plugins_picker().await?,
                "swarm" => self.open_swarm_picker(),
                "mcp" => self.open_mcp_manager().await?,
                "skills" => self.open_skill_manager().await?,
                _ => {}
            }
        } else {
            if let Err(error) = self.handle_slash_command(&format!("/{}", item.name)).await {
                self.system_message(format!("Command failed: {error}"));
            }
        }
        Ok(())
    }

    async fn open_tasks_panel(&mut self) -> anyhow::Result<()> {
        let Some(sid) = self.state.session_id.clone() else {
            self.system_message("No active session.".into());
            return Ok(());
        };
        match self
            .client
            .rpc_call("ps.list", Some(serde_json::json!({ "session_id": sid })))
            .await
        {
            Ok(data) => self.apply_tasks_list_data(data),
            Err(e) => self.system_message(format!("Failed to list tasks: {}", e)),
        }
        Ok(())
    }

    /// Apply a `ps.list` response to the open tasks panel (manual open / `r`).
    fn apply_tasks_list_data(&mut self, data: serde_json::Value) {
        let mut tasks = Vec::new();
        let fetched_at = std::time::Instant::now();
        if let Some(arr) = data.get("processes").and_then(|v| v.as_array()) {
            for t in arr {
                tasks.push(TaskInfo {
                    task_id: t
                        .get("task_id")
                        .and_then(|v| v.as_str())
                        .unwrap_or("?")
                        .to_string(),
                    description: t
                        .get("description")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string(),
                    command: t
                        .get("command")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string(),
                    elapsed_secs: t.get("elapsed_secs").and_then(|v| v.as_u64()).unwrap_or(0),
                    fetched_at,
                    status: t
                        .get("status")
                        .and_then(|v| v.as_str())
                        .unwrap_or("running")
                        .to_string(),
                    running: t.get("running").and_then(|v| v.as_bool()).unwrap_or(true),
                });
            }
        }
        let prev = self.state.tasks_panel.take();
        let selected = prev
            .as_ref()
            .map(|p| p.selected.min(tasks.len().saturating_sub(1)))
            .unwrap_or(0);
        // Keep the detail view only if that job is still in the list.
        let detail = prev.and_then(|p| {
            let d = p.detail?;
            if tasks.iter().any(|t| t.task_id == d.task_id) {
                Some(d)
            } else {
                None
            }
        });
        self.state.tasks_panel = Some(TasksPanelState {
            tasks,
            selected,
            detail,
        });
    }

    /// Stop a background shell task; refresh list (and detail view when requested).
    async fn stop_background_task(&mut self, task_id: &str, refresh_detail: bool) {
        match self
            .client
            .rpc_call("ps.stop", Some(serde_json::json!({ "task_id": task_id })))
            .await
        {
            Ok(data) => {
                let status = data.get("status").and_then(|v| v.as_str()).unwrap_or("");
                if status == "stop_requested" {
                    self.system_message(format!(
                        "Stop requested for task {} — still shutting down, refresh to confirm.",
                        task_id
                    ));
                } else {
                    self.system_message(format!("Stopped task {}", task_id));
                }
            }
            Err(e) => self.system_message(format!("Stop failed: {}", e)),
        }
        if refresh_detail {
            self.fetch_task_detail(task_id).await;
        }
    }

    async fn fetch_task_detail(&mut self, task_id: &str) {
        match self
            .client
            .rpc_call("ps.output", Some(serde_json::json!({ "task_id": task_id })))
            .await
        {
            // User-initiated open/refresh may create the detail view.
            Ok(data) => self.apply_task_detail_data(task_id, data, true),
            Err(e) => self.system_message(format!("Failed to read task output: {}", e)),
        }
    }

    /// Scroll the open task-detail output by `delta` lines (negative = up),
    /// using the current terminal size so follow-bottom leaves correctly.
    fn nudge_task_detail_scroll(&mut self, delta: i32) {
        let Ok((cols, rows)) = crossterm::terminal::size() else {
            return;
        };
        let area = ratatui::layout::Rect::new(0, 0, cols, rows);
        let Some(detail) = self
            .state
            .tasks_panel
            .as_mut()
            .and_then(|p| p.detail.as_mut())
        else {
            return;
        };
        let max_scroll = crate::components::task_detail_max_scroll(detail, area);
        detail.nudge_scroll(delta, max_scroll);
    }

    /// Apply a `ps.output` response to the open task detail view (manual
    /// Enter / `r` / stop-then-refresh).
    ///
    /// `open_if_missing`: when true, create the detail view if it isn't open
    /// yet (Enter). When false, only update an already-open detail for the
    /// same task.
    fn apply_task_detail_data(
        &mut self,
        task_id: &str,
        data: serde_json::Value,
        open_if_missing: bool,
    ) {
        let Some(panel) = self.state.tasks_panel.as_ref() else {
            return;
        };
        match panel.detail.as_ref() {
            Some(d) if d.task_id != task_id => return,
            None if !open_if_missing => return,
            _ => {}
        }
        let prev = self
            .state
            .tasks_panel
            .as_ref()
            .and_then(|p| p.detail.as_ref());
        let detail = TaskDetailState {
            task_id: data
                .get("task_id")
                .and_then(|v| v.as_str())
                .unwrap_or(task_id)
                .to_string(),
            status: data
                .get("status")
                .and_then(|v| v.as_str())
                .unwrap_or("?")
                .to_string(),
            running: data
                .get("running")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            exit_code: data.get("exit_code").and_then(|v| v.as_i64()),
            description: crate::sanitize::sanitize_text(
                data.get("description")
                    .and_then(|v| v.as_str())
                    .unwrap_or(""),
            )
            .into_owned(),
            command: crate::sanitize::sanitize_text(
                data.get("command").and_then(|v| v.as_str()).unwrap_or(""),
            )
            .into_owned(),
            elapsed_secs: data
                .get("elapsed_secs")
                .and_then(|v| v.as_u64())
                .unwrap_or(0),
            fetched_at: std::time::Instant::now(),
            output: crate::sanitize::sanitize_text(
                data.get("output").and_then(|v| v.as_str()).unwrap_or(""),
            )
            .into_owned(),
            log_path: crate::sanitize::sanitize_text(
                data.get("log_path").and_then(|v| v.as_str()).unwrap_or(""),
            )
            .into_owned(),
            // Preserve scroll position on refresh; renderer clamps.
            // While following the bottom, keep the pin (scroll value unused).
            scroll: if prev.map(|d| d.follow_bottom).unwrap_or(true) {
                0
            } else {
                prev.map(|d| d.scroll).unwrap_or(0)
            },
            // First open of this task follows the bottom by default;
            // otherwise keep whatever the user last chose.
            follow_bottom: prev.map(|d| d.follow_bottom).unwrap_or(true),
        };
        if let Some(ref mut p) = self.state.tasks_panel {
            p.detail = Some(detail);
        }
    }

    async fn open_cron_picker(&mut self) -> anyhow::Result<()> {
        match self.client.list_cron_jobs().await {
            Ok(data) => {
                let mut items = Vec::new();
                if let Some(arr) = data.get("jobs").and_then(|v| v.as_array()) {
                    for job in arr {
                        let id = job
                            .get("id")
                            .and_then(|v| v.as_str())
                            .unwrap_or("?")
                            .to_string();
                        let expr = job
                            .get("expression_or_delay")
                            .and_then(|v| v.as_str())
                            .unwrap_or("?");
                        let next = job.get("next_run").and_then(|v| v.as_str()).unwrap_or("?");
                        let prompt = job.get("prompt").and_then(|v| v.as_str()).unwrap_or("");
                        let recurring = job
                            .get("recurring")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false);
                        let enabled = job
                            .get("enabled")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false);
                        let session = job
                            .get("session_id")
                            .and_then(|v| v.as_str())
                            .unwrap_or("-");
                        let kind = if recurring { "recurring" } else { "once" };
                        let status = if enabled { "on" } else { "off" };
                        let prompt_preview: String = prompt.chars().take(72).collect();
                        let prompt_preview = if prompt.chars().count() > 72 {
                            format!("{prompt_preview}…")
                        } else {
                            prompt_preview
                        };
                        items.push(ListPickerItem {
                            id,
                            label: format!("{expr} · {kind} · {status}"),
                            detail: format!("next {next} · session {session} · {prompt_preview}"),
                        });
                    }
                }
                let title = if items.is_empty() {
                    " Cron · no jobs · Esc close ".into()
                } else {
                    " Cron jobs · Enter details · Esc close ".into()
                };
                self.replace_list_picker(ListPickerState {
                    kind: ListPickerKind::Cron,
                    title,
                    all_items: items.clone(),
                    items,
                    selected: 0,
                    filter: String::new(),
                });
            }
            Err(e) => self.system_message(format!("Failed to list cron jobs: {e}")),
        }
        Ok(())
    }

    async fn open_cron_detail(&mut self, job_id: &str) -> anyhow::Result<()> {
        let data = self.client.list_cron_jobs().await?;
        let job = data
            .get("jobs")
            .and_then(|v| v.as_array())
            .into_iter()
            .flatten()
            .find(|job| job.get("id").and_then(|v| v.as_str()) == Some(job_id))
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("Unknown cron id: {job_id}"))?;

        let expr = job
            .get("expression_or_delay")
            .and_then(|v| v.as_str())
            .unwrap_or("?");
        let next = job.get("next_run").and_then(|v| v.as_str()).unwrap_or("?");
        let created = job
            .get("created_at")
            .and_then(|v| v.as_str())
            .unwrap_or("?");
        let prompt = job.get("prompt").and_then(|v| v.as_str()).unwrap_or("");
        let recurring = job
            .get("recurring")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let enabled = job
            .get("enabled")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let session = job
            .get("session_id")
            .and_then(|v| v.as_str())
            .unwrap_or("(legacy / unbound)");

        let items = vec![
            ListPickerItem {
                id: "__info__".into(),
                label: "Id".into(),
                detail: job_id.to_string(),
            },
            ListPickerItem {
                id: "__info__".into(),
                label: "Schedule".into(),
                detail: expr.to_string(),
            },
            ListPickerItem {
                id: "__info__".into(),
                label: "Next run".into(),
                detail: next.to_string(),
            },
            ListPickerItem {
                id: "__info__".into(),
                label: "Created".into(),
                detail: created.to_string(),
            },
            ListPickerItem {
                id: "__info__".into(),
                label: "Mode".into(),
                detail: format!(
                    "{} · {}",
                    if recurring { "recurring" } else { "once" },
                    if enabled { "enabled" } else { "disabled" }
                ),
            },
            ListPickerItem {
                id: "__info__".into(),
                label: "Session".into(),
                detail: session.to_string(),
            },
            ListPickerItem {
                id: "__info__".into(),
                label: "Prompt".into(),
                detail: prompt.to_string(),
            },
            ListPickerItem {
                id: "delete".into(),
                label: "Delete job".into(),
                detail: "Remove this scheduled prompt".into(),
            },
        ];
        let short_id: String = job_id.chars().take(8).collect();
        self.replace_list_picker(ListPickerState {
            kind: ListPickerKind::CronDetail,
            title: format!(" Cron {short_id}… · Enter delete · Esc back "),
            all_items: items.clone(),
            items,
            selected: 0,
            filter: String::new(),
        });
        Ok(())
    }

    fn open_cron_delete_confirm(&mut self, job_id: &str) {
        let short_id: String = job_id.chars().take(8).collect();
        let items = vec![
            ListPickerItem {
                id: "no".into(),
                label: "Keep job".into(),
                detail: "Do not delete".into(),
            },
            ListPickerItem {
                id: "yes".into(),
                label: "Delete".into(),
                detail: format!("Permanently remove cron {short_id}…"),
            },
        ];
        self.replace_list_picker(ListPickerState {
            kind: ListPickerKind::CronConfirm,
            title: format!(" Delete cron {short_id}…? "),
            all_items: items.clone(),
            items,
            selected: 0,
            filter: String::new(),
        });
    }

    async fn apply_cron_confirmation(
        &mut self,
        picker: ListPickerState,
        action: &str,
    ) -> anyhow::Result<()> {
        match action {
            "yes" => {
                let Some(id) = self.state.cron_selected_id.clone() else {
                    self.state.list_picker = Some(picker);
                    self.system_message("No cron job selected.".into());
                    return Ok(());
                };
                match self.client.delete_cron_job(&id).await {
                    Ok(_) => {
                        self.system_message(format!("Deleted cron job {id}"));
                        self.state.cron_selected_id = None;
                        // Drop confirm + detail, refresh the root cron list.
                        self.pop_list_picker_level(); // confirm
                        self.pop_list_picker_level(); // detail
                        self.open_cron_picker().await?;
                    }
                    Err(error) => {
                        self.state.list_picker = Some(picker);
                        self.system_message(format!("Failed to delete cron job: {error}"));
                    }
                }
            }
            _ => {
                // Keep / cancel — return to detail.
                self.pop_list_picker_level();
            }
        }
        Ok(())
    }

    fn open_agents_panel(&mut self) {
        let selected = self
            .state
            .subagents_panel
            .as_ref()
            .map(|p| {
                p.selected
                    .min(self.state.subagents.entries.len().saturating_sub(1))
            })
            .unwrap_or(0);
        self.state.subagents_panel = Some(crate::subagents::SubagentsPanelState {
            selected,
            detail: false,
        });
        if self.state.subagents.entries.is_empty() {
            self.system_message(
                "No subagents in this session yet. Spawned agents appear here live.".into(),
            );
        }
    }

    /// `/timeline` — the server's turn/tool/token tally for this session.
    ///
    /// The numbers come from `sessions.timeline` (which counts the live handle
    /// when the session is loaded, the transcript DB otherwise) instead of a
    /// local walk over the possibly-truncated display copy.
    async fn show_timeline(&mut self) -> anyhow::Result<()> {
        let Some(session_id) = self.state.session_id.clone() else {
            self.system_message("No active session.".into());
            return Ok(());
        };
        let data = match self
            .client
            .rpc_call(
                "sessions.timeline",
                Some(serde_json::json!({"session_id": session_id})),
            )
            .await
        {
            Ok(data) => data,
            Err(error) => {
                self.system_message(format!("Failed to load timeline: {error}"));
                return Ok(());
            }
        };
        let mut lines = Vec::new();
        let status = format!("{:?}", self.state.status);
        lines.push(format!("status: {status}"));
        if let Some(tool) = &self.state.last_tool_name {
            lines.push(format!("last tool: {tool}"));
        }
        // In-flight tool detail is local UI state (elapsed seconds, queue
        // position) — the server only knows which calls have no result yet.
        for msg in &self.state.messages {
            for part in &msg.parts {
                let DisplayPart::Tool(tc) = part else {
                    continue;
                };
                if tc.output.is_some() {
                    continue;
                }
                let secs = tc.started_at.map(|t| t.elapsed().as_secs()).unwrap_or(0);
                if let Some(behind) = &tc.queued_behind {
                    lines.push(format!("queued: {} behind {behind}", tc.name));
                } else {
                    lines.push(format!(
                        "running: {} ({secs}s){}",
                        tc.name,
                        if tc.stopping { " stopping…" } else { "" }
                    ));
                }
            }
        }
        let summary = data.get("summary");
        let number = |key: &str| {
            summary
                .and_then(|s| s.get(key))
                .and_then(|v| v.as_u64())
                .unwrap_or(0)
        };
        lines.push(format!(
            "turns: {} · messages: {}",
            number("turns"),
            number("messages")
        ));
        lines.push(format!(
            "tools: {} · errors: {}",
            number("tool_calls"),
            number("tool_errors")
        ));
        lines.push(format!("approx tokens: {}", number("approx_tokens")));
        self.system_message(lines.join(" · "));
        Ok(())
    }

    async fn undo_turns(&mut self, count: usize) -> anyhow::Result<()> {
        if self.state.status.is_busy() {
            self.system_message("Cannot undo while streaming — press Esc or Ctrl-C first.".into());
            return Ok(());
        }
        let Some(sid) = self.state.session_id.clone() else {
            self.system_message("No active session.".into());
            return Ok(());
        };
        let params = serde_json::json!({"session_id": sid, "count": count});
        match self.client.rpc_call("session.undo", Some(params)).await {
            Ok(data) => {
                // If the undo crossed a compaction boundary, the server
                // returns a fork_session_id — switch to it seamlessly.
                if let Some(fork_id) = data.get("fork_session_id").and_then(|v| v.as_str()) {
                    let fork_id = fork_id.to_string();
                    self.link_open_sessions(&sid, &fork_id);
                    self.state
                        .tab_strip
                        .ensure_tab(&fork_id, "undo (pre-compact)".to_string());
                    self.state.pending_resume_prefill = None;
                    // Switch through the normal resume path: the reply carries
                    // the forked transcript and session metadata, and this is
                    // what applies it. A bare `session.resume` whose reply was
                    // dropped left the UI showing the old session.
                    // Queued for the switch landing: the resume reply replaces
                    // the transcript, so a message printed now would be wiped.
                    self.state.pending_resume_notice = Some((
                        fork_id.clone(),
                        "Undo crossed compaction boundary — forked to new session".into(),
                    ));
                    if let Err(error) = self.resume_session(&fork_id).await {
                        self.state.pending_resume_notice = None;
                        self.system_message(format!(
                            "Undo forked to {fork_id}, but switching to it failed: {error}"
                        ));
                    }
                    return Ok(());
                }

                let undone = data.get("undone").and_then(|v| v.as_u64()).unwrap_or(0);
                if let Some(msgs) = data.get("messages").and_then(|v| v.as_array()) {
                    self.state.messages = transcript_messages_to_display(msgs);
                    self.state.apply_tool_output_mode();
                    self.state.active_assistant_message = None;
                    // Undo rewrote the history, so the last LLM call's usage no
                    // longer describes the context. There is no provider-measured
                    // number until the next LLM call, so clear it and let the
                    // footer show "unknown" — the TUI does not estimate tokens.
                    self.state.approx_tokens = 0;
                }
                self.state.thinking_text.clear();
                self.state.thinking_started_at = None;
                self.state.follow_bottom = true;
                self.state.scroll_up = 0;
                let warnings = response_warnings(&data);
                // Report what the server actually put back rather than
                // guessing from tool names: an empty list means no file was
                // touched (e.g. the undone turns only read).
                let restored = restored_files_from_undo(&data);
                if restored.is_empty() {
                    self.system_message(format!(
                        "Undid {undone} turn(s) (redo not available; fork to keep branch)."
                    ));
                } else {
                    self.system_message(format!(
                        "Undid {undone} turn(s). Restored {} file(s): {} (redo not available; fork to keep branch).",
                        restored.len(),
                        restored.join(" · ")
                    ));
                }
                // Something the undo could not revert: say so instead of
                // claiming the files are back.
                for warning in warnings {
                    self.system_message(warning);
                }
            }
            Err(e) => self.system_message(format!("Undo failed: {}", e)),
        }
        Ok(())
    }

    async fn open_history_edit_picker(&mut self) -> anyhow::Result<()> {
        if self.state.status.is_busy() {
            self.system_message("History editing is available after the turn becomes idle.".into());
            return Ok(());
        }
        let Some(session_id) = self.state.session_id.clone() else {
            self.system_message("No active session.".into());
            return Ok(());
        };
        let data = match self
            .client
            .rpc_call(
                "session.turns",
                Some(serde_json::json!({"session_id": session_id})),
            )
            .await
        {
            Ok(data) => data,
            Err(error) => {
                self.system_message(format!("Failed to load conversation history: {error}"));
                return Ok(());
            }
        };
        let turns = history_edit_turns_from_json(&data);
        if turns.is_empty() {
            self.system_message("No prior user prompts to edit.".into());
            return Ok(());
        }
        let items = turns
            .iter()
            .map(|turn| {
                let suffix = if turn.source_session_id.is_some() {
                    " (压缩前)"
                } else {
                    ""
                };
                ListPickerItem {
                    id: turn.message_index.to_string(),
                    label: format!(
                        "#{}  {}{}",
                        turn.turn_index + 1,
                        history_turn_summary(&turn.text, 72),
                        suffix,
                    ),
                    detail: String::new(),
                }
            })
            .collect::<Vec<_>>();
        let selected = items.len().saturating_sub(1);
        self.begin_root_picker();
        self.state.history_edit_turns = turns;
        self.replace_list_picker(ListPickerState {
            kind: ListPickerKind::HistoryEdit,
            title: " Edit history · ↑↓ choose prompt · Enter fork & edit · Esc cancel ".into(),
            items: items.clone(),
            selected,
            filter: String::new(),
            all_items: items,
        });
        Ok(())
    }

    async fn fork_and_edit_turn(&mut self, turn: HistoryEditTurn) -> anyhow::Result<()> {
        let current_id = self
            .state
            .session_id
            .clone()
            .ok_or_else(|| anyhow::anyhow!("No active session"))?;
        // If the turn comes from an archived session, fork that instead.
        let source_id = turn
            .source_session_id
            .as_deref()
            .unwrap_or(&current_id)
            .to_string();
        let source_title = self
            .state
            .workspace_sessions
            .entries
            .iter()
            .find(|entry| entry.id == current_id)
            .map(|entry| entry.title.as_str())
            .or_else(|| {
                self.state
                    .tab_strip
                    .tabs
                    .iter()
                    .find(|tab| tab.id == current_id)
                    .map(|tab| tab.title.as_str())
            })
            .filter(|title| !title.trim().is_empty())
            .unwrap_or("session");
        let title = format!("Undo: {source_title}");
        let data = self
            .client
            .rpc_call(
                "sessions.fork",
                Some(serde_json::json!({
                    "session_id": source_id,
                    "title": title,
                    "message_limit": turn.message_index,
                })),
            )
            .await?;
        let target_id = data
            .get("session_id")
            .and_then(|value| value.as_str())
            .filter(|value| !value.is_empty())
            .ok_or_else(|| anyhow::anyhow!("fork response did not include a session id"))?
            .to_string();

        self.clear_list_pickers();
        self.link_open_sessions(&current_id, &target_id);
        self.state
            .tab_strip
            .ensure_tab(&target_id, format!("edit #{}", turn.turn_index + 1));
        self.state.pending_resume_prefill = Some((target_id.clone(), turn.text));
        self.resume_session(&target_id).await
    }

    async fn apply_list_picker(&mut self) -> anyhow::Result<()> {
        let Some(picker) = self.state.list_picker.take() else {
            return Ok(());
        };
        self.state.session_picker_preview = None;
        self.state.session_delete_confirm = None;
        if picker.items.is_empty() {
            return Ok(());
        }
        let item = picker.items[picker.selected.min(picker.items.len() - 1)].clone();
        match picker.kind {
            ListPickerKind::Model => {
                self.apply_model_selection(item.id).await;
            }
            ListPickerKind::FallbackDecision => match item.id.as_str() {
                "disabled" => {
                    self.apply_fallback_selection("disabled", None).await;
                    self.clear_list_pickers();
                }
                "choose" => {
                    self.state.list_picker_stack.push(picker);
                    self.open_fallback_model_picker();
                }
                _ => self.clear_list_pickers(),
            },
            ListPickerKind::FallbackModel => {
                self.apply_fallback_selection("model", Some(&item.id)).await;
                self.clear_list_pickers();
            }
            ListPickerKind::Session => {
                let workspace = self
                    .state
                    .session_picker_entries
                    .iter()
                    .find(|entry| entry.item.id == item.id)
                    .map(|entry| entry.workspace.clone());
                self.clear_list_pickers();
                if self.state.session_id.as_deref() == Some(item.id.as_str()) {
                    self.clear_session_composer_draft(&item.id);
                } else {
                    self.resume_session_in_workspace(&item.id, workspace.as_deref())
                        .await?;
                }
            }
            ListPickerKind::Permission => {
                self.apply_permission_mode_id(&item.id).await?;
                self.clear_list_pickers();
            }
            ListPickerKind::Config => match item.id.as_str() {
                "reload" => {
                    self.reload_config_from_disk().await;
                    self.open_config_picker();
                }
                id => {
                    self.state.list_picker_stack.push(picker);
                    match id {
                        "model" => self.open_model_picker().await,
                        "permission" => self.open_permission_picker(),
                        "effort" => self.open_effort_picker(),
                        "provider" => self.open_provider_picker(),
                        "auth" => self.open_auth_picker(),
                        "mcp" => self.open_mcp_manager().await?,
                        "skills" => self.open_skill_manager().await?,
                        "status" => self.open_status_picker(),
                        _ => {
                            if let Some(prev) = self.state.list_picker_stack.pop() {
                                self.state.list_picker = Some(prev);
                            }
                        }
                    }
                }
            },
            ListPickerKind::Provider => {
                self.state.list_picker_stack.push(picker);
                self.open_model_picker_for_provider(&item.id);
            }
            ListPickerKind::Effort => {
                self.apply_effort_level(&item.id).await;
                self.clear_list_pickers();
            }
            ListPickerKind::Browse => {
                // Enter = same as Esc: back to parent if any.
                if let Some(prev) = self.state.list_picker_stack.pop() {
                    self.state.list_picker = Some(prev);
                }
            }
            ListPickerKind::Usage => {
                if item.id == "__turns__" {
                    self.state.list_picker_stack.push(picker);
                    self.open_usage_turns_picker();
                } else if item.id == "__history__" {
                    self.state.list_picker_stack.push(picker);
                    self.open_usage_history_picker().await;
                } else if let Some(prev) = self.state.list_picker_stack.pop() {
                    self.state.list_picker = Some(prev);
                }
            }
            ListPickerKind::UsageTurns => {
                // Enter = same as Esc: back to the /usage panel.
                if let Some(prev) = self.state.list_picker_stack.pop() {
                    self.state.list_picker = Some(prev);
                }
            }
            ListPickerKind::UsageHistory => {
                // Enter = same as Esc: back to the /usage panel.
                if let Some(prev) = self.state.list_picker_stack.pop() {
                    self.state.list_picker = Some(prev);
                }
            }
            ListPickerKind::Help => {
                let nested = matches!(
                    item.id.as_str(),
                    "__shortcuts__"
                        | "model"
                        | "permission"
                        | "config"
                        | "provider"
                        | "providers"
                        | "effort"
                        | "thinking"
                        | "auth"
                        | "info"
                        | "status"
                        | "usage"
                        | "version"
                        | "prompts"
                        | "prompt"
                        | "experimental-flags"
                        | "flags"
                        | "sessions"
                        | "resume"
                        | "tasks"
                        | "task"
                        | "ps"
                        | "cron"
                        | "agents"
                        | "agent"
                        | "mcp"
                        | "skills"
                        | "swarm"
                        | "plugins"
                        | "plugin"
                );
                if nested {
                    self.state.list_picker_stack.push(picker);
                    self.apply_help_command(&item.id).await?;
                } else if item.id == "reload" {
                    self.state.list_picker_stack.push(picker);
                    self.reload_config_from_disk().await;
                    self.pop_list_picker_level();
                } else {
                    self.clear_list_pickers();
                    self.apply_help_command(&item.id).await?;
                }
            }
            ListPickerKind::Prompts => {
                self.apply_prompt_template(&item.id);
                self.clear_list_pickers();
            }
            ListPickerKind::Swarm => match item.id.as_str() {
                "enter" | "exit" => {
                    self.apply_swarm_action(&item.id).await?;
                    self.clear_list_pickers();
                }
                "tasks" | "ps" => {
                    self.state.list_picker_stack.push(picker);
                    self.open_tasks_panel().await?;
                }
                _ => {}
            },
            ListPickerKind::HistoryEdit => {
                let message_index = item.id.parse::<usize>().ok();
                let turn = message_index.and_then(|message_index| {
                    self.state
                        .history_edit_turns
                        .iter()
                        .find(|turn| turn.message_index == message_index)
                        .cloned()
                });
                let Some(turn) = turn else {
                    self.state.list_picker = Some(picker);
                    self.system_message("The selected history turn is no longer available.".into());
                    return Ok(());
                };
                if let Err(error) = self.fork_and_edit_turn(turn).await {
                    self.state.list_picker = Some(picker);
                    self.system_message(format!("Failed to fork conversation history: {error}"));
                }
            }
            ListPickerKind::PluginHome => {
                self.state.list_picker_stack.push(picker);
                let result = match item.id.as_str() {
                    "installed" => self.open_installed_plugins_picker().await,
                    "marketplaces" => self.open_plugin_marketplaces_picker().await,
                    "add_marketplace" => {
                        self.pop_list_picker_level();
                        self.open_plugin_prompt(PluginPromptKind::AddMarketplace);
                        Ok(())
                    }
                    "install_source" => {
                        self.pop_list_picker_level();
                        self.open_plugin_prompt(PluginPromptKind::InstallSource);
                        Ok(())
                    }
                    "reload" => {
                        self.pop_list_picker_level();
                        self.reload_plugins_from_picker().await;
                        Ok(())
                    }
                    _ => {
                        self.pop_list_picker_level();
                        Ok(())
                    }
                };
                if let Err(error) = result {
                    self.pop_list_picker_level();
                    self.system_message(format!("Failed to open plugin manager: {error}"));
                }
            }
            ListPickerKind::PluginInstalled => {
                self.state.plugin_selected_id = Some(item.id.clone());
                self.state.list_picker_stack.push(picker);
                if let Err(error) = self.open_installed_plugin_detail(&item.id).await {
                    self.pop_list_picker_level();
                    self.system_message(format!("Failed to load plugin details: {error}"));
                }
            }
            ListPickerKind::PluginInstalledDetail => {
                self.apply_installed_plugin_action(picker, &item.id).await?;
            }
            ListPickerKind::PluginMarketplaces => {
                if item.id == "__add__" {
                    self.state.list_picker = Some(picker);
                    self.open_plugin_prompt(PluginPromptKind::AddMarketplace);
                } else {
                    let source = serde_json::from_str::<serde_json::Value>(&item.id)
                        .ok()
                        .and_then(|descriptor| {
                            descriptor
                                .get("source")
                                .and_then(|value| value.as_str())
                                .map(str::to_string)
                        });
                    if let Some(source) = source {
                        self.state.plugin_marketplace_source = Some(source.clone());
                        self.state.list_picker_stack.push(picker);
                        if let Err(error) = self.open_marketplace_entries_picker(&source).await {
                            self.pop_list_picker_level();
                            self.system_message(format!(
                                "Failed to load plugin marketplace: {error}"
                            ));
                        }
                    } else {
                        self.state.list_picker = Some(picker);
                        self.system_message("Plugin marketplace source is missing.".into());
                    }
                }
            }
            ListPickerKind::PluginMarketplaceEntries => {
                self.state.plugin_selected_id = Some(item.id.clone());
                self.state.list_picker_stack.push(picker);
                if let Err(error) = self.open_marketplace_plugin_detail(&item.id).await {
                    self.pop_list_picker_level();
                    self.system_message(format!("Failed to load marketplace plugin: {error}"));
                }
            }
            ListPickerKind::PluginMarketplaceDetail => {
                self.apply_marketplace_plugin_action(picker, &item.id)
                    .await?;
            }
            ListPickerKind::PluginConfirm => {
                self.apply_plugin_confirmation(picker, &item.id).await?;
            }
            ListPickerKind::Cron => {
                self.state.cron_selected_id = Some(item.id.clone());
                self.state.list_picker_stack.push(picker);
                if let Err(error) = self.open_cron_detail(&item.id).await {
                    self.pop_list_picker_level();
                    self.system_message(format!("Failed to load cron job: {error}"));
                }
            }
            ListPickerKind::CronDetail => {
                if item.id == "delete" {
                    let Some(id) = self.state.cron_selected_id.clone() else {
                        self.state.list_picker = Some(picker);
                        self.system_message("No cron job selected.".into());
                        return Ok(());
                    };
                    self.state.list_picker_stack.push(picker);
                    self.open_cron_delete_confirm(&id);
                } else {
                    // Info rows are browse-only.
                    self.state.list_picker = Some(picker);
                }
            }
            ListPickerKind::CronConfirm => {
                self.apply_cron_confirmation(picker, &item.id).await?;
            }
            ListPickerKind::SkillManage | ListPickerKind::McpManage => {
                // Enter is handled by toggle_manage_picker; keep picker open.
                self.state.list_picker = Some(picker);
            }
        }
        Ok(())
    }

    async fn toggle_manage_picker(&mut self) -> anyhow::Result<()> {
        let Some(picker) = self.state.list_picker.as_ref() else {
            return Ok(());
        };
        if picker.items.is_empty() {
            return Ok(());
        }
        let idx = picker.selected.min(picker.items.len() - 1);
        let item = picker.items[idx].clone();
        let kind = picker.kind.clone();
        // detail encodes current enabled as "on" / "off" prefix.
        let currently_on = item.detail.starts_with("on");
        let enable = !currently_on;
        match kind {
            ListPickerKind::SkillManage => {
                let params = serde_json::json!({"name": item.id, "enabled": enable});
                match self
                    .client
                    .rpc_call("skills.set_enabled", Some(params))
                    .await
                {
                    Ok(_) => {
                        // The server owns `disabled_skills`; re-read both lists
                        // from it instead of mirroring the change locally.
                        let _ = self.refresh_skill_commands().await;
                        self.open_skill_manager().await?;
                        self.system_message(format!(
                            "Skill {} {}",
                            item.id,
                            if enable {
                                "enabled"
                            } else {
                                "disabled (saved)"
                            }
                        ));
                    }
                    Err(e) => self.system_message(format!("Failed to update skill: {e}")),
                }
            }
            ListPickerKind::McpManage => {
                let params = serde_json::json!({"name": item.id, "enabled": enable});
                match self.client.rpc_call("mcp.set_enabled", Some(params)).await {
                    Ok(_) => {
                        self.open_mcp_manager().await?;
                        self.system_message(format!(
                            "MCP {} {}",
                            item.id,
                            if enable {
                                "enabled"
                            } else {
                                "disabled (saved)"
                            }
                        ));
                    }
                    Err(e) => self.system_message(format!("Failed to update MCP: {e}")),
                }
            }
            _ => {}
        }
        Ok(())
    }

    async fn open_skill_manager(&mut self) -> anyhow::Result<()> {
        let mut items = Vec::new();
        match self.client.rpc_call("skills.list", None).await {
            Ok(data) => {
                if let Some(arr) = data.get("skills").and_then(|v| v.as_array()) {
                    for s in arr {
                        let name = s
                            .get("name")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        if name.is_empty() {
                            continue;
                        }
                        let enabled = s.get("enabled").and_then(|v| v.as_bool()).unwrap_or(true);
                        let desc = s
                            .get("description")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .trim();
                        let mark = if enabled { "●" } else { "○" };
                        let state = if enabled { "on" } else { "off" };
                        items.push(ListPickerItem {
                            id: name.clone(),
                            label: format!("{mark} {name}"),
                            detail: if desc.is_empty() {
                                state.to_string()
                            } else {
                                format!("{state}  {desc}")
                            },
                        });
                    }
                }
            }
            Err(e) => {
                self.system_message(format!("skills: {e}"));
                return Ok(());
            }
        }
        self.replace_list_picker(ListPickerState {
            kind: ListPickerKind::SkillManage,
            title: " Skills — Enter toggle · Esc back ".into(),
            selected: {
                let prev = self
                    .state
                    .list_picker
                    .as_ref()
                    .filter(|p| p.kind == ListPickerKind::SkillManage)
                    .map(|p| p.selected)
                    .unwrap_or(0);
                if items.is_empty() {
                    0
                } else {
                    prev.min(items.len() - 1)
                }
            },
            items,

            filter: String::new(),
            all_items: Vec::new(),
        });
        Ok(())
    }

    async fn open_mcp_manager(&mut self) -> anyhow::Result<()> {
        let mut items = Vec::new();
        match self.client.rpc_call("mcp.list", None).await {
            Ok(data) => {
                if let Some(arr) = data.get("servers").and_then(|v| v.as_array()) {
                    for s in arr {
                        let name = s
                            .get("name")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        if name.is_empty() {
                            continue;
                        }
                        let enabled = s.get("enabled").and_then(|v| v.as_bool()).unwrap_or(true);
                        let connected = s
                            .get("connected")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false);
                        let transport = s.get("transport").and_then(|v| v.as_str()).unwrap_or("?");
                        let mark = if enabled { "●" } else { "○" };
                        let state = if enabled { "on" } else { "off" };
                        let link = if connected { "connected" } else { "idle" };
                        items.push(ListPickerItem {
                            id: name.clone(),
                            label: format!("{mark} {name}"),
                            detail: format!("{state}  {transport} · {link}"),
                        });
                    }
                }
            }
            Err(e) => {
                // The server owns the MCP roster (it is what actually connects
                // and what persists `disabled_mcp_servers`). Without it the
                // local config copy is not authoritative — say so instead of
                // rendering stale rows the server would not honour.
                self.system_message(format!("mcp: {e}"));
                return Ok(());
            }
        }
        self.replace_list_picker(ListPickerState {
            kind: ListPickerKind::McpManage,
            title: " MCP servers — Enter toggle · Esc back ".into(),
            selected: {
                let prev = self
                    .state
                    .list_picker
                    .as_ref()
                    .filter(|p| p.kind == ListPickerKind::McpManage)
                    .map(|p| p.selected)
                    .unwrap_or(0);
                if items.is_empty() {
                    0
                } else {
                    prev.min(items.len() - 1)
                }
            },
            items,

            filter: String::new(),
            all_items: Vec::new(),
        });
        Ok(())
    }

    /// The one place a permission-mode change is applied from the UI
    /// (`/yolo`, `/auto`, the permission picker).
    ///
    /// Optimistic local update, rolled back when the server refuses, and the
    /// RPC error never propagates: a transient failure must not tear down the
    /// TUI or leave the footer showing a mode the server did not accept.
    async fn set_permission_mode_from_ui(&mut self, new_mode: PermissionMode) {
        if new_mode == self.state.permission_mode {
            self.system_message(format!("Permission mode already: {new_mode}"));
            return;
        }
        let previous = self.state.permission_mode;
        self.state.permission_mode = new_mode;
        if let Some(sid) = self.state.session_id.clone() {
            if let Err(e) = self.client.set_permission_mode(&sid, new_mode).await {
                self.state.permission_mode = previous;
                self.system_message(format!("Permission update failed, rolled back: {e}"));
                return;
            }
        }
        self.system_message(format!("Permission mode: {new_mode}"));
    }

    async fn apply_permission_mode_id(&mut self, id: &str) -> anyhow::Result<()> {
        let new_mode: PermissionMode = id.parse().map_err(|e: String| anyhow::anyhow!(e))?;
        self.set_permission_mode_from_ui(new_mode).await;
        Ok(())
    }

    /// Resolve the argument of `/model <arg>`: a configured alias first, then
    /// an ACP agent by its `acp:<id>` alias, its bare `<id>`, or its short
    /// name (`cursor`) when that is unambiguous. An ACP agent may be followed
    /// by `#<level>` to ask it for a thinking level (`/model cursor#max`).
    fn resolve_model_arg(&self, arg: &str) -> ModelArg {
        let arg = arg.trim();
        if self.config.resolve_model(arg).is_some() {
            return ModelArg::Configured(arg.to_string());
        }
        let (name, effort) = match arg.split_once(kkagent_config::ACP_ALIAS_EFFORT_SEPARATOR) {
            Some((name, effort)) => (name.trim(), Some(effort.trim().to_ascii_lowercase())),
            None => (arg, None),
        };
        let effort = effort.filter(|effort| !effort.is_empty());
        if effort
            .as_deref()
            .is_some_and(|effort| !kkagent_config::is_valid_acp_effort(effort))
        {
            return ModelArg::Unknown;
        }
        let alias_of = |agent: &AcpAgentEntry| agent.alias_with_effort(effort.as_deref());
        let agents = &self.state.acp_agents;
        let by_id = |id: &str| agents.iter().find(|agent| agent.id == id);
        if let Some(id) = kkagent_config::acp_agent_id(name) {
            return by_id(id).map_or(ModelArg::Unknown, |agent| ModelArg::Acp(alias_of(agent)));
        }
        if let Some(agent) = by_id(name) {
            return ModelArg::Acp(alias_of(agent));
        }
        let mut named: Vec<String> = agents
            .iter()
            .filter(|agent| agent.agent.eq_ignore_ascii_case(name))
            .map(alias_of)
            .collect();
        match named.len() {
            0 => ModelArg::Unknown,
            1 => ModelArg::Acp(named.remove(0)),
            _ => ModelArg::Ambiguous(named),
        }
    }

    /// Local precheck before switching models — surfaces missing capabilities
    /// early. Uses the shared `ModelCapability::precheck` (same wording and
    /// keyword tables the server applies), so both sides agree.
    fn model_capability_precheck(&self, alias: &str) -> Option<String> {
        if kkagent_config::acp_agent_id(alias).is_some() {
            // An external agent owns its tools and context; none of the
            // configured-model capabilities apply.
            return None;
        }
        let Some((model, _)) = self.config.resolve_model(alias) else {
            return Some(format!("Unknown model alias: {alias}"));
        };
        let has_images = self
            .state
            .messages
            .iter()
            .any(|m| m.content.contains("[image]") || m.content.contains("data:image"));
        let issues = kkagent_config::ModelCapability::precheck(
            model,
            has_images,
            self.state.approx_tokens,
            2048,
        );
        if issues.is_empty() {
            None
        } else {
            Some(format!("Model precheck ({alias}): {}", issues.join("; ")))
        }
    }

    fn navigate_turns(&mut self, direction: i32, errors_only: bool) {
        let mut indices: Vec<usize> = Vec::new();
        for (i, msg) in self.state.messages.iter().enumerate() {
            if errors_only {
                let has_err = msg
                    .parts
                    .iter()
                    .any(|p| matches!(p, DisplayPart::Tool(tc) if tc.is_error));
                if has_err {
                    indices.push(i);
                }
            } else if msg.role == MessageRole::User {
                indices.push(i);
            }
        }
        if indices.is_empty() {
            self.system_message(if errors_only {
                "No tool errors to jump to".into()
            } else {
                "No user turns to jump to".into()
            });
            return;
        }
        let current = self.state.highlight_message.unwrap_or(0);
        let pos = indices.iter().position(|&i| i >= current).unwrap_or(0);
        let next = if direction >= 0 {
            indices[(pos + 1).min(indices.len() - 1)]
        } else if pos == 0 {
            indices[0]
        } else {
            indices[pos.saturating_sub(1)]
        };
        self.state.highlight_message = Some(next);
        self.state.follow_bottom = false;
        if let Some(starts) = self.state.message_line_starts.get(next) {
            self.state.scroll_up = self
                .state
                .content_lines
                .saturating_sub(self.state.viewport_height)
                .saturating_sub(*starts);
        }
    }

    async fn cancel_running_tool(&mut self, tool_call_id: &str) -> anyhow::Result<()> {
        // Mark UI stopping… immediately; server confirms via ToolCancelled / ToolResult.
        for msg in &mut self.state.messages {
            for part in &mut msg.parts {
                if let DisplayPart::Tool(tc) = part {
                    if tc.id == tool_call_id {
                        tc.stopping = true;
                    }
                }
            }
        }
        let Some(sid) = self.state.session_id.clone() else {
            return Ok(());
        };
        let params = serde_json::json!({
            "session_id": sid,
            "tool_call_id": tool_call_id,
        });
        match self
            .client
            .rpc_call("session.cancel_tool", Some(params))
            .await
        {
            Ok(_) => self.system_message(format!("stopping… {tool_call_id}")),
            Err(e) => {
                // Fallback: interrupt whole turn if per-tool cancel unsupported.
                self.system_message(format!(
                    "Per-tool cancel unavailable ({e}); use Esc to interrupt turn"
                ));
            }
        }
        Ok(())
    }

    fn open_permission_picker(&mut self) {
        let current = self.state.permission_mode;
        let modes = [
            (
                PermissionMode::Manual,
                "manual",
                "Ask before tools / writes",
            ),
            (
                PermissionMode::Yolo,
                "yolo",
                "Auto-approve tools (still careful)",
            ),
            (
                PermissionMode::Auto,
                "auto",
                "Fully autonomous — agent decides",
            ),
        ];
        let mut selected = 0;
        let items: Vec<ListPickerItem> = modes
            .into_iter()
            .enumerate()
            .map(|(i, (mode, id, detail))| {
                if mode == current {
                    selected = i;
                }
                let label = if mode == current {
                    format!("{id}  (current)")
                } else {
                    id.to_string()
                };
                ListPickerItem {
                    id: id.to_string(),
                    label,
                    detail: detail.to_string(),
                }
            })
            .collect();
        self.replace_list_picker(ListPickerState {
            kind: ListPickerKind::Permission,
            title: " Select permission mode ".into(),
            items,
            selected,

            filter: String::new(),
            all_items: Vec::new(),
        });
    }

    async fn open_model_picker(&mut self) {
        self.refresh_acp_agents().await;
        self.open_model_picker_for_provider("");
    }

    async fn apply_model_selection(&mut self, model: String) {
        // Picking the ACP agent the session already runs on keeps the
        // thinking level asked of it.
        let model = keep_acp_effort(self.state.model_alias.as_deref(), model);
        // Bind model to this session only; keep config default for /new.
        if let Some(warn) = self.model_capability_precheck(&model) {
            self.system_message(warn);
        }
        let session_id = self.state.session_id.clone();
        let mut fallback_conflict = false;
        if let Some(session_id) = session_id.as_deref() {
            match self.client.set_model(session_id, &model).await {
                Ok(switch) => fallback_conflict = switch.fallback_conflict,
                Err(error) => {
                    self.system_message(format!("Failed to set model on server: {error}"));
                    self.clear_list_pickers();
                    return;
                }
            }
        }
        self.state.adopt_model_alias(Some(model.clone()));
        self.clear_list_pickers();

        if let Some(agent) = acp_agent_display_name(&self.state.acp_agents, &model) {
            // Fallback models only exist for configured models, so there is
            // no fallback policy to settle here.
            self.system_message(format!(
                "Model set to: {model} (ACP). This session now runs on the external agent '{agent}': \
                 its tools, sandbox and MCP servers are its own; kkagent only shows its output and \
                 relays the permission, question and plan prompts it sends (whether it asks for \
                 permission follows its own approval settings). Its model is whichever it is set \
                 to (the footer shows it after the first message); /effort changes its thinking \
                 level. Prompts sent while it works are queued until the turn ends (Esc interrupts)."
            ));
            return;
        }

        if fallback_conflict {
            self.open_fallback_decision_picker();
            self.system_message(format!(
                "Model set to: {model}. It matches global fallback_model; choose this session's fallback policy."
            ));
        } else {
            if let Some(session_id) = session_id.as_deref() {
                if let Err(error) = self
                    .client
                    .set_fallback_model(session_id, "inherit", None)
                    .await
                {
                    self.system_message(format!(
                        "Model set, but failed to restore global fallback: {error}"
                    ));
                    return;
                }
            }
            let suffix = self
                .config
                .fallback_model
                .as_deref()
                .map(|fallback| format!(" · fallback: {fallback}"))
                .unwrap_or_default();
            self.system_message(format!("Model set to: {model}{suffix}"));
        }
    }

    async fn apply_fallback_selection(&mut self, mode: &str, model: Option<&str>) {
        let Some(session_id) = self.state.session_id.clone() else {
            self.system_message("No active session for fallback selection".into());
            return;
        };
        match self
            .client
            .set_fallback_model(&session_id, mode, model)
            .await
        {
            Ok(()) if mode == "disabled" => {
                self.system_message("Fallback disabled for this session".into());
            }
            Ok(()) => {
                self.system_message(format!(
                    "Session fallback model set to: {}",
                    model.unwrap_or("global config")
                ));
            }
            Err(error) => {
                self.system_message(format!("Failed to set session fallback: {error}"));
            }
        }
    }

    fn open_fallback_decision_picker(&mut self) {
        let alternatives = self.fallback_model_items();
        let mut items = vec![ListPickerItem {
            id: "disabled".into(),
            label: "Disable fallback".into(),
            detail: "Use the selected model only for this session".into(),
        }];
        if !alternatives.is_empty() {
            items.push(ListPickerItem {
                id: "choose".into(),
                label: "Enable with another model".into(),
                detail: "Choose a different fallback for this session".into(),
            });
        }
        self.replace_list_picker(ListPickerState {
            kind: ListPickerKind::FallbackDecision,
            title: " Primary equals global fallback ".into(),
            items,
            selected: 0,
            filter: String::new(),
            all_items: Vec::new(),
        });
    }

    fn open_fallback_model_picker(&mut self) {
        self.replace_list_picker(ListPickerState {
            kind: ListPickerKind::FallbackModel,
            title: " Select session fallback model ".into(),
            items: self.fallback_model_items(),
            selected: 0,
            filter: String::new(),
            all_items: Vec::new(),
        });
    }

    fn fallback_model_items(&self) -> Vec<ListPickerItem> {
        let primary = self.state.model_alias.as_deref();
        let mut names = self
            .config
            .models
            .keys()
            .filter(|name| Some(name.as_str()) != primary)
            .cloned()
            .collect::<Vec<_>>();
        names.sort();
        names
            .into_iter()
            .map(|name| {
                let detail = self
                    .config
                    .resolve_model(&name)
                    .map(|(model, _)| format!("{} · {}", model.provider, model.model))
                    .unwrap_or_default();
                ListPickerItem {
                    id: name.clone(),
                    label: name,
                    detail,
                }
            })
            .collect()
    }

    fn open_model_picker_for_provider(&mut self, provider: &str) {
        let current = self
            .state
            .model_alias
            .clone()
            .or_else(|| self.config.default_model_alias().map(|s| s.to_string()))
            .unwrap_or_default();
        let mut names: Vec<_> = self
            .config
            .models
            .iter()
            .filter(|(_, m)| provider.is_empty() || m.provider == provider)
            .map(|(name, _)| name.clone())
            .collect();
        names.sort();
        let mut selected = 0;
        let mut items: Vec<ListPickerItem> = names
            .into_iter()
            .enumerate()
            .map(|(i, name)| {
                if name == current {
                    selected = i;
                }
                let (detail, label) = self
                    .config
                    .resolve_model(&name)
                    .map(|(m, _)| {
                        let detail = if provider.is_empty() {
                            format!("{} · {}", m.provider, m.model)
                        } else {
                            m.model.clone()
                        };
                        (detail, name.clone())
                    })
                    .unwrap_or_else(|| (String::new(), name.clone()));
                ListPickerItem {
                    id: name,
                    label,
                    detail,
                }
            })
            .collect();
        // ACP agents of enabled plugins run the whole session on the external
        // agent; they belong to no provider, so only the unfiltered list has them.
        if provider.is_empty() {
            for agent in &self.state.acp_agents {
                let alias = agent.alias();
                // The session's alias may carry a thinking level (`#max`).
                if kkagent_config::acp_agent_id(&current) == Some(agent.id.as_str()) {
                    selected = items.len();
                }
                let blurb = acp_agent_blurb(&agent.description);
                let about = if blurb.is_empty() { &agent.id } else { &blurb };
                items.push(ListPickerItem {
                    label: alias.clone(),
                    id: alias,
                    detail: format!("ACP agent · {about}"),
                });
            }
        }
        let title = if provider.is_empty() {
            " Select model ".into()
        } else {
            format!(" Models · {provider} ")
        };
        self.replace_list_picker(ListPickerState {
            kind: ListPickerKind::Model,
            title,
            items,
            selected,

            filter: String::new(),
            all_items: Vec::new(),
        });
    }

    fn open_provider_picker(&mut self) {
        let mut names: Vec<_> = self.config.providers.keys().cloned().collect();
        names.sort();
        let current_provider = self
            .state
            .model_alias
            .as_deref()
            .or_else(|| self.config.default_model_alias())
            .and_then(|a| self.config.models.get(a))
            .map(|m| m.provider.clone());
        let mut selected = 0;
        let items: Vec<ListPickerItem> = names
            .into_iter()
            .enumerate()
            .map(|(i, name)| {
                if current_provider.as_deref() == Some(name.as_str()) {
                    selected = i;
                }
                let p = &self.config.providers[&name];
                let model_count = self
                    .config
                    .models
                    .values()
                    .filter(|m| m.provider == name)
                    .count();
                let has_key = p.api_key.as_ref().is_some_and(|k| !k.is_empty());
                ListPickerItem {
                    id: name.clone(),
                    label: name,
                    detail: format!(
                        "{} · {} model{} · key:{}",
                        p.provider_type,
                        model_count,
                        if model_count == 1 { "" } else { "s" },
                        if has_key { "set" } else { "missing" }
                    ),
                }
            })
            .collect();
        self.replace_list_picker(ListPickerState {
            kind: ListPickerKind::Provider,
            title: " Select provider ".into(),
            items,
            selected,

            filter: String::new(),
            all_items: Vec::new(),
        });
    }

    fn open_config_picker(&mut self) {
        let model = self
            .state
            .model_alias
            .as_deref()
            .or_else(|| self.config.default_model_alias())
            .unwrap_or("-");
        let effort = match self.state.acp_agent_name() {
            // An external agent has a thinking level of its own.
            Some(agent) => format!(
                "{agent}: {}",
                self.state
                    .acp_thought_level()
                    .unwrap_or_else(|| "agent default".into())
            ),
            // Server-resolved: an effort level, or "off" when thinking is out.
            // A bare `on` means thinking is on with no explicit level, which
            // needs no "(on)" repeat.
            None => match self.state.thinking_effort.as_deref() {
                Some("on") => "on".into(),
                Some(level) => format!("on ({level})"),
                None => "off".into(),
            },
        };
        let items = vec![
            ListPickerItem {
                id: "model".into(),
                label: "Model".into(),
                detail: model.to_string(),
            },
            ListPickerItem {
                id: "permission".into(),
                label: "Permission".into(),
                detail: self.state.permission_mode.to_string(),
            },
            ListPickerItem {
                id: "effort".into(),
                label: "Thinking".into(),
                detail: effort,
            },
            ListPickerItem {
                id: "provider".into(),
                label: "Providers".into(),
                detail: format!("{} configured", self.config.providers.len()),
            },
            ListPickerItem {
                id: "auth".into(),
                label: "Auth".into(),
                detail: "API key status".into(),
            },
            ListPickerItem {
                id: "mcp".into(),
                label: "MCP servers".into(),
                detail: format!("{} configured", self.config.mcp_servers.len()),
            },
            ListPickerItem {
                id: "skills".into(),
                label: "Skills".into(),
                detail: "enable / disable".into(),
            },
            ListPickerItem {
                id: "status".into(),
                label: "Session info".into(),
                detail: format!(
                    "{} msgs · ~{} tok",
                    self.state.messages.len(),
                    self.state.approx_tokens
                ),
            },
            ListPickerItem {
                id: "reload".into(),
                label: "Reload config".into(),
                detail: "from disk (in-process)".into(),
            },
        ];
        self.replace_list_picker(ListPickerState {
            kind: ListPickerKind::Config,
            title: " Configuration ".into(),
            items,
            selected: 0,

            filter: String::new(),
            all_items: Vec::new(),
        });
    }

    fn open_effort_picker(&mut self) {
        if let Some(agent) = self.state.acp_agent_name() {
            self.open_acp_effort_picker(&agent);
            return;
        }
        // What the session will actually ask for — the level the server
        // resolved, so the preselect can never disagree with the request.
        // Nothing reported yet (or thinking off) preselects `"off"`.
        let current = self
            .state
            .thinking_effort
            .as_deref()
            .unwrap_or("off")
            .to_lowercase();
        // Prefer the active model's declared `support_efforts` when present
        // (shared `kkagent_config` helper, so the picker and the server-side
        // validation agree); `off` is always offered on top.
        let mut levels = vec!["off".to_string()];
        levels.extend(
            self.state
                .model_alias
                .as_deref()
                .and_then(|alias| self.config.resolve_model(alias))
                .and_then(|(model_config, _)| kkagent_config::supported_efforts(model_config))
                .unwrap_or_else(|| {
                    kkagent_config::EFFORT_LADDER
                        .iter()
                        .map(|s| (*s).to_string())
                        .collect()
                }),
        );
        let mut selected = 0;
        let items: Vec<ListPickerItem> = levels
            .iter()
            .enumerate()
            .map(|(i, level)| {
                if *level == current {
                    selected = i;
                }
                let detail = match level.as_str() {
                    "off" => "disable thinking",
                    "none" => "no reasoning tokens",
                    "minimal" => "barely any reasoning",
                    "low" => "light reasoning",
                    "medium" => "balanced",
                    "high" => "deep reasoning",
                    "xhigh" => "extra-deep reasoning (GPT-5.x)",
                    "max" => "maximum reasoning (GPT-5.6)",
                    _ => "",
                };
                ListPickerItem {
                    id: level.clone(),
                    label: level.clone(),
                    detail: detail.into(),
                }
            })
            .collect();
        self.replace_list_picker(ListPickerState {
            kind: ListPickerKind::Effort,
            title: " Thinking effort ".into(),
            items,
            selected,

            filter: String::new(),
            all_items: Vec::new(),
        });
    }

    /// The thinking levels of the external agent behind an ACP session: the
    /// ones it offers, or the usual ladder before it has said.
    fn open_acp_effort_picker(&mut self, agent: &str) {
        let info = self.state.acp_agent_info.as_ref();
        if info.is_some_and(|info| info.thought_levels.is_empty()) {
            let message = acp_no_thinking_choice(agent, info);
            self.system_message(message);
            return;
        }
        let levels: Vec<String> = match info {
            Some(info) => info.thought_levels.clone(),
            None => kkagent_config::EFFORT_LADDER
                .iter()
                .map(|level| (*level).to_string())
                .collect(),
        };
        let current = self.state.acp_thought_level().unwrap_or_default();
        let mut selected = 0;
        let items: Vec<ListPickerItem> = levels
            .iter()
            .enumerate()
            .map(|(index, level)| {
                if level.eq_ignore_ascii_case(&current) {
                    selected = index;
                }
                ListPickerItem {
                    id: level.clone(),
                    label: level.clone(),
                    detail: acp_effort_detail(level).into(),
                }
            })
            .collect();
        self.replace_list_picker(ListPickerState {
            kind: ListPickerKind::Effort,
            title: format!(" Thinking effort · {agent} "),
            items,
            selected,
            filter: String::new(),
            all_items: Vec::new(),
        });
    }

    /// `/effort` on a session that runs on an external ACP agent: ask the
    /// agent for `level` through the session's alias (`acp:<id>#<level>`).
    /// The agent applies it when the next turn starts and says so if it
    /// cannot (see `AgentEvent::AcpAgentState`).
    async fn apply_acp_effort(&mut self, agent: &str, level: &str) {
        let Some(alias) = self.state.model_alias.clone() else {
            return;
        };
        let Some(agent_id) = kkagent_config::acp_agent_id(&alias).map(str::to_string) else {
            return;
        };
        let asked = level.trim().to_ascii_lowercase();
        // kkagent's `off` is the lowest level the agent has, if it has one.
        let level = if asked == "off" {
            "none"
        } else {
            asked.as_str()
        };
        if !kkagent_config::is_valid_acp_effort(level) {
            self.system_message(format!("Unknown thinking level: {asked}"));
            return;
        }
        if let Some(info) = self.state.acp_agent_info.as_ref() {
            if info.thought_levels.is_empty() {
                let message = acp_no_thinking_choice(agent, Some(info));
                self.system_message(message);
                return;
            }
            // Ask whether the agent would accept this level, with the same
            // spelling normalization and nearest-level mapping the agent loop
            // applies — not just a case-insensitive equality check.
            if !kkagent_config::acp_offers_thought_level(&info.thought_levels, level) {
                self.system_message(format!(
                    "The {agent} agent has no thinking level '{asked}' (it offers: {}).",
                    info.thought_levels.join(", ")
                ));
                return;
            }
        }
        let new_alias = kkagent_config::acp_alias_with_effort(&agent_id, Some(level));
        if let Some(session_id) = self.state.session_id.clone() {
            if let Err(error) = self.client.set_model(&session_id, &new_alias).await {
                self.system_message(format!(
                    "Failed to set the thinking level on server: {error}"
                ));
                return;
            }
        }
        self.state.adopt_model_alias(Some(new_alias));
        self.system_message(format!(
            "Thinking effort for the {agent} agent: {level} (applied with your next message)."
        ));
    }

    async fn apply_effort_level(&mut self, level: &str) {
        if let Some(agent) = self.state.acp_agent_name() {
            self.apply_acp_effort(&agent, level).await;
            return;
        }
        let normalized = level.trim().to_lowercase();
        match normalized.as_str() {
            "off" => {
                // The server owns the session override and broadcasts the
                // resolved `thinking_effort` back; the TUI keeps no mirror.
                if let Some(sid) = self.state.session_id.clone() {
                    if let Err(e) = self.client.set_thinking(&sid, Some("off")).await {
                        self.system_message(format!("Thinking update failed: {e}"));
                        return;
                    }
                }
                self.system_message("Thinking: off".into());
            }
            effort if kkagent_config::is_known_effort(effort) => {
                // Validate against the active model's `support_efforts` when
                // declared, so users get feedback instead of a silent 400. The
                // server applies the same rule (shared config helper), so a
                // stale local copy cannot let an unsupported level through.
                if let Some((model_config, _)) = self
                    .state
                    .model_alias
                    .as_deref()
                    .and_then(|alias| self.config.resolve_model(alias))
                {
                    if !kkagent_config::model_supports_effort(model_config, &normalized) {
                        let supported = kkagent_config::supported_efforts(model_config)
                            .unwrap_or_default()
                            .join(", ");
                        self.system_message(format!(
                            "Model does not support effort '{normalized}' (supported: {supported})"
                        ));
                        return;
                    }
                }
                if let Some(sid) = self.state.session_id.clone() {
                    if let Err(e) = self.client.set_thinking(&sid, Some(&normalized)).await {
                        self.system_message(format!("Thinking update failed: {e}"));
                        return;
                    }
                }
                self.system_message(format!("Thinking: on ({normalized})"));
            }
            _ => self.system_message(format!("Unknown effort level: {level}")),
        }
    }

    fn open_auth_picker(&mut self) {
        let mut names: Vec<_> = self.config.providers.keys().cloned().collect();
        names.sort();
        let items: Vec<ListPickerItem> = names
            .into_iter()
            .map(|name| {
                let p = &self.config.providers[&name];
                let has_key = p.api_key.as_ref().is_some_and(|k| !k.is_empty());
                ListPickerItem {
                    id: name.clone(),
                    label: name,
                    detail: format!(
                        "type={} · api_key={}",
                        p.provider_type,
                        if has_key { "set" } else { "missing" }
                    ),
                }
            })
            .collect();
        self.replace_list_picker(ListPickerState {
            kind: ListPickerKind::Browse,
            title: " Auth status ".into(),
            items,
            selected: 0,

            filter: String::new(),
            all_items: Vec::new(),
        });
    }

    /// `/context`: which project instruction file a session injects here, and
    /// the server's own context breakdown.
    ///
    /// Both facts come from the server. Scanning the directory locally would
    /// report a different "effective" file than the session runtime injects
    /// (and would inspect a nonexistent path in `--connect` / SSH mode), and a
    /// second token estimate disagrees with `/usage`, which already reads the
    /// server's breakdown.
    async fn open_context_picker(&mut self) -> anyhow::Result<()> {
        let mut items = Vec::new();
        let workspace = self.effective_workspace();
        let instructions = self
            .client
            .rpc_call(
                "workspace.instructions",
                Some(serde_json::json!({ "workspace": workspace })),
            )
            .await;
        let mut note: Option<String> = None;
        match instructions {
            Ok(reply) => {
                let enabled = reply
                    .get("enabled")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true);
                if !enabled {
                    note = Some(
                        "[extensions] load_project_instructions is off — no instruction file is injected"
                            .into(),
                    );
                }
                for file in reply
                    .get("files")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default()
                {
                    let path = file
                        .get("path")
                        .and_then(|v| v.as_str())
                        .unwrap_or("?")
                        .to_string();
                    let status = if !file
                        .get("readable")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false)
                    {
                        "unreadable".to_string()
                    } else if file
                        .get("effective")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false)
                    {
                        "effective".to_string()
                    } else {
                        file.get("note")
                            .and_then(|v| v.as_str())
                            .unwrap_or("shadowed")
                            .to_string()
                    };
                    let chars = file.get("chars").and_then(|v| v.as_u64()).unwrap_or(0);
                    items.push(ListPickerItem {
                        id: path.clone(),
                        label: path,
                        detail: format!("{status} · {chars} chars"),
                    });
                }
            }
            Err(error) => {
                note = Some(format!("Instruction files unavailable: {error}"));
            }
        }
        if items.is_empty() {
            items.push(ListPickerItem {
                id: "none".into(),
                label: "No project instruction files".into(),
                detail: note.clone().unwrap_or_default(),
            });
        } else if let Some(note) = note.clone() {
            items.push(ListPickerItem {
                id: "instr-note".into(),
                label: note,
                detail: String::new(),
            });
        }
        items.push(ListPickerItem {
            id: "skills".into(),
            label: "Skills (enabled only)".into(),
            detail: format!(
                "{} slash skills · disabled not injected into /context",
                self.state.skill_slash_commands.len()
            ),
        });
        // Context breakdown: the server's numbers (`/usage` shows the same
        // ones). No local re-estimation — a chars/4 guess over the display
        // transcript used to contradict the session's real context size.
        let max_ctx = self.state.context_window.unwrap_or(200_000);
        let breakdown = self.state.context_breakdown.clone();
        if let Some(c) = breakdown {
            let used = c
                .system
                .saturating_add(c.conversation)
                .saturating_add(c.tools)
                .saturating_add(c.media);
            let remain = max_ctx as i64 - used as i64 - c.reserved_output as i64;
            let suffix = if c.estimated { " (est.)" } else { "" };
            for (id, label, tokens) in [
                ("bd-system", "system", c.system),
                ("bd-conv", "conversation", c.conversation),
                ("bd-tools", "tools", c.tools),
                ("bd-media", "media / attachments", c.media),
            ] {
                items.push(ListPickerItem {
                    id: id.into(),
                    label: format!("{label}{suffix}"),
                    detail: format!("{tokens} tok"),
                });
            }
            items.push(ListPickerItem {
                id: "bd-reserved".into(),
                label: "reserved output".into(),
                detail: format!("{} tok", c.reserved_output),
            });
            items.push(ListPickerItem {
                id: "bd-remain".into(),
                label: "remaining".into(),
                detail: format!("{remain} · window {max_ctx}"),
            });
        } else {
            items.push(ListPickerItem {
                id: "bd-pending".into(),
                label: "Context breakdown".into(),
                detail: format!("not reported yet · window {max_ctx}"),
            });
        }
        items.push(ListPickerItem {
            id: "tokens".into(),
            label: "Context tokens".into(),
            // The provider-measured context size (last LLM call's input +
            // output). Zero means no call has reported yet, not "empty".
            detail: if self.state.approx_tokens > 0 {
                self.state.approx_tokens.to_string()
            } else {
                "not reported yet".into()
            },
        });
        items.push(ListPickerItem {
            id: "tools".into(),
            label: "Last tool".into(),
            detail: self
                .state
                .last_tool_name
                .clone()
                .unwrap_or_else(|| "-".into()),
        });
        self.replace_list_picker(ListPickerState {
            kind: ListPickerKind::Browse,
            title: " /context ".into(),
            items,
            selected: 0,
            filter: String::new(),
            all_items: Vec::new(),
        });
        Ok(())
    }

    fn open_changes_picker(&mut self) {
        let mut items = Vec::new();
        for msg in &self.state.messages {
            for part in &msg.parts {
                if let DisplayPart::Tool(tc) = part {
                    if matches!(tc.name.as_str(), "Write" | "Edit") {
                        let path = tc.input_summary.chars().take(48).collect::<String>();
                        let link = if path.contains('/') || path.ends_with(".rs") {
                            crate::test_summary::osc8_link(&format!("file://{path}"), &path)
                        } else {
                            path.clone()
                        };
                        items.push(ListPickerItem {
                            id: tc.id.clone(),
                            label: format!("{} · {}", tc.name, &tc.id[..8.min(tc.id.len())]),
                            detail: format!("{link} · agent"),
                        });
                    }
                }
            }
        }
        if items.is_empty() {
            items.push(ListPickerItem {
                id: "none".into(),
                label: "No file edits in this session".into(),
                detail: "shared / unknown external edits are not claimed".into(),
            });
        } else {
            items.insert(
                0,
                ListPickerItem {
                    id: "note".into(),
                    label: "Attribution".into(),
                    detail: "listed by tool_call_id · concurrent IDE edits = shared/unknown".into(),
                },
            );
        }
        self.replace_list_picker(ListPickerState {
            kind: ListPickerKind::Browse,
            title: " /changes (session tool edits) ".into(),
            items,
            selected: 0,
            filter: String::new(),
            all_items: Vec::new(),
        });
    }

    fn open_usage_picker(&mut self) {
        let u = &self.state.usage_session;
        let model = self
            .state
            .model_alias
            .clone()
            .or_else(|| self.config.default_model_alias().map(|s| s.to_string()))
            .unwrap_or_else(|| "-".into());
        let (in_price, out_price, cache_c, cache_r, generic) =
            model_pricing(&self.config, model.as_str());
        let cost = estimate_usd(u, in_price, out_price, cache_c, cache_r);
        let hit = kkagent_protocol::cache_hit_ratio_ex(
            u.input_tokens,
            u.cache_creation_tokens,
            u.cache_read_tokens,
            u.input_includes_cache,
        );
        let mut items = vec![
            ListPickerItem {
                id: "model".into(),
                label: "Model".into(),
                detail: model,
            },
            ListPickerItem {
                id: "sep_totals".into(),
                label: "── Session Totals ──".into(),
                detail: String::new(),
            },
            ListPickerItem {
                id: "input".into(),
                label: "Input tokens".into(),
                detail: fmt_thousands(u.input_tokens),
            },
            ListPickerItem {
                id: "output".into(),
                label: "Output tokens".into(),
                detail: fmt_thousands(u.output_tokens),
            },
            ListPickerItem {
                id: "total".into(),
                label: "Total tokens".into(),
                detail: fmt_thousands(effective_total_input(u).saturating_add(u.output_tokens)),
            },
            ListPickerItem {
                id: "cache_c".into(),
                label: "Cache creation".into(),
                detail: fmt_thousands(u.cache_creation_tokens),
            },
            ListPickerItem {
                id: "cache_r".into(),
                label: "Cache read".into(),
                detail: fmt_thousands(u.cache_read_tokens),
            },
            ListPickerItem {
                id: "hit".into(),
                label: "Cache hit ratio".into(),
                detail: hit
                    .map(|h| format!("{:.1}%", h * 100.0))
                    .unwrap_or_else(|| "n/a".into()),
            },
            ListPickerItem {
                id: "cost".into(),
                label: if generic {
                    "Est. cost (generic)".into()
                } else {
                    "Est. cost".into()
                },
                detail: format!("${cost:.4}"),
            },
        ];
        // Per-model/per-location breakdown, sorted by total tokens desc.
        if !self.state.usage_by_model.is_empty() {
            items.push(ListPickerItem {
                id: "sep_models".into(),
                label: "── By Model ──".into(),
                detail: String::new(),
            });
            let mut rows: Vec<&kkagent_protocol::ModelUsageEntry> =
                self.state.usage_by_model.values().collect();
            rows.sort_by_key(|e| std::cmp::Reverse(e.total_tokens()));
            for entry in rows {
                let hit = kkagent_protocol::cache_hit_ratio_ex(
                    entry.input_tokens,
                    entry.cache_creation_input_tokens,
                    entry.cache_read_input_tokens,
                    entry.input_includes_cache,
                );
                items.push(ListPickerItem {
                    id: format!("model-{}-{}", entry.model, entry.location),
                    label: format!("{} @ {}", entry.model, entry.location),
                    detail: format!(
                        "{} calls · in={:>9} out={:>8} total={:>9}{}",
                        entry.calls,
                        fmt_thousands(entry.total_input_tokens()),
                        fmt_thousands(entry.output_tokens),
                        fmt_thousands(entry.total_tokens()),
                        hit.map(|h| format!(" · hit={:.0}%", h * 100.0))
                            .unwrap_or_default(),
                    ),
                });
            }
        }
        items.extend([
            ListPickerItem {
                id: "sep_latest".into(),
                label: "── Latest Request ──".into(),
                detail: String::new(),
            },
            ListPickerItem {
                id: "latest_ctx".into(),
                label: "Context size".into(),
                detail: self
                    .state
                    .last_step_usage
                    .as_ref()
                    .map(|s| fmt_thousands(s.context_size()))
                    .unwrap_or_else(|| "n/a".into()),
            },
            ListPickerItem {
                id: "latest_hit".into(),
                label: "Cache hit ratio".into(),
                detail: self
                    .state
                    .last_step_usage
                    .as_ref()
                    .and_then(|s| s.cache_hit_ratio())
                    .map(|h| format!("{:.1}%", h * 100.0))
                    .unwrap_or_else(|| "n/a".into()),
            },
            ListPickerItem {
                id: "steps".into(),
                label: "Steps".into(),
                detail: u.steps.to_string(),
            },
            ListPickerItem {
                id: "turns".into(),
                label: "Turns".into(),
                detail: u.turns.to_string(),
            },
        ]);
        // Hide the cache-write row when the provider did not report writes.
        if !cache_creation_is_real_semantics(u) {
            items.retain(|item| item.id != "cache_c");
        }

        // Context breakdown with progress bars (server-authoritative when
        // available; falls back to a local estimate otherwise).
        let max_ctx = self.state.context_window.unwrap_or(200_000);
        let (ctx_system, ctx_conv, ctx_tools, ctx_media, ctx_reserved, ctx_est) =
            if let Some(c) = self.state.context_breakdown.as_ref() {
                (
                    c.system,
                    c.conversation,
                    c.tools,
                    c.media,
                    c.reserved_output,
                    c.estimated,
                )
            } else {
                (0, 0, 0, 0, 8_192, true)
            };
        let ctx_used = ctx_system
            .saturating_add(ctx_conv)
            .saturating_add(ctx_tools)
            .saturating_add(ctx_media);
        let free = max_ctx.saturating_sub(ctx_used.saturating_add(ctx_reserved));
        items.push(ListPickerItem {
            id: "sep_ctx".into(),
            label: format!(
                "── Context Breakdown ({} / {}) ──",
                fmt_thousands(ctx_used),
                fmt_thousands(max_ctx)
            ),
            detail: String::new(),
        });
        let rows = [
            ("system", "System prompt", ctx_system),
            ("conversation", "Conversation", ctx_conv),
            ("tools", "Tools", ctx_tools),
            ("media", "Media", ctx_media),
            ("reserved", "Reserved output", ctx_reserved),
            ("free", "Free", free),
        ];
        for (id, name, tokens) in rows {
            let pct = if max_ctx == 0 {
                0.0
            } else {
                tokens as f64 / max_ctx as f64 * 100.0
            };
            items.push(ListPickerItem {
                id: format!("ctx-{id}"),
                label: name.into(),
                detail: format!(
                    "{} {:>10} ({:4.1}%){}",
                    progress_bar(tokens, max_ctx, 24),
                    fmt_thousands(tokens),
                    pct,
                    if ctx_est { " ≈" } else { "" }
                ),
            });
        }

        items.push(ListPickerItem {
            id: "sep_more".into(),
            label: "── More ──".into(),
            detail: String::new(),
        });
        items.push(ListPickerItem {
            id: "__turns__".into(),
            label: "Recent Turns →".into(),
            detail: "(Enter to view)".into(),
        });
        items.push(ListPickerItem {
            id: "__history__".into(),
            label: "Token History (all sessions) →".into(),
            detail: "(Enter to view: 7/30-day cross-session totals)".into(),
        });
        self.replace_list_picker(ListPickerState {
            kind: ListPickerKind::Usage,
            title: " /usage ".into(),
            items,
            selected: 0,
            filter: String::new(),
            all_items: Vec::new(),
        });
    }

    /// Cross-session token history from the durable `usage_daily` table:
    /// day-level totals plus per-model / per-location breakdowns for a
    /// 7- or 30-day window. Survives session archival and deletion.
    /// The data lives in the server process, so this goes through the
    /// `usage.history` RPC — the TUI never touches the SQLite file.
    async fn open_usage_history_picker(&mut self) {
        let value = match self
            .client
            .rpc_call("usage.history", Some(serde_json::json!({ "days": 30 })))
            .await
        {
            Ok(value) => value,
            Err(error) => {
                tracing::warn!("usage.history RPC failed: {error:#}");
                self.replace_list_picker(ListPickerState {
                    kind: ListPickerKind::UsageHistory,
                    title: " /usage · Token History ".into(),
                    items: vec![ListPickerItem {
                        id: "unavailable".into(),
                        label: "Usage history unavailable".into(),
                        detail: format!("RPC error: {error}"),
                    }],
                    selected: 0,
                    filter: String::new(),
                    all_items: Vec::new(),
                });
                return;
            }
        };
        if value.get("available") != Some(&serde_json::Value::Bool(true)) {
            self.replace_list_picker(ListPickerState {
                kind: ListPickerKind::UsageHistory,
                title: " /usage · Token History ".into(),
                items: vec![ListPickerItem {
                    id: "unavailable".into(),
                    label: "Usage history unavailable".into(),
                    detail: "(server running without durable storage)".into(),
                }],
                selected: 0,
                filter: String::new(),
                all_items: Vec::new(),
            });
            return;
        }
        self.render_usage_history_items(&value);
    }

    /// Render the `usage.history` payload into the Token History picker: one section per window with per-model
    /// then per-site rows.
    fn render_usage_history_items(&mut self, payload: &serde_json::Value) {
        use std::fmt::Write as _;
        let mut items = Vec::new();
        for days in [7i64, 30] {
            let Some(by_model) = payload["by_model"].as_array() else {
                continue;
            };
            let by_location = payload["by_location"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            let by_model = by_model.clone();
            let total: u64 = by_model
                .iter()
                .map(|e| {
                    e["input_tokens"].as_u64().unwrap_or(0)
                        + e["output_tokens"].as_u64().unwrap_or(0)
                })
                .sum();
            let calls: u64 = by_model
                .iter()
                .map(|e| e["calls"].as_u64().unwrap_or(0))
                .sum();
            let mut header = format!("{}d total in+out: {}", days, fmt_thousands(total));
            let _ = write!(header, " · calls: {}", fmt_thousands(calls));
            items.push(ListPickerItem {
                id: format!("sep-{days}d"),
                label: format!("── Last {days} Days ──"),
                detail: header,
            });
            if by_model.is_empty() {
                items.push(ListPickerItem {
                    id: format!("empty-{days}d"),
                    label: "No data in this window".into(),
                    detail: String::new(),
                });
                continue;
            }
            for entry in &by_model {
                let input = entry["input_tokens"].as_u64().unwrap_or(0);
                let output = entry["output_tokens"].as_u64().unwrap_or(0);
                let cc = entry["cache_creation_input_tokens"].as_u64().unwrap_or(0);
                let cr = entry["cache_read_input_tokens"].as_u64().unwrap_or(0);
                let effective_in = if cc > 0 { input + cc + cr } else { input };
                items.push(ListPickerItem {
                    id: format!("m-{days}-{}", entry["model"].as_str().unwrap_or("?")),
                    label: format!("{} · model", entry["model"].as_str().unwrap_or("?")),
                    detail: format!(
                        "calls={} in={} out={} total={}",
                        entry["calls"].as_u64().unwrap_or(0),
                        fmt_thousands(effective_in),
                        fmt_thousands(output),
                        fmt_thousands(effective_in.saturating_add(output)),
                    ),
                });
            }
            for entry in &by_location {
                let input = entry["input_tokens"].as_u64().unwrap_or(0);
                let output = entry["output_tokens"].as_u64().unwrap_or(0);
                let cc = entry["cache_creation_input_tokens"].as_u64().unwrap_or(0);
                let cr = entry["cache_read_input_tokens"].as_u64().unwrap_or(0);
                let effective_in = if cc > 0 { input + cc + cr } else { input };
                items.push(ListPickerItem {
                    id: format!("l-{days}-{}", entry["location"].as_str().unwrap_or("?")),
                    label: format!("{} · site", entry["location"].as_str().unwrap_or("?")),
                    detail: format!(
                        "calls={} in={} out={} total={}",
                        entry["calls"].as_u64().unwrap_or(0),
                        fmt_thousands(effective_in),
                        fmt_thousands(output),
                        fmt_thousands(effective_in.saturating_add(output)),
                    ),
                });
            }
        }
        self.replace_list_picker(ListPickerState {
            kind: ListPickerKind::UsageHistory,
            title: " /usage · Token History ".into(),
            items,
            selected: 0,
            filter: String::new(),
            all_items: Vec::new(),
        });
    }

    fn open_usage_turns_picker(&mut self) {
        let mut items = Vec::new();
        for (i, turn) in self.state.usage_turns.iter().rev().take(20).enumerate() {
            let hit = kkagent_protocol::cache_hit_ratio_ex(
                turn.input_tokens,
                turn.cache_creation_tokens,
                turn.cache_read_tokens,
                turn.input_includes_cache,
            );
            items.push(ListPickerItem {
                id: format!("turn{i}"),
                label: format!("Turn −{}", i + 1),
                detail: format!(
                    "in={:>8} out={:>7} · cc={:>7} cr={:>8} · hit={:>5} · {:>6}ms",
                    fmt_thousands(turn.input_tokens),
                    fmt_thousands(turn.output_tokens),
                    fmt_thousands(turn.cache_creation_tokens),
                    fmt_thousands(turn.cache_read_tokens),
                    hit.map(|h| format!("{:.0}%", h * 100.0))
                        .unwrap_or_else(|| "n/a".into()),
                    fmt_thousands(turn.duration_ms),
                ),
            });
        }
        if items.is_empty() {
            items.push(ListPickerItem {
                id: "empty".into(),
                label: "No turn samples yet".into(),
                detail: String::new(),
            });
        }
        self.replace_list_picker(ListPickerState {
            kind: ListPickerKind::UsageTurns,
            title: " /usage · Recent Turns ".into(),
            items,
            selected: 0,
            filter: String::new(),
            all_items: Vec::new(),
        });
    }

    /// `/doctor` — the checks run on the server (`runtime.doctor`).
    ///
    /// The TUI used to read the config file, judge a local copy of the config
    /// and only point at `kkagent doctor` for anything real. In `--connect` /
    /// SSH mode that described the client's machine, not the one running the
    /// session, and it was a second copy of the doctor checks.
    async fn open_doctor_picker(&mut self) -> anyhow::Result<()> {
        let reply = self
            .client
            .rpc_call("runtime.doctor", Some(serde_json::json!({})))
            .await;
        let mut items = Vec::new();
        match reply {
            Ok(report) => {
                for check in report
                    .get("checks")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default()
                {
                    let name = check
                        .get("name")
                        .and_then(|v| v.as_str())
                        .unwrap_or("?")
                        .to_string();
                    let status = check.get("status").and_then(|v| v.as_str()).unwrap_or("?");
                    let message = check
                        .get("message")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    let detail = match check.get("fix").and_then(|v| v.as_str()) {
                        Some(fix) => format!("{message} — fix: {fix}"),
                        None => message,
                    };
                    items.push(ListPickerItem {
                        id: name.clone(),
                        label: format!("{status} · {name}"),
                        detail,
                    });
                }
                let summary = report.get("summary").cloned().unwrap_or_default();
                let failures = summary
                    .get("failures")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                let warnings = summary
                    .get("warnings")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                let passed = summary.get("passed").and_then(|v| v.as_u64()).unwrap_or(0);
                items.push(ListPickerItem {
                    id: "summary".into(),
                    label: if failures == 0 {
                        "healthy".into()
                    } else {
                        format!("{failures} blocking issue(s)")
                    },
                    detail: format!("{passed} passed · {warnings} warnings · {failures} failures"),
                });
            }
            Err(error) => {
                items.push(ListPickerItem {
                    id: "error".into(),
                    label: "Doctor unavailable".into(),
                    detail: error.to_string(),
                });
            }
        }
        items.push(ListPickerItem {
            id: "hint".into(),
            label: "CLI".into(),
            detail: "kkagent doctor — live provider probe (--live)".into(),
        });
        self.replace_list_picker(ListPickerState {
            kind: ListPickerKind::Browse,
            title: " /doctor ".into(),
            items,
            selected: 0,
            filter: String::new(),
            all_items: Vec::new(),
        });
        Ok(())
    }

    fn open_status_picker(&mut self) {
        let model = self
            .state
            .model_alias
            .as_deref()
            .or_else(|| self.config.default_model_alias())
            .unwrap_or("-");
        let sid = self.state.session_id.as_deref().unwrap_or("-");
        let sid_short = &sid[..8.min(sid.len())];
        let max = self.state.context_window.unwrap_or(256_000);
        let used = self.state.approx_tokens;
        let pct = used
            .saturating_mul(100)
            .checked_div(max)
            .unwrap_or(0)
            .min(100);
        // The context size shown is the provider-measured one; with no LLM
        // call yet there is nothing to show, and the TUI does not estimate.
        let context_detail = if used > 0 {
            format!("{pct}% ({used}/{max})")
        } else {
            format!("not reported yet · window {max}")
        };
        let home = kkagent_config::default_config_dir();
        let items = vec![
            ListPickerItem {
                id: "version".into(),
                label: "Version".into(),
                detail: format!("kkagent {}", env!("CARGO_PKG_VERSION")),
            },
            ListPickerItem {
                id: "session".into(),
                label: "Session".into(),
                detail: sid_short.to_string(),
            },
            ListPickerItem {
                id: "model".into(),
                label: "Model".into(),
                detail: model.to_string(),
            },
            ListPickerItem {
                id: "permission".into(),
                label: "Permission".into(),
                detail: self.state.permission_mode.to_string(),
            },
            ListPickerItem {
                id: "plan".into(),
                label: "Plan mode".into(),
                detail: if self.state.plan_mode { "on" } else { "off" }.into(),
            },
            ListPickerItem {
                id: "status".into(),
                label: "Status".into(),
                detail: format!("{:?}", self.state.status),
            },
            ListPickerItem {
                id: "messages".into(),
                label: "Messages".into(),
                detail: self.state.messages.len().to_string(),
            },
            ListPickerItem {
                id: "usage".into(),
                label: "Context".into(),
                detail: context_detail,
            },
            ListPickerItem {
                id: "config_dir".into(),
                label: "Config dir".into(),
                detail: home.display().to_string(),
            },
        ];
        self.replace_list_picker(ListPickerState {
            kind: ListPickerKind::Browse,
            title: " Session / system ".into(),
            items,
            selected: 0,

            filter: String::new(),
            all_items: Vec::new(),
        });
    }

    fn open_help_picker(&mut self) {
        let mut items = vec![ListPickerItem {
            id: "__shortcuts__".into(),
            label: "Keyboard shortcuts".into(),
            detail: "Enter · Esc · Tab · Ctrl-F · …".into(),
        }];
        let mut cmds: Vec<_> = crate::slash::BUILTIN_SLASH_COMMANDS.iter().collect();
        cmds.sort_by(|a, b| b.priority.cmp(&a.priority).then(a.name.cmp(b.name)));
        items.extend(cmds.into_iter().map(|c| ListPickerItem {
            id: c.name.to_string(),
            label: format!("/{}", c.name),
            detail: c.description.to_string(),
        }));
        self.replace_list_picker(ListPickerState {
            kind: ListPickerKind::Help,
            title: " Commands ".into(),
            items,
            selected: 0,

            filter: String::new(),
            all_items: Vec::new(),
        });
    }

    fn open_shortcuts_picker(&mut self) {
        let copy = crate::platform_keys::copy_shortcut_label();
        let items = vec![
            ListPickerItem {
                id: "enter".into(),
                label: "Enter".into(),
                detail: "Submit; queues while a turn is running".into(),
            },
            ListPickerItem {
                id: "ctrl_s_steer".into(),
                label: "Ctrl-S".into(),
                detail: "Steer a running turn immediately".into(),
            },
            ListPickerItem {
                id: "shift_enter".into(),
                label: "Shift-Enter".into(),
                detail: "Insert newline".into(),
            },
            ListPickerItem {
                id: "ctrl_j".into(),
                label: "Ctrl-J".into(),
                detail: "Insert newline".into(),
            },
            ListPickerItem {
                id: "tab".into(),
                label: "Tab / ← →".into(),
                detail: "Empty input: cycle related sessions".into(),
            },
            ListPickerItem {
                id: "ctrl_d".into(),
                label: "Ctrl-D".into(),
                detail: "Close session tab / quit if empty".into(),
            },
            ListPickerItem {
                id: "shift_tab".into(),
                label: "Shift-Tab".into(),
                detail: "Toggle plan mode".into(),
            },
            ListPickerItem {
                id: "arrows".into(),
                label: "↑ ↓".into(),
                detail: "Input history / menus".into(),
            },
            ListPickerItem {
                id: "scroll".into(),
                label: "PgUp / PgDn / wheel".into(),
                detail: "Scroll transcript".into(),
            },
            ListPickerItem {
                id: "select".into(),
                label: "Drag select".into(),
                detail: format!("Select text; {copy} copies"),
            },
            ListPickerItem {
                id: "esc".into(),
                label: "Esc".into(),
                detail: "Close / interrupt / Esc Esc edit history".into(),
            },
            ListPickerItem {
                id: "shell".into(),
                label: "!".into(),
                detail: "Local shell (no agent)".into(),
            },
            ListPickerItem {
                id: "at".into(),
                label: "@".into(),
                detail: "File path picker".into(),
            },
            ListPickerItem {
                id: "search".into(),
                label: "Ctrl-F / Ctrl-S".into(),
                detail: "Search transcript".into(),
            },
            ListPickerItem {
                id: "btw".into(),
                label: "Ctrl-G".into(),
                detail: "Toggle the full-screen BTW workspace".into(),
            },
            ListPickerItem {
                id: "history".into(),
                label: "Ctrl-O / Ctrl-T / Ctrl-P/N".into(),
                detail: "Recent tool output · todos · input history".into(),
            },
        ];
        self.replace_list_picker(ListPickerState {
            kind: ListPickerKind::Browse,
            title: " Keyboard shortcuts ".into(),
            items,
            selected: 0,

            filter: String::new(),
            all_items: Vec::new(),
        });
    }

    async fn apply_help_command(&mut self, name: &str) -> anyhow::Result<()> {
        // Prefer opening the real UI for picker-backed commands.
        match name {
            "__shortcuts__" => self.open_shortcuts_picker(),
            "model" => self.open_model_picker().await,
            "permission" => self.open_permission_picker(),
            "config" => self.open_config_picker(),
            "provider" | "providers" => self.open_provider_picker(),
            "effort" | "thinking" => self.open_effort_picker(),
            "auth" => self.open_auth_picker(),
            "info" | "status" | "version" => self.open_status_picker(),
            "usage" => self.open_usage_picker(),
            "doctor" => {
                self.open_doctor_picker().await?;
            }
            "prompts" | "prompt" => self.open_prompts_picker(),
            "experimental-flags" | "flags" => self.open_flags_picker(),
            "sessions" | "resume" => self.open_session_picker().await?,
            "tasks" | "task" | "ps" => self.open_tasks_panel().await?,
            "cron" => self.open_cron_picker().await?,
            "agents" | "agent" => self.open_agents_panel(),
            "mcp" => self.open_mcp_manager().await?,
            "skills" => self.open_skill_manager().await?,
            "swarm" => self.open_swarm_picker(),
            "plugins" | "plugin" => self.open_plugins_picker().await?,
            "reload" => self.reload_config_from_disk().await,
            other => {
                let hint = find_slash_command(other)
                    .and_then(|c| c.argument_hint)
                    .unwrap_or("");
                if hint.is_empty() {
                    self.state.input.set_text(format!("/{other}"));
                } else {
                    self.state.input.set_text(format!("/{other} "));
                }
                self.state.refresh_slash_menu();
            }
        }
        Ok(())
    }

    fn open_prompts_picker(&mut self) {
        let items = vec![
            ListPickerItem {
                id: "init".into(),
                label: "/init".into(),
                detail: "Generate / update AGENTS.md".into(),
            },
            ListPickerItem {
                id: "compact".into(),
                label: "/compact".into(),
                detail: "Compress conversation context".into(),
            },
            ListPickerItem {
                id: "goal".into(),
                label: "/goal".into(),
                detail: "Start an autonomous goal".into(),
            },
            ListPickerItem {
                id: "web".into(),
                label: "/web".into(),
                detail: "Queue a web search prompt".into(),
            },
        ];
        self.replace_list_picker(ListPickerState {
            kind: ListPickerKind::Prompts,
            title: " Prompt templates ".into(),
            items,
            selected: 0,

            filter: String::new(),
            all_items: Vec::new(),
        });
    }

    fn apply_prompt_template(&mut self, id: &str) {
        match id {
            "init" => {
                self.state.pending_prompt = Some(
                    "Analyze this codebase and create or update AGENTS.md with project conventions, build/test commands, and important paths.".into(),
                );
            }
            "compact" => {
                self.state.input.set_text("/compact ".into());
            }
            "goal" => {
                self.state.input.set_text("/goal ".into());
            }
            "web" => {
                self.state.input.set_text("/web ".into());
            }
            _ => {}
        }
    }

    fn open_flags_picker(&mut self) {
        let auto_compact = self
            .config
            .loop_control
            .as_ref()
            .map(|l| format!("{:?}", l.auto_compact))
            .unwrap_or_else(|| "-".into());
        let items = vec![
            ListPickerItem {
                id: "git_worktree".into(),
                label: "KKAGENT_GIT_WORKTREE".into(),
                detail: std::env::var("KKAGENT_GIT_WORKTREE").unwrap_or_else(|_| "0".into()),
            },
            ListPickerItem {
                id: "telemetry_cloud".into(),
                label: "KKAGENT_TELEMETRY_CLOUD".into(),
                detail: std::env::var("KKAGENT_TELEMETRY_CLOUD").unwrap_or_else(|_| "0".into()),
            },
            ListPickerItem {
                id: "auto_compact".into(),
                label: "auto_compact".into(),
                detail: auto_compact,
            },
        ];
        self.replace_list_picker(ListPickerState {
            kind: ListPickerKind::Browse,
            title: " Experimental flags ".into(),
            items,
            selected: 0,

            filter: String::new(),
            all_items: Vec::new(),
        });
    }

    async fn open_plugins_picker(&mut self) -> anyhow::Result<()> {
        let items = vec![
            ListPickerItem {
                id: "installed".into(),
                label: "Installed plugins".into(),
                detail: "view, update, enable, disable, or remove".into(),
            },
            ListPickerItem {
                id: "marketplaces".into(),
                label: "Plugin marketplaces".into(),
                detail: "browse marketplaces and plugin details".into(),
            },
            ListPickerItem {
                id: "add_marketplace".into(),
                label: "Add marketplace".into(),
                detail: "register a catalog URL or local JSON path".into(),
            },
            ListPickerItem {
                id: "install_source".into(),
                label: "Install from source".into(),
                detail: "local directory, ZIP URL, or GitHub repository".into(),
            },
            ListPickerItem {
                id: "reload".into(),
                label: "Reload plugins".into(),
                detail: "rediscover plugins and restart plugin MCP servers".into(),
            },
        ];
        self.replace_list_picker(ListPickerState {
            kind: ListPickerKind::PluginHome,
            title: " Plugins · Enter select · Esc close ".into(),
            items,
            selected: 0,

            filter: String::new(),
            all_items: Vec::new(),
        });
        Ok(())
    }

    async fn open_installed_plugins_picker(&mut self) -> anyhow::Result<()> {
        let result = self.client.rpc_call("plugins.list", None).await?;
        let mut items = Vec::new();
        for plugin in result
            .get("plugins")
            .and_then(|value| value.as_array())
            .into_iter()
            .flatten()
        {
            let id = plugin
                .get("name")
                .and_then(|value| value.as_str())
                .unwrap_or("plugin");
            let display_name = plugin
                .get("display_name")
                .and_then(|value| value.as_str())
                .unwrap_or(id);
            let version = plugin
                .get("version")
                .and_then(|value| value.as_str())
                .unwrap_or("?");
            let enabled = plugin
                .get("enabled")
                .and_then(|value| value.as_bool())
                .unwrap_or(true);
            let managed = plugin
                .get("managed")
                .and_then(|value| value.as_bool())
                .unwrap_or(false);
            items.push(ListPickerItem {
                id: id.into(),
                label: display_name.into(),
                detail: format!(
                    "v{version} · {}{}",
                    if enabled { "enabled" } else { "disabled" },
                    if managed { " · managed" } else { "" }
                ),
            });
        }
        self.replace_list_picker(ListPickerState {
            kind: ListPickerKind::PluginInstalled,
            title: " Installed plugins · Enter details · Esc back ".into(),
            all_items: items.clone(),
            items,
            selected: 0,
            filter: String::new(),
        });
        Ok(())
    }

    async fn open_installed_plugin_detail(&mut self, id: &str) -> anyhow::Result<()> {
        let plugin = self
            .client
            .rpc_call("plugins.info", Some(serde_json::json!({"id": id})))
            .await?;
        let enabled = plugin
            .get("enabled")
            .and_then(|value| value.as_bool())
            .unwrap_or(true);
        let managed = plugin
            .get("managed")
            .and_then(|value| value.as_bool())
            .unwrap_or(false);
        let mut items = vec![ListPickerItem {
            id: if enabled { "disable" } else { "enable" }.into(),
            label: if enabled { "Disable" } else { "Enable" }.into(),
            detail: "apply to this plugin and its MCP servers".into(),
        }];
        if managed {
            items.push(ListPickerItem {
                id: "update".into(),
                label: "Update".into(),
                detail: "reinstall from the recorded source".into(),
            });
            items.push(ListPickerItem {
                id: "remove".into(),
                label: "Remove".into(),
                detail: "remove it from the managed plugin set".into(),
            });
        }
        for (label, value) in [
            ("Version", plugin.get("version").and_then(|v| v.as_str())),
            (
                "Description",
                plugin.get("description").and_then(|v| v.as_str()),
            ),
            ("Path", plugin.get("path").and_then(|v| v.as_str())),
        ] {
            if let Some(value) = value.filter(|value| !value.is_empty()) {
                items.push(ListPickerItem {
                    id: "__info__".into(),
                    label: label.into(),
                    detail: value.into(),
                });
            }
        }
        let mcp = plugin
            .get("mcp_servers")
            .and_then(|value| value.as_array())
            .map(|servers| {
                servers
                    .iter()
                    .filter_map(|value| value.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default();
        if !mcp.is_empty() {
            items.push(ListPickerItem {
                id: "__info__".into(),
                label: "MCP servers".into(),
                detail: mcp,
            });
        }
        let overrides = plugin
            .get("tool_overrides")
            .and_then(|value| value.as_array())
            .map(|names| {
                names
                    .iter()
                    .filter_map(|value| value.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default();
        if !overrides.is_empty() {
            items.push(ListPickerItem {
                id: "__info__".into(),
                label: "Tool overrides".into(),
                detail: overrides,
            });
        }
        if plugin
            .get("replaces_system_prompt")
            .and_then(|value| value.as_bool())
            .unwrap_or(false)
        {
            items.push(ListPickerItem {
                id: "__info__".into(),
                label: "System prompt".into(),
                detail: "replaces the built-in base persona".into(),
            });
        }
        self.replace_list_picker(ListPickerState {
            kind: ListPickerKind::PluginInstalledDetail,
            title: format!(" {id} · plugin details · Esc back "),
            all_items: items.clone(),
            items,
            selected: 0,
            filter: String::new(),
        });
        Ok(())
    }

    async fn open_plugin_marketplaces_picker(&mut self) -> anyhow::Result<()> {
        let result = self
            .client
            .rpc_call("plugins.marketplaces.list", None)
            .await?;
        let mut items = Vec::new();
        for marketplace in result
            .get("marketplaces")
            .and_then(|value| value.as_array())
            .into_iter()
            .flatten()
        {
            let source = marketplace
                .get("source")
                .and_then(|value| value.as_str())
                .unwrap_or_default();
            let descriptor = serde_json::json!({
                "id": marketplace.get("id").and_then(|value| value.as_str()),
                "source": source,
                "removable": marketplace.get("removable").and_then(|value| value.as_bool()).unwrap_or(false),
            });
            items.push(ListPickerItem {
                id: descriptor.to_string(),
                label: marketplace
                    .get("name")
                    .and_then(|value| value.as_str())
                    .unwrap_or("Marketplace")
                    .into(),
                detail: source.into(),
            });
        }
        items.push(ListPickerItem {
            id: "__add__".into(),
            label: "+ Add marketplace".into(),
            detail: "catalog URL or local marketplace.json".into(),
        });
        self.replace_list_picker(ListPickerState {
            kind: ListPickerKind::PluginMarketplaces,
            title: " Plugin marketplaces · Enter browse · Esc back ".into(),
            all_items: items.clone(),
            items,
            selected: 0,
            filter: String::new(),
        });
        Ok(())
    }

    async fn open_marketplace_entries_picker(&mut self, source: &str) -> anyhow::Result<()> {
        let result = self
            .client
            .rpc_call(
                "plugins.marketplace",
                Some(serde_json::json!({"source": source})),
            )
            .await?;
        let items = result
            .get("plugins")
            .and_then(|value| value.as_array())
            .into_iter()
            .flatten()
            .map(|plugin| {
                let id = plugin
                    .get("id")
                    .and_then(|value| value.as_str())
                    .unwrap_or("plugin");
                let name = plugin
                    .get("displayName")
                    .and_then(|value| value.as_str())
                    .unwrap_or(id);
                let version = plugin
                    .get("version")
                    .and_then(|value| value.as_str())
                    .map(|version| format!("v{version}"))
                    .unwrap_or_default();
                let status = if plugin
                    .get("updateAvailable")
                    .and_then(|value| value.as_bool())
                    .unwrap_or(false)
                {
                    "update available"
                } else if plugin
                    .get("installed")
                    .and_then(|value| value.as_bool())
                    .unwrap_or(false)
                {
                    "installed"
                } else {
                    "available"
                };
                ListPickerItem {
                    id: id.into(),
                    label: name.into(),
                    detail: match plugin.get("kind").and_then(|value| value.as_str()) {
                        Some("skill") => format!("{version} · skill · {status}"),
                        _ => format!("{version} · {status}"),
                    },
                }
            })
            .collect::<Vec<_>>();
        self.replace_list_picker(ListPickerState {
            kind: ListPickerKind::PluginMarketplaceEntries,
            title: " Marketplace plugins & skills · Enter details · Esc back ".into(),
            all_items: items.clone(),
            items,
            selected: 0,
            filter: String::new(),
        });
        Ok(())
    }

    async fn marketplace_plugin(&self, id: &str) -> anyhow::Result<serde_json::Value> {
        let source = self
            .state
            .plugin_marketplace_source
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("no marketplace is selected"))?;
        let result = self
            .client
            .rpc_call(
                "plugins.marketplace",
                Some(serde_json::json!({"source": source})),
            )
            .await?;
        result
            .get("plugins")
            .and_then(|value| value.as_array())
            .and_then(|plugins| {
                plugins
                    .iter()
                    .find(|plugin| plugin.get("id").and_then(|value| value.as_str()) == Some(id))
            })
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("plugin {id} is no longer in the marketplace"))
    }

    async fn open_marketplace_plugin_detail(&mut self, id: &str) -> anyhow::Result<()> {
        let plugin = self.marketplace_plugin(id).await?;
        let installed = plugin
            .get("installed")
            .and_then(|value| value.as_bool())
            .unwrap_or(false);
        let update = plugin
            .get("updateAvailable")
            .and_then(|value| value.as_bool())
            .unwrap_or(false);
        let is_skill = plugin.get("kind").and_then(|value| value.as_str()) == Some("skill");
        let noun = if is_skill { "skill" } else { "plugin" };
        let mut items = vec![ListPickerItem {
            id: if update { "update" } else { "install" }.into(),
            label: if update {
                format!("Update {noun}")
            } else if installed {
                format!("Reinstall {noun}")
            } else {
                format!("Install {noun}")
            },
            detail: plugin
                .get("version")
                .and_then(|value| value.as_str())
                .map(|version| format!("marketplace version {version}"))
                .unwrap_or_default(),
        }];
        for (label, key) in [
            ("Description", "description"),
            ("Homepage", "homepage"),
            ("Keywords", "keywords"),
            ("Source", "source"),
        ] {
            let value = plugin.get(key).map(|value| {
                value
                    .as_str()
                    .map(str::to_string)
                    .unwrap_or_else(|| value.to_string())
            });
            if let Some(value) = value.filter(|value| !value.is_empty() && value != "[]") {
                items.push(ListPickerItem {
                    id: "__info__".into(),
                    label: label.into(),
                    detail: value,
                });
            }
        }
        self.replace_list_picker(ListPickerState {
            kind: ListPickerKind::PluginMarketplaceDetail,
            title: format!(" {id} · marketplace details · Esc back "),
            all_items: items.clone(),
            items,
            selected: 0,
            filter: String::new(),
        });
        Ok(())
    }

    fn open_plugin_prompt(&mut self, kind: PluginPromptKind) {
        self.state.plugin_prompt = Some(PluginPromptState {
            kind,
            value: String::new(),
        });
    }

    async fn submit_plugin_prompt(&mut self) -> anyhow::Result<()> {
        let Some(prompt) = self.state.plugin_prompt.take() else {
            return Ok(());
        };
        let value = prompt.value.trim();
        if value.is_empty() {
            self.state.plugin_prompt = Some(prompt);
            return Ok(());
        }
        let (method, action) = match prompt.kind {
            PluginPromptKind::AddMarketplace => ("plugins.marketplaces.add", "add"),
            PluginPromptKind::InstallSource => ("plugins.install", "install"),
        };
        // Installs and marketplace fetches can download for a while — dispatch
        // to the background so a `⏳ …` system message shows in the transcript
        // instead of freezing the UI. The manager reopens (or the prompt is
        // restored with its typed value) when the outcome lands.
        self.begin_plugin_job(crate::async_jobs::PluginJob {
            method: method.into(),
            params: Some(serde_json::json!({"source": value})),
            id: value.to_string(),
            action: action.into(),
            origin: crate::async_jobs::PluginOrigin::Prompt {
                kind: prompt.kind,
                value: prompt.value,
            },
        });
        Ok(())
    }

    async fn reload_plugins_from_picker(&mut self) {
        match self.client.rpc_call("plugins.reload", None).await {
            Ok(result) => self.system_message(format!(
                "Plugins reloaded: {} plugin(s), {} MCP server(s), {} tool(s)",
                result
                    .get("plugins")
                    .and_then(|value| value.as_u64())
                    .unwrap_or(0),
                result
                    .get("mcp_servers")
                    .and_then(|value| value.as_u64())
                    .unwrap_or(0),
                result
                    .get("tools")
                    .and_then(|value| value.as_u64())
                    .unwrap_or(0),
            )),
            Err(error) => self.system_message(format!("Plugin reload failed: {error}")),
        }
    }

    async fn apply_installed_plugin_action(
        &mut self,
        picker: ListPickerState,
        action: &str,
    ) -> anyhow::Result<()> {
        if action == "__info__" {
            self.state.list_picker = Some(picker);
            return Ok(());
        }
        let Some(id) = self.state.plugin_selected_id.clone() else {
            self.state.list_picker = Some(picker);
            return Ok(());
        };
        if action == "remove" {
            self.state.list_picker_stack.push(picker);
            let items = vec![
                ListPickerItem {
                    id: "cancel".into(),
                    label: "Cancel".into(),
                    detail: "keep the plugin installed".into(),
                },
                ListPickerItem {
                    id: "remove_plugin".into(),
                    label: "Remove plugin".into(),
                    detail: format!("remove {id} from the managed plugin set"),
                },
            ];
            self.replace_list_picker(ListPickerState {
                kind: ListPickerKind::PluginConfirm,
                title: format!(" Remove {id}? "),
                all_items: items.clone(),
                items,
                selected: 0,
                filter: String::new(),
            });
            return Ok(());
        }
        let method = match action {
            "enable" => "plugins.enable",
            "disable" => "plugins.disable",
            "update" => "plugins.update",
            _ => {
                self.state.list_picker = Some(picker);
                return Ok(());
            }
        };
        // Updates download from the marketplace and can take a while — run in
        // the background with a busy notice; the detail view reopens when the
        // outcome arrives. The picker is intentionally not restored meanwhile,
        // so the overlay closes while the status bar shows the busy notice.
        if action == "update" {
            self.begin_plugin_job(crate::async_jobs::PluginJob {
                method: method.into(),
                params: Some(serde_json::json!({"id": id})),
                id,
                action: action.into(),
                origin: crate::async_jobs::PluginOrigin::InstalledDetail,
            });
            return Ok(());
        }
        match self
            .client
            .rpc_call(method, Some(serde_json::json!({"id": id})))
            .await
        {
            Ok(_) => {
                self.system_message(format!("Plugin {action} succeeded: {id}"));
                if let Err(error) = self.open_installed_plugin_detail(&id).await {
                    self.state.list_picker = Some(picker);
                    self.system_message(format!("Failed to refresh plugin details: {error}"));
                }
            }
            Err(error) => {
                self.state.list_picker = Some(picker);
                self.system_message(format!("Plugin {action} failed: {error}"));
            }
        }
        Ok(())
    }

    async fn apply_marketplace_plugin_action(
        &mut self,
        picker: ListPickerState,
        action: &str,
    ) -> anyhow::Result<()> {
        if action == "__info__" {
            self.state.list_picker = Some(picker);
            return Ok(());
        }
        let Some(id) = self.state.plugin_selected_id.clone() else {
            self.state.list_picker = Some(picker);
            return Ok(());
        };
        let Some(source) = self.state.plugin_marketplace_source.clone() else {
            self.state.list_picker = Some(picker);
            return Ok(());
        };
        if !matches!(action, "install" | "update") {
            self.state.list_picker = Some(picker);
            return Ok(());
        }
        let params = serde_json::json!({"source": id, "marketplace": source});
        // Install/update download from the marketplace and can take a while —
        // run in the background with a `⏳ …` transcript message; the detail
        // view reopens when the outcome arrives. The overlay closes meanwhile
        // on purpose.
        self.begin_plugin_job(crate::async_jobs::PluginJob {
            method: "plugins.install".into(),
            params: Some(params),
            id,
            action: action.into(),
            origin: crate::async_jobs::PluginOrigin::MarketplaceDetail,
        });
        Ok(())
    }

    /// Handle the outcome of a background plugin action: replace its `⏳ …`
    /// loading message in the transcript with the outcome and run the
    /// origin-specific follow-up (reopen the plugin manager / detail).
    async fn apply_plugin_action_result(
        &mut self,
        job: crate::async_jobs::PluginJob,
        result: Result<serde_json::Value, String>,
    ) {
        let loading = format!(
            "{}{} …",
            Self::PLUGIN_JOB_LOADING_PREFIX,
            job.notice_label()
        );
        let crate::async_jobs::PluginJob {
            id, action, origin, ..
        } = job;
        match result {
            Ok(result) => {
                let resolved = result
                    .get("plugin")
                    .and_then(|plugin| plugin.get("id"))
                    .or_else(|| result.get("id"))
                    .and_then(|value| value.as_str())
                    .unwrap_or(id.as_str())
                    .to_string();
                let outcome_text = match &origin {
                    crate::async_jobs::PluginOrigin::Prompt { kind, .. } => match kind {
                        PluginPromptKind::AddMarketplace => {
                            format!("Plugin marketplace added: {id}")
                        }
                        PluginPromptKind::InstallSource => {
                            format!("Plugin installed from {id}")
                        }
                    },
                    _ => format!("Plugin {action} succeeded: {resolved}"),
                };
                self.finish_plugin_message(&loading, outcome_text);
                match origin {
                    crate::async_jobs::PluginOrigin::Slash => {}
                    crate::async_jobs::PluginOrigin::Prompt { kind, .. } => {
                        self.begin_root_picker();
                        if let Err(error) = self.open_plugins_picker().await {
                            self.system_message(format!(
                                "Failed to refresh plugin manager: {error}"
                            ));
                            return;
                        }
                        let root = self.state.list_picker.take().expect("plugin root picker");
                        self.state.list_picker_stack.push(root);
                        let open_result = match kind {
                            PluginPromptKind::AddMarketplace => {
                                self.open_plugin_marketplaces_picker().await
                            }
                            PluginPromptKind::InstallSource => {
                                self.open_installed_plugins_picker().await
                            }
                        };
                        if let Err(error) = open_result {
                            self.pop_list_picker_level();
                            self.system_message(format!(
                                "Failed to refresh plugin manager: {error}"
                            ));
                        }
                    }
                    crate::async_jobs::PluginOrigin::MarketplaceDetail => {
                        if let Err(error) = self.open_marketplace_plugin_detail(&id).await {
                            self.pop_list_picker_level();
                            self.system_message(format!(
                                "Failed to refresh marketplace plugin: {error}"
                            ));
                        }
                    }
                    crate::async_jobs::PluginOrigin::InstalledDetail => {
                        if let Err(error) = self.open_installed_plugin_detail(&id).await {
                            self.pop_list_picker_level();
                            self.system_message(format!(
                                "Failed to refresh plugin details: {error}"
                            ));
                        }
                    }
                    crate::async_jobs::PluginOrigin::RemoveConfirm => {
                        self.state.plugin_selected_id = None;
                        self.begin_root_picker();
                        if let Err(error) = self.open_plugins_picker().await {
                            self.system_message(format!(
                                "Failed to refresh installed plugins: {error}"
                            ));
                            return;
                        }
                        let root = self.state.list_picker.take().expect("plugin root picker");
                        self.state.list_picker_stack.push(root);
                        if let Err(error) = self.open_installed_plugins_picker().await {
                            self.pop_list_picker_level();
                            self.system_message(format!(
                                "Failed to refresh installed plugins: {error}"
                            ));
                        }
                    }
                }
            }
            Err(error) => {
                let outcome_text = match &origin {
                    crate::async_jobs::PluginOrigin::Prompt { .. } => {
                        format!("Plugin operation failed: {error}")
                    }
                    _ => format!("Plugin {action} failed: {error}"),
                };
                self.finish_plugin_message(&loading, outcome_text);
                if let crate::async_jobs::PluginOrigin::Prompt { kind, value } = origin {
                    // Restore the prompt with its typed value so the user can fix
                    // the input instead of retyping it.
                    self.state.plugin_prompt = Some(PluginPromptState { kind, value });
                }
            }
        }
    }

    async fn apply_plugin_confirmation(
        &mut self,
        picker: ListPickerState,
        action: &str,
    ) -> anyhow::Result<()> {
        if action == "cancel" {
            self.pop_list_picker_level();
            return Ok(());
        }
        let Some(id) = self.state.plugin_selected_id.clone() else {
            self.state.list_picker = Some(picker);
            return Ok(());
        };
        if action != "remove_plugin" {
            self.state.list_picker = Some(picker);
            return Ok(());
        }
        // Removal can touch the filesystem; run in the background with a `⏳ …`
        // transcript message. The installed list reopens when the outcome
        // arrives.
        self.begin_plugin_job(crate::async_jobs::PluginJob {
            method: "plugins.remove".into(),
            params: Some(serde_json::json!({"id": id})),
            id,
            action: "remove".into(),
            origin: crate::async_jobs::PluginOrigin::RemoveConfirm,
        });
        Ok(())
    }

    fn open_swarm_picker(&mut self) {
        let items = vec![
            ListPickerItem {
                id: "enter".into(),
                label: "Enter swarm".into(),
                detail: "enable multi-agent mode".into(),
            },
            ListPickerItem {
                id: "exit".into(),
                label: "Exit swarm".into(),
                detail: "return to single-agent".into(),
            },
            ListPickerItem {
                id: "tasks".into(),
                label: "Background tasks".into(),
                detail: "view background tasks".into(),
            },
        ];
        self.replace_list_picker(ListPickerState {
            kind: ListPickerKind::Swarm,
            title: " Swarm ".into(),
            items,
            selected: 0,

            filter: String::new(),
            all_items: Vec::new(),
        });
    }

    async fn apply_swarm_action(&mut self, action: &str) -> anyhow::Result<()> {
        match action {
            "enter" => {
                let mut params = serde_json::json!({ "trigger": "slash" });
                if let Some(sid) = &self.state.session_id {
                    params["session_id"] = serde_json::json!(sid);
                }
                match self.client.rpc_call("swarm.enter", Some(params)).await {
                    Ok(_) => self.system_message("Swarm mode ON".into()),
                    Err(e) => self.system_message(format!("swarm enter failed: {e}")),
                }
            }
            "exit" => {
                let params = self
                    .state
                    .session_id
                    .as_ref()
                    .map(|sid| serde_json::json!({ "session_id": sid }));
                match self.client.rpc_call("swarm.exit", params).await {
                    Ok(_) => self.system_message("Swarm mode OFF".into()),
                    Err(e) => self.system_message(format!("swarm exit failed: {e}")),
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// `/reload`: reload the server's config from disk and adopt the snapshot
    /// it returns.
    ///
    /// The TUI never reads `config.toml` itself: the server does more than parse
    /// it (OAuth hydrate, sandbox policy, workspace trust, skill/MCP disabled
    /// lists, per-session effort broadcast), and `load_config` can rewrite the
    /// file when a schema migration applies. The snapshot comes back with
    /// secrets redacted, so the TUI can render pickers/footers but never holds
    /// an API key.
    async fn reload_config_from_disk(&mut self) {
        match self.client.reload_config().await {
            Ok(result) => {
                if let Some(snapshot) = result.get("config") {
                    if !self.adopt_config_snapshot(snapshot) {
                        self.system_message(
                            "Config reloaded on the server, but its snapshot could not be parsed."
                                .into(),
                        );
                        return;
                    }
                }
                let models = result
                    .get("models")
                    .and_then(|value| value.as_u64())
                    .unwrap_or(0);
                self.system_message(format!(
                    "Config reloaded from disk ({models} model(s)). MCP/hooks may still need a restart."
                ));
            }
            Err(error) => {
                // A failed reload leaves the running config alone on both sides.
                self.system_message(format!("Reload failed: {error}"));
            }
        }
        // A reload can lower `[sandbox] mode`; re-read the server's effective
        // policy so the footer badge does not keep advertising the old one.
        // Done before the remote overlay below, which is authoritative when a
        // remote workspace is in play.
        if !self.remote_connection {
            if let Ok(status) = self.client.rpc_call("runtime.status", None).await {
                self.apply_runtime_status(&status);
            }
        }
        // In remote mode, re-overlay with remote models/providers so /reload
        // does not replace the remote model list with the local one.
        if self.remote_connection {
            self.sync_remote_config().await;
        }
    }

    /// Adopt a server-provided config snapshot (`config.reload`,
    /// `remote.config`): models, providers, default model, plus the disabled
    /// skill/MCP lists that only the server persists. Returns false when the
    /// payload does not deserialize.
    fn adopt_config_snapshot(&mut self, snapshot: &serde_json::Value) -> bool {
        let Some(obj) = snapshot.as_object() else {
            return false;
        };
        let Some(models) = obj.get("models").cloned() else {
            return false;
        };
        let Ok(models) = serde_json::from_value(models) else {
            return false;
        };
        self.config.models = models;
        if let Some(providers) = obj.get("providers") {
            if let Ok(providers) = serde_json::from_value(providers.clone()) {
                self.config.providers = providers;
            }
        }
        if let Some(default_model) = obj.get("default_model") {
            if let Ok(default_model) = serde_json::from_value(default_model.clone()) {
                self.config.default_model = default_model;
            }
        }
        // `disabled_skills` / `disabled_mcp_servers` stay server-owned: both
        // `/skills` and `/mcp` now read `enabled` from `skills.list` /
        // `mcp.list`, so the TUI keeps no copy of them.
        // `remote.config` returns the *remote* server's `runtime.status` config
        // block; its effective sandbox mode belongs in the footer badge.
        if let Some(mode) = obj
            .get("sandbox_mode")
            .and_then(|mode| mode.as_str())
            .map(str::trim)
            .filter(|mode| !mode.is_empty())
        {
            self.state.sandbox_mode = Some(mode.to_string());
        }
        tracing::debug!(
            models = self.config.models.len(),
            "Config snapshot adopted from server"
        );
        true
    }

    /// Fetch models/providers/default_model from the remote server and overlay
    /// them onto the local TUI config.
    async fn sync_remote_config(&mut self) {
        match self.client.rpc_call("remote.config", None).await {
            Ok(rc) => {
                self.adopt_config_snapshot(&rc);
            }
            Err(error) => {
                tracing::warn!("Failed to fetch remote config: {error}");
            }
        }
    }

    async fn open_session_picker(&mut self) -> anyhow::Result<()> {
        // Open a placeholder immediately; list fills when the background job returns.
        let opening = !self
            .state
            .list_picker
            .as_ref()
            .is_some_and(|p| p.kind == ListPickerKind::Session);
        if opening {
            self.state.session_picker_all_workspaces = false;
            self.state.session_picker_entries.clear();
            self.replace_list_picker(ListPickerState {
                kind: ListPickerKind::Session,
                title: " Sessions · current workspace · Tab show all · ↑↓ Enter · Ctrl-D delete "
                    .into(),
                items: Vec::new(),
                selected: 0,

                filter: String::new(),
                all_items: Vec::new(),
            });
        }
        self.state.session_delete_confirm = None;
        // Dedicated channel: a concurrent footer strip refresh on
        // `SessionsList` must not land here (its limit-80 response is not
        // workspace-scoped the way the picker list needs and used to clobber
        // the freshly loaded entries mid-browse).
        self.jobs.spawn_rpc(
            self.client.requester(),
            crate::async_jobs::JobChannel::SessionsPicker,
            "sessions.list",
            Some(serde_json::json!({"limit": 1000})),
            Some("Loading sessions".into()),
            true,
        );
        Ok(())
    }

    fn apply_session_picker_list(&mut self, data: serde_json::Value) {
        let cwd = self.state.working_dir.clone();
        let cwd_key = normalized_workspace_key(&cwd);
        let mut entries = Vec::new();
        let current = self.state.session_id.clone();
        if let Some(sessions) = data.get("sessions").and_then(|v| v.as_array()) {
            for s in sessions {
                let id = s
                    .get("session_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                if id.is_empty() {
                    continue;
                }
                let work = s.get("working_dir").and_then(|v| v.as_str()).unwrap_or("");
                let same_workspace = !work.is_empty()
                    && (normalized_workspace_key(std::path::Path::new(work)) == cwd_key
                        || work == ".");
                let empty = s.get("empty").and_then(|v| v.as_bool()).unwrap_or_else(|| {
                    s.get("message_count").and_then(|v| v.as_u64()).unwrap_or(0) == 0
                        && s.get("last_prompt")
                            .and_then(|v| v.as_str())
                            .map(|p| {
                                p.trim().is_empty()
                                    || kkagent_protocol::is_harness_only_user_text(p)
                            })
                            .unwrap_or(true)
                });
                if empty && current.as_deref() != Some(id.as_str()) {
                    continue;
                }
                let title = crate::chrome::session_display_title(
                    s.get("title").and_then(|v| v.as_str()),
                    s.get("is_custom_title")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false),
                    s.get("first_prompt").and_then(|v| v.as_str()),
                    &id,
                );
                let short = &id[..8.min(id.len())];
                let fork = s
                    .get("forked_from")
                    .and_then(|v| v.as_str())
                    .map(|p| format!("fork←{}", &p[..8.min(p.len())]))
                    .unwrap_or_else(|| "session".into());
                let mark = if current.as_deref() == Some(id.as_str()) {
                    "·current"
                } else {
                    ""
                };
                let times = {
                    let created = crate::chrome::parse_session_epoch_millis(s.get("created_at"));
                    let updated = crate::chrome::parse_session_epoch_millis(s.get("updated_at"));
                    let now_ms = chrono::Utc::now().timestamp_millis();
                    crate::chrome::session_time_note(created, updated, now_ms)
                };
                let detail = if times.is_empty() {
                    format!("{fork}{mark}")
                } else {
                    format!("{fork}{mark} · {times}")
                };
                entries.push(SessionPickerEntry {
                    item: ListPickerItem {
                        id: id.clone(),
                        label: format!("{short} — {title}"),
                        detail,
                    },
                    workspace: work.to_string(),
                    same_workspace,
                });
            }
        }
        if entries.is_empty() {
            self.state.list_picker = None;
            self.state.session_picker_preview = None;
            self.state.session_picker_entries.clear();
            self.system_message("No sessions found.".into());
            return;
        }
        // Preserve the currently *highlighted* session across background
        // `sessions.list` refreshes. The running session (`current`) is only a
        // fallback — otherwise navigating the picker gets yanked back to the
        // running session's position every time a refresh lands.
        let prior_selected_id = self
            .state
            .list_picker
            .as_ref()
            .filter(|p| p.kind == ListPickerKind::Session)
            .and_then(|p| p.items.get(p.selected).map(|i| i.id.clone()));
        let prior_filter = self
            .state
            .list_picker
            .as_ref()
            .filter(|p| p.kind == ListPickerKind::Session)
            .map(|p| p.filter.clone())
            .unwrap_or_default();
        self.state.session_picker_entries = entries;
        self.replace_list_picker(ListPickerState {
            kind: ListPickerKind::Session,
            title: String::new(),
            items: Vec::new(),
            selected: 0,
            filter: prior_filter,
            all_items: Vec::new(),
        });
        self.apply_session_picker_filter();
        if let Some(picker) = self.state.list_picker.as_mut() {
            picker.selected = prior_selected_id
                .as_deref()
                .and_then(|id| picker.items.iter().position(|item| item.id == *id))
                .or_else(|| {
                    current
                        .as_ref()
                        .and_then(|id| picker.items.iter().position(|item| item.id == *id))
                })
                .unwrap_or(0);
        }
        self.state.session_delete_confirm = None;
        self.refresh_session_picker_preview();
    }

    fn apply_session_picker_filter(&mut self) {
        let all_workspaces = self.state.session_picker_all_workspaces;
        let source = self
            .state
            .session_picker_entries
            .iter()
            .filter(|entry| all_workspaces || entry.same_workspace)
            .map(|entry| {
                let mut item = entry.item.clone();
                if all_workspaces {
                    item.detail =
                        format!("{} · {}", item.detail, display_workspace(&entry.workspace));
                }
                item
            })
            .collect::<Vec<_>>();
        let Some(picker) = self.state.list_picker.as_mut() else {
            return;
        };
        if picker.kind != ListPickerKind::Session {
            return;
        }
        // Remember the highlighted item so we can keep the cursor on it after
        // the visible set changes.
        let keep_id = picker.items.get(picker.selected).map(|i| i.id.clone());
        let q = picker.filter.to_ascii_lowercase();
        picker.all_items = source;
        if q.is_empty() {
            picker.items = picker.all_items.clone();
        } else {
            picker.items = picker
                .all_items
                .iter()
                .filter(|i| {
                    i.label.to_ascii_lowercase().contains(&q)
                        || i.detail.to_ascii_lowercase().contains(&q)
                        || i.id.to_ascii_lowercase().contains(&q)
                })
                .cloned()
                .collect();
        }
        let scope = if all_workspaces {
            "all workspaces"
        } else {
            "current workspace"
        };
        let tab_action = if all_workspaces {
            "Tab current only"
        } else {
            "Tab show all"
        };
        picker.title = if picker.filter.is_empty() {
            format!(
                " Sessions · {scope} · {tab_action} · ↑↓ Enter · Ctrl-D delete · {}/{} ",
                picker.items.len(),
                picker.all_items.len()
            )
        } else {
            format!(
                " Sessions · {scope} · filter {:?} · {}/{} · {tab_action} ",
                picker.filter,
                picker.items.len(),
                picker.all_items.len()
            )
        };
        // Try to keep the cursor on the same item; fall back to clamp.
        let new_selected = keep_id
            .as_deref()
            .and_then(|id| picker.items.iter().position(|i| i.id == *id))
            .unwrap_or_else(|| {
                if picker.selected >= picker.items.len() {
                    picker.items.len().saturating_sub(1)
                } else {
                    picker.selected
                }
            });
        picker.selected = new_selected;
    }

    fn cache_active_session_state(&mut self, target: &str) -> Option<String> {
        let leaving_id = self.state.session_id.clone();

        if let Some(ref leaving) = leaving_id {
            if leaving != target {
                persist_composer_draft(leaving, &self.state.input);
                let view = crate::session_view::SessionViewState::capture(
                    &self.state.input,
                    self.state.scroll_up,
                    self.state.follow_bottom,
                    self.state.todos_expanded,
                    &self.state.search,
                    self.state.highlight_message,
                );
                self.state.session_views.insert(leaving.clone(), view);
                self.state
                    .session_runtime_states
                    .insert(leaving.clone(), SessionRuntimeState::capture(&self.state));
                if let Some(approval) = self.state.approval_pending.take() {
                    self.state
                        .parked_approvals
                        .insert(leaving.clone(), approval);
                }
                if let Some(question) = self.state.question_pending.take() {
                    self.state
                        .parked_questions
                        .insert(leaving.clone(), question);
                }
            }
        }
        leaving_id
    }

    fn disposable_current_session_id(&self, target: &str) -> Option<String> {
        let session_id = self.state.session_id.as_ref()?;
        if session_id == target
            || self.state.status.is_busy()
            || !self.state.input.is_empty()
            || !self.state.prompt_queue.is_empty()
            || self.state.approval_pending.is_some()
            || self.state.question_pending.is_some()
            || !self.state.subagents.entries.is_empty()
            || session_has_retained_io(&self.state.messages)
        {
            return None;
        }
        Some(session_id.clone())
    }

    fn take_cached_session_runtime(
        &mut self,
        query: &str,
    ) -> Option<(String, SessionRuntimeState)> {
        if let Some(cached) = self.state.session_runtime_states.remove(query) {
            return Some((query.to_string(), cached));
        }
        let matches: Vec<String> = self
            .state
            .session_runtime_states
            .keys()
            .filter(|id| *id == query || id.starts_with(query))
            .cloned()
            .collect();
        if matches.len() == 1 {
            let id = matches.into_iter().next()?;
            return self
                .state
                .session_runtime_states
                .remove(&id)
                .map(|cached| (id, cached));
        }
        None
    }

    fn clear_session_composer_draft(&mut self, session_id: &str) {
        if self.state.session_id.as_deref() == Some(session_id) {
            self.state.input.clear();
            self.state.history_index = None;
            self.state.history_draft.clear();
        }
        if let Some(view) = self.state.session_views.get_mut(session_id) {
            view.draft.clear();
            view.cursor = 0;
        }
        crate::draft_store::clear_draft(session_id);
    }

    fn restore_session_view(&mut self, session_id: &str) {
        if let Some(mut view) = self.state.session_views.remove(session_id) {
            if slash_draft_looks_consumed(&view.draft) {
                view.draft.clear();
                view.cursor = 0;
                crate::draft_store::clear_draft(session_id);
            }
            view.restore_into(
                &mut self.state.input,
                &mut self.state.scroll_up,
                &mut self.state.follow_bottom,
                &mut self.state.todos_expanded,
                &mut self.state.search,
                &mut self.state.highlight_message,
            );
        } else if let Some(draft) = crate::draft_store::load_draft(session_id) {
            if slash_draft_looks_consumed(&draft.text) {
                crate::draft_store::clear_draft(session_id);
                self.state.input.clear();
            } else {
                self.state.input.set_text(draft.text);
                self.state.input.cursor = draft.cursor.min(self.state.input.text.len());
            }
            self.state.scroll_up = 0;
            self.state.follow_bottom = true;
            self.state.todos_expanded = false;
            self.state.search = crate::search::SearchState::default();
            self.state.highlight_message = None;
        } else {
            self.state.input.clear();
            self.state.scroll_up = 0;
            self.state.follow_bottom = true;
            self.state.todos_expanded = false;
            self.state.search = crate::search::SearchState::default();
            self.state.highlight_message = None;
        }
        // Reset scroll-anchor tracking so the first render of the newly
        // activated session doesn't compute a bogus content-height delta
        // against the previous session.
        self.state.prev_content_lines = None;
    }

    fn replay_background_session_events(&mut self, session_id: &str) {
        self.state.background_session_event_bytes.remove(session_id);
        let Some(mut events) = self.state.background_session_events.remove(session_id) else {
            return;
        };
        while let Some(event) = events.pop_front() {
            let data = serde_json::to_value(event).unwrap_or_default();
            self.handle_server_event(Frame::Event {
                event: "agent".into(),
                scope: None,
                data,
            });
        }
    }

    fn queue_background_session_event(&mut self, session_id: String, event: AgentEvent) {
        const MAX_SESSIONS: usize = 16;
        const MAX_EVENTS: usize = 256;
        const MAX_BYTES: usize = 2 * 1024 * 1024;

        let event_bytes = serde_json::to_vec(&event).map_or(0, |data| data.len());
        if event_bytes > MAX_BYTES {
            return;
        }
        if !self
            .state
            .background_session_events
            .contains_key(&session_id)
            && self.state.background_session_events.len() >= MAX_SESSIONS
        {
            if let Some(evicted) = self.state.background_session_events.keys().next().cloned() {
                self.drop_background_session_events(&evicted);
            }
        }
        let queue = self
            .state
            .background_session_events
            .entry(session_id.clone())
            .or_default();
        let bytes = self
            .state
            .background_session_event_bytes
            .entry(session_id)
            .or_default();
        while queue.len() >= MAX_EVENTS || bytes.saturating_add(event_bytes) > MAX_BYTES {
            let Some(dropped) = queue.pop_front() else {
                break;
            };
            *bytes = bytes.saturating_sub(
                serde_json::to_vec(&dropped).map_or(0, |serialized| serialized.len()),
            );
        }
        queue.push_back(event);
        *bytes = bytes.saturating_add(event_bytes);
    }

    fn drop_background_session_events(&mut self, session_id: &str) {
        self.state.background_session_events.remove(session_id);
        self.state.background_session_event_bytes.remove(session_id);
    }

    fn activate_cached_session(
        &mut self,
        session_id: &str,
        cached: SessionRuntimeState,
        started_at: std::time::Instant,
    ) {
        use crate::async_jobs::JobChannel;

        let old_generation = self.jobs.current_generation(JobChannel::SessionResume);
        self.jobs
            .mark_done(JobChannel::SessionResume, old_generation);
        self.jobs.next_generation(JobChannel::SessionResume);
        self.state.resume_switch = None;
        self.state.session_id = Some(session_id.to_string());
        cached.restore(&mut self.state);
        self.state.approval_pending = self.state.parked_approvals.remove(session_id);
        self.state.question_pending = self.state.parked_questions.remove(session_id);
        if self.state.approval_pending.is_some() {
            self.state.status = SessionStatus::WaitingApproval;
        } else if self.state.question_pending.is_some() {
            self.state.status = SessionStatus::WaitingQuestion;
        }
        // Don't force the plan-document overlay when switching to a cached
        // session — show the normal transcript instead.  The plan content is
        // preserved as a MessageRole::Plan entry in `messages`, and the next
        // PlanFileUpdated event (replayed below or received live) restores the
        // focus view.  Exception: when the agent submitted a plan for review
        // and is waiting for the user to approve, the plan document must stay
        // visible.
        let needs_plan_review = self
            .state
            .approval_pending
            .as_ref()
            .is_some_and(|a| a.is_plan_review);
        if self.state.plan_mode && !needs_plan_review {
            self.state.dismiss_plan_focus();
        }
        self.state.status_bar.session_id = Some(session_id.to_string());
        // Reopening a session clears its closed-tab tombstone so the footer
        // strip (and future refreshes) may show it again.
        self.state.closed_tab_ids.remove(session_id);
        self.state.tab_strip.ensure_active(session_id, "session");
        self.state.list_picker = None;
        self.state.session_picker_preview = None;
        self.restore_session_view(session_id);
        self.replay_background_session_events(session_id);
        self.state.last_switch_metrics = Some(SessionSwitchMetrics {
            target: session_id.to_string(),
            first_feedback_ms: 0,
            visible_ms: started_at.elapsed().as_millis() as u64,
        });
        self.enqueue_workspace_sessions_refresh();
    }

    async fn resume_session(&mut self, query: &str) -> anyhow::Result<()> {
        self.resume_session_in_workspace(query, None).await
    }

    async fn resume_session_in_workspace(
        &mut self,
        query: &str,
        workspace: Option<&str>,
    ) -> anyhow::Result<()> {
        // Session switches always leave the virtual BTW workspace.  Keep this
        // guard here as well as in strip activation because resume can also be
        // reached from pickers, attention cycling, and slash commands.
        if self.state.mode == AppMode::Btw {
            self.exit_btw_view();
        }
        if self
            .state
            .pending_resume_prefill
            .as_ref()
            .is_some_and(|(target, _)| target != query)
        {
            self.state.pending_resume_prefill = None;
        }
        let started_at = std::time::Instant::now();
        let discard_leaving_id = self.disposable_current_session_id(query);
        let leaving_id = self.cache_active_session_state(query);
        if let Some((cached_id, cached)) = self.take_cached_session_runtime(query) {
            self.activate_cached_session(&cached_id, cached, started_at);
            if let Some(discard_id) = discard_leaving_id {
                if let Err(error) = self
                    .discard_session_record(&discard_id, "tui-switch-session-empty")
                    .await
                {
                    self.system_message(format!(
                        "Switched sessions, but could not discard the empty session: {error}"
                    ));
                }
            }
            return Ok(());
        }

        self.state.resume_switch = Some(ResumeSwitchCtx {
            target: query.to_string(),
            leaving_id,
            discard_leaving_id,
            started_at,
        });
        // Keep showing the current transcript until the target loads.
        self.jobs.spawn_session_resume(
            self.client.requester(),
            query.to_string(),
            workspace
                .map(str::to_owned)
                .unwrap_or_else(|| self.state.working_dir.to_string_lossy().into_owned()),
        );
        // First feedback is the non-blocking job notice (same tick).
        if let Some(ctx) = self.state.resume_switch.as_ref() {
            let _ = ctx.started_at.elapsed();
        }
        Ok(())
    }

    fn clear_failed_resume(&mut self, query: &str) {
        if self
            .state
            .resume_switch
            .as_ref()
            .is_some_and(|switch| switch.target == query)
        {
            self.state.resume_switch = None;
        }
        if self
            .state
            .pending_resume_prefill
            .as_ref()
            .is_some_and(|(target, _)| target == query)
        {
            self.state.pending_resume_prefill = None;
        }
    }

    async fn apply_session_resume_data(
        &mut self,
        query: &str,
        data: serde_json::Value,
    ) -> anyhow::Result<()> {
        let ctx = match self.state.resume_switch.as_ref() {
            Some(c) if c.target == query => self.state.resume_switch.take(),
            _ => None,
        };
        let leaving_id = ctx.as_ref().and_then(|c| c.leaving_id.clone());
        if let Some(ref switch) = ctx {
            let visible_ms = switch.started_at.elapsed().as_millis() as u64;
            // Busy notice threshold is ~150ms; treat that as first feedback ceiling.
            let first_feedback_ms = visible_ms.min(150);
            tracing::debug!(
                target = %switch.target,
                first_feedback_ms,
                visible_ms,
                "session switch metrics"
            );
            self.state.last_switch_metrics = Some(SessionSwitchMetrics {
                target: switch.target.clone(),
                first_feedback_ms,
                visible_ms,
            });
        }

        let sid = data
            .get("session_id")
            .and_then(|v| v.as_str())
            .unwrap_or(query)
            .to_string();
        if leaving_id.as_deref() != Some(sid.as_str())
            && self.state.session_id.as_deref() == leaving_id.as_deref()
        {
            if let Some(ref leaving) = leaving_id {
                let view = crate::session_view::SessionViewState::capture(
                    &self.state.input,
                    self.state.scroll_up,
                    self.state.follow_bottom,
                    self.state.todos_expanded,
                    &self.state.search,
                    self.state.highlight_message,
                );
                self.state.session_views.insert(leaving.clone(), view);
                self.state
                    .session_runtime_states
                    .insert(leaving.clone(), SessionRuntimeState::capture(&self.state));
                if let Some(approval) = self.state.approval_pending.take() {
                    self.state
                        .parked_approvals
                        .insert(leaving.clone(), approval);
                }
                if let Some(question) = self.state.question_pending.take() {
                    self.state
                        .parked_questions
                        .insert(leaving.clone(), question);
                }
            }
        }
        let refreshing_current = self.state.session_id.as_deref() == Some(sid.as_str());
        self.state.session_id = Some(sid.clone());
        // Resuming a session re-opens its tab: clear any closed-tab tombstone
        // so subsequent refreshes show the indicator again.
        self.state.closed_tab_ids.remove(&sid);
        if let Some(working_dir) = data.get("working_dir").and_then(|v| v.as_str()) {
            self.state.working_dir = std::fs::canonicalize(working_dir)
                .unwrap_or_else(|_| std::path::PathBuf::from(working_dir));
        }
        self.state.messages.clear();
        self.state.active_assistant_message = None;
        self.state.todos.clear();
        self.state.goal = None;
        self.state.subagents = crate::subagents::SubagentStore::default();
        self.state.subagents_panel = None;
        self.state.todos_expanded = false;
        self.state.thinking_text.clear();
        self.state.thinking_started_at = None;
        self.state.last_tool_name = None;
        self.state.plan_document = None;
        self.state.plan_scroll_to_top = false;
        self.state.turn_started_at = None;
        self.state.reset_context_usage_stats();
        self.state.approval_queue.clear();
        self.state.prompt_queue = crate::prompt_queue::PromptQueue::default();
        self.state.scroll_up = 0;
        self.state.follow_bottom = true;
        self.state.render_cache.invalidate_all();
        self.state.transcript_layout_cache.invalidate();
        self.state.history_loading = false;
        self.state.history_oldest_index = None;
        self.state.history_total = None;
        let turn_active = data
            .get("turn_active")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        self.state.status = data
            .get("status")
            .cloned()
            .and_then(|value| serde_json::from_value(value).ok())
            .unwrap_or(if turn_active {
                SessionStatus::Thinking
            } else {
                SessionStatus::Idle
            });
        self.state.approval_pending = self.state.parked_approvals.remove(&sid);
        if !refreshing_current || self.state.question_pending.is_none() {
            self.state.question_pending = self.state.parked_questions.remove(&sid);
        }
        if let Some(value) = data.get("pending_approval") {
            self.state.approval_pending = if value.is_null() {
                None
            } else {
                serde_json::from_value::<kkagent_protocol::ApprovalRequest>(value.clone())
                    .ok()
                    .map(|request| {
                        pending_approval_from_request(
                            &request,
                            data.get("pending_approval_resumed")
                                .and_then(|value| value.as_bool())
                                .unwrap_or(false),
                        )
                    })
            };
        }
        if let Some(value) = data.get("pending_question") {
            self.state.question_pending = if value.is_null() {
                None
            } else {
                serde_json::from_value::<kkagent_protocol::QuestionPayload>(value.clone())
                    .ok()
                    .map(|question| {
                        if let Some(pending) = self
                            .state
                            .question_pending
                            .take()
                            .filter(|pending| pending.question_id == question.question_id)
                        {
                            return pending;
                        }
                        let options: Vec<(String, String)> = question
                            .options
                            .into_iter()
                            .map(|o| (o.id, o.label))
                            .collect();
                        let toggled = vec![false; options.len()];
                        PendingQuestion {
                            question_id: question.question_id,
                            text: question.text,
                            options,
                            allow_free_text: question.allow_free_text,
                            allow_multiple: question.allow_multiple,
                            selected: 0,
                            toggled,
                            free_text: String::new(),
                            submitting: false,
                        }
                    })
            };
        }
        if self.state.approval_pending.is_some() {
            self.state.status = SessionStatus::WaitingApproval;
        } else if self.state.question_pending.is_some() {
            self.state.status = SessionStatus::WaitingQuestion;
        }

        if let Some(msgs) = data.get("messages").and_then(|v| v.as_array()) {
            let post_display = transcript_messages_to_display(msgs);

            // Restore foldable compaction history from the archived parent session.
            if let Some(archived) = data.get("archived_messages").and_then(|v| v.as_array()) {
                let parent_id = data
                    .get("parent_session_id")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());
                let pre_display = transcript_messages_to_display(archived);
                let compacted_count = pre_display.len().saturating_sub(post_display.len()) as u32;
                if compacted_count > 0 {
                    let compaction_part =
                        DisplayPart::CompactionHistory(CompactionHistorySummary {
                            compacted_count,
                            archive_session_id: parent_id,
                            expanded: false,
                            user_overridden: false,
                            messages: pre_display,
                        });
                    let compaction_msg = DisplayMessage {
                        role: MessageRole::System,
                        content: String::new(),
                        thinking: None,
                        parts: vec![compaction_part],
                        tool_calls: Vec::new(),
                        delivery: crate::prompt_queue::DeliveryState::Sent,
                        idempotency_key: None,
                        thinking_ms: None,
                        thinking_expanded: None,
                        group_overrides: Vec::new(),
                    };
                    let mut new_messages = vec![compaction_msg];
                    new_messages.extend(post_display);
                    self.state.messages = new_messages;
                } else {
                    self.state.messages = post_display;
                }
            } else {
                self.state.messages = post_display;
            }
            self.state.apply_tool_output_mode();
            self.state.active_assistant_message = None;
        }
        if let Some(live) = data.get("live_ui") {
            if let Some(thinking) = live.get("thinking_text").and_then(|v| v.as_str()) {
                self.state.thinking_text = thinking.to_string();
                self.state.thinking_started_at = None;
            }
            if let Some(assistant) = live
                .get("assistant_text")
                .and_then(|v| v.as_str())
                .filter(|text| !text.is_empty())
            {
                let mut msg = DisplayMessage {
                    role: MessageRole::Assistant,
                    content: String::new(),
                    thinking: if self.state.thinking_text.is_empty() {
                        None
                    } else {
                        Some(std::mem::take(&mut self.state.thinking_text))
                    },
                    parts: Vec::new(),
                    tool_calls: Vec::new(),
                    delivery: crate::prompt_queue::DeliveryState::Sent,
                    idempotency_key: None,
                    thinking_ms: None,
                    thinking_expanded: None,
                    group_overrides: Vec::new(),
                };
                msg.append_assistant_text(assistant);
                self.state.messages.push(msg);
                self.state.active_assistant_message =
                    Some(self.state.messages.len().saturating_sub(1));
            }
            if let Some(retry) = live.get("llm_retry") {
                let number = retry
                    .get("retry_number")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                let reason = retry
                    .get("reason")
                    .and_then(|v| v.as_str())
                    .unwrap_or("LLM request failed");
                let remaining = retry
                    .get("remaining_seconds")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                self.system_message(format!(
                    "Model retry #{number} — {remaining}s left ({reason})"
                ));
            }
        }
        if let Some(btw) = data.get("pending_btw") {
            let agent_id = btw
                .get("agent_id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let streaming = btw
                .get("streaming")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let question = btw
                .get("question")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let answer = btw
                .get("answer")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let thinking = btw
                .get("thinking")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let retry_status = btw
                .get("retry_status")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            let turns = btw
                .get("turns")
                .and_then(|v| v.as_array())
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|item| {
                            Some(crate::panes::BtwTurnView {
                                question: item.get("question")?.as_str()?.to_string(),
                                answer: item.get("answer")?.as_str()?.to_string(),
                                thinking: None,
                            })
                        })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            if streaming || !turns.is_empty() || !question.is_empty() {
                self.state.btw.open = true;
                self.state.btw.owner_session_id = Some(sid.clone());
                self.state.btw.current_session_id = Some(sid.clone());
                self.state.btw.current_agent_id = if agent_id.is_empty() {
                    None
                } else {
                    Some(agent_id)
                };
                self.state.btw.streaming = streaming;
                self.state.btw.current_question = question;
                self.state.btw.current_answer = answer;
                self.state.btw.current_thinking = thinking;
                self.state.btw.retry_status = retry_status;
                self.state.btw.turns = turns;
                self.state.btw.scroll_offset = 0;
                self.state.btw.error = None;
                // Keep the main transcript visible; Ctrl+G still toggles BTW.
                // Auto-open only when a stream is live so the answer isn't lost.
                if streaming {
                    self.state.mode = AppMode::Btw;
                }
            }
        }
        if let Some(goal) = data.get("goal") {
            self.state.goal = goal.as_object().and_then(|g| {
                let description = g.get("description")?.as_str()?.to_string();
                if description.is_empty() {
                    return None;
                }
                Some(crate::chrome::GoalIndicator {
                    status: g
                        .get("status")
                        .and_then(|s| s.as_str())
                        .unwrap_or("active")
                        .to_string(),
                    description,
                })
            });
            self.state.status_bar.goal = self.state.goal.clone();
        }
        if let Some(queue) = data.get("prompt_queue") {
            let items = queue
                .get("items")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|item| {
                            let text = item.get("text")?.as_str()?.to_string();
                            let id = item
                                .get("id")
                                .and_then(|v| v.as_str())
                                .map(str::to_string)
                                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
                            let images = item
                                .get("images")
                                .and_then(|v| v.as_array())
                                .map(|imgs| {
                                    imgs.iter()
                                        .filter_map(|img| {
                                            let media_type = img
                                                .get("media_type")
                                                .or_else(|| img.get("mime_type"))
                                                .and_then(|v| v.as_str())?
                                                .to_string();
                                            let data = img
                                                .get("data")
                                                .and_then(|v| v.as_str())?
                                                .to_string();
                                            Some((media_type, data))
                                        })
                                        .collect::<Vec<_>>()
                                })
                                .unwrap_or_default();
                            let as_steer = item
                                .get("as_steer")
                                .and_then(|v| v.as_bool())
                                .unwrap_or(false);
                            Some(crate::prompt_queue::QueuedPrompt {
                                id,
                                session_id: sid.clone(),
                                text,
                                images,
                                as_steer,
                            })
                        })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            let selected = queue.get("selected").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
            // A queue that was paused when the client detached must stay
            // paused: Esc interrupted the turn on purpose, and flushing the
            // restores the turn the user stopped.
            let held = queue.get("held").and_then(|v| v.as_bool()).unwrap_or(false);
            self.state.prompt_queue = crate::prompt_queue::PromptQueue {
                selected: if items.is_empty() {
                    0
                } else {
                    selected.min(items.len() - 1)
                },
                items: items.clone(),
                held,
                held_notified: false,
            };
            for item in &items {
                let already = self.state.messages.iter().any(|message| {
                    message.role == MessageRole::User
                        && message.delivery == crate::prompt_queue::DeliveryState::Queued
                        && message.content == item.text
                });
                if !already {
                    self.state.messages.push(DisplayMessage {
                        role: MessageRole::User,
                        content: item.text.clone(),
                        thinking: None,
                        parts: Vec::new(),
                        tool_calls: Vec::new(),
                        delivery: crate::prompt_queue::DeliveryState::Queued,
                        idempotency_key: None,
                        thinking_ms: None,
                        thinking_expanded: None,
                        group_overrides: Vec::new(),
                    });
                }
            }
            if !items.is_empty() {
                self.system_message(format!(
                    "Restored {} queued prompt(s) from before disconnect.",
                    items.len()
                ));
            }
        }
        if let Some(subagents) = data.get("pending_subagents").and_then(|v| v.as_array()) {
            for item in subagents {
                let id = item
                    .get("subagent_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("?")
                    .to_string();
                let name = item
                    .get("subagent_name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("subagent")
                    .to_string();
                let status = item
                    .get("status")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown");
                let desc = item
                    .get("description")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let model = item
                    .get("model")
                    .and_then(|v| v.as_str())
                    .map(str::to_string);
                let status = kkagent_protocol::subagent::SubagentStatus::from_wire(status);
                self.state
                    .subagents
                    .upsert_spawned(id.clone(), name, desc, status, model);
                if let Some(detail) = item.get("detail").and_then(|v| v.as_str()) {
                    if !detail.is_empty() {
                        self.state
                            .subagents
                            .set_status(&id, status, Some(detail.to_string()));
                    }
                }
                if let Some(children) = item.get("recent_child_events").and_then(|v| v.as_array()) {
                    for child in children.iter().rev().take(12).rev() {
                        if let Some(text) = child.as_str() {
                            self.state.subagents.note_child_event(&id, text.to_string());
                        }
                    }
                }
            }
        }
        if let Some(todos) = data.get("todos").and_then(|value| value.as_array()) {
            self.state.todos = todos
                .iter()
                .filter_map(|item| {
                    Some(TodoItem {
                        id: item.get("id")?.as_str()?.to_string(),
                        content: item.get("content")?.as_str()?.to_string(),
                        status: item.get("status")?.as_str()?.to_string(),
                    })
                })
                .collect();
            if self.state.todos.is_empty() || all_todos_finished(&self.state.todos) {
                self.state.todos_expanded = false;
            }
        }

        if let Some(model) = data.get("model").and_then(|v| v.as_str()) {
            if !model.is_empty() {
                self.state.adopt_model_alias(Some(model.to_string()));
            }
        }
        if let Some(perm) = data
            .get("permission_mode")
            .and_then(|v| v.as_str())
            .and_then(parse_permission_mode_str)
        {
            self.state.permission_mode = perm;
            self.state.status_bar.permission = perm;
        }
        // The server sizes the context ring; the TUI only displays it.
        if let Some(window) = data.get("context_window").and_then(|v| v.as_u64()) {
            self.state.context_window = Some(window);
        }
        // The server resolves the effective effort; the TUI only displays it.
        if let Some(effort) = data.get("thinking_effort") {
            self.state.thinking_effort = effort.as_str().map(str::to_string);
        }
        // `/add-dir` grants are session state the server owns.
        if let Some(dirs) = data.get("extra_dirs").and_then(|v| v.as_array()) {
            self.state.extra_dirs = dirs
                .iter()
                .filter_map(|dir| dir.as_str().map(str::to_string))
                .collect();
        }
        if let Some(usage) = data.get("usage") {
            let input = usage
                .get("input_tokens")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let output = usage
                .get("output_tokens")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            self.state.usage_session = SessionUsageTotals {
                input_tokens: input,
                output_tokens: output,
                cache_creation_tokens: usage
                    .get("cache_creation_tokens")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0),
                cache_read_tokens: usage
                    .get("cache_read_tokens")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0),
                steps: usage.get("steps").and_then(|v| v.as_u64()).unwrap_or(0),
                turns: usage.get("turns").and_then(|v| v.as_u64()).unwrap_or(0),
                input_includes_cache: usage.get("input_includes_cache").and_then(|v| v.as_bool()),
            };
            if let Some(ctx) = usage.get("context") {
                if let Ok(info) =
                    serde_json::from_value::<kkagent_protocol::ContextBreakdownInfo>(ctx.clone())
                {
                    self.state.context_breakdown = Some(info);
                }
            }
        }
        // The per-model breakdown is server-owned state that survives a
        // restart now, so `/usage` shows the same rows before and after
        // resuming. Missing array = older server = leave the map empty.
        if let Some(entries) = data.get("by_model").and_then(|v| v.as_array()) {
            self.state.usage_by_model.clear();
            for entry in entries {
                if let Ok(parsed) =
                    serde_json::from_value::<kkagent_protocol::ModelUsageEntry>(entry.clone())
                {
                    self.state
                        .usage_by_model
                        .insert((parsed.model.clone(), parsed.location.clone()), parsed);
                }
            }
        }
        // `approx_tokens` is the *current context size* — the last single LLM
        // call's prompt + output — NOT the session-running total, which grows
        // without bound and would read as "larger than the window". Only the
        // dedicated `last_step_usage` field carries it, and it is parsed
        // independently of `usage`: an older server that omits it gets
        // "unknown" rather than a wrong number.
        if let Some(step) = data.get("last_step_usage") {
            let step_usage = kkagent_protocol::TokenUsage {
                input_tokens: step
                    .get("input_tokens")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0),
                output_tokens: step
                    .get("output_tokens")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0),
                cache_creation_input_tokens: step
                    .get("cache_creation_tokens")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0),
                cache_read_input_tokens: step
                    .get("cache_read_tokens")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0),
                // Server JSON may carry the explicit provider flag; otherwise
                // `total_input_tokens` falls back to its heuristic.
                input_includes_cache: step.get("input_includes_cache").and_then(|v| v.as_bool()),
            };
            let context_size = step_usage.context_size();
            // A zeroed snapshot means "never reported": showing 0 would read
            // as an empty context.
            self.state.approx_tokens = context_size;
            self.state.status_bar.cache_hit = step_usage.cache_hit_ratio();
            self.state.last_step_usage = (context_size > 0).then_some(step_usage);
        }
        if let Some(plan) = data.get("plan_mode").and_then(|v| v.as_bool()) {
            self.state.on_plan_mode_changed(plan);
        }
        if let Some(plan) = plan_document_from_resume(&data) {
            self.state.apply_plan_document(plan.path, plan.content);
        } else if let Some(plan_msg) = self
            .state
            .messages
            .iter()
            .rev()
            .find(|m| m.role == MessageRole::Plan)
        {
            let (path, body) = split_plan_message_content(&plan_msg.content);
            if !body.trim().is_empty() {
                self.state.plan_document = Some(PlanDocument {
                    path,
                    content: body,
                });
                if self.state.plan_mode {
                    self.state.plan_scroll_to_top = true;
                    self.state.follow_bottom = false;
                }
            }
        }
        // Resuming a session should land on the normal transcript, not the
        // plan-document overlay — unless the agent submitted a plan for
        // review (ExitPlanMode approval) and is waiting for the user to
        // decide, in which case the plan document must stay visible.
        let needs_plan_review = self
            .state
            .approval_pending
            .as_ref()
            .is_some_and(|a| a.is_plan_review);
        if self.state.plan_mode && !needs_plan_review {
            self.state.dismiss_plan_focus();
        }

        if !self.state.open_session_group.iter().any(|id| id == &sid) {
            self.state.open_session_group.clear();
        }

        self.state.status_bar.session_id = Some(sid.clone());
        // Prefer a title we already know (e.g. from a previous `/title`), so
        // resuming a session does not temporarily revert the indicator to the
        // first prompt. The workspace-sessions refresh will reconcile with the
        // authoritative server state.
        let existing_title = self
            .state
            .tab_strip
            .tabs
            .iter()
            .find(|t| t.id == sid)
            .map(|t| t.title.clone())
            .filter(|t| !t.is_empty() && t != "main" && t != "session");
        let tab_title = if let Some(t) = existing_title {
            t
        } else {
            data.get("first_prompt")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
                .map(|s| s.to_string())
                .unwrap_or_else(|| "session".to_string())
        };
        self.state.tab_strip.ensure_active(&sid, &tab_title);
        self.state.list_picker = None;
        self.state.session_picker_preview = None;
        self.enqueue_workspace_sessions_refresh();

        // Restore UI context captured when we last left this session.
        self.restore_session_view(&sid);

        if self
            .state
            .pending_resume_prefill
            .as_ref()
            .is_some_and(|(target, _)| target == &sid)
        {
            if let Some((_, text)) = self.state.pending_resume_prefill.take() {
                self.state.input.set_text(text);
                self.state.history_index = None;
                self.state.history_draft.clear();
                self.system_message(
                    "Forked before the selected turn. Edit the restored prompt and press Enter; the original session is preserved."
                        .into(),
                );
            }
        }
        if self
            .state
            .pending_resume_notice
            .as_ref()
            .is_some_and(|(target, _)| target == &sid)
        {
            if let Some((_, notice)) = self.state.pending_resume_notice.take() {
                self.system_message(notice);
            }
        }

        // Lazy history: show recent messages first, then backfill older pages
        // without forcing the viewport to the bottom.
        if let Some(hist) = data.get("history") {
            let total = hist.get("total").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
            let oldest = hist
                .get("oldest_index")
                .and_then(|v| v.as_u64())
                .unwrap_or(0) as usize;
            self.state.history_total = Some(total);
            self.state.history_oldest_index = Some(oldest);
            self.state.history_loading = false;
        }
        if turn_active {
            self.replay_background_session_events(&sid);
        } else {
            self.drop_background_session_events(&sid);
        }
        // Turn may have finished while detached; drain restored queue immediately.
        self.flush_prompt_queue_if_idle();
        if let Some(discard_id) = ctx
            .and_then(|switch| switch.discard_leaving_id)
            .filter(|discard_id| discard_id != &sid)
        {
            if let Err(error) = self
                .discard_session_record(&discard_id, "tui-switch-session-empty")
                .await
            {
                self.system_message(format!(
                    "Switched sessions, but could not discard the empty session: {error}"
                ));
            }
        }
        Ok(())
    }

    fn apply_session_history_page(
        &mut self,
        session_id: &str,
        before: usize,
        data: serde_json::Value,
    ) {
        if self.state.session_id.as_deref() != Some(session_id) {
            return;
        }
        // Ignore stale pages if a newer history request superseded them.
        if self
            .state
            .history_oldest_index
            .is_some_and(|idx| idx != before)
        {
            return;
        }

        let Some(msgs) = data.get("messages").and_then(|v| v.as_array()) else {
            self.state.history_loading = false;
            return;
        };
        let older = transcript_messages_to_display(msgs);
        let added = older.len();
        if added == 0 {
            self.state.history_loading = false;
            return;
        }

        // Preserve the user's reading position: when prepending, keep the same
        // visual offset from the bottom by increasing scroll_up by the new
        // content's approximate line count once the next frame measures it.
        // For now bump scroll_up by a conservative estimate (2 lines/msg) so we
        // do not snap to the bottom; follow_bottom stays false if the user was
        // reading history.
        let was_following = self.state.follow_bottom;
        if !was_following || self.state.scroll_up > 0 {
            self.state.follow_bottom = false;
            self.state.scroll_up = self
                .state
                .scroll_up
                .saturating_add((added as u16).saturating_mul(3));
            // The render-time scroll-anchor compensator (render_messages)
            // measures total content growth and bumps scroll_up to match.
            // That logic exists for *bottom* growth (streaming output), but
            // here we just grew the *top*. The bump above already accounts
            // for the new top lines, so skip the next-frame compensation to
            // avoid double-counting.
            self.state.prev_content_lines = None;
        }

        let mut merged = older;
        merged.append(&mut self.state.messages);
        self.state.messages = merged;
        self.state.apply_tool_output_mode();
        self.state.active_assistant_message = self
            .state
            .active_assistant_message
            .map(|index| index.saturating_add(added));

        let new_oldest = data
            .get("history")
            .and_then(|h| h.get("oldest_index"))
            .and_then(|v| v.as_u64())
            .unwrap_or(0) as usize;
        let older_available = data
            .get("history")
            .and_then(|h| h.get("older_available"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        self.state.history_oldest_index = Some(new_oldest);
        self.state.history_loading = false;
        if !older_available {
            self.state.history_oldest_index = Some(0);
        }
    }

    async fn discard_session_record(
        &mut self,
        session_id: &str,
        reason: &str,
    ) -> anyhow::Result<()> {
        self.client
            .discard_session_record(session_id, reason)
            .await?;
        // The marker lives in the local config dir, which a remote server's own
        // cleanup cannot reach. A discarded session must never be the default
        // session the next `kk` start tries to auto-resume.
        kkagent_config::clear_active_session_if(session_id);
        self.state.tab_strip.tabs.retain(|t| t.id != session_id);
        self.state
            .workspace_sessions
            .entries
            .retain(|entry| entry.id != session_id);
        self.state.open_session_group.retain(|id| id != session_id);
        self.state.closed_tab_ids.insert(session_id.to_string());
        self.state.parked_approvals.remove(session_id);
        self.state.parked_questions.remove(session_id);
        self.state.session_views.remove(session_id);
        self.state.session_runtime_states.remove(session_id);
        self.drop_background_session_events(session_id);
        crate::draft_store::clear_draft(session_id);
        if self.state.tab_strip.active >= self.state.tab_strip.tabs.len() {
            self.state.tab_strip.active = self.state.tab_strip.tabs.len().saturating_sub(1);
        }
        Ok(())
    }

    async fn refresh_workspace_sessions(&mut self) -> anyhow::Result<()> {
        self.enqueue_workspace_sessions_refresh();
        Ok(())
    }

    fn apply_workspace_sessions_list(&mut self, data: Option<serde_json::Value>) {
        let Some(current_id) = self.state.session_id.clone() else {
            self.state.workspace_sessions.set_entries(Vec::new(), None);
            return;
        };
        let Some(data) = data else {
            return;
        };

        let primary_workspace_key = normalized_workspace_key(&self.state.primary_workspace);
        let mut rows: Vec<(String, String, Option<String>, bool)> = Vec::new();
        if let Some(sessions) = data.get("sessions").and_then(|v| v.as_array()) {
            for s in sessions {
                let id = s
                    .get("session_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                if id.is_empty() {
                    continue;
                }
                let empty = s.get("empty").and_then(|v| v.as_bool()).unwrap_or(false);
                let is_open = self.state.tab_strip.tabs.iter().any(|tab| tab.id == id);
                if empty && id != current_id && !is_open {
                    continue;
                }
                // Tabs closed in this window (Ctrl-D) stay closed: drop rows for
                // them so a stale refresh cannot resurrect the indicator.
                if self.state.closed_tab_ids.contains(&id) {
                    continue;
                }
                let title = crate::chrome::session_display_title(
                    s.get("title").and_then(|v| v.as_str()),
                    s.get("is_custom_title")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false),
                    s.get("first_prompt").and_then(|v| v.as_str()),
                    &id,
                );
                let working_dir = s
                    .get("working_dir")
                    .and_then(|v| v.as_str())
                    .filter(|dir| !dir.is_empty())
                    .map(|dir| dir.to_string());
                let primary_workspace = working_dir.as_deref().is_some_and(|dir| {
                    dir == "."
                        || normalized_workspace_key(std::path::Path::new(dir))
                            == primary_workspace_key
                });
                rows.push((id, title, working_dir, primary_workspace));
            }
        }

        // Ensure current session is in the graph even if list is momentarily stale.
        // Skip when the current id was just closed (Ctrl-D) and the follow-up
        // session switch has not landed yet — it must not re-enter the strip.
        let current_open = !self.state.closed_tab_ids.contains(&current_id);
        if current_open && !rows.iter().any(|(id, _, _, _)| id == &current_id) {
            // Prefer the tab title we already know (e.g. a `/title` set earlier),
            // so a transient missing-row does not revert to the first prompt.
            let existing_title = self
                .state
                .tab_strip
                .tabs
                .iter()
                .find(|t| t.id == current_id)
                .map(|t| t.title.clone())
                .filter(|t| !t.is_empty() && t != "main" && t != "session");
            let title = if let Some(t) = existing_title {
                t
            } else {
                let first_prompt = self.state.messages.iter().find_map(|m| {
                    if m.role != MessageRole::User {
                        return None;
                    }
                    if kkagent_protocol::is_harness_only_user_text(&m.content) {
                        return None;
                    }
                    let visible = kkagent_protocol::visible_user_text(&m.content);
                    let pick = if visible.is_empty() {
                        m.content.trim()
                    } else {
                        visible.as_str()
                    };
                    let snippet: String = pick.chars().take(40).collect();
                    if snippet.trim().is_empty() {
                        None
                    } else {
                        Some(snippet)
                    }
                });
                crate::chrome::session_display_title(
                    None,
                    false,
                    first_prompt.as_deref(),
                    &current_id,
                )
            };
            let primary_workspace =
                normalized_workspace_key(&self.state.working_dir) == primary_workspace_key;
            rows.push((current_id.clone(), title, None, primary_workspace));
        }

        // The footer is an open-tab strip: refreshes may update metadata and
        // status, but never close an indicator. Ctrl-D is the only close path.
        let mut ids = self
            .state
            .tab_strip
            .tabs
            .iter()
            .map(|tab| tab.id.clone())
            .filter(|id| !self.state.closed_tab_ids.contains(id))
            .collect::<Vec<_>>();
        if current_open && !ids.contains(&current_id) {
            ids.insert(0, current_id.clone());
        }

        let entries: Vec<crate::chrome::WorkspaceSessionEntry> = ids
            .into_iter()
            .map(|id| {
                let tab = self.state.tab_strip.tabs.iter().find(|t| t.id == id);
                let status = tab
                    .map(|t| t.status)
                    .or_else(|| {
                        self.state
                            .session_runtime_states
                            .get(&id)
                            .map(|runtime| runtime.status)
                    })
                    .unwrap_or(SessionStatus::Idle);
                let dirty = tab.map(|t| t.dirty).unwrap_or(false);
                let needs_attention = self.state.parked_approvals.contains_key(&id)
                    || self.state.parked_questions.contains_key(&id);
                if let Some((_, title, working_dir, primary_workspace)) =
                    rows.iter().find(|(rid, _, _, _)| rid == &id)
                {
                    crate::chrome::WorkspaceSessionEntry {
                        id,
                        title: title.clone(),
                        status,
                        dirty,
                        needs_attention,
                        working_dir: working_dir.clone(),
                        primary_workspace: *primary_workspace,
                    }
                } else {
                    let primary_workspace = id == current_id
                        && normalized_workspace_key(&self.state.working_dir)
                            == primary_workspace_key;
                    let title = tab
                        .map(|tab| tab.title.clone())
                        .filter(|title| !title.is_empty())
                        .unwrap_or_else(|| {
                            if id == current_id {
                                "session".into()
                            } else {
                                id[..id.len().min(8)].to_string()
                            }
                        });
                    crate::chrome::WorkspaceSessionEntry {
                        id,
                        title,
                        status,
                        dirty,
                        needs_attention,
                        working_dir: None,
                        primary_workspace,
                    }
                }
            })
            .collect();

        self.state.workspace_sessions.set_entries_stable(
            entries,
            if current_open {
                Some(current_id.as_str())
            } else {
                None
            },
        );

        for e in self.state.workspace_sessions.entries.iter() {
            self.state.tab_strip.ensure_tab(&e.id, e.title.clone());
        }

        // Child agents are represented by one aggregate footer entry and never
        // enter the real-session tab model.
        self.state
            .tab_strip
            .tabs
            .retain(|tab| !tab.id.starts_with("sub:"));

        if current_open && self.state.active_subagent_view.is_none() {
            let title = self
                .state
                .workspace_sessions
                .entries
                .iter()
                .find(|e| e.id == current_id)
                .map(|e| e.title.clone())
                .or_else(|| {
                    rows.iter()
                        .find(|(id, _, _, _)| id == &current_id)
                        .map(|(_, title, _, _)| title.clone())
                })
                .unwrap_or_else(|| "main".into());
            self.state.tab_strip.ensure_active(&current_id, title);
        }
    }

    fn link_open_sessions(&mut self, a: &str, b: &str) {
        for id in [a, b] {
            if !self.state.open_session_group.iter().any(|x| x == id) {
                self.state.open_session_group.push(id.to_string());
            }
        }
    }

    fn can_close_current_session_tab(&self) -> bool {
        self.state.input.is_empty()
            && self.state.session_id.is_some()
            && self.state.workspace_sessions.entries.len() >= 2
            && self.state.list_picker.is_none()
            && self.state.tasks_panel.is_none()
            && self.state.slash_menu.is_none()
            && self.state.file_menu.is_none()
            && !self.state.search.active
            && self.state.session_delete_confirm.is_none()
    }

    fn begin_close_current_session_confirm(&mut self) {
        let Some(sid) = self.state.session_id.clone() else {
            return;
        };
        let label = self
            .state
            .workspace_sessions
            .entries
            .iter()
            .find(|e| e.id == sid)
            .map(|e| e.title.clone())
            .unwrap_or_else(|| {
                if sid.len() > 8 {
                    sid[..8].to_string()
                } else {
                    sid.clone()
                }
            });
        let busy = self.state.status.is_busy();
        self.state.quit_confirm = false;
        self.state.session_delete_confirm = Some(SessionDeleteConfirm {
            session_id: sid,
            label,
            selected: 0,
            permanent: false,
            busy,
        });
    }

    fn can_cycle_fork_sessions(&self) -> bool {
        self.state.input.is_empty()
            && self.state.mode == AppMode::Normal
            && self.state.slash_menu.is_none()
            && self.state.file_menu.is_none()
            && self.state.list_picker.is_none()
            && self.state.tasks_panel.is_none()
            && !self.state.search.active
            && self.state.approval_pending.is_none()
            && self.state.question_pending.is_none()
            && self.state.session_delete_confirm.is_none()
            && self.state.workspace_sessions.entries.len() >= 2
    }

    async fn cycle_workspace_session(&mut self, direction: i8) -> anyhow::Result<()> {
        self.refresh_workspace_sessions().await?;
        if self.state.workspace_sessions.entries.len() < 2 {
            return Ok(());
        }
        let next_id = if direction < 0 {
            self.state.workspace_sessions.prev_id()
        } else {
            self.state.workspace_sessions.next_id()
        };
        let Some(next_id) = next_id else {
            return Ok(());
        };
        self.activate_workspace_target(&next_id).await
    }

    fn enter_btw_view(&mut self) {
        // Stack a visible approval/plan-review modal: hide it while BTW owns
        // the surface so it is neither drawn nor swallowing keystrokes. We
        // remember that *we* hid it so `exit_btw_view` can restore it — a
        // modal the user already folded with Esc stays folded.
        if let Some(approval) = self.state.approval_pending.as_mut() {
            if !approval.hidden {
                approval.hidden = true;
                self.state.btw_hid_approval = true;
            }
        }
        self.state.mode = AppMode::Btw;
        self.state.btw.open = true;
        self.state.btw.scroll_offset = 0;
        self.clear_selection();
    }

    fn exit_btw_view(&mut self) {
        // Restore an approval modal that BTW hid on entry (but not one the
        // user folded themselves with Esc).
        if self.state.btw_hid_approval {
            if let Some(approval) = self.state.approval_pending.as_mut() {
                approval.hidden = false;
            }
            self.state.btw_hid_approval = false;
        }
        self.state.mode = if self.state.plan_mode {
            AppMode::Plan
        } else {
            AppMode::Normal
        };
        self.state.btw.open = false;
        if let Some(session_id) = self.state.session_id.as_deref() {
            self.state.workspace_sessions.active = self
                .state
                .workspace_sessions
                .entries
                .iter()
                .position(|entry| entry.id == session_id)
                .unwrap_or(0);
        }
    }

    async fn delete_btw_workspace(&mut self) {
        let owner_session_id = self.state.btw.owner_session_id.clone();
        self.state.btw = crate::panes::BtwPanelState::default();
        self.exit_btw_view();
        if let Some(session_id) = owner_session_id {
            if let Err(error) = self.client.delete_btw(&session_id).await {
                self.system_message(format!("Failed to delete BTW session: {error}"));
            }
        }
    }

    async fn activate_workspace_target(&mut self, id: &str) -> anyhow::Result<()> {
        if self.state.mode == AppMode::Btw {
            // BTW is not a session tab. Keep it visible until Ctrl-G (or the
            // explicit Ctrl-D delete action) so clicking the real-session
            // strip cannot accidentally dismiss the side conversation.
            return Ok(());
        }
        if self.state.session_id.as_deref() == Some(id) {
            return Ok(());
        }
        // The strip may surface sessions from other workspaces; pass the
        // session's own working directory so the server accepts the switch
        // instead of rejecting it with a directory-mismatch error.
        let working_dir = self
            .state
            .workspace_sessions
            .entries
            .iter()
            .find(|entry| entry.id == id)
            .and_then(|entry| entry.working_dir.clone());
        self.resume_session_in_workspace(id, working_dir.as_deref())
            .await
    }

    /// Apply a footer-strip action: the aggregate child-agent entry opens its
    /// browser, the current session returns to the main view, and anything else
    /// resumes that workspace session.
    async fn apply_strip_action(&mut self, action: StripAction) {
        match action {
            StripAction::Switch(id) => {
                if id == "agents" {
                    self.open_agents_panel();
                } else if id == self.state.session_id.as_deref().unwrap_or("") {
                    // Clicking the current session's tab returns to it.
                    self.state.active_subagent_view = None;
                } else {
                    let _ = self.activate_workspace_target(&id).await;
                }
            }
            StripAction::Cycle(dir) => {
                if self.can_cycle_fork_sessions() {
                    let _ = self.cycle_workspace_session(dir).await;
                }
            }
        }
    }

    async fn cycle_attention_session(&mut self) -> anyhow::Result<()> {
        self.enqueue_workspace_sessions_refresh();
        let current = self.state.session_id.clone();
        let target = {
            let entries = &self.state.workspace_sessions.entries;
            if !entries.is_empty() {
                let start = current
                    .as_ref()
                    .and_then(|c| entries.iter().position(|e| &e.id == c))
                    .unwrap_or(0);
                (1..=entries.len()).find_map(|offset| {
                    let idx = (start + offset) % entries.len();
                    let e = &entries[idx];
                    if (e.needs_attention || e.dirty) && current.as_deref() != Some(e.id.as_str()) {
                        Some((e.id.clone(), e.working_dir.clone()))
                    } else {
                        None
                    }
                })
            } else {
                let tabs = &self.state.tab_strip.tabs;
                let start = current
                    .as_ref()
                    .and_then(|c| tabs.iter().position(|t| &t.id == c))
                    .unwrap_or(0);
                (1..=tabs.len()).find_map(|offset| {
                    let idx = (start + offset) % tabs.len();
                    let tab = &tabs[idx];
                    let needs = tab.dirty
                        || self.state.parked_approvals.contains_key(&tab.id)
                        || self.state.parked_questions.contains_key(&tab.id)
                        || tab.status.awaits_user();
                    if needs && current.as_deref() != Some(tab.id.as_str()) {
                        Some((tab.id.clone(), None))
                    } else {
                        None
                    }
                })
            }
        };
        if let Some((id, working_dir)) = target {
            return self
                .resume_session_in_workspace(&id, working_dir.as_deref())
                .await;
        }
        self.system_message("No session needs attention.".into());
        Ok(())
    }

    fn refresh_session_picker_preview(&mut self) {
        let Some(picker) = self.state.list_picker.as_ref() else {
            self.state.session_picker_preview = None;
            self.state.preview_debounce = None;
            return;
        };
        if picker.kind != ListPickerKind::Session {
            self.state.session_picker_preview = None;
            self.state.preview_debounce = None;
            return;
        }
        let Some(item) = picker.items.get(picker.selected) else {
            self.state.session_picker_preview = None;
            self.state.preview_debounce = None;
            return;
        };
        let sid = item.id.clone();

        // Current session: reuse live transcript (same look as normal chat).
        if self.state.session_id.as_deref() == Some(sid.as_str()) {
            self.state.preview_debounce = None;
            self.state.session_picker_preview = Some(SessionPickerPreview {
                session_id: sid,
                messages: self.state.messages.clone(),
            });
            self.state.follow_bottom = true;
            self.state.scroll_up = 0;
            return;
        }

        // Immediate highlight movement: never show the previous session's
        // preview under a newly selected row.
        if self
            .state
            .session_picker_preview
            .as_ref()
            .is_none_or(|p| p.session_id != sid)
        {
            if let Some(cached) = self.state.preview_cache.get(&sid) {
                self.apply_session_preview_data(&sid, cached);
                self.state.preview_debounce = None;
                return;
            }
            self.state.session_picker_preview = Some(SessionPickerPreview {
                session_id: sid.clone(),
                messages: vec![DisplayMessage {
                    role: MessageRole::System,
                    content: "Loading preview…".into(),
                    thinking: None,
                    parts: Vec::new(),
                    tool_calls: Vec::new(),
                    delivery: crate::prompt_queue::DeliveryState::Sent,
                    idempotency_key: None,
                    thinking_ms: None,
                    thinking_expanded: None,
                    group_overrides: Vec::new(),
                }],
            });
        }

        // Debounce the network fetch so rapid ↑↓ only loads the final item.
        self.state.preview_debounce = Some(PreviewDebounce {
            session_id: sid,
            due_at: std::time::Instant::now() + std::time::Duration::from_millis(120),
        });
    }

    fn flush_preview_debounce(&mut self) {
        let Some(pending) = self.state.preview_debounce.as_ref() else {
            return;
        };
        if std::time::Instant::now() < pending.due_at {
            return;
        }
        let sid = pending.session_id.clone();
        self.state.preview_debounce = None;

        // Selection may have moved away while we waited.
        let still_selected = self.state.list_picker.as_ref().is_some_and(|p| {
            p.kind == ListPickerKind::Session
                && p.items.get(p.selected).is_some_and(|i| i.id == sid)
        });
        if !still_selected {
            return;
        }
        if let Some(cached) = self.state.preview_cache.get(&sid) {
            self.apply_session_preview_data(&sid, cached);
            return;
        }
        self.jobs
            .spawn_session_preview(self.client.requester(), sid);
    }

    fn flush_file_complete_debounce(&mut self) {
        let Some(pending) = self.state.file_complete_debounce.as_ref() else {
            return;
        };
        if std::time::Instant::now() < pending.due_at {
            return;
        }
        let token_start = pending.token_start;
        let query = pending.query.clone();
        let quoted = pending.quoted;
        self.state.file_complete_debounce = None;

        // Cursor may have left the `@` token while we waited.
        let text = self.state.input.text.clone();
        let cursor = self.state.input.cursor.min(text.len());
        let Some((live_start, live_query)) =
            crate::pi::autocomplete::extract_at_token(&text, cursor)
        else {
            self.state.file_menu = None;
            return;
        };
        if live_start != token_start || live_query != query {
            return;
        }

        // The candidate list comes from the server: the walk happens where the
        // workspace is, under the same path guards as every other file read
        // (workspace confinement, sensitive-path filter, effective heavy dirs).
        self.jobs.spawn_file_complete(
            self.client.requester(),
            self.effective_workspace(),
            self.state.session_id.clone(),
            self.config.ui.experimental_smart_at_complete,
            token_start,
            query,
            quoted,
        );
    }

    fn apply_session_preview_data(&mut self, session_id: &str, data: serde_json::Value) {
        // Ignore if the user has already moved the highlight.
        let still_selected = self.state.list_picker.as_ref().is_some_and(|p| {
            p.kind == ListPickerKind::Session
                && p.items.get(p.selected).is_some_and(|i| i.id == session_id)
        });
        if !still_selected {
            return;
        }
        self.state
            .preview_cache
            .put(session_id.to_string(), data.clone());
        let mut messages = Vec::new();
        if let Some(msgs) = data.get("messages").and_then(|v| v.as_array()) {
            for m in msgs {
                let role = m.get("role").and_then(|v| v.as_str()).unwrap_or("");
                let text = m.get("text").and_then(|v| v.as_str()).unwrap_or("");
                if text.trim().is_empty() {
                    continue;
                }
                let role = match role {
                    "user" => MessageRole::User,
                    "assistant" => MessageRole::Assistant,
                    "system" => MessageRole::System,
                    _ => continue,
                };
                let content = if role == MessageRole::User {
                    if kkagent_protocol::is_harness_only_user_text(text) {
                        continue;
                    }
                    let visible = kkagent_protocol::visible_user_text(text);
                    if visible.is_empty() {
                        text.to_string()
                    } else {
                        visible
                    }
                } else {
                    text.to_string()
                };
                if content.trim().is_empty() {
                    continue;
                }
                messages.push(DisplayMessage {
                    role,
                    content,
                    thinking: None,
                    parts: Vec::new(),
                    tool_calls: Vec::new(),
                    delivery: crate::prompt_queue::DeliveryState::Sent,
                    idempotency_key: None,
                    thinking_ms: None,
                    thinking_expanded: None,
                    group_overrides: Vec::new(),
                });
            }
        }
        self.state.session_picker_preview = Some(SessionPickerPreview {
            session_id: session_id.to_string(),
            messages,
        });
        self.state.follow_bottom = true;
        self.state.scroll_up = 0;
    }

    async fn confirm_delete_session(&mut self, yes: bool) -> anyhow::Result<()> {
        let Some(confirm) = self.state.session_delete_confirm.take() else {
            return Ok(());
        };
        if !yes {
            return Ok(());
        }
        let deleted_id = confirm.session_id.clone();
        let reopen_picker = self
            .state
            .list_picker
            .as_ref()
            .is_some_and(|p| p.kind == ListPickerKind::Session);

        if !confirm.permanent {
            // Close TUI tab only — keep history, optionally leave turn running.
            self.state.open_session_group.retain(|id| id != &deleted_id);
            self.state.tab_strip.tabs.retain(|t| t.id != deleted_id);
            self.state
                .workspace_sessions
                .entries
                .retain(|entry| entry.id != deleted_id);
            // Tombstone the closed tab so an in-flight/stale `sessions.list`
            // response cannot resurrect it (state.session_id still points at
            // it until the follow-up switch lands).
            self.state.closed_tab_ids.insert(deleted_id.clone());
            if self.state.workspace_sessions.active >= self.state.workspace_sessions.entries.len() {
                self.state.workspace_sessions.active = self
                    .state
                    .workspace_sessions
                    .entries
                    .len()
                    .saturating_sub(1);
            }
            if self.state.tab_strip.active >= self.state.tab_strip.tabs.len() {
                self.state.tab_strip.active = self.state.tab_strip.tabs.len().saturating_sub(1);
            }
            let was_current = self.state.session_id.as_deref() == Some(deleted_id.as_str());
            if was_current {
                let view = crate::session_view::SessionViewState::capture(
                    &self.state.input,
                    self.state.scroll_up,
                    self.state.follow_bottom,
                    self.state.todos_expanded,
                    &self.state.search,
                    self.state.highlight_message,
                );
                self.state.session_views.insert(deleted_id.clone(), view);
                if let Some(approval) = self.state.approval_pending.take() {
                    self.state
                        .parked_approvals
                        .insert(deleted_id.clone(), approval);
                }
                if let Some(question) = self.state.question_pending.take() {
                    self.state
                        .parked_questions
                        .insert(deleted_id.clone(), question);
                }
                self.enqueue_workspace_sessions_refresh();
                let fallback = self
                    .state
                    .workspace_sessions
                    .entries
                    .iter()
                    .map(|e| e.id.clone())
                    .find(|id| id != &deleted_id)
                    .or_else(|| {
                        self.state
                            .open_session_group
                            .iter()
                            .find(|id| *id != &deleted_id)
                            .cloned()
                    })
                    .or_else(|| {
                        self.state
                            .tab_strip
                            .tabs
                            .iter()
                            .map(|t| t.id.clone())
                            .find(|id| id != &deleted_id)
                    });
                if let Some(id) = fallback {
                    self.resume_session(&id).await?;
                } else {
                    let ew = self.effective_workspace();
                    let created = self
                        .client
                        .create_session_resolved(Some(&ew), Some(self.state.permission_mode))
                        .await?;
                    let session_id = created.session_id.clone();
                    self.state.messages.clear();
                    self.state.active_assistant_message = None;
                    self.state.todos.clear();
                    self.state.goal = None;
                    self.state.subagents = crate::subagents::SubagentStore::default();
                    self.state.subagents_panel = None;
                    self.state.status = SessionStatus::Idle;
                    self.state.approval_pending = None;
                    self.state.question_pending = None;
                    // A fresh session carries no `/effort` override; the server
                    // resolves its effective effort.
                    self.adopt_created_session(&created);
                    self.state.session_id = Some(session_id.clone());
                    self.state.status_bar.session_id = Some(session_id.clone());
                    self.state.tab_strip.ensure_active(&session_id, "main");
                }
                self.system_message(if confirm.busy {
                    "Tab closed — previous turn continues in the background.".into()
                } else {
                    "Session tab closed (history kept).".into()
                });
            }
            return Ok(());
        }

        // Permanent delete — interrupt busy turns first.
        if self.state.session_id.as_deref() == Some(deleted_id.as_str())
            && !matches!(self.state.status, SessionStatus::Idle)
        {
            let _ = self
                .client
                .interrupt_and_cancel_background(&deleted_id, "tui-delete-session")
                .await;
        }

        let params = serde_json::json!({"session_id": deleted_id, "reason": "tui-picker-delete"});
        match self.client.rpc_call("sessions.delete", Some(params)).await {
            Ok(_) => {
                kkagent_config::clear_active_session_if(&deleted_id);
                self.state.open_session_group.retain(|id| id != &deleted_id);
                self.state.tab_strip.tabs.retain(|t| t.id != deleted_id);
                // Tombstone the deleted tab against stale `sessions.list`
                // responses racing the follow-up switch.
                self.state.closed_tab_ids.insert(deleted_id.clone());
                self.state.parked_approvals.remove(&deleted_id);
                self.state.parked_questions.remove(&deleted_id);
                self.state.session_views.remove(&deleted_id);
                self.state.session_runtime_states.remove(&deleted_id);
                self.drop_background_session_events(&deleted_id);
                let was_current = self.state.session_id.as_deref() == Some(deleted_id.as_str());
                if was_current {
                    self.refresh_workspace_sessions().await?;
                    let fallback = self
                        .state
                        .workspace_sessions
                        .entries
                        .iter()
                        .map(|e| e.id.clone())
                        .find(|id| id != &deleted_id)
                        .or_else(|| {
                            self.state
                                .open_session_group
                                .iter()
                                .find(|id| *id != &deleted_id)
                                .cloned()
                        });
                    if let Some(id) = fallback {
                        self.resume_session(&id).await?;
                    } else {
                        let ew = self.effective_workspace();
                        let created = self
                            .client
                            .create_session_resolved(Some(&ew), Some(self.state.permission_mode))
                            .await?;
                        let session_id = created.session_id.clone();
                        self.state.messages.clear();
                        self.state.active_assistant_message = None;
                        self.state.todos.clear();
                        self.state.goal = None;
                        self.state.subagents = crate::subagents::SubagentStore::default();
                        self.state.subagents_panel = None;
                        self.state.status = SessionStatus::Idle;
                        self.state.approval_pending = None;
                        self.state.question_pending = None;
                        // A fresh session carries no `/effort` override; the
                        // server resolves its effective effort.
                        self.adopt_created_session(&created);
                        self.state.session_id = Some(session_id.clone());
                        self.state.status_bar.session_id = Some(session_id.clone());
                        self.state.tab_strip.ensure_active(&session_id, "main");
                    }
                    // The active-session marker may still point at the deleted
                    // session; refresh it to the new current session (or clear it).
                    self.persist_active_session_marker();
                }
                if reopen_picker {
                    self.open_session_picker().await?;
                }
                let _ = self.refresh_workspace_sessions().await;
                self.system_message("Session permanently deleted.".into());
            }
            Err(e) => self.system_message(format!("Failed to delete session: {e}")),
        }
        Ok(())
    }

    async fn submit_input(&mut self) -> anyhow::Result<()> {
        if self.state.mode == AppMode::Btw {
            return self.submit_btw_input().await;
        }
        self.submit_input_with_delivery().await
    }

    /// Submit the judge-window composer to the `discuss` RPC. The reply is
    /// rendered by the `GoalJudgeChat` event handler (this only awaits the
    /// ack/error), so a reply never renders twice.
    async fn submit_judge_chat(&mut self) -> anyhow::Result<()> {
        let text = std::mem::take(&mut self.state.judge_chat_input)
            .trim()
            .to_string();
        if text.is_empty() {
            return Ok(());
        }
        let Some(session_id) = self.state.session_id.clone() else {
            self.state
                .judge_chat_log
                .push(crate::goal_judge_view::JudgeChatEntry::Error(
                    "No active session.".into(),
                ));
            return Ok(());
        };
        self.state
            .judge_chat_log
            .push(crate::goal_judge_view::JudgeChatEntry::User(text.clone()));
        self.state.judge_chat_pending = true;
        let result = self
            .client
            .rpc_call(
                "session.goal",
                Some(serde_json::json!({
                    "session_id": session_id,
                    "action": "discuss",
                    "text": text,
                })),
            )
            .await;
        match result {
            Ok(_) => Ok(()),
            Err(error) => {
                self.state.judge_chat_pending = false;
                self.state
                    .judge_chat_log
                    .push(crate::goal_judge_view::JudgeChatEntry::Error(format!(
                        "{error}"
                    )));
                Ok(())
            }
        }
    }

    async fn submit_btw_input(&mut self) -> anyhow::Result<()> {
        let raw = self.state.input.take();
        let question = self.state.input.expand_pastes(&raw).trim().to_string();
        if question.is_empty() {
            return Ok(());
        }
        self.state.slash_menu = None;
        self.state.file_menu = None;
        self.state.list_picker = None;
        self.state.push_input_history(&question);

        if let Some(args) = question
            .strip_prefix("/btw")
            .filter(|args| args.is_empty() || args.starts_with(char::is_whitespace))
            .map(str::trim)
        {
            if args.is_empty() {
                return Ok(());
            }
            let Some(session_id) = self.state.session_id.clone() else {
                self.state.input.set_text(question);
                self.state.btw.error = Some("No active session for BTW.".into());
                return Ok(());
            };
            self.replace_btw_question(session_id, args.to_string())
                .await;
            return Ok(());
        }

        let Some(session_id) = self
            .state
            .btw
            .owner_session_id
            .clone()
            .or_else(|| self.state.session_id.clone())
        else {
            self.state.input.set_text(question);
            self.state.btw.error = Some("No active session for BTW.".into());
            return Ok(());
        };
        if self.state.btw.streaming {
            self.state.btw.enqueue(session_id, question);
            return Ok(());
        }
        self.start_btw_question(session_id, question).await;
        Ok(())
    }

    async fn start_btw_question(&mut self, session_id: String, question: String) {
        self.state.btw.owner_session_id = Some(session_id.clone());
        self.state.btw.begin_question(&question);
        self.state.btw.current_session_id = Some(session_id.clone());
        match self.client.start_btw(&session_id, &question).await {
            Ok(agent_id) => self.state.btw.current_agent_id = Some(agent_id),
            Err(error) => self.state.btw.finish(Some(error.to_string())),
        }
    }

    async fn start_next_btw_question(&mut self) {
        if let Some(next) = self.state.btw.take_next() {
            self.start_btw_question(next.session_id, next.question)
                .await;
        }
    }

    async fn replace_btw_question(&mut self, session_id: String, question: String) {
        let previous_owner = self.state.btw.owner_session_id.clone();
        self.state.btw = crate::panes::BtwPanelState::default();
        if let Some(owner) = previous_owner {
            if let Err(error) = self.client.delete_btw(&owner).await {
                self.state.btw.error = Some(format!("Failed to clear previous BTW: {error}"));
                return;
            }
        }
        self.start_btw_question(session_id, question).await;
    }

    async fn submit_steer_input(&mut self) -> anyhow::Result<()> {
        let raw = self.state.input.take();
        let draft = self.state.input.expand_pastes(&raw);
        self.state.slash_menu = None;
        self.state.file_menu = None;
        self.state.list_picker = None;

        let Some(session_id) = self.state.session_id.clone() else {
            self.state.input.set_text(draft);
            self.system_message("No active session.".into());
            return Ok(());
        };

        // Match Kimi's steer behavior: queued user prompts are injected before
        // the current editor draft, preserving their original order. Prompts
        // for another session are retained defensively (normally each runtime
        // state already owns an isolated queue).
        let mut queued_for_session = Vec::new();
        self.state.prompt_queue.items.retain(|item| {
            if item.session_id == session_id {
                queued_for_session.push(item.clone());
                false
            } else {
                true
            }
        });
        if self.state.prompt_queue.items.is_empty() {
            self.state.prompt_queue.selected = 0;
        } else {
            self.state.prompt_queue.selected = self
                .state
                .prompt_queue
                .selected
                .min(self.state.prompt_queue.items.len() - 1);
        }

        let mut text_items = queued_for_session
            .iter()
            .map(|item| item.text.trim())
            .filter(|text| !text.is_empty())
            .map(ToOwned::to_owned)
            .collect::<Vec<_>>();
        let draft = draft.trim().to_string();
        if !draft.is_empty() {
            text_items.push(draft.clone());
        }
        if text_items.is_empty() {
            return Ok(());
        }
        let text = text_items.join("\n\n");
        let images = queued_for_session
            .iter()
            .flat_map(|item| item.images.iter().cloned())
            .collect::<Vec<_>>();
        let idem = uuid::Uuid::new_v4().to_string();

        // Queued messages are already visible in the transcript. Promote all
        // of them to the same in-flight steer request, then append the fresh
        // editor draft (if any) as its own user entry.
        for item in &queued_for_session {
            if let Some(message) = self.state.messages.iter_mut().find(|message| {
                message.role == MessageRole::User
                    && message.delivery == crate::prompt_queue::DeliveryState::Queued
                    && message.content == item.text
            }) {
                message.delivery = crate::prompt_queue::DeliveryState::Sending;
                message.idempotency_key = Some(idem.clone());
            }
        }
        if !draft.is_empty() {
            self.state.push_input_history(&draft);
            self.state.messages.push(DisplayMessage {
                role: MessageRole::User,
                content: draft,
                thinking: None,
                parts: Vec::new(),
                tool_calls: Vec::new(),
                delivery: crate::prompt_queue::DeliveryState::Sending,
                idempotency_key: Some(idem.clone()),
                thinking_ms: None,
                thinking_expanded: None,
                group_overrides: Vec::new(),
            });
        }
        if let Some(warn) = crate::draft_store::redact_sensitive_preview(&text) {
            self.system_message(warn);
        }
        self.state.scroll_up = 0;
        self.state.follow_bottom = true;
        self.jobs.spawn_steer(
            self.client.requester(),
            session_id.clone(),
            text,
            images,
            idem,
        );
        crate::draft_store::clear_draft(&session_id);
        self.enqueue_prompt_queue_sync();
        if self.state.acp_agent_name().is_some() {
            // The external agent cannot take new input mid-turn: the server
            // holds the message back until the turn is over.
            self.system_message(
                "ACP 后端不支持运行中插话:已排队,本轮结束后发送(Esc 可中断本轮)。".into(),
            );
        } else {
            self.system_message("Steer sent — applying at the next model step.".into());
        }
        Ok(())
    }

    fn can_steer_current_turn(&self) -> bool {
        // A cancelling turn does not take a steer: it is being interrupted, so
        // the text would race the abort. (The hand-written predicate excluded
        // `Cancelling`; keep that explicit instead of inheriting `is_busy`.)
        self.state.status.is_busy() && !matches!(self.state.status, SessionStatus::Cancelling)
    }

    async fn submit_input_with_delivery(&mut self) -> anyhow::Result<()> {
        let raw = self.state.input.take();
        if raw.is_empty() {
            return Ok(());
        }
        // Submitting a prompt always targets the main session — leave the
        // subagent monitor view first.
        if self.state.active_subagent_view.is_some() {
            self.state.active_subagent_view = None;
        }
        // Clear the persisted draft — input has been submitted and must not
        // resurface when switching back to this session later (e.g. `/new`).
        if let Some(sid) = self.state.session_id.clone() {
            crate::draft_store::clear_draft(&sid);
        }
        // Expand kimi-style `[Pasted text #n]` markers before send / display.
        let text = self.state.input.expand_pastes(&raw);
        self.state.slash_menu = None;
        self.state.file_menu = None;
        self.state.list_picker = None;

        if text.starts_with('/') {
            // A slash command's RPC failure must surface as a transcript note,
            // never as an error that unwinds `main_loop` and takes the TUI down.
            if let Err(error) = self.handle_slash_command(&text).await {
                self.system_message(format!("Command failed: {error}"));
            }
            return Ok(());
        }

        // Local shell: `!cmd` or Shell mode — never send to the agent loop.
        let shell_cmd = if self.state.mode == AppMode::Shell {
            Some(text.trim().to_string())
        } else {
            text.strip_prefix('!')
                .map(|rest| rest.trim_start().to_string())
        };
        if let Some(cmd) = shell_cmd {
            if cmd.is_empty() {
                return Ok(());
            }
            return self.submit_local_shell(cmd);
        }

        self.state.push_input_history(&text);

        // The user is talking to the agent again (a real prompt, not a slash
        // command or local shell line): a queue paused by an earlier interrupt
        // resumes, behind whatever they just sent.
        self.state.prompt_queue.release();

        let busy = self.state.status.is_busy();
        if busy && self.state.queue_when_busy {
            let Some(session_id) = self.state.session_id.clone() else {
                self.state.input.set_text(text);
                self.system_message("No active session.".into());
                return Ok(());
            };
            self.state
                .prompt_queue
                .push(crate::prompt_queue::QueuedPrompt::next_turn(
                    session_id,
                    text.clone(),
                ));
            self.state.messages.push(DisplayMessage {
                role: MessageRole::User,
                content: text,
                thinking: None,
                parts: Vec::new(),
                tool_calls: Vec::new(),
                delivery: crate::prompt_queue::DeliveryState::Queued,
                idempotency_key: None,
                thinking_ms: None,
                thinking_expanded: None,
                group_overrides: Vec::new(),
            });
            self.system_message(format!(
                "Queued ({} waiting) — will send after current turn.",
                self.state.prompt_queue.items.len()
            ));
            self.enqueue_prompt_queue_sync();
            return Ok(());
        }

        let idem = uuid::Uuid::new_v4().to_string();
        if let Some(warn) = crate::draft_store::redact_sensitive_preview(&text) {
            self.system_message(warn);
        }
        self.state.messages.push(DisplayMessage {
            role: MessageRole::User,
            content: text.clone(),
            thinking: None,
            parts: Vec::new(),
            tool_calls: Vec::new(),
            delivery: crate::prompt_queue::DeliveryState::Sending,
            idempotency_key: Some(idem.clone()),
            thinking_ms: None,
            thinking_expanded: None,
            group_overrides: Vec::new(),
        });
        self.state.status = SessionStatus::Thinking;
        self.state.thinking_text.clear();
        self.state.thinking_started_at = None;
        self.state.scroll_up = 0;
        self.state.follow_bottom = true;

        // Send to server — never block the UI loop on the prompt RPC.
        if let Some(sid) = self.state.session_id.clone() {
            if self.jobs.mcp.configured && !self.jobs.mcp.initialized {
                self.jobs.mcp.waiting_for_prompt = true;
                self.enqueue_mcp_status_poll();
            }
            self.jobs
                .spawn_prompt(self.client.requester(), sid.clone(), text, Vec::new(), idem);
            crate::draft_store::clear_draft(&sid);
        } else {
            self.state.status = SessionStatus::Idle;
            if let Some(msg) = self.state.messages.last_mut() {
                msg.delivery = crate::prompt_queue::DeliveryState::Failed;
            }
            self.system_message("No active session.".into());
        }

        Ok(())
    }

    /// Shared delivery tail of `submit_input_with_delivery`.
    async fn deliver_prompt_text(&mut self, text: String) -> anyhow::Result<()> {
        let busy = self.state.status.is_busy();
        if busy && self.state.queue_when_busy {
            let Some(session_id) = self.state.session_id.clone() else {
                self.system_message("No active session.".into());
                return Ok(());
            };
            self.state
                .prompt_queue
                .push(crate::prompt_queue::QueuedPrompt::next_turn(
                    session_id,
                    text.clone(),
                ));
            self.state.messages.push(DisplayMessage {
                role: MessageRole::User,
                content: text,
                thinking: None,
                parts: Vec::new(),
                tool_calls: Vec::new(),
                delivery: crate::prompt_queue::DeliveryState::Queued,
                idempotency_key: None,
                thinking_ms: None,
                thinking_expanded: None,
                group_overrides: Vec::new(),
            });
            self.system_message(format!(
                "Queued ({} waiting) — will send after current turn.",
                self.state.prompt_queue.items.len()
            ));
            self.enqueue_prompt_queue_sync();
            return Ok(());
        }

        let idem = uuid::Uuid::new_v4().to_string();
        if let Some(warn) = crate::draft_store::redact_sensitive_preview(&text) {
            self.system_message(warn);
        }
        self.state.messages.push(DisplayMessage {
            role: MessageRole::User,
            content: text.clone(),
            thinking: None,
            parts: Vec::new(),
            tool_calls: Vec::new(),
            delivery: crate::prompt_queue::DeliveryState::Sending,
            idempotency_key: Some(idem.clone()),
            thinking_ms: None,
            thinking_expanded: None,
            group_overrides: Vec::new(),
        });
        self.state.status = SessionStatus::Thinking;
        self.state.thinking_text.clear();
        self.state.thinking_started_at = None;
        self.state.scroll_up = 0;
        self.state.follow_bottom = true;

        if let Some(sid) = self.state.session_id.clone() {
            if self.jobs.mcp.configured && !self.jobs.mcp.initialized {
                self.jobs.mcp.waiting_for_prompt = true;
                self.enqueue_mcp_status_poll();
            }
            self.jobs
                .spawn_prompt(self.client.requester(), sid.clone(), text, Vec::new(), idem);
            crate::draft_store::clear_draft(&sid);
        } else {
            self.state.status = SessionStatus::Idle;
            if let Some(msg) = self.state.messages.last_mut() {
                msg.delivery = crate::prompt_queue::DeliveryState::Failed;
            }
            self.system_message("No active session.".into());
        }
        Ok(())
    }

    /// Execute `!cmd` / shell-mode input locally without involving the LLM.
    fn submit_local_shell(&mut self, cmd: String) -> anyhow::Result<()> {
        self.state.push_input_history(&cmd);
        // Stay in shell mode so consecutive commands are easy (Esc / empty Backspace exits).
        let display = format!("!{cmd}");
        self.state.messages.push(DisplayMessage {
            role: MessageRole::User,
            content: display,
            thinking: None,
            parts: Vec::new(),
            tool_calls: Vec::new(),
            delivery: crate::prompt_queue::DeliveryState::Sent,
            idempotency_key: None,
            thinking_ms: None,
            thinking_expanded: None,
            group_overrides: Vec::new(),
        });
        self.state.follow_bottom = true;
        self.state.scroll_up = 0;
        // The command runs on the server, in the session's workspace and under
        // its sandbox policy; the TUI must not spawn a shell itself.
        let command_text = cmd.clone();
        match self.state.session_id.clone() {
            Some(session_id) => {
                self.jobs
                    .spawn_local_shell(self.client.requester(), session_id, cmd);
            }
            None => {
                self.system_message(format!(
                    "$ {command_text} failed: no active session — the command runs on the server"
                ));
            }
        }
        Ok(())
    }

    /// Re-queue a failed steer/prompt send for later delivery (transient busy).
    /// Keeps the original text/images and marks the displayed user message as
    /// queued again so the queue pane reflects reality.
    fn requeue_failed_prompt(
        &mut self,
        session_id: &str,
        text: String,
        images: Vec<(String, String)>,
        is_current: bool,
        idempotency_key: &str,
    ) {
        let queued = crate::prompt_queue::QueuedPrompt {
            id: uuid::Uuid::new_v4().to_string(),
            session_id: session_id.to_string(),
            text: text.clone(),
            images,
            as_steer: true,
        };
        if is_current {
            self.state.prompt_queue.items.insert(0, queued);
            for msg in self.state.messages.iter_mut().filter(|m| {
                m.role == MessageRole::User && m.idempotency_key.as_deref() == Some(idempotency_key)
            }) {
                msg.delivery = crate::prompt_queue::DeliveryState::Queued;
            }
        } else if let Some(runtime) = self.state.session_runtime_states.get_mut(session_id) {
            runtime.prompt_queue.items.insert(0, queued);
            for msg in runtime.messages.iter_mut().filter(|m| {
                m.role == MessageRole::User && m.idempotency_key.as_deref() == Some(idempotency_key)
            }) {
                msg.delivery = crate::prompt_queue::DeliveryState::Queued;
            }
        }
        self.enqueue_prompt_queue_sync();
    }

    /// Periodic safety net: a queued steer may have lost the race against a
    /// goal-continuation step boundary (the turn publishes a transient Idle
    /// between steps while still holding its permit). When that happened the
    /// queue flush failed; retry here while the session looks idle.
    fn retry_queued_prompts_if_idle(&mut self) {
        if !self.state.prompt_queue.is_empty() {
            self.flush_prompt_queue_if_idle();
        }
    }

    /// The user interrupted the current turn: stop auto-sending queued prompts
    /// until they explicitly resume (new message, or Enter on an empty prompt).
    /// Without this the queue flushed on the very Idle the interrupt produced,
    /// so every Esc immediately started the next LLM request.
    fn hold_prompt_queue_after_interrupt(&mut self) {
        self.state.prompt_queue.hold();
    }

    /// Enter on an empty composer while the queue is paused: resume sending.
    /// Returns true when the key was consumed.
    fn resume_held_prompt_queue(&mut self) -> bool {
        if !self.state.prompt_queue.held
            || self.state.prompt_queue.is_empty()
            || !self.state.input.is_empty()
            || !matches!(self.state.status, SessionStatus::Idle)
        {
            return false;
        }
        self.state.prompt_queue.release();
        self.flush_prompt_queue_if_idle();
        true
    }

    fn flush_prompt_queue_if_idle(&mut self) {
        if !matches!(self.state.status, SessionStatus::Idle) {
            return;
        }
        if self.state.prompt_queue.held {
            if !self.state.prompt_queue.is_empty() && !self.state.prompt_queue.held_notified {
                self.state.prompt_queue.held_notified = true;
                self.system_message(
                    "Queued prompts are paused after the interrupt — press Enter on an \
                     empty prompt to send them, or type a new message."
                        .into(),
                );
            }
            return;
        }
        let Some(item) = self.state.prompt_queue.pop_front() else {
            return;
        };
        let Some(sid) = self.state.session_id.clone() else {
            self.state.prompt_queue.items.insert(0, item);
            return;
        };
        if item.session_id != sid {
            self.state.prompt_queue.items.insert(0, item);
            return;
        }
        let idem = uuid::Uuid::new_v4().to_string();
        if let Some(msg) = self.state.messages.iter_mut().rev().find(|m| {
            m.role == MessageRole::User
                && m.delivery == crate::prompt_queue::DeliveryState::Queued
                && m.content == item.text
        }) {
            msg.delivery = crate::prompt_queue::DeliveryState::Sending;
            msg.idempotency_key = Some(idem.clone());
        } else {
            self.state.messages.push(DisplayMessage {
                role: MessageRole::User,
                content: item.text.clone(),
                thinking: None,
                parts: Vec::new(),
                tool_calls: Vec::new(),
                delivery: crate::prompt_queue::DeliveryState::Sending,
                idempotency_key: Some(idem.clone()),
                thinking_ms: None,
                thinking_expanded: None,
                group_overrides: Vec::new(),
            });
        }
        self.state.status = SessionStatus::Thinking;
        if item.as_steer {
            // A steer-marked queue item flushed on a transient Idle (e.g. a
            // goal-continuation step boundary still holding its permit) must
            // go through the steer path, not be forced into a new turn.
            self.jobs
                .spawn_steer(self.client.requester(), sid, item.text, item.images, idem);
        } else {
            self.jobs
                .spawn_prompt(self.client.requester(), sid, item.text, item.images, idem);
        }
        self.enqueue_prompt_queue_sync();
    }

    async fn handle_slash_command(&mut self, cmd: &str) -> anyhow::Result<()> {
        self.state.slash_menu = None;

        let Some((command, args)) = parse_slash_input(cmd) else {
            return Ok(());
        };

        if command.is_empty() {
            // Bare `/` — open full menu in input
            self.state.input.set_text("/".into());
            self.state.refresh_slash_menu();
            return Ok(());
        }

        // Dynamic skill slash (`/skill:foo` or bare `/foo` mapped to a skill).
        if let Some(skill_name) = self.resolve_skill_command(&command) {
            return self.activate_skill(&skill_name, &args).await;
        }

        // Plugin-contributed commands (`/plugin:foo <args>`): expand the
        // manifest prompt template and submit as a normal user message.
        // Routes through the no-slash submission path (history, queueing,
        // paste display) without re-entering slash dispatch.
        if let Some(rendered) = self.render_plugin_command(&command, &args) {
            let history_entry = format!("/{command} {args}").trim().to_string();
            self.state.push_input_history(&history_entry);
            return self.deliver_prompt_text(rendered).await;
        }
        if command.starts_with("plugin:") {
            self.system_message(format!(
                "Unknown plugin command `{command}` — plugin not installed, \
                 disabled, or command has no prompt template."
            ));
            return Ok(());
        }

        // Resolve aliases via registry
        let resolved = find_slash_command(&command)
            .map(|c| c.name)
            .unwrap_or(command.as_str());

        match resolved {
            "yolo" | "yes" => {
                let new_mode = if self.state.permission_mode == PermissionMode::Yolo {
                    PermissionMode::Manual
                } else {
                    PermissionMode::Yolo
                };
                self.set_permission_mode_from_ui(new_mode).await;
            }
            "auto" => {
                let new_mode = if self.state.permission_mode == PermissionMode::Auto {
                    PermissionMode::Manual
                } else {
                    PermissionMode::Auto
                };
                self.set_permission_mode_from_ui(new_mode).await;
            }
            "permission" => {
                self.begin_root_picker();
                self.open_permission_picker();
            }
            "plan" => {
                let clear = args.eq_ignore_ascii_case("clear");
                let enabled = if clear { false } else { !self.state.plan_mode };
                // `/plan clear` asks the server to drop the stored plan too, so
                // a later resume cannot bring it back.
                if self.set_plan_mode_and_clear(enabled, clear).await {
                    if clear {
                        self.state.plan_document = None;
                        self.state.messages.retain(|m| m.role != MessageRole::Plan);
                    }
                    if enabled {
                        self.system_message(
                            "Plan mode ON — explore & write plan only. \
                             Source edits are denied until ExitPlanMode. \
                             Scroll locks to the full plan after it is written."
                                .into(),
                        );
                    } else if clear {
                        self.system_message("Plan mode OFF. Plan cleared.".into());
                    } else {
                        self.system_message("Plan mode OFF.".into());
                    }
                }
            }
            "exit" | "quit" | "q" => {
                self.sync_prompt_queue().await;
                self.persist_active_session_marker();
                self.state.should_quit = true;
            }
            "new" | "clear" => {
                let prev = self.state.session_id.clone();
                let prev_status = self.state.status;
                // Keep the previous turn running in the background — do not interrupt.
                if let Some(ref leaving) = prev {
                    if let Some(approval) = self.state.approval_pending.take() {
                        self.state
                            .parked_approvals
                            .insert(leaving.clone(), approval);
                    }
                    if let Some(question) = self.state.question_pending.take() {
                        self.state
                            .parked_questions
                            .insert(leaving.clone(), question);
                    }
                }
                self.state.messages.clear();
                self.state.active_assistant_message = None;
                self.state.todos.clear();
                self.state.goal = None;
                self.state.subagents = crate::subagents::SubagentStore::default();
                self.state.subagents_panel = None;
                self.state.todos_expanded = false;
                self.state.thinking_text.clear();
                self.state.thinking_started_at = None;
                self.state.plan_document = None;
                self.state.plan_scroll_to_top = false;
                // A new session starts with no `/effort` override of its own.
                self.state.thinking_effort = None;
                self.state.status = SessionStatus::Idle;
                self.state.turn_started_at = None;
                self.state.reset_context_usage_stats();
                self.state.render_cache.invalidate_all();
                self.state.transcript_layout_cache.invalidate();
                let ew = self.effective_workspace();
                let created = self
                    .client
                    .create_session_resolved(Some(&ew), Some(self.state.permission_mode))
                    .await?;
                let session_id = created.session_id.clone();
                self.adopt_created_session(&created);
                if self.state.plan_mode {
                    let _ = self.client.set_plan_mode(&session_id, true).await;
                }
                if prev.as_ref().is_some_and(|p| p != &session_id) {
                    if let Some(ref p) = prev {
                        self.link_open_sessions(p, &session_id);
                        self.state.tab_strip.ensure_tab(p, "background");
                        self.state.tab_strip.set_status(p, prev_status);
                    }
                    self.state.tab_strip.ensure_active(&session_id, "new");
                    self.system_message(
                        "New session started. Previous session remains open — Tab / ←→ to switch."
                            .into(),
                    );
                } else {
                    self.state.tab_strip.ensure_active(&session_id, "main");
                    self.system_message("New session started.".into());
                }
                self.state.status_bar.session_id = Some(session_id.clone());
                self.state.session_id = Some(session_id);
                let _ = self.refresh_workspace_sessions().await;
            }
            "sessions" | "resume" => {
                if args.is_empty() {
                    self.begin_root_picker();
                    self.open_session_picker().await?;
                } else if let Err(e) = self.resume_session(&args).await {
                    self.system_message(format!("Failed to resume: {}", e));
                }
            }
            "compact" => {
                if let Some(sid) = &self.state.session_id {
                    let params = serde_json::json!({"session_id": sid, "instruction": args});
                    // RPC returns immediately (`started: true`); completion arrives as
                    // CompactCompleted so the TUI event loop stays responsive.
                    match self.client.rpc_call("session.compact", Some(params)).await {
                        Ok(_) => {
                            self.state.status = SessionStatus::Compacting;
                            self.state.status_bar.status = SessionStatus::Compacting;
                            self.system_message("Compacting conversation…".into());
                        }
                        Err(e) => self.system_message(format!("Failed to compact: {}", e)),
                    }
                }
            }
            "undo" => {
                if args.trim().is_empty() {
                    self.open_history_edit_picker().await?;
                } else if let Ok(count) = args.trim().parse::<usize>() {
                    self.undo_turns(count.max(1)).await?;
                } else {
                    self.system_message("Usage: /undo [turn_count]".into());
                }
            }
            "timeline" | "tl" => {
                self.show_timeline().await?;
            }
            "edit" | "rerun" => {
                let fork = args.trim() == "fork";
                let last_user = self
                    .state
                    .messages
                    .iter()
                    .rev()
                    .find(|m| m.role == MessageRole::User)
                    .map(|m| m.content.clone());
                if let Some(text) = last_user {
                    self.state.input.set_text(text);
                    if fork {
                        self.system_message(
                            "Loaded last prompt — submit to continue; use /fork first to branch history".into(),
                        );
                    } else {
                        self.system_message(
                            "Loaded last prompt for edit & re-run (does not auto-truncate history; /undo then submit, or /fork)".into(),
                        );
                    }
                } else {
                    self.system_message("No prior user prompt to edit".into());
                }
            }
            "model" => {
                if args.is_empty() {
                    self.begin_root_picker();
                    self.open_model_picker().await;
                } else {
                    self.refresh_acp_agents().await;
                    match self.resolve_model_arg(&args) {
                        ModelArg::Configured(alias) | ModelArg::Acp(alias) => {
                            self.apply_model_selection(alias).await;
                        }
                        ModelArg::Ambiguous(aliases) => {
                            self.system_message(format!(
                                "'{}' matches several ACP agents ({}). Use the full alias.",
                                args.trim(),
                                aliases.join(", ")
                            ));
                        }
                        ModelArg::Unknown => {
                            self.system_message(format!(
                                "Unknown model '{}'. Use /model to pick from the list.",
                                args
                            ));
                        }
                    }
                }
            }
            "effort" | "thinking" => {
                if args.is_empty() {
                    self.begin_root_picker();
                    self.open_effort_picker();
                } else {
                    let effort = args.to_lowercase();
                    let effort = if effort == "on" {
                        "high".to_string()
                    } else {
                        effort
                    };
                    if self.state.acp_agent_name().is_some() {
                        // An external agent names its own levels; the check
                        // against them is `apply_effort_level`'s.
                        self.apply_effort_level(&effort).await;
                    } else if effort == "off" || kkagent_config::is_known_effort(&effort) {
                        self.apply_effort_level(&effort).await;
                    } else {
                        self.system_message(format!(
                            "Usage: /effort [off|{}]",
                            kkagent_config::EFFORT_LADDER.join("|")
                        ));
                    }
                }
            }
            "goal" => {
                let Some(session_id) = self.state.session_id.clone() else {
                    self.system_message("No active session.".into());
                    return Ok(());
                };
                let mut parts = args.splitn(2, char::is_whitespace);
                let sub = parts.next().unwrap_or("").trim();
                let rest = parts.next().unwrap_or("").trim();
                match sub {
                    "" | "status" => {
                        match self
                            .client
                            .rpc_call(
                                "session.goal",
                                Some(serde_json::json!({
                                    "session_id": session_id,
                                    "action": "status",
                                })),
                            )
                            .await
                        {
                            Ok(body) => {
                                if body.get("goal").and_then(|g| g.as_object()).is_none() {
                                    self.system_message("No active goal.".into());
                                } else {
                                    self.system_message(
                                        serde_json::to_string_pretty(&body).unwrap_or_default(),
                                    );
                                }
                            }
                            Err(e) => self.system_message(format!("Goal status failed: {e}")),
                        }
                    }
                    "pause" | "resume" | "cancel" => {
                        match self
                            .client
                            .rpc_call(
                                "session.goal",
                                Some(serde_json::json!({
                                    "session_id": session_id,
                                    "action": sub,
                                })),
                            )
                            .await
                        {
                            Ok(_) => {
                                self.system_message(match sub {
                                    "pause" => "Goal paused".into(),
                                    "resume" => "Goal resumed".into(),
                                    _ => "Goal cancelled".into(),
                                });
                            }
                            Err(e) => self.system_message(format!("Goal {sub} failed: {e}")),
                        }
                    }
                    "budget" => {
                        let mut budget_parts = rest.split_whitespace();
                        let unit = budget_parts.next().unwrap_or("");
                        let raw_value = budget_parts.next().unwrap_or("");
                        if unit.is_empty() || raw_value.is_empty() || budget_parts.next().is_some()
                        {
                            self.system_message(
                                "Usage: /goal budget <turns|tokens|milliseconds|seconds|minutes|hours> <positive-integer|off>"
                                    .into(),
                            );
                            return Ok(());
                        }
                        let value = if raw_value.eq_ignore_ascii_case("off")
                            || raw_value.eq_ignore_ascii_case("none")
                        {
                            serde_json::Value::Null
                        } else if let Ok(value) = raw_value.parse::<u64>() {
                            serde_json::json!(value)
                        } else {
                            self.system_message(
                                "Goal budget value must be a positive integer or off.".into(),
                            );
                            return Ok(());
                        };
                        match self
                            .client
                            .rpc_call(
                                "session.goal",
                                Some(serde_json::json!({
                                    "session_id": session_id,
                                    "action": "budget",
                                    "unit": unit,
                                    "value": value,
                                })),
                            )
                            .await
                        {
                            Ok(body) => self.system_message(
                                serde_json::to_string_pretty(&body).unwrap_or_default(),
                            ),
                            Err(e) => self.system_message(format!("Goal budget failed: {e}")),
                        }
                    }
                    "criterion" => {
                        if rest.is_empty() {
                            match self
                                .client
                                .rpc_call(
                                    "session.goal",
                                    Some(serde_json::json!({
                                        "session_id": session_id,
                                        "action": "criterion",
                                    })),
                                )
                                .await
                            {
                                Ok(body) => {
                                    let criterion = body
                                        .pointer("/goal/completion_criterion")
                                        .and_then(|v| v.as_str())
                                        .unwrap_or("");
                                    if criterion.is_empty() {
                                        self.system_message("No completion criterion.".into());
                                    } else {
                                        self.system_message(format!(
                                            "Completion criterion:\n{criterion}"
                                        ));
                                    }
                                }
                                Err(e) => {
                                    self.system_message(format!("Goal criterion failed: {e}"))
                                }
                            }
                        } else {
                            match self
                                .client
                                .rpc_call(
                                    "session.goal",
                                    Some(serde_json::json!({
                                        "session_id": session_id,
                                        "action": "criterion",
                                        "text": rest,
                                    })),
                                )
                                .await
                            {
                                Ok(_) => {
                                    self.system_message(format!("Goal criterion updated:\n{rest}"))
                                }
                                Err(e) => {
                                    self.system_message(format!("Goal criterion failed: {e}"))
                                }
                            }
                        }
                    }
                    "replace" => {
                        if rest.is_empty() {
                            self.system_message("Usage: /goal replace <objective>".into());
                        } else {
                            match self
                                .client
                                .rpc_call(
                                    "session.goal",
                                    Some(serde_json::json!({
                                        "session_id": session_id,
                                        "action": "replace",
                                        "objective": rest,
                                    })),
                                )
                                .await
                            {
                                Ok(_) => self.system_message(format!("Goal replaced: {rest}")),
                                Err(e) => self.system_message(format!("Goal replace failed: {e}")),
                            }
                        }
                    }
                    _ => {
                        let objective = if rest.is_empty() { sub } else { args.trim() };
                        match self
                            .client
                            .rpc_call(
                                "session.goal",
                                Some(serde_json::json!({
                                    "session_id": session_id,
                                    "action": "create",
                                    "objective": objective,
                                })),
                            )
                            .await
                        {
                            Ok(_) => {
                                self.system_message(format!("Goal started: {objective}"));
                            }
                            Err(e) => self.system_message(format!("Goal start failed: {e}")),
                        }
                    }
                }
            }
            "status" | "info" => {
                self.begin_root_picker();
                self.open_status_picker();
            }
            "usage" => {
                self.begin_root_picker();
                self.open_usage_picker();
            }
            "context" => {
                self.begin_root_picker();
                self.open_context_picker().await?;
            }
            "changes" => {
                self.begin_root_picker();
                self.open_changes_picker();
            }
            "doctor" => {
                self.begin_root_picker();
                self.open_doctor_picker().await?;
            }
            "mcp" => {
                self.begin_root_picker();
                self.open_mcp_manager().await?;
            }
            "tasks" | "task" | "ps" => {
                self.begin_root_picker();
                self.open_tasks_panel().await?;
            }
            "cron" => {
                let mut parts = args.split_whitespace();
                match parts.next().unwrap_or("") {
                    "" | "list" | "ls" => {
                        self.begin_root_picker();
                        self.open_cron_picker().await?;
                    }
                    "delete" | "rm" | "remove" => {
                        let Some(id) = parts.next() else {
                            self.system_message(
                                "Usage: /cron delete <id>  (or /cron to browse)".into(),
                            );
                            return Ok(());
                        };
                        match self.client.delete_cron_job(id).await {
                            Ok(_) => self.system_message(format!("Deleted cron job {id}")),
                            Err(error) => {
                                self.system_message(format!("Failed to delete cron job: {error}"))
                            }
                        }
                    }
                    other => {
                        self.system_message(format!(
                            "Unknown /cron action '{other}'. Use /cron, /cron list, or /cron delete <id>."
                        ));
                    }
                }
            }
            "agents" | "agent" => {
                self.begin_root_picker();
                self.open_agents_panel();
            }
            "init" => {
                self.state.pending_prompt = Some(
                    "Analyze this codebase and create or update AGENTS.md with project conventions, build/test commands, and important paths.".into(),
                );
            }
            "title" | "rename" => {
                if args.is_empty() {
                    let title = self
                        .state
                        .messages
                        .iter()
                        .find(|m| m.role == MessageRole::User)
                        .map(|m| m.content.chars().take(40).collect::<String>())
                        .unwrap_or_else(|| "(untitled)".into());
                    self.system_message(format!(
                        "Current title hint: {}\nUsage: /title <name>",
                        title
                    ));
                } else if let Some(sid) = &self.state.session_id {
                    let sid = sid.clone();
                    let title = args.to_string();
                    // Optimistic local update — roll back on RPC failure.
                    let prev_title = self
                        .state
                        .workspace_sessions
                        .entries
                        .iter()
                        .find(|e| e.id == sid)
                        .map(|e| e.title.clone());
                    if let Some(entry) = self
                        .state
                        .workspace_sessions
                        .entries
                        .iter_mut()
                        .find(|e| e.id == sid)
                    {
                        entry.title = title.clone();
                    }
                    self.state.tab_strip.ensure_tab(&sid, title.clone());
                    let params = serde_json::json!({"session_id": sid, "title": title});
                    match self
                        .client
                        .rpc_call("session.set_title", Some(params))
                        .await
                    {
                        Ok(_) => {
                            self.system_message(format!("Session title set to: {}", title));
                            self.enqueue_workspace_sessions_refresh();
                        }
                        Err(e) => {
                            if let Some(prev) = prev_title {
                                if let Some(entry) = self
                                    .state
                                    .workspace_sessions
                                    .entries
                                    .iter_mut()
                                    .find(|e| e.id == sid)
                                {
                                    entry.title = prev.clone();
                                }
                                self.state.tab_strip.ensure_tab(&sid, prev);
                            }
                            self.system_message(format!("Failed to set title: {}", e));
                        }
                    }
                }
            }
            "config" => {
                self.begin_root_picker();
                self.open_config_picker();
            }
            "auth" => {
                self.begin_root_picker();
                self.open_auth_picker();
            }
            "plugins" | "plugin" => {
                let plugin_args = args.trim();
                if plugin_args == "reload" {
                    match self.client.rpc_call("plugins.reload", None).await {
                        Ok(result) => self.system_message(format!(
                            "Plugins reloaded: {} plugin(s), {} MCP server(s), {} tool(s)",
                            result
                                .get("plugins")
                                .and_then(|value| value.as_u64())
                                .unwrap_or(0),
                            result
                                .get("mcp_servers")
                                .and_then(|value| value.as_u64())
                                .unwrap_or(0),
                            result
                                .get("tools")
                                .and_then(|value| value.as_u64())
                                .unwrap_or(0),
                        )),
                        Err(error) => self.system_message(format!("Plugin reload failed: {error}")),
                    }
                    return Ok(());
                }
                if plugin_args == "list" {
                    self.begin_root_picker();
                    self.open_plugins_picker().await?;
                    return Ok(());
                }
                if plugin_args == "marketplace" || plugin_args.starts_with("marketplace ") {
                    let source = plugin_args
                        .strip_prefix("marketplace")
                        .map(str::trim)
                        .filter(|value| !value.is_empty());
                    let params = source.map(|source| serde_json::json!({"source": source}));
                    match self.client.rpc_call("plugins.marketplace", params).await {
                        Ok(result) => {
                            let catalog_source = result
                                .get("source")
                                .and_then(|value| value.as_str())
                                .unwrap_or("configured marketplace");
                            let mut lines = vec![format!("Plugin marketplace: {catalog_source}")];
                            if let Some(entries) =
                                result.get("plugins").and_then(|value| value.as_array())
                            {
                                for entry in entries {
                                    let id = entry
                                        .get("id")
                                        .and_then(|value| value.as_str())
                                        .unwrap_or("plugin");
                                    let version = entry
                                        .get("version")
                                        .and_then(|value| value.as_str())
                                        .map(|value| format!(" v{value}"))
                                        .unwrap_or_default();
                                    let description = entry
                                        .get("description")
                                        .and_then(|value| value.as_str())
                                        .unwrap_or("");
                                    let status = if entry
                                        .get("updateAvailable")
                                        .and_then(|value| value.as_bool())
                                        .unwrap_or(false)
                                    {
                                        " · update available"
                                    } else if entry
                                        .get("installed")
                                        .and_then(|value| value.as_bool())
                                        .unwrap_or(false)
                                    {
                                        " · installed"
                                    } else {
                                        ""
                                    };
                                    lines.push(format!("- {id}{version}{status}: {description}"));
                                }
                            }
                            lines.push("Install with /plugins install <id>".into());
                            self.system_message(lines.join("\n"));
                        }
                        Err(error) => {
                            self.system_message(format!("Plugin marketplace failed: {error}"))
                        }
                    }
                    return Ok(());
                }
                for (command, method) in [
                    ("install", "plugins.install"),
                    ("update", "plugins.update"),
                    ("enable", "plugins.enable"),
                    ("disable", "plugins.disable"),
                    ("remove", "plugins.remove"),
                    ("info", "plugins.info"),
                ] {
                    if let Some(value) = plugin_args
                        .strip_prefix(command)
                        .filter(|rest| rest.chars().next().is_some_and(char::is_whitespace))
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                    {
                        let params = if command == "install" {
                            serde_json::json!({"source": value})
                        } else {
                            serde_json::json!({"id": value})
                        };
                        // Install/update download from the marketplace and can
                        // take a while — run in the background with a `⏳ …`
                        // transcript message instead of freezing the UI.
                        if matches!(command, "install" | "update") {
                            self.begin_plugin_job(crate::async_jobs::PluginJob {
                                method: method.into(),
                                params: Some(params),
                                id: value.to_string(),
                                action: command.into(),
                                origin: crate::async_jobs::PluginOrigin::Slash,
                            });
                            return Ok(());
                        }
                        match self.client.rpc_call(method, Some(params)).await {
                            Ok(result) if command == "info" => {
                                self.system_message(
                                    serde_json::to_string_pretty(&result)
                                        .unwrap_or_else(|_| result.to_string()),
                                );
                            }
                            Ok(result) => {
                                let id = result
                                    .get("plugin")
                                    .and_then(|plugin| plugin.get("id"))
                                    .or_else(|| result.get("id"))
                                    .and_then(|value| value.as_str())
                                    .unwrap_or(value);
                                self.system_message(format!("Plugin {command} succeeded: {id}"));
                            }
                            Err(error) => {
                                self.system_message(format!("Plugin {command} failed: {error}"));
                            }
                        }
                        return Ok(());
                    }
                }
                if !plugin_args.is_empty() {
                    self.system_message(
                        "Usage: /plugins [list|reload|marketplace [source]|install <id-or-source>|update <id>|enable <id>|disable <id>|remove <id>|info <id>]".into(),
                    );
                    return Ok(());
                }
                self.begin_root_picker();
                self.open_plugins_picker().await?;
            }
            "skills" => {
                let _ = self.refresh_skill_commands().await;
                if !args.is_empty() {
                    let mut parts = args.splitn(2, char::is_whitespace);
                    let name = parts.next().unwrap_or("").trim();
                    let skill_args = parts.next().unwrap_or("").trim();
                    if !name.is_empty() {
                        return self.activate_skill(name, skill_args).await;
                    }
                }
                self.begin_root_picker();
                self.open_skill_manager().await?;
            }
            "swarm" => match args.as_str() {
                "enter" | "on" => self.apply_swarm_action("enter").await?,
                "exit" | "off" => self.apply_swarm_action("exit").await?,
                _ => {
                    self.begin_root_picker();
                    self.open_swarm_picker();
                }
            },
            "provider" | "providers" => {
                self.begin_root_picker();
                self.open_provider_picker();
            }
            "reload" => {
                self.reload_config_from_disk().await;
            }
            "web" => {
                if args.is_empty() {
                    self.system_message("Usage: /web <query>".into());
                } else {
                    self.state.input.set_text(format!(
                        "Search the web for: {args}\nUse WebSearch then summarize."
                    ));
                    self.system_message("Queued web search prompt in input — press Enter.".into());
                }
            }
            "add-dir" | "add_dir" => {
                if args.is_empty() {
                    self.system_message("Usage: /add-dir <path>".into());
                } else if let Some(sid) = self.state.session_id.clone() {
                    // The server resolves and validates the path: it owns the
                    // filesystem (the workspace may be remote) and it is the
                    // only place allowed to widen this session's path policy.
                    match self.client.add_dir(&sid, &args).await {
                        Ok(result) => {
                            self.state.extra_dirs = result.extra_dirs.clone();
                            if result.added {
                                self.system_message(format!("Added directory: {}", result.path));
                            } else {
                                self.system_message(format!("Already granted: {}", result.path));
                            }
                        }
                        Err(error) => {
                            self.system_message(format!("Could not add directory: {error}"));
                        }
                    }
                } else {
                    self.system_message("No active session for /add-dir.".into());
                }
            }
            "btw" => {
                self.enter_btw_view();
                if args.is_empty() {
                    self.state.btw.error = None;
                } else if let Some(sid) = self.state.session_id.clone() {
                    self.replace_btw_question(sid, args).await;
                } else {
                    self.state.btw.error = Some("No active session for BTW.".into());
                }
            }
            "fork" => {
                if let Some(sid) = self.state.session_id.clone() {
                    let title = if args.is_empty() { None } else { Some(args) };
                    match self.client.fork_session(&sid, title.as_deref()).await {
                        Ok(data) => {
                            let fork_id = data
                                .get("session_id")
                                .and_then(|v| v.as_str())
                                .unwrap_or("?")
                                .to_string();
                            if fork_id != "?" {
                                self.link_open_sessions(&sid, &fork_id);
                                self.state.tab_strip.ensure_tab(&fork_id, "fork");
                            }
                            self.system_message(format!(
                                "Session forked ({fork_id}). Still in the original session; switch to the fork via Tab or /sessions."
                            ));
                            let _ = self.refresh_workspace_sessions().await;
                        }
                        Err(e) => self.system_message(format!("Failed to fork session: {e}")),
                    }
                } else {
                    self.system_message("No active session to fork".into());
                }
            }
            "search" | "find" => {
                self.state.search.open();
                if !args.is_empty() {
                    self.state.search.query = args.to_string();
                    self.refresh_search_hits().await;
                }
                self.state.slash_menu = None;
                self.state.list_picker = None;
            }
            "prompts" | "prompt" => {
                self.begin_root_picker();
                self.open_prompts_picker();
            }
            "experimental-flags" | "flags" => {
                self.begin_root_picker();
                self.open_flags_picker();
            }
            "copy" => {
                let text = self
                    .state
                    .messages
                    .iter()
                    .rev()
                    .find(|m| m.role == MessageRole::Assistant && !m.content.is_empty())
                    .map(|m| m.content.clone())
                    .unwrap_or_default();
                if text.is_empty() {
                    self.system_message("No assistant message to copy.".into());
                } else {
                    match copy_to_clipboard(&text) {
                        Ok(()) => self.system_message(format!(
                            "Copied last assistant message ({} chars) to clipboard.",
                            text.len()
                        )),
                        Err(e) => self.system_message(format!(
                            "Clipboard failed: {}. Message length: {} chars.",
                            e,
                            text.len()
                        )),
                    }
                }
            }
            "export" => {
                // Debug bundle export: zips transcript, audit trail, filtered
                // logs and the session directory for offline analysis. Runs on
                // the server — the session store, transcript DB and audit trail
                // live there, so the client only asks and renders the manifest.
                let Some(session_id) = self.state.session_id.clone() else {
                    self.system_message("No active session to export.".into());
                    return Ok(());
                };
                self.system_message("Exporting debug bundle…".into());
                let params = serde_json::json!({ "session_id": session_id });
                match self
                    .client
                    .rpc_call("sessions.export_debug_bundle", Some(params))
                    .await
                {
                    Ok(result) => self.system_message(format_debug_bundle_note(&result)),
                    Err(error) => self.system_message(format!("Export failed: {error}")),
                }
            }
            "export-md" => {
                // Full-transcript Markdown export, rendered by the server from
                // its complete message list (not this client's display window).
                let Some(session_id) = self.state.session_id.clone() else {
                    self.system_message("No active session to export.".into());
                    return Ok(());
                };
                let params = serde_json::json!({ "session_id": session_id });
                match self
                    .client
                    .rpc_call("sessions.export_markdown", Some(params))
                    .await
                {
                    Ok(result) => {
                        let path = result
                            .get("output_path")
                            .and_then(|v| v.as_str())
                            .unwrap_or("(unknown path)");
                        let count = result
                            .get("message_count")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0);
                        self.system_message(format!("Exported {count} message(s) to {path}"));
                    }
                    Err(error) => self.system_message(format!("Export failed: {error}")),
                }
            }
            "version" => {
                self.begin_root_picker();
                self.open_status_picker();
            }
            "help" | "h" | "?" => {
                self.begin_root_picker();
                self.open_help_picker();
            }
            _ => {
                if find_slash_command(&command).is_some() {
                    self.system_message(format!(
                        "/{} is recognized but not fully wired yet.",
                        command
                    ));
                } else {
                    self.system_message(format!(
                        "Unknown command: /{}. Type / for suggestions or /help.",
                        command
                    ));
                }
            }
        }
        Ok(())
    }

    fn resolve_skill_command(&self, command: &str) -> Option<String> {
        if let Some(name) = self.state.skill_command_map.get(command) {
            return Some(name.clone());
        }
        if let Some(rest) = command.strip_prefix("skill:") {
            let name = rest.trim();
            if !name.is_empty() {
                return Some(name.to_string());
            }
        }
        None
    }

    /// Expand a plugin command's prompt template with user args. Returns
    /// `None` when the command is unknown or has no template (legacy names).
    fn render_plugin_command(&self, command: &str, args: &str) -> Option<String> {
        let (_name, template) = self.state.plugin_command_templates.get(command)?;
        let template = template.as_deref()?;
        let args = args.trim();
        let parts: Vec<&str> = if args.is_empty() {
            Vec::new()
        } else {
            args.split_whitespace().collect()
        };
        let mut out = template.to_string();
        out = out.replace("{{args}}", args);
        for (index, part) in parts.iter().enumerate() {
            out = out.replace(&format!("{{{{arg{index}}}}}"), part);
        }
        Some(out)
    }

    /// Re-read the plugins' ACP agents: plugins can be enabled, disabled or
    /// reloaded after startup, and `/model` must offer what exists now. A
    /// failed call keeps the previous list.
    async fn refresh_acp_agents(&mut self) {
        if let Ok(data) = self.client.rpc_call("plugins.list", None).await {
            self.apply_plugins_list(Some(data));
        }
    }

    async fn refresh_skill_commands(&mut self) -> anyhow::Result<()> {
        let data = self.client.rpc_call("skills.list", None).await.ok();
        self.apply_skills_list(data);
        // Plugin slash commands ride along so both dynamic sources refresh
        // together (startup, /skills, /plugins reload).
        let plugins = self.client.rpc_call("plugins.list", None).await.ok();
        self.apply_plugins_list(plugins);
        Ok(())
    }

    fn apply_skills_list(&mut self, data: Option<serde_json::Value>) {
        let Some(data) = data else {
            return;
        };
        let mut pairs = Vec::new();
        if let Some(arr) = data.get("skills").and_then(|v| v.as_array()) {
            for s in arr {
                let name = s
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                if name.is_empty() {
                    continue;
                }
                let enabled = s.get("enabled").and_then(|v| v.as_bool()).unwrap_or(true);
                if !enabled {
                    continue;
                }
                let desc = s
                    .get("description")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                pairs.push((name, desc));
            }
        }
        let (commands, map) = build_skill_slash_commands(&pairs);
        self.state.skill_slash_commands = commands;
        self.state.skill_command_map = map;
    }

    /// Rebuild plugin-derived state (slash commands, ACP agents for `/model`)
    /// from a `plugins.list` RPC result. Full command definitions (with
    /// `promptTemplate`) become executable commands; legacy bare names still
    /// surface in completion with a hint.
    fn apply_plugins_list(&mut self, data: Option<serde_json::Value>) {
        let Some(data) = data else {
            return;
        };
        self.state.acp_agents = acp_agents_from_plugins_list(&data);
        let mut commands = Vec::new();
        let mut templates = std::collections::HashMap::new();
        if let Some(arr) = data.get("plugins").and_then(|v| v.as_array()) {
            for plugin in arr {
                if !plugin
                    .get("enabled")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false)
                {
                    continue;
                }
                // The server serializes `slash_commands`; `slashCommands` is the
                // manifest spelling.
                let Some(list) = plugin
                    .get("slash_commands")
                    .or_else(|| plugin.get("slashCommands"))
                    .and_then(|v| v.as_array())
                else {
                    continue;
                };
                for entry in list {
                    // Untagged enum: legacy form serializes as a bare string.
                    let (name, description, hint, template) = match entry
                        .as_str()
                        .map(|s| (s.to_string(), String::new(), None, None))
                    {
                        Some(legacy) => legacy,
                        None => (
                            entry
                                .get("name")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string(),
                            entry
                                .get("description")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string(),
                            entry
                                .get("argumentHint")
                                .and_then(|v| v.as_str())
                                .map(|s| s.to_string()),
                            entry
                                .get("promptTemplate")
                                .and_then(|v| v.as_str())
                                .map(|s| s.to_string()),
                        ),
                    };
                    if name.is_empty() {
                        continue;
                    }
                    let command = format!("plugin:{name}");
                    if let Some(template) = template {
                        templates.insert(command.clone(), (name.clone(), Some(template)));
                    }
                    commands.push(SlashSuggestion {
                        name: command.clone(),
                        description: if description.is_empty() {
                            format!("Plugin command ({name})")
                        } else {
                            description
                        },
                        argument_hint: hint,
                    });
                }
            }
        }
        self.state.plugin_slash_commands = commands;
        self.state.plugin_command_templates = templates;
    }

    async fn activate_skill(&mut self, name: &str, args: &str) -> anyhow::Result<()> {
        let Some(sid) = self.state.session_id.clone() else {
            self.system_message("No active session.".into());
            return Ok(());
        };
        // Optimistic card — server also emits SkillActivated (dedupe by name+pending).
        self.push_skill_activation(name, if args.is_empty() { None } else { Some(args) });
        self.state.status = SessionStatus::Thinking;
        self.state.follow_bottom = true;
        self.state.scroll_up = 0;

        let params = serde_json::json!({
            "session_id": sid,
            "name": name,
            "args": args,
        });
        match self.client.rpc_call("skills.activate", Some(params)).await {
            Ok(_) => {
                let _ = self.refresh_workspace_sessions().await;
            }
            Err(e) => {
                self.state.status = SessionStatus::Idle;
                // Drop optimistic card on failure.
                if let Some(last) = self.state.messages.last() {
                    if last.role == MessageRole::Skill {
                        self.state.messages.pop();
                    }
                }
                self.system_message(format!("Skill \"{name}\" failed: {e}"));
            }
        }
        Ok(())
    }

    fn push_skill_activation(&mut self, name: &str, args: Option<&str>) {
        // Avoid duplicate cards when both optimistic UI and SkillActivated arrive.
        if let Some(last) = self.state.messages.last() {
            if last.role == MessageRole::Skill {
                if let Some(DisplayPart::SkillActivation { name: n, .. }) = last.parts.first() {
                    if n == name {
                        return;
                    }
                }
            }
        }
        self.state.messages.push(DisplayMessage {
            role: MessageRole::Skill,
            content: format!("Activated skill: {name}"),
            thinking: None,
            parts: vec![DisplayPart::SkillActivation {
                name: name.to_string(),
                args: args.map(str::to_string).filter(|s| !s.trim().is_empty()),
            }],
            tool_calls: Vec::new(),
            delivery: crate::prompt_queue::DeliveryState::Sent,
            idempotency_key: None,
            thinking_ms: None,
            thinking_expanded: None,
            group_overrides: Vec::new(),
        });
    }

    async fn handle_search_key(&mut self, key: KeyEvent) -> anyhow::Result<()> {
        match key.code {
            KeyCode::Esc => {
                self.state.search.close();
                self.state.highlight_message = None;
            }
            KeyCode::Enter => {
                if let Some(hit) = self.state.search.current().cloned() {
                    if let Some(session_id) = hit.session_id.clone() {
                        self.state.search.close();
                        self.state.highlight_message = None;
                        self.resume_session(&session_id).await?;
                        self.system_message(format!(
                            "Opened session from search · {}",
                            hit.title.as_deref().unwrap_or(session_id.as_str())
                        ));
                    } else {
                        self.state.highlight_message = Some(hit.message_index);
                        self.state.follow_bottom = false;
                        // Jump roughly toward the selected message.
                        let n = self.state.messages.len().max(1);
                        let from_end = n.saturating_sub(hit.message_index + 1);
                        let approx_lines = (from_end as u16).saturating_mul(6);
                        self.state.scroll_up = approx_lines.min(self.state.max_scroll_up());
                        self.state.search.close();
                    }
                }
            }
            KeyCode::Tab if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.state.search.toggle_scope();
                self.refresh_search_hits().await;
            }
            KeyCode::Up | KeyCode::BackTab => {
                self.state.search.prev();
                if let Some(hit) = self.state.search.current() {
                    if hit.session_id.is_none() {
                        self.state.highlight_message = Some(hit.message_index);
                    }
                }
            }
            KeyCode::Down | KeyCode::Tab => {
                self.state.search.next();
                if let Some(hit) = self.state.search.current() {
                    if hit.session_id.is_none() {
                        self.state.highlight_message = Some(hit.message_index);
                    }
                }
            }
            KeyCode::Backspace => {
                self.state.search.query.pop();
                self.refresh_search_hits().await;
            }
            KeyCode::Char(c)
                if !key.modifiers.contains(KeyModifiers::CONTROL)
                    && !key.modifiers.contains(KeyModifiers::ALT) =>
            {
                self.state.search.query.push(c);
                self.refresh_search_hits().await;
            }
            _ => {}
        }
        Ok(())
    }

    async fn refresh_search_hits(&mut self) {
        use crate::search::{parse_search_query, SearchHit, SearchScope};
        match self.state.search.scope {
            SearchScope::Local => {
                let msgs = self.state.messages.clone();
                self.state.search.recompute(&msgs);
            }
            SearchScope::Global => {
                let (needle, title, tool) = parse_search_query(&self.state.search.query);
                if needle.is_empty() && title.is_none() && tool.is_none() {
                    self.state.search.hits.clear();
                    self.state.search.selected = 0;
                    return;
                }
                let mut params = serde_json::json!({
                    "query": needle,
                    "limit": 40,
                });
                if let Some(title) = title {
                    params["title"] = serde_json::Value::String(title);
                }
                if let Some(tool) = tool {
                    params["tool_name"] = serde_json::Value::String(tool);
                }
                match self.client.rpc_call("sessions.search", Some(params)).await {
                    Ok(value) => {
                        let hits = value
                            .get("hits")
                            .and_then(|v| v.as_array())
                            .into_iter()
                            .flatten()
                            .enumerate()
                            .map(|(i, hit)| SearchHit {
                                message_index: i,
                                preview: hit
                                    .get("preview")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("")
                                    .to_string(),
                                role: hit
                                    .get("role")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("?")
                                    .to_string(),
                                session_id: hit
                                    .get("session_id")
                                    .and_then(|v| v.as_str())
                                    .map(str::to_string),
                                title: hit
                                    .get("title")
                                    .and_then(|v| v.as_str())
                                    .filter(|s| !s.is_empty())
                                    .map(str::to_string),
                            })
                            .collect();
                        self.state.search.apply_global_hits(hits);
                    }
                    Err(error) => {
                        self.state.search.hits.clear();
                        self.state.search.selected = 0;
                        self.system_message(format!("Search failed: {error}"));
                    }
                }
            }
        }
    }

    fn system_message(&mut self, content: String) {
        self.state.messages.push(DisplayMessage {
            role: MessageRole::System,
            content,
            thinking: None,
            parts: Vec::new(),
            tool_calls: Vec::new(),
            delivery: crate::prompt_queue::DeliveryState::Sent,
            idempotency_key: None,
            thinking_ms: None,
            thinking_expanded: None,
            group_overrides: Vec::new(),
        });
    }

    /// Marker prefix for in-transcript plugin job loading notices.
    const PLUGIN_JOB_LOADING_PREFIX: &str = "⏳ ";

    /// Spawn a background plugin job and surface a `⏳ Installing plugin x …`
    /// system message in the transcript while it runs; the message is replaced
    /// in place by the outcome when `apply_plugin_action_result` fires.
    fn begin_plugin_job(&mut self, job: crate::async_jobs::PluginJob) {
        self.system_message(format!(
            "{}{} …",
            Self::PLUGIN_JOB_LOADING_PREFIX,
            job.notice_label()
        ));
        self.state.follow_bottom = true;
        self.state.scroll_up = 0;
        self.jobs.spawn_plugin_action(self.client.requester(), job);
    }

    /// Replace the `⏳ …` loading message for a finished plugin job with the
    /// final outcome text (falls back to appending when the transcript no
    /// longer holds the loading message, e.g. after a clear). Any other
    /// dangling loading message from a superseded job is marked cancelled so
    /// it never reads as stuck.
    fn finish_plugin_message(&mut self, loading_text: &str, final_text: String) {
        let mut replaced = false;
        for message in self.state.messages.iter_mut().rev() {
            if message.role != MessageRole::System
                || !message.content.starts_with(Self::PLUGIN_JOB_LOADING_PREFIX)
            {
                continue;
            }
            if !replaced && message.content == loading_text {
                message.content = final_text.clone();
                replaced = true;
            } else if replaced && !message.content.ends_with(" (cancelled)") {
                message.content.push_str(" (cancelled)");
            }
        }
        if !replaced {
            self.system_message(final_text);
        }
        self.state.follow_bottom = true;
        self.state.scroll_up = 0;
    }

    fn update_llm_retry_message(
        &mut self,
        retry_number: u32,
        reason: &str,
        wait_seconds: u64,
        remaining_seconds: u64,
        initial: bool,
    ) {
        let prefix = format!("↻ LLM retry #{retry_number}");
        let reason = reason.trim();
        let content = if remaining_seconds > 0 {
            format!("{prefix} in {remaining_seconds}s (wait {wait_seconds}s) · {reason}")
        } else {
            format!("{prefix} now · {reason}")
        };
        if !initial {
            if let Some(message) = self.state.messages.iter_mut().rev().find(|message| {
                message.role == MessageRole::System && message.content.starts_with(&prefix)
            }) {
                message.content = content;
                self.state.follow_bottom = true;
                self.state.scroll_up = 0;
                return;
            }
        }
        self.system_message(content);
        self.state.follow_bottom = true;
        self.state.scroll_up = 0;
    }

    fn clear_pending_interactions(&mut self) {
        self.state.approval_pending = None;
        self.state.approval_queue.clear();
        self.state.question_pending = None;
        self.state.btw_hid_approval = false;
    }

    /// Precondition: `approval_pending` was just emptied because the server no
    /// longer waits on it. Surface the next queued approval, or fall back from
    /// the stale `WaitingApproval` status to whatever the session is doing.
    fn settle_after_approval_removed(&mut self) {
        if let Some(mut next) = self.state.approval_queue.pop_front() {
            // BTW owns the surface: keep the next modal folded until it exits.
            next.hidden = self.state.btw_hid_approval;
            self.state.approval_pending = Some(next);
            self.state.status = SessionStatus::WaitingApproval;
            return;
        }
        self.state.btw_hid_approval = false;
        if self.state.status == SessionStatus::WaitingApproval {
            self.state.status = if self.state.question_pending.is_some() {
                SessionStatus::WaitingQuestion
            } else {
                SessionStatus::Thinking
            };
        }
    }

    /// Drop approvals gated on `tool_call_id`: its result means the server is
    /// no longer waiting (timed out, answered by another client, interrupted).
    /// A stale modal would otherwise swallow Enter forever and hide every
    /// later approval or question queued behind it.
    fn drop_approvals_for_tool_call(&mut self, tool_call_id: &str) {
        if tool_call_id.is_empty() {
            return;
        }
        self.state
            .approval_queue
            .retain(|queued| queued.tool_call_id != tool_call_id);
        if self
            .state
            .approval_pending
            .as_ref()
            .is_some_and(|pending| pending.tool_call_id == tool_call_id)
        {
            self.state.approval_pending = None;
            self.settle_after_approval_removed();
        }
    }

    async fn respond_approval_choice(
        &mut self,
        choice: ApprovalChoice,
        feedback: Option<String>,
    ) -> anyhow::Result<()> {
        let Some(mut approval) = self.state.approval_pending.take() else {
            return Ok(());
        };
        let Some(sid) = self.state.session_id.clone() else {
            self.system_message("No session for approval.".into());
            return Ok(());
        };

        let feedback = feedback.and_then(|f| {
            let t = f.trim().to_string();
            if t.is_empty() {
                None
            } else {
                Some(t)
            }
        });
        if choice.requires_feedback && feedback.is_none() {
            approval.feedback_mode = true;
            self.state.approval_pending = Some(approval);
            self.jobs.push_info("请先输入修改意见，再按 Enter 提交");
            return Ok(());
        }
        let revising_plan = approval.is_plan_review && choice.requires_feedback;
        let resumed_plan_review = approval.resumed_plan_review;
        // Keep typed revision feedback so an expired approval does not eat it.
        let stale_feedback = feedback.clone().filter(|_| choice.requires_feedback);
        let response = kkagent_protocol::ApprovalResponse {
            approval_id: approval.approval_id.clone(),
            decision: choice.decision,
            scope: choice.scope,
            feedback,
            selected_label: Some(choice.selected_label.clone()),
        };
        let result = if resumed_plan_review {
            let mut params = serde_json::to_value(response)?;
            params["session_id"] = sid.clone().into();
            self.client
                .rpc_call("session.resolve_pending_plan_review", Some(params))
                .await
                .map(Some)
        } else {
            self.client
                .respond_approval(&sid, response)
                .await
                .map(|()| None)
        };

        if let Err(e) = result {
            let message = e.to_string();
            if kkagent_protocol::is_stale_approval_error(&message) {
                // The server stopped waiting on this approval (timeout,
                // another client, interrupt). Restoring it would trap every
                // later Enter on a prompt that can never be answered.
                self.state
                    .approval_queue
                    .retain(|queued| queued.approval_id != approval.approval_id);
                self.settle_after_approval_removed();
                let mut notice = String::from("该确认已过期（服务端已超时或已处理），已关闭");
                if let Some(text) = stale_feedback {
                    if self.state.input.is_empty() {
                        self.state.input.set_text(text);
                        notice.push_str("，修改意见已放回输入框");
                    }
                }
                self.jobs.push_info(notice);
                self.system_message(format!("Approval expired: {message}"));
            } else {
                // Transient failure: restore the panel so the user can retry.
                self.state.approval_pending = Some(approval);
                self.jobs.push_info(format!("审批提交失败: {message}"));
                self.system_message(format!("Approval failed: {}", message));
            }
        } else {
            let resumed_result = result.ok().flatten();
            if let Some(plan_mode) = resumed_result
                .as_ref()
                .and_then(|value| value.get("plan_mode"))
                .and_then(|value| value.as_bool())
            {
                self.state.on_plan_mode_changed(plan_mode);
            }
            if revising_plan {
                self.state.dismiss_plan_focus();
                self.jobs.push_info("修改意见已提交，正在更新计划…");
            }
            if let Some(next) = self.state.approval_queue.pop_front() {
                self.state.approval_pending = Some(next);
                self.state.status = SessionStatus::WaitingApproval;
            } else {
                self.state.status = if resumed_result.as_ref().is_some_and(|value| {
                    !value
                        .get("turn_started")
                        .and_then(|started| started.as_bool())
                        .unwrap_or(false)
                }) {
                    SessionStatus::Idle
                } else {
                    SessionStatus::Thinking
                };
            }
        }
        Ok(())
    }

    fn handle_question_key(&mut self, key: KeyEvent) -> anyhow::Result<()> {
        let Some(ref mut q) = self.state.question_pending else {
            return Ok(());
        };
        if q.submitting {
            if key.code == KeyCode::Esc && self.state.status != SessionStatus::Cancelling {
                if let Some(sid) = self.state.session_id.clone() {
                    self.jobs.spawn_rpc(
                        self.client.requester(),
                        crate::async_jobs::JobChannel::Interrupt,
                        "session.interrupt",
                        Some(serde_json::json!({"session_id": sid, "source": "tui-esc"})),
                        None,
                        false,
                    );
                    self.state.prompt_queue.hold();
                    self.state.status = SessionStatus::Cancelling;
                }
            }
            return Ok(());
        }
        let n = q.options.len();
        let free_row = if q.allow_free_text { 1 } else { 0 };
        let max_row = n.saturating_add(free_row).saturating_sub(1);

        match key.code {
            KeyCode::Esc => {
                self.respond_question(true);
            }
            KeyCode::Up if q.selected > 0 => {
                q.selected -= 1;
            }
            KeyCode::Down if q.selected < max_row => {
                q.selected += 1;
            }
            KeyCode::Char(' ') if q.selected < n && q.allow_multiple => {
                if let Some(t) = q.toggled.get_mut(q.selected) {
                    *t = !*t;
                }
            }
            KeyCode::Enter => {
                if !q.allow_multiple && q.selected < n {
                    q.toggled.fill(false);
                    if let Some(t) = q.toggled.get_mut(q.selected) {
                        *t = true;
                    }
                }
                if q.allow_multiple
                    && q.selected < n
                    && !q.toggled.iter().any(|t| *t)
                    && q.free_text.trim().is_empty()
                {
                    // Require at least one selection or free text for multi.
                    return Ok(());
                }
                self.respond_question(false);
            }
            KeyCode::Char(c)
                if q.allow_free_text
                    && q.selected >= n
                    && !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                q.free_text.push(c);
            }
            KeyCode::Backspace if q.allow_free_text && q.selected >= n => {
                q.free_text.pop();
            }
            KeyCode::Char(c)
                if ('1'..='9').contains(&c)
                    && n > 0
                    && !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                let idx = (c as u8 - b'1') as usize;
                if idx < n {
                    if q.allow_multiple {
                        q.selected = idx;
                        if let Some(t) = q.toggled.get_mut(idx) {
                            *t = !*t;
                        }
                    } else {
                        q.selected = idx;
                        q.toggled.iter_mut().for_each(|t| *t = false);
                        if let Some(t) = q.toggled.get_mut(idx) {
                            *t = true;
                        }
                        self.respond_question(false);
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn respond_question(&mut self, cancelled: bool) {
        let Some(sid) = self.state.session_id.clone() else {
            self.system_message("No session for question.".into());
            return;
        };
        let Some(q) = self.state.question_pending.as_mut() else {
            return;
        };
        if q.submitting {
            return;
        }
        let selected_option_ids = q
            .options
            .iter()
            .zip(q.toggled.iter())
            .filter_map(|((id, _), on)| if *on { Some(id.clone()) } else { None })
            .collect();
        let free_text = q.free_text.trim();
        let response = kkagent_protocol::QuestionResponse {
            question_id: q.question_id.clone(),
            selected_option_ids,
            free_text: (!free_text.is_empty()).then(|| free_text.to_string()),
            cancelled,
        };
        q.submitting = true;
        self.state.quit_confirm = false;
        self.jobs
            .spawn_question_reply(self.client.requester(), sid, response);
    }

    fn apply_question_reply(
        &mut self,
        session_id: &str,
        response: kkagent_protocol::QuestionResponse,
        result: Result<(), String>,
    ) {
        let is_current = self.state.session_id.as_deref() == Some(session_id);
        let pending = if is_current {
            self.state.question_pending.as_mut()
        } else {
            self.state.parked_questions.get_mut(session_id)
        };
        let Some(question) = pending.filter(|q| q.question_id == response.question_id) else {
            return;
        };
        if let Err(error) = result {
            question.submitting = false;
            let message = format!("Question reply failed ({session_id}): {error}");
            if is_current {
                self.system_message(message.clone());
            }
            self.jobs.push_error(None, None, message, false, 0);
            return;
        }
        let mut parts: Vec<&str> = question
            .options
            .iter()
            .filter(|(id, _)| response.selected_option_ids.contains(id))
            .map(|(_, label)| label.as_str())
            .collect();
        if let Some(free_text) = response.free_text.as_deref() {
            parts.push(free_text);
        }
        let preview: String = parts.join(", ").chars().take(80).collect();
        let status = if response.cancelled {
            SessionStatus::Cancelling
        } else {
            SessionStatus::Thinking
        };
        if is_current {
            self.state.question_pending = None;
            if !response.cancelled {
                self.system_message(format!("Answered: {preview}"));
            }
            // Events may have already advanced the turn before its reply arrives.
            if self.state.status == SessionStatus::WaitingQuestion {
                self.state.status = status;
            }
        } else {
            self.state.parked_questions.remove(session_id);
            if let Some(runtime) = self.state.session_runtime_states.get_mut(session_id) {
                if runtime.status == SessionStatus::WaitingQuestion {
                    runtime.status = status;
                }
            }
        }
        let status = if is_current {
            self.state.status
        } else {
            status
        };
        for tab in &mut self.state.tab_strip.tabs {
            if tab.id == session_id && tab.status == SessionStatus::WaitingQuestion {
                tab.status = status;
            }
        }
        for entry in &mut self.state.workspace_sessions.entries {
            if entry.id == session_id && entry.status == SessionStatus::WaitingQuestion {
                entry.status = status;
            }
        }
    }

    fn handle_server_event(&mut self, frame: Frame) {
        if let Frame::Event {
            event: event_name,
            data,
            ..
        } = frame
        {
            if event_name == "mcp.status" {
                self.jobs.apply_mcp_status(&data);
                return;
            }
            if let Ok(evt) = serde_json::from_value::<AgentEvent>(data) {
                let evt_sid = evt.session_id().to_string();
                let is_current = self.state.session_id.as_deref() == Some(evt_sid.as_str());
                self.state.event_router.on_event(
                    &evt,
                    &mut self.state.tab_strip,
                    &mut self.state.status_bar,
                    self.state.session_id.as_deref(),
                );

                // BTW is a single toggleable surface. Only events from its
                // current owner may update it; stale events from a replaced
                // conversation are ignored.
                match &evt {
                    AgentEvent::BtwDelta {
                        session_id,
                        agent_id,
                        text,
                    } if self.state.btw.current_session_id.as_deref()
                        == Some(session_id.as_str())
                        && self.state.btw.current_agent_id.as_deref()
                            == Some(agent_id.as_str()) =>
                    {
                        self.state.btw.append_delta(text);
                        return;
                    }
                    AgentEvent::BtwThinkingDelta {
                        session_id,
                        agent_id,
                        text,
                    } if self.state.btw.current_session_id.as_deref()
                        == Some(session_id.as_str())
                        && self.state.btw.current_agent_id.as_deref()
                            == Some(agent_id.as_str()) =>
                    {
                        self.state.btw.append_thinking_delta(text);
                        return;
                    }
                    AgentEvent::BtwRetry {
                        session_id,
                        agent_id,
                        retry_number,
                        reason,
                        remaining_seconds,
                        ..
                    } if self.state.btw.current_session_id.as_deref()
                        == Some(session_id.as_str())
                        && self.state.btw.current_agent_id.as_deref()
                            == Some(agent_id.as_str()) =>
                    {
                        self.state
                            .btw
                            .update_retry(*retry_number, reason, *remaining_seconds);
                        return;
                    }
                    AgentEvent::BtwEnd {
                        session_id,
                        agent_id,
                        error,
                    } if self.state.btw.current_session_id.as_deref()
                        == Some(session_id.as_str())
                        && self.state.btw.current_agent_id.as_deref()
                            == Some(agent_id.as_str()) =>
                    {
                        self.state.btw.finish(error.clone());
                        return;
                    }
                    AgentEvent::BtwDelta { .. }
                    | AgentEvent::BtwThinkingDelta { .. }
                    | AgentEvent::BtwRetry { .. }
                    | AgentEvent::BtwEnd { .. } => return,
                    _ => {}
                }

                if !is_current {
                    match &evt {
                        AgentEvent::ApprovalRequested { request, .. } => {
                            let pending = pending_approval_from_request(request, false);
                            self.state.parked_approvals.insert(evt_sid.clone(), pending);
                            self.state.tab_strip.ensure_tab(&evt_sid, "needs approval");
                            self.state
                                .tab_strip
                                .set_status(&evt_sid, SessionStatus::WaitingApproval);
                            self.state.tab_strip.mark_dirty(&evt_sid, true);
                        }
                        AgentEvent::QuestionAsked { question, .. } => {
                            let options: Vec<(String, String)> = question
                                .options
                                .iter()
                                .map(|o| (o.id.clone(), o.label.clone()))
                                .collect();
                            let toggled = vec![false; options.len()];
                            self.state.parked_questions.insert(
                                evt_sid.clone(),
                                PendingQuestion {
                                    question_id: question.question_id.clone(),
                                    text: question.text.clone(),
                                    options,
                                    allow_free_text: question.allow_free_text,
                                    allow_multiple: question.allow_multiple,
                                    selected: 0,
                                    toggled,
                                    free_text: String::new(),
                                    submitting: false,
                                },
                            );
                            self.state.tab_strip.ensure_tab(&evt_sid, "needs question");
                            self.state
                                .tab_strip
                                .set_status(&evt_sid, SessionStatus::WaitingQuestion);
                            self.state.tab_strip.mark_dirty(&evt_sid, true);
                        }
                        AgentEvent::Error { message, .. } => {
                            self.state.parked_approvals.remove(&evt_sid);
                            self.state.parked_questions.remove(&evt_sid);
                            self.state
                                .tab_strip
                                .set_status(&evt_sid, SessionStatus::Idle);
                            if message != "Interrupted" {
                                self.state.tab_strip.mark_dirty(&evt_sid, true);
                            }
                            if message.starts_with("Interrupted") {
                                // Same rule as the active session: an interrupted
                                // turn must not auto-send its queued prompts.
                                if let Some(runtime) =
                                    self.state.session_runtime_states.get_mut(&evt_sid)
                                {
                                    runtime.prompt_queue.hold();
                                }
                            }
                        }
                        AgentEvent::LlmRetry { initial: true, .. } => {
                            self.state.tab_strip.mark_dirty(&evt_sid, true);
                        }
                        AgentEvent::CompactCompleted { .. } => {
                            self.state.tab_strip.mark_dirty(&evt_sid, true);
                        }
                        AgentEvent::ToolResult { tool_call_id, .. }
                            if self
                                .state
                                .parked_approvals
                                .get(&evt_sid)
                                .is_some_and(|parked| &parked.tool_call_id == tool_call_id) =>
                        {
                            self.state.parked_approvals.remove(&evt_sid);
                        }
                        AgentEvent::TurnEnd { .. } => {
                            self.state.parked_approvals.remove(&evt_sid);
                            self.state.parked_questions.remove(&evt_sid);
                            self.state
                                .tab_strip
                                .set_status(&evt_sid, SessionStatus::Idle);
                        }
                        _ => {}
                    }
                    if !matches!(
                        &evt,
                        AgentEvent::ApprovalRequested { .. }
                            | AgentEvent::QuestionAsked { .. }
                            | AgentEvent::Heartbeat { .. }
                    ) {
                        self.queue_background_session_event(evt_sid, evt);
                    }
                    return;
                }

                match evt {
                    AgentEvent::BtwDelta { .. }
                    | AgentEvent::BtwThinkingDelta { .. }
                    | AgentEvent::BtwRetry { .. }
                    | AgentEvent::BtwEnd { .. } => unreachable!("BTW events handled above"),
                    AgentEvent::SteerInput {
                        text,
                        idempotency_key,
                        ..
                    } => {
                        let mut found = false;
                        if let Some(key) = idempotency_key.as_deref() {
                            for message in self.state.messages.iter_mut().filter(|message| {
                                message.role == MessageRole::User
                                    && message.idempotency_key.as_deref() == Some(key)
                            }) {
                                message.delivery = crate::prompt_queue::DeliveryState::Sent;
                                found = true;
                            }
                        }
                        if !found {
                            self.state.messages.push(DisplayMessage {
                                role: MessageRole::User,
                                content: text,
                                thinking: None,
                                parts: Vec::new(),
                                tool_calls: Vec::new(),
                                delivery: crate::prompt_queue::DeliveryState::Sent,
                                idempotency_key,
                                thinking_ms: None,
                                thinking_expanded: None,
                                group_overrides: Vec::new(),
                            });
                        }
                        self.state.follow_bottom = true;
                        self.state.scroll_up = 0;
                    }
                    AgentEvent::MessageDelta { text, .. } => {
                        let (pending_thinking, pending_thinking_ms) =
                            self.state.take_pending_thinking();

                        if let Some(message) = self
                            .state
                            .active_assistant_message
                            .and_then(|index| self.state.messages.get_mut(index))
                            .filter(|message| message.role == MessageRole::Assistant)
                        {
                            message.attach_thinking(pending_thinking, pending_thinking_ms);
                            message.append_assistant_text(&text);
                            return;
                        }
                        let mut msg =
                            DisplayMessage::assistant(pending_thinking, pending_thinking_ms);
                        msg.append_assistant_text(&text);
                        self.state.messages.push(msg);
                        self.state.active_assistant_message =
                            Some(self.state.messages.len().saturating_sub(1));
                    }
                    AgentEvent::ThinkingDelta { text, .. } => {
                        if self.state.thinking_text.is_empty() {
                            self.state.thinking_started_at = Some(std::time::Instant::now());
                        }
                        self.state.thinking_text.push_str(&text);
                    }
                    AgentEvent::ToolCall {
                        tool_call_id,
                        tool_name,
                        input,
                        ..
                    } => {
                        self.state.last_tool_name = Some(tool_name.clone());
                        let summary = summarize_tool_input(&input);
                        let (pending_thinking, pending_thinking_ms) =
                            self.state.take_pending_thinking();
                        let tc = DisplayToolCall {
                            id: tool_call_id,
                            started_at: Some(std::time::Instant::now()),
                            stopping: false,
                            queued_behind: None,
                            name: tool_name,
                            input_summary: summary,
                            output: None,
                            is_error: false,
                            changes: Vec::new(),
                            collapsed: !self.state.tool_output_expanded,
                            user_overridden: false,
                        };
                        if let Some(message) = self
                            .state
                            .active_assistant_message
                            .and_then(|index| self.state.messages.get_mut(index))
                            .filter(|message| message.role == MessageRole::Assistant)
                        {
                            message.attach_thinking(pending_thinking, pending_thinking_ms);
                            message.push_tool(tc);
                            return;
                        }
                        let mut msg =
                            DisplayMessage::assistant(pending_thinking, pending_thinking_ms);
                        msg.push_tool(tc);
                        self.state.messages.push(msg);
                        self.state.active_assistant_message =
                            Some(self.state.messages.len().saturating_sub(1));
                    }
                    AgentEvent::ToolExecutionStatus {
                        tool_call_id,
                        status,
                        queued_behind,
                        ..
                    } => {
                        if let Some(tc) = self
                            .state
                            .messages
                            .iter_mut()
                            .rev()
                            .find_map(|message| message.find_tool_by_id_mut(&tool_call_id))
                        {
                            if status == "queued" {
                                tc.queued_behind = queued_behind;
                            } else {
                                tc.queued_behind = None;
                                if tc.started_at.is_none() {
                                    tc.started_at = Some(std::time::Instant::now());
                                }
                            }
                        }
                    }
                    AgentEvent::ToolResult {
                        tool_call_id,
                        tool_name,
                        output,
                        is_error,
                        changes,
                        ..
                    } => {
                        // The gated tool finished, so any approval modal for it
                        // is stale (e.g. the 900s approval timeout elapsed).
                        self.drop_approvals_for_tool_call(&tool_call_id);
                        // A steer user message may now be the transcript tail;
                        // update the assistant tool call by id instead of only
                        // inspecting the final display message.
                        if let Some(tc) = self.state.messages.iter_mut().rev().find_map(|message| {
                            message.find_tool_for_result_mut(&tool_call_id, &tool_name)
                        }) {
                            tc.output = Some(output);
                            tc.is_error = is_error;
                            tc.changes = changes;
                            tc.stopping = false;
                            tc.queued_behind = None;
                            if is_error {
                                tc.collapsed = false;
                            }
                        }
                    }
                    AgentEvent::StatusUpdate { status, .. } => {
                        self.state.status = status;
                        if matches!(status, SessionStatus::Idle) {
                            self.flush_prompt_queue_if_idle();
                        }
                    }
                    AgentEvent::Heartbeat { .. } => {}
                    AgentEvent::LlmRetry {
                        retry_number,
                        reason,
                        wait_seconds,
                        remaining_seconds,
                        initial,
                        ..
                    } => {
                        self.update_llm_retry_message(
                            retry_number,
                            &reason,
                            wait_seconds,
                            remaining_seconds,
                            initial,
                        );
                    }
                    AgentEvent::ApprovalRequested { request, .. } => {
                        let is_plan_review = request.tool_name == "ExitPlanMode"
                            || request
                                .tool_input_display
                                .as_ref()
                                .and_then(|d| d.get("kind"))
                                .and_then(|v| v.as_str())
                                == Some("plan_review");
                        if is_plan_review {
                            if let Some(display) = request.tool_input_display.as_ref() {
                                if let Some(plan) = display.get("plan").and_then(|v| v.as_str()) {
                                    let path = display
                                        .get("path")
                                        .and_then(|v| v.as_str())
                                        .unwrap_or("")
                                        .to_string();
                                    if !plan.trim().is_empty() {
                                        self.state.apply_plan_document(path, plan.to_string());
                                    }
                                }
                            }
                        }
                        let pending = pending_approval_from_request(&request, false);
                        let duplicate = self
                            .state
                            .approval_pending
                            .iter()
                            .chain(self.state.approval_queue.iter())
                            .any(|known| known.approval_id == pending.approval_id);
                        if duplicate {
                            // Replayed request (resume + live event): already shown.
                        } else if self.state.approval_pending.is_some() {
                            self.state.approval_queue.push_back(pending);
                            self.system_message(format!(
                                "Approval queued ({} waiting).",
                                self.state.approval_queue.len()
                            ));
                        } else {
                            self.state.approval_pending = Some(pending);
                            self.state.status = SessionStatus::WaitingApproval;
                        }
                    }
                    AgentEvent::QuestionAsked { question, .. } => {
                        let options: Vec<(String, String)> = question
                            .options
                            .into_iter()
                            .map(|o| (o.id, o.label))
                            .collect();
                        let toggled = vec![false; options.len()];
                        let pending = PendingQuestion {
                            question_id: question.question_id,
                            text: question.text,
                            options,
                            allow_free_text: question.allow_free_text,
                            allow_multiple: question.allow_multiple,
                            selected: 0,
                            toggled,
                            free_text: String::new(),
                            submitting: false,
                        };
                        self.state.question_pending = Some(pending);
                        self.state.status = SessionStatus::WaitingQuestion;
                    }
                    AgentEvent::UsageUpdate {
                        usage,
                        context,
                        context_window,
                        steps,
                        turns,
                        by_model,
                        totals,
                        ..
                    } => {
                        if let Some(window) = context_window {
                            self.state.context_window = Some(window);
                        }
                        // `usage` is per-call; session totals accumulate across
                        // calls so cost/usage reflects the whole session.
                        // Context indicator = full prompt actually sent (cache
                        // tokens included via provider-aware helper) + output.
                        self.state.approx_tokens = usage.context_size();
                        // Latest-request snapshot for /usage and the footer
                        // cache indicator — without this the "Latest request"
                        // section goes stale until the next session switch.
                        self.state.last_step_usage = Some(usage.clone());
                        let s = &mut self.state.usage_session;
                        // Prefer the server's cumulative totals: they include
                        // delegated (subagent) spend, which the client cannot
                        // see by summing per-call events. Accumulating by hand
                        // stays as the fallback for an older server.
                        match totals {
                            Some(totals) => {
                                s.input_tokens = totals.input_tokens;
                                s.output_tokens = totals.output_tokens;
                                s.cache_creation_tokens = totals.cache_creation_input_tokens;
                                s.cache_read_tokens = totals.cache_read_input_tokens;
                            }
                            None => {
                                s.input_tokens = s.input_tokens.saturating_add(usage.input_tokens);
                                s.output_tokens =
                                    s.output_tokens.saturating_add(usage.output_tokens);
                                s.cache_creation_tokens = s
                                    .cache_creation_tokens
                                    .saturating_add(usage.cache_creation_input_tokens);
                                s.cache_read_tokens = s
                                    .cache_read_tokens
                                    .saturating_add(usage.cache_read_input_tokens);
                            }
                        }
                        // Track the provider's input semantics across calls so
                        // session-level ratios use the right denominator
                        // (Anthropic pure-read totals would otherwise inflate
                        // past 100% via the None heuristic).
                        if usage.input_includes_cache.is_some() {
                            s.input_includes_cache = usage.input_includes_cache;
                        }
                        s.steps = steps;
                        s.turns = turns;
                        // Server-authoritative per-model/per-location totals
                        // replace the local copy wholesale.
                        self.state.usage_by_model =
                            by_model.into_iter().fold(BTreeMap::new(), |mut acc, e| {
                                acc.insert((e.model.clone(), e.location.clone()), e);
                                acc
                            });
                        if let Some(ctx) = context {
                            self.state.context_breakdown = Some(ctx);
                        }
                        self.state.usage_turns.push(TurnUsageSample {
                            model: self.state.model_alias.clone(),
                            input_tokens: usage.input_tokens,
                            output_tokens: usage.output_tokens,
                            cache_creation_tokens: usage.cache_creation_input_tokens,
                            cache_read_tokens: usage.cache_read_input_tokens,
                            input_includes_cache: usage.input_includes_cache,
                            duration_ms: self
                                .state
                                .turn_started_at
                                .map(|t| t.elapsed().as_millis() as u64)
                                .unwrap_or(0),
                        });
                        if self.state.usage_turns.len() > 32 {
                            let drain = self.state.usage_turns.len() - 32;
                            self.state.usage_turns.drain(0..drain);
                        }
                    }
                    AgentEvent::SessionUsageTotals {
                        totals,
                        steps,
                        turns,
                        by_model,
                        ..
                    } => {
                        // A delegated run finished: the session's spend grew
                        // without a new call of its own. Only the cumulative
                        // numbers move — `approx_tokens` / `last_step_usage`
                        // describe the user's own context and must stay.
                        let s = &mut self.state.usage_session;
                        s.input_tokens = totals.input_tokens;
                        s.output_tokens = totals.output_tokens;
                        s.cache_creation_tokens = totals.cache_creation_input_tokens;
                        s.cache_read_tokens = totals.cache_read_input_tokens;
                        if totals.input_includes_cache.is_some() {
                            s.input_includes_cache = totals.input_includes_cache;
                        }
                        s.steps = steps;
                        s.turns = turns;
                        self.state.usage_by_model =
                            by_model.into_iter().fold(BTreeMap::new(), |mut acc, e| {
                                acc.insert((e.model.clone(), e.location.clone()), e);
                                acc
                            });
                    }
                    AgentEvent::Notice { message, .. } => {
                        // Non-terminal warning: the turn keeps running, so leave
                        // the status and any pending approval / question alone.
                        self.system_message(message);
                    }
                    AgentEvent::Error { message, .. } => {
                        self.clear_pending_interactions();
                        self.state.status = SessionStatus::Idle;
                        if message.starts_with("Interrupted") {
                            // The turn was stopped by the user: keep queued
                            // prompts parked instead of flushing them on the
                            // Idle this event produces.
                            self.hold_prompt_queue_after_interrupt();
                        }
                        if message != "Interrupted" {
                            self.system_message(format!("Error: {}", message));
                            // Non-interrupted Error events are terminal: the
                            // agent loop already exhausted its retries. Point
                            // the user at the debug-bundle export so the
                            // failure can be analyzed offline.
                            self.system_message(
                                "To capture diagnostics for this failure, run /export \
                                 (writes a redacted zip under /tmp). Review it before \
                                 sharing — redaction is best-effort."
                                    .into(),
                            );
                        }
                    }
                    AgentEvent::PlanModeChanged { enabled, .. } => {
                        self.state.on_plan_mode_changed(enabled);
                        self.system_message(format!(
                            "Plan mode: {}",
                            if enabled { "on" } else { "off" }
                        ));
                    }
                    AgentEvent::PlanFileUpdated { path, content, .. } => {
                        self.state.apply_plan_document(path, content);
                    }
                    AgentEvent::TodoUpdated { items, .. } => {
                        self.state.todos = items
                            .into_iter()
                            .map(|i| TodoItem {
                                id: i.id,
                                content: i.content,
                                status: i.status,
                            })
                            .collect();
                        if self.state.todos.is_empty() || all_todos_finished(&self.state.todos) {
                            self.state.todos_expanded = false;
                        }
                    }
                    AgentEvent::GoalUpdated { goal, change, .. } => {
                        // Routine per-turn accounting and budget tweaks only
                        // refresh the footer indicator, no transcript noise.
                        if change != "turn_usage" && change != "budget_updated" {
                            let message = if change == "complete" {
                                // Terminal goal was cleared after the update.
                                "Goal completed ✓".to_string()
                            } else if change == "budget_blocked" {
                                "Goal blocked: budget reached".to_string()
                            } else if change == "created" {
                                match goal
                                    .as_ref()
                                    .and_then(|g| g.get("description"))
                                    .and_then(|s| s.as_str())
                                {
                                    Some(objective) if !objective.is_empty() => {
                                        let preview: String = objective.chars().take(80).collect();
                                        format!("Goal: {preview}")
                                    }
                                    _ => "Goal created".to_string(),
                                }
                            } else {
                                // paused / resumed / blocked / cancelled
                                format!("Goal {change}")
                            };
                            self.system_message(message);
                        }
                        self.state.goal = goal.as_ref().and_then(|g| {
                            let description = g.get("description")?.as_str()?.to_string();
                            if description.is_empty() {
                                return None;
                            }
                            Some(crate::chrome::GoalIndicator {
                                status: g
                                    .get("status")
                                    .and_then(|s| s.as_str())
                                    .unwrap_or("active")
                                    .to_string(),
                                description,
                            })
                        });
                        self.state.status_bar.goal = self.state.goal.clone();
                    }
                    AgentEvent::GoalJudge {
                        verdict,
                        gaps,
                        summary,
                        model,
                        ..
                    } => {
                        self.state.goal_judge_records.push(
                            crate::goal_judge_view::GoalJudgeRecordView {
                                verdict: verdict.clone(),
                                gaps: gaps.clone(),
                                summary: summary.clone(),
                                model: model.clone(),
                            },
                        );
                        let message = match verdict.as_str() {
                            "approve" => "Goal judge: completion approved ✓".to_string(),
                            "reject" => format!(
                                "Goal judge: completion rejected ✗ — {}",
                                if gaps.is_empty() {
                                    summary.clone()
                                } else {
                                    gaps.join("; ")
                                }
                            ),
                            "accepted_unreviewed" => format!(
                                "Goal judge unavailable, claim accepted UNREVIEWED ({}; \
                                 this is not a judge approval)",
                                if summary.is_empty() {
                                    "no detail"
                                } else {
                                    &summary
                                }
                            ),
                            _ => format!(
                                "Goal judge: {} — {}",
                                verdict,
                                if summary.is_empty() {
                                    "no detail"
                                } else {
                                    &summary
                                }
                            ),
                        };
                        self.system_message(message);
                    }
                    AgentEvent::GoalJudgeChat {
                        text,
                        criterion_note,
                        ..
                    } => {
                        // Replies land in the judge window when it is open;
                        // otherwise fall back to a system message.
                        if self.state.goal_judge_panel_open {
                            self.state.judge_chat_log.push(
                                crate::goal_judge_view::JudgeChatEntry::Judge {
                                    text: text.clone(),
                                    note: criterion_note.clone(),
                                },
                            );
                            self.state.judge_chat_pending = false;
                        } else {
                            let mut message = format!("Goal judge: {text}");
                            if let Some(note) = criterion_note {
                                message.push_str(&format!("\n[criterion updated: {note}]"));
                            }
                            self.system_message(message);
                        }
                    }
                    AgentEvent::TurnEnd { .. } => {
                        self.clear_pending_interactions();
                        let active_assistant = self.state.active_assistant_message.take();
                        if !self.state.thinking_text.is_empty() {
                            let (t, t_ms) = self.state.take_pending_thinking();
                            let attached = active_assistant
                                .and_then(|index| self.state.messages.get_mut(index))
                                .filter(|message| {
                                    message.role == MessageRole::Assistant
                                        && message.thinking.is_none()
                                })
                                .map(|message| message.attach_thinking(t.clone(), t_ms))
                                .is_some();
                            if !attached {
                                self.state.messages.push(DisplayMessage {
                                    role: MessageRole::Assistant,
                                    content: String::new(),
                                    thinking: Some(t),
                                    thinking_ms: t_ms,
                                    parts: Vec::new(),
                                    tool_calls: Vec::new(),
                                    delivery: crate::prompt_queue::DeliveryState::Sent,
                                    idempotency_key: None,
                                    thinking_expanded: None,
                                    group_overrides: Vec::new(),
                                });
                            }
                        }
                        self.state.collapse_completed_turn_tools();
                        self.state.status = SessionStatus::Idle;
                        let test_summary = recent_test_summary(&self.state.messages);
                        // Soft bell plus an OSC 9 text notification (iTerm2,
                        // WezTerm, kitty, Windows Terminal, …) when the window
                        // may not be focused (best-effort). Terminals without
                        // OSC 9 support swallow the sequence silently, so this
                        // stays side-effect free elsewhere.
                        if std::env::var("KKAGENT_NOTIFY")
                            .map(|v| v != "0" && v != "off")
                            .unwrap_or(true)
                        {
                            let _ = crossterm::execute!(
                                std::io::stdout(),
                                crossterm::event::EnableBracketedPaste
                            );
                            let prompt = notification_prompt(&self.state.messages);
                            print!("\x07\x1b]9;完成: {prompt}\x07");
                            let _ = std::io::Write::flush(&mut std::io::stdout());
                        }
                        // Optional turn completion summary from recent bash/test tools.
                        if let Some(summary) = test_summary {
                            self.system_message(format!("{summary} · /changes for file edits"));
                        }
                        self.flush_prompt_queue_if_idle();
                    }
                    AgentEvent::TurnStart { .. } => {
                        self.state.active_assistant_message = None;
                        self.state.thinking_text.clear();
                        self.state.thinking_started_at = None;
                        self.state.turn_started_at = Some(std::time::Instant::now());
                        self.state.tokens_at_turn_start = self.state.approx_tokens;
                        self.jobs.mcp.waiting_for_prompt = false;
                    }
                    AgentEvent::SubagentSpawned {
                        subagent_id,
                        subagent_name,
                        description,
                        prompt,
                        model,
                        ..
                    } => {
                        let desc = description.clone().unwrap_or_default();
                        self.state.subagents.upsert_spawned(
                            subagent_id.clone(),
                            subagent_name.clone(),
                            desc,
                            kkagent_protocol::subagent::SubagentStatus::Pending,
                            model.clone(),
                        );
                        if let Some(prompt) = prompt {
                            self.state
                                .subagents
                                .seed_prompt(subagent_id.as_str(), prompt.as_str());
                        }
                    }
                    AgentEvent::SubagentStarted { subagent_id, .. } => {
                        self.state.subagents.set_status(
                            &subagent_id,
                            kkagent_protocol::subagent::SubagentStatus::Running,
                            None,
                        );
                    }
                    AgentEvent::SubagentCompleted {
                        subagent_id,
                        result_summary,
                        usage,
                        ..
                    } => {
                        // The session's `by_model` (subagent rows included) is
                        // server-owned: the server folds a child's spend into
                        // the parent's totals and ships the whole breakdown on
                        // the next `usage_update`. Locally inventing a row here
                        // made `calls` disagree with the server's real step
                        // count and was then thrown away by that replace.
                        let summary: String = if let Some(u) = &usage {
                            format!(
                                "{} (in={}, out={})",
                                result_summary.chars().take(200).collect::<String>(),
                                u.input_tokens,
                                u.output_tokens
                            )
                        } else {
                            result_summary.chars().take(240).collect()
                        };
                        self.state.subagents.set_status(
                            &subagent_id,
                            kkagent_protocol::subagent::SubagentStatus::Complete,
                            Some(summary),
                        );
                    }
                    AgentEvent::SubagentFailed {
                        subagent_id, error, ..
                    } => {
                        self.state.subagents.set_status(
                            &subagent_id,
                            kkagent_protocol::subagent::SubagentStatus::Failed,
                            Some(error.chars().take(240).collect()),
                        );
                    }
                    AgentEvent::SubagentChildEvent {
                        subagent_id, event, ..
                    } => {
                        // Full transcript replay for the session-style view.
                        self.state.subagents.apply_child_event(&subagent_id, &event);
                        // Compact one-line activity feed for the strip/detail.
                        match event.as_ref() {
                            AgentEvent::ToolCall {
                                tool_name, input, ..
                            } => {
                                let line = crate::subagents::format_tool_activity(tool_name, input);
                                self.state.subagents.note_child_event(&subagent_id, line);
                            }
                            AgentEvent::ToolResult {
                                tool_name,
                                is_error,
                                ..
                            } => {
                                let mark = if *is_error { "failed" } else { "ok" };
                                self.state.subagents.note_child_event(
                                    &subagent_id,
                                    format!("{tool_name} [{mark}]"),
                                );
                            }
                            AgentEvent::Error { message, .. } => {
                                self.state.subagents.note_child_event(
                                    &subagent_id,
                                    format!(
                                        "error: {}",
                                        message.chars().take(80).collect::<String>()
                                    ),
                                );
                            }
                            _ => {}
                        }
                    }
                    AgentEvent::McpAuthRequired {
                        server_name,
                        authorization_url,
                        ..
                    } => {
                        self.system_message(format!(
                            "MCP OAuth required for `{server_name}`.\nOpen: {authorization_url}"
                        ));
                    }
                    AgentEvent::CompactCompleted {
                        deleted,
                        kept_user_message_count,
                        messages,
                        error,
                        archive_session_id,
                        pre_compaction_messages,
                        ..
                    } => {
                        if let Some(err) = error {
                            self.system_message(format!(
                                "Compact failed: {err} — current prompt kept; try /compact again or continue."
                            ));
                        } else {
                            let post_display = transcript_messages_to_display(&messages);
                            if let Some(pre_msgs) = pre_compaction_messages {
                                let pre_display = transcript_messages_to_display(&pre_msgs);
                                let compacted_count =
                                    pre_display.len().saturating_sub(post_display.len()) as u32;
                                let compaction_part =
                                    DisplayPart::CompactionHistory(CompactionHistorySummary {
                                        compacted_count,
                                        archive_session_id: archive_session_id.clone(),
                                        expanded: false,
                                        user_overridden: false,
                                        messages: pre_display,
                                    });
                                let compaction_msg = DisplayMessage {
                                    role: MessageRole::System,
                                    content: String::new(),
                                    thinking: None,
                                    parts: vec![compaction_part],
                                    tool_calls: Vec::new(),
                                    delivery: crate::prompt_queue::DeliveryState::Sent,
                                    idempotency_key: None,
                                    thinking_ms: None,
                                    thinking_expanded: None,
                                    group_overrides: Vec::new(),
                                };
                                let mut new_messages = vec![compaction_msg];
                                new_messages.extend(post_display);
                                self.state.messages = new_messages;
                            } else {
                                self.state.messages = post_display;
                            }
                            self.state.apply_tool_output_mode();
                            self.state.active_assistant_message = None;
                            self.state.follow_bottom = true;
                            self.state.scroll_up = 0;
                            // Compaction rewrote the history, so the last LLM
                            // call's usage no longer describes the context.
                            // Clear it: the next LLM call reports the new
                            // number, and until then the footer says unknown
                            // rather than letting the TUI guess.
                            self.state.approx_tokens = 0;
                            self.system_message(format!(
                                "Compacted: {deleted} removed · kept {kept_user_message_count} recent user msgs (file undo/checkpoints may be limited after compact)"
                            ));
                        }
                    }
                    AgentEvent::SkillActivated {
                        skill_name,
                        skill_args,
                        ..
                    } => {
                        self.push_skill_activation(&skill_name, skill_args.as_deref());
                        self.state.follow_bottom = true;
                    }
                    AgentEvent::SessionConfigChanged {
                        permission_mode,
                        model,
                        plan_mode,
                        working_dir,
                        thinking,
                        thinking_effort,
                        extra_dirs,
                        source,
                        ..
                    } => {
                        if let Some(mode) = permission_mode
                            .as_deref()
                            .and_then(parse_permission_mode_str)
                        {
                            self.state.permission_mode = mode;
                        }
                        if let Some(ref m) = model {
                            self.state.adopt_model_alias(Some(m.clone()));
                        }
                        if let Some(enabled) = plan_mode {
                            self.state.on_plan_mode_changed(enabled);
                        }
                        // Server-resolved effort: `"off"` clears the indicator,
                        // any other level replaces the previous one. The field
                        // is absent when the change does not touch thinking.
                        if let Some(effort) = thinking_effort.as_deref() {
                            self.state.thinking_effort =
                                (effort != "off").then(|| effort.to_string());
                        }
                        // `/add-dir` grants made by any client apply here too.
                        let extra_dirs_changed = match extra_dirs {
                            Some(dirs) => {
                                let changed = dirs != self.state.extra_dirs;
                                self.state.extra_dirs = dirs;
                                changed
                            }
                            None => false,
                        };
                        let src = source.unwrap_or_else(|| "other client".into());
                        let mut bits = Vec::new();
                        if permission_mode.is_some() {
                            bits.push("permission");
                        }
                        if model.is_some() {
                            bits.push("model");
                        }
                        if plan_mode.is_some() {
                            bits.push("plan");
                        }
                        if working_dir.is_some() {
                            bits.push("cwd");
                        }
                        if thinking.is_some() {
                            bits.push("thinking");
                        }
                        if extra_dirs_changed {
                            bits.push("extra dirs");
                        }
                        if !bits.is_empty() {
                            self.system_message(format!(
                                "Session settings synced from {src}: {}",
                                bits.join(", ")
                            ));
                        }
                    }
                    AgentEvent::AcpAgentState {
                        agent,
                        model,
                        thought_level,
                        thought_levels,
                        note,
                        ..
                    } => {
                        self.state.acp_agent_info = Some(AcpAgentInfo {
                            agent,
                            model,
                            thought_level,
                            thought_levels,
                        });
                        if let Some(note) = note {
                            self.system_message(note);
                        }
                    }
                    AgentEvent::ToolCancelled {
                        tool_call_id,
                        reason,
                        ..
                    } => {
                        for msg in &mut self.state.messages {
                            for part in &mut msg.parts {
                                if let DisplayPart::Tool(tc) = part {
                                    if tc.id == tool_call_id {
                                        tc.stopping = false;
                                        tc.is_error = true;
                                        tc.output = Some(
                                            reason.clone().unwrap_or_else(|| "cancelled".into()),
                                        );
                                        tc.collapsed = false;
                                    }
                                }
                            }
                        }
                        self.system_message(format!("Tool {tool_call_id} cancelled"));
                    }
                    // Durable post-persist signal for MCP; TUI already settled on TurnEnd.
                    AgentEvent::TurnCommitted { .. } => {}
                    // Auto-compaction completed inside agent loop — handled
                    // below in the same way as CompactCompleted once the
                    // tui-handle todo is implemented.
                    AgentEvent::AutoCompactCompleted {
                        archive_session_id,
                        compacted_count,
                        pre_compaction_messages,
                        post_compaction_messages,
                        ..
                    } => {
                        // Build compaction history + replace display messages.
                        // (Full implementation in tui-handle todo.)
                        let pre_display = transcript_messages_to_display(&pre_compaction_messages);
                        let post_display =
                            transcript_messages_to_display(&post_compaction_messages);

                        let compaction_part =
                            DisplayPart::CompactionHistory(CompactionHistorySummary {
                                compacted_count: compacted_count as u32,
                                archive_session_id: if archive_session_id.is_empty() {
                                    None
                                } else {
                                    Some(archive_session_id)
                                },
                                expanded: false,
                                user_overridden: false,
                                messages: pre_display,
                            });
                        let compaction_msg = DisplayMessage {
                            role: MessageRole::System,
                            content: String::new(),
                            thinking: None,
                            parts: vec![compaction_part],
                            tool_calls: Vec::new(),
                            delivery: crate::prompt_queue::DeliveryState::Sent,
                            idempotency_key: None,
                            thinking_ms: None,
                            thinking_expanded: None,
                            group_overrides: Vec::new(),
                        };
                        let mut new_messages = vec![compaction_msg];
                        new_messages.extend(post_display);
                        self.state.messages = new_messages;
                        self.state.apply_tool_output_mode();
                        self.state.active_assistant_message = None;
                        self.state.follow_bottom = true;
                        self.state.scroll_up = 0;
                        // Auto-compaction rewrote the history too: the last
                        // measurement is stale, and the next LLM call reports
                        // the new one. Do not estimate it here.
                        self.state.approx_tokens = 0;
                    }
                }
            }
        }
    }

    fn toggle_tool_folding(&mut self) {
        self.state.tool_output_expanded = !self.state.tool_output_expanded;
        self.state.apply_tool_output_mode();
    }
}

fn connection_loss_message(remote: bool, reason: &str) -> String {
    if remote {
        format!(
            "Connection to the --connect server was lost ({reason}). Exit kkagent and reconnect after the server is available."
        )
    } else {
        format!(
            "Embedded agent connection closed unexpectedly ({reason}). Exit and restart kkagent."
        )
    }
}

fn recent_test_summary(messages: &[DisplayMessage]) -> Option<String> {
    for msg in messages.iter().rev().take(6) {
        for part in msg.parts.iter().rev() {
            if let DisplayPart::Tool(tc) = part {
                if tc.name == "Bash" {
                    if let Some(out) = &tc.output {
                        if let Some(s) = crate::test_summary::parse_test_output(out) {
                            if s.passed + s.failed > 0 {
                                return Some(s.one_line());
                            }
                        }
                    }
                }
            }
        }
    }
    None
}

/// Single-line, length-capped prompt text for the OSC 9 notification.
/// Falls back to a generic label when no delivered user turn exists.
fn notification_prompt(messages: &[DisplayMessage]) -> String {
    const MAX_NOTIFY_CHARS: usize = 30;
    let mut prompt = messages
        .iter()
        .rev()
        .find(|m| {
            m.role == MessageRole::User && m.delivery != crate::prompt_queue::DeliveryState::Queued
        })
        .map(|m| m.content.clone())
        .unwrap_or_else(|| "turn completed".to_string());
    if let Some(first_line) = prompt.lines().next() {
        prompt = first_line.to_string();
    }
    if prompt.chars().count() > MAX_NOTIFY_CHARS {
        prompt = format!(
            "{}…",
            prompt.chars().take(MAX_NOTIFY_CHARS).collect::<String>()
        );
    }
    crate::sanitize::sanitize_text(&prompt).replace(['\n', '\r'], " ")
}

fn parse_permission_mode_str(raw: &str) -> Option<PermissionMode> {
    let s = raw.trim().trim_matches('"');
    s.parse()
        .ok()
        .or_else(|| match s.to_ascii_lowercase().as_str() {
            "manual" => Some(PermissionMode::Manual),
            "yolo" => Some(PermissionMode::Yolo),
            "auto" => Some(PermissionMode::Auto),
            _ => None,
        })
}

/// Returns (input, output, cache_creation, cache_read) USD per 1M tokens, and whether fallback.
fn model_pricing(config: &kkagent_config::AppConfig, alias: &str) -> (f64, f64, f64, f64, bool) {
    if let Some((model, _)) = config.resolve_model(alias) {
        if let Some(p) = model.pricing.as_ref() {
            return (
                p.input_per_mtok.unwrap_or(0.50),
                p.output_per_mtok.unwrap_or(2.00),
                p.cache_creation_per_mtok.unwrap_or(0.50),
                p.cache_read_per_mtok.unwrap_or(0.05),
                p.input_per_mtok.is_none() && p.output_per_mtok.is_none(),
            );
        }
    }
    (0.50, 2.00, 0.50, 0.05, true)
}

/// Provider-normalized effective input for session totals. With explicit
/// flag: Anthropic adds both cache buckets, OpenAI uses `input_tokens` alone
/// (cached subset). Without flag (legacy JSON): heuristic on cache_creation.
fn effective_total_input(u: &SessionUsageTotals) -> u64 {
    let includes = u
        .input_includes_cache
        .unwrap_or(u.cache_creation_tokens == 0);
    if includes {
        u.input_tokens
    } else {
        u.input_tokens
            .saturating_add(u.cache_creation_tokens)
            .saturating_add(u.cache_read_tokens)
    }
}

/// Whether the provider reported a billable cache-write bucket. Anthropic
/// reports it outside input_tokens; newer OpenAI models report it as a subset.
fn cache_creation_is_real_semantics(u: &SessionUsageTotals) -> bool {
    u.cache_creation_tokens > 0
}

/// Session totals carry provider-native semantics:
/// - Anthropic: `input_tokens` excludes both cache buckets.
/// - OpenAI: `input_tokens` already includes cached tokens.
///
/// Normalize to disjoint billable buckets before pricing: for OpenAI-style
/// totals, cached tokens are a subset of `input_tokens`, so bill only the
/// remainder at the full input price.
fn estimate_usd(
    u: &SessionUsageTotals,
    in_price: f64,
    out_price: f64,
    cache_c: f64,
    cache_r: f64,
) -> f64 {
    let uncached_input = effective_total_input(u)
        .saturating_sub(u.cache_read_tokens)
        .saturating_sub(u.cache_creation_tokens);
    (uncached_input as f64) * in_price / 1_000_000.0
        + (u.output_tokens as f64) * out_price / 1_000_000.0
        + (u.cache_creation_tokens as f64) * cache_c / 1_000_000.0
        + (u.cache_read_tokens as f64) * cache_r / 1_000_000.0
}

/// `1234567` → `"1,234,567"` for readable token counts.
fn fmt_thousands(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    let bytes = s.as_bytes();
    for (i, b) in bytes.iter().enumerate() {
        if i > 0 && (bytes.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(*b as char);
    }
    out
}

/// Fixed-width Unicode progress bar: `████░░░` (`width` cells total).
fn progress_bar(used: u64, max: u64, width: usize) -> String {
    if max == 0 || width == 0 {
        return "░".repeat(width);
    }
    let ratio = (used.min(max) as f64 / max as f64).clamp(0.0, 1.0);
    let filled = (ratio * width as f64).round() as usize;
    let filled = filled.min(width);
    let mut out = String::with_capacity(width * 3);
    for _ in 0..filled {
        out.push('█');
    }
    for _ in filled..width {
        out.push('░');
    }
    out
}

/// The `warnings` strings of an undo / restore response (absent when the
/// server had nothing to warn about).
fn response_warnings(data: &serde_json::Value) -> Vec<String> {
    data.get("warnings")
        .and_then(|value| value.as_array())
        .into_iter()
        .flatten()
        .filter_map(|warning| warning.as_str())
        .map(str::trim)
        .filter(|warning| !warning.is_empty())
        .map(str::to_string)
        .collect()
}

/// Files the server says it put back for an undo / restore. The server owns the
/// verdict (it knows the checkpoints); the TUI only renders it.
fn restored_files_from_undo(data: &serde_json::Value) -> Vec<String> {
    data.get("restored_files")
        .and_then(|value| value.as_array())
        .into_iter()
        .flatten()
        .filter_map(|path| path.as_str())
        .map(str::trim)
        .filter(|path| !path.is_empty())
        .map(str::to_string)
        .collect()
}

pub(crate) fn summarize_tool_input(input: &serde_json::Value) -> String {
    // Prefer human-readable fields; keep enough text for full-width chips.
    for key in [
        "command",
        "path",
        "pattern",
        "query",
        "url",
        "description",
        "prompt",
        "name",
        "skill",
        "args",
    ] {
        if let Some(s) = input.get(key).and_then(|v| v.as_str()) {
            let t = s.trim();
            if !t.is_empty() {
                return t.chars().take(512).collect();
            }
        }
    }
    // Batch forms (`Read files`, `Grep paths`): list the targets.
    for key in ["files", "paths"] {
        if let Some(items) = input.get(key).and_then(|v| v.as_array()) {
            let names: Vec<&str> = items
                .iter()
                .filter_map(|v| {
                    v.as_str()
                        .or_else(|| v.get("path").and_then(|p| p.as_str()))
                })
                .collect();
            if !names.is_empty() {
                return names.join(", ").chars().take(512).collect();
            }
        }
    }
    // Null / empty containers render as nothing: ACP-delegated tool cards
    // carry `input: null` (the protocol only exposes titles, not argument
    // details), and serializing that fallback produced literal "null"
    // chips like "Read File null".
    match input {
        serde_json::Value::Null => String::new(),
        serde_json::Value::Array(items) if items.is_empty() => String::new(),
        serde_json::Value::Object(fields) if fields.is_empty() => String::new(),
        other => serde_json::to_string(other)
            .unwrap_or_default()
            .chars()
            .take(512)
            .collect(),
    }
}

fn pending_approval_from_request(
    request: &kkagent_protocol::ApprovalRequest,
    resumed_plan_review: bool,
) -> PendingApproval {
    let display = request
        .tool_input_display
        .clone()
        .unwrap_or(serde_json::Value::Null);
    let is_plan_review = request.tool_name == "ExitPlanMode"
        || display.get("kind").and_then(|v| v.as_str()) == Some("plan_review");
    let choices = if is_plan_review {
        PendingApproval::plan_review_choices(&display)
    } else {
        PendingApproval::default_tool_choices()
    };
    let detail = if is_plan_review {
        String::new()
    } else {
        request
            .tool_input_display
            .as_ref()
            .map(|v| serde_json::to_string_pretty(v).unwrap_or_else(|_| v.to_string()))
            .unwrap_or_default()
    };
    PendingApproval {
        approval_id: request.approval_id.clone(),
        tool_call_id: request.tool_call_id.clone(),
        tool_name: request.tool_name.clone(),
        action: if is_plan_review {
            "按此计划开始执行？".into()
        } else {
            request.action.clone()
        },
        detail,
        selected: 0,
        choices,
        is_plan_review,
        hidden: false,
        resumed_plan_review: resumed_plan_review && is_plan_review,
        feedback_mode: false,
        feedback: String::new(),
    }
}

fn split_plan_message_content(content: &str) -> (String, String) {
    let mut body = content;
    let mut path = String::new();
    if let Some(rest) = body.strip_prefix("file: ") {
        if let Some((path_line, rest_body)) = rest.split_once('\n') {
            path = path_line.trim().to_string();
            body = rest_body.trim_start_matches('\n');
        }
    }
    (path, body.to_string())
}

fn plan_document_from_resume(data: &serde_json::Value) -> Option<PlanDocument> {
    let plan = data.get("plan")?;
    let path = plan.get("path")?.as_str()?.trim();
    let content = plan.get("content")?.as_str()?;
    if path.is_empty() || content.trim().is_empty() {
        return None;
    }
    Some(PlanDocument {
        path: path.to_string(),
        content: content.to_string(),
    })
}

/// Fold tool calls in `[start, end)` into one `ToolHistory` overview.
fn collapse_tools_in_turn(
    messages: &mut Vec<DisplayMessage>,
    start: usize,
    end: usize,
    duration_ms: u64,
    tokens: u64,
    expanded: bool,
) {
    if start >= messages.len() || start >= end {
        return;
    }
    let end = end.min(messages.len());

    let mut collected: Vec<DisplayToolCall> = Vec::new();
    for msg in &mut messages[start..end] {
        if msg.role != MessageRole::Assistant {
            continue;
        }
        let mut kept = Vec::with_capacity(msg.parts.len());
        for part in msg.parts.drain(..) {
            match part {
                DisplayPart::Tool(tc) => collected.push(tc),
                DisplayPart::ToolHistory(mut hist) => {
                    // Already collapsed earlier in the same turn — merge.
                    collected.append(&mut hist.tools);
                }
                other => kept.push(other),
            }
        }
        // Legacy list
        collected.append(&mut msg.tool_calls);
        msg.parts = kept;
    }

    if collected.is_empty() {
        return;
    }

    let summary = DisplayPart::ToolHistory(ToolHistorySummary {
        tool_count: collected.len() as u32,
        duration_ms,
        tokens,
        expanded,
        user_overridden: false,
        tools: collected,
    });

    // Place the overview just before the last formal text of the turn,
    // so the final answer stays at the bottom; otherwise append.
    if let Some(msg) = messages[start..end]
        .iter_mut()
        .rev()
        .find(|m| m.role == MessageRole::Assistant)
    {
        if let Some(idx) = msg
            .parts
            .iter()
            .rposition(|p| matches!(p, DisplayPart::Text(t) if !t.trim().is_empty()))
        {
            msg.parts.insert(idx, summary);
        } else {
            msg.parts.push(summary);
        }
    } else {
        messages.insert(
            end,
            DisplayMessage {
                role: MessageRole::Assistant,
                content: String::new(),
                thinking: None,
                parts: vec![summary],
                tool_calls: Vec::new(),
                delivery: crate::prompt_queue::DeliveryState::Sent,
                idempotency_key: None,
                thinking_ms: None,
                thinking_expanded: None,
                group_overrides: Vec::new(),
            },
        );
    }
}

/// After resume / session preview rebuild, fold every completed turn's tools
/// the same way live `TurnEnd` does (duration/tokens unknown → 0).
fn collapse_all_historical_turn_tools(messages: &mut Vec<DisplayMessage>) {
    let user_idxs: Vec<usize> = messages
        .iter()
        .enumerate()
        .filter(|(_, m)| m.role == MessageRole::User)
        .map(|(i, _)| i)
        .collect();

    let mut ranges: Vec<(usize, usize)> = Vec::new();
    match user_idxs.first() {
        Some(&first) if first > 0 => ranges.push((0, first)),
        None => ranges.push((0, messages.len())),
        _ => {}
    }
    for (i, &user_i) in user_idxs.iter().enumerate() {
        let start = user_i + 1;
        let end = user_idxs.get(i + 1).copied().unwrap_or(messages.len());
        if start < end {
            ranges.push((start, end));
        }
    }

    // Reverse so an insert at a later turn does not shift earlier ranges.
    for (start, end) in ranges.into_iter().rev() {
        collapse_tools_in_turn(messages, start, end, 0, 0, false);
    }
}

fn recent_turn_cutoff(messages: &[DisplayMessage], turns: usize) -> usize {
    if turns == 0 {
        return messages.len();
    }
    messages
        .iter()
        .enumerate()
        .rev()
        .filter(|(_, message)| message.role == MessageRole::User)
        .nth(turns.saturating_sub(1))
        .map(|(index, _)| index)
        .unwrap_or(0)
}

/// True when the transcript has user/assistant/plan content worth keeping.
/// Sessions with only UI system notices (or nothing) are treated as empty and
/// discarded when the user leaves the page.
fn session_has_retained_io(messages: &[DisplayMessage]) -> bool {
    messages.iter().any(|m| match m.role {
        MessageRole::System => false,
        MessageRole::Skill => true,
        MessageRole::User => {
            !m.content.trim().is_empty() && !kkagent_protocol::is_harness_only_user_text(&m.content)
        }
        MessageRole::Plan => !m.content.trim().is_empty(),
        MessageRole::Assistant => {
            !m.content.trim().is_empty()
                || !m.parts.is_empty()
                || !m.tool_calls.is_empty()
                || m.thinking
                    .as_ref()
                    .map(|t| !t.trim().is_empty())
                    .unwrap_or(false)
        }
    })
}

fn session_status_has_active_agent_loop(status: SessionStatus) -> bool {
    !matches!(status, SessionStatus::Idle)
}

fn persist_composer_draft(session_id: &str, input: &crate::input::InputState) {
    if input.is_empty() {
        crate::draft_store::clear_draft(session_id);
    } else {
        let _ = crate::draft_store::save_draft(session_id, &input.text, input.cursor);
    }
}

fn slash_command_opens_immediately(name: &str) -> bool {
    matches!(
        name,
        "model"
            | "sessions"
            | "resume"
            | "tasks"
            | "task"
            | "ps"
            | "cron"
            | "permission"
            | "config"
            | "provider"
            | "providers"
            | "effort"
            | "thinking"
            | "auth"
            | "help"
            | "h"
            | "?"
            | "info"
            | "status"
            | "usage"
            | "doctor"
            | "prompts"
            | "prompt"
            | "experimental-flags"
            | "flags"
            | "plugins"
            | "plugin"
            | "swarm"
            | "mcp"
            | "skills"
    )
}

/// Old builds could persist a command-only composer after Enter accepted its
/// slash completion. Do not resurrect those consumed commands on resume.
fn slash_draft_looks_consumed(text: &str) -> bool {
    let Some((command, args)) = parse_slash_input(text) else {
        return false;
    };
    if command.is_empty() || !args.is_empty() {
        return false;
    }
    let canonical = find_slash_command(&command)
        .map(|entry| entry.name.to_string())
        .or_else(|| {
            let matches = crate::slash::filter_slash_commands(&format!("/{command}"));
            (matches.len() == 1).then(|| matches[0].name.clone())
        });
    let Some(canonical) = canonical else {
        return false;
    };
    find_slash_command(&canonical).is_some_and(|entry| slash_command_opens_immediately(entry.name))
}

/// Convert a list of serialized ChatMessages into display bubbles,
/// pairing tool_result blocks onto preceding tool_use entries.
/// Completed turns are folded into tool-history overviews (same as live TurnEnd).
fn transcript_messages_to_display(msgs: &[serde_json::Value]) -> Vec<DisplayMessage> {
    let mut out: Vec<DisplayMessage> = Vec::new();
    // tool_use id -> (msg_idx, part_idx)
    let mut tool_index: std::collections::HashMap<String, (usize, usize)> =
        std::collections::HashMap::new();

    for m in msgs {
        let Some(role_str) = m.get("role").and_then(|v| v.as_str()) else {
            continue;
        };
        let Some(content) = m.get("content").and_then(|v| v.as_array()) else {
            continue;
        };

        match role_str {
            "user" => {
                let mut text = String::new();
                let mut only_tool_results = true;
                for block in content {
                    let ty = block.get("type").and_then(|v| v.as_str()).unwrap_or("");
                    match ty {
                        "text" => {
                            only_tool_results = false;
                            if let Some(t) = block.get("text").and_then(|v| v.as_str()) {
                                if !text.is_empty() {
                                    text.push('\n');
                                }
                                text.push_str(t);
                            }
                        }
                        "tool_result" => {
                            let id = block
                                .get("tool_use_id")
                                .and_then(|v| v.as_str())
                                .unwrap_or("");
                            let result = block
                                .get("content")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string();
                            let is_error = block
                                .get("is_error")
                                .and_then(|v| v.as_bool())
                                .unwrap_or(false);
                            if let Some(&(mi, pi)) = tool_index.get(id) {
                                if let Some(msg) = out.get_mut(mi) {
                                    if let Some(DisplayPart::Tool(tc)) = msg.parts.get_mut(pi) {
                                        tc.output = Some(result);
                                        tc.is_error = is_error;
                                        tc.collapsed = true;
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                }
                if !only_tool_results || !text.is_empty() {
                    if kkagent_protocol::is_harness_only_user_text(&text) {
                        continue;
                    }
                    let visible = kkagent_protocol::visible_user_text(&text);
                    let content = if visible.is_empty() { text } else { visible };
                    if content.trim().is_empty() {
                        continue;
                    }
                    out.push(DisplayMessage {
                        role: MessageRole::User,
                        content,
                        thinking: None,
                        parts: Vec::new(),
                        tool_calls: Vec::new(),
                        delivery: crate::prompt_queue::DeliveryState::Sent,
                        idempotency_key: None,
                        thinking_ms: None,
                        thinking_expanded: None,
                        group_overrides: Vec::new(),
                    });
                }
            }
            "assistant" => {
                let mut thinking = None;
                let mut parts: Vec<DisplayPart> = Vec::new();
                let mut content_mirror = String::new();
                let msg_idx = out.len();
                for block in content {
                    let ty = block.get("type").and_then(|v| v.as_str()).unwrap_or("");
                    match ty {
                        "text" => {
                            if let Some(t) = block.get("text").and_then(|v| v.as_str()) {
                                if let Some(DisplayPart::Text(existing)) = parts.last_mut() {
                                    existing.push_str(t);
                                } else {
                                    parts.push(DisplayPart::Text(t.to_string()));
                                }
                                content_mirror.push_str(t);
                            }
                        }
                        "thinking" => {
                            if let Some(t) = block.get("thinking").and_then(|v| v.as_str()) {
                                thinking = Some(t.to_string());
                            }
                        }
                        "tool_use" => {
                            let id = block
                                .get("id")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string();
                            let name = block
                                .get("name")
                                .and_then(|v| v.as_str())
                                .unwrap_or("tool")
                                .to_string();
                            let input = block.get("input").cloned().unwrap_or_default();
                            let summary = serde_json::to_string(&input).unwrap_or_default();
                            let summary: String = summary.chars().take(120).collect();
                            let pi = parts.len();
                            if !id.is_empty() {
                                tool_index.insert(id.clone(), (msg_idx, pi));
                            }
                            parts.push(DisplayPart::Tool(DisplayToolCall {
                                id,
                                started_at: None,
                                stopping: false,
                                name,
                                input_summary: summary,
                                output: None,
                                is_error: false,
                                changes: Vec::new(),
                                collapsed: true,
                                user_overridden: false,
                                queued_behind: None,
                            }));
                        }
                        _ => {}
                    }
                }
                if !content_mirror.is_empty() || thinking.is_some() || !parts.is_empty() {
                    out.push(DisplayMessage {
                        role: MessageRole::Assistant,
                        content: content_mirror,
                        thinking,
                        parts,
                        tool_calls: Vec::new(),
                        delivery: crate::prompt_queue::DeliveryState::Sent,
                        idempotency_key: None,
                        thinking_ms: None,
                        thinking_expanded: None,
                        group_overrides: Vec::new(),
                    });
                }
            }
            "system" => {
                let mut text = String::new();
                for block in content {
                    if block.get("type").and_then(|v| v.as_str()) == Some("text") {
                        if let Some(t) = block.get("text").and_then(|v| v.as_str()) {
                            if !text.is_empty() {
                                text.push('\n');
                            }
                            text.push_str(t);
                        }
                    }
                }
                if !text.is_empty() {
                    out.push(DisplayMessage {
                        role: MessageRole::System,
                        content: text,
                        thinking: None,
                        parts: Vec::new(),
                        tool_calls: Vec::new(),
                        delivery: crate::prompt_queue::DeliveryState::Sent,
                        idempotency_key: None,
                        thinking_ms: None,
                        thinking_expanded: None,
                        group_overrides: Vec::new(),
                    });
                }
            }
            _ => {}
        }
    }
    collapse_all_historical_turn_tools(&mut out);
    out
}

/// Render `sessions.export_debug_bundle`'s reply as the multi-line note the
/// transcript shows (path, counts, skipped sources, redaction reminder).
fn format_debug_bundle_note(result: &serde_json::Value) -> String {
    let path = result
        .get("output_path")
        .and_then(|v| v.as_str())
        .unwrap_or("(unknown path)");
    let manifest = result.get("manifest");
    let count = |key: &str| manifest.and_then(|m| m.get(key)).and_then(|v| v.as_u64());
    let files = manifest
        .and_then(|m| m.get("files"))
        .and_then(|v| v.as_array())
        .map(|a| a.len())
        .unwrap_or(0);
    let mut note = format!(
        "Debug bundle exported to {path}\n  messages: {:?}  audit events: {:?}  log lines: {:?}  files: {}",
        count("messageCount"),
        count("auditEventCount"),
        count("logLineCount"),
        files,
    );
    let missing: Vec<&str> = manifest
        .and_then(|m| m.get("missing"))
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|v| v.as_str()).collect())
        .unwrap_or_default();
    if !missing.is_empty() {
        note.push_str("\n  missing sources:");
        for m in missing {
            note.push_str(&format!("\n    - {m}"));
        }
    }
    note.push_str(
        "\n  Secrets from your config were redacted, but the bundle may \
         still contain sensitive text you typed into the session — review \
         it before sharing.",
    );
    note
}

fn copy_to_clipboard(text: &str) -> anyhow::Result<()> {
    // OSC 52 reaches the client clipboard over SSH / tmux; never print the
    // payload into the UI. Failures are ignored so a missing OSC capability
    // does not crash the TUI — we still try the local native clipboard.
    let osc_ok = crate::selection::write_osc52(text).is_ok();
    let native_ok = copy_to_clipboard_native(text).is_ok();
    if osc_ok || native_ok {
        return Ok(());
    }
    anyhow::bail!("clipboard unavailable (OSC 52 and native helpers both failed)")
}

fn copy_to_clipboard_native(text: &str) -> anyhow::Result<()> {
    #[cfg(target_os = "macos")]
    {
        use std::io::Write;
        use std::process::{Command, Stdio};
        let mut child = Command::new("pbcopy")
            .stdin(Stdio::piped())
            .spawn()
            .map_err(|e| anyhow::anyhow!("pbcopy: {}", e))?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(text.as_bytes())?;
        }
        let status = child.wait()?;
        if status.success() {
            return Ok(());
        }
        anyhow::bail!("pbcopy exited with {}", status);
    }
    #[cfg(target_os = "linux")]
    {
        use std::io::Write;
        use std::process::{Command, Stdio};
        for cmd in ["wl-copy", "xclip"] {
            let mut c = Command::new(cmd);
            if cmd == "xclip" {
                c.args(["-selection", "clipboard"]);
            }
            if let Ok(mut child) = c.stdin(Stdio::piped()).spawn() {
                if let Some(mut stdin) = child.stdin.take() {
                    let _ = stdin.write_all(text.as_bytes());
                }
                if child.wait().map(|s| s.success()).unwrap_or(false) {
                    return Ok(());
                }
            }
        }
        anyhow::bail!("no wl-copy/xclip available");
    }
    #[cfg(target_os = "windows")]
    {
        use std::io::Write;
        use std::process::{Command, Stdio};
        let mut child = Command::new("clip")
            .stdin(Stdio::piped())
            .spawn()
            .map_err(|e| anyhow::anyhow!("clip: {}", e))?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(text.as_bytes())?;
        }
        let status = child.wait()?;
        if status.success() {
            return Ok(());
        }
        anyhow::bail!("clip exited with {}", status);
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        let _ = text;
        anyhow::bail!("clipboard unsupported on this platform");
    }
}

/// Read a clipboard image and hand the bytes to the server to store.
///
/// Only the clipboard read is local — the bytes come from the machine the
/// person is pasting on. Where the attachment lands is the server's decision
/// (`workspace.save_attachment`): it validates the payload and writes under
/// `<workspace>/.kkagent/attachments/`, so a `--connect` / SSH session stores
/// the image on the machine that owns the workspace instead of leaving it on
/// the client where the agent cannot read it.
fn clipboard_png_bytes() -> anyhow::Result<Option<Vec<u8>>> {
    #[cfg(target_os = "macos")]
    {
        // osascript can only write the clipboard image to a file; the temp file
        // lives in the OS temp dir and is removed before returning.
        let path = std::env::temp_dir().join(format!("kkagent-clip-{}.png", uuid::Uuid::new_v4()));
        let script = r#"try
set pngData to the clipboard as «class PNGf»
set targetPath to system attribute "KKAGENT_CLIP_PATH"
set fileRef to open for access POSIX file targetPath with write permission
set eof fileRef to 0
write pngData to fileRef
close access fileRef
on error
try
close access POSIX file (system attribute "KKAGENT_CLIP_PATH")
end try
return "no-image"
end try"#;
        let status = std::process::Command::new("osascript")
            .args(["-e", script])
            .env("KKAGENT_CLIP_PATH", &path)
            .status()?;
        if !status.success() || !path.is_file() {
            let _ = std::fs::remove_file(&path);
            return Ok(None);
        }
        let bytes = std::fs::read(&path)?;
        let _ = std::fs::remove_file(&path);
        Ok(Some(bytes))
    }
    #[cfg(target_os = "linux")]
    {
        for (command, args) in [
            ("wl-paste", vec!["--no-newline", "--type", "image/png"]),
            (
                "xclip",
                vec!["-selection", "clipboard", "-t", "image/png", "-o"],
            ),
        ] {
            if let Ok(output) = std::process::Command::new(command).args(args).output() {
                if output.status.success() && !output.stdout.is_empty() {
                    return Ok(Some(output.stdout));
                }
            }
        }
        Ok(None)
    }
    #[cfg(target_os = "windows")]
    {
        let path = std::env::temp_dir().join(format!("kkagent-clip-{}.png", uuid::Uuid::new_v4()));
        let script = "Add-Type -AssemblyName System.Windows.Forms; Add-Type -AssemblyName System.Drawing; $img=[Windows.Forms.Clipboard]::GetImage(); if ($null -eq $img) { exit 2 }; $img.Save($env:KKAGENT_CLIP_PATH,[Drawing.Imaging.ImageFormat]::Png)";
        let status = std::process::Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", script])
            .env("KKAGENT_CLIP_PATH", &path)
            .status()?;
        if !status.success() || !path.is_file() {
            let _ = std::fs::remove_file(&path);
            return Ok(None);
        }
        let bytes = std::fs::read(&path)?;
        let _ = std::fs::remove_file(&path);
        Ok(Some(bytes))
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        Ok(None)
    }
}

fn read_clipboard_text() -> anyhow::Result<String> {
    #[cfg(target_os = "macos")]
    let output = std::process::Command::new("pbpaste").output()?;
    #[cfg(target_os = "linux")]
    let output = std::process::Command::new("sh")
        .args(["-c", "command -v wl-paste >/dev/null && wl-paste --no-newline || xclip -selection clipboard -o"])
        .output()?;
    #[cfg(target_os = "windows")]
    let output = std::process::Command::new("powershell")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "Get-Clipboard -Raw",
        ])
        .output()?;
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    anyhow::bail!("clipboard unsupported on this platform");
    if !output.status.success() {
        anyhow::bail!("clipboard command failed");
    }
    Ok(String::from_utf8(output.stdout)?)
}

fn history_edit_turns_from_json(data: &serde_json::Value) -> Vec<HistoryEditTurn> {
    let mut turns = data
        .get("turns")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|value| {
            let turn_index = usize::try_from(value.get("turn_index")?.as_u64()?).ok()?;
            let message_index = usize::try_from(value.get("message_index")?.as_u64()?).ok()?;
            let text = value.get("text")?.as_str()?.trim().to_string();
            let source_session_id = value
                .get("source_session_id")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            (!text.is_empty()).then_some(HistoryEditTurn {
                turn_index,
                message_index,
                text,
                source_session_id,
            })
        })
        .collect::<Vec<_>>();
    // Archived turns (with source_session_id) sort first, then current turns.
    turns.sort_by_key(|turn| {
        (
            turn.source_session_id.is_none(),
            turn.turn_index,
            turn.message_index,
        )
    });
    turns.dedup_by_key(|turn| (turn.source_session_id.clone(), turn.message_index));
    turns
}

fn normalized_workspace_key(path: &std::path::Path) -> String {
    std::fs::canonicalize(path)
        .unwrap_or_else(|_| path.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

fn display_workspace(workspace: &str) -> String {
    let path = std::path::Path::new(workspace);
    if let Some(name) = path.file_name().and_then(|name| name.to_str()) {
        return format!("{name} ({workspace})");
    }
    workspace.to_string()
}

fn history_turn_summary(text: &str, max_chars: usize) -> String {
    let first_line = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("(empty prompt)");
    let count = first_line.chars().count();
    if count <= max_chars {
        first_line.to_string()
    } else {
        let keep = max_chars.saturating_sub(1);
        format!("{}…", first_line.chars().take(keep).collect::<String>())
    }
}

#[cfg(test)]
mod usage_cost_tests {
    use super::*;

    /// OpenAI-style totals: cached tokens are a subset of input_tokens, so
    /// they must be billed once (cache price), not twice.
    #[test]
    fn estimate_usd_openai_style_no_double_billing() {
        let u = SessionUsageTotals {
            input_tokens: 100_000,
            output_tokens: 50_000,
            cache_creation_tokens: 0,
            cache_read_tokens: 95_000,
            steps: 1,
            turns: 1,
            input_includes_cache: Some(true),
        };
        // 5k full input + 95k cached + 50k output.
        let usd = estimate_usd(&u, 3.0, 15.0, 3.75, 0.3);
        let expected = (5_000.0 * 3.0 + 95_000.0 * 0.3 + 50_000.0 * 15.0) / 1_000_000.0;
        assert!((usd - expected).abs() < 1e-9);
    }

    /// Anthropic-style totals: input excludes cache buckets; bill each of the
    /// three buckets at its own price.
    #[test]
    fn estimate_usd_anthropic_style_buckets_disjoint() {
        let u = SessionUsageTotals {
            input_tokens: 5_000,
            output_tokens: 50_000,
            cache_creation_tokens: 2_000,
            cache_read_tokens: 93_000,
            steps: 1,
            turns: 1,
            input_includes_cache: Some(false),
        };
        let usd = estimate_usd(&u, 3.0, 15.0, 3.75, 0.3);
        let expected =
            (5_000.0 * 3.0 + 2_000.0 * 3.75 + 93_000.0 * 0.3 + 50_000.0 * 15.0) / 1_000_000.0;
        assert!((usd - expected).abs() < 1e-9);
        // Effective input adds the cache bucket.
        assert_eq!(effective_total_input(&u), 100_000);
    }

    /// Legacy totals without the explicit flag fall back to the
    /// cache_creation heuristic (Anthropic when any creation is reported).
    #[test]
    fn effective_total_input_legacy_heuristic() {
        let legacy_anthropic = SessionUsageTotals {
            input_tokens: 5_000,
            output_tokens: 1_000,
            cache_creation_tokens: 3_000,
            cache_read_tokens: 95_000,
            steps: 1,
            turns: 1,
            input_includes_cache: None,
        };
        assert_eq!(effective_total_input(&legacy_anthropic), 103_000);

        let legacy_openai = SessionUsageTotals {
            input_tokens: 100_000,
            output_tokens: 1_000,
            cache_creation_tokens: 0,
            cache_read_tokens: 95_000,
            steps: 1,
            turns: 1,
            input_includes_cache: None,
        };
        assert_eq!(effective_total_input(&legacy_openai), 100_000);
    }

    /// /usage shows the cache-write row only when a provider reports writes.
    #[test]
    fn cache_creation_row_hidden_for_non_anthropic_semantics() {
        let openai_style = SessionUsageTotals {
            input_tokens: 100_000,
            output_tokens: 1_000,
            cache_creation_tokens: 0,
            cache_read_tokens: 95_000,
            steps: 2,
            turns: 1,
            input_includes_cache: Some(true),
        };
        assert!(!cache_creation_is_real_semantics(&openai_style));

        let openai_with_writes = SessionUsageTotals {
            cache_creation_tokens: 4_000,
            ..openai_style.clone()
        };
        assert!(cache_creation_is_real_semantics(&openai_with_writes));

        let legacy = SessionUsageTotals {
            input_tokens: 100_000,
            output_tokens: 1_000,
            cache_creation_tokens: 0,
            cache_read_tokens: 95_000,
            steps: 2,
            turns: 1,
            input_includes_cache: None,
        };
        assert!(!cache_creation_is_real_semantics(&legacy));

        let anthropic = SessionUsageTotals {
            input_tokens: 5_000,
            output_tokens: 1_000,
            cache_creation_tokens: 0,
            cache_read_tokens: 95_000,
            steps: 2,
            turns: 1,
            input_includes_cache: Some(false),
        };
        assert!(!cache_creation_is_real_semantics(&anthropic));
    }

    #[test]
    fn estimate_usd_openai_cache_writes_are_not_double_billed() {
        let u = SessionUsageTotals {
            input_tokens: 100_000,
            output_tokens: 0,
            cache_creation_tokens: 20_000,
            cache_read_tokens: 70_000,
            steps: 1,
            turns: 1,
            input_includes_cache: Some(true),
        };
        let usd = estimate_usd(&u, 3.0, 15.0, 3.75, 0.3);
        let expected = (10_000.0 * 3.0 + 20_000.0 * 3.75 + 70_000.0 * 0.3) / 1_000_000.0;
        assert!((usd - expected).abs() < 1e-9);
    }
}

#[cfg(test)]
mod app_state_tests {
    use super::*;
    use std::sync::Arc;

    fn test_tui_app() -> TuiApp {
        let (client_transport, _server_transport) =
            kkagent_rpc::transport::memory::create_memory_pair();
        let (event_tx, event_rx) = tokio::sync::mpsc::channel(16);
        let rpc = kkagent_rpc::RpcClient::new(client_transport, event_tx);
        let client = kkagent_client::KkagentClient::new(rpc, event_rx);
        TuiApp::new(AppConfig::default(), client)
    }

    #[tokio::test]
    async fn strip_agent_group_opens_the_subagent_browser() {
        let mut app = test_tui_app();
        app.state.subagents.upsert_spawned(
            "sub-9".into(),
            "explore".into(),
            "scan".into(),
            kkagent_protocol::subagent::SubagentStatus::Running,
            Some("test/explore".into()),
        );

        app.apply_strip_action(StripAction::Switch("agents".into()))
            .await;
        assert!(app.state.subagents_panel.is_some());
        assert_eq!(app.state.active_subagent_view, None);

        // Clicking the current session's tab returns to the main view.
        app.state.session_id = Some("sess-1".into());
        app.apply_strip_action(StripAction::Switch("sess-1".into()))
            .await;
        assert_eq!(app.state.active_subagent_view, None);
    }

    #[tokio::test]
    async fn successful_resume_permanently_discards_the_blank_session_it_replaces() {
        use futures::FutureExt;

        let (client_transport, server_transport) =
            kkagent_rpc::transport::memory::create_memory_pair();
        let (event_tx, event_rx) = tokio::sync::mpsc::channel(16);
        let rpc = kkagent_rpc::RpcClient::new(client_transport, event_tx);
        let client = kkagent_client::KkagentClient::new(rpc, event_rx);
        let (deleted_tx, mut deleted_rx) = tokio::sync::mpsc::unbounded_channel();
        let handler: kkagent_rpc::server::RequestHandler =
            Arc::new(move |_id, method, params, _event_tx| {
                let deleted_tx = deleted_tx.clone();
                async move {
                    match method.as_str() {
                        "sessions.discard" => {
                            deleted_tx.send(params.unwrap_or_default()).unwrap();
                            Ok(serde_json::json!({"discarded": true}))
                        }
                        "usage.history" => Ok(serde_json::json!({"days": 30, "available": false})),
                        other => panic!("unexpected RPC method: {other}"),
                    }
                }
                .boxed()
            });
        tokio::spawn(async move {
            kkagent_rpc::RpcServer::new(handler)
                .serve(server_transport)
                .await;
        });

        let mut app = TuiApp::new(AppConfig::default(), client);
        app.state.session_id = Some("blank-session".into());
        app.state.tab_strip.ensure_active("blank-session", "main");
        app.state.resume_switch = Some(ResumeSwitchCtx {
            target: "kept-session".into(),
            leaving_id: Some("blank-session".into()),
            discard_leaving_id: app.disposable_current_session_id("kept-session"),
            started_at: std::time::Instant::now(),
        });

        app.apply_session_resume_data(
            "kept-session",
            serde_json::json!({
                "session_id": "kept-session",
                "messages": [{"role": "user", "content": "existing work"}]
            }),
        )
        .await
        .unwrap();

        let deleted = tokio::time::timeout(std::time::Duration::from_secs(1), deleted_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(deleted["session_id"], "blank-session");
        assert_eq!(app.state.session_id.as_deref(), Some("kept-session"));
        assert!(!app
            .state
            .tab_strip
            .tabs
            .iter()
            .any(|tab| tab.id == "blank-session"));
    }

    #[tokio::test]
    async fn edited_or_running_empty_session_is_not_disposable() {
        let mut app = test_tui_app();
        app.state.session_id = Some("blank-session".into());

        app.state.input.set_text("unsent draft".into());
        assert_eq!(app.disposable_current_session_id("target"), None);

        app.state.input.clear();
        app.state.status = SessionStatus::Thinking;
        assert_eq!(app.disposable_current_session_id("target"), None);
    }

    #[tokio::test]
    async fn selecting_global_fallback_offers_disable_or_alternate_model() {
        let mut app = test_tui_app();
        app.config.fallback_model = Some("backup".into());
        for model in ["primary", "backup", "alternate"] {
            app.config.models.insert(
                model.into(),
                kkagent_config::ModelConfig {
                    provider: "test".into(),
                    model: model.into(),
                    max_context_size: None,
                    max_output_size: None,
                    capabilities: Vec::new(),
                    display_name: None,
                    support_efforts: Vec::new(),
                    default_effort: None,
                    pricing: None,
                    adaptive_thinking: None,
                    experimental_adaptive_thinking: false,
                    experimental_vision_proxy: false,
                    experimental_visible_empty_retries: 0,
                    experimental_bad_toolcall_auto_retries: 0,
                    experimental_retry_partial_stream_errors: None,
                    first_token_timeout_ms: None,
                },
            );
        }
        app.state.model_alias = Some("backup".into());

        app.open_fallback_decision_picker();
        let decision = app.state.list_picker.as_ref().unwrap();
        assert_eq!(decision.kind, ListPickerKind::FallbackDecision);
        assert_eq!(
            decision
                .items
                .iter()
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>(),
            ["disabled", "choose"]
        );

        app.open_fallback_model_picker();
        let picker = app.state.list_picker.as_ref().unwrap();
        assert_eq!(picker.kind, ListPickerKind::FallbackModel);
        assert!(picker.items.iter().all(|item| item.id != "backup"));
        assert_eq!(
            picker
                .items
                .iter()
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>(),
            ["alternate", "primary"]
        );
    }

    #[tokio::test]
    async fn plugins_command_opens_management_home_and_marketplace_prompt() {
        let mut app = test_tui_app();
        app.open_plugins_picker().await.unwrap();
        let picker = app.state.list_picker.as_ref().unwrap();
        assert_eq!(picker.kind, ListPickerKind::PluginHome);
        assert_eq!(
            picker
                .items
                .iter()
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>(),
            [
                "installed",
                "marketplaces",
                "add_marketplace",
                "install_source",
                "reload"
            ]
        );

        app.state.list_picker.as_mut().unwrap().selected = 2;
        app.apply_list_picker().await.unwrap();
        assert_eq!(
            app.state.plugin_prompt.as_ref().map(|prompt| &prompt.kind),
            Some(&PluginPromptKind::AddMarketplace)
        );
        assert_eq!(
            app.state.list_picker.as_ref().map(|picker| &picker.kind),
            Some(&ListPickerKind::PluginHome)
        );

        app.handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE))
            .await
            .unwrap();
        assert_eq!(
            app.state
                .plugin_prompt
                .as_ref()
                .map(|prompt| prompt.value.as_str()),
            Some("x")
        );
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
            .await
            .unwrap();
        assert!(app.state.plugin_prompt.is_none());
        assert_eq!(
            app.state.list_picker.as_ref().map(|picker| &picker.kind),
            Some(&ListPickerKind::PluginHome)
        );
    }

    #[tokio::test]
    async fn cron_slash_opens_picker_and_can_delete_a_job() {
        use futures::FutureExt;
        use std::sync::Mutex;

        let (client_transport, server_transport) =
            kkagent_rpc::transport::memory::create_memory_pair();
        let (event_tx, event_rx) = tokio::sync::mpsc::channel(16);
        let rpc = kkagent_rpc::RpcClient::new(client_transport, event_tx);
        let client = kkagent_client::KkagentClient::new(rpc, event_rx);
        let jobs = Arc::new(Mutex::new(vec![serde_json::json!({
            "id": "job-abc",
            "expression_or_delay": "0 * * * *",
            "prompt": "hourly check",
            "next_run": "2026-09-07T13:00:00+00:00",
            "created_at": "2026-09-07T12:00:00+00:00",
            "recurring": true,
            "enabled": true,
            "session_id": "sess-1",
        })]));
        let handler: kkagent_rpc::server::RequestHandler =
            Arc::new(move |_id, method, params, _event_tx| {
                let jobs = jobs.clone();
                async move {
                    match method.as_str() {
                        "cron.list" => {
                            let jobs = jobs.lock().unwrap().clone();
                            Ok(serde_json::json!({ "jobs": jobs }))
                        }
                        "cron.delete" => {
                            let id = params
                                .as_ref()
                                .and_then(|p| p.get("id"))
                                .and_then(|v| v.as_str())
                                .unwrap_or_default()
                                .to_string();
                            jobs.lock().unwrap().retain(|job| {
                                job.get("id").and_then(|v| v.as_str()) != Some(id.as_str())
                            });
                            Ok(serde_json::json!({ "ok": true, "id": id }))
                        }
                        other => panic!("unexpected RPC method: {other}"),
                    }
                }
                .boxed()
            });
        tokio::spawn(async move {
            kkagent_rpc::RpcServer::new(handler)
                .serve(server_transport)
                .await;
        });

        let mut app = TuiApp::new(AppConfig::default(), client);
        app.handle_slash_command("/cron").await.unwrap();
        let picker = app.state.list_picker.as_ref().unwrap();
        assert_eq!(picker.kind, ListPickerKind::Cron);
        assert_eq!(picker.items.len(), 1);
        assert_eq!(picker.items[0].id, "job-abc");
        assert!(picker.items[0].label.contains("0 * * * *"));

        app.apply_list_picker().await.unwrap();
        assert_eq!(
            app.state.list_picker.as_ref().map(|p| &p.kind),
            Some(&ListPickerKind::CronDetail)
        );
        assert_eq!(app.state.cron_selected_id.as_deref(), Some("job-abc"));

        // Select the Delete action and confirm.
        if let Some(picker) = app.state.list_picker.as_mut() {
            picker.selected = picker
                .items
                .iter()
                .position(|item| item.id == "delete")
                .expect("delete action");
        }
        app.apply_list_picker().await.unwrap();
        assert_eq!(
            app.state.list_picker.as_ref().map(|p| &p.kind),
            Some(&ListPickerKind::CronConfirm)
        );
        if let Some(picker) = app.state.list_picker.as_mut() {
            picker.selected = 1; // Delete
        }
        app.apply_list_picker().await.unwrap();
        assert_eq!(
            app.state.list_picker.as_ref().map(|p| &p.kind),
            Some(&ListPickerKind::Cron)
        );
        assert!(app.state.list_picker.as_ref().unwrap().items.is_empty());
        assert!(app
            .state
            .messages
            .iter()
            .any(|m| m.content.contains("Deleted cron job job-abc")));
    }

    #[tokio::test]
    async fn llm_retry_countdown_updates_one_message_and_each_retry_gets_a_new_one() {
        let mut app = test_tui_app();

        app.update_llm_retry_message(1, "HTTP 429 Too Many Requests", 5, 5, true);
        assert_eq!(app.state.messages.len(), 1);
        assert!(app.state.messages[0].content.contains("in 5s"));

        app.update_llm_retry_message(1, "HTTP 429 Too Many Requests", 5, 4, false);
        assert_eq!(app.state.messages.len(), 1);
        assert!(app.state.messages[0].content.contains("in 4s"));

        app.update_llm_retry_message(1, "HTTP 429 Too Many Requests", 5, 0, false);
        assert_eq!(app.state.messages.len(), 1);
        assert!(app.state.messages[0].content.contains("now"));

        app.update_llm_retry_message(2, "connection reset", 1, 1, true);
        assert_eq!(app.state.messages.len(), 2);
        assert!(app.state.messages[1].content.contains("retry #2 in 1s"));

        let long_reason = format!("HTTP 429: {}tail", "x".repeat(240));
        app.update_llm_retry_message(3, &long_reason, 1, 1, true);
        assert!(app.state.messages[2].content.ends_with("tail"));
    }

    #[tokio::test]
    async fn ctrl_h_from_terminal_is_handled_as_backspace() {
        let mut app = test_tui_app();
        app.state.input.set_text("hello".into());

        app.handle_key(KeyEvent::new(KeyCode::Char('h'), KeyModifiers::CONTROL))
            .await
            .unwrap();

        assert_eq!(app.state.input.text, "hell");
    }

    #[tokio::test]
    async fn unrecognized_control_chord_is_not_inserted_as_text() {
        let mut app = test_tui_app();
        app.state.input.set_text("hello".into());

        app.handle_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL))
            .await
            .unwrap();

        assert_eq!(app.state.input.text, "hello");
    }

    #[tokio::test]
    async fn release_events_are_ignored_while_repeat_events_keep_typing() {
        let mut app = test_tui_app();
        let release = KeyEvent::new_with_kind(
            KeyCode::Char('x'),
            KeyModifiers::NONE,
            crossterm::event::KeyEventKind::Release,
        );
        let repeat = KeyEvent::new_with_kind(
            KeyCode::Char('y'),
            KeyModifiers::NONE,
            crossterm::event::KeyEventKind::Repeat,
        );

        app.handle_key(release).await.unwrap();
        app.handle_key(repeat).await.unwrap();

        assert_eq!(app.state.input.text, "y");
    }

    #[tokio::test]
    async fn double_and_triple_click_select_word_and_line() {
        let mut app = test_tui_app();
        app.state.transcript_area = ratatui::layout::Rect::new(0, 0, 80, 10);
        app.state.select_rows = vec![crate::selection::SelectRow {
            plain: "  hello world".into(),
            content_col: 2,
        }];
        let mouse = |kind| crossterm::event::MouseEvent {
            kind,
            column: 4,
            row: 0,
            modifiers: KeyModifiers::NONE,
        };
        let mut scroll_delta = 0;

        app.collect_mouse(
            mouse(MouseEventKind::Down(MouseButton::Left)),
            &mut scroll_delta,
        );
        app.collect_mouse(
            mouse(MouseEventKind::Up(MouseButton::Left)),
            &mut scroll_delta,
        );
        assert!(app.state.selection.is_none());
        assert_eq!(app.state.click_history.last().unwrap().count, 1);

        app.collect_mouse(
            mouse(MouseEventKind::Down(MouseButton::Left)),
            &mut scroll_delta,
        );
        app.collect_mouse(
            mouse(MouseEventKind::Up(MouseButton::Left)),
            &mut scroll_delta,
        );
        assert_eq!(app.selection_copy_text().as_deref(), Some("hello"));
        assert_eq!(app.state.click_history.last().unwrap().count, 2);

        app.collect_mouse(
            mouse(MouseEventKind::Down(MouseButton::Left)),
            &mut scroll_delta,
        );
        app.collect_mouse(
            mouse(MouseEventKind::Up(MouseButton::Left)),
            &mut scroll_delta,
        );
        assert_eq!(app.selection_copy_text().as_deref(), Some("hello world"));
        assert_eq!(app.state.click_history.last().unwrap().count, 3);
    }

    #[tokio::test]
    async fn composer_mouse_drag_selects_and_double_click_selects_word() {
        let mut app = test_tui_app();
        app.state.input.set_text("hello composer world".into());
        // Fake composer geometry from a rendered frame: content at row 5,
        // wide enough that no soft-wrap happens (ASCII → col == byte).
        app.state.input_area = ratatui::layout::Rect::new(0, 5, 40, 3);
        app.state.input_content_width = 40;
        app.state.input_scroll = 0;
        let mouse = |kind, column, row| crossterm::event::MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        };
        let mut scroll_delta = 0;

        // Drag across "composer" (bytes 6..14).
        app.collect_mouse(
            mouse(MouseEventKind::Down(MouseButton::Left), 6, 5),
            &mut scroll_delta,
        );
        app.collect_mouse(
            mouse(MouseEventKind::Drag(MouseButton::Left), 14, 5),
            &mut scroll_delta,
        );
        app.collect_mouse(
            mouse(MouseEventKind::Up(MouseButton::Left), 14, 5),
            &mut scroll_delta,
        );
        assert_eq!(app.state.input.selected_text().as_deref(), Some("composer"));
        assert!(!app.state.selection_dragging);

        // Double click selects the word under the pointer.
        app.collect_mouse(
            mouse(MouseEventKind::Down(MouseButton::Left), 16, 5),
            &mut scroll_delta,
        );
        app.collect_mouse(
            mouse(MouseEventKind::Up(MouseButton::Left), 16, 5),
            &mut scroll_delta,
        );
        app.collect_mouse(
            mouse(MouseEventKind::Down(MouseButton::Left), 16, 5),
            &mut scroll_delta,
        );
        app.collect_mouse(
            mouse(MouseEventKind::Up(MouseButton::Left), 16, 5),
            &mut scroll_delta,
        );
        assert_eq!(app.state.input.selected_text().as_deref(), Some("world"));

        // A plain click collapses to just the caret.
        app.collect_mouse(
            mouse(MouseEventKind::Down(MouseButton::Left), 2, 5),
            &mut scroll_delta,
        );
        app.collect_mouse(
            mouse(MouseEventKind::Up(MouseButton::Left), 2, 5),
            &mut scroll_delta,
        );
        assert!(!app.state.input.selection_active());
        assert_eq!(app.state.input.cursor, 2);
    }

    #[test]
    fn idle_ticks_do_not_request_high_frequency_redraws() {
        assert!(!tick_requires_redraw(1, 2, false, true));
        assert!(!tick_requires_redraw(1, 2, true, true));
        assert!(tick_requires_redraw(3, 4, true, true));
        assert!(tick_requires_redraw(79, 80, false, true));
        assert!(tick_requires_redraw(99, 100, false, true));
        // When periodic redraws are suppressed (idle past the cutoff), nothing
        // fires — not even spinner animation frames.  Real data updates refresh
        // `last_content_at`, so the spinner keeps turning while the agent loop
        // is actually producing output.
        assert!(!tick_requires_redraw(79, 80, false, false));
        assert!(!tick_requires_redraw(99, 100, false, false));
        assert!(!tick_requires_redraw(3, 4, true, false));
        assert!(!tick_requires_redraw(1, 2, true, false));
    }

    #[test]
    fn stream_events_are_rate_limited_but_boundaries_render_immediately() {
        let frame_for = |event: AgentEvent| Frame::Event {
            event: "agent".into(),
            scope: None,
            data: serde_json::to_value(event).unwrap(),
        };
        assert_eq!(
            server_event_redraw(&frame_for(AgentEvent::MessageDelta {
                session_id: "s".into(),
                text: "chunk".into(),
            })),
            ServerEventRedraw::Stream
        );
        assert_eq!(
            server_event_redraw(&frame_for(AgentEvent::ThinkingDelta {
                session_id: "s".into(),
                text: "thought".into(),
            })),
            ServerEventRedraw::Stream
        );
        assert_eq!(
            server_event_redraw(&frame_for(AgentEvent::Heartbeat {
                session_id: "s".into(),
            })),
            ServerEventRedraw::None
        );
        assert_eq!(
            server_event_redraw(&frame_for(AgentEvent::ToolCall {
                session_id: "s".into(),
                tool_call_id: "tool".into(),
                tool_name: "Read".into(),
                input: serde_json::json!({}),
            })),
            ServerEventRedraw::Immediate
        );
    }

    #[test]
    fn pending_stream_draw_becomes_due_at_twenty_fps() {
        let start = std::time::Instant::now();
        assert!(!stream_redraw_due(
            true,
            start,
            start + STREAM_DRAW_INTERVAL - std::time::Duration::from_millis(1)
        ));
        assert!(stream_redraw_due(true, start, start + STREAM_DRAW_INTERVAL));
        assert!(!stream_redraw_due(
            false,
            start,
            start + STREAM_DRAW_INTERVAL
        ));
    }

    #[test]
    fn full_repaint_interval_parses_from_env_semantics() {
        // Default / invalid / zero-disable all behave as documented.
        assert_eq!(
            parse_full_repaint_interval("10"),
            std::time::Duration::from_secs(10)
        );
        assert_eq!(
            parse_full_repaint_interval(" 7 "),
            std::time::Duration::from_secs(7)
        );
        assert_eq!(
            parse_full_repaint_interval("not-a-number"),
            DEFAULT_FULL_REPAINT_INTERVAL
        );
        assert_eq!(parse_full_repaint_interval("0"), std::time::Duration::ZERO);
    }

    #[tokio::test]
    async fn f5_forces_a_full_redraw_flag() {
        let mut app = test_tui_app();
        assert!(!app.force_full_redraw);
        app.handle_key(KeyEvent::new(KeyCode::F(5), KeyModifiers::NONE))
            .await
            .unwrap();
        assert!(app.force_full_redraw);
    }

    #[tokio::test]
    async fn ctrl_l_still_reaches_the_editor_for_toggle_expand() {
        // Ctrl+L must NOT be stolen by the global redraw path: it toggles the
        // expanded input box. F5 owns the repaint action instead.
        let mut app = test_tui_app();
        app.handle_key(KeyEvent::new(KeyCode::Char('l'), KeyModifiers::CONTROL))
            .await
            .unwrap();
        assert!(!app.force_full_redraw);
    }

    #[tokio::test]
    async fn plain_mouse_movement_does_not_request_a_redraw() {
        let mut app = test_tui_app();
        let mut scroll_delta = 0;

        let changed = app.collect_mouse(
            crossterm::event::MouseEvent {
                kind: MouseEventKind::Moved,
                column: 12,
                row: 4,
                modifiers: KeyModifiers::NONE,
            },
            &mut scroll_delta,
        );

        assert!(!changed);
        assert_eq!(app.state.last_mouse, Some((12, 4)));
    }

    #[tokio::test]
    async fn reaching_loaded_history_top_requests_only_one_page() {
        let mut app = test_tui_app();
        app.state.session_id = Some("history-session".into());
        app.state.history_oldest_index = Some(80);
        app.state.content_lines = 100;
        app.state.viewport_height = 20;
        app.state.scroll_up = 80;

        app.enqueue_earlier_history_if_at_top();
        app.enqueue_earlier_history_if_at_top();

        assert!(app.state.history_loading);
        assert!(!app.state.follow_bottom);
        assert!(app
            .jobs
            .pending
            .contains_key(&crate::async_jobs::JobChannel::SessionHistory));
    }

    #[tokio::test]
    async fn scrolling_down_does_not_request_earlier_history() {
        let mut app = test_tui_app();
        app.state.session_id = Some("history-session".into());
        app.state.history_oldest_index = Some(80);
        let mut scroll_delta = -3;

        app.flush_pending_scroll(&mut scroll_delta);

        assert!(!app.state.history_loading);
        assert!(!app
            .jobs
            .pending
            .contains_key(&crate::async_jobs::JobChannel::SessionHistory));
    }

    #[tokio::test]
    async fn applied_scroll_forces_a_full_redraw() {
        // Ghost-text healing: every applied scroll must schedule a full
        // repaint (the F5 path) so terminal-side divergence never lingers
        // behind a sparse diff.
        let mut app = test_tui_app();
        let mut scroll_delta = 0;

        app.flush_pending_scroll(&mut scroll_delta);
        assert!(!app.force_full_redraw, "no scroll -> no forced repaint");

        scroll_delta = -2;
        app.flush_pending_scroll(&mut scroll_delta);
        assert!(app.force_full_redraw);
        assert_eq!(scroll_delta, 0);
    }

    fn user_msg(content: &str, delivery: crate::prompt_queue::DeliveryState) -> DisplayMessage {
        DisplayMessage {
            role: MessageRole::User,
            content: content.to_string(),
            thinking: None,
            parts: Vec::new(),
            tool_calls: Vec::new(),
            delivery,
            idempotency_key: None,
            thinking_ms: None,
            thinking_expanded: None,
            group_overrides: Vec::new(),
        }
    }

    #[test]
    fn notification_prompt_uses_last_delivered_user_input() {
        let messages = vec![
            user_msg("first request", crate::prompt_queue::DeliveryState::Sent),
            user_msg("second request", crate::prompt_queue::DeliveryState::Sent),
        ];
        assert_eq!(notification_prompt(&messages), "second request");
    }

    #[test]
    fn notification_prompt_takes_first_line_caps_and_sanitizes() {
        let messages = vec![user_msg(
            "fix the bug \u{1b}]9;evil\u{7} and a very long tail that must be cut off",
            crate::prompt_queue::DeliveryState::Sent,
        )];
        let out = notification_prompt(&messages);
        assert!(!out.contains('\u{1b}'));
        assert!(!out.contains("evil"));
        assert!(out.chars().count() <= 31, "30 chars + ellipsis, got {out}");
        assert!(out.ends_with('…'));

        // Queued (not yet delivered) prompts are ignored.
        let queued = vec![user_msg(
            "queued only",
            crate::prompt_queue::DeliveryState::Queued,
        )];
        assert_eq!(notification_prompt(&queued), "turn completed");

        assert_eq!(notification_prompt(&[]), "turn completed");
    }

    #[tokio::test]
    async fn loaded_history_page_waits_for_another_scroll_before_continuing() {
        let mut app = test_tui_app();
        app.state.session_id = Some("history-session".into());
        app.state.history_oldest_index = Some(80);
        app.state.history_loading = true;

        app.apply_session_history_page(
            "history-session",
            80,
            serde_json::json!({
                "messages": [{
                    "role": "user",
                    "content": [{"type": "text", "text": "older prompt"}]
                }],
                "history": {
                    "oldest_index": 40,
                    "older_available": true
                }
            }),
        );

        assert_eq!(app.state.messages.len(), 1);
        assert_eq!(app.state.history_oldest_index, Some(40));
        assert!(!app.state.history_loading);
        assert!(!app
            .jobs
            .pending
            .contains_key(&crate::async_jobs::JobChannel::SessionHistory));
    }

    #[test]
    fn reconnect_guidance_is_only_used_for_remote_connections() {
        let remote = connection_loss_message(true, "peer closed");
        assert!(remote.contains("--connect"));
        assert!(remote.contains("reconnect"));

        let embedded = connection_loss_message(false, "peer closed");
        assert!(embedded.contains("Embedded agent"));
        assert!(!embedded.contains("--connect"));
        assert!(!embedded.contains("reconnect"));
    }

    #[tokio::test]
    async fn ctrl_g_toggles_the_btw_workspace_without_cancelling_streaming() {
        let mut app = test_tui_app();
        app.state.session_id = Some("session-btw".into());
        app.state.btw.streaming = true;

        app.handle_key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL))
            .await
            .unwrap();
        assert_eq!(app.state.mode, AppMode::Btw);
        assert!(app.state.btw.open);
        assert!(app.state.btw.streaming);

        app.handle_key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL))
            .await
            .unwrap();
        assert_eq!(app.state.mode, AppMode::Normal);
        assert!(!app.state.btw.open);
        assert!(app.state.btw.streaming);
    }

    #[tokio::test]
    async fn enter_queues_another_btw_question_while_streaming() {
        let mut app = test_tui_app();
        app.state.session_id = Some("session-btw".into());
        app.enter_btw_view();
        app.state.btw.streaming = true;
        app.state.input.set_text("follow-up".into());

        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            .await
            .unwrap();

        assert!(app.state.input.is_empty());
        assert_eq!(app.state.btw.pending_questions.len(), 1);
        assert_eq!(app.state.btw.pending_questions[0].question, "follow-up");
        assert!(app.state.prompt_queue.is_empty());
    }

    #[tokio::test]
    async fn slash_btw_without_a_question_opens_the_workspace() {
        let mut app = test_tui_app();
        app.state.input.set_text("/btw".into());

        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            .await
            .unwrap();

        assert_eq!(app.state.mode, AppMode::Btw);
        assert!(app.state.btw.open);
    }

    #[tokio::test]
    async fn accepted_partial_slash_command_clears_the_composer_immediately() {
        let mut app = test_tui_app();
        let session_id = format!("session-slash-{}", uuid::Uuid::new_v4());
        app.state.session_id = Some(session_id.clone());
        app.state.session_views.insert(
            session_id.clone(),
            crate::session_view::SessionViewState {
                draft: "/sess".into(),
                cursor: 5,
                ..Default::default()
            },
        );
        crate::draft_store::save_draft(&session_id, "/sess", 5).unwrap();
        app.state.input.set_text("/sess".into());
        app.state.refresh_slash_menu();

        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            .await
            .unwrap();

        assert!(app.state.input.is_empty());
        assert!(app.state.slash_menu.is_none());
        assert!(app
            .state
            .session_views
            .get(&session_id)
            .is_some_and(|view| view.draft.is_empty() && view.cursor == 0));
        assert!(crate::draft_store::load_draft(&session_id).is_none());
        assert!(app
            .state
            .list_picker
            .as_ref()
            .is_some_and(|picker| picker.kind == ListPickerKind::Session));
    }

    #[tokio::test]
    async fn session_picker_tab_toggles_all_workspaces_and_filters_by_workspace() {
        let mut app = test_tui_app();
        let current_workspace = app.state.working_dir.to_string_lossy().into_owned();
        let other_workspace = std::env::temp_dir()
            .join("kkagent-other-workspace-search-token")
            .to_string_lossy()
            .into_owned();
        app.state.session_id = Some("current-session".into());
        app.replace_list_picker(ListPickerState {
            kind: ListPickerKind::Session,
            title: String::new(),
            items: Vec::new(),
            selected: 0,
            filter: String::new(),
            all_items: Vec::new(),
        });
        app.apply_session_picker_list(serde_json::json!({
            "sessions": [
                {
                    "session_id": "current-session",
                    "working_dir": current_workspace,
                    "title": "current project",
                    "is_custom_title": true,
                    "empty": false
                },
                {
                    "session_id": "other-session",
                    "working_dir": other_workspace,
                    "title": "another project",
                    "is_custom_title": true,
                    "empty": false
                }
            ]
        }));

        let picker = app.state.list_picker.as_ref().unwrap();
        assert_eq!(picker.items.len(), 1);
        assert_eq!(picker.items[0].id, "current-session");
        assert!(picker.title.contains("current workspace"));

        app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE))
            .await
            .unwrap();

        let picker = app.state.list_picker.as_mut().unwrap();
        assert_eq!(picker.items.len(), 2);
        assert!(picker.title.contains("all workspaces"));
        picker.filter = "other-workspace-search-token".into();
        app.apply_session_picker_filter();
        let picker = app.state.list_picker.as_ref().unwrap();
        assert_eq!(picker.items.len(), 1);
        assert_eq!(picker.items[0].id, "other-session");
    }

    #[tokio::test]
    async fn session_picker_stays_open_when_only_other_workspaces_have_sessions() {
        let mut app = test_tui_app();
        let other_workspace = std::env::temp_dir()
            .join("kkagent-only-other-workspace")
            .to_string_lossy()
            .into_owned();
        app.replace_list_picker(ListPickerState {
            kind: ListPickerKind::Session,
            title: String::new(),
            items: Vec::new(),
            selected: 0,
            filter: String::new(),
            all_items: Vec::new(),
        });

        app.apply_session_picker_list(serde_json::json!({
            "sessions": [{
                "session_id": "other-session",
                "working_dir": other_workspace,
                "title": "another project",
                "is_custom_title": true,
                "empty": false
            }]
        }));

        let picker = app.state.list_picker.as_ref().unwrap();
        assert!(picker.items.is_empty());
        assert!(picker.title.contains("Tab show all"));
        assert_eq!(app.state.session_picker_entries.len(), 1);
    }

    #[tokio::test]
    async fn session_picker_detail_shows_created_and_updated_times() {
        let mut app = test_tui_app();
        let workspace = app.state.working_dir.to_string_lossy().into_owned();
        app.state.session_id = Some("timed-session".into());
        app.replace_list_picker(ListPickerState {
            kind: ListPickerKind::Session,
            title: String::new(),
            items: Vec::new(),
            selected: 0,
            filter: String::new(),
            all_items: Vec::new(),
        });
        // created 10 minutes before `updated`, updated 2 minutes before now.
        let updated = chrono::Utc::now().timestamp_millis() - 2 * 60_000;
        let created = updated - 10 * 60_000;
        app.apply_session_picker_list(serde_json::json!({
            "sessions": [{
                "session_id": "timed-session",
                "working_dir": workspace,
                "title": "timed",
                "is_custom_title": true,
                "empty": false,
                "created_at": created,
                "updated_at": updated
            }]
        }));

        let picker = app.state.list_picker.as_ref().unwrap();
        assert_eq!(picker.items.len(), 1);
        let detail = &picker.items[0].detail;
        assert!(detail.contains("created "), "{detail:?}");
        // Hour- and midnight-boundary safe: the created annotation is either
        // `HH:MM` (same local day) or `MM-DD HH:MM` (older), and the update age
        // is the coarse relative `2m`.
        let created_part = detail.split("created ").nth(1).unwrap_or_default();
        let time_part = created_part
            .split(' ')
            .find(|token| token.contains(':'))
            .unwrap_or_default();
        assert!(
            !time_part.is_empty() && time_part.chars().all(|c| c.is_ascii_digit() || c == ':'),
            "{detail:?}"
        );
        assert!(detail.contains("updated 2m"), "{detail:?}");

        // Sessions without timestamps keep the plain detail line.
        app.apply_session_picker_list(serde_json::json!({
            "sessions": [{
                "session_id": "timed-session",
                "working_dir": workspace,
                "title": "timed",
                "is_custom_title": true,
                "empty": false
            }]
        }));
        let picker = app.state.list_picker.as_ref().unwrap();
        assert!(!picker.items[0].detail.contains("created "));
    }

    #[tokio::test]
    async fn footer_strip_refresh_does_not_clobber_an_open_session_picker() {
        let mut app = test_tui_app();
        let workspace = app.state.working_dir.to_string_lossy().into_owned();
        app.state.session_id = Some("session-a".into());
        app.replace_list_picker(ListPickerState {
            kind: ListPickerKind::Session,
            title: String::new(),
            items: Vec::new(),
            selected: 0,
            filter: String::new(),
            all_items: Vec::new(),
        });
        // Picker list loaded with several same-workspace sessions.
        app.apply_rpc_job_ok(
            crate::async_jobs::JobChannel::SessionsPicker,
            "sessions.list",
            serde_json::json!({
                "sessions": [
                    {"session_id": "session-a", "working_dir": workspace, "title": "a",
                     "is_custom_title": true, "empty": false},
                    {"session_id": "session-b", "working_dir": workspace, "title": "b",
                     "is_custom_title": true, "empty": false}
                ]
            }),
        );
        assert_eq!(
            app.state.list_picker.as_ref().unwrap().items.len(),
            2,
            "picker must show both same-workspace sessions"
        );

        // A periodic footer strip refresh (separate channel, different limit)
        // lands while the picker is open: it updates the strip, never the picker.
        app.apply_rpc_job_ok(
            crate::async_jobs::JobChannel::SessionsList,
            "sessions.list",
            serde_json::json!({
                "sessions": [
                    {"session_id": "session-a", "working_dir": workspace, "title": "a",
                     "is_custom_title": true, "empty": false}
                ]
            }),
        );
        assert_eq!(
            app.state.list_picker.as_ref().unwrap().items.len(),
            2,
            "footer refresh must not rebuild the open picker"
        );
        assert!(!app.state.workspace_sessions.entries.is_empty());
    }

    #[tokio::test]
    async fn cross_workspace_session_selection_resumes_in_its_own_workspace() {
        use futures::FutureExt;
        use std::sync::Arc;

        let target_workspace = std::env::temp_dir()
            .join("kkagent-resume-other-workspace")
            .to_string_lossy()
            .into_owned();
        let (client_transport, server_transport) =
            kkagent_rpc::transport::memory::create_memory_pair();
        let (event_tx, event_rx) = tokio::sync::mpsc::channel(16);
        let rpc = kkagent_rpc::RpcClient::new(client_transport, event_tx);
        let client = kkagent_client::KkagentClient::new(rpc, event_rx);
        let (params_tx, mut params_rx) = tokio::sync::mpsc::unbounded_channel();
        let handler: kkagent_rpc::server::RequestHandler =
            Arc::new(move |_id, method, params, _event_tx| {
                let params_tx = params_tx.clone();
                async move {
                    if method == "session.resume" {
                        let _ = params_tx.send(params.unwrap_or_default());
                    }
                    Err((-32602, "test stop".into()))
                }
                .boxed()
            });
        tokio::spawn(async move {
            kkagent_rpc::RpcServer::new(handler)
                .serve(server_transport)
                .await;
        });
        let mut app = TuiApp::new(AppConfig::default(), client);
        app.state.session_id = Some("current-session".into());
        app.state.session_picker_entries = vec![SessionPickerEntry {
            item: ListPickerItem {
                id: "other-session".into(),
                label: "other".into(),
                detail: String::new(),
            },
            workspace: target_workspace.clone(),
            same_workspace: false,
        }];
        app.replace_list_picker(ListPickerState {
            kind: ListPickerKind::Session,
            title: String::new(),
            items: vec![app.state.session_picker_entries[0].item.clone()],
            selected: 0,
            filter: String::new(),
            all_items: Vec::new(),
        });

        app.apply_list_picker().await.unwrap();

        let params = tokio::time::timeout(std::time::Duration::from_secs(1), params_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(params["session_id"], "other-session");
        assert_eq!(params["workspace"], target_workspace);
    }

    #[tokio::test]
    async fn session_restore_drops_legacy_consumed_slash_drafts() {
        let mut app = test_tui_app();
        let session_id = format!("legacy-slash-{}", uuid::Uuid::new_v4());
        crate::draft_store::save_draft(&session_id, "/sessions ", 10).unwrap();

        app.restore_session_view(&session_id);

        assert!(app.state.input.is_empty());
        assert!(crate::draft_store::load_draft(&session_id).is_none());

        let argument_session = format!("argument-slash-{}", uuid::Uuid::new_v4());
        crate::draft_store::save_draft(&argument_session, "/compact ", 9).unwrap();
        app.restore_session_view(&argument_session);
        assert_eq!(app.state.input.text, "/compact ");
        crate::draft_store::clear_draft(&argument_session);
    }

    #[test]
    fn empty_composer_removes_the_persisted_session_draft() {
        let session_id = format!("empty-draft-{}", uuid::Uuid::new_v4());
        crate::draft_store::save_draft(&session_id, "stale input", 4).unwrap();
        let input = crate::input::InputState::new();

        persist_composer_draft(&session_id, &input);

        assert!(crate::draft_store::load_draft(&session_id).is_none());
    }

    #[tokio::test]
    async fn selecting_the_current_session_does_not_resume_stale_cached_state() {
        let mut app = test_tui_app();
        app.state.session_id = Some("current-session".into());
        app.state.session_runtime_states.insert(
            "current-session".into(),
            SessionRuntimeState::capture(&app.state),
        );
        app.replace_list_picker(ListPickerState {
            kind: ListPickerKind::Session,
            title: "Sessions".into(),
            items: vec![ListPickerItem {
                id: "current-session".into(),
                label: "current-session".into(),
                detail: String::new(),
            }],
            selected: 0,
            filter: String::new(),
            all_items: Vec::new(),
        });

        app.apply_list_picker().await.unwrap();

        assert!(app.state.input.is_empty());
        assert!(app
            .state
            .session_runtime_states
            .contains_key("current-session"));
        assert!(app.state.list_picker.is_none());
    }

    #[tokio::test]
    async fn partial_slash_command_that_needs_arguments_keeps_the_completion() {
        let mut app = test_tui_app();
        app.state.input.set_text("/comp".into());
        app.state.refresh_slash_menu();

        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            .await
            .unwrap();

        assert_eq!(app.state.input.text, "/compact ");
        assert!(app.state.slash_menu.is_none());
    }

    #[tokio::test]
    async fn selecting_a_real_session_does_not_hide_the_btw_surface() {
        let mut app = test_tui_app();
        app.state.session_id = Some("session-btw".into());
        app.state.workspace_sessions.set_entries(
            vec![crate::chrome::WorkspaceSessionEntry {
                id: "session-btw".into(),
                title: "main".into(),
                status: SessionStatus::Idle,
                dirty: false,
                needs_attention: false,
                working_dir: None,
                primary_workspace: true,
            }],
            Some("session-btw"),
        );
        app.enter_btw_view();

        app.activate_workspace_target("session-btw").await.unwrap();

        assert_eq!(app.state.mode, AppMode::Btw);
        assert!(app.state.btw.open);
        assert_eq!(
            app.state.workspace_sessions.active_id(),
            Some("session-btw")
        );
    }

    #[tokio::test]
    async fn ctrl_d_clears_the_btw_workspace_without_deleting_the_real_session() {
        let mut app = test_tui_app();
        app.state.session_id = Some("real-session".into());
        app.enter_btw_view();
        app.state.btw.turns.push(crate::panes::BtwTurnView {
            question: "old question".into(),
            answer: "old answer".into(),
            thinking: Some("old thinking".into()),
        });
        app.state
            .btw
            .enqueue("real-session".into(), "queued".into());

        app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL))
            .await
            .unwrap();

        assert_eq!(app.state.mode, AppMode::Normal);
        assert_eq!(app.state.session_id.as_deref(), Some("real-session"));
        assert!(app.state.btw.turns.is_empty());
        assert!(app.state.btw.pending_questions.is_empty());
        assert!(app.state.workspace_sessions.entries.is_empty());
    }

    #[tokio::test]
    async fn workspace_strip_keeps_all_open_sessions_until_ctrl_d_closes_them() {
        let mut app = test_tui_app();
        app.state.session_id = Some("current".into());
        app.state.tab_strip.ensure_active("current", "current");
        app.state.tab_strip.ensure_tab("running", "running");
        app.state
            .tab_strip
            .set_status("running", SessionStatus::ToolExecuting);
        app.state.tab_strip.ensure_tab("idle", "idle");

        app.apply_workspace_sessions_list(Some(serde_json::json!({
            "sessions": [
                {"session_id": "current", "title": "current", "empty": false}
            ]
        })));

        let visible_ids = app
            .state
            .workspace_sessions
            .entries
            .iter()
            .map(|entry| entry.id.as_str())
            .collect::<Vec<_>>();
        assert!(visible_ids.contains(&"current"));
        assert!(visible_ids.contains(&"running"));
        assert!(visible_ids.contains(&"idle"));
    }

    #[tokio::test]
    async fn stale_sessions_list_cannot_resurrect_a_closed_tab() {
        // Ctrl-D closed "current" (tombstoned) and the follow-up switch to
        // another session has not landed yet: state.session_id is still the
        // closed id. A stale sessions.list response must neither re-add the
        // row nor re-open the tab in tab_strip.
        let mut app = test_tui_app();
        app.state.session_id = Some("closed".into());
        app.state.tab_strip.ensure_active("closed", "closed");
        app.state.tab_strip.ensure_tab("other", "other");
        // Mirror confirm_delete_session's non-permanent branch: tab removed
        // from the strip, tombstone recorded, session switch still pending.
        app.state.tab_strip.tabs.retain(|t| t.id != "closed");
        app.state.closed_tab_ids.insert("closed".into());

        app.apply_workspace_sessions_list(Some(serde_json::json!({
            "sessions": [
                {"session_id": "closed", "title": "closed", "empty": false},
                {"session_id": "other", "title": "other", "empty": false}
            ]
        })));

        let visible_ids = app
            .state
            .workspace_sessions
            .entries
            .iter()
            .map(|entry| entry.id.as_str())
            .collect::<Vec<_>>();
        assert!(!visible_ids.contains(&"closed"));
        assert!(visible_ids.contains(&"other"));
        assert!(!app
            .state
            .tab_strip
            .tabs
            .iter()
            .any(|tab| tab.id == "closed"));
    }

    #[tokio::test]
    async fn resuming_a_session_clears_its_closed_tab_tombstone() {
        let mut app = test_tui_app();
        app.state.session_id = Some("current".into());
        app.state.tab_strip.ensure_active("current", "current");
        app.state.closed_tab_ids.insert("reopened".into());

        // Cached-switch path clears the tombstone when the session lands.
        app.activate_cached_session(
            "reopened",
            SessionRuntimeState::capture(&app.state),
            std::time::Instant::now(),
        );

        assert!(!app.state.closed_tab_ids.contains("reopened"));
        assert!(app
            .state
            .tab_strip
            .tabs
            .iter()
            .any(|tab| tab.id == "reopened"));
    }

    #[tokio::test]
    async fn switching_preserves_an_empty_open_session() {
        let mut app = test_tui_app();
        app.state.session_id = Some("running".into());
        app.state.status = SessionStatus::Idle;
        app.state.tab_strip.ensure_active("running", "running");

        let leaving_id = app.cache_active_session_state("target");

        assert_eq!(leaving_id.as_deref(), Some("running"));
        assert!(app
            .state
            .tab_strip
            .tabs
            .iter()
            .any(|tab| tab.id == "running"));
        assert!(app
            .state
            .session_runtime_states
            .get("running")
            .is_some_and(|runtime| runtime.status == SessionStatus::Idle));
    }

    #[tokio::test]
    async fn ctrl_d_stops_a_running_session_before_the_next_press_closes_it() {
        use futures::FutureExt;
        use std::sync::Arc;

        let (client_transport, server_transport) =
            kkagent_rpc::transport::memory::create_memory_pair();
        let (event_tx, event_rx) = tokio::sync::mpsc::channel(16);
        let rpc = kkagent_rpc::RpcClient::new(client_transport, event_tx);
        let client = kkagent_client::KkagentClient::new(rpc, event_rx);
        let (interrupt_tx, mut interrupt_rx) = tokio::sync::mpsc::unbounded_channel();
        let handler: kkagent_rpc::server::RequestHandler =
            Arc::new(move |_id, method, params, _event_tx| {
                let interrupt_tx = interrupt_tx.clone();
                async move {
                    match method.as_str() {
                        "session.interrupt" => {
                            interrupt_tx.send(params.unwrap()).unwrap();
                            Ok(serde_json::json!({"ok": true}))
                        }
                        "sessions.list" => Ok(serde_json::json!({"sessions": []})),
                        "usage.history" => Ok(serde_json::json!({"days": 30, "available": false})),
                        other => panic!("unexpected RPC method: {other}"),
                    }
                }
                .boxed()
            });
        tokio::spawn(async move {
            kkagent_rpc::RpcServer::new(handler)
                .serve(server_transport)
                .await;
        });

        let mut app = TuiApp::new(AppConfig::default(), client);
        let mut fallback_state = AppState::new(PermissionMode::Manual, false);
        fallback_state.session_id = Some("fallback".into());
        fallback_state.status = SessionStatus::Idle;
        app.state.session_runtime_states.insert(
            "fallback".into(),
            SessionRuntimeState::capture(&fallback_state),
        );

        app.state.session_id = Some("running".into());
        app.state.status = SessionStatus::Thinking;
        app.state.messages.push(DisplayMessage {
            role: MessageRole::User,
            content: "keep this session".into(),
            thinking: None,
            parts: Vec::new(),
            tool_calls: Vec::new(),
            delivery: crate::prompt_queue::DeliveryState::Sent,
            idempotency_key: None,
            thinking_ms: None,
            thinking_expanded: None,
            group_overrides: Vec::new(),
        });
        app.state.tab_strip.ensure_active("running", "running");
        app.state.tab_strip.ensure_tab("fallback", "fallback");
        app.state
            .tab_strip
            .set_status("running", SessionStatus::Thinking);
        app.state.workspace_sessions.set_entries(
            vec![
                crate::chrome::WorkspaceSessionEntry {
                    id: "running".into(),
                    title: "running".into(),
                    status: SessionStatus::Thinking,
                    dirty: false,
                    needs_attention: false,
                    working_dir: None,
                    primary_workspace: true,
                },
                crate::chrome::WorkspaceSessionEntry {
                    id: "fallback".into(),
                    title: "fallback".into(),
                    status: SessionStatus::Idle,
                    dirty: false,
                    needs_attention: false,
                    working_dir: None,
                    primary_workspace: true,
                },
            ],
            Some("running"),
        );

        let ctrl_d = KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL);
        app.handle_key(ctrl_d).await.unwrap();

        assert_eq!(app.state.status, SessionStatus::Cancelling);
        assert_eq!(app.state.session_id.as_deref(), Some("running"));
        assert!(app
            .state
            .workspace_sessions
            .entries
            .iter()
            .any(|entry| entry.id == "running"));
        assert_eq!(
            interrupt_rx
                .recv()
                .await
                .and_then(|params| params.get("session_id").cloned()),
            Some(serde_json::json!("running"))
        );

        app.handle_server_event(Frame::Event {
            event: "agent".into(),
            scope: None,
            data: serde_json::to_value(AgentEvent::TurnEnd {
                session_id: "running".into(),
            })
            .unwrap(),
        });
        assert_eq!(app.state.status, SessionStatus::Idle);

        app.handle_key(ctrl_d).await.unwrap();

        assert_eq!(app.state.session_id.as_deref(), Some("fallback"));
        assert!(!app
            .state
            .workspace_sessions
            .entries
            .iter()
            .any(|entry| entry.id == "running"));
        assert!(!app
            .state
            .tab_strip
            .tabs
            .iter()
            .any(|tab| tab.id == "running"));
        assert!(app.state.session_delete_confirm.is_none());
    }

    #[tokio::test]
    async fn usage_update_refreshes_latest_request_and_session_semantics() {
        let mut app = test_tui_app();
        app.state.session_id = Some("s".into());

        // Anthropic-style pure cache-read request: input excludes cache
        // buckets, no cache write happened, nearly everything hit the cache.
        let usage = kkagent_protocol::TokenUsage {
            input_tokens: 500,
            output_tokens: 200,
            cache_creation_input_tokens: 0,
            cache_read_input_tokens: 95_000,
            input_includes_cache: Some(false),
        };
        app.handle_server_event(Frame::Event {
            event: "agent".into(),
            scope: None,
            data: serde_json::to_value(AgentEvent::UsageUpdate {
                session_id: "s".into(),
                usage: usage.clone(),
                model: Some("m".into()),
                context_window: Some(200_000),
                context: None,
                steps: 3,
                turns: 1,
                by_model: Vec::new(),
                // An older server: no cumulative totals, so the client falls
                // back to accumulating the per-call usage itself.
                totals: None,
            })
            .unwrap(),
        });

        // Latest-request snapshot must update live (powers /usage "Latest
        // request" and the footer cache indicator), not only on session
        // switch.
        assert_eq!(app.state.last_step_usage, Some(usage));
        // Footer cache hit: denominator must include the cache buckets, so a
        // pure-read request stays ≤ 100%.
        let hit = app.state.status_bar.cache_hit.expect("cache hit shown");
        assert!(
            hit <= 1.0,
            "cache hit ratio must not exceed 100% (got {hit})"
        );
        // Session totals track the provider semantics flag for their own
        // ratio display.
        assert_eq!(app.state.usage_session.input_includes_cache, Some(false));
        assert_eq!(app.state.usage_session.cache_read_tokens, 95_000);
    }

    /// A delegated run finishing while the session is idle raises the
    /// session totals without a new call of its own. Only the cumulative
    /// numbers move: `approx_tokens` / `last_step_usage` describe the user's
    /// own context and must not be overwritten by a subagent's prompt.
    #[tokio::test]
    async fn session_usage_totals_event_updates_totals_but_not_the_context() {
        let mut app = test_tui_app();
        app.state.session_id = Some("s".into());
        app.state.approx_tokens = 42_000;
        let step = kkagent_protocol::TokenUsage::from_buckets(40_000, 2_000, 0, 0, Some(true));
        app.state.last_step_usage = Some(step.clone());

        app.handle_server_event(Frame::Event {
            event: "agent".into(),
            scope: None,
            data: serde_json::to_value(AgentEvent::SessionUsageTotals {
                session_id: "s".into(),
                totals: kkagent_protocol::TokenUsage::from_buckets(9_000, 700, 0, 0, Some(true)),
                steps: 11,
                turns: 3,
                by_model: vec![kkagent_protocol::ModelUsageEntry {
                    model: "m".into(),
                    location: "subagent".into(),
                    calls: 7,
                    input_tokens: 9_000,
                    output_tokens: 700,
                    cache_creation_input_tokens: 0,
                    cache_read_input_tokens: 0,
                    input_includes_cache: Some(true),
                }],
            })
            .unwrap(),
        });

        assert_eq!(app.state.usage_session.input_tokens, 9_000);
        assert_eq!(app.state.usage_session.output_tokens, 700);
        assert_eq!(app.state.usage_session.steps, 11);
        let subagent = app
            .state
            .usage_by_model
            .get(&("m".to_string(), "subagent".to_string()))
            .expect("the subagent row arrives with the totals");
        assert_eq!(subagent.calls, 7);
        // A subagent's prompt is not the user's context.
        assert_eq!(app.state.approx_tokens, 42_000);
        assert_eq!(app.state.last_step_usage, Some(step));
    }

    /// The server's cumulative `totals` include delegated (subagent) spend,
    /// which the client cannot see by summing per-call events. When the server
    /// sends totals the client must use them rather than keeping its own sum.
    #[tokio::test]
    async fn usage_update_prefers_the_servers_cumulative_totals() {
        let mut app = test_tui_app();
        app.state.session_id = Some("s".into());
        let call = kkagent_protocol::TokenUsage::from_buckets(1_000, 200, 0, 0, Some(true));
        app.handle_server_event(Frame::Event {
            event: "agent".into(),
            scope: None,
            data: serde_json::to_value(AgentEvent::UsageUpdate {
                session_id: "s".into(),
                usage: call.clone(),
                model: Some("m".into()),
                context_window: Some(200_000),
                context: None,
                steps: 4,
                turns: 2,
                by_model: Vec::new(),
                // The session spent much more than this one call: the extra is
                // a subagent's 7 steps.
                totals: Some(kkagent_protocol::TokenUsage::from_buckets(
                    9_000,
                    700,
                    0,
                    0,
                    Some(true),
                )),
            })
            .unwrap(),
        });

        assert_eq!(
            app.state.usage_session.input_tokens, 9_000,
            "totals are the session's, not this call's"
        );
        assert_eq!(app.state.usage_session.output_tokens, 700);
        // The context size still describes the call that just ran, never the
        // session total.
        assert_eq!(app.state.approx_tokens, 1_200);
    }

    /// An older server sends no `totals`: the client keeps accumulating the
    /// per-call events rather than dropping to zero.
    #[tokio::test]
    async fn usage_update_without_totals_keeps_accumulating_per_call() {
        let mut app = test_tui_app();
        app.state.session_id = Some("s".into());
        for _ in 0..2 {
            app.handle_server_event(Frame::Event {
                event: "agent".into(),
                scope: None,
                data: serde_json::to_value(AgentEvent::UsageUpdate {
                    session_id: "s".into(),
                    usage: kkagent_protocol::TokenUsage::from_buckets(100, 10, 0, 0, Some(true)),
                    model: Some("m".into()),
                    context_window: None,
                    context: None,
                    steps: 2,
                    turns: 1,
                    by_model: Vec::new(),
                    totals: None,
                })
                .unwrap(),
            });
        }
        assert_eq!(app.state.usage_session.input_tokens, 200);
        assert_eq!(app.state.usage_session.output_tokens, 20);
    }

    #[tokio::test]
    async fn background_btw_events_continue_updating_the_fixed_workspace() {
        let mut app = test_tui_app();
        app.state.session_id = Some("another-session".into());
        app.state.btw.begin_question("side question");
        app.state.btw.current_session_id = Some("original-session".into());
        app.state.btw.current_agent_id = Some("btw-agent".into());

        for event in [
            AgentEvent::BtwThinkingDelta {
                session_id: "original-session".into(),
                agent_id: "btw-agent".into(),
                text: "reasoning".into(),
            },
            AgentEvent::BtwDelta {
                session_id: "original-session".into(),
                agent_id: "btw-agent".into(),
                text: "answer".into(),
            },
            AgentEvent::BtwEnd {
                session_id: "original-session".into(),
                agent_id: "btw-agent".into(),
                error: None,
            },
        ] {
            app.handle_server_event(Frame::Event {
                event: "agent".into(),
                scope: None,
                data: serde_json::to_value(event).unwrap(),
            });
        }

        assert!(!app.state.btw.streaming);
        assert_eq!(app.state.btw.turns.len(), 1);
        assert_eq!(app.state.btw.turns[0].answer, "answer");
        assert_eq!(
            app.state.btw.turns[0].thinking.as_deref(),
            Some("reasoning")
        );
        assert!(!app
            .state
            .background_session_events
            .contains_key("original-session"));
    }

    #[test]
    fn btw_workspace_is_not_captured_as_a_per_session_mode() {
        let mut state = AppState::new(PermissionMode::Manual, false);
        state.mode = AppMode::Btw;
        assert_eq!(SessionRuntimeState::capture(&state).mode, AppMode::Normal);

        state.plan_mode = true;
        assert_eq!(SessionRuntimeState::capture(&state).mode, AppMode::Plan);
    }

    #[tokio::test]
    async fn unrelated_btw_events_do_not_corrupt_the_active_answer() {
        let mut app = test_tui_app();
        app.state.btw.begin_question("active");
        app.state.btw.current_session_id = Some("active-session".into());
        app.state.btw.current_agent_id = Some("active-agent".into());

        app.handle_server_event(Frame::Event {
            event: "agent".into(),
            scope: None,
            data: serde_json::to_value(AgentEvent::BtwDelta {
                session_id: "other-session".into(),
                agent_id: "other-agent".into(),
                text: "wrong answer".into(),
            })
            .unwrap(),
        });

        assert!(app.state.btw.current_answer.is_empty());
        assert!(app.state.btw.streaming);
    }

    #[tokio::test]
    async fn stale_btw_agent_events_do_not_corrupt_a_replacement_in_the_same_session() {
        let mut app = test_tui_app();
        app.state.btw.begin_question("replacement");
        app.state.btw.current_session_id = Some("same-session".into());
        app.state.btw.current_agent_id = Some("new-agent".into());

        app.handle_server_event(Frame::Event {
            event: "agent".into(),
            scope: None,
            data: serde_json::to_value(AgentEvent::BtwEnd {
                session_id: "same-session".into(),
                agent_id: "old-agent".into(),
                error: Some("cancelled".into()),
            })
            .unwrap(),
        });

        assert!(app.state.btw.streaming);
        assert_eq!(app.state.btw.current_question, "replacement");
        assert!(app.state.btw.turns.is_empty());
    }

    #[tokio::test]
    async fn ctrl_s_steers_instead_of_queueing_while_turn_runs() {
        let mut app = test_tui_app();
        app.state.session_id = Some("session-steer".into());
        app.state.status = SessionStatus::Thinking;
        app.state.input.set_text("focus on the failing test".into());

        app.handle_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL))
            .await
            .unwrap();

        assert!(app.state.input.is_empty());
        assert!(app.state.prompt_queue.is_empty());
        assert_eq!(app.state.status, SessionStatus::Thinking);
        let user = app
            .state
            .messages
            .iter()
            .find(|message| message.role == MessageRole::User)
            .unwrap();
        assert_eq!(user.content, "focus on the failing test");
        assert_eq!(user.delivery, crate::prompt_queue::DeliveryState::Sending);
        assert_eq!(
            app.jobs
                .pending
                .get(&crate::async_jobs::JobChannel::Prompt)
                .and_then(|job| job.retry_method.as_deref()),
            Some("session.steer")
        );
    }

    #[tokio::test]
    async fn ctrl_s_steers_queued_prompts_before_the_editor_draft() {
        use futures::FutureExt;
        use std::sync::Arc;

        let (client_transport, server_transport) =
            kkagent_rpc::transport::memory::create_memory_pair();
        let (event_tx, event_rx) = tokio::sync::mpsc::channel(16);
        let rpc = kkagent_rpc::RpcClient::new(client_transport, event_tx);
        let client = kkagent_client::KkagentClient::new(rpc, event_rx);
        let (params_tx, mut params_rx) = tokio::sync::mpsc::unbounded_channel();
        let handler: kkagent_rpc::server::RequestHandler =
            Arc::new(move |_id, method, params, _event_tx| {
                let params_tx = params_tx.clone();
                async move {
                    assert_eq!(method, "session.steer");
                    params_tx.send(params.unwrap()).unwrap();
                    Ok(serde_json::json!({"ok": true}))
                }
                .boxed()
            });
        tokio::spawn(async move {
            kkagent_rpc::RpcServer::new(handler)
                .serve(server_transport)
                .await;
        });

        let mut app = TuiApp::new(AppConfig::default(), client);
        app.state.session_id = Some("session-steer-queue".into());
        app.state.status = SessionStatus::ToolExecuting;
        for text in ["queued first", "queued second"] {
            app.state
                .prompt_queue
                .push(crate::prompt_queue::QueuedPrompt::next_turn(
                    "session-steer-queue",
                    text,
                ));
            app.state.messages.push(DisplayMessage {
                role: MessageRole::User,
                content: text.into(),
                thinking: None,
                parts: Vec::new(),
                tool_calls: Vec::new(),
                delivery: crate::prompt_queue::DeliveryState::Queued,
                idempotency_key: None,
                thinking_ms: None,
                thinking_expanded: None,
                group_overrides: Vec::new(),
            });
        }
        app.state.input.set_text("editor draft".into());

        app.handle_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL))
            .await
            .unwrap();

        let params = tokio::time::timeout(std::time::Duration::from_secs(1), params_rx.recv())
            .await
            .expect("steer RPC should arrive")
            .expect("parameter sender should stay alive");
        assert_eq!(
            params["text"],
            "queued first\n\nqueued second\n\neditor draft"
        );
        assert!(app.state.prompt_queue.is_empty());
        assert!(app.state.input.is_empty());
        let user_messages = app
            .state
            .messages
            .iter()
            .filter(|message| message.role == MessageRole::User)
            .collect::<Vec<_>>();
        assert_eq!(user_messages.len(), 3);
        assert!(user_messages.iter().all(|message| {
            message.delivery == crate::prompt_queue::DeliveryState::Sending
                && message.idempotency_key == user_messages[0].idempotency_key
        }));
    }

    #[tokio::test]
    async fn ctrl_s_steers_an_existing_queue_with_an_empty_editor() {
        let mut app = test_tui_app();
        app.state.session_id = Some("session-steer-queue".into());
        app.state.status = SessionStatus::WaitingQuestion;
        app.state
            .prompt_queue
            .push(crate::prompt_queue::QueuedPrompt::next_turn(
                "session-steer-queue",
                "answer without waiting",
            ));
        app.state.messages.push(DisplayMessage {
            role: MessageRole::User,
            content: "answer without waiting".into(),
            thinking: None,
            parts: Vec::new(),
            tool_calls: Vec::new(),
            delivery: crate::prompt_queue::DeliveryState::Queued,
            idempotency_key: None,
            thinking_ms: None,
            thinking_expanded: None,
            group_overrides: Vec::new(),
        });

        app.handle_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL))
            .await
            .unwrap();

        assert!(app.state.prompt_queue.is_empty());
        assert_eq!(app.state.status, SessionStatus::WaitingQuestion);
        assert_eq!(
            app.jobs
                .pending
                .get(&crate::async_jobs::JobChannel::Prompt)
                .and_then(|job| job.retry_method.as_deref()),
            Some("session.steer")
        );
    }

    #[tokio::test]
    async fn stream_deltas_after_steer_stay_on_the_original_assistant_message() {
        let mut app = test_tui_app();
        app.state.session_id = Some("session-steer-stream".into());
        app.state.status = SessionStatus::Thinking;
        for event in [
            AgentEvent::TurnStart {
                session_id: "session-steer-stream".into(),
            },
            AgentEvent::MessageDelta {
                session_id: "session-steer-stream".into(),
                text: "initial".into(),
            },
        ] {
            app.handle_server_event(Frame::Event {
                event: "agent".into(),
                scope: None,
                data: serde_json::to_value(event).unwrap(),
            });
        }
        app.handle_server_event(Frame::Event {
            event: "agent".into(),
            scope: None,
            data: serde_json::to_value(AgentEvent::ToolCall {
                session_id: "session-steer-stream".into(),
                tool_call_id: "tool-1".into(),
                tool_name: "Read".into(),
                input: serde_json::json!({"path": "src/main.rs"}),
            })
            .unwrap(),
        });
        app.state.input.set_text("new direction".into());
        app.handle_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL))
            .await
            .unwrap();

        app.handle_server_event(Frame::Event {
            event: "agent".into(),
            scope: None,
            data: serde_json::to_value(AgentEvent::ToolResult {
                session_id: "session-steer-stream".into(),
                tool_call_id: "tool-1".into(),
                tool_name: "Read".into(),
                output: "file contents".into(),
                is_error: false,
                changes: Vec::new(),
            })
            .unwrap(),
        });
        app.handle_server_event(Frame::Event {
            event: "agent".into(),
            scope: None,
            data: serde_json::to_value(AgentEvent::MessageDelta {
                session_id: "session-steer-stream".into(),
                text: " tail".into(),
            })
            .unwrap(),
        });

        let assistants = app
            .state
            .messages
            .iter()
            .filter(|message| message.role == MessageRole::Assistant)
            .collect::<Vec<_>>();
        assert_eq!(assistants.len(), 1);
        assert_eq!(assistants[0].content, "initial tail");
        assert!(assistants[0].parts.iter().any(|part| matches!(
            part,
            DisplayPart::Tool(tool) if tool.id == "tool-1"
                && tool.output.as_deref() == Some("file contents")
        )));

        app.handle_server_event(Frame::Event {
            event: "agent".into(),
            scope: None,
            data: serde_json::to_value(AgentEvent::TurnStart {
                session_id: "session-steer-stream".into(),
            })
            .unwrap(),
        });
        app.handle_server_event(Frame::Event {
            event: "agent".into(),
            scope: None,
            data: serde_json::to_value(AgentEvent::MessageDelta {
                session_id: "session-steer-stream".into(),
                text: "guided".into(),
            })
            .unwrap(),
        });
        assert_eq!(
            app.state
                .messages
                .iter()
                .filter(|message| message.role == MessageRole::Assistant)
                .count(),
            2
        );
    }

    #[tokio::test]
    async fn shift_enter_inserts_newline_even_while_turn_runs() {
        let mut app = test_tui_app();
        app.state.session_id = Some("session-running".into());
        app.state.status = SessionStatus::Thinking;
        app.state.input.set_text("first line".into());

        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT))
            .await
            .unwrap();

        assert_eq!(app.state.input.text, "first line\n");
        assert!(app.state.messages.is_empty());
        assert!(app.state.prompt_queue.is_empty());
    }

    #[tokio::test]
    async fn enter_still_queues_next_turn_while_busy() {
        let mut app = test_tui_app();
        app.state.session_id = Some("session-queue".into());
        app.state.status = SessionStatus::ToolExecuting;
        app.state.input.set_text("do this afterward".into());

        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            .await
            .unwrap();

        assert_eq!(app.state.prompt_queue.items.len(), 1);
        assert!(!app.state.prompt_queue.items[0].as_steer);
        assert_eq!(app.state.prompt_queue.items[0].text, "do this afterward");
    }

    #[test]
    fn resume_payload_restores_full_plan_document() {
        let data = serde_json::json!({
            "plan_mode": true,
            "plan": {
                "id": "2026-08-11_resume_plan",
                "path": "/sessions/s1/agents/main/plans/2026-08-11_resume_plan.md",
                "content": "# Resume plan\n\n1. Keep every step.\n2. Restore after restart.\n"
            }
        });
        let plan = plan_document_from_resume(&data).expect("plan should be restored");
        assert_eq!(
            plan.path,
            "/sessions/s1/agents/main/plans/2026-08-11_resume_plan.md"
        );
        assert!(plan.content.contains("2. Restore after restart."));
    }

    #[test]
    fn resume_payload_ignores_empty_plan_placeholder() {
        let data = serde_json::json!({
            "plan": {"path": "/plans/empty.md", "content": "  \n"}
        });
        assert!(plan_document_from_resume(&data).is_none());
    }

    #[tokio::test]
    async fn resume_restores_plan_confirmation_and_todo_progress() {
        let mut app = test_tui_app();
        let request: kkagent_protocol::ApprovalRequest =
            serde_json::from_value(serde_json::json!({
                "approval_id": "approval-resumed",
                "session_id": "session-resumed",
                "tool_call_id": "exit-plan",
                "tool_name": "ExitPlanMode",
                "action": "review",
                "tool_input_display": {
                "kind": "plan_review",
                "plan": "# Resume plan\n\nContinue safely.",
                "path": "/plans/resume.md",
                },
                "created_at": "2026-08-11T00:00:00Z",
            }))
            .unwrap();
        app.apply_session_resume_data(
            "session-resumed",
            serde_json::json!({
                "session_id": "session-resumed",
                "messages": [],
                "plan_mode": true,
                "plan": {
                    "path": "/plans/resume.md",
                    "content": "# Resume plan\n\nContinue safely."
                },
                "pending_approval": request,
                "pending_approval_resumed": true,
                "todos": [
                    {"id": "1", "content": "Done", "status": "completed"},
                    {"id": "2", "content": "Continue", "status": "in_progress"}
                ]
            }),
        )
        .await
        .unwrap();

        assert!(app.state.plan_focus_active());
        assert_eq!(app.state.status, SessionStatus::WaitingApproval);
        assert!(app
            .state
            .approval_pending
            .as_ref()
            .is_some_and(|approval| approval.resumed_plan_review));
        assert_eq!(app.state.todos.len(), 2);
        assert_eq!(app.state.todos[1].status, "in_progress");
    }

    #[tokio::test]
    async fn resume_with_empty_todos_resets_expanded_panel_state() {
        let mut app = test_tui_app();
        app.state.todos_expanded = true;

        app.apply_session_resume_data(
            "session-empty-todos",
            serde_json::json!({
                "session_id": "session-empty-todos",
                "messages": [],
                "todos": []
            }),
        )
        .await
        .unwrap();

        assert!(app.state.todos.is_empty());
        assert!(!app.state.todos_expanded);
    }

    #[tokio::test]
    async fn question_reply_does_not_block_event_delivery() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let (client_transport, server_transport) =
            kkagent_rpc::transport::memory::create_memory_pair();
        let (event_tx, event_rx) = tokio::sync::mpsc::channel(1);
        let rpc = kkagent_rpc::RpcClient::new(client_transport, event_tx);
        let client = kkagent_client::KkagentClient::new(rpc, event_rx);
        let server = tokio::spawn(async move {
            let (read, mut write) = tokio::io::split(server_transport);
            let mut line = String::new();
            BufReader::new(read).read_line(&mut line).await.unwrap();
            let Frame::Call { id, method, params } = serde_json::from_str(&line).unwrap() else {
                panic!("expected question reply");
            };
            assert_eq!(method, "question.respond");
            assert_eq!(params.unwrap()["free_text"], "继续执行");
            for _ in 0..2 {
                write
                    .write_all(&kkagent_rpc::codec::NdjsonCodec::encode(&Frame::Event {
                        event: "agent".into(),
                        scope: None,
                        data: serde_json::to_value(AgentEvent::MessageDelta {
                            session_id: "background".into(),
                            text: "background progress".into(),
                        })
                        .unwrap(),
                    }))
                    .await
                    .unwrap();
            }
            write
                .write_all(&kkagent_rpc::codec::NdjsonCodec::encode(&Frame::Result {
                    id,
                    data: serde_json::json!({"ok": true}),
                }))
                .await
                .unwrap();
            std::future::pending::<()>().await;
        });
        let mut app = TuiApp::new(AppConfig::default(), client);
        app.state.session_id = Some("question-session".into());
        app.state.status = SessionStatus::WaitingQuestion;
        app.state.question_pending = Some(PendingQuestion {
            question_id: "q-1".into(),
            text: "How should we continue?".into(),
            options: Vec::new(),
            allow_free_text: true,
            allow_multiple: false,
            selected: 0,
            toggled: Vec::new(),
            free_text: "继续执行".into(),
            submitting: false,
        });
        let result = tokio::time::timeout(
            std::time::Duration::from_millis(250),
            app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        )
        .await;
        if result.is_err() {
            server.abort();
        }
        result
            .expect("Enter must not wait for an RPC result behind queued events")
            .unwrap();
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            .await
            .unwrap();
        assert_eq!(
            app.jobs
                .current_generation(crate::async_jobs::JobChannel::QuestionReply),
            1
        );
        assert!(app.state.question_pending.as_ref().unwrap().submitting);
        app.handle_key(KeyEvent::new(KeyCode::F(5), KeyModifiers::NONE))
            .await
            .unwrap();
        assert!(app.force_full_redraw);
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            loop {
                while let Ok(event) = app.client.event_rx.try_recv() {
                    app.handle_server_event(event);
                }
                app.drain_job_results().await;
                if app.state.question_pending.is_none() {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(app.state.status, SessionStatus::Thinking);
        server.abort();
    }

    #[tokio::test]
    async fn question_panel_does_not_swallow_ctrl_c() {
        let mut app = test_tui_app();
        app.state.session_id = Some("question-session".into());
        app.state.status = SessionStatus::WaitingQuestion;
        app.state.question_pending = Some(PendingQuestion {
            question_id: "q-1".into(),
            text: "How should we continue?".into(),
            options: Vec::new(),
            allow_free_text: true,
            allow_multiple: false,
            selected: 0,
            toggled: Vec::new(),
            free_text: "keep my answer".into(),
            submitting: false,
        });
        app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL))
            .await
            .unwrap();
        assert!(app.state.quit_confirm);
        assert_eq!(
            app.state.question_pending.as_ref().unwrap().free_text,
            "keep my answer"
        );
        app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL))
            .await
            .unwrap();
        assert!(app.state.quit_dialog.is_some());
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
            .await
            .unwrap();
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            .await
            .unwrap();
        assert!(app.state.question_pending.as_ref().unwrap().submitting);
        for _ in 0..2 {
            app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL))
                .await
                .unwrap();
        }
        assert!(app.state.quit_dialog.is_some());
        assert_eq!(
            app.state.question_pending.as_ref().unwrap().free_text,
            "keep my answer"
        );
    }

    fn question_reply_app() -> TuiApp {
        let mut app = test_tui_app();
        app.state.session_id = Some("question-session".into());
        app.state.status = SessionStatus::WaitingQuestion;
        app.state.question_pending = Some(PendingQuestion {
            question_id: "q-1".into(),
            text: "How should we continue?".into(),
            options: vec![("yes".into(), "Yes".into())],
            allow_free_text: true,
            allow_multiple: true,
            selected: 1,
            toggled: vec![true],
            free_text: "keep my answer".into(),
            submitting: false,
        });
        app
    }

    fn question_reply_response() -> kkagent_protocol::QuestionResponse {
        kkagent_protocol::QuestionResponse {
            question_id: "q-1".into(),
            selected_option_ids: vec!["yes".into()],
            free_text: Some("keep my answer".into()),
            cancelled: false,
        }
    }

    #[tokio::test]
    async fn question_reply_failure_keeps_draft_and_allows_retry() {
        let mut app = question_reply_app();
        app.respond_question(false);
        app.apply_question_reply(
            "question-session",
            question_reply_response(),
            Err("offline".into()),
        );
        let question = app.state.question_pending.as_ref().unwrap();
        assert!(!question.submitting);
        assert_eq!(question.free_text, "keep my answer");
        assert_eq!(question.toggled, [true]);
        assert_eq!(question.selected, 1);
        app.handle_question_key(KeyEvent::new(KeyCode::Char('!'), KeyModifiers::NONE))
            .unwrap();
        app.handle_question_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            .unwrap();
        assert_eq!(
            app.state.question_pending.as_ref().unwrap().free_text,
            "keep my answer!"
        );
        assert!(app.state.question_pending.as_ref().unwrap().submitting);
        assert_eq!(
            app.jobs
                .current_generation(crate::async_jobs::JobChannel::QuestionReply),
            2
        );
    }

    #[tokio::test]
    async fn question_reply_retry_uses_the_new_single_selection() {
        let mut app = question_reply_app();
        let question = app.state.question_pending.as_mut().unwrap();
        question.options.push(("no".into(), "No".into()));
        question.toggled = vec![true, false];
        question.allow_multiple = false;
        question.selected = 0;
        app.respond_question(false);
        app.apply_question_reply(
            "question-session",
            question_reply_response(),
            Err("offline".into()),
        );
        app.handle_question_key(KeyEvent::new(KeyCode::Char('0'), KeyModifiers::NONE))
            .unwrap();
        app.handle_question_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE))
            .unwrap();
        app.handle_question_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            .unwrap();
        assert_eq!(
            app.state.question_pending.as_ref().unwrap().toggled,
            [false, true]
        );
    }

    #[tokio::test]
    async fn question_escape_cancels_then_interrupts_without_waiting() {
        use tokio::io::{AsyncBufReadExt, BufReader};

        let (client_transport, server_transport) =
            kkagent_rpc::transport::memory::create_memory_pair();
        let (event_tx, event_rx) = tokio::sync::mpsc::channel(1);
        let mut app = question_reply_app();
        app.client = kkagent_client::KkagentClient::new(
            kkagent_rpc::RpcClient::new(client_transport, event_tx),
            event_rx,
        );
        let mut reader = BufReader::new(server_transport);
        for method in ["question.respond", "session.interrupt"] {
            tokio::time::timeout(
                std::time::Duration::from_millis(250),
                app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            )
            .await
            .expect("Esc must not wait for RPC")
            .unwrap();
            let mut line = String::new();
            tokio::time::timeout(
                std::time::Duration::from_secs(1),
                reader.read_line(&mut line),
            )
            .await
            .unwrap()
            .unwrap();
            let Frame::Call {
                method: actual,
                params,
                ..
            } = serde_json::from_str(&line).unwrap()
            else {
                panic!("expected RPC call");
            };
            assert_eq!(actual, method);
            let params = params.unwrap();
            assert_eq!(params["session_id"], "question-session");
            if method == "question.respond" {
                assert_eq!(params["cancelled"], true);
            } else {
                assert_eq!(params["source"], "tui-esc");
            }
        }
        assert_eq!(app.state.status, SessionStatus::Cancelling);
    }

    #[tokio::test]
    async fn question_reply_ignores_new_questions_and_finished_turns() {
        for result in [Ok(()), Err("offline".into())] {
            let mut app = question_reply_app();
            app.state.question_pending.as_mut().unwrap().question_id = "q-2".into();
            app.apply_question_reply(
                "question-session",
                question_reply_response(),
                result.clone(),
            );
            assert_eq!(
                app.state.question_pending.as_ref().unwrap().question_id,
                "q-2"
            );
            assert_eq!(app.state.status, SessionStatus::WaitingQuestion);
            app.handle_server_event(Frame::Event {
                event: "agent".into(),
                scope: None,
                data: serde_json::to_value(AgentEvent::TurnEnd {
                    session_id: "question-session".into(),
                })
                .unwrap(),
            });
            app.apply_question_reply("question-session", question_reply_response(), result);
            assert!(app.state.question_pending.is_none());
            assert_eq!(app.state.status, SessionStatus::Idle);
        }
    }

    #[tokio::test]
    async fn question_reply_does_not_regress_newer_status() {
        for status in [
            SessionStatus::ToolExecuting,
            SessionStatus::WaitingApproval,
            SessionStatus::Cancelling,
        ] {
            let mut app = question_reply_app();
            app.state.status = status;
            app.apply_question_reply("question-session", question_reply_response(), Ok(()));
            assert!(app.state.question_pending.is_none());
            assert_eq!(app.state.status, status);
        }
    }

    #[tokio::test]
    async fn question_reply_updates_only_its_parked_session() {
        for result in [Ok(()), Err("offline".into())] {
            let mut app = question_reply_app();
            app.respond_question(false);
            let question = app.state.question_pending.take().unwrap();
            app.state
                .parked_questions
                .insert("question-session".into(), question);
            app.state.session_runtime_states.insert(
                "question-session".into(),
                SessionRuntimeState::capture(&app.state),
            );
            app.state.session_id = Some("other-session".into());
            app.state.status = SessionStatus::Idle;
            app.apply_question_reply(
                "question-session",
                question_reply_response(),
                result.clone(),
            );
            assert_eq!(app.state.status, SessionStatus::Idle);
            assert!(app.state.question_pending.is_none());
            if result.is_ok() {
                assert!(!app.state.parked_questions.contains_key("question-session"));
                assert_eq!(
                    app.state.session_runtime_states["question-session"].status,
                    SessionStatus::Thinking
                );
            } else {
                let question = &app.state.parked_questions["question-session"];
                assert!(!question.submitting);
                assert_eq!(question.free_text, "keep my answer");
                assert_eq!(
                    app.state.session_runtime_states["question-session"].status,
                    SessionStatus::WaitingQuestion
                );
            }
        }
    }

    #[tokio::test]
    async fn question_resume_keeps_in_flight_answer_and_selection() {
        let mut app = question_reply_app();
        app.respond_question(false);
        app.apply_session_resume_data(
            "question-session",
            serde_json::json!({
                "session_id": "question-session", "messages": [], "turn_active": true,
                "pending_question": {
                    "question_id": "q-1", "text": "How should we continue?",
                    "options": [{"id": "yes", "label": "Yes"}],
                    "allow_free_text": true, "allow_multiple": true
                }
            }),
        )
        .await
        .unwrap();
        let question = app.state.question_pending.as_ref().unwrap();
        assert!(question.submitting);
        assert_eq!(question.free_text, "keep my answer");
        assert_eq!(question.toggled, [true]);
        assert_eq!(question.selected, 1);
    }

    #[tokio::test]
    async fn resume_restores_ask_user_question_panel() {
        let mut app = test_tui_app();
        app.apply_session_resume_data(
            "session-question",
            serde_json::json!({
                "session_id": "session-question",
                "messages": [],
                "turn_active": true,
                "status": "thinking",
                "pending_question": {
                    "question_id": "q-1",
                    "text": "Pick a path",
                    "options": [
                        {"id": "a", "label": "Alpha"},
                        {"id": "b", "label": "Beta"}
                    ],
                    "allow_free_text": false,
                    "allow_multiple": false
                }
            }),
        )
        .await
        .unwrap();

        assert_eq!(app.state.status, SessionStatus::WaitingQuestion);
        let question = app.state.question_pending.expect("question panel");
        assert_eq!(question.question_id, "q-1");
        assert_eq!(question.text, "Pick a path");
        assert_eq!(question.options.len(), 2);
        assert_eq!(question.options[0].1, "Alpha");
    }

    #[tokio::test]
    async fn resume_restores_live_stream_and_btw_panel() {
        let mut app = test_tui_app();
        app.apply_session_resume_data(
            "session-live",
            serde_json::json!({
                "session_id": "session-live",
                "messages": [],
                "turn_active": true,
                "status": "tool_executing",
                "live_ui": {
                    "thinking_text": "",
                    "assistant_text": "partial answer",
                    "llm_retry": {
                        "retry_number": 2,
                        "reason": "HTTP 429",
                        "remaining_seconds": 3
                    }
                },
                "pending_btw": {
                    "agent_id": "btw-1",
                    "question": "side q",
                    "answer": "side a",
                    "thinking": "",
                    "streaming": true,
                    "turns": [{"question": "old", "answer": "done"}],
                    "retry_status": null
                }
            }),
        )
        .await
        .unwrap();

        assert_eq!(app.state.status, SessionStatus::ToolExecuting);
        assert!(app
            .state
            .messages
            .iter()
            .any(|m| { m.role == MessageRole::Assistant && m.content == "partial answer" }));
        assert!(app.state.active_assistant_message.is_some());
        assert_eq!(app.state.mode, AppMode::Btw);
        assert!(app.state.btw.streaming);
        assert_eq!(app.state.btw.current_question, "side q");
        assert_eq!(app.state.btw.current_answer, "side a");
        assert_eq!(app.state.btw.turns.len(), 1);
    }

    #[tokio::test]
    async fn resume_restores_prompt_queue_and_subagent_summary() {
        let mut app = test_tui_app();
        app.apply_session_resume_data(
            "session-queue",
            serde_json::json!({
                "session_id": "session-queue",
                "messages": [],
                "turn_active": true,
                "status": "thinking",
                "prompt_queue": {
                    "selected": 0,
                    "items": [{
                        "id": "q1",
                        "text": "follow up later",
                        "images": [],
                        "as_steer": false
                    }]
                },
                "pending_subagents": [{
                    "subagent_id": "sa-1",
                    "subagent_name": "explore",
                    "parent_tool_call_id": "tool-1",
                    "description": "scan files",
                    "status": "running",
                    "detail": null,
                    "recent_child_events": ["tool Read {\"path\":\"a.rs\"}"]
                }]
            }),
        )
        .await
        .unwrap();

        assert_eq!(app.state.prompt_queue.items.len(), 1);
        assert_eq!(app.state.prompt_queue.items[0].text, "follow up later");
        assert!(app.state.messages.iter().any(|m| {
            m.role == MessageRole::User
                && m.delivery == crate::prompt_queue::DeliveryState::Queued
                && m.content == "follow up later"
        }));
        assert_eq!(app.state.subagents.entries.len(), 1);
        assert_eq!(app.state.subagents.entries[0].id, "sa-1");
        assert_eq!(app.state.subagents.entries[0].name, "explore");
        assert_eq!(
            app.state.subagents.entries[0].status,
            kkagent_protocol::subagent::SubagentStatus::Running
        );
        assert!(app.state.subagents.entries[0]
            .events
            .iter()
            .any(|line| line.contains("Read")));
        assert!(!app
            .state
            .messages
            .iter()
            .any(|m| m.role == MessageRole::System && m.content.contains("sa-1")));
    }

    /// A queue that was paused (Esc) when the client detached has to stay
    /// paused after the restore: otherwise the next idle event flushes it and
    /// starts exactly the turn the user interrupted.
    #[tokio::test]
    async fn resume_restores_a_held_prompt_queue_as_still_held() {
        let mut app = test_tui_app();
        app.apply_session_resume_data(
            "session-held",
            serde_json::json!({
                "session_id": "session-held",
                "messages": [],
                "turn_active": false,
                "status": "idle",
                "prompt_queue": {
                    "selected": 0,
                    "held": true,
                    "items": [{
                        "id": "q1",
                        "text": "queued before Esc",
                        "images": [],
                        "as_steer": false
                    }]
                }
            }),
        )
        .await
        .unwrap();

        assert_eq!(app.state.prompt_queue.items.len(), 1);
        assert!(
            app.state.prompt_queue.held,
            "the restored queue must stay paused"
        );
        // Flushing on idle would send it — that is the bug being guarded.
        app.retry_queued_prompts_if_idle();
        app.flush_prompt_queue_if_idle();
        assert_eq!(
            app.state.prompt_queue.items.len(),
            1,
            "a held queue must not flush on idle"
        );

        // Without the flag the queue is live, as before.
        let mut app = test_tui_app();
        app.apply_session_resume_data(
            "session-live",
            serde_json::json!({
                "session_id": "session-live",
                "messages": [],
                "turn_active": false,
                "status": "idle",
                "prompt_queue": {
                    "selected": 0,
                    "items": [{
                        "id": "q2",
                        "text": "queued normally",
                        "images": [],
                        "as_steer": false
                    }]
                }
            }),
        )
        .await
        .unwrap();
        assert!(!app.state.prompt_queue.held);
    }

    /// A resume payload without `last_step_usage` must not show a context size.
    /// The old fallback took the session-running totals, which grow past the
    /// window, so a long session displayed "699k / 500k".
    #[tokio::test]
    async fn resume_without_last_step_usage_shows_no_context_size() {
        let mut app = test_tui_app();
        app.state.context_window = Some(500_000);
        app.apply_session_resume_data(
            "session-no-step",
            serde_json::json!({
                "session_id": "session-no-step",
                "messages": [],
                "turn_active": false,
                "status": "idle",
                // Session totals, far beyond the window — not a context size.
                "usage": {
                    "input_tokens": 699_000,
                    "output_tokens": 12_000,
                    "cache_creation_tokens": 0,
                    "cache_read_tokens": 0,
                    "steps": 40,
                    "turns": 12
                }
            }),
        )
        .await
        .unwrap();

        assert_eq!(
            app.state.approx_tokens, 0,
            "cumulative totals are not a context size"
        );
        assert!(app.state.last_step_usage.is_none());
        // The session totals themselves are still shown.
        assert_eq!(app.state.usage_session.input_tokens, 699_000);

        // A real measurement is adopted as-is.
        let mut app = test_tui_app();
        app.apply_session_resume_data(
            "session-with-step",
            serde_json::json!({
                "session_id": "session-with-step",
                "messages": [],
                "last_step_usage": {
                    "input_tokens": 120_000,
                    "output_tokens": 3_000,
                    "cache_creation_tokens": 0,
                    "cache_read_tokens": 0
                }
            }),
        )
        .await
        .unwrap();
        assert_eq!(app.state.approx_tokens, 123_000);

        // A zeroed snapshot means "never reported", not "empty context".
        let mut app = test_tui_app();
        app.apply_session_resume_data(
            "session-zero-step",
            serde_json::json!({
                "session_id": "session-zero-step",
                "messages": [],
                "last_step_usage": {"input_tokens": 0, "output_tokens": 0}
            }),
        )
        .await
        .unwrap();
        assert_eq!(app.state.approx_tokens, 0);
        assert!(app.state.last_step_usage.is_none());
    }

    /// `/usage` keeps its per-model rows across a resume: the server persists
    /// them with the session, so the client no longer re-derives (or guesses)
    /// anything. A missing array means an older server — leave the map alone.
    #[tokio::test]
    async fn resume_restores_the_by_model_breakdown() {
        let mut app = test_tui_app();
        app.apply_session_resume_data(
            "session-by-model",
            serde_json::json!({
                "session_id": "session-by-model",
                "messages": [],
                "usage": {
                    "input_tokens": 1_300,
                    "output_tokens": 370,
                    "cache_creation_tokens": 0,
                    "cache_read_tokens": 0,
                    "steps": 8,
                    "turns": 3,
                    "input_includes_cache": true
                },
                "by_model": [{
                    "model": "oai/glm-5.3",
                    "location": "main",
                    "calls": 7,
                    "input_tokens": 1_200,
                    "output_tokens": 340,
                    "cache_creation_input_tokens": 0,
                    "cache_read_input_tokens": 0,
                    "input_includes_cache": true
                }, {
                    "model": "oai/glm-5.3",
                    "location": "subagent",
                    "calls": 1,
                    "input_tokens": 100,
                    "output_tokens": 30,
                    "cache_creation_input_tokens": 0,
                    "cache_read_input_tokens": 0
                }]
            }),
        )
        .await
        .unwrap();

        assert_eq!(app.state.usage_by_model.len(), 2);
        let main = app
            .state
            .usage_by_model
            .get(&("oai/glm-5.3".to_string(), "main".to_string()))
            .expect("main row");
        assert_eq!(main.calls, 7);
        assert_eq!(main.input_tokens, 1_200);
        assert!(
            app.state
                .usage_by_model
                .contains_key(&("oai/glm-5.3".to_string(), "subagent".to_string())),
            "delegated runs keep their own row"
        );

        // An older server sends no `by_model` at all: nothing is cleared or
        // invented, the totals above still drive `/usage`.
        let mut app = test_tui_app();
        app.apply_session_resume_data(
            "session-old-server",
            serde_json::json!({
                "session_id": "session-old-server",
                "messages": [],
                "usage": {
                    "input_tokens": 10,
                    "output_tokens": 20,
                    "cache_creation_tokens": 0,
                    "cache_read_tokens": 0,
                    "steps": 1,
                    "turns": 1
                }
            }),
        )
        .await
        .unwrap();
        assert!(app.state.usage_by_model.is_empty());
        assert_eq!(app.state.usage_session.input_tokens, 10);
    }

    fn pending_plan_revision() -> (PendingApproval, ApprovalChoice) {
        let choice = ApprovalChoice {
            label: "修改意见".into(),
            decision: kkagent_protocol::ApprovalDecision::Rejected,
            selected_label: "修改意见".into(),
            requires_feedback: true,
            scope: None,
        };
        (
            PendingApproval {
                approval_id: "approval-1".into(),
                tool_call_id: "call-1".into(),
                tool_name: "ExitPlanMode".into(),
                action: "review".into(),
                detail: String::new(),
                selected: 0,
                choices: vec![choice.clone()],
                is_plan_review: true,
                hidden: false,
                resumed_plan_review: false,
                feedback_mode: true,
                feedback: String::new(),
            },
            choice,
        )
    }

    fn pending_bash_approval(id: &str) -> PendingApproval {
        PendingApproval {
            approval_id: id.into(),
            tool_call_id: format!("call-{id}"),
            tool_name: "Bash".into(),
            action: "run command".into(),
            detail: "cargo check".into(),
            selected: 0,
            choices: vec![ApprovalChoice {
                label: "allow".into(),
                decision: kkagent_protocol::ApprovalDecision::Approved,
                selected_label: "allow".into(),
                requires_feedback: false,
                scope: Some(kkagent_protocol::ApprovalScope::Once),
            }],
            is_plan_review: false,
            hidden: false,
            resumed_plan_review: false,
            feedback_mode: false,
            feedback: String::new(),
        }
    }

    #[tokio::test]
    async fn esc_closes_agents_tasks_and_ps_surfaces_without_interrupting_main_loop() {
        use futures::FutureExt;

        let (client_transport, server_transport) =
            kkagent_rpc::transport::memory::create_memory_pair();
        let (event_tx, event_rx) = tokio::sync::mpsc::channel(16);
        let rpc = kkagent_rpc::RpcClient::new(client_transport, event_tx);
        let client = kkagent_client::KkagentClient::new(rpc, event_rx);
        let (interrupt_tx, mut interrupt_rx) = tokio::sync::mpsc::unbounded_channel();
        let handler: kkagent_rpc::server::RequestHandler =
            Arc::new(move |_id, method, params, _event_tx| {
                let interrupt_tx = interrupt_tx.clone();
                async move {
                    match method.as_str() {
                        "session.interrupt" => {
                            interrupt_tx.send(params.unwrap_or_default()).unwrap();
                            Ok(serde_json::json!({"ok": true}))
                        }
                        "usage.history" => Ok(serde_json::json!({"days": 30, "available": false})),
                        other => panic!("unexpected RPC method: {other}"),
                    }
                }
                .boxed()
            });
        tokio::spawn(async move {
            kkagent_rpc::RpcServer::new(handler)
                .serve(server_transport)
                .await;
        });

        let mut app = TuiApp::new(AppConfig::default(), client);
        app.state.session_id = Some("main-session".into());
        app.state.status = SessionStatus::Thinking;
        let esc = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);

        app.state.subagents_panel = Some(crate::subagents::SubagentsPanelState {
            selected: 0,
            detail: false,
        });
        app.handle_key(esc).await.unwrap();
        assert!(app.state.subagents_panel.is_none());
        assert!(interrupt_rx.try_recv().is_err());

        app.state.active_subagent_view = Some("child-agent".into());
        app.handle_key(esc).await.unwrap();
        assert!(app.state.active_subagent_view.is_none());
        assert!(interrupt_rx.try_recv().is_err());

        // `/tasks` and `/ps` are aliases backed by the same panel state.
        app.state.tasks_panel = Some(TasksPanelState {
            tasks: Vec::new(),
            selected: 0,
            detail: None,
        });
        app.handle_key(esc).await.unwrap();
        assert!(app.state.tasks_panel.is_none());
        assert!(interrupt_rx.try_recv().is_err());
        assert_eq!(app.state.status, SessionStatus::Thinking);
    }

    #[tokio::test]
    async fn task_detail_enter_opens_when_detail_was_missing() {
        // Regression: apply_task_detail_data used to require an already-open
        // detail (meant for background refresh), so Enter on the list never
        // opened anything.
        let mut app = test_tui_app();
        app.state.tasks_panel = Some(TasksPanelState {
            tasks: vec![TaskInfo {
                task_id: "job-1".into(),
                description: "demo".into(),
                command: "echo hi".into(),
                elapsed_secs: 1,
                fetched_at: std::time::Instant::now(),
                status: "running".into(),
                running: true,
            }],
            selected: 0,
            detail: None,
        });
        let data = serde_json::json!({
            "task_id": "job-1",
            "status": "running",
            "running": true,
            "exit_code": null,
            "description": "demo",
            "command": "echo hi",
            "elapsed_secs": 1,
            "output": "hi\n",
            "log_path": "/tmp/job-1.log",
        });

        app.apply_task_detail_data("job-1", data.clone(), false);
        assert!(
            app.state
                .tasks_panel
                .as_ref()
                .and_then(|p| p.detail.as_ref())
                .is_none(),
            "background refresh must not reopen a closed detail"
        );

        app.apply_task_detail_data("job-1", data, true);
        let detail = app
            .state
            .tasks_panel
            .as_ref()
            .and_then(|p| p.detail.as_ref())
            .expect("Enter/user fetch must open detail");
        assert_eq!(detail.task_id, "job-1");
        assert_eq!(detail.output, "hi\n");
        assert_eq!(detail.log_path, "/tmp/job-1.log");
    }

    #[tokio::test]
    async fn esc_from_task_detail_returns_to_list_not_main_ui() {
        let mut app = test_tui_app();
        app.state.tasks_panel = Some(TasksPanelState {
            tasks: vec![TaskInfo {
                task_id: "job-1".into(),
                description: "demo".into(),
                command: "echo hi".into(),
                elapsed_secs: 1,
                fetched_at: std::time::Instant::now(),
                status: "running".into(),
                running: true,
            }],
            selected: 0,
            detail: Some(TaskDetailState {
                task_id: "job-1".into(),
                status: "running".into(),
                running: true,
                exit_code: None,
                description: "demo".into(),
                command: "echo hi".into(),
                elapsed_secs: 1,
                fetched_at: std::time::Instant::now(),
                output: "hi\n".into(),
                log_path: String::new(),
                scroll: 0,
                follow_bottom: true,
            }),
        });

        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
            .await
            .unwrap();

        let panel = app
            .state
            .tasks_panel
            .as_ref()
            .expect("Esc from detail must keep the tasks panel open");
        assert!(panel.detail.is_none(), "Esc should clear detail only");

        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
            .await
            .unwrap();
        assert!(
            app.state.tasks_panel.is_none(),
            "second Esc closes the panel"
        );
    }

    #[test]
    fn task_detail_nudge_scroll_leaves_follow_bottom() {
        let mut detail = TaskDetailState {
            task_id: "job-1".into(),
            status: "running".into(),
            running: true,
            exit_code: None,
            description: String::new(),
            command: String::new(),
            elapsed_secs: 0,
            fetched_at: std::time::Instant::now(),
            output: String::new(),
            log_path: String::new(),
            scroll: 0,
            follow_bottom: true,
        };
        // Was stuck: follow_bottom + scroll sentinel meant ↑ only did MAX-1.
        detail.nudge_scroll(-1, 50);
        assert!(!detail.follow_bottom);
        assert_eq!(detail.scroll, 49);
        detail.nudge_scroll(-10, 50);
        assert_eq!(detail.scroll, 39);
        detail.nudge_scroll(100, 50);
        assert!(detail.follow_bottom);
        assert_eq!(detail.scroll, 50);
    }

    #[tokio::test]
    async fn ordinary_approval_escape_cancels_the_turn() {
        use futures::FutureExt;

        let (client_transport, server_transport) =
            kkagent_rpc::transport::memory::create_memory_pair();
        let (event_tx, event_rx) = tokio::sync::mpsc::channel(16);
        let rpc = kkagent_rpc::RpcClient::new(client_transport, event_tx);
        let client = kkagent_client::KkagentClient::new(rpc, event_rx);
        let (request_tx, mut request_rx) = tokio::sync::mpsc::unbounded_channel();
        let handler: kkagent_rpc::server::RequestHandler =
            Arc::new(move |_id, method, params, _event_tx| {
                let request_tx = request_tx.clone();
                async move {
                    request_tx.send((method, params)).unwrap();
                    Ok(serde_json::json!({"ok": true}))
                }
                .boxed()
            });
        tokio::spawn(async move {
            kkagent_rpc::RpcServer::new(handler)
                .serve(server_transport)
                .await;
        });

        let mut app = TuiApp::new(AppConfig::default(), client);
        app.state.session_id = Some("session-1".into());
        app.state.status = SessionStatus::WaitingApproval;
        app.state.approval_pending = Some(pending_bash_approval("approval-1"));

        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
            .await
            .unwrap();

        let (method, params) = request_rx.recv().await.expect("approval RPC sent");
        assert_eq!(method, "approval.respond");
        let params = params.expect("approval params");
        assert_eq!(params["session_id"], serde_json::json!("session-1"));
        assert_eq!(params["approval_id"], serde_json::json!("approval-1"));
        // Esc stops the turn (`cancelled`); a plain `rejected` only failed the
        // one tool call and let the model's next LLM request start at once.
        assert_eq!(params["decision"], serde_json::json!("cancelled"));
        assert!(app.state.prompt_queue.held, "queued prompts must be parked");
        assert!(app.state.approval_pending.is_none());
        assert_eq!(app.state.status, SessionStatus::Thinking);
    }

    #[tokio::test]
    async fn terminal_turn_event_clears_pending_interaction_ui() {
        let mut app = test_tui_app();
        app.state.session_id = Some("session-1".into());
        app.state.status = SessionStatus::WaitingApproval;
        app.state.approval_pending = Some(pending_bash_approval("approval-1"));
        app.state
            .approval_queue
            .push_back(pending_bash_approval("approval-2"));
        app.state.question_pending = Some(PendingQuestion {
            question_id: "question-1".into(),
            text: "continue?".into(),
            options: vec![("yes".into(), "Yes".into())],
            allow_free_text: false,
            allow_multiple: false,
            selected: 0,
            toggled: vec![false],
            free_text: String::new(),
            submitting: false,
        });
        app.state.btw_hid_approval = true;

        app.handle_server_event(Frame::Event {
            event: "agent".into(),
            scope: None,
            data: serde_json::to_value(AgentEvent::TurnEnd {
                session_id: "session-1".into(),
            })
            .unwrap(),
        });

        assert!(app.state.approval_pending.is_none());
        assert!(app.state.approval_queue.is_empty());
        assert!(app.state.question_pending.is_none());
        assert!(!app.state.btw_hid_approval);
        assert_eq!(app.state.status, SessionStatus::Idle);

        app.state
            .parked_approvals
            .insert("session-2".into(), pending_bash_approval("approval-3"));
        app.state.parked_questions.insert(
            "session-2".into(),
            PendingQuestion {
                question_id: "question-2".into(),
                text: "continue?".into(),
                options: Vec::new(),
                allow_free_text: true,
                allow_multiple: false,
                selected: 0,
                toggled: Vec::new(),
                free_text: String::new(),
                submitting: false,
            },
        );
        app.handle_server_event(Frame::Event {
            event: "agent".into(),
            scope: None,
            data: serde_json::to_value(AgentEvent::TurnEnd {
                session_id: "session-2".into(),
            })
            .unwrap(),
        });
        assert!(!app.state.parked_approvals.contains_key("session-2"));
        assert!(!app.state.parked_questions.contains_key("session-2"));
    }

    fn agent_event_frame(event: AgentEvent) -> Frame {
        Frame::Event {
            event: "agent".into(),
            scope: None,
            data: serde_json::to_value(event).unwrap(),
        }
    }

    fn queue_prompt(app: &mut TuiApp, session_id: &str, text: &str) {
        app.state
            .prompt_queue
            .push(crate::prompt_queue::QueuedPrompt::next_turn(
                session_id, text,
            ));
        app.state.messages.push(DisplayMessage {
            role: MessageRole::User,
            content: text.into(),
            thinking: None,
            parts: Vec::new(),
            tool_calls: Vec::new(),
            delivery: crate::prompt_queue::DeliveryState::Queued,
            idempotency_key: None,
            thinking_ms: None,
            thinking_expanded: None,
            group_overrides: Vec::new(),
        });
    }

    fn prompt_job_pending(app: &TuiApp) -> bool {
        app.jobs
            .pending
            .contains_key(&crate::async_jobs::JobChannel::Prompt)
    }

    /// Regression: the interrupted turn publishes `Error` -> `Idle` ->
    /// `TurnEnd`, and every one of those used to flush the prompt queue — so
    /// each Esc immediately started the next queued LLM request.
    #[tokio::test]
    async fn interrupted_turn_parks_the_prompt_queue_until_the_user_resumes() {
        let mut app = test_tui_app();
        let sid = "session-hold";
        app.state.session_id = Some(sid.into());
        app.state.status = SessionStatus::ToolExecuting;
        queue_prompt(&mut app, sid, "queued before Esc");

        for event in [
            AgentEvent::Error {
                session_id: sid.into(),
                message: "Interrupted".into(),
            },
            AgentEvent::StatusUpdate {
                session_id: sid.into(),
                status: SessionStatus::Idle,
            },
            AgentEvent::TurnEnd {
                session_id: sid.into(),
            },
        ] {
            app.handle_server_event(agent_event_frame(event));
        }

        assert_eq!(app.state.status, SessionStatus::Idle);
        assert!(app.state.prompt_queue.held);
        assert_eq!(app.state.prompt_queue.items.len(), 1, "queue was flushed");
        assert!(!prompt_job_pending(&app), "no prompt may be sent after Esc");
        // The periodic safety-net retry must respect the hold too.
        app.retry_queued_prompts_if_idle();
        assert_eq!(app.state.prompt_queue.items.len(), 1);
        assert!(!prompt_job_pending(&app));
        assert!(
            app.state
                .messages
                .iter()
                .any(|m| m.role == MessageRole::System && m.content.contains("paused")),
            "the user must be told why the queue is not sending"
        );

        // Enter on an empty composer resumes it.
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            .await
            .unwrap();
        assert!(!app.state.prompt_queue.held);
        assert!(app.state.prompt_queue.is_empty());
        assert!(prompt_job_pending(&app), "resumed queue sends its prompt");
        assert_eq!(app.state.status, SessionStatus::Thinking);
    }

    #[tokio::test]
    async fn typing_a_new_prompt_releases_a_paused_queue() {
        let mut app = test_tui_app();
        let sid = "session-release";
        app.state.session_id = Some(sid.into());
        app.state.status = SessionStatus::Idle;
        queue_prompt(&mut app, sid, "old queued");
        app.state.prompt_queue.hold();

        // A slash command is not a prompt: the queue stays parked.
        app.state.input.set_text("/help".into());
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            .await
            .unwrap();
        assert!(app.state.prompt_queue.held);
        assert!(!prompt_job_pending(&app));
        // `/help` opened a picker that would swallow the next Enter.
        app.state.list_picker = None;

        app.state.status = SessionStatus::Idle;
        app.state.input.set_text("new instruction".into());
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            .await
            .unwrap();
        assert!(!app.state.prompt_queue.held);
        assert!(
            prompt_job_pending(&app),
            "the new prompt is sent right away"
        );
        assert_eq!(
            app.state.prompt_queue.items.len(),
            1,
            "the old item follows the new prompt, it is not dropped"
        );
    }

    #[tokio::test]
    async fn non_interrupt_errors_do_not_park_the_queue() {
        let mut app = test_tui_app();
        let sid = "session-error";
        app.state.session_id = Some(sid.into());
        app.state.status = SessionStatus::Thinking;
        queue_prompt(&mut app, sid, "retry me");

        app.handle_server_event(agent_event_frame(AgentEvent::Error {
            session_id: sid.into(),
            message: "provider exploded".into(),
        }));
        assert!(!app.state.prompt_queue.held);
        app.handle_server_event(agent_event_frame(AgentEvent::StatusUpdate {
            session_id: sid.into(),
            status: SessionStatus::Idle,
        }));
        assert!(
            app.state.prompt_queue.is_empty(),
            "failure keeps the queue flowing"
        );
        assert!(prompt_job_pending(&app));
    }

    #[tokio::test]
    async fn interrupting_a_background_session_parks_its_queue() {
        let mut app = test_tui_app();
        app.state.session_id = Some("session-main".into());
        let mut other = AppState::new(PermissionMode::Manual, false);
        other.session_id = Some("session-bg".into());
        other
            .prompt_queue
            .push(crate::prompt_queue::QueuedPrompt::next_turn(
                "session-bg",
                "queued in the background",
            ));
        app.state
            .session_runtime_states
            .insert("session-bg".into(), SessionRuntimeState::capture(&other));

        app.handle_server_event(agent_event_frame(AgentEvent::Error {
            session_id: "session-bg".into(),
            message: "Interrupted".into(),
        }));

        let runtime = app.state.session_runtime_states.get("session-bg").unwrap();
        assert!(runtime.prompt_queue.held);
        assert_eq!(runtime.prompt_queue.items.len(), 1);
    }

    /// A warning (file conflict) must not read as "the turn is over": the old
    /// `Error` event reset the status to Idle and dropped the approval modal
    /// mid-turn, which is how Esc ended up "not stopping" a running tool.
    #[tokio::test]
    async fn notice_event_leaves_the_running_turn_alone() {
        let mut app = test_tui_app();
        let sid = "session-notice";
        app.state.session_id = Some(sid.into());
        app.state.status = SessionStatus::WaitingApproval;
        app.state.approval_pending = Some(pending_bash_approval("approval-1"));
        queue_prompt(&mut app, sid, "waiting");

        app.handle_server_event(agent_event_frame(AgentEvent::Notice {
            session_id: sid.into(),
            message: "File conflict warning: a.rs also touched by session(s) [other]".into(),
        }));

        assert_eq!(app.state.status, SessionStatus::WaitingApproval);
        assert!(app.state.approval_pending.is_some());
        assert!(!app.state.prompt_queue.held);
        assert_eq!(app.state.prompt_queue.items.len(), 1);
        assert!(app.state.messages.iter().any(|m| {
            m.role == MessageRole::System && m.content.contains("File conflict warning")
        }));
        assert!(
            !app.state
                .messages
                .iter()
                .any(|m| m.content.contains("/export")),
            "a warning is not a failure: no diagnostics hint"
        );
    }

    #[tokio::test]
    async fn busy_escape_holds_the_queue_after_the_interrupt_is_accepted() {
        use futures::FutureExt;

        let (client_transport, server_transport) =
            kkagent_rpc::transport::memory::create_memory_pair();
        let (event_tx, event_rx) = tokio::sync::mpsc::channel(16);
        let rpc = kkagent_rpc::RpcClient::new(client_transport, event_tx);
        let client = kkagent_client::KkagentClient::new(rpc, event_rx);
        let (request_tx, mut request_rx) = tokio::sync::mpsc::unbounded_channel();
        let handler: kkagent_rpc::server::RequestHandler =
            Arc::new(move |_id, method, params, _event_tx| {
                let request_tx = request_tx.clone();
                async move {
                    request_tx.send((method, params)).unwrap();
                    Ok(serde_json::json!({"ok": true}))
                }
                .boxed()
            });
        tokio::spawn(async move {
            kkagent_rpc::RpcServer::new(handler)
                .serve(server_transport)
                .await;
        });

        let mut app = TuiApp::new(AppConfig::default(), client);
        app.state.session_id = Some("session-esc".into());
        app.state.status = SessionStatus::ToolExecuting;
        queue_prompt(&mut app, "session-esc", "next");

        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
            .await
            .unwrap();

        let (method, params) = request_rx.recv().await.expect("interrupt RPC sent");
        assert_eq!(method, "session.interrupt");
        let params = params.expect("interrupt params");
        assert_eq!(params["source"], "tui-esc");
        // Esc must never ask the server to kill the session's background jobs.
        assert!(params.get("cancel_background").is_none());
        assert!(app.state.prompt_queue.held);
    }

    fn tool_result_frame(session_id: &str, tool_call_id: &str) -> Frame {
        Frame::Event {
            event: "agent".into(),
            scope: None,
            data: serde_json::to_value(AgentEvent::ToolResult {
                session_id: session_id.into(),
                tool_call_id: tool_call_id.into(),
                tool_name: "ExitPlanMode".into(),
                output: "User rejected the plan. Feedback:\n\napproval timed out after 900 seconds"
                    .into(),
                is_error: false,
                changes: Vec::new(),
            })
            .unwrap(),
        }
    }

    #[tokio::test]
    async fn timed_out_approval_result_drops_stale_modal_and_promotes_the_next() {
        let mut app = test_tui_app();
        app.state.session_id = Some("session-1".into());
        app.state.status = SessionStatus::WaitingApproval;
        app.state.approval_pending = Some(pending_bash_approval("approval-1"));
        app.state
            .approval_queue
            .push_back(pending_bash_approval("approval-2"));

        // A result for an unrelated tool call leaves the live modal alone.
        app.handle_server_event(tool_result_frame("session-1", "call-other"));
        assert_eq!(
            app.state
                .approval_pending
                .as_ref()
                .map(|a| a.approval_id.as_str()),
            Some("approval-1")
        );

        // The server timed `approval-1` out and moved on: the modal must not
        // keep swallowing Enter, and the queued approval takes over.
        app.handle_server_event(tool_result_frame("session-1", "call-approval-1"));
        assert_eq!(
            app.state
                .approval_pending
                .as_ref()
                .map(|a| (a.approval_id.as_str(), a.hidden)),
            Some(("approval-2", false))
        );
        assert!(app.state.approval_queue.is_empty());
        assert_eq!(app.state.status, SessionStatus::WaitingApproval);

        // With a question waiting behind it, the session falls back to it.
        app.state.question_pending = Some(PendingQuestion {
            question_id: "question-1".into(),
            text: "continue?".into(),
            options: vec![("yes".into(), "Yes".into())],
            allow_free_text: false,
            allow_multiple: false,
            selected: 0,
            toggled: vec![false],
            free_text: String::new(),
            submitting: false,
        });
        app.handle_server_event(tool_result_frame("session-1", "call-approval-2"));
        assert!(app.state.approval_pending.is_none());
        assert_eq!(app.state.status, SessionStatus::WaitingQuestion);
    }

    #[tokio::test]
    async fn timed_out_result_clears_parked_approval_of_background_session() {
        let mut app = test_tui_app();
        app.state.session_id = Some("session-1".into());
        app.state
            .parked_approvals
            .insert("session-2".into(), pending_bash_approval("approval-9"));

        app.handle_server_event(tool_result_frame("session-2", "call-other"));
        assert!(app.state.parked_approvals.contains_key("session-2"));

        app.handle_server_event(tool_result_frame("session-2", "call-approval-9"));
        assert!(!app.state.parked_approvals.contains_key("session-2"));
    }

    #[tokio::test]
    async fn replayed_approval_request_is_not_queued_behind_itself() {
        let mut app = test_tui_app();
        app.state.session_id = Some("session-1".into());
        let request = kkagent_protocol::ApprovalRequest {
            approval_id: "approval-1".into(),
            session_id: "session-1".into(),
            tool_call_id: "call-1".into(),
            tool_name: "Bash".into(),
            action: "run".into(),
            tool_input_display: None,
            created_at: chrono::Utc::now(),
        };
        for _ in 0..2 {
            app.handle_server_event(Frame::Event {
                event: "agent".into(),
                scope: None,
                data: serde_json::to_value(AgentEvent::ApprovalRequested {
                    session_id: "session-1".into(),
                    request: request.clone(),
                })
                .unwrap(),
            });
        }
        assert!(app.state.approval_pending.is_some());
        assert!(app.state.approval_queue.is_empty());
    }

    #[tokio::test]
    async fn expired_approval_response_closes_modal_instead_of_trapping_enter() {
        use futures::FutureExt;
        use std::sync::Arc;

        let (client_transport, server_transport) =
            kkagent_rpc::transport::memory::create_memory_pair();
        let (event_tx, event_rx) = tokio::sync::mpsc::channel(16);
        let rpc = kkagent_rpc::RpcClient::new(client_transport, event_tx);
        let client = kkagent_client::KkagentClient::new(rpc, event_rx);
        let handler: kkagent_rpc::server::RequestHandler =
            Arc::new(|_id, method, _params, _event_tx| {
                async move {
                    assert_eq!(method, "approval.respond");
                    Err((
                        -32000,
                        format!(
                            "Approval approval-1 {} for session session-1",
                            kkagent_protocol::APPROVAL_NOT_PENDING
                        ),
                    ))
                }
                .boxed()
            });
        tokio::spawn(async move {
            kkagent_rpc::RpcServer::new(handler)
                .serve(server_transport)
                .await;
        });
        let mut app = TuiApp::new(AppConfig::default(), client);
        app.state.session_id = Some("session-1".into());
        app.state.status = SessionStatus::WaitingApproval;
        app.state.on_plan_mode_changed(true);
        let question = PendingQuestion {
            question_id: "question-1".into(),
            text: "continue?".into(),
            options: vec![("yes".into(), "Yes".into())],
            allow_free_text: false,
            allow_multiple: false,
            selected: 0,
            toggled: vec![false],
            free_text: String::new(),
            submitting: false,
        };
        app.state.question_pending = Some(question);
        let (mut approval, _) = pending_plan_revision();
        approval.feedback_mode = false;
        app.state.approval_pending = Some(approval);

        // Enter on the stale "执行" choice used to fail and re-open the same
        // modal forever, with the question stuck behind it.
        app.state.approval_pending.as_mut().unwrap().choices =
            PendingApproval::plan_review_choices(&serde_json::json!({"kind": "plan_review"}));
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            .await
            .unwrap();

        assert!(app.state.approval_pending.is_none());
        assert_eq!(app.state.status, SessionStatus::WaitingQuestion);
        assert!(app
            .jobs
            .notices
            .iter()
            .any(|notice| notice.text.contains("已过期")));

        // The question is reachable again.
        app.handle_key(KeyEvent::new(KeyCode::Char('1'), KeyModifiers::NONE))
            .await
            .unwrap();
        assert!(app
            .state
            .question_pending
            .as_ref()
            .is_some_and(|question| question.submitting));
    }

    #[tokio::test]
    async fn expired_plan_revision_keeps_typed_feedback_in_the_composer() {
        use futures::FutureExt;
        use std::sync::Arc;

        let (client_transport, server_transport) =
            kkagent_rpc::transport::memory::create_memory_pair();
        let (event_tx, event_rx) = tokio::sync::mpsc::channel(16);
        let rpc = kkagent_rpc::RpcClient::new(client_transport, event_tx);
        let client = kkagent_client::KkagentClient::new(rpc, event_rx);
        let handler: kkagent_rpc::server::RequestHandler =
            Arc::new(|_id, _method, _params, _event_tx| {
                async move {
                    Err((
                        -32000,
                        format!(
                            "Approval approval-1 {} for session session-1",
                            kkagent_protocol::APPROVAL_NOT_PENDING
                        ),
                    ))
                }
                .boxed()
            });
        tokio::spawn(async move {
            kkagent_rpc::RpcServer::new(handler)
                .serve(server_transport)
                .await;
        });
        let mut app = TuiApp::new(AppConfig::default(), client);
        app.state.session_id = Some("session-1".into());
        app.state.status = SessionStatus::WaitingApproval;
        let (approval, choice) = pending_plan_revision();
        app.state.approval_pending = Some(approval);

        app.respond_approval_choice(choice, Some("please revise step two".into()))
            .await
            .unwrap();

        assert!(app.state.approval_pending.is_none());
        assert_eq!(app.state.input.text, "please revise step two");
        assert_eq!(app.state.status, SessionStatus::Thinking);
    }

    #[tokio::test]
    async fn plan_review_escape_folds_and_enter_restores_same_approval() {
        let mut app = test_tui_app();
        app.state.session_id = Some("session-1".into());
        app.state.status = SessionStatus::WaitingApproval;
        let (mut approval, _) = pending_plan_revision();
        approval.feedback_mode = false;
        app.state.approval_pending = Some(approval);

        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
            .await
            .unwrap();

        assert_eq!(app.state.status, SessionStatus::WaitingApproval);
        assert!(app
            .state
            .approval_pending
            .as_ref()
            .is_some_and(|approval| approval.approval_id == "approval-1" && approval.hidden));

        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            .await
            .unwrap();

        assert_eq!(app.state.status, SessionStatus::WaitingApproval);
        assert!(app
            .state
            .approval_pending
            .as_ref()
            .is_some_and(|approval| !approval.hidden));
    }

    #[tokio::test]
    async fn plan_review_feedback_escape_returns_to_choices_without_folding() {
        let mut app = test_tui_app();
        app.state.session_id = Some("session-1".into());
        app.state.status = SessionStatus::WaitingApproval;
        let (mut approval, _) = pending_plan_revision();
        approval.feedback = "draft feedback".into();
        app.state.approval_pending = Some(approval);

        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
            .await
            .unwrap();

        let approval = app
            .state
            .approval_pending
            .as_ref()
            .expect("plan review should remain pending");
        assert!(!approval.hidden);
        assert!(!approval.feedback_mode);
        assert!(approval.feedback.is_empty());
        assert_eq!(app.state.status, SessionStatus::WaitingApproval);
    }

    #[tokio::test]
    async fn empty_plan_revision_feedback_keeps_editor_open() {
        let mut app = test_tui_app();
        app.state.session_id = Some("session-1".into());
        let (approval, choice) = pending_plan_revision();
        app.state.approval_pending = Some(approval);

        app.respond_approval_choice(choice, Some("   ".into()))
            .await
            .unwrap();

        assert!(app
            .state
            .approval_pending
            .as_ref()
            .is_some_and(|pending| pending.feedback_mode));
        assert!(app
            .jobs
            .notices
            .iter()
            .any(|notice| notice.text.contains("请先输入修改意见")));
    }

    #[tokio::test]
    async fn submitted_plan_revision_dismisses_old_plan_until_update() {
        use futures::FutureExt;
        use std::sync::Arc;

        let (client_transport, server_transport) =
            kkagent_rpc::transport::memory::create_memory_pair();
        let (event_tx, event_rx) = tokio::sync::mpsc::channel(16);
        let rpc = kkagent_rpc::RpcClient::new(client_transport, event_tx);
        let client = kkagent_client::KkagentClient::new(rpc, event_rx);
        let handler: kkagent_rpc::server::RequestHandler =
            Arc::new(|_id, method, params, _event_tx| {
                async move {
                    assert_eq!(method, "approval.respond");
                    assert_eq!(
                        params
                            .as_ref()
                            .and_then(|value| value.get("feedback"))
                            .and_then(|value| value.as_str()),
                        Some("please revise step two")
                    );
                    Ok(serde_json::json!({"ok": true}))
                }
                .boxed()
            });
        tokio::spawn(async move {
            kkagent_rpc::RpcServer::new(handler)
                .serve(server_transport)
                .await;
        });
        let mut app = TuiApp::new(AppConfig::default(), client);
        app.state.session_id = Some("session-1".into());
        app.state.status = SessionStatus::WaitingApproval;
        app.state.on_plan_mode_changed(true);
        app.state.apply_plan_document(
            "/plans/old.md".into(),
            "# Old plan\n\nPrevious content.".into(),
        );
        assert!(app.state.plan_focus_active());
        let (approval, choice) = pending_plan_revision();
        app.state.approval_pending = Some(approval);

        app.respond_approval_choice(choice, Some("please revise step two".into()))
            .await
            .unwrap();

        assert!(app.state.approval_pending.is_none());
        assert_eq!(app.state.status, SessionStatus::Thinking);
        assert!(app.state.plan_mode);
        assert!(app.state.plan_document.is_none());
        assert!(!app.state.plan_focus_active());
        assert!(app.state.follow_bottom);
        assert!(app
            .jobs
            .notices
            .iter()
            .any(|notice| notice.text.contains("正在更新计划")));

        app.state.apply_plan_document(
            "/plans/revised.md".into(),
            "# Revised plan\n\nUpdated content.".into(),
        );
        assert!(app.state.plan_focus_active());
        assert_eq!(
            app.state
                .plan_document
                .as_ref()
                .map(|plan| plan.path.as_str()),
            Some("/plans/revised.md")
        );
    }

    #[tokio::test]
    async fn resumed_plan_revision_uses_restart_safe_resolver() {
        use futures::FutureExt;
        use std::sync::Arc;

        let (client_transport, server_transport) =
            kkagent_rpc::transport::memory::create_memory_pair();
        let (event_tx, event_rx) = tokio::sync::mpsc::channel(16);
        let rpc = kkagent_rpc::RpcClient::new(client_transport, event_tx);
        let client = kkagent_client::KkagentClient::new(rpc, event_rx);
        let handler: kkagent_rpc::server::RequestHandler =
            Arc::new(|_id, method, params, _event_tx| {
                async move {
                    assert_eq!(method, "session.resolve_pending_plan_review");
                    assert_eq!(params.as_ref().unwrap()["session_id"], "session-1");
                    assert_eq!(
                        params.as_ref().unwrap()["feedback"],
                        "please revise after restart"
                    );
                    Ok(serde_json::json!({
                        "ok": true,
                        "turn_started": true,
                        "plan_mode": true,
                    }))
                }
                .boxed()
            });
        tokio::spawn(async move {
            kkagent_rpc::RpcServer::new(handler)
                .serve(server_transport)
                .await;
        });
        let mut app = TuiApp::new(AppConfig::default(), client);
        app.state.session_id = Some("session-1".into());
        app.state.status = SessionStatus::WaitingApproval;
        app.state.on_plan_mode_changed(true);
        app.state
            .apply_plan_document("/plans/old.md".into(), "# Old plan".into());
        let (mut approval, choice) = pending_plan_revision();
        approval.resumed_plan_review = true;
        app.state.approval_pending = Some(approval);

        app.respond_approval_choice(choice, Some("please revise after restart".into()))
            .await
            .unwrap();

        assert!(app.state.approval_pending.is_none());
        assert_eq!(app.state.status, SessionStatus::Thinking);
        assert!(app.state.plan_mode);
        assert!(app.state.plan_document.is_none());
    }

    #[tokio::test]
    async fn failed_plan_revision_keeps_old_plan_and_approval_visible() {
        use futures::FutureExt;
        use std::sync::Arc;

        let (client_transport, server_transport) =
            kkagent_rpc::transport::memory::create_memory_pair();
        let (event_tx, event_rx) = tokio::sync::mpsc::channel(16);
        let rpc = kkagent_rpc::RpcClient::new(client_transport, event_tx);
        let client = kkagent_client::KkagentClient::new(rpc, event_rx);
        let handler: kkagent_rpc::server::RequestHandler =
            Arc::new(|_id, method, _params, _event_tx| {
                async move {
                    assert_eq!(method, "approval.respond");
                    Err((-32000, "delivery failed".into()))
                }
                .boxed()
            });
        tokio::spawn(async move {
            kkagent_rpc::RpcServer::new(handler)
                .serve(server_transport)
                .await;
        });
        let mut app = TuiApp::new(AppConfig::default(), client);
        app.state.session_id = Some("session-1".into());
        app.state.status = SessionStatus::WaitingApproval;
        app.state.on_plan_mode_changed(true);
        app.state
            .apply_plan_document("/plans/old.md".into(), "# Old plan".into());
        let (approval, choice) = pending_plan_revision();
        app.state.approval_pending = Some(approval);

        app.respond_approval_choice(choice, Some("please revise".into()))
            .await
            .unwrap();

        assert!(app.state.approval_pending.is_some());
        assert_eq!(app.state.status, SessionStatus::WaitingApproval);
        assert!(app.state.plan_focus_active());
        assert_eq!(
            app.state
                .plan_document
                .as_ref()
                .map(|plan| plan.path.as_str()),
            Some("/plans/old.md")
        );
        assert!(app.state.messages.iter().any(|message| {
            message.role == MessageRole::System && message.content.contains("Approval failed")
        }));
    }

    #[tokio::test]
    async fn failed_plan_mode_rpc_keeps_tui_state_and_session_alive() {
        use futures::FutureExt;
        use std::sync::Arc;

        let (client_transport, server_transport) =
            kkagent_rpc::transport::memory::create_memory_pair();
        let (event_tx, event_rx) = tokio::sync::mpsc::channel(16);
        let rpc = kkagent_rpc::RpcClient::new(client_transport, event_tx);
        let client = kkagent_client::KkagentClient::new(rpc, event_rx);
        let handler: kkagent_rpc::server::RequestHandler =
            Arc::new(|_id, method, _params, _event_tx| {
                async move {
                    assert_eq!(method, "session.set_plan_mode");
                    Err((-32602, "Session not found: session-1".into()))
                }
                .boxed()
            });
        tokio::spawn(async move {
            kkagent_rpc::RpcServer::new(handler)
                .serve(server_transport)
                .await;
        });
        let mut app = TuiApp::new(AppConfig::default(), client);
        app.state.session_id = Some("session-1".into());
        app.state.plan_mode = false;

        assert!(!app.set_plan_mode_from_ui(true).await);
        assert!(!app.state.plan_mode);
        assert!(!app.state.should_quit);
        assert!(app.state.messages.iter().any(|message| {
            message.role == MessageRole::System
                && message.content.contains("Plan mode change failed")
        }));
    }

    #[test]
    fn parses_and_summarizes_history_edit_turns() {
        let turns = history_edit_turns_from_json(&serde_json::json!({
            "turns": [
                {"turn_index": 1, "message_index": 4, "text": "second\nline"},
                {"turn_index": 0, "message_index": 0, "text": "first"},
                {"turn_index": 2, "message_index": 9, "text": "  "},
            ]
        }));
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[0].text, "first");
        assert_eq!(turns[1].message_index, 4);
        assert_eq!(history_turn_summary("second\nline", 20), "second");
        assert_eq!(history_turn_summary("abcdef", 4), "abc…");
    }

    #[test]
    fn empty_session_ignores_system_notices() {
        assert!(!session_has_retained_io(&[]));
        assert!(!session_has_retained_io(&[DisplayMessage {
            role: MessageRole::System,
            content: "tip".into(),
            thinking: None,
            parts: Vec::new(),
            tool_calls: Vec::new(),
            delivery: crate::prompt_queue::DeliveryState::Sent,
            idempotency_key: None,
            thinking_ms: None,
            thinking_expanded: None,
            group_overrides: Vec::new(),
        }]));
        assert!(session_has_retained_io(&[DisplayMessage {
            role: MessageRole::User,
            content: "hello".into(),
            thinking: None,
            parts: Vec::new(),
            tool_calls: Vec::new(),
            delivery: crate::prompt_queue::DeliveryState::Sent,
            idempotency_key: None,
            thinking_ms: None,
            thinking_expanded: None,
            group_overrides: Vec::new(),
        }]));
        assert!(!session_has_retained_io(&[DisplayMessage {
            role: MessageRole::User,
            content: "<system-reminder>\nToday's date\n</system-reminder>".into(),
            thinking: None,
            parts: Vec::new(),
            tool_calls: Vec::new(),
            delivery: crate::prompt_queue::DeliveryState::Sent,
            idempotency_key: None,
            thinking_ms: None,
            thinking_expanded: None,
            group_overrides: Vec::new(),
        }]));
    }

    #[tokio::test]
    async fn background_session_events_are_replayed_without_polluting_active_content() {
        let mut app = test_tui_app();
        app.state.session_id = Some("a".into());
        app.state.status = SessionStatus::Thinking;
        app.state.messages.push(DisplayMessage {
            role: MessageRole::User,
            content: "run a".into(),
            thinking: None,
            parts: Vec::new(),
            tool_calls: Vec::new(),
            delivery: crate::prompt_queue::DeliveryState::Sent,
            idempotency_key: None,
            thinking_ms: None,
            thinking_expanded: None,
            group_overrides: Vec::new(),
        });
        app.cache_active_session_state("b");

        app.state.session_id = Some("b".into());
        app.state.status = SessionStatus::Idle;
        app.state.messages = vec![DisplayMessage {
            role: MessageRole::User,
            content: "stay in b".into(),
            thinking: None,
            parts: Vec::new(),
            tool_calls: Vec::new(),
            delivery: crate::prompt_queue::DeliveryState::Sent,
            idempotency_key: None,
            thinking_ms: None,
            thinking_expanded: None,
            group_overrides: Vec::new(),
        }];

        for event in [
            AgentEvent::MessageDelta {
                session_id: "a".into(),
                text: "answer".into(),
            },
            AgentEvent::ToolCall {
                session_id: "a".into(),
                tool_call_id: "tool-1".into(),
                tool_name: "Read".into(),
                input: serde_json::json!({"path": "a.rs"}),
            },
            AgentEvent::ToolResult {
                session_id: "a".into(),
                tool_call_id: "tool-1".into(),
                tool_name: "Read".into(),
                output: "file body".into(),
                is_error: false,
                changes: Vec::new(),
            },
            AgentEvent::TodoUpdated {
                session_id: "a".into(),
                items: vec![kkagent_protocol::TodoItemEvent {
                    id: "todo-1".into(),
                    content: "finish".into(),
                    status: "in_progress".into(),
                }],
            },
            AgentEvent::StatusUpdate {
                session_id: "a".into(),
                status: SessionStatus::Idle,
            },
        ] {
            app.handle_server_event(Frame::Event {
                event: "agent".into(),
                scope: None,
                data: serde_json::to_value(event).unwrap(),
            });
        }

        assert_eq!(app.state.messages.len(), 1);
        assert_eq!(app.state.messages[0].content, "stay in b");

        app.resume_session("a").await.unwrap();

        assert_eq!(app.state.messages.len(), 2);
        let assistant = app.state.messages.last().unwrap();
        assert_eq!(assistant.content, "answer");
        assert!(matches!(
            assistant.parts.get(1),
            Some(DisplayPart::Tool(tool)) if tool.output.as_deref() == Some("file body")
        ));
        assert_eq!(app.state.todos.len(), 1);
        assert_eq!(app.state.todos[0].content, "finish");
        assert_eq!(app.state.status, SessionStatus::Idle);
        assert!(!app.state.background_session_events.contains_key("a"));
    }

    #[tokio::test]
    async fn background_todo_update_does_not_replace_active_todos() {
        let mut app = test_tui_app();
        app.state.session_id = Some("active".into());
        app.state.todos = vec![TodoItem {
            id: "active-todo".into(),
            content: "active task".into(),
            status: "in_progress".into(),
        }];
        let mut background = AppState::new(PermissionMode::Manual, false);
        background.session_id = Some("background".into());
        background.todos = vec![TodoItem {
            id: "old-background-todo".into(),
            content: "old background task".into(),
            status: "pending".into(),
        }];
        app.state.session_runtime_states.insert(
            "background".into(),
            SessionRuntimeState::capture(&background),
        );

        app.handle_server_event(Frame::Event {
            event: "agent".into(),
            scope: None,
            data: serde_json::to_value(AgentEvent::TodoUpdated {
                session_id: "background".into(),
                items: vec![kkagent_protocol::TodoItemEvent {
                    id: "background-todo".into(),
                    content: "background task".into(),
                    status: "in_progress".into(),
                }],
            })
            .unwrap(),
        });

        assert_eq!(app.state.todos.len(), 1);
        assert_eq!(app.state.todos[0].content, "active task");
        assert_eq!(app.state.background_session_events["background"].len(), 1);

        let cached = app
            .state
            .session_runtime_states
            .remove("background")
            .unwrap();
        app.activate_cached_session("background", cached, std::time::Instant::now());
        assert_eq!(app.state.todos[0].content, "background task");
    }

    #[tokio::test]
    async fn ctrl_t_and_f5_render_resumed_todos_without_control_characters() {
        use ratatui::{layout::Rect, TerminalOptions, Viewport};

        let mut app = test_tui_app();
        app.apply_session_resume_data(
            "todo-session",
            serde_json::json!({
                "session_id": "todo-session",
                "messages": [],
                "todos": [
                    {"id": "one", "status": "completed", "content": "审核\r 5\r 个\r SSH\r 提交的完整\r diff"},
                    {"id": "two", "status": "completed", "content": "修复全部问题并通过最小验证"},
                    {"id": "three", "status": "completed", "content": "完整检查\r\r:\r fmt\r \r+\r clippy\r \r+\r test\r 全部通过"},
                    {"id": "four", "status": "completed", "content": "创建本地提交\r 4df0bb9"}
                ]
            }),
        )
        .await
        .unwrap();
        let mut output = Vec::new();
        {
            let mut terminal = Terminal::with_options(
                CrosstermBackend::new(&mut output),
                TerminalOptions {
                    viewport: Viewport::Fixed(Rect::new(0, 0, 100, 24)),
                },
            )
            .unwrap();
            app.draw_frame(&mut terminal).unwrap();
            for _ in 0..2 {
                app.handle_key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL))
                    .await
                    .unwrap();
                assert!(app.state.todos_expanded);
                app.draw_frame(&mut terminal).unwrap();
                app.handle_key(KeyEvent::new(KeyCode::F(5), KeyModifiers::NONE))
                    .await
                    .unwrap();
                assert!(app.force_full_redraw);
                app.draw_frame(&mut terminal).unwrap();
                app.force_full_redraw = false;
                app.handle_key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL))
                    .await
                    .unwrap();
                assert!(!app.state.todos_expanded);
                app.draw_frame(&mut terminal).unwrap();
            }
        }
        assert_eq!(app.state.session_id.as_deref(), Some("todo-session"));
        assert!(app.state.todos[0].content.contains('\r'));
        assert!(output.contains(&0x1b));
        assert!(
            !output
                .iter()
                .any(|byte| matches!(byte, b'\r' | b'\n' | b'\t')),
            "terminal payload contains raw layout controls"
        );
    }

    #[tokio::test]
    async fn completed_todo_update_collapses_the_panel() {
        let mut app = test_tui_app();
        app.state.session_id = Some("todo-session".into());
        app.state.todos_expanded = true;

        app.handle_server_event(Frame::Event {
            event: "agent".into(),
            scope: None,
            data: serde_json::to_value(AgentEvent::TodoUpdated {
                session_id: "todo-session".into(),
                items: vec![kkagent_protocol::TodoItemEvent {
                    id: "todo-1".into(),
                    content: "finish".into(),
                    status: "completed".into(),
                }],
            })
            .unwrap(),
        });

        assert_eq!(app.state.todos.len(), 1);
        assert!(!app.state.todos_expanded);
    }

    #[tokio::test]
    async fn background_session_event_queue_is_bounded() {
        let mut app = test_tui_app();
        for index in 0..300 {
            app.queue_background_session_event(
                "background".into(),
                AgentEvent::MessageDelta {
                    session_id: "background".into(),
                    text: format!("event-{index}"),
                },
            );
        }
        let events = &app.state.background_session_events["background"];
        assert_eq!(events.len(), 256);
        assert!(app.state.background_session_event_bytes["background"] < 2 * 1024 * 1024);

        app.queue_background_session_event(
            "background".into(),
            AgentEvent::MessageDelta {
                session_id: "background".into(),
                text: "x".repeat(2 * 1024 * 1024),
            },
        );
        assert_eq!(app.state.background_session_events["background"].len(), 256);

        for index in 0..20 {
            app.queue_background_session_event(
                format!("session-{index}"),
                AgentEvent::StatusUpdate {
                    session_id: format!("session-{index}"),
                    status: SessionStatus::Idle,
                },
            );
        }
        assert!(app.state.background_session_events.len() <= 16);
        assert!(app.state.background_session_event_bytes.len() <= 16);
    }

    #[test]
    fn session_runtime_state_keeps_prompt_queues_isolated() {
        let mut state = AppState::new(PermissionMode::Manual, false);
        state.session_id = Some("a".into());
        state
            .prompt_queue
            .push(crate::prompt_queue::QueuedPrompt::next_turn(
                "a",
                "next for a",
            ));
        state.todos.push(TodoItem {
            id: "a-todo".into(),
            content: "only a".into(),
            status: "pending".into(),
        });
        let cached_a = SessionRuntimeState::capture(&state);

        state.session_id = Some("b".into());
        state.prompt_queue = crate::prompt_queue::PromptQueue::default();
        state.todos.clear();
        assert!(state.prompt_queue.is_empty());

        cached_a.restore(&mut state);
        assert_eq!(state.prompt_queue.items.len(), 1);
        assert_eq!(state.prompt_queue.items[0].session_id, "a");
        assert_eq!(state.todos[0].content, "only a");
    }

    #[test]
    fn collapse_turn_tools_into_overview() {
        let mut state = AppState::new(PermissionMode::Manual, false);
        state.turn_started_at =
            Some(std::time::Instant::now() - std::time::Duration::from_secs(90));
        state.tokens_at_turn_start = 100;
        state.approx_tokens = 2500;
        state.messages.push(DisplayMessage {
            role: MessageRole::User,
            content: "do it".into(),
            thinking: None,
            parts: Vec::new(),
            tool_calls: Vec::new(),
            delivery: crate::prompt_queue::DeliveryState::Sent,
            idempotency_key: None,
            thinking_ms: None,
            thinking_expanded: None,
            group_overrides: Vec::new(),
        });
        let mut asst = DisplayMessage {
            role: MessageRole::Assistant,
            content: "done".into(),
            thinking: None,
            parts: Vec::new(),
            tool_calls: Vec::new(),
            delivery: crate::prompt_queue::DeliveryState::Sent,
            idempotency_key: None,
            thinking_ms: None,
            thinking_expanded: None,
            group_overrides: Vec::new(),
        };
        asst.parts.push(DisplayPart::Tool(DisplayToolCall {
            id: String::new(),
            started_at: None,
            stopping: false,
            name: "Read".into(),
            input_summary: "a.rs".into(),
            output: Some("ok".into()),
            is_error: false,
            changes: Vec::new(),
            collapsed: true,
            user_overridden: false,
            queued_behind: None,
        }));
        asst.parts.push(DisplayPart::Tool(DisplayToolCall {
            id: String::new(),
            started_at: None,
            stopping: false,
            name: "Bash".into(),
            input_summary: "ls".into(),
            output: Some("x".into()),
            is_error: false,
            changes: Vec::new(),
            collapsed: true,
            user_overridden: false,
            queued_behind: None,
        }));
        asst.parts.push(DisplayPart::Text("done".into()));
        state.messages.push(asst);

        state.collapse_completed_turn_tools();
        let parts = &state.messages.last().unwrap().parts;
        assert!(
            matches!(parts.first(), Some(DisplayPart::ToolHistory(h)) if h.tool_count == 2 && !h.expanded)
        );
        assert!(matches!(parts.last(), Some(DisplayPart::Text(t)) if t == "done"));
        assert!(!parts.iter().any(|p| matches!(p, DisplayPart::Tool(_))));
    }

    fn tool_history_message(id: usize) -> DisplayMessage {
        DisplayMessage {
            role: MessageRole::Assistant,
            content: String::new(),
            thinking: None,
            parts: vec![DisplayPart::ToolHistory(ToolHistorySummary {
                tool_count: 1,
                duration_ms: 0,
                tokens: 0,
                expanded: false,
                user_overridden: false,
                tools: vec![DisplayToolCall {
                    id: format!("tool-{id}"),
                    name: "Bash".into(),
                    input_summary: "printf test".into(),
                    output: Some("one\ntwo".into()),
                    is_error: false,
                    changes: Vec::new(),
                    collapsed: true,
                    user_overridden: false,
                    started_at: None,
                    stopping: false,
                    queued_behind: None,
                }],
            })],
            tool_calls: Vec::new(),
            delivery: crate::prompt_queue::DeliveryState::Sent,
            idempotency_key: None,
            thinking_ms: None,
            thinking_expanded: None,
            group_overrides: Vec::new(),
        }
    }

    #[tokio::test]
    async fn ctrl_o_updates_only_the_latest_five_turns_and_live_tools() {
        let mut app = test_tui_app();
        for turn in 0..6 {
            app.state.messages.push(DisplayMessage {
                role: MessageRole::User,
                content: format!("turn {turn}"),
                thinking: None,
                parts: Vec::new(),
                tool_calls: Vec::new(),
                delivery: crate::prompt_queue::DeliveryState::Sent,
                idempotency_key: None,
                thinking_ms: None,
                thinking_expanded: None,
                group_overrides: Vec::new(),
            });
            app.state.messages.push(tool_history_message(turn));
        }
        if let Some(DisplayPart::ToolHistory(history)) =
            app.state.messages.last_mut().unwrap().parts.first_mut()
        {
            let mut live = history.tools[0].clone();
            live.id = "live-tool".into();
            app.state
                .messages
                .last_mut()
                .unwrap()
                .parts
                .push(DisplayPart::Tool(live));
        }

        app.toggle_tool_folding();

        let histories = app
            .state
            .messages
            .iter()
            .flat_map(|message| message.parts.iter())
            .filter_map(|part| match part {
                DisplayPart::ToolHistory(history) => Some(history),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(histories.len(), 6);
        assert!(
            !histories[0].expanded,
            "the sixth-oldest turn is outside the window"
        );
        assert!(histories[1..].iter().all(|history| history.expanded));
        assert!(matches!(
            app.state.messages.last().unwrap().parts.last(),
            Some(DisplayPart::Tool(tool)) if !tool.collapsed
        ));

        app.toggle_tool_folding();
        assert!(app
            .state
            .messages
            .iter()
            .flat_map(|message| message.parts.iter())
            .filter_map(|part| match part {
                DisplayPart::ToolHistory(history) => Some(history),
                _ => None,
            })
            .all(|history| !history.expanded));
    }

    #[tokio::test]
    async fn clicking_tool_hint_creates_a_persistent_per_item_override() {
        let mut app = test_tui_app();
        app.state.messages.push(DisplayMessage {
            role: MessageRole::User,
            content: "run it".into(),
            thinking: None,
            parts: Vec::new(),
            tool_calls: Vec::new(),
            delivery: crate::prompt_queue::DeliveryState::Sent,
            idempotency_key: None,
            thinking_ms: None,
            thinking_expanded: None,
            group_overrides: Vec::new(),
        });
        app.state.messages.push(tool_history_message(0));
        app.state.transcript_area = ratatui::layout::Rect::new(0, 0, 80, 10);
        app.state.content_lines = 20;
        app.state.viewport_height = 10;
        app.state.scroll_up = 5;
        app.state.tool_expand_hits.push(ToolExpandHit {
            line: 7,
            target: ToolExpandTarget::Part {
                message: 1,
                part: 0,
            },
        });

        let mut scroll_delta = 0;
        app.collect_mouse(
            crossterm::event::MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 10,
                row: 2,
                modifiers: KeyModifiers::NONE,
            },
            &mut scroll_delta,
        );

        let history = match &app.state.messages[1].parts[0] {
            DisplayPart::ToolHistory(history) => history,
            _ => panic!("expected tool history"),
        };
        assert!(history.expanded);
        assert!(history.user_overridden);
        assert!(app.state.selection.is_none());

        app.toggle_tool_folding();
        app.toggle_tool_folding();
        let history = match &app.state.messages[1].parts[0] {
            DisplayPart::ToolHistory(history) => history,
            _ => panic!("expected tool history"),
        };
        assert!(
            history.expanded,
            "global Ctrl-O must not reset a mouse override"
        );
    }

    #[tokio::test]
    async fn clicking_a_live_tool_hint_toggles_only_that_tool() {
        let mut app = test_tui_app();
        let mut first = match tool_history_message(0).parts.remove(0) {
            DisplayPart::ToolHistory(history) => history.tools.into_iter().next().unwrap(),
            _ => unreachable!(),
        };
        first.id = "first".into();
        let mut second = first.clone();
        second.id = "second".into();
        app.state.messages.push(DisplayMessage {
            role: MessageRole::Assistant,
            content: String::new(),
            thinking: None,
            parts: vec![DisplayPart::Tool(first), DisplayPart::Tool(second)],
            tool_calls: Vec::new(),
            delivery: crate::prompt_queue::DeliveryState::Sent,
            idempotency_key: None,
            thinking_ms: None,
            thinking_expanded: None,
            group_overrides: Vec::new(),
        });
        app.state.transcript_area = ratatui::layout::Rect::new(0, 0, 80, 10);
        app.state.content_lines = 10;
        app.state.viewport_height = 10;
        app.state.tool_expand_hits.push(ToolExpandHit {
            line: 1,
            target: ToolExpandTarget::Part {
                message: 0,
                part: 0,
            },
        });

        let mut scroll_delta = 0;
        app.collect_mouse(
            crossterm::event::MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 5,
                row: 1,
                modifiers: KeyModifiers::NONE,
            },
            &mut scroll_delta,
        );

        assert!(matches!(
            &app.state.messages[0].parts[0],
            DisplayPart::Tool(tool) if !tool.collapsed && tool.user_overridden
        ));
        assert!(matches!(
            &app.state.messages[0].parts[1],
            DisplayPart::Tool(tool) if tool.collapsed && !tool.user_overridden
        ));
        app.toggle_tool_folding();
        app.toggle_tool_folding();
        assert!(matches!(
            &app.state.messages[0].parts[0],
            DisplayPart::Tool(tool) if !tool.collapsed
        ));
    }

    #[tokio::test]
    async fn long_tool_output_can_expand_and_collapse_at_the_same_mouse_row() {
        use ratatui::{backend::TestBackend, Terminal};

        let mut app = test_tui_app();
        let mut tool = match tool_history_message(0).parts.remove(0) {
            DisplayPart::ToolHistory(history) => history.tools.into_iter().next().unwrap(),
            _ => unreachable!(),
        };
        tool.output = Some(
            (1..=100)
                .map(|line| format!("long output line {line}"))
                .collect::<Vec<_>>()
                .join("\n"),
        );
        app.state.messages.push(DisplayMessage {
            role: MessageRole::Assistant,
            content: String::new(),
            thinking: None,
            parts: vec![DisplayPart::Tool(tool)],
            tool_calls: Vec::new(),
            delivery: crate::prompt_queue::DeliveryState::Sent,
            idempotency_key: None,
            thinking_ms: None,
            thinking_expanded: None,
            group_overrides: Vec::new(),
        });
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal
            .draw(|frame| components::render_ui(frame, &mut app.state, &app.config))
            .unwrap();
        let hit = app.state.tool_expand_hits[0];
        let initial_top = app
            .state
            .max_scroll_up()
            .saturating_sub(app.state.scroll_up) as usize;
        let row = app.state.transcript_area.y + (hit.line - initial_top) as u16;
        let click = crossterm::event::MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 10,
            row,
            modifiers: KeyModifiers::NONE,
        };

        let mut scroll_delta = 0;
        app.collect_mouse(click, &mut scroll_delta);
        terminal
            .draw(|frame| components::render_ui(frame, &mut app.state, &app.config))
            .unwrap();
        assert!(matches!(
            &app.state.messages[0].parts[0],
            DisplayPart::Tool(tool) if !tool.collapsed
        ));
        let expanded_hit = app.state.tool_expand_hits[0];
        let expanded_top = app
            .state
            .max_scroll_up()
            .saturating_sub(app.state.scroll_up) as usize;
        assert_eq!(
            app.state.transcript_area.y + (expanded_hit.line - expanded_top) as u16,
            row,
            "the collapse hint should remain under the pointer"
        );

        app.collect_mouse(click, &mut scroll_delta);
        terminal
            .draw(|frame| components::render_ui(frame, &mut app.state, &app.config))
            .unwrap();
        assert!(matches!(
            &app.state.messages[0].parts[0],
            DisplayPart::Tool(tool) if tool.collapsed
        ));
    }

    #[test]
    fn completed_tool_history_inherits_the_global_expand_mode() {
        let mut state = AppState::new(PermissionMode::Manual, false);
        state.tool_output_expanded = true;
        state.messages.push(DisplayMessage {
            role: MessageRole::User,
            content: "run it".into(),
            thinking: None,
            parts: Vec::new(),
            tool_calls: Vec::new(),
            delivery: crate::prompt_queue::DeliveryState::Sent,
            idempotency_key: None,
            thinking_ms: None,
            thinking_expanded: None,
            group_overrides: Vec::new(),
        });
        let mut assistant = tool_history_message(0);
        assistant.parts = assistant
            .parts
            .into_iter()
            .flat_map(|part| match part {
                DisplayPart::ToolHistory(history) => history
                    .tools
                    .into_iter()
                    .map(DisplayPart::Tool)
                    .collect::<Vec<_>>(),
                other => vec![other],
            })
            .collect();
        state.messages.push(assistant);

        state.collapse_completed_turn_tools();

        assert!(matches!(
            state.messages[1].parts.first(),
            Some(DisplayPart::ToolHistory(history)) if history.expanded
        ));
    }

    #[test]
    fn resume_transcript_collapses_tool_history() {
        let msgs = vec![
            serde_json::json!({
                "role": "user",
                "content": [{"type": "text", "text": "read it"}]
            }),
            serde_json::json!({
                "role": "assistant",
                "content": [
                    {"type": "tool_use", "id": "t1", "name": "Read", "input": {"path": "a.rs"}},
                    {"type": "text", "text": "ok"}
                ]
            }),
            serde_json::json!({
                "role": "user",
                "content": [
                    {"type": "tool_result", "tool_use_id": "t1", "content": "fn main() {}", "is_error": false}
                ]
            }),
            serde_json::json!({
                "role": "user",
                "content": [{"type": "text", "text": "again"}]
            }),
            serde_json::json!({
                "role": "assistant",
                "content": [
                    {"type": "tool_use", "id": "t2", "name": "Bash", "input": {"command": "ls"}},
                    {"type": "tool_use", "id": "t3", "name": "Read", "input": {"path": "b.rs"}},
                    {"type": "text", "text": "done"}
                ]
            }),
            serde_json::json!({
                "role": "user",
                "content": [
                    {"type": "tool_result", "tool_use_id": "t2", "content": "a", "is_error": false},
                    {"type": "tool_result", "tool_use_id": "t3", "content": "b", "is_error": false}
                ]
            }),
        ];
        let display = transcript_messages_to_display(&msgs);
        let histories: Vec<_> = display
            .iter()
            .flat_map(|m| m.parts.iter())
            .filter_map(|p| match p {
                DisplayPart::ToolHistory(h) => Some(h),
                _ => None,
            })
            .collect();
        assert_eq!(histories.len(), 2);
        assert_eq!(histories[0].tool_count, 1);
        assert_eq!(histories[1].tool_count, 2);
        assert!(!display
            .iter()
            .flat_map(|m| m.parts.iter())
            .any(|p| matches!(p, DisplayPart::Tool(_))));
    }

    #[test]
    fn tool_result_matches_by_id_not_name() {
        let mut msg = DisplayMessage {
            role: MessageRole::Assistant,
            content: String::new(),
            thinking: None,
            parts: vec![
                DisplayPart::Tool(DisplayToolCall {
                    id: "a".into(),
                    name: "Bash".into(),
                    input_summary: "one".into(),
                    output: None,
                    is_error: false,
                    changes: Vec::new(),
                    collapsed: true,
                    user_overridden: false,
                    started_at: None,
                    stopping: false,
                    queued_behind: None,
                }),
                DisplayPart::Tool(DisplayToolCall {
                    id: "b".into(),
                    name: "Bash".into(),
                    input_summary: "two".into(),
                    output: None,
                    is_error: false,
                    changes: Vec::new(),
                    collapsed: true,
                    user_overridden: false,
                    started_at: None,
                    stopping: false,
                    queued_behind: None,
                }),
            ],
            tool_calls: Vec::new(),
            delivery: crate::prompt_queue::DeliveryState::Sent,
            idempotency_key: None,
            thinking_ms: None,
            thinking_expanded: None,
            group_overrides: Vec::new(),
        };
        let tc = msg.find_tool_for_result_mut("b", "Bash").unwrap();
        tc.output = Some("second".into());
        assert!(msg.parts.iter().any(|p| matches!(
            p,
            DisplayPart::Tool(t) if t.id == "b" && t.output.as_deref() == Some("second")
        )));
        assert!(msg.parts.iter().any(|p| matches!(
            p,
            DisplayPart::Tool(t) if t.id == "a" && t.output.is_none()
        )));
    }

    #[tokio::test]
    async fn ctrl_b_quits_without_interrupting_when_detach_enabled() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        use futures::FutureExt;
        use std::sync::Arc;

        let (client_transport, server_transport) =
            kkagent_rpc::transport::memory::create_memory_pair();
        let (event_tx, event_rx) = tokio::sync::mpsc::channel(16);
        let rpc = kkagent_rpc::RpcClient::new(client_transport, event_tx);
        let client = kkagent_client::KkagentClient::new(rpc, event_rx);
        let (interrupt_tx, mut interrupt_rx) = tokio::sync::mpsc::unbounded_channel();
        let handler: kkagent_rpc::server::RequestHandler =
            Arc::new(move |_id, method, params, _event_tx| {
                let interrupt_tx = interrupt_tx.clone();
                async move {
                    match method.as_str() {
                        "session.interrupt" => {
                            interrupt_tx.send(params.unwrap()).unwrap();
                            Ok(serde_json::json!({"ok": true}))
                        }
                        "session.set_prompt_queue" => Ok(serde_json::json!({"ok": true})),
                        "usage.history" => Ok(serde_json::json!({"days": 30, "available": false})),
                        other => panic!("unexpected RPC method: {other}"),
                    }
                }
                .boxed()
            });
        tokio::spawn(async move {
            kkagent_rpc::RpcServer::new(handler)
                .serve(server_transport)
                .await;
        });

        let mut app = TuiApp::new(AppConfig::default(), client);
        app.set_allows_background_detach(true);
        app.state.session_id = Some("running".into());
        app.state.status = SessionStatus::Thinking;
        app.state.mode = AppMode::Normal;

        app.handle_key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL))
            .await
            .unwrap();

        assert!(app.state.should_quit);
        assert!(
            interrupt_rx.try_recv().is_err(),
            "Ctrl+B must not interrupt the in-flight turn"
        );
    }

    #[tokio::test]
    async fn ctrl_c_while_busy_opens_quit_confirm_without_interrupt() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        use futures::FutureExt;
        use std::sync::Arc;

        let (client_transport, server_transport) =
            kkagent_rpc::transport::memory::create_memory_pair();
        let (event_tx, event_rx) = tokio::sync::mpsc::channel(16);
        let rpc = kkagent_rpc::RpcClient::new(client_transport, event_tx);
        let client = kkagent_client::KkagentClient::new(rpc, event_rx);
        let (interrupt_tx, mut interrupt_rx) = tokio::sync::mpsc::unbounded_channel();
        let handler: kkagent_rpc::server::RequestHandler =
            Arc::new(move |_id, method, params, _event_tx| {
                let interrupt_tx = interrupt_tx.clone();
                async move {
                    match method.as_str() {
                        "session.interrupt" => {
                            interrupt_tx.send(params.unwrap()).unwrap();
                            Ok(serde_json::json!({"ok": true}))
                        }
                        "runtime.has_active_turns" => {
                            Ok(serde_json::json!({"active": true, "sessions": ["running"]}))
                        }
                        "session.set_prompt_queue" => Ok(serde_json::json!({"ok": true})),
                        "usage.history" => Ok(serde_json::json!({"days": 30, "available": false})),
                        other => panic!("unexpected RPC method: {other}"),
                    }
                }
                .boxed()
            });
        tokio::spawn(async move {
            kkagent_rpc::RpcServer::new(handler)
                .serve(server_transport)
                .await;
        });

        let mut app = TuiApp::new(AppConfig::default(), client);
        app.set_allows_background_detach(true);
        app.state.session_id = Some("running".into());
        app.state.status = SessionStatus::Thinking;

        app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL))
            .await
            .unwrap();
        assert!(app.state.quit_confirm);
        assert!(interrupt_rx.try_recv().is_err());

        app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL))
            .await
            .unwrap();
        assert!(app.state.quit_dialog.is_some());
        assert!(interrupt_rx.try_recv().is_err());
    }

    #[test]
    fn compensate_scroll_anchor_keeps_viewport_stable_on_bottom_growth() {
        let mut state = AppState::new(PermissionMode::Manual, false);

        // Simulate a 30-line transcript in a 10-line viewport.
        state.content_lines = 30;
        state.viewport_height = 10;
        state.scroll_up = 10; // user scrolled up 10 lines from bottom
        state.follow_bottom = false;
        state.prev_content_lines = None;

        // Frame 1: first render after switch — should record height, not
        // compensate (delta unknown).
        state.compensate_scroll_anchor(30);
        assert_eq!(
            state.scroll_up, 10,
            "first frame should not compensate when prev is None"
        );

        // Frame 2: 5 new lines stream in at the bottom.
        // Without compensation, scroll_up stays 10 and the viewport
        // drifts down by 5. With compensation, scroll_up grows to 15.
        state.compensate_scroll_anchor(35);
        assert_eq!(
            state.scroll_up, 15,
            "scroll_up should grow by the content delta to anchor the view"
        );

        // Frame 3: another 3 lines stream in.
        state.compensate_scroll_anchor(38);
        assert_eq!(state.scroll_up, 18);

        // Frame 4: content shrinks (e.g. a message collapsed) — scroll_up
        // should decrease too, clamped at 0.
        state.compensate_scroll_anchor(20);
        assert_eq!(
            state.scroll_up, 0,
            "scroll_up should decrease when content shrinks"
        );
    }

    #[test]
    fn compensate_scroll_anchor_skipped_when_following_bottom() {
        let mut state = AppState::new(PermissionMode::Manual, false);
        state.content_lines = 30;
        state.viewport_height = 10;
        state.scroll_up = 0;
        state.follow_bottom = true;
        state.prev_content_lines = Some(30);

        // Even though content grew by 5, follow_bottom means we stay
        // pinned to the latest — compensate should NOT touch scroll_up.
        state.compensate_scroll_anchor(35);
        assert_eq!(
            state.scroll_up, 0,
            "follow_bottom should bypass compensation"
        );
        // prev_content_lines still updated for continuity.
        assert_eq!(state.prev_content_lines, Some(35));
    }

    #[test]
    fn summarize_tool_input_lists_batch_targets() {
        assert_eq!(
            summarize_tool_input(&serde_json::json!({"files": [{"path": "a.rs"}, "b.rs"]})),
            "a.rs, b.rs"
        );
        assert_eq!(
            summarize_tool_input(&serde_json::json!({"pattern": "x", "paths": ["src", "docs"]})),
            "x"
        );
        assert_eq!(
            summarize_tool_input(&serde_json::json!({"paths": ["src", "docs"]})),
            "src, docs"
        );
    }

    #[test]
    fn summarize_tool_input_null_renders_empty_not_literal_null() {
        use serde_json::json;
        // ACP-delegated tool cards carry `input: null`; the summary used to
        // fall through to serde serialization and produce the string "null",
        // showing up as chips like "Read File null".
        assert_eq!(summarize_tool_input(&serde_json::Value::Null), "");
        assert_eq!(summarize_tool_input(&json!({})), "");
        assert_eq!(summarize_tool_input(&json!([])), "");
        // Non-empty payloads keep the JSON fallback.
        assert_eq!(
            summarize_tool_input(&json!({"custom": 1})),
            r#"{"custom":1}"#
        );
        // Known keys still win.
        assert_eq!(
            summarize_tool_input(&json!({"path": "src/main.rs"})),
            "src/main.rs"
        );
    }

    #[test]
    fn compensate_scroll_anchor_clamps_when_content_shrinks_below_viewport() {
        let mut state = AppState::new(PermissionMode::Manual, false);
        state.content_lines = 30;
        state.viewport_height = 10;
        state.scroll_up = 20; // at max (30 - 10)
        state.follow_bottom = false;
        state.prev_content_lines = Some(30);

        // Content shrinks drastically (e.g. messages collapsed) — delta is
        // -25, scroll_up would go to -5, clamped to 0. Max is 0 (5 - 10).
        state.compensate_scroll_anchor(5);
        assert_eq!(
            state.scroll_up, 0,
            "scroll_up should be clamped to 0 when content fits in viewport"
        );
    }

    #[test]
    fn compensate_scroll_anchor_saturates_instead_of_truncating() {
        let mut state = AppState::new(PermissionMode::Manual, false);
        state.viewport_height = 1;
        // Extreme-but-legal values: scroll_up near u16::MAX with growth delta.
        // Old i32->u16 cast would wrap 65540 -> 4; saturation must clamp.
        state.scroll_up = u16::MAX - 5;
        state.follow_bottom = false;
        state.prev_content_lines = Some(u16::MAX - 10);

        // Growth of 10 lines saturates at u16::MAX, then the max-scroll clamp
        // lands at u16::MAX - 1 (content minus the 1-line viewport).
        state.compensate_scroll_anchor(u16::MAX);
        assert_eq!(
            state.scroll_up,
            u16::MAX - 1,
            "growth near u16::MAX must saturate, not wrap to a small value"
        );
    }

    #[tokio::test]
    async fn new_session_resets_context_and_usage_stats() {
        use futures::FutureExt;

        let (client_transport, server_transport) =
            kkagent_rpc::transport::memory::create_memory_pair();
        let (event_tx, event_rx) = tokio::sync::mpsc::channel(16);
        let rpc = kkagent_rpc::RpcClient::new(client_transport, event_tx);
        let client = kkagent_client::KkagentClient::new(rpc, event_rx);
        let handler: kkagent_rpc::server::RequestHandler =
            Arc::new(move |_id, method, _params, _event_tx| {
                async move {
                    match method.as_str() {
                        "sessions.create" => Ok(serde_json::json!({"session_id": "fresh"})),
                        "sessions.list" => Ok(serde_json::json!({"sessions": []})),
                        "usage.history" => Ok(serde_json::json!({"days": 30, "available": false})),
                        other => panic!("unexpected RPC method: {other}"),
                    }
                }
                .boxed()
            });
        tokio::spawn(async move {
            kkagent_rpc::RpcServer::new(handler)
                .serve(server_transport)
                .await;
        });

        let mut app = TuiApp::new(AppConfig::default(), client);
        app.state.session_id = Some("old".into());
        app.state.tab_strip.ensure_active("old", "old");
        // Simulate an active session that already burned context: the footer
        // indicator reads these fields, so a stale value here reproduces the
        // "new session still shows the old context meter" bug.
        app.state.approx_tokens = 12345;
        app.state.tokens_at_turn_start = 12000;
        app.state.usage_session = SessionUsageTotals {
            input_tokens: 1000,
            output_tokens: 500,
            cache_creation_tokens: 200,
            cache_read_tokens: 800,
            steps: 3,
            turns: 2,
            input_includes_cache: None,
        };
        app.state.usage_turns.push(crate::app::TurnUsageSample {
            model: None,
            input_tokens: 500,
            output_tokens: 250,
            cache_creation_tokens: 100,
            cache_read_tokens: 400,
            input_includes_cache: None,
            duration_ms: 1_500,
        });
        app.state.last_step_usage = Some(kkagent_protocol::TokenUsage {
            input_tokens: 1,
            output_tokens: 1,
            cache_creation_input_tokens: 0,
            cache_read_input_tokens: 0,
            input_includes_cache: None,
        });
        app.state.context_breakdown = Some(kkagent_protocol::ContextBreakdownInfo::default());

        app.handle_slash_command("/new").await.unwrap();

        assert_eq!(app.state.session_id.as_deref(), Some("fresh"));
        assert_eq!(
            app.state.approx_tokens, 0,
            "context indicator must reset for the new session"
        );
        assert_eq!(app.state.tokens_at_turn_start, 0);
        assert_eq!(app.state.usage_session, SessionUsageTotals::default());
        assert!(app.state.usage_turns.is_empty());
        assert!(app.state.last_step_usage.is_none());
        assert!(app.state.context_breakdown.is_none());
    }

    /// Local config with a `test/model` default (128k window) that a server
    /// answer is expected to override.
    fn config_with_default_model() -> AppConfig {
        let mut config = AppConfig::default();
        config.providers.insert(
            "test".into(),
            serde_json::from_value(serde_json::json!({
                "type": "openai-chat", "api_key": "test", "base_url": "http://127.0.0.1:9"
            }))
            .unwrap(),
        );
        config.models.insert(
            "test/model".into(),
            serde_json::from_value(serde_json::json!({
                "provider": "test", "model": "test-model", "max_context_size": 128000,
                "max_output_size": 1000, "capabilities": ["tool_use"]
            }))
            .unwrap(),
        );
        config.default_model = Some("test/model".into());
        config
    }

    /// `workspace.git_status` result is adopted into the footer badge, and a
    /// reply saying "not a repo" clears it rather than showing a stale branch.
    #[tokio::test]
    async fn git_status_reply_drives_the_footer_badge() {
        let mut app = test_tui_app();
        app.state.working_dir = std::path::PathBuf::from("/repo");
        app.state.git_badge_workspace = Some(std::path::PathBuf::from("/repo"));

        app.apply_git_status(Some(serde_json::json!({
            "repo": true, "branch": "main", "dirty": true, "ahead": 2, "behind": 1,
        })));
        let badge = app.state.git_badge.as_ref().expect("badge");
        assert_eq!(badge.render().unwrap(), "git:main*↑2↓1");

        // Not a work tree (or Git metadata blocked by trust) hides it.
        app.apply_git_status(Some(serde_json::json!({"repo": false, "blocked": true})));
        assert!(app.state.git_badge.is_none());
    }

    /// The footer sandbox badge comes from `runtime.status`, not from the
    /// TUI's own config: in `--connect` / SSH mode the session is confined by
    /// the server's sandbox, and `auto` resolves per platform.
    #[tokio::test]
    async fn runtime_status_reply_drives_the_sandbox_mode() {
        let mut app = test_tui_app();
        assert!(app.state.sandbox_mode.is_none());

        app.apply_runtime_status(&serde_json::json!({
            "version": "0.6.8",
            "alive": true,
            "sandbox": {"mode": "workspace", "network": false},
        }));
        assert_eq!(app.state.sandbox_mode.as_deref(), Some("workspace"));

        // A later reload that lowers the mode is reflected.
        app.apply_runtime_status(&serde_json::json!({
            "sandbox": {"mode": "disabled", "network": true},
        }));
        assert_eq!(app.state.sandbox_mode.as_deref(), Some("disabled"));

        // An older server that reports no sandbox leaves the last known value.
        app.apply_runtime_status(&serde_json::json!({"alive": true}));
        assert_eq!(app.state.sandbox_mode.as_deref(), Some("disabled"));
        app.apply_runtime_status(&serde_json::json!({"sandbox": {"mode": ""}}));
        assert_eq!(app.state.sandbox_mode.as_deref(), Some("disabled"));
    }

    /// In remote-workspace mode the TUI answers to a local bridge server:
    /// `runtime.status` describes the bridge, while the sandbox that confines
    /// the session comes from the remote config snapshot. The bridge's answer
    /// must not overwrite it.
    #[tokio::test]
    async fn runtime_status_is_ignored_for_remote_workspaces() {
        let mut app = test_tui_app();
        app.set_remote_connection(true);
        // The remote snapshot already reported its mode.
        app.adopt_config_snapshot(&serde_json::json!({
            "models": {},
            "providers": {},
            "sandbox_mode": "workspace",
        }));
        assert_eq!(app.state.sandbox_mode.as_deref(), Some("workspace"));

        // A local-bridge answer must not clobber it.
        app.apply_runtime_status(&serde_json::json!({
            "sandbox": {"mode": "disabled", "network": true},
        }));
        assert_eq!(
            app.state.sandbox_mode.as_deref(),
            Some("workspace"),
            "the remote server's sandbox wins over the local bridge's"
        );
    }

    /// A workspace switch drops the previous repository's badge immediately:
    /// the footer must not show another repo's branch while the new poll is in
    /// flight.
    #[tokio::test]
    async fn git_status_poll_clears_the_badge_on_workspace_switch() {
        let mut app = test_tui_app();
        app.state.working_dir = std::path::PathBuf::from("/old");
        app.state.git_badge_workspace = Some(std::path::PathBuf::from("/old"));
        app.state.git_badge = crate::git_badge::GitBadge::from_rpc(&serde_json::json!({
            "repo": true, "branch": "old", "dirty": false,
        }));

        app.state.working_dir = std::path::PathBuf::from("/new");
        app.enqueue_git_status_poll();

        assert!(app.state.git_badge.is_none(), "stale badge dropped");
        assert_eq!(
            app.state.git_badge_workspace.as_deref(),
            Some(std::path::Path::new("/new"))
        );
    }

    /// Stub server whose `session.set_permission_mode` fails, to prove a
    /// transient RPC error cannot take the TUI down or leave the footer ahead
    /// of the server.
    fn app_with_failing_permission_server() -> TuiApp {
        use futures::FutureExt;
        let (client_transport, server_transport) =
            kkagent_rpc::transport::memory::create_memory_pair();
        let (event_tx, event_rx) = tokio::sync::mpsc::channel(16);
        let rpc = kkagent_rpc::RpcClient::new(client_transport, event_tx);
        let client = kkagent_client::KkagentClient::new(rpc, event_rx);
        let handler: kkagent_rpc::server::RequestHandler =
            Arc::new(move |_id, method, _params, _event_tx| {
                async move {
                    match method.as_str() {
                        "session.set_permission_mode" => {
                            Err((-32000, "server refused permission change".into()))
                        }
                        other => Err((-32601, format!("unexpected RPC method: {other}"))),
                    }
                }
                .boxed()
            });
        tokio::spawn(async move {
            kkagent_rpc::RpcServer::new(handler)
                .serve(server_transport)
                .await;
        });
        let mut app = TuiApp::new(config_with_default_model(), client);
        app.state.session_id = Some("s".into());
        app.state.permission_mode = PermissionMode::Manual;
        app.state.status = SessionStatus::Idle;
        app
    }

    /// `/yolo` and `/auto` must go through the same rollback path as the
    /// permission picker: a refused RPC leaves the mode alone, says so, and
    /// the command itself still resolves `Ok` (nothing unwinds the main loop).
    #[tokio::test]
    async fn yolo_and_auto_roll_back_when_the_server_refuses() {
        for command in ["/yolo", "/auto"] {
            let mut app = app_with_failing_permission_server();

            let result = app.handle_slash_command(command).await;
            assert!(
                result.is_ok(),
                "{command} must not fail the TUI: {result:?}"
            );
            assert_eq!(
                app.state.permission_mode,
                PermissionMode::Manual,
                "{command}: the local mode must be rolled back"
            );
            let note = app.state.messages.last().expect("note").content.clone();
            assert!(
                note.contains("rolled back") && note.contains("server refused"),
                "{command}: {note}"
            );
        }
    }

    /// The permission picker and `/yolo` share one implementation: picking
    /// `yolo` while the server refuses must roll back exactly the same way.
    #[tokio::test]
    async fn permission_picker_and_slash_share_the_rollback_path() {
        let mut app = app_with_failing_permission_server();

        app.apply_permission_mode_id("yolo").await.unwrap();

        assert_eq!(app.state.permission_mode, PermissionMode::Manual);
        let note = app.state.messages.last().expect("note").content.clone();
        assert!(note.contains("rolled back"), "{note}");
    }

    /// A slash command whose RPC fails is reported in the transcript, not
    /// propagated out of `submit_input` (which would quit the TUI).
    #[tokio::test]
    async fn slash_command_rpc_failure_is_reported_not_fatal() {
        let mut app = app_with_failing_permission_server();
        app.state.input.set_text("/yolo".into());

        let result = app.submit_input().await;

        assert!(result.is_ok(), "submit must not fail: {result:?}");
        assert_eq!(app.state.permission_mode, PermissionMode::Manual);
        assert!(app
            .state
            .messages
            .iter()
            .any(|m| m.role == MessageRole::System && m.content.contains("rolled back")));
    }

    type ReloadCalls = Arc<std::sync::Mutex<Vec<(String, serde_json::Value)>>>;

    fn calls_named(calls: &ReloadCalls, method: &str) -> Vec<serde_json::Value> {
        calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(name, _)| name == method)
            .map(|(_, params)| params.clone())
            .collect()
    }

    /// Stub server that answers `config.reload` with `snapshot` (or an error
    /// when `snapshot` is None) and records the calls it saw.
    fn app_with_reload_server(snapshot: Option<serde_json::Value>) -> (TuiApp, ReloadCalls) {
        use futures::FutureExt;
        let (client_transport, server_transport) =
            kkagent_rpc::transport::memory::create_memory_pair();
        let (event_tx, event_rx) = tokio::sync::mpsc::channel(16);
        let rpc = kkagent_rpc::RpcClient::new(client_transport, event_tx);
        let client = kkagent_client::KkagentClient::new(rpc, event_rx);
        let calls: ReloadCalls = Arc::default();
        let recorded = calls.clone();
        let handler: kkagent_rpc::server::RequestHandler =
            Arc::new(move |_id, method, params, _event_tx| {
                recorded
                    .lock()
                    .unwrap()
                    .push((method.clone(), params.clone().unwrap_or_default()));
                let snapshot = snapshot.clone();
                async move {
                    match method.as_str() {
                        "config.reload" => match snapshot {
                            Some(value) => Ok(value),
                            None => Err((-32000, "Failed to parse config".into())),
                        },
                        "sessions.export_debug_bundle" => Ok(serde_json::json!({
                            "output_path": "/tmp/bundle.zip",
                            "manifest": {
                                "messageCount": 7,
                                "auditEventCount": 3,
                                "logLineCount": 2,
                                "files": ["transcript.json", "audit.jsonl"],
                                "missing": ["tool-results.json"],
                            },
                        })),
                        "sessions.export_markdown" => Ok(serde_json::json!({
                            "output_path": "/tmp/session.md",
                            "message_count": 12,
                        })),
                        other => Err((-32601, format!("unexpected RPC method: {other}"))),
                    }
                }
                .boxed()
            });
        tokio::spawn(async move {
            kkagent_rpc::RpcServer::new(handler)
                .serve(server_transport)
                .await;
        });
        let mut app = TuiApp::new(config_with_default_model(), client);
        app.state.session_id = Some("s".into());
        app.state.model_alias = Some("test/model".into());
        app.state.status = SessionStatus::Idle;
        (app, calls)
    }

    /// `/reload` adopts the server's (redacted) config snapshot. The TUI must
    /// not read `config.toml` itself: the server does the OAuth hydrate and can
    /// rewrite the file during a migration.
    #[tokio::test]
    async fn reload_adopts_the_server_config_snapshot() {
        let (mut app, calls) = app_with_reload_server(Some(serde_json::json!({
            "ok": true,
            "models": 1,
            "config": {
                "models": {
                    "server/model": {"provider": "server", "model": "m", "max_context_size": 64000}
                },
                "providers": {
                    "server": {
                        "type": "openai-chat",
                        "api_key": "<redacted>",
                        "base_url": "http://127.0.0.1:9"
                    }
                },
                "default_model": "server/model",
            },
        })));

        app.handle_slash_command("/reload").await.unwrap();

        assert_eq!(calls_named(&calls, "config.reload").len(), 1);
        assert!(
            app.config.models.contains_key("server/model"),
            "the server's models replace the local copy: {:?}",
            app.config.models.keys().collect::<Vec<_>>()
        );
        assert!(
            !app.config.models.contains_key("test/model"),
            "the stale local model is gone"
        );
        assert_eq!(app.config.default_model.as_deref(), Some("server/model"));
        assert_eq!(
            app.config.providers["server"].api_key.as_deref(),
            Some("<redacted>"),
            "the TUI holds the placeholder, never the key"
        );
        assert!(app
            .state
            .messages
            .iter()
            .any(|m| m.content.contains("Config reloaded from disk")));
    }

    /// A failed server reload leaves the local config untouched and reports the
    /// error instead of silently applying a half-state.
    #[tokio::test]
    async fn reload_failure_keeps_the_local_config() {
        let (mut app, _calls) = app_with_reload_server(None);

        app.handle_slash_command("/reload").await.unwrap();

        assert!(
            app.config.models.contains_key("test/model"),
            "the previous config stays in place"
        );
        assert!(app
            .state
            .messages
            .iter()
            .any(|m| m.content.contains("Reload failed")));
    }

    /// `/export` asks the server for the debug bundle; the client only renders
    /// the manifest (it no longer opens the transcript DB itself).
    #[tokio::test]
    async fn export_slash_command_goes_through_the_server() {
        let (mut app, calls) = app_with_reload_server(None);

        app.handle_slash_command("/export").await.unwrap();

        assert_eq!(
            calls_named(&calls, "sessions.export_debug_bundle"),
            [serde_json::json!({"session_id": "s"})]
        );
        let note = app.state.messages.last().expect("note").content.clone();
        assert!(note.contains("/tmp/bundle.zip"), "{note}");
        assert!(note.contains("messages: Some(7)"), "{note}");
        assert!(note.contains("tool-results.json"), "{note}");
    }

    /// `/export-md` is a server RPC too, so the export is the full transcript
    /// rather than the client's display window.
    #[tokio::test]
    async fn export_md_slash_command_goes_through_the_server() {
        let (mut app, calls) = app_with_reload_server(None);

        app.handle_slash_command("/export-md").await.unwrap();

        assert_eq!(
            calls_named(&calls, "sessions.export_markdown"),
            [serde_json::json!({"session_id": "s"})]
        );
        let note = app.state.messages.last().expect("note").content.clone();
        assert!(note.contains("12 message(s)"), "{note}");
        assert!(note.contains("/tmp/session.md"), "{note}");
    }

    /// `sessions.create` reports the model, context window and effort the
    /// server resolved. A fresh session must adopt those instead of sizing the
    /// context ring (and naming the model) from the client's own config copy.
    #[tokio::test]
    async fn new_session_adopts_server_resolved_model_and_context_window() {
        use futures::FutureExt;

        let (client_transport, server_transport) =
            kkagent_rpc::transport::memory::create_memory_pair();
        let (event_tx, event_rx) = tokio::sync::mpsc::channel(16);
        let rpc = kkagent_rpc::RpcClient::new(client_transport, event_tx);
        let client = kkagent_client::KkagentClient::new(rpc, event_rx);
        let handler: kkagent_rpc::server::RequestHandler =
            Arc::new(move |_id, method, _params, _event_tx| {
                async move {
                    match method.as_str() {
                        "sessions.create" => Ok(serde_json::json!({
                            "session_id": "fresh",
                            "model": "server/model",
                            "thinking_effort": "high",
                            "context_window": 64_000,
                        })),
                        "sessions.list" => Ok(serde_json::json!({"sessions": []})),
                        "usage.history" => Ok(serde_json::json!({"days": 30, "available": false})),
                        other => panic!("unexpected RPC method: {other}"),
                    }
                }
                .boxed()
            });
        tokio::spawn(async move {
            kkagent_rpc::RpcServer::new(handler)
                .serve(server_transport)
                .await;
        });

        // Local config names a different default model with a different
        // window; the server's answer must win.
        let config = config_with_default_model();
        let mut app = TuiApp::new(config, client);
        app.state.session_id = Some("old".into());
        app.state.tab_strip.ensure_active("old", "old");

        app.handle_slash_command("/new").await.unwrap();

        assert_eq!(app.state.session_id.as_deref(), Some("fresh"));
        assert_eq!(
            app.state.model_alias.as_deref(),
            Some("server/model"),
            "the server's model, not the local config default"
        );
        assert_eq!(
            app.state.context_window,
            Some(64_000),
            "the server's window, not the local config's 128000"
        );
        assert_eq!(app.state.thinking_effort.as_deref(), Some("high"));
    }

    /// A server that predates the `model` field still gets the local config
    /// default, so older standalone servers keep working.
    #[tokio::test]
    async fn new_session_falls_back_to_the_config_default_model() {
        use futures::FutureExt;

        let (client_transport, server_transport) =
            kkagent_rpc::transport::memory::create_memory_pair();
        let (event_tx, event_rx) = tokio::sync::mpsc::channel(16);
        let rpc = kkagent_rpc::RpcClient::new(client_transport, event_tx);
        let client = kkagent_client::KkagentClient::new(rpc, event_rx);
        let handler: kkagent_rpc::server::RequestHandler =
            Arc::new(move |_id, method, _params, _event_tx| {
                async move {
                    match method.as_str() {
                        "sessions.create" => Ok(serde_json::json!({"session_id": "fresh"})),
                        "sessions.list" => Ok(serde_json::json!({"sessions": []})),
                        "usage.history" => Ok(serde_json::json!({"days": 30, "available": false})),
                        other => panic!("unexpected RPC method: {other}"),
                    }
                }
                .boxed()
            });
        tokio::spawn(async move {
            kkagent_rpc::RpcServer::new(handler)
                .serve(server_transport)
                .await;
        });

        let config = config_with_default_model();
        let mut app = TuiApp::new(config, client);
        app.state.session_id = Some("old".into());
        app.state.tab_strip.ensure_active("old", "old");

        app.handle_slash_command("/new").await.unwrap();

        assert_eq!(app.state.model_alias.as_deref(), Some("test/model"));
        assert_eq!(app.state.context_window, None);
    }

    /// Compaction rewrites the history, so the last LLM call's measurement no
    /// longer describes the context. The TUI clears it and shows "unknown"
    /// until the next call reports — it does not estimate tokens itself.
    #[tokio::test]
    async fn compact_completed_drops_the_stale_context_measurement() {
        let (client_transport, server_transport) =
            kkagent_rpc::transport::memory::create_memory_pair();
        let (event_tx, event_rx) = tokio::sync::mpsc::channel(16);
        let rpc = kkagent_rpc::RpcClient::new(client_transport, event_tx);
        let client = kkagent_client::KkagentClient::new(rpc, event_rx);
        let handler: kkagent_rpc::server::RequestHandler = {
            use futures::FutureExt;
            Arc::new(|_id, _method, _params, _event_tx| {
                async move { Err::<serde_json::Value, _>((-32000, "unused".into())) }.boxed()
            })
        };
        tokio::spawn(async move {
            kkagent_rpc::RpcServer::new(handler)
                .serve(server_transport)
                .await;
        });
        let mut app = TuiApp::new(AppConfig::default(), client);
        app.state.session_id = Some("s".into());
        // Stale pre-compaction usage from the last LLM call: the footer
        // context indicator must not keep showing this after compact.
        app.state.approx_tokens = 123_456;

        // Compacted transcript: one kept user message with short text.
        let messages = vec![serde_json::json!({
            "role": "user",
            "content": [{"type": "text", "text": "kept after compact"}],
        })];

        app.handle_server_event(Frame::Event {
            event: "agent".into(),
            scope: None,
            data: serde_json::to_value(AgentEvent::CompactCompleted {
                session_id: "s".into(),
                deleted: 9,
                kept_user_message_count: 1,
                messages,
                error: None,
                archive_session_id: None,
                pre_compaction_messages: None,
            })
            .unwrap(),
        });

        // No provider measurement describes the rewritten history, and the TUI
        // does not estimate: the number is cleared, not guessed.
        assert_eq!(
            app.state.approx_tokens, 0,
            "compact must drop the stale pre-compaction measurement, not re-guess it"
        );
    }

    #[tokio::test]
    async fn undo_turns_drops_the_stale_context_measurement() {
        let (client_transport, server_transport) =
            kkagent_rpc::transport::memory::create_memory_pair();
        let (event_tx, event_rx) = tokio::sync::mpsc::channel(16);
        let rpc = kkagent_rpc::RpcClient::new(client_transport, event_tx);
        let client = kkagent_client::KkagentClient::new(rpc, event_rx);
        // session.undo returns the surviving transcript.
        let response = serde_json::json!({
            "undone": 2,
            "messages": [{
                "role": "user",
                "content": [{"type": "text", "text": "kept after undo"}],
            }],
        });
        let handler: kkagent_rpc::server::RequestHandler = {
            use futures::FutureExt;
            Arc::new(move |_id, method, _params, _event_tx| {
                assert_eq!(method, "session.undo");
                let response = response.clone();
                async move { Ok(response) }.boxed()
            })
        };
        tokio::spawn(async move {
            kkagent_rpc::RpcServer::new(handler)
                .serve(server_transport)
                .await;
        });
        let mut app = TuiApp::new(AppConfig::default(), client);
        app.state.session_id = Some("s".into());
        app.state.status = SessionStatus::Idle;
        // Stale pre-undo usage: undo must not keep showing this.
        app.state.approx_tokens = 98_765;

        app.undo_turns(2).await.unwrap();

        assert_eq!(
            app.state.approx_tokens, 0,
            "undo must drop the stale pre-undo measurement, not re-guess it"
        );
    }

    #[test]
    fn restore_runtime_state_recovers_last_step_usage() {
        let mut state = AppState::new(PermissionMode::Manual, false);
        state.last_step_usage = Some(kkagent_protocol::TokenUsage {
            input_tokens: 1,
            output_tokens: 1,
            cache_creation_input_tokens: 0,
            cache_read_input_tokens: 0,
            input_includes_cache: None,
        });
        let captured = SessionRuntimeState::capture(&state);

        // Emulate switching to another session (stats reset)…
        state.reset_context_usage_stats();
        assert!(state.last_step_usage.is_none());
        // …and coming back: the captured snapshot must restore it.
        captured.restore(&mut state);
        assert!(state.last_step_usage.is_some());
    }

    #[tokio::test]
    async fn thinking_duration_is_recorded_when_the_block_is_flushed() {
        let mut app = test_tui_app();
        app.state.session_id = Some("session-thinking".into());
        app.handle_server_event(agent_event_frame(AgentEvent::TurnStart {
            session_id: "session-thinking".into(),
        }));
        app.handle_server_event(agent_event_frame(AgentEvent::ThinkingDelta {
            session_id: "session-thinking".into(),
            text: "**Plan**\nfirst".into(),
        }));
        assert!(app.state.thinking_started_at.is_some());
        // Pretend the block has been streaming for 5s.
        app.state.thinking_started_at = std::time::Instant::now()
            .checked_sub(std::time::Duration::from_secs(5))
            .or(app.state.thinking_started_at);
        app.handle_server_event(agent_event_frame(AgentEvent::ThinkingDelta {
            session_id: "session-thinking".into(),
            text: "\nsecond".into(),
        }));
        assert!(
            app.state
                .thinking_started_at
                .is_some_and(|started| started.elapsed().as_secs() >= 5),
            "later deltas must not restart the clock"
        );

        app.handle_server_event(agent_event_frame(AgentEvent::MessageDelta {
            session_id: "session-thinking".into(),
            text: "answer".into(),
        }));
        let message = app.state.messages.last().unwrap();
        assert_eq!(message.thinking.as_deref(), Some("**Plan**\nfirst\nsecond"));
        assert!(message.thinking_ms.is_some_and(|ms| ms >= 5_000));
        assert!(app.state.thinking_started_at.is_none());
        assert!(app.state.thinking_text.is_empty());

        // A second thinking block in the same message adds to the total.
        app.handle_server_event(agent_event_frame(AgentEvent::ThinkingDelta {
            session_id: "session-thinking".into(),
            text: "again".into(),
        }));
        app.state.thinking_started_at = std::time::Instant::now()
            .checked_sub(std::time::Duration::from_secs(3))
            .or(app.state.thinking_started_at);
        app.handle_server_event(agent_event_frame(AgentEvent::ToolCall {
            session_id: "session-thinking".into(),
            tool_call_id: "tool-1".into(),
            tool_name: "Read".into(),
            input: serde_json::json!({}),
        }));
        let message = app.state.messages.last().unwrap();
        assert!(message.thinking.as_deref().unwrap().ends_with("again"));
        assert!(message.thinking_ms.is_some_and(|ms| ms >= 8_000));
    }

    #[tokio::test]
    async fn thinking_that_ends_the_turn_keeps_its_duration() {
        let mut app = test_tui_app();
        app.state.session_id = Some("session-thinking".into());
        app.handle_server_event(agent_event_frame(AgentEvent::TurnStart {
            session_id: "session-thinking".into(),
        }));
        app.handle_server_event(agent_event_frame(AgentEvent::ThinkingDelta {
            session_id: "session-thinking".into(),
            text: "only thoughts".into(),
        }));
        app.state.thinking_started_at = std::time::Instant::now()
            .checked_sub(std::time::Duration::from_secs(4))
            .or(app.state.thinking_started_at);
        app.handle_server_event(agent_event_frame(AgentEvent::TurnEnd {
            session_id: "session-thinking".into(),
        }));

        let message = app
            .state
            .messages
            .iter()
            .find(|message| message.thinking.is_some())
            .expect("thinking-only turn still produces a thinking block");
        assert!(message.thinking_ms.is_some_and(|ms| ms >= 4_000));
    }

    #[tokio::test]
    async fn clicking_a_thinking_summary_toggles_just_that_block() {
        let mut app = test_tui_app();
        for index in 0..2 {
            app.state.messages.push(DisplayMessage {
                role: MessageRole::Assistant,
                content: String::new(),
                thinking: Some(format!("thought {index}")),
                thinking_ms: None,
                thinking_expanded: None,
                group_overrides: Vec::new(),
                parts: Vec::new(),
                tool_calls: Vec::new(),
                delivery: crate::prompt_queue::DeliveryState::Sent,
                idempotency_key: None,
            });
        }
        app.state.tool_expand_hits = vec![
            ToolExpandHit {
                line: 3,
                target: ToolExpandTarget::Thinking { message: 0 },
            },
            ToolExpandHit {
                line: 9,
                target: ToolExpandTarget::Thinking { message: 1 },
            },
        ];

        // Collapsed by default → the click expands only the clicked block.
        assert!(app.toggle_clicked_tool_output(9));
        assert_eq!(app.state.messages[0].thinking_expanded, None);
        assert_eq!(app.state.messages[1].thinking_expanded, Some(true));
        assert!(app.toggle_clicked_tool_output(9));
        assert_eq!(app.state.messages[1].thinking_expanded, Some(false));

        // With the global Ctrl-O mode on, the first click collapses instead.
        app.toggle_tool_folding();
        assert!(app.state.tool_output_expanded);
        assert!(app.toggle_clicked_tool_output(3));
        assert_eq!(app.state.messages[0].thinking_expanded, Some(false));

        // Lines without a thinking summary are not hits.
        assert!(!app.toggle_clicked_tool_output(5));
    }

    fn assistant_with_tools(tools: Vec<DisplayToolCall>) -> DisplayMessage {
        DisplayMessage {
            role: MessageRole::Assistant,
            content: String::new(),
            thinking: Some("thought".into()),
            thinking_ms: None,
            thinking_expanded: None,
            group_overrides: Vec::new(),
            parts: tools.into_iter().map(DisplayPart::Tool).collect(),
            tool_calls: Vec::new(),
            delivery: crate::prompt_queue::DeliveryState::Sent,
            idempotency_key: None,
        }
    }

    fn plain_tool(name: &str) -> DisplayToolCall {
        DisplayToolCall {
            id: format!("id-{name}"),
            started_at: None,
            stopping: false,
            queued_behind: None,
            name: name.into(),
            input_summary: String::new(),
            output: Some("a\nb".into()),
            is_error: false,
            changes: Vec::new(),
            collapsed: true,
            user_overridden: false,
        }
    }

    #[tokio::test]
    async fn clicking_a_group_header_flips_exactly_that_group() {
        let mut app = test_tui_app();
        app.state
            .messages
            .push(assistant_with_tools(vec![plain_tool("Read")]));
        app.state.tool_expand_hits = vec![ToolExpandHit {
            line: 2,
            target: ToolExpandTarget::Group {
                message: 0,
                slot: 0,
                expanded: false,
            },
        }];
        assert!(app.toggle_clicked_tool_output(2));
        assert_eq!(app.state.messages[0].group_override(0), Some(true));

        // The next frame draws the header expanded, so the click flips it back.
        app.state.tool_expand_hits = vec![ToolExpandHit {
            line: 2,
            target: ToolExpandTarget::Group {
                message: 0,
                slot: 0,
                expanded: true,
            },
        }];
        assert!(app.toggle_clicked_tool_output(2));
        assert_eq!(app.state.messages[0].group_override(0), Some(false));
        assert_eq!(app.state.messages[0].group_overrides.len(), 1);
    }

    #[tokio::test]
    async fn clicking_a_tool_inside_a_history_toggles_only_that_tool() {
        let mut app = test_tui_app();
        let mut message = assistant_with_tools(Vec::new());
        message.parts = vec![DisplayPart::ToolHistory(ToolHistorySummary {
            tool_count: 2,
            duration_ms: 0,
            tokens: 0,
            expanded: true,
            user_overridden: false,
            tools: vec![plain_tool("Read"), plain_tool("Bash")],
        })];
        app.state.messages.push(message);
        app.state.tool_expand_hits = vec![ToolExpandHit {
            line: 4,
            target: ToolExpandTarget::HistoryTool {
                message: 0,
                part: 0,
                tool: 1,
            },
        }];
        assert!(app.toggle_clicked_tool_output(4));
        let history = match &app.state.messages[0].parts[0] {
            DisplayPart::ToolHistory(history) => history,
            _ => panic!("expected history"),
        };
        assert!(history.tools[0].collapsed && !history.tools[0].user_overridden);
        assert!(!history.tools[1].collapsed && history.tools[1].user_overridden);
        assert!(history.expanded, "the overview itself is untouched");
    }

    #[tokio::test]
    async fn ctrl_o_reaches_tools_inside_histories_but_keeps_clicked_ones() {
        let mut app = test_tui_app();
        let mut message = assistant_with_tools(Vec::new());
        let mut clicked = plain_tool("Bash");
        clicked.user_overridden = true; // collapsed on purpose
        message.parts = vec![DisplayPart::ToolHistory(ToolHistorySummary {
            tool_count: 2,
            duration_ms: 0,
            tokens: 0,
            expanded: false,
            user_overridden: false,
            tools: vec![plain_tool("Read"), clicked],
        })];
        app.state.messages.push(message);

        app.toggle_tool_folding();
        let history = match &app.state.messages[0].parts[0] {
            DisplayPart::ToolHistory(history) => history,
            _ => panic!("expected history"),
        };
        assert!(history.expanded);
        assert!(!history.tools[0].collapsed, "follows the global mode");
        assert!(
            history.tools[1].collapsed,
            "a clicked tool stays independent"
        );
    }

    #[test]
    fn session_runtime_state_carries_the_thinking_clock() {
        let mut state = AppState::new(PermissionMode::Manual, false);
        state.thinking_text = "buffered".into();
        let started = std::time::Instant::now();
        state.thinking_started_at = Some(started);
        let saved = SessionRuntimeState::capture(&state);
        state.thinking_text.clear();
        state.thinking_started_at = None;
        saved.restore(&mut state);
        assert_eq!(state.thinking_text, "buffered");
        assert_eq!(state.thinking_started_at, Some(started));
    }
}

#[cfg(test)]
mod context_picker_tests {
    use super::*;
    use futures::FutureExt;
    use serde_json::{json, Value};
    use std::sync::{Arc, Mutex};

    type Calls = Arc<Mutex<Vec<(String, Value)>>>;

    /// Stub server that answers `workspace.instructions` with `reply`.
    fn app_with_instructions_server(reply: Value) -> (TuiApp, Calls) {
        app_with_rpc_server("workspace.instructions", reply)
    }

    /// Stub server that answers exactly one RPC method with `reply`.
    fn app_with_rpc_server(method: &'static str, reply: Value) -> (TuiApp, Calls) {
        let (client_transport, server_transport) =
            kkagent_rpc::transport::memory::create_memory_pair();
        let (event_tx, event_rx) = tokio::sync::mpsc::channel(16);
        let rpc = kkagent_rpc::RpcClient::new(client_transport, event_tx);
        let client = kkagent_client::KkagentClient::new(rpc, event_rx);
        let calls: Calls = Arc::default();
        let recorded = calls.clone();
        let handler: kkagent_rpc::server::RequestHandler =
            Arc::new(move |_id, called, params, _event_tx| {
                recorded
                    .lock()
                    .unwrap()
                    .push((called.clone(), params.clone().unwrap_or_default()));
                let reply = reply.clone();
                async move {
                    if called == method {
                        Ok(reply)
                    } else {
                        Err((-32601, format!("unexpected RPC method: {called}")))
                    }
                }
                .boxed()
            });
        tokio::spawn(async move {
            kkagent_rpc::RpcServer::new(handler)
                .serve(server_transport)
                .await;
        });
        let mut config = AppConfig::default();
        config.providers.insert(
            "test".into(),
            serde_json::from_value(json!({
                "type": "openai-chat", "api_key": "test", "base_url": "http://127.0.0.1:9"
            }))
            .unwrap(),
        );
        config.models.insert(
            "test/model".into(),
            serde_json::from_value(json!({
                "provider": "test", "model": "test-model", "max_context_size": 128000,
                "max_output_size": 1000, "capabilities": ["tool_use"]
            }))
            .unwrap(),
        );
        config.default_model = Some("test/model".into());
        let mut app = TuiApp::new(config, client);
        app.state.session_id = Some("s".into());
        app.state.model_alias = Some("test/model".into());
        app.state.status = SessionStatus::Idle;
        (app, calls)
    }

    fn picker_detail(app: &TuiApp, id: &str) -> Option<String> {
        app.state
            .list_picker
            .as_ref()?
            .items
            .iter()
            .find(|item| item.id == id)
            .map(|item| item.detail.clone())
    }

    /// `/context` reports the instruction file the server says a session
    /// injects. The TUI must not scan the directory itself: it would use its
    /// own candidate list, and in `--connect` / SSH mode it would inspect a
    /// path that does not exist locally.
    #[tokio::test]
    async fn context_picker_asks_the_server_for_instruction_files() {
        let (mut app, calls) = app_with_instructions_server(json!({
            "workspace": "/remote/repo",
            "enabled": true,
            "files": [
                {"path": "/remote/repo/AGENTS.md", "name": "AGENTS.md", "readable": true,
                 "empty": true, "chars": 3, "truncated": false, "effective": false,
                 "note": "empty — skipped"},
                {"path": "/remote/repo/CLAUDE.md", "name": "CLAUDE.md", "readable": true,
                 "empty": false, "chars": 42, "truncated": false, "effective": true,
                 "note": null}
            ]
        }));
        app.state.working_dir = std::path::PathBuf::from("/remote/repo");

        app.handle_slash_command("/context").await.unwrap();

        let asked = calls.lock().unwrap().clone();
        let (method, params) = asked
            .iter()
            .find(|(method, _)| method == "workspace.instructions")
            .expect("must ask the server");
        assert_eq!(method, "workspace.instructions");
        assert_eq!(params["workspace"], json!("/remote/repo"));
        // Rows come straight from the reply, including why one is not used.
        assert_eq!(
            picker_detail(&app, "/remote/repo/AGENTS.md").as_deref(),
            Some("empty — skipped · 3 chars")
        );
        assert_eq!(
            picker_detail(&app, "/remote/repo/CLAUDE.md").as_deref(),
            Some("effective · 42 chars")
        );
    }

    /// A pasted image is stored by the server. The TUI used to create
    /// `<workspace>/.kkagent/attachments/` and write the PNG itself — a client
    /// write into the workspace that skipped the server's path checks and, in
    /// `--connect` / SSH mode, left the file on the wrong machine.
    #[tokio::test]
    async fn a_pasted_image_is_stored_by_the_server() {
        let (mut app, calls) = app_with_rpc_server(
            "workspace.save_attachment",
            json!({"path": ".kkagent/attachments/abc.png", "bytes": 68}),
        );
        app.set_remote_workspace(Some("host:/srv/repo".into()));

        let path = app.store_attachment(b"not-real-png-bytes").await.unwrap();
        assert_eq!(path, ".kkagent/attachments/abc.png");

        let asked = calls.lock().unwrap().clone();
        let (method, params) = asked
            .iter()
            .find(|(method, _)| method == "workspace.save_attachment")
            .expect("must ask the server to store the attachment");
        assert_eq!(method, "workspace.save_attachment");
        assert_eq!(
            params["workspace"],
            json!("host:/srv/repo"),
            "the workspace key routes the call to the owning server"
        );
        use base64::Engine as _;
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(params["data"].as_str().expect("data"))
            .unwrap();
        assert_eq!(decoded, b"not-real-png-bytes", "the bytes ride in `data`");
    }

    /// A reply without a path is an error, not a silently empty attachment.
    #[tokio::test]
    async fn an_attachment_reply_without_a_path_is_an_error() {
        let (mut app, _calls) = app_with_rpc_server("workspace.save_attachment", json!({}));
        assert!(app.store_attachment(b"x").await.is_err());
    }

    /// `/doctor` reports the server's checks. The TUI used to read the config
    /// file and judge a local copy — the client's machine, not the one running
    /// the session, and a second copy of `kkagent doctor`.
    #[tokio::test]
    async fn doctor_picker_shows_the_servers_report() {
        let (mut app, calls) = app_with_rpc_server(
            "runtime.doctor",
            json!({
                "healthy": false,
                "summary": {"passed": 9, "warnings": 1, "failures": 1},
                "checks": [
                    {"name": "config", "status": "ok",
                     "message": "/srv/kkagent/config.toml is valid", "fix": null},
                    {"name": "mcp:db", "status": "fail",
                     "message": "url must start with http:// or https://",
                     "fix": "set url to start with http:// or https://"},
                    {"name": "rg", "status": "warn", "message": "not found on PATH",
                     "fix": "install rg for the best coding-agent experience"}
                ]
            }),
        );

        app.handle_slash_command("/doctor").await.unwrap();

        let asked = calls.lock().unwrap().clone();
        let (method, _) = asked
            .iter()
            .find(|(method, _)| method == "runtime.doctor")
            .expect("must ask the server");
        assert_eq!(method, "runtime.doctor");
        // Rows come straight from the server's report, including the fix hint.
        assert_eq!(
            picker_detail(&app, "config").as_deref(),
            Some("/srv/kkagent/config.toml is valid")
        );
        assert_eq!(
            picker_detail(&app, "mcp:db").as_deref(),
            Some("url must start with http:// or https:// — fix: set url to start with http:// or https://")
        );
        assert!(picker_detail(&app, "summary")
            .as_deref()
            .unwrap_or_default()
            .contains("9 passed · 1 warnings · 1 failures"));
    }

    /// A server that cannot run the checks says so — the TUI does not fill the
    /// gap with its own local guesses.
    #[tokio::test]
    async fn doctor_picker_surfaces_an_unavailable_server() {
        // This stub only knows another method, so `runtime.doctor` fails.
        let (mut app, _calls) = app_with_rpc_server("some.other.method", json!({}));

        app.handle_slash_command("/doctor").await.unwrap();

        let items = &app.state.list_picker.as_ref().unwrap().items;
        assert!(
            items.iter().any(|item| item.label == "Doctor unavailable"),
            "{items:?}"
        );
    }

    /// `/context` shows the server's context breakdown instead of estimating
    /// one from the display transcript — a chars/4 guess used to disagree with
    /// `/usage`, which reads the same server numbers.
    #[tokio::test]
    async fn context_picker_shows_the_server_breakdown_not_a_local_guess() {
        let (mut app, _calls) = app_with_instructions_server(json!({
            "workspace": "/w", "enabled": true, "files": []
        }));
        app.state.working_dir = std::path::PathBuf::from("/w");
        app.state.context_window = Some(100_000);
        app.state.context_breakdown = Some(kkagent_protocol::ContextBreakdownInfo {
            system: 1_500,
            conversation: 4_000,
            tools: 2_000,
            media: 500,
            reserved_output: 8_192,
            estimated: true,
        });

        app.handle_slash_command("/context").await.unwrap();

        assert_eq!(
            picker_detail(&app, "bd-system").as_deref(),
            Some("1500 tok")
        );
        assert_eq!(picker_detail(&app, "bd-conv").as_deref(), Some("4000 tok"));
        assert_eq!(
            picker_detail(&app, "bd-remain").as_deref(),
            Some("83808 · window 100000")
        );
        let labels: Vec<String> = app
            .state
            .list_picker
            .as_ref()
            .unwrap()
            .items
            .iter()
            .map(|item| item.label.clone())
            .collect();
        assert!(
            labels.iter().any(|label| label == "system (est.)"),
            "the server marks the estimate, so the row says so: {labels:?}"
        );
    }

    /// Before the server has reported a breakdown, `/context` says so instead
    /// of inventing numbers.
    #[tokio::test]
    async fn context_picker_waits_for_the_breakdown_instead_of_estimating() {
        let (mut app, _calls) = app_with_instructions_server(json!({
            "workspace": "/w", "enabled": false, "files": []
        }));
        app.state.working_dir = std::path::PathBuf::from("/w");
        app.state.context_window = Some(64_000);

        app.handle_slash_command("/context").await.unwrap();

        let picker = app.state.list_picker.as_ref().expect("picker");
        assert!(
            picker
                .items
                .iter()
                .all(|item| !item.id.starts_with("bd-conv")),
            "no locally estimated breakdown rows"
        );
        assert_eq!(
            picker_detail(&app, "bd-pending").as_deref(),
            Some("not reported yet · window 64000")
        );
        // A config that switched instructions off says so rather than looking
        // like a workspace with no instruction file.
        assert_eq!(
            picker_detail(&app, "none").as_deref(),
            Some("[extensions] load_project_instructions is off — no instruction file is injected")
        );
    }
}

#[cfg(test)]
mod acp_model_tests {
    use super::*;
    use futures::FutureExt;
    use serde_json::{json, Value};
    use std::sync::{Arc, Mutex};

    type Calls = Arc<Mutex<Vec<(String, Value)>>>;

    const CURSOR: &str = "acp:kk-cursor-agent.cursor";

    /// A `plugins.list` result as the server sends it: snake_case keys.
    fn plugins_list() -> Value {
        json!({"plugins": [
            {
                "name": "kk-cursor-agent",
                "enabled": true,
                "slash_commands": [{"name": "ask", "description": "Ask", "promptTemplate": "{{args}}"}],
                "acp_agents": [{
                    "id": "kk-cursor-agent.cursor",
                    "agent": "cursor",
                    "name": "cursor",
                    "description": "Cursor CLI agent driven over ACP"
                }]
            },
            {
                "name": "off-plugin",
                "enabled": false,
                "slash_commands": [],
                "acp_agents": [{"id": "off-plugin.gone", "agent": "gone", "name": "gone", "description": ""}]
            },
            {"name": "plain-plugin", "enabled": true, "slash_commands": [], "acp_agents": []}
        ]})
    }

    fn config_with_a_model() -> AppConfig {
        let mut config = AppConfig::default();
        config.providers.insert(
            "test".into(),
            serde_json::from_value(json!({
                "type": "openai-chat", "api_key": "test", "base_url": "http://127.0.0.1:9"
            }))
            .unwrap(),
        );
        config.models.insert(
            "test/model".into(),
            serde_json::from_value(json!({
                "provider": "test", "model": "test-model", "max_context_size": 128000,
                "max_output_size": 1000, "capabilities": ["tool_use"]
            }))
            .unwrap(),
        );
        config
    }

    /// A TUI wired to a stub server that answers `plugins`, accepts the model
    /// / fallback / steer calls, replies to `session.undo` with `undo` and
    /// records every call.
    fn app_with_server(plugins: Value, undo: Value) -> (TuiApp, Calls) {
        let (client_transport, server_transport) =
            kkagent_rpc::transport::memory::create_memory_pair();
        let (event_tx, event_rx) = tokio::sync::mpsc::channel(16);
        let rpc = kkagent_rpc::RpcClient::new(client_transport, event_tx);
        let client = kkagent_client::KkagentClient::new(rpc, event_rx);
        let calls: Calls = Arc::default();
        let recorded = calls.clone();
        let handler: kkagent_rpc::server::RequestHandler =
            Arc::new(move |_id, method, params, _event_tx| {
                recorded
                    .lock()
                    .unwrap()
                    .push((method.clone(), params.clone().unwrap_or_default()));
                let (plugins, undo) = (plugins.clone(), undo.clone());
                async move {
                    match method.as_str() {
                        "plugins.list" => Ok(plugins),
                        "session.undo" => Ok(undo),
                        "session.set_model"
                        | "session.set_fallback_model"
                        | "session.set_thinking"
                        | "session.steer" => Ok(json!({"ok": true})),
                        "session.add_dir" => Ok(json!({"ok": true})),
                        other => Err((-32601, format!("unexpected RPC method: {other}"))),
                    }
                }
                .boxed()
            });
        tokio::spawn(async move {
            kkagent_rpc::RpcServer::new(handler)
                .serve(server_transport)
                .await;
        });
        let mut app = TuiApp::new(config_with_a_model(), client);
        app.state.session_id = Some("s".into());
        app.state.model_alias = Some("test/model".into());
        app.state.status = SessionStatus::Idle;
        (app, calls)
    }

    fn calls_to(calls: &Calls, method: &str) -> Vec<Value> {
        calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(name, _)| name == method)
            .map(|(_, params)| params.clone())
            .collect()
    }

    /// A TUI wired to a stub server that answers only `method` with `reply`.
    fn app_with_single_rpc(method: &'static str, reply: Value) -> (TuiApp, Calls) {
        let (client_transport, server_transport) =
            kkagent_rpc::transport::memory::create_memory_pair();
        let (event_tx, event_rx) = tokio::sync::mpsc::channel(16);
        let rpc = kkagent_rpc::RpcClient::new(client_transport, event_tx);
        let client = kkagent_client::KkagentClient::new(rpc, event_rx);
        let calls: Calls = Arc::default();
        let recorded = calls.clone();
        let handler: kkagent_rpc::server::RequestHandler =
            Arc::new(move |_id, called, params, _event_tx| {
                recorded
                    .lock()
                    .unwrap()
                    .push((called.clone(), params.clone().unwrap_or_default()));
                let reply = reply.clone();
                async move {
                    if called == method {
                        Ok(reply)
                    } else {
                        Err((-32601, format!("unexpected RPC method: {called}")))
                    }
                }
                .boxed()
            });
        tokio::spawn(async move {
            kkagent_rpc::RpcServer::new(handler)
                .serve(server_transport)
                .await;
        });
        let mut app = TuiApp::new(config_with_a_model(), client);
        app.state.session_id = Some("s".into());
        app.state.model_alias = Some("test/model".into());
        app.state.status = SessionStatus::Idle;
        (app, calls)
    }

    fn system_texts(app: &TuiApp) -> Vec<String> {
        app.state
            .messages
            .iter()
            .filter(|message| message.role == MessageRole::System)
            .map(|message| message.content.clone())
            .collect()
    }

    #[tokio::test]
    async fn plugins_list_feeds_acp_agents_and_either_slash_command_spelling() {
        let (mut app, _calls) = app_with_server(plugins_list(), json!({}));

        app.apply_plugins_list(Some(plugins_list()));
        // Only enabled plugins contribute agents.
        assert_eq!(
            app.state.acp_agents,
            vec![AcpAgentEntry {
                id: "kk-cursor-agent.cursor".into(),
                agent: "cursor".into(),
                description: "Cursor CLI agent driven over ACP".into(),
            }]
        );
        assert_eq!(app.state.acp_agents[0].alias(), CURSOR);
        // The server's snake_case `slash_commands` are read ...
        let commands = |app: &TuiApp| {
            app.state
                .plugin_slash_commands
                .iter()
                .map(|command| command.name.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(commands(&app), ["plugin:ask"]);
        // ... and so is the manifest spelling.
        app.apply_plugins_list(Some(json!({"plugins": [{
            "name": "p", "enabled": true, "slashCommands": ["legacy"]
        }]})));
        assert_eq!(commands(&app), ["plugin:legacy"]);
        assert!(app.state.acp_agents.is_empty(), "stale agents are dropped");

        // A failed refresh keeps what was known.
        app.apply_plugins_list(Some(plugins_list()));
        app.apply_plugins_list(None);
        assert_eq!(app.state.acp_agents.len(), 1);
    }

    #[tokio::test]
    async fn model_picker_offers_acp_agents_after_the_configured_models() {
        let (mut app, calls) = app_with_server(plugins_list(), json!({}));

        app.open_model_picker().await;
        assert_eq!(calls_to(&calls, "plugins.list").len(), 1, "refreshed first");
        let picker = app.state.list_picker.as_ref().expect("picker");
        let ids: Vec<&str> = picker.items.iter().map(|item| item.id.as_str()).collect();
        assert_eq!(ids, ["test/model", CURSOR]);
        let acp = &picker.items[1];
        assert_eq!(acp.label, CURSOR);
        assert_eq!(acp.detail, "ACP agent · Cursor CLI agent driven over ACP");
        assert_eq!(picker.selected, 0, "the current model stays selected");

        // On an ACP session the agent's row is the selected one.
        app.state.model_alias = Some(CURSOR.into());
        app.open_model_picker().await;
        let picker = app.state.list_picker.as_ref().expect("picker");
        assert_eq!(picker.items[picker.selected].id, CURSOR);

        // Picking it switches the session over the RPC.
        app.apply_model_selection(CURSOR.into()).await;
        assert_eq!(
            calls_to(&calls, "session.set_model"),
            [json!({"session_id": "s", "model": CURSOR})]
        );
        assert_eq!(app.state.model_alias.as_deref(), Some(CURSOR));
    }

    #[tokio::test]
    async fn model_command_takes_an_acp_agent_by_alias_id_or_short_name() {
        for arg in [CURSOR, "kk-cursor-agent.cursor", "cursor", "CURSOR"] {
            let (mut app, calls) = app_with_server(plugins_list(), json!({}));
            app.handle_slash_command(&format!("/model {arg}"))
                .await
                .unwrap();
            assert_eq!(
                calls_to(&calls, "session.set_model"),
                [json!({"session_id": "s", "model": CURSOR})],
                "/model {arg}"
            );
            assert_eq!(
                app.state.model_alias.as_deref(),
                Some(CURSOR),
                "/model {arg}"
            );
            assert_eq!(app.state.acp_agent_name().as_deref(), Some("cursor"));
        }

        // Configured models keep working and win over an agent's short name.
        let (mut app, calls) = app_with_server(plugins_list(), json!({}));
        app.handle_slash_command("/model test/model").await.unwrap();
        assert_eq!(
            calls_to(&calls, "session.set_model"),
            [json!({"session_id": "s", "model": "test/model"})]
        );
        assert_eq!(app.state.acp_agent_name(), None);
    }

    #[tokio::test]
    async fn model_command_rejects_unknown_and_ambiguous_acp_agents() {
        let mut two = plugins_list();
        two["plugins"].as_array_mut().unwrap().push(json!({
            "name": "other-cursor", "enabled": true, "slash_commands": [],
            "acp_agents": [{"id": "other-cursor.cursor", "agent": "cursor", "name": "cursor", "description": ""}]
        }));
        let (mut app, calls) = app_with_server(two, json!({}));

        // The short name is shared: the user has to be explicit.
        app.handle_slash_command("/model cursor").await.unwrap();
        let notes = system_texts(&app);
        assert!(
            notes.iter().any(|note| note.contains("several ACP agents")
                && note.contains(CURSOR)
                && note.contains("acp:other-cursor.cursor")),
            "{notes:?}"
        );
        // The full alias still works.
        app.handle_slash_command("/model acp:other-cursor.cursor")
            .await
            .unwrap();
        assert_eq!(
            app.state.model_alias.as_deref(),
            Some("acp:other-cursor.cursor")
        );

        // Unknown agents / disabled plugins never reach the server.
        for arg in ["acp:off-plugin.gone", "acp:nope.nope", "gone", "nothing"] {
            app.handle_slash_command(&format!("/model {arg}"))
                .await
                .unwrap();
            assert!(
                system_texts(&app)
                    .last()
                    .is_some_and(|note| note.starts_with(&format!("Unknown model '{arg}'"))),
                "{arg}: {:?}",
                system_texts(&app)
            );
        }
        assert_eq!(calls_to(&calls, "session.set_model").len(), 1);
    }

    #[tokio::test]
    async fn switching_to_an_acp_agent_explains_what_changes() {
        let (mut app, calls) = app_with_server(plugins_list(), json!({}));
        app.handle_slash_command("/model cursor").await.unwrap();

        let notes = system_texts(&app);
        let note = notes.last().expect("a switch notice");
        assert!(
            note.starts_with(&format!("Model set to: {CURSOR} (ACP)")),
            "{note}"
        );
        assert!(note.contains("external agent 'cursor'"), "{note}");
        assert!(note.contains("tools, sandbox and MCP"), "{note}");
        assert!(note.contains("queued"), "{note}");
        // No configured-model checks or fallback bookkeeping for an agent.
        assert!(
            notes
                .iter()
                .all(|note| !note.contains("Unknown model alias")),
            "{notes:?}"
        );
        assert!(calls_to(&calls, "session.set_fallback_model").is_empty());
        assert_eq!(app.model_capability_precheck(CURSOR), None);

        // Back on a configured model the usual flow (fallback reset) runs again.
        app.handle_slash_command("/model test/model").await.unwrap();
        assert_eq!(calls_to(&calls, "session.set_fallback_model").len(), 1);
        assert!(system_texts(&app)
            .last()
            .is_some_and(|note| note.starts_with("Model set to: test/model")));
        assert_eq!(app.state.acp_agent_name(), None);
    }

    #[tokio::test]
    async fn steering_an_acp_session_says_the_message_is_queued() {
        let (mut app, calls) = app_with_server(plugins_list(), json!({}));
        app.state.model_alias = Some(CURSOR.into());
        app.state.status = SessionStatus::Thinking;
        app.state.input.set_text("change direction".into());

        app.submit_steer_input().await.unwrap();
        let note = system_texts(&app).last().cloned().unwrap();
        assert!(
            note.contains("不支持运行中插话") && note.contains("本轮结束后发送"),
            "{note}"
        );
        assert!(!note.contains("applying at the next model step"), "{note}");

        // Ordinary sessions keep the in-turn steer wording.
        app.state.model_alias = Some("test/model".into());
        app.state.input.set_text("and again".into());
        app.submit_steer_input().await.unwrap();
        let note = system_texts(&app).last().cloned().unwrap();
        assert!(note.contains("applying at the next model step"), "{note}");

        // Both messages reached the server as steers.
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while calls_to(&calls, "session.steer").len() < 2 {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("steers delivered");
    }

    #[tokio::test]
    async fn undo_reports_what_it_could_not_revert() {
        let surviving = json!([{"role": "user", "content": [{"type": "text", "text": "kept"}]}]);
        let warning = "The undone turn(s) ran on the external ACP agent 'cursor': kkagent cannot \
                       revert the file changes it made.";

        let (mut app, _calls) = app_with_server(
            plugins_list(),
            json!({
                "undone": 1,
                "messages": surviving,
                "restored_files": ["src/lib.rs"],
                "warnings": [warning],
            }),
        );
        app.undo_turns(1).await.unwrap();
        let notes = system_texts(&app);
        assert!(notes.iter().any(|note| note == warning), "{notes:?}");
        assert!(notes.iter().any(|note| note.starts_with("Undid 1 turn(s)")));
        // The restored set comes from the server's checkpoints, so a turn that
        // could not revert its files still reports exactly one file.
        assert!(
            notes
                .iter()
                .any(|note| note.contains("Restored 1 file(s): src/lib.rs")),
            "{notes:?}"
        );

        // Nothing to warn about and no file touched: no restore claim.
        let (mut app, _calls) =
            app_with_server(plugins_list(), json!({"undone": 1, "messages": surviving}));
        app.undo_turns(1).await.unwrap();
        let notes = system_texts(&app);
        assert!(notes.iter().any(|note| note.starts_with("Undid 1 turn(s)")));
        assert!(
            notes.iter().all(|note| !note.contains("Restored ")),
            "a turn that touched no file must not claim a restore: {notes:?}"
        );
    }

    /// An undo that crosses a compaction boundary forks a session on the
    /// server. The TUI used to fire `session.resume` and drop the reply, so the
    /// screen kept showing the old session while the fork existed on disk.
    #[tokio::test]
    async fn undo_across_compaction_switches_to_the_fork() {
        use futures::FutureExt;
        let (client_transport, server_transport) =
            kkagent_rpc::transport::memory::create_memory_pair();
        let (event_tx, event_rx) = tokio::sync::mpsc::channel(16);
        let rpc = kkagent_rpc::RpcClient::new(client_transport, event_tx);
        let client = kkagent_client::KkagentClient::new(rpc, event_rx);
        let calls: Calls = Arc::default();
        let recorded = calls.clone();
        let handler: kkagent_rpc::server::RequestHandler =
            Arc::new(move |_id, method, params, _event_tx| {
                recorded
                    .lock()
                    .unwrap()
                    .push((method.clone(), params.clone().unwrap_or_default()));
                async move {
                    match method.as_str() {
                        "session.undo" => Ok(json!({
                            "ok": true,
                            "undone": 0,
                            "message_count": 0,
                            "fork_session_id": "fork-123",
                        })),
                        "session.resume" => Ok(json!({
                            "session_id": "fork-123",
                            "messages": [
                                {"role": "user", "content": [{"type": "text", "text": "kept turn"}]}
                            ],
                        })),
                        // Switching away may discard an empty leaving session
                        // (the pre-fork one here); the server decides that.
                        "sessions.discard" => Ok(json!({"discarded": true})),
                        other => Err((-32601, format!("unexpected RPC method: {other}"))),
                    }
                }
                .boxed()
            });
        tokio::spawn(async move {
            kkagent_rpc::RpcServer::new(handler)
                .serve(server_transport)
                .await;
        });

        let mut app = TuiApp::new(config_with_a_model(), client);
        app.state.session_id = Some("old".into());
        app.state.model_alias = Some("test/model".into());
        app.state.status = SessionStatus::Idle;

        app.undo_turns(1).await.unwrap();

        // The fork switch runs as a background resume job: drain until the
        // transcript is rebuilt from the resume reply.
        for _ in 0..80 {
            app.drain_job_results().await;
            if app
                .state
                .messages
                .iter()
                .any(|message| message.content.contains("kept turn"))
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }

        assert_eq!(
            app.state.session_id.as_deref(),
            Some("fork-123"),
            "the UI must switch to the forked session"
        );
        assert!(
            app.state
                .messages
                .iter()
                .any(|message| message.content.contains("kept turn")),
            "the forked transcript is adopted, not discarded"
        );
        assert_eq!(
            calls_to(&calls, "session.resume").len(),
            1,
            "exactly one resume, through the normal switch path"
        );
        // The fork keeps its own tab so the pre-compaction branch stays
        // reachable.
        assert!(
            app.state
                .tab_strip
                .tabs
                .iter()
                .any(|tab| tab.id == "fork-123" && tab.title.contains("undo")),
            "{:?}",
            app.state.tab_strip.tabs
        );
        // The notice is printed after the switch lands, so the resume reply
        // cannot wipe it (a message sent before the switch was lost).
        assert!(
            system_texts(&app)
                .iter()
                .any(|note| note.contains("forked to new session")),
            "{:?}",
            system_texts(&app)
        );
    }

    /// `/timeline` reports the server's tally. The TUI used to walk its own
    /// display copy, which is a truncated page and counts a different set of
    /// tools — and printed a locally guessed token number.
    #[tokio::test]
    async fn timeline_reports_the_server_summary() {
        let (mut app, calls) = app_with_single_rpc(
            "sessions.timeline",
            json!({
                "session": {"session_id": "s"},
                "events": [],
                "summary": {
                    "turns": 7,
                    "messages": 23,
                    "tool_calls": 11,
                    "tool_errors": 2,
                    "running_tools": [],
                    "approx_tokens": 4321,
                },
                "format": "timeline/v1",
            }),
        );
        // A locally rendered tool the server has not reported: it must not
        // change the numbers the server sent.
        app.state.approx_tokens = 999_999;

        app.handle_slash_command("/timeline").await.unwrap();

        let asked = calls.lock().unwrap().clone();
        assert_eq!(
            asked
                .iter()
                .filter(|(method, _)| method == "sessions.timeline")
                .count(),
            1,
            "{asked:?}"
        );
        let note = system_texts(&app).join("\n");
        assert!(note.contains("turns: 7 · messages: 23"), "{note}");
        assert!(note.contains("tools: 11 · errors: 2"), "{note}");
        assert!(note.contains("approx tokens: 4321"), "{note}");
        assert!(!note.contains("999999"), "{note}");
    }

    /// A server that cannot produce a timeline says so instead of the TUI
    /// falling back to its own local count.
    #[tokio::test]
    async fn timeline_reports_a_server_error_instead_of_guessing() {
        let (mut app, _calls) = app_with_single_rpc("some.other.method", json!({}));

        app.handle_slash_command("/timeline").await.unwrap();

        let note = system_texts(&app).join("\n");
        assert!(note.contains("Failed to load timeline"), "{note}");
    }

    #[test]
    fn resumed_acp_turns_hide_the_harness_only_activity_summary() {
        let message = |role: &str, text: &str| json!({"role": role, "content": [{"type": "text", "text": text}]});
        // What an ACP turn leaves in the transcript: prompt, reply, summary.
        let summary =
            "<system-reminder>\n[acp-activity agent=kk-cursor-agent.cursor name=cursor]\n\
                       The external agent \"cursor\" ran these tools while answering the previous \
                       message.\n- edit · Edit a.rs (completed) — a.rs\n</system-reminder>";
        let shown = transcript_messages_to_display(&[
            message("user", "rename the module"),
            message("assistant", "done"),
            message("user", summary),
        ]);
        assert_eq!(shown.len(), 2, "the summary is not a visible message");
        assert_eq!(shown[0].role, MessageRole::User);
        assert_eq!(shown[0].content, "rename the module");
        assert_eq!(shown[1].role, MessageRole::Assistant);
        assert_eq!(shown[1].content, "done");
    }

    #[test]
    fn picker_blurbs_keep_the_first_clause_of_long_plugin_descriptions() {
        // Descriptions of delegation plugins are written for the model.
        assert_eq!(
            acp_agent_blurb(
                "Delegate one-shot code tasks to Cursor: codebase-wide scans and research, \
                 large refactors, batch test writing, deep review."
            ),
            "Delegate one-shot code tasks to Cursor"
        );
        assert_eq!(
            acp_agent_blurb("Delegate one-shot tasks to OpenAI Codex. Reach for it first when …"),
            "Delegate one-shot tasks to OpenAI Codex"
        );
        assert_eq!(acp_agent_blurb("Stub ACP agent"), "Stub ACP agent");
        assert_eq!(acp_agent_blurb("  \n"), "");
        let long = acp_agent_blurb(&"x".repeat(200));
        assert_eq!(long.chars().count(), 72);
        assert!(long.ends_with('…'));
        // Multi-byte text is cut on character boundaries.
        let wide = acp_agent_blurb(&"外部代理".repeat(40));
        assert_eq!(wide.chars().count(), 72);
    }

    #[test]
    fn acp_display_names_fall_back_to_the_id_when_the_plugin_list_is_unknown() {
        assert_eq!(
            acp_agent_display_name(&[], CURSOR).as_deref(),
            Some("cursor")
        );
        assert_eq!(
            acp_agent_display_name(&[], "acp:solo").as_deref(),
            Some("solo")
        );
        assert_eq!(acp_agent_display_name(&[], "test/model"), None);
        assert_eq!(acp_agent_display_name(&[], "acp:"), None);
        let known = [AcpAgentEntry {
            id: "kk-cursor-agent.cursor".into(),
            agent: "Cursor CLI".into(),
            description: String::new(),
        }];
        assert_eq!(
            acp_agent_display_name(&known, CURSOR).as_deref(),
            Some("Cursor CLI")
        );
    }

    // -- Thinking level of the external agent -------------------------------

    const CURSOR_MAX: &str = "acp:kk-cursor-agent.cursor#max";

    fn reported(model: Option<&str>, level: Option<&str>, levels: &[&str]) -> AcpAgentInfo {
        AcpAgentInfo {
            agent: "cursor".into(),
            model: model.map(str::to_string),
            thought_level: level.map(str::to_string),
            thought_levels: levels.iter().map(|level| level.to_string()).collect(),
        }
    }

    const CURSOR_LEVELS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];

    /// An app on the Cursor agent that has reported its model and levels.
    fn app_on_cursor(alias: &str) -> (TuiApp, Calls) {
        let (mut app, calls) = app_with_server(plugins_list(), json!({}));
        app.apply_plugins_list(Some(plugins_list()));
        app.state.model_alias = Some(alias.into());
        app.state.acp_agent_info = Some(reported(
            Some("claude-sonnet-5-5"),
            Some("high"),
            &CURSOR_LEVELS,
        ));
        (app, calls)
    }

    fn agent_state_frame(note: Option<&str>) -> Frame {
        Frame::Event {
            event: "agent".into(),
            scope: None,
            data: serde_json::to_value(AgentEvent::AcpAgentState {
                session_id: "s".into(),
                agent: "cursor".into(),
                model: Some("claude-sonnet-5-5".into()),
                thought_level: Some("low".into()),
                thought_levels: CURSOR_LEVELS
                    .iter()
                    .map(|level| level.to_string())
                    .collect(),
                note: note.map(str::to_string),
            })
            .unwrap(),
        }
    }

    #[tokio::test]
    async fn the_agent_state_event_feeds_the_footer_data_and_shows_its_note() {
        let (mut app, _calls) = app_with_server(plugins_list(), json!({}));
        app.state.model_alias = Some(CURSOR_MAX.into());
        // Before the agent reported, the level asked of it is what shows.
        assert_eq!(app.state.acp_thought_level().as_deref(), Some("max"));

        app.handle_server_event(agent_state_frame(Some("cursor has no level 'minimal'")));
        assert_eq!(
            app.state.acp_agent_info,
            Some(reported(
                Some("claude-sonnet-5-5"),
                Some("low"),
                &CURSOR_LEVELS
            ))
        );
        // What the agent is on beats what was asked of it.
        assert_eq!(app.state.acp_thought_level().as_deref(), Some("low"));
        assert_eq!(system_texts(&app), ["cursor has no level 'minimal'"]);

        // Without a note nothing is added to the transcript.
        app.handle_server_event(agent_state_frame(None));
        assert_eq!(system_texts(&app).len(), 1);

        // Leaving the agent forgets what it reported; so does a plain model.
        app.state.adopt_model_alias(Some("test/model".into()));
        assert_eq!(app.state.acp_agent_info, None);
        assert_eq!(app.state.acp_thought_level(), None);
    }

    #[test]
    fn adopting_an_alias_keeps_or_drops_what_the_agent_reported() {
        let mut state = AppState::new(PermissionMode::Manual, false);
        state.adopt_model_alias(Some(CURSOR.into()));
        state.acp_agent_info = Some(reported(Some("m"), Some("high"), &CURSOR_LEVELS));

        // The same agent with a new level: shown at once, rest kept.
        state.adopt_model_alias(Some(CURSOR_MAX.into()));
        assert_eq!(state.acp_thought_level().as_deref(), Some("max"));
        assert_eq!(
            state
                .acp_agent_info
                .as_ref()
                .and_then(|info| info.model.as_deref()),
            Some("m")
        );
        // The same alias again (an echo of the change) changes nothing, not
        // even a level the agent had to substitute meanwhile.
        state.acp_agent_info.as_mut().unwrap().thought_level = Some("xhigh".into());
        state.adopt_model_alias(Some(CURSOR_MAX.into()));
        assert_eq!(state.acp_thought_level().as_deref(), Some("xhigh"));
        // Without a level in the alias the agent's own report stays.
        state.adopt_model_alias(Some(CURSOR.into()));
        assert_eq!(state.acp_thought_level().as_deref(), Some("xhigh"));

        // An agent that offers no levels is never shown on one it cannot take.
        state.acp_agent_info = Some(reported(None, None, &[]));
        state.adopt_model_alias(Some(CURSOR_MAX.into()));
        assert_eq!(state.acp_thought_level(), None);

        // Another agent, or an ordinary model, starts from scratch.
        state.adopt_model_alias(Some("acp:other.agent".into()));
        assert_eq!(state.acp_agent_info, None);
        state.acp_agent_info = Some(reported(None, Some("high"), &CURSOR_LEVELS));
        state.adopt_model_alias(Some("test/model".into()));
        assert_eq!(state.acp_agent_info, None);
    }

    #[tokio::test]
    async fn effort_on_an_acp_session_asks_the_agent_through_the_alias() {
        let (mut app, calls) = app_on_cursor(CURSOR);
        app.handle_slash_command("/effort max").await.unwrap();

        assert_eq!(
            calls_to(&calls, "session.set_model"),
            [json!({"session_id": "s", "model": CURSOR_MAX})]
        );
        assert_eq!(app.state.model_alias.as_deref(), Some(CURSOR_MAX));
        assert_eq!(app.state.acp_thought_level().as_deref(), Some("max"));
        // kkagent's own thinking setting is not what changed.
        assert!(app.config.thinking.is_none());
        let note = system_texts(&app).last().cloned().unwrap();
        assert!(
            note.contains("cursor agent: max") && note.contains("next message"),
            "{note}"
        );

        // Levels are matched without regard to case, `on` means high, and
        // asking for the current level again is harmless.
        app.handle_slash_command("/effort LOW").await.unwrap();
        app.handle_slash_command("/effort on").await.unwrap();
        let models: Vec<Value> = calls_to(&calls, "session.set_model")
            .iter()
            .map(|call| call["model"].clone())
            .collect();
        assert_eq!(
            models,
            [
                json!(CURSOR_MAX),
                json!("acp:kk-cursor-agent.cursor#low"),
                json!("acp:kk-cursor-agent.cursor#high")
            ]
        );
    }

    #[tokio::test]
    async fn effort_on_an_acp_session_checks_the_levels_the_agent_offers() {
        let (mut app, calls) = app_on_cursor(CURSOR);
        // A level the agent does not offer — and that maps to none of its
        // levels — is refused with the list of what it takes.
        for (arg, expected) in [
            (
                "turbo",
                "The cursor agent has no thinking level 'turbo' \
                 (it offers: low, medium, high, xhigh, max).",
            ),
            ("very high", "Unknown thinking level: very high"),
        ] {
            app.handle_slash_command(&format!("/effort {arg}"))
                .await
                .unwrap();
            assert_eq!(
                system_texts(&app).last().unwrap(),
                expected,
                "/effort {arg}"
            );
        }
        assert!(calls_to(&calls, "session.set_model").is_empty());
        assert_eq!(app.state.model_alias.as_deref(), Some(CURSOR));

        // A known level the agent does not offer is passed on: the agent loop
        // maps it to the nearest level it does offer (`minimal` → `low`), and
        // says so when the turn starts. The TUI must not reject it locally.
        app.handle_slash_command("/effort minimal").await.unwrap();
        assert_eq!(
            calls_to(&calls, "session.set_model"),
            [json!({"session_id": "s", "model": "acp:kk-cursor-agent.cursor#minimal"})]
        );
        // `off` is the lowest level the agent has, not a level name of its own.
        app.handle_slash_command("/effort off").await.unwrap();
        assert_eq!(
            calls_to(&calls, "session.set_model").last().unwrap(),
            &json!({"session_id": "s", "model": "acp:kk-cursor-agent.cursor#none"})
        );
    }

    #[tokio::test]
    async fn effort_says_so_when_the_agent_offers_no_thinking_level() {
        let (mut app, calls) = app_on_cursor(CURSOR);
        app.state.acp_agent_info = Some(reported(Some("gpt-6.1-sol"), Some("high"), &[]));

        for command in ["/effort max", "/effort"] {
            app.handle_slash_command(command).await.unwrap();
            assert_eq!(
                system_texts(&app).last().unwrap(),
                "The cursor agent does not let clients choose a thinking level \
                 (it is on 'high'); change it in the agent's own settings.",
                "{command}"
            );
        }
        assert!(app.state.list_picker.is_none(), "nothing to pick from");
        assert!(calls_to(&calls, "session.set_model").is_empty());
    }

    #[tokio::test]
    async fn the_effort_picker_lists_the_agents_levels_and_applies_the_choice() {
        let (mut app, calls) = app_on_cursor(CURSOR);
        app.handle_slash_command("/effort").await.unwrap();

        let picker = app.state.list_picker.as_ref().expect("picker");
        assert!(picker.title.contains("cursor"), "{}", picker.title);
        let ids: Vec<&str> = picker.items.iter().map(|item| item.id.as_str()).collect();
        assert_eq!(ids, CURSOR_LEVELS);
        assert_eq!(
            picker.items[picker.selected].id, "high",
            "the current level"
        );

        // Pick `xhigh`.
        app.state.list_picker.as_mut().unwrap().selected = 3;
        app.apply_list_picker().await.unwrap();
        assert_eq!(
            calls_to(&calls, "session.set_model"),
            [json!({"session_id": "s", "model": "acp:kk-cursor-agent.cursor#xhigh"})]
        );
        assert!(app.state.list_picker.is_none());
        assert_eq!(app.state.acp_thought_level().as_deref(), Some("xhigh"));
    }

    #[tokio::test]
    async fn before_the_agent_reported_the_effort_picker_offers_the_usual_ladder() {
        let (mut app, calls) = app_with_server(plugins_list(), json!({}));
        app.apply_plugins_list(Some(plugins_list()));
        app.state.model_alias = Some("acp:kk-cursor-agent.cursor#medium".into());
        app.handle_slash_command("/effort").await.unwrap();

        let picker = app.state.list_picker.as_ref().expect("picker");
        let ids: Vec<&str> = picker.items.iter().map(|item| item.id.as_str()).collect();
        assert_eq!(
            ids,
            ["none", "minimal", "low", "medium", "high", "xhigh", "max"]
        );
        assert_eq!(picker.items[picker.selected].id, "medium");

        // Without a report any plain level name is passed on; the agent
        // maps or refuses it when its turn starts.
        app.clear_list_pickers();
        app.handle_slash_command("/effort minimal").await.unwrap();
        assert_eq!(
            calls_to(&calls, "session.set_model"),
            [json!({"session_id": "s", "model": "acp:kk-cursor-agent.cursor#minimal"})]
        );
    }

    #[tokio::test]
    async fn effort_on_an_ordinary_model_is_unchanged() {
        let (mut app, calls) = app_with_server(plugins_list(), json!({}));
        app.handle_slash_command("/effort high").await.unwrap();
        // The choice is a session override sent to the server — the global
        // `[thinking]` config stays untouched, and the TUI keeps no local
        // mirror of the override (the server resolves and broadcasts it).
        assert!(
            app.config.thinking.is_none(),
            "global config must not change"
        );
        assert_eq!(
            calls_to(&calls, "session.set_thinking"),
            [json!({"session_id": "s", "effort": "high"})]
        );
        // `/effort off` sends the off marker.
        app.handle_slash_command("/effort off").await.unwrap();
        assert_eq!(
            calls_to(&calls, "session.set_thinking").last().unwrap(),
            &json!({"session_id": "s", "effort": "off"})
        );
        app.handle_slash_command("/effort nonsense").await.unwrap();
        assert!(system_texts(&app)
            .last()
            .is_some_and(|note| note.starts_with("Usage: /effort")));
        assert!(calls_to(&calls, "session.set_model").is_empty());
    }

    /// The RPC handler broadcasts `SessionConfigChanged` back to the client
    /// that made the call. `off` and `default` both mean "no effort to show":
    /// neither may resurrect a level the indicator was showing.
    #[tokio::test]
    async fn effort_off_survives_its_own_broadcast() {
        let (mut app, _calls) = app_with_server(plugins_list(), json!({}));
        app.state.thinking_effort = Some("high".into());
        app.handle_slash_command("/effort off").await.unwrap();

        for wire in ["off", "default"] {
            app.state.thinking_effort = Some("high".into());
            app.handle_server_event(Frame::Event {
                event: "agent".into(),
                scope: None,
                data: serde_json::to_value(AgentEvent::SessionConfigChanged {
                    session_id: "s".into(),
                    permission_mode: None,
                    model: None,
                    plan_mode: None,
                    working_dir: None,
                    thinking: Some(wire.into()),
                    thinking_effort: Some("off".into()),
                    extra_dirs: None,
                    source: Some("rpc".into()),
                })
                .unwrap(),
            });
            assert_eq!(
                app.state.thinking_effort, None,
                "`{wire}` leaves the indicator with nothing to show"
            );
        }
    }

    /// `/effort off` must actually clear the indicator: the server spells the
    /// off state out as `"off"` in the event, and the TUI has to drop a level
    /// it was showing from an earlier event.
    #[tokio::test]
    async fn thinking_effort_off_clears_a_previously_shown_level() {
        let (mut app, _calls) = app_with_server(plugins_list(), json!({}));
        app.state.thinking_effort = Some("max".into());
        // What the server broadcasts for `effort: "off"`.
        app.handle_server_event(Frame::Event {
            event: "agent".into(),
            scope: None,
            data: serde_json::to_value(AgentEvent::SessionConfigChanged {
                session_id: "s".into(),
                permission_mode: None,
                model: None,
                plan_mode: None,
                working_dir: None,
                thinking: Some("off".into()),
                thinking_effort: Some("off".into()),
                extra_dirs: None,
                source: Some("rpc".into()),
            })
            .unwrap(),
        });
        assert_eq!(
            app.state.thinking_effort, None,
            "`off` drops the level the indicator was showing"
        );

        // Any other level replaces it.
        app.handle_server_event(Frame::Event {
            event: "agent".into(),
            scope: None,
            data: serde_json::to_value(AgentEvent::SessionConfigChanged {
                session_id: "s".into(),
                permission_mode: None,
                model: None,
                plan_mode: None,
                working_dir: None,
                thinking: None,
                thinking_effort: Some("high".into()),
                extra_dirs: None,
                source: Some("rpc".into()),
            })
            .unwrap(),
        });
        assert_eq!(app.state.thinking_effort.as_deref(), Some("high"));

        // An event that does not touch thinking leaves the level alone.
        app.handle_server_event(Frame::Event {
            event: "agent".into(),
            scope: None,
            data: serde_json::to_value(AgentEvent::SessionConfigChanged {
                session_id: "s".into(),
                permission_mode: Some("auto".into()),
                model: None,
                plan_mode: None,
                working_dir: None,
                thinking: None,
                thinking_effort: None,
                extra_dirs: None,
                source: Some("rpc".into()),
            })
            .unwrap(),
        });
        assert_eq!(app.state.thinking_effort.as_deref(), Some("high"));
    }

    /// `/add-dir` is server state: the TUI must not resolve the path itself
    /// (the workspace may be remote) nor keep its own path policy. It forwards
    /// the raw argument and adopts the grant list the server reports.
    #[tokio::test]
    async fn add_dir_delegates_to_the_server_and_adopts_the_grant_list() {
        let (mut app, calls) = app_with_single_rpc(
            "session.add_dir",
            json!({
                "ok": true,
                "path": "/srv/extra",
                "added": true,
                "extra_dirs": ["/srv/extra"],
            }),
        );
        app.handle_slash_command("/add-dir ../extra").await.unwrap();

        assert_eq!(
            calls_to(&calls, "session.add_dir"),
            [json!({"session_id": "s", "path": "../extra"})],
            "the raw argument goes to the server, unresolved"
        );
        assert_eq!(app.state.extra_dirs, ["/srv/extra"]);
        assert!(system_texts(&app)
            .last()
            .is_some_and(|note| note.starts_with("Added directory: /srv/extra")));

        // A re-add is idempotent and says so instead of pretending it landed twice.
        let (mut app, _calls) = app_with_single_rpc(
            "session.add_dir",
            json!({
                "ok": true,
                "path": "/srv/extra",
                "added": false,
                "extra_dirs": ["/srv/extra"],
            }),
        );
        app.handle_slash_command("/add-dir /srv/extra")
            .await
            .unwrap();
        assert!(system_texts(&app)
            .last()
            .is_some_and(|note| note.starts_with("Already granted: /srv/extra")));

        // A refusal from the server is surfaced, and nothing is granted.
        let (client_transport, server_transport) =
            kkagent_rpc::transport::memory::create_memory_pair();
        let (event_tx, event_rx) = tokio::sync::mpsc::channel(16);
        let rpc = kkagent_rpc::RpcClient::new(client_transport, event_tx);
        let client = kkagent_client::KkagentClient::new(rpc, event_rx);
        let handler: kkagent_rpc::server::RequestHandler =
            Arc::new(move |_id, _method, _params, _event_tx| {
                async move {
                    Err((
                        -32602,
                        "Refusing `/home/dev/.ssh`: includes sensitive path".to_string(),
                    ))
                }
                .boxed()
            });
        tokio::spawn(async move {
            kkagent_rpc::RpcServer::new(handler)
                .serve(server_transport)
                .await;
        });
        let mut app = TuiApp::new(config_with_a_model(), client);
        app.state.session_id = Some("s".into());
        app.handle_slash_command("/add-dir ~/.ssh").await.unwrap();
        assert!(app.state.extra_dirs.is_empty());
        assert!(system_texts(&app)
            .last()
            .is_some_and(|note| note.starts_with("Could not add directory:")));
    }

    /// A grant made by another client reaches this TUI through the
    /// `SessionConfigChanged` broadcast, and the resume payload restores it.
    #[tokio::test]
    async fn extra_dirs_arrive_from_events_and_resume_payloads() {
        let (mut app, _calls) = app_with_server(plugins_list(), json!({}));
        app.handle_server_event(Frame::Event {
            event: "agent".into(),
            scope: None,
            data: serde_json::to_value(AgentEvent::SessionConfigChanged {
                session_id: "s".into(),
                permission_mode: None,
                model: None,
                plan_mode: None,
                working_dir: None,
                thinking: None,
                thinking_effort: None,
                extra_dirs: Some(vec!["/srv/extra".into()]),
                source: Some("other client".into()),
            })
            .unwrap(),
        });
        assert_eq!(app.state.extra_dirs, ["/srv/extra"]);

        // An event that does not touch the grants leaves them alone.
        app.handle_server_event(Frame::Event {
            event: "agent".into(),
            scope: None,
            data: serde_json::to_value(AgentEvent::SessionConfigChanged {
                session_id: "s".into(),
                permission_mode: Some("auto".into()),
                model: None,
                plan_mode: None,
                working_dir: None,
                thinking: None,
                thinking_effort: None,
                extra_dirs: None,
                source: Some("rpc".into()),
            })
            .unwrap(),
        });
        assert_eq!(app.state.extra_dirs, ["/srv/extra"]);

        app.state.extra_dirs.clear();
        app.apply_session_resume_data(
            "s",
            json!({
                "session_id": "s",
                "messages": [],
                "extra_dirs": ["/srv/extra"],
            }),
        )
        .await
        .unwrap();
        assert_eq!(app.state.extra_dirs, ["/srv/extra"]);
    }

    #[tokio::test]
    async fn the_model_command_takes_a_thinking_level_after_the_agent() {
        for arg in [
            "cursor#max",
            "acp:kk-cursor-agent.cursor#max",
            "kk-cursor-agent.cursor#MAX",
            "cursor # max",
        ] {
            let (mut app, calls) = app_with_server(plugins_list(), json!({}));
            app.handle_slash_command(&format!("/model {arg}"))
                .await
                .unwrap();
            assert_eq!(
                calls_to(&calls, "session.set_model"),
                [json!({"session_id": "s", "model": CURSOR_MAX})],
                "/model {arg}"
            );
            assert_eq!(app.state.acp_thought_level().as_deref(), Some("max"));
        }

        // A level that is not a plain level name is refused before the server.
        let (mut app, calls) = app_with_server(plugins_list(), json!({}));
        app.handle_slash_command("/model cursor#very high")
            .await
            .unwrap();
        assert!(calls_to(&calls, "session.set_model").is_empty());
        assert!(system_texts(&app)
            .last()
            .is_some_and(|note| note.starts_with("Unknown model 'cursor#very high'")));

        // The ambiguity hint keeps the level.
        let mut two = plugins_list();
        two["plugins"].as_array_mut().unwrap().push(json!({
            "name": "other-cursor", "enabled": true, "slash_commands": [],
            "acp_agents": [{"id": "other-cursor.cursor", "agent": "cursor", "name": "cursor", "description": ""}]
        }));
        let (mut app, _calls) = app_with_server(two, json!({}));
        app.handle_slash_command("/model cursor#max").await.unwrap();
        let note = system_texts(&app).last().cloned().unwrap();
        assert!(
            note.contains(CURSOR_MAX) && note.contains("acp:other-cursor.cursor#max"),
            "{note}"
        );
    }

    #[tokio::test]
    async fn picking_the_agent_again_keeps_its_thinking_level() {
        let (mut app, calls) = app_on_cursor(CURSOR_MAX);

        // The model picker still marks the agent the session is on.
        app.open_model_picker().await;
        let picker = app.state.list_picker.as_ref().expect("picker");
        assert_eq!(picker.items[picker.selected].id, CURSOR);

        app.apply_model_selection(CURSOR.into()).await;
        assert_eq!(
            calls_to(&calls, "session.set_model"),
            [json!({"session_id": "s", "model": CURSOR_MAX})]
        );
        assert_eq!(app.state.model_alias.as_deref(), Some(CURSOR_MAX));
        assert_eq!(
            app.state
                .acp_agent_info
                .as_ref()
                .and_then(|info| info.model.as_deref()),
            Some("claude-sonnet-5-5"),
            "the agent is the same, so is what it reported"
        );

        // Another model and back starts the agent from its own default.
        app.apply_model_selection("test/model".into()).await;
        app.apply_model_selection(CURSOR.into()).await;
        assert_eq!(app.state.model_alias.as_deref(), Some(CURSOR));
        assert_eq!(app.state.acp_agent_info, None);
    }

    #[tokio::test]
    async fn the_config_picker_shows_the_agents_thinking_level() {
        let (mut app, _calls) = app_on_cursor(CURSOR);
        app.open_config_picker();
        let picker = app.state.list_picker.as_ref().expect("picker");
        let thinking = picker
            .items
            .iter()
            .find(|item| item.id == "effort")
            .unwrap();
        assert_eq!(thinking.detail, "cursor: high");

        app.state.acp_agent_info = None;
        app.open_config_picker();
        let picker = app.state.list_picker.as_ref().expect("picker");
        let thinking = picker
            .items
            .iter()
            .find(|item| item.id == "effort")
            .unwrap();
        assert_eq!(thinking.detail, "cursor: agent default");
    }

    /// `/mcp` reads its rows from `mcp.list`. The server is what connects and
    /// what persists `disabled_mcp_servers`, so when it cannot answer the TUI
    /// says so instead of rendering its own config copy as if it were truth.
    #[tokio::test]
    async fn mcp_manager_reports_a_server_error_instead_of_the_local_config() {
        let (mut app, _calls) = app_with_single_rpc("some.other.method", json!({}));
        app.config.mcp_servers.insert(
            "local-only".into(),
            serde_json::from_value(json!({"url": "http://127.0.0.1:9"})).unwrap(),
        );

        app.open_mcp_manager().await.unwrap();

        assert!(
            app.state.list_picker.is_none(),
            "no picker built from a non-authoritative copy"
        );
        let note = system_texts(&app).join("\n");
        assert!(note.contains("mcp:"), "{note}");
        assert!(
            !note.contains("local-only"),
            "the local config copy must not be presented as the roster: {note}"
        );
    }

    /// Toggling a skill asks the server and then re-reads the list, so the
    /// picker reflects the server's `enabled` verdict rather than a local edit.
    #[tokio::test]
    async fn toggling_a_skill_rereads_the_server_list() {
        use futures::FutureExt;
        let (client_transport, server_transport) =
            kkagent_rpc::transport::memory::create_memory_pair();
        let (event_tx, event_rx) = tokio::sync::mpsc::channel(16);
        let rpc = kkagent_rpc::RpcClient::new(client_transport, event_tx);
        let client = kkagent_client::KkagentClient::new(rpc, event_rx);
        let calls: Calls = Arc::default();
        let recorded = calls.clone();
        // The server flips on the first toggle; the list reply follows it.
        let enabled = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let enabled_for_handler = enabled.clone();
        let handler: kkagent_rpc::server::RequestHandler =
            Arc::new(move |_id, method, _params, _event_tx| {
                recorded.lock().unwrap().push((method.clone(), json!({})));
                let enabled = enabled_for_handler.clone();
                async move {
                    match method.as_str() {
                        "skills.set_enabled" => {
                            enabled.store(false, std::sync::atomic::Ordering::SeqCst);
                            Ok(json!({"name": "demo", "enabled": false}))
                        }
                        "skills.list" => Ok(json!({"skills": [{
                            "name": "demo",
                            "description": "demo skill",
                            "enabled": enabled.load(std::sync::atomic::Ordering::SeqCst),
                        }]})),
                        "plugins.list" => Ok(json!({"plugins": []})),
                        other => Err((-32601, format!("unexpected RPC method: {other}"))),
                    }
                }
                .boxed()
            });
        tokio::spawn(async move {
            kkagent_rpc::RpcServer::new(handler)
                .serve(server_transport)
                .await;
        });
        let mut app = TuiApp::new(config_with_a_model(), client);
        app.state.session_id = Some("s".into());
        app.state.status = SessionStatus::Idle;
        // The TUI's own copy still says enabled: the server's word wins.
        app.config.disabled_skills.clear();

        app.open_skill_manager().await.unwrap();
        let picker = app.state.list_picker.as_ref().expect("picker");
        assert!(
            picker.items[0].detail.starts_with("on"),
            "{:?}",
            picker.items
        );

        app.toggle_manage_picker().await.unwrap();
        assert!(
            calls_to(&calls, "skills.set_enabled").len() == 1,
            "{:?}",
            calls.lock().unwrap()
        );
        let picker = app.state.list_picker.as_ref().expect("picker");
        assert!(
            picker.items[0].detail.starts_with("off"),
            "the list is re-read from the server: {:?}",
            picker.items
        );
        assert!(
            app.config.disabled_skills.is_empty(),
            "the TUI keeps no local copy of the server's disabled list"
        );
    }
}

#[cfg(test)]
mod version_check_tests {
    use super::*;
    use serde_json::json;

    fn app() -> TuiApp {
        let (client_transport, _server_transport) =
            kkagent_rpc::transport::memory::create_memory_pair();
        let (event_tx, event_rx) = tokio::sync::mpsc::channel(16);
        let rpc = kkagent_rpc::RpcClient::new(client_transport, event_tx);
        let client = kkagent_client::KkagentClient::new(rpc, event_rx);
        TuiApp::new(AppConfig::default(), client)
    }

    fn notices(app: &TuiApp) -> Vec<String> {
        app.state
            .messages
            .iter()
            .filter(|message| message.role == MessageRole::System)
            .map(|message| message.content.clone())
            .collect()
    }

    /// The hint comes from the server verbatim. The TUI no longer fetches
    /// releases or compares versions itself.
    #[tokio::test]
    async fn an_available_update_is_announced_with_the_servers_hint() {
        let mut app = app();
        app.apply_version_check(Ok(json!({
            "current": "0.6.8",
            "latest": "v0.7.0",
            "release_url": "https://example.test/releases/tag/v0.7.0",
            "update_available": true,
            "hint": "update available: v0.7.0 (current 0.6.8); run kkagent-update to upgrade",
        })));

        assert_eq!(
            notices(&app),
            vec!["update available: v0.7.0 (current 0.6.8); run kkagent-update to upgrade"]
        );
    }

    #[tokio::test]
    async fn being_up_to_date_says_nothing() {
        let mut app = app();
        app.apply_version_check(Ok(json!({
            "current": "0.6.8", "latest": "v0.6.8", "update_available": false
        })));
        assert!(notices(&app).is_empty(), "{:?}", notices(&app));
    }

    /// A failed check, or a server that does not implement the method, must
    /// not turn into a startup notice — the hint is decoration.
    #[tokio::test]
    async fn a_failed_or_unknown_check_stays_silent() {
        let mut app = app();
        app.apply_version_check(Err("unknown method: runtime.version_check".into()));
        app.apply_version_check(Ok(json!({"current": "0.6.8", "error": "dns failure"})));
        app.apply_version_check(Ok(json!({"error": "unknown method"})));
        assert!(notices(&app).is_empty(), "{:?}", notices(&app));
    }
}

#[cfg(test)]
mod file_complete_tests {
    use super::*;
    use futures::FutureExt;
    use serde_json::{json, Value};
    use std::sync::{Arc, Mutex};

    type Calls = Arc<Mutex<Vec<(String, Value)>>>;

    /// Stub server that answers `files.complete` with `reply`, or fails the
    /// call when `reply` is `None`.
    fn app_with_complete_server(reply: Option<Value>) -> (TuiApp, Calls) {
        let (client_transport, server_transport) =
            kkagent_rpc::transport::memory::create_memory_pair();
        let (event_tx, event_rx) = tokio::sync::mpsc::channel(16);
        let rpc = kkagent_rpc::RpcClient::new(client_transport, event_tx);
        let client = kkagent_client::KkagentClient::new(rpc, event_rx);
        let calls: Calls = Arc::default();
        let recorded = calls.clone();
        let handler: kkagent_rpc::server::RequestHandler =
            Arc::new(move |_id, method, params, _event_tx| {
                recorded
                    .lock()
                    .unwrap()
                    .push((method.clone(), params.clone().unwrap_or_default()));
                let reply = reply.clone();
                async move {
                    match method.as_str() {
                        "files.complete" => match reply {
                            Some(value) => Ok(value),
                            None => Err((-32000, "completion unavailable".into())),
                        },
                        other => Err((-32601, format!("unexpected RPC method: {other}"))),
                    }
                }
                .boxed()
            });
        tokio::spawn(async move {
            kkagent_rpc::RpcServer::new(handler)
                .serve(server_transport)
                .await;
        });
        let mut app = TuiApp::new(AppConfig::default(), client);
        app.state.session_id = Some("s".into());
        app.state.working_dir = std::path::PathBuf::from("/remote/repo");
        app.state.status = SessionStatus::Idle;
        (app, calls)
    }

    /// The `@` menu is filled from the server: the TUI must not walk the
    /// filesystem itself, which would use its own guards and would scan a
    /// nonexistent path in `--connect` / SSH mode.
    #[tokio::test]
    async fn at_completion_asks_the_server_for_candidates() {
        let (mut app, calls) = app_with_complete_server(Some(json!({
            "workspace": "/remote/repo",
            "items": [
                {"label": "src/", "insert": "src/", "is_directory": true},
                {"label": "README.md", "insert": "README.md", "is_directory": false}
            ]
        })));

        // The result is only shown while the cursor is still on the `@` token.
        app.state.input.set_text("see @".into());
        app.jobs.spawn_file_complete(
            app.client.requester(),
            "/remote/repo".into(),
            None,
            false,
            4,
            String::new(),
            false,
        );
        // Drain until the job lands.
        for _ in 0..50 {
            app.drain_job_results().await;
            if app.state.file_menu.is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }

        let asked = calls.lock().unwrap().clone();
        let (_, params) = asked
            .iter()
            .find(|(method, _)| method == "files.complete")
            .expect("must ask the server");
        assert_eq!(params["workspace"], json!("/remote/repo"));
        assert_eq!(params["query"], json!(""));
        assert_eq!(params["smart"], json!(false));

        let menu = app.state.file_menu.as_ref().expect("menu");
        assert_eq!(menu.items.len(), 2);
        assert!(menu.items[0].is_directory);
        assert_eq!(menu.items[0].insert, "src/");
        assert_eq!(menu.items[1].label, "README.md");
    }

    /// A failed completion leaves an empty menu, not a notice.
    #[tokio::test]
    async fn a_failed_completion_is_an_empty_menu() {
        let (mut app, _calls) = app_with_complete_server(None);
        app.state.input.set_text("see @src".into());
        app.jobs.spawn_file_complete(
            app.client.requester(),
            "/remote/repo".into(),
            None,
            true,
            4,
            "src".into(),
            false,
        );
        for _ in 0..50 {
            app.drain_job_results().await;
            if app.state.file_menu.is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let menu = app.state.file_menu.as_ref().expect("menu");
        assert!(menu.items.is_empty());
        assert!(
            !app.state
                .messages
                .iter()
                .any(|m| m.role == MessageRole::System && m.content.contains("files.complete")),
            "a keystroke convenience must not print an error"
        );
    }
}

#[cfg(test)]
mod plan_clear_tests {
    use super::*;
    use futures::FutureExt;
    use serde_json::{json, Value};
    use std::sync::{Arc, Mutex};

    type Calls = Arc<Mutex<Vec<(String, Value)>>>;

    /// Stub server recording calls and answering `session.set_plan_mode`.
    fn app_with_plan_server() -> (TuiApp, Calls) {
        let (client_transport, server_transport) =
            kkagent_rpc::transport::memory::create_memory_pair();
        let (event_tx, event_rx) = tokio::sync::mpsc::channel(16);
        let rpc = kkagent_rpc::RpcClient::new(client_transport, event_tx);
        let client = kkagent_client::KkagentClient::new(rpc, event_rx);
        let calls: Calls = Arc::default();
        let recorded = calls.clone();
        let handler: kkagent_rpc::server::RequestHandler =
            Arc::new(move |_id, method, params, _event_tx| {
                recorded
                    .lock()
                    .unwrap()
                    .push((method.clone(), params.clone().unwrap_or_default()));
                async move {
                    match method.as_str() {
                        "session.set_plan_mode" => Ok(json!({"ok": true})),
                        other => Err((-32601, format!("unexpected RPC method: {other}"))),
                    }
                }
                .boxed()
            });
        tokio::spawn(async move {
            kkagent_rpc::RpcServer::new(handler)
                .serve(server_transport)
                .await;
        });
        let mut app = TuiApp::new(AppConfig::default(), client);
        app.state.session_id = Some("s".into());
        app.state.status = SessionStatus::Idle;
        (app, calls)
    }

    fn system_texts(app: &TuiApp) -> Vec<String> {
        app.state
            .messages
            .iter()
            .filter(|message| message.role == MessageRole::System)
            .map(|message| message.content.clone())
            .collect()
    }

    /// The plan file is what a resume reads, so `/plan clear` has to tell the
    /// server to drop it — clearing only the TUI's copy brought the plan back
    /// the next time the session was opened.
    #[tokio::test]
    async fn plan_clear_asks_the_server_to_drop_the_stored_plan() {
        let (mut app, calls) = app_with_plan_server();
        app.state
            .apply_plan_document("/plans/plan.md".into(), "# Plan\n\nstep".into());

        app.handle_slash_command("/plan clear").await.unwrap();

        let asked = calls.lock().unwrap().clone();
        let (_, params) = asked
            .iter()
            .find(|(method, _)| method == "session.set_plan_mode")
            .expect("must ask the server");
        assert_eq!(params["enabled"], json!(false));
        assert_eq!(
            params["clear_plan"],
            json!(true),
            "the server has to drop the plan file, not just the TUI's copy: {params}"
        );
        // The TUI copy is cleared too.
        assert!(app.state.plan_document.is_none());
        assert!(app
            .state
            .messages
            .iter()
            .all(|m| m.role != MessageRole::Plan));
        assert!(system_texts(&app)
            .iter()
            .any(|text| text.contains("Plan cleared")));
    }

    /// A plain `/plan` toggle must not carry `clear_plan`: leaving plan mode
    /// keeps the plan so it can be executed afterwards.
    #[tokio::test]
    async fn a_plain_plan_toggle_does_not_clear_the_plan() {
        let (mut app, calls) = app_with_plan_server();

        app.handle_slash_command("/plan").await.unwrap();

        let asked = calls.lock().unwrap().clone();
        let (_, params) = asked
            .iter()
            .find(|(method, _)| method == "session.set_plan_mode")
            .expect("must ask the server");
        assert_eq!(params["enabled"], json!(true));
        assert!(
            params.get("clear_plan").is_none(),
            "a mode toggle must not drop the plan: {params}"
        );
    }

    /// The plan stays visible in the transcript when a clear is refused, so a
    /// failed RPC never loses the user's plan.
    #[tokio::test]
    async fn a_refused_plan_clear_keeps_the_plan_document() {
        let (client_transport, server_transport) =
            kkagent_rpc::transport::memory::create_memory_pair();
        let (event_tx, event_rx) = tokio::sync::mpsc::channel(16);
        let rpc = kkagent_rpc::RpcClient::new(client_transport, event_tx);
        let client = kkagent_client::KkagentClient::new(rpc, event_rx);
        let handler: kkagent_rpc::server::RequestHandler =
            Arc::new(|_id, _method, _params, _event_tx| {
                async move { Err((-32000, "server refused".to_string())) }.boxed()
            });
        tokio::spawn(async move {
            kkagent_rpc::RpcServer::new(handler)
                .serve(server_transport)
                .await;
        });
        let mut app = TuiApp::new(AppConfig::default(), client);
        app.state.session_id = Some("s".into());
        app.state.status = SessionStatus::Idle;
        app.state
            .apply_plan_document("/plans/plan.md".into(), "# Plan".into());

        app.handle_slash_command("/plan clear").await.unwrap();

        assert!(
            app.state.plan_document.is_some(),
            "a refused clear must not discard the plan"
        );
        assert!(system_texts(&app)
            .iter()
            .any(|text| text.contains("Plan mode change failed")));
    }
}
