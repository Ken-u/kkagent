use async_trait::async_trait;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::io::AsyncReadExt;
use tokio::process::{Child, Command};
use tokio::sync::Mutex;
use uuid::Uuid;

use crate::{Tool, ToolContext, ToolOutput};

const MAX_OUTPUT: usize = 50_000;
/// Cap for TUI `/ps` detail (`snapshot_detail`): enough for a long `cargo test`
/// log without loading multi-hundred-MB files into the panel. When the on-disk
/// log is larger, the response notes the path so the user can open the rest.
const DETAIL_OUTPUT_MAX_BYTES: u64 = 5 * 1024 * 1024;
pub const DEFAULT_TIMEOUT_S: u64 = 120; // 2 minutes foreground default
const MAX_TIMEOUT_S: u64 = 300; // 5 minutes foreground
const MIN_TIMEOUT_S: u64 = 1; // clamp zero/undersized timeouts to 1s to avoid instant kills
const DEFAULT_BG_TIMEOUT_S: u64 = 600;
const MAX_BG_TIMEOUT_S: u64 = 86_400; // 24h
const MAX_BACKGROUND_JOBS: usize = 256;
const MAX_RUNNING_JOBS: usize = 16;
/// Per-session cap, strictly tighter than the process-global cap, so one
/// session (or one delegate) cannot alone exhaust every slot on a shared
/// standalone server.
const MAX_RUNNING_JOBS_PER_SESSION: usize = 8;
/// How long a foreground command that raced a steer may still finish before it
/// is detached. Long enough for a quick command to report its real result
/// (which keeps a steer from turning the rest of a tool batch into background
/// jobs), short enough that the user's steer is never visibly delayed.
const STEER_DETACH_GRACE_MS: u64 = 1_500;
/// Bound on how long `stop()` waits to observe the job actually leave
/// `Running` before reporting an unconfirmed request back to the caller.
const STOP_CONFIRM_TIMEOUT_MS: u64 = 2_000;
/// Marker prepended to the in-memory rolling output window once bytes have
/// been dropped from its front. Kept intact across trims (see
/// `append_output`) so it never accumulates partial copies.
const TRUNCATION_MARKER: &str = "... earlier output truncated ...\n";

#[derive(Debug, Clone)]
pub struct BashOptions {
    /// When a foreground command times out, detach into background instead of killing.
    pub auto_background_on_timeout: bool,
    pub sandbox: crate::sandbox::SandboxPolicy,
    /// Default foreground timeout in seconds, overridable via `bash_task_timeout_s` config.
    pub default_timeout_s: u64,
    /// Toolchain config used for global-install deny checks.
    pub toolchain: kkagent_config::ToolchainConfig,
    /// Execution environment (local or SSH).
    pub kaos: kkagent_kaos::KaosHandle,
}

