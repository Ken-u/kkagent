//! Non-blocking RPC job queue for the TUI main loop.
//!
//! The UI never awaits network/RPC on the render/input path. Jobs run on
//! background tasks and deliver results through an unbounded channel. Each
//! channel has a monotonic generation so late results from superseded requests
//! are discarded.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use kkagent_client::KkagentRequester;
use serde_json::Value;
use tokio::sync::mpsc;

/// Soft threshold before showing a non-blocking busy notice.
pub const SLOW_OP_NOTICE_MS: u64 = 150;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum JobChannel {
    SessionsList,
    /// Session picker fetches (`/sessions`): same RPC as `SessionsList` but a
    /// separate channel so periodic footer strip refreshes can never route
    /// their (smaller, workspace-independent) response into the open picker.
    SessionsPicker,
    SessionPreview,
    SessionResume,
    SessionHistory,
    SkillsList,
    PluginsList,
    McpStatus,
    McpList,
    Prompt,
    QuestionReply,
    Compact,
    Interrupt,
    LocalShell,
    VersionCheck,
    FileComplete,
    GitStatus,
    /// `runtime.status`: the server's effective sandbox mode (and liveness).
    /// Fetched once at startup and again after `/reload`, so the footer badge
    /// describes the machine that actually confines the session.
    RuntimeStatus,
    /// `ps.list` read used to seed the footer background chip when a session is
    /// bound (attach / resume / switch). The server pushes `background.tasks`
    /// on every start and finish, so this is never polled — it only covers a
    /// job that was already running before this client could hear about it.
    BackgroundTasks,
    /// `session.goal` `discuss_history`: the judge discussion the server keeps
    /// for this session. Requested when the judge window opens, so a client
    /// that attached (or restarted) late still sees the whole exchange.
    JudgeChatHistory,
    /// `session.prompt_queue` `enqueue`: a prompt the TUI had to re-queue after
    /// a transient busy failure. It is a tracked job (not fire-and-forget) so a
    /// refused enqueue puts the user's text back instead of losing it.
    PromptQueue,
    PluginAction,
    Generic,
}
impl JobChannel {
    pub fn label(self) -> &'static str {
        match self {
            Self::SessionsList => "Loading sessions",
            Self::SessionsPicker => "Loading sessions",
            Self::SessionPreview => "Loading preview",
            Self::SessionResume => "Switching session",
            Self::SessionHistory => "Loading earlier messages",
            Self::SkillsList => "Loading skills",
            Self::PluginsList => "Loading plugins",
            Self::McpStatus => "Connecting MCP",
            Self::McpList => "Loading MCP",
            Self::Prompt => "Sending prompt",
            Self::QuestionReply => "Sending answer",
            Self::Compact => "Compacting",
            Self::Interrupt => "Interrupting",
            Self::LocalShell => "Running shell",
            Self::VersionCheck => "Checking for updates",
            Self::FileComplete => "Completing paths",
            Self::GitStatus => "Checking git status",
            Self::RuntimeStatus => "Reading server status",
            Self::BackgroundTasks => "Reading background tasks",
            Self::JudgeChatHistory => "Loading judge discussion",
            Self::PromptQueue => "Queuing prompt",
            Self::PluginAction => "Working with plugin",
            Self::Generic => "Working",
        }
    }
}

#[derive(Debug)]
pub enum JobPayload {
    Rpc {
        method: String,
        result: Result<Value, String>,
    },
    SessionPreview {
        session_id: String,
        result: Result<Value, String>,
    },
    SessionResume {
        query: String,
        result: Result<Value, String>,
    },
    SessionHistory {
        session_id: String,
        before: usize,
        result: Result<Value, String>,
    },
    Prompt {
        session_id: String,
        idempotency_key: String,
        as_steer: bool,
        /// Original text — lets the TUI re-queue the input when the send
        /// fails with a transient busy error instead of losing it.
        text: String,
        images: Vec<(String, String)>,
        result: Result<(), String>,
    },
    /// A `workspace.git_status` reply, carrying the workspace it describes.
    ///
    /// The channel only says "a git probe is in flight"; it cannot say *which*
    /// repository. Without the workspace, a reply that was already on its way
    /// when the user switched sessions (and workspaces) filled the new
    /// repository's badge — and the fresh TTL then stopped the poll from
    /// correcting it for the whole refresh interval.
    GitStatus {
        workspace: String,
        result: Result<Value, String>,
    },
    /// A `ps.list` seed reply carrying the session it was requested for, so a
    /// response that lands after switching tabs cannot populate the new tab's
    /// footer chip.
    BackgroundTasks {
        session_id: String,
        result: Result<Value, String>,
    },
    QuestionReply {
        session_id: String,
        response: kkagent_protocol::QuestionResponse,
        result: Result<(), String>,
    },
    /// A prompt the TUI asked the server to queue after a transient busy
    /// failure. The text and images travel with the outcome so a refused
    /// enqueue can put them back in the composer instead of losing them.
    PromptQueueEnqueue {
        session_id: String,
        idempotency_key: String,
        text: String,
        images: Vec<(String, String)>,
        result: Result<(), String>,
    },
    LocalShell {
        command: String,
        result: Result<LocalShellResult, String>,
    },
    VersionCheck {
        result: Result<serde_json::Value, String>,
    },
    FileComplete {
        token_start: usize,
        query: String,
        quoted: bool,
        result: Result<serde_json::Value, String>,
    },
    PluginAction {
        job: PluginJob,
        result: Result<Value, String>,
    },
}

#[derive(Debug, Clone)]
pub struct LocalShellResult {
    pub exit_code: Option<i32>,
    pub output: String,
    pub duration_ms: u64,
    pub timed_out: bool,
}

impl LocalShellResult {
    /// Parse a `session.shell` reply.
    ///
    /// The server owns the run: the shell, the sandbox and the timeout/output
    /// limits all apply there. A reply the client cannot read is an error, not
    /// a silently empty success.
    fn from_rpc(reply: &serde_json::Value) -> Result<Self, String> {
        let output = reply
            .get("output")
            .and_then(|value| value.as_str())
            .ok_or_else(|| "shell reply is missing 'output'".to_string())?
            .to_string();
        Ok(Self {
            exit_code: reply
                .get("exit_code")
                .and_then(|value| value.as_i64())
                .map(|code| code as i32),
            output,
            duration_ms: reply
                .get("duration_ms")
                .and_then(|value| value.as_u64())
                .unwrap_or(0),
            timed_out: reply
                .get("timed_out")
                .and_then(|value| value.as_bool())
                .unwrap_or(false),
        })
    }
}

#[derive(Debug)]
pub struct JobOutcome {
    pub channel: JobChannel,
    pub generation: u64,
    pub started: Instant,
    pub payload: JobPayload,
}

/// The payload type a retried request has to come back as.
///
/// `JobPayload::Rpc` is the generic carrier, but `SessionPreview`,
/// `SessionResume` and `SessionHistory` each have a dedicated variant carrying
/// the id/query/before value their handler needs. A retry re-issues only the
/// `(method, params)` pair, so the shape is rebuilt from those params — without
/// this a retried preview or resume arrived as a generic RPC and
/// `apply_rpc_job_ok` had no arm for it, so the reply vanished silently.
#[derive(Debug, Clone)]
enum DedicatedPayload {
    Preview { session_id: String },
    Resume { query: String },
    History { session_id: String, before: usize },
    GitStatus { workspace: String },
    BackgroundTasks { session_id: String },
}

impl DedicatedPayload {
    fn for_channel(channel: JobChannel, params: Option<&Value>) -> Option<Self> {
        let text = |key: &str| {
            params
                .and_then(|p| p.get(key))
                .and_then(|v| v.as_str())
                .map(str::to_string)
        };
        match channel {
            JobChannel::SessionPreview => {
                text("session_id").map(|session_id| Self::Preview { session_id })
            }
            JobChannel::SessionResume => text("session_id").map(|query| Self::Resume { query }),
            JobChannel::SessionHistory => text("session_id").map(|session_id| Self::History {
                session_id,
                before: params
                    .and_then(|p| p.get("before"))
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0) as usize,
            }),
            // A retried git probe must come back as the same payload, or the
            // reply would land as a generic `Rpc` and no arm would adopt it.
            JobChannel::GitStatus => {
                text("workspace").map(|workspace| Self::GitStatus { workspace })
            }
            JobChannel::BackgroundTasks => {
                text("session_id").map(|session_id| Self::BackgroundTasks { session_id })
            }
            _ => None,
        }
    }

    fn into_payload(self, _method: String, result: Result<Value, String>) -> JobPayload {
        match self {
            Self::Preview { session_id } => JobPayload::SessionPreview { session_id, result },
            Self::Resume { query } => JobPayload::SessionResume { query, result },
            Self::History { session_id, before } => JobPayload::SessionHistory {
                session_id,
                before,
                result,
            },
            Self::GitStatus { workspace } => JobPayload::GitStatus { workspace, result },
            Self::BackgroundTasks { session_id } => {
                JobPayload::BackgroundTasks { session_id, result }
            }
        }
    }
}

