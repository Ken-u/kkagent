//! Remote workspace support: SSH bridge, remote server connection,
//! workspace routing, and event forwarding.

use anyhow::{Context, Result};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, watch, Mutex, RwLock};

use kkagent_protocol::Frame;
use kkagent_rpc::{RpcClient, RpcConnectionState};

// ---------------------------------------------------------------------------
// Bridge (runs on remote host)
// ---------------------------------------------------------------------------

/// Bidirectional proxy: stdin/stdout ↔ local UDS.
///
/// stdout carries only NDJSON RPC frames. All diagnostics go to stderr.
pub async fn run_bridge(listen: Option<String>) -> Result<()> {
    let socket_path = listen
        .map(PathBuf::from)
        .unwrap_or_else(kkagent_config::default_server_socket_path);

    eprintln!("kkagent bridge: connecting to {}", socket_path.display());

    let uds = kkagent_rpc::transport::uds::connect_uds(&socket_path)
        .await
        .with_context(|| {
            format!(
                "bridge: cannot connect to local server at {}",
                socket_path.display()
            )
        })?;

    eprintln!("kkagent bridge: connected");

    let (uds_read, uds_write) = tokio::io::split(uds);
    let stdin = tokio::io::stdin();
    let stdout = tokio::io::stdout();

    let mut buf_stdin = BufReader::new(stdin);
    let mut buf_uds_write = tokio::io::BufWriter::new(uds_write);
    let mut buf_uds_read = BufReader::new(uds_read);
    let mut buf_stdout = tokio::io::BufWriter::new(stdout);

    // Both directions run to completion. `select!` used to return as soon as
    // either side ended, cancelling the other direction mid-write and dropping
    // whatever it still had buffered — a reply (or the tail of a turn) lost on
    // the way out. Waiting for both, and flushing + half-closing each writer,
    // lets the peer see everything that was already read.
    let copy_in = async {
        let result = tokio::io::copy(&mut buf_stdin, &mut buf_uds_write).await;
        // `copy` does not flush the `BufWriter` it wrote into; without this the
        // last partially-buffered frame would be discarded.
        if let Err(e) = tokio::io::AsyncWriteExt::flush(&mut buf_uds_write).await {
            eprintln!("kkagent bridge: flushing to server failed: {e}");
        }
        // Half-close the write side so the server observes EOF on its input and
        // can finish its own output stream; without it the other direction
        // never ends and this task would wait forever.
        let _ = tokio::io::AsyncWriteExt::shutdown(&mut buf_uds_write).await;
        result
    };
    let copy_out = async {
        let result = tokio::io::copy(&mut buf_uds_read, &mut buf_stdout).await;
        if let Err(e) = tokio::io::AsyncWriteExt::flush(&mut buf_stdout).await {
            eprintln!("kkagent bridge: flushing to stdout failed: {e}");
        }
        result
    };

    let (in_result, out_result) = tokio::join!(copy_in, copy_out);

    if let Err(e) = in_result {
        eprintln!("kkagent bridge: stdin→server copy ended: {e}");
    }
    if let Err(e) = out_result {
        eprintln!("kkagent bridge: server→stdout copy ended: {e}");
    }

    eprintln!("kkagent bridge: exiting");
    Ok(())
}

// ---------------------------------------------------------------------------
// SSH Connection Management
// ---------------------------------------------------------------------------

/// Reject a host that OpenSSH would read as an option rather than a hostname.
///
/// `ssh` treats a leading `-` as a flag, so a host taken from a config alias or
/// the command line (`-oProxyCommand=...`) would be parsed as an option and
/// could run an arbitrary command locally. Real hostnames, `user@host` forms
/// and `~/.ssh/config` aliases never start with `-`.
fn ensure_safe_ssh_host(host: &str) -> Result<()> {
    let trimmed = host.trim();
    if trimmed.is_empty() {
        anyhow::bail!("SSH host must not be empty");
    }
    if trimmed.starts_with('-') {
        anyhow::bail!("refusing SSH host {host:?}: a leading '-' would be read as an ssh option");
    }
    if trimmed.chars().any(|c| c.is_whitespace() || c.is_control()) {
        anyhow::bail!("refusing SSH host {host:?}: it contains whitespace or control characters");
    }
    Ok(())
}

/// Manages an SSH ControlMaster connection to a remote host.
pub struct SshControlMaster {
    _host: String,
    socket_path: PathBuf,
    child: Option<Child>,
}

impl SshControlMaster {
    /// Establish an interactive SSH ControlMaster connection.
    ///
    /// This spawns `ssh -M -N -S <socket>` with the terminal attached so
    /// the user can complete any authentication prompts (password, passphrase,
    /// 2FA, keyboard-interactive).
    ///
    /// `port` overrides the SSH port; `None` defers to `~/.ssh/config` or
    /// the OpenSSH default (22).
    pub async fn establish(host: &str, port: Option<u16>) -> Result<Self> {
        ensure_safe_ssh_host(host)?;
        let socket_dir = kkagent_config::default_config_dir().join("ssh");
        std::fs::create_dir_all(&socket_dir)?;
        // Sanitize host for use as a filename (replace @ : / with -)
        let safe_host: String = host
            .chars()
            .map(|c| {
                if c.is_alphanumeric() || c == '.' || c == '-' {
                    c
                } else {
                    '-'
                }
            })
            .collect();
        let port_suffix = port.map(|p| format!("-{p}")).unwrap_or_default();
        let socket_path = socket_dir.join(format!("ctrl-{safe_host}{port_suffix}"));

        // If a ControlMaster already exists and is alive, reuse it.
        //
        // The check-then-spawn sequence is racy across processes: two `kk ssh`
        // runs can both see "no master", both spawn one, and the loser's
        // `ssh -M` steps on the winner's socket path. A sidecar lock serially
        // orders it, and `-O check` is re-run under the lock so the second
        // process reuses the first master instead of racing it.
        let lock_path = socket_path.with_extension("lock");
        let _establish_lock = kkagent_core::file_lock::AdvisoryFileLock::acquire(&lock_path)
            .map_err(|error| anyhow::anyhow!("cannot lock SSH establishment: {error}"))?;

        if socket_path.exists() {
            let mut check = Command::new("ssh");
            check
                .args(["-S", &socket_path.to_string_lossy()])
                .args(["-O", "check"]);
            if let Some(p) = port {
                check.args(["-p", &p.to_string()]);
            }
            check
                .arg(host)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            let status = check.status().await;
            if status.is_ok_and(|s| s.success()) {
                eprintln!("Reusing existing SSH connection to {host}");
                return Ok(Self {
                    _host: host.to_string(),
                    socket_path,
                    child: None,
                });
            }
            // `-O check` failing is not proof the socket is dead: a spawn error
            // or an unreachable host also exits non-zero. Only a path that no
            // longer answers to anything may be removed, or a live master's
            // socket would be deleted out from under its other users.
            if !socket_answers(&socket_path).await {
                let _ = std::fs::remove_file(&socket_path);
            } else {
                anyhow::bail!(
                    "an SSH ControlMaster for {host} is listening at {} but is not answering; \
                     remove it manually if it is stale",
                    socket_path.display()
                );
            }
        }

        eprintln!("Establishing SSH connection to {host}...");

        let mut cmd = Command::new("ssh");
        cmd.arg("-M") // ControlMaster
            .arg("-N") // no remote command
            .arg("-S")
            .arg(&socket_path)
            .arg("-o")
            .arg("ControlPersist=yes")
            .arg("-o")
            .arg("ServerAliveInterval=30")
            .arg("-o")
            .arg("ServerAliveCountMax=3");
        if let Some(p) = port {
            cmd.args(["-p", &p.to_string()]);
        }
        let mut child = cmd
            .arg(host)
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .spawn()
            .with_context(|| format!("failed to spawn ssh for {host}"))?;

        // Wait for the ControlMaster to become ready.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
        let mut delay = Duration::from_millis(100);
        loop {
            // If the ssh we spawned already exited, waiting longer is pointless:
            // it failed authentication (or the host is unreachable), and the
            // user has to fix that rather than watch the deadline tick down.
            if let Ok(Some(status)) = child.try_wait() {
                anyhow::bail!(
                    "SSH connection to {host} failed before the ControlMaster came up ({status})"
                );
            }
            if socket_path.exists() {
                let check = Command::new("ssh")
                    .args(["-S", &socket_path.to_string_lossy()])
                    .args(["-O", "check"])
                    .arg(host)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .await;
                if check.is_ok_and(|s| s.success()) {
                    break;
                }
            }
            if tokio::time::Instant::now() > deadline {
                let _ = child.kill().await;
                anyhow::bail!("SSH authentication to {host} timed out");
            }
            tokio::time::sleep(delay).await;
            delay = (delay * 2).min(Duration::from_millis(1000));
        }

        eprintln!("SSH connection to {host} established");

        Ok(Self {
            _host: host.to_string(),
            socket_path,
            child: Some(child),
        })
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }
}

impl Drop for SshControlMaster {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            // `start_kill` only signals; the process is reaped by Tokio's
            // background reaper, so this is best-effort on purpose — Drop
            // cannot await. The authoritative kills happen in `establish`
            // (`child.kill().await`), which does wait for the exit.
            let _ = child.start_kill();
        }
    }
}

/// Whether anything is actually listening on a ControlMaster socket.
///
/// Used to tell a stale socket (safe to unlink) from one whose master is merely
/// not answering `ssh -O check` right now — deleting the latter would break
/// every other client sharing that master.
async fn socket_answers(socket_path: &Path) -> bool {
    // `connect_uds` is the transport's own cross-platform connect (Unix domain
    // socket on unix, the loopback endpoint on Windows), so this stays portable.
    kkagent_rpc::transport::uds::connect_uds(socket_path)
        .await
        .is_ok()
}

