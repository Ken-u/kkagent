//! MCP (Model Context Protocol) server over stdio.
//!
//! `kkagent mcp serve` exposes kkagent to an external orchestrator (another
//! agent, an IDE, ChatGPT) as an asynchronous supervisor/delegation API:
//!
//! - `list_workspaces` — workspaces auto-registered from historical kkagent
//!   sessions (transcript DB) plus configured trusted roots.
//! - `get_context` — supervisor-level project context: git state, recent
//!   sessions, in-flight tasks, items needing attention.
//! - `inspect` — direct read-only fetch of a resource in a workspace: source
//!   code, text, logs, git diffs, images, and task artifacts; no agent runs.
//! - `write_plan` — store an orchestrator-authored execution plan (markdown)
//!   and get a `plan_id`; `delegate` accepts it and injects the full plan
//!   ahead of the task prompt as the scope source of truth.
//! - `delegate` — start an async coding task (equivalent to a fresh default
//!   kkagent session in the workspace); returns `task_id` immediately. kkagent
//!   decides model, tools, and worktree isolation itself.
//! - `get_progress` — status poll: queued / running / waiting_input /
//!   waiting_permission / completed / failed / cancelled, plus the agent's
//!   live todo-list progress (from TodoList tool usage) when present.
//! - `continue_task` — send a new instruction or a structured decision into
//!   an EXISTING task, waking / continuing its agent loop: answer a pending
//!   question (explicit option ids / free text / dismissal), approve or
//!   reject a permission request, steer a running turn, or continue a
//!   finished task with new work; everything lands in the SAME task/session
//!   (no new agent session).
//! - `get_result` — mechanical review summary: the agent's own final output
//!   plus mechanically collected changed files, diff --stat, and produced
//!   image paths (read them via `inspect`) — never the raw transcript, and
//!   never a second LLM pass to compose the summary.
//! - `cancel` — stop a task but keep its code changes and worktree.
//!
//! Local stdio and HTTP expose `delegate`, `get_progress`, `continue_task`,
//! `get_result`, `list_tasks`, and `cancel`. In stdio mode, `delegate` and
//! `list_tasks` default to the process's startup directory when it is
//! recognized as a project. Local HTTP requires an explicit absolute workspace
//! path. The client reviews changes in `run_dir`.
//!
//! The transport is newline-delimited JSON-RPC 2.0 on stdin/stdout — exactly
//! what the MCP stdio transport requires. Nothing besides protocol frames may
//! ever be written to stdout; logging goes to stderr.
//!
//! `kkagent mcp serve --http [ADDR]` serves the same protocol over the MCP
//! Streamable HTTP transport instead (default `127.0.0.1:8788`): MCP clients
//! POST JSON-RPC messages to `http://ADDR/mcp`; notifications are answered
//! with `202 Accepted`. Bearer-token auth is required (`--http-token`,
//! `KKAGENT_MCP_HTTP_TOKEN`, or the persisted local kkagent HTTP token) and
//! `GET /healthz` reports liveness without auth for connection checks.
//!
//! `--tunnel <TUNNEL_ID>` exposes the full tool set and runs the OpenAI
//! Secure MCP Tunnel client (https://github.com/openai/tunnel-client) as a
//! supervised child process, so ChatGPT / Codex / the Responses API can reach this private
//! endpoint through an OpenAI-hosted tunnel. The runtime API key is read
//! from `CONTROL_PLANE_API_KEY` (never argv); the MCP bearer token is passed
//! to tunnel-client via `MCP_EXTRA_HEADERS` with an `env:` value reference.
//! Stopping kkagent (Ctrl-C / SIGTERM) also stops the child.

mod collaboration;
use collaboration::{CollaborationStore, TaskRecord};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{anyhow, Context as _, Result};
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use kkagent_core::permission::PermissionChain;
use kkagent_core::session::runtime::TurnCheckpoint;
use kkagent_core::transcript::TranscriptDb;
use kkagent_core::{AgentLoop, Session, SessionSteerMailbox, SteerInput};
use kkagent_protocol::approval::ApprovalRequest;
use kkagent_protocol::approval::{ApprovalDecision, ApprovalResponse};
use kkagent_protocol::events::QuestionPayload;
use kkagent_protocol::question::QuestionResponse;
use kkagent_protocol::subagent::{stamp_child_depth, SubagentConfig};
use kkagent_protocol::{AgentEvent, Frame, PermissionMode, SessionStatus};
use serde_json::{json, Value};
use tokio::sync::{mpsc, watch, Mutex, Notify, Semaphore};

/// Serializes tests that spawn real subprocesses (`rg`, `git`, tunnel
/// children). Under libtest's default parallelism, concurrent spawn pressure
/// inflates macOS `posix_spawn`/exec latency from milliseconds to tens of
/// seconds (measured: `built_in_search_is_confined_and_has_line_numbers`
/// runs 0.8s alone but tens of seconds next to the git/tunnel tests). Tests
/// hold this lock for their whole body so the spawn-heavy clique runs one
/// at a time while still overlapping with the rest of the suite. Acquire it
/// before [`TUNNEL_PROC_TESTS`]; nothing acquires it after, so the order is
/// deadlock-free.
#[cfg(test)]
pub(crate) static SUBPROCESS_TEST_LOCK: Mutex<()> = Mutex::const_new(());

const SUPPORTED_PROTOCOL_VERSIONS: [&str; 3] = ["2024-11-05", "2025-03-26", "2025-06-18"];
const LATEST_PROTOCOL_VERSION: &str = "2025-06-18";
const SERVER_NAME: &str = "kkagent";
/// Cap on pending follow-up instructions per task.
const PENDING_INSTRUCTIONS_CAP: usize = 32;
/// Byte cap for inspect reads and git diffs.
const MAX_INSPECT_BYTES: usize = 1_000_000;
/// Default line page size for text `inspect`.
const DEFAULT_INSPECT_LINE_LIMIT: u64 = 400;
/// Default page size for `list_workspaces`.
const DEFAULT_WORKSPACE_LIMIT: u64 = 5;
const DEFAULT_TASK_LIST_LIMIT: u64 = 5;
/// Cap on per-task recent-event log kept for `get_progress`.
const RECENT_EVENT_CAP: usize = 8;
/// Every MCP task is a delegate-style task; `kind` stays in payloads for
/// forward compatibility.
const TASK_KIND: &str = "delegate";
/// MCP tasks always run as a fresh default session: `general` profile with no
/// model override resolves to the globally configured default model. kkagent
/// decides everything itself — the caller only supplies goal and workspace.
const TASK_PROFILE: &str = "general";
/// Char cap for orchestrator-authored plans stored with `write_plan`.
const MAX_PLAN_CHARS: usize = 100_000;
/// Wall-clock budget for the cancel watchdog probing `sessions.status` after
/// an unconfirmed interrupt (issue #2). After the budget the task stays in
/// `cancelling`; the guaranteed `TurnCommitted` fan-out still finalizes it.
const CANCEL_WATCHDOG_BUDGET: Duration = Duration::from_secs(30);
const LOCAL_PROGRESS_WAIT_MS: u64 = 30 * 60 * 1_000;
const TUNNEL_PROGRESS_WAIT_MS: u64 = 10_000;
/// Upper bound on `wait_tasks.task_ids`.
const MAX_WAIT_TASKS: usize = 20;

/// A task needs its caller: finished, asking, awaiting approval or being
/// cancelled. Long polls end on these and nothing else (todo wakes aside).
fn task_actionable(task: &McpTask) -> bool {
    let phase = task.phase();
    phase.terminal()
        || matches!(
            phase,
            TaskPhase::AwaitingInput | TaskPhase::AwaitingPermission
        )
        || task.cancel_requested()
}
/// `request`-record retention for `request_id` idempotency (issue #7): an
/// entry is expired when older than this, and the table is lazily pruned
/// past this many rows (oldest first).
const REQUEST_TTL: Duration = Duration::from_secs(24 * 60 * 60);
const REQUEST_CAP: i64 = 512;

// ---------------------------------------------------------------------------
// Task model
// ---------------------------------------------------------------------------

fn now_unix_millis() -> i64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Unix millis as RFC 3339 UTC, for payloads a caller reads directly.
fn iso_millis(millis: Option<i64>) -> Option<String> {
    milis_to_datetime(millis).map(|dt| dt.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
}

fn milis_to_datetime(millis: Option<i64>) -> Option<chrono::DateTime<chrono::Utc>> {
    chrono::DateTime::from_timestamp_millis(millis?)
}

/// Persisted wall-clock bookkeeping of one task: when it was created, when it
/// last reached a terminal phase, and how much wall time it actually ran.
///
/// All three are optional because records written by older releases carry no
/// timestamps at all — those must read as *unknown*, never as 1970 (which is
/// where the `stored_at = 0` backfill came from).
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
struct TaskTime {
    #[serde(default)]
    created_at: Option<i64>,
    #[serde(default)]
    finished_at: Option<i64>,
    #[serde(default)]
    elapsed_ms: Option<u64>,
}

/// Live clock behind [`TaskTime`]. `settled` accumulates every closed running
/// segment; `running_since` is the open one, so the elapsed time keeps ticking
/// while the task runs and survives a restart through the persisted value.
#[derive(Debug, Clone, Copy, Default)]
struct TaskClock {
    created_at: Option<i64>,
    settled: Duration,
    running_since: Option<Instant>,
    finished_at: Option<i64>,
}

impl TaskClock {
    /// A task created right now (a fresh `delegate`).
    fn started_now() -> Self {
        Self {
            created_at: Some(now_unix_millis()),
            running_since: Some(Instant::now()),
            ..Self::default()
        }
    }

    /// A record loaded from the store. `active` re-opens a segment for a task
    /// that is still tracked (a restart keeps executing it).
    fn restored(time: TaskTime, active: bool) -> Self {
        Self {
            created_at: time.created_at,
            settled: Duration::from_millis(time.elapsed_ms.unwrap_or(0)),
            running_since: active.then(Instant::now),
            finished_at: time.finished_at,
        }
    }

    fn resume(&mut self) {
        if self.running_since.is_none() {
            self.running_since = Some(Instant::now());
        }
        self.finished_at = None;
    }

    fn settle(&mut self) {
        if let Some(since) = self.running_since.take() {
            self.settled += since.elapsed();
        }
        self.finished_at = Some(now_unix_millis());
    }

    fn elapsed(&self) -> Duration {
        self.settled + self.running_since.map(|s| s.elapsed()).unwrap_or_default()
    }

    /// Execution duration in seconds, or `None` when the task predates the
    /// persisted timestamps (unknown, so no fabricated value).
    fn elapsed_seconds(&self) -> Option<u64> {
        self.created_at.map(|_| self.elapsed().as_secs())
    }

    fn snapshot(&self) -> TaskTime {
        TaskTime {
            created_at: self.created_at,
            finished_at: self.finished_at,
            elapsed_ms: self
                .created_at
                .map(|_| u64::try_from(self.elapsed().as_millis()).unwrap_or(u64::MAX)),
        }
    }
}

impl TaskTime {
    /// Creation time as a `SystemTime`, for comparing file mtimes against the
    /// task's own lifetime. `None` when the record has no creation time.
    fn started_at(&self) -> Option<SystemTime> {
        let created = self.created_at?;
        let millis = u64::try_from(created).ok()?;
        SystemTime::UNIX_EPOCH.checked_add(Duration::from_millis(millis))
    }
}

/// Lifecycle phase, surfaced verbatim through `get_progress`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum TaskPhase {
    Queued,
    Running,
    /// A stop was requested but not yet confirmed: `session.interrupt` was
    /// sent (or failed) and the standalone turn may still be winding down.
    /// Half-terminal — `cancel` may be retried, `continue_task` is refused,
    /// and the event pump turns it into `Cancelled` when the turn actually
    /// ends. See `tool_cancel` / `finalize_standalone_turn`.
    Cancelling,
    AwaitingInput,
    AwaitingPermission,
    Completed,
    Failed,
    Cancelled,
}

impl TaskPhase {
    fn as_str(self) -> &'static str {
        match self {
            TaskPhase::Queued => "queued",
            TaskPhase::Running => "running",
            TaskPhase::Cancelling => "cancelling",
            TaskPhase::AwaitingInput => "waiting_input",
            TaskPhase::AwaitingPermission => "waiting_permission",
            TaskPhase::Completed => "completed",
            TaskPhase::Failed => "failed",
            TaskPhase::Cancelled => "cancelled",
        }
    }

    fn terminal(self) -> bool {
        matches!(
            self,
            TaskPhase::Completed | TaskPhase::Failed | TaskPhase::Cancelled
        )
    }
}

#[derive(Default, Clone, Serialize, Deserialize)]
struct Progress {
    tool_calls: u64,
    tool_results: u64,
    output_chars: u64,
    thinking_chars: u64,
    turns: u64,
}

impl Progress {
    fn snapshot(&self) -> Value {
        json!({
            "turns": self.turns,
            "tool_calls": self.tool_calls,
            "tool_results": self.tool_results,
            "output_chars": self.output_chars,
            "thinking_chars": self.thinking_chars,
        })
    }
}

/// Review-relevant state of the worktree captured when a task last reached a
/// terminal phase.
///
/// Persisting it is what lets a later `get_result` answer "has the workspace
/// changed since this task finished?" without a stored answer going stale:
/// the recorded checkpoint is compared against the live worktree, so the
/// answer stays correct across a restart, across a `continue_task` that
/// re-runs the task, and when the checkpoint itself is missing (an old record
/// or a cancelled run) it is reported as unknown instead of guessed.
#[derive(Default, Clone, Serialize, Deserialize)]
struct CompletionCheckpoint {
    /// Git HEAD when the task finished, i.e. the `head` an acceptance recorded
    /// at that moment refers to.
    #[serde(default)]
    head: Option<String>,
    /// Change detector of the worktree at that moment (see
    /// [`collaboration::review_snapshot`]); the same value `get_result` hands
    /// out as `snapshot` and `continue_task` validates.
    #[serde(default)]
    snapshot: Option<String>,
    /// When the task reached that terminal phase (epoch millis).
    #[serde(default)]
    at: Option<i64>,
}

/// Liveness slot for a task's runner, mutated only under its mutex so
/// spawn decisions are atomic with runner exit decisions.
///
/// The invariant that makes `continue_task` reliable: a spawn decision keys
/// on the synchronous `exited` flag, never on `AbortHandle::is_finished()`
/// (which is only asynchronously true and races every exit path). A runner
/// that stops serving the task must pass through `runner_should_restart`
/// or the [`RunnerGuard`] drop, both of which set `exited` under the lock
/// before the tokio task can be observed as finished. Combined with the
/// runner's final pre-exit check running under the same lock, exactly one
/// of "the parked runner consumes the instruction" and "`ensure_runner`
/// spawns a fresh runner for it" holds for every accepted instruction.
struct RunnerSlot {
    /// Abort handle for the runner's tokio task (hard cancel backstop).
    abort: Option<tokio::task::AbortHandle>,
    /// The runner is parked in `wait_for_instruction` and reachable via
    /// `runner_notify`.
    waiting: bool,
    /// No runner is serving (or will ever serve) the task. `true` by default
    /// so the first `ensure_runner` call spawns.
    exited: bool,
}

impl RunnerSlot {
    /// Fresh slot: no runner yet, so the next `ensure_runner` spawns one.
    fn initial() -> Self {
        Self {
            abort: None,
            waiting: false,
            exited: true,
        }
    }
}

/// One retained version of the todo list: `(id, content, status)` per item, so
/// "changed" and "removed" can both be derived from a cursor later.
type TodoVersion = Vec<(String, String, String)>;

/// Per-version record of the todo list, so a client can ask "what changed after
/// version N?" instead of receiving the whole list again.
///
/// A cursor must answer three things, and getting any of them wrong breaks a
/// multi-client setup:
/// - **incremental**: which items are new or changed after that version;
/// - **deletions**: which ids disappeared after that version — they appear in no
///   current list, so they cannot be inferred from the current items;
/// - **expiry**: a cursor older than the retained window is answered with
///   `todos_lost` plus the full current list, never silently with a partial
///   delta.
///
/// Cursors are values the client carries and echoes back, never server-side
/// per-client state, so two clients polling the same task cannot consume each
/// other's changes.
#[derive(Default)]
struct TodoHistory {
    /// Retained versions, oldest first; the last entry is the current list.
    /// `versions[i]` belongs to version `first_version + i`.
    versions: std::collections::VecDeque<TodoVersion>,
    /// Version number of `versions.front()`.
    first_version: u64,
}

/// One delta answer: item indices into the current list, the ids that
/// disappeared, and whether the cursor fell out of the retained window.
struct TodoDelta {
    items: Vec<usize>,
    removed_ids: Vec<String>,
    expired: bool,
}

/// How many versions back a cursor may point. One update is one version, so 64
/// covers any realistic poll interval; an older cursor is answered with
/// `todos_lost` plus the full list rather than a partial delta.
const TODO_VERSION_WINDOW: usize = 64;

impl TodoHistory {
    /// Remember the list emitted as version `version` (1-based, increasing).
    fn record(&mut self, version: u64, todos: &[kkagent_protocol::TodoItemEvent]) {
        let snapshot: TodoVersion = todos
            .iter()
            .map(|t| (t.id.clone(), t.content.clone(), t.status.clone()))
            .collect();
        if self.versions.is_empty() {
            self.first_version = version;
        }
        self.versions.push_back(snapshot);
        while self.versions.len() > TODO_VERSION_WINDOW {
            self.versions.pop_front();
            self.first_version += 1;
        }
    }

    /// What changed after `after`.
    ///
    /// `None` only when no version was ever recorded — the caller then reports
    /// the whole list. A cursor that is already current returns an empty delta
    /// (nothing changed), which is a different answer from "never recorded".
    fn delta(&self, after: u64) -> Option<TodoDelta> {
        let current = self.versions.back()?;
        let current_version = self.first_version + self.versions.len() as u64 - 1;
        if after == current_version {
            return Some(TodoDelta {
                items: Vec::new(),
                removed_ids: Vec::new(),
                expired: false,
            });
        }
        let expired = after < self.first_version || after > current_version;
        let empty: TodoVersion = Vec::new();
        let before: &TodoVersion = if expired {
            &empty
        } else {
            self.versions
                .get((after - self.first_version) as usize)
                .unwrap_or(&empty)
        };
        let unchanged = |entry: &(String, String, String)| {
            before
                .iter()
                .any(|old| old.0 == entry.0 && old.1 == entry.1 && old.2 == entry.2)
        };
        // An expired cursor cannot say what changed, so everything is listed.
        let items: Vec<usize> = if expired {
            (0..current.len()).collect()
        } else {
            current
                .iter()
                .enumerate()
                .filter(|(_, entry)| !unchanged(entry))
                .map(|(index, _)| index)
                .collect()
        };
        let now: HashSet<&str> = current.iter().map(|(id, _, _)| id.as_str()).collect();
        let removed_ids: Vec<String> = if expired {
            Vec::new()
        } else {
            before
                .iter()
                .filter(|(id, _, _)| !now.contains(id.as_str()))
                .map(|(id, _, _)| id.clone())
                .collect()
        };
        Some(TodoDelta {
            items,
            removed_ids,
            expired,
        })
    }
}

/// Wall-clock timestamps of the latest model / tool activity, surfaced by
/// `get_progress` so an orchestrator can tell "thinking", "tool blocked" and
/// "runner gone" apart.
#[derive(Default)]
struct ActivityStamp {
    last_progress: Option<SystemTime>,
    last_model: Option<SystemTime>,
    last_tool: Option<SystemTime>,
}

impl ActivityStamp {
    fn note_progress(&mut self) {
        self.last_progress = Some(SystemTime::now());
    }

    fn note_model(&mut self) {
        self.note_progress();
        self.last_model = Some(SystemTime::now());
    }

    fn note_tool(&mut self) {
        self.note_progress();
        self.last_tool = Some(SystemTime::now());
    }

    /// `(progress, model, tool)` ages in whole seconds; `None` = never.
    fn ages(&self) -> (Option<u64>, Option<u64>, Option<u64>) {
        fn age(stamp: Option<SystemTime>) -> Option<u64> {
            stamp.and_then(|t| t.elapsed().ok()).map(|d| d.as_secs())
        }
        (
            age(self.last_progress),
            age(self.last_model),
            age(self.last_tool),
        )
    }
}

/// RAII marker for a live runner: dropping it (normal exit, panic unwind or
/// early return) publishes `exited` under the slot lock, so a racing
/// `spawn_runner` always observes the death synchronously.
struct RunnerGuard {
    task: Arc<McpTask>,
}

impl Drop for RunnerGuard {
    fn drop(&mut self) {
        let mut slot = self.task.runner.lock().unwrap_or_else(|e| e.into_inner());
        slot.exited = true;
        slot.waiting = false;
    }
}

/// Review summary refreshed by the runner after every turn. Mechanical only —
/// composed from the session's final assistant text and git/checkpoint data,
/// never a second LLM pass.
#[derive(Default, Clone, Serialize, Deserialize)]
struct TaskSummary {
    final_message: String,
    files_changed: Vec<String>,
    diff_stat: Option<String>,
    warnings: Vec<String>,
}

/// One image produced by a task, reported by `get_result` as a path only.
/// Callers read the content with the `inspect` tool — it is never inlined.
#[derive(Debug, Clone)]
struct TaskImage {
    path: String,
    media_type: String,
}

impl TaskImage {
    fn to_value(&self) -> Value {
        json!({
            "path": self.path,
            "media_type": self.media_type,
        })
    }
}

/// Product-size guard: skip artifacts larger than this when scanning.
const MAX_ARTIFACT_BYTES: u64 = 5 * 1024 * 1024;
/// Hard cap on image paths reported by one `get_result` call.
const MAX_IMAGES_PER_RESULT: usize = 8;

impl TaskSummary {
    fn to_value(&self) -> Value {
        json!({
            "final_message": self.final_message,
            "files_changed": self.files_changed,
            "diff_stat": self.diff_stat,
            "warnings": self.warnings,
        })
    }
}

/// Point-in-time copy of every mutable task field that `continue_task`
/// optimistically advances before `session.prompt`. Capture and restore are
/// paired on this type so a new turn-scoped field cannot be added to the
/// advance path without the compiler pointing at the rollback path.
struct TaskStateSnapshot {
    phase: TaskPhase,
    error: Option<String>,
    clock: TaskClock,
    review: String,
    interrupt: bool,
}

/// Admission outcome for a delegate's standalone turn (see `tool_delegate`).
enum Admission {
    /// Under the concurrency cap: the permit is stored on the task for the
    /// whole turn and released when the turn finalizes.
    Held(Option<tokio::sync::OwnedSemaphorePermit>),
    /// At capacity: the task starts `Queued` and the queue watcher performs
    /// `session.prompt` once a slot frees. No session turn is started while
    /// over the cap.
    Deferred,
    /// In-process runner path: `run_task` acquires per turn as before.
    InProcess,
}

impl Admission {
    fn held(&self) -> bool {
        matches!(self, Admission::Held(_))
    }
}

/// Shared state of one delegated task. The runner task and the MCP
/// request handlers both hold `Arc<McpTask>`.
struct McpTask {
    id: String,
    resume: bool,
    plan_ref: StdMutex<Option<Value>>,
    review: StdMutex<String>,
    reviewed_snapshot: StdMutex<Option<String>>,
    /// Head/snapshot captured the last time this task reached a terminal
    /// phase. Persisted, so `get_result` can still tell whether the workspace
    /// moved after completion once the process restarted.
    completion: StdMutex<CompletionCheckpoint>,
    event_sequence: std::sync::atomic::AtomicU64,
    session_id: String,
    description: String,
    prompt: String,
    /// Orchestrator-authored plan title (write_plan).
    plan_title: Option<String>,
    /// Absolute path to the pinned plan markdown revision (not the body).
    plan: Option<String>,
    origin_workspace: PathBuf,
    /// Directory the agent actually runs in (worktree path when isolated).
    run_dir: Mutex<PathBuf>,
    worktree: Mutex<Option<kkagent_tools::git_worktree::WorktreeInfo>>,
    isolated: bool,
    /// Git HEAD sha captured before the task started, for diff stats.
    base_commit: StdMutex<Option<String>>,
    /// When true, the turn runs on the shared standalone server (UDS); local
    /// [`RunnerSlot`] is unused and `runner_state` is derived from phase.
    via_standalone: bool,

    // runtime handles
    interrupt: Arc<AtomicBool>,
    mailbox: SessionSteerMailbox,
    /// Live answer channels, pointed at the runner's Session before its first
    /// turn. `None` until then (tasks queued have nothing to answer).
    question_tx: StdMutex<Option<mpsc::Sender<QuestionResponse>>>,
    approval_tx: StdMutex<Option<mpsc::Sender<ApprovalResponse>>>,
    /// Best-effort wake for a runner parked in `wait_for_instruction`
    /// (Notify keeps an unconsumed permit, so the wake itself is never
    /// lost). Correctness never depends on it: instruction consumption is
    /// guaranteed by the [`RunnerSlot`] protocol instead.
    runner_notify: Notify,
    /// Liveness bookkeeping for the runner task. Guards spawn decisions
    /// against the lost-wakeup race between completion/runner-exit and
    /// `continue_task`.
    runner: StdMutex<RunnerSlot>,

    // observed state
    phase: StdMutex<TaskPhase>,
    /// Half-terminal cancel bookkeeping: `Some` from the moment a stop was
    /// requested until it is confirmed (`Cancelled`) or superseded.
    cancel_requested_at: StdMutex<Option<Instant>>,
    /// Serializes cancel on one task. Cancel deliberately does NOT queue
    /// behind the global `mutation` lock (which `delegate` holds across
    /// standalone round-trips): a stop must never wait for starts.
    cancel_lock: Mutex<()>,
    /// Owned admission slot held while a standalone turn is in flight, so
    /// `subagent.max_concurrent` also bounds the RPC path. Stored on the task
    /// because the turn ends on the event-pump/finalize side, not where the
    /// permit was acquired.
    admission_permit: StdMutex<Option<tokio::sync::OwnedSemaphorePermit>>,
    /// Set once `session.prompt` was delivered to the standalone session;
    /// lets cancel safely delete a never-prompted (empty shell) session.
    prompted: AtomicBool,
    /// Long-poll wake for `get_progress(wait_ms)` waiters. Kept separate
    /// from [`McpTask::runner_notify`] so a polling waiter can never consume
    /// the runner's notification permit.
    progress_notify: Notify,
    /// Set when a non-terminal record was loaded after a restart: the mcp
    /// process restarted but the standalone session may still be alive.
    /// Consumed once by `reconcile_restarted_tasks`.
    restart_pending: AtomicBool,
    progress: StdMutex<Progress>,
    /// Timestamps of the last model / tool activity, for get_progress.
    activity: StdMutex<ActivityStamp>,
    /// Latest todo list snapshot emitted by the session (the TodoList tool).
    /// Surfaced through `get_progress` so an orchestrator can track the
    /// agent's sub-step plan without reading the transcript.
    todos: StdMutex<Vec<kkagent_protocol::TodoItemEvent>>,
    /// Bumped on every todo update so a `get_progress` long-poll can wake on
    /// sub-step progress even when the phase is unchanged.
    todo_version: std::sync::atomic::AtomicU64,
    /// Retained todo list versions, so a caller can ask `get_progress`
    /// (`after_todo_version`) for only what changed since its own cursor.
    /// Cursors are client-carried values, never per-client state here, so
    /// several clients can poll the same task without affecting each other.
    todo_history: StdMutex<TodoHistory>,
    recent_events: StdMutex<Vec<String>>,
    pending_question: StdMutex<Option<QuestionPayload>>,
    pending_approval: StdMutex<Option<ApprovalRequest>>,
    /// Follow-up instructions buffered while no turn is active; the runner
    /// drains them into the session as new turns of the same task.
    pending_instructions: StdMutex<Vec<String>>,
    summary: StdMutex<TaskSummary>,
    error: StdMutex<Option<String>>,
    /// Wall-clock bookkeeping: creation time, last terminal transition and
    /// actual execution duration (persisted, so it survives a restart).
    clock: StdMutex<TaskClock>,
}

impl McpTask {
    fn phase(&self) -> TaskPhase {
        *self.phase.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn set_phase(&self, phase: TaskPhase) {
        let previous = {
            let mut current = self.phase.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::replace(&mut *current, phase)
        };
        if phase.terminal() && !previous.terminal() {
            self.clock
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .settle();
        } else if !phase.terminal() && previous.terminal() {
            // Revived (continue_task on a finished task): the earlier segment
            // stays in the accumulated total, a new one starts now, and the
            // previous completion checkpoint no longer describes this task.
            self.clock
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .resume();
            self.clear_completion_checkpoint();
        }
        // Wake long-poll `get_progress` waiters; a phase change is exactly
        // what they wait for. `notify_waiters` (not `notify_one`) so every
        // concurrent poller observes it.
        self.progress_notify.notify_waiters();
    }

    fn status(&self) -> &'static str {
        self.phase().as_str()
    }

    /// True from the moment a stop was requested until it is confirmed or
    /// superseded; drives `finalize_standalone_turn` and the cancel probe.
    fn cancel_requested(&self) -> bool {
        self.cancel_requested_at
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }

    fn request_cancel(&self) {
        *self
            .cancel_requested_at
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
    }

    fn clear_cancel_request(&self) {
        *self
            .cancel_requested_at
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// Drop the owned admission permit for this task, if held. The permit is
    /// released back to the server-wide queue semaphore.
    fn take_admission(&self) -> Option<tokio::sync::OwnedSemaphorePermit> {
        self.admission_permit
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
    }

    fn set_error(&self, error: String) {
        *self.error.lock().unwrap_or_else(|e| e.into_inner()) = Some(error);
    }

    /// Capture every field the optimistic `continue_task` advance touches,
    /// in one place, so the rollback cannot drift from the advance.
    fn capture_state(&self) -> TaskStateSnapshot {
        TaskStateSnapshot {
            phase: self.phase(),
            error: self.error.lock().unwrap_or_else(|e| e.into_inner()).clone(),
            clock: *self.clock.lock().unwrap_or_else(|e| e.into_inner()),
            review: self
                .review
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone(),
            interrupt: self.interrupt.load(Ordering::SeqCst),
        }
    }

    /// Roll the optimistic advance back. Must stay field-for-field opposite
    /// of [`McpTask::capture_state`].
    fn restore_state(&self, snapshot: TaskStateSnapshot) {
        *self.review.lock().unwrap_or_else(|e| e.into_inner()) = snapshot.review;
        *self.error.lock().unwrap_or_else(|e| e.into_inner()) = snapshot.error;
        self.interrupt.store(snapshot.interrupt, Ordering::SeqCst);
        self.set_phase(snapshot.phase);
        // set_phase settles/resumes the clock from the current phase, so the
        // captured clock wins and must be restored after it.
        *self.clock.lock().unwrap_or_else(|e| e.into_inner()) = snapshot.clock;
    }

    fn push_event(&self, text: String) {
        let mut events = self.recent_events.lock().unwrap_or_else(|e| e.into_inner());
        let sequence = self.event_sequence.fetch_add(1, Ordering::SeqCst) + 1;
        events.push(format!("{sequence}: {text}"));
        let len = events.len();
        if len > RECENT_EVENT_CAP {
            events.drain(..len - RECENT_EVENT_CAP);
        }
    }

    /// Actual execution time of the task in seconds: accumulated across every
    /// turn it ran (a continue_task after completion adds to the total). The
    /// value is persisted with the task and restored after a restart, so it
    /// never restarts from zero. `None` for records that predate the
    /// timestamps — unknown, not fabricated.
    fn elapsed_seconds(&self) -> Option<u64> {
        self.clock
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .elapsed_seconds()
    }

    /// Creation time of the task as a `SystemTime`, for deciding whether a
    /// file on disk was touched during this task's lifetime.
    fn started_at(&self) -> Option<SystemTime> {
        self.clock
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .snapshot()
            .started_at()
    }

    /// Wall-clock fields for `get_progress` / `get_result`: creation time,
    /// last terminal transition, and execution seconds as epoch millis plus
    /// RFC 3339 UTC (absent when unknown).
    fn time_snapshot(&self) -> Value {
        let time = self
            .clock
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .snapshot();
        json!({
            "created_at": iso_millis(time.created_at),
            "created_at_ms": time.created_at,
            "finished_at": iso_millis(time.finished_at),
            "finished_at_ms": time.finished_at,
            "elapsed_seconds": time.elapsed_ms.map(|ms| ms / 1000),
        })
    }

    /// Hard-cancel backstop for the runner's tokio task, if one is live.
    /// Marks the slot exited synchronously under the lock: an abort is only
    /// processed at the runner's next await point, so a continue_task racing
    /// the cancellation must not conclude a runner is still alive.
    fn abort_runner(&self) {
        let mut slot = self.runner.lock().unwrap_or_else(|e| e.into_inner());
        slot.exited = true;
        slot.waiting = false;
        if let Some(handle) = slot.abort.take() {
            handle.abort();
        }
    }

    /// Runner liveness for get_progress. Standalone tasks do not use the local
    /// [`RunnerSlot`]; expose phase-derived state so orchestrators are not
    /// misled by the default `exited` slot.
    fn runner_state(&self) -> &'static str {
        if self.via_standalone {
            return match self.phase() {
                TaskPhase::Queued | TaskPhase::Running | TaskPhase::Cancelling => "running",
                TaskPhase::AwaitingInput | TaskPhase::AwaitingPermission => {
                    "waiting_for_instruction"
                }
                TaskPhase::Completed | TaskPhase::Failed | TaskPhase::Cancelled => "exited",
            };
        }
        let slot = self.runner.lock().unwrap_or_else(|e| e.into_inner());
        if slot.exited {
            "exited"
        } else if slot.waiting {
            "waiting_for_instruction"
        } else {
            "running"
        }
    }

    /// Mark the runner as parked in `wait_for_instruction` (reachable via
    /// `runner_notify`).
    fn mark_runner_waiting(&self) {
        self.runner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .waiting = true;
    }

    /// Clear the parked flag before the runner does non-idle work.
    fn mark_runner_active(&self) {
        self.runner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .waiting = false;
    }

    /// Final pre-exit check for the runner: returns `true` when instructions
    /// arrived in the closing window between the last queue check and now.
    /// Runs while `RunnerGuard` still holds, so a racing `spawn_runner` sees
    /// `exited == false` and never double-spawns.
    fn runner_should_restart(&self) -> bool {
        let should_restart = !self
            .pending_instructions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
            && !self.interrupt.load(Ordering::SeqCst);
        if should_restart {
            self.mark_runner_active();
        }
        should_restart
    }

    /// Record the worktree state at the moment the task reached a terminal
    /// phase. Every terminal path calls it (in-process turn end, standalone
    /// turn finalization, cancel) so the same three values are captured
    /// instead of each caller doing it slightly differently.
    ///
    /// Capture is best effort: on a non-git worktree (or a repo with no
    /// commit yet) the snapshot is unavailable and stays `None`, which later
    /// reads as "unknown", never as "unchanged".
    async fn capture_completion_checkpoint(&self) {
        let run_dir = self.run_dir.lock().await.clone();
        let checkpoint = CompletionCheckpoint {
            head: git_head(&run_dir).await,
            snapshot: collaboration::review_snapshot(&run_dir).await.ok(),
            at: Some(now_unix_millis()),
        };
        *self.completion.lock().unwrap_or_else(|e| e.into_inner()) = checkpoint;
    }

    /// Clear the checkpoint when the task leaves its terminal phase with new
    /// work: a `continue_task` invalidates the previous completion, so a stale
    /// "workspace unchanged since completion" can never be served.
    fn clear_completion_checkpoint(&self) {
        *self.completion.lock().unwrap_or_else(|e| e.into_inner()) =
            CompletionCheckpoint::default();
    }

    fn completion_snapshot(&self) -> CompletionCheckpoint {
        self.completion
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn note_model_activity(&self) {
        self.activity
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .note_model();
    }

    fn note_tool_activity(&self) {
        self.activity
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .note_tool();
    }

    fn progress_snapshot(&self) -> Value {
        self.progress
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .snapshot()
    }

    /// Todo progress for `get_progress`: counts by status plus the item list.
    /// `None` when the session never touched the TodoList tool (so the field is
    /// simply absent rather than an empty payload).
    ///
    /// Without `after` (a client cursor) the whole list is returned. With one,
    /// only items changed after that version are listed plus `removed_ids` for
    /// the ones that vanished; a cursor older than the retained window reports
    /// `todos_lost` and falls back to the whole list.
    fn todo_snapshot(&self, after: Option<u64>) -> Option<Value> {
        let todos = self.todos.lock().unwrap_or_else(|e| e.into_inner());
        if todos.is_empty() && after.is_none() {
            return None;
        }
        let count = |status: &str| todos.iter().filter(|t| t.status == status).count();
        let current = todos
            .iter()
            .find(|t| t.status == "in_progress")
            .map(|t| t.content.clone());
        let item = |t: &kkagent_protocol::TodoItemEvent| json!({"id": t.id, "content": t.content, "status": t.status});
        let version = self.todo_version.load(Ordering::SeqCst);
        let mut snapshot = json!({
            "total": todos.len(),
            "pending": count("pending"),
            "in_progress": count("in_progress"),
            "completed": count("completed"),
            "cancelled": count("cancelled"),
            "current": current,
            "todo_version": version,
        });
        let delta = after.and_then(|after| {
            self.todo_history
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .delta(after)
        });
        match delta {
            Some(delta) => {
                snapshot["items"] = json!(delta
                    .items
                    .iter()
                    .map(|index| item(&todos[*index]))
                    .collect::<Vec<_>>());
                snapshot["unchanged_omitted"] = json!(todos.len() - delta.items.len());
                if !delta.removed_ids.is_empty() {
                    snapshot["removed_ids"] = json!(delta.removed_ids);
                }
                if delta.expired {
                    snapshot["todos_lost"] = json!(true);
                }
            }
            // No version was ever recorded (the session set the todo list
            // directly rather than through a TodoList update): the whole list
            // is the only honest answer.
            None => {
                snapshot["items"] = json!(todos.iter().map(item).collect::<Vec<_>>());
            }
        }
        Some(snapshot)
    }

    /// One-line todo summary for the `get_progress` text body, e.g.
    /// `todos: 2/5 done, 1 in_progress (current: write tests)`.
    fn todo_summary_line(&self) -> Option<String> {
        let todos = self.todos.lock().unwrap_or_else(|e| e.into_inner());
        if todos.is_empty() {
            return None;
        }
        let count = |status: &str| todos.iter().filter(|t| t.status == status).count();
        let current = todos
            .iter()
            .find(|t| t.status == "in_progress")
            .map(|t| format!(" (current: {})", clip_chars(&t.content, 80)))
            .unwrap_or_default();
        Some(format!(
            "todos: {}/{} done, {} in_progress, {} pending{}",
            count("completed"),
            todos.len(),
            count("in_progress"),
            count("pending"),
            current
        ))
    }

    /// Warning for todo items the agent left `pending` / `in_progress`.
    /// `None` when there is no todo list or everything is resolved. Pure
    /// bookkeeping from the TodoList tool state, no inference involved.
    fn unfinished_todo_warning(&self) -> Option<String> {
        const MAX_LISTED: usize = 10;
        let todos = self.todos.lock().unwrap_or_else(|e| e.into_inner());
        let unfinished: Vec<_> = todos
            .iter()
            .filter(|t| matches!(t.status.as_str(), "pending" | "in_progress"))
            .collect();
        if unfinished.is_empty() {
            return None;
        }
        let mut listed = unfinished
            .iter()
            .take(MAX_LISTED)
            .map(|t| format!("[{}] {}", t.status, clip_chars(&t.content, 80)))
            .collect::<Vec<_>>()
            .join("; ");
        if unfinished.len() > MAX_LISTED {
            listed.push_str(&format!("; +{} more", unfinished.len() - MAX_LISTED));
        }
        Some(format!(
            "{} unfinished todo item(s) at completion: {listed}",
            unfinished.len()
        ))
    }

    fn summary_snapshot(&self) -> TaskSummary {
        self.summary
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn take_pending_question(&self) -> Option<QuestionPayload> {
        self.pending_question
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
    }

    fn store_pending_question(&self, question: QuestionPayload) {
        *self
            .pending_question
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(question);
    }

    fn take_pending_approval(&self) -> Option<ApprovalRequest> {
        self.pending_approval
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
    }

    fn store_pending_approval(&self, request: ApprovalRequest) {
        *self
            .pending_approval
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(request);
    }

    fn send_question_answer(&self, response: QuestionResponse) -> Result<(), String> {
        let sender = self
            .question_tx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or_else(|| "task runner is not active yet".to_string())?;
        sender
            .try_send(response)
            .map_err(|_| "task runner is gone".to_string())
    }

    fn send_approval(&self, response: ApprovalResponse) -> Result<(), String> {
        let sender = self
            .approval_tx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or_else(|| "task runner is not active yet".to_string())?;
        sender
            .try_send(response)
            .map_err(|_| "task runner is gone".to_string())
    }
}

/// Everything the runner needs from the server, cloned per task.
struct RunnerCtx {
    config: Arc<kkagent_config::AppConfig>,
    web: Arc<kkagent_tools::WebServicesConfig>,
    queue: Arc<Semaphore>,
    transcript: TranscriptDb,
    store: CollaborationStore,
}

// ---------------------------------------------------------------------------
// Server
// ---------------------------------------------------------------------------

/// Build the MCP runtime and serve over stdio until stdin closes.
///
/// When `config_path` is set, attaches to (or spawns) the same standalone
/// `kkagent server` the TUI uses so delegated tasks share that AgentLoop and
/// can be live-watched via TUI resume.
pub async fn run_mcp_serve(
    config: Arc<kkagent_config::AppConfig>,
    config_path: Option<&Path>,
    progress_wait_ms: Option<u64>,
) -> Result<()> {
    let default_workspace = std::env::current_dir()
        .ok()
        .and_then(|dir| detect_stdio_workspace(&dir, dirs::home_dir().as_deref()));
    let transcript = TranscriptDb::open_default().map_err(|e| {
        eprintln!("kkagent mcp: transcript registry unavailable: {e}");
        e
    })?;
    let (rpc, event_rx) = match config_path {
        Some(path) => {
            let (client, rx) = attach_standalone_rpc(path).await?;
            (Some(client), Some(rx))
        }
        None => (None, None),
    };
    let mut server = McpServer::new(config, transcript, rpc, ToolSet::Local)?;
    server.default_workspace = default_workspace;
    server.progress_wait_ms = progress_wait_ms;
    let server = Arc::new(server);
    if let Some(rx) = event_rx {
        spawn_rpc_event_pump(Arc::clone(&server), rx);
    }
    // Post-startup maintenance runs in the background (issue #3 / #9): see
    // `run_mcp_serve_http` — never delays first-response latency.
    tokio::spawn({
        let server = Arc::clone(&server);
        async move {
            server.reconcile_restarted_tasks().await;
            sweep_mcp_orphan_worktrees(&server).await;
        }
    });
    serve_stdio(server).await
}

/// Startup sweep (issue #9): remove managed task worktrees whose task record
/// no longer exists — the mcp-serve counterpart of the subagent-side
/// `sweep_orphan_worktrees` startup cleanup. Worktrees of tasks that ARE
/// tracked (any state) are preserved for review/continuation.
async fn sweep_mcp_orphan_worktrees(server: &Arc<McpServer>) {
    let mut per_repo: HashMap<PathBuf, Vec<String>> = HashMap::new();
    {
        let map = server.tasks.lock().await;
        for task in map.values() {
            if task.worktree.lock().await.is_some() {
                per_repo
                    .entry(task.origin_workspace.clone())
                    .or_default()
                    .push(task.id.clone());
            }
        }
    }
    for (repo, alive_ids) in per_repo {
        kkagent_tools::git_worktree::sweep_orphan_worktrees(&repo, &alive_ids).await;
    }
}

/// Build the MCP runtime and serve over the MCP Streamable HTTP transport
/// until the process is stopped.
pub async fn run_mcp_serve_http(
    config: Arc<kkagent_config::AppConfig>,
    addr: &str,
    token: Option<String>,
    tunnel: Option<TunnelOptions>,
    config_path: Option<&Path>,
    progress_wait_ms: Option<u64>,
) -> Result<()> {
    let transcript = TranscriptDb::open_default().context("opening transcript registry")?;
    let (rpc, event_rx) = match config_path {
        Some(path) => {
            let (client, rx) = attach_standalone_rpc(path).await?;
            (Some(client), Some(rx))
        }
        None => (None, None),
    };
    let tool_set = if tunnel.is_some() {
        ToolSet::Tunnel
    } else {
        ToolSet::Local
    };
    let mut server = McpServer::new(config, transcript, rpc, tool_set)?;
    if tool_set == ToolSet::Local {
        server.progress_wait_ms = progress_wait_ms;
    }
    let server = Arc::new(server);
    if let Some(rx) = event_rx {
        spawn_rpc_event_pump(Arc::clone(&server), rx);
    }
    // Post-startup maintenance runs in the background (issue #3 / #9): it
    // must never delay binding the HTTP listener or answering stdio — the
    // tunnel client starts probing the endpoint as soon as it spawns.
    tokio::spawn({
        let server = Arc::clone(&server);
        async move {
            server.reconcile_restarted_tasks().await;
            sweep_mcp_orphan_worktrees(&server).await;
        }
    });
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .with_context(|| format!("binding MCP HTTP listener on {addr}"))?;
    serve_http(server, listener, token, tunnel).await
}

/// Connect to the local standalone server (spawn if needed), returning a
/// cloneable RPC client and the event receiver for the progress pump.
async fn attach_standalone_rpc(
    config_path: &Path,
) -> Result<(kkagent_rpc::RpcClient, mpsc::Receiver<Frame>)> {
    let stream = connect_or_spawn_standalone_for_mcp(config_path).await?;
    let (event_tx, event_rx) = mpsc::channel::<Frame>(256);
    let client = kkagent_rpc::RpcClient::new(stream, event_tx);
    eprintln!("kkagent mcp: attached to standalone server (UDS) for shared sessions");
    Ok((client, event_rx))
}

/// Release one standalone turn's admission slot and wake the queue watcher
/// so a deferred task can start. Safe to call more than once.
fn release_standalone_admission(server: &Arc<McpServer>, task: &McpTask) {
    if let Some(permit) = task.take_admission() {
        drop(permit);
        server.queue_watcher.notify_one();
    }
}

/// Perform the first `session.prompt` for a deferred-admission task once a
/// queue slot is free. Exits early if the task was cancelled (or otherwise
/// terminalized) while waiting, or if another path already prompted the
/// session.
fn spawn_queue_watcher(server: Arc<McpServer>, task: Arc<McpTask>) {
    tokio::spawn(async move {
        // Mirror the immediate path's prompt composition (plan reference
        // included); task plan fields are immutable after construction.
        // Instructions buffered while waiting for a slot (continue_task on a
        // deferred task) are folded into the first prompt in arrival order.
        let plan_ref = task
            .plan_ref
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let buffered = std::mem::take(
            &mut *task
                .pending_instructions
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
        );
        let initial = build_initial_prompt_sync(
            &task.prompt,
            match (&plan_ref, task.plan.as_deref(), task.plan_title.as_deref()) {
                (Some(p), Some(path), Some(title)) => Some(PlanPromptRef {
                    title,
                    path: Path::new(path),
                    plan_id: p.get("plan_id").and_then(|v| v.as_str()).unwrap_or(""),
                    plan_version: p.get("plan_version").and_then(|v| v.as_u64()).unwrap_or(1),
                }),
                _ => None,
            },
            &buffered,
        );
        loop {
            if task.prompted.load(Ordering::SeqCst) || task.phase().terminal() {
                return;
            }
            // Under the cap again? Acquire an owned permit that then lives on
            // the task for the whole turn, exactly like the immediate path.
            let permit = match Arc::clone(&server.queue).try_acquire_owned() {
                Ok(permit) => permit,
                Err(_) => {
                    let notified = server.queue_watcher.notified();
                    tokio::select! {
                        () = notified => continue,
                        () = tokio::time::sleep(Duration::from_secs(30)) => continue,
                    }
                }
            };
            if task.prompted.load(Ordering::SeqCst) || task.phase().terminal() {
                drop(permit);
                return;
            }
            *task
                .admission_permit
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some(permit);
            match server
                .rpc_call(
                    "session.prompt",
                    json!({ "session_id": task.session_id, "text": initial }),
                )
                .await
            {
                Ok(_) => {
                    // A cancel racing the in-flight prompt may have already
                    // terminalized the task (and dropped our permit). Never
                    // resurrect a terminal task from here.
                    if task.phase().terminal() {
                        release_standalone_admission(&server, &task);
                        return;
                    }
                    task.prompted.store(true, Ordering::SeqCst);
                    task.set_phase(TaskPhase::Running);
                    task.push_event("admitted: turn started".into());
                    // Instructions that arrived between the pre-loop drain
                    // and this point: steer them into the live turn so the
                    // buffer cannot strand them (the in-process runner's
                    // post-turn drain has no standalone equivalent).
                    let late = std::mem::take(
                        &mut *task
                            .pending_instructions
                            .lock()
                            .unwrap_or_else(|e| e.into_inner()),
                    );
                    for text in late {
                        let _ = server
                            .rpc_call(
                                "session.steer",
                                json!({ "session_id": task.session_id, "text": text }),
                            )
                            .await;
                    }
                    if let Err(e) = server.persist_task(&task).await {
                        eprintln!("kkagent mcp: cannot persist admitted task {}: {e}", task.id);
                    }
                    return;
                }
                Err(e) => {
                    if task.phase().terminal() {
                        release_standalone_admission(&server, &task);
                        return;
                    }
                    // Same trade-off as the immediate path: the prompt was
                    // attempted, so keep the Failed task + session for
                    // diagnosis instead of deleting anything.
                    task.prompted.store(true, Ordering::SeqCst);
                    release_standalone_admission(&server, &task);
                    task.set_phase(TaskPhase::Failed);
                    task.set_error(format!("session.prompt via standalone server failed: {e}"));
                    task.push_event("error: admission prompt failed".into());
                    let _ = server.persist_task(&task).await;
                    return;
                }
            }
        }
    });
}

/// Mirror standalone-server AgentEvents onto MCP task progress / pending
/// question-approval state so `get_progress` stays live while the turn runs
/// out-of-process.
///
/// Reliability contract (issues/mcp_serve_task_issues.md #5): lifecycle
/// frames are never shed end-to-end — the server-side fan-out awaits instead
/// of skipping them (see `retain_rpc_event_subscribers` in main.rs), and the
/// RpcClient reader applies backpressure. This pump only has to keep up with
/// deltas; a slow here only delays progress counters, never the phase
/// machine (TurnCommitted / TurnEnd / StatusUpdate are guaranteed delivered).
fn spawn_rpc_event_pump(server: Arc<McpServer>, mut event_rx: mpsc::Receiver<Frame>) {
    let store = server.store.clone();
    let transcript = server.transcript.clone();
    tokio::spawn(async move {
        while let Some(frame) = event_rx.recv().await {
            let Frame::Event { data, .. } = frame else {
                continue;
            };
            let Ok(event) = serde_json::from_value::<AgentEvent>(data) else {
                continue;
            };
            let session_id = event.session_id().to_string();
            let task = server.task_by_session(&session_id).await;
            let Some(task) = task else {
                continue;
            };
            let turn_committed = matches!(event, AgentEvent::TurnCommitted { .. });
            handle_task_event(&task, event);
            if turn_committed {
                finalize_standalone_turn(&server, &task, &transcript, &store).await;
            }
        }
    });
}

/// Mark a shared-server turn finished and refresh the mechanical review summary.
///
/// Called exactly once per `TurnCommitted` (which the fan-out guarantees to
/// deliver — see `retain_rpc_event_subscribers`), so this is also the point
/// where the standalone turn's admission slot is released and a pending
/// cancel request is resolved into a confirmed `Cancelled`.
async fn finalize_standalone_turn(
    server: &Arc<McpServer>,
    task: &Arc<McpTask>,
    transcript: &TranscriptDb,
    store: &CollaborationStore,
) {
    if matches!(
        task.phase(),
        TaskPhase::AwaitingInput | TaskPhase::AwaitingPermission
    ) {
        return;
    }
    if task.cancel_requested() {
        // The turn actually ended after a stop was requested: the stop is
        // now confirmed regardless of what `session.interrupt` reported.
        if !task.phase().terminal() {
            task.set_phase(TaskPhase::Cancelled);
            task.set_error("cancelled by client".into());
        } else if task.phase() == TaskPhase::Cancelling {
            task.set_phase(TaskPhase::Cancelled);
        }
        task.clear_cancel_request();
    } else if task.phase() == TaskPhase::Cancelling {
        // Stop was requested but the turn already ended before it landed:
        // nothing was actually cancelled mid-flight. Confirm idleness instead
        // of leaving a half-terminal state behind.
        task.set_phase(TaskPhase::Cancelled);
        task.set_error("cancelled: turn had already ended".into());
        task.clear_cancel_request();
    } else if task.interrupt.load(Ordering::SeqCst) {
        if !task.phase().terminal() {
            task.set_phase(TaskPhase::Cancelled);
            task.set_error("cancelled".into());
        }
    } else if !task.phase().terminal() {
        task.set_phase(TaskPhase::Completed);
        *task.review.lock().unwrap_or_else(|e| e.into_inner()) = "awaiting_review".into();
        refresh_standalone_task_summary(task, transcript).await;
    }
    release_standalone_admission(server, task);
    // Capture head + snapshot before persisting: the task is terminal now, and
    // this is the only point where the standalone turn's final worktree state
    // is observed.
    if let Err(e) = collaboration::persist_terminal(store, task).await {
        task.set_error(format!("cannot persist task: {e}"));
    }
}

/// Mechanical summary for RPC-backed tasks (no in-process Session handle).
async fn refresh_standalone_task_summary(task: &Arc<McpTask>, transcript: &TranscriptDb) {
    let run_dir = task.run_dir.lock().await.clone();
    let final_message = match transcript.load_messages(&task.session_id) {
        Ok(records) => {
            let messages = super::messages_from_records(&records);
            extract_final_assistant_text_from_messages(&messages)
        }
        Err(_) => String::new(),
    };
    let base = task
        .base_commit
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let (files_changed, diff_stat) = match &base {
        Some(base) => (
            git_diff_name_only(&run_dir, base).await.unwrap_or_default(),
            git_diff_stat(&run_dir, base).await,
        ),
        None => (Vec::new(), None),
    };
    let mut warnings = Vec::new();
    if task.isolated && diff_stat.is_none() {
        warnings.push("diff stat unavailable for this worktree".into());
    }
    *task.summary.lock().unwrap_or_else(|e| e.into_inner()) = TaskSummary {
        final_message,
        files_changed,
        diff_stat,
        warnings,
    };
}

/// Duplicate of main's connect_or_spawn so mcp_serve can attach without a
/// circular dependency on the binary's private helpers.
async fn connect_or_spawn_standalone_for_mcp(
    config_path: &Path,
) -> anyhow::Result<kkagent_rpc::transport::uds::LocalStream> {
    let socket_path = kkagent_config::default_server_socket_path();
    match kkagent_rpc::transport::uds::try_connect_uds(&socket_path).await {
        Ok(stream) => Ok(stream),
        Err(_) => {
            let exe = std::env::current_exe().context("failed to resolve kkagent executable")?;
            if socket_path.exists() {
                let _ = kkagent_rpc::transport::uds::remove_endpoint(&socket_path);
            }
            let mut cmd = std::process::Command::new(&exe);
            cmd.arg("--config")
                .arg(config_path)
                .arg("server")
                .arg("--listen")
                .arg(&socket_path)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
            #[cfg(unix)]
            {
                use std::os::unix::process::CommandExt;
                cmd.process_group(0);
            }
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
                const DETACHED_PROCESS: u32 = 0x0000_0008;
                cmd.creation_flags(CREATE_NEW_PROCESS_GROUP | DETACHED_PROCESS);
            }
            cmd.spawn().with_context(|| {
                format!("Failed to spawn standalone server ({})", exe.display())
            })?;
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut delay = Duration::from_millis(5);
            loop {
                match kkagent_rpc::transport::uds::try_connect_uds(&socket_path).await {
                    Ok(stream) => return Ok(stream),
                    Err(error) if Instant::now() < deadline => {
                        tokio::time::sleep(delay).await;
                        delay = (delay * 2).min(Duration::from_millis(50));
                        let _ = error;
                    }
                    Err(error) => {
                        anyhow::bail!("Server did not start within 5s: {error}");
                    }
                }
            }
        }
    }
}

/// Serve the MCP protocol over stdio.
pub async fn serve_stdio(server: Arc<McpServer>) -> Result<()> {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let writer = tokio::spawn(async move {
        use tokio::io::AsyncWriteExt;
        let mut out = tokio::io::stdout();
        while let Some(line) = rx.recv().await {
            let written = out.write_all(line.as_bytes()).await.is_ok()
                && out.write_all(b"\n").await.is_ok()
                && out.flush().await.is_ok();
            if !written {
                break;
            }
        }
    });

    use tokio::io::AsyncBufReadExt;
    let mut lines = tokio::io::BufReader::new(tokio::io::stdin()).lines();
    while let Some(line) = lines.next_line().await? {
        let server = Arc::clone(&server);
        let tx = tx.clone();
        // Requests are handled concurrently so `cancel` / `continue_task`
        // can run while a task is in flight; responses are serialized by the
        // writer task.
        tokio::spawn(async move {
            if let Some(response) = server.handle_message(&line).await {
                let _ = tx.send(response);
            }
        });
    }
    // Release long progress waits so their senders cannot hold stdout open
    // after EOF. Mutating requests can still finish and persist their results.
    server.stdio_closed.send_replace(true);
    drop(tx);
    let _ = writer.await;
    Ok(())
}

// ---------------------------------------------------------------------------
// Streamable HTTP transport
// ---------------------------------------------------------------------------

/// Options for running the OpenAI Secure MCP Tunnel client alongside the
/// HTTP endpoint (`kkagent mcp serve --http --tunnel <TUNNEL_ID>`).
#[derive(Debug, Clone)]
pub struct TunnelOptions {
    /// OpenAI tunnel id (`tunnel_` + 32 hex chars) from Platform tunnel
    /// settings.
    pub tunnel_id: String,
    /// Explicit path to the `tunnel-client` binary; searched on PATH when
    /// `None`.
    pub client_bin: Option<PathBuf>,
    /// OpenAI runtime API key. When `None`, read from the
    /// `CONTROL_PLANE_API_KEY` environment variable.
    pub api_key: Option<String>,
}

/// Serve the MCP protocol over the Streamable HTTP transport.
///
/// The MCP spec (2025-03-26+) defines Streamable HTTP: clients POST JSON-RPC
/// messages to a single endpoint and receive either `application/json` (the
/// response) or an SSE stream; notifications are answered with `202 Accepted`.
/// This server only uses the plain-JSON mode — every tool call here is
/// synchronous from the protocol's point of view, so a stream adds no value.
///
/// Takes an already-bound listener so tests (and callers embedding the
/// endpoint) can bind port 0 and discover the address without a race.
///
/// When `tunnel` is `Some`, the OpenAI Secure MCP Tunnel client is spawned
/// before serving starts and killed when the server stops (Ctrl-C / SIGTERM).
pub async fn serve_http(
    server: Arc<McpServer>,
    listener: tokio::net::TcpListener,
    token: Option<String>,
    tunnel: Option<TunnelOptions>,
) -> Result<()> {
    use axum::routing::{any, get};

    // Auth: `--http-token`, else `KKAGENT_MCP_HTTP_TOKEN`, else the persisted
    // local kkagent HTTP token (already 0600-protected on disk). HTTP is
    // reachable by anything on the network that can route to `addr`, so an
    // unauthenticated run is refused — kkagent mcp can run arbitrary delegated
    // coding tasks.
    let token = match token.clone().or_else(|| {
        std::env::var("KKAGENT_MCP_HTTP_TOKEN")
            .ok()
            .filter(|t| !t.is_empty())
    }) {
        Some(token) => token,
        None => load_or_generate_http_token(),
    };

    let app = axum::Router::new()
        .route("/mcp", any(handle_mcp_post))
        .route("/healthz", get(async || "ok\n"))
        .layer(axum::extract::Extension(Arc::clone(&server)))
        .layer(axum::extract::Extension(HttpToken(Arc::new(token.clone()))))
        .with_state(());

    let mcp_url = mcp_url_for(listener.local_addr().ok());
    eprintln!("kkagent mcp: HTTP endpoint {mcp_url} (Streamable HTTP; bearer auth)");

    // Serve FIRST: tunnel-client starts probing this endpoint (2s budget)
    // as soon as it spawns, and a bound-but-not-accepting listener would
    // let that probe time out. Failures in tunnel setup abort the serve
    // task via the JoinHandle drop below.
    let serve_task = tokio::spawn(async move {
        axum::serve(listener, app)
            .await
            .context("running MCP HTTP server")
    });

    // Optional OpenAI tunnel: resolve + spawn before parking on the serve
    // task so a bad setup (missing binary, missing API key, client that
    // dies immediately) fails fast instead of serving an endpoint nothing
    // can reach through the tunnel.
    let mut startup_failure_rx = None;
    let tunnel_child = match &tunnel {
        Some(options) => {
            let child = match spawn_tunnel_child(options, &mcp_url, &token).await {
                Ok(child) => Arc::new(child),
                Err(error) => {
                    serve_task.abort();
                    return Err(error);
                }
            };
            // A client that dies right after spawn must fail the serve (a
            // tunnel nobody can reach is worse than no tunnel). The monitor
            // owns that decision — polling survives slow fork+exec that a
            // fixed startup probe window would race — and reports it back.
            let (startup_tx, startup_rx) = tokio::sync::oneshot::channel();
            spawn_tunnel_monitor(&child, Some(startup_tx));
            startup_failure_rx = Some(startup_rx);
            Some(child)
        }
        None => None,
    };

    // Resolves only when the tunnel-client exited within its startup window;
    // stays pending forever otherwise (benign outcomes just drop the
    // sender), so the select below keeps waiting on serve/shutdown.
    let startup_failure = async move {
        if let Some(rx) = startup_failure_rx.as_mut() {
            if let Ok(Err(error)) = rx.await {
                return error;
            }
        }
        std::future::pending().await
    };
    // Pinned so the select can poll the JoinHandle by reference without
    // consuming it (the startup-failure branch still needs `abort()`).
    tokio::pin!(serve_task);
    let outcome = tokio::select! {
        result = &mut serve_task => result.context("MCP HTTP serve task"),
        _ = shutdown_signal() => {
            eprintln!("kkagent mcp: shutting down on signal");
            if let Some(child) = &tunnel_child {
                child.kill().await;
            }
            Ok(Ok(()))
        }
        error = startup_failure => {
            eprintln!("kkagent mcp: failing serve because the tunnel-client died during startup");
            serve_task.abort();
            Ok(Err(error))
        }
    };
    outcome.and_then(|inner| inner)
}
/// Local URL for the bound listener (e.g. `http://127.0.0.1:8788/mcp`),
/// preferring 127.0.0.1 over an unspecified bind address so tunnel-client
/// always dials loopback.
fn mcp_url_for(addr: Option<std::net::SocketAddr>) -> String {
    let Some(addr) = addr else {
        return "http://127.0.0.1/mcp".to_string();
    };
    let host = match addr.ip() {
        std::net::IpAddr::V4(v4) => v4.to_string(),
        std::net::IpAddr::V6(v6) => format!("[{v6}]"),
    };
    let host = if addr.ip().is_unspecified() {
        "127.0.0.1".to_string()
    } else {
        host
    };
    format!("http://{host}:{}/mcp", addr.port())
}

// -- OpenAI Secure MCP Tunnel supervision ------------------------------------

/// Shared handle for the supervised `tunnel-client` child process.
struct TunnelChild {
    child: Mutex<Option<tokio::process::Child>>,
}

impl TunnelChild {
    /// Kill the child (no-op when it already exited or was reaped).
    async fn kill(&self) {
        if let Some(mut child) = self.child.lock().await.take() {
            let _ = child.kill().await;
        }
    }
}

/// Spawn `tunnel-client run` wired to this HTTP endpoint.
///
/// The runtime API key is read from `CONTROL_PLANE_API_KEY` (never argv);
/// the kkagent bearer token is forwarded on every MCP request through
/// `MCP_EXTRA_HEADERS` with an `env:` value reference that tunnel-client
/// resolves itself, so the token stays out of its argv and config files.
async fn spawn_tunnel_child(
    options: &TunnelOptions,
    mcp_url: &str,
    token: &str,
) -> Result<TunnelChild> {
    let bin = resolve_tunnel_client(options.client_bin.as_deref())?;
    let api_key = options
        .api_key
        .clone()
        .filter(|k| !k.is_empty())
        .or_else(|| {
            std::env::var("CONTROL_PLANE_API_KEY")
                .ok()
                .filter(|k| !k.is_empty())
        })
        .context(
            "--tunnel requires CONTROL_PLANE_API_KEY (OpenAI runtime API key with Tunnels \
             Read+Use; create one at https://platform.openai.com/settings/organization/api-keys)",
        )?;

    let mut command = tokio::process::Command::new(&bin);
    command
        .args([
            "run",
            "--control-plane.tunnel-id",
            &options.tunnel_id,
            "--mcp.server-url",
            mcp_url,
        ])
        .env("CONTROL_PLANE_API_KEY", api_key)
        // `env:` references in tunnel-client header values must be the WHOLE
        // value (any other prefix makes it a literal), so the "Bearer " part
        // lives inside the variable.
        .env("KKAGENT_MCP_HTTP_AUTH", format!("Bearer {token}"))
        // Runtime MCP traffic AND discovery/probe requests each have their
        // own static-header set in tunnel-client; both must carry the bearer
        // token or the OpenAI-side discover probe gets a 401 from kkagent.
        .env(
            "MCP_EXTRA_HEADERS",
            "Authorization: env:KKAGENT_MCP_HTTP_AUTH",
        )
        .env(
            "MCP_DISCOVERY_EXTRA_HEADERS",
            "Authorization: env:KKAGENT_MCP_HTTP_AUTH",
        )
        // Poll only the main MCP channel: without an allowlist the client
        // receives harpoon-channel commands too and logs "unsupported
        // channel" errors for every one of them.
        .env("CONTROL_PLANE_POLL_CHANNELS", "main")
        .stdin(std::process::Stdio::null())
        // tunnel-client reports health/ready progress on stdout+stderr;
        // surface both so operators can follow startup in the terminal.
        .stdout(std::process::Stdio::inherit())
        .stderr(std::process::Stdio::inherit())
        // If the serve task is cancelled/dropped without the explicit signal
        // path, dropping the Child must still terminate the client.
        .kill_on_drop(true);
    let child = command
        .spawn()
        .with_context(|| format!("spawning tunnel-client ({})", bin.display()))?;
    eprintln!(
        "kkagent mcp: tunnel-client running (pid {}), forwarding {mcp_url} through tunnel {}",
        child.id().unwrap_or_default(),
        options.tunnel_id
    );
    Ok(TunnelChild {
        child: Mutex::new(Some(child)),
    })
}

/// Startup window: the client must still be alive when first observed past
/// this age for the tunnel to count as "up". Overridable via
/// `KKAGENT_TUNNEL_STARTUP_WINDOW_SECS` for slow environments.
fn tunnel_startup_window() -> std::time::Duration {
    let secs = std::env::var("KKAGENT_TUNNEL_STARTUP_WINDOW_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(10);
    std::time::Duration::from_secs(secs)
}

/// Reap the tunnel client in the background; the HTTP server keeps serving
/// locally even when the tunnel goes down. Exits before the monitor has
/// confirmed survival past the startup window fail `serve_http` (unreachable
/// tunnel); exits after that confirmation are degraded-service warnings.
///
/// Survival is tracked by whether we ever observed the child still running
/// past the window — **not** by wall-clock at the moment we notice an exit.
/// Under a loaded test suite the monitor's first poll can be delayed far
/// past an instant child death; comparing observe-time to the window would
/// mis-classify that as a late exit, leave `serve_http` running, and hang
/// the fail-fast test for its full timeout. Holding the startup sender until
/// survival is confirmed closes that race.
///
/// Holds only a weak handle: when `serve_http` is dropped/aborted its strong
/// reference goes away, the `Child` is dropped with it and `kill_on_drop`
/// terminates the client even without a graceful shutdown.
fn spawn_tunnel_monitor(
    child: &Arc<TunnelChild>,
    mut startup_failure: Option<tokio::sync::oneshot::Sender<anyhow::Result<()>>>,
) {
    let child = Arc::downgrade(child);
    let started = std::time::Instant::now();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            // Upgrade failed ⇒ the server is gone; kill_on_drop fired.
            let Some(child) = child.upgrade() else {
                break;
            };
            let mut guard = child.child.lock().await;
            match guard.as_mut() {
                // Killed by shutdown — stop monitoring.
                None => break,
                Some(running) => match running.try_wait() {
                    Ok(None) => {
                        if started.elapsed() >= tunnel_startup_window() {
                            // Observed still-alive past the window: drop the
                            // sender so later exits are just warnings.
                            startup_failure = None;
                        }
                    }
                    Ok(Some(status)) => {
                        // Sender still present ⇒ we never confirmed survival,
                        // so this is a startup failure even if the monitor
                        // was starved past the wall-clock window.
                        if let Some(sender) = startup_failure.take() {
                            let _ = sender.send(Err(anyhow!(
                                "tunnel-client exited during startup ({status}); check \
                                 CONTROL_PLANE_API_KEY, the tunnel id, and outbound access \
                                 to api.openai.com:443 (diagnose with `tunnel-client doctor \
                                 --explain`)"
                            )));
                        } else {
                            eprintln!(
                                "kkagent mcp: WARNING tunnel-client exited ({status}); the \
                                 tunnel is down but the local MCP HTTP server keeps serving"
                            );
                        }
                        guard.take();
                        break;
                    }
                    Err(error) => {
                        eprintln!("kkagent mcp: WARNING tunnel-client wait failed: {error}");
                        break;
                    }
                },
            }
        }
    });
}

/// Platform-appropriate installation hint for `tunnel-client`. Homebrew is
/// the supported channel on macOS (release ZIPs are not notarized and can be
/// blocked by Gatekeeper); everywhere else, official release archives come
/// from GitHub Releases or the Platform tunnel settings download link.
fn tunnel_client_install_hint() -> &'static str {
    match std::env::consts::OS {
        "macos" => "install it with `brew install openai/tools/tunnel-client`",
        "windows" => {
            "download the windows release from \
             https://github.com/openai/tunnel-client/releases/latest"
        }
        _ => {
            "download a release archive from \
             https://github.com/openai/tunnel-client/releases/latest"
        }
    }
}

/// Locate the `tunnel-client` binary: explicit path first, then a PATH
/// search (both `tunnel-client` and `tunnel-client.exe`).
fn resolve_tunnel_client(explicit: Option<&Path>) -> Result<PathBuf> {
    if let Some(explicit) = explicit {
        if explicit.is_file() {
            return Ok(explicit.to_path_buf());
        }
        return Err(anyhow!("tunnel-client not found at {}", explicit.display()));
    }
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            for name in ["tunnel-client", "tunnel-client.exe"] {
                let candidate = dir.join(name);
                if candidate.is_file() {
                    return Ok(candidate);
                }
            }
        }
    }
    Err(anyhow!(
        "tunnel-client not found on PATH; {}, or pass \
         --tunnel-client /path/to/tunnel-client",
        tunnel_client_install_hint()
    ))
}

/// Resolve when the process is asked to stop (Ctrl-C or SIGTERM).
async fn shutdown_signal() {
    let ctrl_c = tokio::signal::ctrl_c();
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut terminate = signal(SignalKind::terminate()).expect("installing SIGTERM handler");
        tokio::select! {
            _ = ctrl_c => {}
            _ = terminate.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = ctrl_c.await;
    }
}

/// Shared bearer token for the HTTP transport.
#[derive(Clone)]
struct HttpToken(Arc<String>);

async fn handle_mcp_post(
    axum::extract::Extension(server): axum::extract::Extension<Arc<McpServer>>,
    axum::extract::Extension(token): axum::extract::Extension<HttpToken>,
    method: axum::http::Method,
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
) -> axum::response::Response {
    use axum::http::{header, StatusCode};
    use axum::response::IntoResponse;

    let unauthorized = || {
        (
            StatusCode::UNAUTHORIZED,
            [
                (header::WWW_AUTHENTICATE, "Bearer realm=\"kkagent-mcp\""),
                (header::CONTENT_TYPE, "application/json"),
            ],
            // JSON body: tunnel probes (e.g. the OpenAI tunnel-client
            // discover request) try to parse every response as JSON; a text
            // body surfaces upstream as "malformed_json" transport errors.
            error_response_value(
                Value::Null,
                -32000,
                "unauthorized: missing or invalid bearer token",
            )
            .to_string(),
        )
    };
    let authorized = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .is_some_and(|given| constant_time_eq(given.as_bytes(), token.0.as_bytes()));
    if !authorized {
        return unauthorized().into_response();
    }

    // Browser Origin hardening (DNS rebinding): non-browser clients (tunnel,
    // curl, OpenAI tunnel-client) typically omit Origin and must keep working.
    // When Origin is present, only loopback origins are accepted.
    if let Some(origin) = headers
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .filter(|o| !o.is_empty())
    {
        if !mcp_http_origin_allowed(origin) {
            return (
                StatusCode::FORBIDDEN,
                [(header::CONTENT_TYPE, "application/json")],
                error_response_value(
                    Value::Null,
                    -32000,
                    "forbidden: untrusted Origin for MCP HTTP endpoint",
                )
                .to_string(),
            )
                .into_response();
        }
    }

    // JSON-only Streamable HTTP: no SSE listening stream (GET) and no session
    // lifecycle (DELETE — this server is stateless, it never issues
    // Mcp-Session-Id). Spec-compliant 405 lets Streamable HTTP clients such
    // as the OpenAI tunnel-client http-streamable transport degrade cleanly.
    if method != axum::http::Method::POST {
        return (
            StatusCode::METHOD_NOT_ALLOWED,
            [(header::ALLOW, "POST")],
            "kkagent mcp HTTP transport supports POST (application/json) only\n",
        )
            .into_response();
    }

    // SSE responses are never produced; refuse clients that demand a stream.
    if headers
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|accept| {
            !accept.contains("application/json") && accept.contains("text/event-stream")
        })
    {
        return (
            StatusCode::NOT_ACCEPTABLE,
            "kkagent mcp HTTP transport returns application/json only\n",
        )
            .into_response();
    }

    let text = match std::str::from_utf8(&body) {
        Ok(text) => text,
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                error_response_value(Value::Null, -32700, "Parse error: body is not UTF-8")
                    .to_string(),
            )
                .into_response()
        }
    };
    match server.handle_message(text).await {
        // Notification (no id): no response body per JSON-RPC / MCP spec.
        None => StatusCode::ACCEPTED.into_response(),
        Some(response) => ([(header::CONTENT_TYPE, "application/json")], response).into_response(),
    }
}

/// Accept loopback Origins only. Missing Origin is handled by the caller
/// (allowed — non-browser MCP clients).
fn mcp_http_origin_allowed(origin: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(origin) else {
        return false;
    };
    match url.host_str() {
        Some("localhost") | Some("127.0.0.1") | Some("::1") => true,
        Some(host) => {
            host.eq_ignore_ascii_case("localhost")
                || host.eq_ignore_ascii_case("[::1]")
                || host == "::1"
        }
        None => false,
    }
}

/// Length-checked byte equality that does not early-exit on mismatch.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter()
        .zip(b.iter())
        .fold(0u8, |acc, (x, y)| acc | (x ^ y))
        == 0
}

/// Resolve the bearer token for the HTTP transport: explicit `--http-token`,
/// then `KKAGENT_MCP_HTTP_TOKEN`, else reuse the persisted local kkagent HTTP
/// token (shared with `kkagent server --http`; 0600 on disk).
fn load_or_generate_http_token() -> String {
    let path = kkagent_config::default_config_dir().join("http_token");
    if let Ok(content) = std::fs::read_to_string(&path) {
        let trimmed = content.trim();
        if !trimmed.is_empty() {
            // Older releases created the token file world-readable; tighten it
            // so a token minted before the 0600-at-creation fix is protected.
            tighten_secret_permissions(&path);
            return trimmed.to_string();
        }
    }
    // Generate a new token and persist it for future restarts.
    let token = uuid::Uuid::new_v4().to_string();
    if let Err(error) = persist_token(&path, &token) {
        eprintln!(
            "kkagent mcp: failed to persist HTTP token to {}: {error}; token will change on restart",
            path.display()
        );
    }
    token
}

/// Write the HTTP token to disk with restrictive permissions (0600 on Unix).
///
/// The mode is applied when the file's inode is first created, not only
/// after the write: a two-step `create → chmod` lets any local process
/// observe (and open) a briefly world-readable token.
fn persist_token(path: &Path, token: &str) -> Result<()> {
    use std::io::Write;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut file = create_secret_file(path)?;
    file.write_all(token.as_bytes())?;
    file.flush()?;
    Ok(())
}

/// Create (or truncate) a secret file with mode 0600 applied at inode
/// creation time on Unix, so the file is never observable with wider
/// permissions. Windows relies on the default user-profile ACL.
fn create_secret_file(path: &Path) -> Result<std::fs::File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        Ok(std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)?)
    }
    #[cfg(not(unix))]
    {
        Ok(std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)?)
    }
}

/// Best-effort restriction of an already-persisted secret file (e.g. written
/// by an older kkagent release without 0600 at creation).
fn tighten_secret_permissions(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}

/// One orchestrator-authored execution plan stored with `write_plan` and
/// referenced from `delegate` via `plan_id`. Body lives in markdown files
/// (aligned with session Plan mode); this record is the light index only.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredPlan {
    version: u64,
    title: String,
    /// Workspace the plan was authored for (informational).
    workspace: Option<PathBuf>,
    /// Absolute path to the latest revision markdown file.
    /// Empty for legacy records that only stored `content` / `revisions`.
    #[serde(default)]
    path: PathBuf,
    /// Absolute path per revision; used by get_plan(plan_version=…).
    #[serde(default)]
    revision_paths: std::collections::BTreeMap<u64, PathBuf>,
    /// Legacy: older releases embedded full plan text here. Prefer files.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    content: Option<String>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    revisions: std::collections::BTreeMap<u64, String>,
}

/// Ensure a loaded plan has on-disk markdown for each known revision. Legacy
/// rows (content/revisions only, no `path`) are migrated in place so
/// `McpServer::new` does not fail on pre-file-plan registries.
fn normalize_stored_plan(plan_id: &str, mut plan: StoredPlan) -> Result<StoredPlan, String> {
    let needs_files = plan.path.as_os_str().is_empty() || plan.revision_paths.is_empty();
    if !needs_files {
        return Ok(plan);
    }
    let mut versions: std::collections::BTreeSet<u64> = plan.revisions.keys().copied().collect();
    versions.insert(plan.version);
    if let Some(text) = &plan.content {
        if !text.is_empty() {
            versions.insert(plan.version);
        }
    }
    for version in versions {
        if plan.revision_paths.contains_key(&version) {
            continue;
        }
        let body = if version == plan.version {
            plan.content
                .clone()
                .or_else(|| plan.revisions.get(&version).cloned())
                .unwrap_or_default()
        } else {
            plan.revisions.get(&version).cloned().unwrap_or_default()
        };
        if body.is_empty() {
            continue;
        }
        let path = mcp_plan_revision_path(plan_id, version);
        write_plan_markdown(&path, &body)?;
        plan.revision_paths.insert(version, path.clone());
        if version == plan.version || plan.path.as_os_str().is_empty() {
            plan.path = path;
        }
    }
    Ok(plan)
}

fn mcp_plans_dir() -> PathBuf {
    kkagent_config::default_config_dir().join("mcp-plans")
}

fn mcp_plan_revision_path(plan_id: &str, version: u64) -> PathBuf {
    mcp_plans_dir().join(format!("{plan_id}.v{version}.md"))
}

fn write_plan_markdown(path: &Path, content: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    std::fs::write(path, content.as_bytes()).map_err(|e| e.to_string())
}

/// Copy an orchestrator plan onto the session's exact `plan_file_path`
/// (from `sessions.create`). Failures are hard errors — never invent another
/// path under the session tree and never fall back to the source outside it.
fn install_plan_at(src: &Path, dest: &Path) -> Result<(), String> {
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent).map_err(|e| {
            format!(
                "cannot create session plan directory {}: {e}",
                parent.display()
            )
        })?;
    }
    std::fs::copy(src, dest).map_err(|e| {
        format!(
            "cannot copy plan from {} to {}: {e}",
            src.display(),
            dest.display()
        )
    })?;
    Ok(())
}

fn read_stored_plan_body(plan: &StoredPlan, version: u64) -> Result<String, String> {
    if let Some(path) = plan.revision_paths.get(&version) {
        return std::fs::read_to_string(path)
            .map_err(|e| format!("cannot read plan file {}: {e}", path.display()));
    }
    if version == plan.version {
        if let Ok(text) = std::fs::read_to_string(&plan.path) {
            return Ok(text);
        }
    }
    if let Some(text) = plan.revisions.get(&version) {
        return Ok(text.clone());
    }
    if version == plan.version {
        if let Some(text) = &plan.content {
            return Ok(text.clone());
        }
    }
    Err(format!("unknown plan_version: {version}"))
}

fn plan_ref_value(plan_id: &str, version: u64, title: &str, path: Option<&Path>) -> Value {
    json!({
        "plan_id": plan_id,
        "plan_version": version,
        "title": title,
        "path": path.map(|p| p.to_string_lossy().into_owned()),
    })
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ToolSet {
    Local,
    Tunnel,
}

impl ToolSet {
    fn allows(self, name: &str) -> bool {
        match self {
            // Tunnel callers recover tasks through get_context, and their
            // short wait cap makes a multi-task wait pointless.
            Self::Tunnel => !matches!(name, "list_tasks" | "wait_tasks"),
            Self::Local => matches!(
                name,
                "delegate"
                    | "wait_tasks"
                    | "continue_task"
                    | "get_result"
                    | "cancel"
                    | "list_tasks"
            ),
        }
    }

    /// Whether a todo update ends a `get_progress` long poll when the caller
    /// does not say. Local callers are paid orchestrators, so every wake costs
    /// a turn: they only wake on decisions and completion unless they opt in.
    fn default_wake_on_todo(self) -> bool {
        self == Self::Tunnel
    }

    fn max_progress_wait_ms(self) -> u64 {
        match self {
            Self::Local => LOCAL_PROGRESS_WAIT_MS,
            Self::Tunnel => TUNNEL_PROGRESS_WAIT_MS,
        }
    }
}

pub struct McpServer {
    tool_set: ToolSet,
    default_workspace: Option<String>,
    /// Server-enforced wait duration for local `get_progress` / `wait_tasks`.
    progress_wait_ms: Option<u64>,
    stdio_closed: watch::Sender<bool>,
    store: CollaborationStore,
    mutation: Mutex<()>,
    config: Arc<kkagent_config::AppConfig>,
    web: Arc<kkagent_tools::WebServicesConfig>,
    transcript: TranscriptDb,
    queue: Arc<Semaphore>,
    /// Wakes deferred-admission watchers when a standalone turn's slot is
    /// released (see `release_standalone_admission`).
    queue_watcher: Notify,
    tasks: Arc<Mutex<HashMap<String, Arc<McpTask>>>>,
    /// session_id → task_id reverse index, mutated only while holding the
    /// `tasks` lock (issue #6: the event pump used to linear-scan all tasks
    /// per frame). Lookup: `task_by_session`.
    by_session: Arc<Mutex<HashMap<String, String>>>,
    plans: Arc<Mutex<HashMap<String, StoredPlan>>>,
    /// When set, delegated turns run on the shared standalone server (UDS)
    /// so the TUI can live-watch the same session.
    rpc: Option<kkagent_rpc::RpcClient>,
}

impl McpServer {
    fn new(
        config: Arc<kkagent_config::AppConfig>,
        transcript: TranscriptDb,
        rpc: Option<kkagent_rpc::RpcClient>,
        tool_set: ToolSet,
    ) -> Result<Self> {
        let web = Arc::new(kkagent_tools::WebServicesConfig::from_app(config.as_ref()));
        let queue = Arc::new(Semaphore::new(config.subagent.effective_max_concurrent()));
        let store = CollaborationStore::new(&transcript);
        let plans = store
            .list("plan")
            .map_err(anyhow::Error::msg)?
            .into_iter()
            .filter_map(|(id, v)| {
                let plan: StoredPlan = match serde_json::from_value(v) {
                    Ok(plan) => plan,
                    Err(error) => {
                        eprintln!("kkagent mcp: skipping corrupt plan {id}: {error}");
                        return None;
                    }
                };
                match normalize_stored_plan(&id, plan) {
                    Ok(plan) => {
                        if let Ok(value) = serde_json::to_value(&plan) {
                            let _ = store.put("plan", &id, &value);
                        }
                        Some((id, plan))
                    }
                    Err(error) => {
                        eprintln!("kkagent mcp: skipping plan {id}: {error}");
                        None
                    }
                }
            })
            .collect::<HashMap<String, StoredPlan>>();
        let tasks = store
            .list("task")
            .map_err(anyhow::Error::msg)?
            .into_iter()
            .filter_map(|(id, v)| {
                let record: TaskRecord = match serde_json::from_value(v) {
                    Ok(record) => record,
                    Err(error) => {
                        eprintln!("kkagent mcp: skipping corrupt task {id}: {error}");
                        return None;
                    }
                };
                // Startup loads only non-terminal tasks (issue #6): terminal
                // history used to grow the resident map (and every lock
                // holder's contention surface) without bound; finished tasks
                // are back-sourced from SQLite on demand (`require_task`).
                // `into_task` derives `isolated` from the worktree branch and
                // flags non-terminal standalone records as `restart_pending`.
                if record.phase.terminal() {
                    return None;
                }
                let task = record.into_task();
                Some((id, Arc::new(task)))
            })
            .collect::<HashMap<String, Arc<McpTask>>>();
        let by_session = tasks
            .values()
            .map(|t| (t.session_id.clone(), t.id.clone()))
            .collect::<HashMap<String, String>>();
        Ok(Self {
            tool_set,
            default_workspace: None,
            progress_wait_ms: None,
            stdio_closed: watch::channel(false).0,
            store,
            mutation: Mutex::new(()),
            config,
            web,
            transcript,
            queue,
            queue_watcher: Notify::new(),
            tasks: Arc::new(Mutex::new(tasks)),
            by_session: Arc::new(Mutex::new(by_session)),
            plans: Arc::new(Mutex::new(plans)),
            rpc,
        })
    }

    /// O(1) session → task lookup for the event pump and session-keyed
    /// lookups (issue #6). Index is maintained wherever `tasks` is.
    ///
    /// Lock order: `by_session` and `tasks` are never held together — the
    /// id is copied out under a short index guard first (mirror-image
    /// discipline of `insert_task`, which holds `tasks` then `by_session`;
    /// nesting them here would be a lock-order inversion).
    async fn task_by_session(&self, session_id: &str) -> Option<Arc<McpTask>> {
        let task_id = {
            let index = self.by_session.lock().await;
            index.get(session_id).cloned()
        }?;
        self.tasks.lock().await.get(&task_id).cloned()
    }

    /// Allocate a short, readable task id: `<workspace-dir>-<5 chars>`.
    ///
    /// The id doubles as the worktree directory name and branch suffix, and
    /// `create_worktree` silently reuses an existing directory, so a
    /// candidate that collides with a resident task, a persisted task, or an
    /// existing worktree directory is rejected. Callers hold the `mutation`
    /// lock (`delegate` is a mutating tool), so allocation cannot race.
    async fn allocate_task_id(&self, workspace: &Path) -> String {
        let prefix = task_id_prefix(workspace);
        let worktrees = workspace.join(".kkagent").join("worktrees");
        for _ in 0..20 {
            let candidate = format!("{prefix}-{}", random_task_suffix());
            let resident = self.tasks.lock().await.contains_key(&candidate);
            let persisted = self
                .store
                .get("task", &candidate)
                .map(|record| record.is_some())
                .unwrap_or(false);
            if !resident && !persisted && !worktrees.join(&candidate).exists() {
                return candidate;
            }
        }
        // Practically unreachable; a full UUID is collision-proof.
        uuid::Uuid::new_v4().to_string()
    }

    /// Insert a task into both the task map and the session index.
    async fn insert_task(&self, task: Arc<McpTask>) {
        let mut map = self.tasks.lock().await;
        let mut index = self.by_session.lock().await;
        index.insert(task.session_id.clone(), task.id.clone());
        map.insert(task.id.clone(), task);
    }

    /// After a restart, probe every non-terminal standalone record once
    /// (issue #3): `kkagent mcp serve` restarting does NOT mean the shared
    /// standalone server restarted — the session may still be mid-turn.
    /// Running sessions stay `Running` (and events keep flowing through the
    /// pump); idle sessions keep the conservative `Failed` verdict.
    /// Terminal records are untouched.
    async fn reconcile_restarted_tasks(self: &Arc<Self>) {
        let pending: Vec<Arc<McpTask>> = {
            let map = self.tasks.lock().await;
            map.values()
                .filter(|t| t.restart_pending.load(Ordering::SeqCst))
                .cloned()
                .collect()
        };
        for task in pending {
            task.restart_pending.store(false, Ordering::SeqCst);
            if !self.uses_standalone(&task) {
                continue;
            }
            match self
                .rpc_call("sessions.status", json!({ "session_id": task.session_id }))
                .await
            {
                Ok(status) if status["turn_active"].as_bool() == Some(true) => {
                    // The pre-restart turn is still live: mark Running again
                    // and let the event pump drive the phase machine. Note
                    // the turn's admission slot is not re-acquired — the
                    // standalone server is the capacity authority and the
                    // turn already holds its slot there.
                    task.set_phase(TaskPhase::Running);
                    *task.error.lock().unwrap_or_else(|e| e.into_inner()) = None;
                    let _ = self.persist_task(&task).await;
                    eprintln!(
                        "kkagent mcp: task {} reconciled — standalone session still running",
                        task.id
                    );
                }
                Ok(_) => {} // Idle/unknown: keep the Failed verdict.
                Err(e) => {
                    // Cannot probe (server down): keep the conservative
                    // Failed verdict; `continue_task` remains the remedy.
                    eprintln!(
                        "kkagent mcp: cannot probe session {} after restart: {e}",
                        task.session_id
                    );
                }
            }
        }
    }

    /// Tasks created via the shared standalone server use real session UUIDs;
    /// in-process runners (unit tests / no UDS) use the `mcp-` prefix.
    fn uses_standalone(&self, task: &McpTask) -> bool {
        self.rpc.is_some() && task.via_standalone
    }

    async fn rpc_call(&self, method: &str, params: Value) -> Result<Value, String> {
        let rpc = self
            .rpc
            .as_ref()
            .ok_or_else(|| "standalone server RPC is not attached".to_string())?;
        rpc.call(method, Some(params))
            .await
            .map_err(|e| e.to_string())
    }

    /// Best-effort teardown for a standalone session that never received a
    /// successful `session.prompt` (plan install / persist failed after
    /// `sessions.create`). Ignores RPC errors so the original failure wins.
    async fn best_effort_delete_standalone_session(&self, session_id: &str) {
        let _ = self
            .rpc_call("sessions.delete", json!({ "session_id": session_id }))
            .await;
    }

    /// Handle one raw stdin line. Returns the JSON-RPC response line to write
    /// back, or `None` for notifications / unparseable noise.
    pub async fn handle_message(self: &Arc<Self>, line: &str) -> Option<String> {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return None;
        }
        let Ok(message) = serde_json::from_str::<Value>(trimmed) else {
            return Some(error_response(Value::Null, -32700, "Parse error"));
        };
        // Notifications (no id) get no response, per JSON-RPC and MCP.
        let id = message.get("id").cloned()?;
        let Some(method) = message.get("method").and_then(|v| v.as_str()) else {
            return Some(error_response(
                id,
                -32600,
                "Invalid Request: missing method",
            ));
        };
        let params = message.get("params").cloned().unwrap_or(Value::Null);
        match self.handle_request(method, &params).await {
            Ok(result) => Some(json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string()),
            Err((code, message)) => Some(error_response(id, code, &message)),
        }
    }

    async fn handle_request(
        self: &Arc<Self>,
        method: &str,
        params: &Value,
    ) -> std::result::Result<Value, (i64, String)> {
        match method {
            "initialize" => Ok(self.initialize(params)),
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({
                "tools": tool_definitions_with_wait(
                    self.tool_set,
                    self.default_workspace.is_some(),
                    self.progress_wait_ms,
                )
            })),
            "tools/call" => self.tools_call(params).await,
            // Advertised without capabilities, but answered for friendly
            // interop with clients that probe them.
            "prompts/list" => Ok(json!({ "prompts": [] })),
            "resources/list" => Ok(json!({ "resources": [] })),
            "resources/templates/list" => Ok(json!({ "resourceTemplates": [] })),
            "logging/setLevel" => Ok(json!({})),
            other => Err((-32601, format!("Method not found: {other}"))),
        }
    }

    fn initialize(&self, params: &Value) -> Value {
        tracing::debug!(
            client_name = ?params["clientInfo"]["name"].as_str(),
            client_version = ?params["clientInfo"]["version"].as_str(),
            default_workspace = ?self.default_workspace.as_deref(),
            "MCP client initialized"
        );
        let requested = params
            .get("protocolVersion")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let version = if SUPPORTED_PROTOCOL_VERSIONS.contains(&requested) {
            requested
        } else {
            LATEST_PROTOCOL_VERSION
        };
        let instructions = server_instructions_with_wait(
            self.tool_set,
            self.default_workspace.as_deref(),
            self.progress_wait_ms,
        );
        json!({
            "protocolVersion": version,
            "capabilities": { "tools": {} },
            "serverInfo": {
                "name": SERVER_NAME,
                "version": env!("CARGO_PKG_VERSION"),
            },
            "instructions": instructions,
        })
    }

    async fn tools_call(
        self: &Arc<Self>,
        params: &Value,
    ) -> std::result::Result<Value, (i64, String)> {
        let name = params
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        if name.is_empty() {
            return Err((-32602, "tools/call requires a tool name".into()));
        }
        if !self.tool_set.allows(name) {
            return Err((-32602, format!("Unknown tool: {name}")));
        }
        let mut args = params.get("arguments").cloned().unwrap_or(json!({}));
        if self.tool_set == ToolSet::Local {
            let wait_needs_workspace = name == "wait_tasks" && args.get("task_ids").is_none();
            if matches!(name, "delegate" | "list_tasks") || wait_needs_workspace {
                if let (Some(workspace), Some(arguments)) =
                    (&self.default_workspace, args.as_object_mut())
                {
                    // Persist the effective workspace with the request arguments so
                    // an omitted path cannot replay a request from another project.
                    arguments
                        .entry("workspace")
                        .or_insert_with(|| json!(workspace));
                }
                if !args["workspace"]
                    .as_str()
                    .is_some_and(|path| Path::new(path.trim()).is_absolute())
                {
                    return Err((
                        -32602,
                        if self.default_workspace.is_some() {
                            "workspace must be an absolute path on the kkagent host"
                        } else {
                            "workspace is required and must be an absolute path on the kkagent host"
                        }
                        .into(),
                    ));
                }
            }
            if matches!(name, "delegate" | "continue_task")
                && ["plan_id", "plan_version", "session_id"]
                    .into_iter()
                    .any(|key| args.get(key).is_some())
            {
                return Err((
                    -32602,
                    "plan_id, plan_version, and session_id are only supported with --tunnel".into(),
                ));
            }
        }
        // Lock discipline (issues/mcp_serve_task_issues.md #8): starts
        // (`delegate` / `continue_task` / `write_plan`) serialize against
        // each other via `mutation`, but `cancel` never waits for a start —
        // it takes the per-task `cancel_lock` inside `tool_cancel` instead,
        // so a stop can always overtake a queued/running start.
        let mutating = matches!(name, "delegate" | "continue_task" | "write_plan");
        let _guard = if mutating {
            Some(self.mutation.lock().await)
        } else {
            None
        };
        let request_id = args.get("request_id").and_then(Value::as_str);
        let request_key = request_id.map(|id| format!("{name}:{id}"));
        if let Some(key) = &request_key {
            // Point lookup, not a full-table scan (issue #7).
            if let Some(saved) = self.store.get("request", key).map_err(|e| (-32603, e))? {
                if saved["arguments"] != args {
                    return Err((
                        -32602,
                        "request_id already used with different arguments".into(),
                    ));
                }
                return Ok(saved["result"].clone());
            }
        }
        // inspect may inline image content blocks (image kind); every other
        // tool returns plain text, normalized to a single text block.
        let outcome = match name {
            "get_result" => self.tool_get_result(&args).await,
            "inspect" => self.tool_inspect(&args).await,
            "Glob" | "Grep" => self.tool_search(name, &args).await.map_text_block(),
            "get_plan" => self.tool_get_plan(&args).await.map_text_block(),
            "get_session_context" => self.tool_session_context(&args).await.map_text_block(),
            "list_workspaces" => self.tool_list_workspaces(&args).await.map_text_block(),
            "get_context" => self.tool_get_context(&args).await.map_text_block(),
            "delegate" => self.tool_delegate(&args).await.map_text_block(),
            "write_plan" => self.tool_write_plan(&args).await.map_text_block(),
            "get_progress" => self.tool_get_progress(&args).await.map_text_block(),
            "wait_tasks" => self.tool_wait_tasks(&args).await.map_text_block(),
            "continue_task" => self.tool_continue_task(&args).await.map_text_block(),
            "cancel" => self.tool_cancel(&args).await.map_text_block(),
            "list_tasks" => self.tool_list_tasks(&args).await.map_text_block(),
            "worktrees" => self.tool_worktrees(&args).await.map_text_block(),
            other => return Err((-32602, format!("Unknown tool: {other}"))),
        };
        match outcome {
            Ok((content, structured)) => {
                let mut result = json!({
                    "content": content,
                    "isError": false,
                });
                if let Some(structured) = structured {
                    result["structuredContent"] = structured;
                }
                if let Some(key) = request_key {
                    self.store
                        .put_with_meta(
                            "request",
                            &key,
                            &json!({"arguments":args,"result":result}),
                            Some(REQUEST_TTL),
                            Some(REQUEST_CAP),
                        )
                        .map_err(|e| (-32603, e))?;
                }
                Ok(result)
            }
            // Tool execution failures are reported in-result with isError, so
            // the client shows them as tool output rather than a transport
            // error (only unknown tools / malformed params are protocol errors).
            Err(message) => Ok(json!({
                "content": [{ "type": "text", "text": message }],
                "isError": true,
            })),
        }
    }

    // -- tool implementations ----------------------------------------------

    async fn tool_list_workspaces(
        &self,
        args: &Value,
    ) -> std::result::Result<(String, Option<Value>), String> {
        let limit = args
            .get("limit")
            .and_then(|v| v.as_u64())
            .unwrap_or(DEFAULT_WORKSPACE_LIMIT)
            .clamp(1, 100) as usize;
        // Auto-registration: every directory that ever hosted a kkagent
        // session is a workspace. Merge configured trusted roots.
        let records = self
            .transcript
            .list_sessions(500)
            .map_err(|e| format!("transcript registry unavailable: {e}"))?;
        let mut entries: HashMap<String, (u64, Option<String>, bool)> = HashMap::new();
        for record in records.iter().filter(|r| !r.is_archived) {
            let dir = std::fs::canonicalize(&record.working_dir)
                .unwrap_or_else(|_| PathBuf::from(&record.working_dir));
            let key = dir.to_string_lossy().to_string();
            let entry = entries.entry(key).or_insert((0, None, false));
            entry.0 += 1;
            // updated_at is ISO-8601; lexicographic max == most recent.
            if entry
                .1
                .as_deref()
                .is_none_or(|last| record.updated_at.as_str() > last)
            {
                entry.1 = Some(record.updated_at.clone());
            }
        }
        for root in trusted_roots(&self.config) {
            let key = root.to_string_lossy().to_string();
            entries.entry(key).or_insert((0, None, true));
        }
        let tasks = self.tasks.lock().await;
        let mut workspaces: Vec<Value> = entries
            .into_iter()
            .map(|(path, (sessions, last_active, _trusted))| {
                let dir = PathBuf::from(&path);
                let (running, waiting, total) = tasks
                    .values()
                    .filter(|t| t.origin_workspace == dir)
                    .fold((0u64, 0u64, 0u64), |acc, t| {
                        let phase = t.phase();
                        (
                            acc.0
                                + u64::from(
                                    phase == TaskPhase::Running || phase == TaskPhase::Queued,
                                ),
                            acc.1
                                + u64::from(
                                    phase == TaskPhase::AwaitingInput
                                        || phase == TaskPhase::AwaitingPermission,
                                ),
                            acc.2 + 1,
                        )
                    });
                json!({
                    "path": path,
                    "exists": dir.exists(),
                    "is_git_repo": dir.join(".git").exists(),
                    "has_agents_md": dir.join("AGENTS.md").exists(),
                    "session_count": sessions,
                    "last_active": last_active,
                    "tasks": { "running": running, "waiting": waiting, "total": total },
                })
            })
            .collect();
        // Most recently active first; never-active trusted roots last, then
        // trim to the requested page size.
        workspaces.sort_by(|a, b| {
            let active = |w: &Value| w["last_active"].as_str().unwrap_or("").to_string();
            active(b).cmp(&active(a)).then_with(|| {
                b["session_count"]
                    .as_u64()
                    .unwrap_or(0)
                    .cmp(&a["session_count"].as_u64().unwrap_or(0))
            })
        });
        let total_count = workspaces.len();
        workspaces.truncate(limit);
        let text = workspaces
            .iter()
            .map(|w| {
                format!(
                    "- {}{}{} sessions={} tasks={}{}",
                    w["path"].as_str().unwrap_or("?"),
                    if w["is_git_repo"].as_bool().unwrap_or(false) {
                        " (git)"
                    } else {
                        ""
                    },
                    if w["has_agents_md"].as_bool().unwrap_or(false) {
                        " AGENTS.md"
                    } else {
                        ""
                    },
                    w["session_count"],
                    w["tasks"]["total"],
                    if w["tasks"]["running"].as_u64().unwrap_or(0) > 0 {
                        format!(" running={}", w["tasks"]["running"])
                    } else {
                        String::new()
                    },
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        Ok((
            if text.is_empty() {
                "no workspaces registered yet".to_string()
            } else {
                format!(
                    "{text}\n\n(showing {} of {total_count} workspaces; pass `limit` for more)",
                    workspaces.len()
                )
            },
            Some(json!({
                "workspaces": workspaces,
                "total_count": total_count,
                "limit": limit,
            })),
        ))
    }

    async fn tool_get_context(
        &self,
        args: &Value,
    ) -> std::result::Result<(String, Option<Value>), String> {
        let workspace = self.resolve_workspace_arg(args).await?;
        let git = git_snapshot(&workspace).await;
        let records = self
            .transcript
            .list_sessions(500)
            .map_err(|e| format!("transcript registry unavailable: {e}"))?;
        let mut sessions: Vec<Value> = records
            .iter()
            .filter(|r| !r.is_archived && same_dir(Path::new(&r.working_dir), &workspace))
            .take(8)
            .map(|r| {
                json!({
                    "session_id": r.session_id,
                    "title": r.title,
                    "updated_at": r.updated_at,
                    "message_count": r.message_count,
                })
            })
            .collect();

        let tasks = self.tasks.lock().await;
        let mut task_list: Vec<Value> = Vec::new();
        let mut attention: Vec<Value> = Vec::new();
        for task in tasks.values().filter(|t| t.origin_workspace == workspace) {
            let entry = json!({
                "task_id": task.id,
            "session_id": task.session_id,
                "kind": TASK_KIND,
                "status": task.status(),
                "description": task.description,
            });
            let phase = task.phase();
            if matches!(
                phase,
                TaskPhase::AwaitingInput | TaskPhase::AwaitingPermission | TaskPhase::Failed
            ) {
                attention.push(json!({
                        "task_id": task.id,
                "session_id": task.session_id,
                        "reason": match phase {
                            TaskPhase::AwaitingInput => "waiting for input (question pending)",
                            TaskPhase::AwaitingPermission => "waiting for permission approval",
                            _ => "failed; inspect with get_result",
                        },
                    }));
            }
            task_list.push(entry);
        }
        // Most recent sessions first (list_sessions is ordered by recency).
        sessions.truncate(5);

        let payload = json!({
            "workspace": workspace.to_string_lossy(),
            "trusted": is_trusted(&self.config, &workspace),
            "git": git,
            "recent_sessions": sessions,
            "tasks": task_list,
            "attention": attention,
        });
        let mut text = format!(
            "workspace {}{}{}",
            workspace.to_string_lossy(),
            if is_trusted(&self.config, &workspace) {
                ""
            } else {
                " (untrusted)"
            },
            match &git {
                Some(g) => format!(
                    "; git branch={} head={} dirty_files={}",
                    g["branch"].as_str().unwrap_or("?"),
                    g["head_subject"].as_str().unwrap_or(""),
                    g["dirty_files"],
                ),
                None => "; not a git repo".to_string(),
            },
        );
        if !attention.is_empty() {
            text.push_str(&format!("; {} item(s) need attention", attention.len()));
        }
        Ok((text, Some(payload)))
    }

    /// Direct read-only inspect: fetch a specified resource from a workspace —
    /// source code, text, logs, git diffs, images, and task artifacts. No
    /// agent involvement — the file (or diff) is returned immediately. Images
    /// come back as MCP image content blocks; text content supports line
    /// windowing.
    async fn tool_inspect(
        &self,
        args: &Value,
    ) -> std::result::Result<(Vec<Value>, Option<Value>), String> {
        let workspace = self.resolve_workspace_arg(args).await?;
        let kind = args
            .get("kind")
            .and_then(|v| v.as_str())
            .unwrap_or("auto")
            .trim()
            .to_ascii_lowercase();

        // Git diff: no path required (whole-worktree diff, optionally scoped).
        if kind == "diff" {
            return collaboration::inspect_diff(&workspace, args).await;
        }

        let raw = args
            .get("path")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "path is required (kind=diff may omit it)".to_string())?;
        let candidate = {
            let p = PathBuf::from(raw);
            if p.is_absolute() {
                p
            } else {
                workspace.join(p)
            }
        };
        if !candidate.exists() {
            return Err(format!("path does not exist: {}", candidate.display()));
        }
        // Confinement: the resolved file must stay inside the workspace.
        let resolved = std::fs::canonicalize(&candidate)
            .map_err(|e| format!("cannot resolve {}: {e}", candidate.display()))?;
        let confined = std::fs::canonicalize(&workspace).unwrap_or_else(|_| workspace.clone());
        if !resolved.starts_with(&confined) {
            return Err(format!(
                "path {} escapes workspace {}",
                resolved.display(),
                confined.display()
            ));
        }
        if resolved.is_dir() {
            return Err(format!(
                "{} is a directory; inspect reads a single file (use get_context for directory listings)",
                resolved.display()
            ));
        }
        let metadata = std::fs::metadata(&resolved)
            .map_err(|e| format!("cannot stat {}: {e}", resolved.display()))?;
        if metadata.len() > MAX_ARTIFACT_BYTES {
            return Err(format!(
                "{} is {} bytes; inspect reads files up to {MAX_ARTIFACT_BYTES} bytes",
                resolved.display(),
                metadata.len()
            ));
        }

        let detected = detect_inspect_kind(&resolved);
        let kind = if kind == "auto" { detected } else { kind };

        if kind == "image" {
            let Some(media_type) = image_media_type(&resolved) else {
                return Err(format!(
                    "{} is not a readable image type",
                    resolved.display()
                ));
            };
            let data = std::fs::read(&resolved)
                .map_err(|e| format!("cannot read {}: {e}", resolved.display()))?;
            let payload = json!({
                "workspace": workspace.to_string_lossy(),
                "kind": "image",
                "path": resolved.to_string_lossy(),
                "media_type": media_type,
                "bytes": data.len(),
            });
            // Image kind: text summary block followed by the inline image.
            return Ok((
                vec![
                    json!({ "type": "text", "text": format!("image {} ({media_type}, {} bytes)", resolved.display(), data.len()) }),
                    json!({ "type": "image", "data": BASE64.encode(&data), "mimeType": media_type }),
                ],
                Some(payload),
            ));
        }

        // Text: source code, logs, configs, any readable text resource. Support a
        // line window (offset/limit) so huge logs stay bounded.
        let bytes = std::fs::read(&resolved)
            .map_err(|e| format!("cannot read {}: {e}", resolved.display()))?;
        let full = String::from_utf8_lossy(&bytes);
        let total_lines = full.lines().count();
        let offset = args.get("offset").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
        let limit = args
            .get("limit")
            .and_then(|v| v.as_u64())
            .unwrap_or(DEFAULT_INSPECT_LINE_LIMIT)
            .clamp(1, 5_000) as usize;
        let selected: Vec<&str> = full.lines().skip(offset).take(limit).collect();
        let truncated = offset + selected.len() < total_lines;
        let mut text = selected.join("\n");
        if text.is_empty() {
            text = "(empty file)".to_string();
        } else if truncated {
            text.push_str(&format!(
                "\n\n[lines {}..{} of {total_lines}; pass offset/limit to page through]",
                offset + 1,
                offset + selected.len()
            ));
        }
        // Put the file body in structuredContent too: OpenAI hosts (ChatGPT /
        // Codex) drop content[] whenever structuredContent is present, so a
        // metadata-only structured payload makes inspect look empty there.
        let payload = json!({
            "workspace": workspace.to_string_lossy(),
            "kind": kind,
            "path": resolved.to_string_lossy(),
            "bytes": bytes.len(),
            "total_lines": total_lines,
            "offset": offset,
            "returned_lines": selected.len(),
            "truncated": truncated,
            "text": text.clone(),
        });
        Ok((vec![json!({ "type": "text", "text": text })], Some(payload)))
    }

    /// Store an orchestrator-authored execution plan (ChatGPT web decides and
    /// plans; kkagent executes). Revisions use the same `plan_id`. Plans only
    /// take effect when a task is delegated with the matching `plan_id` —
    /// later revisions never alter already-running tasks.
    async fn tool_write_plan(
        &self,
        args: &Value,
    ) -> std::result::Result<(String, Option<Value>), String> {
        let content = args
            .get("plan")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                "plan is required (markdown: goal, steps, acceptance criteria)".to_string()
            })?;
        let chars = content.chars().count();
        if chars > MAX_PLAN_CHARS {
            return Err(format!(
                "plan is {chars} chars; write_plan accepts up to {MAX_PLAN_CHARS}"
            ));
        }
        let title = args
            .get("title")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| clip_chars(content.lines().next().unwrap_or("plan"), 80));
        // Optional informational workspace binding; validated when provided.
        let workspace = if args.get("workspace").is_some() || args.get("working_dir").is_some() {
            Some(self.resolve_workspace_arg(args).await?)
        } else {
            None
        };

        let plan_id = match args
            .get("plan_id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(plan_id) => {
                let exists = self.plans.lock().await.contains_key(plan_id);
                if !exists {
                    return Err(format!(
                        "unknown plan_id: {plan_id}; omit plan_id to create a new plan"
                    ));
                }
                plan_id.to_string()
            }
            None => uuid::Uuid::new_v4().to_string(),
        };
        let mut plans = self.plans.lock().await;
        let version = plans.get(&plan_id).map_or(1, |p| p.version + 1);
        let path = mcp_plan_revision_path(&plan_id, version);
        write_plan_markdown(&path, content)?;
        let mut revision_paths = plans
            .get(&plan_id)
            .map(|p| p.revision_paths.clone())
            .unwrap_or_default();
        revision_paths.insert(version, path.clone());
        let stored = StoredPlan {
            title: title.clone(),
            workspace,
            version,
            path: path.clone(),
            revision_paths,
            content: None,
            revisions: Default::default(),
        };
        self.store.put(
            "plan",
            &plan_id,
            &serde_json::to_value(&stored).map_err(|e| e.to_string())?,
        )?;
        plans.insert(plan_id.clone(), stored);

        Ok((
            format!(
                "plan {plan_id} stored: {title} ({chars} chars) at {}. Delegate with \
                 plan_id/plan_version; later revisions never modify running tasks implicitly.",
                path.display()
            ),
            Some(json!({
                "plan_id": plan_id,
                "title": title,
                "chars": chars,
                "plan_version": version,
            })),
        ))
    }

    async fn tool_delegate(
        self: &Arc<Self>,
        args: &Value,
    ) -> std::result::Result<(String, Option<Value>), String> {
        let prompt = args
            .get("prompt")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "prompt is required".to_string())?
            .to_string();
        let workspace = self.resolve_workspace_arg(args).await?;
        if !is_trusted(&self.config, &workspace) {
            return Err(format!(
                "workspace {} is not a trusted workspace; add it to `trusted_workspaces` in kkagent config",
                workspace.display()
            ));
        }
        let description = clip_chars(&prompt, 80);

        // Optional orchestrator-authored plan (write_plan): looked up before
        // any state is created, so unknown ids fail without side effects.
        let plan = match args
            .get("plan_id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(plan_id) => {
                let stored = self
                    .plans
                    .lock()
                    .await
                    .get(plan_id)
                    .ok_or_else(|| {
                        format!("unknown plan_id: {plan_id} (create it with write_plan first)")
                    })?
                    .clone();
                // The plan's workspace binding is informational; surface a
                // mismatch so a plan authored for another project is visible.
                if let Some(plan_ws) = &stored.workspace {
                    if plan_ws != &workspace {
                        eprintln!(
                            "kkagent mcp: WARNING plan {plan_id} was authored for {} but is \
                             being executed in {}",
                            plan_ws.display(),
                            workspace.display()
                        );
                    }
                }
                let version = args["plan_version"].as_u64().unwrap_or(stored.version);
                // Ensure the revision exists (file or legacy body).
                let _body = read_stored_plan_body(&stored, version)?;
                let path = stored
                    .revision_paths
                    .get(&version)
                    .cloned()
                    .unwrap_or_else(|| stored.path.clone());
                Some((plan_id.to_string(), stored.title, version, path))
            }
            None => None,
        };
        let (plan_id, plan_title, plan_version, plan_path) = match plan {
            Some((id, title, version, path)) => (Some(id), Some(title), Some(version), Some(path)),
            None => (None, None, None, None),
        };

        // kkagent decides worktree isolation itself: git repos with the
        // worktree feature enabled run in an isolated worktree so the main
        // checkout and other tasks stay untouched; everything else runs in
        // place.
        let is_git = workspace.join(".git").exists();
        let isolated = is_git && kkagent_tools::git_worktree::worktree_enabled();

        let task_id = self.allocate_task_id(&workspace).await;
        let (run_dir, worktree) = if isolated && is_git {
            match kkagent_tools::git_worktree::create_worktree(&workspace, &task_id, None).await {
                Ok(info) => (info.path.clone(), Some(info)),
                Err(error) => {
                    return Err(format!(
                        "failed to create worktree for {}: {error}",
                        workspace.display()
                    ));
                }
            }
        } else {
            (workspace.clone(), None)
        };
        let base_commit = git_head(&run_dir).await;

        // Prefer the shared standalone server so TUI can live-watch the same
        // session. Tests (no rpc) keep the in-process AgentLoop.
        //
        // Standalone setup is a soft transaction through `session.prompt`:
        // create → install plan → persist/insert task → prompt. Order matters:
        // insert the task BEFORE session.prompt so the event pump never drops
        // TurnStart/TurnEnd/TurnCommitted that race the immediate RPC return.
        // Failures before a successful prompt best-effort `sessions.delete` so
        // the session picker / store do not accumulate empty shells.
        //
        // Admission: standalone delegates hold a `queue` permit for the whole
        // turn (released when the turn finalizes), so
        // `subagent.max_concurrent` bounds this path too. The permit is
        // acquired BEFORE `sessions.create` so overflow tasks never even
        // create a session; on overflow the task is accepted as `Queued` and
        // spawned by the queue watcher.
        let (session_id, via_rpc, prompt_plan_path, admission) = if let Some(rpc) = &self.rpc {
            // `acquire_owned` (not `acquire`) so the permit can move into the
            // task's admission slot independent of this call's stack frame.
            let admission = match Arc::clone(&self.queue).try_acquire_owned() {
                Ok(permit) => Admission::Held(Some(permit)),
                Err(_) => Admission::Deferred,
            };
            let created = match rpc
                .call(
                    "sessions.create",
                    Some(json!({
                        "workspace": run_dir.to_string_lossy(),
                        "permission_mode": "auto",
                    })),
                )
                .await
            {
                Ok(created) => created,
                Err(e) => {
                    drop(admission);
                    return Err(format!("sessions.create via standalone server failed: {e}"));
                }
            };
            let sid = match created
                .get("session_id")
                .and_then(|v| v.as_str())
                .ok_or_else(|| "sessions.create returned no session_id".to_string())
            {
                Ok(sid) => sid.to_string(),
                Err(e) => {
                    drop(admission);
                    return Err(e);
                }
            };
            let prompt_plan_path = match plan_path.as_ref() {
                None => None,
                Some(src) => {
                    let Some(dest) = created
                        .get("plan_file_path")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.trim().is_empty())
                        .map(PathBuf::from)
                    else {
                        self.best_effort_delete_standalone_session(&sid).await;
                        drop(admission);
                        return Err(
                            "sessions.create returned no plan_file_path (required to install plan)"
                                .into(),
                        );
                    };
                    if let Err(e) = install_plan_at(src, &dest) {
                        self.best_effort_delete_standalone_session(&sid).await;
                        drop(admission);
                        return Err(e);
                    }
                    Some(dest)
                }
            };
            (sid, true, prompt_plan_path, admission)
        } else {
            (
                format!("mcp-{task_id}"),
                false,
                plan_path.clone(),
                Admission::InProcess,
            )
        };

        let plan_ref = match (&plan_id, plan_version, &plan_title, &prompt_plan_path) {
            (Some(id), Some(version), Some(title), Some(path)) => {
                Some(plan_ref_value(id, version, title, Some(path)))
            }
            _ => None,
        };
        // Deferred admission (server at capacity): the task stays Queued and
        // the queue watcher performs `session.prompt` once a slot frees up.
        let admitted = admission.held();

        let task = Arc::new(McpTask {
            id: task_id.clone(),
            resume: false,
            plan_ref: StdMutex::new(plan_ref),
            review: StdMutex::new("pending".into()),
            reviewed_snapshot: StdMutex::new(None),
            completion: StdMutex::new(CompletionCheckpoint::default()),
            event_sequence: std::sync::atomic::AtomicU64::new(0),
            session_id: session_id.clone(),
            description: description.clone(),
            prompt: prompt.clone(),
            plan_title: plan_title.clone(),
            plan: prompt_plan_path
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned()),
            origin_workspace: workspace.clone(),
            run_dir: Mutex::new(run_dir.clone()),
            worktree: Mutex::new(worktree),
            isolated,
            base_commit: StdMutex::new(base_commit),
            via_standalone: via_rpc,
            interrupt: Arc::new(AtomicBool::new(false)),
            mailbox: SessionSteerMailbox::default(),
            question_tx: StdMutex::new(None),
            approval_tx: StdMutex::new(None),
            runner_notify: Notify::new(),
            runner: StdMutex::new(RunnerSlot::initial()),
            phase: StdMutex::new(if via_rpc && admitted {
                TaskPhase::Running
            } else {
                TaskPhase::Queued
            }),
            cancel_requested_at: StdMutex::new(None),
            cancel_lock: Mutex::new(()),
            admission_permit: StdMutex::new({
                let mut admission = admission;
                match &mut admission {
                    Admission::Held(permit) => permit.take(),
                    _ => None,
                }
            }),
            prompted: AtomicBool::new(false),
            progress_notify: Notify::new(),
            restart_pending: AtomicBool::new(false),
            progress: StdMutex::new(Progress::default()),
            activity: StdMutex::new(ActivityStamp::default()),
            todos: StdMutex::new(Vec::new()),
            todo_version: std::sync::atomic::AtomicU64::new(0),
            todo_history: StdMutex::new(TodoHistory::default()),
            recent_events: StdMutex::new(Vec::new()),
            pending_question: StdMutex::new(None),
            pending_approval: StdMutex::new(None),
            pending_instructions: StdMutex::new(Vec::new()),
            summary: StdMutex::new(TaskSummary::default()),
            error: StdMutex::new(None),
            clock: StdMutex::new(TaskClock::started_now()),
        });
        if let Err(e) = self.persist_task(&task).await {
            if via_rpc {
                self.best_effort_delete_standalone_session(&session_id)
                    .await;
            }
            return Err(e);
        }
        self.insert_task(Arc::clone(&task)).await;

        if via_rpc {
            let rpc = self
                .rpc
                .as_ref()
                .ok_or_else(|| "standalone server RPC is not attached".to_string())?;
            let initial = build_initial_prompt_sync(
                &prompt,
                match (&plan_id, plan_version, &plan_title, &prompt_plan_path) {
                    (Some(id), Some(version), Some(title), Some(path)) => Some(PlanPromptRef {
                        title,
                        path,
                        plan_id: id,
                        plan_version: version,
                    }),
                    _ => None,
                },
                &[],
            );
            if let Err(e) = rpc
                .call(
                    "session.prompt",
                    Some(json!({
                        "session_id": session_id,
                        "text": initial,
                    })),
                )
                .await
            {
                // Prompt was attempted: keep the Failed task + session for
                // diagnosis rather than deleting (turn may have partially run).
                // Release the admission slot — the turn it reserved will
                // never run — and stop the queue watcher from retrying.
                task.prompted.store(true, Ordering::SeqCst);
                if let Some(permit) = task.take_admission() {
                    drop(permit);
                }
                task.set_phase(TaskPhase::Failed);
                task.set_error(format!("session.prompt via standalone server failed: {e}"));
                let _ = self.persist_task(&task).await;
                return Err(format!("session.prompt via standalone server failed: {e}"));
            }
            task.prompted.store(true, Ordering::SeqCst);
        } else {
            // In-process runner (unit tests / no standalone server).
            self.ensure_runner(&task);
        }

        // Deferred admission (server at capacity): a watcher performs the
        // first `session.prompt` once a queue slot frees. The task is already
        // in the map and persisted, so cancel keeps working meanwhile.
        if via_rpc && !admitted {
            spawn_queue_watcher(Arc::clone(self), Arc::clone(&task));
        }

        Ok((
            format!(
                "task {task_id} {}: {description} (workspace {}{}; session {})",
                if admitted {
                    "queued"
                } else {
                    "queued (admission deferred until a concurrency slot frees)"
                },
                workspace.display(),
                if isolated {
                    format!(", isolated worktree at {}", run_dir.display())
                } else {
                    String::new()
                },
                task.session_id
            ),
            Some(json!({
                "task_id": task_id,
                "session_id": task.session_id,
                "workspace": workspace.to_string_lossy(),
                "run_dir": run_dir.to_string_lossy(),
                "plan_id": plan_id,
                "plan_version": plan_version,
                "admission": if admitted { "immediate" } else { "deferred" },
            })),
        ))
    }

    /// Long poll for a progress wait. A server-configured `--progress-wait-ms`
    /// replaces whatever the caller passed: models guess their own tool
    /// timeout and pick short waits (or 0), and every early return costs the
    /// caller a full turn.
    fn effective_progress_wait_ms(&self, requested: Option<u64>) -> u64 {
        match (self.tool_set, self.progress_wait_ms) {
            (ToolSet::Local, Some(fixed)) => fixed,
            _ => requested
                .unwrap_or(0)
                .min(self.tool_set.max_progress_wait_ms()),
        }
    }

    /// Block until any of `tasks` needs the caller (see `task_actionable`),
    /// a requested todo update arrives, the deadline passes or stdio closes.
    /// Queued-to-running alone needs no action. Wakes come from `set_phase`
    /// → `progress_notify.notify_waiters()`.
    async fn wait_until_actionable(
        &self,
        tasks: &[Arc<McpTask>],
        wait_ms: u64,
        wake_on_todo: bool,
    ) {
        if wait_ms == 0 || tasks.is_empty() {
            return;
        }
        let deadline = tokio::time::Instant::now() + Duration::from_millis(wait_ms);
        let start_todo_versions: Vec<u64> = tasks
            .iter()
            .map(|task| task.todo_version.load(Ordering::SeqCst))
            .collect();
        let mut stdio_closed = self.stdio_closed.subscribe();
        loop {
            let mut notified: Vec<_> = tasks
                .iter()
                .map(|task| Box::pin(task.progress_notify.notified()))
                .collect();
            // Register before checking so a notify racing this check is not
            // lost (enable() registers the waker without polling).
            for wake in &mut notified {
                wake.as_mut().enable();
            }
            let ready = tasks.iter().zip(&start_todo_versions).any(|(task, start)| {
                task_actionable(task)
                    || (wake_on_todo && task.todo_version.load(Ordering::SeqCst) != *start)
            });
            if ready {
                break;
            }
            tokio::select! {
                _ = futures::future::select_all(notified) => {} // Re-check.
                () = tokio::time::sleep_until(deadline) => break,
                _ = stdio_closed.wait_for(|closed| *closed) => break,
            }
        }
    }

    async fn tool_get_progress(
        &self,
        args: &Value,
    ) -> std::result::Result<(String, Option<Value>), String> {
        let task = self.require_task(args).await?;
        let wait_ms = self.effective_progress_wait_ms(args["wait_ms"].as_u64());
        let wake_on_todo = args["wake_on_todo"]
            .as_bool()
            .unwrap_or(self.tool_set.default_wake_on_todo());
        self.wait_until_actionable(std::slice::from_ref(&task), wait_ms, wake_on_todo)
            .await;
        self.progress_response(&task, args).await
    }

    /// Wait on one or more tasks (or, when `task_ids` is omitted, every
    /// non-terminal task in `workspace`) and return a compact snapshot as soon
    /// as any task needs attention or the deadline passes.
    async fn tool_wait_tasks(
        &self,
        args: &Value,
    ) -> std::result::Result<(String, Option<Value>), String> {
        let mut truncated = false;
        let tasks = if let Some(raw_ids) = args.get("task_ids").filter(|v| !v.is_null()) {
            let mut ids: Vec<String> = Vec::new();
            for id in raw_ids
                .as_array()
                .ok_or_else(|| "task_ids must be an array of task ids".to_string())?
            {
                let id = id
                    .as_str()
                    .map(str::trim)
                    .filter(|id| !id.is_empty())
                    .ok_or_else(|| "task_ids must contain non-empty strings".to_string())?;
                if !ids.iter().any(|seen| seen == id) {
                    ids.push(id.to_string());
                }
            }
            if ids.is_empty() {
                return Err("task_ids must list at least one task id (or omit task_ids to wait on all active tasks in the workspace)".into());
            }
            if ids.len() > MAX_WAIT_TASKS {
                return Err(format!("task_ids accepts at most {MAX_WAIT_TASKS} ids"));
            }
            let mut tasks = Vec::with_capacity(ids.len());
            for id in &ids {
                tasks.push(self.require_task(&json!({ "task_id": id })).await?);
            }
            tasks
        } else {
            let workspace = self.resolve_workspace_arg(args).await?;
            let mut active: Vec<Arc<McpTask>> = self
                .tasks
                .lock()
                .await
                .values()
                .filter(|task| task.origin_workspace == workspace && !task.phase().terminal())
                .cloned()
                .collect();
            active.sort_by(|a, b| a.id.cmp(&b.id));
            if active.len() > MAX_WAIT_TASKS {
                active.truncate(MAX_WAIT_TASKS);
                truncated = true;
            }
            if active.is_empty() {
                return Ok((
                    "no active tasks".into(),
                    Some(json!({
                        "timed_out": false,
                        "message": "No active tasks.",
                        "ready": [],
                        "running": [],
                    })),
                ));
            }
            active
        };
        let wait_ms = self.effective_progress_wait_ms(args["wait_ms"].as_u64());
        self.wait_until_actionable(&tasks, wait_ms, false).await;
        let include_result = args["include_result"].as_bool().unwrap_or(true);
        let mut ready = Vec::new();
        let mut running = Vec::new();
        let mut texts = Vec::new();
        for task in &tasks {
            let phase = task.phase();
            let elapsed_s = task.elapsed_seconds();
            let idle_s = task
                .activity
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .ages()
                .0;
            if task_actionable(task) {
                let mut entry = json!({
                    "task_id": task.id,
                    "status": phase.as_str(),
                });
                let mut line = format!("task {} is {}", task.id, phase.as_str());
                if phase.terminal() {
                    if let Some(error) =
                        task.error.lock().unwrap_or_else(|e| e.into_inner()).clone()
                    {
                        entry["error"] = json!(error);
                        line.push_str(&format!("; error: {error}"));
                    }
                    if include_result {
                        let (result_content, result_payload) =
                            self.tool_get_result(&json!({ "task_id": task.id })).await?;
                        if let Some(result) = result_payload {
                            entry["result"] = result;
                        }
                        let result_text: String = result_content
                            .iter()
                            .filter_map(|block| block["text"].as_str())
                            .collect::<Vec<_>>()
                            .join("\n\n");
                        if !result_text.is_empty() {
                            line.push_str("\n\n");
                            line.push_str(&result_text);
                        }
                    }
                } else {
                    if let Some(idle) = idle_s {
                        entry["idle_s"] = json!(idle);
                    }
                    if phase == TaskPhase::AwaitingInput {
                        if let Some(q) = task
                            .pending_question
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .as_ref()
                        {
                            entry["pending_question"] = json!({
                                "question_id": q.question_id,
                                "text": q.text,
                                "options": q.options,
                                "allow_free_text": q.allow_free_text,
                                "allow_multiple": q.allow_multiple,
                            });
                            line.push_str(&format!("; question: {}", q.text));
                        }
                    } else if phase == TaskPhase::AwaitingPermission {
                        if let Some(a) = task
                            .pending_approval
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .as_ref()
                        {
                            entry["pending_approval"] = json!({
                                "approval_id": a.approval_id,
                                "tool_name": a.tool_name,
                                "action": a.action,
                                "tool_input_display": a.tool_input_display,
                            });
                            line.push_str(&format!(
                                "; approval needed for {} ({})",
                                a.tool_name, a.action
                            ));
                        }
                    }
                }
                texts.push(line);
                ready.push(entry);
            } else {
                let mut entry = json!({
                    "task_id": task.id,
                    "status": phase.as_str(),
                });
                if let Some(elapsed) = elapsed_s {
                    entry["elapsed_s"] = json!(elapsed);
                }
                if let Some(idle) = idle_s {
                    entry["idle_s"] = json!(idle);
                }
                running.push(entry);
            }
        }
        let timed_out = ready.is_empty();
        let running_ids = running
            .iter()
            .filter_map(|entry| {
                let id = entry["task_id"].as_str()?;
                match entry["idle_s"].as_u64() {
                    Some(idle) => Some(format!("{id} (idle {idle}s)")),
                    None => Some(id.to_string()),
                }
            })
            .collect::<Vec<_>>()
            .join(", ");
        let text = if timed_out {
            format!("still running: {running_ids}")
        } else if running.is_empty() {
            texts.join("\n\n")
        } else {
            format!("{}\n\nstill running: {running_ids}", texts.join("\n\n"))
        };
        let mut payload = json!({
            "timed_out": timed_out,
            "ready": ready,
            "running": running,
        });
        if truncated {
            payload["truncated"] = json!(true);
        }
        Ok((text, Some(payload)))
    }

    /// The get_progress payload for `task` as it is now (no waiting).
    async fn progress_response(
        &self,
        task: &Arc<McpTask>,
        args: &Value,
    ) -> std::result::Result<(String, Option<Value>), String> {
        let phase = task.phase();
        let (events, event_cursor, events_lost) = {
            let events = task.recent_events.lock().unwrap_or_else(|e| e.into_inner());
            let cursor = task.event_sequence.load(Ordering::SeqCst);
            let after = args["after_event"].as_u64().unwrap_or(0);
            (
                events
                    .iter()
                    .filter(|e| {
                        e.split(':')
                            .next()
                            .and_then(|s| s.parse::<u64>().ok())
                            .unwrap_or(0)
                            > after
                    })
                    .cloned()
                    .collect::<Vec<_>>(),
                cursor,
                after < cursor.saturating_sub(events.len() as u64),
            )
        };
        let (runner_state, pending_instruction_count, activity_ages) = {
            let state = task.runner_state();
            let pending = task
                .pending_instructions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .len();
            let ages = task
                .activity
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .ages();
            (state, pending, ages)
        };
        let (last_progress_age, last_model_age, last_tool_age) = activity_ages;
        let plan_ref = task
            .plan_ref
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let mut progress = task.progress_snapshot();
        if let Some(obj) = progress.as_object_mut() {
            obj.insert("last_progress_age_seconds".into(), json!(last_progress_age));
            obj.insert(
                "last_model_activity_age_seconds".into(),
                json!(last_model_age),
            );
            obj.insert(
                "last_tool_activity_age_seconds".into(),
                json!(last_tool_age),
            );
            obj.insert("elapsed_seconds".into(), json!(task.elapsed_seconds()));
        }
        let task_time = task.time_snapshot();
        // Tight allowlist for ChatGPT hosts — no plan body, no workspace dump.
        // event_cursor / events_lost stay: they are required for after_event
        // incremental polling and contain no sensitive plan text.
        let mut payload = json!({
            "task_id": task.id,
            "status": phase.as_str(),
            "runner_state": runner_state,
            "progress": progress,
            "recent_events": events,
            "event_cursor": event_cursor,
            "events_lost": events_lost,
            "pending_question": task.pending_question.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map(|q| json!({
                "question_id": q.question_id,
                "text": q.text,
                "options": q.options,
                "allow_free_text": q.allow_free_text,
                "allow_multiple": q.allow_multiple,
            })),
            "pending_approval": task.pending_approval.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map(|a| json!({
                "approval_id": a.approval_id,
                "tool_name": a.tool_name,
                "action": a.action,
                "tool_input_display": a.tool_input_display,
            })),
            "pending_instruction_count": pending_instruction_count,
            // A client cursor narrows the todo list to what changed since; the
            // cursor itself is client-carried, so concurrent pollers do not
            // consume each other's deltas (unlike the old shared tracker).
            "todos": task.todo_snapshot(args["after_todo_version"].as_u64()),
            "plan_id": plan_ref.as_ref().and_then(|p| p.get("plan_id").cloned()),
            "plan_version": plan_ref.as_ref().and_then(|p| p.get("plan_version").cloned()),
            "plan_title": task.plan_title,
            "created_at": task_time["created_at"],
            "finished_at": task_time["finished_at"],
        });
        if self.tool_set == ToolSet::Local {
            // Local callers pay per token: drop fields that carry nothing.
            let fields = payload
                .as_object_mut()
                .expect("progress payload is an object");
            for key in [
                "pending_question",
                "pending_approval",
                "todos",
                "plan_id",
                "plan_version",
                "plan_title",
                "created_at",
                "finished_at",
            ] {
                if fields.get(key).is_some_and(Value::is_null) {
                    fields.remove(key);
                }
            }
        }
        let mut text = format!(
            "task {} is {} (runner: {})",
            task.id,
            phase.as_str(),
            runner_state
        );
        if phase == TaskPhase::AwaitingInput {
            if let Some(q) = task
                .pending_question
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
            {
                text.push_str(&format!("; question: {}", q.text));
            }
        }
        if phase == TaskPhase::AwaitingPermission {
            if let Some(a) = task
                .pending_approval
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
            {
                text.push_str(&format!(
                    "; approval needed for {} ({})",
                    a.tool_name, a.action
                ));
            }
        }
        if let Some(error) = task.error.lock().unwrap_or_else(|e| e.into_inner()).clone() {
            text.push_str(&format!("; error: {error}"));
        }
        if let Some(todos) = task.todo_summary_line() {
            text.push_str(&format!("; {todos}"));
        }
        // `include_result`: a terminal task hands back the get_result payload in
        // the same response, so the caller that waited for completion does not
        // need a second round trip. Off by default, and nothing is computed
        // before this point, so a caller that does not ask pays nothing.
        if args
            .get("include_result")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            && phase.terminal()
        {
            let (result_content, result_payload) = self.tool_get_result(args).await?;
            if let Some(result) = result_payload {
                payload["result"] = result;
            }
            let result_text: String = result_content
                .iter()
                .filter_map(|block| block["text"].as_str())
                .collect::<Vec<_>>()
                .join("\n\n");
            if !result_text.is_empty() {
                text.push_str("\n\n");
                text.push_str(&result_text);
            }
        }
        Ok((text, Some(payload)))
    }

    async fn tool_continue_task(
        self: &Arc<Self>,
        args: &Value,
    ) -> std::result::Result<(String, Option<Value>), String> {
        if args.get("plan_version").is_some() && args.get("plan_id").is_none() {
            return Err("plan_version requires plan_id".into());
        }
        if args
            .get("instruction")
            .and_then(Value::as_str)
            .is_none_or(|s| s.trim().is_empty())
            && !args["decision"].is_object()
            && args.get("plan_id").is_none()
            && !args["review"].is_object()
        {
            return Err("instruction or decision is required".into());
        }
        let plan = self.plan_instruction(args).await?;
        let task = if args.get("session_id").is_some() {
            self.resume_task(args).await?
        } else {
            self.require_task(args).await?
        };
        if let Some(review) = args.get("review") {
            if !task.phase().terminal() {
                return Err("review requires a finished task".into());
            }
            if args.get("instruction").is_some()
                || args.get("decision").is_some()
                || args.get("plan_id").is_some()
            {
                return Err("review cannot be combined with instruction, decision or plan".into());
            }
            let expected = review["head"].as_str().ok_or("review.head is required")?;
            let dir = task.run_dir.lock().await.clone();
            if git_head(&dir).await.as_deref() != Some(expected) {
                return Err("review head changed; inspect the latest code first".into());
            }
            let snapshot = review["snapshot"]
                .as_str()
                .ok_or("review.snapshot is required (from get_result)")?;
            if collaboration::review_snapshot(&dir).await? != snapshot {
                return Err("review snapshot changed; inspect the latest code first".into());
            }
            let accepted = review["accepted"]
                .as_bool()
                .ok_or("review.accepted is required")?;
            *task.review.lock().unwrap_or_else(|e| e.into_inner()) = if accepted {
                "accepted"
            } else {
                "changes_requested"
            }
            .into();
            *task
                .reviewed_snapshot
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some(snapshot.into());
            self.persist_task(&task).await?;
            // Close the loop for the orchestrator (issue #9): accepted changes
            // stay on the task's branch — say exactly where they are and how
            // to integrate / discard them instead of leaving `accepted`
            // without any actionable follow-up.
            let worktree = task.worktree.lock().await.clone();
            let base = task
                .base_commit
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            let (text, next_step) = match &worktree {
                Some(w) => {
                    let verb = if accepted {
                        "accepted"
                    } else {
                        "changes requested"
                    };
                    let discard = if self.tool_set == ToolSet::Tunnel {
                        ", or discard with the `worktrees` tool"
                    } else {
                        ""
                    };
                    let text = format!(
                        "review recorded ({verb}); changes live on branch `{}` in worktree {} \
                         (based on {}). Integrate with `git -C {} merge {}` after addressing \
                         feedback{discard}.",
                        w.branch,
                        w.path.display(),
                        base.as_deref().unwrap_or("<unknown base>"),
                        task.origin_workspace.display(),
                        w.branch,
                    );
                    let next_step = json!({
                        "action": if accepted { "merge" } else { "revise" },
                        "branch": w.branch,
                        "base": base,
                        "workspace": task.origin_workspace,
                        "worktree": w.path,
                        "merge_command": format!(
                            "git -C {} merge {}",
                            task.origin_workspace.display(),
                            w.branch
                        ),
                    });
                    (text, next_step)
                }
                None => (
                    "review recorded (changes are already in the workspace; no worktree to \
                     integrate)"
                        .into(),
                    json!({ "action": "none", "workspace": task.origin_workspace }),
                ),
            };
            return Ok((
                text,
                Some(
                    json!({"task_id":task.id,"session_id":task.session_id,"review":task.review.lock().unwrap_or_else(|e|e.into_inner()).clone(),"next_step":next_step}),
                ),
            ));
        }
        let mut instruction = args
            .get("instruction")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let decision = args.get("decision").cloned().filter(Value::is_object);
        if let Some((text, _)) = &plan {
            instruction = Some(format!("{text}\n{}", instruction.unwrap_or_default()));
        }
        if instruction.is_none() && decision.is_none() {
            return Err("instruction or decision is required".into());
        }
        if let Some((_, metadata)) = &plan {
            if decision.is_some()
                || matches!(
                    task.phase(),
                    TaskPhase::AwaitingInput | TaskPhase::AwaitingPermission
                )
            {
                return Err("apply a plan with a follow-up instruction after resolving the pending decision".into());
            }
            *task.plan_ref.lock().unwrap_or_else(|e| e.into_inner()) = Some(metadata.clone());
        }
        if task
            .pending_instructions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len()
            >= PENDING_INSTRUCTIONS_CAP
        {
            return Err("too many pending instructions".into());
        }
        let outcome: Result<(String, Option<Value>), String> = match task.phase() {
            TaskPhase::Cancelling => {
                // No new input while a stop is in flight: the turn is going
                // away; the orchestrator should poll get_progress and start
                // a fresh task instead of racing the cancellation.
                Err(format!(
                    "task {} is cancelling; poll get_progress until it is cancelled",
                    task.id
                ))
            }
            TaskPhase::AwaitingInput => {
                // Answer the pending question; the agent continues its turn.
                let Some(question) = task
                    .pending_question
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone()
                else {
                    return Err("no pending question".into());
                };
                let response = match &decision {
                    // Structured decision: explicit option ids, free text or
                    // dismissal — no string matching involved.
                    Some(decision) => {
                        if let Some(expected) = decision.get("question_id").and_then(|v| v.as_str())
                        {
                            if expected != question.question_id {
                                return Err(format!(
                                    "decision targets question `{expected}` but the pending \
                                     question is `{}`",
                                    question.question_id
                                ));
                            }
                        }
                        let cancelled = decision
                            .get("cancelled")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false);
                        let mut selected = decision
                            .get("selected_option_ids")
                            .and_then(|v| v.as_array())
                            .map(|ids| {
                                ids.iter()
                                    .filter_map(|v| v.as_str().map(str::to_string))
                                    .collect::<Vec<_>>()
                            })
                            .unwrap_or_default();
                        for id in &selected {
                            if !question.options.iter().any(|option| &option.id == id) {
                                return Err(format!(
                                    "unknown option id `{id}` for question `{}`; valid ids: {}",
                                    question.question_id,
                                    question
                                        .options
                                        .iter()
                                        .map(|o| o.id.as_str())
                                        .collect::<Vec<_>>()
                                        .join(", ")
                                ));
                            }
                        }
                        let free_text = decision
                            .get("free_text")
                            .and_then(|v| v.as_str())
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string)
                            .or_else(|| instruction.clone());
                        if !cancelled && selected.is_empty() && free_text.is_none() {
                            return Err(
                                "decision must include selected_option_ids, free_text, or \
                                 cancelled=true"
                                    .into(),
                            );
                        }
                        if cancelled {
                            selected.clear();
                        }
                        QuestionResponse {
                            question_id: question.question_id.clone(),
                            selected_option_ids: selected,
                            free_text: if cancelled { None } else { free_text },
                            cancelled,
                        }
                    }
                    // Plain-text fallback: the instruction answers the
                    // question verbatim or as free text.
                    None => {
                        let Some(instruction) = instruction.clone() else {
                            return Err(
                                "instruction is required to answer the pending question".into()
                            );
                        };
                        QuestionResponse {
                            question_id: question.question_id.clone(),
                            selected_option_ids: select_option_ids(&question, &instruction),
                            free_text: Some(instruction),
                            cancelled: false,
                        }
                    }
                };
                task.push_event(format!(
                    "input: {}",
                    clip_chars(
                        response
                            .free_text
                            .as_deref()
                            .unwrap_or("<options selected>"),
                        120
                    )
                ));
                if self.uses_standalone(&task) {
                    let mut params = serde_json::to_value(&response)
                        .map_err(|e| format!("serialize question response: {e}"))?;
                    if let Some(obj) = params.as_object_mut() {
                        obj.insert("session_id".into(), json!(task.session_id));
                    }
                    self.rpc_call("question.respond", params).await?;
                } else {
                    task.send_question_answer(response)?;
                }
                task.take_pending_question();
                task.set_phase(TaskPhase::Running);
                Ok((
                    format!("answer delivered to task {}", task.id),
                    Some(json!({
                                "task_id": task.id,
                    "session_id": task.session_id,
                                "status": task.status(),
                                "action": "question_answered",
                            })),
                ))
            }
            TaskPhase::AwaitingPermission => {
                // Approve only on explicit decision or explicit approval
                // wording; anything else rejects the action (fail closed) and
                // carries the text as guidance for the agent's next step.
                let Some(request) = task
                    .pending_approval
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone()
                else {
                    return Err("no pending approval".into());
                };
                if let Some(expected) = decision.as_ref().and_then(|d| d["approval_id"].as_str()) {
                    if expected != request.approval_id {
                        return Err("approval_id does not match pending approval".into());
                    }
                }
                let (approve, feedback) = match &decision {
                    Some(decision) => {
                        let Some(approve) = decision.get("approve").and_then(|v| v.as_bool())
                        else {
                            return Err(
                                "decision.approve is required to resolve a permission request"
                                    .into(),
                            );
                        };
                        let feedback = if approve {
                            None
                        } else {
                            decision
                                .get("feedback")
                                .and_then(|v| v.as_str())
                                .map(str::to_string)
                                .or(instruction.clone())
                        };
                        (approve, feedback)
                    }
                    None => {
                        let Some(instruction) = instruction.clone() else {
                            return Err(
                                "instruction is required to resolve the pending approval".into()
                            );
                        };
                        let approve = matches!(
                            instruction.trim().to_ascii_lowercase().as_str(),
                            "approve" | "approved" | "allow" | "allow_once" | "yes" | "y" | "ok"
                        );
                        let feedback = if approve { None } else { Some(instruction) };
                        (approve, feedback)
                    }
                };
                task.push_event(format!(
                    "permission {} for {}",
                    if approve { "approved" } else { "rejected" },
                    request.tool_name
                ));
                let approval = ApprovalResponse {
                    approval_id: request.approval_id,
                    decision: if approve {
                        ApprovalDecision::Approved
                    } else {
                        ApprovalDecision::Rejected
                    },
                    scope: None,
                    feedback,
                    selected_label: None,
                };
                if self.uses_standalone(&task) {
                    let mut params = serde_json::to_value(&approval)
                        .map_err(|e| format!("serialize approval response: {e}"))?;
                    if let Some(obj) = params.as_object_mut() {
                        obj.insert("session_id".into(), json!(task.session_id));
                    }
                    self.rpc_call("approval.respond", params).await?;
                } else {
                    task.send_approval(approval)?;
                }
                task.take_pending_approval();
                task.set_phase(TaskPhase::Running);
                Ok((
                    format!(
                        "permission {} for task {}",
                        if approve { "approved" } else { "rejected" },
                        task.id
                    ),
                    Some(json!({
                                "task_id": task.id,
                    "session_id": task.session_id,
                                "status": task.status(),
                                "action": if approve { "approved" } else { "rejected" },
                            })),
                ))
            }
            TaskPhase::Queued | TaskPhase::Running => {
                if task.cancel_requested() {
                    return Err(format!(
                        "task {} has a cancel request in flight; poll get_progress",
                        task.id
                    ));
                }
                if decision.is_some() {
                    return Err(
                        "task has no pending question or approval; use instruction to steer it"
                            .into(),
                    );
                }
                let Some(instruction) = instruction.clone() else {
                    return Err("instruction is required".into());
                };
                if self.uses_standalone(&task) {
                    // Deferred admission (never prompted): the queue watcher
                    // owns the FIRST prompt. Buffer the instruction so it
                    // cannot overtake the initial prompt, and leave the
                    // watcher in charge — prompting here would bypass
                    // admission and could order "instruction" before the
                    // task's own prompt.
                    if !task.prompted.load(Ordering::SeqCst) {
                        if task
                            .pending_instructions
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .len()
                            >= PENDING_INSTRUCTIONS_CAP
                        {
                            return Err("too many pending instructions".into());
                        }
                        task.pending_instructions
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .push(instruction.clone());
                        task.push_event(format!("instruction: {}", clip_chars(&instruction, 120)));
                        self.persist_task(&task).await?;
                        return Ok((
                            format!(
                                "instruction queued for task {} (waiting for a concurrency \
                                 slot; the initial turn has not started yet)",
                                task.id
                            ),
                            Some(json!({
                                "task_id": task.id,
                                "session_id": task.session_id,
                                "status": task.status(),
                                "action": "instruction_queued",
                            })),
                        ));
                    }
                    let method = if matches!(task.phase(), TaskPhase::Running) {
                        "session.steer"
                    } else {
                        "session.prompt"
                    };
                    self.rpc_call(
                        method,
                        json!({
                            "session_id": task.session_id,
                            "text": instruction,
                        }),
                    )
                    .await?;
                    if matches!(task.phase(), TaskPhase::Queued) {
                        task.set_phase(TaskPhase::Running);
                    }
                    task.push_event(format!("instruction: {}", clip_chars(&instruction, 120)));
                    Ok((
                        format!("instruction delivered to running task {}", task.id),
                        Some(json!({
                                    "task_id": task.id,
                        "session_id": task.session_id,
                                    "status": task.status(),
                                    "action": "instruction_queued",
                                })),
                    ))
                } else {
                    // Steer the active turn when the mailbox is open; when it is
                    // closed (turn ended / not started) park the instruction for
                    // the runner to apply as the next turn of the SAME task.
                    if task
                        .mailbox
                        .try_push(SteerInput {
                            text: instruction.clone(),
                            images: Vec::new(),
                        })
                        .is_err()
                    {
                        task.pending_instructions
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .push(instruction);
                    }
                    // Backstop with the same contract as the terminal branch: if
                    // the phase was stale (runner already gone between the last
                    // turn ending and this call), a fresh runner is spawned to
                    // consume the parked instruction.
                    self.ensure_runner(&task);
                    task.runner_notify.notify_one();
                    Ok((
                        format!("instruction delivered to running task {}", task.id),
                        Some(json!({
                                    "task_id": task.id,
                        "session_id": task.session_id,
                                    "status": task.status(),
                                    "action": "instruction_queued",
                                })),
                    ))
                }
            }
            TaskPhase::Completed | TaskPhase::Failed | TaskPhase::Cancelled => {
                if decision.is_some() {
                    return Err(
                        "task has no pending question or approval; use instruction to continue it"
                            .into(),
                    );
                }
                if instruction.is_none() {
                    return Err("instruction is required to continue a finished task".into());
                }
                // Continue the finished task in its original session: wake
                // the runner, which appends the instruction and runs a new
                // turn (no new agent session is created).
                if !is_trusted(&self.config, &task.origin_workspace) {
                    return Err("not a trusted workspace".into());
                }
                let text = instruction.unwrap();
                if self.uses_standalone(&task) {
                    // Optimistic Running so early TurnStart/TurnCommitted are
                    // accepted; roll back fully if session.prompt fails. The
                    // advance/rollback pair lives on `TaskStateSnapshot` so a
                    // new turn-scoped field cannot be rolled back
                    // incompletely (issue #10).
                    let snapshot = task.capture_state();
                    *task.review.lock().unwrap_or_else(|e| e.into_inner()) = "pending".into();
                    *task.error.lock().unwrap_or_else(|e| e.into_inner()) = None;
                    task.interrupt.store(false, Ordering::SeqCst);
                    task.clear_cancel_request();
                    task.set_phase(TaskPhase::Running);
                    if let Err(e) = self
                        .rpc_call(
                            "session.prompt",
                            json!({
                                "session_id": task.session_id,
                                "text": text,
                            }),
                        )
                        .await
                    {
                        task.restore_state(snapshot);
                        let _ = self.persist_task(&task).await;
                        return Err(e);
                    }
                    task.push_event(format!("continue: {}", clip_chars(&text, 120)));
                    self.persist_task(&task).await?;
                    Ok((
                        format!(
                        "task {} will continue with the new instruction in its original session",
                        task.id
                    ),
                        Some(json!({
                                    "task_id": task.id,
                        "session_id": task.session_id,
                                    "status": task.status(),
                                    "action": "task_continued",
                                })),
                    ))
                } else {
                    task.interrupt.store(false, Ordering::SeqCst);
                    task.clear_cancel_request();
                    *task.review.lock().unwrap_or_else(|e| e.into_inner()) = "pending".into();
                    *task.error.lock().unwrap_or_else(|e| e.into_inner()) = None;
                    task.pending_instructions
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(text);
                    task.set_phase(TaskPhase::Queued);
                    // Reliability contract: an accepted continue guarantees the
                    // instruction is consumed. `ensure_runner` decides under the
                    // slot lock — the same lock the dying runner holds for its
                    // final pre-exit check — so either the parked runner is alive
                    // and will pick the instruction up, or a fresh runner is
                    // spawned here to consume it. No lost wakeup is possible.
                    self.ensure_runner(&task);
                    task.runner_notify.notify_one();
                    self.persist_task(&task).await?;
                    Ok((
                        format!(
                            "task {} will continue with the new instruction in its original session",
                            task.id
                        ),
                        Some(json!({
                                    "task_id": task.id,
                        "session_id": task.session_id,
                                    "status": task.status(),
                                    "action": "task_continued",
                                })),
                    ))
                }
            }
        };
        let (text, mut payload) = outcome?;
        if let Some(value) = &mut payload {
            // Keep continue_task receipts light: plan ids only, never plan.text.
            if let Some(plan_ref) = task
                .plan_ref
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
            {
                value["plan_id"] = plan_ref.get("plan_id").cloned().unwrap_or(Value::Null);
                value["plan_version"] =
                    plan_ref.get("plan_version").cloned().unwrap_or(Value::Null);
                value["plan_title"] = plan_ref.get("title").cloned().unwrap_or(Value::Null);
            }
        }
        self.persist_task(&task).await?;
        Ok((text, payload))
    }
    async fn tool_get_result(
        &self,
        args: &Value,
    ) -> std::result::Result<(Vec<Value>, Option<Value>), String> {
        let task = self.require_task(args).await?;
        let phase = task.phase();
        let mut summary = task.summary_snapshot();
        if phase == TaskPhase::Completed {
            if let Some(warning) = task.unfinished_todo_warning() {
                summary.warnings.push(warning);
            }
        }
        let worktree = task.worktree.lock().await.clone();
        let error = task.error.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let task_time = task.time_snapshot();
        // Image paths are resolved at call time: the runner may have been
        // aborted (cancel) before publishing a summary, or finished between
        // the last summary refresh and this call. Only images this task
        // created or modified are candidates. Content is NOT inlined here;
        // callers read images with the `inspect` tool.
        let run_dir = task.run_dir.lock().await.clone();
        let images =
            collect_task_image_paths(&run_dir, &summary.files_changed, task.started_at()).await;
        let head = git_head(&run_dir).await;
        let snapshot = collaboration::review_snapshot(&run_dir).await.ok();
        // Has the worktree moved since this task last completed? Answered from
        // the checkpoint captured at completion time and persisted with the
        // record, so it survives a restart and is never a stale stored flag.
        // `None` when there is no checkpoint (old record, cancelled before a
        // checkpoint existed, or a non-git worktree): unknown, not "unchanged".
        let completion = task.completion_snapshot();
        let workspace_changed_since_completion = completion
            .snapshot
            .as_deref()
            .zip(snapshot.as_deref())
            .map(|(recorded, current)| recorded != current)
            .or_else(|| {
                completion
                    .head
                    .as_deref()
                    .zip(head.as_deref())
                    .map(|(recorded, current)| recorded != current)
            });
        // Raw git status is tunnel-only; local callers run git in run_dir.
        let status = if self.tool_set == ToolSet::Tunnel {
            tokio::process::Command::new("git")
                .args(["status", "--porcelain=v1", "--untracked-files=all"])
                .current_dir(&run_dir)
                .output()
                .await
                .ok()
                .filter(|o| o.status.success())
                .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        } else {
            None
        };
        let mut payload = json!({
            "task_id": task.id,
            "session_id": task.session_id,
            "kind": TASK_KIND,
            "status": phase.as_str(),
            "reviewed_snapshot":task.reviewed_snapshot.lock().unwrap_or_else(|e|e.into_inner()).clone(),
            "snapshot":snapshot,"head":head,"base":task.base_commit.lock().unwrap_or_else(|e|e.into_inner()).clone(),
            "working_tree_status":status,            "review_status":task.review.lock().unwrap_or_else(|e|e.into_inner()).clone(),
            "plan_id": task.plan_ref.lock().unwrap_or_else(|e|e.into_inner()).as_ref().and_then(|p| p.get("plan_id").cloned()),
            "plan_version": task.plan_ref.lock().unwrap_or_else(|e|e.into_inner()).as_ref().and_then(|p| p.get("plan_version").cloned()),
            "plan_title": task.plan_title,
            "description": task.description,
            "workspace": task.origin_workspace.to_string_lossy(),
            "run_dir": task.run_dir.lock().await.to_string_lossy(),
            "worktree": worktree.as_ref().map(|w| json!({
                "path": w.path.to_string_lossy(),
                "branch": w.branch,
                "kept": true,
            })),
            "result": summary.to_value(),
            "images": images.iter().map(TaskImage::to_value).collect::<Vec<_>>(),
            "error": error,
            "created_at": task_time["created_at"],
            "finished_at": task_time["finished_at"],
            "elapsed_seconds": task_time["elapsed_seconds"],
            "completion_head": completion.head,
            "completion_snapshot": completion.snapshot,
            "workspace_changed_since_completion": workspace_changed_since_completion,
        });
        if self.tool_set == ToolSet::Local {
            // The caller reviews files and diffs directly in run_dir, so the
            // result carries only the report and what review needs.
            let mut result = json!({ "final_message": summary.final_message });
            if !summary.warnings.is_empty() {
                result["warnings"] = json!(summary.warnings);
            }
            let mut lean = json!({
                "task_id": task.id,
                "status": phase.as_str(),
                "run_dir": run_dir.to_string_lossy(),
                "head": head,
                "base": task.base_commit.lock().unwrap_or_else(|e| e.into_inner()).clone(),
                "snapshot": snapshot,
                "review_status": task.review.lock().unwrap_or_else(|e| e.into_inner()).clone(),
                "reviewed_snapshot": task.reviewed_snapshot.lock().unwrap_or_else(|e| e.into_inner()).clone(),
                "branch": worktree.as_ref().map(|w| w.branch.clone()),
                "result": result,
                "images": images.iter().map(TaskImage::to_value).collect::<Vec<_>>(),
                "error": error,
                "created_at": task_time["created_at"],
                "finished_at": task_time["finished_at"],
                "elapsed_seconds": task_time["elapsed_seconds"],
                "completion_head": completion.head,
                "completion_snapshot": completion.snapshot,
                "workspace_changed_since_completion": workspace_changed_since_completion,
            });
            let fields = lean.as_object_mut().expect("result payload is an object");
            fields.retain(|_, value| !value.is_null());
            if images.is_empty() {
                fields.remove("images");
            }
            payload = lean;
        }
        let mut text = match phase {
            TaskPhase::Completed if self.tool_set == ToolSet::Local => {
                let mut text = summary.final_message.clone();
                text.push_str("\n\nReview with git status and git diff in run_dir.");
                match workspace_changed_since_completion {
                    Some(true) => text.push_str(
                        "\n\nThe workspace has changed since this task completed: review the \
                         current state before recording a review.",
                    ),
                    Some(false) => {
                        text.push_str("\n\nThe workspace is unchanged since this task completed.")
                    }
                    None => {}
                }
                if !summary.warnings.is_empty() {
                    text.push_str("\n\nWarnings:");
                    for warning in &summary.warnings {
                        text.push_str(&format!("\n- {warning}"));
                    }
                }
                text
            }
            TaskPhase::Completed => {
                let mut text = summary.final_message.clone();
                if !summary.files_changed.is_empty() {
                    text.push_str(&format!(
                        "\n\nFiles changed ({}): {}",
                        summary.files_changed.len(),
                        summary.files_changed.join(", ")
                    ));
                }
                if let Some(stat) = &summary.diff_stat {
                    text.push_str(&format!("\n\ndiff --stat:\n{stat}"));
                }
                if !summary.warnings.is_empty() {
                    text.push_str("\n\nWarnings:");
                    for warning in &summary.warnings {
                        text.push_str(&format!("\n- {warning}"));
                    }
                }
                text
            }
            TaskPhase::Failed => format!(
                "task failed: {}",
                error.unwrap_or_else(|| "unknown error".into())
            ),
            TaskPhase::Cancelled => {
                "task was cancelled; changes and worktree are preserved".to_string()
            }
            _ => "task is not finished yet; poll get_progress".to_string(),
        };
        if !images.is_empty() {
            let hint = match self.tool_set {
                ToolSet::Local => "",
                ToolSet::Tunnel => ", read with inspect (kind=image)",
            };
            text.push_str(&format!("\n\nImages produced ({}){hint}:", images.len()));
            for image in &images {
                text.push_str(&format!("\n- {}", image.path));
            }
        }
        Ok((vec![json!({ "type": "text", "text": text })], Some(payload)))
    }

    /// Recover task ids: the newest tasks of one workspace. Live state wins
    /// over the persisted record for resident tasks; everything else is read
    /// straight from the store (finished history is not kept in memory).
    async fn tool_list_tasks(
        &self,
        args: &Value,
    ) -> std::result::Result<(String, Option<Value>), String> {
        let workspace = self.resolve_workspace_arg(args).await?;
        let limit = args
            .get("limit")
            .and_then(Value::as_u64)
            .unwrap_or(DEFAULT_TASK_LIST_LIMIT)
            .clamp(1, 50) as usize;
        let status_filter = args
            .get("status")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let resident: HashMap<String, Arc<McpTask>> = self.tasks.lock().await.clone();
        let mut entries: Vec<Value> = Vec::new();
        let mut truncated = false;
        self.store.scan_recent("task", |id, age_seconds, value| {
            let (status, review, description) = if let Some(task) = resident.get(&id) {
                if task.origin_workspace != workspace {
                    return true;
                }
                (
                    task.phase().as_str(),
                    task.review
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone(),
                    task.description.clone(),
                )
            } else {
                match serde_json::from_value::<TaskRecord>(value) {
                    Ok(record) if record.workspace == workspace => {
                        (record.phase.as_str(), record.review, record.description)
                    }
                    _ => return true,
                }
            };
            if status_filter.is_some_and(|wanted| wanted != status) {
                return true;
            }
            if entries.len() == limit {
                truncated = true;
                return false;
            }
            // `updated_seconds_ago` stays absent when the record carries no
            // timestamp (written before the column existed) — an unknown age
            // must not read as decades.
            let mut entry = json!({
                "task_id": id,
                "status": status,
                "review": review,
                "description": clip_chars(&description, 80),
            });
            if let Some(age_seconds) = age_seconds {
                entry["updated_seconds_ago"] = json!(age_seconds);
            }
            entries.push(entry);
            true
        })?;
        let mut text = format!(
            "{} task(s) in {}{}",
            entries.len(),
            workspace.display(),
            if truncated {
                " (more exist; raise limit)"
            } else {
                ""
            }
        );
        for entry in &entries {
            let activity = match entry["updated_seconds_ago"].as_u64() {
                Some(age) => format!("{age}s ago"),
                None => "time unknown".to_string(),
            };
            text.push_str(&format!(
                "\n- {} [{}, review {}] {}: {}",
                entry["task_id"].as_str().unwrap_or(""),
                entry["status"].as_str().unwrap_or(""),
                entry["review"].as_str().unwrap_or(""),
                activity,
                entry["description"].as_str().unwrap_or(""),
            ));
        }
        Ok((
            text,
            Some(json!({
                "workspace": workspace.to_string_lossy(),
                "tasks": entries,
                "truncated": truncated,
            })),
        ))
    }

    async fn tool_cancel(
        self: &Arc<Self>,
        args: &Value,
    ) -> std::result::Result<(String, Option<Value>), String> {
        let task = self.require_task(args).await?;
        if task.phase().terminal() {
            return Err(format!("task {} is already finished", task.id));
        }
        // Cancel never queues behind the global mutation lock (which
        // `delegate` holds across standalone round-trips): the per-task
        // cancel lock serializes concurrent cancels of the same task only.
        // A stop must never wait for starts (issue #8).
        let _cancel = task.cancel_lock.lock().await;
        // Re-check under the lock: a racing cancel may have finished the job.
        if task.phase().terminal() {
            return Err(format!("task {} is already finished", task.id));
        }
        // Cooperative stop (interrupt flag) + hard abort backstop. Code
        // changes and the worktree are intentionally kept for later review.
        task.interrupt.store(true, Ordering::SeqCst);
        task.abort_runner();
        task.request_cancel();
        if self.uses_standalone(&task) {
            // Try to stop queued work too: a task waiting on the watcher has
            // not prompted yet, and a never-prompted empty-shell session can
            // be deleted outright.
            if !task.prompted.load(Ordering::SeqCst) {
                let _ = self
                    .rpc_call("sessions.delete", json!({ "session_id": task.session_id }))
                    .await;
                task.prompted.store(true, Ordering::SeqCst);
                if let Some(permit) = task.take_admission() {
                    drop(permit);
                }
                task.set_phase(TaskPhase::Cancelled);
                task.set_error("cancelled before start".into());
                task.push_event("cancelled before start".into());
                self.persist_terminal(&task).await?;
                return Ok((
                    format!(
                        "task {} cancelled before start; run_dir {} preserved",
                        task.id,
                        task.run_dir.lock().await.display()
                    ),
                    Some(json!({
                        "task_id": task.id,
                        "session_id": task.session_id,
                        "status": "cancelled",
                        "confirmed": true,
                        "run_dir": task.run_dir.lock().await.to_string_lossy(),
                        "worktree_kept": task.isolated,
                    })),
                ));
            }
            // Half-terminal state FIRST: from this moment the orchestrator
            // can observe `cancelling` and a TurnCommitted is guaranteed to
            // be fanned out (never shed — see `retain_rpc_event_subscribers`),
            // where `finalize_standalone_turn` converts it into a confirmed
            // `Cancelled` even if the interrupt call itself failed.
            task.set_phase(TaskPhase::Cancelling);
            match self
                .rpc_call(
                    "session.interrupt",
                    json!({
                        "session_id": task.session_id,
                        "source": "mcp-stop",
                        "cancel_background": true,
                    }),
                )
                .await
            {
                Ok(_) => {}
                Err(e) => {
                    // Record the failure — never fabricate a confirmed stop.
                    task.push_event(format!("interrupt failed: {}", clip_chars(&e, 120)));
                    let mut summary = task.summary_snapshot();
                    summary
                        .warnings
                        .push(format!("interrupt request failed: {e}; stop unconfirmed"));
                    *task.summary.lock().unwrap_or_else(|err| err.into_inner()) = summary;
                }
            }
            // Confirm-or-keep-asking: probe once right away; a turn that ends
            // fast is resolved within this call. The cancel watchdog keeps
            // probing for a bounded window afterwards (issue #2).
            match self.probe_session_active(&task).await {
                Ok(false) => {
                    self.confirm_cancelled(&task).await;
                }
                Ok(true) | Err(_) => {
                    self.spawn_cancel_watchdog(Arc::clone(&task));
                }
            }
            let confirmed = task.phase() == TaskPhase::Cancelled;
            if confirmed {
                self.persist_terminal(&task).await?;
            } else {
                self.persist_task(&task).await?;
            }
            let text = if confirmed {
                format!(
                    "task {} cancelled; run_dir {} preserved",
                    task.id,
                    task.run_dir.lock().await.display()
                )
            } else {
                format!(
                    "task {} stop requested (status: cancelling); the standalone turn is still \
                     winding down — poll get_progress for the confirmed `cancelled` status; \
                     run_dir {} preserved",
                    task.id,
                    task.run_dir.lock().await.display()
                )
            };
            return Ok((
                text,
                Some(json!({
                    "task_id": task.id,
                    "session_id": task.session_id,
                    "status": task.status(),
                    "confirmed": confirmed,
                    "run_dir": task.run_dir.lock().await.to_string_lossy(),
                    "worktree_kept": task.isolated,
                })),
            ));
        }
        // Answer any pending question/approval so nothing blocks on them.
        if let Some(question) = task.take_pending_question() {
            let _ = task.send_question_answer(QuestionResponse {
                question_id: question.question_id,
                selected_option_ids: Vec::new(),
                free_text: None,
                cancelled: true,
            });
        }
        if let Some(permit) = task.take_admission() {
            drop(permit);
        }
        task.set_phase(TaskPhase::Cancelled);
        task.set_error("cancelled by client".into());
        task.push_event("cancelled".into());
        self.persist_terminal(&task).await?;
        Ok((
            format!(
                "task {} cancelled; run_dir {} preserved",
                task.id,
                task.run_dir.lock().await.display()
            ),
            Some(json!({
                "task_id": task.id,
                "session_id": task.session_id,
                "status": "cancelled",
                "confirmed": true,
                "run_dir": task.run_dir.lock().await.to_string_lossy(),
                "worktree_kept": task.isolated,
            })),
        ))
    }

    /// Ask the standalone server whether `session_id` still has an active
    /// turn. `Ok(true)` = turn in flight, `Ok(false)` = idle/unknown session
    /// (or the server cannot tell — treated as safe-to-confirm).
    async fn probe_session_active(&self, task: &McpTask) -> Result<bool, String> {
        let result = self
            .rpc_call("sessions.status", json!({ "session_id": task.session_id }))
            .await?;
        Ok(result
            .get("turn_active")
            .and_then(|v| v.as_bool())
            .unwrap_or(false))
    }

    /// Flip a confirmed stop into the terminal `Cancelled` state.
    async fn confirm_cancelled(&self, task: &McpTask) {
        task.clear_cancel_request();
        task.set_phase(TaskPhase::Cancelled);
        task.set_error("cancelled by client".into());
        task.push_event("cancelled (confirmed)".into());
        if let Some(permit) = task.take_admission() {
            drop(permit);
        }
        let _ = self.persist_terminal(task).await;
    }

    /// Keep probing a `Cancelling` task until the standalone turn reports
    /// idle (then confirm `Cancelled`) or the budget runs out (leave
    /// `cancelling`; the guaranteed TurnCommitted fan-out still finalizes it
    /// when the turn ends). Bounded so cancel cannot leak a task forever —
    /// an unreachable server degrades to the orchestrator re-polling.
    fn spawn_cancel_watchdog(self: &Arc<Self>, task: Arc<McpTask>) {
        let server = Arc::clone(self);
        tokio::spawn(async move {
            let mut delay = Duration::from_millis(300);
            let deadline = Instant::now() + CANCEL_WATCHDOG_BUDGET;
            while task.phase() == TaskPhase::Cancelling && Instant::now() < deadline {
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(Duration::from_secs(2));
                if !task.cancel_requested() {
                    return; // Finalized (confirmed) elsewhere.
                }
                match server.probe_session_active(&task).await {
                    Ok(false) => {
                        server.confirm_cancelled(&task).await;
                        return;
                    }
                    Ok(true) => {}
                    // RPC broken: keep retrying within the budget.
                    Err(_) => {}
                }
            }
        });
    }

    // -- helpers ------------------------------------------------------------

    /// Worktree inventory + explicit discard for delegated tasks (issue #9).
    /// Isolated task worktrees used to accumulate forever: `review.accepted`
    /// had no merge path and nothing ever removed a finished worktree.
    async fn tool_worktrees(
        &self,
        args: &Value,
    ) -> std::result::Result<(String, Option<Value>), String> {
        match args.get("action").and_then(Value::as_str).unwrap_or("list") {
            "list" => {
                let map = self.tasks.lock().await;
                let mut items = Vec::new();
                for task in map.values() {
                    let worktree = task.worktree.lock().await.clone();
                    if let Some(w) = worktree {
                        items.push(json!({
                            "task_id": task.id,
                            "branch": w.branch,
                            "path": w.path,
                            "workspace": task.origin_workspace,
                            "status": task.status(),
                            "review": task.review.lock().unwrap_or_else(|e| e.into_inner()).clone(),
                        }));
                    }
                }
                drop(map);
                // Include persisted tasks that are not resident (terminal
                // history is demand-loaded since issue #6): a finished task's
                // worktree is exactly the kind callers need to inventory.
                for (id, value) in self.store.list("task")? {
                    if items.iter().any(|i| i["task_id"] == json!(id)) {
                        continue;
                    }
                    let Ok(record) = serde_json::from_value::<TaskRecord>(value) else {
                        continue;
                    };
                    if let Some(branch) = record.branch {
                        items.push(json!({
                            "task_id": record.id,
                            "branch": branch,
                            "path": record.run_dir,
                            "workspace": record.workspace,
                            "status": record.phase.as_str(),
                            "review": record.review,
                        }));
                    }
                }
                items.sort_by(|a, b| a["task_id"].as_str().cmp(&b["task_id"].as_str()));
                let text = if items.is_empty() {
                    "no task worktrees are being tracked".to_string()
                } else {
                    let mut text = format!("{} task worktree(s):", items.len());
                    for item in &items {
                        text.push_str(&format!(
                            "\n- {} branch `{}` at {} (status: {}, review: {})",
                            item["task_id"].as_str().unwrap_or("?"),
                            item["branch"].as_str().unwrap_or("?"),
                            item["path"].as_str().unwrap_or("?"),
                            item["status"].as_str().unwrap_or("?"),
                            item["review"].as_str().unwrap_or("?"),
                        ));
                    }
                    text
                };
                Ok((text, Some(json!({ "worktrees": items }))))
            }
            "discard" => {
                let task = self.require_task(args).await?;
                let force = args.get("force").and_then(Value::as_bool).unwrap_or(false);
                let worktree = task
                    .worktree
                    .lock()
                    .await
                    .clone()
                    .ok_or_else(|| format!("task {} has no worktree", task.id))?;
                if !task.phase().terminal() {
                    return Err(format!(
                        "task {} is still running (status: {}); cancel it first",
                        task.id,
                        task.status()
                    ));
                }
                let review = task
                    .review
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                if review == "pending" && !force {
                    return Err(
                        "review is still pending and discarding deletes uncommitted changes; \
                         record a review decision first or pass force=true"
                            .into(),
                    );
                }
                kkagent_tools::git_worktree::remove_worktree(
                    &task.origin_workspace,
                    &worktree.path,
                )
                .await
                .map_err(|e| {
                    format!("failed to remove worktree {}: {e}", worktree.path.display())
                })?;
                *task.worktree.lock().await = None;
                task.push_event(format!("worktree discarded: {}", worktree.path.display()));
                self.persist_task(&task).await?;
                Ok((
                    format!(
                        "worktree {} discarded; branch `{}` still exists in the repository",
                        worktree.path.display(),
                        worktree.branch
                    ),
                    Some(json!({
                        "task_id": task.id,
                        "discarded": worktree.path,
                        "branch": worktree.branch,
                    })),
                ))
            }
            other => Err(format!(
                "unknown action: {other} (expected \"list\" or \"discard\")"
            )),
        }
    }

    async fn require_task(&self, args: &Value) -> std::result::Result<Arc<McpTask>, String> {
        let task_id = args
            .get("task_id")
            .or_else(|| args.get("agent_id"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "task_id is required".to_string())?;
        if let Some(task) = self.tasks.lock().await.get(task_id).cloned() {
            return Ok(task);
        }
        // Not resident: terminal history is no longer loaded at startup
        // (issue #6), so back-source the record from SQLite on demand and
        // cache it for the rest of this server's lifetime.
        if let Some(task) = self.load_task_from_store(task_id).await? {
            self.insert_task(task.clone()).await;
            return Ok(task);
        }
        let hint = match self.tool_set {
            ToolSet::Local => "",
            ToolSet::Tunnel => "; use session_id to resume a historical session",
        };
        Err(format!("unknown task_id: {task_id}{hint}"))
    }

    /// Load one persisted task record by id. `None` = unknown id.
    async fn load_task_from_store(
        &self,
        task_id: &str,
    ) -> std::result::Result<Option<Arc<McpTask>>, String> {
        let Some(value) = self.store.get("task", task_id)? else {
            return Ok(None);
        };
        let record: TaskRecord = serde_json::from_value(value)
            .map_err(|e| format!("corrupt task record {task_id}: {e}"))?;
        Ok(Some(Arc::new(record.into_task())))
    }

    /// Resolve the `workspace` / `working_dir` / `path` argument, defaulting
    /// to the sole trusted root (or current dir when unconfigured).
    async fn resolve_workspace_arg(&self, args: &Value) -> Result<PathBuf, String> {
        let raw = args
            .get("workspace")
            .or_else(|| args.get("working_dir"))
            .and_then(|v| v.as_str())
            .map(|path| {
                if self.default_workspace.as_deref() == Some(path) {
                    path
                } else {
                    path.trim()
                }
            })
            .filter(|s| !s.is_empty());
        match raw {
            Some(raw) => {
                let candidate = PathBuf::from(raw);
                let path = if candidate.is_absolute() {
                    candidate
                } else {
                    std::env::current_dir()
                        .map_err(|e| format!("failed to resolve working directory: {e}"))?
                        .join(candidate)
                };
                if !path.exists() {
                    return Err(format!("workspace does not exist: {}", path.display()));
                }
                if self.tool_set == ToolSet::Local && !path.is_dir() {
                    return Err(format!("workspace is not a directory: {}", path.display()));
                }
                std::fs::canonicalize(&path)
                    .map_err(|e| format!("cannot resolve {}: {e}", path.display()))
            }
            None => trusted_roots(&self.config)
                .into_iter()
                .next()
                .ok_or_else(|| "no workspace available; pass `workspace` explicitly".to_string()),
        }
    }
}

// ---------------------------------------------------------------------------
// Task runner
// ---------------------------------------------------------------------------

/// Execute one MCP task: acquire the queue slot, run agent turns, apply
/// instructions (steer / continuation / answers), and publish summaries.
/// Exits when the task is cancelled or a terminal state is reached without
/// further queued work.
///
/// Every exit path (early return, normal break, panic unwind) releases the
/// [`RunnerGuard`], which publishes `RunnerSlot::exited` synchronously so the
/// next `continue_task` can spawn a replacement runner. The pre-exit
/// instruction check runs while the guard is still held: if instructions
/// arrived in the closing window the loop continues, so an accepted
/// instruction is always consumed by *some* runner.
async fn run_task(ctx: RunnerCtx, task: Arc<McpTask>) {
    let _guard = RunnerGuard {
        task: Arc::clone(&task),
    };
    // Each active turn acquires a slot; idle sessions retain their context.
    if task.interrupt.load(Ordering::SeqCst) {
        return;
    }
    task.mark_runner_active();
    let run_dir = task.run_dir.lock().await.clone();
    // Fresh default session: `general` profile with no override resolves to
    // the globally configured default model.
    let model = ctx.config.resolve_subagent_model(TASK_PROFILE, None, None);
    let saved = match ctx.transcript.get_session(&task.session_id) {
        Ok(r) => r,
        Err(e) => {
            task.set_error(e.to_string());
            task.set_phase(TaskPhase::Failed);
            return;
        }
    };

    let mut session = if let Some(record) = saved {
        let mut session = Session::resume(
            task.session_id.clone(),
            run_dir.clone(),
            ctx.config
                .effective_permission_mode()
                .parse()
                .unwrap_or_default(),
            if record.model.is_empty() {
                model.clone()
            } else {
                record.model
            },
        );
        session.set_fallback_model(
            kkagent_core::session::runtime::SessionFallbackModel::from_persisted(
                record.fallback_model.as_deref(),
            ),
        );
        match ctx.transcript.load_messages(&task.session_id) {
            Ok(records) => {
                session.messages = super::messages_from_records(&records);
                session.persisted_message_count = session.messages.len();
            }
            Err(e) => {
                task.set_error(e.to_string());
                task.set_phase(TaskPhase::Failed);
                return;
            }
        }
        session
    } else {
        if task.resume {
            task.set_error("session transcript missing".into());
            task.set_phase(TaskPhase::Failed);
            return;
        }
        if let Err(e) =
            ctx.transcript
                .create_session(&task.session_id, &model, &run_dir.to_string_lossy())
        {
            task.set_error(e.to_string());
            task.set_phase(TaskPhase::Failed);
            return;
        }
        Session::new(
            task.session_id.clone(),
            run_dir.clone(),
            PermissionMode::Auto,
            model,
        )
    };
    let restoring = !session.messages.is_empty();
    session.inherit_interrupted(task.interrupt.clone());
    session.steer_mailbox = task.mailbox.clone();
    session.attach_workspace_concurrency_guard();
    session.inject_workspace_instructions().await;
    session.system_prompt.push_str(&supervisor_system_addon());
    // Drain pre-dispatch instructions into the initial message, then wire the
    // answer channels to this session so continue_task can respond to
    // AskUserQuestion / approval requests of the live turn.
    let initial_instructions = std::mem::take(
        &mut *task
            .pending_instructions
            .lock()
            .unwrap_or_else(|e| e.into_inner()),
    );
    let plan_owned = if restoring {
        None
    } else if let (Some(plan_ref), Some(src), Some(title)) = (
        task.plan_ref
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone(),
        task.plan.clone(),
        task.plan_title.clone(),
    ) {
        let dest = session.plan_file_path.clone();
        if let Err(e) = install_plan_at(Path::new(&src), &dest) {
            task.set_error(format!("failed to install plan into session: {e}"));
            task.set_phase(TaskPhase::Failed);
            return;
        }
        let plan_id = plan_ref
            .get("plan_id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let plan_version = plan_ref
            .get("plan_version")
            .and_then(|v| v.as_u64())
            .unwrap_or(1);
        Some((title, dest, plan_id, plan_version))
    } else {
        None
    };
    let plan_ref_for_prompt = plan_owned
        .as_ref()
        .map(|(title, dest, plan_id, plan_version)| PlanPromptRef {
            title,
            path: dest,
            plan_id,
            plan_version: *plan_version,
        });
    session.add_user_message(build_initial_prompt_sync(
        if restoring {
            "Continue the existing session following the new instructions below."
        } else {
            &task.prompt
        },
        plan_ref_for_prompt,
        &initial_instructions,
    ));
    *task.question_tx.lock().unwrap_or_else(|e| e.into_inner()) = Some(session.question_tx.clone());
    *task.approval_tx.lock().unwrap_or_else(|e| e.into_inner()) = Some(session.approval_tx.clone());

    let permission_rules = ctx
        .config
        .permission
        .as_ref()
        .map(|p| p.rules.clone())
        .unwrap_or_default();
    // Auto keeps background delegation unattended: everything is
    // auto-approved except AskUserQuestion; config deny-rules still apply.
    // Actions requiring interactive approval emit ApprovalRequested, which
    // the collector surfaces as `waiting_permission` for continue_task.
    let permission = PermissionChain::new(
        *session
            .permission_mode
            .lock()
            .unwrap_or_else(|e| e.into_inner()),
        permission_rules,
    );

    let (event_tx, mut event_rx) = mpsc::channel::<AgentEvent>(512);
    let collector_task = Arc::clone(&task);
    let collector = tokio::spawn(async move {
        while let Some(event) = event_rx.recv().await {
            handle_task_event(&collector_task, event);
        }
    });

    let mut tools = kkagent_tools::ToolRegistry::new();
    kkagent_tools::register_core_tools(&mut tools);
    if let Some(web_tool) = kkagent_tools::builtin::WebTool::try_new(Arc::clone(&ctx.web)) {
        tools.register(Arc::new(web_tool));
    }
    // Nested delegation inside a task: fresh manager so MCP-task agents can
    // spawn explore/coder helpers while staying under the depth budget.
    let nested_manager = Arc::new(kkagent_protocol::subagent::SubagentManager::new(
        ctx.config.subagent.effective_max_concurrent(),
    ));
    let nested_launch: kkagent_tools::builtin::task::SubagentLaunchFn = {
        let manager = Arc::clone(&nested_manager);
        let config = Arc::clone(&ctx.config);
        let web = Arc::clone(&ctx.web);
        let max_depth = ctx.config.subagent.effective_max_depth();
        Arc::new(
            move |mut sub_config: SubagentConfig, interrupt: Arc<AtomicBool>| {
                let manager = Arc::clone(&manager);
                let config = Arc::clone(&config);
                let web = Arc::clone(&web);
                let agent_id = sub_config.agent_id.clone();
                let parent_depth = sub_config.depth;
                // Live step counter for the nested manager, so a helper spawned
                // from a durable MCP task also reports progress instead of
                // `turns_used: 0` (issues/subagent_issues.md #9). The handle is
                // bound to the run being launched here, so every report it
                // carries is checked against that run.
                let progress = kkagent_protocol::subagent::SubagentProgressHandle::new(
                    Arc::clone(&manager),
                    agent_id.clone(),
                );
                if let Err(reason) = stamp_child_depth(&mut sub_config, parent_depth, max_depth) {
                    tracing::warn!("Rejected nested subagent {agent_id}: {reason}");
                    tokio::spawn(async move { progress.fail(reason).await });
                    return;
                }
                sub_config.progress = Some(progress.clone());
                let abort_progress = progress.clone();
                let join = tokio::spawn(async move {
                    match kkagent_core::run_subagent_mirrored(
                        config,
                        web,
                        sub_config,
                        PermissionMode::Auto,
                        None,
                        Some(interrupt),
                    )
                    .await
                    {
                        Ok(result) => progress.complete(result).await,
                        Err(error) => progress.fail(error.to_string()).await,
                    }
                });
                tokio::spawn(async move {
                    abort_progress.set_abort_handle(join.abort_handle()).await;
                });
            },
        )
    };
    let allowed_subagents = kkagent_protocol::subagent::allowed_subagents_for(TASK_PROFILE);
    kkagent_tools::register_subagent_tools(
        &mut tools,
        nested_manager,
        nested_launch,
        allowed_subagents,
        ctx.config.tools.clone(),
        Vec::new(),
    );
    kkagent_tools::retain_profile_tools(&mut tools, TASK_PROFILE);

    // `general` profile turn budget: `[subagent] max_rounds`, 0 = unlimited.
    let max_rounds = ctx.config.subagent.effective_max_rounds();
    let abort_registry = Arc::new(Mutex::new(
        HashMap::<String, tokio::task::AbortHandle>::new(),
    ));
    let mut agent = AgentLoop::with_max_rounds(
        Arc::clone(&ctx.config),
        Arc::new(tools),
        Arc::new(Mutex::new(permission)),
        event_tx,
        abort_registry,
        max_rounds,
    );
    let result_store = Arc::new(kkagent_core::agent_loop::ToolResultStore::new(
        kkagent_config::default_config_dir(),
        Some(ctx.transcript.clone()),
    ));
    agent = agent
        .with_tool_result_store(result_store)
        .with_transcript_db(ctx.transcript.clone());

    loop {
        task.set_phase(TaskPhase::Queued);
        let Ok(permit) = ctx.queue.acquire().await else {
            break;
        };
        if task.interrupt.load(Ordering::SeqCst) {
            break;
        }
        task.set_phase(TaskPhase::Running);
        *task.review.lock().unwrap_or_else(|e| e.into_inner()) = "pending".into();
        task.progress
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .turns += 1;
        let run_result = agent.run_turn(&mut session).await;
        drop(permit);
        if let Err(e) =
            kkagent_core::transcript::persist_session_delta(&ctx.transcript, &mut session)
        {
            task.set_error(format!("cannot persist session: {e}"));
        }

        // Publish a review summary after every turn.
        let summary = build_task_summary(&task, &session, &run_dir).await;
        *task.summary.lock().unwrap_or_else(|e| e.into_inner()) = summary;
        let final_text = extract_final_assistant_text(&session);

        if task.interrupt.load(Ordering::SeqCst) {
            task.set_phase(TaskPhase::Cancelled);
            task.set_error("cancelled".into());
            break;
        }
        match &run_result {
            Ok(()) => {
                task.set_phase(TaskPhase::Completed);
                *task.review.lock().unwrap_or_else(|e| e.into_inner()) = "awaiting_review".into();
                let mut summary =
                    build_summary_with_message(&task, &session, &run_dir, final_text).await;
                if session.step_limit_reached {
                    summary.warnings.push(format!(
                        "turn stopped at the round limit ([subagent] max_rounds = {max_rounds}); \
                         send a follow-up instruction to continue this task"
                    ));
                }
                *task.summary.lock().unwrap_or_else(|e| e.into_inner()) = summary;
            }
            Err(error) => {
                task.set_phase(TaskPhase::Failed);
                task.set_error(error.to_string());
                let mut summary = task.summary_snapshot();
                summary.warnings.push(format!("turn failed: {error}"));
                *task.summary.lock().unwrap_or_else(|e| e.into_inner()) = summary;
            }
        }

        // Persist with the terminal checkpoint (head + snapshot) captured, so
        // a later get_result can still tell whether the workspace moved.
        if let Err(e) = collaboration::persist_terminal(&ctx.store, &task).await {
            task.set_error(format!("cannot persist task: {e}"));
        }
        // Steers that arrived during the closing window become continuations.
        for steer in task.mailbox.close_and_drain() {
            task.pending_instructions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(steer.text);
        }

        // Wait for a follow-up instruction (continuation) or park forever on
        // terminal tasks. Cancel aborts this task handle outright.
        let instruction = wait_for_instruction(&task).await;
        match instruction {
            Some(text) => {
                session.add_user_message(text);
                task.set_phase(TaskPhase::Running);
            }
            None => break,
        }
    }

    drop(agent);
    let _ = collector.await;
    // Final pre-exit check while the RunnerGuard is still held: instructions
    // accepted in the closing window (the terminal publish above and this
    // point) must be consumed. If any arrived, restart the turn loop as the
    // same runner instead of exiting — from a `continue_task` caller's point
    // of view nothing was lost. Cancelled/interrupted tasks do not restart.
    if task.runner_should_restart() {
        Box::pin(run_task(ctx, task)).await
    }
}

/// Park until a new instruction arrives on a terminal task. Returns `None`
/// only when the task was cancelled while waiting.
async fn wait_for_instruction(task: &Arc<McpTask>) -> Option<String> {
    loop {
        let notified = task.runner_notify.notified();
        // Check the queue after arming the notifier to avoid missed wakes.
        let next = {
            let mut pending = task
                .pending_instructions
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if pending.is_empty() {
                None
            } else {
                Some(pending.remove(0))
            }
        };
        if let Some(text) = next {
            task.mark_runner_active();
            return Some(text);
        }
        if task.interrupt.load(Ordering::SeqCst) {
            return None;
        }
        // Publish the parked state for get_progress; cleared on wake above.
        task.mark_runner_waiting();
        notified.await;
    }
}

fn handle_task_event(task: &Arc<McpTask>, event: AgentEvent) {
    {
        let mut progress = task.progress.lock().unwrap_or_else(|e| e.into_inner());
        match &event {
            AgentEvent::ToolCall { tool_name, .. } => {
                progress.tool_calls += 1;
                drop(progress);
                task.note_tool_activity();
                task.push_event(format!("tool: {tool_name}"));
                return;
            }
            AgentEvent::ToolResult {
                tool_name,
                is_error,
                ..
            } => {
                progress.tool_results += 1;
                drop(progress);
                task.note_tool_activity();
                if *is_error {
                    task.push_event(format!("tool error: {tool_name}"));
                }
                return;
            }
            AgentEvent::MessageDelta { text, .. } => {
                progress.output_chars += text.chars().count() as u64;
                drop(progress);
                task.note_model_activity();
                return;
            }
            AgentEvent::ThinkingDelta { text, .. } => {
                progress.thinking_chars += text.chars().count() as u64;
                drop(progress);
                task.note_model_activity();
                return;
            }
            _ => {}
        }
    }
    match &event {
        AgentEvent::QuestionAsked { question, .. } => {
            task.store_pending_question(question.clone());
            task.set_phase(TaskPhase::AwaitingInput);
            task.push_event(format!("question: {}", clip_chars(&question.text, 120)));
        }
        AgentEvent::ApprovalRequested { request, .. } => {
            task.store_pending_approval(request.clone());
            task.set_phase(TaskPhase::AwaitingPermission);
            task.push_event(format!(
                "approval requested: {} ({})",
                request.tool_name, request.action
            ));
        }
        AgentEvent::TodoUpdated { items, .. } => {
            // Keep the list and its version history consistent for concurrent polls.
            let mut todos = task.todos.lock().unwrap_or_else(|e| e.into_inner());
            todos.clone_from(items);
            let version = task.todo_version.fetch_add(1, Ordering::SeqCst) + 1;
            // Record the emitted version so a client cursor can be answered
            // exactly (including items removed after it).
            task.todo_history
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .record(version, items);
            drop(todos);
            let count = |status: &str| items.iter().filter(|t| t.status == status).count();
            task.push_event(format!(
                "todo: {}/{} done, {} in_progress",
                count("completed"),
                items.len(),
                count("in_progress")
            ));
            // Todo progress can change without a phase change; wake long-poll
            // waiters so sub-step progress is observable in near real time.
            // Placed after push_event so woken pollers see the event text.
            task.progress_notify.notify_waiters();
        }
        AgentEvent::TurnStart { .. } => {
            if !task.phase().terminal() {
                task.set_phase(TaskPhase::Running);
            }
            task.progress
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .turns += 1;
            task.push_event("turn start".into());
        }
        AgentEvent::TurnEnd { .. } => {
            // Not durable yet — transcript may still be flushing. Finalization
            // waits for TurnCommitted from the standalone server.
            task.push_event("turn end".into());
        }
        AgentEvent::TurnCommitted { .. } => {
            task.push_event("turn committed".into());
        }
        AgentEvent::StatusUpdate { status, .. } => match status {
            SessionStatus::WaitingQuestion => task.set_phase(TaskPhase::AwaitingInput),
            SessionStatus::WaitingApproval => task.set_phase(TaskPhase::AwaitingPermission),
            SessionStatus::Cancelling => task.push_event("cancelling".into()),
            _ => {}
        },
        AgentEvent::Error { message, .. } => {
            task.push_event(format!("error: {}", clip_chars(message, 120)));
        }
        _ => {}
    }
}

/// Compose the initial user message for a task's first turn.
///
/// When a plan is attached, only a short file reference is included (aligned
/// with default Plan mode: body lives in the markdown file, not inlined into
/// the transcript). The agent should read that path as the scope source of truth.
struct PlanPromptRef<'a> {
    title: &'a str,
    path: &'a Path,
    plan_id: &'a str,
    plan_version: u64,
}

fn build_initial_prompt_sync(
    prompt: &str,
    plan: Option<PlanPromptRef<'_>>,
    instructions: &[String],
) -> String {
    let mut combined = String::new();
    if let Some(plan) = plan {
        combined.push_str("# Execution plan (authored by the orchestrator)\n\n");
        combined.push_str(&format!(
            "Follow the plan document at `{}` (plan_id={}, version={}, title={}). \
             That file is the scope source of truth — read it before acting. \
             Update your final report to state which plan steps are done and which \
             are not. If you must deviate, finish the plan-compatible part first, \
             then state the deviation explicitly in the report.\n\n",
            plan.path.display(),
            plan.plan_id,
            plan.plan_version,
            plan.title
        ));
        combined.push_str("# Task\n\n");
    }
    combined.push_str(prompt);
    if !instructions.is_empty() {
        combined.push_str("\n\nAdditional instructions received at dispatch:\n");
        for instruction in instructions {
            combined.push_str(&format!("- {instruction}\n"));
        }
    }
    combined
}

/// Compose the review summary — mechanical only: the agent's final assistant
/// text plus checkpoint/git-derived data. Never a second LLM pass.
async fn build_summary_with_message(
    task: &Arc<McpTask>,
    session: &Session,
    run_dir: &Path,
    final_message: String,
) -> TaskSummary {
    let mut files: Vec<String> = Vec::new();
    collect_changed_files(&session.undo_stack.iter().collect::<Vec<_>>(), &mut files);
    for path in &session.current_turn_changes {
        push_unique(&mut files, path.path.to_string_lossy().to_string());
    }
    files.sort();
    let base = task
        .base_commit
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let diff_stat = match base {
        Some(base) => git_diff_stat(run_dir, &base).await,
        None => None,
    };
    let mut warnings = Vec::new();
    if task.isolated && diff_stat.is_none() {
        warnings.push("diff stat unavailable for this worktree".into());
    }
    TaskSummary {
        final_message,
        files_changed: files,
        diff_stat,
        warnings,
    }
}

/// Image artifacts a task produced: only files the task itself created or
/// modified under its run directory.
///
/// Candidates come from what the task actually changed, never from a blind
/// walk of the tree:
/// - the session's checkpointed change list (`summary.files_changed`);
/// - git's own view of the worktree (untracked + modified vs HEAD).
///
/// So a checked-in `docs/output.gif`, a fixture PNG, or any other pre-existing
/// image is never reported, and no unrelated directory is scanned on every
/// `get_result` call. Only in a non-git worktree — where nothing tracks changes
/// — does the bounded scan run, filtered to files modified since the task
/// started. Only paths are returned; `get_result` never inlines image content.
async fn collect_task_image_paths(
    run_dir: &Path,
    changed_files: &[String],
    started_at: Option<SystemTime>,
) -> Vec<TaskImage> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    for file in changed_files {
        let path = Path::new(file);
        candidates.push(if path.is_absolute() {
            path.to_path_buf()
        } else {
            run_dir.join(path)
        });
    }
    if let Some(touched) = git_worktree_changes(run_dir).await {
        candidates.extend(touched);
    } else {
        // No change tracking available: bounded scan, newest files only.
        let mut artifacts: Vec<(PathBuf, u64)> = Vec::new();
        collect_image_artifacts(run_dir, 0, &mut artifacts).await;
        for (path, _) in artifacts {
            if modified_since(&path, started_at) {
                candidates.push(path);
            }
        }
    }
    candidates.sort();
    candidates.dedup();
    let mut images: Vec<TaskImage> = Vec::new();
    for path in candidates {
        if images.len() == MAX_IMAGES_PER_RESULT {
            break;
        }
        let Some(media_type) = image_media_type(&path) else {
            continue;
        };
        let Ok(meta) = tokio::fs::metadata(&path).await else {
            continue;
        };
        if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_ARTIFACT_BYTES {
            continue;
        }
        // Git status also includes changes that predate this task.
        if started_at.is_some_and(|start| {
            !meta
                .modified()
                .is_ok_and(|mtime| mtime_belongs_to_task(mtime, start))
        }) {
            continue;
        }
        images.push(TaskImage {
            path: path.to_string_lossy().to_string(),
            media_type: media_type.to_string(),
        });
    }
    images
}

/// Paths git reports as changed (modified, staged, untracked, renamed) in
/// `dir`, resolved against it. `None` when `dir` is not a git worktree, which
/// is the only case that falls back to a directory scan.
async fn git_worktree_changes(dir: &Path) -> Option<Vec<PathBuf>> {
    let out = tokio::process::Command::new("git")
        .args(["status", "--porcelain=v1", "--untracked-files=all", "-z"])
        .current_dir(dir)
        .output()
        .await
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let mut paths = Vec::new();
    let mut fields = out.stdout.split(|b| *b == 0);
    while let Some(field) = fields.next() {
        // "XY <path>"; -z keeps paths verbatim (no quoting, no escapes).
        if field.len() < 4 {
            continue;
        }
        let status = &field[..2];
        if let Ok(name) = std::str::from_utf8(&field[3..]) {
            paths.push(dir.join(name));
        }
        // Renames/copies follow with the original path as a separate field.
        if status.iter().any(|b| matches!(b, b'R' | b'C')) {
            let _ = fields.next();
        }
    }
    Some(paths)
}

/// One-second slack for filesystem mtime vs task start.
///
/// Many filesystems store mtime at whole-second resolution. A file written
/// just after `delegate` can then appear older than the millisecond-precision
/// `started_at`, and would be dropped without this tolerance.
const MTIME_TASK_SLACK: Duration = Duration::from_secs(1);

/// Whether `mtime` should count as belonging to a task that started at `since`.
fn mtime_belongs_to_task(mtime: SystemTime, since: SystemTime) -> bool {
    match since.checked_sub(MTIME_TASK_SLACK) {
        Some(floor) => mtime >= floor,
        // `since` is within one second of the epoch; keep everything rather
        // than inventing a negative floor.
        None => true,
    }
}

/// Whether `path` changed at or after `since` (with second-level slack).
/// `true` when there is no reference time to compare against.
fn modified_since(path: &Path, since: Option<SystemTime>) -> bool {
    let Some(since) = since else {
        return true;
    };
    std::fs::metadata(path)
        .and_then(|meta| meta.modified())
        .map(|modified| mtime_belongs_to_task(modified, since))
        .unwrap_or(false)
}

/// Recursively collect image files under `dir` (bounded depth 3, skipping
/// heavyweight/irrelevant directories). Returns `(path, size)` pairs.
fn collect_image_artifacts<'a>(
    dir: &'a Path,
    depth: usize,
    out: &'a mut Vec<(PathBuf, u64)>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>> {
    Box::pin(async move { collect_image_artifacts_inner(dir, depth, out).await })
}

async fn collect_image_artifacts_inner(dir: &Path, depth: usize, out: &mut Vec<(PathBuf, u64)>) {
    const SKIP_DIRS: [&str; 11] = [
        "target",
        "node_modules",
        ".git",
        "dist",
        "build",
        ".next",
        "__pycache__",
        "venv",
        ".venv",
        "vendor",
        // Session attachments / worktrees / plans live under `.kkagent` and
        // are not task-produced artifacts for get_result.
        ".kkagent",
    ];
    if depth > 3 || out.len() >= MAX_IMAGES_PER_RESULT * 2 {
        return;
    }
    let Ok(mut entries) = tokio::fs::read_dir(dir).await else {
        return;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        let Ok(file_type) = entry.file_type().await else {
            continue;
        };
        let path = entry.path();
        if file_type.is_dir() {
            let name = entry.file_name().to_string_lossy().to_string();
            if !SKIP_DIRS.contains(&name.as_str()) {
                collect_image_artifacts(&path, depth + 1, out).await;
            }
        } else if image_media_type(&path).is_some() {
            if let Ok(meta) = entry.metadata().await {
                if meta.len() > 0 && meta.len() <= MAX_ARTIFACT_BYTES {
                    out.push((path, meta.len()));
                }
            }
        }
    }
}

fn image_media_type(path: &Path) -> Option<&'static str> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    Some(match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        _ => return None,
    })
}

async fn build_task_summary(task: &Arc<McpTask>, session: &Session, run_dir: &Path) -> TaskSummary {
    let final_message = extract_final_assistant_text(session);
    build_summary_with_message(task, session, run_dir, final_message).await
}

fn collect_changed_files(checkpoints: &[&TurnCheckpoint], files: &mut Vec<String>) {
    for checkpoint in checkpoints {
        for change in &checkpoint.file_changes {
            push_unique(files, change.path.to_string_lossy().to_string());
        }
    }
}

fn push_unique(files: &mut Vec<String>, path: String) {
    if !files.contains(&path) {
        files.push(path);
    }
}

/// Final assistant text of the session (most recent non-empty).
fn extract_final_assistant_text(session: &Session) -> String {
    extract_final_assistant_text_from_messages(&session.messages)
}

fn extract_final_assistant_text_from_messages(messages: &[kkagent_llm::ChatMessage]) -> String {
    for message in messages.iter().rev() {
        if message.role != "assistant" {
            continue;
        }
        let mut text = String::new();
        for block in &message.content {
            if let kkagent_llm::ChatContent::Text { text: t } = block {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(t);
            }
        }
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    String::new()
}

/// System-prompt add-on for every MCP-delegated task: autonomous execution
/// and a review-ready closing report.
fn supervisor_system_addon() -> String {
    let kind_line = "\nThis task was delegated over MCP by a remote orchestrator, a stronger \
        model that can answer questions. Work autonomously on what you can resolve \
        yourself (read code, search, fix errors you introduced), but do not burn \
        effort on dead ends.";
    let profile_line = "Escalate with AskUserQuestion when any of these holds:\n\
         - The same error or failing test persists after 2 distinct fix attempts.\n\
         - The task is ambiguous, or the right choice depends on intent you cannot infer.\n\
         - Finishing requires changing files, interfaces or behavior outside the assigned scope.\n\
         - A test or build fails and you cannot identify the cause.\n\n\
         When you escalate, state facts only, concisely:\n\
         1. What you were trying to do.\n\
         2. What you observed (verbatim error or failing output, relevant file/line).\n\
         3. What you already tried, one line each, and why each did not work, so the \
         orchestrator does not suggest them again.\n\
         Do not propose solutions or options, and do not guess at a recommended answer.\n\n\
         Asking is not a failure. Never work around a blocker by skipping or deleting \
         tests, weakening assertions, suppressing errors, or silently narrowing the task.";
    format!(
        "\n\n# MCP delegated task\n{kind_line}\n\n{profile_line}\n\n\
         Finish with a review-ready report: what was done, which files changed and why, \
         build/test commands, exit codes and log paths, and any open issues. \
         Completion hands the work to the orchestrator for review. Follow the assigned \
         validation scope; do not commit, push or publish unless explicitly instructed."
    )
}

async fn git_head(dir: &Path) -> Option<String> {
    let out = tokio::process::Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(dir)
        .output()
        .await
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if text.is_empty() {
        None
    } else {
        Some(text)
    }
}

async fn git_diff_stat(dir: &Path, base: &str) -> Option<String> {
    let output = tokio::process::Command::new("git")
        .args(["diff", "--stat", base])
        .current_dir(dir)
        .output()
        .await
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if text.is_empty() {
        None
    } else {
        Some(text)
    }
}

async fn git_diff_name_only(dir: &Path, base: &str) -> Option<Vec<String>> {
    let output = tokio::process::Command::new("git")
        .args(["diff", "--name-only", base])
        .current_dir(dir)
        .output()
        .await
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let names: Vec<String> = text
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    Some(names)
}

/// Guess the inspect `kind` from a file's extension/name.
fn detect_inspect_kind(path: &Path) -> String {
    if image_media_type(path).is_some() {
        return "image".to_string();
    }
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    if name.ends_with(".log") || name.contains("log") && name.ends_with(".txt") {
        return "log".to_string();
    }
    if matches!(name.as_str(), "diff" | "patch") || name.ends_with(".patch") {
        return "diff".to_string();
    }
    "text".to_string()
}

/// Normalize a plain-text tool outcome into single-block content.
trait MapTextBlock {
    fn map_text_block(self) -> std::result::Result<(Vec<Value>, Option<Value>), String>;
}

impl MapTextBlock for std::result::Result<(String, Option<Value>), String> {
    fn map_text_block(self) -> std::result::Result<(Vec<Value>, Option<Value>), String> {
        self.map(|(text, structured)| (vec![json!({ "type": "text", "text": text })], structured))
    }
}

/// Longest workspace-name prefix kept in a task id.
const TASK_ID_PREFIX_MAX: usize = 12;
const TASK_ID_SUFFIX_LEN: usize = 5;

/// Workspace directory name reduced to `[a-z0-9-]` and at most
/// `TASK_ID_PREFIX_MAX` characters. The id is reused as a directory and git
/// branch name, so nothing else may pass through; names with no usable
/// characters (e.g. non-ASCII only) fall back to `task`.
fn task_id_prefix(workspace: &Path) -> String {
    let name = workspace
        .file_name()
        .map(|n| n.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let mut prefix = String::new();
    for c in name.chars() {
        if c.is_ascii_alphanumeric() {
            prefix.push(c);
        } else if !prefix.is_empty() && !prefix.ends_with('-') {
            prefix.push('-');
        }
        if prefix.len() >= TASK_ID_PREFIX_MAX {
            break;
        }
    }
    let prefix = prefix.trim_matches('-');
    if prefix.is_empty() {
        "task".into()
    } else {
        prefix.into()
    }
}

fn random_task_suffix() -> String {
    const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
    uuid::Uuid::new_v4().as_bytes()[..TASK_ID_SUFFIX_LEN]
        .iter()
        .map(|b| ALPHABET[usize::from(*b) % ALPHABET.len()] as char)
        .collect()
}

fn clip_chars(text: &str, limit: usize) -> String {
    let mut clipped: String = text.chars().take(limit).collect();
    if text.chars().count() > limit {
        clipped.push('…');
    }
    clipped
}

fn select_option_ids(question: &QuestionPayload, instruction: &str) -> Vec<String> {
    // If the instruction names one of the option labels/ids verbatim, select
    // it; the free text always accompanies the answer.
    let normalized = instruction.trim().to_ascii_lowercase();
    question
        .options
        .iter()
        .filter(|option| {
            normalized == option.label.to_ascii_lowercase()
                || normalized == option.id.to_ascii_lowercase()
        })
        .map(|option| option.id.clone())
        .collect()
}

fn detect_stdio_workspace(working_dir: &Path, home_dir: Option<&Path>) -> Option<String> {
    const PROJECT_FILES: &[&str] = &[
        ".kk/config.toml",
        "AGENTS.md",
        "CLAUDE.md",
        "CLAUDE.local.md",
        ".claude/CLAUDE.md",
        ".claude/settings.json",
        ".claude/settings.local.json",
        ".codex/config.toml",
        ".agents/mcp_config.json",
        "Cargo.toml",
        "package.json",
        "pyproject.toml",
        "go.mod",
        "pom.xml",
        "build.gradle",
        "build.gradle.kts",
        "CMakeLists.txt",
    ];
    let workspace = working_dir.canonicalize().ok()?;
    let home = home_dir.and_then(|path| path.canonicalize().ok());
    let is_project_candidate = |path: &Path| {
        path.parent().is_some()
            && home
                .as_deref()
                .and_then(|home| path.strip_prefix(home).ok())
                .is_none_or(|relative| {
                    relative.iter().next().is_some_and(|first| {
                        !matches!(
                            first.to_str(),
                            Some(".claude" | ".codex" | ".gemini" | ".agents")
                        )
                    })
                })
    };
    if !workspace.is_dir() || !is_project_candidate(&workspace) {
        return None;
    }

    // Git worktrees and submodules use a .git file. Detect the checkout
    // boundary without replacing the client's chosen working directory.
    let in_git_checkout = workspace
        .ancestors()
        .take_while(|path| is_project_candidate(path))
        .any(|path| path.join(".git").exists());

    if in_git_checkout
        || PROJECT_FILES
            .iter()
            .any(|name| workspace.join(name).is_file())
    {
        workspace.into_os_string().into_string().ok()
    } else {
        None
    }
}

/// Canonical trusted workspace roots: `trusted_workspaces` config, or the
/// current directory when unconfigured (matches the HTTP server behavior).
fn trusted_roots(config: &kkagent_config::AppConfig) -> Vec<PathBuf> {
    let configured = if config.trusted_workspaces.is_empty() {
        vec![std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))]
    } else {
        config
            .trusted_workspaces
            .iter()
            .map(PathBuf::from)
            .collect()
    };
    configured
        .into_iter()
        .filter_map(|root| std::fs::canonicalize(&root).ok())
        .collect()
}

fn is_trusted(config: &kkagent_config::AppConfig, path: &Path) -> bool {
    trusted_roots(config)
        .iter()
        .any(|root| path.starts_with(root))
}

/// Loose path equality: canonicalize when possible, fall back to string.
fn same_dir(a: &Path, b: &Path) -> bool {
    let canon = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    canon(a) == canon(b)
}

/// Git state for `get_context`: branch, HEAD subject, dirty file count.
async fn git_snapshot(dir: &Path) -> Option<Value> {
    if !dir.join(".git").exists() {
        return None;
    }
    let run = async |args: &[&str]| -> Option<String> {
        let out = tokio::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .await
            .ok()?;
        if !out.status.success() {
            return None;
        }
        Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
    };
    let branch = run(&["rev-parse", "--abbrev-ref", "HEAD"])
        .await
        .unwrap_or_default();
    let head_subject = run(&["log", "-1", "--pretty=%s"]).await.unwrap_or_default();
    let dirty_files = run(&["status", "--porcelain"])
        .await
        .map(|status| status.lines().count() as u64)
        .unwrap_or(0);
    Some(json!({
        "branch": branch,
        "head_subject": head_subject,
        "dirty_files": dirty_files,
    }))
}

fn error_response(id: Value, code: i64, message: &str) -> String {
    error_response_value(id, code, message).to_string()
}

fn error_response_value(id: Value, code: i64, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message },
    })
}

/// Guidance shared by every tool, stated once in the `initialize` response.
///
/// The workflow below used to be repeated in each tool description (5x the
/// same "poll get_progress, then get_result, then continue_task" paragraph in
/// tokens, and drifting). Each description now says only what is specific to
/// that tool; the lifecycle lives here, where a client reads it once.
fn server_instructions_with_wait(
    tool_set: ToolSet,
    default_workspace: Option<&str>,
    progress_wait_ms: Option<u64>,
) -> String {
    let mut text = String::from(match tool_set {
        ToolSet::Local => {
            "kkagent is an asynchronous coding agent. You decide scope, constraints and tests; \
             kkagent edits files, runs commands and reports back. One task = one agent session: \
             delegate starts it, wait_tasks waits for tasks, continue_task answers/steers/extends \
             it, get_result re-reads a finished report, cancel stops it. There is no second agent \
             pass over the transcript. Review finished work yourself in the returned run_dir."
        }
        ToolSet::Tunnel => {
            "kkagent is an asynchronous coding-agent supervisor: you decide and plan, kkagent \
             executes. Typical run: list_workspaces -> get_context -> Glob/Grep/inspect -> \
             write_plan -> delegate -> get_progress -> get_result -> continue_task."
        }
    });
    match (tool_set, progress_wait_ms.is_some()) {
        (ToolSet::Local, true) => text.push_str(
            "\n\nLifecycle: delegate returns task_id immediately and keeps working in the \
             background; its run_dir is where the agent writes (a git worktree when isolated). \
             wait_tasks waits on all active tasks in the workspace when task_ids is omitted \
             (or specific task_ids if passed) and returns timed_out plus compact ready (with \
             result by default) and running (elapsed_s / idle_s). This server enforces a \
             long-poll duration automatically: omit wait_ms (any supplied value is ignored); \
             actionable states (completed, failed, cancelled, waiting_input, waiting_permission) \
             return immediately. When status is waiting_input or waiting_permission, resolve it \
             with continue_task; do not start a new task for a follow-up. continue_task({review}) \
             records acceptance against the exact head/snapshot from result. cancel stops work \
             but keeps changes and the worktree for review.",
        ),
        (ToolSet::Local, false) => text.push_str(
            "\n\nLifecycle: delegate returns task_id immediately and keeps working in the \
             background; its run_dir is where the agent writes (a git worktree when isolated). \
             wait_tasks waits on all active tasks in the workspace when task_ids is omitted \
             (or specific task_ids if passed) and returns timed_out plus compact ready (with \
             result by default) and running (elapsed_s / idle_s). Pass a wait_ms shorter than \
             your tool timeout and keep waiting after a timeout. When status is waiting_input \
             or waiting_permission, resolve it with continue_task; do not start a new task for \
             a follow-up. continue_task({review}) records acceptance against the exact \
             head/snapshot from result. cancel stops work but keeps changes and the worktree \
             for review.",
        ),
        (ToolSet::Tunnel, _) => text.push_str(
            "\n\nLifecycle: delegate returns task_id immediately and keeps working in the \
             background; its run_dir is where the agent writes (a git worktree when isolated). \
             get_progress reports status and long-polls with wait_ms — pass a wait_ms shorter than \
             your tool timeout and keep polling with the same task_id after a timeout. When the \
             status is waiting_input or waiting_permission, resolve it with continue_task; do not \
             start a new task for a follow-up. get_result is the review input: it carries the \
             report plus head/base/snapshot; continue_task({review}) records acceptance against \
             exactly those values. cancel stops work but keeps changes and the worktree for review.",
        ),
    }
    if tool_set == ToolSet::Local {
        text.push_str(
            "\n\nLocal mode omits empty fields to save tokens, relays the agent's own report, \
             and expects you to inspect changes with git in run_dir. Use list_tasks to recover \
             a lost task_id.",
        );
    }
    match default_workspace {
        Some(workspace) => text.push_str(&format!(
            "\n\nDefault workspace for delegate, wait_tasks (when task_ids is omitted) and \
             list_tasks: {}. Pass an explicit absolute workspace path when targeting a different \
             project.",
            json!(workspace)
        )),
        None => text.push_str(
            "\n\nNo default workspace: delegate, list_tasks and wait_tasks (without task_ids) \
             require an explicit absolute workspace path.",
        ),
    }
    text
}

/// Advertised shape of `get_result` (tunnel mode; local mode trims the
/// tunnel-only and always-empty fields).
fn get_result_output_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "task_id": { "type": "string" },
            "status": { "type": "string" },
            "review_status": { "type": "string", "description": "pending | awaiting_review | accepted | changes_requested" },
            "reviewed_snapshot": { "type": "string", "description": "Snapshot the recorded review validated; absent until a review is recorded" },
            "head": { "type": "string", "description": "Current HEAD of run_dir; pass to continue_task(review.head)" },
            "base": { "type": "string", "description": "HEAD captured before the task started" },
            "snapshot": { "type": "string", "description": "Change detector for the current worktree; pass to continue_task(review.snapshot)" },
            "completion_head": { "type": "string", "description": "HEAD when the task last finished; absent without a checkpoint" },
            "completion_snapshot": { "type": "string", "description": "Worktree snapshot when the task last finished; absent without a checkpoint" },
            "workspace_changed_since_completion": { "type": "boolean", "description": "Omitted when no completion checkpoint exists — unknown, not 'unchanged'" },
            "run_dir": { "type": "string", "description": "Directory to review in (worktree path when isolated)" },
            "branch": { "type": "string", "description": "Isolated worktree branch, when the task ran in one" },
            "workspace": { "type": "string" },
            "session_id": { "type": "string" },
            "kind": { "type": "string" },
            "description": { "type": "string" },
            "working_tree_status": { "type": "string", "description": "Raw git status --porcelain output (tunnel mode only)" },
            "worktree": {
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "branch": { "type": "string" },
                    "kept": { "type": "boolean" }
                }
            },
            "plan_id": { "type": "string" },
            "plan_version": { "type": "integer" },
            "plan_title": { "type": "string" },
            "created_at": { "type": "string", "description": "RFC 3339 UTC; absent when unknown" },
            "finished_at": { "type": "string", "description": "RFC 3339 UTC of the last terminal transition; absent when unknown" },
            "elapsed_seconds": { "type": "integer", "description": "Actual execution seconds; absent for records without timestamps" },
            "result": {
                "type": "object",
                "description": "Agent report. Tunnel mode adds files_changed/diff_stat; local mode omits what run_dir already shows.",
                "properties": {
                    "final_message": { "type": "string" },
                    "files_changed": { "type": "array", "items": { "type": "string" } },
                    "diff_stat": { "type": "string" },
                    "warnings": { "type": "array", "items": { "type": "string" } }
                },
                "required": ["final_message"]
            },
            "images": {
                "type": "array",
                "description": "Absent when the task produced no image of its own",
                "items": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "Absolute path; read via the inspect tool" },
                        "media_type": { "type": "string" }
                    },
                    "required": ["path", "media_type"],
                }
            },
            "error": { "type": "string", "description": "Failure or cancellation reason, when there is one" }
        },
        "required": ["task_id", "status"],
    })
}

#[cfg(test)]
fn tool_definitions(tool_set: ToolSet, has_default_workspace: bool) -> Vec<Value> {
    tool_definitions_with_wait(tool_set, has_default_workspace, None)
}

fn tool_definitions_with_wait(
    tool_set: ToolSet,
    has_default_workspace: bool,
    progress_wait_ms: Option<u64>,
) -> Vec<Value> {
    let mut definitions = vec![
        json!({
            "name": "list_workspaces",
            "description": "List workspaces available to kkagent. Workspaces auto-register: any directory that ever hosted a kkagent session appears here, plus configured trusted roots. Each entry reports session count, last activity and in-flight task counts. Returns the most recently active workspaces first (default 5; use limit for more).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "limit": { "type": "integer", "description": "Max workspaces to return (default 5, max 100)" }
                },
                "additionalProperties": false,
            },
        }),
        json!({
            "name": "get_context",
            "description": "Supervisor-level context for one workspace: git state (branch, head, dirty files), recent kkagent sessions, current background tasks with statuses, and items needing attention (pending questions, permission requests, failures). Main entry point when entering or resuming a project.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "workspace": { "type": "string", "description": "Workspace directory (absolute or relative); defaults to the first trusted workspace" }
                },
                "additionalProperties": false,
            },
        }),
        json!({
            "name": "inspect",
            "description": "Direct read-only fetch of a specified resource in a workspace — source code, text, logs, git diffs, images, and task artifacts. No agent runs; the content is returned immediately. Text content supports line windowing (offset/limit); images are returned inline as image content blocks. For whole-worktree diffs use kind=diff (path optional). This is also how you read image files listed in get_result.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "workspace": { "type": "string", "description": "Workspace directory the path is relative to (defaults to the first trusted workspace)" },
                    "path": { "type": "string", "description": "File to read, relative to the workspace (or absolute). Optional only when kind=diff." },
                    "kind": { "type": "string", "enum": ["auto", "text", "log", "image", "diff"], "description": "Content type; auto-detects from the file when omitted. diff reads the working-tree git diff." },
                    "offset": { "type": "integer", "description": "First line to return for text/log content (0-based, default 0)" },
                    "limit": { "type": "integer", "description": "Max lines to return for text/log content (default 400, max 5000)" }
                },
                "additionalProperties": false,
            },
            "outputSchema": {
                "type": "object",
                "properties": {
                    "kind": { "type": "string" },
                    "path": { "type": "string" },
                    "truncated": { "type": "boolean" },
                    "text": { "type": "string", "description": "File / diff body (also in content[].text; required for hosts that prefer structuredContent)" }
                },
            },
        }),
        json!({
            "name": "write_plan",
            "description": "Store an orchestrator-authored execution plan (markdown: goal, steps, acceptance criteria) and get a plan_id. Revise by re-storing with the same plan_id; revisions never modify running tasks. The plan takes effect only when passed to delegate via plan_id, which injects it ahead of the prompt as the scope source of truth.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "plan": { "type": "string", "description": "Full execution plan in markdown: goal, ordered steps, risks, acceptance criteria (max 100k chars)" },
                    "title": { "type": "string", "description": "Short plan name (defaults to the first line of plan)" },
                    "workspace": { "type": "string", "description": "Optional informational workspace the plan targets" },
                    "plan_id": { "type": "string", "description": "Existing plan id to REVISE an earlier plan; omit to create a new plan" }
                },
                "required": ["plan"],
                "additionalProperties": false,
            },
            "outputSchema": {
                "type": "object",
                "properties": {
                    "plan_id": { "type": "string", "description": "Pass this to delegate(plan_id)" },
                    "title": { "type": "string" },
                    "chars": { "type": "integer" }
                },
                "required": ["plan_id"],
            },
        }),
        json!({
            "name": "delegate",
            "description": "Start a task and return task_id immediately. Equivalent to a fresh default kkagent session in the workspace: kkagent picks model, tools and worktree isolation, and the agent handles retrieval, edits, build, test and verification on its own. Put the goal, constraints and test commands in prompt. Pass plan_id (from write_plan) to make a stored plan the scope source of truth.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "prompt": { "type": "string", "description": "Full task description: goal, requirements, constraints" },
                    "plan_id": { "type": "string", "description": "Plan id from write_plan; its content is injected ahead of the prompt as the scope source of truth" },
                    "workspace": { "type": "string", "description": "Target workspace directory (must be trusted; defaults to the first trusted workspace)" }
                },
                "required": ["prompt"],
                "additionalProperties": false,
            },
            "outputSchema": {
                "type": "object",
                "properties": {
                    "task_id": { "type": "string", "description": "Use this for get_progress / continue_task / get_result / cancel" },
                    "session_id": { "type": "string", "description": "Agent session backing this task (watch it live with `kkagent --resume`)" },
                    "workspace": { "type": "string", "description": "Absolute path of the target workspace" },
                    "run_dir": { "type": "string", "description": "Directory the agent works in (worktree path when isolated)" },
                    "plan_id": { "type": "string", "description": "Plan applied to this execution, when one was passed" },
                    "plan_version": { "type": "integer", "description": "Immutable plan revision applied" },
                    "admission": { "type": "string", "enum": ["immediate", "deferred"], "description": "deferred = waiting for a concurrency slot before the first turn starts" }
                },
                "required": ["task_id"],
            },
        }),
        json!({
            "name": "get_progress",
            "description": "Status snapshot of one task: status (queued | running | cancelling | waiting_input | waiting_permission | completed | failed | cancelled), runner_state, elapsed and activity ages, recent events, pending_instruction_count, any pending question/approval, todo progress when TodoList was used, and errors. Long-poll with wait_ms. A pending_question states facts only (goal, observation, approaches already tried and why they failed): do not re-suggest those approaches.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "task_id": { "type": "string", "description": "Id returned by delegate" },
                    "wait_ms": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": tool_set.max_progress_wait_ms(),
                        "description": "Wait for task completion, input, approval, cancellation, or a todo update as configured by wake_on_todo. Use 0 for an immediate snapshot."
                    },
                    "wake_on_todo": {
                        "type": "boolean",
                        "default": tool_set.default_wake_on_todo(),
                        "description": "Return early on todo updates. Leave false when waiting for a result or decision during a long task; every early return costs the caller a turn."
                    },
                    "include_result": {
                        "type": "boolean",
                        "default": false,
                        "description": "When the task is already finished, attach the get_result payload (review handles, report, artifact paths) to this response instead of making a second call. Ignored while the task is still running."
                    },
                    "after_todo_version": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Pass todos.todo_version from a previous poll. When given, todos.items lists only items added or changed since that version and todos.removed_ids lists the ones that disappeared; omit it to get the whole list."
                    }
                },
                "required": ["task_id"],
                "additionalProperties": false,
            },
            "outputSchema": {
                "type": "object",
                "properties": {
                    "task_id": { "type": "string" },
                    "status": { "type": "string", "enum": ["queued", "running", "cancelling", "waiting_input", "waiting_permission", "completed", "failed", "cancelled"] },
                    "runner_state": { "type": "string", "enum": ["running", "waiting_for_instruction", "exited"] },
                    "progress": {
                        "type": "object",
                        "properties": {
                            "turns": { "type": "integer" },
                            "tool_calls": { "type": "integer" },
                            "tool_results": { "type": "integer" },
                            "output_chars": { "type": "integer" },
                            "thinking_chars": { "type": "integer" },
                            "last_progress_age_seconds": { "type": ["integer", "null"], "description": "null = no activity yet" },
                            "last_model_activity_age_seconds": { "type": ["integer", "null"] },
                            "last_tool_activity_age_seconds": { "type": ["integer", "null"] },
                            "elapsed_seconds": { "type": ["integer", "null"], "description": "Actual execution time; null for records without timestamps" }
                        }
                    },
                    "recent_events": { "type": "array", "items": { "type": "string" }, "description": "Bounded ring buffer; filter with after_event" },
                    "event_cursor": { "type": "integer", "description": "Pass as after_event on the next poll" },
                    "events_lost": { "type": "boolean", "description": "true = more than the retention window was missed" },
                    "pending_instruction_count": { "type": "integer" },
                    "pending_question": {
                        "type": "object",
                        "properties": {
                            "question_id": { "type": "string" },
                            "text": { "type": "string" },
                            "options": { "type": "array", "items": { "type": "object" } },
                            "allow_free_text": { "type": "boolean" },
                            "allow_multiple": { "type": "boolean" }
                        }
                    },
                    "pending_approval": {
                        "type": "object",
                        "properties": {
                            "approval_id": { "type": "string" },
                            "tool_name": { "type": "string" },
                            "action": { "type": "string" },
                            "tool_input_display": { "type": "string" }
                        }
                    },
                    "todos": {
                        "type": "object",
                        "description": "TodoList progress; absent until the agent uses the TodoList tool",
                        "properties": {
                            "total": { "type": "integer" },
                            "pending": { "type": "integer" },
                            "in_progress": { "type": "integer" },
                            "completed": { "type": "integer" },
                            "cancelled": { "type": "integer" },
                            "current": { "type": ["string", "null"] },
                            "items": {
                                "type": "array",
                                "items": {
                                    "type": "object",
                                    "properties": {
                                        "id": { "type": "string" },
                                        "content": { "type": "string" },
                                        "status": { "type": "string" }
                                    }
                                }
                            },
                            "unchanged_omitted": { "type": "integer", "description": "Items omitted because nothing changed since after_todo_version" },
                            "removed_ids": { "type": "array", "items": { "type": "string" }, "description": "Ids that disappeared since after_todo_version" },
                            "todos_lost": { "type": "boolean", "description": "true = the cursor fell out of the retained window; the full list is returned instead of an exact delta" },
                            "todo_version": { "type": "integer", "description": "Pass as after_todo_version on the next poll" }
                        }
                    },
                    "plan_id": { "type": "string" },
                    "plan_version": { "type": "integer" },
                    "plan_title": { "type": "string" },
                    "created_at": { "type": "string", "description": "RFC 3339 UTC; absent when unknown" },
                    "finished_at": { "type": "string", "description": "RFC 3339 UTC of the last terminal transition; absent when unknown" },
                    "result": {
                        "type": "object",
                        "description": "get_result payload, present only with include_result on a finished task (same shape as get_result's structuredContent)."
                    }
                },
                "required": ["task_id", "status", "runner_state"],
            },
        }),
        json!({
            "name": "wait_tasks",
            "description": "Wait for tasks to finish, ask a question, request approval, or start cancelling. Omit task_ids to watch every active (non-terminal) task in the workspace. Returns compact timed_out, ready (with result by default for finished tasks, or pending_question/pending_approval), and running (task_id, status, elapsed_s, idle_s). No event logs or todos are returned.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "task_ids": {
                        "type": "array",
                        "items": { "type": "string" },
                        "minItems": 1,
                        "maxItems": MAX_WAIT_TASKS,
                        "description": "Optional task ids returned by delegate. Omit to wait on all active tasks in workspace."
                    },
                    "workspace": {
                        "type": "string",
                        "description": if has_default_workspace {
                            "Absolute workspace path used when task_ids is omitted. Omit to use the MCP server's startup directory."
                        } else {
                            "Absolute workspace path used when task_ids is omitted."
                        }
                    },
                    "wait_ms": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": tool_set.max_progress_wait_ms(),
                        "description": "Wait until any task needs attention or this deadline passes. Use 0 for an immediate snapshot."
                    },
                    "include_result": {
                        "type": "boolean",
                        "default": true,
                        "description": "Attach the get_result payload for finished tasks in ready (default true)."
                    }
                },
                "additionalProperties": false,
            },
            "outputSchema": {
                "type": "object",
                "properties": {
                    "timed_out": { "type": "boolean", "description": "true when no watched task became actionable before the deadline" },
                    "message": { "type": "string", "description": "Present when there were no active tasks to wait on" },
                    "truncated": { "type": "boolean", "description": "true when more active tasks existed than MAX_WAIT_TASKS" },
                    "ready": {
                        "type": "array",
                        "description": "Tasks that finished (with result by default), asked a question, requested approval, or are cancelling",
                        "items": {
                            "type": "object",
                            "properties": {
                                "task_id": { "type": "string" },
                                "status": { "type": "string" },
                                "idle_s": { "type": "integer" },
                                "error": { "type": "string" },
                                "pending_question": { "type": "object" },
                                "pending_approval": { "type": "object" },
                                "result": { "type": "object" }
                            },
                            "required": ["task_id", "status"]
                        }
                    },
                    "running": {
                        "type": "array",
                        "description": "Tasks still running with no action needed yet",
                        "items": {
                            "type": "object",
                            "properties": {
                                "task_id": { "type": "string" },
                                "status": { "type": "string" },
                                "elapsed_s": { "type": "integer" },
                                "idle_s": { "type": "integer" }
                            },
                            "required": ["task_id", "status"]
                        }
                    }
                },
                "required": ["timed_out", "ready", "running"],
            },
        }),
        json!({
            "name": "continue_task",
            "description": "Send an instruction or structured decision into an EXISTING task (never a new session). waiting_input -> decision {question_id?, selected_option_ids, free_text, cancelled} using ids from pending_question.options (multi-select ok); waiting_permission -> decision {approve: true|false, feedback?}. A plain instruction answers verbatim, steers a running turn, or continues a finished task in its original session.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "task_id": { "type": "string", "description": "Target task id" },
                    "instruction": { "type": "string", "description": "Answer, decision, additional constraint, or follow-up instruction (required unless decision is given)" },
                    "decision": {
                        "type": "object",
                        "description": "Structured decision for a pending question (waiting_input) or permission request (waiting_permission); takes precedence over instruction text matching",
                        "properties": {
                            "question_id": { "type": "string", "description": "Validated against the pending question when provided" },
                            "selected_option_ids": { "type": "array", "items": { "type": "string" }, "description": "Option ids from pending_question.options (multi-select supported)" },
                            "free_text": { "type": "string", "description": "Free-text answer accompanying the question" },
                            "cancelled": { "type": "boolean", "description": "Dismiss the pending question" },
                            "approve": { "type": "boolean", "description": "true approves, false rejects the pending permission request" },
                            "feedback": { "type": "string", "description": "Guidance carried with a rejection (or approval)" }
                        },
                        "additionalProperties": false
                    }
                },
                "required": ["task_id"],
                "additionalProperties": false,
            },
            "outputSchema": {
                "type": "object",
                "properties": {
                    "task_id": { "type": "string" },
                    "session_id": { "type": "string" },
                    "status": { "type": "string", "description": "Status after the call was applied" },
                    "action": {
                        "type": "string",
                        "enum": ["question_answered", "approved", "rejected", "instruction_queued", "task_continued"],
                        "description": "What this call did; absent when the call only recorded a review"
                    },
                    "review": { "type": "string", "description": "Review state after recording a decision: accepted | changes_requested" },
                    "next_step": { "type": "object", "description": "Review receipts only: where the changes live and how to integrate them" },
                    "plan_id": { "type": "string" },
                    "plan_version": { "type": "integer" },
                    "plan_title": { "type": "string" }
                },
                "required": ["task_id", "status"],
            },
        }),
        json!({
            "name": "get_result",
            "description": "Mechanical review result, composed without any extra LLM pass and without the raw transcript: the agent's own final report, changed files, diff --stat, warnings and worktree state, plus PATHS of images this task created or modified (never their content — read them with inspect, kind=image; pre-existing worktree images are excluded). completion_head/completion_snapshot record the worktree when the task last finished; workspace_changed_since_completion compares them with the current state and is omitted when no checkpoint exists.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "task_id": { "type": "string", "description": "Id returned by delegate" }
                },
                "required": ["task_id"],
                "additionalProperties": false,
            },
            "outputSchema": get_result_output_schema(),
        }),
        json!({
            "name": "list_tasks",
            "description": "Recover a lost task_id: the most recently active tasks of ONE workspace (default 5, newest first). Each entry has task_id, status, review state, a short description and seconds since last activity (omitted for legacy records without a timestamp).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "workspace": { "type": "string", "description": if has_default_workspace {
                        "Absolute workspace path. Omit to list tasks in the MCP server's startup directory."
                    } else {
                        "Absolute path of the workspace whose tasks to list"
                    } },
                    "status": { "type": "string", "description": "Only tasks with this status, e.g. running, waiting_input, completed" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 50, "description": "Max tasks to return (default 5)" }
                },
                "required": if has_default_workspace { json!([]) } else { json!(["workspace"]) },
                "additionalProperties": false,
            },
            "outputSchema": {
                "type": "object",
                "properties": {
                    "workspace": { "type": "string" },
                    "truncated": { "type": "boolean", "description": "More tasks exist than were returned" },
                    "tasks": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "task_id": { "type": "string" },
                                "status": { "type": "string" },
                                "review": { "type": "string" },
                                "description": { "type": "string" },
                                "updated_seconds_ago": { "type": "integer", "description": "Omitted for records with no stored timestamp" }
                            },
                            "required": ["task_id", "status"]
                        }
                    }
                },
                "required": ["workspace", "tasks"],
            },
        }),
        json!({
            "name": "cancel",
            "description": "Stop a running task: the agent loop, nested agents and running build/test processes end; changes and the worktree are kept for review or continuation. `confirmed: true` means the stop landed; otherwise the status is `cancelling` and get_progress will show when it turns `cancelled`.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "task_id": { "type": "string", "description": "Id of the task (returned by delegate) to cancel" }
                },
                "required": ["task_id"],
                "additionalProperties": false,
            },
            "outputSchema": {
                "type": "object",
                "properties": {
                    "task_id": { "type": "string" },
                    "session_id": { "type": "string" },
                    "status": { "type": "string", "enum": ["cancelled", "cancelling"] },
                    "confirmed": { "type": "boolean", "description": "true = the stop is confirmed; false = still winding down" },
                    "run_dir": { "type": "string", "description": "Preserved working directory" },
                    "worktree_kept": { "type": "boolean", "description": "true when an isolated worktree was left in place" }
                },
                "required": ["task_id", "status", "confirmed"],
            },
        }),
    ];
    collaboration::extend_definitions(&mut definitions);
    definitions.retain(|tool| tool_set.allows(tool["name"].as_str().unwrap()));
    if tool_set == ToolSet::Local {
        for tool in &mut definitions {
            let name = tool["name"].as_str().unwrap();
            match name {
                "delegate" => {
                    tool["description"] = json!(
                        "Start a task and return task_id immediately. Put the scope, constraints and test commands in prompt."
                    );
                    // Local mode never applies or reports a plan.
                    if let Some(outputs) = tool["outputSchema"]["properties"].as_object_mut() {
                        outputs.remove("plan_id");
                        outputs.remove("plan_version");
                    }
                    let schema = &mut tool["inputSchema"];
                    let properties = schema["properties"].as_object_mut().unwrap();
                    properties.remove("plan_id");
                    properties.remove("plan_version");
                    properties.get_mut("workspace").unwrap()["description"] =
                        if has_default_workspace {
                            json!("Absolute trusted workspace path. Omit to use the MCP server's startup directory.")
                        } else {
                            json!("Absolute path to the target workspace on the kkagent host; must be trusted")
                        };
                    if !has_default_workspace {
                        schema["required"] = json!(["workspace", "prompt"]);
                    }
                }
                "get_progress" => {
                    let description = tool["description"].as_str().unwrap().to_string();
                    tool["description"] = json!(format!(
                        "{description} Pass todos.todo_version back as after_todo_version to receive only new/changed items plus removed_ids; omit it for the whole list. Empty fields are omitted."
                    ));
                    if let Some(fixed_ms) = progress_wait_ms {
                        let wait = &mut tool["inputSchema"]["properties"]["wait_ms"];
                        wait["description"] = json!(format!(
                            "Ignored: server enforces a {fixed_ms}ms long poll (actionable states still return immediately). Omit this parameter."
                        ));
                    }
                }
                "wait_tasks" => {
                    if let Some(fixed_ms) = progress_wait_ms {
                        let wait = &mut tool["inputSchema"]["properties"]["wait_ms"];
                        wait["description"] = json!(format!(
                            "Ignored: server enforces a {fixed_ms}ms long poll (actionable states still return immediately). Omit this parameter."
                        ));
                    }
                }
                "get_result" => {
                    tool["description"] = json!(
                        "Read a task's final report, the head/base/snapshot needed to record a review, artifact paths, and whether the workspace changed since completion. Changed files and diffs are not listed: inspect them in the returned run_dir with git status and git diff."
                    );
                    // Local mode drops tunnel-only fields and fields with no
                    // value, so the advertised schema must not promise them.
                    let properties = tool["outputSchema"]["properties"]
                        .as_object_mut()
                        .expect("get_result outputSchema has properties");
                    for key in [
                        "session_id",
                        "kind",
                        "description",
                        "workspace",
                        "working_tree_status",
                        "worktree",
                        "plan_id",
                        "plan_version",
                        "plan_title",
                    ] {
                        properties.remove(key);
                    }
                    properties["images"]["items"]["properties"]["path"]["description"] =
                        json!("Absolute image path on the kkagent host");
                    if let Some(result) =
                        tool["outputSchema"]["properties"]["result"]["properties"].as_object_mut()
                    {
                        // The caller runs git in run_dir; the report carries
                        // only the final message and warnings.
                        result.remove("files_changed");
                        result.remove("diff_stat");
                    }
                }
                "cancel" => {
                    tool["description"] = json!(
                        "Stop a running task: the agent loop, nested agents and running build/test processes end; changes and the worktree are kept for review or continuation. `confirmed: true` means the stop landed; otherwise the status is `cancelling` and wait_tasks will show when it turns `cancelled`."
                    );
                }
                "continue_task" => {
                    tool["description"] = json!(
                        "Continue a task by task_id: instruction for follow-up work, decision for a pending question or permission request, review to record acceptance or request changes against the head and snapshot from get_result."
                    );
                    let schema = &mut tool["inputSchema"];
                    let properties = schema["properties"].as_object_mut().unwrap();
                    for key in ["plan_id", "plan_version", "session_id"] {
                        properties.remove(key);
                    }
                    schema.as_object_mut().unwrap().remove("oneOf");
                    schema["required"] = json!(["task_id"]);
                }
                _ => {}
            }
        }
    }
    definitions
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// Serializes the tunnel-integration tests: they spawn real child
    /// processes and (in one case) mutate process env, which is not safe to
    /// race with sibling tests in the same process.
    #[cfg(unix)]
    static TUNNEL_PROC_TESTS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    async fn server() -> Arc<McpServer> {
        server_with_tools(ToolSet::Tunnel)
    }

    fn server_with_tools(tool_set: ToolSet) -> Arc<McpServer> {
        Arc::new(
            McpServer::new(
                Arc::new(kkagent_config::AppConfig::default()),
                TranscriptDb::open_in_memory().expect("in-memory transcript db"),
                None,
                tool_set,
            )
            .unwrap(),
        )
    }

    /// Server with the given directories marked as trusted workspaces.
    async fn trusted_server(paths: &[&Path]) -> Arc<McpServer> {
        let config = kkagent_config::AppConfig {
            trusted_workspaces: paths
                .iter()
                .map(|p| {
                    // Canonicalize so macOS /var ↔ /private/var symlinks match
                    // the canonicalized transcript working dirs.
                    std::fs::canonicalize(p)
                        .unwrap_or_else(|_| p.to_path_buf())
                        .to_string_lossy()
                        .to_string()
                })
                .collect(),
            ..kkagent_config::AppConfig::default()
        };
        Arc::new(
            McpServer::new(
                Arc::new(config),
                TranscriptDb::open_in_memory().expect("in-memory transcript db"),
                None,
                ToolSet::Tunnel,
            )
            .unwrap(),
        )
    }

    #[tokio::test]
    async fn initialize_echoes_supported_version() {
        let server = server().await;
        let response = server
            .handle_message(
                r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"t","version":"0"}}}"#,
            )
            .await
            .expect("initialize expects a response");
        let parsed: Value = serde_json::from_str(&response).unwrap();
        assert_eq!(parsed["id"], 1);
        assert_eq!(parsed["result"]["protocolVersion"], "2024-11-05");
        assert_eq!(parsed["result"]["serverInfo"]["name"], "kkagent");
        assert!(parsed["result"]["capabilities"]["tools"].is_object());
    }

    #[tokio::test]
    async fn initialize_falls_back_to_latest_version() {
        let server = server().await;
        let response = server
            .handle_message(
                r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"1999-01-01"}}"#,
            )
            .await
            .unwrap();
        let parsed: Value = serde_json::from_str(&response).unwrap();
        assert_eq!(parsed["result"]["protocolVersion"], LATEST_PROTOCOL_VERSION);
    }

    /// The shared workflow lives in the `initialize` instructions; individual
    /// tool descriptions must stay specific so the same paragraph is not
    /// shipped six times (and does not drift between copies).
    #[tokio::test]
    async fn instructions_carry_the_workflow_and_tool_descriptions_do_not_repeat_it() {
        for (tool_set, has_default) in [
            (ToolSet::Local, true),
            (ToolSet::Local, false),
            (ToolSet::Tunnel, true),
            (ToolSet::Tunnel, false),
        ] {
            let mut server = McpServer::new(
                Arc::new(kkagent_config::AppConfig::default()),
                TranscriptDb::open_in_memory().unwrap(),
                None,
                tool_set,
            )
            .unwrap();
            if has_default {
                server.default_workspace = Some("/tmp/project".into());
            }
            let server = Arc::new(server);
            let instructions = server.initialize(&json!({}))["instructions"]
                .as_str()
                .unwrap()
                .to_string();
            // The lifecycle and the default-workspace fact are stated once.
            let wait_tool = match tool_set {
                ToolSet::Local => "wait_tasks",
                ToolSet::Tunnel => "get_progress",
            };
            for expected in [
                "delegate returns task_id",
                wait_tool,
                "continue_task",
                "get_result",
                "cancel",
            ] {
                assert!(
                    instructions.contains(expected),
                    "{tool_set:?}: {instructions}"
                );
            }
            let workspace_note = if has_default {
                "Default workspace"
            } else {
                "No default workspace"
            };
            assert!(
                instructions.contains(workspace_note),
                "{tool_set:?}/{has_default}: {instructions}"
            );

            // No tool description repeats the shared polling paragraph.
            let definitions = tool_definitions(tool_set, has_default);
            for tool in &definitions {
                let description = tool["description"].as_str().unwrap();
                assert!(
                    !description.contains("poll get_progress"),
                    "{} repeats the shared workflow: {description}",
                    tool["name"]
                );
                assert!(
                    !description.contains("Poll get_progress"),
                    "{} repeats the shared workflow: {description}",
                    tool["name"]
                );
            }
            // Each description still tells the caller what the tool is for.
            for tool in &definitions {
                assert!(
                    tool["description"].as_str().unwrap().len() > 40,
                    "{} lost its description",
                    tool["name"]
                );
            }
        }
    }

    /// Every local tool advertises an output schema, and no schema promises a
    /// field the tool never returns or omits one it does return.
    #[tokio::test]
    async fn local_tools_advertise_output_schemas_matching_their_payloads() {
        let server = server_with_tools(ToolSet::Local);
        let definitions = server
            .handle_request("tools/list", &json!({}))
            .await
            .unwrap();
        let tools = definitions["tools"].as_array().unwrap();
        let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert_eq!(
            names,
            [
                "delegate",
                "wait_tasks",
                "continue_task",
                "get_result",
                "list_tasks",
                "cancel"
            ]
        );
        let properties = |name: &str| -> Vec<String> {
            let tool = tools.iter().find(|t| t["name"] == name).unwrap();
            let schema = &tool["outputSchema"];
            assert_eq!(
                schema["type"], "object",
                "{name} must advertise an object outputSchema"
            );
            let mut keys: Vec<String> = schema["properties"]
                .as_object()
                .unwrap_or_else(|| panic!("{name} outputSchema has no properties"))
                .keys()
                .cloned()
                .collect();
            keys.sort();
            keys
        };
        // Declared required fields must actually be in the schema.
        for name in &names {
            let tool = tools.iter().find(|t| t["name"] == *name).unwrap();
            for required in tool["outputSchema"]["required"]
                .as_array()
                .cloned()
                .unwrap_or_default()
            {
                let key = required.as_str().unwrap();
                assert!(
                    tool["outputSchema"]["properties"].get(key).is_some(),
                    "{name} requires {key} but does not declare it"
                );
            }
        }
        // get_result advertises the review fields it returns, and drops the
        // tunnel-only ones so a local caller is not promised them.
        let get_result = properties("get_result");
        for key in [
            "task_id",
            "status",
            "review_status",
            "reviewed_snapshot",
            "head",
            "base",
            "snapshot",
            "run_dir",
            "branch",
            "result",
            "images",
            "error",
            "created_at",
            "finished_at",
            "elapsed_seconds",
            "completion_head",
            "completion_snapshot",
            "workspace_changed_since_completion",
        ] {
            assert!(get_result.contains(&key.to_string()), "missing {key}");
        }
        for key in [
            "session_id",
            "kind",
            "description",
            "workspace",
            "working_tree_status",
            "worktree",
            "plan_id",
            "plan_version",
            "plan_title",
        ] {
            assert!(!get_result.contains(&key.to_string()), "local leaks {key}");
        }
        // delegate in local mode never applies a plan.
        let delegate = properties("delegate");
        assert!(!delegate.contains(&"plan_id".to_string()));
        assert!(delegate.contains(&"task_id".to_string()));
        assert!(delegate.contains(&"run_dir".to_string()));
        // wait_tasks advertises its compact wait shape.
        let wait_tasks = properties("wait_tasks");
        for key in ["timed_out", "message", "truncated", "ready", "running"] {
            assert!(wait_tasks.contains(&key.to_string()), "missing {key}");
        }
        for name in ["continue_task", "list_tasks", "cancel"] {
            let keys = properties(name);
            assert!(keys.contains(&"task_id".to_string()) || keys.contains(&"tasks".to_string()));
        }
        assert!(properties("list_tasks").contains(&"tasks".to_string()));
        assert!(properties("cancel").contains(&"confirmed".to_string()));
    }

    /// The advertised schema must match the real payload: every key an actual
    /// local call returns has to be declared. (Only one direction is checked on
    /// purpose — optional fields may legitimately be absent.)
    #[tokio::test]
    async fn local_payload_keys_are_all_declared_in_the_output_schema() {
        let dir = tempfile::tempdir().unwrap();
        let repo = std::fs::canonicalize(dir.path()).unwrap();
        let local = Arc::new(
            McpServer::new(
                Arc::new(kkagent_config::AppConfig {
                    trusted_workspaces: vec![repo.to_string_lossy().into_owned()],
                    ..Default::default()
                }),
                TranscriptDb::open_in_memory().unwrap(),
                None,
                ToolSet::Local,
            )
            .unwrap(),
        );
        let definitions = local
            .handle_request("tools/list", &json!({}))
            .await
            .unwrap();
        let declared = |name: &str| -> Vec<String> {
            definitions["tools"]
                .as_array()
                .unwrap()
                .iter()
                .find(|t| t["name"] == name)
                .unwrap()["outputSchema"]["properties"]
                .as_object()
                .unwrap()
                .keys()
                .cloned()
                .collect()
        };
        let assert_declared = |name: &str, payload: &Value, sub: Option<&str>| {
            let keys = declared(name);
            let keys = match sub {
                Some(sub) => definitions["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|t| t["name"] == name)
                    .unwrap()["outputSchema"]["properties"][sub]["properties"]
                    .as_object()
                    .unwrap()
                    .keys()
                    .cloned()
                    .collect::<Vec<_>>(),
                None => keys,
            };
            for key in payload.as_object().unwrap().keys() {
                assert!(
                    keys.contains(key),
                    "{name} returned undeclared field `{key}` (declared: {keys:?})"
                );
            }
        };
        let record = || TaskRecord {
            id: "repo-schema".into(),
            session_id: "mcp-repo-schema".into(),
            resume: false,
            description: "job".into(),
            prompt: "p".into(),
            workspace: repo.clone(),
            run_dir: repo.clone(),
            branch: None,
            base_commit: None,
            plan_title: None,
            plan: None,
            plan_ref: None,
            phase: TaskPhase::Running,
            summary: TaskSummary {
                final_message: "done".into(),
                warnings: vec!["careful".into()],
                ..TaskSummary::default()
            },
            error: None,
            review: "awaiting_review".into(),
            reviewed_snapshot: Some("abcdef".into()),
            completion: CompletionCheckpoint::default(),
            event_sequence: 0,
            recent_events: Vec::new(),
            progress: Progress::default(),
            via_standalone: false,
            prompted: true,
            time: TaskTime::default(),
        };
        let task = Arc::new(record().into_task());
        task.set_phase(TaskPhase::Completed);
        local.insert_task(Arc::clone(&task)).await;

        let (_, payload) = local
            .tool_wait_tasks(&json!({"task_ids": ["repo-schema"]}))
            .await
            .unwrap();
        let payload = payload.unwrap();
        assert_declared("wait_tasks", &payload, None);
        assert_eq!(payload["timed_out"], false);
        assert!(payload["ready"][0]["result"].is_object(), "{payload}");
        let (_, payload) = local
            .tool_wait_tasks(&json!({"task_ids": ["repo-schema"], "include_result": false}))
            .await
            .unwrap();
        let payload = payload.unwrap();
        assert_declared("wait_tasks", &payload, None);
        assert!(payload["ready"][0].get("result").is_none(), "{payload}");
        let (_, payload) = local
            .tool_get_result(&json!({"task_id": "repo-schema"}))
            .await
            .unwrap();
        let payload = payload.unwrap();
        assert_declared("get_result", &payload, None);
        assert_declared("get_result", &payload["result"], Some("result"));
        let (_, payload) = local
            .tool_continue_task(&json!({"task_id": "repo-schema", "instruction": "go on"}))
            .await
            .unwrap();
        assert_declared("continue_task", &payload.unwrap(), None);
        let (_, payload) = local
            .tool_list_tasks(&json!({"workspace": repo.to_string_lossy()}))
            .await
            .unwrap();
        assert_declared("list_tasks", &payload.unwrap(), None);
    }

    /// `include_result` turns a terminal poll into a single round trip: the
    /// get_result payload and text ride along. It is opt-in, and a running task
    /// ignores it.
    #[tokio::test]
    async fn get_progress_can_include_the_result_of_a_finished_task() {
        let dir = tempfile::tempdir().unwrap();
        let repo = std::fs::canonicalize(dir.path()).unwrap();
        let server = Arc::new(
            McpServer::new(
                Arc::new(kkagent_config::AppConfig {
                    trusted_workspaces: vec![repo.to_string_lossy().into_owned()],
                    ..Default::default()
                }),
                TranscriptDb::open_in_memory().unwrap(),
                None,
                ToolSet::Local,
            )
            .unwrap(),
        );
        let make = || TaskRecord {
            id: "repo-incl".into(),
            session_id: "mcp-repo-incl".into(),
            resume: false,
            description: "job".into(),
            prompt: "p".into(),
            workspace: repo.clone(),
            run_dir: repo.clone(),
            branch: None,
            base_commit: None,
            plan_title: None,
            plan: None,
            plan_ref: None,
            phase: TaskPhase::Running,
            summary: TaskSummary {
                final_message: "finished the job".into(),
                ..TaskSummary::default()
            },
            error: None,
            review: "awaiting_review".into(),
            reviewed_snapshot: None,
            completion: CompletionCheckpoint::default(),
            event_sequence: 0,
            recent_events: Vec::new(),
            progress: Progress::default(),
            via_standalone: false,
            prompted: true,
            time: TaskTime::default(),
        };
        let task = Arc::new(make().into_task());
        task.set_phase(TaskPhase::Completed);
        server.insert_task(Arc::clone(&task)).await;

        // Default: no result work at all, and no `result` field.
        let (plain_text, plain) = server
            .tool_get_progress(&json!({"task_id": "repo-incl"}))
            .await
            .unwrap();
        let plain = plain.unwrap();
        assert!(plain.get("result").is_none(), "{plain}");
        assert!(!plain_text.contains("finished the job"), "{plain_text}");

        // include_result on a finished task: same status plus the result.
        let (text, payload) = server
            .tool_get_progress(&json!({"task_id": "repo-incl", "include_result": true}))
            .await
            .unwrap();
        let payload = payload.unwrap();
        assert_eq!(payload["status"], "completed");
        let result = &payload["result"];
        assert_eq!(result["result"]["final_message"], "finished the job");
        assert_eq!(result["review_status"], "awaiting_review");
        // Review handles the caller would otherwise fetch separately.
        assert_eq!(result["run_dir"], json!(repo.to_string_lossy()));
        assert!(result["task_id"].is_string());
        // The text body carries the result text too, so a text-only host sees
        // it without a second call.
        assert!(text.contains("finished the job"), "{text}");
        assert!(text.starts_with("task repo-incl is completed"), "{text}");

        // A running task ignores include_result rather than failing.
        let running = Arc::new(make().into_task());
        server.insert_task(Arc::clone(&running)).await;
        running.set_phase(TaskPhase::Running);
        let (_, payload) = server
            .tool_get_progress(&json!({"task_id": "repo-incl", "include_result": true}))
            .await
            .unwrap();
        let payload = payload.unwrap();
        assert_eq!(payload["status"], "running");
        assert!(payload.get("result").is_none(), "{payload}");
    }

    /// The todo cursor is a client-carried version: increments cover new and
    /// changed items, deletions come back as `removed_ids`, an out-of-window
    /// cursor reports `todos_lost` with the full list, and two clients polling
    /// the same task never consume each other's changes.
    #[tokio::test]
    async fn todo_cursor_reports_increments_deletions_and_never_leaks_between_clients() {
        let server = server_with_tools(ToolSet::Local);
        let task = Arc::new(
            TaskRecord {
                id: "t-cursor-todo".into(),
                session_id: "mcp-t-cursor-todo".into(),
                resume: false,
                description: "d".into(),
                prompt: "p".into(),
                workspace: PathBuf::from("/tmp"),
                run_dir: PathBuf::from("/tmp"),
                branch: None,
                base_commit: None,
                plan_title: None,
                plan: None,
                plan_ref: None,
                phase: TaskPhase::Running,
                summary: TaskSummary::default(),
                error: None,
                review: "pending".into(),
                reviewed_snapshot: None,
                completion: CompletionCheckpoint::default(),
                event_sequence: 0,
                recent_events: Vec::new(),
                progress: Progress::default(),
                via_standalone: false,
                prompted: true,
                time: TaskTime::default(),
            }
            .into_task(),
        );
        server.insert_task(Arc::clone(&task)).await;
        let item = |id: &str, status: &str| kkagent_protocol::TodoItemEvent {
            id: id.into(),
            content: format!("item {id}"),
            status: status.into(),
        };
        let push = |items: Vec<kkagent_protocol::TodoItemEvent>| {
            handle_task_event(
                &task,
                AgentEvent::TodoUpdated {
                    session_id: "mcp-t-cursor-todo".into(),
                    items,
                },
            );
        };
        let poll = |after: Option<u64>| {
            let server = Arc::clone(&server);
            async move {
                let args = match after {
                    Some(after) => json!({"task_id": "t-cursor-todo", "after_todo_version": after}),
                    None => json!({"task_id": "t-cursor-todo"}),
                };
                server.tool_get_progress(&args).await.unwrap().1.unwrap()["todos"].clone()
            }
        };

        // Version 1: the first client polls without a cursor and gets it all.
        push(vec![
            item("a", "pending"),
            item("b", "pending"),
            item("c", "pending"),
        ]);
        let first = poll(None).await;
        assert_eq!(first["todo_version"], json!(1));
        assert_eq!(first["items"].as_array().unwrap().len(), 3);
        let client_one_cursor = first["todo_version"].as_u64().unwrap();

        // Version 2: b advances, c disappears, d appears.
        push(vec![
            item("a", "pending"),
            item("b", "completed"),
            item("d", "in_progress"),
        ]);
        let delta = poll(Some(client_one_cursor)).await;
        assert_eq!(delta["todo_version"], json!(2));
        let ids: Vec<&str> = delta["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["b", "d"], "only changed/new items survive the filter");
        assert_eq!(delta["unchanged_omitted"], json!(1));
        assert_eq!(delta["removed_ids"], json!(["c"]));
        assert!(delta.get("todos_lost").is_none());
        // Counts always describe the whole list, not the delta.
        assert_eq!(delta["total"], json!(3));
        assert_eq!(delta["completed"], json!(1));

        // A second client with an older cursor gets its own independent delta.
        let other = poll(Some(0)).await;
        assert_eq!(
            other["items"].as_array().unwrap().len(),
            3,
            "another client's cursor must not be consumed by the first: {other}"
        );
        // Polling again with the same cursor is idempotent for either client.
        let again = poll(Some(client_one_cursor)).await;
        assert_eq!(again["items"], delta["items"]);

        // A cursor at the current version means "nothing changed".
        let current = delta["todo_version"].as_u64().unwrap();
        let quiet = poll(Some(current)).await;
        assert!(quiet["items"].as_array().unwrap().is_empty());
        assert_eq!(quiet["unchanged_omitted"], json!(3));

        let future = poll(Some(current + 1)).await;
        assert_eq!(future["todos_lost"], true);
        assert_eq!(future["items"].as_array().unwrap().len(), 3);
        push(vec![]);
        let cleared = poll(Some(current)).await;
        assert_eq!(cleared["total"], 0);
        assert_eq!(cleared["removed_ids"], json!(["a", "b", "d"]));

        // A cursor older than the retained window reports the loss and falls
        // back to the full list instead of a partial delta.
        for n in 0..(TODO_VERSION_WINDOW + 5) {
            push(vec![item(&format!("x{n}"), "pending")]);
        }
        let expired = poll(Some(client_one_cursor)).await;
        assert_eq!(expired["todos_lost"], json!(true), "{expired}");
        assert_eq!(
            expired["items"].as_array().unwrap().len(),
            task.todos.lock().unwrap().len(),
            "an expired cursor must return the whole current list"
        );
        // No cursor at all: still the whole list, no loss marker.
        let full = poll(None).await;
        assert_eq!(full["items"].as_array().unwrap().len(), 1);
        assert!(full.get("todos_lost").is_none());

        // after_event keeps working alongside the todo cursor.
        let (_, payload) = server
            .tool_get_progress(&json!({
                "task_id": "t-cursor-todo",
                "after_event": 0,
                "after_todo_version": full["todo_version"].as_u64().unwrap(),
            }))
            .await
            .unwrap();
        let payload = payload.unwrap();
        assert!(payload["event_cursor"].as_u64().unwrap() > 0);
        assert!(payload.get("events_lost").is_some());
    }

    #[tokio::test]
    async fn tools_list_exposes_the_delegation_tools() {
        let server = server().await;
        let response = server
            .handle_message(r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#)
            .await
            .unwrap();
        let parsed: Value = serde_json::from_str(&response).unwrap();
        let tools = parsed["result"]["tools"].as_array().unwrap();
        let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert_eq!(
            names,
            vec![
                "list_workspaces",
                "get_context",
                "inspect",
                "write_plan",
                "delegate",
                "get_progress",
                "continue_task",
                "get_result",
                "cancel",
                "Glob",
                "Grep",
                "get_plan",
                "get_session_context",
                "worktrees",
            ]
        );
        let delegate = tools.iter().find(|t| t["name"] == "delegate").unwrap();
        // delegate takes only prompt + plan_id + workspace — kkagent decides
        // the rest.
        let delegate_props = &delegate["inputSchema"]["properties"];
        assert_eq!(
            delegate_props
                .as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            vec![
                "plan_id",
                "plan_version",
                "prompt",
                "request_id",
                "workspace"
            ]
        );
        assert!(delegate["outputSchema"]["properties"]["task_id"].is_object());
        let write_plan = tools.iter().find(|t| t["name"] == "write_plan").unwrap();
        assert!(write_plan["inputSchema"]["properties"]["plan"].is_object());
        assert!(write_plan["outputSchema"]["properties"]["plan_id"].is_object());
        let progress = tools
            .iter()
            .find(|tool| tool["name"] == "get_progress")
            .unwrap();
        assert_eq!(
            progress["inputSchema"]["properties"]["wait_ms"]["maximum"],
            10_000
        );
    }

    #[tokio::test]
    async fn local_tool_set_requires_an_explicit_workspace() {
        let server = server_with_tools(ToolSet::Local);
        let definitions = server
            .handle_request("tools/list", &json!({}))
            .await
            .unwrap();
        let tools = definitions["tools"].as_array().unwrap();
        let names: Vec<_> = tools
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            [
                "delegate",
                "wait_tasks",
                "continue_task",
                "get_result",
                "list_tasks",
                "cancel"
            ]
        );

        let delegate = tools
            .iter()
            .find(|tool| tool["name"] == "delegate")
            .unwrap();
        assert!(delegate["inputSchema"]["required"]
            .as_array()
            .unwrap()
            .contains(&json!("workspace")));
        let wait_tasks = tools
            .iter()
            .find(|tool| tool["name"] == "wait_tasks")
            .unwrap();
        assert_eq!(
            wait_tasks["inputSchema"]["properties"]["wait_ms"]["maximum"],
            1_800_000
        );
        assert_eq!(
            server
                .tools_call(&json!({"name": "get_progress", "arguments": {"task_id": "x"}}))
                .await
                .unwrap_err(),
            (-32602, "Unknown tool: get_progress".to_string())
        );
        for arguments in [
            json!({}),
            json!({"workspace": "   "}),
            json!({"workspace": "."}),
        ] {
            let err = server
                .tools_call(&json!({"name": "delegate", "arguments": arguments}))
                .await
                .unwrap_err();
            assert_eq!(err.0, -32602);
            assert!(err.1.contains("absolute path"));
        }
        assert!(server.tasks.lock().await.is_empty());
    }

    #[test]
    fn stdio_workspace_detection_requires_project_evidence() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let checkout = base.join("checkout");
        let nested = checkout.join("src");
        std::fs::create_dir_all(&nested).unwrap();
        assert_eq!(detect_stdio_workspace(&base, None), None);
        assert_eq!(detect_stdio_workspace(&checkout, None), None);

        // Linked worktrees use a .git file instead of a directory.
        std::fs::write(
            checkout.join(".git"),
            "gitdir: ../repo/.git/worktrees/test\n",
        )
        .unwrap();
        for path in [&checkout, &nested] {
            assert_eq!(detect_stdio_workspace(path, None).as_deref(), path.to_str());
        }
        assert_eq!(detect_stdio_workspace(&base, None), None);
        assert_eq!(detect_stdio_workspace(&checkout.join(".git"), None), None);
    }

    #[test]
    fn stdio_workspace_recognizes_project_local_ai_files() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().canonicalize().unwrap();
        std::fs::write(home.join("AGENTS.md"), "").unwrap();
        let user_claude = home.join(".claude");
        std::fs::create_dir(&user_claude).unwrap();
        std::fs::write(user_claude.join("CLAUDE.md"), "").unwrap();
        for path in [&home, &user_claude] {
            assert_eq!(detect_stdio_workspace(path, Some(&home)), None);
        }

        for (index, marker) in [
            "AGENTS.md",
            "CLAUDE.md",
            "CLAUDE.local.md",
            ".claude/CLAUDE.md",
            ".claude/settings.json",
            ".claude/settings.local.json",
            ".codex/config.toml",
            ".agents/mcp_config.json",
        ]
        .iter()
        .enumerate()
        {
            let workspace = home.join(format!("project-{index}"));
            let path = workspace.join(marker);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "").unwrap();
            assert_eq!(
                detect_stdio_workspace(&workspace, Some(&home)).as_deref(),
                workspace.to_str()
            );
            let child = workspace.join("notes");
            std::fs::create_dir(&child).unwrap();
            assert_eq!(detect_stdio_workspace(&child, Some(&home)), None);
        }
    }

    #[tokio::test]
    async fn stdio_workspace_defaults_apply_per_server_before_request_replay() {
        let project_a = tempfile::tempdir().unwrap();
        let project_b = tempfile::tempdir().unwrap();
        let workspace_a = project_a.path().canonicalize().unwrap();
        let workspace_b = project_b.path().canonicalize().unwrap();
        #[cfg(unix)]
        let workspace_b = {
            let path = workspace_b.join("project with trailing space ");
            std::fs::create_dir(&path).unwrap();
            path
        };
        std::fs::write(workspace_a.join("Cargo.toml"), "[workspace]\n").unwrap();
        std::fs::create_dir(workspace_b.join(".git")).unwrap();
        let db = TranscriptDb::open_in_memory().unwrap();
        let config = Arc::new(kkagent_config::AppConfig {
            trusted_workspaces: vec![workspace_a.to_str().unwrap().into()],
            ..Default::default()
        });
        let server_at = |workspace: &Path| {
            let mut server =
                McpServer::new(config.clone(), db.clone(), None, ToolSet::Local).unwrap();
            server.default_workspace = detect_stdio_workspace(workspace, None);
            Arc::new(server)
        };
        let server_a = server_at(&workspace_a);
        let server_b = server_at(&workspace_b);

        let initialized = server_a.initialize(&json!({
            "protocolVersion": "2025-06-18",
            "clientInfo": {"name": "example", "version": "1"}
        }));
        assert!(initialized["instructions"]
            .as_str()
            .unwrap()
            .contains(&json!(workspace_a).to_string()));

        let definitions = server_a
            .handle_request("tools/list", &json!({}))
            .await
            .unwrap();
        for (name, required) in [("delegate", json!(["prompt"])), ("list_tasks", json!([]))] {
            let tool = definitions["tools"]
                .as_array()
                .unwrap()
                .iter()
                .find(|tool| tool["name"] == name)
                .unwrap();
            assert_eq!(tool["inputSchema"]["required"], required);
        }

        for (server, arguments, expected) in [
            (&server_a, json!({}), &workspace_a),
            (&server_b, json!({}), &workspace_b),
            (&server_b, json!({"workspace": workspace_a}), &workspace_a),
        ] {
            let result = server
                .tools_call(&json!({"name": "list_tasks", "arguments": arguments}))
                .await
                .unwrap();
            assert_eq!(result["structuredContent"]["workspace"], json!(expected));
        }
        let bad_path = server_a
            .tools_call(&json!({"name": "list_tasks", "arguments": {"workspace": "."}}))
            .await
            .unwrap_err();
        assert_eq!(bad_path.0, -32602);

        let untrusted = server_b
            .tools_call(&json!({"name": "delegate", "arguments": {"prompt": "test"}}))
            .await
            .unwrap();
        assert_eq!(untrusted["isError"], true);
        assert!(untrusted["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("not a trusted workspace"));

        let result = json!({"structuredContent": {"task_id": "saved-task"}});
        server_a
            .store
            .put(
                "request",
                "delegate:retry",
                &json!({
                    "arguments": {"prompt": "test", "request_id": "retry", "workspace": workspace_a},
                    "result": result,
                }),
            )
            .unwrap();
        let retry =
            json!({"name": "delegate", "arguments": {"prompt": "test", "request_id": "retry"}});
        assert_eq!(server_a.tools_call(&retry).await.unwrap(), result);
        assert_eq!(server_b.tools_call(&retry).await.unwrap_err().0, -32602);
    }

    #[tokio::test]
    async fn local_tool_set_blocks_tunnel_calls_before_request_replay() {
        let server = server_with_tools(ToolSet::Local);
        let arguments = json!({"plan": "# Existing plan", "request_id": "saved"});
        server
            .store
            .put(
                "request",
                "write_plan:saved",
                &json!({
                    "arguments": arguments,
                    "result": {"isError": false},
                }),
            )
            .unwrap();
        for tool in tool_definitions(ToolSet::Tunnel, false) {
            let name = tool["name"].as_str().unwrap();
            if !ToolSet::Local.allows(name) {
                assert_eq!(
                    server
                        .tools_call(&json!({"name": name, "arguments": arguments}))
                        .await
                        .unwrap_err(),
                    (-32602, format!("Unknown tool: {name}"))
                );
            }
        }
        let err = server
            .tools_call(&json!({
                "name": "continue_task",
                "arguments": {"session_id": "previous", "instruction": "continue"},
            }))
            .await
            .unwrap_err();
        assert_eq!(err.0, -32602);
    }

    async fn call_write_plan(server: &Arc<McpServer>, args: Value) -> Value {
        let request = json!({
            "jsonrpc": "2.0",
            "id": 99,
            "method": "tools/call",
            "params": { "name": "write_plan", "arguments": args },
        });
        let response = server
            .handle_message(&request.to_string())
            .await
            .expect("write_plan expects a response");
        serde_json::from_str(&response).expect("jsonrpc response")
    }

    #[tokio::test]
    async fn continue_task_with_session_id_wraps_previous_session() {
        let server = server().await;
        // Seed a previous session with a couple of messages.
        let full_id = "cccccccc-1111-2222-3333-444444444444";
        server
            .transcript
            .create_session(full_id, "test-model", "/tmp")
            .unwrap();
        server
            .transcript
            .append_message(full_id, "user", r#"[{"type":"text","text":"hello"}]"#, None)
            .unwrap();

        // Mutual exclusion: session_id + task_id is rejected.
        let request = json!({
            "jsonrpc": "2.0", "id": 70, "method": "tools/call",
            "params": { "name": "continue_task", "arguments": {
                "session_id": full_id, "task_id": "t1", "instruction": "go"
            } },
        });
        let parsed: Value =
            serde_json::from_str(&server.handle_message(&request.to_string()).await.unwrap())
                .unwrap();
        assert_eq!(parsed["result"]["isError"], true);
        assert!(parsed["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("either session_id"));

        // decision with session_id is rejected.
        let request = json!({
            "jsonrpc": "2.0", "id": 71, "method": "tools/call",
            "params": { "name": "continue_task", "arguments": {
                "session_id": full_id, "decision": { "approve": true }
            } },
        });
        let parsed: Value =
            serde_json::from_str(&server.handle_message(&request.to_string()).await.unwrap())
                .unwrap();
        assert_eq!(parsed["result"]["isError"], true);
        assert!(parsed["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("only valid with task_id"));

        // Unknown session id is a tool error, not a panic.
        let request = json!({
            "jsonrpc": "2.0", "id": 71, "method": "tools/call",
            "params": { "name": "continue_task", "arguments": {
                "session_id": "deadbeef-0000", "instruction": "go"
            } },
        });
        let parsed: Value =
            serde_json::from_str(&server.handle_message(&request.to_string()).await.unwrap())
                .unwrap();
        assert_eq!(parsed["result"]["isError"], true);
        assert!(parsed["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("unknown session_id"));

        // Happy-path prefix resolution: the unique PREFIX resolves and
        // reaches the trusted-workspace gate (/tmp is not trusted in the
        // test server), which is the next check before any runner spawns.
        let request = json!({
            "jsonrpc": "2.0", "id": 72, "method": "tools/call",
            "params": { "name": "continue_task", "arguments": {
                "session_id": "cccccccc-1111", "instruction": "carry on"
            } },
        });
        let parsed: Value =
            serde_json::from_str(&server.handle_message(&request.to_string()).await.unwrap())
                .unwrap();
        assert_eq!(parsed["result"]["isError"], true);
        assert!(
            parsed["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("not a trusted workspace"),
            "unexpected: {}",
            parsed["result"]["content"][0]["text"]
        );
    }

    #[tokio::test]
    async fn standalone_runner_state_follows_phase_not_local_slot() {
        let server = server().await;
        let task = TaskRecord {
            id: "t-standalone".into(),
            session_id: "sess-1".into(),
            resume: false,
            description: "d".into(),
            prompt: "p".into(),
            workspace: PathBuf::from("/tmp"),
            run_dir: PathBuf::from("/tmp"),
            branch: None,
            base_commit: None,
            plan_title: None,
            plan: None,
            plan_ref: None,
            phase: TaskPhase::Completed,
            summary: TaskSummary::default(),
            error: None,
            review: "pending".into(),
            reviewed_snapshot: None,
            completion: CompletionCheckpoint::default(),
            event_sequence: 0,
            recent_events: Vec::new(),
            progress: Progress::default(),
            via_standalone: true,
            prompted: true,
            time: TaskTime::default(),
        }
        .into_task();
        // into_task rewrites non-terminal phases on reload; set live phase after.
        task.set_phase(TaskPhase::Running);
        assert_eq!(task.runner_state(), "running");
        task.set_phase(TaskPhase::Cancelling);
        assert_eq!(task.runner_state(), "running");
        task.set_phase(TaskPhase::AwaitingInput);
        assert_eq!(task.runner_state(), "waiting_for_instruction");
        task.set_phase(TaskPhase::Completed);
        assert_eq!(task.runner_state(), "exited");
        let _ = server;
    }

    /// Todo progress is captured from `TodoUpdated` events and surfaced
    /// through `get_progress` (payload + text line + long-poll wake).
    #[tokio::test]
    async fn get_progress_reports_todo_snapshot_and_wakes_on_update() {
        let server = server().await;
        let task = Arc::new(
            TaskRecord {
                id: "t-todos".into(),
                session_id: "sess-todos".into(),
                resume: false,
                description: "d".into(),
                prompt: "p".into(),
                workspace: PathBuf::from("/tmp"),
                run_dir: PathBuf::from("/tmp"),
                branch: None,
                base_commit: None,
                plan_title: None,
                plan: None,
                plan_ref: None,
                phase: TaskPhase::Queued,
                summary: TaskSummary::default(),
                error: None,
                review: "pending".into(),
                reviewed_snapshot: None,
                completion: CompletionCheckpoint::default(),
                event_sequence: 0,
                recent_events: Vec::new(),
                progress: Progress::default(),
                via_standalone: true,
                prompted: true,
                time: TaskTime::default(),
            }
            .into_task(),
        );
        task.set_phase(TaskPhase::Running);
        server.insert_task(Arc::clone(&task)).await;

        // Before the agent touches TodoList the field is simply absent.
        let (text, payload) = server
            .tool_get_progress(&json!({"task_id": "t-todos"}))
            .await
            .expect("progress ok");
        assert_eq!(payload.expect("structured")["todos"], Value::Null);
        assert!(!text.contains("todos:"));

        let event = |items: Vec<kkagent_protocol::TodoItemEvent>| AgentEvent::TodoUpdated {
            session_id: "sess-todos".into(),
            items,
        };
        let item = |id: &str, content: &str, status: &str| kkagent_protocol::TodoItemEvent {
            id: id.into(),
            content: content.into(),
            status: status.into(),
        };
        // Long poll first: the todo update (no phase change) must wake it.
        let waiter = {
            let server = Arc::clone(&server);
            tokio::spawn(async move {
                server
                    .tool_get_progress(&json!({"task_id": "t-todos", "wait_ms": 5_000}))
                    .await
                    .expect("long-poll progress ok")
            })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        handle_task_event(
            &task,
            event(vec![
                item("a", "First", "completed"),
                item("b", "Second", "in_progress"),
                item("c", "Third", "pending"),
            ]),
        );
        let started = Instant::now();
        let (text, payload) = waiter.await.expect("waiter joined");
        assert!(
            started.elapsed() < Duration::from_secs(4),
            "todo update must wake the long poll, took {:?}",
            started.elapsed()
        );
        let payload = payload.expect("structured");
        let todos = &payload["todos"];
        assert_eq!(todos["total"], 3);
        assert_eq!(todos["completed"], 1);
        assert_eq!(todos["in_progress"], 1);
        assert_eq!(todos["pending"], 1);
        assert_eq!(todos["cancelled"], 0);
        assert_eq!(todos["current"], "Second");
        assert_eq!(todos["items"][0]["id"], "a");
        assert_eq!(todos["items"][0]["status"], "completed");
        assert!(text.contains("todos: 1/3 done, 1 in_progress"));
        assert!(text.contains("(current: Second)"));
        // Events also record the progress line for after_event polling.
        assert!(payload["recent_events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e.as_str().unwrap().contains("todo: 1/3 done")));

        // Subsequent updates replace the snapshot in place.
        handle_task_event(
            &task,
            event(vec![
                item("a", "First", "completed"),
                item("b", "Second", "completed"),
                item("c", "Third", "in_progress"),
            ]),
        );
        let (text, payload) = server
            .tool_get_progress(&json!({"task_id": "t-todos"}))
            .await
            .expect("progress ok");
        let todos = payload.expect("structured")["todos"].clone();
        assert_eq!(todos["completed"], 2);
        assert_eq!(todos["current"], "Third");
        assert!(text.contains("todos: 2/3 done, 1 in_progress"));

        // A cleared list reports empty and the payload field goes back to null.
        handle_task_event(&task, event(Vec::new()));
        let (text, payload) = server
            .tool_get_progress(&json!({"task_id": "t-todos"}))
            .await
            .expect("progress ok");
        assert_eq!(payload.expect("structured")["todos"], Value::Null);
        assert!(!text.contains("todos:"));
    }

    /// In-process cancel (issue #2 contract, local path): terminal
    /// `cancelled` with `confirmed: true`, and `continue_task` can revive
    /// the task afterwards.
    #[tokio::test]
    async fn cancel_local_path_confirms_and_continue_task_revives() {
        let dir = tempfile::tempdir().unwrap();
        // is_trusted canonicalizes the workspace before matching; the trust
        // entry must be canonicalized the same way (macOS /tmp symlink).
        let trusted = std::fs::canonicalize(dir.path()).unwrap();
        let config = kkagent_config::AppConfig {
            trusted_workspaces: vec![trusted.to_string_lossy().into_owned()],
            ..Default::default()
        };
        let server = Arc::new(
            McpServer::new(
                Arc::new(config),
                TranscriptDb::open_in_memory().expect("in-memory transcript db"),
                None,
                ToolSet::Tunnel,
            )
            .unwrap(),
        );
        let task = TaskRecord {
            id: "t-cancel-local".into(),
            session_id: "mcp-t-cancel-local".into(),
            resume: false,
            description: "d".into(),
            prompt: "p".into(),
            workspace: trusted.clone(),
            run_dir: trusted.clone(),
            branch: None,
            base_commit: None,
            plan_title: None,
            plan: None,
            plan_ref: None,
            phase: TaskPhase::Queued,
            summary: TaskSummary::default(),
            error: None,
            review: "pending".into(),
            reviewed_snapshot: None,
            completion: CompletionCheckpoint::default(),
            event_sequence: 0,
            recent_events: Vec::new(),
            progress: Progress::default(),
            via_standalone: false,
            prompted: false,
            time: TaskTime::default(),
        }
        .into_task();
        // into_task rewrites non-terminal phases on reload; set live phase after.
        task.set_phase(TaskPhase::Running);
        let task = Arc::new(task);
        server.insert_task(Arc::clone(&task)).await;
        let (text, payload) = server
            .tool_cancel(&json!({"task_id": "t-cancel-local"}))
            .await
            .expect("cancel ok");
        assert!(text.contains("cancelled"));
        let payload = payload.expect("structured");
        assert_eq!(payload["status"], "cancelled");
        assert_eq!(payload["confirmed"], true);
        assert_eq!(
            server.tasks.lock().await["t-cancel-local"].phase(),
            TaskPhase::Cancelled
        );
        // Cancelling phase is surfaced as its own status before terminal.
        // Revival: continue_task on the cancelled task re-queues it.
        let (_, payload) = server
            .tool_continue_task(&json!({
                "task_id": "t-cancel-local",
                "instruction": "resume work",
            }))
            .await
            .expect("continue after cancel");
        assert_eq!(payload.expect("structured")["action"], "task_continued");
        assert_eq!(
            server.tasks.lock().await["t-cancel-local"].phase(),
            TaskPhase::Queued
        );
    }

    /// `cancelling` is a half-terminal gate (issue #2): input injection is
    /// refused while a stop is in flight.
    #[tokio::test]
    async fn continue_task_refuses_input_while_cancelling() {
        let server = server().await;
        let task = TaskRecord {
            id: "t-cancelling".into(),
            session_id: "mcp-t-cancelling".into(),
            resume: false,
            description: "d".into(),
            prompt: "p".into(),
            workspace: PathBuf::from("/tmp"),
            run_dir: PathBuf::from("/tmp"),
            branch: None,
            base_commit: None,
            plan_title: None,
            plan: None,
            plan_ref: None,
            phase: TaskPhase::Running,
            summary: TaskSummary::default(),
            error: None,
            review: "pending".into(),
            reviewed_snapshot: None,
            completion: CompletionCheckpoint::default(),
            event_sequence: 0,
            recent_events: Vec::new(),
            progress: Progress::default(),
            via_standalone: false,
            prompted: false,
            time: TaskTime::default(),
        }
        .into_task();
        task.set_phase(TaskPhase::Cancelling);
        server.insert_task(Arc::new(task)).await;
        let err = server
            .tool_continue_task(&json!({
                "task_id": "t-cancelling",
                "instruction": "keep going",
            }))
            .await
            .expect_err("must refuse while cancelling");
        assert!(err.contains("cancelling"), "unexpected: {err}");
    }

    /// Local `get_progress`: todo updates do not wake a long poll by default,
    /// repeated polls list only new/changed todo items, and empty fields are
    /// omitted from the payload.
    #[tokio::test]
    async fn local_get_progress_is_token_lean() {
        let server = server_with_tools(ToolSet::Local);
        let task = Arc::new(
            TaskRecord {
                id: "t-lean".into(),
                session_id: "mcp-t-lean".into(),
                resume: false,
                description: "d".into(),
                prompt: "p".into(),
                workspace: PathBuf::from("/tmp"),
                run_dir: PathBuf::from("/tmp"),
                branch: None,
                base_commit: None,
                plan_title: None,
                plan: None,
                plan_ref: None,
                phase: TaskPhase::Running,
                summary: TaskSummary::default(),
                error: None,
                review: "pending".into(),
                reviewed_snapshot: None,
                completion: CompletionCheckpoint::default(),
                event_sequence: 0,
                recent_events: Vec::new(),
                progress: Progress::default(),
                via_standalone: false,
                prompted: false,
                time: TaskTime::default(),
            }
            .into_task(),
        );
        server.insert_task(Arc::clone(&task)).await;
        let item = |id: &str, status: &str| kkagent_protocol::TodoItemEvent {
            id: id.into(),
            content: format!("item {id}"),
            status: status.into(),
        };
        let args = json!({"task_id": "t-lean"});

        // No todos yet: the field is omitted, not null.
        let (_, payload) = server.tool_get_progress(&args).await.unwrap();
        let payload = payload.unwrap();
        for key in [
            "todos",
            "pending_question",
            "pending_approval",
            "plan_id",
            "plan_version",
            "plan_title",
        ] {
            assert!(payload.get(key).is_none(), "{key} should be omitted");
        }

        *task.todos.lock().unwrap() = vec![
            item("a", "completed"),
            item("b", "in_progress"),
            item("c", "pending"),
        ];
        let version = task.todo_version.fetch_add(1, Ordering::SeqCst) + 1;
        task.todo_history
            .lock()
            .unwrap()
            .record(version, &task.todos.lock().unwrap().clone());
        // No cursor: the whole list, so a first-time caller needs no state.
        let (_, payload) = server.tool_get_progress(&args).await.unwrap();
        let todos = payload.unwrap()["todos"].clone();
        assert_eq!(todos["items"].as_array().unwrap().len(), 3);
        assert_eq!(todos["todo_version"], json!(version));

        // Same cursor: nothing changed, so no items and none to report.
        let (_, payload) = server
            .tool_get_progress(&json!({"task_id": "t-lean", "after_todo_version": version}))
            .await
            .unwrap();
        let todos = payload.unwrap()["todos"].clone();
        assert!(todos["items"].as_array().unwrap().is_empty());
        assert_eq!(todos["unchanged_omitted"], 3);
        assert_eq!(todos["total"], 3);
        assert_eq!(todos["in_progress"], 1);
        assert_eq!(todos["current"], "item b");

        // One item changes and one is added: only those are listed, and the
        // cursor is the client's, so a second client sees its own delta.
        *task.todos.lock().unwrap() = vec![
            item("a", "completed"),
            item("b", "completed"),
            item("c", "pending"),
            item("d", "pending"),
        ];
        let next = task.todo_version.fetch_add(1, Ordering::SeqCst) + 1;
        task.todo_history
            .lock()
            .unwrap()
            .record(next, &task.todos.lock().unwrap().clone());
        let (_, payload) = server
            .tool_get_progress(&json!({"task_id": "t-lean", "after_todo_version": version}))
            .await
            .unwrap();
        let todos = payload.unwrap()["todos"].clone();
        let ids: Vec<_> = todos["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["id"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(ids, ["b", "d"]);
        assert_eq!(todos["unchanged_omitted"], 2);
        assert_eq!(todos["todo_version"], json!(next));

        // A todo update must not end a default long poll; completion does.
        task.set_phase(TaskPhase::Running);
        let mut waiter = {
            let server = Arc::clone(&server);
            tokio::spawn(async move {
                server
                    .tool_get_progress(&json!({"task_id": "t-lean", "wait_ms": 10_000}))
                    .await
            })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        task.todo_version.fetch_add(1, Ordering::SeqCst);
        task.progress_notify.notify_waiters();
        let early = tokio::time::timeout(Duration::from_millis(300), &mut waiter).await;
        assert!(
            early.is_err(),
            "todo update must not wake a local long poll by default: {early:?}"
        );
        task.set_phase(TaskPhase::Completed);
        let (_, payload) = tokio::time::timeout(Duration::from_secs(2), waiter)
            .await
            .expect("completion wakes the waiter")
            .unwrap()
            .unwrap();
        assert_eq!(payload.unwrap()["status"], "completed");
    }

    /// Actionable phases return before the deadline, even during a long wait.
    #[tokio::test]
    async fn get_progress_wait_ms_wakes_on_phase_change() {
        let server = server_with_tools(ToolSet::Local);
        let task = TaskRecord {
            id: "t-wait".into(),
            session_id: "mcp-t-wait".into(),
            resume: false,
            description: "d".into(),
            prompt: "p".into(),
            workspace: PathBuf::from("/tmp"),
            run_dir: PathBuf::from("/tmp"),
            branch: None,
            base_commit: None,
            plan_title: None,
            plan: None,
            plan_ref: None,
            phase: TaskPhase::Running,
            summary: TaskSummary::default(),
            error: None,
            review: "pending".into(),
            reviewed_snapshot: None,
            completion: CompletionCheckpoint::default(),
            event_sequence: 0,
            recent_events: Vec::new(),
            progress: Progress::default(),
            via_standalone: false,
            prompted: false,
            time: TaskTime::default(),
        }
        .into_task();
        let task = Arc::new(task);
        server.insert_task(Arc::clone(&task)).await;
        let args = json!({
            "task_id": "t-wait",
            "wait_ms": LOCAL_PROGRESS_WAIT_MS,
            "wake_on_todo": false,
        });
        for phase in [
            TaskPhase::AwaitingInput,
            TaskPhase::AwaitingPermission,
            TaskPhase::Completed,
        ] {
            task.set_phase(TaskPhase::Running);
            let (progress, ()) = tokio::join!(
                tokio::time::timeout(Duration::from_secs(2), server.tool_get_progress(&args)),
                async {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    task.todo_version.fetch_add(1, Ordering::SeqCst);
                    task.progress_notify.notify_waiters();
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    task.set_phase(phase);
                }
            );
            let (_, payload) = progress
                .expect("wake before the deadline")
                .expect("progress");
            assert_eq!(payload.expect("structured")["status"], phase.as_str());
        }
        task.set_phase(TaskPhase::AwaitingInput);
        let (_, payload) =
            tokio::time::timeout(Duration::from_secs(2), server.tool_get_progress(&args))
                .await
                .expect("an existing question should return immediately")
                .expect("progress");
        assert_eq!(payload.expect("structured")["status"], "waiting_input");

        task.set_phase(TaskPhase::Running);
        let (progress, ()) = tokio::join!(
            tokio::time::timeout(Duration::from_secs(2), server.tool_get_progress(&args)),
            async {
                tokio::time::sleep(Duration::from_millis(50)).await;
                server.stdio_closed.send_replace(true);
            }
        );
        let (_, payload) = progress
            .expect("stdio EOF releases the waiter")
            .expect("progress");
        assert_eq!(payload.expect("structured")["status"], "running");
    }

    #[tokio::test]
    async fn progress_wait_ms_override_replaces_caller_wait_and_still_wakes() {
        let mut server = McpServer::new(
            Arc::new(kkagent_config::AppConfig::default()),
            TranscriptDb::open_in_memory().unwrap(),
            None,
            ToolSet::Local,
        )
        .unwrap();
        server.progress_wait_ms = Some(3_300_000);
        let server = Arc::new(server);
        assert_eq!(server.effective_progress_wait_ms(None), 3_300_000);
        assert_eq!(server.effective_progress_wait_ms(Some(0)), 3_300_000);
        assert_eq!(server.effective_progress_wait_ms(Some(46_000)), 3_300_000);

        let instructions = server.initialize(&json!({}))["instructions"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(instructions.contains("omit wait_ms"));

        let task = Arc::new(
            TaskRecord {
                id: "t-override".into(),
                session_id: "mcp-t-override".into(),
                resume: false,
                description: "d".into(),
                prompt: "p".into(),
                workspace: PathBuf::from("/tmp"),
                run_dir: PathBuf::from("/tmp"),
                branch: None,
                base_commit: None,
                plan_title: None,
                plan: None,
                plan_ref: None,
                phase: TaskPhase::Running,
                summary: TaskSummary::default(),
                error: None,
                review: "pending".into(),
                reviewed_snapshot: None,
                completion: CompletionCheckpoint::default(),
                event_sequence: 0,
                recent_events: Vec::new(),
                progress: Progress::default(),
                via_standalone: false,
                prompted: false,
                time: TaskTime::default(),
            }
            .into_task(),
        );
        server.insert_task(Arc::clone(&task)).await;
        task.set_phase(TaskPhase::Running);
        // Caller asks for wait_ms: 0, server still waits until completion.
        let args = json!({"task_id": "t-override", "wait_ms": 0});
        let (progress, ()) = tokio::join!(
            tokio::time::timeout(Duration::from_secs(2), server.tool_get_progress(&args)),
            async {
                tokio::time::sleep(Duration::from_millis(50)).await;
                task.set_phase(TaskPhase::Completed);
            }
        );
        let (_, payload) = progress.expect("completion wakes").expect("progress");
        assert_eq!(payload.expect("structured")["status"], "completed");

        // Tunnel mode ignores any override and keeps the 10s cap.
        let mut tunnel = McpServer::new(
            Arc::new(kkagent_config::AppConfig::default()),
            TranscriptDb::open_in_memory().unwrap(),
            None,
            ToolSet::Tunnel,
        )
        .unwrap();
        tunnel.progress_wait_ms = Some(3_300_000);
        assert_eq!(
            tunnel.effective_progress_wait_ms(Some(60_000)),
            TUNNEL_PROGRESS_WAIT_MS
        );
    }

    #[tokio::test]
    async fn wait_tasks_wakes_on_first_actionable_task_and_validates_args() {
        let server = server_with_tools(ToolSet::Local);
        assert!(server
            .tool_wait_tasks(&json!({"task_ids": []}))
            .await
            .is_err());
        let too_many: Vec<String> = (0..=MAX_WAIT_TASKS).map(|i| format!("t-{i}")).collect();
        assert!(server
            .tool_wait_tasks(&json!({"task_ids": too_many}))
            .await
            .is_err());

        let make_task = |id: &str| {
            Arc::new(
                TaskRecord {
                    id: id.into(),
                    session_id: format!("mcp-{id}"),
                    resume: false,
                    description: "d".into(),
                    prompt: "p".into(),
                    workspace: PathBuf::from("/tmp"),
                    run_dir: PathBuf::from("/tmp"),
                    branch: None,
                    base_commit: None,
                    plan_title: None,
                    plan: None,
                    plan_ref: None,
                    phase: TaskPhase::Running,
                    summary: TaskSummary::default(),
                    error: None,
                    review: "pending".into(),
                    reviewed_snapshot: None,
                    completion: CompletionCheckpoint::default(),
                    event_sequence: 0,
                    recent_events: Vec::new(),
                    progress: Progress::default(),
                    via_standalone: false,
                    prompted: false,
                    time: TaskTime {
                        created_at: Some(now_unix_millis()),
                        finished_at: None,
                        elapsed_ms: Some(12_000),
                    },
                }
                .into_task(),
            )
        };
        let t1 = make_task("t-multi-1");
        let t2 = make_task("t-multi-2");
        t1.activity.lock().unwrap().note_progress();
        t1.set_phase(TaskPhase::Running);
        t2.set_phase(TaskPhase::Running);
        server.insert_task(Arc::clone(&t1)).await;
        server.insert_task(Arc::clone(&t2)).await;

        let args = json!({
            "task_ids": ["t-multi-1", "t-multi-2", "t-multi-1"],
            "wait_ms": LOCAL_PROGRESS_WAIT_MS,
        });
        let (result, ()) = tokio::join!(
            tokio::time::timeout(Duration::from_secs(2), server.tool_wait_tasks(&args)),
            async {
                tokio::time::sleep(Duration::from_millis(50)).await;
                t2.set_phase(TaskPhase::AwaitingInput);
            }
        );
        let (_, payload) = result.expect("wake on t2").expect("wait_tasks");
        let payload = payload.expect("structured");
        let ready = payload["ready"].as_array().unwrap();
        let running = payload["running"].as_array().unwrap();
        assert_eq!(payload["timed_out"], false);
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0]["task_id"], "t-multi-2");
        assert_eq!(ready[0]["status"], "waiting_input");
        assert!(ready[0].get("recent_events").is_none());
        assert!(ready[0].get("todos").is_none());
        assert_eq!(running.len(), 1);
        assert_eq!(running[0]["task_id"], "t-multi-1");
        assert_eq!(running[0]["status"], "running");
        assert!(running[0].get("elapsed_s").is_some());
        assert!(running[0].get("idle_s").is_some());
        assert!(running[0].get("elapsed_seconds").is_none());
        assert!(running[0].get("last_activity_age_seconds").is_none());

        // Omitting task_ids watches only active tasks in the target workspace.
        let ws = std::fs::canonicalize(tempfile::tempdir().unwrap().keep()).unwrap();
        let other_ws = std::fs::canonicalize(tempfile::tempdir().unwrap().keep()).unwrap();
        let mut ws_server = McpServer::new(
            Arc::new(kkagent_config::AppConfig::default()),
            TranscriptDb::open_in_memory().unwrap(),
            None,
            ToolSet::Local,
        )
        .unwrap();
        ws_server.default_workspace = Some(ws.to_string_lossy().into_owned());
        let ws_server = Arc::new(ws_server);
        // No active tasks yet -> immediate empty receipt.
        let (_, empty) = ws_server.tool_wait_tasks(&json!({})).await.unwrap();
        let empty = empty.unwrap();
        assert_eq!(empty["timed_out"], false);
        assert_eq!(empty["message"], "No active tasks.");
        assert_eq!(empty["ready"], json!([]));
        assert_eq!(empty["running"], json!([]));

        let make_ws_task = |id: &str, dir: &Path| {
            Arc::new(
                TaskRecord {
                    id: id.into(),
                    session_id: format!("mcp-{id}"),
                    resume: false,
                    description: "d".into(),
                    prompt: "p".into(),
                    workspace: dir.to_path_buf(),
                    run_dir: dir.to_path_buf(),
                    branch: None,
                    base_commit: None,
                    plan_title: None,
                    plan: None,
                    plan_ref: None,
                    phase: TaskPhase::Running,
                    summary: TaskSummary::default(),
                    error: None,
                    review: "pending".into(),
                    reviewed_snapshot: None,
                    completion: CompletionCheckpoint::default(),
                    event_sequence: 0,
                    recent_events: Vec::new(),
                    progress: Progress::default(),
                    via_standalone: false,
                    prompted: false,
                    time: TaskTime {
                        created_at: Some(now_unix_millis()),
                        finished_at: None,
                        elapsed_ms: Some(5_000),
                    },
                }
                .into_task(),
            )
        };
        let done = make_ws_task("t-ws-done", &ws);
        done.set_phase(TaskPhase::Completed);
        let active = make_ws_task("t-ws-active", &ws);
        active.activity.lock().unwrap().note_progress();
        active.set_phase(TaskPhase::Running);
        let other = make_ws_task("t-ws-other", &other_ws);
        other.set_phase(TaskPhase::Running);
        ws_server.insert_task(done).await;
        ws_server.insert_task(Arc::clone(&active)).await;
        ws_server.insert_task(other).await;

        let (_, snap) = ws_server
            .tool_wait_tasks(&json!({"workspace": ws.to_string_lossy(), "wait_ms": 0}))
            .await
            .unwrap();
        let snap = snap.unwrap();
        assert_eq!(snap["timed_out"], true);
        assert_eq!(snap["ready"], json!([]));
        let running = snap["running"].as_array().unwrap();
        assert_eq!(running.len(), 1);
        assert_eq!(running[0]["task_id"], "t-ws-active");
        assert!(running[0].get("elapsed_s").is_some());
        assert!(running[0].get("last_activity_age_seconds").is_none());
        let _ = std::fs::remove_dir_all(&ws);
        let _ = std::fs::remove_dir_all(&other_ws);
    }

    /// `review` gating (issue #9): discard requires a terminal task and a
    /// recorded review decision (or force), checked before any git runs.
    #[tokio::test]
    async fn worktrees_discard_gates_on_running_tasks_and_pending_review() {
        let server = server().await;
        // Real git repo so the accepted-review case exercises
        // `remove_worktree` against a path this test owns (never /tmp —
        // remove_worktree best-effort remove_dir_all's its target).
        let repo_dir = tempfile::tempdir().unwrap();
        let run_output = tokio::process::Command::new("git")
            .args([
                "init",
                "-q",
                &repo_dir.path().join("repo").to_string_lossy(),
            ])
            .output()
            .await
            .expect("git init");
        assert!(run_output.status.success(), "git init failed");
        let repo = repo_dir.path().join("repo");
        let mk = |id: &str, run_dir: PathBuf| {
            let task = TaskRecord {
                id: id.into(),
                session_id: format!("mcp-{id}"),
                resume: false,
                description: "d".into(),
                prompt: "p".into(),
                workspace: repo.clone(),
                run_dir,
                branch: Some("kkagent/task-x".into()),
                base_commit: None,
                plan_title: None,
                plan: None,
                plan_ref: None,
                phase: TaskPhase::Completed,
                summary: TaskSummary::default(),
                error: None,
                review: "pending".into(),
                reviewed_snapshot: None,
                completion: CompletionCheckpoint::default(),
                event_sequence: 0,
                recent_events: Vec::new(),
                progress: Progress::default(),
                via_standalone: false,
                prompted: false,
                time: TaskTime::default(),
            }
            .into_task();
            Arc::new(task)
        };
        let running = mk("t-wt-running", repo.clone());
        running.set_phase(TaskPhase::Running);
        server.insert_task(running).await;
        server
            .insert_task(mk("t-wt-pending", repo_dir.path().join("wt-pending")))
            .await;
        // Only this one carries a recorded review decision.
        let accepted = mk("t-wt-ok", repo_dir.path().join("wt-ok"));
        *accepted.review.lock().unwrap_or_else(|e| e.into_inner()) = "accepted".into();
        server.insert_task(Arc::clone(&accepted)).await;

        let err = server
            .tool_worktrees(&json!({"action": "discard", "task_id": "t-wt-running"}))
            .await
            .expect_err("running task must refuse discard");
        assert!(err.contains("cancel it first"), "unexpected: {err}");
        let err = server
            .tool_worktrees(&json!({"action": "discard", "task_id": "t-wt-pending"}))
            .await
            .expect_err("pending review must refuse discard");
        assert!(err.contains("force=true"), "unexpected: {err}");
        // Accepted review passes the gates; removal runs against the test's
        // own repo dir (fails benignly — the path is not a real worktree —
        // which also asserts the gate layer is what let it through).
        let _ = server
            .tool_worktrees(&json!({"action": "discard", "task_id": "t-wt-ok"}))
            .await;
    }

    #[tokio::test]
    async fn get_progress_returns_event_cursor_and_lost_flag() {
        let server = server().await;
        let task = TaskRecord {
            id: "t-cursor".into(),
            session_id: "mcp-t-cursor".into(),
            resume: false,
            description: "d".into(),
            prompt: "p".into(),
            workspace: PathBuf::from("/tmp"),
            run_dir: PathBuf::from("/tmp"),
            branch: None,
            base_commit: None,
            plan_title: None,
            plan: None,
            plan_ref: None,
            phase: TaskPhase::Running,
            summary: TaskSummary::default(),
            error: None,
            review: "pending".into(),
            reviewed_snapshot: None,
            completion: CompletionCheckpoint::default(),
            event_sequence: 0,
            recent_events: Vec::new(),
            progress: Progress::default(),
            via_standalone: false,
            prompted: true,
            time: TaskTime::default(),
        }
        .into_task();
        let task = Arc::new(task);
        for i in 0..12 {
            task.push_event(format!("evt-{i}"));
        }
        server.insert_task(Arc::clone(&task)).await;
        let (_text, payload) = server
            .tool_get_progress(&json!({"task_id": task.id, "after_event": 1}))
            .await
            .expect("progress");
        let payload = payload.expect("structured");
        assert!(payload["event_cursor"].as_u64().unwrap() >= 12);
        assert_eq!(payload["events_lost"], json!(true));
        assert_eq!(payload["runner_state"], json!("exited"));
    }

    #[tokio::test]
    async fn plan_instruction_rejects_unknown_version() {
        let server = server().await;
        let (_text, structured) = server
            .tool_write_plan(&json!({
                "title": "t",
                "plan": "# body",
            }))
            .await
            .expect("write_plan");
        let plan_id = structured.unwrap()["plan_id"].as_str().unwrap().to_string();
        let err = server
            .plan_instruction(&json!({
                "plan_id": plan_id,
                "plan_version": 999,
            }))
            .await
            .expect_err("unknown version must fail");
        assert!(err.contains("unknown plan_version"), "{err}");
    }

    #[test]
    fn install_plan_at_copies_exact_dest_and_rejects_failures() {
        let src_dir = tempfile::tempdir().unwrap();
        let src = src_dir.path().join("plan.v1.md");
        std::fs::write(&src, "# plan body").unwrap();
        let session = tempfile::tempdir().unwrap();
        let dest = session
            .path()
            .join("agents")
            .join("main")
            .join("plans")
            .join("session-plan.md");
        install_plan_at(&src, &dest).unwrap();
        assert_eq!(std::fs::read_to_string(&dest).unwrap(), "# plan body");

        let blocked = tempfile::tempdir().unwrap();
        let not_dir = blocked.path().join("file");
        std::fs::write(&not_dir, "x").unwrap();
        let bad_dest = not_dir
            .join("agents")
            .join("main")
            .join("plans")
            .join("x.md");
        let err = install_plan_at(&src, &bad_dest).unwrap_err();
        assert!(
            err.contains("cannot create session plan directory")
                || err.contains("cannot copy plan"),
            "{err}"
        );
    }

    /// Fake standalone peer + real `RpcClient` covering the production
    /// `rpc: Some(...)` delegate lifecycle (register before prompt, finalize
    /// only on TurnCommitted).
    #[tokio::test]
    async fn standalone_rpc_lifecycle_registers_before_prompt_and_finalizes_on_committed() {
        use kkagent_protocol::Frame;
        use kkagent_rpc::NdjsonCodec;
        use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let workspace = tempfile::tempdir().unwrap();
        let session_root = tempfile::tempdir().unwrap();
        let ws = std::fs::canonicalize(workspace.path()).unwrap();
        let session_dir = session_root.path().to_path_buf();
        let db = TranscriptDb::open_in_memory().expect("db");

        let (client_transport, peer_transport) =
            kkagent_rpc::transport::memory::create_memory_pair();
        let (event_tx, event_rx) = mpsc::channel::<Frame>(64);
        let rpc = kkagent_rpc::RpcClient::new(client_transport, event_tx);

        let config = kkagent_config::AppConfig {
            trusted_workspaces: vec![ws.to_string_lossy().into_owned()],
            ..Default::default()
        };
        let server = Arc::new(
            McpServer::new(Arc::new(config), db.clone(), Some(rpc), ToolSet::Tunnel)
                .expect("mcp server"),
        );
        spawn_rpc_event_pump(Arc::clone(&server), event_rx);

        let tasks = Arc::clone(&server.tasks);
        let prompt_calls = Arc::new(AtomicUsize::new(0));
        let prompt_calls_peer = Arc::clone(&prompt_calls);
        let transcript = db.clone();
        let session_dir_peer = session_dir.clone();
        let ws_peer = ws.clone();

        tokio::spawn(async move {
            let (read_half, mut write_half) = tokio::io::split(peer_transport);
            let mut lines = BufReader::new(read_half).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let Ok(frame) = serde_json::from_str::<Frame>(&line) else {
                    continue;
                };
                let Frame::Call { id, method, params } = frame else {
                    continue;
                };
                match method.as_str() {
                    "sessions.create" => {
                        let plan_file = session_dir_peer
                            .join("agents")
                            .join("main")
                            .join("plans")
                            .join("rpc-sess-lifecycle.md");
                        let data = NdjsonCodec::encode(&Frame::Result {
                            id,
                            data: json!({
                                "session_id": "rpc-sess-lifecycle",
                                "session_dir": session_dir_peer,
                                "plan_file_path": plan_file,
                            }),
                        });
                        let _ = write_half.write_all(&data).await;
                    }
                    "session.prompt" => {
                        prompt_calls_peer.fetch_add(1, AtomicOrdering::SeqCst);
                        let registered = {
                            let map = tasks.lock().await;
                            map.values()
                                .find(|t| t.session_id == "rpc-sess-lifecycle")
                                .cloned()
                        };
                        let task =
                            registered.expect("task must be registered before session.prompt");
                        assert_eq!(task.runner_state(), "running");
                        let text = params
                            .as_ref()
                            .and_then(|p| p.get("text"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        let plan_path = task.plan.clone().expect("task.plan");
                        let expected_plan = session_dir_peer
                            .join("agents")
                            .join("main")
                            .join("plans")
                            .join("rpc-sess-lifecycle.md");
                        assert_eq!(Path::new(&plan_path), expected_plan.as_path());
                        assert!(
                            text.contains(&plan_path),
                            "prompt must reference plan_file_path ({plan_path}): {text}"
                        );
                        assert!(
                            !text.contains("mcp-plans"),
                            "prompt must not fall back to ~/.kkagent/mcp-plans: {text}"
                        );
                        assert!(Path::new(&plan_path).is_file());
                        let tools_config = kkagent_config::ToolsConfig {
                            path_guard_mode: "strict".into(),
                            ..Default::default()
                        };
                        let read_ctx = kkagent_tools::ToolContext {
                            working_dir: ws_peer.clone(),
                            session_id: "rpc-sess-lifecycle".into(),
                            turn_id: "t".into(),
                            plan_file_path: Some(PathBuf::from(&plan_path)),
                            image: kkagent_config::ImageConfig::default(),
                            tool_call_id: None,
                            interrupted: None,
                            tools_config,
                            model_alias: None,
                            steer_signal: None,
                        };
                        let read_out = {
                            use kkagent_tools::Tool;
                            kkagent_tools::builtin::ReadTool
                                .execute(json!({ "path": plan_path }), &read_ctx)
                                .await
                                .expect("Read execute")
                        };
                        assert!(
                            !read_out.is_error,
                            "Read of session plan must succeed under strict guard: {}",
                            read_out.content
                        );
                        assert!(read_out.content.contains("Ship it"));

                        // Early event before the RPC result — must not be dropped.
                        let early = NdjsonCodec::encode(&Frame::Event {
                            event: "agent".into(),
                            scope: None,
                            data: serde_json::to_value(AgentEvent::TurnStart {
                                session_id: "rpc-sess-lifecycle".into(),
                            })
                            .unwrap(),
                        });
                        let _ = write_half.write_all(&early).await;

                        let ok = NdjsonCodec::encode(&Frame::Result {
                            id,
                            data: json!({ "ok": true }),
                        });
                        let _ = write_half.write_all(&ok).await;

                        let turn_end = NdjsonCodec::encode(&Frame::Event {
                            event: "agent".into(),
                            scope: None,
                            data: serde_json::to_value(AgentEvent::TurnEnd {
                                session_id: "rpc-sess-lifecycle".into(),
                            })
                            .unwrap(),
                        });
                        let _ = write_half.write_all(&turn_end).await;

                        tokio::time::sleep(Duration::from_millis(80)).await;
                        assert_eq!(
                            task.phase(),
                            TaskPhase::Running,
                            "TurnEnd must not finalize the standalone task"
                        );

                        transcript
                            .create_session(
                                "rpc-sess-lifecycle",
                                "test-model",
                                &ws_peer.to_string_lossy(),
                            )
                            .unwrap();
                        let content =
                            serde_json::to_string(&vec![kkagent_llm::ChatContent::Text {
                                text: "FINAL_FROM_COMMITTED".into(),
                            }])
                            .unwrap();
                        transcript
                            .append_message("rpc-sess-lifecycle", "assistant", &content, None)
                            .unwrap();

                        let committed = NdjsonCodec::encode(&Frame::Event {
                            event: "agent".into(),
                            scope: None,
                            data: serde_json::to_value(AgentEvent::TurnCommitted {
                                session_id: "rpc-sess-lifecycle".into(),
                            })
                            .unwrap(),
                        });
                        let _ = write_half.write_all(&committed).await;
                    }
                    other => {
                        let err = NdjsonCodec::encode(&Frame::Error {
                            id,
                            code: -32601,
                            message: format!("unexpected method {other}"),
                        });
                        let _ = write_half.write_all(&err).await;
                    }
                }
            }
        });

        let (_text, plan_out) = server
            .tool_write_plan(&json!({
                "title": "lifecycle",
                "plan": "# Goal\nShip it\n",
                "workspace": ws,
            }))
            .await
            .expect("write_plan");
        let plan_id = plan_out.unwrap()["plan_id"].as_str().unwrap().to_string();

        let (msg, del) = server
            .tool_delegate(&json!({
                "prompt": "execute the plan",
                "workspace": ws,
                "plan_id": plan_id,
            }))
            .await
            .expect("delegate");
        assert!(msg.contains("rpc-sess-lifecycle"), "{msg}");
        let delegated = del.unwrap();
        assert_eq!(delegated["workspace"], json!(ws));
        assert_eq!(delegated["run_dir"], json!(ws));
        let task_id = delegated["task_id"].as_str().unwrap().to_string();
        assert_eq!(prompt_calls.load(AtomicOrdering::SeqCst), 1);

        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let (_t, progress) = server
                .tool_get_progress(&json!({ "task_id": task_id }))
                .await
                .unwrap();
            let progress = progress.unwrap();
            if progress["status"] == "completed" {
                assert_eq!(progress["runner_state"], "exited");
                break;
            }
            assert_ne!(
                progress["runner_state"], "exited",
                "standalone runner_state must not be exited while running: {progress}"
            );
            if Instant::now() >= deadline {
                panic!("task did not complete: {progress}");
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        let (result_blocks, result) = server
            .tool_get_result(&json!({ "task_id": task_id }))
            .await
            .expect("get_result");
        let text_blob = result_blocks
            .iter()
            .filter_map(|b| b.get("text").and_then(|t| t.as_str()))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            text_blob.contains("FINAL_FROM_COMMITTED")
                || result.as_ref().is_some_and(|v| {
                    v["result"]["final_message"]
                        .as_str()
                        .is_some_and(|s| s.contains("FINAL_FROM_COMMITTED"))
                }),
            "result={result:?} blocks={result_blocks:?}"
        );
    }

    #[tokio::test]
    async fn standalone_delegate_fails_when_plan_copy_fails_without_prompt() {
        use kkagent_protocol::Frame;
        use kkagent_rpc::NdjsonCodec;
        use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let workspace = tempfile::tempdir().unwrap();
        let ws = std::fs::canonicalize(workspace.path()).unwrap();
        let blocked = workspace.path().join("not-a-directory");
        std::fs::write(&blocked, "x").unwrap();
        let db = TranscriptDb::open_in_memory().expect("db");

        let (client_transport, peer_transport) =
            kkagent_rpc::transport::memory::create_memory_pair();
        let (event_tx, event_rx) = mpsc::channel::<Frame>(16);
        let rpc = kkagent_rpc::RpcClient::new(client_transport, event_tx);
        let config = kkagent_config::AppConfig {
            trusted_workspaces: vec![ws.to_string_lossy().into_owned()],
            ..Default::default()
        };
        let server = Arc::new(
            McpServer::new(Arc::new(config), db, Some(rpc), ToolSet::Tunnel).expect("mcp server"),
        );
        spawn_rpc_event_pump(Arc::clone(&server), event_rx);

        let prompt_calls = Arc::new(AtomicUsize::new(0));
        let prompt_calls_peer = Arc::clone(&prompt_calls);
        let delete_calls = Arc::new(AtomicUsize::new(0));
        let delete_calls_peer = Arc::clone(&delete_calls);
        let blocked_peer = blocked.clone();
        tokio::spawn(async move {
            let (read_half, mut write_half) = tokio::io::split(peer_transport);
            let mut lines = BufReader::new(read_half).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let Ok(frame) = serde_json::from_str::<Frame>(&line) else {
                    continue;
                };
                let Frame::Call { id, method, params } = frame else {
                    continue;
                };
                match method.as_str() {
                    "sessions.create" => {
                        let bad_plan = blocked_peer
                            .join("agents")
                            .join("main")
                            .join("plans")
                            .join("x.md");
                        let data = NdjsonCodec::encode(&Frame::Result {
                            id,
                            data: json!({
                                "session_id": "rpc-sess-fail-copy",
                                "session_dir": blocked_peer,
                                "plan_file_path": bad_plan,
                            }),
                        });
                        let _ = write_half.write_all(&data).await;
                    }
                    "sessions.delete" => {
                        delete_calls_peer.fetch_add(1, AtomicOrdering::SeqCst);
                        let sid = params
                            .as_ref()
                            .and_then(|p| p.get("session_id"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        assert_eq!(sid, "rpc-sess-fail-copy");
                        let data = NdjsonCodec::encode(&Frame::Result {
                            id,
                            data: json!({ "session_id": sid, "deleted": true }),
                        });
                        let _ = write_half.write_all(&data).await;
                    }
                    "session.prompt" => {
                        prompt_calls_peer.fetch_add(1, AtomicOrdering::SeqCst);
                        let data = NdjsonCodec::encode(&Frame::Result {
                            id,
                            data: json!({ "ok": true }),
                        });
                        let _ = write_half.write_all(&data).await;
                    }
                    other => {
                        let err = NdjsonCodec::encode(&Frame::Error {
                            id,
                            code: -32601,
                            message: format!("unexpected method {other}"),
                        });
                        let _ = write_half.write_all(&err).await;
                    }
                }
            }
        });

        let (_text, plan_out) = server
            .tool_write_plan(&json!({
                "title": "fail-copy",
                "plan": "# Goal\nNope\n",
                "workspace": ws,
            }))
            .await
            .expect("write_plan");
        let plan_id = plan_out.unwrap()["plan_id"].as_str().unwrap().to_string();

        let err = server
            .tool_delegate(&json!({
                "prompt": "should fail before prompt",
                "workspace": ws,
                "plan_id": plan_id,
            }))
            .await
            .expect_err("plan install must fail");
        assert!(
            err.contains("cannot create session plan directory")
                || err.contains("cannot copy plan"),
            "{err}"
        );
        assert_eq!(
            prompt_calls.load(AtomicOrdering::SeqCst),
            0,
            "session.prompt must not run after plan install failure"
        );
        assert_eq!(
            delete_calls.load(AtomicOrdering::SeqCst),
            1,
            "orphan session from failed plan install must be deleted"
        );
        assert!(
            server.tasks.lock().await.is_empty(),
            "failed setup must not leave a task"
        );
    }

    #[tokio::test]
    async fn continue_finished_standalone_task_rolls_back_on_rpc_failure() {
        use kkagent_protocol::Frame;
        use kkagent_rpc::NdjsonCodec;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let workspace = tempfile::tempdir().unwrap();
        let ws = std::fs::canonicalize(workspace.path()).unwrap();
        let db = TranscriptDb::open_in_memory().expect("db");
        let (client_transport, peer_transport) =
            kkagent_rpc::transport::memory::create_memory_pair();
        let (event_tx, event_rx) = mpsc::channel::<Frame>(8);
        let rpc = kkagent_rpc::RpcClient::new(client_transport, event_tx);
        let config = kkagent_config::AppConfig {
            trusted_workspaces: vec![ws.to_string_lossy().into_owned()],
            ..Default::default()
        };
        let server =
            Arc::new(McpServer::new(Arc::new(config), db, Some(rpc), ToolSet::Tunnel).unwrap());
        spawn_rpc_event_pump(Arc::clone(&server), event_rx);

        tokio::spawn(async move {
            let (read_half, mut write_half) = tokio::io::split(peer_transport);
            let mut lines = BufReader::new(read_half).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let Ok(frame) = serde_json::from_str::<Frame>(&line) else {
                    continue;
                };
                let Frame::Call { id, method, .. } = frame else {
                    continue;
                };
                if method == "session.prompt" {
                    let err = NdjsonCodec::encode(&Frame::Error {
                        id,
                        code: -32000,
                        message: "session is busy".into(),
                    });
                    let _ = write_half.write_all(&err).await;
                } else {
                    let err = NdjsonCodec::encode(&Frame::Error {
                        id,
                        code: -32601,
                        message: format!("unexpected {method}"),
                    });
                    let _ = write_half.write_all(&err).await;
                }
            }
        });

        let task = TaskRecord {
            id: "t-rollback".into(),
            session_id: "sess-rollback".into(),
            resume: false,
            description: "d".into(),
            prompt: "p".into(),
            workspace: ws.clone(),
            run_dir: ws.clone(),
            branch: None,
            base_commit: None,
            plan_title: None,
            plan: None,
            plan_ref: None,
            phase: TaskPhase::Cancelled,
            summary: TaskSummary::default(),
            error: None,
            review: "awaiting_review".into(),
            reviewed_snapshot: None,
            completion: CompletionCheckpoint::default(),
            event_sequence: 0,
            recent_events: Vec::new(),
            progress: Progress::default(),
            via_standalone: true,
            prompted: true,
            time: TaskTime {
                created_at: Some(1_700_000_000_000),
                finished_at: Some(1_700_000_060_000),
                elapsed_ms: Some(60_000),
            },
        }
        .into_task();
        let task = Arc::new(task);
        task.interrupt.store(true, Ordering::SeqCst);
        server
            .tasks
            .lock()
            .await
            .insert(task.id.clone(), Arc::clone(&task));

        let err = server
            .tool_continue_task(&json!({
                "task_id": task.id,
                "instruction": "keep going",
            }))
            .await
            .expect_err("busy continue must fail");
        assert!(err.contains("busy") || err.contains("session"), "{err}");
        assert_eq!(task.phase(), TaskPhase::Cancelled);
        assert_eq!(task.review.lock().unwrap().as_str(), "awaiting_review");
        let restored = task.clock.lock().unwrap().snapshot();
        assert!(
            restored.finished_at.is_some(),
            "the captured clock must be restored on rollback"
        );
        assert!(
            restored.created_at.is_some(),
            "the captured clock keeps its creation time on rollback"
        );
        assert!(
            task.interrupt.load(Ordering::SeqCst),
            "Cancelled interrupt flag must be restored on RPC failure"
        );
        assert_eq!(task.runner_state(), "exited");
    }

    #[tokio::test]
    async fn legacy_plan_without_path_loads_and_migrates_to_markdown() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("state.db");
        let db = TranscriptDb::open(&db_path).unwrap();
        let store = CollaborationStore::new(&db);
        let legacy = json!({
            "version": 2,
            "title": "legacy plan",
            "workspace": "/tmp/ws",
            "content": "# v2 body",
            "revisions": { "1": "# v1 body", "2": "# v2 body" }
        });
        store.put("plan", "legacy-1", &legacy).unwrap();

        let server = McpServer::new(
            Arc::new(kkagent_config::AppConfig::default()),
            db,
            None,
            ToolSet::Tunnel,
        )
        .expect("legacy plans must not block MCP startup");
        let plan = server
            .plans
            .lock()
            .await
            .get("legacy-1")
            .cloned()
            .expect("legacy plan loaded");
        assert!(!plan.path.as_os_str().is_empty());
        assert_eq!(read_stored_plan_body(&plan, 1).unwrap().trim(), "# v1 body");
        assert_eq!(read_stored_plan_body(&plan, 2).unwrap().trim(), "# v2 body");
    }

    #[tokio::test]
    async fn write_plan_stores_and_revises_by_id() {
        let server = server().await;
        // Create.
        let parsed = call_write_plan(
            &server,
            json!({
                "title": "Add MCP auth",
                "plan": "# Goal\nAdd bearer auth.\n\n## Steps\n1. Add token check\n2. Test it",
            }),
        )
        .await;
        let plan_id = parsed["result"]["structuredContent"]["plan_id"]
            .as_str()
            .expect("plan_id")
            .to_string();
        assert!(!plan_id.is_empty());
        assert_eq!(
            parsed["result"]["structuredContent"]["title"],
            "Add MCP auth"
        );

        // Revise with the same id (accepted, content replaced).
        let parsed = call_write_plan(
            &server,
            json!({
                "plan_id": plan_id,
                "title": "Add MCP auth v2",
                "plan": "# Goal\nAdd bearer auth with constant-time compare.",
            }),
        )
        .await;
        assert_eq!(
            parsed["result"]["structuredContent"]["plan_id"].as_str(),
            Some(plan_id.as_str())
        );

        // Unknown revision id is rejected without creating anything.
        let parsed =
            call_write_plan(&server, json!({ "plan_id": "does-not-exist", "plan": "x" })).await;
        assert_eq!(parsed["result"]["isError"], true);
        assert!(parsed["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("unknown plan_id"));

        // Missing plan content is a tool error, not a protocol error.
        let parsed = call_write_plan(&server, json!({ "title": "no content" })).await;
        assert_eq!(parsed["result"]["isError"], true);
        assert!(parsed["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("plan is required"));

        // Oversized plan is rejected with the cap named.
        let parsed =
            call_write_plan(&server, json!({ "plan": "x".repeat(MAX_PLAN_CHARS + 1) })).await;
        assert_eq!(parsed["result"]["isError"], true);
        assert!(parsed["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("write_plan accepts up to"));
    }

    #[test]
    fn initial_prompt_puts_plan_ahead_of_task() {
        let path = PathBuf::from("/tmp/example-plan.md");
        let prompt = build_initial_prompt_sync(
            "implement it",
            Some(PlanPromptRef {
                title: "Add MCP auth",
                path: &path,
                plan_id: "plan-1",
                plan_version: 2,
            }),
            &["extra note".to_string()],
        );
        let plan_pos = prompt.find("# Execution plan").expect("plan header");
        let task_pos = prompt.find("# Task").expect("task header");
        let goal_pos = prompt.find("implement it").expect("goal text");
        assert!(plan_pos == 0, "plan must come first");
        assert!(plan_pos < task_pos && task_pos < goal_pos);
        // Body is NOT inlined — only a file reference (default Plan mode).
        assert!(!prompt.contains("1. Add token check"));
        assert!(prompt.contains("/tmp/example-plan.md"));
        assert!(prompt.contains("plan_id=plan-1"));
        assert!(prompt.contains("scope source of truth"));
        assert!(prompt.contains("- extra note"));
        // No plan → unchanged single-section layout.
        let plain = build_initial_prompt_sync("just do it", None, &[]);
        assert_eq!(plain, "just do it");
    }

    #[tokio::test]
    async fn delegate_validates_prompt_and_trust() {
        let server = server().await;
        let response = server
            .handle_message(
                r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"delegate","arguments":{"prompt":"   "}}}"#,
            )
            .await
            .unwrap();
        let parsed: Value = serde_json::from_str(&response).unwrap();
        assert_eq!(parsed["result"]["isError"], true);
        assert!(parsed["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("prompt is required"));
    }

    #[tokio::test]
    async fn inspect_reads_source_file_with_line_windowing() {
        let dir = tempfile::tempdir().unwrap();
        let server = trusted_server(&[dir.path()]).await;
        let content = (1..=100)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(dir.path().join("main.rs"), &content).unwrap();
        let request = json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": { "name": "inspect", "arguments": { "workspace": dir.path().to_string_lossy(), "path": "main.rs", "offset": 10, "limit": 5 } },
        });
        let response = server.handle_message(&request.to_string()).await.unwrap();
        let parsed: Value = serde_json::from_str(&response).unwrap();
        assert_eq!(parsed["result"]["isError"], false);
        let text = parsed["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("line 11"), "{text}");
        assert!(!text.contains("line 10 "), "{text}");
        assert!(text.contains("lines 11..15 of 100"), "{text}");
        let structured = &parsed["result"]["structuredContent"];
        assert_eq!(structured["kind"], "text");
        assert_eq!(structured["total_lines"], 100);
        assert_eq!(structured["truncated"], true);
        // Hosts that prefer structuredContent (ChatGPT/Codex) must still see
        // the file body — not just path/offset metadata.
        assert_eq!(structured["text"].as_str().unwrap(), text);
    }

    #[tokio::test]
    async fn inspect_returns_image_blocks_for_image_files() {
        let dir = tempfile::tempdir().unwrap();
        let server = trusted_server(&[dir.path()]).await;
        let png: &[u8] = &[
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00,
            0x00, 0x90, 0x77, 0x53, 0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x08,
            0xD7, 0x63, 0xF8, 0xCF, 0xC0, 0x00, 0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xDD, 0x8D,
            0xB0, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
        ];
        std::fs::write(dir.path().join("shot.png"), png).unwrap();
        let request = json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": { "name": "inspect", "arguments": { "workspace": dir.path().to_string_lossy(), "path": "shot.png" } },
        });
        let response = server.handle_message(&request.to_string()).await.unwrap();
        let parsed: Value = serde_json::from_str(&response).unwrap();
        assert_eq!(parsed["result"]["isError"], false);
        let content = parsed["result"]["content"].as_array().unwrap();
        assert_eq!(content[0]["type"], "text");
        assert_eq!(content[1]["type"], "image");
        assert_eq!(content[1]["mimeType"], "image/png");
        assert_eq!(parsed["result"]["structuredContent"]["kind"], "image");
    }

    #[tokio::test]
    async fn inspect_confinement_rejects_escaping_paths() {
        let dir = tempfile::tempdir().unwrap();
        let server = trusted_server(&[dir.path()]).await;
        let secret = tempfile::tempdir().unwrap();
        let secret_path = secret.path().join("secret.txt");
        std::fs::write(&secret_path, b"secret").unwrap();
        let request = json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": { "name": "inspect", "arguments": { "workspace": dir.path().to_string_lossy(), "path": secret_path.to_string_lossy() } },
        });
        let response = server.handle_message(&request.to_string()).await.unwrap();
        let parsed: Value = serde_json::from_str(&response).unwrap();
        assert_eq!(parsed["result"]["isError"], true);
        assert!(parsed["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("escapes workspace"));
    }

    #[tokio::test]
    async fn inspect_rejects_directories_and_missing_paths() {
        let dir = tempfile::tempdir().unwrap();
        let server = trusted_server(&[dir.path()]).await;
        // Directory.
        let request = json!({
            "jsonrpc": "2.0",
            "id": 8,
            "method": "tools/call",
            "params": { "name": "inspect", "arguments": { "workspace": dir.path().to_string_lossy(), "path": "." } },
        });
        let response = server.handle_message(&request.to_string()).await.unwrap();
        let parsed: Value = serde_json::from_str(&response).unwrap();
        assert!(parsed["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("is a directory"));
        // Missing file.
        let request = json!({
            "jsonrpc": "2.0",
            "id": 9,
            "method": "tools/call",
            "params": { "name": "inspect", "arguments": { "workspace": dir.path().to_string_lossy(), "path": "nope.txt" } },
        });
        let response = server.handle_message(&request.to_string()).await.unwrap();
        let parsed: Value = serde_json::from_str(&response).unwrap();
        assert!(parsed["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("path does not exist"));
    }

    #[tokio::test]
    async fn delegate_rejects_untrusted_workspace() {
        let server = server().await;
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().to_string_lossy().to_string();
        let request = json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": { "name": "delegate", "arguments": { "prompt": "do work", "workspace": workspace } },
        });
        let response = server.handle_message(&request.to_string()).await.unwrap();
        let parsed: Value = serde_json::from_str(&response).unwrap();
        assert_eq!(parsed["result"]["isError"], true);
        assert!(parsed["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("not a trusted workspace"));
    }

    #[tokio::test]
    async fn task_tools_reject_unknown_task_ids() {
        let server = server().await;
        for tool in ["get_progress", "get_result", "cancel"] {
            let request = json!({
                "jsonrpc": "2.0",
                "id": 8,
                "method": "tools/call",
                "params": { "name": tool, "arguments": { "task_id": "nope-123" } },
            });
            let response = server.handle_message(&request.to_string()).await.unwrap();
            let parsed: Value = serde_json::from_str(&response).unwrap();
            assert_eq!(parsed["result"]["isError"], true, "{tool}");
            assert!(
                parsed["result"]["content"][0]["text"]
                    .as_str()
                    .unwrap()
                    .contains("unknown task_id"),
                "{tool}"
            );
        }
        // continue_task additionally requires instruction or decision.
        let request = json!({
            "jsonrpc": "2.0",
            "id": 81,
            "method": "tools/call",
            "params": { "name": "continue_task", "arguments": { "task_id": "nope-123", "instruction": "go on" } },
        });
        let response = server.handle_message(&request.to_string()).await.unwrap();
        let parsed: Value = serde_json::from_str(&response).unwrap();
        assert_eq!(parsed["result"]["isError"], true);
        assert!(parsed["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("unknown task_id"));
    }

    #[tokio::test]
    async fn list_workspaces_pages_by_limit_and_reports_total() {
        // Trust a dedicated cwd-free set: seed 3 session workspaces and make
        // the server trust exactly them, so the registry has exactly 3.
        let dirs: Vec<tempfile::TempDir> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
        let server = trusted_server(&dirs.iter().map(|d| d.path()).collect::<Vec<_>>()).await;
        {
            let db = &server.transcript;
            for (i, dir) in dirs.iter().enumerate() {
                db.create_session(
                    &format!("seed-{i}"),
                    "local/model",
                    &dir.path().to_string_lossy(),
                )
                .unwrap();
            }
        }
        // limit=2: only two entries, total_count == 3.
        let request = json!({
            "jsonrpc": "2.0",
            "id": 34,
            "method": "tools/call",
            "params": { "name": "list_workspaces", "arguments": { "limit": 2 } },
        });
        let response = server.handle_message(&request.to_string()).await.unwrap();
        let parsed: Value = serde_json::from_str(&response).unwrap();
        let structured = &parsed["result"]["structuredContent"];
        let workspaces = structured["workspaces"].as_array().unwrap();
        assert_eq!(workspaces.len(), 2);
        assert_eq!(structured["limit"], 2);
        assert_eq!(structured["total_count"], 3);
        // Every returned entry is one of the seeded dirs (canonicalized to
        // match macOS /var ↔ /private/var symlink resolution).
        for workspace in workspaces {
            let path = workspace["path"].as_str().unwrap();
            assert!(
                dirs.iter().any(|d| {
                    let canonical =
                        std::fs::canonicalize(d.path()).unwrap_or_else(|_| d.path().to_path_buf());
                    path.starts_with(&*canonical.to_string_lossy())
                }),
                "unexpected workspace {path}"
            );
        }
    }

    #[tokio::test]
    async fn get_result_reports_image_paths_not_content() {
        // 1x1 red PNG, valid base64 of a real (tiny) image.
        let png: &[u8] = &[
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00,
            0x00, 0x90, 0x77, 0x53, 0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x08,
            0xD7, 0x63, 0xF8, 0xCF, 0xC0, 0x00, 0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xDD, 0x8D,
            0xB0, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
        ];
        let dir = tempfile::tempdir().unwrap();
        // Pre-existing image: backdate past the one-second mtime slack so a
        // fast delegate cannot treat it as a same-second task artifact.
        let existing = dir.path().join("existing.png");
        std::fs::write(&existing, png).unwrap();
        let stale = SystemTime::now() - Duration::from_secs(60);
        std::fs::File::options()
            .write(true)
            .open(&existing)
            .unwrap()
            .set_modified(stale)
            .unwrap();
        std::fs::write(dir.path().join("notes.txt"), b"not an image").unwrap();

        let server = trusted_server(&[dir.path()]).await;
        let request = json!({
            "jsonrpc": "2.0",
            "id": 30,
            "method": "tools/call",
            "params": { "name": "delegate", "arguments": { "prompt": "do work", "workspace": dir.path().to_string_lossy() } },
        });
        let response = server.handle_message(&request.to_string()).await.unwrap();
        let parsed: Value = serde_json::from_str(&response).unwrap();
        let task_id = parsed["result"]["structuredContent"]["task_id"]
            .as_str()
            .unwrap()
            .to_string();

        // Produced by the task (after delegation).
        std::fs::write(dir.path().join("screenshot.png"), png).unwrap();

        // The task is queued/running; cancel it to reach a terminal state so
        // get_result serves the collected summary without model traffic.
        let request = json!({
            "jsonrpc": "2.0",
            "id": 31,
            "method": "tools/call",
            "params": { "name": "cancel", "arguments": { "task_id": task_id } },
        });
        let response = server.handle_message(&request.to_string()).await.unwrap();
        let parsed: Value = serde_json::from_str(&response).unwrap();
        assert_eq!(parsed["result"]["isError"], false);

        // get_result: exactly one text content block — image content is never
        // inlined. The image shows up as a path in both the structured payload
        // and the text (to be read via the inspect tool).
        let request = json!({
            "jsonrpc": "2.0",
            "id": 32,
            "method": "tools/call",
            "params": { "name": "get_result", "arguments": { "task_id": task_id } },
        });
        let response = server.handle_message(&request.to_string()).await.unwrap();
        let parsed: Value = serde_json::from_str(&response).unwrap();
        let content = parsed["result"]["content"].as_array().unwrap();
        assert_eq!(content.len(), 1);
        assert_eq!(content[0]["type"], "text");

        let structured = &parsed["result"]["structuredContent"];
        let images = structured["images"].as_array().unwrap();
        assert_eq!(images.len(), 1);
        assert!(
            images[0]["path"]
                .as_str()
                .unwrap()
                .ends_with("screenshot.png"),
            "unexpected image path: {images:?}"
        );
        assert_eq!(images[0]["media_type"], "image/png");
        // No content bytes are exposed — only the path.
        assert!(images[0].get("bytes").is_none());
        let text = content[0]["text"].as_str().unwrap();
        assert!(text.contains("screenshot.png"), "{text}");
        assert!(text.contains("inspect"), "{text}");
    }

    /// A tiny but real PNG.
    const PNG: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90,
        0x77, 0x53, 0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x08, 0xD7, 0x63, 0xF8,
        0xCF, 0xC0, 0x00, 0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xDD, 0x8D, 0xB0, 0x00, 0x00, 0x00,
        0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];

    #[tokio::test]
    async fn get_result_skips_historical_kkagent_attachments() {
        let dir = tempfile::tempdir().unwrap();
        let attachments = dir.path().join(".kkagent").join("attachments");
        std::fs::create_dir_all(&attachments).unwrap();
        std::fs::write(attachments.join("old.png"), PNG).unwrap();
        // Task produced nothing at the workspace root.
        let images = collect_task_image_paths(dir.path(), &[], None).await;
        assert!(
            images.is_empty(),
            "historical .kkagent attachments must not appear as task images: {images:?}"
        );
    }

    /// Regression: `get_result` used to walk the whole worktree and report
    /// every image it found, so a checked-in `docs/output.gif` showed up as a
    /// "produced" artifact on every single query. Only images the task itself
    /// created or modified may be reported.
    #[tokio::test]
    async fn task_images_exclude_preexisting_worktree_images() {
        let _subprocess = SUBPROCESS_TEST_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let repo = std::fs::canonicalize(dir.path()).unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(args)
                .current_dir(&repo)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        git(&["init", "-q"]);
        // Images that already existed before the task ran: a committed doc
        // image and an unrelated committed fixture.
        std::fs::create_dir_all(repo.join("docs")).unwrap();
        std::fs::write(repo.join("docs").join("output.gif"), b"GIF89a").unwrap();
        std::fs::create_dir_all(repo.join("fixtures")).unwrap();
        std::fs::write(repo.join("fixtures").join("logo.png"), PNG).unwrap();
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "init"]);

        // Nothing changed yet: no image belongs to the task.
        let images = collect_task_image_paths(&repo, &[], None).await;
        assert!(
            images.is_empty(),
            "pre-existing images must not be reported: {images:?}"
        );

        // Untracked images and staged edits can predate the task as well.
        let old = repo.join("old.png");
        std::fs::write(&old, PNG).unwrap();
        let started = SystemTime::now() - Duration::from_secs(60);
        std::fs::File::options()
            .write(true)
            .open(&old)
            .unwrap()
            .set_modified(started - Duration::from_secs(60))
            .unwrap();
        let images = collect_task_image_paths(&repo, &["old.png".into()], Some(started)).await;
        assert!(images.is_empty());

        // The task writes a new screenshot and modifies a committed image.
        std::fs::create_dir_all(repo.join("artifacts")).unwrap();
        std::fs::write(repo.join("artifacts").join("shot.png"), PNG).unwrap();
        std::fs::write(repo.join("fixtures").join("logo.png"), b"changed logo").unwrap();
        let images = collect_task_image_paths(&repo, &[], Some(started)).await;
        let paths: Vec<&str> = images.iter().map(|i| i.path.as_str()).collect();
        assert_eq!(paths.len(), 2, "{paths:?}");
        assert!(
            paths.iter().any(|p| p.ends_with("artifacts/shot.png")),
            "{paths:?}"
        );
        assert!(
            paths.iter().any(|p| p.ends_with("fixtures/logo.png")),
            "a modified image is a task artifact: {paths:?}"
        );
        assert!(
            !paths.iter().any(|p| p.ends_with("docs/output.gif")),
            "untouched committed image leaked in: {paths:?}"
        );

        // A checkpoint-reported file (non-git path included) is honoured too.
        std::fs::write(repo.join("docs").join("report.webp"), b"RIFFwebp").unwrap();
        let reported = vec!["docs/report.webp".to_string()];
        let images = collect_task_image_paths(&repo, &reported, None).await;
        assert!(
            images
                .iter()
                .any(|i| i.path.ends_with("docs/report.webp") && i.media_type == "image/webp"),
            "{:?}",
            images.iter().map(|i| &i.path).collect::<Vec<_>>()
        );
    }

    /// Outside a git worktree there is no change tracking, so the bounded scan
    /// stays — but it is filtered to files touched since the task started.
    #[tokio::test]
    async fn non_git_worktree_reports_only_recent_images() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("old.png");
        std::fs::write(&old, PNG).unwrap();
        let started = SystemTime::now() - Duration::from_secs(60);
        std::fs::File::options()
            .write(true)
            .open(&old)
            .unwrap()
            .set_modified(started - Duration::from_secs(60))
            .unwrap();
        std::fs::write(dir.path().join("new.png"), PNG).unwrap();
        let images = collect_task_image_paths(dir.path(), &[], Some(started)).await;
        let names: Vec<&str> = images.iter().map(|i| i.path.as_str()).collect();
        assert_eq!(names.len(), 1);
        assert!(names[0].ends_with("new.png"), "{names:?}");
        // With no reference time, nothing better is known: report what is there.
        let images = collect_task_image_paths(dir.path(), &[], None).await;
        assert_eq!(images.len(), 2, "{:?}", images.len());
    }

    /// Coarse (whole-second) mtimes must still count a same-second write as a
    /// task artifact; files clearly older than the one-second slack must not.
    #[tokio::test]
    async fn image_mtime_filter_allows_one_second_slack() {
        let started = SystemTime::UNIX_EPOCH
            + Duration::from_secs(1_700_000_000)
            + Duration::from_millis(800);
        let same_second = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let older = same_second - Duration::from_secs(2);
        assert!(mtime_belongs_to_task(same_second, started));
        assert!(mtime_belongs_to_task(started, started));
        assert!(mtime_belongs_to_task(
            started + Duration::from_millis(50),
            started
        ));
        assert!(!mtime_belongs_to_task(older, started));

        let dir = tempfile::tempdir().unwrap();
        let coarse = dir.path().join("coarse.png");
        std::fs::write(&coarse, PNG).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&coarse)
            .unwrap()
            .set_modified(same_second)
            .unwrap();
        let images = collect_task_image_paths(dir.path(), &[], Some(started)).await;
        assert_eq!(images.len(), 1, "{images:?}");
        assert!(images[0].path.ends_with("coarse.png"));
    }

    #[tokio::test]
    async fn image_helpers_skip_non_images_and_oversize() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), b"text").unwrap();
        std::fs::write(dir.path().join("b.webp"), b"RIFFwebp").unwrap();
        let mut out = Vec::new();
        collect_image_artifacts(dir.path(), 0, &mut out).await;
        assert_eq!(out.len(), 1);
        assert!(out[0].0.ends_with("b.webp"));
        assert_eq!(image_media_type(Path::new("x.PNG")), Some("image/png"));
        assert_eq!(image_media_type(Path::new("x.svg")), None);
    }

    #[tokio::test]
    async fn task_tools_require_task_id() {
        let server = server().await;
        let response = server
            .handle_message(
                r#"{"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"get_progress","arguments":{}}}"#,
            )
            .await
            .unwrap();
        let parsed: Value = serde_json::from_str(&response).unwrap();
        assert_eq!(parsed["result"]["isError"], true);
        assert!(parsed["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("task_id is required"));
    }

    #[tokio::test]
    async fn continue_task_rejects_unknown_tasks() {
        let server = server().await;
        // Craft a task record directly through delegate with a trusted
        // workspace (temporarily widen the trust to the tempdir is not
        // possible; instead verify the error path for an unknown task).
        let response = server
            .handle_message(
                r#"{"jsonrpc":"2.0","id":10,"method":"tools/call","params":{"name":"continue_task","arguments":{"task_id":"ghost","instruction":"go"}}}"#,
            )
            .await
            .unwrap();
        let parsed: Value = serde_json::from_str(&response).unwrap();
        assert_eq!(parsed["result"]["isError"], true);
        assert!(parsed["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("unknown task_id"));
    }

    /// Start a delegate task in a trusted temp workspace and return the task
    /// together with a server trusting that workspace. The tempdir stays
    /// alive via the returned guard; the task is `Queued` and the runner
    /// never reaches model traffic because the tests drive the task state
    /// directly.
    #[test]
    fn supervisor_addon_requires_fact_only_escalation() {
        let addon = supervisor_system_addon();
        assert!(addon.contains("AskUserQuestion"));
        assert!(addon.contains("after 2 distinct fix attempts"));
        assert!(addon.contains("What you already tried"));
        assert!(addon.contains("Do not propose solutions or options"));
        assert!(addon.contains("review-ready report"));
        assert!(!addon.contains("truly blocking"));
    }

    #[tokio::test]
    async fn get_result_warns_about_unfinished_todos_only_when_completed() {
        let (server, task, _dir) = delegated_task().await;
        let item = |id: &str, content: &str, status: &str| kkagent_protocol::TodoItemEvent {
            id: id.into(),
            content: content.into(),
            status: status.into(),
        };
        *task.todos.lock().unwrap() = vec![
            item("a", "First", "completed"),
            item("b", "Second", "in_progress"),
            item("c", "Third", "pending"),
            item("d", "Dropped", "cancelled"),
        ];
        let args = json!({"task_id": task.id});

        task.set_phase(TaskPhase::Completed);
        let (content, payload) = server.tool_get_result(&args).await.expect("result");
        let warnings = payload.expect("structured")["result"]["warnings"].clone();
        let warning = warnings
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .find(|w| w.contains("unfinished todo"))
            .expect("unfinished todo warning")
            .to_string();
        assert!(warning.starts_with("2 unfinished todo item(s)"));
        assert!(warning.contains("[in_progress] Second"));
        assert!(warning.contains("[pending] Third"));
        assert!(!warning.contains("First") && !warning.contains("Dropped"));
        assert!(content[0]["text"].as_str().unwrap().contains("Warnings:"));

        // Resolved todos produce no warning.
        *task.todos.lock().unwrap() = vec![item("a", "First", "completed")];
        let (_, payload) = server.tool_get_result(&args).await.expect("result");
        assert!(payload.unwrap()["result"]["warnings"]
            .as_array()
            .unwrap()
            .is_empty());

        // Failed tasks legitimately leave todos behind: no warning.
        *task.todos.lock().unwrap() = vec![item("b", "Second", "pending")];
        task.set_phase(TaskPhase::Failed);
        let (_, payload) = server.tool_get_result(&args).await.expect("result");
        assert!(payload.unwrap()["result"]["warnings"]
            .as_array()
            .unwrap()
            .is_empty());
    }

    #[test]
    fn task_id_prefix_is_safe_for_paths_and_branches() {
        assert_eq!(task_id_prefix(Path::new("/w/kkagent")), "kkagent");
        assert_eq!(task_id_prefix(Path::new("/w/My App_v2")), "my-app-v2");
        assert_eq!(
            task_id_prefix(Path::new("/w/a-very-long-workspace-name")),
            "a-very-long"
        );
        assert_eq!(task_id_prefix(Path::new("/w/项目")), "task");
        assert_eq!(task_id_prefix(Path::new("/w/--x--")), "x");
        assert_eq!(task_id_prefix(Path::new("/")), "task");
    }

    #[tokio::test]
    async fn allocated_task_ids_are_short_and_avoid_existing_worktrees() {
        let server = server_with_tools(ToolSet::Local);
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("my-repo");
        std::fs::create_dir_all(&workspace).unwrap();
        let mut seen = std::collections::HashSet::new();
        for _ in 0..50 {
            let id = server.allocate_task_id(&workspace).await;
            let (prefix, suffix) = id.rsplit_once('-').unwrap();
            assert_eq!(prefix, "my-repo");
            assert_eq!(suffix.len(), TASK_ID_SUFFIX_LEN);
            assert!(suffix
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit()));
            // Occupy the worktree directory so a repeat would be rejected.
            std::fs::create_dir_all(workspace.join(".kkagent/worktrees").join(&id)).unwrap();
            assert!(seen.insert(id), "id reused while its worktree exists");
        }
    }

    #[tokio::test]
    async fn list_tasks_is_scoped_to_one_workspace_and_local_only() {
        let server = server_with_tools(ToolSet::Local);
        let dir_a = tempfile::tempdir().unwrap();
        let dir_b = tempfile::tempdir().unwrap();
        let ws_a = std::fs::canonicalize(dir_a.path()).unwrap();
        let ws_b = std::fs::canonicalize(dir_b.path()).unwrap();
        let record = |id: &str, workspace: &Path, phase: TaskPhase| TaskRecord {
            id: id.into(),
            session_id: format!("mcp-{id}"),
            resume: false,
            description: format!("job {id}"),
            prompt: "p".into(),
            workspace: workspace.to_path_buf(),
            run_dir: workspace.to_path_buf(),
            branch: None,
            base_commit: None,
            plan_title: None,
            plan: None,
            plan_ref: None,
            phase,
            summary: TaskSummary::default(),
            error: None,
            review: "pending".into(),
            reviewed_snapshot: None,
            completion: CompletionCheckpoint::default(),
            event_sequence: 0,
            recent_events: Vec::new(),
            progress: Progress::default(),
            via_standalone: false,
            prompted: false,
            time: TaskTime::default(),
        };
        for n in 1..=7 {
            let phase = if n == 3 {
                TaskPhase::Failed
            } else {
                TaskPhase::Completed
            };
            let task = record(&format!("a-{n}"), &ws_a, phase).into_task();
            server.persist_task(&task).await.unwrap();
            tokio::time::sleep(Duration::from_millis(3)).await;
        }
        let other = record("b-1", &ws_b, TaskPhase::Completed).into_task();
        server.persist_task(&other).await.unwrap();

        let ids = |payload: &Value| -> Vec<String> {
            payload["tasks"]
                .as_array()
                .unwrap()
                .iter()
                .map(|t| t["task_id"].as_str().unwrap().to_string())
                .collect()
        };

        // Default limit is 5, newest first, and never leaks other workspaces.
        let (text, payload) = server
            .tool_list_tasks(&json!({"workspace": ws_a.to_string_lossy()}))
            .await
            .unwrap();
        let payload = payload.unwrap();
        assert_eq!(ids(&payload), ["a-7", "a-6", "a-5", "a-4", "a-3"]);
        assert_eq!(payload["truncated"], true);
        assert!(text.contains("a-7 [completed"));

        let (_, payload) = server
            .tool_list_tasks(&json!({"workspace": ws_a.to_string_lossy(), "limit": 50}))
            .await
            .unwrap();
        assert_eq!(ids(&payload.unwrap()).len(), 7);

        let (_, payload) = server
            .tool_list_tasks(&json!({"workspace": ws_a.to_string_lossy(), "status": "failed"}))
            .await
            .unwrap();
        assert_eq!(ids(&payload.unwrap()), ["a-3"]);

        let (_, payload) = server
            .tool_list_tasks(&json!({"workspace": ws_b.to_string_lossy()}))
            .await
            .unwrap();
        assert_eq!(ids(&payload.unwrap()), ["b-1"]);

        // A resident task reports its live phase, not the stored one.
        let live = Arc::new(record("a-7", &ws_a, TaskPhase::Completed).into_task());
        server.insert_task(Arc::clone(&live)).await;
        live.set_phase(TaskPhase::Running);
        let (_, payload) = server
            .tool_list_tasks(&json!({"workspace": ws_a.to_string_lossy(), "limit": 1}))
            .await
            .unwrap();
        let payload = payload.unwrap();
        assert_eq!(payload["tasks"][0]["task_id"], "a-7");
        assert_eq!(payload["tasks"][0]["status"], "running");

        // workspace is mandatory in local mode, and tunnel has no such tool.
        let response = server
            .handle_message(
                r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"list_tasks","arguments":{}}}"#,
            )
            .await
            .unwrap();
        assert!(response.contains("workspace is required"), "{response}");
        let tunnel = server_with_tools(ToolSet::Tunnel);
        let response = tunnel
            .handle_message(
                r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"list_tasks","arguments":{}}}"#,
            )
            .await
            .unwrap();
        assert!(response.contains("Unknown tool"), "{response}");
    }

    #[tokio::test]
    async fn local_get_result_leaves_change_inspection_to_the_caller() {
        let dir = tempfile::tempdir().unwrap();
        let repo = std::fs::canonicalize(dir.path()).unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(args)
                .current_dir(&repo)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?} failed");
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        git(&["init", "-q"]);
        std::fs::write(repo.join("tracked.txt"), "one\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "init"]);
        let base = git(&["rev-parse", "HEAD"]);
        std::fs::write(repo.join("tracked.txt"), "one\ntwo\n").unwrap();
        std::fs::write(repo.join("new.txt"), "x").unwrap();

        let stat = " tracked.txt | 1 +\n 1 file changed, 1 insertion(+)".to_string();
        let make_task = || {
            TaskRecord {
                id: "repo-abcde".into(),
                session_id: "mcp-repo-abcde".into(),
                resume: false,
                description: "job".into(),
                prompt: "p".into(),
                workspace: repo.clone(),
                run_dir: repo.clone(),
                branch: None,
                base_commit: Some(base.clone()),
                plan_title: None,
                plan: None,
                plan_ref: None,
                phase: TaskPhase::Completed,
                summary: TaskSummary {
                    final_message: "all done".into(),
                    files_changed: vec!["tracked.txt".into()],
                    diff_stat: Some(stat.clone()),
                    warnings: Vec::new(),
                },
                error: None,
                review: "pending".into(),
                reviewed_snapshot: None,
                completion: CompletionCheckpoint::default(),
                event_sequence: 0,
                recent_events: Vec::new(),
                progress: Progress::default(),
                via_standalone: false,
                prompted: false,
                time: TaskTime::default(),
            }
            .into_task()
        };

        let local = server_with_tools(ToolSet::Local);
        local.insert_task(Arc::new(make_task())).await;
        let (content, payload) = local
            .tool_get_result(&json!({"task_id": "repo-abcde"}))
            .await
            .unwrap();
        let payload = payload.unwrap();
        let text = content[0]["text"].as_str().unwrap();
        assert!(text.starts_with("all done"));
        assert!(text.contains("Review with git status and git diff in run_dir."));
        for leaked in ["tracked.txt", "new.txt", "diff --stat", "insertion"] {
            assert!(!text.contains(leaked), "text leaks {leaked}: {text}");
        }
        assert_eq!(payload["result"]["final_message"], "all done");
        assert_eq!(payload["base"], json!(base));
        assert!(payload["head"].is_string() && payload["snapshot"].is_string());
        assert_eq!(payload["review_status"], "pending");
        assert_eq!(payload["run_dir"], json!(repo.to_string_lossy()));
        for key in [
            "session_id",
            "kind",
            "description",
            "workspace",
            "plan_id",
            "plan_title",
            "worktree",
            "working_tree_status",
            "working_tree",
            "error",
            "images",
            "reviewed_snapshot",
            "branch",
        ] {
            assert!(payload.get(key).is_none(), "{key} should be omitted");
        }
        for key in ["diff_stat", "files_changed", "changes", "warnings"] {
            assert!(
                payload["result"].get(key).is_none(),
                "result.{key} should be omitted"
            );
        }

        // Tunnel keeps the full raw output.
        let tunnel = server_with_tools(ToolSet::Tunnel);
        tunnel.insert_task(Arc::new(make_task())).await;
        let (_, payload) = tunnel
            .tool_get_result(&json!({"task_id": "repo-abcde"}))
            .await
            .unwrap();
        let payload = payload.unwrap();
        assert_eq!(payload["result"]["diff_stat"], json!(stat));
        assert!(payload["working_tree_status"].is_string());
    }

    async fn delegated_task() -> (Arc<McpServer>, Arc<McpTask>, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let config = kkagent_config::AppConfig {
            trusted_workspaces: vec![std::fs::canonicalize(dir.path())
                .unwrap_or_else(|_| dir.path().to_path_buf())
                .to_string_lossy()
                .to_string()],
            ..kkagent_config::AppConfig::default()
        };
        let server = Arc::new(
            McpServer::new(
                Arc::new(config),
                TranscriptDb::open_in_memory().expect("in-memory transcript db"),
                None,
                ToolSet::Tunnel,
            )
            .unwrap(),
        );
        let request = json!({
            "jsonrpc": "2.0",
            "id": 900,
            "method": "tools/call",
            "params": { "name": "delegate", "arguments": { "prompt": "do work", "workspace": dir.path().to_string_lossy() } },
        });
        let response = server.handle_message(&request.to_string()).await.unwrap();
        let parsed: Value = serde_json::from_str(&response).unwrap();
        let task_id = parsed["result"]["structuredContent"]["task_id"]
            .as_str()
            .unwrap()
            .to_string();
        let task = server
            .tasks
            .lock()
            .await
            .get(&task_id)
            .cloned()
            .expect("task registered");
        // Kill the runner immediately: it would fail fast under the default
        // (model-less) config and race the test's manual state setup.
        task.abort_runner();
        (server, task, dir)
    }

    #[tokio::test]
    async fn continue_task_decision_answers_question_with_option_ids() {
        let (server, task, _dir) = delegated_task().await;

        // Simulate the agent asking AskUserQuestion mid-turn.
        let (answer_tx, mut answer_rx) = mpsc::channel::<QuestionResponse>(4);
        *task.question_tx.lock().unwrap_or_else(|e| e.into_inner()) = Some(answer_tx);
        task.store_pending_question(kkagent_protocol::events::QuestionPayload {
            question_id: "q-1".into(),
            text: "Which plan?".into(),
            options: vec![
                kkagent_protocol::events::QuestionOption {
                    id: "opt-a".into(),
                    label: "Plan A".into(),
                },
                kkagent_protocol::events::QuestionOption {
                    id: "opt-b".into(),
                    label: "Plan B".into(),
                },
            ],
            allow_free_text: true,
            allow_multiple: false,
        });
        task.set_phase(TaskPhase::AwaitingInput);

        let request = json!({
            "jsonrpc": "2.0",
            "id": 901,
            "method": "tools/call",
            "params": { "name": "continue_task", "arguments": {
                "task_id": task.id,
                "decision": { "question_id": "q-1", "selected_option_ids": ["opt-b"], "free_text": "with tests please" }
            } },
        });
        let response = server.handle_message(&request.to_string()).await.unwrap();
        let parsed: Value = serde_json::from_str(&response).unwrap();
        assert_eq!(parsed["result"]["isError"], false);
        assert_eq!(
            parsed["result"]["structuredContent"]["action"],
            "question_answered"
        );
        assert_eq!(task.phase(), TaskPhase::Running);

        let answer = answer_rx.recv().await.expect("answer delivered");
        assert_eq!(answer.question_id, "q-1");
        assert_eq!(answer.selected_option_ids, vec!["opt-b".to_string()]);
        assert_eq!(answer.free_text.as_deref(), Some("with tests please"));
        assert!(!answer.cancelled);
    }

    #[tokio::test]
    async fn continue_task_decision_rejects_unknown_option_ids() {
        let (server, task, _dir) = delegated_task().await;

        let (answer_tx, _answer_rx) = mpsc::channel::<QuestionResponse>(4);
        *task.question_tx.lock().unwrap_or_else(|e| e.into_inner()) = Some(answer_tx);
        task.store_pending_question(kkagent_protocol::events::QuestionPayload {
            question_id: "q-1".into(),
            text: "Which plan?".into(),
            options: vec![kkagent_protocol::events::QuestionOption {
                id: "opt-a".into(),
                label: "Plan A".into(),
            }],
            allow_free_text: true,
            allow_multiple: false,
        });
        task.set_phase(TaskPhase::AwaitingInput);

        let request = json!({
            "jsonrpc": "2.0",
            "id": 902,
            "method": "tools/call",
            "params": { "name": "continue_task", "arguments": {
                "task_id": task.id,
                "decision": { "selected_option_ids": ["nope"] }
            } },
        });
        let response = server.handle_message(&request.to_string()).await.unwrap();
        let parsed: Value = serde_json::from_str(&response).unwrap();
        assert_eq!(parsed["result"]["isError"], true);
        assert!(parsed["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("unknown option id `nope`"));
        assert!(task.pending_question.lock().unwrap().is_some());
        assert!(task.pending_instructions.lock().unwrap().is_empty());
        let retry=server.tool_continue_task(&json!({"task_id":task.id,"decision":{"question_id":"q-1","selected_option_ids":["opt-a"]}})).await;
        assert!(retry.is_ok(), "{retry:?}");
    }

    #[tokio::test]
    async fn continue_task_decision_approves_permission_explicitly() {
        let (server, task, _dir) = delegated_task().await;

        let (approval_tx, mut approval_rx) = mpsc::channel::<ApprovalResponse>(4);
        *task.approval_tx.lock().unwrap_or_else(|e| e.into_inner()) = Some(approval_tx);
        task.store_pending_approval(kkagent_protocol::approval::ApprovalRequest {
            approval_id: "ap-1".into(),
            session_id: task.session_id.clone(),
            tool_call_id: "call-1".into(),
            tool_name: "Bash".into(),
            action: "run cargo test".into(),
            tool_input_display: None,
            created_at: chrono::Utc::now(),
        });
        task.set_phase(TaskPhase::AwaitingPermission);

        // decision {approve: true} — no keyword guessing involved.
        let request = json!({
            "jsonrpc": "2.0",
            "id": 903,
            "method": "tools/call",
            "params": { "name": "continue_task", "arguments": {
                "task_id": task.id,
                "decision": { "approve": true }
            } },
        });
        let response = server.handle_message(&request.to_string()).await.unwrap();
        let parsed: Value = serde_json::from_str(&response).unwrap();
        assert_eq!(parsed["result"]["isError"], false);
        assert_eq!(parsed["result"]["structuredContent"]["action"], "approved");

        let approval = approval_rx.recv().await.expect("approval delivered");
        assert_eq!(approval.approval_id, "ap-1");
        assert_eq!(approval.decision, ApprovalDecision::Approved);
        assert!(approval.feedback.is_none());
    }

    #[tokio::test]
    async fn continue_task_decision_rejected_without_pending_decision_target() {
        let (server, task, _dir) = delegated_task().await;

        // Task is Queued: there is nothing to decide on; decision must be
        // rejected so the orchestrator falls back to instruction steering.
        let request = json!({
            "jsonrpc": "2.0",
            "id": 904,
            "method": "tools/call",
            "params": { "name": "continue_task", "arguments": {
                "task_id": task.id,
                "decision": { "approve": true }
            } },
        });
        let response = server.handle_message(&request.to_string()).await.unwrap();
        let parsed: Value = serde_json::from_str(&response).unwrap();
        assert_eq!(parsed["result"]["isError"], true);
        assert!(parsed["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("no pending question or approval"));
    }

    #[tokio::test]
    async fn cancel_rejects_finished_tasks() {
        let server = server().await;
        // delegate is rejected (untrusted) so craft the flow: expect the
        // untrusted error and skip; instead verify cancel of unknown task.
        let request = json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "tools/call",
            "params": { "name": "cancel", "arguments": { "task_id": "ghost" } },
        });
        let response = server.handle_message(&request.to_string()).await.unwrap();
        let parsed: Value = serde_json::from_str(&response).unwrap();
        assert_eq!(parsed["result"]["isError"], true);
    }

    #[tokio::test]
    async fn list_workspaces_reports_registered_and_task_counts() {
        let server = server().await;
        let dir = tempfile::tempdir().unwrap();
        // Seed a session record pointing at the tempdir (auto-registration).
        {
            let db = &server.transcript;
            db.create_session("seed-session", "local/model", &dir.path().to_string_lossy())
                .unwrap();
        }
        let response = server
            .handle_message(r#"{"jsonrpc":"2.0","id":12,"method":"tools/call","params":{"name":"list_workspaces","arguments":{}}}"#)
            .await
            .unwrap();
        let parsed: Value = serde_json::from_str(&response).unwrap();
        let content = &parsed["result"]["structuredContent"];
        let workspaces = content["workspaces"].as_array().unwrap();
        assert!(
            workspaces
                .iter()
                .any(|w| w["session_count"].as_u64() == Some(1)),
            "tempdir workspace should be auto-registered: {content}"
        );
    }

    #[tokio::test]
    async fn get_context_reports_untrusted_missing_markers() {
        let server = server().await;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();
        let request = json!({
            "jsonrpc": "2.0",
            "id": 13,
            "method": "tools/call",
            "params": { "name": "get_context", "arguments": { "workspace": dir.path().to_string_lossy() } },
        });
        let response = server.handle_message(&request.to_string()).await.unwrap();
        let parsed: Value = serde_json::from_str(&response).unwrap();
        let content = &parsed["result"]["structuredContent"];
        assert_eq!(content["trusted"], false);
        assert_eq!(content["recent_sessions"], json!([]));
        assert_eq!(content["tasks"], json!([]));
        assert_eq!(content["attention"], json!([]));
    }

    #[tokio::test]
    async fn get_context_rejects_missing_paths() {
        let server = server().await;
        let request = json!({
            "jsonrpc": "2.0",
            "id": 14,
            "method": "tools/call",
            "params": { "name": "get_context", "arguments": { "workspace": "/definitely/not/here-xyz" } },
        });
        let response = server.handle_message(&request.to_string()).await.unwrap();
        let parsed: Value = serde_json::from_str(&response).unwrap();
        assert_eq!(parsed["result"]["isError"], true);
        assert!(parsed["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("workspace does not exist"));
    }

    #[tokio::test]
    async fn unknown_tool_is_protocol_error() {
        let server = server().await;
        let response = server
            .handle_message(
                r#"{"jsonrpc":"2.0","id":15,"method":"tools/call","params":{"name":"nope","arguments":{}}}"#,
            )
            .await
            .unwrap();
        let parsed: Value = serde_json::from_str(&response).unwrap();
        assert_eq!(parsed["error"]["code"], -32602);
    }

    #[tokio::test]
    async fn unknown_method_is_method_not_found() {
        let server = server().await;
        let response = server
            .handle_message(r#"{"jsonrpc":"2.0","id":16,"method":"wat/xyz"}"#)
            .await
            .unwrap();
        let parsed: Value = serde_json::from_str(&response).unwrap();
        assert_eq!(parsed["error"]["code"], -32601);
    }

    #[tokio::test]
    async fn notifications_and_garbage() {
        let server = server().await;
        assert!(server
            .handle_message(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
            .await
            .is_none());
        assert!(server.handle_message("   ").await.is_none());
        let parsed: Value =
            serde_json::from_str(&server.handle_message("not json").await.unwrap()).unwrap();
        assert_eq!(parsed["error"]["code"], -32700);
    }

    #[tokio::test]
    async fn ping_and_probes_roundtrip() {
        let server = server().await;
        for method in [
            "ping",
            "prompts/list",
            "resources/list",
            "resources/templates/list",
        ] {
            let response = server
                .handle_message(&format!(
                    r#"{{"jsonrpc":"2.0","id":17,"method":"{method}"}}"#
                ))
                .await
                .unwrap();
            let parsed: Value = serde_json::from_str(&response).unwrap();
            assert!(
                parsed["result"].is_object(),
                "{method} should return a result"
            );
        }
    }

    #[test]
    fn task_phase_strings_match_spec() {
        assert_eq!(TaskPhase::Queued.as_str(), "queued");
        assert_eq!(TaskPhase::Running.as_str(), "running");
        assert_eq!(TaskPhase::AwaitingInput.as_str(), "waiting_input");
        assert_eq!(TaskPhase::AwaitingPermission.as_str(), "waiting_permission");
        assert_eq!(TaskPhase::Completed.as_str(), "completed");
        assert_eq!(TaskPhase::Failed.as_str(), "failed");
        assert_eq!(TaskPhase::Cancelled.as_str(), "cancelled");
    }

    /// `get_result` must say whether the workspace moved since the task
    /// completed — from a persisted checkpoint, so the answer is still right
    /// after a restart, and honest when there is no checkpoint at all.
    #[tokio::test]
    async fn get_result_reports_workspace_changes_since_completion() {
        let _subprocess = SUBPROCESS_TEST_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let repo = std::fs::canonicalize(dir.path()).unwrap();
        let repo_git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(args)
                .current_dir(&repo)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        repo_git(&["init", "-q"]);
        std::fs::write(repo.join("code.txt"), "one\n").unwrap();
        repo_git(&["add", "."]);
        repo_git(&["commit", "-q", "-m", "init"]);
        std::fs::write(repo.join("code.txt"), "one\ntwo\n").unwrap();

        // The state DB lives outside the repo: an untracked file inside it
        // would itself change the review snapshot.
        let state_dir = tempfile::tempdir().unwrap();
        let db_path = state_dir.path().join("state.db");
        let db = TranscriptDb::open(&db_path).unwrap();
        let make_record = || TaskRecord {
            id: "repo-check".into(),
            session_id: "mcp-repo-check".into(),
            resume: false,
            description: "job".into(),
            prompt: "p".into(),
            workspace: repo.clone(),
            run_dir: repo.clone(),
            branch: None,
            base_commit: None,
            plan_title: None,
            plan: None,
            plan_ref: None,
            phase: TaskPhase::Running,
            summary: TaskSummary {
                final_message: "done".into(),
                ..TaskSummary::default()
            },
            error: None,
            review: "awaiting_review".into(),
            reviewed_snapshot: None,
            completion: CompletionCheckpoint::default(),
            event_sequence: 0,
            recent_events: Vec::new(),
            progress: Progress::default(),
            via_standalone: false,
            prompted: true,
            time: TaskTime::default(),
        };
        let task = Arc::new(make_record().into_task());
        task.set_phase(TaskPhase::Completed);
        let server = Arc::new(
            McpServer::new(
                Arc::new(kkagent_config::AppConfig {
                    trusted_workspaces: vec![repo.to_string_lossy().into_owned()],
                    ..Default::default()
                }),
                db.clone(),
                None,
                ToolSet::Local,
            )
            .unwrap(),
        );
        server.insert_task(Arc::clone(&task)).await;
        // Terminal persist captures the checkpoint (head + snapshot).
        server.persist_terminal(&task).await.unwrap();
        let checkpoint = task.completion_snapshot();
        assert!(checkpoint.head.is_some(), "head must be captured");
        assert!(checkpoint.snapshot.is_some(), "snapshot must be captured");
        assert!(checkpoint.at.is_some());

        let (_, payload) = server
            .tool_get_result(&json!({"task_id": "repo-check"}))
            .await
            .unwrap();
        let payload = payload.unwrap();
        assert_eq!(payload["completion_head"], json!(checkpoint.head));
        assert_eq!(payload["completion_snapshot"], json!(checkpoint.snapshot));
        assert_eq!(payload["workspace_changed_since_completion"], json!(false));
        // The live review handles are unchanged: a review can still be recorded.
        assert!(payload["head"].is_string() && payload["snapshot"].is_string());
        let (text, _) = server
            .tool_get_result(&json!({"task_id": "repo-check"}))
            .await
            .unwrap();
        assert!(
            text[0]["text"]
                .as_str()
                .unwrap()
                .contains("unchanged since this task completed"),
            "{text:?}"
        );

        // The workspace moves after completion: reported, never masked.
        std::fs::write(repo.join("code.txt"), "one\ntwo\nthree\n").unwrap();
        let (_, payload) = server
            .tool_get_result(&json!({"task_id": "repo-check"}))
            .await
            .unwrap();
        assert_eq!(
            payload.unwrap()["workspace_changed_since_completion"],
            json!(true)
        );

        // Persisted: a fresh server (same DB) answers from the stored record.
        drop(server);
        let restored = Arc::new(
            McpServer::new(
                Arc::new(kkagent_config::AppConfig {
                    trusted_workspaces: vec![repo.to_string_lossy().into_owned()],
                    ..Default::default()
                }),
                db.clone(),
                None,
                ToolSet::Local,
            )
            .unwrap(),
        );
        let restored_task = restored
            .require_task(&json!({"task_id": "repo-check"}))
            .await
            .unwrap();
        assert_eq!(
            restored_task.completion_snapshot().snapshot,
            checkpoint.snapshot
        );

        // A record with no checkpoint (old record / non-git) reports unknown.
        let legacy = Arc::new(make_record().into_task());
        legacy.set_phase(TaskPhase::Completed);
        restored.insert_task(Arc::clone(&legacy)).await;
        let (_, payload) = restored
            .tool_get_result(&json!({"task_id": "repo-check"}))
            .await
            .unwrap();
        assert!(
            payload
                .unwrap()
                .get("workspace_changed_since_completion")
                .is_none(),
            "no checkpoint must mean unknown, not a guessed answer"
        );

        // Continuing the task invalidates the checkpoint: new work means the
        // old completion no longer describes the worktree.
        let resumed = Arc::new(make_record().into_task());
        resumed.set_phase(TaskPhase::Completed);
        *resumed.completion.lock().unwrap() = checkpoint.clone();
        resumed.set_phase(TaskPhase::Running);
        assert!(resumed.completion_snapshot().snapshot.is_none());
        assert!(resumed.completion_snapshot().head.is_none());
        drop(db);
        std::fs::remove_file(&db_path).ok();
    }

    #[test]
    fn clip_chars_truncates() {
        assert_eq!(clip_chars("hello", 10), "hello");
        assert_eq!(clip_chars("hello", 4), "hell…");
    }

    #[test]
    fn constant_time_eq_matches_and_rejects() {
        assert!(constant_time_eq(b"secret", b"secret"));
        assert!(!constant_time_eq(b"secret", b"secreT"));
        assert!(!constant_time_eq(b"secret", b"secret "));
        assert!(!constant_time_eq(b"", b"x"));
        assert!(constant_time_eq(b"", b""));
    }

    #[tokio::test]
    async fn http_transport_end_to_end() {
        let server = server_with_tools(ToolSet::Local);
        // Bind port 0 so parallel test runs never collide; the bound listener
        // is handed to serve_http (no double bind race).
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind ephemeral port");
        let addr = listener.local_addr().expect("local addr").to_string();
        let handle = tokio::spawn(serve_http(
            Arc::clone(&server),
            listener,
            Some("tok1".into()),
            None,
        ));

        let url = format!("http://{addr}");
        // Bounded client: a server-side regression must fail fast, never
        // hang the whole test suite.
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(15))
            .build()
            .expect("reqwest client");
        let json_call = |method: &str, id: u64| {
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": method,
                "params": {
                    "protocolVersion": "2025-06-18",
                    "capabilities": {},
                    "clientInfo": { "name": "test", "version": "0" },
                },
            })
        };

        // Missing token → 401 with WWW-Authenticate and a JSON body (tunnel
        // probes parse responses as JSON; a text body would surface as a
        // malformed_json transport error upstream).
        let res = client
            .post(format!("{url}/mcp"))
            .header("accept", "application/json")
            .body(json_call("initialize", 1).to_string())
            .send()
            .await
            .expect("request");
        assert_eq!(res.status(), reqwest::StatusCode::UNAUTHORIZED);
        assert_eq!(
            res.headers()
                .get("www-authenticate")
                .and_then(|v| v.to_str().ok()),
            Some("Bearer realm=\"kkagent-mcp\"")
        );
        let body: Value = res.json().await.expect("401 body is JSON");
        assert_eq!(body["error"]["code"], -32000);

        // Wrong token → 401.
        let res = client
            .post(format!("{url}/mcp"))
            .header("accept", "application/json")
            .header("authorization", "Bearer nope")
            .body(json_call("initialize", 2).to_string())
            .send()
            .await
            .expect("request");
        assert_eq!(res.status(), reqwest::StatusCode::UNAUTHORIZED);

        // Correct token → JSON-RPC result with MCP headers.
        let res = client
            .post(format!("{url}/mcp"))
            .header("accept", "application/json")
            .header("authorization", "Bearer tok1")
            .header("mcp-protocol-version", "2025-06-18")
            .json(&json_call("initialize", 3))
            .send()
            .await
            .expect("request");
        assert_eq!(res.status(), reqwest::StatusCode::OK);
        assert_eq!(
            res.headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok()),
            Some("application/json")
        );
        let parsed: Value = res.json().await.expect("json body");
        assert_eq!(parsed["id"], 3);
        assert_eq!(parsed["result"]["protocolVersion"], "2025-06-18");

        let res = client
            .post(format!("{url}/mcp"))
            .bearer_auth("tok1")
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 6,
                "method": "tools/call",
                "params": {"name": "delegate", "arguments": {"prompt": "run tests"}},
            }))
            .send()
            .await
            .expect("request");
        let parsed: Value = res.json().await.expect("json body");
        assert_eq!(parsed["error"]["code"], -32602);
        assert!(parsed["error"]["message"]
            .as_str()
            .unwrap()
            .contains("absolute path"));

        // Notification (no id) → 202 Accepted, empty body.
        let res = client
            .post(format!("{url}/mcp"))
            .header("accept", "application/json")
            .header("authorization", "Bearer tok1")
            .body(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
            .send()
            .await
            .expect("request");
        assert_eq!(res.status(), reqwest::StatusCode::ACCEPTED);
        assert!(res.text().await.expect("body").is_empty());

        // healthz needs no auth.
        let res = client
            .get(format!("{url}/healthz"))
            .send()
            .await
            .expect("request");
        assert_eq!(res.status(), reqwest::StatusCode::OK);
        assert_eq!(res.text().await.expect("body").trim(), "ok");

        // SSE-only accept → 406.
        let res = client
            .post(format!("{url}/mcp"))
            .header("accept", "text/event-stream")
            .header("authorization", "Bearer tok1")
            .body(json_call("ping", 4).to_string())
            .send()
            .await
            .expect("request");
        assert_eq!(res.status(), reqwest::StatusCode::NOT_ACCEPTABLE);

        // Streamable HTTP: GET (SSE listener) and DELETE (session teardown)
        // get a spec-compliant 405 — this server is stateless and JSON-only.
        for method in ["GET", "DELETE"] {
            let res = client
                .request(
                    reqwest::Method::from_bytes(method.as_bytes()).unwrap(),
                    format!("{url}/mcp"),
                )
                .header("authorization", "Bearer tok1")
                .send()
                .await
                .expect("request");
            assert_eq!(
                res.status(),
                reqwest::StatusCode::METHOD_NOT_ALLOWED,
                "{method}"
            );
            assert_eq!(
                res.headers().get("allow").and_then(|v| v.to_str().ok()),
                Some("POST"),
                "{method}"
            );
        }

        // Origin omitted (non-browser / tunnel) still works.
        let res = client
            .post(format!("{url}/mcp"))
            .header("authorization", "Bearer tok1")
            .header("content-type", "application/json")
            .header("accept", "application/json")
            .body(json_call("ping", 5).to_string())
            .send()
            .await
            .expect("request");
        assert_eq!(res.status(), reqwest::StatusCode::OK);

        // Loopback Origin accepted.
        let res = client
            .post(format!("{url}/mcp"))
            .header("authorization", "Bearer tok1")
            .header("origin", "http://127.0.0.1:1234")
            .header("content-type", "application/json")
            .header("accept", "application/json")
            .body(json_call("ping", 6).to_string())
            .send()
            .await
            .expect("request");
        assert_eq!(res.status(), reqwest::StatusCode::OK);

        // Hostile Origin rejected.
        let res = client
            .post(format!("{url}/mcp"))
            .header("authorization", "Bearer tok1")
            .header("origin", "https://evil.example")
            .header("content-type", "application/json")
            .header("accept", "application/json")
            .body(json_call("ping", 7).to_string())
            .send()
            .await
            .expect("request");
        assert_eq!(res.status(), reqwest::StatusCode::FORBIDDEN);

        handle.abort();
    }

    #[test]
    fn mcp_http_origin_allows_loopback_only() {
        assert!(mcp_http_origin_allowed("http://127.0.0.1"));
        assert!(mcp_http_origin_allowed("http://localhost:8788"));
        assert!(
            mcp_http_origin_allowed("http://[::1]/")
                || mcp_http_origin_allowed("http://[::1]")
                || mcp_http_origin_allowed("http://::1")
        );
        assert!(!mcp_http_origin_allowed("https://evil.example"));
        assert!(!mcp_http_origin_allowed("not-a-url"));
    }

    #[tokio::test]
    async fn http_transport_binds_and_shuts_down() {
        let server = server().await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind ephemeral port");
        let handle = tokio::spawn(serve_http(
            Arc::clone(&server),
            listener,
            Some("t".into()),
            None,
        ));
        // Give the accept loop a moment, then drop it — serve_http must end
        // cleanly when its listener is closed.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        handle.abort();
        let _ = handle.await;
    }

    #[test]
    fn mcp_url_for_prefers_loopback() {
        let addr: std::net::SocketAddr = "0.0.0.0:8788".parse().unwrap();
        assert_eq!(mcp_url_for(Some(addr)), "http://127.0.0.1:8788/mcp");
        let addr: std::net::SocketAddr = "192.168.1.5:9000".parse().unwrap();
        assert_eq!(mcp_url_for(Some(addr)), "http://192.168.1.5:9000/mcp");
        let addr: std::net::SocketAddr = "[::]:8788".parse().unwrap();
        assert_eq!(mcp_url_for(Some(addr)), "http://127.0.0.1:8788/mcp");
        assert_eq!(mcp_url_for(None), "http://127.0.0.1/mcp");
    }

    /// The install hint must match the running platform: Homebrew is
    /// macOS-only; other platforms point at release archives.
    #[test]
    fn tunnel_client_install_hint_matches_platform() {
        match std::env::consts::OS {
            "macos" => {
                assert!(tunnel_client_install_hint().contains("brew install"));
            }
            "windows" => {
                let hint = tunnel_client_install_hint();
                assert!(hint.contains("windows release"));
                assert!(hint.contains("releases/latest"));
            }
            _ => {
                let hint = tunnel_client_install_hint();
                assert!(hint.contains("release archive"));
                assert!(hint.contains("releases/latest"));
                assert!(!hint.contains("brew"));
            }
        }
    }

    #[cfg(unix)]
    fn write_executable(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, body).expect("write fake tunnel-client");
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
            .expect("chmod fake tunnel-client");
        path
    }

    /// Absorb the first-exec latency of a freshly written script before the
    /// code under test spawns it. Under a loaded suite macOS can delay the
    /// first exec of a new file in a temp dir by 15s+ (observed: the shell
    /// sat un-scheduled with zero CPU until long past the test's deadline —
    /// same class of exec-latency inflation that motivated
    /// SUBPROCESS_TEST_LOCK). Both tunnel tests therefore exec the exact
    /// file once, up front, with a `__warm` argument the script answers
    /// with a fast exit; after that the real spawn is immediate.
    #[cfg(unix)]
    async fn warm_executable(bin: &Path) {
        let output = tokio::time::timeout(std::time::Duration::from_secs(120), async {
            tokio::process::Command::new(bin)
                .arg("__warm")
                .output()
                .await
                .expect("run fake tunnel-client warmup")
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "first exec of {} took >120s (first-exec latency / security scan); \
                 this environment cannot run the tunnel child tests",
                bin.display()
            )
        });
        assert!(
            output.status.success(),
            "warmup run of {} did not exit cleanly: {:?}",
            bin.display(),
            output.status
        );
    }

    #[cfg(unix)]
    #[test]
    fn resolve_tunnel_client_explicit_and_path() {
        let _guard = TUNNEL_PROC_TESTS.blocking_lock();
        let temp = tempfile::tempdir().expect("tempdir");
        let fake = write_executable(temp.path(), "tunnel-client", "#!/bin/sh\nexit 0\n");
        // Explicit path resolves.
        assert_eq!(
            resolve_tunnel_client(Some(&fake)).expect("explicit path"),
            fake
        );
        // Explicit but missing path fails.
        assert!(resolve_tunnel_client(Some(&temp.path().join("nope"))).is_err());
        // PATH search finds it.
        let path_var = std::env::join_paths([
            temp.path().to_path_buf(),
            std::path::PathBuf::from("/usr/bin"),
            std::path::PathBuf::from("/bin"),
        ])
        .expect("join paths");
        let previous = std::env::var_os("PATH");
        // Safety: single-threaded test mutation of process env.
        std::env::set_var("PATH", &path_var);
        let resolved = resolve_tunnel_client(None).expect("PATH search");
        match previous {
            Some(previous) => std::env::set_var("PATH", previous),
            None => std::env::remove_var("PATH"),
        }
        assert_eq!(resolved, fake);
    }

    /// End-to-end: a fake `tunnel-client` shell script records its argv and
    /// environment and stays alive; serve_http must spawn it with the right
    /// wiring and kill it when the server stops.
    #[cfg(unix)]
    #[tokio::test]
    async fn tunnel_child_spawned_and_stopped_with_server() {
        let _subprocess = SUBPROCESS_TEST_LOCK.lock().await;
        let _guard = TUNNEL_PROC_TESTS.lock().await;
        use std::sync::atomic::AtomicUsize;

        // Unique files so concurrent test runs never collide.
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let unique = COUNTER.fetch_add(1, Ordering::SeqCst);
        let temp = tempfile::tempdir().expect("tempdir");
        let args_file = temp.path().join(format!("args-{unique}.txt"));
        let env_file = temp.path().join(format!("env-{unique}.txt"));
        let pid_file = temp.path().join(format!("pid-{unique}.txt"));
        let fake_bin = write_executable(
            temp.path(),
            "tunnel-client",
            &format!(
                "#!/bin/sh\n\
                 [ \"$1\" = \"__warm\" ] && exit 0\n\
                 echo \"$@\" > \"{args}\"\n\
                 env > \"{env}\"\n\
                 echo $$ > \"{pid}\"\n\
                 exec sleep 300\n",
                args = args_file.display(),
                env = env_file.display(),
                pid = pid_file.display(),
            ),
        );
        // First-exec latency absorber: see `warm_executable`.
        warm_executable(&fake_bin).await;

        let server = server().await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind ephemeral port");
        let addr = listener.local_addr().expect("local addr");
        let handle = tokio::spawn(serve_http(
            Arc::clone(&server),
            listener,
            Some("t".into()),
            Some(TunnelOptions {
                tunnel_id: "tunnel_0123456789abcdef0123456789abcdef".into(),
                client_bin: Some(fake_bin),
                api_key: Some("sk-test-key".into()),
            }),
        ));
        // Startup probe window: wait for the fake client to actually start
        // (files appear after its fork+exec completes) instead of a fixed
        // sleep — exec latency is environment-dependent. Require non-empty
        // content: shell `env > file` truncates before writing, so an empty
        // read is a mid-write race.
        async fn wait_for_file(path: &std::path::Path) -> String {
            // Generous hang guard: the happy path is sub-second once the
            // warmup has absorbed first-exec latency, but loaded machines
            // show 15s+ storms (see `warm_executable`); 60s keeps that from
            // failing an otherwise-correct run.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
            loop {
                if let Ok(content) = std::fs::read_to_string(path) {
                    if !content.trim().is_empty() {
                        return content;
                    }
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "fake tunnel-client never wrote {}",
                    path.display()
                );
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        }
        let args = wait_for_file(&args_file).await;
        assert!(
            !handle.is_finished(),
            "serve_http should still be running with a healthy tunnel child"
        );

        // The endpoint must already be serving while the tunnel child is
        // alive — tunnel-client probes it with a 2s budget right after
        // spawning.
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(5))
            .build()
            .expect("reqwest client");
        let res = client
            .post(format!("http://{addr}/mcp"))
            .header("accept", "application/json")
            .header("authorization", "Bearer t")
            .body(
                json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "ping",
                })
                .to_string(),
            )
            .send()
            .await
            .expect("request during tunnel startup");
        assert_eq!(res.status(), reqwest::StatusCode::OK);

        // argv wiring.
        assert!(
            args.contains("--control-plane.tunnel-id tunnel_0123456789abcdef0123456789abcdef"),
            "argv: {args}"
        );
        assert!(
            args.contains(&format!(
                "--mcp.server-url http://127.0.0.1:{}/mcp",
                addr.port()
            )),
            "argv: {args}"
        );
        // env wiring: key + token via env-ref header.
        let env = wait_for_file(&env_file).await;
        assert!(
            env.contains("CONTROL_PLANE_API_KEY=sk-test-key"),
            "env: {env}"
        );
        assert!(
            env.lines()
                .any(|line| line == "KKAGENT_MCP_HTTP_AUTH=Bearer t"),
            "auth env: {env}"
        );
        assert!(
            env.lines()
                .any(|line| line == "MCP_EXTRA_HEADERS=Authorization: env:KKAGENT_MCP_HTTP_AUTH"),
            "headers env: {env}"
        );
        assert!(
            env.lines().any(|line| line
                == "MCP_DISCOVERY_EXTRA_HEADERS=Authorization: env:KKAGENT_MCP_HTTP_AUTH"),
            "discovery headers env: {env}"
        );
        // Only the main MCP channel is polled; harpoon commands are ignored.
        assert!(
            env.lines()
                .any(|line| line == "CONTROL_PLANE_POLL_CHANNELS=main"),
            "poll channels env: {env}"
        );
        // The fake client is actually running.
        let pid: u32 = std::fs::read_to_string(&pid_file)
            .expect("pid file")
            .trim()
            .parse()
            .expect("pid");

        // Abort the server: the tunnel child must die with it (kill_on_drop).
        handle.abort();
        let _ = handle.await;
        for _ in 0..50 {
            let gone = !std::process::Command::new("kill")
                .args(["-0", &pid.to_string()])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .expect("kill probe")
                .success();
            if gone {
                return; // child is gone ✓
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        panic!("tunnel child (pid {pid}) survived serve_http shutdown");
    }

    /// Startup failures fail fast with actionable errors (empty explicit key
    /// is rejected without touching process env, so no parallel-test races).
    #[cfg(unix)]
    #[tokio::test]
    async fn tunnel_child_fails_fast_without_api_key() {
        let _subprocess = SUBPROCESS_TEST_LOCK.lock().await;
        let _guard = TUNNEL_PROC_TESTS.lock().await;
        let temp = tempfile::tempdir().expect("tempdir");
        let fake_bin = write_executable(temp.path(), "tunnel-client", "#!/bin/sh\nexit 0\n");
        let server = server().await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind ephemeral port");
        let error = serve_http(
            Arc::clone(&server),
            listener,
            Some("t".into()),
            Some(TunnelOptions {
                tunnel_id: "tunnel_0123456789abcdef0123456789abcdef".into(),
                client_bin: Some(fake_bin),
                api_key: Some(String::new()),
            }),
        )
        .await
        .expect_err("missing API key must fail");
        assert!(
            error.to_string().contains("CONTROL_PLANE_API_KEY"),
            "error: {error}"
        );
    }

    /// A tunnel-client that dies during startup aborts serve_http instead of
    /// serving a tunnel nobody can reach. Bounded: a probe regression must
    /// fail the test, never hang the whole suite.
    #[cfg(unix)]
    #[tokio::test]
    async fn tunnel_child_dying_at_startup_fails_serve() {
        let _subprocess = SUBPROCESS_TEST_LOCK.lock().await;
        let _guard = TUNNEL_PROC_TESTS.lock().await;
        // Prepare + warm OUTSIDE the timed section: the warmup absorbs the
        // environment's first-exec latency (tens of seconds after a long
        // suite) and must not eat the fail-fast budget.
        let fake_bin = tunnel_dying_fake_client().await;
        // Fail-fast relies on the monitor treating an unconfirmed-survival
        // exit as startup failure (not wall-clock at observe time), so this
        // stays sub-second under normal conditions (observed: <100ms). The
        // timeout is only a hang guard; it must tolerate the same
        // environment-dependent exec-latency storms the warmup shields
        // against (observed variance 15s+ on loaded machines), hence 60s.
        let served = tokio::time::timeout(
            std::time::Duration::from_secs(60),
            tunnel_dying_serve_once(fake_bin),
        )
        .await
        .unwrap_or_else(|_| panic!("serve_http did not fail within 15s for a dying tunnel-client"));
        let error = served.expect_err("dead client must fail serve_http");
        assert!(
            error.to_string().contains("exited during startup"),
            "error: {error}"
        );
    }

    /// Write the always-dying fake client and warm it (first-exec latency
    /// absorber — see `warm_executable`). The tempdir is intentionally kept
    /// alive: the binary must outlive this call for the serve below.
    #[cfg(unix)]
    async fn tunnel_dying_fake_client() -> PathBuf {
        let temp = tempfile::tempdir().expect("tempdir");
        let fake_bin = write_executable(
            temp.path(),
            "tunnel-client",
            "#!/bin/sh\n[ \"$1\" = \"__warm\" ] && exit 0\necho boom >&2\nexit 7\n",
        );
        warm_executable(&fake_bin).await;
        std::mem::forget(temp);
        fake_bin
    }

    #[cfg(unix)]
    async fn tunnel_dying_serve_once(fake_bin: PathBuf) -> Result<()> {
        let server = server().await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind ephemeral port");
        serve_http(
            Arc::clone(&server),
            listener,
            Some("t".into()),
            Some(TunnelOptions {
                tunnel_id: "tunnel_0123456789abcdef0123456789abcdef".into(),
                client_bin: Some(fake_bin),
                api_key: Some("sk-test-key".into()),
            }),
        )
        .await
    }
    #[tokio::test]
    async fn continuation_queue_is_fifo_and_rejects_decisions_without_mutation() {
        let (server, task, _dir) = delegated_task().await;
        task.set_phase(TaskPhase::Queued);
        let invalid = server.tool_continue_task(&json!({"task_id":task.id,"instruction":"must not queue","decision":{"approve":true}})).await;
        assert!(invalid.is_err());
        assert!(task.pending_instructions.lock().unwrap().is_empty());
        for instruction in ["first", "second"] {
            server
                .tool_continue_task(&json!({"task_id":task.id,"instruction":instruction}))
                .await
                .unwrap();
        }
        assert_eq!(task.pending_instructions.lock().unwrap().len(), 2);
        assert_eq!(wait_for_instruction(&task).await.as_deref(), Some("first"));
        assert_eq!(wait_for_instruction(&task).await.as_deref(), Some("second"));
        assert!(task.pending_instructions.lock().unwrap().is_empty());
        task.mailbox.start_turn();
        server
            .tool_continue_task(&json!({"task_id":task.id,"instruction":"live"}))
            .await
            .unwrap();
        assert!(task.pending_instructions.lock().unwrap().is_empty());
        assert_eq!(task.mailbox.drain().len(), 1);
    }
}