/// Rebuild the payload a retried request must be delivered as.
fn retried_payload(
    dedicated: Option<DedicatedPayload>,
    method: String,
    result: Result<Value, String>,
) -> JobPayload {
    match dedicated {
        Some(dedicated) => dedicated.into_payload(method, result),
        None => JobPayload::Rpc { method, result },
    }
}

/// JSON-RPC error codes that re-sending the same request cannot fix.
///
/// `-32601 method not found` is the one that mattered: an older server that
/// does not implement a background method (or a remote server without the
/// feature) answered every poll, and retrying it three times per failure only
/// burned requests and kept the error notice alive.
fn is_permanent_rpc_error(text: &str) -> bool {
    // The client formats errors as `RPC error {code}: {message}`; the notice
    // wraps that in `{method} failed: …`, so the code is looked for anywhere.
    const PERMANENT: [&str; 4] = ["-32600", "-32601", "-32602", "-32700"];
    PERMANENT.iter().any(|code| {
        text.contains(&format!("RPC error {code}")) || text.contains(&format!("error {code}:"))
    })
}

/// How long to wait before re-issuing a retry. `retry_count` is how many
/// retries have already been spent, so the first retry waits the base delay.
///
/// Retrying immediately turned a restarting server into a tight request loop;
/// backing off gives it time to come back and keeps the notice readable.
fn retry_backoff(retry_count: u32) -> Duration {
    const BASE_MS: u64 = 150;
    const MAX_MS: u64 = 4_000;
    let shift = retry_count.saturating_sub(1).min(8);
    Duration::from_millis((BASE_MS << shift).min(MAX_MS))
}

#[derive(Debug, Clone)]
pub struct PendingJob {
    pub channel: JobChannel,
    pub generation: u64,
    pub label: String,
    pub started: Instant,
    /// Whether a failure of this job should be offered for retry. Read by
    /// [`AsyncJobHub::push_error`]: a channel-level `retryable` in the caller is
    /// not enough, because some jobs record their RPC without being safe to
    /// re-issue (a prompt needs its text and idempotency key, which are not
    /// kept).
    pub retryable: bool,
    /// The RPC this job actually sent, whether or not it may be retried.
    pub retry_method: Option<String>,
    /// Only kept when the job may be retried — it is what a retry re-sends.
    pub retry_params: Option<Value>,
    /// How many times this request has already been retried. Carried across
    /// `spawn_rpc` so the retry cap can actually be reached.
    pub retry_count: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeKind {
    Busy,
    Error,
    Info,
}

#[derive(Debug, Clone)]
pub struct UiNotice {
    pub kind: NoticeKind,
    pub text: String,
    pub channel: Option<JobChannel>,
    pub generation: Option<u64>,
    pub created: Instant,
    pub retryable: bool,
    pub retry_count: u32,
    pub retry_method: Option<String>,
    pub retry_params: Option<Value>,
}

/// Describes a mutating plugin action dispatched to the background so the UI
/// keeps rendering a busy notice instead of freezing on the RPC await.
#[derive(Debug, Clone)]
pub struct PluginJob {
    /// RPC method, e.g. `plugins.install`.
    pub method: String,
    /// RPC params payload.
    pub params: Option<Value>,
    /// Plugin id (or raw source) used in user-facing messages.
    pub id: String,
    /// What the user asked for, e.g. `install` / `update`.
    pub action: String,
    /// How to follow up once the outcome lands back on the UI thread.
    pub origin: PluginOrigin,
}

/// Where a plugin action was triggered from; decides the follow-up UX.
#[derive(Debug, Clone)]
pub enum PluginOrigin {
    /// `/plugins <action> …` slash command — report via system message.
    Slash,
    /// Plugin-manager input prompt — reopen the manager on success, restore
    /// the prompt (with its typed value) on failure.
    Prompt {
        kind: crate::app::PluginPromptKind,
        value: String,
    },
    /// Marketplace detail picker — refresh the detail view on success.
    MarketplaceDetail,
    /// Installed detail picker — refresh the detail view on success.
    InstalledDetail,
    /// Confirmed removal from the installed detail picker — reopen the
    /// installed plugin list on success.
    RemoveConfirm,
}

impl PluginJob {
    /// Busy-notice label, e.g. `Installing plugin demo`.
    pub fn notice_label(&self) -> String {
        let verb = match self.action.as_str() {
            "install" => "Installing plugin",
            "update" => "Updating plugin",
            "remove" => "Removing plugin",
            "add" => "Adding marketplace",
            other => return format!("{other} plugin {}", self.id),
        };
        format!("{verb} {}", self.id)
    }
}

#[derive(Debug, Clone, Default)]
pub struct McpUiStatus {
    pub configured: bool,
    pub initialized: bool,
    pub connected: usize,
    pub enabled: usize,
    pub total: usize,
    pub tool_count: usize,
    /// First prompt is blocked waiting for MCP discovery.
    pub waiting_for_prompt: bool,
}

impl McpUiStatus {
    pub fn from_json(data: &Value) -> Self {
        Self {
            configured: data
                .get("configured")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            initialized: data
                .get("initialized")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            connected: data.get("connected").and_then(|v| v.as_u64()).unwrap_or(0) as usize,
            enabled: data.get("enabled").and_then(|v| v.as_u64()).unwrap_or(0) as usize,
            total: data.get("total").and_then(|v| v.as_u64()).unwrap_or(0) as usize,
            tool_count: data.get("tool_count").and_then(|v| v.as_u64()).unwrap_or(0) as usize,
            waiting_for_prompt: false,
        }
    }

    pub fn footer_text(&self) -> Option<String> {
        if !self.configured {
            return None;
        }
        if self.initialized {
            if self.waiting_for_prompt {
                return Some(format!("MCP ready · {} tool(s)", self.tool_count));
            }
            return None;
        }
        Some(format!(
            "MCP connecting {}/{}…{}",
            self.connected,
            self.total.max(1),
            if self.waiting_for_prompt {
                "  Ctrl-C cancel"
            } else {
                ""
            }
        ))
    }
}

pub struct AsyncJobHub {
    tx: mpsc::UnboundedSender<JobOutcome>,
    rx: mpsc::UnboundedReceiver<JobOutcome>,
    gens: HashMap<JobChannel, u64>,
    pub pending: HashMap<JobChannel, PendingJob>,
    pub notices: Vec<UiNotice>,
    pub mcp: McpUiStatus,
    /// The retry plan of the last request that finished on each channel.
    ///
    /// `mark_done` drops the `pending` entry before the outcome is applied, so
    /// when an error lands the job that caused it is already gone. Without
    /// this, a failed background RPC could not be retried at all — the retry
    /// method and params had to come from a second, hardcoded table.
    last_attempt: HashMap<JobChannel, PendingJob>,
    /// Consecutive failures per channel, cleared when a request on it succeeds.
    ///
    /// A periodically refreshed channel (`sessions.list`, `mcp.status`) is
    /// re-issued with a fresh `retry_count` of 0 on every poll, which reset the
    /// retry budget each time: a server that never answered was polled forever,
    /// one burst per interval, and `max_auto_retries` never latched.
    failure_streak: HashMap<JobChannel, u32>,
    /// Cap automatic retries for background refresh failures.
    max_auto_retries: u32,
}

impl AsyncJobHub {
    pub fn new() -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        Self {
            tx,
            rx,
            gens: HashMap::new(),
            pending: HashMap::new(),
            notices: Vec::new(),
            mcp: McpUiStatus::default(),
            last_attempt: HashMap::new(),
            failure_streak: HashMap::new(),
            max_auto_retries: 3,
        }
    }

    pub fn next_generation(&mut self, channel: JobChannel) -> u64 {
        let gen = self.gens.entry(channel).or_insert(0);
        *gen = gen.wrapping_add(1);
        *gen
    }

    pub fn current_generation(&self, channel: JobChannel) -> u64 {
        self.gens.get(&channel).copied().unwrap_or(0)
    }

    pub fn is_current(&self, channel: JobChannel, generation: u64) -> bool {
        self.current_generation(channel) == generation
    }

    /// Record a freshly started job on `channel`, remembering its retry plan so
    /// a failure can be re-issued after `mark_done` drops the pending entry.
    fn track(&mut self, job: PendingJob) {
        self.pending.insert(job.channel, job.clone());
        self.last_attempt.insert(job.channel, job);
    }

    pub fn spawn_rpc(
        &mut self,
        requester: KkagentRequester,
        channel: JobChannel,
        method: impl Into<String>,
        params: Option<Value>,
        label: Option<String>,
        retryable: bool,
    ) -> u64 {
        self.spawn_rpc_with_retry(requester, channel, method, params, label, retryable, 0)
    }