// ---------------------------------------------------------------------------
// Remote Server Ensure
// ---------------------------------------------------------------------------

/// Build an SSH command that reuses the ControlMaster connection.
fn ssh_via_control(ssh_socket: &Path, host: &str) -> Command {
    let mut cmd = Command::new("ssh");
    cmd.arg("-S")
        .arg(ssh_socket)
        .arg("-o")
        .arg("BatchMode=yes")
        .arg(host);
    cmd
}

/// Shell preamble that ensures `kkagent` is on PATH even in a
/// non-interactive SSH session (which skips .bashrc/.zshrc).
const REMOTE_PATH_PREAMBLE: &str = concat!(
    "export PATH=\"$HOME/.cargo/bin:$HOME/.local/bin:$HOME/bin:",
    "/usr/local/bin:/usr/bin:/bin:$PATH\"; "
);

/// Wrap a command so the remote *login* shell hands it to POSIX `sh`.
///
/// `ssh` passes the command to whatever the user's login shell is; the preamble
/// above (`export PATH=...; …`) and the probes are POSIX syntax that does not
/// parse in fish or csh. Handing the whole thing to `sh -c` makes the remote
/// side independent of which shell the account uses.
fn remote_posix_command(command: &str) -> String {
    let escaped = command.replace('\'', r"'\''");
    format!("sh -c '{escaped}'")
}

/// Run one remote command through the ControlMaster, bounded by `budget`.
///
/// `Command::output()` has no timeout: a hung SSH transport (a stuck
/// ControlMaster, a black-holed host) would block the caller forever, which is
/// longer than the deadline the callers advertise. Killing the child on timeout
/// is the only way to actually enforce the budget.
async fn run_ssh_probe(
    ssh_socket: &Path,
    host: &str,
    command: &str,
    budget: Duration,
) -> Result<std::process::Output> {
    let mut child = ssh_via_control(ssh_socket, host)
        .arg(remote_posix_command(command))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("failed to run ssh probe to {host}"))?;

    // Wait for the exit under the budget, then drain the pipes. `wait()` does
    // not consume the child, so a timeout can still kill and reap it.
    let status = match tokio::time::timeout(budget, child.wait()).await {
        Ok(status) => status.with_context(|| format!("ssh probe to {host} failed"))?,
        Err(_) => {
            let _ = child.kill().await;
            anyhow::bail!("ssh probe to {host} timed out after {}s", budget.as_secs());
        }
    };

    // The child has exited; read whatever it left in the pipes. Reading after
    // `wait()` is safe because the process can no longer produce more output.
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    if let Some(mut pipe) = child.stdout.take() {
        let _ = tokio::io::AsyncReadExt::read_to_end(&mut pipe, &mut stdout).await;
    }
    if let Some(mut pipe) = child.stderr.take() {
        let _ = tokio::io::AsyncReadExt::read_to_end(&mut pipe, &mut stderr).await;
    }

    Ok(std::process::Output {
        status,
        stdout,
        stderr,
    })
}

/// Expand a leading `~` using the remote host's home directory and normalize
/// the result (strip trailing slash) for use as a remote workspace path.
///
/// Joined as text with `/`, not with `Path::join`: the remote host is almost
/// always POSIX, while this code runs on the client — on Windows `Path::join`
/// would produce `C:\Users\me/code`, a path the remote shell cannot use.
pub fn expand_remote_tilde(path: &str, remote_home: &Path) -> String {
    let home = remote_home.to_string_lossy();
    let home = home.trim_end_matches('/');
    let expanded = if path == "~" {
        home.to_string()
    } else if let Some(rest) = path.strip_prefix("~/") {
        format!("{home}/{rest}")
    } else {
        path.to_string()
    };
    if expanded.len() > 1 {
        expanded.trim_end_matches('/').to_string()
    } else {
        expanded
    }
}

/// Check whether a remote kkagent server is running; start one if not.
///
/// Returns the absolute remote home directory (resolved shell-side via
/// `$HOME`, so `~` workspace paths can be expanded correctly).
pub async fn ensure_remote_server(ssh_socket: &Path, host: &str) -> Result<PathBuf> {
    // Every probe below is a separate `ssh` process; a hung transport must not
    // stall the whole sequence past its budget. Each call gets its own timeout,
    // and the wait loop is bounded by a wall-clock deadline checked before the
    // next round trip rather than after it.
    const PROBE_TIMEOUT: Duration = Duration::from_secs(30);

    // First, verify kkagent exists on the remote host.
    let which = run_ssh_probe(
        ssh_socket,
        host,
        &format!("{REMOTE_PATH_PREAMBLE}command -v kkagent || echo __NOT_FOUND__"),
        PROBE_TIMEOUT,
    )
    .await
    .with_context(|| format!("cannot reach {host} over SSH"))?;

    let which_out = String::from_utf8_lossy(&which.stdout);
    if !which.status.success() && which.status.code().is_none() {
        // No exit code means the process was killed by a signal (timeout or a
        // dropped connection) — a transport problem, not "kkagent missing".
        anyhow::bail!(
            "the SSH probe to {host} was interrupted; the remote shell may be misconfigured"
        );
    }
    if which_out.contains("__NOT_FOUND__") {
        anyhow::bail!(
            "kkagent is not installed on {host} (not found in PATH).\n\
             Install it on the remote host first, e.g.:\n  \
             ssh {host} 'curl -fsSL https://your-install-url | sh'"
        );
    }
    if !which.status.success() {
        anyhow::bail!(
            "cannot inspect {host} over SSH (`command -v kkagent` exited {}): {}",
            which.status,
            String::from_utf8_lossy(&which.stderr).trim()
        );
    }
    let remote_kkagent = which_out.trim().to_string();
    eprintln!("Remote kkagent found at: {remote_kkagent}");

    // Resolve the remote home directory so `~` workspace paths can be
    // expanded to an absolute path before any session is created.
    let home_out = run_ssh_probe(
        ssh_socket,
        host,
        &format!("{REMOTE_PATH_PREAMBLE}printf '%s' \"$HOME\""),
        PROBE_TIMEOUT,
    )
    .await
    .with_context(|| format!("cannot resolve the remote home directory on {host}"))?;
    let remote_home = PathBuf::from(String::from_utf8_lossy(&home_out.stdout).trim());
    if !home_out.status.success() || remote_home.as_os_str().is_empty() {
        anyhow::bail!("cannot resolve remote home directory on {host}");
    }

    // Try to reach the remote server via a status probe.
    let probe = run_ssh_probe(
        ssh_socket,
        host,
        &format!("{REMOTE_PATH_PREAMBLE}kkagent server status"),
        PROBE_TIMEOUT,
    )
    .await?;

    if probe.status.success() {
        eprintln!("Remote kkagent server on {host} is already running");
        return Ok(remote_home);
    }
    // `kkagent server status` exits 1 when nothing is listening. A different
    // code, or a probe killed by a signal, is a *different* problem (bad
    // permissions, a broken install, a dead transport): starting a server on
    // top of that would mask the real error and could double-start.
    if probe.status.code() != Some(1) {
        anyhow::bail!(
            "cannot query the remote kkagent server on {host}: `kkagent server status` {}",
            match probe.status.code() {
                Some(code) => format!("exited {code}"),
                None => "was killed by a signal".to_string(),
            }
        );
    }

    eprintln!("Starting remote kkagent server on {host}...");

    // Start a daemonized server on the remote host.
    // SSH remote commands are executed by the user's login shell. We cannot
    // rely on `disown` (dash and other minimal shells lack it), so the server
    // is started in a plain background subshell; `nohup` plus stdin/stdout
    // redirection already keeps it alive after the SSH session closes.
    // `-p` makes sure `$HOME/.kkagent` exists before the redirect: without it
    // the shell creates no file, `nohup` still runs, and the log the caller
    // reads on failure is simply missing.
    //
    // Appending (`>>`) rather than truncating: a concurrent or earlier failed
    // start's diagnostics stay in the file instead of being wiped by the next
    // attempt, which is the only thing a user can read after a failure.
    let start_cmd = format!(
        "{REMOTE_PATH_PREAMBLE}\
         mkdir -p \"$HOME/.kkagent\" && \
         nohup kkagent server </dev/null >>\"$HOME/.kkagent/server-start.log\" 2>&1 &"
    );
    let start = run_ssh_probe(ssh_socket, host, &start_cmd, PROBE_TIMEOUT)
        .await
        .with_context(|| format!("failed to start the remote kkagent server on {host}"))?;

    if !start.status.success() {
        let stderr = String::from_utf8_lossy(&start.stderr);
        anyhow::bail!("failed to start remote kkagent server on {host}: {stderr}");
    }

    // Wait for the remote server to become ready.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    let mut delay = Duration::from_millis(300);
    loop {
        // Check the deadline *before* the next round trip: with a per-probe
        // budget, waiting first could overshoot the advertised 15s by a full
        // probe timeout.
        if tokio::time::Instant::now() > deadline {
            // Try to read the startup log for diagnostics.
            let log = run_ssh_probe(
                ssh_socket,
                host,
                &format!(
                    "{REMOTE_PATH_PREAMBLE}tail -20 \"$HOME/.kkagent/server-start.log\" 2>/dev/null || echo '(no log)'"
                ),
                PROBE_TIMEOUT,
            )
            .await
            .ok()
            .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
            .unwrap_or_default();
            anyhow::bail!(
                "remote kkagent server on {host} did not become ready within 15s\n\
                 Remote startup log:\n{log}"
            );
        }
        let check = run_ssh_probe(
            ssh_socket,
            host,
            &format!("{REMOTE_PATH_PREAMBLE}kkagent server status"),
            PROBE_TIMEOUT,
        )
        .await;
        match &check {
            Ok(output) if output.status.success() => {
                eprintln!("Remote kkagent server on {host} is ready");
                return Ok(remote_home);
            }
            _ => {}
        }
        tokio::time::sleep(delay).await;
        delay = (delay * 2).min(Duration::from_millis(1000));
    }
}