impl Default for BashOptions {
    fn default() -> Self {
        Self {
            auto_background_on_timeout: true,
            sandbox: crate::sandbox::SandboxPolicy::default(),
            default_timeout_s: DEFAULT_TIMEOUT_S,
            toolchain: kkagent_config::ToolchainConfig::default(),
            kaos: kkagent_kaos::KaosHandle::Local(std::sync::Arc::new(
                kkagent_kaos::LocalKaos::cwd(),
            )),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum ShellStatus {
    Running,
    Complete,
    Failed,
    TimedOut,
    Cancelled,
}

/// Cooperative cancellation signal with an event-driven observer: `cancelled()`
/// resolves as soon as `cancel()` is called instead of polling on an interval,
/// so cancellation works uniformly whether or not a timeout is also in play.
#[derive(Debug, Default)]
pub(crate) struct CancelToken {
    flag: std::sync::atomic::AtomicBool,
    notify: tokio::sync::Notify,
}

impl CancelToken {
    fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub(crate) fn cancel(&self) {
        self.flag.store(true, std::sync::atomic::Ordering::SeqCst);
        self.notify.notify_waiters();
    }

    fn is_cancelled(&self) -> bool {
        self.flag.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Resolves once `cancel()` has been called. Registers the waiter before
    /// checking the flag so a `cancel()` racing with the first poll is never
    /// missed (unlike a plain `sleep`-based busy loop).
    async fn cancelled(&self) {
        loop {
            let notified = self.notify.notified();
            if self.is_cancelled() {
                return;
            }
            notified.await;
        }
    }
}

#[derive(Clone)]
struct ShellJob {
    session_id: String,
    description: String,
    command: String,
    status: ShellStatus,
    output: String,
    exit_code: Option<i32>,
    started_at: std::time::Instant,
    cancel: Arc<CancelToken>,
    output_log: crate::output_log::OutputLog,
}

/// Compact info about a background shell (for /ps panel lists). Covers both
/// running jobs and — when the caller asks for recent history — jobs that
/// already reached a terminal state, so a finished task doesn't just vanish
/// from the panel (issues/bash_background_issues.md #7 point 4).
#[derive(Debug, Clone)]
pub struct BackgroundJobInfo {
    pub id: String,
    pub description: String,
    pub command: String,
    pub elapsed_secs: u64,
    /// `running` | `complete` | `failed` | `timedout` | `cancelled`
    pub status: String,
    pub running: bool,
}

/// Full snapshot of a background shell (for in-panel output views).
#[derive(Debug, Clone)]
pub struct BackgroundJobDetail {
    pub id: String,
    pub description: String,
    pub command: String,
    pub status: String,
    pub elapsed_secs: u64,
    pub exit_code: Option<i32>,
    pub running: bool,
    /// Prefer the on-disk log (may be longer than the in-memory rolling
    /// window). Truncated only when larger than [`DETAIL_OUTPUT_MAX_BYTES`].
    pub output: String,
    /// Absolute path of the append-only log file (empty when unavailable).
    pub log_path: String,
}

/// Fired whenever a session's running-job set changes (a job started or
/// reached a terminal state), so a host can push a fresh snapshot to its
/// clients instead of having them poll `/ps`.
///
/// Receives the owning session id. Called from arbitrary tool threads, so the
/// implementation must not block: the host spawns the publish itself.
pub type BackgroundJobsHook = Arc<dyn Fn(&str) + Send + Sync>;

/// Tracks background / detached shell processes for Bash tool polling.
pub struct BackgroundShellManager {
    jobs: Mutex<HashMap<String, ShellJob>>,
    /// See [`BackgroundJobsHook`]. `None` until a host installs one (tests and
    /// embedded servers run without a client to notify).
    change_hook: std::sync::RwLock<Option<BackgroundJobsHook>>,
}

impl BackgroundShellManager {
    pub fn new() -> Self {
        Self {
            jobs: Mutex::new(HashMap::new()),
            change_hook: std::sync::RwLock::new(None),
        }
    }

    /// Install the start/finish callback. Replaces any previous hook; the
    /// server installs one that pushes a `background.tasks` snapshot.
    pub fn set_change_hook(&self, hook: Option<BackgroundJobsHook>) {
        *self
            .change_hook
            .write()
            .unwrap_or_else(|error| error.into_inner()) = hook;
    }

    /// Notify the host that `session_id`'s running set changed.
    ///
    /// Called with no lock held: the hook spawns async work and re-enters this
    /// manager (to snapshot the list), which would deadlock if `jobs` were
    /// still locked.
    fn notify_changed(&self, session_id: &str) {
        let hook = self
            .change_hook
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        if let Some(hook) = hook {
            hook(session_id);
        }
    }

    async fn insert_running(
        &self,
        id: &str,
        session_id: &str,
        description: String,
        command: String,
    ) -> Result<Arc<CancelToken>, String> {
        let mut jobs = self.jobs.lock().await;
        let running_for_session = jobs
            .values()
            .filter(|job| job.session_id == session_id && job.status == ShellStatus::Running)
            .count();
        if running_for_session >= MAX_RUNNING_JOBS_PER_SESSION {
            return Err(format!(
                "background shell limit reached for this session \
                 ({running_for_session}/{MAX_RUNNING_JOBS_PER_SESSION} running)"
            ));
        }
        let running_total = jobs
            .values()
            .filter(|job| job.status == ShellStatus::Running)
            .count();
        if running_total >= MAX_RUNNING_JOBS {
            return Err(format!(
                "background shell limit reached globally \
                 ({running_total}/{MAX_RUNNING_JOBS} running across all sessions)"
            ));
        }
        let mut evicted_logs: Vec<crate::output_log::OutputLog> = Vec::new();
        if jobs.len() >= MAX_BACKGROUND_JOBS {
            // Evict the oldest *finished* jobs first (FIFO), not every
            // finished job in one sweep, so unrelated sessions' history
            // isn't wiped out by one session's churn. Never evict a job
            // whose completion notification hasn't been drained yet —
            // untracking it would silently destroy the notification before
            // the owning session ever sees it (issues/bash_background_issues.md #5).
            // `untrack_if_no_pending` re-checks under the hub lock, closing
            // the race where a job completes between the `has_notification`
            // filter above and the untrack below.
            let hub = crate::task_notify::global_hub();
            let mut finished: Vec<(String, std::time::Instant)> = jobs
                .iter()
                .filter(|(id, job)| job.status != ShellStatus::Running && !hub.has_notification(id))
                .map(|(id, job)| (id.clone(), job.started_at))
                .collect();
            finished.sort_by_key(|(_, started_at)| *started_at);
            let overflow = jobs.len() + 1 - MAX_BACKGROUND_JOBS;
            for (evict_id, _) in finished.into_iter().take(overflow) {
                if !hub.untrack_if_no_pending(&evict_id) {
                    // A completion notification raced in since the filter;
                    // keep the job (and its notification) for the session.
                    continue;
                }
                if let Some(job) = jobs.remove(&evict_id) {
                    evicted_logs.push(job.output_log);
                }
            }
        }
        if jobs.len() >= MAX_BACKGROUND_JOBS {
            return Err(format!(
                "background shell history limit reached ({MAX_BACKGROUND_JOBS} jobs)"
            ));
        }
        // Register with the task-notification hub so the session is reminded
        // about this task at turn end and pushed a <task-notification> when
        // it finishes — the model never needs to poll for completion.
        crate::task_notify::global_hub().track(
            session_id,
            id,
            crate::task_notify::TaskKind::Bash,
            &description,
        );
        let cancel = CancelToken::new();
        jobs.insert(
            id.to_string(),
            ShellJob {
                session_id: session_id.to_string(),
                description,
                command,
                status: ShellStatus::Running,
                output: String::new(),
                exit_code: None,
                started_at: std::time::Instant::now(),
                cancel: cancel.clone(),
                output_log: crate::output_log::OutputLog::new(session_id, id),
            },
        );
        drop(jobs);
        // The running set just gained a job: a client showing "N running"
        // has to learn about it without polling (`/ps` used to be the only
        // way to discover a background shell existed at all).
        self.notify_changed(session_id);
        for log in evicted_logs {
            log.remove().await;
        }
        Ok(cancel)
    }

    /// Cooperative cancel for every running job belonging to `session_id`.
    pub async fn cancel_session(&self, session_id: &str) {
        let jobs = self.jobs.lock().await;
        for job in jobs.values() {
            if job.session_id == session_id && job.status == ShellStatus::Running {
                job.cancel.cancel();
            }
        }
    }

    /// Cancel every running job of `session_id` and wait up to `wait` to see
    /// which of them really stopped. Unlike [`Self::cancel_session`] the answer
    /// says what happened: a job that is still running after the window is
    /// reported, never assumed gone.
    pub async fn cancel_session_and_wait(
        &self,
        session_id: &str,
        wait: std::time::Duration,
    ) -> BackgroundCancelReport {
        let mut requested: Vec<String> = {
            let jobs = self.jobs.lock().await;
            jobs.iter()
                .filter(|(_, job)| {
                    job.session_id == session_id && job.status == ShellStatus::Running
                })
                .map(|(id, job)| {
                    job.cancel.cancel();
                    id.clone()
                })
                .collect()
        };
        requested.sort();
        let deadline = std::time::Instant::now() + wait;
        loop {
            let still_running: Vec<String> = {
                let jobs = self.jobs.lock().await;
                requested
                    .iter()
                    .filter(|id| {
                        jobs.get(*id)
                            .is_some_and(|job| job.status == ShellStatus::Running)
                    })
                    .cloned()
                    .collect()
            };
            if still_running.is_empty() || std::time::Instant::now() >= deadline {
                let stopped = requested
                    .iter()
                    .filter(|id| !still_running.contains(id))
                    .cloned()
                    .collect();
                return BackgroundCancelReport {
                    requested,
                    stopped,
                    still_running,
                };
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
    }

    async fn append_output(&self, id: &str, chunk: &str) {
        let output_log = {
            let mut jobs = self.jobs.lock().await;
            let Some(job) = jobs.get_mut(id) else {
                return;
            };
            job.output.push_str(chunk);
            if job.output.len() > MAX_OUTPUT * 2 {
                // Rebuild the rolling window: strip the previous marker whole,
                // trim the body to the cap, then re-add the marker. Trimming
                // across a live marker would leave a partial remnant that
                // stacks under the re-added one ("...lier output truncated ...").
                if job.output.starts_with(TRUNCATION_MARKER) {
                    drop_utf8_bytes_from_front_in_place(&mut job.output, TRUNCATION_MARKER.len());
                }
                if job.output.len() > MAX_OUTPUT * 2 {
                    let overflow = job.output.len() - MAX_OUTPUT * 2;
                    drop_utf8_bytes_from_front_in_place(&mut job.output, overflow);
                }
                job.output.insert_str(0, TRUNCATION_MARKER);
            }
            job.output_log.clone()
        };
        output_log.append(chunk).await;
    }

    async fn finish(&self, id: &str, status: ShellStatus, exit_code: Option<i32>) {
        let (session_id, description, output) = {
            let mut jobs = self.jobs.lock().await;
            let Some(job) = jobs.get_mut(id) else {
                return;
            };
            job.status = status;
            job.exit_code = exit_code;
            (
                job.session_id.clone(),
                job.description.clone(),
                job.output.clone(),
            )
        };
        // Push the completion into the task-notification hub (single funnel
        // for every background-shell termination path).
        crate::task_notify::global_hub().on_bash_finished(
            &session_id,
            id,
            &description,
            status,
            exit_code,
            &output,
        );
        // The job left `Running`: the client's footer chip has to drop it.
        self.notify_changed(&session_id);
    }

    pub async fn snapshot(
        &self,
        id: &str,
    ) -> Option<(String, String, String, String, Option<i32>, bool)> {
        let job = self.jobs.lock().await.get(id)?.clone();
        Some((
            job.description,
            job.command,
            format!("{:?}", job.status).to_lowercase(),
            job.output,
            job.exit_code,
            job.status == ShellStatus::Running,
        ))
    }

    /// Snapshot one background job only if it belongs to `session_id`.
    pub async fn snapshot_for_session(
        &self,
        session_id: &str,
        id: &str,
    ) -> Option<(String, String, String, String, Option<i32>, bool)> {
        let job = self.jobs.lock().await.get(id)?.clone();
        if job.session_id != session_id {
            return None;
        }
        Some((
            job.description,
            job.command,
            format!("{:?}", job.status).to_lowercase(),
            job.output,
            job.exit_code,
            job.status == ShellStatus::Running,
        ))
    }

    /// Handle to a job's disk-backed output log, for incremental
    /// (`since_offset`) reads (issues/bash_background_issues.md #6).
    pub async fn output_log(&self, id: &str) -> Option<crate::output_log::OutputLog> {
        self.jobs
            .lock()
            .await
            .get(id)
            .map(|job| job.output_log.clone())
    }

    /// List all known background shell jobs (for TaskList unification).
    pub async fn list_jobs(&self) -> Vec<(String, String, String, bool)> {
        self.jobs
            .lock()
            .await
            .iter()
            .map(|(id, job)| {
                (
                    id.clone(),
                    job.description.clone(),
                    format!("{:?}", job.status).to_lowercase(),
                    job.status == ShellStatus::Running,
                )
            })
            .collect()
    }

    /// List background shell jobs owned by `session_id`.
    pub async fn list_jobs_for_session(
        &self,
        session_id: &str,
    ) -> Vec<(String, String, String, bool)> {
        self.jobs
            .lock()
            .await
            .iter()
            .filter(|(_, job)| job.session_id == session_id)
            .map(|(id, job)| {
                (
                    id.clone(),
                    job.description.clone(),
                    format!("{:?}", job.status).to_lowercase(),
                    job.status == ShellStatus::Running,
                )
            })
            .collect()
    }

    /// Running background jobs for one session, oldest first (for /ps panel).
    pub async fn list_running_for_session(&self, session_id: &str) -> Vec<BackgroundJobInfo> {
        self.list_for_session(session_id, 0).await
    }

    /// Background jobs for one session: every running job (oldest first),
    /// followed by up to `recent_finished_limit` most-recently-started jobs
    /// that already reached a terminal state. Keeping a bounded tail of
    /// finished jobs means a completed/failed task stays visible in the /ps
    /// panel instead of disappearing the instant it stops running
    /// (issues/bash_background_issues.md #7 point 4).
    pub async fn list_for_session(
        &self,
        session_id: &str,
        recent_finished_limit: usize,
    ) -> Vec<BackgroundJobInfo> {
        let jobs = self.jobs.lock().await;
        let mut running: Vec<(std::time::Instant, BackgroundJobInfo)> = jobs
            .iter()
            .filter(|(_, job)| job.session_id == session_id && job.status == ShellStatus::Running)
            .map(|(id, job)| {
                (
                    job.started_at,
                    BackgroundJobInfo {
                        id: id.clone(),
                        description: job.description.clone(),
                        command: job.command.clone(),
                        elapsed_secs: job.started_at.elapsed().as_secs(),
                        status: "running".to_string(),
                        running: true,
                    },
                )
            })
            .collect();
        // Sort by Instant so sub-second starts stay stable (elapsed_secs is too coarse).
        running.sort_by_key(|(started_at, _)| *started_at);
        let mut result: Vec<BackgroundJobInfo> =
            running.into_iter().map(|(_, info)| info).collect();

        if recent_finished_limit > 0 {
            let mut finished: Vec<(std::time::Instant, BackgroundJobInfo)> = jobs
                .iter()
                .filter(|(_, job)| {
                    job.session_id == session_id && job.status != ShellStatus::Running
                })
                .map(|(id, job)| {
                    (
                        job.started_at,
                        BackgroundJobInfo {
                            id: id.clone(),
                            description: job.description.clone(),
                            command: job.command.clone(),
                            elapsed_secs: job.started_at.elapsed().as_secs(),
                            status: format!("{:?}", job.status).to_lowercase(),
                            running: false,
                        },
                    )
                })
                .collect();
            // Most recently started first, as a proxy for most recently finished.
            finished.sort_by_key(|(started_at, _)| std::cmp::Reverse(*started_at));
            result.extend(
                finished
                    .into_iter()
                    .take(recent_finished_limit)
                    .map(|(_, info)| info),
            );
        }
        result
    }

    /// Full snapshot of one background job (for in-panel output view).
    /// Prefers the on-disk log so `/ps` can show more than the in-memory
    /// rolling window.
    pub async fn snapshot_detail(&self, id: &str) -> Option<BackgroundJobDetail> {
        let job = self.jobs.lock().await.get(id)?.clone();
        let (output, log_path) =
            load_readable_output(&job.output_log, &job.output, DETAIL_OUTPUT_MAX_BYTES).await;
        Some(BackgroundJobDetail {
            id: id.to_string(),
            description: job.description,
            command: job.command,
            status: format!("{:?}", job.status).to_lowercase(),
            elapsed_secs: job.started_at.elapsed().as_secs(),
            exit_code: job.exit_code,
            running: job.status == ShellStatus::Running,
            output,
            log_path,
        })
    }

    /// Request cancellation of a running job and wait briefly to see whether
    /// it actually reached a terminal state, so callers (model, TUI, RPC) get
    /// an honest answer instead of an unconditional "stopped" the moment the
    /// cancel flag is set (see issues/bash_background_issues.md #1).
    pub async fn stop(&self, id: &str) -> StopOutcome {
        let cancel = {
            let jobs = self.jobs.lock().await;
            let Some(job) = jobs.get(id) else {
                return StopOutcome::NotFound;
            };
            if job.status != ShellStatus::Running {
                return StopOutcome::NotFound;
            }
            job.cancel.clone()
        };
        cancel.cancel();
        let deadline =
            std::time::Instant::now() + std::time::Duration::from_millis(STOP_CONFIRM_TIMEOUT_MS);
        loop {
            let still_running = {
                let jobs = self.jobs.lock().await;
                jobs.get(id).map(|job| job.status == ShellStatus::Running)
            };
            match still_running {
                None | Some(false) => return StopOutcome::Confirmed,
                Some(true) => {}
            }
            if std::time::Instant::now() >= deadline {
                return StopOutcome::Requested;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
    }

    /// Stop one background job only if it belongs to `session_id`.
    pub async fn stop_for_session(&self, session_id: &str, id: &str) -> StopOutcome {
        let owned = {
            let jobs = self.jobs.lock().await;
            jobs.get(id).is_some_and(|job| job.session_id == session_id)
        };
        if !owned {
            return StopOutcome::NotFound;
        }
        self.stop(id).await
    }
}

/// What cancelling a session's background jobs actually achieved.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BackgroundCancelReport {
    /// Jobs that were running and got a cancel request.
    pub requested: Vec<String>,
    /// Of those, the ones observed to have stopped within the wait.
    pub stopped: Vec<String>,
    /// The ones still running when the wait ended.
    pub still_running: Vec<String>,
}

impl BackgroundCancelReport {
    pub fn as_json(&self) -> serde_json::Value {
        serde_json::json!({
            "requested": self.requested,
            "stopped": self.stopped,
            "still_running": self.still_running,
        })
    }
}

/// Outcome of [`BackgroundShellManager::stop`] — distinguishes an observed
/// termination from a cancellation request that is still in flight, so
/// callers never claim a stop that hasn't actually happened yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopOutcome {
    NotFound,
    /// The job was observed to leave `Running` within the confirm window.
    Confirmed,
    /// Cancellation was requested but the job was still running when the
    /// confirm window elapsed (e.g. a remote/kaos job that cannot be killed,
    /// or a slow-to-die process tree).
    Requested,
}

impl Default for BackgroundShellManager {
    fn default() -> Self {
        Self::new()
    }
}

pub struct BashTool {
    backgrounds: Arc<BackgroundShellManager>,
    options: BashOptions,
}

impl BashTool {
    pub fn new(backgrounds: Arc<BackgroundShellManager>, options: BashOptions) -> Self {
        Self {
            backgrounds,
            options,
        }
    }

    pub fn sandbox_policy(&self) -> &crate::sandbox::SandboxPolicy {
        &self.options.sandbox
    }

    /// Build the effective sandbox policy. The toolchain overlay is baked in
    /// by `SandboxPolicy::from_app_config` at startup; profile changes take
    /// effect on the next session.
    fn effective_sandbox(&self) -> crate::sandbox::SandboxPolicy {
        self.options.sandbox.clone()
    }
}

impl Default for BashTool {
    fn default() -> Self {
        Self::new(
            Arc::new(BackgroundShellManager::new()),
            BashOptions::default(),
        )
    }
}

#[async_trait]
impl Tool for BashTool {
    fn name(&self) -> &str {
        "Bash"
    }
    fn description(&self) -> &str {
        "Execute a shell command. Supports cwd, description, timeout (seconds), \
run_in_background, and disable_timeout (background only). Prefer TaskOutput/TaskStop \
for background jobs (shell_id/stop remain as aliases)."
    }
    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "command": {"type": "string", "description": "Shell command to execute"},
                "cwd": {
                    "type": "string",
                    "description": "The working directory in which to run the command. When omitted, the command runs in the session's working directory."
                },
                "description": {"type": "string", "description": "Short description of what this command does"},
                "timeout": {
                    "type": "integer",
                    "description": format!(
                        "Timeout in seconds. Foreground default {DEFAULT_TIMEOUT_S}s (max {MAX_TIMEOUT_S}s); \
        background default {DEFAULT_BG_TIMEOUT_S}s (max {MAX_BG_TIMEOUT_S}s). Ignored when disable_timeout=true on background."
                    )
                },
                "run_in_background": {"type": "boolean", "description": "Start in background and return a shell_id / task id immediately"},
                "disable_timeout": {"type": "boolean", "description": "If true, do not apply a timeout. Only applies when run_in_background is true."},
                "shell_id": {"type": "string", "description": "Poll a previously started background shell (prefer TaskOutput)"},
                "stop": {"type": "boolean", "description": "With shell_id, stop the background process tree (prefer TaskStop)"},
                "since_offset": {"type": "integer", "description": "With shell_id, return only output written after this byte offset (from a previous poll's next_offset) instead of a tail snapshot — for incremental catch-up on long-running jobs."}
            }
        })
    }

    fn accesses(&self, input: &Value, working_dir: &Path) -> crate::ToolAccesses {
        crate::accesses::bash_accesses(input, working_dir)
    }

    async fn execute(&self, input: Value, ctx: &ToolContext) -> anyhow::Result<ToolOutput> {
        if let Some(shell_id) = input.get("shell_id").and_then(|v| v.as_str()) {
            let has_command = input
                .get("command")
                .and_then(|v| v.as_str())
                .map(|c| !c.is_empty())
                .unwrap_or(false);
            if !has_command {
                if input.get("stop").and_then(Value::as_bool).unwrap_or(false) {
                    return Ok(match self.backgrounds.stop(shell_id).await {
                        StopOutcome::Confirmed => {
                            ToolOutput::success(format!("Stopped shell_id: {shell_id}"))
                        }
                        StopOutcome::Requested => ToolOutput::success(format!(
                            "Stop requested for shell_id: {shell_id}, but it had not \
                             terminated within {STOP_CONFIRM_TIMEOUT_MS}ms — poll again to confirm."
                        )),
                        StopOutcome::NotFound => ToolOutput::error(format!(
                            "Unknown or no longer running shell_id: {shell_id}"
                        )),
                    });
                }
                let since_offset = input.get("since_offset").and_then(Value::as_u64);
                return Ok(self.poll_shell(shell_id, since_offset).await);
            }
        }

        let command = match input.get("command").and_then(|v| v.as_str()) {
            Some(c) if !c.is_empty() => c.to_string(),
            _ => {
                return Ok(ToolOutput::error(
                    "Missing 'command' (or pass shell_id to poll)",
                ))
            }
        };

        // The user already pressed Esc: never start the command. Without this
        // a tool call that was queued behind the interrupted one (parallel
        // tool batch) would be spawned anyway and only killed on the next
        // 50ms poll — long enough for a `git commit` or `rm` to take effect.
        if ctx
            .interrupted
            .as_ref()
            .is_some_and(|flag| flag.load(std::sync::atomic::Ordering::SeqCst))
        {
            return Ok(ToolOutput::error(
                "Interrupted before the command started; it was not run.",
            ));
        }

        let risk = crate::shell_safety::analyze_shell_command(&command);
        if let crate::shell_safety::ShellRisk::Dangerous(reason) = &risk {
            return Ok(ToolOutput::error(format!(
                "Blocked dangerous shell command ({reason}). Rephrase or ask the user for confirmation with a safer variant."
            )));
        }
        if let Some(reason) =
            crate::toolchain::deny_toolchain_mutation(&command, &self.options.toolchain)
        {
            return Ok(ToolOutput::error(reason));
        }
        let safety_note = crate::shell_safety::safety_prefix(&risk).unwrap_or_default();

        let effective_sandbox = self.effective_sandbox();
        // Directories granted to this session (`/add-dir`, `tools.additional_dirs`)
        // must reach the sandbox, not just the path guard: otherwise `Bash`
        // still refuses to start in a granted root and the confinement denies
        // reading it, so the grant would be advisory only.
        let effective_sandbox =
            effective_sandbox.with_granted_dirs(&ctx.tools_config.additional_dirs);

        let description = input
            .get("description")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        let cwd = match resolve_cwd(
            input.get("cwd").and_then(|v| v.as_str()),
            &ctx.working_dir,
            &effective_sandbox,
        ) {
            Ok(cwd) => cwd,
            Err(error) => return Ok(ToolOutput::error(error.to_string())),
        };
        let run_in_background = input
            .get("run_in_background")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        tracing::info!(
            session_id = %ctx.session_id,
            cwd = %cwd.display(),
            run_in_background,
            "Executing Bash command"
        );
        let disable_timeout = input
            .get("disable_timeout")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
            && run_in_background;
        let timeout_ms = if disable_timeout {
            None
        } else {
            Some(resolve_timeout_ms(
                &input,
                run_in_background,
                self.options.default_timeout_s,
            ))
        };

        if run_in_background {
            if description.is_empty() {
                return Ok(ToolOutput::error(
                    "description is required when run_in_background=true",
                ));
            }
            let mut out = self
                .spawn_background(
                    ctx.session_id.clone(),
                    command,
                    description,
                    cwd,
                    ctx.working_dir.clone(),
                    timeout_ms,
                    effective_sandbox.clone(),
                )
                .await?;
            if !safety_note.is_empty() {
                out.content = format!("{safety_note}{}", out.content);
            }
            return Ok(out);
        }

        let mut out = self
            .run_foreground(
                ctx.session_id.clone(),
                command,
                description,
                cwd,
                ctx.working_dir.clone(),
                timeout_ms.unwrap_or(DEFAULT_TIMEOUT_S * 1000),
                ctx.interrupted.clone(),
                effective_sandbox.clone(),
                ctx.steer_signal.clone(),
            )
            .await?;
        if !safety_note.is_empty() {
            out.content = format!("{safety_note}{}", out.content);
        }
        Ok(out)
    }
}

fn resolve_timeout_ms(input: &Value, run_in_background: bool, default_fg_timeout_s: u64) -> u64 {
    if let Some(ms) = input.get("timeout_ms").and_then(|v| v.as_u64()) {
        let cap = if run_in_background {
            MAX_BG_TIMEOUT_S * 1000
        } else {
            MAX_TIMEOUT_S * 1000
        };
        return ms.min(cap).max(1000);
    }
    let default_s = if run_in_background {
        DEFAULT_BG_TIMEOUT_S
    } else {
        default_fg_timeout_s
    };
    let cap_s = if run_in_background {
        MAX_BG_TIMEOUT_S
    } else {
        MAX_TIMEOUT_S
    };
    let secs = input
        .get("timeout")
        .and_then(|v| v.as_u64())
        .unwrap_or(default_s)
        .clamp(MIN_TIMEOUT_S, cap_s);
    secs.saturating_mul(1000)
}

impl BashTool {
    async fn poll_shell(&self, shell_id: &str, since_offset: Option<u64>) -> ToolOutput {
        match self.backgrounds.snapshot(shell_id).await {
            None => ToolOutput::error(format!("Unknown shell_id: {}", shell_id)),
            Some((description, _command, status, output, exit_code, running)) => {
                let mut out = format!(
                    "shell_id: {}\nstatus: {}\ndescription: {}",
                    shell_id, status, description
                );
                if let Some(code) = exit_code {
                    out.push_str(&format!("\nexit_code: {}", code));
                }
                if let Some(offset) = since_offset {
                    let (delta, next_offset) = match self.backgrounds.output_log(shell_id).await {
                        Some(log) => log.read_from(offset).await,
                        None => (String::new(), offset),
                    };
                    out.push_str(&format!(
                        "\nsince_offset: {offset}\nnext_offset: {next_offset}"
                    ));
                    if !delta.is_empty() {
                        out.push_str("\n\n");
                        // Tail, not head: `next_offset` already advances past
                        // the whole delta, so anything dropped here is gone
                        // from every later incremental poll. Keeping the tail
                        // matches the snapshot branch below (`tail_chars`).
                        out.push_str(&tail_chars(&delta, MAX_OUTPUT));
                    } else if running {
                        out.push_str(
                            "\n\n(no new output since offset — still running, call again later)",
                        );
                    }
                    return ToolOutput::success(out);
                }
                if !output.is_empty() {
                    out.push_str("\n\n");
                    out.push_str(&tail_chars(&output, MAX_OUTPUT));
                } else if running {
                    out.push_str("\n\n(still running — call TaskOutput/Bash again with this id)");
                }
                ToolOutput::success(out)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn spawn_background(
        &self,
        session_id: String,
        command: String,
        description: String,
        cwd: PathBuf,
        session_root: PathBuf,
        timeout_ms: Option<u64>,
        sandbox: crate::sandbox::SandboxPolicy,
    ) -> anyhow::Result<ToolOutput> {
        let id = Uuid::new_v4().to_string();
        let cancel = match self
            .backgrounds
            .insert_running(&id, &session_id, description.clone(), command.clone())
            .await
        {
            Ok(cancel) => cancel,
            Err(error) => return Ok(ToolOutput::error(error)),
        };

        let mgr = self.backgrounds.clone();
        let id_clone = id.clone();
        let sandbox = sandbox.clone();
        let kaos = self.options.kaos.clone();
        let desc_for_kaos = description.clone();
        tokio::spawn(async move {
            if kaos.kind() == "ssh" {
                match run_via_kaos(
                    &kaos,
                    &command,
                    &cwd,
                    timeout_ms,
                    None,
                    Some(&cancel),
                    &desc_for_kaos,
                    &session_id,
                )
                .await
                {
                    Ok(out) => {
                        mgr.append_output(&id_clone, &out.content).await;
                        let status = if out.is_error {
                            ShellStatus::Failed
                        } else {
                            ShellStatus::Complete
                        };
                        mgr.finish(&id_clone, status, None).await;
                    }
                    Err(error) => {
                        mgr.append_output(&id_clone, &format!("Kaos failed: {error}"))
                            .await;
                        mgr.finish(&id_clone, ShellStatus::Failed, None).await;
                    }
                }
                return;
            }
            run_shell_job(
                mgr,
                id_clone,
                command,
                cwd,
                session_root,
                timeout_ms,
                cancel,
                sandbox,
            )
            .await;
        });
        Ok(ToolOutput::success(format!(
            "Background shell started: {description} (shell_id={id}). \
Also available as task_id={id} via TaskOutput/TaskStop. Its completion (status and \
output) will be delivered automatically as a <task-notification> — no polling needed."
        )))
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_foreground(
        &self,
        session_id: String,
        command: String,
        description: String,
        cwd: PathBuf,
        session_root: PathBuf,
        timeout_ms: u64,
        interrupted: Option<Arc<std::sync::atomic::AtomicBool>>,
        effective_sandbox: crate::sandbox::SandboxPolicy,
        steer_signal: Option<crate::SteerSignal>,
    ) -> anyhow::Result<ToolOutput> {
        if self.options.kaos.kind() == "ssh" {
            // Remote (kaos/SSH) exec has no local child to detach: a steer
            // cannot shorten it without abandoning the process with no handle.
            return run_via_kaos(
                &self.options.kaos,
                &command,
                &cwd,
                Some(timeout_ms),
                interrupted.as_ref(),
                None,
                &description,
                &session_id,
            )
            .await;
        }
        let (shell, flag) = shell_and_flag();
        let mut cmd =
            match effective_sandbox.command_for_session(shell, flag, &command, &cwd, &session_root)
            {
                Ok(command) => command,
                Err(error) => {
                    return Ok(ToolOutput::error(format!("Sandbox setup failed: {error}")))
                }
            };
        cmd.stdout(std::process::Stdio::piped());
        cmd.stderr(std::process::Stdio::piped());
        cmd.kill_on_drop(true);
        cmd.env("TERM", "dumb");
        configure_process_group(&mut cmd);

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => return Ok(ToolOutput::error(format!("Failed to spawn: {}", e))),
        };
        let sandbox_guard = match effective_sandbox.contain_child(&child) {
            Ok(guard) => guard,
            Err(error) => {
                terminate_process_tree(&mut child).await;
                return Ok(ToolOutput::error(format!(
                    "Sandbox containment failed: {error}"
                )));
            }
        };

        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let collected = Arc::new(Mutex::new(String::new()));
        let collected_pump = collected.clone();
        let pump = tokio::spawn(async move {
            collect_stdio(stdout, stderr, collected_pump).await;
        });

        let timeout = tokio::time::Duration::from_millis(timeout_ms);
        // A steer that lands while this command runs ends the wait instead of
        // blocking the turn: the model answers the user's input now and the
        // command keeps running as a normal background job, with the usual
        // completion <task-notification>. Esc keeps its distinct meaning —
        // kill the process tree.
        // `biased` puts the completed command first when both are ready in the
        // same poll: a command that already exited reports its real result
        // instead of becoming a background job.
        let wait_result = tokio::select! {
            biased;
            result = tokio::time::timeout(timeout, child.wait()) => WaitOutcome::Exited(result),
            _ = wait_for_interrupt(interrupted) => WaitOutcome::Interrupted,
            _ = wait_for_steer(steer_signal.as_ref()) => WaitOutcome::Steered,
        };
        let wait_result = match wait_result {
            WaitOutcome::Exited(result) => result,
            WaitOutcome::Interrupted => {
                terminate_process_tree(&mut child).await;
                join_pump(pump).await;
                let output = collected.lock().await.clone();
                let mut result =
                    "Command was interrupted and its process tree was killed.".to_string();
                if !output.is_empty() {
                    result.push_str("\n\n");
                    result.push_str(&truncate_chars(&output, MAX_OUTPUT));
                }
                return Ok(ToolOutput::error(result));
            }
            WaitOutcome::Steered => {
                // Grace window before detaching: a command that is about to
                // finish anyway (`echo`, `grep`, `git status`) reports its real
                // result. Without this, a steer landing mid-batch turned every
                // remaining quick command in that batch into a background job.
                let graced = tokio::time::timeout(
                    tokio::time::Duration::from_millis(STEER_DETACH_GRACE_MS),
                    child.wait(),
                )
                .await;
                match graced {
                    Ok(result) => Ok(result),
                    Err(_) => {
                        let child = DetachedChild {
                            child,
                            pump,
                            collected,
                            sandbox_guard,
                        };
                        return match self
                            .detach_foreground(
                                child,
                                &session_id,
                                &command,
                                &description,
                                DetachReason::Steer,
                            )
                            .await
                        {
                            Ok(out) => Ok(out),
                            // The detach was refused (background job caps).
                            // Reporting the refusal is the honest answer:
                            // waiting the command out is exactly what the
                            // steer asked us not to do.
                            Err(refusal) => Ok(ToolOutput::error(refusal)),
                        };
                    }
                }
            }
        };
        match wait_result {
            Ok(Ok(status)) => {
                join_pump(pump).await;
                let output = collected.lock().await.clone();
                let code = status.code().unwrap_or(-1);
                let mut result = String::new();
                if !description.is_empty() {
                    result.push_str(&format!("[{}]\n", description));
                }
                if output.is_empty() {
                    result.push_str("(no output)");
                } else {
                    result.push_str(&truncate_chars(&output, MAX_OUTPUT));
                }
                if code != 0 {
                    result.push_str(&format!("\nExit code: {}", code));
                    Ok(ToolOutput::error(result))
                } else {
                    Ok(ToolOutput::success(result))
                }
            }
            Ok(Err(e)) => {
                join_pump(pump).await;
                Ok(ToolOutput::error(format!("Failed to run command: {}", e)))
            }
            Err(_) => {
                if self.options.auto_background_on_timeout {
                    let child = DetachedChild {
                        child,
                        pump,
                        collected,
                        sandbox_guard,
                    };
                    match self
                        .detach_foreground(
                            child,
                            &session_id,
                            &command,
                            &description,
                            DetachReason::Timeout(timeout_ms),
                        )
                        .await
                    {
                        Ok(out) => Ok(out),
                        Err(error) => Ok(ToolOutput::error(error)),
                    }
                } else {
                    terminate_process_tree(&mut child).await;
                    join_pump(pump).await;
                    let output = collected.lock().await.clone();
                    let mut result =
                        format!("Command timed out after {}ms and was killed.", timeout_ms);
                    if !output.is_empty() {
                        result.push_str("\n\n");
                        result.push_str(&truncate_chars(&output, MAX_OUTPUT));
                    }
                    Ok(ToolOutput::error(result))
                }
            }
        }
    }

    /// Hand a still-running foreground child over to the background manager.
    ///
    /// Shared by both detach triggers — a foreground timeout
    /// (`auto_background_on_timeout`) and a steer arriving mid-command — so
    /// both leave the job in exactly the same state: registered with the
    /// task-notification hub, output flushed live, completion reported as a
    /// `<task-notification>`.
    async fn detach_foreground(
        &self,
        child: DetachedChild,
        session_id: &str,
        command: &str,
        description: &str,
        reason: DetachReason,
    ) -> Result<ToolOutput, String> {
        let DetachedChild {
            mut child,
            pump,
            collected,
            sandbox_guard,
        } = child;
        // Detach: keep the child running under BackgroundShellManager.
        let id = Uuid::new_v4().to_string();
        let desc = if description.is_empty() {
            match reason {
                DetachReason::Timeout(_) => {
                    format!("timeout-detached: {}", truncate_chars(command, 80))
                }
                DetachReason::Steer => format!("steer-detached: {}", truncate_chars(command, 80)),
            }
        } else {
            description.to_string()
        };
        let so_far = collected.lock().await.clone();
        let so_far_len = so_far.len();
        let cancel = match self
            .backgrounds
            .insert_running(&id, session_id, desc.clone(), command.to_string())
            .await
        {
            Ok(cancel) => cancel,
            Err(error) => {
                terminate_process_tree(&mut child).await;
                join_pump(pump).await;
                return Err(error);
            }
        };
        if !so_far.is_empty() {
            self.backgrounds.append_output(&id, &so_far).await;
        }
        self.backgrounds
            .append_output(&id, &detach_notice(reason))
            .await;

        let mgr = self.backgrounds.clone();
        let id_clone = id.clone();
        // `collected` keeps receiving stdio from the still-running
        // `pump` task; a periodic flush copies the delta into the
        // manager so `/ps` output is live instead of a single
        // snapshot at detach time (issues/bash_background_issues.md #2).
        let flush_offset = Arc::new(std::sync::atomic::AtomicUsize::new(so_far_len));
        // Graceful flusher shutdown: signal between flushes and
        // wait for the handle, so the final flush below never
        // overlaps an in-flight periodic flush (duplicate bytes).
        let flush_shutdown = Arc::new(tokio::sync::Notify::new());
        tokio::spawn(async move {
            let _sandbox_guard = sandbox_guard;
            let flusher = spawn_output_flusher(
                collected.clone(),
                mgr.clone(),
                id_clone.clone(),
                flush_offset.clone(),
                flush_shutdown.clone(),
            );
            let (status, code) = drive_background_child(
                mgr.clone(),
                &id_clone,
                child,
                pump,
                Some(MAX_BG_TIMEOUT_S * 1000),
                cancel,
            )
            .await;
            flush_shutdown.notify_one();
            let _ = flusher.await;
            flush_pending_output(&collected, &mgr, &id_clone, &flush_offset).await;
            mgr.finish(&id_clone, status, code).await;
        });

        Ok(ToolOutput::success(format!(
            "{}\nshell_id: {id}\ndescription: {desc}\n\
Its completion will be delivered automatically as a <task-notification> — no polling needed.",
            match reason {
                DetachReason::Timeout(ms) =>
                    format!("Command timed out after {ms}ms and was moved to the background."),
                DetachReason::Steer => "A steer arrived while this command was running, so it was \
moved to the background and the turn continues with the user's new input."
                    .to_string(),
            }
        )))
    }
}

/// What ended a foreground wait.
enum WaitOutcome<T> {
    /// The child exited (or the timeout elapsed, or the wait failed).
    Exited(T),
    /// The user pressed Esc: kill the process tree.
    Interrupted,
    /// A steer landed: detach instead of waiting.
    Steered,
}

/// Why a foreground child was handed to the background manager.
#[derive(Debug, Clone, Copy)]
enum DetachReason {
    Timeout(u64),
    Steer,
}

/// The line appended to the detached job's output log so `/ps` and the
/// completion notification explain why the job is in the background.
fn detach_notice(reason: DetachReason) -> String {
    match reason {
        DetachReason::Timeout(ms) => {
            format!("\n(foreground timed out after {ms}ms — detached to background)\n")
        }
        DetachReason::Steer => {
            "\n(a steer arrived — detached to background to keep the turn responsive)\n".to_string()
        }
    }
}

/// A foreground child plus everything needed to keep it running in the
/// background.
struct DetachedChild {
    child: Child,
    pump: tokio::task::JoinHandle<()>,
    collected: Arc<Mutex<String>>,
    sandbox_guard: crate::sandbox::SandboxProcessGuard,
}

/// Copy whatever `collected` has accumulated past `offset` into the manager
/// and advance `offset`, used both by the periodic flusher and for the final
/// catch-up flush once the child has exited.
async fn flush_pending_output(
    collected: &Arc<Mutex<String>>,
    mgr: &Arc<BackgroundShellManager>,
    id: &str,
    offset: &Arc<std::sync::atomic::AtomicUsize>,
) {
    let snapshot = collected.lock().await.clone();
    let prev = offset.load(std::sync::atomic::Ordering::SeqCst);
    if snapshot.len() > prev {
        mgr.append_output(id, &snapshot[prev..]).await;
        offset.store(snapshot.len(), std::sync::atomic::Ordering::SeqCst);
    }
}

/// Periodically flushes `collected` into the manager while a
/// foreground-timeout-detached child is still running (see
/// [`flush_pending_output`]). Exits between flushes when `shutdown` fires;
/// the caller awaits the handle before its own final flush, so the two can
/// never interleave inside [`flush_pending_output`] and double-append the
/// same bytes (a plain `abort()` could land exactly there).
fn spawn_output_flusher(
    collected: Arc<Mutex<String>>,
    mgr: Arc<BackgroundShellManager>,
    id: String,
    offset: Arc<std::sync::atomic::AtomicUsize>,
    shutdown: Arc<tokio::sync::Notify>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = tokio::time::sleep(tokio::time::Duration::from_millis(150)) => {}
                // `notify_one`, not `notify_waiters`: a signal sent while a
                // flush is in flight (no waiter registered) must not be lost.
                _ = shutdown.notified() => break,
            }
            flush_pending_output(&collected, &mgr, &id, &offset).await;
        }
    })
}

/// Shared tail for every background/detached child: wait for exit (bounded by
/// `timeout_ms` when set) or cooperative cancellation, kill the process tree
/// on timeout/cancel, and join the stdio pump. Does not call
/// [`BackgroundShellManager::finish`] — callers that need a final output
/// flush before the completion notification is computed (the
/// foreground-timeout-detach path) must do so between this call and calling
/// `finish` themselves.
async fn drive_background_child(
    mgr: Arc<BackgroundShellManager>,
    id: &str,
    mut child: Child,
    pump: tokio::task::JoinHandle<()>,
    timeout_ms: Option<u64>,
    cancel: Arc<CancelToken>,
) -> (ShellStatus, Option<i32>) {
    let waited = match timeout_ms {
        Some(ms) => {
            tokio::select! {
                result = tokio::time::timeout(tokio::time::Duration::from_millis(ms), child.wait()) => Some(result),
                _ = cancel.cancelled() => None,
            }
        }
        None => {
            tokio::select! {
                result = child.wait() => Some(Ok(result)),
                _ = cancel.cancelled() => None,
            }
        }
    };
    let status = match waited {
        Some(Ok(Ok(status))) => {
            let code = status.code();
            let st = if status.success() {
                ShellStatus::Complete
            } else {
                ShellStatus::Failed
            };
            (st, code)
        }
        Some(Ok(Err(e))) => {
            mgr.append_output(id, &format!("\nwait error: {}", e)).await;
            (ShellStatus::Failed, None)
        }
        Some(Err(_)) => {
            terminate_process_tree(&mut child).await;
            mgr.append_output(
                id,
                &format!(
                    "\n(timed out after {}ms and killed)",
                    timeout_ms.unwrap_or_default()
                ),
            )
            .await;
            (ShellStatus::TimedOut, None)
        }
        None => {
            terminate_process_tree(&mut child).await;
            mgr.append_output(id, "\n(cancelled; process tree killed)")
                .await;
            (ShellStatus::Cancelled, None)
        }
    };
    join_pump(pump).await;
    status
}

#[allow(clippy::too_many_arguments)]
async fn run_shell_job(
    mgr: Arc<BackgroundShellManager>,
    id: String,
    command: String,
    cwd: PathBuf,
    session_root: PathBuf,
    timeout_ms: Option<u64>,
    cancel: Arc<CancelToken>,
    sandbox: crate::sandbox::SandboxPolicy,
) {
    let (shell, flag) = shell_and_flag();
    let mut cmd = match sandbox.command_for_session(shell, flag, &command, &cwd, &session_root) {
        Ok(command) => command,
        Err(error) => {
            mgr.append_output(&id, &format!("Sandbox setup failed: {error}"))
                .await;
            mgr.finish(&id, ShellStatus::Failed, None).await;
            return;
        }
    };
    cmd.stdout(std::process::Stdio::piped());
    cmd.stderr(std::process::Stdio::piped());
    cmd.kill_on_drop(true);
    cmd.env("TERM", "dumb");
    configure_process_group(&mut cmd);

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            mgr.append_output(&id, &format!("Failed to spawn: {}", e))
                .await;
            mgr.finish(&id, ShellStatus::Failed, None).await;
            return;
        }
    };
    let _sandbox_guard = match sandbox.contain_child(&child) {
        Ok(guard) => guard,
        Err(error) => {
            terminate_process_tree(&mut child).await;
            mgr.append_output(&id, &format!("Sandbox containment failed: {error}"))
                .await;
            mgr.finish(&id, ShellStatus::Failed, None).await;
            return;
        }
    };

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let mgr_out = mgr.clone();
    let id_out = id.clone();
    let pump = tokio::spawn(async move {
        pump_stdio_to_mgr(stdout, stderr, mgr_out, id_out).await;
    });

    let (status, code) =
        drive_background_child(mgr.clone(), &id, child, pump, timeout_ms, cancel).await;
    mgr.finish(&id, status, code).await;
}