    /// [`spawn_rpc`] as a retry of a previous attempt.
    ///
    /// `retry_count` is how many retries have already been spent on this
    /// request; it is stored on the pending job so the next failure can be
    /// checked against [`can_auto_retry`] instead of restarting at 0 (which
    /// made the cap unreachable).
    #[allow(clippy::too_many_arguments)]
    pub fn spawn_rpc_with_retry(
        &mut self,
        requester: KkagentRequester,
        channel: JobChannel,
        method: impl Into<String>,
        params: Option<Value>,
        label: Option<String>,
        retryable: bool,
        retry_count: u32,
    ) -> u64 {
        let method = method.into();
        let generation = self.next_generation(channel);
        let started = Instant::now();
        let label = label.unwrap_or_else(|| channel.label().to_string());
        let job = PendingJob {
            channel,
            generation,
            label: label.clone(),
            started,
            retryable,
            retry_method: Some(method.clone()),
            retry_params: if retryable { params.clone() } else { None },
            retry_count,
        };
        self.track(job);
        // Clear prior error notice for this channel.
        self.notices
            .retain(|n| n.channel != Some(channel) || !matches!(n.kind, NoticeKind::Error));

        let tx = self.tx.clone();
        // A retried request must come back through the same handler its first
        // attempt used. The dedicated channels carry their own payload (the
        // preview list, the resume switch, the history page), so re-issue them
        // through `JobPayload::Rpc` would deliver a reply no arm handles and the
        // result would be silently dropped. Rebuild the payload from the params
        // the job already remembers.
        let dedicated = DedicatedPayload::for_channel(channel, params.as_ref());
        // Space retries out: re-issuing immediately turned a restarting server
        // into a tight request loop, and the cap alone did not stop the next
        // periodic poll from starting another burst right away.
        let backoff = if retry_count > 0 {
            retry_backoff(retry_count)
        } else {
            Duration::ZERO
        };
        tokio::spawn(async move {
            if !backoff.is_zero() {
                tokio::time::sleep(backoff).await;
            }
            let result = requester
                .rpc_call(&method, params)
                .await
                .map_err(|e| e.to_string());
            let _ = tx.send(JobOutcome {
                channel,
                generation,
                started,
                payload: retried_payload(dedicated, method, result),
            });
        });
        generation
    }

    /// Run a mutating plugin RPC (`plugins.install` / `plugins.update` / …) on a
    /// background task. Unlike `spawn_rpc`, the result keeps the originating
    /// `PluginJob` around so the caller can render action-specific follow-ups
    /// (detail refresh, picker restore) when the outcome arrives. Like version
    /// checks, the job is intentionally absent from `pending`: progress is
    /// surfaced via the `⏳ …` transcript message managed by the app, not via
    /// a status-bar busy notice.
    pub fn spawn_plugin_action(&mut self, requester: KkagentRequester, job: PluginJob) -> u64 {
        let channel = JobChannel::PluginAction;
        let generation = self.next_generation(channel);
        let started = Instant::now();
        let tx = self.tx.clone();
        let PluginJob {
            method,
            params,
            id,
            action,
            origin,
        } = job;
        tokio::spawn(async move {
            let result = requester
                .rpc_call(&method, params)
                .await
                .map_err(|e| e.to_string());
            let _ = tx.send(JobOutcome {
                channel,
                generation,
                started,
                payload: JobPayload::PluginAction {
                    job: PluginJob {
                        method,
                        params: None,
                        id,
                        action,
                        origin,
                    },
                    result,
                },
            });
        });
        generation
    }