// ---------------------------------------------------------------------------
// Remote Server Connection (lives inside local kkagent server)
// ---------------------------------------------------------------------------

/// Connection state for a remote server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteConnectionState {
    Connected,
    Disconnected {
        reason: String,
    },
    /// Background reconnect failed because SSH requires interactive auth.
    AuthenticationRequired,
    /// Bridge is being (re)established.
    Connecting,
}

/// A long-lived connection to a remote kkagent server via SSH bridge.
pub struct RemoteServerConnection {
    pub server_id: String,
    pub host: String,
    /// The SSH port the ControlMaster was established on. Kept so a background
    /// reconnect dials the same port: without it, a host reached on a
    /// non-default port could never be re-authenticated in BatchMode.
    port: Option<u16>,
    ssh_socket: PathBuf,
    state: watch::Sender<RemoteConnectionState>,
    state_rx: watch::Receiver<RemoteConnectionState>,
    /// RPC client talking to the remote server through the bridge.
    rpc_client: RwLock<Option<RpcClient>>,
    /// Sender to forward remote events to the local server.
    remote_event_tx: mpsc::Sender<(String, Frame)>,
    /// Handle to the SSH bridge child process.
    bridge_child: Mutex<Option<Child>>,
    /// Serializes `connect()` so a scheduled reconnect and an explicit
    /// reconnect (e.g. `remote.register` from a fresh `kk ssh`) can never
    /// race each other into two live bridges.
    connect_lock: tokio::sync::Mutex<()>,
    /// Bumped on every `connect()`; stale forwarder/reconnect tasks from a
    /// superseded bridge compare against it and stand down instead of
    /// clobbering connection state.
    epoch: AtomicU64,
    /// Set when the registry replaced this connection with a newer one for the
    /// same server id. A retired connection must not reconnect: it no longer
    /// owns the workspace, and a second bridge to the same host would fight the
    /// live one.
    retired: AtomicBool,
    /// Guards against stacking reconnect tasks for one connection.
    reconnect_scheduled: AtomicBool,
}

impl RemoteServerConnection {
    pub fn new(
        server_id: String,
        host: String,
        port: Option<u16>,
        ssh_socket: PathBuf,
        remote_event_tx: mpsc::Sender<(String, Frame)>,
    ) -> Arc<Self> {
        let (state_tx, state_rx) = watch::channel(RemoteConnectionState::Connecting);
        Arc::new(Self {
            server_id,
            host,
            port,
            ssh_socket,
            state: state_tx,
            state_rx,
            rpc_client: RwLock::new(None),
            remote_event_tx,
            bridge_child: Mutex::new(None),
            connect_lock: tokio::sync::Mutex::new(()),
            epoch: AtomicU64::new(0),
            retired: AtomicBool::new(false),
            reconnect_scheduled: AtomicBool::new(false),
        })
    }

    /// Retire this connection: stop reconnecting and shut the bridge down.
    ///
    /// Called when the registry replaces the entry for a server id (an old
    /// entry left in `Disconnected` / `AuthenticationRequired` used to be
    /// dropped on the floor while its forwarder and reconnect task still held
    /// `Arc`s, so two bridges could end up running for one host).
    pub async fn retire(&self) {
        self.retired.store(true, Ordering::SeqCst);
        // Bump the epoch so any forwarder/reconnect task that compares it stands
        // down instead of reacting to the bridge we are about to kill.
        self.epoch.fetch_add(1, Ordering::SeqCst);
        // Wait for an in-flight `connect()` to finish before tearing down.
        // Without this the sequence could interleave: retire clears the client,
        // then the connect that was already dialling publishes its own
        // `rpc_client` / `bridge_child` and marks the connection Connected — a
        // retired object live again, with a second bridge to the same host.
        // `connect()` re-checks `retired` under this same lock and gives up.
        let _connect_guard = self.connect_lock.lock().await;
        if let Some(mut child) = self.bridge_child.lock().await.take() {
            let _ = child.kill().await;
        }
        *self.rpc_client.write().await = None;
    }

    pub fn connection_state(&self) -> RemoteConnectionState {
        self.state_rx.borrow().clone()
    }

    /// The ControlMaster socket this connection bridges through.
    pub fn ssh_socket(&self) -> &Path {
        &self.ssh_socket
    }

    pub fn state_receiver(&self) -> watch::Receiver<RemoteConnectionState> {
        self.state_rx.clone()
    }

    /// Establish (or re-establish) the SSH bridge connection.
    pub async fn connect(self: &Arc<Self>) -> Result<()> {
        // Serialize concurrent connect attempts (scheduled reconnect vs
        // explicit remote.register reconnect).
        let _connect_guard = self.connect_lock.lock().await;
        // A retired connection must never come back: `retire()` takes this same
        // lock, so either it ran before us (we bail) or it runs after (it tears
        // down what we build). Without the check the in-flight connect would
        // publish its bridge after the teardown and leave a second live bridge
        // for the same host.
        if self.retired.load(Ordering::SeqCst) {
            anyhow::bail!(
                "remote server {} has been retired; not connecting",
                self.host
            );
        }
        // Retire the previous bridge generation up front, not after the new one
        // is up: the old bridge's forwarder ends the moment its child is killed
        // and would otherwise see its own epoch still current, mark the
        // connection Disconnected and schedule a second reconnect alongside this
        // one. Bumping here makes that forwarder stand down.
        let bridge_epoch = self.epoch.fetch_add(1, Ordering::SeqCst) + 1;
        self.state.send_replace(RemoteConnectionState::Connecting);

        // Kill any existing bridge child.
        if let Some(mut old_child) = self.bridge_child.lock().await.take() {
            let _ = old_child.kill().await;
        }
        // Drop the old client before dialling: it belonged to the bridge that
        // was just killed, so a call arriving mid-connect would be sent into a
        // dead pipe and wait forever. `call()` answers "not connected" instead.
        *self.rpc_client.write().await = None;

        // The remote command is passed as a single string so SSH hands it
        // to the user's login shell verbatim; the preamble sets PATH and the
        // whole thing is handed to `sh` so it parses under fish/csh too.
        //
        // The leading `printf '\n'` terminates any line the remote shell's
        // startup files left behind without a newline: such a fragment would
        // otherwise be glued onto our first NDJSON frame, making that line fail
        // to parse and taking the `Ready` frame with it.
        let remote_cmd = remote_posix_command(&format!(
            "{REMOTE_PATH_PREAMBLE}printf '\\n'; exec kkagent bridge --stdio"
        ));
        let mut cmd = Command::new("ssh");
        cmd.arg("-S")
            .arg(&self.ssh_socket)
            .arg("-o")
            .arg("BatchMode=yes")
            .arg("-o")
            .arg("ServerAliveInterval=30")
            .arg("-o")
            .arg("ServerAliveCountMax=3")
            .arg(&self.host)
            .arg(&remote_cmd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = cmd
            .spawn()
            .with_context(|| format!("failed to spawn SSH bridge to {}", self.host))?;

        let child_stdin = child
            .stdin
            .take()
            .context("SSH bridge child has no stdin")?;
        let child_stdout = child
            .stdout
            .take()
            .context("SSH bridge child has no stdout")?;

        // Log stderr in background (diagnostics only).
        if let Some(stderr) = child.stderr.take() {
            let host = self.host.clone();
            tokio::spawn(async move {
                let mut reader = BufReader::new(stderr);
                let mut line = String::new();
                loop {
                    line.clear();
                    match reader.read_line(&mut line).await {
                        Ok(0) => break,
                        Ok(_) => {
                            tracing::debug!(remote_host = %host, "bridge stderr: {}", line.trim_end());
                        }
                        Err(_) => break,
                    }
                }
            });
        }

        // Combine child stdin+stdout into a single AsyncTransport via
        // tokio::io::join (duplex from two halves).
        let transport = tokio::io::join(child_stdout, child_stdin);

        let (event_tx, mut event_rx) = mpsc::channel::<Frame>(256);
        let rpc_client = RpcClient::new(transport, event_tx);

        // Wait for the Ready frame with a timeout. Any event that arrives
        // before it is kept: the forwarder takes over below and replays them,
        // so the client does not miss the start of a turn.
        let mut queued_frames: Vec<Frame> = Vec::new();
        let ready = tokio::time::timeout(Duration::from_secs(15), async {
            // The first frame from the server through the bridge should be Ready.
            // RpcClient sends incoming non-response frames to event_rx.
            while let Some(frame) = event_rx.recv().await {
                if matches!(frame, Frame::Ready) {
                    return Ok(());
                }
                queued_frames.push(frame);
            }
            anyhow::bail!("bridge closed before sending Ready")
        })
        .await;

        match ready {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                let _ = child.kill().await;
                self.state
                    .send_replace(RemoteConnectionState::Disconnected {
                        reason: e.to_string(),
                    });
                return Err(e);
            }
            Err(_) => {
                let _ = child.kill().await;
                self.state
                    .send_replace(RemoteConnectionState::Disconnected {
                        reason: "bridge Ready timeout".into(),
                    });
                anyhow::bail!("bridge to {} did not become ready within 15s", self.host);
            }
        }

        // `retire()` takes `connect_lock` before tearing down, but a connect
        // that is already past the lock would publish its bridge afterwards.
        // Re-check here, immediately before publishing: a retired connection
        // must not come back to life with a live bridge.
        if self.retired.load(Ordering::SeqCst) {
            let _ = child.kill().await;
            anyhow::bail!("remote server {} was retired while connecting", self.host);
        }

        *self.rpc_client.write().await = Some(rpc_client.clone());
        *self.bridge_child.lock().await = Some(child);
        self.state.send_replace(RemoteConnectionState::Connected);

        // Start draining remote events **before** the version probe below.
        //
        // The reader task hands every non-reply frame to this channel, and the
        // channel is bounded: with nobody draining it, a burst of events from
        // the remote server fills the 256 slots and the reader blocks on
        // `send`, so the `runtime.status` reply behind them is never routed and
        // the connect stalls until the deadline.
        //
        // Frames that already arrived while waiting for `Ready` are handed over
        // rather than dropped: they are events the client has not seen.
        let server_id = self.server_id.clone();
        let event_fwd_tx = self.remote_event_tx.clone();
        let conn = Arc::clone(self);
        // `bridge_epoch` was claimed at the top of `connect()`, so a forwarder
        // from the bridge we just replaced already knows it is stale.
        let pending_frames = queued_frames;
        let rpc_client_for_fwd = rpc_client.clone();
        let mut state_rx = rpc_client.connection_state_receiver();
        tokio::spawn(async move {
            for frame in pending_frames {
                if event_fwd_tx.send((server_id.clone(), frame)).await.is_err() {
                    return;
                }
            }
            // Wait for *either* half of the transport to fail. A writer error
            // marks the connection disconnected without closing the reader, so
            // watching only the event stream missed it and the bridge never
            // scheduled a reconnect.
            loop {
                tokio::select! {
                    frame = event_rx.recv() => {
                        let Some(frame) = frame else { break };
                        if event_fwd_tx.send((server_id.clone(), frame)).await.is_err() {
                            break;
                        }
                    }
                    changed = state_rx.changed() => {
                        if changed.is_err() {
                            break;
                        }
                        if matches!(
                            rpc_client_for_fwd.connection_state(),
                            RpcConnectionState::Disconnected { .. }
                        ) {
                            break;
                        }
                    }
                }
            }
            // A newer connect() superseded this bridge; it owns state now.
            if conn.epoch.load(Ordering::SeqCst) != bridge_epoch {
                return;
            }
            // Event stream ended → remote disconnected.
            let reason = match rpc_client_for_fwd.connection_state() {
                RpcConnectionState::Disconnected { reason } => reason,
                _ => "bridge event stream closed".to_string(),
            };
            tracing::warn!(
                host = %conn.host,
                %reason,
                "remote server connection lost"
            );
            conn.state
                .send_replace(RemoteConnectionState::Disconnected {
                    reason: reason.clone(),
                });
            conn.schedule_reconnect();
        });

        // Version compatibility check.
        match rpc_client.call("runtime.status", None).await {
            Ok(status) => {
                let remote_version = status
                    .get("version")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown");
                let local_version = env!("CARGO_PKG_VERSION");
                check_version_compatibility(local_version, remote_version, &self.host);
            }
            Err(e) => {
                tracing::warn!(
                    host = %self.host,
                    "cannot query remote server version: {e}; \
                     continuing but RPC incompatibilities may occur"
                );
            }
        }

        Ok(())
    }