async fn collect_stdio(
    stdout: Option<impl AsyncReadExt + Unpin>,
    stderr: Option<impl AsyncReadExt + Unpin>,
    collected: Arc<Mutex<String>>,
) {
    let stdout_collected = collected.clone();
    let stdout_task = async move {
        if let Some(mut out) = stdout {
            let mut buf = [0u8; 4096];
            loop {
                match out.read(&mut buf).await {
                    Ok(0) => break,
                    Ok(n) => {
                        let s = String::from_utf8_lossy(&buf[..n]);
                        let mut output = stdout_collected.lock().await;
                        if output.len() < MAX_OUTPUT * 2 {
                            output.push_str(&s);
                        }
                    }
                    Err(_) => break,
                }
            }
        }
    };
    let stderr_task = async move {
        let Some(mut err) = stderr else {
            return;
        };
        let mut buf = [0u8; 4096];
        let mut first = true;
        loop {
            match err.read(&mut buf).await {
                Ok(0) => break,
                Ok(n) => {
                    let mut output = collected.lock().await;
                    if first {
                        output.push_str("\nSTDERR:\n");
                        first = false;
                    }
                    if output.len() < MAX_OUTPUT * 2 {
                        output.push_str(&String::from_utf8_lossy(&buf[..n]));
                    }
                }
                Err(_) => break,
            }
        }
    };
    tokio::join!(stdout_task, stderr_task);
}