    /// Check for a newer release on the server without delaying the first TUI
    /// frame. This job is intentionally absent from `pending`: update checks
    /// stay silent unless a newer release is found.
    pub fn spawn_version_check(&mut self, requester: KkagentRequester, force: bool) -> u64 {
        let channel = JobChannel::VersionCheck;
        let generation = self.next_generation(channel);
        let started = Instant::now();
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let result = requester
                .rpc_call(
                    "runtime.version_check",
                    Some(serde_json::json!({ "force": force })),
                )
                .await
                .map_err(|error| error.to_string());
            let _ = tx.send(JobOutcome {
                channel,
                generation,
                started,
                payload: JobPayload::VersionCheck { result },
            });
        });
        generation
    }

    /// Ask the server for the git badge of one workspace.
    ///
    /// The workspace travels with the outcome, so a reply that arrives after a
    /// session switch cannot be adopted into another repository's badge.
    pub fn spawn_git_status(&mut self, requester: KkagentRequester, workspace: String) -> u64 {
        let channel = JobChannel::GitStatus;
        let generation = self.next_generation(channel);
        let started = Instant::now();
        let params = serde_json::json!({ "workspace": workspace });
        self.track(PendingJob {
            channel,
            generation,
            label: channel.label().into(),
            started,
            retryable: true,
            retry_method: Some("workspace.git_status".into()),
            retry_params: Some(params.clone()),
            retry_count: 0,
        });
        self.notices.retain(|n| {
            n.channel != Some(JobChannel::GitStatus) || !matches!(n.kind, NoticeKind::Error)
        });
        let tx = self.tx.clone();
        let ws = workspace.clone();
        tokio::spawn(async move {
            let result = requester
                .rpc_call("workspace.git_status", Some(params))
                .await
                .map_err(|e| e.to_string());
            let _ = tx.send(JobOutcome {
                channel: JobChannel::GitStatus,
                generation,
                started,
                payload: JobPayload::GitStatus {
                    workspace: ws,
                    result,
                },
            });
        });
        generation
    }

    pub fn spawn_session_preview(
        &mut self,
        requester: KkagentRequester,
        session_id: String,
    ) -> u64 {
        let generation = self.next_generation(JobChannel::SessionPreview);
        let started = Instant::now();
        // One params value, used for the request and kept for a retry.
        let params = serde_json::json!({"session_id": session_id});
        self.track(PendingJob {
            channel: JobChannel::SessionPreview,
            generation,
            label: format!("Preview {}", kkagent_protocol::short_prefix(&session_id, 8)),
            started,
            retryable: true,
            retry_method: Some("session.preview".into()),
            retry_params: Some(params.clone()),
            retry_count: 0,
        });
        // A fresh request on this channel retires the previous request's
        // failure: a stale retryable notice would otherwise let `r` re-issue the
        // superseded request (on `SessionResume` that switches the user back).
        self.notices.retain(|n| {
            n.channel != Some(JobChannel::SessionPreview) || !matches!(n.kind, NoticeKind::Error)
        });
        let tx = self.tx.clone();
        let sid = session_id.clone();
        tokio::spawn(async move {
            let result = requester
                .rpc_call("session.preview", Some(params))
                .await
                .map_err(|e| e.to_string());
            let _ = tx.send(JobOutcome {
                channel: JobChannel::SessionPreview,
                generation,
                started,
                payload: JobPayload::SessionPreview {
                    session_id: sid,
                    result,
                },
            });
        });
        generation
    }

    pub fn spawn_session_resume(
        &mut self,
        requester: KkagentRequester,
        query: String,
        workspace: String,
    ) -> u64 {
        let generation = self.next_generation(JobChannel::SessionResume);
        let started = Instant::now();
        // One params value, used for the request and kept for a retry.
        let params = serde_json::json!({
            "session_id": query,
            "display_limit": 60,
            "workspace": workspace,
        });
        self.track(PendingJob {
            channel: JobChannel::SessionResume,
            generation,
            label: format!("Switching to {}", kkagent_protocol::short_prefix(&query, 8)),
            started,
            retryable: true,
            retry_method: Some("session.resume".into()),
            retry_params: Some(params.clone()),
            retry_count: 0,
        });
        // A fresh request on this channel retires the previous request's
        // failure: a stale retryable notice would otherwise let `r` re-issue the
        // superseded request (on `SessionResume` that switches the user back).
        self.notices.retain(|n| {
            n.channel != Some(JobChannel::SessionResume) || !matches!(n.kind, NoticeKind::Error)
        });
        let tx = self.tx.clone();
        let q = query.clone();
        tokio::spawn(async move {
            let result = requester
                .rpc_call("session.resume", Some(params))
                .await
                .map_err(|e| e.to_string());
            let _ = tx.send(JobOutcome {
                channel: JobChannel::SessionResume,
                generation,
                started,
                payload: JobPayload::SessionResume { query: q, result },
            });
        });
        generation
    }

    pub fn spawn_session_history(
        &mut self,
        requester: KkagentRequester,
        session_id: String,
        before: usize,
        limit: usize,
    ) -> u64 {
        let generation = self.next_generation(JobChannel::SessionHistory);
        let started = Instant::now();
        // One params value, used for the request and kept for a retry.
        let params = serde_json::json!({
            "session_id": session_id,
            "before": before,
            "limit": limit,
        });
        self.track(PendingJob {
            channel: JobChannel::SessionHistory,
            generation,
            label: "Loading earlier messages".into(),
            started,
            retryable: true,
            retry_method: Some("session.history".into()),
            retry_params: Some(params.clone()),
            retry_count: 0,
        });
        // A fresh request on this channel retires the previous request's
        // failure: a stale retryable notice would otherwise let `r` re-issue the
        // superseded request (on `SessionResume` that switches the user back).
        self.notices.retain(|n| {
            n.channel != Some(JobChannel::SessionHistory) || !matches!(n.kind, NoticeKind::Error)
        });
        let tx = self.tx.clone();
        let sid = session_id.clone();
        tokio::spawn(async move {
            let result = requester
                .rpc_call("session.history", Some(params))
                .await
                .map_err(|e| e.to_string());
            let _ = tx.send(JobOutcome {
                channel: JobChannel::SessionHistory,
                generation,
                started,
                payload: JobPayload::SessionHistory {
                    session_id: sid,
                    before,
                    result,
                },
            });
        });
        generation
    }

    /// Re-queue a prompt on the server after a transient busy failure.
    ///
    /// This is a *tracked* job, unlike the fire-and-forget enqueue a fresh
    /// queue request uses: the outcome carries the original text and images
    /// back to the TUI, so a refused or timed-out enqueue can restore them
    /// instead of leaving the transcript claiming a prompt that never queued.
    pub fn spawn_prompt_queue_enqueue(
        &mut self,
        requester: KkagentRequester,
        session_id: String,
        idempotency_key: String,
        text: String,
        images: Vec<(String, String)>,
    ) -> u64 {
        let channel = JobChannel::PromptQueue;
        let generation = self.next_generation(channel);
        let started = Instant::now();
        let item = crate::prompt_queue::QueuedPrompt {
            id: uuid::Uuid::new_v4().to_string(),
            text: text.clone(),
            images: images.clone(),
            as_steer: true,
        };
        self.track(PendingJob {
            channel,
            generation,
            label: channel.label().into(),
            started,
            // Not offered for retry: the failure path puts the text back in
            // the composer, so the user re-sends deliberately instead of the
            // client re-issuing an enqueue that was just refused.
            retryable: false,
            retry_method: Some("session.prompt_queue".into()),
            retry_params: None,
            retry_count: 0,
        });
        let tx = self.tx.clone();
        let item = item.to_wire();
        tokio::spawn(async move {
            let result = requester
                .rpc_call(
                    "session.prompt_queue",
                    Some(serde_json::json!({
                        "session_id": session_id,
                        "action": "enqueue",
                        "item": item,
                    })),
                )
                .await
                .map(|_| ())
                .map_err(|error| error.to_string());
            let _ = tx.send(JobOutcome {
                channel,
                generation,
                started,
                payload: JobPayload::PromptQueueEnqueue {
                    session_id,
                    idempotency_key,
                    text,
                    images,
                    result,
                },
            });
        });
        generation
    }

    pub fn spawn_question_reply(
        &mut self,
        requester: KkagentRequester,
        session_id: String,
        response: kkagent_protocol::QuestionResponse,
    ) {
        let channel = JobChannel::QuestionReply;
        let generation = self.next_generation(channel);
        let started = Instant::now();
        self.track(PendingJob {
            channel,
            generation,
            label: channel.label().into(),
            started,
            retryable: false,
            retry_method: None,
            retry_params: None,
            retry_count: 0,
        });
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let params = response.rpc_params(&session_id);
            let result = requester
                .rpc_call("question.respond", Some(params))
                .await
                .map(|_| ())
                .map_err(|error| error.to_string());
            if let Err(error) = &result {
                tracing::warn!(%session_id, question_id = %response.question_id, %error, "question reply failed");
            }
            let _ = tx.send(JobOutcome {
                channel,
                generation,
                started,
                payload: JobPayload::QuestionReply {
                    session_id,
                    response,
                    result,
                },
            });
        });
    }

    pub fn spawn_prompt(
        &mut self,
        requester: KkagentRequester,
        session_id: String,
        text: String,
        images: Vec<(String, String)>,
        idempotency_key: String,
    ) -> u64 {
        self.spawn_user_input(requester, session_id, text, images, idempotency_key, false)
    }

    pub fn spawn_steer(
        &mut self,
        requester: KkagentRequester,
        session_id: String,
        text: String,
        images: Vec<(String, String)>,
        idempotency_key: String,
    ) -> u64 {
        self.spawn_user_input(requester, session_id, text, images, idempotency_key, true)
    }

    fn spawn_user_input(
        &mut self,
        requester: KkagentRequester,
        session_id: String,
        text: String,
        images: Vec<(String, String)>,
        idempotency_key: String,
        as_steer: bool,
    ) -> u64 {
        let generation = self.next_generation(JobChannel::Prompt);
        let started = Instant::now();
        self.track(PendingJob {
            channel: JobChannel::Prompt,
            generation,
            label: if as_steer {
                "Steering current turn".into()
            } else {
                "Sending prompt".into()
            },
            started,
            // A failed prompt is not retried through `r`: re-issuing
            // `session.prompt` needs the text, images and idempotency key,
            // which are not kept here. The failure text goes back into the
            // composer instead, so nothing is lost.
            // The method is still recorded so a test can see what the job
            // sent, but a failure is not offered for retry: re-issuing it
            // would need the text, images and idempotency key.
            retryable: false,
            retry_method: Some(if as_steer {
                "session.steer".into()
            } else {
                "session.prompt".into()
            }),
            retry_params: None,
            retry_count: 0,
        });
        let tx = self.tx.clone();
        let sid = session_id.clone();
        let key = idempotency_key.clone();
        let payload_text = text.clone();
        let payload_images = images.clone();
        let method = if as_steer {
            "session.steer"
        } else {
            "session.prompt"
        };
        tokio::spawn(async move {
            let params = serde_json::json!({
                "session_id": sid,
                "text": text,
                "idempotency_key": key,
                "images": images.iter().map(|(media_type, data)| serde_json::json!({
                    "media_type": media_type,
                    "data": data,
                })).collect::<Vec<_>>(),
            });
            let result = requester
                .rpc_call(method, Some(params))
                .await
                .map(|_| ())
                .map_err(|e| e.to_string());
            let _ = tx.send(JobOutcome {
                channel: JobChannel::Prompt,
                generation,
                started,
                payload: JobPayload::Prompt {
                    session_id: sid,
                    idempotency_key: key,
                    as_steer,
                    text: payload_text,
                    images: payload_images,
                    result,
                },
            });
        });
        generation
    }

    /// Run a user `!` shell command in the session's workspace, without
    /// touching the agent loop.
    ///
    /// The command executes on the server (`session.shell`), through the same
    /// sandbox policy as the Bash tool — the TUI must not spawn a shell itself,
    /// which would run on the client in `--connect` / SSH mode and outside the
    /// sandbox. Multiple shells can complete out of order.
    pub fn spawn_local_shell(
        &mut self,
        requester: KkagentRequester,
        session_id: String,
        command: String,
    ) -> u64 {
        let generation = self.next_generation(JobChannel::LocalShell);
        let started = Instant::now();
        let label = {
            let short: String = command.chars().take(40).collect();
            format!("$ {short}")
        };
        self.track(PendingJob {
            channel: JobChannel::LocalShell,
            generation,
            label,
            started,
            retryable: false,
            retry_method: None,
            retry_params: None,
            retry_count: 0,
        });
        self.notices.retain(|n| {
            n.channel != Some(JobChannel::LocalShell) || !matches!(n.kind, NoticeKind::Error)
        });
        let tx = self.tx.clone();
        let cmd = command.clone();
        tokio::spawn(async move {
            let result = requester
                .rpc_call(
                    "session.shell",
                    Some(serde_json::json!({
                        "session_id": session_id,
                        "command": cmd,
                    })),
                )
                .await
                .map_err(|error| error.to_string())
                .and_then(|reply| LocalShellResult::from_rpc(&reply));
            let _ = tx.send(JobOutcome {
                channel: JobChannel::LocalShell,
                generation,
                started,
                payload: JobPayload::LocalShell {
                    command: cmd,
                    result,
                },
            });
        });
        generation
    }

    pub fn try_recv(&mut self) -> Option<JobOutcome> {
        self.rx.try_recv().ok()
    }

    pub fn mark_done(&mut self, channel: JobChannel, generation: u64) {
        if self
            .pending
            .get(&channel)
            .is_some_and(|p| p.generation == generation)
        {
            // The retry plan survives in `last_attempt`: the outcome is applied
            // after this, and a failure still needs to know how to retry.
            self.pending.remove(&channel);
        }
        self.notices.retain(|n| {
            !(n.channel == Some(channel)
                && n.generation == Some(generation)
                && matches!(n.kind, NoticeKind::Busy))
        });
    }

    pub fn push_info(&mut self, text: impl Into<String>) {
        self.notices.push(UiNotice {
            kind: NoticeKind::Info,
            text: text.into(),
            channel: None,
            generation: None,
            created: Instant::now(),
            retryable: false,
            retry_count: 0,
            retry_method: None,
            retry_params: None,
        });
    }

    pub fn push_error(
        &mut self,
        channel: Option<JobChannel>,
        generation: Option<u64>,
        text: impl Into<String>,
        retryable: bool,
    ) {
        let text = text.into();
        let attempt = channel.and_then(|ch| self.last_attempt.get(&ch));
        // The job itself decides whether its failure can be re-issued; the
        // caller's flag is only a request. Without a method to re-send there is
        // nothing to retry either.
        let retryable = retryable && attempt.is_some_and(|job| job.retryable);
        let (retry_method, retry_params) = attempt
            .map(|p| (p.retry_method.clone(), p.retry_params.clone()))
            .unwrap_or((None, None));
        // How many retries this request has already spent comes from the job
        // itself. Callers used to pass it by hand, and every dedicated payload
        // path passed `0` — which made `max_auto_retries` unreachable for those
        // channels and let `r` retry them forever.
        let retry_count = attempt.map(|job| job.retry_count).unwrap_or(0);
        if let Some(ch) = channel {
            let streak = self.failure_streak.entry(ch).or_insert(0);
            *streak = streak.saturating_add(1);
        }
        // A periodically refreshed channel is re-issued with `retry_count = 0`
        // on every poll, which reset the budget each time: the user's `r` then
        // retried a server that never answers forever. The channel's own
        // failure streak carries the budget across polls, so the cap latches
        // until one request on that channel succeeds.
        let streak = channel
            .and_then(|ch| self.failure_streak.get(&ch).copied())
            .unwrap_or(0);
        let retry_count = retry_count.max(streak.saturating_sub(1));
        // A request the server rejected as malformed / unknown is not going to
        // succeed on a second attempt: `-32601 method not found` from a server
        // that does not implement the method stayed retryable and burned
        // `max_auto_retries` attempts on every poll.
        //
        // The budget is checked here as well, not only when `r` is pressed: a
        // notice that promised "· r retry" after the cap was spent cost the user
        // a keypress that only printed "retry limit reached" — and counted the
        // failure twice.
        let retryable = retryable
            && retry_method.is_some()
            && !is_permanent_rpc_error(&text)
            && self.can_auto_retry(retry_count);
        if let Some(ch) = channel {
            self.notices
                .retain(|n| n.channel != Some(ch) || !matches!(n.kind, NoticeKind::Error));
        }
        self.notices.push(UiNotice {
            kind: NoticeKind::Error,
            text,
            channel,
            generation,
            created: Instant::now(),
            retryable,
            retry_count,
            retry_method,
            retry_params,
        });
    }

    /// Promote pending jobs older than SLOW_OP_NOTICE_MS into Busy notices.
    pub fn refresh_busy_notices(&mut self) {
        let threshold = Duration::from_millis(SLOW_OP_NOTICE_MS);
        let now = Instant::now();
        for pending in self.pending.values() {
            // Path completion is expected to be frequent and silent, and so is
            // the footer git badge: one slow probe on a big repository would
            // otherwise put "Checking git status…" above the MCP/footer line
            // once per refresh interval. The background-task seed is silent
            // for the same reason: it is a decoration on the footer, and the
            // chip itself appears as soon as the reply lands.
            if matches!(
                pending.channel,
                JobChannel::FileComplete | JobChannel::GitStatus | JobChannel::BackgroundTasks
            ) {
                continue;
            }
            if now.duration_since(pending.started) < threshold {
                continue;
            }
            let already = self.notices.iter().any(|n| {
                n.channel == Some(pending.channel)
                    && n.generation == Some(pending.generation)
                    && matches!(n.kind, NoticeKind::Busy)
            });
            if already {
                continue;
            }
            self.notices.push(UiNotice {
                kind: NoticeKind::Busy,
                text: pending.label.clone(),
                channel: Some(pending.channel),
                generation: Some(pending.generation),
                created: now,
                retryable: false,
                retry_count: 0,
                retry_method: None,
                retry_params: None,
            });
        }
        // Drop stale info notices after a few seconds — and any busy notice
        // whose job is no longer pending. A busy notice says "this job is
        // running"; when the job is gone it is a leftover. It used to survive
        // forever when a superseded generation's outcome was skipped before
        // `mark_done`, which is the only place that cleared it.
        self.notices.retain(|n| match n.kind {
            NoticeKind::Info => now.duration_since(n.created) < Duration::from_secs(4),
            NoticeKind::Busy => n.channel.is_some_and(|ch| {
                self.pending
                    .get(&ch)
                    .is_some_and(|job| Some(job.generation) == n.generation)
            }),
            NoticeKind::Error => true,
        });
    }

    pub fn active_notice_text(&self) -> Option<String> {
        // Prefer error, then busy, then info.
        if let Some(n) = self
            .notices
            .iter()
            .rev()
            .find(|n| matches!(n.kind, NoticeKind::Error))
        {
            let suffix = if n.retryable { " · r retry" } else { "" };
            return Some(format!("{}{suffix}", n.text));
        }
        if let Some(n) = self
            .notices
            .iter()
            .rev()
            .find(|n| matches!(n.kind, NoticeKind::Busy))
        {
            return Some(format!("{}…", n.text));
        }
        if let Some(mcp) = self.mcp.footer_text() {
            return Some(mcp);
        }
        self.notices
            .iter()
            .rev()
            .find(|n| matches!(n.kind, NoticeKind::Info))
            .map(|n| n.text.clone())
    }

    /// The latest failed background RPC that can be retried, as
    /// `(channel, generation, method, params, retries_already_spent)`.
    ///
    /// The method comes from the request that actually failed (recorded in
    /// `last_attempt`); there is no second table guessing which RPC a channel
    /// used to mean, which is how retries of channels missing from it were
    /// dropped.
    pub fn take_retryable_error(
        &mut self,
    ) -> Option<(JobChannel, u64, String, Option<Value>, u32)> {
        // A notice left over from a request that a newer one superseded is not
        // offered: re-issuing it would act on what the user already moved past
        // (on `SessionResume` it would switch them back, on `SessionPreview` it
        // would overwrite the newer preview). The spawns clear these too; this
        // is the guard for any path that forgets.
        let current: HashMap<JobChannel, u64> =
            self.gens.iter().map(|(ch, gen)| (*ch, *gen)).collect();
        self.notices.retain(|n| {
            !(matches!(n.kind, NoticeKind::Error)
                && n.retryable
                && n.channel
                    .zip(n.generation)
                    .is_some_and(|(ch, gen)| current.get(&ch).is_some_and(|latest| gen < *latest)))
        });
        let idx = self.notices.iter().rposition(|n| {
            matches!(n.kind, NoticeKind::Error) && n.retryable && n.channel.is_some()
        })?;
        let notice = self.notices.remove(idx);
        let channel = notice.channel?;
        let method = notice.retry_method?;
        Some((
            channel,
            notice.generation.unwrap_or(0),
            method,
            notice.retry_params,
            notice.retry_count,
        ))
    }

    pub fn can_auto_retry(&self, retry_count: u32) -> bool {
        retry_count < self.max_auto_retries
    }

    /// Clear the channel's failure streak: one request got an answer, so the
    /// retry budget starts over.
    ///
    /// The channel's error notice goes with it. A stale retryable notice from an
    /// *earlier* request survived a successful one, so pressing `r` re-issued a
    /// request for a session or preview the user had already moved past.
    pub fn note_success(&mut self, channel: JobChannel) {
        self.failure_streak.remove(&channel);
        self.notices
            .retain(|n| n.channel != Some(channel) || !matches!(n.kind, NoticeKind::Error));
    }

    /// How many times in a row the channel has failed without a success.
    pub fn failure_streak(&self, channel: JobChannel) -> u32 {
        self.failure_streak.get(&channel).copied().unwrap_or(0)
    }

    /// How many retries the last request on `channel` has already spent.
    pub fn retry_count_for(&self, channel: JobChannel) -> u32 {
        self.last_attempt
            .get(&channel)
            .map(|job| job.retry_count)
            .unwrap_or(0)
    }

    /// Background `@` path completion. Uses generation so stale keystroke
    /// results are discarded when a newer query is in flight.
    ///
    /// The candidate list is fetched from the server (`files.complete`); this
    /// crate does not walk the filesystem. The reply carries the token the
    /// request was for, so a result that arrives after the cursor moved is
    /// dropped by generation.
    #[allow(clippy::too_many_arguments)]
    pub fn spawn_file_complete(
        &mut self,
        requester: KkagentRequester,
        workspace: String,
        session_id: Option<String>,
        smart: bool,
        token_start: usize,
        query: String,
        quoted: bool,
    ) -> u64 {
        let channel = JobChannel::FileComplete;
        let generation = self.next_generation(channel);
        let started = Instant::now();
        self.track(PendingJob {
            channel,
            generation,
            label: channel.label().to_string(),
            started,
            retryable: false,
            retry_method: None,
            retry_params: None,
            retry_count: 0,
        });
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let result = requester
                .rpc_call(
                    "files.complete",
                    Some(serde_json::json!({
                        "workspace": workspace,
                        "session_id": session_id,
                        "query": query,
                        "smart": smart,
                    })),
                )
                .await
                .map_err(|error| error.to_string());
            let _ = tx.send(JobOutcome {
                channel,
                generation,
                started,
                payload: JobPayload::FileComplete {
                    token_start,
                    query,
                    quoted,
                    result,
                },
            });
        });
        generation
    }

    pub fn apply_mcp_status(&mut self, data: &Value) {
        let waiting = self.mcp.waiting_for_prompt;
        self.mcp = McpUiStatus::from_json(data);
        self.mcp.waiting_for_prompt = waiting && !self.mcp.initialized;
        if self.mcp.initialized {
            self.mcp.waiting_for_prompt = false;
            self.pending.remove(&JobChannel::McpStatus);
            self.notices
                .retain(|n| n.channel != Some(JobChannel::McpStatus));
        }
    }
}