    /// Forward an RPC call to the remote server.
    pub async fn call(
        &self,
        method: &str,
        params: Option<serde_json::Value>,
    ) -> Result<serde_json::Value, (i32, String)> {
        let client = self.rpc_client.read().await;
        let Some(client) = client.as_ref() else {
            return Err((
                -32003,
                format!("remote server {} is not connected", self.host),
            ));
        };
        client
            .call(method, params)
            .await
            .map_err(|e| (-32003, format!("remote RPC to {}: {e}", self.host)))
    }

    /// Try to reconnect in the background using BatchMode=yes (no password).
    ///
    /// Only one such task may run per connection. Several could otherwise pile
    /// up (an old forwarder, an explicit `remote.reconnect`, a `remote.register`
    /// reconnect) and each would sleep, probe the socket and dial on its own
    /// schedule — a flood of `ssh` processes for one host.
    ///
    /// Bounded: an unreachable host would otherwise be probed and dialled every
    /// minute for the life of the process. After `MAX_RECONNECT_ATTEMPTS` the
    /// connection is left in `AuthenticationRequired`, which is what the client
    /// already shows as "run `kk ssh` again" — the user decides when to retry.
    fn schedule_reconnect(self: &Arc<Self>) {
        const MAX_RECONNECT_ATTEMPTS: u32 = 5;
        // Claim the schedule slot; a task already running wins.
        if self.reconnect_scheduled.swap(true, Ordering::SeqCst) {
            return;
        }
        let conn = Arc::clone(self);
        tokio::spawn(async move {
            let epoch_at_schedule = conn.epoch.load(Ordering::SeqCst);
            let mut delay = Duration::from_secs(2);
            let max_delay = Duration::from_secs(60);
            let mut attempt: u32 = 0;

            loop {
                attempt += 1;
                if attempt > MAX_RECONNECT_ATTEMPTS {
                    tracing::info!(
                        host = %conn.host,
                        attempts = MAX_RECONNECT_ATTEMPTS,
                        "giving up on background reconnect; interactive re-auth required"
                    );
                    if conn.epoch.load(Ordering::SeqCst) == epoch_at_schedule
                        && !conn.retired.load(Ordering::SeqCst)
                    {
                        conn.state
                            .send_replace(RemoteConnectionState::AuthenticationRequired);
                    }
                    break;
                }
                // A newer connect() superseded this schedule; stand down.
                if conn.epoch.load(Ordering::SeqCst) != epoch_at_schedule {
                    break;
                }
                // A retired connection (replaced in the registry) must stop
                // trying: it no longer owns any workspace, and a second bridge
                // to the same host would fight the live one for the socket.
                if conn.retired.load(Ordering::SeqCst) {
                    break;
                }
                tokio::time::sleep(delay).await;

                // Check if the SSH ControlMaster socket is still alive.
                let alive = Command::new("ssh")
                    .args(["-S", &conn.ssh_socket.to_string_lossy()])
                    .args(["-O", "check"])
                    .arg(&conn.host)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .await
                    .is_ok_and(|s| s.success());

                if !alive {
                    // Try BatchMode=yes reconnect (key/agent only).
                    let mut reauth = Command::new("ssh");
                    reauth
                        .arg("-o")
                        .arg("BatchMode=yes")
                        .arg("-o")
                        .arg("ConnectTimeout=10")
                        .arg("-N")
                        .arg("-f")
                        .arg("-M")
                        .arg("-S")
                        .arg(&conn.ssh_socket);
                    // Dial the same port the ControlMaster was established on;
                    // dropping it left a host reached on a non-default port
                    // permanently unreconnectable.
                    if let Some(p) = conn.port {
                        reauth.args(["-p", &p.to_string()]);
                    }
                    let reauth = reauth
                        .arg(&conn.host)
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status()
                        .await;

                    if !reauth.is_ok_and(|s| s.success()) {
                        tracing::info!(
                            host = %conn.host,
                            attempt,
                            "background SSH reconnect failed (may need interactive auth)"
                        );
                        // Only surface this if the connection is still the one
                        // we were scheduled for.
                        if conn.epoch.load(Ordering::SeqCst) == epoch_at_schedule
                            && matches!(
                                conn.connection_state(),
                                RemoteConnectionState::Disconnected { .. }
                            )
                        {
                            conn.state
                                .send_replace(RemoteConnectionState::AuthenticationRequired);
                        }
                        break;
                    }
                }

                // A newer connect() superseded this schedule while we waited.
                if conn.epoch.load(Ordering::SeqCst) != epoch_at_schedule {
                    break;
                }
                tracing::info!(host = %conn.host, attempt, "attempting bridge reconnect");
                match conn.connect().await {
                    Ok(()) => {
                        tracing::info!(host = %conn.host, "bridge reconnected");
                        break;
                    }
                    Err(e) => {
                        tracing::warn!(host = %conn.host, %e, "bridge reconnect failed");
                    }
                }

                delay = (delay * 2).min(max_delay);
            }
            // Release the slot in every exit path, so a later disconnect can
            // schedule a fresh attempt.
            conn.reconnect_scheduled.store(false, Ordering::SeqCst);
        });
    }
}