async fn pump_stdio_to_mgr(
    stdout: Option<impl AsyncReadExt + Unpin>,
    stderr: Option<impl AsyncReadExt + Unpin>,
    mgr: Arc<BackgroundShellManager>,
    id: String,
) {
    let stdout_mgr = mgr.clone();
    let stdout_id = id.clone();
    let stdout_task = async move {
        if let Some(mut out) = stdout {
            let mut buf = [0u8; 4096];
            loop {
                match out.read(&mut buf).await {
                    Ok(0) => break,
                    Ok(n) => {
                        stdout_mgr
                            .append_output(&stdout_id, &String::from_utf8_lossy(&buf[..n]))
                            .await;
                    }
                    Err(_) => break,
                }
            }
        }
    };
    let stderr_task = async move {
        let Some(mut err) = stderr else {
            return;
        };
        let mut buf = [0u8; 4096];
        let mut first = true;
        loop {
            match err.read(&mut buf).await {
                Ok(0) => break,
                Ok(n) => {
                    if first {
                        mgr.append_output(&id, "\nSTDERR:\n").await;
                        first = false;
                    }
                    mgr.append_output(&id, &String::from_utf8_lossy(&buf[..n]))
                        .await;
                }
                Err(_) => break,
            }
        }
    };
    tokio::join!(stdout_task, stderr_task);
}