impl Default for AsyncJobHub {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generation_invalidates_stale() {
        let mut hub = AsyncJobHub::new();
        let g1 = hub.next_generation(JobChannel::SessionsList);
        let g2 = hub.next_generation(JobChannel::SessionsList);
        assert!(hub.is_current(JobChannel::SessionsList, g2));
        assert!(!hub.is_current(JobChannel::SessionsList, g1));
    }

    #[test]
    fn mcp_footer_while_connecting() {
        let status = McpUiStatus {
            configured: true,
            initialized: false,
            connected: 1,
            enabled: 2,
            total: 2,
            tool_count: 0,
            waiting_for_prompt: true,
        };
        let text = status.footer_text().unwrap();
        assert!(text.contains("MCP connecting"));
        assert!(text.contains("Ctrl-C"));
    }

    /// A failed background RPC keeps the retry plan of the request that
    /// actually failed, and the retry count advances so the cap is reachable.
    #[tokio::test]
    async fn a_failed_rpc_retries_with_its_own_method_until_the_cap() {
        use futures::FutureExt;
        let (client_transport, server_transport) =
            kkagent_rpc::transport::memory::create_memory_pair();
        let (event_tx, event_rx) = tokio::sync::mpsc::channel(16);
        let rpc = kkagent_rpc::RpcClient::new(client_transport, event_tx);
        let client = kkagent_client::KkagentClient::new(rpc, event_rx);
        let requester = client.requester();
        let seen: std::sync::Arc<std::sync::Mutex<Vec<(String, Value)>>> =
            std::sync::Arc::default();
        let recorded = seen.clone();
        let handler: kkagent_rpc::server::RequestHandler =
            std::sync::Arc::new(move |_id, method, params, _event_tx| {
                recorded
                    .lock()
                    .unwrap()
                    .push((method.clone(), params.clone().unwrap_or_default()));
                async move { Err((-32000, "server is restarting".to_string())) }.boxed()
            });
        tokio::spawn(async move {
            kkagent_rpc::RpcServer::new(handler)
                .serve(server_transport)
                .await;
        });

        let mut hub = AsyncJobHub::new();
        hub.spawn_rpc(
            requester.clone(),
            JobChannel::SessionsList,
            "sessions.list",
            Some(serde_json::json!({"limit": 80})),
            None,
            true,
        );
        let mut attempts = 0;
        // Drive the retry loop the way the `r` key does.
        loop {
            let outcome = loop {
                if let Some(outcome) = hub.try_recv() {
                    break outcome;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            };
            hub.mark_done(outcome.channel, outcome.generation);
            hub.push_error(
                Some(outcome.channel),
                Some(outcome.generation),
                "sessions.list failed: server is restarting",
                true,
            );
            // Once the budget is spent the notice is not offered any more: the
            // footer must not promise "· r retry" for a request that would only
            // answer "retry limit reached".
            let Some((channel, _gen, method, params, retry_count)) = hub.take_retryable_error()
            else {
                assert_eq!(attempts, 3, "three retries, then the cap");
                assert!(!hub
                    .active_notice_text()
                    .unwrap_or_default()
                    .contains("r retry"));
                break;
            };
            assert_eq!(method, "sessions.list", "the failed request names its RPC");
            assert_eq!(
                params.as_ref().map(|p| &p["limit"]),
                Some(&serde_json::json!(80)),
                "params survive"
            );
            assert!(
                hub.can_auto_retry(retry_count),
                "a notice that is still retryable must be inside the budget"
            );
            attempts += 1;
            assert!(attempts <= 5, "retry cap is not enforced: {attempts}");
            hub.spawn_rpc_with_retry(
                requester.clone(),
                channel,
                method,
                params,
                None,
                true,
                retry_count + 1,
            );
        }
        assert_eq!(attempts, 3, "three retries, then the cap");

        let calls = seen.lock().unwrap().clone();
        assert_eq!(calls.len(), 4, "the first try plus three retries");
        assert!(calls.iter().all(|(method, _)| method == "sessions.list"));
    }

    /// The retry plan survives `mark_done`: the outcome is applied after the
    /// pending entry is dropped, and a failure still has to know what to retry.
    #[test]
    fn a_finished_job_keeps_its_retry_plan() {
        let mut hub = AsyncJobHub::new();
        hub.track(PendingJob {
            channel: JobChannel::SessionPreview,
            generation: 7,
            label: "Preview".into(),
            started: Instant::now(),
            retryable: true,
            retry_method: Some("session.preview".into()),
            retry_params: Some(serde_json::json!({"session_id": "s1"})),
            retry_count: 2,
        });
        hub.mark_done(JobChannel::SessionPreview, 7);
        assert!(!hub.pending.contains_key(&JobChannel::SessionPreview));

        hub.push_error(Some(JobChannel::SessionPreview), Some(7), "boom", true);
        let (channel, _, method, params, retry_count) =
            hub.take_retryable_error().expect("retryable");
        assert_eq!(channel, JobChannel::SessionPreview);
        assert_eq!(method, "session.preview");
        assert_eq!(
            params.as_ref().map(|p| &p["session_id"]),
            Some(&serde_json::json!("s1"))
        );
        assert_eq!(retry_count, 2);
    }

    /// A retried request has to come back as the payload its channel is
    /// handled by. `SessionPreview`/`SessionResume`/`SessionHistory` each have
    /// a dedicated payload variant; delivering a retry as a generic `Rpc` made
    /// `apply_rpc_job_ok` drop the reply (no arm matched), so the retry looked
    /// like it succeeded and changed nothing.
    #[test]
    fn a_retry_keeps_the_dedicated_payload_shape() {
        let params = |id: &str, before: u64| {
            Some(serde_json::json!({
                "session_id": id, "before": before, "display_limit": 60,
            }))
        };
        let payload = retried_payload(
            DedicatedPayload::for_channel(JobChannel::SessionPreview, params("s1", 0).as_ref()),
            "session.preview".into(),
            Ok(serde_json::json!({"messages": []})),
        );
        match payload {
            JobPayload::SessionPreview { session_id, .. } => assert_eq!(session_id, "s1"),
            other => panic!("preview retry must stay a preview payload: {other:?}"),
        }

        let payload = retried_payload(
            DedicatedPayload::for_channel(JobChannel::SessionResume, params("s2", 0).as_ref()),
            "session.resume".into(),
            Ok(serde_json::json!({})),
        );
        match payload {
            JobPayload::SessionResume { query, .. } => assert_eq!(query, "s2"),
            other => panic!("resume retry must stay a resume payload: {other:?}"),
        }

        let payload = retried_payload(
            DedicatedPayload::for_channel(JobChannel::SessionHistory, params("s3", 40).as_ref()),
            "session.history".into(),
            Ok(serde_json::json!({"messages": []})),
        );
        match payload {
            JobPayload::SessionHistory {
                session_id, before, ..
            } => {
                assert_eq!(session_id, "s3");
                assert_eq!(before, 40, "the page cursor survives the retry");
            }
            other => panic!("history retry must stay a history payload: {other:?}"),
        }

        // Everything else keeps the generic carrier.
        let payload = retried_payload(
            DedicatedPayload::for_channel(JobChannel::SessionsList, params("s4", 0).as_ref()),
            "sessions.list".into(),
            Ok(serde_json::json!({})),
        );
        assert!(matches!(payload, JobPayload::Rpc { .. }));
    }

    /// A stale retryable notice must not survive a successful request on the
    /// same channel. It used to: the failure of A's preview left a "· r retry"
    /// notice, a normal preview of B succeeded (which cleared only the failure
    /// streak), and pressing `r` then re-issued **A's** superseded request —
    /// on `SessionResume` that switches the user back to the session they left.
    #[test]
    fn a_success_retires_the_previous_failure_notice() {
        let mut hub = AsyncJobHub::new();
        let fail = |hub: &mut AsyncJobHub, generation: u64, session: &str| {
            hub.track(PendingJob {
                channel: JobChannel::SessionResume,
                generation,
                label: "Switching session".into(),
                started: Instant::now(),
                retryable: true,
                retry_method: Some("session.resume".into()),
                retry_params: Some(serde_json::json!({"session_id": session})),
                retry_count: 0,
            });
            hub.mark_done(JobChannel::SessionResume, generation);
            hub.push_error(
                Some(JobChannel::SessionResume),
                Some(generation),
                "session.resume failed: connection closed",
                true,
            );
        };
        fail(&mut hub, 1, "session-a");

        // The next request supersedes it, and succeeds.
        hub.track(PendingJob {
            channel: JobChannel::SessionResume,
            generation: 2,
            label: "Switching session".into(),
            started: Instant::now(),
            retryable: true,
            retry_method: Some("session.resume".into()),
            retry_params: Some(serde_json::json!({"session_id": "session-b"})),
            retry_count: 0,
        });
        hub.note_success(JobChannel::SessionResume);
        hub.mark_done(JobChannel::SessionResume, 2);

        assert!(
            hub.take_retryable_error().is_none(),
            "the superseded request must not be offered for retry"
        );
        assert!(!hub
            .active_notice_text()
            .unwrap_or_default()
            .contains("retry"));
    }

    /// A stale notice is filtered even when the spawn forgot to clear it: the
    /// generation check in `take_retryable_error` is the guard of last resort.
    #[test]
    fn a_notice_from_a_superseded_generation_is_not_retryable() {
        let mut hub = AsyncJobHub::new();
        let generation = hub.next_generation(JobChannel::SessionPreview);
        hub.track(PendingJob {
            channel: JobChannel::SessionPreview,
            generation,
            label: "Preview".into(),
            started: Instant::now(),
            retryable: true,
            retry_method: Some("session.preview".into()),
            retry_params: Some(serde_json::json!({"session_id": "session-a"})),
            retry_count: 0,
        });
        hub.mark_done(JobChannel::SessionPreview, generation);
        hub.push_error(
            Some(JobChannel::SessionPreview),
            Some(generation),
            "session.preview failed: timeout",
            true,
        );
        // A newer preview starts without clearing the notice.
        hub.next_generation(JobChannel::SessionPreview);
        assert!(
            hub.take_retryable_error().is_none(),
            "a notice for generation 1 is stale once generation 2 exists"
        );
    }

    /// A busy notice must retire with its job. A superseded generation's
    /// outcome used to be skipped before `mark_done` — the only place that
    /// removed Busy notices — so the old "…" line stayed in the footer forever.
    #[test]
    fn a_busy_notice_retires_when_its_job_is_gone() {
        let mut hub = AsyncJobHub::new();
        hub.track(PendingJob {
            channel: JobChannel::SessionPreview,
            generation: 1,
            label: "Preview session-a".into(),
            started: Instant::now() - Duration::from_millis(SLOW_OP_NOTICE_MS + 50),
            retryable: true,
            retry_method: Some("session.preview".into()),
            retry_params: None,
            retry_count: 0,
        });
        hub.refresh_busy_notices();
        assert!(hub.notices.iter().any(|n| n.kind == NoticeKind::Busy));

        // Generation 2 supersedes it; generation 1 finishes late and its
        // outcome is dropped (mark_done still retires its own notice).
        hub.track(PendingJob {
            channel: JobChannel::SessionPreview,
            generation: 2,
            label: "Preview session-b".into(),
            started: Instant::now(),
            retryable: true,
            retry_method: Some("session.preview".into()),
            retry_params: None,
            retry_count: 0,
        });
        hub.mark_done(JobChannel::SessionPreview, 1);
        assert!(
            !hub.notices
                .iter()
                .any(|n| n.kind == NoticeKind::Busy && n.generation == Some(1)),
            "the superseded busy notice must be gone"
        );

        // And any leftover busy notice whose job is no longer pending is swept
        // by the next refresh — the safety net for a path that forgets
        // `mark_done`.
        hub.notices.push(UiNotice {
            kind: NoticeKind::Busy,
            text: "Preview session-a".into(),
            channel: Some(JobChannel::SessionPreview),
            generation: Some(1),
            created: Instant::now(),
            retryable: false,
            retry_count: 0,
            retry_method: None,
            retry_params: None,
        });
        hub.refresh_busy_notices();
        assert!(
            !hub.notices
                .iter()
                .any(|n| n.kind == NoticeKind::Busy && n.generation == Some(1)),
            "a busy notice with no pending job cannot stay"
        );
        // The live job's notice (generation 2, not yet over the threshold) is
        // not invented, but its pending entry is untouched.
        assert!(hub.pending.contains_key(&JobChannel::SessionPreview));
    }

    /// A dedicated spawn (`session.preview` / `session.resume` /
    /// `session.history`) retires the channel's previous error notice the way
    /// `spawn_rpc` does, so a failure cannot outlive the request that replaced
    /// it.
    #[tokio::test]
    async fn a_dedicated_spawn_clears_the_previous_error_notice() {
        use futures::FutureExt;

        let (client_transport, server_transport) =
            kkagent_rpc::transport::memory::create_memory_pair();
        let (event_tx, event_rx) = tokio::sync::mpsc::channel(4);
        let rpc = kkagent_rpc::RpcClient::new(client_transport, event_tx);
        let client = kkagent_client::KkagentClient::new(rpc, event_rx);
        let requester = client.requester();
        let handler: kkagent_rpc::server::RequestHandler =
            std::sync::Arc::new(|_id, _method, _params, _event_tx| {
                async move { Ok(serde_json::json!({})) }.boxed()
            });
        tokio::spawn(async move {
            kkagent_rpc::RpcServer::new(handler)
                .serve(server_transport)
                .await;
        });

        let mut hub = AsyncJobHub::new();
        hub.track(PendingJob {
            channel: JobChannel::SessionPreview,
            generation: 1,
            label: "Preview".into(),
            started: Instant::now(),
            retryable: true,
            retry_method: Some("session.preview".into()),
            retry_params: Some(serde_json::json!({"session_id": "session-a"})),
            retry_count: 0,
        });
        hub.mark_done(JobChannel::SessionPreview, 1);
        hub.push_error(
            Some(JobChannel::SessionPreview),
            Some(1),
            "session.preview failed: timeout",
            true,
        );
        assert!(hub.notices.iter().any(|n| n.kind == NoticeKind::Error));

        hub.spawn_session_preview(requester, "session-b".into());
        assert!(
            !hub.notices
                .iter()
                .any(|n| n.channel == Some(JobChannel::SessionPreview)
                    && matches!(n.kind, NoticeKind::Error)),
            "the new preview retires the failed one's notice"
        );
    }

    /// A request the server rejects as unknown / malformed is not retryable:
    /// `-32601 method not found` from a server without the method used to stay
    /// retryable, so every poll burned `max_auto_retries` attempts on a request
    /// that could never succeed.
    #[test]
    fn a_permanent_rpc_error_is_not_retryable() {
        let mut hub = AsyncJobHub::new();
        hub.track(PendingJob {
            channel: JobChannel::SessionsList,
            generation: 1,
            label: "Loading sessions".into(),
            started: Instant::now(),
            retryable: true,
            retry_method: Some("sessions.list".into()),
            retry_params: Some(serde_json::json!({"limit": 80})),
            retry_count: 0,
        });
        hub.mark_done(JobChannel::SessionsList, 1);
        hub.push_error(
            Some(JobChannel::SessionsList),
            Some(1),
            "sessions.list failed: RPC error -32601: method not found",
            true,
        );
        assert!(
            hub.take_retryable_error().is_none(),
            "an unimplemented method must not be offered for retry"
        );

        // A transient error on the same channel is still retryable.
        hub.track(PendingJob {
            channel: JobChannel::SessionsList,
            generation: 2,
            label: "Loading sessions".into(),
            started: Instant::now(),
            retryable: true,
            retry_method: Some("sessions.list".into()),
            retry_params: None,
            retry_count: 0,
        });
        hub.mark_done(JobChannel::SessionsList, 2);
        hub.push_error(
            Some(JobChannel::SessionsList),
            Some(2),
            "sessions.list failed: connection closed",
            true,
        );
        assert!(hub.take_retryable_error().is_some());
    }

    /// Periodic refreshes used to reset the retry budget to 0 on every poll, so
    /// `max_auto_retries` never latched for a server that never answers.
    #[test]
    fn a_periodic_channel_cannot_reset_its_own_retry_budget() {
        let mut hub = AsyncJobHub::new();
        let fail_once = |hub: &mut AsyncJobHub, generation: u64| {
            hub.track(PendingJob {
                channel: JobChannel::SessionsList,
                generation,
                label: "Loading sessions".into(),
                started: Instant::now(),
                retryable: true,
                retry_method: Some("sessions.list".into()),
                retry_params: None,
                // What a periodic poll does: a fresh request with count 0.
                retry_count: 0,
            });
            hub.mark_done(JobChannel::SessionsList, generation);
            hub.push_error(
                Some(JobChannel::SessionsList),
                Some(generation),
                "sessions.list failed: boom",
                true,
            );
        };

        for generation in 1..=3 {
            fail_once(&mut hub, generation);
            let (_, _, _, _, retry_count) = hub
                .take_retryable_error()
                .unwrap_or_else(|| panic!("generation {generation} is still inside the budget"));
            assert!(
                hub.can_auto_retry(retry_count),
                "generation {generation}: budget still open"
            );
        }
        // The fourth consecutive failure is over the cap, so the notice stops
        // offering a retry at all.
        fail_once(&mut hub, 4);
        assert!(
            hub.take_retryable_error().is_none(),
            "the cap must latch after 4 consecutive failures"
        );
        assert!(!hub
            .active_notice_text()
            .unwrap_or_default()
            .contains("r retry"));

        // One answered request clears the streak (and its stale notice): the
        // budget starts over.
        hub.note_success(JobChannel::SessionsList);
        assert_eq!(hub.failure_streak(JobChannel::SessionsList), 0);
        assert!(
            !hub.notices
                .iter()
                .any(|n| n.channel == Some(JobChannel::SessionsList)
                    && matches!(n.kind, NoticeKind::Error)),
            "a success retires the previous failure"
        );
        fail_once(&mut hub, 5);
        let (_, _, _, _, retry_count) = hub.take_retryable_error().expect("retryable again");
        assert!(hub.can_auto_retry(retry_count));
    }

    /// Retries back off instead of re-issuing immediately: a restarting server
    /// used to be turned into a tight request loop.
    #[test]
    fn retry_backoff_grows_and_is_capped() {
        assert!(retry_backoff(1) > Duration::ZERO);
        assert!(
            retry_backoff(2) > retry_backoff(1),
            "each retry waits longer than the previous one"
        );
        assert!(
            retry_backoff(50) <= Duration::from_secs(4),
            "the wait is capped so a retry still happens"
        );
    }

    /// A slow git probe is decoration, not work the user is waiting on: it must
    /// not put a Busy notice above the footer.
    #[test]
    fn a_slow_git_probe_does_not_become_a_busy_notice() {
        let mut hub = AsyncJobHub::new();
        hub.track(PendingJob {
            channel: JobChannel::GitStatus,
            generation: 1,
            label: "Git".into(),
            started: Instant::now() - Duration::from_millis(SLOW_OP_NOTICE_MS + 50),
            retryable: true,
            retry_method: Some("workspace.git_status".into()),
            retry_params: None,
            retry_count: 0,
        });
        hub.refresh_busy_notices();
        assert!(
            !hub.active_notice_text().unwrap_or_default().contains("git"),
            "a git probe must stay silent: {:?}",
            hub.active_notice_text()
        );
    }

    /// A channel with no recorded request is not offered as retryable — the
    /// method used to be guessed from a second, hardcoded table.
    #[test]
    fn an_error_without_a_request_is_not_retryable() {
        let mut hub = AsyncJobHub::new();
        hub.push_error(Some(JobChannel::SessionsList), Some(1), "boom", true);
        assert!(
            hub.take_retryable_error().is_none(),
            "nothing to re-issue: no method was recorded"
        );
        assert!(!hub
            .active_notice_text()
            .unwrap_or_default()
            .contains("r retry"));
    }

    /// A failed prompt is not offered for `r` retry: re-issuing `session.prompt`
    /// needs the text, images and idempotency key, which the job does not keep.
    /// The failure text goes back into the composer instead, so nothing is lost.
    #[test]
    fn a_failed_prompt_is_not_offered_for_retry() {
        let mut hub = AsyncJobHub::new();
        hub.track(PendingJob {
            channel: JobChannel::Prompt,
            generation: 3,
            label: "Sending prompt".into(),
            started: Instant::now(),
            retryable: false,
            retry_method: Some("session.prompt".into()),
            retry_params: None,
            retry_count: 0,
        });
        hub.mark_done(JobChannel::Prompt, 3);
        // `apply_rpc_job_err` asks for a retryable notice here; the job's own
        // flag is what decides, so the notice stays non-retryable.
        hub.push_error(Some(JobChannel::Prompt), Some(3), "Send failed: boom", true);
        assert!(
            hub.take_retryable_error().is_none(),
            "a prompt must not be re-sent without its payload"
        );
        assert!(!hub
            .active_notice_text()
            .unwrap_or_default()
            .contains("r retry"));
    }

    /// `question.respond` params come from the protocol type, not a hand-built
    /// JSON literal that would drift from its serde shape.
    #[test]
    fn question_source_params_match_the_protocol_type() {
        let response = kkagent_protocol::QuestionResponse {
            question_id: "q1".into(),
            selected_option_ids: vec!["a".into()],
            free_text: Some("note".into()),
            cancelled: false,
        };
        let params = response.rpc_params("s1");
        assert_eq!(params["session_id"], serde_json::json!("s1"));
        assert_eq!(params["question_id"], serde_json::json!("q1"));
        assert_eq!(params["selected_option_ids"], serde_json::json!(["a"]));
        assert_eq!(params["free_text"], serde_json::json!("note"));
        assert_eq!(params["cancelled"], serde_json::json!(false));

        // An unanswered dismissal skips `free_text` rather than sending null.
        let cancelled = kkagent_protocol::QuestionResponse {
            question_id: "q1".into(),
            selected_option_ids: Vec::new(),
            free_text: None,
            cancelled: true,
        };
        let params = cancelled.rpc_params("s1");
        assert_eq!(params["cancelled"], serde_json::json!(true));
        assert!(params.get("free_text").is_none(), "{params}");
    }

    /// The `!cmd` reply is parsed, not guessed: the server owns the run.
    #[test]
    fn local_shell_result_reads_the_server_reply() {
        let r = LocalShellResult::from_rpc(&serde_json::json!({
            "command": "echo hi",
            "exit_code": 0,
            "output": "hi\n",
            "duration_ms": 12,
            "timed_out": false,
        }))
        .expect("reply");
        assert_eq!(r.exit_code, Some(0));
        assert_eq!(r.output, "hi\n");
        assert_eq!(r.duration_ms, 12);
        assert!(!r.timed_out);

        // A timed-out run has no exit code.
        let timed_out = LocalShellResult::from_rpc(&serde_json::json!({
            "exit_code": serde_json::Value::Null,
            "output": "(timed out after 300s; process killed)",
            "duration_ms": 300_000,
            "timed_out": true,
        }))
        .expect("reply");
        assert!(timed_out.timed_out);
        assert_eq!(timed_out.exit_code, None);
    }

    /// A reply without `output` is an error, not a silently empty success.
    #[test]
    fn a_malformed_shell_reply_is_an_error() {
        assert!(LocalShellResult::from_rpc(&serde_json::json!({})).is_err());
        assert!(LocalShellResult::from_rpc(&serde_json::json!({"exit_code": 0})).is_err());
    }

    /// The TUI has no shell of its own: `!cmd` goes to the server, which runs
    /// it in the session's workspace under its sandbox policy.
    #[tokio::test]
    async fn local_shell_runs_on_the_server() {
        use futures::FutureExt;
        let (client_transport, server_transport) =
            kkagent_rpc::transport::memory::create_memory_pair();
        let (event_tx, event_rx) = tokio::sync::mpsc::channel(16);
        let rpc = kkagent_rpc::RpcClient::new(client_transport, event_tx);
        let client = kkagent_client::KkagentClient::new(rpc, event_rx);
        let requester = client.requester();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = seen.clone();
        let handler: kkagent_rpc::server::RequestHandler =
            std::sync::Arc::new(move |_id, method, params, _event_tx| {
                recorded
                    .lock()
                    .unwrap()
                    .push((method.clone(), params.clone().unwrap_or_default()));
                async move {
                    match method.as_str() {
                        "session.shell" => Ok(serde_json::json!({
                            "command": "echo kkagent-shell-ok",
                            "exit_code": 0,
                            "output": "kkagent-shell-ok\n",
                            "duration_ms": 4,
                            "timed_out": false,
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
        let mut hub = AsyncJobHub::new();
        hub.spawn_local_shell(requester, "s1".into(), "echo kkagent-shell-ok".into());
        let outcome = loop {
            if let Some(outcome) = hub.try_recv() {
                break outcome;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        };
        match outcome.payload {
            JobPayload::LocalShell { command, result } => {
                assert_eq!(command, "echo kkagent-shell-ok");
                let r = result.expect("reply");
                assert_eq!(r.exit_code, Some(0));
                assert!(r.output.contains("kkagent-shell-ok"));
            }
            other => panic!("unexpected payload: {other:?}"),
        }
        let calls = seen.lock().unwrap().clone();
        let (method, params) = calls
            .iter()
            .find(|(method, _)| method == "session.shell")
            .expect("must ask the server");
        assert_eq!(method, "session.shell");
        assert_eq!(params["session_id"], serde_json::json!("s1"));
        assert_eq!(
            params["command"],
            serde_json::json!("echo kkagent-shell-ok")
        );
    }

    #[test]
    fn plugin_job_notice_labels() {
        let job = |action: &str| PluginJob {
            method: "plugins.install".into(),
            params: None,
            id: "demo".into(),
            action: action.into(),
            origin: PluginOrigin::Slash,
        };
        assert_eq!(job("install").notice_label(), "Installing plugin demo");
        assert_eq!(job("update").notice_label(), "Updating plugin demo");
        assert_eq!(job("remove").notice_label(), "Removing plugin demo");
        assert_eq!(job("add").notice_label(), "Adding marketplace demo");
        assert_eq!(job("sync").notice_label(), "sync plugin demo");
    }
}