impl Drop for RemoteServerConnection {
    fn drop(&mut self) {
        // Drop cannot await, so the kill is best-effort here: the authoritative
        // shutdowns are `retire()` and `connect()` (both `child.kill().await`).
        // This exists so a connection that is dropped without either path still
        // signals its bridge instead of leaving the ssh process running.
        if let Ok(mut guard) = self.bridge_child.try_lock() {
            if let Some(mut child) = guard.take() {
                let _ = child.start_kill();
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Remote Server Registry (lives in local ServerState)
// ---------------------------------------------------------------------------

/// Manages all remote server connections and workspace/session routing.
pub struct RemoteRegistry {
    connections: RwLock<HashMap<String, Arc<RemoteServerConnection>>>,
    /// Maps workspace keys to their owning remote server and the remote-side
    /// path. Local workspaces are not in this map.
    workspace_owners: RwLock<HashMap<String, WorkspaceRoute>>,
    /// Maps external (opaque) session IDs to (server_id, remote_session_id).
    session_routes: RwLock<HashMap<String, SessionRoute>>,
    /// Channel that receives events from all remote servers.
    remote_event_tx: mpsc::Sender<(String, Frame)>,
    pub remote_event_rx: Mutex<Option<mpsc::Receiver<(String, Frame)>>>,
    id_seq: AtomicU64,
}

#[derive(Debug, Clone)]
pub struct SessionRoute {
    pub server_id: String,
    pub remote_session_id: String,
}

/// Routing entry for a remote workspace: which server owns it and what path
/// the remote server should use for it.
#[derive(Debug, Clone)]
pub struct WorkspaceRoute {
    pub server_id: String,
    pub remote_path: String,
}

/// Information about a remote workspace.
#[derive(Debug, Clone, serde::Serialize)]
pub struct RemoteWorkspaceInfo {
    pub server_id: String,
    pub host: String,
    pub path: String,
    pub state: String,
}

impl RemoteRegistry {
    pub fn new() -> Self {
        let (tx, rx) = mpsc::channel(1024);
        Self {
            connections: RwLock::new(HashMap::new()),
            workspace_owners: RwLock::new(HashMap::new()),
            session_routes: RwLock::new(HashMap::new()),
            remote_event_tx: tx,
            remote_event_rx: Mutex::new(Some(rx)),
            id_seq: AtomicU64::new(1),
        }
    }

    fn next_opaque_id(&self) -> String {
        let n = self.id_seq.fetch_add(1, Ordering::Relaxed);
        format!("r{n}-{}", uuid::Uuid::new_v4())
    }

    /// Register a remote server connection.
    #[allow(dead_code)]
    pub async fn register_connection(&self, conn: Arc<RemoteServerConnection>) {
        self.connections
            .write()
            .await
            .insert(conn.server_id.clone(), conn);
    }

    /// Create a new remote server connection and register it.
    ///
    /// Replacing an existing entry retires it first: an old connection's
    /// forwarder and reconnect task hold `Arc`s of their own, so dropping the
    /// map entry is not enough to stop it — it would keep its bridge alive and
    /// compete with the new one for the same host.
    pub async fn add_server(
        &self,
        server_id: String,
        host: String,
        port: Option<u16>,
        ssh_socket: PathBuf,
    ) -> Arc<RemoteServerConnection> {
        let conn = RemoteServerConnection::new(
            server_id.clone(),
            host,
            port,
            ssh_socket,
            self.remote_event_tx.clone(),
        );
        let previous = {
            let mut conns = self.connections.write().await;
            conns.insert(server_id, conn.clone())
        };
        if let Some(previous) = previous {
            previous.retire().await;
        }
        conn
    }

    /// Register a workspace as belonging to a remote server.
    pub async fn register_workspace(
        &self,
        workspace_key: &str,
        server_id: &str,
        remote_path: &str,
    ) {
        self.workspace_owners.write().await.insert(
            workspace_key.to_string(),
            WorkspaceRoute {
                server_id: server_id.to_string(),
                remote_path: remote_path.to_string(),
            },
        );
    }

    /// Get the route that owns a workspace, or None for local.
    pub async fn workspace_route(&self, workspace_key: &str) -> Option<WorkspaceRoute> {
        self.workspace_owners
            .read()
            .await
            .get(workspace_key)
            .cloned()
    }

    /// Register a session route mapping.
    pub async fn register_session(&self, external_id: &str, route: SessionRoute) {
        self.session_routes
            .write()
            .await
            .insert(external_id.to_string(), route);
    }

    /// Look up the route for a session. Returns None for local sessions.
    pub async fn session_route(&self, external_id: &str) -> Option<SessionRoute> {
        self.session_routes.read().await.get(external_id).cloned()
    }

    /// Get a connection by server ID.
    pub async fn connection(&self, server_id: &str) -> Option<Arc<RemoteServerConnection>> {
        self.connections.read().await.get(server_id).cloned()
    }

    /// The one connected remote server, when there is exactly one.
    ///
    /// Used where a caller did not name a target: answering with a single host's
    /// config is helpful, answering with an arbitrary one of several is wrong —
    /// that showed another host's models and skills.
    pub async fn sole_connection(&self) -> Option<Arc<RemoteServerConnection>> {
        let conns = self.connections.read().await;
        let mut connected = conns
            .values()
            .filter(|c| matches!(c.connection_state(), RemoteConnectionState::Connected));
        let only = connected.next()?.clone();
        connected.next().is_none().then_some(only)
    }

    /// List all registered remote workspaces.
    pub async fn list_workspaces(&self) -> Vec<RemoteWorkspaceInfo> {
        let owners = self.workspace_owners.read().await;
        let conns = self.connections.read().await;
        let mut result = Vec::new();
        for route in owners.values() {
            if let Some(conn) = conns.get(&route.server_id) {
                result.push(RemoteWorkspaceInfo {
                    server_id: route.server_id.clone(),
                    host: conn.host.clone(),
                    path: route.remote_path.clone(),
                    state: format!("{:?}", conn.connection_state()),
                });
            }
        }
        result
    }

    /// Create a remote session: forward sessions.create to the remote server,
    /// generate an opaque external ID, and register the route.
    pub async fn create_remote_session(
        &self,
        server_id: &str,
        params: serde_json::Value,
    ) -> Result<(String, serde_json::Value), (i32, String)> {
        let conn = self
            .connections
            .read()
            .await
            .get(server_id)
            .cloned()
            .ok_or_else(|| (-32003, format!("unknown remote server: {server_id}")))?;

        let result = conn.call("sessions.create", Some(params)).await?;

        let remote_session_id = result
            .get("session_id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                (
                    -32000,
                    "remote sessions.create returned no session_id".into(),
                )
            })?
            .to_string();

        let external_id = self.next_opaque_id();
        self.register_session(
            &external_id,
            SessionRoute {
                server_id: server_id.to_string(),
                remote_session_id: remote_session_id.clone(),
            },
        )
        .await;

        let mut response = result;
        if let Some(obj) = response.as_object_mut() {
            obj.insert("session_id".into(), serde_json::json!(external_id));
            obj.insert(
                "remote_session_id".into(),
                serde_json::json!(remote_session_id),
            );
            obj.insert("remote_server".into(), serde_json::json!(server_id));
        }

        Ok((external_id, response))
    }

    /// Add the workspace key a reply describes, when it names a working
    /// directory.
    ///
    /// The key shape is `{server_id}:{working_dir}` — the same one
    /// `remote.register` stores routes under, so the client can hand it straight
    /// back as a workspace. A reply with no working directory (e.g.
    /// `sessions.fork`) gets no key: the client would otherwise jump to a
    /// workspace that does not exist.
    fn annotate_workspace_key(server_id: &str, result: &mut serde_json::Value) {
        let Some(working_dir) = result
            .get("working_dir")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
        else {
            return;
        };
        if let Some(obj) = result.as_object_mut() {
            obj.insert(
                "remote_workspace_key".into(),
                serde_json::json!(format!("{server_id}:{working_dir}")),
            );
        }
    }

    /// Forward a session-scoped RPC call to the correct remote server,
    /// translating the session ID in params.
    ///
    /// The translation is bidirectional: a reply can name sessions other than
    /// the one that was called (`sessions.fork` returns a brand-new session,
    /// `session.turns` names the archived parent in `source_session_id`,
    /// `sessions.timeline` nests the session one level down). Left as raw
    /// remote IDs, the client's next call for them lands on the *local* server,
    /// which has no such session.
    pub async fn forward_session_call(
        &self,
        route: &SessionRoute,
        method: &str,
        params: Option<serde_json::Value>,
    ) -> Result<serde_json::Value, (i32, String)> {
        let conn = self
            .connections
            .read()
            .await
            .get(&route.server_id)
            .cloned()
            .ok_or_else(|| {
                (
                    -32003,
                    format!("remote server {} is not registered", route.server_id),
                )
            })?;

        // Rewrite session_id in params to the remote ID.
        let params = params.map(|mut p| {
            if let Some(obj) = p.as_object_mut() {
                obj.insert(
                    "session_id".into(),
                    serde_json::json!(route.remote_session_id),
                );
            }
            p
        });

        let mut result = conn.call(method, params).await?;
        self.localize_session_ids(&route.server_id, &mut result)
            .await;
        // The reply describes a session on `route.server_id`. When it names the
        // session's working directory, also name the workspace key the client
        // should be treating as current.
        Self::annotate_workspace_key(&route.server_id, &mut result);
        Ok(result)
    }

    /// The external (opaque) ID for a remote session, registering a route when
    /// the session is not known locally yet.
    ///
    /// Every remote session the client can see must be reachable by its
    /// external ID. A session that is only ever looked up but never registered
    /// — a session created by `sessions.fork`, or one listed by
    /// `sessions.list` after a restart — leaks its raw remote ID to the client,
    /// and the next call for it runs against the client's own server.
    async fn external_id_for(&self, server_id: &str, remote_session_id: &str) -> String {
        if let Some(existing) = self
            .translate_remote_session_id(server_id, remote_session_id)
            .await
        {
            return existing;
        }
        let external = self.next_opaque_id();
        self.register_session(
            &external,
            SessionRoute {
                server_id: server_id.to_string(),
                remote_session_id: remote_session_id.to_string(),
            },
        )
        .await;
        external
    }

    /// Rewrite every remote session ID in a forwarded reply to its external
    /// (opaque) ID, registering a route for sessions not seen before.
    async fn localize_session_ids(&self, server_id: &str, value: &mut serde_json::Value) {
        match value {
            serde_json::Value::Object(map) => {
                for key in [
                    "session_id",
                    "source_session_id",
                    "forked_from",
                    "parent_session_id",
                ] {
                    let Some(remote_id) = map.get(key).and_then(|v| v.as_str()) else {
                        continue;
                    };
                    // `remote_session_id` on a create reply is deliberately the
                    // remote ID; the keys above are the client-facing ones.
                    let external = self.external_id_for(server_id, remote_id).await;
                    map.insert(key.to_string(), serde_json::json!(external));
                }
                for child in map.values_mut() {
                    if child.is_object() || child.is_array() {
                        Box::pin(self.localize_session_ids(server_id, child)).await;
                    }
                }
            }
            serde_json::Value::Array(items) => {
                for item in items {
                    Box::pin(self.localize_session_ids(server_id, item)).await;
                }
            }
            _ => {}
        }
    }

    /// [`Self::localize_session_ids`] for callers outside this module.
    ///
    /// A workspace-scoped reply can still name sessions (`sessions.search`
    /// returns a hit's `session_id`), and those IDs must come back external or
    /// the client's next call for one lands on its own server.
    pub async fn localize_session_ids_in(&self, server_id: &str, value: &mut serde_json::Value) {
        self.localize_session_ids(server_id, value).await;
    }

    /// Forward a workspace-scoped RPC call to the server that owns the
    /// workspace. Unlike [`Self::forward_session_call`] there is no session id
    /// to translate: the caller passes the remote path in `params`.
    pub async fn forward_workspace_call(
        &self,
        route: &WorkspaceRoute,
        method: &str,
        params: Option<serde_json::Value>,
    ) -> Result<serde_json::Value, (i32, String)> {
        let conn = self
            .connections
            .read()
            .await
            .get(&route.server_id)
            .cloned()
            .ok_or_else(|| {
                (
                    -32003,
                    format!("remote server {} is not registered", route.server_id),
                )
            })?;
        conn.call(method, params).await
    }

    /// Translate a remote session ID from an event back to the external opaque ID.
    pub async fn translate_remote_session_id(
        &self,
        server_id: &str,
        remote_session_id: &str,
    ) -> Option<String> {
        let routes = self.session_routes.read().await;
        for (external_id, route) in routes.iter() {
            if route.server_id == server_id && route.remote_session_id == remote_session_id {
                return Some(external_id.clone());
            }
        }
        None
    }

    /// Try to reconnect a specific remote server (used after `kk ssh` re-auth).
    pub async fn reconnect(&self, server_id: &str) -> Result<()> {
        let conn = self
            .connections
            .read()
            .await
            .get(server_id)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("unknown server: {server_id}"))?;
        conn.connect().await
    }

    /// List remote sessions (merge into sessions.list response).
    ///
    /// Every listed session is given an external ID (registering a route when
    /// needed): the picker offers them for resume/fork/delete, and a raw remote
    /// ID would send those calls to the client's own server.
    pub async fn list_remote_sessions(
        &self,
        limit: usize,
        include_archived: bool,
    ) -> Vec<serde_json::Value> {
        // Snapshot the connections before awaiting: holding the registry read
        // lock across a network round trip blocked every other registry user
        // (register, route lookup) for the duration of a hung SSH bridge.
        let conns: Vec<(String, Arc<RemoteServerConnection>)> = {
            let conns = self.connections.read().await;
            conns
                .iter()
                .filter(|(_, conn)| {
                    matches!(conn.connection_state(), RemoteConnectionState::Connected)
                })
                .map(|(server_id, conn)| (server_id.clone(), Arc::clone(conn)))
                .collect()
        };
        let mut results = Vec::new();
        // A session seen through two connections (the same host reached via two
        // ssh_config aliases, or a `host` and a `host:port` entry) must appear
        // once. Session ids are UUIDs minted by `sessions.create`, so an id that
        // shows up twice is the same session, not two.
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();

        for (server_id, conn) in conns {
            let remote_sessions = conn
                .call(
                    "sessions.list",
                    Some(serde_json::json!({
                        "limit": limit,
                        "include_archived": include_archived,
                    })),
                )
                .await;
            let Ok(data) = remote_sessions else { continue };
            let Some(sessions) = data.get("sessions").and_then(|v| v.as_array()) else {
                continue;
            };
            for session in sessions {
                let remote_id = session
                    .get("session_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default();
                if remote_id.is_empty() || !seen.insert(remote_id.to_string()) {
                    continue;
                }
                let external_id = self.external_id_for(&server_id, remote_id).await;
                let mut session = session.clone();
                if let Some(obj) = session.as_object_mut() {
                    obj.insert("session_id".into(), serde_json::json!(external_id));
                    obj.insert("remote_server".into(), serde_json::json!(server_id));
                }
                results.push(session);
            }
        }
        results
    }
}

// ---------------------------------------------------------------------------
// Event Translation
// ---------------------------------------------------------------------------

/// Translate remote session IDs in an event frame to the local opaque ID.
///
/// Both `data.session_id` and `scope` may carry the remote session ID; the
/// scope matters for clients subscribed with `Listen { scope }`. Nested and
/// sibling references (`session.session_id` in a timeline-shaped payload,
/// `source_session_id` of an archived parent turn) are translated too — a raw
/// remote ID there sends the client's next call to its own server.
pub fn translate_event_session_id(
    frame: &Frame,
    remote_session_id: &str,
    external_session_id: &str,
) -> Frame {
    match frame {
        Frame::Event { event, scope, data } => {
            let mut data = data.clone();
            rewrite_session_ids(&mut data, remote_session_id, external_session_id);
            let scope = scope.as_ref().map(|s| {
                if s == remote_session_id {
                    external_session_id.to_string()
                } else {
                    s.clone()
                }
            });
            Frame::Event {
                event: event.clone(),
                scope,
                data,
            }
        }
        other => other.clone(),
    }
}

/// Replace every occurrence of `remote_session_id` under the session-id keys a
/// payload can carry, recursing into nested objects and arrays.
fn rewrite_session_ids(
    value: &mut serde_json::Value,
    remote_session_id: &str,
    external_session_id: &str,
) {
    match value {
        serde_json::Value::Object(map) => {
            for key in [
                "session_id",
                "source_session_id",
                "parent_session_id",
                "forked_from",
            ] {
                if map.get(key).and_then(|v| v.as_str()) == Some(remote_session_id) {
                    map.insert(key.to_string(), serde_json::json!(external_session_id));
                }
            }
            for child in map.values_mut() {
                if child.is_object() || child.is_array() {
                    rewrite_session_ids(child, remote_session_id, external_session_id);
                }
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                rewrite_session_ids(item, remote_session_id, external_session_id);
            }
        }
        _ => {}
    }
}

// ---------------------------------------------------------------------------
// Session-scoped RPC methods that need routing
// ---------------------------------------------------------------------------

/// Engine-scoped RPC methods: they read or write state that belongs to the
/// *server* — its skill directories, its MCP roster, the persisted
/// `disabled_skills` / `disabled_mcp_servers`, its delegated subagent tasks and
/// its cron scheduler. A remote workspace's session runs on the remote host, so
/// answering these from the aggregator showed the local machine's state and
/// changing one changed the wrong machine.
///
/// Each method here must accept a `workspace` param so the caller can say which
/// engine it means; without one the call stays local (a plain single-machine
/// client behaves as before).
pub const ENGINE_SCOPED_METHODS: &[&str] = &[
    "skills.list",
    "skills.set_enabled",
    "mcp.list",
    "mcp.status",
    "mcp.set_enabled",
    // Delegated subagents live in the server's manager, and a cron job's
    // schedule is the server's clock: neither has a `session_id` to route on,
    // so both follow the caller's workspace.
    "tasks.list",
    "tasks.stop",
    "cron.list",
    "cron.delete",
];

/// Every entry must name an RPC the dispatcher still answers, and every method
/// that operates on a session must be listed: a missing entry lands on the
/// *client's* local server, which has no such session — `ps.list` then read the
/// local process table for a remote session, and `sessions.delete` deleted from
/// the local store instead of the remote one. `remote_methods_are_live` pins
/// both directions against the dispatcher.
///
/// Session-scoped RPC methods that need routing.
pub const SESSION_SCOPED_METHODS: &[&str] = &[
    "session.prompt",
    "session.steer",
    "session.interrupt",
    "session.shell",
    "session.set_permission_mode",
    "session.set_plan_mode",
    "session.set_model",
    "session.set_fallback_model",
    "session.set_thinking",
    "session.add_dir",
    "session.prompt_queue",
    "session.btw",
    "session.btw_cancel",
    "session.btw_delete",
    "session.resume",
    "session.history",
    "session.compact",
    // Rewinding and inspecting a session reads/writes the machine that owns
    // it: its checkpoints, its transcript DB, its live handle.
    "session.undo",
    "session.restore",
    "session.turns",
    "session.preview",
    "session.set_title",
    "session.cancel_tool",
    "session.usage",
    "session.goal",
    "session.resolve_pending_plan_review",
    "sessions.timeline",
    "sessions.status",
    // Exporting reads the server's session store / transcript DB, so the call
    // must reach the machine that owns the session.
    "sessions.export",
    "sessions.export_debug_bundle",
    "sessions.export_markdown",
    "approval.respond",
    "question.respond",
    // Session store operations act on the machine that owns the session: on
    // `--connect` / SSH they used to run against the client's own store, so a
    // remote session was archived / renamed / deleted / forked locally.
    "sessions.fork",
    "sessions.archive",
    "sessions.delete",
    "sessions.discard",
    "sessions.rename",
    // The process list is the server's: `ps.list` takes a session_id and reads
    // that session's background shells, which the client does not have.
    "ps.list",
    // `ps.output` / `ps.stop` are keyed by `task_id`, which only the server
    // that started the background shell knows. The TUI passes the owning
    // `session_id` alongside, which is what puts the call on this list.
    "ps.output",
    "ps.stop",
    // `skills.activate` and `swarm.*` mutate live session state: the activated
    // skill set and the swarm roster live in the session handle on the server
    // that owns the session, so a forwardless call answered "Session not found".
    "skills.activate",
    "swarm.enter",
    "swarm.exit",
];

/// Check if a method is session-scoped and extract the session_id from params.
pub fn extract_session_id(params: &Option<serde_json::Value>) -> Option<String> {
    params
        .as_ref()
        .and_then(|p| p.get("session_id"))
        .and_then(|v| v.as_str())
        .map(str::to_string)
}

// ---------------------------------------------------------------------------
// Version compatibility
// ---------------------------------------------------------------------------

/// Split a version into its leading numeric components.
///
/// A release version can carry a suffix (`0.6.9-rc1`), a `v` prefix, or be
/// something else entirely (an older server reporting `unknown`, a build
/// string). Comparing raw `split('.')` fragments made `0.6.9-rc1` look like a
/// different major.minor. Only leading digits count; anything unparseable
/// yields an empty list, which the caller treats as "cannot compare".
fn version_components(version: &str) -> Vec<u32> {
    version
        .trim()
        .trim_start_matches('v')
        .split('.')
        .map(|part| {
            let digits: String = part.chars().take_while(|c| c.is_ascii_digit()).collect();
            digits.parse::<u32>().ok()
        })
        .collect::<Option<Vec<u32>>>()
        .unwrap_or_default()
}

/// Compare local and remote kkagent versions.
///
/// Policy:
/// - Same version → silent.
/// - Same major.minor, different patch → warn (should still work).
/// - Different major.minor → error-level warning (RPC schema may have changed).
/// - "unknown" remote → warn (old server without version in runtime.status).
fn check_version_compatibility(local: &str, remote: &str, host: &str) {
    if remote == "unknown" {
        tracing::warn!(
            %host,
            local_version = local,
            "remote kkagent server did not report its version; \
             please upgrade the remote kkagent to {local}"
        );
        eprintln!(
            "⚠ Remote kkagent on {host} did not report its version. \
             Upgrade to {local} recommended."
        );
        return;
    }

    if local == remote {
        tracing::info!(%host, version = local, "remote server version matches");
        return;
    }

    let local_parts = version_components(local);
    let remote_parts = version_components(remote);

    // Unparseable on either side: say so instead of guessing "incompatible",
    // which used to fire for any suffix-bearing remote version.
    if local_parts.len() < 2 || remote_parts.len() < 2 {
        tracing::warn!(
            %host,
            local_version = local,
            remote_version = remote,
            "cannot compare remote server version"
        );
        eprintln!(
            "⚠ Remote kkagent on {host} reports version {remote} (local: {local}); \
             cannot tell whether they are compatible."
        );
        return;
    }

    let same_major_minor = local_parts[0] == remote_parts[0] && local_parts[1] == remote_parts[1];

    if same_major_minor {
        tracing::warn!(
            %host,
            local_version = local,
            remote_version = remote,
            "remote server patch version differs; should be compatible"
        );
        eprintln!(
            "⚠ Remote kkagent on {host} is {remote} (local: {local}). \
             Patch difference only — should work."
        );
    } else {
        tracing::error!(
            %host,
            local_version = local,
            remote_version = remote,
            "remote server version is incompatible; RPC errors may occur"
        );
        eprintln!(
            "⚠ Remote kkagent on {host} is {remote} (local: {local}). \
             Major/minor version mismatch — upgrade the remote kkagent."
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_components_only_reads_leading_digits() {
        // A suffix must not look like a different component: `0.6.9-rc1` is
        // still major.minor 0.6, which used to fail the raw string compare.
        assert_eq!(version_components("0.6.9"), vec![0, 6, 9]);
        assert_eq!(version_components("0.6.9-rc1"), vec![0, 6, 9]);
        assert_eq!(version_components("v0.6.9"), vec![0, 6, 9]);
        assert_eq!(version_components("1.2.3+build4"), vec![1, 2, 3]);
        // Unparseable → empty, so the caller reports "cannot compare" instead of
        // inventing a mismatch.
        assert!(version_components("dev").is_empty());
        assert!(version_components("").is_empty());
    }

    #[test]
    fn remote_posix_command_survives_quotes() {
        // The command is wrapped in single quotes for `sh -c`; an inner single
        // quote must be escaped or the remote command is split mid-string.
        assert_eq!(remote_posix_command("echo hi"), "sh -c 'echo hi'");
        assert_eq!(
            remote_posix_command("printf '%s' \"$HOME\""),
            r#"sh -c 'printf '\''%s'\'' "$HOME"'"#
        );
        // A command with no quotes is wrapped verbatim.
        assert_eq!(
            remote_posix_command("export PATH=$HOME/bin:$PATH; kkagent server status"),
            "sh -c 'export PATH=$HOME/bin:$PATH; kkagent server status'"
        );
    }

    #[test]
    fn translate_event_rewrites_scope_and_data_session_id() {
        let frame = Frame::Event {
            event: "message.updated".into(),
            scope: Some("remote-abc".into()),
            data: serde_json::json!({"session_id": "remote-abc", "n": 1}),
        };
        let translated = translate_event_session_id(&frame, "remote-abc", "r1-external");
        match translated {
            Frame::Event { scope, data, .. } => {
                assert_eq!(scope.as_deref(), Some("r1-external"));
                assert_eq!(data["session_id"], "r1-external");
                assert_eq!(data["n"], 1);
            }
            other => panic!("unexpected frame: {other:?}"),
        }
    }

    #[test]
    fn translate_event_leaves_foreign_scope_alone() {
        let frame = Frame::Event {
            event: "server.status".into(),
            scope: Some("other-scope".into()),
            data: serde_json::json!({"session_id": "remote-abc"}),
        };
        let translated = translate_event_session_id(&frame, "remote-abc", "r1-external");
        match translated {
            Frame::Event { scope, data, .. } => {
                assert_eq!(scope.as_deref(), Some("other-scope"));
                assert_eq!(data["session_id"], "r1-external");
            }
            other => panic!("unexpected frame: {other:?}"),
        }
    }

    #[test]
    fn translate_event_rewrites_nested_session_references() {
        // A payload that names another session (archived parent turn, nested
        // session object) must not leak the raw remote ID: the client's next
        // call for it would land on the client's own server.
        let frame = Frame::Event {
            event: "session.turns".into(),
            scope: None,
            data: serde_json::json!({
                "session_id": "remote-abc",
                "turns": [{"turn_index": 0, "source_session_id": "remote-abc"}],
                "session": {"session_id": "remote-abc"},
            }),
        };
        let translated = translate_event_session_id(&frame, "remote-abc", "r1-external");
        match translated {
            Frame::Event { data, .. } => {
                assert_eq!(data["session_id"], "r1-external");
                assert_eq!(data["turns"][0]["source_session_id"], "r1-external");
                assert_eq!(data["session"]["session_id"], "r1-external");
            }
            other => panic!("unexpected frame: {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_forwarded_reply_hands_back_external_ids() {
        let registry = RemoteRegistry::new();
        registry
            .register_session(
                "r1-external",
                SessionRoute {
                    server_id: "host".into(),
                    remote_session_id: "remote-abc".into(),
                },
            )
            .await;

        // A fork reply names the brand-new remote session; the parent shows up
        // as `forked_from`. Both must come back as external IDs, and the new
        // session must get a route so the client can call it.
        let mut reply = serde_json::json!({
            "session_id": "remote-new",
            "forked_from": "remote-abc",
        });
        registry.localize_session_ids("host", &mut reply).await;

        let external = reply["session_id"].as_str().unwrap();
        assert_ne!(external, "remote-new", "the raw remote id must not leak");
        assert_eq!(reply["forked_from"], "r1-external");
        let route = registry
            .session_route(external)
            .await
            .expect("the forked session must be routable");
        assert_eq!(route.server_id, "host");
        assert_eq!(route.remote_session_id, "remote-new");

        // Localizing again is stable: the same session keeps its external id.
        let mut again = serde_json::json!({"session_id": "remote-new"});
        registry.localize_session_ids("host", &mut again).await;
        assert_eq!(again["session_id"], external);
    }

    #[test]
    fn unsafe_ssh_hosts_are_rejected() {
        // A host that starts with `-` is parsed by OpenSSH as an option
        // (`-oProxyCommand=…`), not as a hostname: `host` comes from a config
        // alias or the CLI, so it must be rejected before it reaches `ssh`.
        assert!(ensure_safe_ssh_host("build01").is_ok());
        assert!(ensure_safe_ssh_host("user@example.com").is_ok());
        assert!(ensure_safe_ssh_host("build01.internal").is_ok());
        assert!(ensure_safe_ssh_host("-oProxyCommand=id").is_err());
        assert!(ensure_safe_ssh_host("--").is_err());
        assert!(ensure_safe_ssh_host("").is_err());
        assert!(ensure_safe_ssh_host("   ").is_err());
        assert!(ensure_safe_ssh_host("host with space").is_err());
    }

    #[test]
    fn expand_remote_tilde_handles_all_forms() {
        let home = Path::new("/home/dev");
        assert_eq!(expand_remote_tilde("~", home), "/home/dev");
        assert_eq!(expand_remote_tilde("~/code", home), "/home/dev/code");
        assert_eq!(expand_remote_tilde("~/code/", home), "/home/dev/code");
        // Absolute paths are only normalized, never joined with home.
        assert_eq!(expand_remote_tilde("/data/aosp/", home), "/data/aosp");
        assert_eq!(expand_remote_tilde("/data/aosp", home), "/data/aosp");
        assert_eq!(expand_remote_tilde("~other", home), "~other");
    }

    #[test]
    fn extract_session_id_reads_params() {
        assert_eq!(
            extract_session_id(&Some(serde_json::json!({"session_id": "s1"}))),
            Some("s1".to_string())
        );
        assert_eq!(extract_session_id(&None), None);
        assert_eq!(
            extract_session_id(&Some(serde_json::json!({"other": 1}))),
            None
        );
    }

    #[tokio::test]
    async fn sole_connection_is_only_answered_when_there_is_exactly_one() {
        // `remote.config` with no target used to pick "the first connected one",
        // showing another host's models when several remotes were registered.
        let registry = RemoteRegistry::new();
        assert!(registry.sole_connection().await.is_none());

        let (tx, _rx) = mpsc::channel(8);
        let one = RemoteServerConnection::new(
            "build01".into(),
            "build01".into(),
            None,
            PathBuf::from("/tmp/kkagent-remote-test-1.sock"),
            tx.clone(),
        );
        registry.register_connection(one.clone()).await;
        // Registered but not connected: it is not a candidate.
        assert!(registry.sole_connection().await.is_none());

        registry
            .add_server(
                "build02".into(),
                "build02".into(),
                None,
                PathBuf::from("/tmp/kkagent-remote-test-2.sock"),
            )
            .await;
        // Two connections registered, none connected yet.
        assert!(registry.sole_connection().await.is_none());
    }

    #[tokio::test]
    async fn a_retired_connection_refuses_to_connect_again() {
        // A connection replaced in the registry must stay dead: a reconnect
        // that slipped past the teardown would leave a second live bridge to
        // the same host, fighting the new connection for the ControlMaster.
        let (tx, _rx) = mpsc::channel(8);
        let conn = RemoteServerConnection::new(
            "host".into(),
            "host".into(),
            None,
            PathBuf::from("/tmp/kkagent-remote-test.sock"),
            tx,
        );
        conn.retire().await;
        let error = conn
            .connect()
            .await
            .expect_err("a retired connection must not connect");
        assert!(
            error.to_string().contains("retired"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn a_forwarded_reply_tells_the_client_which_workspace_it_is_on() {
        // A reply that names a working directory must come back with the
        // workspace key the client should treat as current, or a session switch
        // onto another host keeps routing at the shell's original workspace.
        let mut reply = serde_json::json!({
            "session_id": "remote-abc",
            "working_dir": "/srv/repo",
        });
        RemoteRegistry::annotate_workspace_key("build01:2222", &mut reply);
        // The key is `{server_id}:{working_dir}`, the same shape
        // `remote.register` registers routes under, so the client can hand it
        // straight back as a workspace.
        assert_eq!(reply["remote_workspace_key"], "build01:2222:/srv/repo");

        // The remote port must survive: keying on the bare host is the original
        // bug that made every workspace lookup miss.
        assert!(reply["remote_workspace_key"]
            .as_str()
            .unwrap()
            .starts_with("build01:2222:"));

        // A reply without a working dir (e.g. `sessions.fork`) must not invent a
        // workspace key — the client would jump to a workspace that never
        // existed.
        let mut bare = serde_json::json!({"session_id": "remote-new"});
        RemoteRegistry::annotate_workspace_key("build01:2222", &mut bare);
        assert!(bare.get("remote_workspace_key").is_none());

        // An empty / whitespace working dir is not a workspace either.
        let mut blank = serde_json::json!({"working_dir": "   "});
        RemoteRegistry::annotate_workspace_key("build01", &mut blank);
        assert!(blank.get("remote_workspace_key").is_none());
    }

    #[test]
    fn thinking_control_methods_are_forwarded_to_remote_sessions() {
        // Every per-session control a client can change at runtime must be in
        // the whitelist, or the call lands on the local server (which has no
        // such session) and fails with "Session not found".
        for method in [
            "session.set_model",
            "session.set_fallback_model",
            "session.set_permission_mode",
            "session.set_plan_mode",
            "session.set_thinking",
            "session.add_dir",
            // The queue lives on the server that owns the session.
            "session.prompt_queue",
        ] {
            assert!(
                SESSION_SCOPED_METHODS.contains(&method),
                "{method} must be forwarded"
            );
        }
        // The queue snapshot method was replaced by `session.prompt_queue`; a
        // stale entry would route nothing and hide the new one.
        assert!(!SESSION_SCOPED_METHODS.contains(&"session.set_prompt_queue"));
    }

    /// The allowlist has to track the dispatcher in **both** directions.
    ///
    /// A missing entry lands on the client's own server: on `--connect` / SSH,
    /// `ps.list` answered from the local process table for a remote session and
    /// `sessions.delete` / `archive` / `rename` / `discard` / `fork` acted on the
    /// local store. A stale entry is dead weight that hides the live name it was
    /// replaced by (as `session.set_prompt_queue` did for `session.prompt_queue`).
    #[test]
    fn every_allowlisted_method_is_answered_by_the_dispatcher() {
        const MAIN: &str = include_str!("main.rs");
        let answered = |method: &str| {
            let needle = format!("\"{method}\"");
            MAIN.lines().any(|line| {
                line.contains(&needle) && (line.contains("=>") || line.trim_end().ends_with('|'))
            })
        };

        for method in SESSION_SCOPED_METHODS {
            assert!(
                answered(method),
                "`{method}` is allowlisted but no dispatcher arm answers it — \
                 a stale entry routes nothing"
            );
        }

        // The session-store and process methods the allowlist used to miss:
        // each one takes a session_id, so it must reach the session's server.
        for method in [
            "sessions.fork",
            "sessions.archive",
            "sessions.delete",
            "sessions.discard",
            "sessions.rename",
            "ps.list",
            // Background shells are started by the server that owns the
            // session, so `ps.output` / `ps.stop` must reach it too.
            "ps.output",
            "ps.stop",
            // The activated skill set and the swarm roster live in the session
            // handle on the owning server.
            "skills.activate",
            "swarm.enter",
            "swarm.exit",
        ] {
            assert!(
                SESSION_SCOPED_METHODS.contains(&method),
                "{method} is session-scoped and must be forwarded"
            );
            assert!(answered(method), "precondition: {method} is dispatched");
        }

        // And the entries that named no dispatcher arm any more are gone.
        for stale in [
            "session.close",
            "session.context",
            "session.summary",
            "goal.set",
            "goal.cancel",
            "goal.complete",
            "goal.judge.chat",
        ] {
            assert!(
                !SESSION_SCOPED_METHODS.contains(&stale),
                "`{stale}` has no dispatcher arm and must not stay allowlisted"
            );
        }
    }

    /// The engine-scoped allowlist has to track the dispatcher too, and each
    /// entry must be answered by an arm that accepts a `workspace` param —
    /// otherwise the forwarding path has nothing to route on.
    #[test]
    fn engine_scoped_methods_are_dispatched_and_take_a_workspace() {
        const MAIN: &str = include_str!("main.rs");
        let answered = |method: &str| {
            let needle = format!("\"{method}\"");
            MAIN.lines()
                .any(|line| line.contains(&needle) && line.contains("=>"))
        };
        for method in ENGINE_SCOPED_METHODS {
            assert!(
                answered(method),
                "`{method}` is engine-scoped but no dispatcher arm answers it"
            );
        }
        // `skills.activate` is session-scoped (it mutates live session state),
        // not engine-scoped: keep the two lists from being confused.
        assert!(!ENGINE_SCOPED_METHODS.contains(&"skills.activate"));
        assert!(SESSION_SCOPED_METHODS.contains(&"skills.activate"));
    }

    /// `sessions.search` is a whole-database query: it has no session id to
    /// route on, so it routes by the caller's `workspace` instead. Pin the
    /// forwarding branch, since a missing one silently searched the client's own
    /// transcript DB during an SSH session.
    #[test]
    fn transcript_search_is_routed_by_workspace() {
        const MAIN: &str = include_str!("main.rs");
        let arm_start = MAIN
            .find("\"sessions.search\" =>")
            .expect("dispatcher still answers sessions.search");
        // The arm runs until the next top-level arm; a generous slice is enough
        // to see whether it forwards.
        let arm = &MAIN[arm_start..(arm_start + 3000).min(MAIN.len())];
        assert!(
            arm.contains("workspace_route"),
            "sessions.search must resolve the owning server from the workspace"
        );
        assert!(
            arm.contains("forward_workspace_call"),
            "sessions.search must forward to the server that owns the workspace"
        );
        assert!(
            arm.contains("localize_session_ids_in"),
            "hit session ids must come back external, or the next call for one \
             lands on the client's own server"
        );
    }

    /// The engine-scoped list has to keep the two groups that have no
    /// `session_id` to route on: the server's subagent tasks and its cron
    /// scheduler. Both answered from the client's own server during an SSH
    /// session when they were missing from the list.
    #[test]
    fn engine_scoped_methods_include_server_side_tasks_and_cron() {
        for method in ["tasks.list", "tasks.stop", "cron.list", "cron.delete"] {
            assert!(
                ENGINE_SCOPED_METHODS.contains(&method),
                "{method} has no session id to route on and must follow the workspace"
            );
        }
        // None of them may be in the session-scoped list: routing those by
        // session_id would forward a `task_id` call to the wrong server.
        for method in ["tasks.list", "tasks.stop", "cron.list", "cron.delete"] {
            assert!(
                !SESSION_SCOPED_METHODS.contains(&method),
                "{method} is engine-scoped, not session-scoped"
            );
        }
    }
}