async fn wait_for_interrupt(flag: Option<Arc<std::sync::atomic::AtomicBool>>) {
    let Some(flag) = flag else {
        std::future::pending::<()>().await;
        return;
    };
    loop {
        if flag.load(std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;
    }
}

/// Resolves once the session has steer input the next model step has not
/// consumed yet, i.e. the user asked this turn to change course.
async fn wait_for_steer(signal: Option<&crate::SteerSignal>) {
    let Some(signal) = signal else {
        std::future::pending::<()>().await;
        return;
    };
    signal.wait_pending().await;
}

fn configure_process_group(command: &mut Command) {
    #[cfg(unix)]
    command.process_group(0);
}

async fn terminate_process_tree(child: &mut Child) {
    let pid = child.id();
    #[cfg(unix)]
    if let Some(pid) = pid {
        // The child is placed in its own process group before spawn.
        unsafe {
            libc::kill(-(pid as i32), libc::SIGKILL);
        }
    }
    #[cfg(windows)]
    if let Some(pid) = pid {
        let _ = tokio::time::timeout(
            tokio::time::Duration::from_secs(5),
            Command::new("taskkill")
                .args(["/PID", &pid.to_string(), "/T", "/F"])
                .status(),
        )
        .await;
    }
    let _ = child.kill().await;
    let _ = child.wait().await;
}

async fn join_pump(mut pump: tokio::task::JoinHandle<()>) {
    if tokio::time::timeout(tokio::time::Duration::from_secs(2), &mut pump)
        .await
        .is_err()
    {
        pump.abort();
        let _ = pump.await;
    }
}

fn shell_and_flag() -> (&'static str, &'static str) {
    if cfg!(target_os = "windows") {
        ("cmd", "/C")
    } else {
        ("bash", "-c")
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_via_kaos(
    kaos: &kkagent_kaos::KaosHandle,
    command: &str,
    cwd: &Path,
    timeout_ms: Option<u64>,
    interrupted: Option<&Arc<std::sync::atomic::AtomicBool>>,
    cancel: Option<&Arc<CancelToken>>,
    description: &str,
    session_id: &str,
) -> anyhow::Result<ToolOutput> {
    tracing::info!(
        %session_id,
        kaos = kaos.kind(),
        cwd = %cwd.display(),
        "Executing Bash via Kaos"
    );
    enum Outcome {
        Done(Result<kkagent_kaos::ExecResult, kkagent_kaos::KaosError>),
        TimedOut,
        Cancelled,
        Interrupted,
    }
    let exec = kaos.exec(command, Some(cwd));
    // Every stop condition races the exec itself. An absent timeout / cancel
    // token / interrupt flag is a future that never completes.
    let timeout = async {
        match timeout_ms {
            Some(ms) => tokio::time::sleep(std::time::Duration::from_millis(ms)).await,
            None => std::future::pending::<()>().await,
        }
    };
    let cancelled = async {
        match cancel {
            Some(cancel) => cancel.cancelled().await,
            None => std::future::pending::<()>().await,
        }
    };
    let outcome = tokio::select! {
        r = exec => Outcome::Done(r),
        _ = timeout => Outcome::TimedOut,
        _ = cancelled => Outcome::Cancelled,
        // Esc while a foreground remote command runs: stop waiting at once
        // instead of blocking the whole turn until the command finishes.
        _ = wait_for_interrupt(interrupted.cloned()) => Outcome::Interrupted,
    };
    let result = match outcome {
        Outcome::TimedOut => {
            return Ok(ToolOutput::error(format!(
                "Remote command timed out after {}ms ({description})",
                timeout_ms.unwrap_or_default()
            )));
        }
        Outcome::Interrupted => {
            return Ok(ToolOutput::error(
                "Interrupted: stopped waiting for the remote command. It may still be \
                 running on the remote host — kaos/SSH exec cannot be killed remotely.",
            ));
        }
        Outcome::Cancelled => {
            // kaos/SSH exec has no remote kill: cancellation only stops us
            // from waiting on it — the remote process may still be running.
            // Honest about that instead of claiming a confirmed stop
            // (issues/bash_background_issues.md #1 point 4).
            return Ok(ToolOutput::error(
                "Cancelled: stopped waiting for the remote command. It may still be \
                 running on the remote host — kaos/SSH exec cannot be killed remotely.",
            ));
        }
        Outcome::Done(result) => result,
    };
    if interrupted.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::SeqCst)) {
        return Ok(ToolOutput::error("Interrupted"));
    }
    match result {
        Ok(out) => {
            let mut body = String::new();
            if !out.stdout.is_empty() {
                body.push_str(&out.stdout);
            }
            if !out.stderr.is_empty() {
                if !body.is_empty() {
                    body.push('\n');
                }
                body.push_str(&out.stderr);
            }
            if let Some(remote_cwd) = out.cwd {
                body.push_str(&format!("\n[kaos cwd: {}]", remote_cwd.display()));
            }
            body.push_str(&format!("\n[kaos exit: {}]", out.status));
            if out.status == 0 {
                Ok(ToolOutput::success(truncate_chars(&body, MAX_OUTPUT)))
            } else {
                Ok(ToolOutput::error(truncate_chars(&body, MAX_OUTPUT)))
            }
        }
        Err(error) => Ok(ToolOutput::error(format!("Kaos exec failed: {error}"))),
    }
}

/// Run one user-typed `!cmd` in the session's workspace and return what it
/// printed.
///
/// This is the `!` prefix / Shell-mode path, not an agent turn: it runs through
/// the same sandbox policy as the `Bash` tool (so a sandboxed workspace cannot
/// be escaped with `!`), on the machine that owns the workspace, with the same
/// timeout and output-cap constants. The TUI used to spawn `sh -c` itself,
/// which ran the command on the *client* and outside every guard.
pub async fn run_oneshot_shell(
    command: &str,
    cwd: &Path,
    session_root: &Path,
    sandbox: &crate::sandbox::SandboxPolicy,
    timeout_ms: u64,
    kaos: &kkagent_kaos::KaosHandle,
) -> anyhow::Result<ShellRun> {
    if kaos.kind() == "ssh" {
        let started = std::time::Instant::now();
        let outcome = tokio::time::timeout(
            std::time::Duration::from_millis(timeout_ms),
            kaos.exec(command, Some(cwd)),
        )
        .await;
        return match outcome {
            Ok(Ok(exec)) => Ok(ShellRun {
                exit_code: Some(exec.status),
                output: truncate_chars(
                    &combine_shell_output(&exec.stdout, &exec.stderr),
                    MAX_OUTPUT,
                ),
                duration_ms: started.elapsed().as_millis() as u64,
                timed_out: false,
            }),
            Ok(Err(error)) => Err(anyhow::anyhow!("shell failed: {error}")),
            // kaos/SSH exec has no remote kill: we stop waiting, the remote
            // process may still be running. Say so instead of claiming the
            // command was stopped, and report the real elapsed time.
            Err(_) => Ok(ShellRun {
                exit_code: None,
                output: format!(
                    "(timed out after {}; stopped waiting — the command may still be \
running on the remote host)",
                    format_timeout(timeout_ms)
                ),
                duration_ms: started.elapsed().as_millis() as u64,
                timed_out: true,
            }),
        };
    }
    let started = std::time::Instant::now();
    let (shell, flag) = shell_and_flag();
    let mut cmd = sandbox.command_for_session(shell, flag, command, cwd, session_root)?;
    cmd.stdout(std::process::Stdio::piped());
    cmd.stderr(std::process::Stdio::piped());
    cmd.kill_on_drop(true);
    cmd.env("TERM", "dumb");
    configure_process_group(&mut cmd);

    let mut child = cmd
        .spawn()
        .map_err(|error| anyhow::anyhow!("failed to spawn shell: {error}"))?;
    let _guard = match sandbox.contain_child(&child) {
        Ok(guard) => guard,
        Err(error) => {
            terminate_process_tree(&mut child).await;
            return Ok(ShellRun {
                exit_code: None,
                output: format!("Sandbox containment failed: {error}"),
                duration_ms: started.elapsed().as_millis() as u64,
                timed_out: false,
            });
        }
    };

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let collected = Arc::new(Mutex::new(String::new()));
    let collected_pump = collected.clone();
    let pump = tokio::spawn(async move {
        collect_stdio(stdout, stderr, collected_pump).await;
    });

    let outcome =
        tokio::time::timeout(std::time::Duration::from_millis(timeout_ms), child.wait()).await;
    match outcome {
        Ok(Ok(status)) => {
            join_pump(pump).await;
            let mut output = collected.lock().await.clone();
            if output.trim().is_empty() {
                output = "(no output)".into();
            }
            Ok(ShellRun {
                exit_code: status.code(),
                output: truncate_chars(&output, MAX_OUTPUT),
                duration_ms: started.elapsed().as_millis() as u64,
                timed_out: false,
            })
        }
        Ok(Err(error)) => {
            join_pump(pump).await;
            Err(anyhow::anyhow!("shell failed: {error}"))
        }
        Err(_) => {
            terminate_process_tree(&mut child).await;
            join_pump(pump).await;
            let so_far = collected.lock().await.clone();
            let mut output = format!(
                "(timed out after {}; process killed)",
                format_timeout(timeout_ms)
            );
            if !so_far.trim().is_empty() {
                output.push('\n');
                output.push_str(&truncate_chars(&so_far, MAX_OUTPUT));
            }
            Ok(ShellRun {
                exit_code: None,
                output,
                duration_ms: started.elapsed().as_millis() as u64,
                timed_out: true,
            })
        }
    }
}

/// Result of one `!cmd` run.
#[derive(Debug, Clone)]
pub struct ShellRun {
    pub exit_code: Option<i32>,
    pub output: String,
    pub duration_ms: u64,
    pub timed_out: bool,
}

/// A timeout for a human-readable message: milliseconds under a second, whole
/// seconds above it.
///
/// `timeout_ms / 1000` reported a 500 ms timeout as "timed out after 0s" — the
/// message said the command gave up immediately, which is not what happened.
fn format_timeout(timeout_ms: u64) -> String {
    if timeout_ms < 1000 {
        format!("{timeout_ms}ms")
    } else if timeout_ms.is_multiple_of(1000) {
        format!("{}s", timeout_ms / 1000)
    } else {
        format!("{:.1}s", timeout_ms as f64 / 1000.0)
    }
}

fn combine_shell_output(stdout: &str, stderr: &str) -> String {
    let mut body = stdout.to_string();
    if !stderr.is_empty() {
        if !body.is_empty() {
            body.push('\n');
        }
        body.push_str(stderr);
    }
    body
}

fn resolve_cwd(
    cwd: Option<&str>,
    session_cwd: &Path,
    sandbox: &crate::sandbox::SandboxPolicy,
) -> anyhow::Result<PathBuf> {
    let requested = match cwd {
        Some(c) if !c.is_empty() => {
            let p = PathBuf::from(c);
            if p.is_absolute() {
                p
            } else {
                session_cwd.join(p)
            }
        }
        _ => session_cwd.to_path_buf(),
    };
    let (resolved, _) = sandbox.resolve_workspace_paths(&requested, session_cwd)?;
    Ok(resolved)
}

fn truncate_chars(s: &str, max: usize) -> String {
    let truncated: String = s.chars().take(max).collect();
    if s.chars().count() > max {
        format!(
            "{}\n... truncated ({} chars total)",
            truncated,
            s.chars().count()
        )
    } else {
        truncated
    }
}

/// Load output for the TUI `/ps` detail panel: prefer the on-disk append log
/// (full history past the in-memory rolling window), fall back to memory when
/// the file is empty/missing. Caps at `max_bytes` and appends the log path
/// when truncated so the user can still open the remainder.
async fn load_readable_output(
    log: &crate::output_log::OutputLog,
    memory_fallback: &str,
    max_bytes: u64,
) -> (String, String) {
    let log_path = log.path().display().to_string();
    let (content, next, total) = log.read_from_limited(0, max_bytes).await;
    if total == 0 {
        return (memory_fallback.to_string(), log_path);
    }
    let mut out = content;
    if next < total {
        out.push_str(&format!(
            "\n\n... truncated for display ({next}/{total} bytes shown). Full log: {log_path}\n"
        ));
    }
    (out, log_path)
}

/// Keep the trailing `max` characters of `s`, prefixing a marker when
/// something was dropped. Mirrors `task_notify::excerpt`'s tail semantics so
/// polling and push notifications show the same end of a long-running job's
/// output instead of disagreeing on which end matters
/// (issues/bash_background_issues.md #6).
fn tail_chars(s: &str, max: usize) -> String {
    let total = s.chars().count();
    if total <= max {
        return s.to_string();
    }
    let start = total - max;
    let tail: String = s.chars().skip(start).collect();
    format!("... earlier output omitted ({total} chars total) ...\n{tail}")
}

fn drop_utf8_bytes_from_front_in_place(value: &mut String, drop_bytes: usize) {
    if drop_bytes == 0 {
        return;
    }
    if drop_bytes >= value.len() {
        value.clear();
        return;
    }
    let mut boundary = drop_bytes;
    while boundary < value.len() && !value.is_char_boundary(boundary) {
        boundary += 1;
    }
    value.drain(..boundary);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A sub-second timeout must not be reported as "after 0s".
    ///
    /// `timeout_ms / 1000` integer division printed "timed out after 0s" for a
    /// 500 ms timeout — the message said the command gave up instantly, which
    /// is not what happened (and the same division appears in both the local
    /// and the remote/SSH timeout messages).
    #[test]
    fn a_sub_second_timeout_is_not_reported_as_zero_seconds() {
        assert_eq!(format_timeout(250), "250ms");
        assert_eq!(format_timeout(999), "999ms");
        assert_eq!(format_timeout(1000), "1s");
        assert_eq!(format_timeout(30_000), "30s");
        assert_eq!(format_timeout(1_500), "1.5s");
        for ms in [1u64, 250, 500, 999, 1000, 1500, 30_000] {
            let text = format_timeout(ms);
            assert!(
                !text.starts_with('0'),
                "{ms}ms must not format as zero: {text}"
            );
        }
        // Both timeout messages (the local kill and the remote/SSH
        // stop-waiting one) go through the formatter instead of dividing. The
        // needle is assembled so this assertion does not match itself.
        let needle = format!("format_timeout({})", "timeout_ms");
        let source = include_str!("bash.rs");
        assert_eq!(
            source.matches(needle.as_str()).count(),
            2,
            "both timeout messages format the value"
        );
    }

    fn context(interrupted: Option<Arc<std::sync::atomic::AtomicBool>>) -> ToolContext {
        ToolContext {
            working_dir: std::env::current_dir().expect("current directory"),
            session_id: "bash-test".to_string(),
            turn_id: "test-turn".into(),
            plan_file_path: None,
            image: kkagent_config::ImageConfig::default(),
            tool_call_id: None,
            interrupted,
            tools_config: kkagent_config::ToolsConfig::default(),
            model_alias: None,
            steer_signal: None,
        }
    }

    /// Redirect background-shell output logs to a throwaway tempdir so tests
    /// never write into the user's real config dir. Shared by the whole
    /// module (one `OnceLock` tempdir): the override is process-global, and
    /// per-test roots would stomp each other across concurrently running
    /// tests. The tempdir is not auto-removed at process exit (statics don't
    /// run `Drop`), which leaves at most one identifiable scratch dir under
    /// the OS temp dir.
    fn redirect_bg_output_logs() {
        static LOG_ROOT: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
        let dir = LOG_ROOT.get_or_init(|| {
            tempfile::Builder::new()
                .prefix("kkagent-test-bg-logs-")
                .tempdir()
                .expect("tempdir for bg output logs")
        });
        crate::output_log::set_root_for_tests(Some(std::sync::Arc::from(dir.path())));
    }

    /// The host's change hook fires on the two transitions a client shows: a
    /// job starting and a job reaching a terminal state. Nothing else tells
    /// the footer chip to appear or to drop a finished row.
    #[tokio::test]
    async fn change_hook_fires_on_start_and_finish() {
        let manager = BackgroundShellManager::new();
        let seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let sink = seen.clone();
        manager.set_change_hook(Some(Arc::new(move |session_id: &str| {
            sink.lock().unwrap().push(session_id.to_string());
        })));

        manager
            .insert_running("job-1", "session-1", "build".into(), "cargo build".into())
            .await
            .expect("job within limit");
        manager
            .finish("job-1", ShellStatus::Complete, Some(0))
            .await;

        assert_eq!(
            *seen.lock().unwrap(),
            vec!["session-1".to_string(), "session-1".to_string()],
            "one notification for the start and one for the finish"
        );

        // A rejected insert (over the limit) must not announce anything: the
        // session's running set did not change.
        let manager = BackgroundShellManager::new();
        let seen = Arc::new(std::sync::Mutex::new(0usize));
        let sink = seen.clone();
        manager.set_change_hook(Some(Arc::new(move |_| {
            *sink.lock().unwrap() += 1;
        })));
        for index in 0..MAX_RUNNING_JOBS_PER_SESSION {
            manager
                .insert_running(&format!("job-{index}"), "session-2", "t".into(), "t".into())
                .await
                .expect("within per-session limit");
        }
        let before = *seen.lock().unwrap();
        let _ = manager
            .insert_running("overflow", "session-2", "t".into(), "t".into())
            .await
            .expect_err("over the per-session limit");
        assert_eq!(
            *seen.lock().unwrap(),
            before,
            "a refused start leaves the running set unchanged"
        );
    }

    #[tokio::test]
    async fn limits_concurrent_background_jobs() {
        let manager = BackgroundShellManager::new();
        // Spread across sessions (fewer than MAX_RUNNING_JOBS_PER_SESSION each)
        // so the per-session cap doesn't shadow the global cap under test.
        for index in 0..MAX_RUNNING_JOBS {
            let session = format!("session-{}", index % (MAX_RUNNING_JOBS_PER_SESSION - 1));
            manager
                .insert_running(
                    &format!("job-{index}"),
                    &session,
                    "test".into(),
                    "test".into(),
                )
                .await
                .expect("job within global limit");
        }
        let error = manager
            .insert_running("overflow", "session-overflow", "test".into(), "test".into())
            .await
            .expect_err("job over the global limit must fail");
        assert!(error.contains("limit reached"));
    }

    #[tokio::test]
    async fn limits_concurrent_background_jobs_per_session() {
        let manager = BackgroundShellManager::new();
        for index in 0..MAX_RUNNING_JOBS_PER_SESSION {
            manager
                .insert_running(
                    &format!("job-{index}"),
                    "bash-test",
                    "test".into(),
                    "test".into(),
                )
                .await
                .expect("job within per-session limit");
        }
        let error = manager
            .insert_running("overflow", "bash-test", "test".into(), "test".into())
            .await
            .expect_err("job over the per-session limit must fail");
        assert!(error.contains("limit reached for this session"));
    }

    #[test]
    fn drops_utf8_only_at_character_boundaries_from_the_front() {
        let repeated = "测试内容".repeat(MAX_OUTPUT);
        let mut value = repeated.clone();
        let original_len = value.len();
        drop_utf8_bytes_from_front_in_place(&mut value, MAX_OUTPUT);
        assert!(value.len() < original_len);
        assert!(std::str::from_utf8(value.as_bytes()).is_ok());
        // Dropped from the front: what remains must be a suffix of the original.
        assert!(repeated.ends_with(&value));
    }

    #[test]
    fn cwd_defaults_to_the_session_and_schema_does_not_invite_absolute_paths() {
        let root = PathBuf::from("workspace-root");
        let sandbox = crate::sandbox::SandboxPolicy::default();
        assert_eq!(resolve_cwd(None, &root, &sandbox).unwrap(), root.clone());
        assert_eq!(
            resolve_cwd(Some("crates/core"), &root, &sandbox).unwrap(),
            root.join("crates/core")
        );

        let schema = BashTool::default().parameters_schema();
        let description = schema["properties"]["cwd"]["description"].as_str().unwrap();
        assert!(description.contains("session's working directory"));
        assert!(!description.contains("absolute or relative"));
    }

    #[test]
    fn workspace_mode_rejects_cwd_outside_session_root() {
        let session = std::env::temp_dir().join(format!("kkagent-cwd-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&session).unwrap();
        let sandbox = crate::sandbox::SandboxPolicy::from_config(&kkagent_config::SandboxConfig {
            mode: "workspace".into(),
            ..Default::default()
        })
        .unwrap();
        let outside = std::env::temp_dir();
        let err = resolve_cwd(Some(outside.to_str().unwrap()), &session, &sandbox).unwrap_err();
        assert!(
            err.to_string()
                .contains("escapes the sandbox writable root"),
            "{err}"
        );
        std::fs::remove_dir_all(&session).ok();
    }

    /// A `/add-dir` grant must be usable by a *foreground* command too.
    ///
    /// `resolve_cwd` and the executor are two separate consumers of the
    /// policy: the first accepted the granted root while the second rebuilt its
    /// own copy and refused it, so `Bash {"cwd": <granted>}` failed with
    /// "escapes the sandbox writable root" even though the directory was in
    /// `tools.additional_dirs`. The test drives the real tool, not the policy
    /// constructor, or it would have passed before the fix.
    #[cfg(unix)]
    #[tokio::test]
    async fn foreground_bash_starts_in_a_granted_directory() {
        if !crate::sandbox::workspace_sandbox_available() {
            // No bubblewrap / sandbox-exec here: `mode = "workspace"` still
            // resolves the policy to Workspace, but building the command is
            // what fails, so there is no confinement to assert on.
            eprintln!("skipped: no workspace sandbox on this machine");
            return;
        }
        let base = std::env::temp_dir().join(format!("kkagent-grant-fg-{}", uuid::Uuid::new_v4()));
        let session = base.join("session");
        let granted = base.join("granted");
        std::fs::create_dir_all(&session).unwrap();
        std::fs::create_dir_all(&granted).unwrap();
        let sandbox = crate::sandbox::SandboxPolicy::from_config(&kkagent_config::SandboxConfig {
            mode: "workspace".into(),
            ..Default::default()
        })
        .unwrap();
        let tool = BashTool::new(
            Arc::new(BackgroundShellManager::new()),
            BashOptions {
                sandbox,
                ..Default::default()
            },
        );
        let mut ctx = context(None);
        ctx.working_dir = session.clone();
        ctx.tools_config.additional_dirs = vec![granted.clone()];

        let out = tool
            .execute(
                json!({"command": "pwd", "cwd": granted.to_str().unwrap()}),
                &ctx,
            )
            .await
            .expect("bash executes");
        assert!(
            !out.content.contains("Sandbox setup failed"),
            "a granted root must be a usable foreground cwd: {}",
            out.content
        );
        assert!(
            out.content
                .contains(granted.file_name().unwrap().to_str().unwrap()),
            "the command ran in the granted root: {}",
            out.content
        );
        std::fs::remove_dir_all(&base).ok();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn foreground_interrupt_kills_the_process_tree() {
        let interrupted = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let trigger = interrupted.clone();
        tokio::spawn(async move {
            tokio::time::sleep(tokio::time::Duration::from_millis(150)).await;
            trigger.store(true, std::sync::atomic::Ordering::SeqCst);
        });

        let result = tokio::time::timeout(
            tokio::time::Duration::from_secs(4),
            BashTool::default().execute(
                json!({"command": "sleep 30", "timeout_ms": 30_000}),
                &context(Some(interrupted)),
            ),
        )
        .await
        .expect("interrupt must terminate promptly")
        .expect("tool execution");

        assert!(result.is_error);
        assert!(result.content.contains("interrupted"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn interrupted_session_never_starts_the_command() {
        let dir = tempfile::tempdir().expect("tempdir");
        let marker = dir.path().join("ran");
        let interrupted = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let mut ctx = context(Some(interrupted));
        ctx.working_dir = dir.path().to_path_buf();

        for run_in_background in [false, true] {
            let result = BashTool::default()
                .execute(
                    json!({
                        "command": format!("touch {}", marker.display()),
                        "description": "must not run",
                        "run_in_background": run_in_background,
                    }),
                    &ctx,
                )
                .await
                .expect("tool execution");

            assert!(result.is_error, "background={run_in_background}");
            assert!(
                result.content.contains("not run"),
                "background={run_in_background}: {}",
                result.content
            );
        }
        // Give a (wrongly) spawned shell time to create the marker.
        tokio::time::sleep(tokio::time::Duration::from_millis(300)).await;
        assert!(
            !marker.exists(),
            "an already-interrupted session must not spawn the command"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn kaos_foreground_exec_observes_interrupt() {
        let dir = tempfile::tempdir().expect("tempdir");
        let kaos = kkagent_kaos::KaosHandle::Local(Arc::new(kkagent_kaos::LocalKaos::new(
            dir.path().to_path_buf(),
        )));
        let interrupted = Arc::new(std::sync::atomic::AtomicBool::new(false));

        // Both foreground shapes: with and without a timeout.
        for timeout_ms in [Some(30_000), None] {
            interrupted.store(false, std::sync::atomic::Ordering::SeqCst);
            let trigger = interrupted.clone();
            tokio::spawn(async move {
                tokio::time::sleep(tokio::time::Duration::from_millis(150)).await;
                trigger.store(true, std::sync::atomic::Ordering::SeqCst);
            });
            let started = std::time::Instant::now();
            let result = tokio::time::timeout(
                tokio::time::Duration::from_secs(4),
                run_via_kaos(
                    &kaos,
                    "sleep 3",
                    dir.path(),
                    timeout_ms,
                    Some(&interrupted),
                    None,
                    "sleep",
                    "kaos-test",
                ),
            )
            .await
            .expect("interrupt must stop the wait promptly")
            .expect("tool output");

            assert!(result.is_error, "timeout={timeout_ms:?}");
            assert!(
                result.content.contains("Interrupted"),
                "timeout={timeout_ms:?}: {}",
                result.content
            );
            assert!(
                started.elapsed() < std::time::Duration::from_secs(2),
                "interrupt took {:?}",
                started.elapsed()
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn drains_stdout_and_stderr_concurrently() {
        let result = tokio::time::timeout(
            tokio::time::Duration::from_secs(8),
            BashTool::default().execute(
                json!({
                    "command": "i=0; while [ $i -lt 12000 ]; do echo out; echo err >&2; i=$((i+1)); done",
                    "timeout_ms": 7_000
                }),
                &context(None),
            ),
        )
        .await
        .expect("full pipes must not deadlock")
        .expect("tool execution");

        assert!(!result.is_error, "{}", result.content);
        assert!(result.content.contains("STDERR"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn background_job_can_be_stopped_and_polled() {
        redirect_bg_output_logs();
        let tool = BashTool::default();
        let started = tool
            .execute(
                json!({
                    "command": "sleep 30",
                    "description": "cancellable test",
                    "run_in_background": true,
                    "timeout_ms": 30_000
                }),
                &context(None),
            )
            .await
            .expect("start background job");
        let id = started
            .content
            .split("shell_id=")
            .nth(1)
            .and_then(|tail| tail.split([')', ' ', '/', '.']).next())
            .expect("shell id in start response");
        assert!(
            !id.contains("task_id"),
            "parsed shell id should be bare uuid, got {id:?} from {}",
            started.content
        );

        let stopped = tool
            .execute(json!({"shell_id": id, "stop": true}), &context(None))
            .await
            .expect("request stop");
        assert!(!stopped.is_error, "{}", stopped.content);

        let final_output = tokio::time::timeout(tokio::time::Duration::from_secs(4), async {
            loop {
                let polled = tool
                    .execute(json!({"shell_id": id}), &context(None))
                    .await
                    .expect("poll background job");
                if polled.content.contains("status: cancelled") {
                    break polled;
                }
                tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("background cancellation must finish promptly");
        assert!(final_output.content.contains("process tree killed"));
    }

    #[test]
    fn resolve_timeout_ms_clamps_zero_and_undersized_values() {
        // timeout_ms = 0 must not translate into an instant kill.
        assert_eq!(
            resolve_timeout_ms(&json!({"timeout_ms": 0}), false, 120),
            1000
        );
        // timeout (seconds) = 0 falls back to clamping at the 1s floor too.
        assert_eq!(resolve_timeout_ms(&json!({"timeout": 0}), false, 120), 1000);
        // A zero default (misconfigured bash_task_timeout_s) still floors at 1s.
        assert_eq!(resolve_timeout_ms(&json!({}), false, 0), 1000);
        // Normal values keep flowing through untouched.
        assert_eq!(resolve_timeout_ms(&json!({}), false, 120), 120_000);
        assert_eq!(
            resolve_timeout_ms(&json!({"timeout": 5}), false, 120),
            5_000
        );
        // Foreground caps at MAX_TIMEOUT_S.
        assert_eq!(
            resolve_timeout_ms(&json!({"timeout": 9_999}), false, 120),
            300_000
        );
    }

    fn context_for_session(session_id: &str) -> ToolContext {
        ToolContext {
            working_dir: std::env::current_dir().expect("current directory"),
            session_id: session_id.to_string(),
            turn_id: "test-turn".into(),
            plan_file_path: None,
            image: kkagent_config::ImageConfig::default(),
            tool_call_id: None,
            interrupted: None,
            tools_config: kkagent_config::ToolsConfig::default(),
            model_alias: None,
            steer_signal: None,
        }
    }

    async fn start_sleep_job(tool: &BashTool, session_id: &str, description: &str) -> String {
        let started = tool
            .execute(
                json!({
                    "command": "sleep 30",
                    "description": description,
                    "run_in_background": true,
                    "timeout_ms": 30_000
                }),
                &context_for_session(session_id),
            )
            .await
            .expect("start background job");
        started
            .content
            .split("shell_id=")
            .nth(1)
            .and_then(|tail| tail.split([')', ' ', '/', '.']).next())
            .unwrap_or_default()
            .to_string()
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn list_running_for_session_filters_by_session_and_status() {
        redirect_bg_output_logs();
        let tool = BashTool::default();
        let first = start_sleep_job(&tool, "session-1", "first").await;
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        let second = start_sleep_job(&tool, "session-1", "second").await;
        let _other = start_sleep_job(&tool, "session-2", "other").await;
        assert!(!first.is_empty() && !second.is_empty());

        let jobs = tool.backgrounds.list_running_for_session("session-1").await;
        assert_eq!(jobs.len(), 2, "only this session's running jobs");
        assert_eq!(jobs[0].id, first, "oldest job first");
        assert_eq!(jobs[1].id, second);
        assert_eq!(jobs[0].description, "first");
        assert_eq!(jobs[0].command, "sleep 30");
        assert_eq!(jobs[0].elapsed_secs, 0, "just started");

        assert!(
            tool.backgrounds
                .list_running_for_session("session-unknown")
                .await
                .is_empty(),
            "unknown session has no jobs"
        );

        // Stop both jobs and wait for the poller to settle the status.
        for id in [&first, &second, &_other] {
            tool.backgrounds.stop(id).await;
        }
        tokio::time::timeout(std::time::Duration::from_secs(4), async {
            loop {
                let remaining = tool.backgrounds.list_running_for_session("session-1").await;
                if remaining.is_empty() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("stopped jobs must leave the running list");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cancelling_a_session_reports_what_actually_stopped() {
        redirect_bg_output_logs();
        let tool = BashTool::default();
        let first = start_sleep_job(&tool, "session-cancel", "first").await;
        let second = start_sleep_job(&tool, "session-cancel", "second").await;
        let bystander = start_sleep_job(&tool, "session-other", "other").await;

        let report = tool
            .backgrounds
            .cancel_session_and_wait("session-cancel", std::time::Duration::from_secs(5))
            .await;
        let mut expected = vec![first.clone(), second.clone()];
        expected.sort();
        assert_eq!(report.requested, expected);
        assert_eq!(report.stopped, expected, "both jobs were seen to stop");
        assert!(report.still_running.is_empty());
        assert!(tool
            .backgrounds
            .list_running_for_session("session-cancel")
            .await
            .is_empty());
        assert_eq!(
            tool.backgrounds
                .list_running_for_session("session-other")
                .await
                .len(),
            1,
            "another session's job is untouched"
        );
        assert_eq!(report.as_json()["stopped"].as_array().unwrap().len(), 2);

        // Nothing left to cancel: an empty, honest report.
        let again = tool
            .backgrounds
            .cancel_session_and_wait("session-cancel", std::time::Duration::from_millis(100))
            .await;
        assert_eq!(again, BackgroundCancelReport::default());
        tool.backgrounds.stop(&bystander).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn snapshot_detail_reports_status_output_and_elapsed() {
        redirect_bg_output_logs();
        let tool = BashTool::default();
        let id = start_sleep_job(&tool, "session-1", "watch").await;
        assert!(!id.is_empty());

        let detail = tool
            .backgrounds
            .snapshot_detail(&id)
            .await
            .expect("detail exists");
        assert_eq!(detail.id, id);
        assert!(detail.running);
        assert_eq!(detail.status, "running");
        assert_eq!(detail.command, "sleep 30");

        tool.backgrounds.stop(&id).await;
        tokio::time::timeout(std::time::Duration::from_secs(4), async {
            loop {
                let detail = tool
                    .backgrounds
                    .snapshot_detail(&id)
                    .await
                    .expect("detail exists");
                if !detail.running {
                    assert_eq!(detail.status, "cancelled");
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("stopped job must settle to cancelled");

        assert!(tool.backgrounds.snapshot_detail("missing").await.is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn disabled_timeout_background_job_can_still_be_cancelled() {
        redirect_bg_output_logs();
        let tool = BashTool::default();
        let started = tool
            .execute(
                json!({
                    "command": "sleep 30",
                    "description": "disable_timeout cancellation",
                    "run_in_background": true,
                    "disable_timeout": true
                }),
                &context(None),
            )
            .await
            .expect("start background job");
        let id = started
            .content
            .split("shell_id=")
            .nth(1)
            .and_then(|tail| tail.split([')', ' ', '/', '.']).next())
            .expect("shell id in start response")
            .to_string();

        tool.backgrounds.stop(&id).await;

        tokio::time::timeout(std::time::Duration::from_secs(4), async {
            loop {
                let detail = tool
                    .backgrounds
                    .snapshot_detail(&id)
                    .await
                    .expect("detail exists");
                if !detail.running {
                    assert_eq!(detail.status, "cancelled");
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("disable_timeout=true job must still converge to cancelled after stop");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn detached_job_reports_incremental_output_before_it_finishes() {
        redirect_bg_output_logs();
        let tool = BashTool::default();
        let started = tool
            .execute(
                json!({
                    "command": "for i in 1 2 3 4 5; do echo line-$i; sleep 0.2; done",
                    "description": "incremental output during detach",
                    "timeout_ms": 300
                }),
                &context(None),
            )
            .await
            .expect("foreground command detaches after timeout");
        let id = started
            .content
            .split("shell_id: ")
            .nth(1)
            .and_then(|tail| tail.split(['\n', ' ']).next())
            .expect("detached shell id in timeout response")
            .to_string();

        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                let detail = tool
                    .backgrounds
                    .snapshot_detail(&id)
                    .await
                    .expect("detail exists");
                let lines = detail.output.matches("line-").count();
                if detail.running && lines >= 2 {
                    break;
                }
                assert!(
                    detail.running,
                    "job finished before the flusher proved incremental delivery"
                );
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("detached job must expose at least 2 lines of output before it finishes");

        tool.backgrounds.stop(&id).await;
    }

    /// A steer that lands while a foreground command runs must not wait for
    /// it: the command detaches into a normal background job and the turn
    /// continues immediately.
    #[cfg(unix)]
    #[tokio::test]
    async fn steer_detaches_the_running_foreground_command() {
        redirect_bg_output_logs();
        let tool = BashTool::default();
        let signal = crate::SteerSignal::default();
        let mut ctx = context(None);
        ctx.steer_signal = Some(signal.clone());
        let bumper = signal.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            bumper.mark_pending();
        });
        let started = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            tool.execute(
                json!({
                    "command": "echo started; sleep 30",
                    "description": "steered foreground command",
                    "timeout_ms": 60000
                }),
                &ctx,
            ),
        )
        .await
        .expect("a steered foreground command must not block the turn")
        .expect("command returns after detach");
        assert!(!started.is_error, "{}", started.content);
        assert!(
            started.content.contains("moved to the background"),
            "steer detach must be reported to the model, got: {}",
            started.content
        );
        let id = started
            .content
            .split("shell_id: ")
            .nth(1)
            .and_then(|tail| tail.split(['\n', ' ']).next())
            .expect("detached shell id in steer response")
            .to_string();
        let detail = tool
            .backgrounds
            .snapshot_detail(&id)
            .await
            .expect("detached job is registered with the manager");
        assert!(detail.running, "the detached command must keep running");
        tool.backgrounds.stop(&id).await;
    }

    /// The signal means "steer input the next model step has not consumed
    /// yet", so once the agent loop drains the mailbox a later command runs
    /// normally instead of being detached for input that is already in the
    /// transcript.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_drained_steer_no_longer_detaches_later_commands() {
        redirect_bg_output_logs();
        let tool = BashTool::default();
        let signal = crate::SteerSignal::default();
        signal.mark_pending();
        signal.clear_pending();
        let mut ctx = context(None);
        ctx.steer_signal = Some(signal);
        let out = tool
            .execute(
                json!({"command": "echo done", "description": "short command"}),
                &ctx,
            )
            .await
            .expect("short command runs normally");
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("done"), "{}", out.content);
        assert!(
            !out.content.contains("moved to the background"),
            "a consumed steer must not detach a command it never raced: {}",
            out.content
        );
    }

    /// A short command that finishes inside the detach grace window reports
    /// its real result instead of becoming a background job, so a steer
    /// landing mid-batch does not turn every remaining quick command into a
    /// background job.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_quick_command_survives_a_pending_steer_inside_the_grace_window() {
        redirect_bg_output_logs();
        let tool = BashTool::default();
        let signal = crate::SteerSignal::default();
        signal.mark_pending();
        let mut ctx = context(None);
        ctx.steer_signal = Some(signal);
        let out = tool
            .execute(
                json!({"command": "echo quick", "description": "quick command"}),
                &ctx,
            )
            .await
            .expect("quick command runs normally");
        assert!(!out.is_error, "{}", out.content);
        assert!(
            out.content.contains("quick"),
            "a quick command must report its real output: {}",
            out.content
        );
        assert!(
            !out.content.contains("moved to the background"),
            "a quick command must not be detached: {}",
            out.content
        );
    }

    /// A steer that arrives *after* the command exited must not turn the
    /// finished command into a background job: its real output is reported.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_steer_after_the_command_exited_does_not_detach_it() {
        redirect_bg_output_logs();
        let tool = BashTool::default();
        let signal = crate::SteerSignal::default();
        let mut ctx = context(None);
        ctx.steer_signal = Some(signal.clone());
        let bumper = signal.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(600)).await;
            bumper.mark_pending();
        });
        let out = tool
            .execute(
                json!({"command": "echo finished", "description": "finishing command"}),
                &ctx,
            )
            .await
            .expect("command completes normally");
        assert!(!out.is_error, "{}", out.content);
        assert!(
            out.content.contains("finished"),
            "the real output must survive a later steer: {}",
            out.content
        );
        assert!(
            !out.content.contains("moved to the background"),
            "a steer arriving after the command exited must not detach it: {}",
            out.content
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn append_output_keeps_accepting_data_past_the_in_memory_cap() {
        redirect_bg_output_logs();
        let manager = BackgroundShellManager::new();
        let id = "overflow-job";
        manager
            .insert_running(id, "session-1", "overflow test".into(), "test".into())
            .await
            .expect("insert running job");

        // Push well past MAX_OUTPUT * 2 so the old implementation would have
        // frozen and silently dropped every chunk after the first ~100KB.
        let chunk = "x".repeat(1024);
        for _ in 0..(MAX_OUTPUT * 2 / 1024 + 8) {
            manager.append_output(id, &chunk).await;
        }
        manager.append_output(id, "LATEST-MARKER\n").await;

        let (_, _, _, output, _, _) = manager.snapshot(id).await.expect("job exists");
        assert!(
            output.contains("LATEST-MARKER"),
            "rolling tail buffer must keep accepting new output past the cap"
        );
        assert!(
            output.len() <= MAX_OUTPUT * 2 + TRUNCATION_MARKER.len(),
            "in-memory buffer must stay bounded, got {} bytes",
            output.len()
        );

        // TUI `/ps` detail must still surface the early bytes that fell out of
        // the rolling window, via the on-disk append log.
        let detail = manager.snapshot_detail(id).await.expect("detail exists");
        assert!(
            detail.output.len() > output.len(),
            "disk-backed detail must be longer than the memory window"
        );
        assert!(
            !detail.log_path.is_empty(),
            "detail must expose the log path for the TUI"
        );
        let (disk_all, total) = manager
            .output_log(id)
            .await
            .expect("log handle")
            .read_from(0)
            .await;
        assert_eq!(total, disk_all.len() as u64);
        assert!(disk_all.ends_with("LATEST-MARKER\n"));
        assert!(disk_all.starts_with('x'));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn in_memory_window_keeps_a_single_truncation_marker_across_refills() {
        redirect_bg_output_logs();
        let manager = BackgroundShellManager::new();
        let id = "marker-stack-job";
        manager
            .insert_running(id, "session-1", "marker test".into(), "test".into())
            .await
            .expect("insert running job");

        // Two full refill rounds: after each overflow the window must carry
        // exactly one marker (no partial remnants stacking under a fresh one).
        for _ in 0..2 {
            let chunk = "y".repeat(1024);
            for _ in 0..(MAX_OUTPUT * 2 / 1024 + 8) {
                manager.append_output(id, &chunk).await;
            }
            let (_, _, _, output, _, _) = manager.snapshot(id).await.expect("job exists");
            assert!(
                output.starts_with(TRUNCATION_MARKER),
                "window must start with the truncation marker after overflow"
            );
            assert_eq!(
                output.matches(TRUNCATION_MARKER).count(),
                1,
                "exactly one marker expected, got: {:?}",
                &output[..200.min(output.len())]
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn since_offset_polling_returns_only_new_output() {
        redirect_bg_output_logs();
        let tool = BashTool::default();
        let started = tool
            .execute(
                json!({
                    "command": "echo first; sleep 0.3; echo second; sleep 5",
                    "description": "since_offset incremental poll",
                    "run_in_background": true,
                    "timeout_ms": 30_000
                }),
                &context(None),
            )
            .await
            .expect("start background job");
        let id = started
            .content
            .split("shell_id=")
            .nth(1)
            .and_then(|tail| tail.split([')', ' ', '/', '.']).next())
            .expect("shell id in start response")
            .to_string();

        // Wait for "first" to land, then poll from offset 0 to learn the
        // current next_offset (baseline for the incremental poll below).
        let baseline = tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                let polled = tool
                    .execute(json!({"shell_id": id, "since_offset": 0}), &context(None))
                    .await
                    .expect("poll from offset 0");
                if polled.content.contains("first") {
                    break polled;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("first line must appear promptly");
        assert!(!baseline.content.contains("second"));
        let next_offset: u64 = baseline
            .content
            .split("next_offset: ")
            .nth(1)
            .and_then(|tail| tail.split('\n').next())
            .and_then(|n| n.trim().parse().ok())
            .expect("next_offset in poll response");

        // Poll again from that offset once "second" has been printed: the
        // response must contain only the new line, not "first" again.
        let incremental = tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                let polled = tool
                    .execute(
                        json!({"shell_id": id, "since_offset": next_offset}),
                        &context(None),
                    )
                    .await
                    .expect("incremental poll");
                if polled.content.contains("second") {
                    break polled;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("second line must appear promptly");
        assert!(!incremental.content.contains("first"));

        tool.backgrounds.stop(&id).await;
    }
}
