// Keep this binary's tests (Session::new et al.) out of the real
// ~/.kkagent home.
kkagent_core::install_test_home!();

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use std::collections::HashMap;
use std::io::{self, IsTerminal};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock as StdRwLock};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch, Mutex};
use tokio::task::AbortHandle;

use kkagent_client::KkagentClient;
use kkagent_config::{load_config, AppConfig, DisabledState};
use kkagent_core::plan_review::{resolve_exit_plan_approval, PlanReviewDisplay};
use kkagent_core::SubagentMirrorContext;
use kkagent_core::{
    is_safe_session_id, AgentLifecycleService, AgentLoop, BtwTurn, PermissionChain, Session,
    SessionBtwService, SessionCloseReason, SessionCreateSource, SessionFallbackModel,
    SessionSteerMailbox, SessionStore, SteerInput, TranscriptDb,
};
use kkagent_di::ServiceContainer;
use kkagent_llm::{ChatContent, ChatMessage};
use kkagent_mcp::{register_mcp_tools, McpManager};
use kkagent_protocol::subagent::{stamp_child_depth, SubagentManager};
use kkagent_protocol::{AgentEvent, Frame, PermissionMode, SessionStatus};
use kkagent_rpc::{transport::memory::create_memory_pair, RpcClient, RpcServer};
use kkagent_telemetry::{
    CloudAppender, CloudAppenderOptions, ConsoleAppender, FileAppender, TelemetryService,
};
use kkagent_tools::ToolRegistry;
use kkagent_tui::TuiApp;

mod diagnostics;
mod headless;
mod mcp_serve;
mod onboarding;
mod remote;
mod workspace_trust;
use diagnostics::RunDiagnostics;
use onboarding::{run_config, run_doctor, run_init};

struct LocalEndpointGuard(PathBuf);

impl Drop for LocalEndpointGuard {
    fn drop(&mut self) {
        if let Err(error) = kkagent_rpc::transport::uds::remove_endpoint(&self.0) {
            tracing::warn!(path = %self.0.display(), %error, "failed to remove local endpoint");
        }
    }
}

#[derive(Parser)]
#[command(name = "kkagent", version, about = "AI coding agent for your terminal")]
struct Cli {
    /// Path to config file
    #[arg(long)]
    config: Option<PathBuf>,

    /// Auto-approve regular tool calls (YOLO mode)
    #[arg(long, short = 'y', conflicts_with = "auto")]
    yolo: bool,

    /// Fully autonomous mode
    #[arg(long, conflicts_with = "yolo")]
    auto: bool,

    /// Start in Plan mode
    #[arg(long)]
    plan: bool,

    /// Non-interactive prompt mode
    #[arg(short = 'p', long)]
    prompt: Option<String>,

    /// Output format for -p mode (text | json | stream-json)
    #[arg(long, requires = "prompt")]
    output_format: Option<headless::OutputFormat>,

    /// Input format for -p mode (text | stream-json); stream-json reads NDJSON from stdin
    #[arg(long, requires = "prompt")]
    input_format: Option<headless::InputFormat>,

    /// Max agent rounds (LLM steps) per headless turn; exceeding exits with code 3
    #[arg(long, requires = "prompt")]
    max_turns: Option<u32>,

    /// Continue the most recent session (headless: with -p)
    #[arg(long = "continue", requires = "prompt")]
    continue_: bool,

    /// Resume an existing session by id (or prefix); with no id, show the session picker
    #[arg(long, short = 'r')]
    resume: Option<Option<String>>,

    /// Connect to an existing server
    #[arg(long)]
    connect: Option<String>,

    /// Keep the terminal's primary screen (native scrollback); skip alternate screen
    #[arg(long)]
    no_alt_screen: bool,

    /// Print the fully composed system prompt plus the registered tool
    /// inventory for the current workspace and exit (no model call, no
    /// session side effects)
    #[arg(long)]
    dump_system_prompt: bool,

    /// Disable Bash OS sandboxing and resource limits for this process (unsafe)
    #[arg(long)]
    disable_sandbox: bool,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Run or manage the standalone RPC server
    Server {
        #[command(subcommand)]
        command: Option<ServerCommand>,
        /// Socket path to listen on / connect to for stop|status
        #[arg(long, global = true)]
        listen: Option<String>,
        /// Also serve REST+WS on this address (e.g. 127.0.0.1:8787)
        #[arg(long)]
        http: Option<String>,
        /// Bearer/query token for HTTP API
        #[arg(long)]
        http_token: Option<String>,
        /// Enable the authenticated arbitrary-command terminal API
        #[arg(long)]
        allow_terminal_api: bool,
        /// Enable direct authenticated writes through POST /api/v1/fs
        #[arg(long)]
        allow_fs_write_api: bool,
        /// Per-token HTTP request limit per minute (0 disables limiting)
        #[arg(long, default_value_t = 600)]
        http_rate_limit: u32,
        /// Append structured HTTP audit records to this file
        #[arg(long)]
        http_audit_log: Option<PathBuf>,
    },
    /// Serve Agent Client Protocol over stdio (IDE bridge)
    Acp {
        /// Run every session under this role from `[agent_roles.NAME]` in the
        /// user config (system prompt + strict tool allowlist). The role is a
        /// ceiling that session parameters can only narrow.
        #[arg(long)]
        role: Option<String>,
        /// Do not load project instruction files (AGENTS.md)
        #[arg(long)]
        no_project_instructions: bool,
        /// Do not load or run hooks
        #[arg(long)]
        no_hooks: bool,
        /// Do not load plugins
        #[arg(long)]
        no_plugins: bool,
        /// Where sessions and messages live; overrides `[storage] backend`.
        /// `host` makes the connected client the only store and fails
        /// closed when it does not serve one.
        #[arg(long, value_enum)]
        storage: Option<StorageArg>,
    },
    /// Lightweight stdio bridge to a local kkagent server (used by SSH remote workspace)
    Bridge {
        /// Read/write NDJSON RPC frames on stdin/stdout
        #[arg(long)]
        stdio: bool,
        /// Local endpoint to bridge to (default: server.sock)
        #[arg(long)]
        listen: Option<String>,
    },
    /// Open a remote workspace via SSH
    Ssh {
        /// SSH host (uses system OpenSSH host semantics / ~/.ssh/config)
        host: String,
        /// Remote workspace path (default: home directory)
        path: Option<String>,
        /// SSH port (default: use ~/.ssh/config or 22)
        #[arg(short = 'P', long)]
        port: Option<u16>,
    },
    /// Expose kkagent as an MCP (Model Context Protocol) server
    Mcp {
        #[command(subcommand)]
        command: McpCommand,
    },
    /// Manage Kimi Code managed-account authentication
    Auth {
        #[command(subcommand)]
        command: AuthCommands,
    },
    /// Create a minimal working configuration (interactive by default)
    Init {
        /// safe | default | full-auto
        #[arg(long, default_value = "default")]
        preset: String,
        /// openai | anthropic | kimi | google | custom
        #[arg(long)]
        provider: Option<String>,
        /// Provider model id
        #[arg(long)]
        model: Option<String>,
        /// Override provider base URL
        #[arg(long)]
        base_url: Option<String>,
        /// Replace an existing config file
        #[arg(long)]
        force: bool,
        /// Never prompt; missing required values are errors
        #[arg(long)]
        non_interactive: bool,
    },
    /// Inspect and edit configuration
    Config {
        #[command(subcommand)]
        command: ConfigCommands,
    },
    /// Check configuration, provider, sandbox, storage, and common tools
    Doctor {
        /// Emit machine-readable JSON
        #[arg(long)]
        json: bool,
        /// Also probe the configured provider endpoint
        #[arg(long)]
        live: bool,
        /// Print a support-bundle inventory (no secrets / transcripts) and exit
        #[arg(long)]
        bundle: bool,
    },
    /// Import legacy kimi-code / `.kimi` sessions into kkagent
    Migrate {
        /// Legacy data root (e.g. ~/.kimi)
        #[arg(long)]
        from: PathBuf,
        /// Preview without writing to the transcript DB
        #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
        dry_run: bool,
        /// Actually write imported sessions (disables dry-run)
        #[arg(long)]
        apply: bool,
        /// Emit machine-readable JSON report
        #[arg(long)]
        json: bool,
    },
    /// Generate shell completion scripts
    Completions {
        /// bash | zsh | fish | powershell
        shell: String,
    },
    /// Export one session as a self-contained debug bundle for analysis
    ///
    /// Writes transcript.json, filtered audit.jsonl, filtered kkagent.log,
    /// tool-results, and the on-disk session directory into a single folder
    /// (default under ~/.kkagent/exports/). Never includes other sessions.
    ExportSession {
        /// Session id (see `kk config show` / session index)
        session_id: String,
        /// Output directory (created; must not already exist)
        #[arg(long)]
        output: Option<PathBuf>,
        /// Also print the manifest JSON to stdout
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum ServerCommand {
    /// Stop the running standalone server (refuses when a turn is active)
    Stop,
    /// Show standalone server status
    Status {
        /// Emit machine-readable JSON
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
pub(crate) enum ConfigCommands {
    /// Print the effective config with secrets redacted
    Show,
    /// Read a dotted config key
    Get { key: String },
    /// Set a dotted config key to a TOML value
    Set { key: String, value: String },
    /// Apply safe, default, or full-auto runtime defaults
    Preset { name: String },
    /// Preview schema migrations without writing (dry-run)
    Migrate {
        /// Actually write after backup (default is dry-run)
        #[arg(long)]
        apply: bool,
    },
    /// Check / repair transcript DB integrity
    Repair {
        /// Quarantine corrupt rows after backup (default: check only)
        #[arg(long)]
        apply: bool,
    },
}

#[derive(Subcommand)]
enum McpCommand {
    /// Serve MCP over stdio (expose kkagent as tools to any MCP client)
    Serve {
        /// Serve over Streamable HTTP at this address instead of stdio
        /// (e.g. `--http` for 127.0.0.1:8788 or `--http 0.0.0.0:9000`)
        #[arg(long, value_name = "ADDR", num_args(0..=1), default_missing_value = "127.0.0.1:8788")]
        http: Option<String>,
        /// Bearer token for HTTP mode. Prefer the KKAGENT_MCP_HTTP_TOKEN
        /// environment variable (this CLI flag is visible in process
        /// listings); default: that env, else the persisted local kkagent
        /// HTTP token
        #[arg(long, value_name = "TOKEN")]
        http_token: Option<String>,
        /// Run the OpenAI Secure MCP Tunnel client for this tunnel id so
        /// ChatGPT / Codex can reach this endpoint; implies --http.
        /// Requires CONTROL_PLANE_API_KEY and a tunnel-client binary on PATH
        /// (or pass --tunnel-client).
        #[arg(long, value_name = "TUNNEL_ID")]
        tunnel: Option<String>,
        /// Path to the tunnel-client binary (default: search PATH)
        #[arg(long, value_name = "PATH")]
        tunnel_client: Option<PathBuf>,
        /// Start in the background (detach from the terminal) and return
        /// immediately; manage with `kkagent mcp stop` / `kkagent mcp status`
        #[arg(long)]
        daemon: bool,
        /// Override `get_progress` / `wait_tasks` wait duration in milliseconds
        /// (local mode only). Prevents callers from guessing short timeouts and
        /// polling repeatedly; actionable states still return immediately.
        #[arg(long, value_name = "MS")]
        progress_wait_ms: Option<u64>,
    },
    /// Stop the background MCP HTTP server (started with --daemon)
    Stop,
    /// Show background MCP HTTP server status
    Status {
        /// Emit machine-readable JSON
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum AuthCommands {
    /// Sign in with the Kimi device-code flow and provision managed models
    Login {
        #[arg(long)]
        oauth_host: Option<String>,
        #[arg(long)]
        base_url: Option<String>,
    },
    /// Remove the locally stored Kimi credential
    Logout,
    /// Show whether a Kimi credential is available
    Status,
}

fn validate_runtime_cli(cli: &Cli) -> Result<()> {
    if cli.connect.is_some() && cli.command.is_some() {
        anyhow::bail!("--connect is only valid for TUI or --prompt mode");
    }
    if cli.disable_sandbox && cli.connect.is_some() {
        anyhow::bail!(
            "--disable-sandbox cannot be used with --connect; configure the remote server instead"
        );
    }
    Ok(())
}

fn apply_runtime_overrides(cli: &Cli, config: &mut AppConfig) {
    if cli.disable_sandbox {
        config.sandbox.mode = "disabled".into();
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    // --dump-system-prompt prints to stdout and must not disturb the TUI.
    if cli.dump_system_prompt {
        if cli.command.is_some() || cli.prompt.is_some() {
            anyhow::bail!("--dump-system-prompt cannot be combined with a subcommand or --prompt");
        }
        return run_dump_system_prompt(cli.config.as_deref()).await;
    }

    let is_tui = (cli.command.is_none() && cli.prompt.is_none())
        || matches!(cli.command, Some(Commands::Ssh { .. }));
    let is_server = matches!(cli.command, Some(Commands::Server { .. }));

    // Detect an unusable kkagent home (e.g. `~/.kkagent` being a regular file)
    // before logging/diagnostics try to write into it, so the user gets one
    // clear, actionable error instead of cryptic OS errors like `File exists`.
    kkagent_config::validate_config_dir()?;

    init_logging(is_tui, is_server)?;

    let mut diagnostics = RunDiagnostics::start(runtime_mode(&cli))?;
    diagnostics.install_panic_hook();
    diagnostics.start_signal_watchers();

    let result = run(cli).await;
    diagnostics.finish(result.as_ref().err());
    result
}

fn runtime_mode(cli: &Cli) -> &'static str {
    if cli.dump_system_prompt {
        return "dump_system_prompt";
    }
    match (&cli.command, &cli.prompt) {
        (Some(Commands::Server { .. }), _) => "server",
        (Some(Commands::Acp { .. }), _) => "acp",
        (Some(Commands::Bridge { .. }), _) => "bridge",
        (Some(Commands::Ssh { .. }), _) => "ssh",
        (Some(Commands::Mcp { .. }), _) => "mcp",
        (Some(Commands::Auth { .. }), _) => "auth",
        (Some(Commands::Init { .. }), _) => "init",
        (Some(Commands::Config { .. }), _) => "config",
        (Some(Commands::Doctor { .. }), _) => "doctor",
        (Some(Commands::Migrate { .. }), _) => "migrate",
        (Some(Commands::Completions { .. }), _) => "completions",
        (Some(Commands::ExportSession { .. }), _) => "export_session",
        (None, Some(_)) => "print",
        (None, None) => "tui",
    }
}

async fn run(cli: Cli) -> Result<()> {
    if let Some(Commands::Auth { command }) = &cli.command {
        return run_auth(command, cli.config.as_deref()).await;
    }
    match &cli.command {
        Some(Commands::Init {
            preset,
            provider,
            model,
            base_url,
            force,
            non_interactive,
        }) => {
            return run_init(
                cli.config.as_deref(),
                preset,
                provider.as_deref(),
                model.as_deref(),
                base_url.as_deref(),
                *force,
                *non_interactive,
            )
        }
        Some(Commands::Config { command }) => {
            return run_config(command, cli.config.as_deref());
        }
        Some(Commands::Doctor { json, live, bundle }) => {
            if *bundle {
                return print_doctor_bundle(cli.config.as_deref());
            }
            return run_doctor(cli.config.as_deref(), *json, *live).await;
        }
        Some(Commands::Migrate {
            from,
            dry_run,
            apply,
            json,
        }) => {
            let effective_dry_run = if *apply { false } else { *dry_run };
            let report = kkagent_core::migrate_legacy_home(from, effective_dry_run)?;
            if *json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!("migrate from {} (dry_run={})", report.from, report.dry_run);
                println!(
                    "scanned={} imported_sessions={} imported_messages={}",
                    report.scanned_sessions, report.imported_sessions, report.imported_messages
                );
                for skip in &report.skipped {
                    println!("skip: {skip}");
                }
                for err in &report.errors {
                    eprintln!("error: {err}");
                }
            }
            if !report.errors.is_empty() {
                anyhow::bail!("migration finished with {} error(s)", report.errors.len());
            }
            return Ok(());
        }
        Some(Commands::Completions { shell }) => {
            return print_completions(shell);
        }
        Some(Commands::ExportSession {
            session_id,
            output,
            json,
        }) => {
            return run_export_session(session_id, output.as_deref(), *json);
        }
        _ => {}
    }

    // Bridge is a pure proxy; it needs no config, no provider, no sandbox.
    if let Some(Commands::Bridge { stdio, listen }) = &cli.command {
        if !stdio {
            anyhow::bail!("bridge currently requires --stdio");
        }
        return run_bridge_stdio(listen.clone()).await;
    }

    validate_runtime_cli(&cli)?;

    let config_path = cli
        .config
        .clone()
        .unwrap_or_else(kkagent_config::default_config_path);
    if !config_path.exists() {
        if cli.config.is_none() && io::stdin().is_terminal() && io::stdout().is_terminal() {
            println!("No kkagent config found. Starting first-run setup.\n");
            run_init(None, "default", None, None, None, false, false)?;
        } else {
            anyhow::bail!(
                "configuration not found at {}; run `kkagent init` first",
                config_path.display()
            );
        }
    }
    let mut config = load_config(Some(&config_path))?;
    apply_runtime_overrides(&cli, &mut config);
    if cli.connect.is_none() {
        hydrate_provider_oauth(&mut config).await?;
    }

    let permission_mode = if cli.auto {
        PermissionMode::Auto
    } else if cli.yolo {
        PermissionMode::Yolo
    } else {
        config
            .effective_permission_mode()
            .parse()
            .unwrap_or(PermissionMode::Manual)
    };

    match cli.command {
        Some(Commands::Server {
            command: Some(ServerCommand::Stop),
            listen,
            ..
        }) => run_server_stop(listen).await,
        Some(Commands::Server {
            command: Some(ServerCommand::Status { json }),
            listen,
            ..
        }) => run_server_status(listen, json).await,
        Some(Commands::Server {
            command: None,
            listen,
            http,
            http_token,
            allow_terminal_api,
            allow_fs_write_api,
            http_rate_limit,
            http_audit_log,
        }) => {
            let mut token = http_token.or_else(|| std::env::var("KKAGENT_HTTP_TOKEN").ok());
            if http.is_some() && token.as_deref().is_none_or(str::is_empty) {
                let generated = load_or_generate_http_token();
                tracing::warn!("No HTTP token was supplied. Using persisted token: {generated}");
                token = Some(generated);
            }
            let mut scoped_tokens = HashMap::new();
            if let Ok(token) = std::env::var("KKAGENT_HTTP_READ_TOKEN") {
                if !token.trim().is_empty() {
                    scoped_tokens.insert(token, vec!["read".into()]);
                }
            }
            if let Ok(token) = std::env::var("KKAGENT_HTTP_WRITE_TOKEN") {
                if !token.trim().is_empty() {
                    scoped_tokens.insert(token, vec!["read".into(), "write".into()]);
                }
            }
            if let Ok(token) = std::env::var("KKAGENT_HTTP_TERMINAL_TOKEN") {
                if !token.trim().is_empty() {
                    scoped_tokens.insert(token, vec!["read".into(), "terminal".into()]);
                }
            }
            let security = kkagent_rpc::HttpSecurityOptions {
                scoped_tokens,
                allow_terminal_api,
                allow_fs_write_api,
                requests_per_minute: http_rate_limit,
                audit_log: Some(http_audit_log.unwrap_or_else(|| {
                    kkagent_config::default_config_dir().join("http-audit.jsonl")
                })),
            };
            run_server(config, config_path, listen, http, token, security).await
        }
        Some(Commands::Acp {
            role,
            no_project_instructions,
            no_hooks,
            no_plugins,
            storage,
        }) => {
            let mut policy = kkagent_core::role::ProcessPolicy::from_config(
                &config,
                role.as_deref(),
                kkagent_config::ExtensionsConfig {
                    load_project_instructions: !no_project_instructions,
                    load_hooks: !no_hooks,
                    load_plugins: !no_plugins,
                },
            )
            .map_err(|error| anyhow::anyhow!("{error}"))?;
            if let Some(storage) = storage {
                policy.storage = storage.into();
            }
            let (shutdown_tx, _) = watch::channel(false);
            let state = build_server_state_with_shutdown(
                Arc::new(config),
                config_path,
                shutdown_tx,
                kkagent_rpc::HttpSecurityOptions::default(),
                None,
                None,
                policy,
            )
            .await?;
            let server = kkagent_acp::AcpServer::with_host(Arc::new(AgentAcpHost { state }));
            server.serve_stdio().await
        }
        Some(Commands::Bridge { .. }) => {
            unreachable!("bridge handled before config startup")
        }
        Some(Commands::Ssh { host, path, port }) => {
            run_ssh(
                config,
                config_path,
                permission_mode,
                host,
                path,
                port,
                cli.no_alt_screen,
            )
            .await
        }
        Some(Commands::Mcp {
            command: McpCommand::Stop,
        }) => run_mcp_stop().await,
        Some(Commands::Mcp {
            command: McpCommand::Status { json },
        }) => run_mcp_status(json).await,
        Some(Commands::Mcp {
            command:
                McpCommand::Serve {
                    http,
                    http_token,
                    tunnel,
                    tunnel_client,
                    daemon,
                    progress_wait_ms,
                },
        }) => {
            let tunnel_options = tunnel.map(|tunnel_id| mcp_serve::TunnelOptions {
                tunnel_id,
                client_bin: tunnel_client,
                api_key: None,
            });
            // --tunnel implies HTTP mode on the default address.
            let http =
                http.or_else(|| (tunnel_options.is_some()).then(|| "127.0.0.1:8788".to_string()));
            let Some(addr) = http else {
                // stdio mode is inherently foreground; --daemon needs HTTP.
                if daemon {
                    anyhow::bail!("--daemon requires --http (or --tunnel)");
                }
                let _ = mcp_serve::run_mcp_serve(
                    Arc::new(config),
                    Some(&config_path),
                    progress_wait_ms,
                )
                .await;
                return Ok(());
            };
            if daemon {
                return run_mcp_daemon(
                    config_path,
                    &addr,
                    http_token,
                    tunnel_options.as_ref(),
                    progress_wait_ms,
                )
                .await;
            }
            mcp_serve::run_mcp_serve_http(
                Arc::new(config),
                &addr,
                http_token,
                tunnel_options,
                Some(&config_path),
                progress_wait_ms,
            )
            .await
        }
        Some(Commands::Auth { .. }) => unreachable!("auth handled before config startup"),
        Some(
            Commands::Init { .. }
            | Commands::Config { .. }
            | Commands::Doctor { .. }
            | Commands::Migrate { .. }
            | Commands::Completions { .. }
            | Commands::ExportSession { .. },
        ) => {
            unreachable!("setup commands handled before runtime startup")
        }
        None => {
            if let Some(prompt) = cli.prompt.clone() {
                let resume = match (cli.resume, cli.continue_) {
                    (Some(Some(id)), _) => headless::Resume::Id(id),
                    (Some(None), _) => headless::Resume::Latest,
                    (None, true) => headless::Resume::Latest,
                    (None, false) => headless::Resume::New,
                };
                let print_opts = headless::PrintModeOptions {
                    prompt,
                    permission_mode: Some(permission_mode),
                    output_format: cli.output_format,
                    input_format: cli.input_format,
                    max_turns: cli.max_turns,
                    resume: Some(resume),
                };
                run_print_mode(config, config_path, cli.connect, print_opts).await
            } else {
                run_tui(
                    config,
                    config_path,
                    permission_mode,
                    cli.plan,
                    cli.resume,
                    cli.connect,
                    cli.no_alt_screen,
                )
                .await
            }
        }
    }
}

fn print_completions(shell: &str) -> Result<()> {
    let name = "kkagent";
    match shell.to_ascii_lowercase().as_str() {
        "bash" => {
            println!(
                r#"# kkagent bash completion — add to ~/.bashrc:
#   eval "$(kkagent completions bash)"
_kkagent() {{
  local cur="${{COMP_WORDS[COMP_CWORD]}}"
  local cmds="server acp bridge ssh mcp auth init config doctor completions"
  if [[ ${{COMP_CWORD}} -eq 1 ]]; then
    COMPREPLY=( $(compgen -W "$cmds --help --version --config --yolo --auto --plan --prompt --resume --connect --no-alt-screen --dump-system-prompt" -- "$cur") )
  elif [[ ${{COMP_WORDS[1]}} == server ]]; then
    COMPREPLY=( $(compgen -W "stop status --listen --http --help" -- "$cur") )
  fi
}}
complete -F _kkagent {name}
"#
            );
        }
        "zsh" => {
            println!(
                r#"# kkagent zsh completion — add to ~/.zshrc:
#   eval "$(kkagent completions zsh)"
#compdef kkagent
_arguments \
  '--config[Path to config]:file:_files' \
  '--yolo[Auto-approve tools]' \
  '--auto[Fully autonomous]' \
  '--plan[Start in plan mode]' \
  '--prompt[Non-interactive prompt]:text:' \
  '--resume[Resume session]:id:' \
  '-r[Resume session]:id:' \
  '--connect[Connect to server]:endpoint:' \
  '--no-alt-screen[Keep primary screen]' \
  '--dump-system-prompt[Print the composed system prompt and exit]' \
  '1:command:(server acp bridge ssh mcp auth init config doctor completions export-session)'
"#
            );
        }
        "fish" => {
            println!(
                r#"# kkagent fish completion — save to ~/.config/fish/completions/kkagent.fish
complete -c kkagent -n '__fish_use_subcommand' -a 'server acp bridge ssh mcp auth init config doctor completions'
complete -c kkagent -l config -r
complete -c kkagent -l yolo
complete -c kkagent -l auto
complete -c kkagent -l plan
complete -c kkagent -l prompt -r
complete -c kkagent -l resume -r
complete -c kkagent -s r -l resume -r
complete -c kkagent -l connect -r
complete -c kkagent -l no-alt-screen
complete -c kkagent -l dump-system-prompt
"#
            );
        }
        "powershell" | "pwsh" => {
            println!(
                r#"# kkagent PowerShell completion — add to $PROFILE:
#   kkagent completions powershell | Out-String | Invoke-Expression
Register-ArgumentCompleter -CommandName kkagent -ScriptBlock {{
  param($wordToComplete, $commandAst, $cursorPosition)
  $cmds = @('server','acp','bridge','ssh','mcp','auth','init','config','doctor','completions')
  $cmds | Where-Object {{ $_ -like "$wordToComplete*" }} | ForEach-Object {{
    [System.Management.Automation.CompletionResult]::new($_, $_, 'ParameterValue', $_)
  }}
}}
"#
            );
        }
        other => anyhow::bail!("unsupported shell '{other}' (use bash|zsh|fish|powershell)"),
    }
    Ok(())
}

fn print_doctor_bundle(configured_path: Option<&std::path::Path>) -> Result<()> {
    let path = configured_path
        .map(std::path::Path::to_path_buf)
        .unwrap_or_else(kkagent_config::default_config_path);
    let dir = kkagent_config::default_config_dir();
    println!("kkagent doctor --bundle (inventory only; nothing collected yet)");
    println!("Would include:");
    println!("  - version: {}", env!("CARGO_PKG_VERSION"));
    println!(
        "  - platform: {} {}",
        std::env::consts::OS,
        std::env::consts::ARCH
    );
    println!("  - config path: {}", path.display());
    println!("  - config dir: {}", dir.display());
    println!("  - desensitized config summary (no api keys)");
    println!("  - doctor health checks");
    println!(
        "  - truncated recent logs (if present under {})",
        dir.join("logs").display()
    );
    println!("Would NOT include: transcripts, file contents, secrets, Wiki results");
    println!("Re-run with confirmation in a future release to write a zip; this inventory is cancel-safe.");
    Ok(())
}

/// Where the global tracing subscriber writes.
///
/// - TUI: file only (stderr belongs to the alternate screen).
/// - Server: file **and** stderr. Standalone servers spawned by the TUI get
///   `Stdio::null()` on both pipes, so without the file sink their logs
///   (including session-tagged `LLM stream error` lines that
///   `export_session_debug_bundle` filters on) would be lost entirely.
/// - Everything else: stderr only.
fn init_logging(tui_mode: bool, server_mode: bool) -> Result<()> {
    let filter = tracing_subscriber::EnvFilter::from_default_env()
        .add_directive("kkagent=info".parse().unwrap());

    if tui_mode || server_mode {
        let dir = kkagent_config::default_config_dir();
        std::fs::create_dir_all(&dir)?;
        let path = dir.join("kkagent.log");
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)?;
        let subscriber = tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_ansi(false);
        if server_mode {
            subscriber.with_writer(Tee::new(file)).init();
        } else {
            subscriber.with_writer(std::sync::Mutex::new(file)).init();
        }
    } else {
        tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_writer(std::io::stderr)
            .init();
    }
    Ok(())
}

/// [`tracing_subscriber::fmt::MakeWriter`] that duplicates every log line to a
/// shared append-only file and to stderr. The file handle is shared across
/// threads (one `Mutex`), mirroring the TUI's `Mutex<File>` writer.
struct Tee {
    file: std::sync::Mutex<std::fs::File>,
}

impl Tee {
    fn new(file: std::fs::File) -> Self {
        Self {
            file: std::sync::Mutex::new(file),
        }
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Tee {
    type Writer = TeeWriter<'a>;

    fn make_writer(&'a self) -> Self::Writer {
        TeeWriter { file: &self.file }
    }
}

struct TeeWriter<'a> {
    file: &'a std::sync::Mutex<std::fs::File>,
}

impl std::io::Write for TeeWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if let Ok(mut file) = self.file.lock() {
            // Log persistence must never take the process down: a failed file
            // write still reaches stderr.
            let _ = file.write_all(buf);
        }
        let _ = std::io::stderr().write_all(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        if let Ok(mut file) = self.file.lock() {
            let _ = file.flush();
        }
        let _ = std::io::stderr().flush();
        Ok(())
    }
}

async fn run_auth(command: &AuthCommands, config_path: Option<&std::path::Path>) -> Result<()> {
    let storage = kkagent_oauth::FileTokenStorage::for_key("kimi-code")?;
    match command {
        AuthCommands::Login {
            oauth_host,
            base_url,
        } => {
            let flow = kkagent_oauth::kimi_oauth_config(oauth_host.as_deref());
            let device = kkagent_oauth::request_device_authorization(&flow).await?;
            let verification = device
                .verification_uri_complete
                .as_deref()
                .unwrap_or(&device.verification_uri);
            println!("Open this URL to sign in:\n{verification}");
            println!("Device code: {}", device.user_code);
            let token = kkagent_oauth::poll_device_token(&flow, &device).await?;
            storage.save(&token)?;
            let base_url = base_url
                .as_deref()
                .unwrap_or(kkagent_oauth::DEFAULT_KIMI_CODE_BASE_URL);
            provision_managed_kimi_config(
                config_path.unwrap_or(&kkagent_config::default_config_path()),
                base_url,
                oauth_host.as_deref(),
                &token.access_token,
            )
            .await?;
            println!("Kimi login succeeded and managed models were written to config.");
            Ok(())
        }
        AuthCommands::Logout => {
            storage.clear()?;
            println!("Kimi credential removed.");
            Ok(())
        }
        AuthCommands::Status => {
            let status = match storage.load_result()? {
                Some(token) if token.expires_at.is_some_and(|at| at <= chrono::Utc::now()) => {
                    "expired"
                }
                Some(_) => "authenticated",
                None => "not authenticated",
            };
            println!("Kimi OAuth: {status}");
            Ok(())
        }
    }
}

async fn hydrate_provider_oauth(config: &mut AppConfig) -> Result<()> {
    for (name, provider) in &mut config.providers {
        let Some(oauth) = provider.oauth.as_ref() else {
            continue;
        };
        if provider
            .api_key
            .as_deref()
            .is_some_and(|key| !key.is_empty())
        {
            continue;
        }
        let storage = kkagent_oauth::FileTokenStorage::for_key(&oauth.key)?;
        let token = kkagent_oauth::load_fresh_kimi_token(&storage, oauth.oauth_host.as_deref())
            .await?
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "provider {name} requires Kimi OAuth login; run `kkagent auth login`"
                )
            })?;
        provider.api_key = Some(token.access_token);
        for (header, value) in kkagent_oauth::kimi_identity_headers() {
            provider.custom_headers.entry(header).or_insert(value);
        }
    }
    Ok(())
}

async fn provision_managed_kimi_config(
    config_path: &std::path::Path,
    base_url: &str,
    oauth_host: Option<&str>,
    access_token: &str,
) -> Result<()> {
    let base_url = base_url.trim_end_matches('/');
    let mut request = reqwest::Client::new()
        .get(format!("{base_url}/models"))
        .bearer_auth(access_token)
        .header("accept", "application/json");
    for (name, value) in kkagent_oauth::kimi_identity_headers() {
        request = request.header(name, value);
    }
    let response = request.send().await?;
    let status = response.status();
    let body = response.text().await?;
    if !status.is_success() {
        anyhow::bail!("Kimi model catalog failed with HTTP {status}: {body}");
    }
    let payload: serde_json::Value = serde_json::from_str(&body)?;
    let models = payload
        .get("data")
        .and_then(|data| data.as_array())
        .ok_or_else(|| anyhow::anyhow!("Kimi model catalog response has no data array"))?;
    let mut config: AppConfig = if config_path.exists() {
        toml::from_str(&std::fs::read_to_string(config_path)?)?
    } else {
        AppConfig::default()
    };
    let provider_name = "managed:kimi-code".to_string();
    config.providers.insert(
        provider_name.clone(),
        kkagent_config::ProviderConfig {
            provider_type: "kimi".into(),
            api_key: None,
            api_key_env: None,
            base_url: Some(base_url.into()),
            custom_headers: HashMap::new(),
            oauth: Some(kkagent_config::ProviderOAuthConfig {
                storage: "file".into(),
                key: "kimi-code".into(),
                oauth_host: oauth_host.map(str::to_string),
            }),
            first_token_timeout_ms: None,
            request_timeout_ms: None,
            read_timeout_ms: None,
            extra_fields: Default::default(),
        },
    );
    let mut first_alias = None;
    for model in models {
        let Some(id) = model.get("id").and_then(|id| id.as_str()) else {
            continue;
        };
        let context_length = model
            .get("context_length")
            .and_then(|value| value.as_u64())
            .filter(|value| *value > 0)
            .ok_or_else(|| anyhow::anyhow!("Kimi model {id} has no positive context_length"))?;
        let mut capabilities = Vec::new();
        if model
            .get("supports_tool_use")
            .and_then(|value| value.as_bool())
            .unwrap_or(true)
        {
            capabilities.push("tool_use".into());
        }
        if model
            .get("supports_reasoning")
            .and_then(|value| value.as_bool())
            .unwrap_or(false)
        {
            capabilities.push("thinking".into());
        }
        if model
            .get("supports_image_in")
            .and_then(|value| value.as_bool())
            .unwrap_or(false)
        {
            capabilities.push("image_in".into());
        }
        if model
            .get("supports_video_in")
            .and_then(|value| value.as_bool())
            .unwrap_or(false)
        {
            capabilities.push("video_in".into());
        }
        let alias = format!("kimi-code/{id}");
        first_alias.get_or_insert_with(|| alias.clone());
        config.models.insert(
            alias,
            kkagent_config::ModelConfig {
                provider: provider_name.clone(),
                model: id.into(),
                max_context_size: Some(context_length),
                max_output_size: None,
                capabilities,
                display_name: model
                    .get("display_name")
                    .and_then(|value| value.as_str())
                    .map(str::to_string),
                support_efforts: model
                    .get("think_efforts")
                    .and_then(|value| value.get("valid_efforts"))
                    .and_then(|value| value.as_array())
                    .map(|values| {
                        values
                            .iter()
                            .filter_map(|value| value.as_str().map(str::to_string))
                            .collect()
                    })
                    .unwrap_or_default(),
                default_effort: model
                    .get("think_efforts")
                    .and_then(|value| value.get("default_effort"))
                    .and_then(|value| value.as_str())
                    .map(str::to_string),
                pricing: None,
                adaptive_thinking: None,
                experimental_adaptive_thinking: false,
                experimental_vision_proxy: false,
                experimental_tool_result_images_as_user_message: false,
                experimental_visible_empty_retries: 0,
                experimental_bad_toolcall_auto_retries: 0,
                experimental_retry_partial_stream_errors: None,
                first_token_timeout_ms: None,
            },
        );
    }
    let first_alias = first_alias.ok_or_else(|| anyhow::anyhow!("Kimi returned no models"))?;
    if config.default_model.is_none()
        || config
            .default_model
            .as_deref()
            .is_some_and(|model| model.starts_with("kimi-code/"))
    {
        config.default_model = Some(first_alias);
    }
    config.validate()?;
    if let Some(parent) = config_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    write_private_config(config_path, toml::to_string_pretty(&config)?.as_bytes())?;
    Ok(())
}

fn write_private_config(path: &std::path::Path, contents: &[u8]) -> Result<()> {
    let tmp = path.with_extension(format!(
        "tmp-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    let mut options = std::fs::OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&tmp)?;
    use std::io::Write;
    file.write_all(contents)?;
    file.sync_all()?;
    drop(file);
    #[cfg(windows)]
    if path.exists() {
        std::fs::remove_file(path)?;
    }
    if let Err(error) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(error.into());
    }
    Ok(())
}

/// Review and persist the grants a workspace needs before its server starts.
///
/// The review itself (discovery, which grants are still missing, how answers
/// become a record, where the record is stored) lives in
/// `kkagent_config::trust_review`; the terminal prompt comes from the TUI
/// crate, and only the prompt. Keeping the decisions here rather than in a
/// client crate is what lets a headless `kkagent server` reach the same
/// conclusion with no TUI linked in.
///
/// Like the server's `workspace.trust` handler, this normalises the record
/// before it is stored: the store is what the sandbox and the Git badge read,
/// so a path that is not canonical, or a grant that was denied, must not reach
/// the file either.
fn ensure_workspace_trust(
    config: &mut AppConfig,
    config_path: &Path,
    workspace: &Path,
    use_alt_screen: bool,
) -> Result<kkagent_config::WorkspaceTrust> {
    let review = kkagent_config::plan_review(config, workspace)?;
    let answers = if review.needs_answers() {
        workspace_trust::prompt_trust_questions(review.questions(), use_alt_screen)?
    } else {
        Vec::new()
    };
    let mut record = review.apply_answers(&answers)?;
    // A discovered Git-metadata path can fail to canonicalise (Git reported a
    // location that does not exist yet); a grant to a missing path buys
    // nothing, and `canonicalize_workspace_trust` would refuse the whole
    // record over it, so drop those instead of failing startup.
    let before = record.git_metadata_paths.len();
    record
        .git_metadata_paths
        .retain(|path| Path::new(path).exists());
    if record.git_metadata_paths.len() != before {
        tracing::warn!(
            workspace = %workspace.display(),
            dropped = before - record.git_metadata_paths.len(),
            "dropped Git metadata grants whose path no longer exists"
        );
    }
    let record = kkagent_config::canonicalize_workspace_trust(record)?;

    // Preserve a broader inherited record rather than creating a narrower
    // duplicate for every directory entered beneath it.
    config.workspace_trust.upsert(record.clone());
    config.workspace_trust.save(config_path)?;
    Ok(record)
}

async fn run_tui(
    mut config: AppConfig,
    config_path: PathBuf,
    permission_mode: PermissionMode,
    plan_mode: bool,
    resume: Option<Option<String>>,
    connect: Option<String>,
    no_alt_screen: bool,
) -> Result<()> {
    let workspace = std::env::current_dir()
        .and_then(std::fs::canonicalize)
        .context("cannot resolve the TUI workspace")?;
    let is_remote = connect.is_some();
    if !is_remote && !config.sandbox.is_disabled() {
        ensure_workspace_trust(&mut config, &config_path, &workspace, !no_alt_screen)?;
    }

    let (event_tx, event_rx) = mpsc::channel::<Frame>(256);
    let mut resume = resume;
    let (rpc_client, server_handle, allows_background_detach) = if let Some(endpoint) = connect {
        let stream =
            kkagent_rpc::transport::uds::connect_uds(std::path::Path::new(&endpoint)).await?;
        maybe_auto_resume(&mut resume, true);
        (RpcClient::new(stream, event_tx), None, true)
    } else if config.server.standalone {
        match connect_or_spawn_standalone(&config_path).await {
            Ok(stream) => {
                maybe_auto_resume(&mut resume, true);
                (RpcClient::new(stream, event_tx), None, true)
            }
            Err(error) => {
                tracing::warn!(
                    %error,
                    "standalone server unavailable; falling back to in-process server (Ctrl+B disabled)"
                );
                maybe_auto_resume(&mut resume, false);
                let (client_stream, server_stream) = create_memory_pair();
                let server_config = Arc::new(config.clone());
                let server_config_path = config_path.clone();
                let handle = tokio::spawn(async move {
                    run_server_handler(server_stream, server_config, server_config_path).await
                });
                tokio::task::yield_now().await;
                (RpcClient::new(client_stream, event_tx), Some(handle), false)
            }
        }
    } else {
        maybe_auto_resume(&mut resume, false);
        let (client_stream, server_stream) = create_memory_pair();
        let server_config = Arc::new(config.clone());
        let server_config_path = config_path.clone();
        let handle = tokio::spawn(async move {
            run_server_handler(server_stream, server_config, server_config_path).await
        });
        tokio::task::yield_now().await;
        (RpcClient::new(client_stream, event_tx), Some(handle), false)
    };

    // In-process servers share our config, so runtime.status is redundant and
    // would block until build_server_state finishes (~1 s on large DBs).
    // Only query for standalone / remote servers whose config may differ.
    let is_inprocess = server_handle.is_some();
    let runtime_sandbox_mode = if is_inprocess {
        None
    } else {
        match rpc_client.call("runtime.status", None).await {
            Ok(status) => status
                .get("sandbox")
                .and_then(|sandbox| sandbox.get("mode"))
                .and_then(|mode| mode.as_str())
                .map(str::to_string),
            Err(error) => {
                tracing::warn!(%error, "failed to read the server sandbox status");
                None
            }
        }
    };

    // A remote server is authoritative about sandboxing. Defer review until
    // after runtime.status so a disabled remote sandbox never causes a local
    // trust prompt, while an enabled/unknown one still fails closed.
    if is_remote
        && !runtime_sandbox_mode
            .as_deref()
            .is_some_and(kkagent_config::SandboxConfig::mode_is_disabled)
    {
        ensure_workspace_trust(&mut config, &config_path, &workspace, !no_alt_screen)?;
    }

    let mut tui_config = config;
    if let Some(mode) = runtime_sandbox_mode {
        tui_config.sandbox.mode = mode;
    } else if is_remote {
        // A local config cannot describe a separately started server. Avoid a
        // falsely reassuring badge when talking to an older remote instance.
        tui_config.sandbox.mode = "unknown".into();
    }
    tui_config.default_permission_mode = Some(permission_mode.to_string());
    tui_config.default_plan_mode = plan_mode;

    let client = KkagentClient::new(rpc_client, event_rx);
    let mut app = TuiApp::new(tui_config, client);
    app.set_remote_connection(is_remote);
    app.set_allows_background_detach(allows_background_detach);
    app.set_config_path(config_path);
    app.set_use_alt_screen(!no_alt_screen);
    let result = app.run(resume).await;

    // Only abort an in-process server. Standalone servers outlive the TUI.
    if let Some(server_handle) = server_handle {
        server_handle.abort();
        let _ = server_handle.await;
    }

    result
}

fn maybe_auto_resume(resume: &mut Option<Option<String>>, server_alive: bool) {
    maybe_auto_resume_in(
        resume,
        server_alive,
        std::env::current_dir().ok().as_deref(),
    );
}

/// [`maybe_auto_resume`] with an explicit current directory, so tests don't
/// depend on the process cwd.
fn maybe_auto_resume_in(
    resume: &mut Option<Option<String>>,
    server_alive: bool,
    cwd: Option<&std::path::Path>,
) {
    if resume.is_some() {
        return;
    }
    // Prefer the marker saved for this workspace so detaching from a session in
    // another project never hides this project's default session.
    let marker = match cwd {
        Some(cwd) => kkagent_config::load_active_session_for_dir(cwd),
        None => kkagent_config::load_active_session(),
    };
    let Some(session_id) = marker else {
        // No active-session marker at all; fall back to the most recent
        // session in the current working directory so the user always gets
        // back to where they left off in this project.
        fallback_to_workspace_latest_in(resume, cwd);
        return;
    };
    if server_alive {
        if !session_auto_resumable(&session_id) {
            // Missing, or archived by a delete/discard: it must not become the
            // default session again, whatever the marker still says.
            tracing::warn!(%session_id, "Active-session marker references a missing or discarded session; clearing it");
            kkagent_config::clear_active_session_if(&session_id);
            fallback_to_workspace_latest_in(resume, cwd);
            return;
        }
        if session_resume_unavailable_in_cwd(&session_id, cwd) {
            // Starting fresh in another directory is expected, not an error:
            // skip the resume quietly and keep the marker so the original
            // directory can still auto-resume this session later.
            tracing::info!(%session_id, "Active session belongs to an unavailable working directory");
            fallback_to_workspace_latest_in(resume, cwd);
            return;
        }
        tracing::info!(%session_id, "Auto-resuming session from active-session");
        *resume = Some(Some(session_id));
        return;
    }
    if !session_auto_resumable(&session_id) {
        kkagent_config::clear_active_session_if(&session_id);
        tracing::warn!(%session_id, "Active-session marker references a missing or discarded session; starting fresh");
        fallback_to_workspace_latest_in(resume, cwd);
        return;
    }
    if session_resume_unavailable_in_cwd(&session_id, cwd) {
        tracing::info!(%session_id, "Active session belongs to an unavailable working directory; starting fresh");
        fallback_to_workspace_latest_in(resume, cwd);
        return;
    }
    // Only clear the marker after confirming it belongs to this workspace.
    // A global fallback may instead belong to a different workspace.
    kkagent_config::clear_active_session_if(&session_id);
    eprintln!(
        "Previous standalone server is gone; in-flight tasks were lost. Restoring conversation history for session {session_id}."
    );
    *resume = Some(Some(session_id));
}

/// Marker tests need separate homes even when the test harness runs in parallel.
#[cfg(test)]
fn run_in_isolated_test_process(test_name: &str) -> bool {
    const CHILD_VAR: &str = "KKAGENT_ISOLATED_MARKER_TEST";
    if std::env::var(CHILD_VAR).as_deref() == Ok(test_name) {
        return false;
    }
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test_name, "--nocapture"])
        .env(CHILD_VAR, test_name)
        .status()
        .expect("failed to run isolated marker test");
    assert!(status.success(), "isolated test {test_name} failed");
    true
}

/// When the `active-session` marker does not point to a usable session for the
/// current working directory, fall back to the most recent non-empty session
/// that was created in this directory. This keeps the "resume where I left off"
/// UX working even when the user opens TUIs in multiple projects.
fn fallback_to_workspace_latest_in(
    resume: &mut Option<Option<String>>,
    cwd: Option<&std::path::Path>,
) {
    let Some(cwd) = cwd else {
        return;
    };
    let Ok(db) = TranscriptDb::open_default() else {
        return;
    };
    match db.latest_session_for_dir(cwd) {
        Ok(Some(session_id)) => {
            tracing::info!(%session_id, dir = %cwd.display(), "Falling back to latest workspace session");
            *resume = Some(Some(session_id));
        }
        Ok(None) => {
            tracing::debug!(dir = %cwd.display(), "No previous sessions for this workspace");
        }
        Err(error) => {
            tracing::warn!(%error, "Failed to query latest workspace session");
        }
    }
}

/// Whether resuming `session_id` from the current directory would be rejected by
/// the server's working-directory check. Auto-resume must stay silent, so we
/// pre-check with the exact same rules `session.resume` applies and start a new
/// session instead of surfacing an error to the user. Returns false whenever the
/// check cannot be performed (including an unknown current directory), leaving
/// the normal resume path in charge.
fn session_resume_unavailable_in_cwd(session_id: &str, cwd: Option<&std::path::Path>) -> bool {
    match cwd {
        Some(cwd) => session_resume_unavailable_in(session_id, cwd),
        None => false,
    }
}

/// Same check as [`session_resume_unavailable_in_cwd`] with a known current
/// directory, so tests don't depend on the process cwd.
fn session_resume_unavailable_in(session_id: &str, cwd: &std::path::Path) -> bool {
    if !is_safe_session_id(session_id) {
        return false;
    }
    let stored_working_dir = TranscriptDb::open_default()
        .ok()
        .and_then(|db| db.get_session(session_id).ok().flatten())
        .map(|record| record.working_dir)
        .or_else(|| {
            SessionStore::open_default()
                .get(session_id)
                .ok()
                .map(|summary| summary.work_dir)
        });
    let Some(stored_working_dir) = stored_working_dir else {
        return false;
    };
    resolve_resume_working_dir(&stored_working_dir, Some(cwd)).is_err()
}

/// Whether the session an `active-session` marker points at may be
/// auto-resumed: it must still have a retrievable record (DB or disk store) and
/// must not be archived.
///
/// Archived is what a delete/discard leaves behind in the transcript DB (the
/// row is soft-deleted, not purged). Auto-resuming such a session used to
/// revive a discarded blank session whose index entry was already tombstoned,
/// producing a session that kept working but never showed up in `/session`.
fn session_auto_resumable(session_id: &str) -> bool {
    if !is_safe_session_id(session_id) {
        return false;
    }
    if let Ok(Some(record)) = TranscriptDb::open_default().and_then(|db| db.get_session(session_id))
    {
        return !record.is_archived;
    }
    SessionStore::open_default()
        .get(session_id)
        .map(|summary| !summary.archived)
        .unwrap_or(false)
}

fn resolve_listen_path(listen: Option<String>) -> PathBuf {
    listen
        .map(PathBuf::from)
        .unwrap_or_else(kkagent_config::default_server_socket_path)
}

async fn connect_or_spawn_standalone(
    config_path: &Path,
) -> anyhow::Result<kkagent_rpc::transport::uds::LocalStream> {
    let socket_path = kkagent_config::default_server_socket_path();
    match kkagent_rpc::transport::uds::try_connect_uds(&socket_path).await {
        Ok(stream) => Ok(stream),
        Err(_) => {
            spawn_standalone_server(&socket_path, config_path)?;
            wait_for_socket(&socket_path, Duration::from_secs(5)).await
        }
    }
}

fn spawn_standalone_server(socket_path: &Path, config_path: &Path) -> anyhow::Result<()> {
    if socket_path.exists() {
        let _ = kkagent_rpc::transport::uds::remove_endpoint(socket_path);
    }
    let exe = std::env::current_exe().context("failed to resolve kkagent executable")?;
    let mut cmd = std::process::Command::new(&exe);
    cmd.arg("--config")
        .arg(config_path)
        .arg("server")
        .arg("--listen")
        .arg(socket_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Detach from the TUI process group so terminal signals don't kill the server.
        cmd.process_group(0);
    }

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        cmd.creation_flags(CREATE_NEW_PROCESS_GROUP | DETACHED_PROCESS);
    }

    cmd.spawn()
        .with_context(|| format!("Failed to spawn standalone server ({})", exe.display()))?;
    Ok(())
}

async fn wait_for_socket(
    path: &Path,
    timeout: Duration,
) -> anyhow::Result<kkagent_rpc::transport::uds::LocalStream> {
    let deadline = Instant::now() + timeout;
    let mut delay = Duration::from_millis(5);
    loop {
        match kkagent_rpc::transport::uds::try_connect_uds(path).await {
            Ok(stream) => return Ok(stream),
            Err(error) if Instant::now() < deadline => {
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(Duration::from_millis(50));
                let _ = error;
            }
            Err(error) => {
                anyhow::bail!("Server did not start within {timeout:?}: {error}");
            }
        }
    }
}

/// How far along a background MCP HTTP daemon is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, Default)]
#[serde(rename_all = "lowercase")]
enum McpDaemonPhase {
    /// Child spawned; healthz not confirmed yet. A live PID in this phase
    /// must not be treated as stale merely because healthz is down.
    Starting,
    /// healthz answered successfully.
    #[default]
    Running,
}

/// State file for the background MCP HTTP server (`kkagent mcp serve
/// --daemon`): pid + listen address + how it was started.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct McpDaemonState {
    pid: u32,
    addr: String,
    tunnel_id: Option<String>,
    #[serde(default)]
    phase: McpDaemonPhase,
    /// Unix epoch seconds when the slot was claimed (startup grace clock).
    #[serde(default)]
    claimed_at_unix: u64,
    /// Process identity (start time). Required — records without this field
    /// fail to deserialize and are deleted as stale (never signalled).
    start_token: String,
}

/// Bound during which a live `starting` daemon is preserved even if healthz
/// is not ready yet (covers slow tunnel-client / bind races).
const MCP_DAEMON_STARTUP_GRACE_SECS: u64 = 20;

fn mcp_daemon_state_path() -> PathBuf {
    kkagent_config::default_config_dir().join("mcp-http-daemon.json")
}

/// Load a valid daemon state. Missing/empty `start_token` or corrupt JSON
/// yields `None` (caller deletes the file without signalling).
fn read_mcp_daemon_state_at(path: &Path) -> Option<McpDaemonState> {
    let content = std::fs::read_to_string(path).ok()?;
    let state: McpDaemonState = serde_json::from_str(&content).ok()?;
    if state.start_token.trim().is_empty() {
        return None;
    }
    Some(state)
}

fn unix_now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

async fn mcp_daemon_healthz_ok(addr: &str) -> bool {
    tokio::time::timeout(
        Duration::from_secs(3),
        reqwest::get(format!("http://{addr}/healthz")),
    )
    .await
    .ok()
    .and_then(|result| result.ok())
    .is_some_and(|response| response.status().is_success())
}

/// True when the recorded pid still refers to the same process we registered.
fn mcp_daemon_identity_matches(state: &McpDaemonState) -> bool {
    mcp_daemon_process_start_token(state.pid).as_ref() == Some(&state.start_token)
}

/// Capture a stable-enough identity for `pid` (process start time).
fn mcp_daemon_process_start_token(pid: u32) -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            // comm may contain spaces/parens; starttime is field 22 after the
            // closing paren of the command name.
            if let Some(rest) = stat.rsplit(')').next() {
                let fields: Vec<&str> = rest.split_whitespace().collect();
                // After ')': state is index 0 → starttime is index 19.
                if let Some(starttime) = fields.get(19) {
                    return Some(format!("linux:{starttime}"));
                }
            }
        }
    }
    #[cfg(unix)]
    {
        let output = std::process::Command::new("ps")
            .args(["-p", &pid.to_string(), "-o", "lstart="])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if text.is_empty() {
            None
        } else {
            Some(format!("lstart:{text}"))
        }
    }
    #[cfg(windows)]
    {
        let output = std::process::Command::new("powershell")
            .args([
                "-NoProfile",
                "-Command",
                &format!(
                    "(Get-Process -Id {pid} -ErrorAction Stop).StartTime.ToUniversalTime().ToString('o')"
                ),
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if text.is_empty() {
            None
        } else {
            Some(format!("win:{text}"))
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = pid;
        None
    }
}

/// Fully ready: known identity AND healthz.
async fn mcp_daemon_is_healthy(state: &McpDaemonState) -> bool {
    mcp_daemon_identity_matches(state) && mcp_daemon_healthz_ok(&state.addr).await
}

/// Decide whether a recorded state should be kept when the PID is still ours.
/// A live PID that is still within the startup grace window is kept even when
/// healthz is down — otherwise `status` / a concurrent `serve --daemon` would
/// orphan the child.
fn mcp_daemon_state_should_keep(
    state: &McpDaemonState,
    identity_ok: bool,
    healthz_ok: bool,
    now_unix: u64,
) -> bool {
    if !identity_ok {
        return false;
    }
    if healthz_ok {
        return true;
    }
    match state.phase {
        McpDaemonPhase::Starting => {
            let age = now_unix.saturating_sub(state.claimed_at_unix);
            age <= MCP_DAEMON_STARTUP_GRACE_SECS
        }
        // Identity-verified Running daemon: keep through healthz blips. Stop
        // still signals the matching process; recycled PIDs fail identity.
        McpDaemonPhase::Running => true,
    }
}

async fn clear_mcp_daemon_state_if_stale() -> Option<McpDaemonState> {
    clear_mcp_daemon_state_if_stale_at(&mcp_daemon_state_path()).await
}

async fn clear_mcp_daemon_state_if_stale_at(path: &Path) -> Option<McpDaemonState> {
    if !path.exists() {
        return None;
    }
    let Some(state) = read_mcp_daemon_state_at(path) else {
        // Corrupt or pre-identity legacy JSON: drop the file, never signal.
        let _ = std::fs::remove_file(path);
        return None;
    };
    let identity_ok = mcp_daemon_pid_alive(state.pid) && mcp_daemon_identity_matches(&state);
    let healthz = if identity_ok {
        mcp_daemon_healthz_ok(&state.addr).await
    } else {
        false
    };
    if mcp_daemon_state_should_keep(&state, identity_ok, healthz, unix_now_secs()) {
        return Some(state);
    }
    let _ = std::fs::remove_file(path);
    None
}

/// Try to atomically create the daemon state file (O_EXCL), claiming the
/// daemon slot. Mode 0600 is applied at inode creation on Unix.
fn claim_mcp_daemon_state(state: &McpDaemonState) -> Result<()> {
    claim_mcp_daemon_state_at(&mcp_daemon_state_path(), state)
}

fn claim_mcp_daemon_state_at(path: &Path, state: &McpDaemonState) -> Result<()> {
    use std::io::Write;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut file = {
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(path)?
        }
        #[cfg(not(unix))]
        {
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(path)?
        }
    };
    file.write_all(&serde_json::to_vec(state)?)?;
    file.flush()?;
    Ok(())
}

fn write_mcp_daemon_state_at(path: &Path, state: &McpDaemonState) -> Result<()> {
    use std::io::Write;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut file = {
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(path)?
        }
        #[cfg(not(unix))]
        {
            std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(path)?
        }
    };
    file.write_all(&serde_json::to_vec(state)?)?;
    file.flush()?;
    Ok(())
}

/// After a failed/timed-out daemon launch: terminate the child only when
/// identity still matches, then remove the state file.
async fn cleanup_failed_mcp_daemon_launch(state: &McpDaemonState, state_path: &Path) {
    if mcp_daemon_identity_matches(state) {
        kill_mcp_daemon_process(state.pid);
        let deadline = Instant::now() + Duration::from_secs(2);
        while mcp_daemon_identity_matches(state) && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        if mcp_daemon_identity_matches(state) {
            force_kill_mcp_daemon_process(state.pid);
        }
    }
    let _ = std::fs::remove_file(state_path);
}

/// `kkagent mcp serve --daemon` — spawn ourselves detached with the exact
/// same serve arguments (minus --daemon), then wait for the health endpoint.
///
/// Concurrency: concurrent starters race an atomic O_EXCL create of the
/// state file; a stale state file from a dead daemon is removed first, so a
/// crashed previous run never blocks a fresh launch. The command returns
/// only after the daemon's health endpoint answers, so a successful exit
/// means a usable endpoint.
async fn run_mcp_daemon(
    config_path: PathBuf,
    addr: &str,
    http_token: Option<String>,
    tunnel: Option<&mcp_serve::TunnelOptions>,
    progress_wait_ms: Option<u64>,
) -> Result<()> {
    // A stale registration (daemon crashed, machine rebooted) must not block
    // relaunching; a live one keeps its file and the spawn below fails fast.
    let existing = clear_mcp_daemon_state_if_stale().await;
    if existing.is_some() {
        anyhow::bail!(
            "a background MCP HTTP server is already registered in {}; \
             check it with `kkagent mcp status` or stop it with `kkagent mcp stop`",
            mcp_daemon_state_path().display()
        );
    }
    let exe = std::env::current_exe().context("failed to resolve kkagent executable")?;
    let mut cmd = std::process::Command::new(&exe);
    cmd.arg("--config")
        .arg(&config_path)
        .arg("mcp")
        .arg("serve")
        .arg("--http")
        .arg(addr);
    // The token travels through the environment, never argv: `ps`/proc
    // listings expose full command lines to every local user, env of other
    // users' processes is not readable.
    if let Some(token) = &http_token {
        cmd.env("KKAGENT_MCP_HTTP_TOKEN", token);
    }
    if let Some(tunnel) = tunnel {
        cmd.arg("--tunnel").arg(&tunnel.tunnel_id);
        if let Some(client_bin) = &tunnel.client_bin {
            cmd.arg("--tunnel-client").arg(client_bin);
        }
    }
    if let Some(ms) = progress_wait_ms {
        cmd.arg("--progress-wait-ms").arg(ms.to_string());
    }
    // Diagnostics go to a log file instead of the (detached) terminal.
    let log_path = kkagent_config::default_config_dir().join("mcp-http-daemon.log");
    let log = std::fs::File::create(&log_path)
        .with_context(|| format!("creating daemon log {}", log_path.display()))?;
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(log));
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Detach from the terminal process group so closing the terminal or
        // Ctrl-C in the shell cannot reach the daemon.
        cmd.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        cmd.creation_flags(CREATE_NEW_PROCESS_GROUP | DETACHED_PROCESS);
    }
    let mut child = cmd
        .spawn()
        .with_context(|| format!("failed to spawn daemon ({})", exe.display()))?;
    let pid = child.id();
    // Capture identity before claiming so stop/status never kill a recycled PID.
    let start_token = {
        let mut token = None;
        for _ in 0..50 {
            token = mcp_daemon_process_start_token(pid);
            if token.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        token
    };
    let Some(start_token) = start_token else {
        // We still hold the Child handle — kill this exact process safely
        // without relying on PID identity.
        let _ = child.kill();
        let _ = child.wait();
        anyhow::bail!(
            "cannot fingerprint daemon pid {pid}; refused to register and terminated the child"
        );
    };
    // Drop the Child handle without killing: the daemon stays alive under
    // state + start_token. (forget would only delay releasing the process
    // handle / pidfd until this launcher exits.)
    drop(child);
    let state_path = mcp_daemon_state_path();
    let state = McpDaemonState {
        pid,
        addr: addr.to_string(),
        tunnel_id: tunnel.map(|t| t.tunnel_id.clone()),
        phase: McpDaemonPhase::Starting,
        claimed_at_unix: unix_now_secs(),
        start_token,
    };
    if let Err(error) = claim_mcp_daemon_state(&state) {
        // Registration lost the race (or the file system refused): do not
        // leave an unmanaged daemon behind.
        cleanup_failed_mcp_daemon_launch(&state, &state_path).await;
        anyhow::bail!(
            "cannot register daemon state {}: {error}",
            state_path.display()
        );
    }
    println!(
        "kkagent mcp daemon starting (pid {}, http://{addr}/mcp, log {})",
        state.pid,
        log_path.display()
    );
    // Wait until the health endpoint answers so a successful exit of this
    // command means a usable endpoint. A daemon that dies during startup is
    // reported immediately instead of silently succeeding.
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if mcp_daemon_is_healthy(&state).await {
            let mut ready = state.clone();
            ready.phase = McpDaemonPhase::Running;
            let _ = write_mcp_daemon_state_at(&state_path, &ready);
            return Ok(());
        }
        if !mcp_daemon_identity_matches(&state) {
            let _ = std::fs::remove_file(&state_path);
            anyhow::bail!(
                "daemon pid {} exited during startup; see {}",
                state.pid,
                log_path.display()
            );
        }
        if Instant::now() >= deadline {
            cleanup_failed_mcp_daemon_launch(&state, &state_path).await;
            anyhow::bail!(
                "daemon pid {} did not become healthy within 15s; see {}",
                state.pid,
                log_path.display()
            );
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// True when the recorded pid names a live process. On Windows `tasklist`
/// exits 0 even when nothing matches, so the CSV output must contain the
/// pid; a failing probe assumes alive (the health check is the arbiter).
fn mcp_daemon_pid_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        std::process::Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }
    #[cfg(windows)]
    {
        std::process::Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"])
            .output()
            .map(|out| String::from_utf8_lossy(&out.stdout).contains(&pid.to_string()))
            .unwrap_or(true)
    }
}

/// Send a termination signal to the daemon process. Returns `true` when the
/// signal (probably) reached a process.
fn kill_mcp_daemon_process(pid: u32) -> bool {
    #[cfg(unix)]
    {
        // SIGTERM: the server's shutdown handler stops the tunnel child.
        std::process::Command::new("kill")
            .args(["15", &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }
    #[cfg(windows)]
    {
        // `kill.exe` does not exist on Windows; taskkill is the native way.
        std::process::Command::new("taskkill")
            .args(["/PID", &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }
}

/// Force-kill the daemon (SIGKILL on unix; `taskkill /F` on Windows).
fn force_kill_mcp_daemon_process(pid: u32) -> bool {
    #[cfg(unix)]
    {
        std::process::Command::new("kill")
            .args(["-9", &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }
    #[cfg(windows)]
    {
        std::process::Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/F"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }
}

async fn run_mcp_stop() -> Result<()> {
    let Some(state) = clear_mcp_daemon_state_if_stale().await else {
        anyhow::bail!("no background MCP HTTP server is running");
    };
    let _ = std::fs::remove_file(mcp_daemon_state_path());
    if !mcp_daemon_identity_matches(&state) {
        println!(
            "kkagent mcp daemon registration cleared (pid {} no longer matches recorded identity)",
            state.pid
        );
        return Ok(());
    }
    // SIGTERM first: the server's shutdown handler stops the tunnel child.
    kill_mcp_daemon_process(state.pid);
    let deadline = Instant::now() + Duration::from_secs(10);
    while mcp_daemon_identity_matches(&state) && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    if mcp_daemon_identity_matches(&state) {
        force_kill_mcp_daemon_process(state.pid);
        anyhow::bail!(
            "daemon pid {} did not exit within 10s; force-killed",
            state.pid
        );
    }
    println!(
        "kkagent mcp daemon stopped (pid {}, http://{}/mcp)",
        state.pid, state.addr
    );
    Ok(())
}

async fn run_mcp_status(json: bool) -> Result<()> {
    let state = clear_mcp_daemon_state_if_stale().await;
    let (phase, healthy) = match &state {
        Some(state) => {
            let healthy = mcp_daemon_healthz_ok(&state.addr).await;
            let phase = if healthy { "running" } else { "starting" };
            (Some(phase), healthy)
        }
        None => (None, false),
    };
    let payload = match &state {
        Some(state) => serde_json::json!({
            "running": healthy,
            "phase": phase,
            "pid": state.pid,
            "addr": state.addr,
            "url": format!("http://{}/mcp", state.addr),
            "tunnel_id": state.tunnel_id,
        }),
        None => serde_json::json!({ "running": false, "phase": "stopped" }),
    };
    if json {
        println!("{}", serde_json::to_string_pretty(&payload)?);
        return Ok(());
    }
    match state {
        Some(state) if healthy => {
            println!(
                "kkagent mcp daemon running: pid {}, http://{}/mcp{}",
                state.pid,
                state.addr,
                state
                    .tunnel_id
                    .as_deref()
                    .map(|t| format!(" (tunnel {t})"))
                    .unwrap_or_default()
            );
        }
        Some(state) => {
            println!(
                "kkagent mcp daemon starting: pid {}, http://{}/mcp (waiting for healthz){}",
                state.pid,
                state.addr,
                state
                    .tunnel_id
                    .as_deref()
                    .map(|t| format!(" (tunnel {t})"))
                    .unwrap_or_default()
            );
        }
        None => println!("kkagent mcp daemon is not running"),
    }
    Ok(())
}

async fn run_bridge_stdio(listen: Option<String>) -> Result<()> {
    remote::run_bridge(listen).await
}

async fn run_ssh(
    config: AppConfig,
    config_path: PathBuf,
    permission_mode: PermissionMode,
    host: String,
    path: Option<String>,
    port: Option<u16>,
    no_alt_screen: bool,
) -> Result<()> {
    // Resolve server-name aliases: `kk ssh build` looks up [servers.build]
    // in the config and connects to its declared host.
    let (host, port) = match config.servers.get(&host) {
        Some(entry) if entry.transport == "ssh" => (entry.host.clone(), port),
        Some(entry) => {
            anyhow::bail!(
                "server '{host}' uses unsupported transport '{}' (only 'ssh' is supported)",
                entry.transport
            );
        }
        None => (host, port),
    };

    // 1. Establish/reuse authenticated SSH connection via ControlMaster.
    let ctrl = remote::SshControlMaster::establish(&host, port).await?;

    // 2. Ensure remote kkagent server is running (also resolves remote $HOME
    //    so `~` workspace paths expand to an absolute path).
    let remote_home = remote::ensure_remote_server(ctrl.socket_path(), &host).await?;

    // 3. Connect to the local server (or spawn one).
    let socket_path = kkagent_config::default_server_socket_path();
    let local_stream = match connect_or_spawn_standalone(&config_path).await {
        Ok(stream) => stream,
        Err(e) => {
            anyhow::bail!(
                "Cannot start local kkagent server (required for remote workspace routing): {e}"
            );
        }
    };

    let (event_tx, _event_rx) = mpsc::channel::<Frame>(256);
    let setup_client = RpcClient::new(local_stream, event_tx);

    // 4. Register the remote server and workspace in the local server.
    // Expand `~` against the remote home so the workspace key is stable and
    // the remote server receives a path it can use directly.
    let remote_path = remote::expand_remote_tilde(path.as_deref().unwrap_or("~"), &remote_home);
    // Disambiguate server_id when the same host is reached on different
    // ports or via different ssh_config aliases; plain hosts keep the
    // readable id "host".
    let server_id = match port {
        Some(p) => format!("{host}:{p}"),
        None => host.clone(),
    };
    let mut workspace_key = format!("{server_id}:{remote_path}");

    let register_result = setup_client
        .call(
            "remote.register",
            Some(serde_json::json!({
                "server_id": server_id,
                "host": host,
                "port": port,
                "ssh_socket": ctrl.socket_path().to_string_lossy(),
                "workspace": remote_path,
            })),
        )
        .await;

    let remote_config = match register_result {
        Ok(ref v) => {
            // The server owns the workspace-key format; adopt the key it
            // returns so the two sides cannot drift apart again (a key the
            // server did not register makes every lookup miss).
            if let Some(key) = v.get("workspace_key").and_then(|v| v.as_str()) {
                if !key.trim().is_empty() {
                    workspace_key = key.to_string();
                }
            }
            eprintln!("Remote workspace {workspace_key} registered");
            v.get("remote_config").cloned()
        }
        Err(e) => {
            // Do not open a TUI over a registration that failed: every call
            // would answer "remote server is not connected" and the user would
            // have no idea why. Fail with the server's own reason instead.
            anyhow::bail!("remote.register failed for {workspace_key}: {e}");
        }
    };

    // 5. Open TUI connected to the local server, targeting the remote workspace.
    drop(setup_client);

    // Reconnect for the actual TUI session.
    let tui_stream = kkagent_rpc::transport::uds::connect_uds(&socket_path).await?;
    let (tui_event_tx, tui_event_rx) = mpsc::channel::<Frame>(256);
    let rpc_client = RpcClient::new(tui_stream, tui_event_tx);

    let mut tui_config = config;
    tui_config.default_permission_mode = Some(permission_mode.to_string());

    // Overlay the remote server's model/provider config so the TUI shows
    // models available on the remote host, not the local machine.
    if let Some(rc) = remote_config.as_ref().and_then(|v| v.as_object()) {
        if let Some(models) = rc.get("models") {
            if let Ok(m) = serde_json::from_value(models.clone()) {
                tui_config.models = m;
            }
        }
        if let Some(providers) = rc.get("providers") {
            if let Ok(p) = serde_json::from_value(providers.clone()) {
                tui_config.providers = p;
            }
        }
        if let Some(default_model) = rc.get("default_model") {
            if let Ok(dm) = serde_json::from_value(default_model.clone()) {
                tui_config.default_model = dm;
            }
        }
    }

    let client = KkagentClient::new(rpc_client, tui_event_rx);
    let mut app = kkagent_tui::TuiApp::new(tui_config, client);
    app.set_remote_connection(true);
    app.set_allows_background_detach(true);
    app.set_config_path(config_path);
    app.set_use_alt_screen(!no_alt_screen);

    // Start with a remote workspace session.
    // The session will be created targeting the remote workspace.
    app.set_remote_workspace(Some(workspace_key));
    app.run(None).await
}

async fn run_server_stop(listen: Option<String>) -> Result<()> {
    let socket_path = resolve_listen_path(listen);
    let stream = match kkagent_rpc::transport::uds::try_connect_uds(&socket_path).await {
        Ok(stream) => stream,
        Err(_) => anyhow::bail!("kkagent server is not running"),
    };
    let (event_tx, _event_rx) = mpsc::channel::<Frame>(1);
    let client = RpcClient::new(stream, event_tx);
    match client.call("runtime.shutdown", None).await {
        Ok(_) => {
            kkagent_config::clear_active_session();
            // Wait briefly for the endpoint to disappear.
            let deadline = Instant::now() + Duration::from_secs(3);
            while socket_path.exists() && Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            println!("kkagent server stopped");
            Ok(())
        }
        Err(error) => Err(anyhow::anyhow!("{error}")),
    }
}

/// `kk export-session <id>` — single-session debug bundle for bug analysis.
///
/// Runs fully offline against the local data dir (no server, no LLM). The
/// bundle contains only artifacts belonging to the requested session:
/// transcript, filtered audit trail, filtered diagnostic log, tool results,
/// and the on-disk session directory. Partial sources are tolerated and
/// reported in the manifest rather than failing the export.
fn run_export_session(session_id: &str, output: Option<&Path>, json: bool) -> Result<()> {
    use kkagent_core::session::store::SessionStore;

    if session_id.trim().is_empty() {
        anyhow::bail!("session id must not be empty");
    }

    let store = SessionStore::open_default();
    let summary = match store.get(session_id) {
        Ok(s) => s,
        Err(_) => {
            // The session index may be pruned even though the transcript and
            // the on-disk session directory survived; locate the directory by
            // scanning the buckets so export still works.
            let sessions_dir = &store.sessions_dir;
            let mut found: Option<PathBuf> = None;
            // Layouts: flat `sessions/<id>` or bucketed `sessions/<bucket>/<id>`.
            let direct = sessions_dir.join(session_id);
            if direct.is_dir() {
                found = Some(direct);
            } else if let Ok(buckets) = std::fs::read_dir(sessions_dir) {
                for bucket in buckets.flatten() {
                    let candidate = bucket.path().join(session_id);
                    if candidate.is_dir() {
                        found = Some(candidate);
                        break;
                    }
                }
            }
            let Some(session_dir) = found else {
                anyhow::bail!(
                    "session not found: {session_id} (nothing in session store under {})",
                    sessions_dir.display()
                );
            };
            kkagent_core::session::store::SessionSummary {
                id: session_id.to_string(),
                session_dir: session_dir.to_string_lossy().into_owned(),
                work_dir: std::env::current_dir()
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_default(),
                title: None,
                is_custom_title: false,
                archived: false,
                last_prompt: None,
                first_prompt: None,
                created_at: 0,
                updated_at: 0,
                forked_from: None,
            }
        }
    };

    let output_dir = match output {
        Some(p) => p.to_path_buf(),
        None => kkagent_config::default_config_dir()
            .join("exports")
            .join(format!(
                "kkagent-debug-{}-{}",
                kkagent_protocol::short_prefix(&summary.id, 8),
                chrono::Utc::now().format("%Y%m%d-%H%M%S")
            )),
    };
    if output_dir.exists() {
        anyhow::bail!("output directory already exists: {}", output_dir.display());
    }

    let result = kkagent_core::export_session_debug_bundle(&summary, &output_dir)?;

    if json {
        println!(
            "{}",
            serde_json::json!({
                "output_dir": result.output_dir.display().to_string(),
                "entries": result.entries,
                "manifest": result.manifest,
            })
        );
    } else {
        println!(
            "Exported session {} to {}",
            summary.id,
            result.output_dir.display()
        );
        println!("  messages:      {:?}", result.manifest.message_count);
        println!("  audit events:  {:?}", result.manifest.audit_event_count);
        println!("  log lines:     {:?}", result.manifest.log_line_count);
        println!("  files:         {}", result.manifest.files.len());
        if !result.manifest.missing.is_empty() {
            println!("  missing sources:");
            for m in &result.manifest.missing {
                println!("    - {m}");
            }
        }
    }
    Ok(())
}

async fn run_server_status(listen: Option<String>, json: bool) -> Result<()> {
    let socket_path = resolve_listen_path(listen);
    let stream = match kkagent_rpc::transport::uds::try_connect_uds(&socket_path).await {
        Ok(stream) => stream,
        Err(_) => {
            if json {
                println!(
                    "{}",
                    serde_json::json!({
                        "alive": false,
                        "socket": socket_path.display().to_string(),
                        "active_turns": 0,
                        "client_count": 0,
                        "uptime_secs": 0,
                        "pid": serde_json::Value::Null,
                    })
                );
            } else {
                println!("kkagent server is not running");
            }
            std::process::exit(1);
        }
    };
    let (event_tx, _event_rx) = mpsc::channel::<Frame>(1);
    let client = RpcClient::new(stream, event_tx);
    let status = client
        .call("runtime.status", None)
        .await
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    let active_turns = status
        .get("active_turns")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let client_count = status
        .get("client_count")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let uptime_secs = status
        .get("uptime_secs")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let pid = status.get("pid").and_then(|v| v.as_u64());

    if json {
        println!(
            "{}",
            serde_json::json!({
                "alive": true,
                "socket": socket_path.display().to_string(),
                "active_turns": active_turns,
                "client_count": client_count,
                "uptime_secs": uptime_secs,
                "pid": pid,
            })
        );
    } else {
        let pid_text = pid
            .map(|value| value.to_string())
            .unwrap_or_else(|| "?".into());
        println!(
            "kkagent server is running (pid {pid_text}, uptime {})",
            format_uptime(uptime_secs)
        );
        println!("  active turns: {active_turns}");
        println!("  connected clients: {client_count}");
    }
    Ok(())
}

fn format_uptime(secs: u64) -> String {
    let hours = secs / 3600;
    let minutes = (secs % 3600) / 60;
    let seconds = secs % 60;
    if hours > 0 {
        format!("{hours}h{minutes}m")
    } else if minutes > 0 {
        format!("{minutes}m{seconds}s")
    } else {
        format!("{seconds}s")
    }
}

/// What keeps a standalone server alive besides a quiet timer.
#[derive(Debug, Clone, Copy, Default)]
struct IdleSnapshot {
    active_turns: bool,
    /// An approval or a question is waiting for its answer.
    pending_approvals: bool,
    /// A background Bash task or subagent is running.
    background_tasks: bool,
    /// A local (UDS/TUI) client is connected.
    clients: bool,
    /// An HTTP WebSocket event stream is open.
    http_streams: bool,
}

/// Whether the server must stay up right now, per `[server] idle_hold_*`.
/// Connected clients and open event streams always hold it.
fn idle_held(server: &kkagent_config::ServerConfig, snapshot: &IdleSnapshot) -> bool {
    snapshot.clients
        || snapshot.http_streams
        || (server.idle_hold_for_turns && snapshot.active_turns)
        || (server.idle_hold_for_approvals && snapshot.pending_approvals)
        || (server.idle_hold_for_background_tasks && snapshot.background_tasks)
}

/// Idle-watchdog decision helper (unit-tested).
fn should_idle_shutdown(
    idle_timeout: Duration,
    last_activity_elapsed: Duration,
    has_active_turns: bool,
    has_clients: bool,
) -> bool {
    if idle_timeout.is_zero() {
        return false;
    }
    if has_active_turns || has_clients {
        return false;
    }
    last_activity_elapsed > idle_timeout
}

async fn run_print_mode(
    config: AppConfig,
    config_path: PathBuf,
    connect: Option<String>,
    print_opts: headless::PrintModeOptions,
) -> Result<()> {
    let (event_tx, event_rx) = mpsc::channel::<Frame>(256);
    let (rpc_client, server_handle) = if let Some(endpoint) = connect {
        let stream =
            kkagent_rpc::transport::uds::connect_uds(std::path::Path::new(&endpoint)).await?;
        (RpcClient::new(stream, event_tx), None)
    } else {
        let (client_stream, server_stream) = create_memory_pair();
        let config_arc = Arc::new(config.clone());
        let handle = tokio::spawn(async move {
            run_server_handler(server_stream, config_arc, config_path).await
        });
        (RpcClient::new(client_stream, event_tx), Some(handle))
    };

    let mut client = KkagentClient::new(rpc_client, event_rx);
    let result = run_print_client(&mut client, print_opts).await;
    if let Some(server_handle) = server_handle {
        server_handle.abort();
        let _ = server_handle.await;
    }
    result
}

async fn run_print_client(
    client: &mut KkagentClient,
    opts: headless::PrintModeOptions,
) -> Result<()> {
    // `/goal ...` keeps its dedicated headless driver (goal RPC + exit codes).
    if opts.prompt.trim().starts_with("/goal") {
        let permission_mode = opts.permission_mode.unwrap_or(PermissionMode::Manual);
        let cwd = std::env::current_dir()?.to_string_lossy().to_string();
        let session_id = client
            .create_session(Some(&cwd), Some(permission_mode))
            .await?;
        let goal_args = opts
            .prompt
            .trim()
            .strip_prefix("/goal")
            .unwrap_or("")
            .trim();
        let exit = run_print_goal(client, &session_id, goal_args).await?;
        std::process::exit(exit);
    }

    let headless_opts = opts.resolve();
    let exit = headless::run(client, headless_opts).await;
    if exit != 0 {
        std::process::exit(exit);
    }
    Ok(())
}

async fn session_goal_rpc(
    requester: &kkagent_client::KkagentRequester,
    session_id: &str,
    action: &str,
    objective: Option<&str>,
) -> Result<serde_json::Value> {
    let mut params = serde_json::json!({
        "session_id": session_id,
        "action": action,
        "headless_mode": true,
    });
    if let Some(obj) = objective {
        params
            .as_object_mut()
            .unwrap()
            .insert("objective".into(), serde_json::json!(obj));
    }
    requester
        .rpc_call("session.goal", Some(params))
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))
}

/// Headless `/goal` driver: create/manage goal and wait until it leaves `active`.
async fn run_print_goal(client: &mut KkagentClient, session_id: &str, args: &str) -> Result<i32> {
    use kkagent_protocol::goal::exit_codes;

    let mut parts = args.splitn(2, char::is_whitespace);
    let sub = parts.next().unwrap_or("").trim();
    let rest = parts.next().unwrap_or("").trim();
    let requester = client.requester();

    match sub {
        "" | "status" => {
            let body = session_goal_rpc(&requester, session_id, "status", None).await?;
            println!("{}", serde_json::to_string_pretty(&body)?);
            return Ok(exit_codes::SUCCESS_COMPLETE);
        }
        "pause" => {
            let body = session_goal_rpc(&requester, session_id, "pause", None).await?;
            println!("{}", serde_json::to_string_pretty(&body)?);
            return Ok(exit_codes::PAUSED);
        }
        "resume" => {
            let _ = session_goal_rpc(&requester, session_id, "resume", None).await?;
        }
        "cancel" => {
            let body = session_goal_rpc(&requester, session_id, "cancel", None).await?;
            println!("{}", serde_json::to_string_pretty(&body)?);
            return Ok(exit_codes::CANCELLED);
        }
        "budget" => {
            let mut budget_parts = rest.split_whitespace();
            let unit = budget_parts.next().unwrap_or("");
            let raw_value = budget_parts.next().unwrap_or("");
            if unit.is_empty() || raw_value.is_empty() || budget_parts.next().is_some() {
                anyhow::bail!(
                    "Usage: /goal budget <turns|tokens|milliseconds|seconds|minutes|hours> <positive-integer|off>"
                );
            }
            let value = if raw_value.eq_ignore_ascii_case("off")
                || raw_value.eq_ignore_ascii_case("none")
            {
                serde_json::Value::Null
            } else {
                serde_json::json!(raw_value
                    .parse::<u64>()
                    .with_context(|| { "goal budget value must be a positive integer or off" })?)
            };
            let body = requester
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
                .map_err(|error| anyhow::anyhow!("{error}"))?;
            println!("{}", serde_json::to_string_pretty(&body)?);
            return Ok(exit_codes::SUCCESS_COMPLETE);
        }
        "criterion" => {
            let body = if rest.is_empty() {
                session_goal_rpc(&requester, session_id, "criterion", None).await?
            } else {
                requester
                    .rpc_call(
                        "session.goal",
                        Some(serde_json::json!({
                            "session_id": session_id,
                            "action": "criterion",
                            "text": rest,
                        })),
                    )
                    .await
                    .map_err(|error| anyhow::anyhow!("{error}"))?
            };
            println!("{}", serde_json::to_string_pretty(&body)?);
            return Ok(exit_codes::SUCCESS_COMPLETE);
        }
        "discuss" => {
            if rest.is_empty() {
                anyhow::bail!("Usage: /goal discuss <message>");
            }
            let body = requester
                .rpc_call(
                    "session.goal",
                    Some(serde_json::json!({
                        "session_id": session_id,
                        "action": "discuss",
                        "text": rest,
                    })),
                )
                .await
                .map_err(|error| anyhow::anyhow!("{error}"))?;
            println!("{}", serde_json::to_string_pretty(&body)?);
            return Ok(exit_codes::SUCCESS_COMPLETE);
        }
        "replace" => {
            if rest.is_empty() {
                anyhow::bail!("Usage: /goal replace <objective>");
            }
            let _ = session_goal_rpc(&requester, session_id, "replace", Some(rest)).await?;
        }
        _ => {
            let objective = if rest.is_empty() { sub } else { args };
            let _ = session_goal_rpc(&requester, session_id, "create", Some(objective)).await?;
        }
    }

    let mut last_summary = serde_json::json!({"goal": null});
    while let Some(frame) = client.event_rx.recv().await {
        if let Frame::Event { data, .. } = frame {
            if let Ok(evt) = serde_json::from_value::<AgentEvent>(data) {
                match evt {
                    AgentEvent::MessageDelta { text, .. } => {
                        print!("{}", text);
                    }
                    AgentEvent::GoalUpdated {
                        goal,
                        budget,
                        change,
                        ..
                    } => {
                        last_summary = serde_json::json!({
                            "goal": goal,
                            "budget": budget,
                            "change": change,
                        });
                        let status = last_summary
                            .pointer("/goal/status")
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        if status != "active" && change != "created" && change != "resumed" {
                            println!();
                            println!("{}", serde_json::to_string_pretty(&last_summary)?);
                            return Ok(match status {
                                "blocked" => exit_codes::BLOCKED,
                                "paused" => exit_codes::PAUSED,
                                "" if change == "cancelled" => exit_codes::CANCELLED,
                                _ => exit_codes::SUCCESS_COMPLETE,
                            });
                        }
                        // Only user-initiated cancellation ends the run here;
                        // goal-tool completion still owes a final summary turn
                        // (TurnEnd below handles the exit once it lands).
                        if goal.is_none() && change == "cancelled" {
                            println!();
                            println!("{}", serde_json::to_string_pretty(&last_summary)?);
                            return Ok(exit_codes::CANCELLED);
                        }
                    }
                    AgentEvent::TurnEnd { .. } => {
                        // Keep waiting while goal remains active (auto-continuation).
                        let body = session_goal_rpc(&requester, session_id, "status", None).await?;
                        let status = body
                            .pointer("/goal/status")
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        if status != "active" {
                            println!();
                            println!("{}", serde_json::to_string_pretty(&body)?);
                            return Ok(match status {
                                "blocked" => exit_codes::BLOCKED,
                                "paused" => exit_codes::PAUSED,
                                "" => exit_codes::SUCCESS_COMPLETE,
                                _ => exit_codes::SUCCESS_COMPLETE,
                            });
                        }
                    }
                    AgentEvent::Error { message, .. } => {
                        eprintln!("Agent error: {message}");
                        return Ok(exit_codes::ERROR);
                    }
                    AgentEvent::LlmRetry {
                        retry_number,
                        remaining_seconds,
                        reason,
                        ..
                    } => {
                        let when = if remaining_seconds == 0 {
                            "now".to_string()
                        } else {
                            format!("in {remaining_seconds}s")
                        };
                        eprint!("\rLLM retry #{retry_number} {when}: {reason}");
                        let _ = std::io::Write::flush(&mut io::stderr());
                        if remaining_seconds == 0 {
                            eprintln!();
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    println!("{}", serde_json::to_string_pretty(&last_summary)?);
    Ok(exit_codes::ERROR)
}

/// A server is already listening on the socket: start HTTP on that server via
/// the `runtime.http.start` RPC and report the result, then exit without
/// touching the running server's sessions.
async fn attach_http_to_running_server(
    stream: kkagent_rpc::transport::uds::LocalStream,
    addr: &str,
    token: Option<String>,
) -> Result<()> {
    let (event_tx, _event_rx) = mpsc::channel::<Frame>(1);
    let client = RpcClient::new(stream, event_tx);
    let params = serde_json::json!({
        "addr": addr,
        "token": token,
    });
    let result = client
        .call("runtime.http.start", Some(params))
        .await
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    let address = result
        .get("address")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(addr);
    let returned_token = result
        .get("token")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    println!("kkagent server is already running; HTTP attached to it: http://{address}/ui");
    if !returned_token.is_empty() {
        println!("HTTP token: {returned_token}");
    }
    Ok(())
}

async fn run_server(
    config: AppConfig,
    config_path: PathBuf,
    listen: Option<String>,
    http: Option<String>,
    http_token: Option<String>,
    http_security: kkagent_rpc::HttpSecurityOptions,
) -> Result<()> {
    ensure_local_storage(&config)?;
    let socket_path = listen.unwrap_or_else(|| {
        kkagent_config::default_server_socket_path()
            .to_string_lossy()
            .to_string()
    });

    tracing::info!("Starting server on {}", socket_path);
    let endpoint_path = std::path::PathBuf::from(&socket_path);

    // If a server is already running, attach the HTTP service to it via RPC
    // instead of failing — the running server's sessions stay uninterrupted.
    if http.is_some() {
        if let Ok(stream) = kkagent_rpc::transport::uds::try_connect_uds(&endpoint_path).await {
            let addr = http.clone().expect("checked is_some above");
            return attach_http_to_running_server(stream, &addr, http_token).await;
        }
    }

    let listener = kkagent_rpc::transport::uds::bind_uds(&endpoint_path)?;
    let _endpoint_guard = LocalEndpointGuard(endpoint_path.clone());

    let idle_timeout = Duration::from_secs(config.server.idle_timeout_secs);
    let idle_guards = config.server.clone();
    let config_arc = Arc::new(config);
    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
    let (state_tx, state_rx) = watch::channel(None::<Result<Arc<ServerState>, String>>);

    let init_config = config_arc.clone();
    let init_config_path = config_path;
    let init_shutdown = shutdown_tx.clone();
    let init_http_security = http_security;
    let init_policy = default_process_policy(&config_arc);
    tokio::spawn(async move {
        match build_server_state_with_shutdown(
            init_config,
            init_config_path,
            init_shutdown,
            init_http_security,
            None,
            None,
            init_policy,
        )
        .await
        {
            Ok(state) => {
                let _ = state_tx.send(Some(Ok(state)));
            }
            Err(error) => {
                tracing::error!("Server state init failed: {error}");
                let _ = state_tx.send(Some(Err(error.to_string())));
            }
        }
    });

    let mut state_wait = state_rx.clone();
    let http_setup = async {
        let state = wait_for_server_state(&mut state_wait)
            .await
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        if let Some(addr) = http {
            let backend = Arc::new(AgentHttpBackend {
                state: state.clone(),
            });
            match state.http_runtime.start(backend, &addr, http_token).await {
                Ok(Some(_)) => {
                    recover_durable_turns(Arc::new(AgentHttpBackend {
                        state: state.clone(),
                    }))
                    .await;
                }
                Ok(None) => {
                    tracing::warn!("HTTP server already running; ignoring --http {addr}");
                }
                Err(error) => return Err(error),
            }
        }
        Ok::<_, anyhow::Error>(state)
    };

    // Race: serve accepts immediately while HTTP setup (and state init) continue.
    let mut shared_state: Option<Arc<ServerState>> = None;
    let mut last_activity = Instant::now();
    let mut http_setup = std::pin::pin!(http_setup);
    let mut http_setup_done = false;

    loop {
        tokio::select! {
            accepted = listener.accept() => {
                last_activity = Instant::now();
                let (stream, _) = accepted?;
                let mut rx = state_rx.clone();
                tokio::spawn(async move {
                    let state = match wait_for_server_state(&mut rx).await {
                        Ok(state) => state,
                        Err(error) => {
                            tracing::error!("Rejecting client; server init failed: {error}");
                            return;
                        }
                    };
                    state.client_count.fetch_add(1, Ordering::SeqCst);
                    run_server_handler_with_state(stream, state.clone()).await;
                    state.client_count.fetch_sub(1, Ordering::SeqCst);
                });
            }
            setup = &mut http_setup, if !http_setup_done => {
                http_setup_done = true;
                let state = setup?;
                shared_state = Some(state);
                last_activity = Instant::now();
            }
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    tracing::info!("Shutdown requested");
                    break;
                }
            }
            signal = tokio::signal::ctrl_c() => {
                signal?;
                tracing::info!("Shutdown signal received");
                break;
            }
            _ = tokio::time::sleep(Duration::from_secs(60)), if http_setup_done => {
                let Some(state) = shared_state.as_ref() else {
                    last_activity = Instant::now();
                    continue;
                };
                if idle_held(&idle_guards, &state.idle_snapshot().await) {
                    last_activity = Instant::now();
                    continue;
                }
                // Traffic on the HTTP API is activity too: a host that only
                // polls over HTTP never opens the local socket.
                if let Some(since) = state.since_last_http_activity() {
                    if since < last_activity.elapsed() {
                        last_activity = Instant::now().checked_sub(since).unwrap_or(last_activity);
                    }
                }
                if should_idle_shutdown(
                    idle_timeout,
                    last_activity.elapsed(),
                    false,
                    false,
                ) {
                    tracing::info!("Server idle for {:?}, shutting down", idle_timeout);
                    break;
                }
            }
        }
    }

    if let Some(state) = shared_state {
        state.shutdown().await;
    } else if let Some(Ok(state)) = state_rx.borrow().clone() {
        state.shutdown().await;
    }
    Ok(())
}

async fn wait_for_server_state(
    rx: &mut watch::Receiver<Option<Result<Arc<ServerState>, String>>>,
) -> Result<Arc<ServerState>, String> {
    loop {
        if let Some(ready) = rx.borrow().clone() {
            return ready;
        }
        rx.changed()
            .await
            .map_err(|_| "server init dropped".to_string())?;
    }
}

struct AgentHttpBackend {
    state: Arc<ServerState>,
}

/// Running HTTP server spawned by `--http` startup or `runtime.http.start`.
struct HttpServerHandle {
    task: tokio::task::JoinHandle<()>,
    /// Actual bound address (the requested port may be 0 for ephemeral).
    address: String,
    token: Option<String>,
}

/// Address + token snapshot returned after starting the HTTP server.
#[derive(Debug, Clone)]
struct HttpServerInfo {
    address: String,
    token: Option<String>,
}

/// Owns the lifecycle of the runtime HTTP / Web UI server.
///
/// Shared by `--http` startup and the `runtime.http.start` RPC so both paths
/// apply the same security policy and never run two servers at once.
struct HttpServerManager {
    security: kkagent_rpc::HttpSecurityOptions,
    durable: kkagent_rpc::DurableHttpStore,
    current: Mutex<Option<HttpServerHandle>>,
}

impl HttpServerManager {
    fn new(
        security: kkagent_rpc::HttpSecurityOptions,
        durable: kkagent_rpc::DurableHttpStore,
    ) -> Self {
        Self {
            security,
            durable,
            current: Mutex::new(None),
        }
    }

    /// Spawn the HTTP server if none is running. Returns `None` when one is.
    async fn start(
        &self,
        backend: Arc<dyn kkagent_rpc::HttpBackend>,
        addr: &str,
        token: Option<String>,
    ) -> Result<Option<HttpServerInfo>, anyhow::Error> {
        let mut guard = self.current.lock().await;
        if guard.is_some() {
            return Ok(None);
        }
        let token = token.filter(|value| !value.trim().is_empty());
        // bind_http enforces the spec rule: non-loopback addresses require a token.
        let listener = kkagent_rpc::bind_http(addr, token.as_deref()).await?;
        let address = listener
            .local_addr()
            .map(|addr| addr.to_string())
            .unwrap_or_else(|_| addr.to_string());
        let durable_http = self.durable.clone();
        let security = self.security.clone();
        let serve_token = token.clone();
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            if let Err(error) =
                kkagent_rpc::serve_http_listener_with_backend_security_and_persistence(
                    listener,
                    backend,
                    serve_token,
                    security,
                    durable_http,
                    Some(ready_tx),
                )
                .await
            {
                tracing::error!("HTTP server error: {error}");
            }
        });
        if ready_rx.await.is_err() {
            task.abort();
            let _ = task.await;
            anyhow::bail!("HTTP server stopped before initialization");
        }
        tracing::info!("HTTP server listening on http://{address}");
        *guard = Some(HttpServerHandle {
            task,
            address: address.clone(),
            token: token.clone(),
        });
        Ok(Some(HttpServerInfo { address, token }))
    }

    /// Abort the running HTTP server, if any. Returns its address.
    async fn stop(&self) -> Result<String, String> {
        let handle = self
            .current
            .lock()
            .await
            .take()
            .ok_or_else(|| "HTTP server is not running".to_string())?;
        handle.task.abort();
        let _ = handle.task.await;
        // The aborted task still owns the listener for a moment while the
        // runtime tears it down; wait until the OS actually frees the port so
        // an immediate rebind of the same address succeeds.
        for _ in 0..100 {
            match tokio::net::TcpListener::bind(&handle.address).await {
                // Bound successfully means the port is free — drop the probe
                // and let the next `start` bind it again.
                Ok(probe) => drop(probe),
                Err(_) if handle.address.ends_with(":0") => break,
                Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
            }
        }
        tracing::info!("HTTP server on {} stopped", handle.address);
        Ok(handle.address)
    }

    /// Abort without reporting — used during server shutdown.
    async fn abort(&self) {
        if let Some(handle) = self.current.lock().await.take() {
            handle.task.abort();
        }
    }

    /// Snapshot for `runtime.http.status`.
    async fn status(&self) -> serde_json::Value {
        match self.current.lock().await.as_ref() {
            Some(handle) => serde_json::json!({
                "running": true,
                "address": handle.address,
                "token_set": handle.token.is_some(),
            }),
            None => serde_json::json!({
                "running": false,
                "address": serde_json::Value::Null,
                "token_set": false,
            }),
        }
    }
}

struct AgentAcpHost {
    state: Arc<ServerState>,
}

async fn initialize_session_context(state: &ServerState, session: &mut Session) {
    // The role is bound before the session is built (ACP `session/new|load|
    // resume`); sessions without one run under the process default role.
    let role = state.session_role(&session.id).await;
    role.apply_before_context(session);
    session.image_config = state.config().image.clone();
    session.inject_working_directory_context();
    session.inject_workspace_instructions().await;
    session.attach_workspace_concurrency_guard();
    append_composed_prompt_sections(&state.skills, &state.plugins, session, &role).await;
    role.apply_after_context(session);
}

/// Append the workspace-composed prompt sections (skills catalog, plugin
/// prompts) that every session shares, regardless of entry point. A role that
/// cannot call `Skill` gets no catalog; a role with plugins off gets no plugin
/// prompt.
async fn append_composed_prompt_sections(
    skills: &kkagent_tools::SkillCatalog,
    plugins: &kkagent_core::PluginManager,
    session: &mut Session,
    role: &kkagent_core::role::SessionRole,
) {
    if role.permits_tool("Skill") {
        let skill_section = skills
            .catalog_prompt_section_for(&session.working_dir)
            .await;
        if !skill_section.is_empty() {
            session.system_prompt.push_str(&skill_section);
        }
    }
    if role.extensions.load_plugins {
        let plugin_section = plugins.prompt_append_all().await;
        if !plugin_section.is_empty() {
            session.system_prompt.push_str(&plugin_section);
        }
    }
}

/// Print the fully composed system prompt for the current workspace and exit,
/// without contacting any model or writing session state.
///
/// Composes through the same code path a real session uses. The session is
/// built with `Session::for_subagent`, so the session store is never touched;
/// the workspace concurrency lease is RAII and cleans itself up on drop.
async fn run_dump_system_prompt(config_path: Option<&Path>) -> Result<()> {
    let config = load_config(config_path)?;
    let working_dir = std::env::current_dir().context("failed to resolve current directory")?;

    let role = default_process_policy(&config).default_role();
    let (skills, plugins) = {
        let plugins_dir = kkagent_config::default_config_dir().join("plugins");
        let skill_dirs = skill_search_dirs(&config);
        tokio::join!(
            kkagent_tools::SkillCatalog::configured(
                &working_dir,
                &skill_dirs,
                config.merge_all_available_skills,
            ),
            async {
                if role.extensions.load_plugins {
                    kkagent_core::PluginManager::discover(&plugins_dir).await
                } else {
                    kkagent_core::PluginManager::disabled(&plugins_dir)
                }
            },
        )
    };
    // `--dump-system-prompt` must reflect plugin persona replacement too.
    // Sync BEFORE creating the session: the base prompt is fixed at
    // `Session::for_subagent` construction time.
    kkagent_core::plugin_overrides::sync_system_prompt_override(&plugins).await;
    skills.set_disabled(config.disabled_skills.clone()).await;
    seed_marketplace_skill_state(&skills, &plugins).await;

    let mut session = Session::for_subagent(
        "dump-system-prompt".to_string(),
        working_dir.clone(),
        PermissionMode::default(),
        config
            .default_model_alias()
            .unwrap_or("default")
            .to_string(),
    );
    role.apply_before_context(&mut session);
    session.image_config = config.image.clone();
    session.inject_working_directory_context();
    session.inject_workspace_instructions().await;
    session.attach_workspace_concurrency_guard();

    append_composed_prompt_sections(&skills, &plugins, &mut session, &role).await;
    role.apply_after_context(&mut session);

    print!("{}", session.effective_system_prompt());
    use std::io::Write;
    io::stdout().flush()?;

    // Tool inventory for debugging: mirror `build_turn_tool_registry` (the
    // main-session path) closely enough for offline inspection — built-ins,
    // subagent/task tools, Goal / Skill / Web / Cron, MCP-bridged tools, then
    // plugin overrides last. The managers below are throwaway instances: only
    // name / description / disclosure are printed and every definition is
    // static, so the output matches what a real turn would register.
    let mut tools = kkagent_tools::ToolRegistry::new();
    kkagent_tools::register_builtin_tools(&mut tools);
    // Mirror the real-turn path: `GenerateImage` appears when the global or
    // trusted-workspace `.kk/config.toml` service config enables it.
    {
        let global = config.services.as_ref().and_then(|s| s.image_gen.clone());
        let project = if kkagent_core::is_workspace_trusted(&config, &working_dir) {
            match kkagent_config::load_project_config(&working_dir) {
                Ok(Some(project)) => project.services.and_then(|s| s.image_gen).or(global),
                Ok(None) => global,
                Err(error) => {
                    eprintln!("warning: ignoring .kk/config.toml: {error}");
                    global
                }
            }
        } else {
            None
        };
        if let Some(image_gen) = project {
            match kkagent_tools::builtin::GenerateImageTool::new(image_gen) {
                Ok(tool) => tools.register(Arc::new(tool)),
                Err(error) => eprintln!("warning: GenerateImage disabled: {error}"),
            }
        }
    }
    let subagent_mgr = Arc::new(kkagent_protocol::subagent::SubagentManager::new(
        config.subagent.effective_max_concurrent(),
    ));
    let launch: kkagent_tools::builtin::task::SubagentLaunchFn =
        Arc::new(|_config: kkagent_protocol::subagent::SubagentConfig, _interrupt| {});
    // Mirror the real-turn path: external plugin profiles participate in the
    // Agent tool's profile enum so offline inspection matches what a live
    // turn registers.
    let external_subagents = plugins.external_subagents().await;
    let external_profiles = &external_subagents.0;
    for conflict in &external_subagents.1 {
        eprintln!(
            "warning: external subagent type `{conflict}` declared by multiple plugins; first wins"
        );
    }
    kkagent_tools::register_subagent_tools(
        &mut tools,
        subagent_mgr,
        launch,
        None,
        config.tools.clone(),
        external_profiles
            .iter()
            .map(|(name, spec)| (name.clone(), spec.description.clone()))
            .collect(),
    );
    tools.register(Arc::new(kkagent_tools::builtin::GoalTool::new(Arc::new(
        kkagent_protocol::goal::GoalManager::new(),
    ))));
    tools.register(Arc::new(kkagent_tools::builtin::SkillTool::new(Arc::new(
        skills,
    ))));
    let mut web_cfg = kkagent_tools::WebServicesConfig::from_app(&config);
    let (svc_overrides, _svc_losers) = plugins.service_overrides().await;
    web_cfg.merge_plugin_overrides(&kkagent_config::ServicesConfig {
        web_search: svc_overrides.web_search,
        web_fetch: svc_overrides.web_fetch,
        moonshot_search: None,
        moonshot_fetch: None,
        image_gen: None,
    });
    if let Some(web) = kkagent_tools::builtin::WebTool::try_new(Arc::new(web_cfg)) {
        tools.register(Arc::new(web));
    }
    tools.register(Arc::new(kkagent_tools::builtin::CronTool::new(Arc::new(
        kkagent_tools::CronManager::default(),
    ))));
    let mcp_configs = combined_mcp_servers(&config, &plugins).await;
    if !mcp_configs.is_empty() {
        let mcp = Arc::new(McpManager::new(mcp_configs));
        // connect_all already warns per-server on failure and keeps going;
        // a total failure only means fewer MCP tools in the printed list.
        let _ = mcp.connect_all().await;
        register_mcp_tools(&mut tools, &mcp).await;
    }
    let overrides = plugins.tool_overrides().await;
    if !overrides.is_empty() {
        let policy = config.plugins.clone();
        let skipped = kkagent_core::plugin_overrides::apply_plugin_tool_overrides(
            &mut tools, &overrides, &plugins, &policy,
        )
        .await;
        for (builtin, reason) in skipped {
            eprintln!("warning: plugin tool override for `{builtin}` skipped: {reason}");
        }
    }

    let defs = tools.tool_definitions();
    println!("\n===== TOOLS ({} registered) =====", defs.len());
    for def in &defs {
        let deferred = matches!(def.disclosure, kkagent_tools::ToolDisclosure::Deferred);
        println!(
            "- {}{}: {}",
            def.name,
            if deferred { " [deferred]" } else { "" },
            def.description
        );
    }
    io::stdout().flush()?;

    // Ephemeral subagent scratch dir (SessionCreateSource::Subagent) — remove
    // it on every exit path so temp storage never accumulates.
    let _ = std::fs::remove_dir_all(session.session_dir());
    Ok(())
}

/// True when the user's interrupt flag for `session_id` is set. The flag
/// outlives the interrupted turn and is cleared only when new user input starts
/// the next one (`Session::clear_interrupt`).
async fn session_interrupt_requested(state: &ServerState, session_id: &str) -> bool {
    state
        .interrupt_flags
        .lock()
        .await
        .get(session_id)
        .is_some_and(|flag| flag.load(Ordering::SeqCst))
}

/// True when `session_id` is already live in memory: parked in `sessions`, or
/// owned by a running turn (its turn permit is held).
///
/// A running turn owns its `Session` outside `sessions`, so "not in
/// `sessions`" alone does NOT mean "not loaded". Treating it that way made
/// every background-task completion, cron fire or `/model` change that landed
/// mid-turn resume a second `Session` from the transcript and overwrite the
/// shared handle maps (interrupt flag, approval / question channels, steer
/// mailbox) — after which Esc flipped a flag nobody was watching.
///
/// The permit is read while the `sessions` lock is held: `checkout_session` /
/// `checkin_session` both need that lock, so a turn cannot hand its session
/// back (and release the permit) between the two reads. Keying on the permit
/// rather than on `in_flight_views` also keeps recovery possible if a turn task
/// died without checking its session back in (the permit is released on
/// unwind, the stale view is not), and covers RPCs that take the session out
/// of the map while holding the permit.
async fn session_is_live(state: &ServerState, session_id: &str) -> bool {
    let sessions = state.sessions.lock().await;
    sessions.contains_key(session_id) || state.turn_locks.is_busy(session_id).await
}

async fn ensure_session_loaded(state: &Arc<ServerState>, session_id: &str) -> Result<(), String> {
    if session_is_live(state, session_id).await {
        return Ok(());
    }
    let _load_gate = state.session_load_gate.lock().await;
    // Another loader may have finished while this one waited for the gate.
    if session_is_live(state, session_id).await {
        return Ok(());
    }
    let (record, messages) = {
        let record = state
            .session_store
            .get_session(session_id)
            .await
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "session not found".to_string())?;
        let records = state
            .session_store
            .load_messages(session_id)
            .await
            .map_err(|error| error.to_string())?;
        (record, messages_from_records(&records))
    };
    let permission_mode = match state.session_role(session_id).await.permission_mode {
        Some(mode) => mode,
        None => state
            .config()
            .effective_permission_mode()
            .parse()
            .unwrap_or_default(),
    };
    let model = if record.model.is_empty() {
        state
            .config()
            .default_model_alias()
            .unwrap_or("default")
            .to_string()
    } else {
        record.model
    };
    let fallback_model = SessionFallbackModel::from_persisted(record.fallback_model.as_deref());
    let mut session = Session::resume(
        session_id.to_string(),
        PathBuf::from(record.working_dir),
        permission_mode,
        model,
    );
    session.set_fallback_model(fallback_model);
    initialize_session_context(state, &mut session).await;
    session.messages = messages;
    session.persisted_message_count = session.messages.len();
    if let Some(title) = record.title {
        let _ = session.set_title_persisted(title);
    }
    session.services.create_source = SessionCreateSource::Resume;
    session.services.on_created().await;
    register_live_session(state, session).await;
    Ok(())
}

/// Attach a session's live handles and park it in `sessions`.
///
/// Every session that enters this process — created, resumed, or created by
/// an ACP client — must take this path. The handles are what RPCs and a
/// running turn read while the `Session` itself is checked out, so a session
/// that registers only some of them behaves half-alive ("Esc can't stop it").
async fn register_live_session(state: &Arc<ServerState>, session: Session) {
    let session_id = session.id.clone();
    state
        .interrupt_flags
        .lock()
        .await
        .insert(session_id.clone(), session.interrupted.clone());
    state
        .interrupt_sources
        .lock()
        .await
        .insert(session_id.clone(), session.interrupt_source.clone());
    state
        .model_aliases
        .lock()
        .await
        .insert(session_id.clone(), session.model_alias.clone());
    state
        .fallback_models
        .lock()
        .await
        .insert(session_id.clone(), session.fallback_model.clone());
    state
        .thinking_overrides
        .lock()
        .await
        .insert(session_id.clone(), session.thinking_override.clone());
    state
        .extra_dirs
        .lock()
        .await
        .insert(session_id.clone(), session.extra_dirs_handle());
    state
        .permission_modes
        .lock()
        .await
        .insert(session_id.clone(), session.permission_mode.clone());
    state
        .plan_mode_requests
        .lock()
        .await
        .insert(session_id.clone(), session.plan_mode_requested.clone());
    state
        .plan_clear_requests
        .lock()
        .await
        .insert(session_id.clone(), session.plan_clear_requested.clone());
    state
        .approval_txs
        .lock()
        .await
        .insert(session_id.clone(), session.approval_tx.clone());
    state
        .question_txs
        .lock()
        .await
        .insert(session_id.clone(), session.question_tx.clone());
    state
        .steer_mailboxes
        .lock()
        .await
        .insert(session_id.clone(), session.steer_mailbox.clone());
    state.sessions.lock().await.insert(session_id, session);
}

/// Shared teardown for `sessions.delete` / `sessions.discard`: archive the
/// transcript record, evict in-memory runtime state and close services.
///
/// Services are closed with [`SessionCloseReason::Discard`]: the session
/// directory is already gone, so closing must not write anything back into it,
/// and no `active-session` marker may keep pointing at the removed session.
async fn remove_session_runtime(state: &Arc<ServerState>, session_id: &str) {
    let _ = state
        .session_store
        .update_session(
            session_id,
            &kkagent_core::storage::SessionPatch {
                archived: Some(true),
                ..Default::default()
            },
        )
        .await;
    teardown_session_runtime(state, session_id, SessionCloseReason::Discard).await;
}

/// Release everything the process holds for a session (live state, MCP
/// servers, shells, role binding) without touching its stored conversation.
async fn teardown_session_runtime(
    state: &Arc<ServerState>,
    session_id: &str,
    reason: SessionCloseReason,
) {
    // One of several places that clear this marker (the session store's delete
    // does too); whichever runs first, the marker is gone afterwards.
    kkagent_config::clear_active_session_if(session_id);
    state.drop_session_mcp(session_id).await;
    state.unbind_session_role(session_id).await;
    let removed = state.sessions.lock().await.remove(session_id);
    state.interrupt_flags.lock().await.remove(session_id);
    state.interrupt_sources.lock().await.remove(session_id);
    state.model_aliases.lock().await.remove(session_id);
    state.fallback_models.lock().await.remove(session_id);
    state.thinking_overrides.lock().await.remove(session_id);
    state.extra_dirs.lock().await.remove(session_id);
    state.permission_modes.lock().await.remove(session_id);
    state.plan_mode_requests.lock().await.remove(session_id);
    state.plan_clear_requests.lock().await.remove(session_id);
    state.approval_txs.lock().await.remove(session_id);
    state.question_txs.lock().await.remove(session_id);
    state.steer_mailboxes.lock().await.remove(session_id);
    state.active_btw_sessions.lock().await.remove(session_id);
    // A session torn down mid-turn never checks back in, so a `config.reload`
    // debt recorded for it would sit in the set for the life of the process.
    state
        .pending_effort_broadcast
        .lock()
        .await
        .remove(session_id);
    // The queue is per-session state like every other map above: a torn-down
    // session must not keep one, or a later resume would resurrect prompts the
    // deleted session never sent.
    state.prompt_queues.lock().await.remove(session_id);
    state.drop_goal(session_id).await;
    state.goal_judge_records.lock().await.remove(session_id);
    state.judge_chat_history.lock().await.remove(session_id);
    state.judge_chat_locks.lock().await.remove(session_id);
    // Cancel this session's running background shells before tearing down
    // their hub bookkeeping, so nothing keeps executing (and completing)
    // for a session that no longer exists. `forget_session` then drops the
    // hub entries — and, via the forgotten marker, any completion that
    // still races in afterwards instead of leaking an undrainable entry.
    state.bash_shells.cancel_session(session_id).await;
    kkagent_tools::task_notify::global_hub().forget_session(session_id);
    // The external ACP agents of this session (one process each) stop with it.
    state.acp_backends.close_session(session_id).await;
    if let Some(session) = removed {
        session.services.on_close(reason).await;
    }
}

/// Interrupt a session's turn and give it a moment to wind down, so tearing
/// the session down does not race the turn that is still checking it back in.
async fn stop_turn_and_wait(state: &Arc<ServerState>, session_id: &str) {
    if let Some(flag) = state.interrupt_flags.lock().await.get(session_id) {
        flag.store(true, std::sync::atomic::Ordering::SeqCst);
    }
    if let Some(handle) = state.abort_registry.lock().await.remove(session_id) {
        handle.abort();
    }
    for _ in 0..100 {
        if !state.turn_locks.is_busy(session_id).await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// How long an HTTP turn cancellation waits for the turn and the background
/// commands it was asked to stop before it reports what is still running.
const HTTP_CANCEL_WAIT_MS: u64 = 3_000;

/// Wait up to `limit` for `session_id` to release its turn; `true` when it did.
async fn wait_for_turn_to_stop(
    state: &Arc<ServerState>,
    session_id: &str,
    limit: Duration,
) -> bool {
    let deadline = Instant::now() + limit;
    loop {
        if !state.turn_locks.is_busy(session_id).await {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

async fn recover_durable_turns(backend: Arc<AgentHttpBackend>) {
    let turns = match backend.state.durable_http.recoverable_turns() {
        Ok(turns) => turns,
        Err(error) => {
            tracing::error!("Failed to load durable turn queue: {error}");
            return;
        }
    };
    for turn in turns {
        tracing::warn!(task_id = %turn.task_id, session_id = %turn.session_id, attempts = turn.attempts, "Recovering durable turn");
        let (text, images) = turn.message_input();
        if let Err(error) = kkagent_rpc::HttpBackend::post_message(
            backend.as_ref(),
            &turn.session_id,
            &text,
            &images,
            Some(&turn.task_id),
        )
        .await
        {
            let _ = backend
                .state
                .durable_http
                .finish_turn(&turn.task_id, "failed", Some(&error));
            publish_task_finished(&backend.state, &turn.session_id, &turn.task_id);
        }
    }
}

/// High-entropy token generated when no HTTP token is supplied.
fn generate_http_token() -> String {
    format!("{}{}", uuid::Uuid::new_v4(), uuid::Uuid::new_v4())
}

/// Load a persisted auto-generated HTTP token, or generate and persist a new one.
///
/// When no explicit `--http-token` / `KKAGENT_HTTP_TOKEN` is supplied, the server
/// auto-generates a high-entropy token. Persisting it to `~/.kkagent/http_token`
/// keeps the token stable across server restarts so that browsers which already
/// authenticated don't need to re-enter the token.
fn load_or_generate_http_token() -> String {
    let path = kkagent_config::default_config_dir().join("http_token");
    // Try to reuse a previously persisted token.
    if let Ok(content) = std::fs::read_to_string(&path) {
        let trimmed = content.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    // Generate a new token and persist it for future restarts.
    let token = generate_http_token();
    if let Err(error) = persist_http_token(&path, &token) {
        tracing::warn!(
            "Failed to persist HTTP token to {}: {error}; token will change on next restart",
            path.display()
        );
    }
    token
}

/// Write the HTTP token to disk with restrictive permissions (0600 on Unix).
fn persist_http_token(path: &Path, token: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).context("creating config directory")?;
    }
    std::fs::write(path, token).with_context(|| format!("writing {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("setting permissions on {}", path.display()))?;
    }
    Ok(())
}

async fn recover_subagents(state: Arc<ServerState>) {
    let configs = match state.subagents.recoverable_configs().await {
        Ok(configs) => configs,
        Err(error) => {
            tracing::error!("Failed to load durable subagents: {error}");
            return;
        }
    };
    for config in &configs {
        let agent_id = config.agent_id.clone();
        if let Err(error) = state.subagents.resume(&agent_id).await {
            tracing::error!("Failed to claim recovered subagent {agent_id}: {error}");
            // Claim failed (e.g. concurrency cap) — this agent won't run, so
            // its leftover worktree (if any) is an orphan. Clean it up.
            kkagent_tools::git_worktree::cleanup_worktree(std::path::Path::new(
                &config.working_dir,
            ))
            .await;
            continue;
        }
        let manager = state.subagents.clone();
        let app_config = state.config();
        let web = state.web.read().await.clone();
        let mut config = config.clone();
        // A recovered run reports its steps too: after a restart it is the
        // only way `TaskOutput` can tell it resumed working instead of sitting
        // at `turns_used: 0` (issues/subagent_issues.md #9). The handle also
        // carries this run's identity, so its reports cannot land on a later
        // run of the same id.
        let progress =
            kkagent_protocol::subagent::SubagentProgressHandle::new(manager, agent_id.clone());
        config.progress = Some(progress.clone());
        let abort_progress = progress.clone();
        let join = tokio::spawn(async move {
            match kkagent_core::run_subagent_mirrored(
                app_config,
                web,
                config,
                PermissionMode::Auto,
                None,
                None,
            )
            .await
            {
                Ok(result) => progress.complete(result).await,
                Err(error) => progress.fail(error.to_string()).await,
            }
        });
        abort_progress.set_abort_handle(join.abort_handle()).await;
    }

    // Orphan worktree sweep (issues/subagent_issues.md #2 residual):
    // agents killed by SIGKILL / power loss leave worktrees behind with no
    // running process to clean them up. Sweep any worktree whose id isn't
    // among the agents we just recovered (those are now actively running and
    // will clean up their own worktree on exit).
    if kkagent_tools::git_worktree::worktree_enabled() {
        let alive_ids: Vec<String> = state
            .subagents
            .list_running()
            .await
            .into_iter()
            .map(|s| s.agent_id)
            .collect();
        if let Ok(repo) = std::env::current_dir() {
            kkagent_tools::git_worktree::sweep_orphan_worktrees(&repo, &alive_ids).await;
        }
    }
}

async fn fire_session_hook(
    state: &ServerState,
    event: kkagent_mcp::HookEvent,
    session_id: &str,
    workspace: &Path,
) {
    let Some(hooks) = state.hooks_for_session(session_id).await else {
        return;
    };
    let _ = hooks
        .fire(
            event,
            &serde_json::json!({
                "session_id": session_id,
                "workspace": workspace,
            }),
        )
        .await;
}

impl AgentAcpHost {
    /// Resolve the role of a session from the process ceiling plus the
    /// session parameters (standard `systemPrompt`, `_meta["kkagent/host"]`),
    /// bind it to the session and return it. The result can only narrow what
    /// the process allows.
    async fn bind_role(
        &self,
        session_id: &str,
        setup: &kkagent_acp::SessionSetup,
    ) -> Result<Arc<kkagent_core::role::SessionRole>, String> {
        let meta = kkagent_protocol::host::HostSessionMeta::from_meta(setup.meta.as_ref())?;
        if !meta.host_tools.is_empty() {
            if !self.state.host_capabilities().tools {
                return Err(format!(
                    "hostTools need the client to advertise `_meta[\"{}\"].tools` at initialize",
                    kkagent_protocol::host::HOST_META_KEY
                ));
            }
            kkagent_core::host_tool::validate_host_tool_names(
                &meta.host_tools,
                &builtin_tool_names(),
            )
            .map_err(|error| error.to_string())?;
        }
        if meta
            .tool_review
            .is_some_and(|review| review.mode != kkagent_protocol::host::ToolReviewMode::Off)
            && !self.state.host_capabilities().tool_review
        {
            return Err(format!(
                "toolReview needs the client to advertise `_meta[\"{}\"].toolReview` at \
                 initialize (a review nobody can answer would deny every call)",
                kkagent_protocol::host::HOST_META_KEY
            ));
        }
        let system_prompt =
            setup
                .system_prompt
                .as_ref()
                .map(|prompt| kkagent_core::role::SystemPromptSpec {
                    mode: match prompt.mode {
                        kkagent_acp::SystemPromptParamMode::Append => {
                            kkagent_config::SystemPromptMode::Append
                        }
                        kkagent_acp::SystemPromptParamMode::Override => {
                            kkagent_config::SystemPromptMode::Replace
                        }
                    },
                    text: prompt.text.clone(),
                });
        let mut role = kkagent_core::role::resolve_session_role(
            &self.state.config(),
            &self.state.process_policy,
            &meta,
            system_prompt,
        )
        .map_err(|error| error.to_string())?;
        let mut roles = self.state.session_roles.lock().await;
        if let Some(existing) = roles.get(session_id) {
            // Re-binding a live session (a repeated session/load) can only
            // narrow what the session already had.
            role.tool_allowlist = kkagent_protocol::ToolAllowlist::narrow(
                existing.tool_allowlist.as_ref(),
                role.tool_allowlist.as_ref(),
            );
            role.extensions = existing.extensions.narrow(role.extensions);
            role.tool_review =
                kkagent_core::role::merge_tool_review(existing.tool_review, role.tool_review);
        }
        let role = Arc::new(role);
        roles.insert(session_id.to_string(), role.clone());
        Ok(role)
    }

    /// Parse and vet the `mcpServers` a client attached to a session. Servers
    /// the session's tool allowlist can never permit are left out (nothing is
    /// started for tools that would be filtered anyway).
    fn prepare_session_mcp(
        &self,
        cwd: &str,
        servers: &[serde_json::Value],
        role: &kkagent_core::role::SessionRole,
    ) -> Result<Vec<kkagent_mcp::McpServerConfig>, String> {
        if servers.is_empty() {
            return Ok(Vec::new());
        }
        let working_dir = std::fs::canonicalize(cwd).unwrap_or_else(|_| PathBuf::from(cwd));
        let parsed = kkagent_core::session_mcp::parse_acp_mcp_servers(servers, &working_dir)?;
        let configured: std::collections::HashSet<String> = self
            .state
            .mcp
            .configured_names()
            .iter()
            .map(|name| kkagent_mcp::sanitize_mcp_name_part(name))
            .collect();
        let mut accepted = Vec::new();
        for config in parsed {
            if configured.contains(&kkagent_mcp::sanitize_mcp_name_part(&config.name)) {
                return Err(format!(
                    "mcp server name `{}` is already configured for this kkagent process",
                    config.name
                ));
            }
            if !kkagent_core::session_mcp::allowlist_may_use_server(
                role.tool_allowlist.as_ref(),
                &config.name,
            ) {
                tracing::info!(
                    "mcp server `{}` not started: the session's tool allowlist cannot permit its tools",
                    config.name
                );
                continue;
            }
            accepted.push(config);
        }
        Ok(accepted)
    }

    /// Start the session's own MCP servers in the background; the first turn
    /// waits for them like it does for the process-wide ones. Replaces the
    /// servers of an earlier `session/load` of the same session.
    async fn start_session_mcp(
        &self,
        session_id: &str,
        servers: Vec<kkagent_mcp::McpServerConfig>,
    ) {
        if servers.is_empty() {
            return;
        }
        let manager = Arc::new(McpManager::new(servers));
        let previous = self
            .state
            .session_mcp
            .lock()
            .await
            .insert(session_id.to_string(), manager.clone());
        if let Some(previous) = previous {
            stop_mcp_manager(&previous).await;
        }
        tokio::spawn(async move {
            // Per-server failures are logged by connect_all; the session just
            // gets fewer tools.
            let _ = manager.connect_all().await;
        });
    }

    /// Create the in-memory + persisted session once its role is bound.
    async fn create_session_with_role(
        &self,
        session_id: &str,
        cwd: &str,
        role: &kkagent_core::role::SessionRole,
    ) -> Result<(), String> {
        let working_dir = std::fs::canonicalize(cwd)
            .map_err(|e| format!("invalid ACP working directory {cwd}: {e}"))?;
        let model = self
            .state
            .config()
            .default_model_alias()
            .ok_or_else(|| "default_model is not configured".to_string())?
            .to_string();
        let permission_mode = match role.permission_mode {
            Some(mode) => mode,
            None => self
                .state
                .config()
                .effective_permission_mode()
                .parse()
                .map_err(|_| "invalid default permission mode".to_string())?,
        };
        let mut session = Session::new(
            session_id.to_string(),
            working_dir.clone(),
            permission_mode,
            model.clone(),
        );
        initialize_session_context(&self.state, &mut session).await;
        self.state
            .session_store
            .create_session(session_id, &model, &working_dir.to_string_lossy())
            .await
            .map_err(|e| e.to_string())?;
        session.services.on_created().await;
        fire_session_hook(
            &self.state,
            kkagent_mcp::HookEvent::SessionStart,
            &session.id,
            &session.working_dir,
        )
        .await;
        register_live_session(&self.state, session).await;
        Ok(())
    }
}

#[async_trait::async_trait]
#[async_trait::async_trait]
impl kkagent_acp::AcpHost for AgentAcpHost {
    async fn create_session(
        &self,
        session_id: &str,
        cwd: &str,
        setup: &kkagent_acp::SessionSetup,
    ) -> Result<(), String> {
        if session_id.is_empty() {
            return Err("session id must not be empty".into());
        }
        let role = self.bind_role(session_id, setup).await?;
        let result = async {
            // Validate everything the client sent before anything is created.
            let mcp_servers = self.prepare_session_mcp(cwd, &setup.mcp_servers, &role)?;
            self.create_session_with_role(session_id, cwd, &role)
                .await?;
            self.start_session_mcp(session_id, mcp_servers).await;
            Ok(())
        }
        .await;
        if result.is_err() {
            self.state.unbind_session_role(session_id).await;
        }
        result
    }

    async fn prompt(&self, session_id: &str, text: &str) -> Result<serde_json::Value, String> {
        self.prompt_with_images(session_id, text, Vec::new()).await
    }

    async fn prompt_with_images(
        &self,
        session_id: &str,
        text: &str,
        images: Vec<(String, String)>,
    ) -> Result<serde_json::Value, String> {
        if text.trim().is_empty() && images.is_empty() {
            return Err("prompt must not be empty".into());
        }
        let _turn_permit = self.state.turn_locks.try_acquire(session_id).await?;
        {
            let mut sessions = self.state.sessions.lock().await;
            let session = sessions
                .get_mut(session_id)
                .ok_or_else(|| "session not found".to_string())?;
            // A cancel aimed at an earlier turn (or sent while idle) belongs
            // to that turn and must not stop this one before it starts.
            session.clear_interrupt();
            if images.is_empty() {
                session.add_user_message(text.to_string());
            } else {
                session
                    .add_user_message_with_images(text.to_string(), images)
                    .map_err(|error| format!("a picture of the prompt cannot be used: {error}"))?;
            }
        }
        run_http_turn(self.state.clone(), session_id, None)
            .await
            .map_err(|e| e.to_string())?;
        let sessions = self.state.sessions.lock().await;
        let session = sessions
            .get(session_id)
            .ok_or_else(|| "session disappeared after turn".to_string())?;
        let stop_reason = if session.step_limit_reached {
            "max_turn_requests"
        } else {
            "end_turn"
        };
        let output = session
            .messages
            .iter()
            .rev()
            .find(|message| message.role == "assistant")
            .map(|message| {
                message
                    .content
                    .iter()
                    .filter_map(|part| match part {
                        ChatContent::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .unwrap_or_default();
        Ok(serde_json::json!({
            "stopReason": stop_reason,
            "sessionId": session_id,
            "content": [{"type": "text", "text": output}],
        }))
    }

    async fn load_session(
        &self,
        session_id: &str,
        cwd: &str,
        setup: &kkagent_acp::SessionSetup,
    ) -> Result<(), String> {
        let was_bound = self
            .state
            .session_roles
            .lock()
            .await
            .contains_key(session_id);
        let role = self.bind_role(session_id, setup).await?;
        let mcp_servers = match self.prepare_session_mcp(cwd, &setup.mcp_servers, &role) {
            Ok(servers) => servers,
            Err(error) => {
                if !was_bound {
                    self.state.unbind_session_role(session_id).await;
                }
                return Err(error);
            }
        };
        if let Err(error) = ensure_session_loaded(&self.state, session_id).await {
            if !was_bound {
                self.state.unbind_session_role(session_id).await;
            }
            return Err(error);
        }
        if let Err(error) = std::fs::canonicalize(cwd) {
            tracing::warn!("ACP session/load cwd invalid: {error}");
        }
        self.start_session_mcp(session_id, mcp_servers).await;
        Ok(())
    }

    fn supports_load_session(&self) -> bool {
        true
    }

    async fn list_sessions(
        &self,
        cwd: Option<&str>,
    ) -> Result<Option<Vec<serde_json::Value>>, String> {
        let records = self
            .state
            .session_store
            .list_sessions(200)
            .await
            .map_err(|error| error.to_string())?;
        let wanted =
            cwd.map(|cwd| std::fs::canonicalize(cwd).unwrap_or_else(|_| PathBuf::from(cwd)));
        let sessions = records
            .into_iter()
            .filter(|record| !record.is_archived)
            .filter(|record| match &wanted {
                None => true,
                Some(wanted) => {
                    let dir = PathBuf::from(&record.working_dir);
                    std::fs::canonicalize(&dir).unwrap_or(dir) == *wanted
                }
            })
            .map(|record| {
                serde_json::json!({
                    "sessionId": record.session_id,
                    "cwd": record.working_dir,
                    "title": record.title,
                    "updatedAt": record.updated_at,
                })
            })
            .collect();
        Ok(Some(sessions))
    }

    async fn close_session(&self, session_id: &str) -> Result<(), String> {
        stop_turn_and_wait(&self.state, session_id).await;
        teardown_session_runtime(&self.state, session_id, SessionCloseReason::Exit).await;
        Ok(())
    }

    async fn delete_session(&self, session_id: &str) -> Result<(), String> {
        stop_turn_and_wait(&self.state, session_id).await;
        if self.state.process_policy.storage == kkagent_config::StorageBackend::Host {
            // The host owns the conversation: it is removed there. Locally
            // only the runtime state exists.
            let stored = self
                .state
                .session_store
                .get_session(session_id)
                .await
                .map_err(|error| error.to_string())?;
            if stored.is_none() && !session_is_live(&self.state, session_id).await {
                return Err(format!("session not found: {session_id}"));
            }
            teardown_session_runtime(&self.state, session_id, SessionCloseReason::Discard).await;
            return self
                .state
                .session_store
                .delete_session(session_id)
                .await
                .map_err(|error| error.to_string());
        }
        let backend = AgentHttpBackend {
            state: self.state.clone(),
        };
        // The same removal the HTTP API performs (trash archive, journal
        // directory, runtime maps).
        let result = kkagent_rpc::HttpBackend::delete_session(&backend, session_id).await;
        teardown_session_runtime(&self.state, session_id, SessionCloseReason::Discard).await;
        result.map_err(|error| {
            if error.contains("session not found") {
                format!("session not found: {session_id}")
            } else {
                error
            }
        })
    }

    async fn session_title(&self, session_id: &str) -> Option<String> {
        self.state
            .sessions
            .lock()
            .await
            .get(session_id)
            .and_then(|session| session.title.clone())
            .filter(|title| !title.trim().is_empty())
    }

    async fn context_window(&self, session_id: &str) -> Option<u64> {
        let alias = {
            let aliases = self.state.model_aliases.lock().await;
            aliases
                .get(session_id)
                .map(|alias| alias.lock().unwrap_or_else(|e| e.into_inner()).clone())?
        };
        context_window_for_model(&self.state.config(), &alias)
    }

    fn bind_client(&self, bridge: kkagent_acp::ClientBridge) {
        self.state.host_channel.bind(Arc::new(bridge));
    }

    fn signals_turn_commit(&self) -> bool {
        // `run_http_turn` closes every turn with `turn_committed`.
        true
    }

    async fn initialize(
        &self,
        params: &serde_json::Value,
    ) -> Result<Option<serde_json::Value>, String> {
        let meta = params.get("_meta");
        let capabilities = kkagent_protocol::host::HostCapabilities::from_meta(meta);
        if let Some(version) = capabilities.protocol_version {
            if version != kkagent_protocol::host::HOST_PROTOCOL_VERSION {
                return Err(format!(
                    "the host speaks `_kkagent/*` protocol version {version}; this build speaks {}",
                    kkagent_protocol::host::HOST_PROTOCOL_VERSION
                ));
            }
        }
        self.state.host_llm.set_offered(capabilities.llm);
        let host_storage =
            self.state.process_policy.storage == kkagent_config::StorageBackend::Host;
        if host_storage && !capabilities.store.sessions {
            return Err(format!(
                "storage backend \"host\" needs the client to advertise \
                 `_meta[\"{}\"].store.sessions` at initialize",
                kkagent_protocol::host::HOST_META_KEY
            ));
        }
        self.state
            .host_events_enabled
            .store(host_storage && capabilities.store.events, Ordering::SeqCst);
        *self
            .state
            .host_capabilities
            .write()
            .unwrap_or_else(|error| error.into_inner()) = capabilities.clone();
        // Only hosts that speak the extension get an answer in `_meta`.
        let negotiated = meta
            .and_then(|meta| meta.get(kkagent_protocol::host::HOST_META_KEY))
            .is_some();
        Ok(negotiated.then(|| {
            let mut answer = serde_json::Map::new();
            answer.insert(
                kkagent_protocol::host::HOST_META_KEY.to_string(),
                serde_json::json!({
                    "protocolVersion": kkagent_protocol::host::HOST_PROTOCOL_VERSION,
                    "tools": capabilities.tools,
                    "toolReview": capabilities.tool_review,
                    "llm": capabilities.llm,
                    "store": {
                        "sessions": host_storage,
                        "events": host_storage && capabilities.store.events,
                    },
                }),
            );
            serde_json::Value::Object(answer)
        }))
    }

    async fn tools_restricted(&self, session_id: Option<&str>) -> bool {
        match session_id {
            Some(id) => self.state.session_role(id).await.is_restricted(),
            None => self.state.process_policy.tool_ceiling().is_some(),
        }
    }

    async fn session_history(&self, session_id: &str) -> Result<Vec<serde_json::Value>, String> {
        let records = self
            .state
            .session_store
            .load_messages(session_id)
            .await
            .map_err(|e| e.to_string())?;
        let mut history = Vec::with_capacity(records.len());
        for record in records {
            let Ok(blocks) =
                serde_json::from_str::<Vec<kkagent_llm::ChatContent>>(&record.content_json)
            else {
                continue;
            };
            let mapped: Vec<serde_json::Value> = blocks
                .iter()
                .map(|block| match block {
                    kkagent_llm::ChatContent::Text { text } => serde_json::json!({
                        "type": "text", "text": text,
                    }),
                    kkagent_llm::ChatContent::Image { media_type, data } => serde_json::json!({
                        "type": "image", "data": data, "mimeType": media_type,
                    }),
                    _ => serde_json::json!({"type": "text", "text": "[non-text content]"}),
                })
                .collect();
            if mapped.is_empty() {
                continue;
            }
            history.push(serde_json::json!({
                "role": if record.role == "assistant" { "assistant" } else { "user" },
                "blocks": mapped,
            }));
        }
        Ok(history)
    }

    async fn cancel(&self, session_id: &str) -> Result<(), String> {
        let flag = self
            .state
            .interrupt_flags
            .lock()
            .await
            .get(session_id)
            .cloned()
            .ok_or_else(|| "session not found".to_string())?;
        flag.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(slot) = self.state.interrupt_sources.lock().await.get(session_id) {
            if let Ok(mut guard) = slot.lock() {
                *guard = Some("acp-cancel".into());
            }
        }
        if let Some(handle) = self.state.abort_registry.lock().await.remove(session_id) {
            handle.abort();
        }
        Ok(())
    }

    async fn set_mode(&self, session_id: &str, mode: &str) -> Result<(), String> {
        match mode {
            "agent" | "plan" => {
                let mut sessions = self.state.sessions.lock().await;
                let session = sessions
                    .get_mut(session_id)
                    .ok_or_else(|| "session not found".to_string())?;
                session
                    .set_plan_mode_persisted(mode == "plan")
                    .map_err(|error| error.to_string())
            }
            "manual" | "yolo" | "auto" => {
                let perm = mode.parse::<PermissionMode>().map_err(|e| e.to_string())?;
                if let Some(arc) = self.state.permission_modes.lock().await.get(session_id) {
                    *arc.lock().unwrap_or_else(|e| e.into_inner()) = perm;
                    return Ok(());
                }
                let sessions = self.state.sessions.lock().await;
                let session = sessions
                    .get(session_id)
                    .ok_or_else(|| "session not found".to_string())?;
                session.set_permission_mode(perm);
                Ok(())
            }
            _ => Err(format!("unsupported ACP mode: {mode}")),
        }
    }

    async fn set_model(&self, session_id: &str, model: &str) -> Result<(), String> {
        self.state
            .validate_model_alias(model, format!("unknown model alias: {model}"))
            .await?;
        let aliases = self.state.model_aliases.lock().await;
        let alias = aliases
            .get(session_id)
            .ok_or_else(|| "session not found".to_string())?;
        *alias.lock().unwrap_or_else(|e| e.into_inner()) = model.to_string();
        drop(aliases);
        if let Some(session) = self.state.sessions.lock().await.get(session_id) {
            session.set_model_alias(model.to_string());
        }
        self.state
            .session_store
            .update_session(
                session_id,
                &kkagent_core::storage::SessionPatch {
                    model: Some(model.to_string()),
                    ..Default::default()
                },
            )
            .await
            .map_err(|e| e.to_string())?;
        // Switching the model can change the effective effort (the model's
        // `default_effort`), so attached clients are told about the new one
        // instead of keeping a level the session no longer asks for.
        let effort = self.state.session_thinking_effort_for(session_id).await;
        self.state.publish_rpc_event(Frame::Event {
            event: "agent".into(),
            scope: None,
            data: serde_json::to_value(AgentEvent::SessionConfigChanged {
                session_id: session_id.to_string(),
                permission_mode: None,
                model: Some(model.to_string()),
                plan_mode: None,
                working_dir: None,
                thinking: None,
                thinking_effort: thinking_effort_event_value(effort),
                extra_dirs: None,
                source: Some("acp".into()),
            })
            .unwrap_or_default(),
        });
        Ok(())
    }

    async fn config_options(&self, session_id: &str) -> Option<Vec<serde_json::Value>> {
        let current_mode = {
            let plan = self
                .state
                .sessions
                .lock()
                .await
                .get(session_id)
                .map(|s| s.plan_mode)
                .unwrap_or(false);
            if plan {
                "plan".to_string()
            } else {
                let perm = self
                    .state
                    .permission_modes
                    .lock()
                    .await
                    .get(session_id)
                    .map(|m| *m.lock().unwrap_or_else(|e| e.into_inner()));
                match perm {
                    Some(PermissionMode::Yolo) => "yolo".to_string(),
                    Some(PermissionMode::Auto) => "auto".to_string(),
                    _ => "agent".to_string(),
                }
            }
        };

        let config = self.state.config();
        let current_model = {
            let aliases = self.state.model_aliases.lock().await;
            aliases
                .get(session_id)
                .map(|a| a.lock().unwrap_or_else(|e| e.into_inner()).clone())
        }
        .or_else(|| config.default_model_alias().map(str::to_string))
        .unwrap_or_default();

        let catalog = self.list_models().await;
        let model_options: Vec<serde_json::Value> = catalog
            .get("models")
            .and_then(|v| v.as_array())
            .into_iter()
            .flatten()
            .filter_map(|item| {
                let value = item
                    .get("id")
                    .or_else(|| item.get("alias"))
                    .and_then(|v| v.as_str())?;
                let name = item
                    .get("display_name")
                    .or_else(|| item.get("model"))
                    .or_else(|| item.get("alias"))
                    .and_then(|v| v.as_str())
                    .unwrap_or(value);
                Some(serde_json::json!({ "value": value, "name": name }))
            })
            .collect();

        let current_effort = match self.state.session_thinking_effort_for(session_id).await {
            Some(effort) => effort,
            None => "default".to_string(),
        };
        let supported_efforts: Vec<String> = config
            .resolve_model(&current_model)
            .and_then(|(m, _)| kkagent_config::supported_efforts(m))
            .unwrap_or_else(|| {
                kkagent_config::EFFORT_LADDER
                    .iter()
                    .map(|s| (*s).to_string())
                    .collect()
            });
        let mut effort_options = vec![
            serde_json::json!({ "value": "default", "name": "Default" }),
            serde_json::json!({ "value": "off", "name": "Off" }),
        ];
        for level in supported_efforts {
            effort_options.push(serde_json::json!({ "value": level, "name": level }));
        }

        Some(vec![
            serde_json::json!({
                "id": "mode",
                "name": "Mode",
                "category": "mode",
                "type": "select",
                "currentValue": current_mode,
                "options": [
                    { "value": "agent", "name": "Agent" },
                    { "value": "plan", "name": "Plan" },
                    { "value": "yolo", "name": "YOLO" },
                    { "value": "auto", "name": "Auto" },
                ],
            }),
            serde_json::json!({
                "id": "model",
                "name": "Model",
                "category": "model",
                "type": "select",
                "currentValue": current_model,
                "options": model_options,
            }),
            serde_json::json!({
                "id": "thought_level",
                "name": "Thinking Effort",
                "category": "thought_level",
                "type": "select",
                "currentValue": current_effort,
                "options": effort_options,
            }),
        ])
    }

    async fn set_config_option(
        &self,
        session_id: &str,
        config_id: &str,
        value: &str,
    ) -> Result<Option<Vec<serde_json::Value>>, String> {
        match config_id {
            "mode" => {
                self.set_mode(session_id, value).await?;
                Ok(self.config_options(session_id).await)
            }
            "model" => {
                self.set_model(session_id, value).await?;
                Ok(self.config_options(session_id).await)
            }
            "thought_level" => {
                let normalized = value.trim().to_ascii_lowercase();
                let raw_effort = if normalized == "default" {
                    None
                } else {
                    Some(normalized)
                };
                if let Some(effort) = raw_effort.as_deref().filter(|e| *e != "off") {
                    if !kkagent_config::is_known_effort(effort) {
                        return Err(format!(
                            "Unknown thinking effort '{effort}' (expected one of: {}, off, or default)",
                            kkagent_config::EFFORT_LADDER.join(", ")
                        ));
                    }
                    let config = self.state.config();
                    let alias = {
                        let aliases = self.state.model_aliases.lock().await;
                        aliases
                            .get(session_id)
                            .map(|a| a.lock().unwrap_or_else(|e| e.into_inner()).clone())
                    }
                    .or_else(|| config.default_model_alias().map(str::to_string));
                    if let Some((model_config, _)) =
                        alias.as_deref().and_then(|a| config.resolve_model(a))
                    {
                        if !kkagent_config::model_supports_effort(model_config, effort) {
                            let supported = kkagent_config::supported_efforts(model_config)
                                .unwrap_or_default()
                                .join(", ");
                            return Err(format!(
                                "Model does not support effort '{effort}' (supported: {supported})"
                            ));
                        }
                    }
                }
                let thinking = match raw_effort.as_deref() {
                    None => None,
                    Some("off") => Some(kkagent_config::ThinkingConfig {
                        enabled: false,
                        effort: None,
                        keep: None,
                    }),
                    Some(effort) => Some(kkagent_config::ThinkingConfig {
                        enabled: true,
                        effort: Some(effort.to_string()),
                        keep: None,
                    }),
                };
                let mut updated = false;
                if let Some(session) = self.state.sessions.lock().await.get_mut(session_id) {
                    session
                        .set_thinking_override_persisted(thinking.clone())
                        .map_err(|error| error.to_string())?;
                    updated = true;
                }
                if let Some(handle) = self.state.thinking_overrides.lock().await.get(session_id) {
                    *handle.lock().unwrap_or_else(|e| e.into_inner()) = thinking.clone();
                    updated = true;
                }
                if !updated {
                    return Err("session not found".to_string());
                }
                let effort_now = self.state.session_thinking_effort_for(session_id).await;
                self.state.publish_rpc_event(Frame::Event {
                    event: "agent".into(),
                    scope: None,
                    data: serde_json::to_value(AgentEvent::SessionConfigChanged {
                        session_id: session_id.to_string(),
                        permission_mode: None,
                        model: None,
                        plan_mode: None,
                        working_dir: None,
                        thinking: Some(thinking_config_event_value(thinking.as_ref())),
                        thinking_effort: thinking_effort_event_value(effort_now),
                        extra_dirs: None,
                        source: Some("acp".into()),
                    })
                    .unwrap_or_default(),
                });
                Ok(self.config_options(session_id).await)
            }
            other => Err(format!("unknown config option: {other}")),
        }
    }

    async fn respond_approval(&self, params: &serde_json::Value) -> Result<(), String> {
        let id = params
            .get("approvalId")
            .or_else(|| params.get("approval_id"))
            .and_then(|value| value.as_str())
            .ok_or_else(|| "missing approvalId".to_string())?;
        // Official ACP flow sends {"approve": bool} from the
        // session/request_permission outcome; legacy flow sends a decision
        // string. Support both.
        let decision = if let Some(approve) = params.get("approve").and_then(|v| v.as_bool()) {
            if approve {
                kkagent_protocol::ApprovalDecision::Approved
            } else {
                kkagent_protocol::ApprovalDecision::Rejected
            }
        } else {
            match params
                .get("decision")
                .and_then(|value| value.as_str())
                .unwrap_or("cancelled")
            {
                "approved" | "approve" | "allow" => kkagent_protocol::ApprovalDecision::Approved,
                "rejected" | "reject" | "deny" => kkagent_protocol::ApprovalDecision::Rejected,
                _ => kkagent_protocol::ApprovalDecision::Cancelled,
            }
        };
        let scope = match params
            .get("scope")
            .or_else(|| params.get("optionId"))
            .or_else(|| params.get("option_id"))
            .and_then(|value| value.as_str())
        {
            Some("allow_always") | Some("always") | Some("session") => {
                Some(kkagent_protocol::ApprovalScope::Always)
            }
            Some("turn") => Some(kkagent_protocol::ApprovalScope::Turn),
            Some("once") => Some(kkagent_protocol::ApprovalScope::Once),
            _ => None,
        };
        let response = kkagent_protocol::ApprovalResponse {
            approval_id: id.to_string(),
            decision,
            scope,
            feedback: params
                .get("feedback")
                .and_then(|value| value.as_str())
                .map(str::to_string),
            selected_label: params
                .get("selected_label")
                .or_else(|| params.get("selectedLabel"))
                .and_then(|value| value.as_str())
                .map(str::to_string),
        };
        // Deliver only to the session that owns the approval: broadcasting
        // to every session would cross-wire concurrent turns.
        let sid = params
            .get("session_id")
            .or_else(|| params.get("sessionId"))
            .and_then(|value| value.as_str());
        let senders = self.state.approval_txs.lock().await;
        match sid {
            Some(sid) if !sid.is_empty() => {
                if let Some(sender) = senders.get(sid) {
                    let _ = sender.try_send(response);
                } else {
                    return Err(format!("session not found: {sid}"));
                }
            }
            _ => {
                for sender in senders.values() {
                    let _ = sender.try_send(response.clone());
                }
            }
        }
        Ok(())
    }

    async fn respond_question(&self, params: &serde_json::Value) -> Result<(), String> {
        let id = params
            .get("questionId")
            .or_else(|| params.get("question_id"))
            .and_then(|value| value.as_str())
            .ok_or_else(|| "missing questionId".to_string())?;
        let response = kkagent_protocol::QuestionResponse {
            question_id: id.to_string(),
            selected_option_ids: params
                .get("selectedOptionIds")
                .or_else(|| params.get("selected_option_ids"))
                .and_then(|value| value.as_array())
                .map(|values| {
                    values
                        .iter()
                        .filter_map(|value| value.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default(),
            free_text: params
                .get("freeText")
                .or_else(|| params.get("free_text"))
                .or_else(|| params.get("answer"))
                .and_then(|value| value.as_str())
                .map(str::to_string),
            cancelled: params
                .get("cancelled")
                .or_else(|| params.get("canceled"))
                .and_then(|value| value.as_bool())
                .unwrap_or(false),
        };
        // Same targeting rule as approvals.
        let sid = params
            .get("session_id")
            .or_else(|| params.get("sessionId"))
            .and_then(|value| value.as_str());
        let senders = self.state.question_txs.lock().await;
        match sid {
            Some(sid) if !sid.is_empty() => {
                if let Some(sender) = senders.get(sid) {
                    let _ = sender.try_send(response);
                } else {
                    return Err(format!("session not found: {sid}"));
                }
            }
            _ => {
                for sender in senders.values() {
                    let _ = sender.try_send(response.clone());
                }
            }
        }
        Ok(())
    }

    async fn list_models(&self) -> serde_json::Value {
        let mut models = self
            .state
            .config()
            .models
            .iter()
            .map(|(alias, model)| {
                serde_json::json!({
                    "id": alias,
                    "model": model.model,
                    "provider": model.provider,
                    "capabilities": model.capabilities,
                })
            })
            .collect::<Vec<_>>();
        models.extend(self.state.acp_model_entries().await);
        serde_json::json!({"models": models})
    }

    async fn list_mcp(&self) -> serde_json::Value {
        let servers = self.state.mcp.list_server_status().await;
        let tool_count = self.state.mcp.list_tools().await.len();
        serde_json::json!({
            "servers": servers.iter().map(|s| serde_json::json!({
                "name": s.name,
                "enabled": s.enabled,
                "connected": s.connected,
                "transport": s.transport,
            })).collect::<Vec<_>>(),
            "toolCount": tool_count,
        })
    }

    fn subscribe_events(&self) -> Option<tokio::sync::broadcast::Receiver<serde_json::Value>> {
        Some(self.state.events.subscribe())
    }
}

/// Effective context window of a model alias, for `usage_update` and the
/// session body.
///
/// The config wins: `max_context_size` is what the user declared. Otherwise the
/// builtin catalog is consulted by the provider model name (a configured alias
/// such as `gpt-4.1-fast` may map to `gpt-4.1`). `None` means "unknown" — the
/// caller omits the field instead of guessing a window.
fn context_window_for_model(config: &kkagent_config::AppConfig, alias: &str) -> Option<u64> {
    if let Some((model, _)) = config.resolve_model(alias) {
        if let Some(size) = model.max_context_size {
            return Some(size);
        }
        if let Some(entry) = kkagent_llm::lookup_model(&model.model) {
            return Some(entry.context_window);
        }
    }
    kkagent_llm::lookup_model(alias).map(|entry| entry.context_window)
}

impl AgentHttpBackend {
    async fn attach_session_live_fields(
        &self,
        session_id: &str,
        mut body: serde_json::Value,
    ) -> serde_json::Value {
        // A running turn temporarily owns the Session, so `body` may come from
        // the checkout-time in_flight_views snapshot. Configuration controls
        // remain live through shared handles; overlay their current values so
        // switching away and back never resurrects the pre-turn model/mode.
        let model_alias = self
            .state
            .model_aliases
            .lock()
            .await
            .get(session_id)
            .cloned();
        let current_model = model_alias.map(|alias| {
            alias
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .clone()
        });
        let permission_mode = self
            .state
            .permission_modes
            .lock()
            .await
            .get(session_id)
            .cloned();
        let current_permission_mode = permission_mode.map(|mode| {
            mode.lock()
                .unwrap_or_else(|error| error.into_inner())
                .to_string()
        });
        let plan_mode = self
            .state
            .plan_mode_requests
            .lock()
            .await
            .get(session_id)
            .cloned()
            .map(|requested| requested.load(std::sync::atomic::Ordering::SeqCst));
        // `None` here means the session is not registered in this process; a
        // registered handle holding `None` is a cleared override and must be
        // overlaid as `null` so the stale snapshot value does not survive.
        let live_handle = self
            .state
            .thinking_overrides
            .lock()
            .await
            .get(session_id)
            .cloned();
        let thinking_override = match live_handle {
            Some(handle) => Some(
                handle
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .clone(),
            ),
            // A session that only exists on disk still carries the `/effort`
            // override it saved; without this the view would report the model's
            // or the global default instead of what the session will ask for.
            None => body
                .get("working_dir")
                .and_then(|value| value.as_str())
                .map(std::path::PathBuf::from)
                .and_then(|working_dir| {
                    kkagent_core::session::load_persisted_thinking_override(
                        session_id,
                        &working_dir,
                    )
                })
                .map(Some),
        };
        // `/add-dir` grants live on the shared handle so a grant that landed
        // while a turn owned the Session is not lost in the snapshot.
        let extra_dirs = self
            .state
            .extra_dirs
            .lock()
            .await
            .get(session_id)
            .map(|handle| {
                handle
                    .read()
                    .unwrap_or_else(|error| error.into_inner())
                    .clone()
            });
        let extra = self.state.resume_reconnect_fields(session_id).await;
        // The override the session was created with (validated at creation;
        // the effective policy is re-clamped to the server ceiling every turn).
        let sandbox_override = {
            let db = self.state.transcript.lock().await;
            db.get_session_sandbox(session_id).ok().flatten()
        }
        .and_then(|json| serde_json::from_str::<serde_json::Value>(&json).ok());
        let approval = self
            .state
            .pending_tool_approval_for_session(session_id)
            .await;
        let question = self.state.pending_question_for_session(session_id).await;
        let status = self
            .state
            .resume_status_for_session(
                session_id,
                self.state.turn_locks.is_busy(session_id).await,
                approval.is_some(),
                question.is_some(),
            )
            .await;
        // Same window the `usage_update` reports, so a client reading a session
        // once (or after a reconnect) never needs the model catalog to size the
        // context ring.
        let context_window = current_model
            .clone()
            .or_else(|| {
                body.get("model")
                    .and_then(|value| value.as_str())
                    .map(str::to_string)
            })
            .and_then(|alias| context_window_for_model(&self.state.config(), &alias));
        // Resolved server-side so the Web UI shows the same level the agent loop
        // will send, without reading `config.toml` itself.
        let effort_alias = current_model.clone().or_else(|| {
            body.get("model")
                .and_then(|value| value.as_str())
                .map(str::to_string)
        });
        let effort = session_thinking_effort(
            &self.state.config(),
            effort_alias.as_deref(),
            thinking_override
                .as_ref()
                .and_then(|override_| override_.as_ref()),
        );
        if let Some(object) = body.as_object_mut() {
            if let Some(model) = current_model {
                object.insert("model".into(), serde_json::json!(model));
            }
            if let Some(size) = context_window {
                object.insert("context_window".into(), serde_json::json!(size));
            }
            if let Some(mode) = current_permission_mode {
                object.insert("permission_mode".into(), serde_json::json!(mode));
            }
            if let Some(enabled) = plan_mode {
                object.insert("plan_mode".into(), serde_json::json!(enabled));
            }
            if let Some(thinking) = thinking_override {
                object.insert("thinking".into(), thinking_override_json(thinking.as_ref()));
            }
            if let Some(dirs) = extra_dirs {
                object.insert("extra_dirs".into(), extra_dirs_json(&dirs));
            }
            object.insert("thinking_effort".into(), serde_json::json!(effort));
            for (key, value) in extra {
                object.insert(key, value);
            }
            object.insert(
                "status".into(),
                serde_json::to_value(status).unwrap_or_else(|_| serde_json::json!("idle")),
            );
            if let Some(approval) = approval {
                if let Ok(value) = serde_json::to_value(approval) {
                    object.insert("pending_approval".into(), value);
                }
            }
            if let Some(question) = question {
                object.insert("pending_question".into(), question);
            }
            if let Some(sandbox_override) = sandbox_override {
                object.insert("sandbox".into(), sandbox_override);
            }
        }
        body
    }
}

#[async_trait::async_trait]
impl kkagent_rpc::HttpBackend for AgentHttpBackend {
    fn event_sender(&self) -> Option<tokio::sync::broadcast::Sender<serde_json::Value>> {
        Some(self.state.events.clone())
    }

    async fn list_sessions(&self) -> serde_json::Value {
        if let Ok(summaries) = self.state.disk_session_summaries(false, 200).await {
            if !summaries.is_empty() {
                let db = self.state.transcript.lock().await;
                let session_ids: Vec<String> =
                    summaries.iter().map(|summary| summary.id.clone()).collect();
                let records = db.sessions_by_ids(&session_ids).unwrap_or_default();
                let list: Vec<_> = summaries
                    .into_iter()
                    .map(|summary| {
                        let record = records.get(&summary.id);
                        http_session_list_item(summary, record)
                    })
                    .collect();
                return serde_json::json!({"sessions": list});
            }
        }
        let list: Vec<_> = {
            let sessions = self.state.sessions.lock().await;
            sessions
                .values()
                .map(|s| {
                    let meta = s.services.metadata.read();
                    let preview = meta
                        .last_prompt
                        .clone()
                        .or_else(|| meta.first_prompt.clone())
                        .unwrap_or_default();
                    serde_json::json!({
                        "session_id": s.id,
                        "title": s.title,
                        "workspace": s.working_dir.display().to_string(),
                        "working_dir": s.working_dir.display().to_string(),
                        "preview": preview,
                        "forked_from": meta.forked_from.clone(),
                        "parent_id": meta.forked_from,
                        "messages": s.messages.len(),
                        "permission_mode": s.get_permission_mode().to_string(),
                    })
                })
                .collect()
        };
        let db = self.state.transcript.lock().await;
        let archived = db.list_sessions(50).unwrap_or_default();
        let archived_json: Vec<_> = archived
            .into_iter()
            .map(|r| {
                serde_json::json!({
                    "session_id": r.session_id,
                    "title": r.title,
                    "workspace": r.working_dir,
                    "working_dir": r.working_dir,
                    "updated_at": r.updated_at,
                })
            })
            .collect();
        serde_json::json!({"sessions": list, "transcript": archived_json})
    }

    async fn create_session(
        &self,
        workspace: Option<String>,
        title: Option<String>,
    ) -> Result<serde_json::Value, String> {
        self.create_session_with_sandbox(workspace, title, None)
            .await
    }

    async fn create_session_with_sandbox(
        &self,
        workspace: Option<String>,
        title: Option<String>,
        sandbox: Option<kkagent_config::SessionSandboxRequest>,
    ) -> Result<serde_json::Value, String> {
        let id = uuid::Uuid::new_v4().to_string();
        // The server's ceiling decides whether this override is acceptable;
        // nothing is created when it is not, and nothing is clamped silently.
        let sandbox = match sandbox {
            Some(request) => Some(
                self.state
                    .sandbox_snapshot()
                    .validate_session_request(&request)?,
            ),
            None => None,
        };
        let requested = workspace
            .filter(|value| !value.trim().is_empty())
            .map(PathBuf::from)
            .ok_or_else(|| "workspace is required".to_string())?;
        let cwd = std::fs::canonicalize(&requested)
            .map_err(|error| format!("invalid workspace {}: {error}", requested.display()))?;
        if !self.state.workspace_is_trusted(&cwd) {
            return Err(format!(
                "workspace {} is outside trusted_workspaces",
                cwd.display()
            ));
        }
        let model = self
            .state
            .config()
            .default_model_alias()
            .ok_or_else(|| "default_model is not configured".to_string())?
            .to_string();
        let mut session = Session::new(
            id.clone(),
            cwd.clone(),
            permission_mode_from_config(&self.state.config()),
            model.clone(),
        );
        initialize_session_context(&self.state, &mut session).await;
        if let Some(ref t) = title {
            session
                .set_title_persisted(t.clone())
                .map_err(|error| error.to_string())?;
        }
        {
            let db = self.state.transcript.lock().await;
            db.create_session(&id, &model, &cwd.to_string_lossy())
                .map_err(|error| error.to_string())?;
            if let Some(ref t) = title {
                db.set_title(&id, t).map_err(|error| error.to_string())?;
            }
            if let Some(ref request) = sandbox {
                let stored = serde_json::to_string(request)
                    .map_err(|error| error.to_string())
                    .and_then(|json| {
                        db.set_session_sandbox(&id, &json)
                            .map_err(|error| error.to_string())
                    });
                if let Err(error) = stored {
                    // A session whose limits could not be kept must not exist:
                    // it would run with the server's policy instead.
                    let _ = db.purge_session(&id);
                    return Err(format!("could not store the session sandbox: {error}"));
                }
            }
        }
        session.services.on_created().await;
        fire_session_hook(
            &self.state,
            kkagent_mcp::HookEvent::SessionStart,
            &session.id,
            &session.working_dir,
        )
        .await;
        self.state
            .interrupt_flags
            .lock()
            .await
            .insert(id.clone(), session.interrupted.clone());
        self.state
            .interrupt_sources
            .lock()
            .await
            .insert(id.clone(), session.interrupt_source.clone());
        self.state
            .model_aliases
            .lock()
            .await
            .insert(id.clone(), session.model_alias.clone());
        self.state
            .fallback_models
            .lock()
            .await
            .insert(id.clone(), session.fallback_model.clone());
        self.state
            .thinking_overrides
            .lock()
            .await
            .insert(id.clone(), session.thinking_override.clone());
        self.state
            .extra_dirs
            .lock()
            .await
            .insert(id.clone(), session.extra_dirs_handle());
        self.state
            .permission_modes
            .lock()
            .await
            .insert(id.clone(), session.permission_mode.clone());
        self.state
            .plan_mode_requests
            .lock()
            .await
            .insert(id.clone(), session.plan_mode_requested.clone());
        self.state
            .plan_clear_requests
            .lock()
            .await
            .insert(id.clone(), session.plan_clear_requested.clone());
        self.state
            .approval_txs
            .lock()
            .await
            .insert(id.clone(), session.approval_tx.clone());
        self.state
            .question_txs
            .lock()
            .await
            .insert(id.clone(), session.question_tx.clone());
        self.state
            .steer_mailboxes
            .lock()
            .await
            .insert(id.clone(), session.steer_mailbox.clone());
        let session_dir = session.session_dir().display().to_string();
        let permission_mode = session.get_permission_mode().to_string();
        let plan_mode = session.plan_mode;
        let model_alias = session.get_model_alias();
        self.state.sessions.lock().await.insert(id.clone(), session);
        let mut created = serde_json::json!({
            "session_id": id,
            "workspace": cwd.display().to_string(),
            "title": title,
            "session_dir": session_dir,
            "permission_mode": permission_mode,
            "plan_mode": plan_mode,
            "model": model_alias,
            "created_at": chrono::Utc::now().to_rfc3339(),
        });
        if let (Some(request), Some(object)) = (sandbox.as_ref(), created.as_object_mut()) {
            object.insert(
                "sandbox".into(),
                serde_json::to_value(request).unwrap_or_default(),
            );
        }
        Ok(created)
    }

    async fn get_session(&self, id: &str) -> Option<serde_json::Value> {
        let turn_active = self.state.turn_locks.is_busy(id).await;
        let body = {
            let sessions = self.state.sessions.lock().await;
            sessions.get(id).map(http_session_json)
        };
        let body = match body {
            Some(body) => Some(body),
            None => {
                let views = self.state.in_flight_views.lock().await;
                views.get(id).cloned()
            }
        };
        if let Some(mut body) = body {
            if turn_active {
                if let Some(messages) = body.get("messages").cloned() {
                    let base =
                        serde_json::from_value::<Vec<ChatMessage>>(messages).unwrap_or_default();
                    let merged = self.state.resume_messages_for_active_turn(id, base).await;
                    if let Some(object) = body.as_object_mut() {
                        object.insert(
                            "messages".into(),
                            serde_json::to_value(merged).unwrap_or_default(),
                        );
                    }
                }
            }
            return Some(self.attach_session_live_fields(id, body).await);
        }
        let (record, messages) = {
            let db = self.state.transcript.lock().await;
            let record = db.get_session(id).ok()??;
            let records = db.load_messages(id).ok()?;
            (record, http_messages_from_records(&records))
        };
        let forked_from = SessionStore::open_default()
            .get(id)
            .ok()
            .and_then(|summary| summary.forked_from);
        let permission_mode = {
            let modes = self.state.permission_modes.lock().await;
            modes
                .get(id)
                .map(|mode| {
                    mode.lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .to_string()
                })
                .unwrap_or_else(|| self.state.config().effective_permission_mode().to_string())
        };
        Some(
            self.attach_session_live_fields(
                id,
                serde_json::json!({
                    "session_id": record.session_id,
                    "title": record.title,
                    "workspace": record.working_dir,
                    "working_dir": record.working_dir,
                    "updated_at": record.updated_at,
                    "forked_from": forked_from.clone(),
                    "parent_id": forked_from,
                    "permission_mode": permission_mode,
                    "plan_mode": false,
                    "model": record.model,
                    "messages": messages,
                }),
            )
            .await,
        )
    }

    async fn delete_session(&self, id: &str) -> Result<(), String> {
        let _turn_permit = self.state.turn_locks.try_acquire(id).await?;
        let session = self.state.sessions.lock().await.remove(id);
        if session.is_none() {
            let exists = self
                .state
                .transcript
                .lock()
                .await
                .get_session(id)
                .map_err(|e| e.to_string())?
                .is_some();
            if !exists {
                return Err("session not found".into());
            }
        }
        self.state.interrupt_flags.lock().await.remove(id);
        self.state.interrupt_sources.lock().await.remove(id);
        self.state.model_aliases.lock().await.remove(id);
        self.state.fallback_models.lock().await.remove(id);
        self.state.thinking_overrides.lock().await.remove(id);
        self.state.extra_dirs.lock().await.remove(id);
        self.state.permission_modes.lock().await.remove(id);
        self.state.plan_mode_requests.lock().await.remove(id);
        self.state.plan_clear_requests.lock().await.remove(id);
        self.state.approval_txs.lock().await.remove(id);
        self.state.question_txs.lock().await.remove(id);
        self.state.steer_mailboxes.lock().await.remove(id);
        self.state.active_btw_sessions.lock().await.remove(id);
        self.state.reconnect_ui.lock().await.remove(id);
        self.state.turn_locks.remove(id).await;
        // Remove the on-disk session directory as well — list_sessions()
        // primarily serves disk summaries, so skipping this would keep the
        // deleted session visible in the session list.
        match tokio::task::spawn_blocking({
            let id = id.to_string();
            move || SessionStore::open_default().delete(&id)
        })
        .await
        {
            Ok(Ok(())) => {}
            // Transcript-only sessions legitimately have no journal directory.
            Ok(Err(error)) if error.to_string().contains("session not found") => {}
            Ok(Err(error)) => {
                return Err(format!("session {id}: disk delete failed ({error:#})"));
            }
            Err(error) => {
                return Err(format!(
                    "session {id}: disk delete worker failed ({error:?})"
                ));
            }
        }
        {
            let db = self.state.transcript.lock().await;
            // Archive the full session (messages + oversized tool results) to
            // `<config_dir>/trash/<id>.jsonl`, then purge DB rows. File
            // cleanup happens inside the archive call; leftovers are logged
            // but never fail the delete.
            if let Err(error) = kkagent_core::trash::archive_session_to_trash(
                &db,
                &kkagent_config::default_config_dir(),
                id,
            ) {
                if session.is_none() && error.to_string().contains("session not found") {
                    return Err("session not found".into());
                }
                tracing::warn!("session {id}: trash archival failed ({error}); keeping DB rows");
            }
        }
        if let Some(session) = session.as_ref() {
            fire_session_hook(
                &self.state,
                kkagent_mcp::HookEvent::SessionEnd,
                &session.id,
                &session.working_dir,
            )
            .await;
        }
        Ok(())
    }

    async fn post_message(
        &self,
        id: &str,
        text: &str,
        images: &[kkagent_rpc::HttpImageInput],
        task_id: Option<&str>,
    ) -> Result<serde_json::Value, String> {
        // Queue user message and run AgentLoop turn on shared ServerState.
        if text.trim().is_empty() && images.is_empty() {
            return Err("message text must not be empty".into());
        }
        ensure_session_loaded(&self.state, id).await?;
        // While a turn is running, deliver the input as a steer (mirrors the
        // native `session.steer` path and the WebUI's expectation that sending
        // mid-turn steers the agent). Previously this failed with
        // "busy with another turn", which the HTTP layer surfaced as a
        // misleading 404 and the message was lost.
        if task_id.is_none() && self.state.turn_locks.is_busy(id).await {
            let steer_images = images
                .iter()
                .map(|image| (image.media_type.clone(), image.data.clone()))
                .collect();
            let mailbox = {
                let mailboxes = self.state.steer_mailboxes.lock().await;
                mailboxes
                    .get(id)
                    .cloned()
                    .ok_or_else(|| format!("session not found: {id}"))?
            };
            if push_steer_tolerating_turn_start(
                &mailbox,
                &self.state.turn_locks,
                id,
                SteerInput {
                    text: text.to_string(),
                    images: steer_images,
                },
                TURN_PERMIT_GRACE,
            )
            .await
            .is_ok()
            {
                self.state.publish_rpc_event(Frame::Event {
                    event: "agent".into(),
                    scope: None,
                    data: serde_json::to_value(AgentEvent::SteerInput {
                        session_id: id.to_string(),
                        text: text.to_string(),
                        idempotency_key: None,
                    })
                    .unwrap_or_default(),
                });
                return Ok(serde_json::json!({
                    "ok": true,
                    "steered": true,
                    "session_id": id,
                }));
            }
            // Idle again (the turn finished while we raced admission):
            // fall through and start a fresh turn below.
        }
        // An interrupt completes asynchronously. Match the native RPC prompt
        // path and briefly wait for the cancelled turn to release ownership,
        // instead of rejecting a prompt submitted immediately after Stop.
        let turn_permit = self
            .state
            .turn_locks
            .try_acquire_with_grace(id, TURN_PERMIT_GRACE)
            .await?;
        if let Some(task_id) = task_id {
            self.state
                .durable_http
                .claim_turn(task_id)
                .map_err(|error| error.to_string())?;
        }
        let mut sessions = self.state.sessions.lock().await;
        let session = sessions
            .get_mut(id)
            .ok_or_else(|| "session not found".to_string())?;
        let n = prepare_http_user_message(session, text, images)?;
        drop(sessions);
        let state = self.state.clone();
        let sid = id.to_string();
        let durable_task_id = task_id.map(str::to_string);
        tokio::spawn(async move {
            let _turn_permit = turn_permit;
            let result = run_http_turn(state.clone(), &sid, durable_task_id.clone()).await;
            if let Some(task_id) = durable_task_id {
                match &result {
                    Ok(()) => {
                        if let Err(error) =
                            state.durable_http.finish_turn(&task_id, "completed", None)
                        {
                            tracing::error!("Failed to complete durable task {task_id}: {error}");
                        }
                    }
                    Err(error) => {
                        let _ = state.durable_http.finish_turn(
                            &task_id,
                            "failed",
                            Some(&error.to_string()),
                        );
                    }
                }
                publish_task_finished(&state, &sid, &task_id);
            }
            if let Err(e) = result {
                tracing::warn!("HTTP-triggered turn failed: {e}");
            }
        });
        Ok(serde_json::json!({"ok": true, "queued": true, "message_count": n}))
    }

    async fn fork_session(
        &self,
        id: &str,
        title: Option<String>,
        message_limit: Option<usize>,
    ) -> Result<serde_json::Value, String> {
        let mut params = serde_json::json!({"session_id": id});
        if let Some(title) = title {
            params["title"] = serde_json::json!(title);
        }
        if let Some(limit) = message_limit {
            params["message_limit"] = serde_json::json!(limit);
        }
        http_rpc(&self.state, "sessions.fork", params).await
    }

    async fn start_btw(&self, id: &str, question: &str) -> Result<serde_json::Value, String> {
        ensure_session_loaded(&self.state, id).await?;
        http_rpc(
            &self.state,
            "session.btw",
            serde_json::json!({"session_id": id, "text": question}),
        )
        .await
    }

    async fn cancel_btw(&self, id: &str) -> Result<serde_json::Value, String> {
        http_rpc(
            &self.state,
            "session.btw_cancel",
            serde_json::json!({"session_id": id}),
        )
        .await
    }

    async fn rename_session(&self, id: &str, title: &str) -> Result<serde_json::Value, String> {
        http_rpc(
            &self.state,
            "session.set_title",
            serde_json::json!({"session_id": id, "title": title}),
        )
        .await
    }

    async fn interrupt_session(&self, id: &str) -> Result<serde_json::Value, String> {
        http_rpc(
            &self.state,
            "session.interrupt",
            serde_json::json!({"session_id": id, "source": "http"}),
        )
        .await
    }

    async fn set_permission_mode(&self, id: &str, mode: &str) -> Result<serde_json::Value, String> {
        ensure_session_loaded(&self.state, id).await?;
        http_rpc(
            &self.state,
            "session.set_permission_mode",
            serde_json::json!({"session_id": id, "mode": mode}),
        )
        .await
    }

    async fn set_plan_mode(&self, id: &str, enabled: bool) -> Result<serde_json::Value, String> {
        ensure_session_loaded(&self.state, id).await?;
        http_rpc(
            &self.state,
            "session.set_plan_mode",
            serde_json::json!({"session_id": id, "enabled": enabled}),
        )
        .await
    }

    async fn set_model(&self, id: &str, model: &str) -> Result<serde_json::Value, String> {
        ensure_session_loaded(&self.state, id).await?;
        http_rpc(
            &self.state,
            "session.set_model",
            serde_json::json!({"session_id": id, "model": model}),
        )
        .await
    }

    async fn compact_session(
        &self,
        id: &str,
        instruction: Option<&str>,
    ) -> Result<serde_json::Value, String> {
        ensure_session_loaded(&self.state, id).await?;
        let mut params = serde_json::json!({"session_id": id});
        if let Some(instruction) = instruction.filter(|value| !value.trim().is_empty()) {
            params["instruction"] = serde_json::json!(instruction);
        }
        http_rpc(&self.state, "session.compact", params).await
    }

    async fn undo_session(&self, id: &str, count: usize) -> Result<serde_json::Value, String> {
        ensure_session_loaded(&self.state, id).await?;
        http_rpc(
            &self.state,
            "session.undo",
            serde_json::json!({"session_id": id, "count": count}),
        )
        .await
    }

    async fn restore_session(
        &self,
        id: &str,
        turn_index: usize,
    ) -> Result<serde_json::Value, String> {
        ensure_session_loaded(&self.state, id).await?;
        http_rpc(
            &self.state,
            "session.restore",
            serde_json::json!({"session_id": id, "turn_index": turn_index}),
        )
        .await
    }

    async fn archive_session(&self, id: &str, archived: bool) -> Result<serde_json::Value, String> {
        http_rpc(
            &self.state,
            "sessions.archive",
            serde_json::json!({"session_id": id, "archived": archived}),
        )
        .await
    }

    async fn list_tools(&self) -> serde_json::Value {
        let mut reg = ToolRegistry::new();
        kkagent_tools::register_builtin_tools(&mut reg);
        let names: Vec<_> = reg
            .tool_definitions()
            .iter()
            .map(|t| serde_json::json!({"name": t.name, "description": t.description}))
            .collect();
        serde_json::json!({"tools": names})
    }

    async fn list_tasks(&self) -> serde_json::Value {
        let all = self.state.subagents.list_all().await;
        let tasks: Vec<_> = all
            .into_iter()
            .map(|t| {
                serde_json::json!({
                    "task_id": t.agent_id,
                    "description": t.description,
                    "status": t.status,
                })
            })
            .collect();
        let turns = self
            .state
            .durable_http
            .list_turns(200)
            .unwrap_or_default()
            .into_iter()
            .map(|turn| {
                serde_json::json!({
                    "task_id": turn.task_id,
                    "session_id": turn.session_id,
                    "description": "agent turn",
                    "status": turn.state,
                    "attempts": turn.attempts,
                    "updated_at": turn.updated_at,
                    "error": turn.error,
                    "kind": "turn",
                })
            })
            .collect::<Vec<_>>();
        serde_json::json!({"tasks": tasks, "turns": turns})
    }

    async fn list_skills(&self) -> serde_json::Value {
        let list = self.state.skills.list().await;
        let mut items = Vec::new();
        for e in list {
            let enabled = self.state.skills.is_enabled(&e.name).await;
            items.push(serde_json::json!({
                "name": e.name,
                "description": e.description,
                "enabled": enabled,
            }));
        }
        serde_json::json!({"skills": items})
    }

    async fn list_models(&self) -> serde_json::Value {
        let mut models: Vec<_> = self
            .state
            .config()
            .models
            .iter()
            .map(|(alias, m)| {
                serde_json::json!({
                    "alias": alias,
                    "model": m.model,
                    "provider": m.provider,
                    "max_context_size": m.max_context_size,
                })
            })
            .collect();
        for e in kkagent_llm::builtin_catalog() {
            models.push(serde_json::json!({
                "id": e.id,
                "provider": e.provider,
                "context_window": e.context_window,
                "responses_api": e.responses_api,
            }));
        }
        models.extend(self.state.acp_model_entries().await);
        serde_json::json!({"models": models})
    }

    async fn get_config(&self) -> serde_json::Value {
        serde_json::json!({
            "default_model": self.state.config().default_model,
            "default_permission_mode": self.state.config().effective_permission_mode(),
            "config_dir": kkagent_config::default_config_dir().display().to_string(),
            "mcp_servers": self.state.config().mcp_servers.len(),
            "sandbox": self.state.sandbox_snapshot().mode_name(),
        })
    }

    async fn approve(
        &self,
        id: &str,
        decision: &str,
        feedback: Option<String>,
        selected_label: Option<String>,
        scope: Option<String>,
    ) -> Result<serde_json::Value, String> {
        let dec = match decision {
            "approved" | "approve" | "allow" => kkagent_protocol::ApprovalDecision::Approved,
            "rejected" | "reject" | "deny" => kkagent_protocol::ApprovalDecision::Rejected,
            _ => kkagent_protocol::ApprovalDecision::Cancelled,
        };
        let scope = match scope.as_deref().map(str::trim) {
            Some("session") => Some(kkagent_protocol::ApprovalScope::Session),
            Some("always") => Some(kkagent_protocol::ApprovalScope::Always),
            Some("turn") => Some(kkagent_protocol::ApprovalScope::Turn),
            _ => None,
        };
        let resp = kkagent_protocol::ApprovalResponse {
            approval_id: id.to_string(),
            decision: dec,
            scope,
            feedback,
            selected_label,
        };
        // Deliver to the one session that is waiting on this approval. An id
        // nobody waits on (answered, timed out, interrupted, never issued) is
        // an error, not a silent success.
        let mut pending = self.state.pending_tool_approvals.lock().await;
        let session_id = pending
            .iter()
            .find(|(_, request)| request.approval_id == id)
            .map(|(session_id, _)| session_id.clone())
            .ok_or_else(|| format!("approval {id} {}", kkagent_protocol::APPROVAL_NOT_PENDING))?;
        let tx = self
            .state
            .approval_txs
            .lock()
            .await
            .get(&session_id)
            .cloned()
            .ok_or_else(|| format!("no approval channel for session {session_id}: not found"))?;
        tx.try_send(resp)
            .map_err(|error| format!("failed to deliver approval response: {error}"))?;
        pending.remove(&session_id);
        Ok(serde_json::json!({
            "ok": true,
            "approval_id": id,
            "session_id": session_id,
        }))
    }

    fn note_http_activity(&self) {
        self.state.note_http_activity();
    }

    fn ws_connection_changed(&self, opened: bool) {
        if opened {
            self.state.http_ws_clients.fetch_add(1, Ordering::SeqCst);
        } else {
            let _ = self.state.http_ws_clients.try_update(
                Ordering::SeqCst,
                Ordering::SeqCst,
                |count| count.checked_sub(1),
            );
        }
        self.state.note_http_activity();
    }

    async fn plugin_rpc(
        &self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        const ALLOWED: &[&str] = &[
            "plugins.list",
            "plugins.install",
            "plugins.update",
            "plugins.enable",
            "plugins.disable",
            "plugins.remove",
            "plugins.marketplaces.list",
            "plugins.marketplaces.add",
            "plugins.marketplaces.remove",
            "plugins.marketplace",
        ];
        if !ALLOWED.contains(&method) {
            return Err(format!("unsupported plugin method: {method}"));
        }
        http_rpc(&self.state, method, params).await
    }

    async fn cancel_turn(
        &self,
        task_id: &str,
        cancel_background: bool,
    ) -> Result<serde_json::Value, String> {
        let turn = self
            .state
            .durable_http
            .get_turn(task_id)
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "task not found".to_string())?;
        let cancelled = self
            .state
            .durable_http
            .cancel_turn(task_id)
            .map_err(|error| error.to_string())?;
        if let Some(flag) = self
            .state
            .interrupt_flags
            .lock()
            .await
            .get(&turn.session_id)
            .cloned()
        {
            flag.store(true, std::sync::atomic::Ordering::SeqCst);
        }
        if let Some(slot) = self
            .state
            .interrupt_sources
            .lock()
            .await
            .get(&turn.session_id)
        {
            if let Ok(mut guard) = slot.lock() {
                *guard = Some("task-cancel".into());
            }
        }
        if let Some(handle) = self
            .state
            .abort_registry
            .lock()
            .await
            .remove(&turn.session_id)
        {
            handle.abort();
        }
        self.state
            .clear_pending_tool_approval(&turn.session_id, None)
            .await;
        self.state
            .clear_pending_question(&turn.session_id, None)
            .await;
        // The request returns once the cancellation is real, not merely
        // requested: the turn has released the session, and the background
        // commands that were asked to stop have been seen stopping.
        let turn_stopped = wait_for_turn_to_stop(
            &self.state,
            &turn.session_id,
            Duration::from_millis(HTTP_CANCEL_WAIT_MS),
        )
        .await;
        let background = if cancel_background {
            self.state
                .bash_shells
                .cancel_session_and_wait(
                    &turn.session_id,
                    Duration::from_millis(HTTP_CANCEL_WAIT_MS),
                )
                .await
                .as_json()
        } else {
            let running: Vec<String> = self
                .state
                .bash_shells
                .list_running_for_session(&turn.session_id)
                .await
                .into_iter()
                .map(|job| job.id)
                .collect();
            serde_json::json!({"requested": [], "stopped": [], "still_running": running})
        };
        Ok(serde_json::json!({
            "ok": true,
            "task_id": cancelled.task_id,
            "session_id": cancelled.session_id,
            "state": cancelled.state,
            "turn_stopped": turn_stopped,
            "cancel_background": cancel_background,
            "background": background,
        }))
    }

    async fn fs_resolve(
        &self,
        path: &str,
        for_write: bool,
    ) -> Result<PathBuf, kkagent_rpc::FsError> {
        resolve_http_fs_path(self.state.config().as_ref(), path, for_write)
    }

    async fn reload_config(&self) -> Result<serde_json::Value, String> {
        reload_server_config_from_disk(self.state.clone())
            .await
            .map_err(|(_, message)| message)
    }

    async fn search(&self, query: &str) -> serde_json::Value {
        let db = self.state.transcript.lock().await;
        match db.search_messages(query, 100, None, None, None, None) {
            Ok(hits) => serde_json::json!({
                "query": query,
                "hits": hits,
                "source": "fts",
            }),
            Err(error) => {
                tracing::warn!("FTS search failed, falling back to memory: {error}");
                drop(db);
                let needle = query.to_lowercase();
                let sessions = self.state.sessions.lock().await;
                let mut hits = Vec::new();
                for session in sessions.values() {
                    for (index, message) in session.messages.iter().enumerate() {
                        for part in &message.content {
                            let text = match part {
                                ChatContent::Text { text }
                                | ChatContent::Thinking { thinking: text } => text,
                                ChatContent::ToolResult { content, .. } => content,
                                ChatContent::ToolUse { .. }
                                | ChatContent::Image { .. }
                                | ChatContent::Video { .. } => continue,
                            };
                            if text.to_lowercase().contains(&needle) {
                                hits.push(serde_json::json!({
                                    "session_id": session.id,
                                    "message_index": index,
                                    "role": message.role,
                                    "preview": text.chars().take(240).collect::<String>(),
                                }));
                                if hits.len() == 100 {
                                    break;
                                }
                            }
                        }
                    }
                }
                serde_json::json!({"query": query, "hits": hits, "source": "memory"})
            }
        }
    }

    async fn workspace_info(&self) -> serde_json::Value {
        serde_json::json!({
            "cwd": std::env::current_dir().map(|p| p.display().to_string()).unwrap_or_else(|_| ".".into()),
            "sessions": self.state.sessions.lock().await.len(),
        })
    }

    async fn list_questions(&self) -> serde_json::Value {
        let questions = self.state.pending_questions.lock().await;
        serde_json::json!({"questions": questions.values().cloned().collect::<Vec<_>>()})
    }

    async fn answer_question(
        &self,
        id: &str,
        response: serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        let pending = self
            .state
            .pending_questions
            .lock()
            .await
            .remove(id)
            .ok_or_else(|| "question not found".to_string())?;
        let session_id = pending
            .get("session_id")
            .and_then(|value| value.as_str())
            .ok_or_else(|| "pending question has no session".to_string())?;
        let question_response = kkagent_protocol::QuestionResponse {
            question_id: id.to_string(),
            selected_option_ids: response
                .get("selected_option_ids")
                .or_else(|| response.get("selectedOptionIds"))
                .and_then(|value| value.as_array())
                .map(|values| {
                    values
                        .iter()
                        .filter_map(|value| value.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default(),
            free_text: response
                .get("free_text")
                .or_else(|| response.get("freeText"))
                .and_then(|value| value.as_str())
                .map(str::to_string),
            cancelled: response
                .get("cancelled")
                .and_then(|value| value.as_bool())
                .unwrap_or(false),
        };
        let senders = self.state.question_txs.lock().await;
        let sender = senders
            .get(session_id)
            .ok_or_else(|| "session question channel not found".to_string())?;
        sender
            .try_send(question_response)
            .map_err(|e| e.to_string())?;
        Ok(serde_json::json!({"ok": true, "question_id": id}))
    }

    async fn health(&self) -> serde_json::Value {
        let persistence_responding = self.state.transcript.lock().await.list_sessions(1).is_ok();
        let task_persistence_responding = self.state.durable_http.list_turns(1).is_ok();
        let sandbox = self.state.sandbox_snapshot();
        serde_json::json!({
            "status": "ok",
            "uptime_seconds": self.state.started_at.elapsed().as_secs(),
            "persistence": {
                "durable": self.state.persistence_durable,
                "responding": persistence_responding,
                "tasks_responding": task_persistence_responding,
                "error": self.state.persistence_error,
            },
            "sessions": self.state.sessions.lock().await.len(),
            "mcp_servers": self.state.config().mcp_servers.len(),
            "sandbox": {
                "mode": sandbox.mode_name(),
                "network": sandbox.network,
                "session_override": session_override_json(&sandbox),
            },
        })
    }

    async fn readiness(&self) -> Result<serde_json::Value, String> {
        if !self.state.persistence_durable {
            return Err(self
                .state
                .persistence_error
                .clone()
                .unwrap_or_else(|| "transcript persistence is not durable".into()));
        }
        self.state
            .transcript
            .lock()
            .await
            .list_sessions(1)
            .map_err(|error| format!("transcript persistence unavailable: {error}"))?;
        self.state
            .durable_http
            .list_turns(1)
            .map_err(|error| format!("task persistence unavailable: {error}"))?;
        Ok(serde_json::json!({
            "status": "ready",
            "persistence": "durable",
        }))
    }
}

fn prepare_http_user_message(
    session: &mut Session,
    text: &str,
    images: &[kkagent_rpc::HttpImageInput],
) -> Result<usize, String> {
    // `session.interrupt` sets a cooperative flag shared with the in-flight
    // turn. That flag belongs to the old turn and must never poison the next
    // one (notably after changing models in the WebUI).
    session.clear_interrupt();
    session
        .add_user_message_with_images(
            text.to_string(),
            images
                .iter()
                .map(|image| (image.media_type.clone(), image.data.clone()))
                .collect(),
        )
        .map_err(|error| format!("invalid image input: {error}"))?;
    Ok(session.messages.len())
}

/// The directories the file API may touch: the configured
/// `trusted_workspaces`, or the server's own directory when none is
/// configured. A configured entry that cannot be resolved (it does not exist,
/// or cannot be read) is left out and logged instead of failing the whole API;
/// it cannot contain anything to serve anyway, and the entries that do resolve
/// stay usable. If none resolves, nothing is trusted — the list does *not* fall
/// back to the server's own directory, which would widen what was configured.
fn trusted_http_roots(config: &AppConfig) -> Result<Vec<PathBuf>, String> {
    let configured = if config.trusted_workspaces.is_empty() {
        vec![std::env::current_dir().map_err(|e| e.to_string())?]
    } else {
        config
            .trusted_workspaces
            .iter()
            .map(PathBuf::from)
            .collect()
    };
    Ok(configured
        .into_iter()
        .filter_map(|root| match std::fs::canonicalize(&root) {
            Ok(resolved) => Some(resolved),
            Err(error) => {
                tracing::warn!("ignoring trusted workspace {}: {error}", root.display());
                None
            }
        })
        .collect())
}

/// Where a path that does not exist (yet) would land: its deepest existing
/// ancestor with symlinks resolved, plus the rest as written. `None` when the
/// missing part climbs with `..` (it could end up anywhere).
fn resolve_missing_path(candidate: &Path) -> Result<Option<PathBuf>, kkagent_rpc::FsError> {
    use kkagent_rpc::FsError;
    let mut ancestor = candidate;
    while !ancestor.exists() {
        ancestor = ancestor.parent().ok_or_else(|| {
            FsError::bad_request(format!("cannot resolve parent of {}", candidate.display()))
        })?;
    }
    let canonical_ancestor = std::fs::canonicalize(ancestor).map_err(|e| {
        FsError::new(
            FsError::from_io(&e).kind,
            format!("cannot resolve {}: {e}", ancestor.display()),
        )
    })?;
    let suffix = candidate
        .strip_prefix(ancestor)
        .map_err(|e| FsError::bad_request(e.to_string()))?;
    if suffix
        .components()
        .any(|component| matches!(component, std::path::Component::ParentDir))
    {
        return Ok(None);
    }
    Ok(Some(canonical_ancestor.join(suffix)))
}

/// The absolute path behind a client path of the file API, or why it is
/// refused: outside the trusted workspaces is `Forbidden` (also for paths that
/// do not exist, so probing cannot map the file system), a trusted path with
/// nothing behind it is `NotFound`.
fn resolve_http_fs_path(
    config: &AppConfig,
    raw: &str,
    for_write: bool,
) -> Result<PathBuf, kkagent_rpc::FsError> {
    use kkagent_rpc::FsError;
    if raw.trim().is_empty() {
        return Err(FsError::bad_request("path must not be empty"));
    }
    let roots = trusted_http_roots(config).map_err(FsError::bad_request)?;
    let candidate = {
        let path = PathBuf::from(raw);
        if path.is_absolute() {
            path
        } else {
            std::env::current_dir()
                .map_err(|e| FsError::from_io(&e))?
                .join(path)
        }
    };
    let outside = |candidate: &Path| {
        FsError::forbidden(format!(
            "path {} is outside trusted workspaces",
            candidate.display()
        ))
    };

    let resolved = if candidate.exists() || !for_write {
        match std::fs::canonicalize(&candidate) {
            Ok(resolved) => resolved,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                // Judge the missing path by where it would be, through the
                // symlinks of the part that does exist.
                let Some(would_be) = resolve_missing_path(&candidate)? else {
                    return Err(outside(&candidate));
                };
                if !roots.iter().any(|root| would_be.starts_with(root)) {
                    return Err(outside(&candidate));
                }
                return Err(FsError::not_found(format!(
                    "{} does not exist",
                    candidate.display()
                )));
            }
            Err(error) => {
                return Err(FsError::new(
                    FsError::from_io(&error).kind,
                    format!("cannot resolve {}: {error}", candidate.display()),
                ));
            }
        }
    } else {
        match resolve_missing_path(&candidate)? {
            Some(resolved) => resolved,
            None => return Err(outside(&candidate)),
        }
    };

    if roots.iter().any(|root| resolved.starts_with(root)) {
        Ok(resolved)
    } else {
        Err(outside(&candidate))
    }
}

async fn build_turn_tool_registry(
    state: &Arc<ServerState>,
    event_tx: mpsc::Sender<AgentEvent>,
    todos: Vec<kkagent_protocol::TodoItemEvent>,
    session_id: &str,
    working_dir: &std::path::Path,
) -> ToolRegistry {
    build_turn_tools(state, event_tx, todos, session_id, working_dir)
        .await
        .0
}

/// What `GET /health` tells a client about per-session sandbox overrides:
/// whether they can be used at all and how far (the ceiling).
fn session_override_json(policy: &kkagent_tools::sandbox::SandboxPolicy) -> serde_json::Value {
    match policy.session_ceiling.as_ref() {
        Some(ceiling) => serde_json::json!({
            "enabled": policy.mode == kkagent_tools::sandbox::SandboxMode::Workspace,
            "allow_network": ceiling.allow_network,
            "read_roots": ceiling.read_roots,
            "write_roots": ceiling.write_roots,
        }),
        None => serde_json::json!({"enabled": false}),
    }
}

/// The per-turn tool registry plus the permission policy of the session's
/// host-injected tools that actually made it into the registry.
async fn build_turn_tools(
    state: &Arc<ServerState>,
    event_tx: mpsc::Sender<AgentEvent>,
    todos: Vec<kkagent_protocol::TodoItemEvent>,
    session_id: &str,
    working_dir: &std::path::Path,
) -> (ToolRegistry, Vec<kkagent_core::permission::HostToolPolicy>) {
    // MCP discovery starts in the background so the TUI can paint immediately.
    // Synchronize only when a turn actually needs its final tool registry.
    state.mcp.wait_until_initialized().await;
    let mut tools = ToolRegistry::new();
    // Strict role ceiling: applied to the empty registry so that built-ins,
    // MCP bridging, plugin overrides, delegation and host tools are all
    // filtered at the point of registration.
    let role = state.session_role(session_id).await;
    let load_plugins = role.extensions.load_plugins;
    let tool_allowlist = role.tool_allowlist.clone();
    if let Some(allowlist) = &tool_allowlist {
        tools.set_allowlist(allowlist);
    }
    // Host review of tool calls: one gate on this registry, handed on to every
    // subagent through the launch closure below.
    let tool_gate = {
        let channel: Arc<dyn kkagent_core::host_channel::HostChannel> = state.host_channel.clone();
        kkagent_core::tool_review::HostToolGate::for_session(
            &channel,
            role.tool_review.as_ref(),
            &role.host_tools,
        )
    };
    if let Some(gate) = &tool_gate {
        tools.set_gate(gate.clone());
    }
    kkagent_tools::register_builtin_tools(&mut tools);
    // `GenerateImage` opt-in resolution: global `[services.image_gen]`
    // enables the tool everywhere; a trusted workspace's
    // `.kk/config.toml` `[services.image_gen]` overrides it for this project
    // only. Untrusted workspaces never load the project overlay (fail
    // closed); per-turn resolution means different sessions (different
    // working dirs) on this server never see each other's opt-in.
    let effective_image_gen = {
        let global = state
            .config()
            .services
            .as_ref()
            .and_then(|s| s.image_gen.clone());
        let project = if kkagent_core::is_workspace_trusted(&state.config(), working_dir) {
            match kkagent_config::load_project_config(working_dir) {
                Ok(Some(project)) => project.services.and_then(|s| s.image_gen).or(global),
                Ok(None) => global,
                Err(error) => {
                    tracing::warn!(
                        %error,
                        workspace = %working_dir.display(),
                        "failed to load <workspace>/.kk/config.toml; ignoring project overrides"
                    );
                    global
                }
            }
        } else {
            tracing::debug!(
                workspace = %working_dir.display(),
                "workspace not trusted; ignoring <workspace>/.kk/config.toml"
            );
            None
        };
        project
    };
    if let Some(config) = effective_image_gen {
        match kkagent_tools::builtin::GenerateImageTool::new(config) {
            Ok(tool) => tools.register(Arc::new(tool)),
            Err(error) => {
                tracing::warn!(%error, "GenerateImage config invalid; tool not registered")
            }
        }
    }
    tools.register(Arc::new(kkagent_tools::builtin::TodoListTool::with_items(
        todos,
    )));
    let background_config = state.config().background.clone();
    let auto_background_on_timeout = background_config
        .as_ref()
        .and_then(|background| background.bash_auto_background_on_timeout)
        .unwrap_or(true);
    let default_timeout_s = background_config
        .as_ref()
        .and_then(|background| background.bash_task_timeout_s)
        // `0` is not a meaningful timeout (would kill instantly); treat as unset.
        .filter(|seconds| *seconds > 0)
        .unwrap_or(kkagent_tools::builtin::bash::DEFAULT_TIMEOUT_S);
    let session_sandbox = state.session_sandbox_policy(session_id).await;
    let launch_sandbox = session_sandbox.clone();
    tools.register(Arc::new(kkagent_tools::builtin::BashTool::new(
        state.bash_shells.clone(),
        kkagent_tools::builtin::BashOptions {
            auto_background_on_timeout,
            sandbox: session_sandbox,
            default_timeout_s,
            toolchain: state.config().toolchain.clone(),
            kaos: {
                let cfg = state.config();
                let remote = kkagent_kaos::RemoteConfig {
                    enabled: cfg.remote.enabled,
                    host: cfg.remote.host.clone(),
                    port: cfg.remote.port,
                    user: cfg.remote.user.clone(),
                    identity_file: cfg.remote.identity_file.clone(),
                    remote_cwd: cfg.remote.remote_cwd.clone(),
                };
                kkagent_kaos::environment_from_remote(
                    Some(&remote),
                    std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
                )
            },
        },
    )));
    // Plugin-contributed MCP servers (`plugin-<id>:<server>`) are left out for
    // sessions that switched plugins off.
    kkagent_mcp::register_mcp_tools_where(&mut tools, &state.mcp, |server| {
        load_plugins || !kkagent_mcp::is_plugin_mcp_server(server)
    })
    .await;
    // MCP servers the client attached to this session (`mcpServers`).
    let session_mcp = state.session_mcp.lock().await.get(session_id).cloned();
    if let Some(manager) = session_mcp {
        manager.wait_until_initialized().await;
        kkagent_mcp::register_mcp_tools(&mut tools, &manager).await;
    }

    let subagents = state.subagents.clone();
    let config = state.config();
    let max_depth = config.subagent.effective_max_depth();
    let launch_web = state.web_for_role(&role).await;
    let launch_load_instructions = role.extensions.load_project_instructions;
    // `/add-dir` grants follow delegated work: the child runs under the same
    // path policy as the session that launched it (whole subtree, like the
    // tool ceiling and the instruction switch above).
    let launch_extra_dirs: Vec<String> = {
        let from_session = state
            .sessions
            .lock()
            .await
            .get(session_id)
            .map(|session| session.extra_dirs());
        let dirs = match from_session {
            Some(dirs) => dirs,
            None => state
                .extra_dirs
                .lock()
                .await
                .get(session_id)
                .map(|handle| handle.read().unwrap_or_else(|e| e.into_inner()).clone())
                .unwrap_or_default(),
        };
        dirs.into_iter()
            .map(|dir| dir.to_string_lossy().into_owned())
            .collect()
    };
    // Plugin-contributed external subagent types (e.g. Cursor CLI over ACP).
    // Qualified names are `<plugin>.<name>`; the launch closure dispatches on
    // them before falling through to the built-in in-process agent loop.
    let external_subagents = if load_plugins {
        state.plugins.external_subagents().await
    } else {
        Arc::new((Vec::new(), Vec::new()))
    };
    for conflict in &external_subagents.1 {
        tracing::warn!(
            "external subagent type `{conflict}` declared by multiple plugins; first wins"
        );
    }
    // Under a strict tool allowlist, external ACP agents (which bring their
    // own tools) are not offered at all; internal plugin subagents remain
    // available because they run through the allowlist-bound registry.
    let external_profiles: Vec<(String, kkagent_core::plugin::PluginSubagentSpec)> =
        external_subagents
            .0
            .iter()
            .filter(|(_, spec)| {
                (tool_allowlist.is_none() && tool_gate.is_none()) || spec.transport != "acp"
            })
            .cloned()
            .collect();
    let external_map: std::collections::HashMap<String, kkagent_core::plugin::PluginSubagentSpec> =
        external_profiles.iter().cloned().collect();
    // Self-referential launch slot: internal plugin subagents with
    // `allowDelegation: true` re-enter this same closure for nested spawns,
    // so depth stamping and profile dispatch stay uniform at any nesting.
    let launch_slot: Arc<std::sync::OnceLock<kkagent_tools::builtin::task::SubagentLaunchFn>> =
        Arc::new(std::sync::OnceLock::new());
    let launch_slot_for_closure = launch_slot.clone();
    let launch_allowlist = tool_allowlist.clone();
    let launch_gate = tool_gate.clone().map(kkagent_protocol::ToolGateHandle);
    let launch: kkagent_tools::builtin::task::SubagentLaunchFn =
        Arc::new(move |mut sub_config, interrupt| {
            // Delegation can never widen the tool surface: every launch (root,
            // nested, resumed) carries the launching session's ceiling.
            sub_config.tool_allowlist = kkagent_protocol::ToolAllowlist::narrow(
                sub_config.tool_allowlist.as_ref(),
                launch_allowlist.as_ref(),
            );
            // The host's review follows delegated work too.
            sub_config.tool_gate = launch_gate.clone();
            // Likewise a session that switched project instructions off never
            // gets them back through a subagent.
            sub_config.load_project_instructions &= launch_load_instructions;
            // `/add-dir` grants reach the whole delegated subtree.
            for dir in &launch_extra_dirs {
                if !sub_config.extra_dirs.contains(dir) {
                    sub_config.extra_dirs.push(dir.clone());
                }
            }
            let manager = subagents.clone();
            let app_config = config.clone();
            let web = launch_web.clone();
            let agent_id = sub_config.agent_id.clone();
            // Every launch path below (external plugin, built-in profile) runs
            // its own agent loop and reports steps back through this handle, so
            // `TaskOutput` shows live progress instead of `turns_used: 0`
            // (issues/subagent_issues.md #9). The handle is stamped with the
            // sequence of the run being launched here — this closure runs right
            // after its `spawn` / `resume`, and every report it carries is
            // checked against that sequence, so a run that was stopped and
            // resumed over can no longer touch its successor.
            let progress = sub_config.progress.clone().unwrap_or_else(|| {
                kkagent_protocol::subagent::SubagentProgressHandle::new(
                    manager.clone(),
                    agent_id.clone(),
                )
            });
            sub_config.progress = Some(progress.clone());
            // Nested-launch handle: the slot is filled right after this
            // closure is constructed, before any agent can run.
            let launch_self = launch_slot_for_closure.get().cloned().unwrap_or_else(|| {
                Arc::new(|_cfg: kkagent_protocol::subagent::SubagentConfig, _interrupt| {})
            });
            // External dispatch: profiles like `kk-cursor.cursor` run through
            // the plugin-declared transport instead of the internal loop.
            if let Some(profile) = sub_config.profile.clone() {
                if let Some(spec) = external_map.get(profile.as_str()) {
                    let spec = spec.clone();
                    let mirror = Some(SubagentMirrorContext {
                        parent_session_id: sub_config.parent_session_id.clone().unwrap_or_default(),
                        parent_tool_call_id: sub_config
                            .parent_tool_call_id
                            .clone()
                            .unwrap_or_default(),
                        parent_event_tx: event_tx.clone(),
                    });
                    let run_ctx = kkagent_core::external_subagent::ExternalRunContext {
                        app_config: app_config.clone(),
                        web: web.clone(),
                        permission_mode: kkagent_protocol::PermissionMode::Auto,
                        interrupt: Some(interrupt.clone()),
                        launch: Some(launch_self),
                        sandbox: Some(launch_sandbox.clone()),
                    };
                    let ext_agent_id = agent_id.clone();
                    let ext_progress = progress.clone();
                    let join = tokio::spawn(async move {
                        tracing::info!(
                            "Plugin subagent {ext_agent_id} starting via {} ({})",
                            spec.transport,
                            sub_config.description
                        );
                        match kkagent_core::external_subagent::run_external_subagent(
                            &spec, sub_config, mirror, run_ctx,
                        )
                        .await
                        {
                            Ok(result) => ext_progress.complete(result).await,
                            Err(error) => {
                                // A deliberate stop is not a failure: the
                                // abort skips the runtime's exit path, so the
                                // cancelled state has to be recorded here.
                                if error.to_string().contains("cancelled") {
                                    ext_progress.mark_cancelled(Some(error.to_string())).await;
                                } else {
                                    ext_progress.fail(error.to_string()).await;
                                }
                            }
                        }
                    });
                    let abort = join.abort_handle();
                    tokio::spawn(async move {
                        progress.set_abort_handle(abort).await;
                    });
                    return;
                }
            }
            // Depth budget, layer 2 (root launch stamp): root-launched
            // subagents (depth 0 from the Agent tool) start at depth 1;
            // reject loudly if that already exceeds the configured cap
            // (e.g. max_depth = 0 pre-clamp). Nested re-entries (internal
            // plugin subagents with allowDelegation) arrive pre-stamped by
            // their delegating runtime and skip this layer.
            if sub_config.depth == 0 {
                if let Err(reason) = stamp_child_depth(&mut sub_config, 0, max_depth) {
                    tracing::warn!("Rejected root subagent {agent_id}: {reason}");
                    tokio::spawn(async move {
                        progress.fail(reason).await;
                    });
                    return;
                }
            }
            let mirror = match (
                sub_config.parent_session_id.clone(),
                sub_config.parent_tool_call_id.clone(),
            ) {
                (Some(parent_session_id), Some(parent_tool_call_id)) => {
                    Some(SubagentMirrorContext {
                        parent_session_id,
                        parent_tool_call_id,
                        parent_event_tx: event_tx.clone(),
                    })
                }
                _ => None,
            };
            let abort_progress = progress.clone();
            let subagent_sandbox = launch_sandbox.clone();
            let join = tokio::spawn(async move {
                tracing::info!("Subagent {} starting: {}", agent_id, sub_config.description);
                match kkagent_core::run_subagent_mirrored_with_sandbox(
                    app_config,
                    web,
                    sub_config,
                    PermissionMode::Auto,
                    mirror,
                    Some(interrupt),
                    Some(subagent_sandbox),
                )
                .await
                {
                    Ok(result) => {
                        tracing::info!("Subagent {} complete ({} chars)", agent_id, result.len());
                        progress.complete(result).await;
                    }
                    Err(error) if error.to_string().contains("cancelled") => {
                        tracing::info!("Subagent {} cancelled", agent_id);
                        progress.mark_cancelled(Some(error.to_string())).await;
                    }
                    Err(error) => {
                        tracing::error!("Subagent {} failed: {}", agent_id, error);
                        progress.fail(error.to_string()).await;
                    }
                }
            });
            let abort = join.abort_handle();
            tokio::spawn(async move {
                abort_progress.set_abort_handle(abort).await;
            });
        });
    // Fill the self-reference slot now that the closure exists (before any
    // subagent can run — registration happens synchronously below).
    let _ = launch_slot.set(launch.clone());
    kkagent_tools::register_subagent_tools(
        &mut tools,
        state.subagents.clone(),
        launch,
        None,
        state.config().tools.clone(),
        external_profiles
            .iter()
            .map(|(name, spec)| (name.clone(), spec.description.clone()))
            .collect(),
    );
    tools.register(Arc::new(
        kkagent_tools::builtin::TaskOutputTool::with_bash_shells(
            state.subagents.clone(),
            state.bash_shells.clone(),
        ),
    ));
    let goal_mgr = state.goal_for(session_id).await;
    tools.register(Arc::new(
        kkagent_tools::builtin::GoalTool::new(goal_mgr)
            .with_judge_enabled(state.config().goal.judge_enabled),
    ));
    tools.register(Arc::new(kkagent_tools::builtin::SkillTool::new(
        state.skills.clone(),
    )));
    if let Some(web) = kkagent_tools::builtin::WebTool::try_new(state.web_for_role(&role).await) {
        tools.register(Arc::new(web));
    } else {
        tracing::debug!("Web tool not registered: client construction failed");
    }
    tools.register(Arc::new(kkagent_tools::builtin::CronTool::new(
        state.cron.clone(),
    )));

    // Plugin overrides run LAST: built-ins and MCP-bridged tools are all
    // registered above, so re-binding cannot be clobbered by later registers.
    let overrides = if load_plugins {
        state.plugins.tool_overrides().await
    } else {
        Vec::new()
    };
    if !overrides.is_empty() {
        let policy = state.config().plugins.clone();
        let skipped = kkagent_core::plugin_overrides::apply_plugin_tool_overrides(
            &mut tools,
            &overrides,
            &state.plugins,
            &policy,
        )
        .await;
        for (builtin, reason) in skipped {
            tracing::warn!(tool = %builtin, %reason, "plugin tool override skipped");
        }
    }

    // Host tools go in last and never replace anything: a host cannot shadow a
    // built-in or plugin-overridden tool, and the allowlist filters them like
    // every other insertion.
    let mut host_policies = Vec::new();
    if !role.host_tools.is_empty() {
        let channel: Arc<dyn kkagent_core::host_channel::HostChannel> = state.host_channel.clone();
        let (policies, refused) =
            kkagent_core::host_tool::register_host_tools(&mut tools, &role.host_tools, &channel);
        for error in refused {
            tracing::warn!(session = session_id, "host tool not registered: {error}");
        }
        host_policies = policies;
    }
    (tools, host_policies)
}

impl ServerState {
    /// The host's event log, once the connected host advertised `store.events`.
    fn host_event_store(&self) -> Option<&Arc<dyn kkagent_core::storage::EventStore>> {
        if self.host_events_enabled.load(Ordering::SeqCst) {
            self.event_store.as_ref()
        } else {
            None
        }
    }

    fn host_capabilities(&self) -> kkagent_protocol::host::HostCapabilities {
        self.host_capabilities
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }
}

/// Disconnect every server of a session-scoped MCP manager.
async fn stop_mcp_manager(manager: &McpManager) {
    for name in manager.configured_names() {
        manager.disconnect(&name).await;
    }
}

impl ServerState {
    /// Stop the MCP servers a session carried (session closed or deleted).
    async fn drop_session_mcp(&self, session_id: &str) {
        let manager = self.session_mcp.lock().await.remove(session_id);
        if let Some(manager) = manager {
            stop_mcp_manager(&manager).await;
        }
    }
}

/// Tool names kkagent registers itself. A host tool may not reuse any of them
/// (registration additionally refuses every name already taken at runtime).
fn builtin_tool_names() -> Vec<String> {
    let mut scratch = ToolRegistry::new();
    kkagent_tools::register_builtin_tools(&mut scratch);
    let mut names: Vec<String> = scratch
        .tool_definitions()
        .into_iter()
        .map(|definition| definition.name)
        .collect();
    // Registered per turn rather than by `register_builtin_tools`.
    names.extend(
        [
            "Agent",
            "AskUserQuestion",
            "Bash",
            "Cron",
            "EnterPlanMode",
            "ExitPlanMode",
            "GenerateImage",
            "Goal",
            "SelectTools",
            "Skill",
            "TaskOutput",
            "TodoList",
            "Web",
            "WritePlan",
        ]
        .map(String::from),
    );
    names.sort();
    names.dedup();
    names
}

/// Streaming text deltas and heartbeats are not worth a host round trip each;
/// every other event is part of the durable log.
fn is_durable_event(event: &AgentEvent) -> bool {
    !matches!(
        event,
        AgentEvent::MessageDelta { .. }
            | AgentEvent::ThinkingDelta { .. }
            | AgentEvent::BtwDelta { .. }
            | AgentEvent::BtwThinkingDelta { .. }
            | AgentEvent::Heartbeat { .. }
    )
}

/// The final event of an HTTP task: `turn_start` / `turn_end` bracket every
/// model round (and repeat inside one task), so a client that wants to know
/// the task is over waits for this one. `state` is the durable task state
/// (`completed`, `failed` or `cancelled`).
fn publish_task_finished(state: &ServerState, session_id: &str, task_id: &str) {
    let (final_state, error) = match state.durable_http.get_turn(task_id) {
        Ok(Some(turn)) => (turn.state, turn.error),
        _ => (
            "failed".to_string(),
            Some("task state unavailable".to_string()),
        ),
    };
    let _ = state.events.send(serde_json::json!({
        "type": "task_finished",
        "task_id": task_id,
        "session_id": session_id,
        "state": final_state,
        "error": error,
    }));
}

async fn run_http_turn(
    state: Arc<ServerState>,
    session_id: &str,
    durable_task_id: Option<String>,
) -> anyhow::Result<()> {
    // Approval ids derive from the durable task, so the same task asking the
    // same thing after a restart gets the same id.
    let approval_namespace = durable_task_id.clone();
    let (event_tx, mut event_rx) = mpsc::channel::<AgentEvent>(64);
    let live_events = state.events.clone();
    let event_state = state.clone();
    let event_session_id = session_id.to_string();
    tokio::spawn(async move {
        while let Some(event) = event_rx.recv().await {
            if matches!(&event, AgentEvent::Heartbeat { .. }) {
                continue;
            }
            if matches!(event, AgentEvent::ApprovalRequested { .. }) {
                if let Some(task_id) = durable_task_id.as_deref() {
                    let _ = event_state
                        .durable_http
                        .finish_turn(task_id, "waiting_approval", None);
                }
            }
            if let AgentEvent::QuestionAsked {
                session_id,
                question,
            } = &event
            {
                event_state.pending_questions.lock().await.insert(
                    question.question_id.clone(),
                    serde_json::json!({
                        "session_id": session_id,
                        "question": question,
                    }),
                );
            }
            event_state.note_agent_event_for_resume(&event).await;
            if let Ok(value) = serde_json::to_value(&event) {
                if let Some(store) = event_state.host_event_store() {
                    if is_durable_event(&event) {
                        // The event log is observability data: a failing host
                        // must not abort the turn (messages are the
                        // authoritative state and do fail closed).
                        if let Err(error) = store.append(&event_session_id, &value).await {
                            tracing::warn!(
                                "session {event_session_id}: host event store append failed: {error}"
                            );
                        }
                    }
                }
                let _ = live_events.send(value);
            }
        }
    });

    let mut session = state
        .checkout_session(session_id)
        .await
        .ok_or_else(|| anyhow::anyhow!("session gone"))?;
    session.begin_turn();

    let (tools, host_policies) = build_turn_tools(
        &state,
        event_tx.clone(),
        session.todo_items(),
        session.id.as_str(),
        &session.working_dir,
    )
    .await;

    let permission_rules = state
        .config()
        .permission
        .as_ref()
        .map(|p| p.rules.clone())
        .unwrap_or_default();
    let permission = Arc::new(Mutex::new(
        PermissionChain::with_shared_mode(session.permission_mode.clone(), permission_rules)
            .with_host_tools(host_policies),
    ));
    // Kept to close the turn: events travel in order through this channel, so
    // a marker sent after the turn tells consumers (the ACP server, before it
    // answers `session/prompt`) that everything the turn produced is out.
    let commit_tx = event_tx.clone();
    let agent = AgentLoop::new(
        state.config(),
        Arc::new(tools),
        permission,
        event_tx,
        state.abort_registry.clone(),
    )
    .with_optional_hooks(state.hooks_for_session(session.id.as_str()).await)
    .with_acp_backends(state.acp_backends.clone())
    .with_goal_manager(state.goal_for(session.id.as_str()).await)
    .with_tool_result_store(state.tool_result_store.clone())
    .with_session_store(state.session_store.clone());
    let agent = match approval_namespace {
        Some(namespace) => agent.with_approval_namespace(namespace),
        None => agent,
    };

    let result = agent.run_turn(&mut session).await;
    let steer_result = session.close_and_apply_steers();
    let persist_result = kkagent_core::transcript::persist_session_delta_to_store(
        state.session_store.as_ref(),
        &mut session,
    )
    .await;
    {
        // Keep reinsertion and the final request sync under the same lock. This
        // closes the gap where an RPC could otherwise update the shared flag
        // after the last sync but before the Session becomes visible again.
        session.sync_requested_plan_mode()?;
        if let Err(error) = session.sync_thinking_override_persisted() {
            tracing::error!("Failed to persist requested thinking override: {error}");
        }
        if let Err(error) = session.sync_extra_dirs_persisted() {
            tracing::error!("Failed to persist requested extra directories: {error}");
        }
        state.checkin_session(session_id, session).await;
    }
    let _ = commit_tx
        .send(AgentEvent::TurnCommitted {
            session_id: session_id.to_string(),
        })
        .await;
    result?;
    steer_result?;
    persist_result
}

/// One line of the judge-discussion transcript the server keeps per session.
///
/// `criterion_note` is the note the judge attached when it changed the
/// acceptance criterion; it is part of the exchange, so a client that re-opens
/// the window gets the note back instead of an unexplained criterion change.
#[derive(Debug, Clone)]
struct JudgeChatTurn {
    role: String,
    text: String,
    criterion_note: Option<String>,
}

struct ServerState {
    /// Hot-reloadable app config. Use [`Self::config`] / [`Self::replace_config`].
    shared_config: StdRwLock<Arc<AppConfig>>,
    /// Absolute path used for `/reload` / `config.reload`.
    config_path: PathBuf,
    sandbox_policy: StdRwLock<kkagent_tools::sandbox::SandboxPolicy>,
    workspace_trust: StdRwLock<kkagent_config::WorkspaceTrustStore>,
    sessions: Mutex<HashMap<String, Session>>,
    /// Serializes `ensure_session_loaded`: two concurrent loaders of the same
    /// id must not each build a `Session` and overwrite the shared handle maps
    /// (interrupt flag, approval / question channels, steer mailbox) the
    /// running turn already points at.
    session_load_gate: Mutex<()>,
    /// Session approval senders — must not require holding `sessions` lock
    /// (agent loop may be waiting on approval while holding the session).
    approval_txs: Mutex<HashMap<String, mpsc::Sender<kkagent_protocol::ApprovalResponse>>>,
    question_txs: Mutex<HashMap<String, mpsc::Sender<kkagent_protocol::QuestionResponse>>>,
    /// Steer mailboxes remain reachable while Session is owned by the agent loop.
    steer_mailboxes: Mutex<HashMap<String, SessionSteerMailbox>>,
    /// Sessions whose delegated-usage hook fired while a turn owned them, so the
    /// absorb was skipped. Replayed once the turn checks the session back in:
    /// the hook is one-shot, and a subagent finishing during the turn's tail
    /// (after the loop's last drain) would otherwise be stranded in the hub —
    /// `session.resume` would report a total that omits it.
    pending_usage_absorb: Mutex<std::collections::HashSet<String>>,
    /// Sessions whose `thinking_effort` broadcast was held back because a turn
    /// owned them when `config.reload` ran. The running turn holds the config
    /// snapshot it started with, so it keeps asking for the old level until it
    /// ends; announcing the new one mid-turn would make the indicator disagree
    /// with the request actually being sent. Replayed at checkin, where the
    /// next turn will pick the new config up.
    pending_effort_broadcast: Mutex<std::collections::HashSet<String>>,
    /// BTW services remain reachable while Session is owned by the agent loop.
    active_btw_sessions: Mutex<HashMap<String, ActiveBtwSession>>,
    /// Interrupt flags remain reachable while the session is out of `sessions` during a turn.
    interrupt_flags: Mutex<HashMap<String, Arc<AtomicBool>>>,
    /// Shared `Session::interrupt_source` slots — mirrors `interrupt_flags` so
    /// the RPC layer can attribute a cancellation while the agent loop owns
    /// the session (consumed there for the "Turn interrupted" log).
    interrupt_sources: Mutex<HashMap<String, Arc<std::sync::Mutex<Option<String>>>>>,
    /// Model alias handles — reachable mid-turn when session is removed from `sessions`.
    model_aliases: Mutex<HashMap<String, Arc<std::sync::Mutex<String>>>>,
    /// Session fallback policy handles — reachable while a turn owns the Session.
    fallback_models: Mutex<HashMap<String, Arc<std::sync::Mutex<SessionFallbackModel>>>>,
    /// Runtime thinking-override handles (set by `session.set_thinking`) —
    /// reachable mid-turn while the agent loop owns the Session.
    thinking_overrides:
        Mutex<HashMap<String, Arc<std::sync::Mutex<Option<kkagent_config::ThinkingConfig>>>>>,
    /// `/add-dir` grant handles (`session.add_dir`) — reachable mid-turn while
    /// the agent loop owns the Session, so a grant lands even during a turn.
    extra_dirs: Mutex<HashMap<String, Arc<std::sync::RwLock<Vec<PathBuf>>>>>,
    /// Permission mode handles — reachable mid-turn so `/permission` → manual takes effect immediately.
    permission_modes: Mutex<HashMap<String, Arc<std::sync::Mutex<PermissionMode>>>>,
    /// Desired plan mode handles — reachable while the agent loop owns the Session.
    plan_mode_requests: Mutex<HashMap<String, Arc<AtomicBool>>>,
    /// `/plan clear` handles — same reach as `plan_mode_requests`. A mid-turn
    /// clear has to survive the running turn's own `set_plan_mode_persisted`
    /// write, which would otherwise put the plan id back.
    plan_clear_requests: Mutex<HashMap<String, Arc<AtomicBool>>>,
    abort_registry: Arc<Mutex<HashMap<String, AbortHandle>>>,
    /// Local operational database (search index, usage, bookkeeping). With
    /// `[storage] backend = "host"` it lives in memory and holds no session
    /// data; sessions and messages go through [`Self::session_store`].
    transcript: Mutex<TranscriptDb>,
    /// Replaceable session / message store: local SQLite by default, or the
    /// embedding host's store (`[storage] backend = "host"`).
    session_store: Arc<dyn kkagent_core::storage::SessionStore>,
    /// Event log served by the host; `None` with local storage.
    event_store: Option<Arc<dyn kkagent_core::storage::EventStore>>,
    /// Whether the connected host advertised `store.events` (host backend).
    host_events_enabled: AtomicBool,
    /// Late-bound channel back to the embedding host (the ACP connection).
    host_channel: Arc<kkagent_core::host_channel::HostChannelSlot>,
    /// Capabilities the host advertised at `initialize`.
    host_capabilities: StdRwLock<kkagent_protocol::host::HostCapabilities>,
    /// Model calls made by the host (`type = "host"` providers).
    host_llm: Arc<kkagent_core::host_llm::HostLlm>,
    /// MCP servers the client attached to a session (`mcpServers`), keyed by
    /// session id. They live and die with the session.
    session_mcp: Mutex<HashMap<String, Arc<McpManager>>>,
    /// Oversized tool-result store shared by every agent loop; also records
    /// DB rows so trash archival can map files back to sessions.
    tool_result_store: Arc<kkagent_core::agent_loop::ToolResultStore>,
    durable_http: kkagent_rpc::DurableHttpStore,
    /// Lifecycle of the HTTP / Web UI server, shared by `--http` startup and
    /// `runtime.http.start` so both paths stay equivalent.
    http_runtime: HttpServerManager,
    subagents: Arc<SubagentManager>,
    /// Connected MCP servers; tools registered per turn from this manager.
    mcp: Arc<McpManager>,
    /// Shared background shell jobs for Bash tool.
    bash_shells: Arc<kkagent_tools::builtin::BackgroundShellManager>,
    /// Serializes `background.tasks` snapshot reads + publishes so two
    /// concurrent `tokio::spawn` hooks cannot emit an older snapshot after a
    /// newer one (issues/bash_background_issues.md #10).
    background_tasks_publish_lock: tokio::sync::Mutex<()>,
    /// Monotonic sequence number attached to each `background.tasks` push so
    /// clients can also reject frames reordered by delayed full-queue sends.
    background_tasks_seq: std::sync::atomic::AtomicU64,
    cron: Arc<kkagent_tools::CronManager>,
    /// Per-session goal state (isolated; each persisted under the session's wire dir).
    goal_managers: Mutex<HashMap<String, Arc<kkagent_protocol::goal::GoalManager>>>,
    /// In-memory completion-judge records per session (TUI fetches via events;
    /// this archive exists for future RPC/history queries). Capped, oldest evicted.
    goal_judge_records: Mutex<HashMap<String, Vec<kkagent_core::goal_judge::GoalJudgeRecord>>>,
    /// Judge-discussion history per session, as (role, text) exchanges with
    /// role "user" | "judge". In-memory; cleared with the goal (replace/cancel).
    ///
    /// Each judge turn keeps the `criterion_note` the judge attached, so a
    /// client that re-opens the window (or attaches late) restores the note
    /// that explained a criterion change instead of losing it.
    judge_chat_history: Mutex<HashMap<String, Vec<JudgeChatTurn>>>,
    /// Serializes judge discussion/verdict turns per session (one persona).
    judge_chat_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Pending cron-fire XML injections keyed by target session. Jobs bound
    /// to a session are drained only by that session's next turn; unbound
    /// (legacy) jobs stay in the `None` bucket for whichever session fires next.
    cron_fires: Arc<Mutex<HashMap<Option<String>, Vec<String>>>>,
    hooks: Arc<kkagent_mcp::HookManager>,
    skills: Arc<kkagent_tools::SkillCatalog>,
    /// Web service backends; rebuilt when plugin service overrides change
    /// (`/plugins reload` etc.) so the next turn's `WebTool` picks them up.
    web: tokio::sync::RwLock<Arc<kkagent_tools::WebServicesConfig>>,
    plugins: Arc<kkagent_core::PluginManager>,
    /// External ACP agents (plugin subagents with `transport: "acp"`) that
    /// run whole sessions for `acp:<plugin>.<agent>` model aliases. One
    /// process per (session, agent), released with the session.
    acp_backends: Arc<kkagent_core::acp_backend::AcpBackendHub>,
    telemetry: kkagent_telemetry::TelemetryServiceHandle,
    events: tokio::sync::broadcast::Sender<serde_json::Value>,
    /// In-flight AskUserQuestion payloads (keyed by question_id) for HTTP + TUI resume.
    pending_questions: Mutex<HashMap<String, serde_json::Value>>,
    /// In-flight tool/plan approval requests while a turn owns the Session (keyed by session_id).
    pending_tool_approvals: Mutex<HashMap<String, kkagent_protocol::ApprovalRequest>>,
    /// Last status / partial stream buffers so reattach can catch up without replaying wire.
    reconnect_ui: Mutex<HashMap<String, SessionReconnectUi>>,
    /// Session JSON snapshot while a turn owns the Session (HTTP get_session).
    in_flight_views: Mutex<HashMap<String, serde_json::Value>>,
    /// Live `/btw` panel state (survives TUI detach).
    pending_btw: Mutex<HashMap<String, PendingBtwUi>>,
    /// Next-turn prompt queues. The server owns them: it appends, holds and
    /// flushes them (see `prompt_queue.rs`); a client only mirrors the state
    /// and asks for edits. Keeping them here is what makes a queued prompt
    /// survive a client crash, a detach, or a second client attaching.
    prompt_queues: Mutex<HashMap<String, kkagent_protocol::PromptQueueState>>,
    /// Parent-session subagent lifecycle summaries for reattach.
    pending_subagents: Mutex<HashMap<String, Vec<PendingSubagentUi>>>,
    background_tasks: Mutex<Vec<AbortHandle>>,
    /// Remote server connections and workspace routing.
    remote: Arc<remote::RemoteRegistry>,
    turn_locks: SessionTurnLocks,
    /// Recent session.prompt idempotency keys → first-seen time.
    prompt_idempotency: Mutex<HashMap<String, std::time::Instant>>,
    persistence_durable: bool,
    persistence_error: Option<String>,
    started_at: std::time::Instant,
    client_count: AtomicUsize,
    /// Open HTTP WebSocket event streams (a connected host is not idle).
    http_ws_clients: AtomicUsize,
    /// Time of the last HTTP request, in ms since `started_at` plus one
    /// (`0` = none yet).
    http_last_activity_ms: AtomicU64,
    shutdown_tx: watch::Sender<bool>,
    /// Live TUI/RPC writers that should receive agent event frames.
    /// Turns publish here so Ctrl+B detach + reattach keeps streaming.
    rpc_event_subscribers: StdRwLock<HashMap<u64, mpsc::Sender<Frame>>>,
    rpc_event_subscriber_seq: AtomicUsize,
    /// Process-wide ceiling: the `--role` role and the effective
    /// `[extensions]` toggles. Session roles can only narrow it.
    process_policy: kkagent_core::role::ProcessPolicy,
    /// Roles bound to sessions at `session/new|load|resume` time. Sessions
    /// without an entry run under the process default role.
    session_roles: Mutex<HashMap<String, Arc<kkagent_core::role::SessionRole>>>,
}

#[derive(Clone)]
struct ActiveBtwSession {
    service: Arc<SessionBtwService>,
    agents: Arc<AgentLifecycleService>,
    history: Arc<StdRwLock<Vec<ChatMessage>>>,
}

#[derive(Debug, Clone, Default)]
struct SessionReconnectUi {
    status: Option<SessionStatus>,
    thinking_text: String,
    assistant_text: String,
    llm_retry: Option<LlmRetryUi>,
    /// In-flight transcript tail for checked-out sessions (not yet persisted).
    partial_messages: Vec<ChatMessage>,
}

#[derive(Debug, Clone)]
struct LlmRetryUi {
    retry_number: u32,
    reason: String,
    remaining_seconds: u64,
}

#[derive(Debug, Clone)]
struct PendingBtwUi {
    agent_id: String,
    question: String,
    answer: String,
    thinking: String,
    streaming: bool,
    turns: Vec<BtwTurn>,
    retry_status: Option<String>,
}

#[derive(Debug, Clone)]
struct PendingSubagentUi {
    subagent_id: String,
    subagent_name: String,
    parent_tool_call_id: String,
    description: String,
    status: String,
    detail: Option<String>,
    recent_child_events: Vec<String>,
    /// Model shown for this subagent — resolved alias for internal runs,
    /// external agent name for ACP.
    model: Option<String>,
}

impl ActiveBtwSession {
    fn from_session(session: &Session) -> Self {
        Self {
            service: session.services.btw.clone(),
            agents: session.services.agents.clone(),
            history: Arc::new(StdRwLock::new(session.messages.clone())),
        }
    }
}

impl ServerState {
    /// Accept `alias` as a session model: a configured model, or an ACP agent
    /// that an enabled plugin declares (`acp:<plugin>.<agent>`). `unknown`
    /// is the caller's message for an alias that is neither.
    async fn validate_model_alias(&self, alias: &str, unknown: String) -> Result<(), String> {
        if self.config().resolve_model(alias).is_some() {
            return Ok(());
        }
        match kkagent_config::acp_agent_id(alias) {
            Some(agent_id) => self
                .acp_backends
                .resolve(agent_id)
                .await
                .map(|_| ())
                .map_err(|error| error.to_string()),
            None if kkagent_config::has_acp_alias_prefix(alias) => Err(format!(
                "Invalid ACP model alias '{alias}': expected acp:<plugin>.<agent>[#<thinking level>]"
            )),
            None => Err(unknown),
        }
    }

    /// `/model` entries for the ACP agents of enabled plugins, in the shape
    /// the model lists of the ACP / HTTP surfaces use.
    async fn acp_model_entries(&self) -> Vec<serde_json::Value> {
        self.plugins
            .list()
            .await
            .into_iter()
            .flat_map(|plugin| plugin.acp_agents)
            .map(|agent| {
                let alias = agent.alias();
                serde_json::json!({
                    "id": alias,
                    "alias": alias,
                    "model": agent.id,
                    "provider": "acp",
                    "kind": "acp",
                    "display_name": agent.agent,
                    "description": agent.description,
                })
            })
            .collect()
    }

    fn config(&self) -> Arc<AppConfig> {
        self.shared_config
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    fn replace_config(&self, next: Arc<AppConfig>) {
        *self
            .shared_config
            .write()
            .unwrap_or_else(|error| error.into_inner()) = next;
    }

    fn sandbox_snapshot(&self) -> kkagent_tools::sandbox::SandboxPolicy {
        self.sandbox_policy
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    /// The sandbox policy of one session's commands: the server policy with
    /// the override the session was created with (if any) applied, re-checked
    /// against the server's current ceiling so a reload that lowers it never
    /// leaves a session wider than the server now allows.
    async fn session_sandbox_policy(
        &self,
        session_id: &str,
    ) -> kkagent_tools::sandbox::SandboxPolicy {
        let base = self.sandbox_snapshot();
        let stored = {
            let db = self.transcript.lock().await;
            db.get_session_sandbox(session_id)
        };
        // What a session gets when its override cannot be read: as little as
        // possible, never the (possibly wider) server policy.
        let closed = || kkagent_config::SessionSandboxRequest {
            network: Some(false),
            extra_read_paths: Some(Vec::new()),
            extra_write_paths: Some(Vec::new()),
        };
        let request = match stored {
            Ok(None) => return base,
            Ok(Some(json)) => {
                match serde_json::from_str::<kkagent_config::SessionSandboxRequest>(&json) {
                    Ok(request) => request,
                    Err(error) => {
                        tracing::warn!(session_id, %error, "stored session sandbox is unreadable; using the closed policy");
                        closed()
                    }
                }
            }
            Err(error) => {
                if !base.session_override_enabled() {
                    // The feature is not in use on this server: behave exactly
                    // as before it existed.
                    return base;
                }
                tracing::warn!(session_id, %error, "could not read the session sandbox; using the closed policy");
                closed()
            }
        };
        let (policy, notes) = base.for_session(&request);
        for note in notes {
            tracing::warn!(session_id, "session sandbox: {note}");
        }
        policy
    }

    /// The trust record that applies to `workspace`, for decisions that need
    /// the grants themselves (the git badge decides from it whether Git
    /// metadata may be read at all, and with which global config).
    fn workspace_trust_for(&self, workspace: &Path) -> Option<kkagent_config::WorkspaceTrust> {
        self.workspace_trust
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .matching(workspace)
            .cloned()
            .or_else(|| self.config().workspace_trust.matching(workspace).cloned())
    }

    fn workspace_is_trusted(&self, workspace: &Path) -> bool {
        if self
            .workspace_trust
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .matching(workspace)
            .is_some()
        {
            return true;
        }
        kkagent_core::is_workspace_trusted(&self.config(), workspace)
    }

    async fn disk_session_summaries(
        &self,
        include_archived: bool,
        limit: usize,
    ) -> anyhow::Result<Vec<kkagent_core::session::store::SessionSummary>> {
        tokio::task::spawn_blocking(move || {
            SessionStore::open_default().list(include_archived, limit)
        })
        .await
        .map_err(|error| anyhow::anyhow!("session list worker failed: {error}"))?
    }

    fn apply_workspace_trust(&self, trust: kkagent_config::WorkspaceTrust) -> anyhow::Result<()> {
        let trust = kkagent_config::canonicalize_workspace_trust(trust)?;
        self.workspace_trust
            .write()
            .unwrap_or_else(|error| error.into_inner())
            .upsert(trust.clone());
        self.sandbox_policy
            .write()
            .unwrap_or_else(|error| error.into_inner())
            .upsert_workspace_trust(trust)
    }

    async fn checkout_session(&self, session_id: &str) -> Option<Session> {
        let mut sessions = self.sessions.lock().await;
        let mut views = self.in_flight_views.lock().await;
        let session = sessions.remove(session_id)?;
        views.insert(session_id.to_string(), http_session_json(&session));
        Some(session)
    }

    async fn checkin_session(&self, session_id: &str, session: Session) {
        let mut sessions = self.sessions.lock().await;
        let mut views = self.in_flight_views.lock().await;
        views.remove(session_id);
        sessions.insert(session_id.to_string(), session);
        // The persisted history (including everything this turn produced) is
        // back in `sessions`, so the reconnect transcript tail is now redundant.
        // Clearing it here — after checkin — closes the window where TurnEnd
        // used to wipe the tail while the runner was still persisting.
        drop(views);
        drop(sessions);
        self.reconnect_ui.lock().await.remove(session_id);
        // A delegated report that arrived while this turn owned the session
        // could not be absorbed by the hook (`absorb_idle_delegated_usage`
        // records it and returns). Replaying here — rather than at one call
        // site — is what makes every turn path (RPC, HTTP, its several exits)
        // pick the report up: it used to be wired only into the HTTP turn, so
        // an RPC/TUI session never replayed and `/usage` stayed short until the
        // user's next prompt.
        self.replay_pending_usage_absorb(session_id).await;
        // A `config.reload` that ran while this turn owned the session held
        // back the `thinking_effort` broadcast (the running loop kept the old
        // config snapshot). Now that the session is back in `sessions` and the
        // next turn will resolve against the new config, announce it.
        self.replay_pending_effort_broadcast(session_id).await;
    }

    /// Replay the `thinking_effort` broadcast that `config.reload` deferred
    /// because a turn owned the session (see `pending_effort_broadcast`).
    async fn replay_pending_effort_broadcast(&self, session_id: &str) {
        let pending = self
            .pending_effort_broadcast
            .lock()
            .await
            .remove(session_id);
        if !pending {
            return;
        }
        let effort = self.session_thinking_effort_for(session_id).await;
        self.publish_thinking_effort(session_id, effort, "config_reload");
    }

    /// Replay a delegated-usage absorb that arrived while a turn owned the
    /// session (see [`absorb_idle_delegated_usage`]).
    async fn replay_pending_usage_absorb(&self, session_id: &str) {
        let pending = self.pending_usage_absorb.lock().await.remove(session_id);
        if !pending {
            return;
        }
        let event = {
            let mut sessions = self.sessions.lock().await;
            let Some(session) = sessions.get_mut(session_id) else {
                return;
            };
            let reports =
                kkagent_tools::task_notify::global_hub().drain_delegated_usage(session_id);
            let change_reports =
                kkagent_tools::task_notify::global_hub().drain_delegated_file_changes(session_id);
            if !change_reports.is_empty() {
                let changes = change_reports
                    .into_iter()
                    .map(kkagent_core::session::runtime::Session::file_change_from_delegated)
                    .collect();
                session.absorb_delegated_file_changes(changes);
            }
            if reports.is_empty() {
                return;
            }
            for report in reports {
                session
                    .usage
                    .record_delegated(&report.model_usage, &report.model, report.calls);
            }
            // Durable: this path runs outside a turn, so neither
            // `finish_turn_metadata` nor any later write would carry these
            // tokens to disk. Without it a restart restored the pre-delegation
            // total and `/usage` under-reported until another turn happened.
            session.persist_usage();
            let snap = session.usage.snapshot();
            AgentEvent::SessionUsageTotals {
                session_id: session_id.to_string(),
                totals: snap.token_usage(),
                steps: snap.steps,
                turns: snap.turns,
                by_model: session.usage.by_model_entries(),
            }
        };
        self.publish_rpc_event(Frame::Event {
            event: "agent".into(),
            scope: None,
            data: serde_json::to_value(&event).unwrap_or_default(),
        });
    }
}

/// How long `session.prompt` waits for a finishing turn to release its permit
/// before reporting the session as busy. Turns publish idle events to clients
/// before persistence completes, so queued prompts routinely arrive a few
/// milliseconds early.
const TURN_PERMIT_GRACE: Duration = Duration::from_secs(2);

/// How many prompts one session's next-turn queue may hold, and how many payload
/// bytes in total. The queue is republished in full to every attached client on
/// each change, so an unbounded queue is both a memory leak and an O(n²) fanout
/// (images are carried as base64).
const PROMPT_QUEUE_MAX_ITEMS: usize = 64;
const PROMPT_QUEUE_MAX_BYTES: usize = 16 * 1024 * 1024;

/// How many times a queued prompt that could not start its turn is given
/// another go, and the delay before the first retry (doubled each attempt).
///
/// The failure path used to rely on "a later flush retries", but nothing
/// re-enters the flush when the turn never started: no `TurnCommitted` is
/// published, so the prompt sat in the queue — invisible except as a queued
/// row — until the user typed something or pressed resume. The retry gives the
/// transient causes (a session mid-teardown, a permit that was released a
/// moment too late) a chance to clear on their own.
const PROMPT_QUEUE_FLUSH_RETRIES: u32 = 3;
const PROMPT_QUEUE_FLUSH_RETRY_DELAY: Duration = Duration::from_millis(500);

/// Rough payload weight of one queued prompt, for the queue's byte cap.
fn queued_item_bytes(item: &kkagent_protocol::QueuedPromptItem) -> usize {
    item.text.len()
        + item
            .images
            .iter()
            .map(|(media_type, data)| media_type.len() + data.len())
            .sum::<usize>()
}

#[derive(Default)]
struct SessionTurnLocks {
    entries: Mutex<HashMap<String, Arc<tokio::sync::Semaphore>>>,
}

impl SessionTurnLocks {
    async fn try_acquire(
        &self,
        session_id: &str,
    ) -> Result<tokio::sync::OwnedSemaphorePermit, String> {
        let semaphore = self
            .entries
            .lock()
            .await
            .entry(session_id.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Semaphore::new(1)))
            .clone();
        semaphore
            .try_acquire_owned()
            .map_err(|_| format!("session {session_id} is busy with another turn"))
    }

    /// Like [`SessionTurnLocks::try_acquire`], but tolerates a short teardown
    /// window: a finished turn publishes idle events to clients before it
    /// finishes persisting state and releasing its permit, so a queued prompt
    /// that arrives right after "idle" can still observe the session as busy.
    /// Wait up to `grace` for the permit to free up instead of failing fast.
    async fn try_acquire_with_grace(
        &self,
        session_id: &str,
        grace: Duration,
    ) -> Result<tokio::sync::OwnedSemaphorePermit, String> {
        if let Ok(permit) = self.try_acquire(session_id).await {
            return Ok(permit);
        }
        let busy = format!("session {session_id} is busy with another turn");
        let semaphore = {
            let mut entries = self.entries.lock().await;
            entries
                .entry(session_id.to_string())
                .or_insert_with(|| Arc::new(tokio::sync::Semaphore::new(1)))
                .clone()
        };
        match tokio::time::timeout(grace, semaphore.acquire_owned()).await {
            Ok(Ok(permit)) => Ok(permit),
            _ => Err(busy),
        }
    }

    async fn remove(&self, session_id: &str) {
        self.entries.lock().await.remove(session_id);
    }

    async fn is_busy(&self, session_id: &str) -> bool {
        self.entries
            .lock()
            .await
            .get(session_id)
            .is_some_and(|semaphore| semaphore.available_permits() == 0)
    }

    async fn active_session_ids(&self) -> Vec<String> {
        self.entries
            .lock()
            .await
            .iter()
            .filter(|(_, semaphore)| semaphore.available_permits() == 0)
            .map(|(id, _)| id.clone())
            .collect()
    }

    async fn active_count(&self) -> usize {
        self.active_session_ids().await.len()
    }
}

/// Deliver a steer input to a session's mailbox, tolerating the window where
/// the turn permit is held but steer admission is (still or briefly) closed:
/// a new turn is starting up — it reopens the mailbox inside
/// `spawn_session_agent_turn` before its first model step — or the previous
/// turn is mid-teardown. Degrading to `session.prompt` inside that window
/// cannot work: the starting turn holds the permit for its entire duration,
/// so the prompt fallback fails with -32001 "busy with another turn" and the
/// steer is lost. Retry admission while the session is busy instead; a
/// requeued steer is injected before the turn's next model step
/// (`drain_steers_into_messages`). When no permit is held the session is
/// idle and the input degrades immediately so the prompt path takes over.
///
/// Returns `Ok(())` when the input was admitted to the mailbox (steered),
/// or `Err(input)` to degrade to the prompt path.
async fn push_steer_tolerating_turn_start(
    mailbox: &SessionSteerMailbox,
    turn_locks: &SessionTurnLocks,
    session_id: &str,
    input: SteerInput,
    grace: Duration,
) -> Result<(), SteerInput> {
    push_steer_tolerating_turn_start_with(mailbox, turn_locks, session_id, input, grace, true).await
}

/// [`push_steer_tolerating_turn_start`], with `user_initiated` deciding whether
/// the input raises the detach signal a foreground Bash command watches
/// (`false` for a cron fire or a goal start — those must not abandon a command
/// the user is still waiting on).
#[allow(clippy::too_many_arguments)]
async fn push_steer_tolerating_turn_start_with(
    mailbox: &SessionSteerMailbox,
    turn_locks: &SessionTurnLocks,
    session_id: &str,
    mut input: SteerInput,
    grace: Duration,
    user_initiated: bool,
) -> Result<(), SteerInput> {
    let deadline = std::time::Instant::now() + grace;
    let mut retried = false;
    loop {
        let pushed = if user_initiated {
            mailbox.try_push(input.clone())
        } else {
            mailbox.try_push_background(input.clone())
        };
        match pushed {
            Ok(()) => {
                if retried {
                    tracing::info!(
                        "steer admission reopened after retry for session {session_id}; \
                         input queued for the next model step"
                    );
                }
                return Ok(());
            }
            Err(pending) => {
                input = pending;
            }
        }
        if !turn_locks.is_busy(session_id).await {
            return Err(input);
        }
        retried = true;
        if std::time::Instant::now() >= deadline {
            tracing::warn!(
                "steer admission stayed closed for {grace:?} while session {session_id} \
                 was busy; degrading to prompt (input may fail with busy)"
            );
            return Err(input);
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Deliver a due cron-fire to the session that created the job.
///
/// - Idle session: wake it directly — inject the fire and spawn a turn
///   (mirrors the goal-resume pattern).
/// - Busy session: deliver as a mid-turn steer so it lands before the next
///   model step.
///
/// Returns `true` when the fire is fully handled (delivered, or permanently
/// dropped because the session no longer exists) and `false` when the caller
/// should keep it in the per-session bucket for a later retry.
async fn deliver_cron_fire(
    state: &Arc<ServerState>,
    session_id: Option<&str>,
    xml: String,
) -> bool {
    let Some(sid) = session_id else {
        // Legacy job without a bound session: bucket for the next active turn.
        return false;
    };
    if let Err(error) = ensure_session_loaded(state, sid).await {
        tracing::warn!("cron fire dropped: session {sid} cannot be loaded: {error}");
        return true;
    }
    for _ in 0..3 {
        match state.turn_locks.try_acquire(sid).await {
            Ok(turn_permit) => {
                {
                    let mut sessions = state.sessions.lock().await;
                    let Some(session) = sessions.get_mut(sid) else {
                        tracing::warn!("cron fire dropped: session {sid} vanished");
                        return true;
                    };
                    // A cron fire is a new explicit trigger: an earlier user
                    // interrupt belongs to the previous turn and must not
                    // abort this one before it starts.
                    session.clear_interrupt();
                    session.add_user_message(xml);
                    session.begin_turn();
                }
                if let Err((code, error)) =
                    spawn_session_agent_turn(state.clone(), sid.to_string(), turn_permit).await
                {
                    tracing::warn!("cron wake turn for session {sid} failed ({code}): {error}");
                }
                return true;
            }
            Err(_) => {
                // Busy with a live turn: steer so the fire lands before the
                // next model step.
                let steered = {
                    let mailboxes = state.steer_mailboxes.lock().await;
                    mailboxes
                        .get(sid)
                        .map(|mailbox| {
                            mailbox
                                // A cron timer firing is not the user changing
                                // course: it lands before the next model step
                                // without detaching a command they are waiting
                                // on (`try_push_background`).
                                .try_push_background(SteerInput {
                                    text: xml.clone(),
                                    images: Vec::new(),
                                })
                                .is_ok()
                        })
                        .unwrap_or(false)
                };
                if steered {
                    return true;
                }
                // The turn likely ended between the permit check and the push;
                // fall through and retry acquisition.
            }
        }
    }
    tracing::warn!("cron fire for session {sid} could not land; bucketed for next turn");
    false
}

/// Fold a finished delegated run's spend into an **idle** session and tell
/// clients about the new totals.
///
/// A running turn drains the delegated-usage queue itself inside its agent
/// loop (`absorb_delegated_usage`), right before the model step that will
/// publish a `usage_update` anyway. An idle session has neither a loop nor an
/// event pump, so without this the numbers would sit in the hub until the
/// user's next prompt — `/usage` would show a total that silently omitted the
/// subagent that just finished.
///
/// It must not wake the session: absorbing spend is bookkeeping, not a reason
/// to start an LLM turn (unlike a task notification, which the model has to
/// read).
///
/// A busy session owns its `Session` in the agent loop, which drains the hub
/// itself — but only until its last drain. A subagent that finishes during the
/// turn's tail (goal judge, persistence, sync) fires this hook after that
/// point, so the session is remembered and the absorb is replayed when the turn
/// checks it back in ([`ServerState::checkin_session`]). Without the replay the
/// spend stayed in the hub and `/usage` kept under-reporting it.
async fn absorb_idle_delegated_usage(state: &Arc<ServerState>, session_id: &str) {
    if state.turn_locks.is_busy(session_id).await {
        state
            .pending_usage_absorb
            .lock()
            .await
            .insert(session_id.to_string());
        return;
    }
    let event = {
        let mut sessions = state.sessions.lock().await;
        let Some(session) = sessions.get_mut(session_id) else {
            // Out of the map: a turn owns it. Remember the session so the
            // absorb is replayed when that turn checks it back in.
            drop(sessions);
            state
                .pending_usage_absorb
                .lock()
                .await
                .insert(session_id.to_string());
            return;
        };
        let reports = kkagent_tools::task_notify::global_hub().drain_delegated_usage(session_id);
        let change_reports =
            kkagent_tools::task_notify::global_hub().drain_delegated_file_changes(session_id);
        if !change_reports.is_empty() {
            let changes = change_reports
                .into_iter()
                .map(kkagent_core::session::runtime::Session::file_change_from_delegated)
                .collect();
            session.absorb_delegated_file_changes(changes);
        }
        if reports.is_empty() {
            return;
        }
        for report in reports {
            session
                .usage
                .record_delegated(&report.model_usage, &report.model, report.calls);
        }
        // Durable for the same reason as the replay path: this absorb happens
        // with no turn running, so nothing else would write these tokens.
        session.persist_usage();
        let snap = session.usage.snapshot();
        AgentEvent::SessionUsageTotals {
            session_id: session_id.to_string(),
            totals: snap.token_usage(),
            steps: snap.steps,
            turns: snap.turns,
            by_model: session.usage.by_model_entries(),
        }
    };
    publish_agent_event(state, event);
}

/// Push one agent event to every attached client, exactly as a live turn's
/// event pump does.
fn publish_agent_event(state: &Arc<ServerState>, event: kkagent_protocol::AgentEvent) {
    state.publish_rpc_event(Frame::Event {
        event: "agent".into(),
        scope: None,
        data: serde_json::to_value(&event).unwrap_or_default(),
    });
}

/// Wake a session that went idle while its background tasks were still
/// running: acquire the turn permit (with a short grace to ride out the
/// previous turn's teardown window), re-check that a notification is still
/// pending, then spawn a short turn whose agent loop drains the notification
/// hub before its first model step (`deliver_task_notifications`). Busy
/// sessions need no wake — the live turn drains the hub before every model
/// step and at its final step; the grace wait covers the narrow window where
/// the hub push races the previous turn's shutdown.
///
/// A session the user just interrupted is never woken: Esc means "stop
/// working", and restarting the model because a background job happened to
/// finish is exactly the "Esc immediately triggers the next LLM request"
/// failure. The notification stays pending in the hub and is delivered with
/// the user's next prompt.
async fn wake_session_for_task_notifications(state: &Arc<ServerState>, session_id: &str) {
    if let Err(error) = ensure_session_loaded(state, session_id).await {
        tracing::warn!(
            "task-notification wake skipped: session {session_id} cannot be loaded: {error}"
        );
        return;
    }
    if session_interrupt_requested(state, session_id).await {
        tracing::debug!(
            "task-notification wake skipped: session {session_id} was interrupted by the user"
        );
        return;
    }
    let Ok(turn_permit) = state
        .turn_locks
        .try_acquire_with_grace(session_id, Duration::from_secs(2))
        .await
    else {
        // Busy with a live turn: that turn delivers the notification itself.
        return;
    };
    // The user may have pressed Esc while the grace wait was running.
    if session_interrupt_requested(state, session_id).await {
        return;
    }
    // Spurious-wake guard: the notification may have been consumed
    // synchronously (TaskOutput fetch / sync Agent wait) since the push.
    if !kkagent_tools::task_notify::global_hub().has_pending(session_id) {
        return;
    }
    {
        let mut sessions = state.sessions.lock().await;
        let Some(session) = sessions.get_mut(session_id) else {
            tracing::warn!("task-notification wake dropped: session {session_id} vanished");
            return;
        };
        session.begin_turn();
    }
    if let Err((code, error)) =
        spawn_session_agent_turn(state.clone(), session_id.to_string(), turn_permit).await
    {
        tracing::warn!(
            "task-notification wake turn for session {session_id} failed ({code}): {error}"
        );
    }
}

impl ServerState {
    fn client_count(&self) -> usize {
        self.client_count.load(Ordering::SeqCst)
    }

    /// Per-session goal state, lazily created and restored from the session's store dir.
    fn goal_file(&self, session_id: &str) -> PathBuf {
        if !is_safe_session_id(session_id) {
            // Path traversal guard: fall back to a sanitized placeholder.
            return kkagent_config::default_config_dir().join("goal-invalid.json");
        }
        let dir = kkagent_core::session::store::SessionStore::open_default()
            .get(session_id)
            .ok()
            .map(|summary| PathBuf::from(summary.session_dir));
        dir.unwrap_or_else(|| {
            kkagent_config::default_config_dir()
                .join("sessions")
                .join(session_id)
        })
        .join("goal.json")
    }

    /// Role of `session_id`: the one bound at `session/new|load|resume`, or the
    /// process default for sessions that never supplied parameters.
    async fn session_role(&self, session_id: &str) -> Arc<kkagent_core::role::SessionRole> {
        if let Some(role) = self.session_roles.lock().await.get(session_id) {
            return role.clone();
        }
        Arc::new(self.process_policy.default_role())
    }

    async fn unbind_session_role(&self, session_id: &str) {
        self.session_roles.lock().await.remove(session_id);
    }

    /// Web backends for a session: user config + plugin service overrides,
    /// without the plugin overrides when the session switched plugins off.
    async fn web_for_role(
        &self,
        role: &kkagent_core::role::SessionRole,
    ) -> Arc<kkagent_tools::WebServicesConfig> {
        if role.extensions.load_plugins {
            self.web.read().await.clone()
        } else {
            Arc::new(kkagent_tools::WebServicesConfig::from_app(
                self.config().as_ref(),
            ))
        }
    }

    /// Hook manager for a session: `None` when the session switched hooks off.
    async fn hooks_for_session(&self, session_id: &str) -> Option<Arc<kkagent_mcp::HookManager>> {
        self.session_role(session_id)
            .await
            .extensions
            .load_hooks
            .then(|| self.hooks.clone())
    }

    pub async fn goal_for(&self, session_id: &str) -> Arc<kkagent_protocol::goal::GoalManager> {
        let mut managers = self.goal_managers.lock().await;
        if let Some(mgr) = managers.get(session_id) {
            return mgr.clone();
        }
        let mgr = Arc::new(
            kkagent_protocol::goal::GoalManager::with_persist(self.goal_file(session_id)).await,
        );
        managers.insert(session_id.to_string(), mgr.clone());
        mgr
    }

    /// Drop a session's goal manager and delete its persisted snapshot.
    pub async fn drop_goal(&self, session_id: &str) {
        let mgr = self.goal_managers.lock().await.remove(session_id);
        if let Some(mgr) = mgr {
            mgr.clear_goal().await;
        }
        let path = self.goal_file(session_id);
        if let Err(error) = tokio::fs::remove_file(&path).await {
            if error.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!("goal cleanup {}: {error}", path.display());
            }
        }
    }

    async fn has_active_turns(&self) -> bool {
        self.turn_locks.active_count().await > 0
    }

    /// Record that an HTTP request arrived (idle shutdown looks at it).
    fn note_http_activity(&self) {
        let elapsed_ms = self.started_at.elapsed().as_millis() as u64;
        self.http_last_activity_ms
            .store(elapsed_ms.saturating_add(1), Ordering::Relaxed);
    }

    /// Time since the last HTTP request, `None` when there has been none.
    fn since_last_http_activity(&self) -> Option<Duration> {
        match self.http_last_activity_ms.load(Ordering::Relaxed) {
            0 => None,
            stamp => Some(
                self.started_at
                    .elapsed()
                    .saturating_sub(Duration::from_millis(stamp - 1)),
            ),
        }
    }

    /// A background Bash task or subagent is still running.
    async fn has_background_work(&self) -> bool {
        if self
            .bash_shells
            .list_jobs()
            .await
            .iter()
            .any(|(_, _, _, running)| *running)
        {
            return true;
        }
        !self.subagents.list_running().await.is_empty()
    }

    /// Everything the idle watchdog weighs.
    async fn idle_snapshot(&self) -> IdleSnapshot {
        let pending_approvals = !self.pending_tool_approvals.lock().await.is_empty()
            || !self.pending_questions.lock().await.is_empty();
        IdleSnapshot {
            active_turns: self.has_active_turns().await,
            pending_approvals,
            background_tasks: self.has_background_work().await,
            clients: self.client_count() > 0,
            http_streams: self.http_ws_clients.load(Ordering::SeqCst) > 0,
        }
    }

    fn request_shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
    }

    /// Push the current MCP readiness snapshot to every attached client.
    ///
    /// The TUI used to poll `mcp.status` every second until MCP reported
    /// `initialized`, because nothing announced the transition. Pushing it here
    /// (startup `connect_all`, plugin reload, re-enable, manual reconnect) lets
    /// the client just listen — and removes a per-second round trip that could
    /// run for the whole OAuth/subprocess handshake.
    pub async fn publish_mcp_status(&self) {
        let snap = self.mcp.status_snapshot().await;
        self.publish_rpc_event(Frame::Event {
            event: "mcp.status".into(),
            scope: None,
            data: mcp_status_json(&snap),
        });
    }

    /// Push a session's running background shells to every attached client.
    ///
    /// Snapshot, not delta: the footer chip is derived entirely from this
    /// frame, so a client that attaches late (or missed a frame across a
    /// reconnect) gets the truth on the next `background.tasks` it receives,
    /// and a job leaving `Running` disappears from the list without a separate
    /// "dismiss" message (issues/bash_background_issues.md #7 point 2 — the
    /// panel used to be refreshed only when the user pressed `r`).
    ///
    /// Only running jobs ride along: the finished tail `ps.list` keeps for the
    /// `/ps` history view is noise for a footer that answers "is anything of
    /// mine still going?", and it would keep a row alive after its chip had
    /// served its purpose.
    pub async fn publish_background_tasks(&self, session_id: &str) {
        let _guard = self.background_tasks_publish_lock.lock().await;
        let processes: Vec<_> = self
            .bash_shells
            .list_running_for_session(session_id)
            .await
            .into_iter()
            .map(|job| {
                serde_json::json!({
                    "task_id": job.id,
                    "description": job.description,
                    "command": job.command,
                    "elapsed_secs": job.elapsed_secs,
                    "status": job.status,
                })
            })
            .collect();
        let seq = self.background_tasks_seq.fetch_add(1, Ordering::SeqCst) + 1;
        self.publish_rpc_event(Frame::Event {
            event: "background.tasks".into(),
            scope: Some(session_id.to_string()),
            data: serde_json::json!({
                "session_id": session_id,
                "seq": seq,
                "processes": processes,
            }),
        });
    }

    fn register_rpc_event_subscriber(&self, tx: mpsc::Sender<Frame>) -> u64 {
        let id = self.rpc_event_subscriber_seq.fetch_add(1, Ordering::SeqCst) as u64 + 1;
        self.rpc_event_subscribers
            .write()
            .unwrap_or_else(|error| error.into_inner())
            .insert(id, tx);
        id
    }

    fn unregister_rpc_event_subscriber(&self, id: u64) {
        self.rpc_event_subscribers
            .write()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&id);
    }

    /// Fan-out an event frame to every attached RPC client.
    /// Slow/full clients skip a frame; closed clients are pruned.
    /// Agent events are also mirrored onto the HTTP WebSocket bus so the Web UI
    /// can stream the same turn / BTW updates.
    fn publish_rpc_event(&self, frame: Frame) {
        if let Frame::Event { data, .. } = &frame {
            let _ = self.events.send(data.clone());
        }
        let mut subscribers = self
            .rpc_event_subscribers
            .write()
            .unwrap_or_else(|error| error.into_inner());
        retain_rpc_event_subscribers(&mut subscribers, frame);
    }

    async fn remember_pending_question(
        &self,
        session_id: &str,
        question: &kkagent_protocol::QuestionPayload,
    ) {
        self.pending_questions.lock().await.insert(
            question.question_id.clone(),
            serde_json::json!({
                "session_id": session_id,
                "question": question,
            }),
        );
    }

    async fn clear_pending_question(&self, session_id: &str, question_id: Option<&str>) {
        let mut pending = self.pending_questions.lock().await;
        if let Some(qid) = question_id.filter(|id| !id.is_empty()) {
            pending.remove(qid);
            return;
        }
        pending.retain(|_, value| {
            value
                .get("session_id")
                .and_then(|v| v.as_str())
                .map(|sid| sid != session_id)
                .unwrap_or(true)
        });
    }

    async fn pending_question_for_session(&self, session_id: &str) -> Option<serde_json::Value> {
        self.pending_questions
            .lock()
            .await
            .values()
            .find_map(|value| {
                let sid = value.get("session_id").and_then(|v| v.as_str())?;
                if sid != session_id {
                    return None;
                }
                value.get("question").cloned()
            })
    }

    async fn remember_pending_tool_approval(&self, request: kkagent_protocol::ApprovalRequest) {
        self.pending_tool_approvals
            .lock()
            .await
            .insert(request.session_id.clone(), request);
    }

    async fn clear_pending_tool_approval(&self, session_id: &str, approval_id: Option<&str>) {
        let mut pending = self.pending_tool_approvals.lock().await;
        if let Some(aid) = approval_id.filter(|id| !id.is_empty()) {
            if pending
                .get(session_id)
                .map(|req| req.approval_id == aid)
                .unwrap_or(false)
            {
                pending.remove(session_id);
            }
            return;
        }
        pending.remove(session_id);
    }

    /// Drop the remembered approval once its tool call has produced a result.
    ///
    /// A result means the waiter is gone: the approval was answered, timed
    /// out or was interrupted. Keeping it would let a reattaching client
    /// resurrect a prompt nobody is waiting on, and answering it would be
    /// silently discarded.
    async fn clear_pending_tool_approval_for_tool_call(
        &self,
        session_id: &str,
        tool_call_id: &str,
    ) {
        let mut pending = self.pending_tool_approvals.lock().await;
        if pending
            .get(session_id)
            .is_some_and(|request| request.tool_call_id == tool_call_id)
        {
            pending.remove(session_id);
        }
    }

    async fn pending_tool_approval_for_session(
        &self,
        session_id: &str,
    ) -> Option<kkagent_protocol::ApprovalRequest> {
        self.pending_tool_approvals
            .lock()
            .await
            .get(session_id)
            .cloned()
    }

    async fn set_reconnect_status(&self, session_id: &str, status: SessionStatus) {
        let mut map = self.reconnect_ui.lock().await;
        let entry = map.entry(session_id.to_string()).or_default();
        entry.status = Some(status);
        if matches!(status, SessionStatus::Idle) {
            entry.thinking_text.clear();
            entry.assistant_text.clear();
            entry.llm_retry = None;
        }
    }

    /// True while a background turn owns this session (between checkout and
    /// checkin). Transcript-bearing events that arrive after checkin must not
    /// recreate reconnect state, or `get_session` would append a stale copy of
    /// already-persisted messages.
    async fn session_is_checked_out(&self, session_id: &str) -> bool {
        self.in_flight_views.lock().await.contains_key(session_id)
    }

    async fn reconnect_status_for_session(&self, session_id: &str) -> Option<SessionStatus> {
        self.reconnect_ui
            .lock()
            .await
            .get(session_id)
            .and_then(|ui| ui.status)
    }

    async fn reconnect_live_for_session(&self, session_id: &str) -> Option<serde_json::Value> {
        let ui = self.reconnect_ui.lock().await.get(session_id)?.clone();
        if ui.thinking_text.is_empty() && ui.assistant_text.is_empty() && ui.llm_retry.is_none() {
            return None;
        }
        Some(serde_json::json!({
            "thinking_text": ui.thinking_text,
            "assistant_text": ui.assistant_text,
            "llm_retry": ui.llm_retry.as_ref().map(|retry| serde_json::json!({
                "retry_number": retry.retry_number,
                "reason": retry.reason,
                "remaining_seconds": retry.remaining_seconds,
            })),
        }))
    }

    async fn resume_messages_for_active_turn(
        &self,
        session_id: &str,
        db_messages: Vec<ChatMessage>,
    ) -> Vec<ChatMessage> {
        let base = {
            let views = self.in_flight_views.lock().await;
            views
                .get(session_id)
                .and_then(|view| {
                    view.get("messages").and_then(|value| {
                        serde_json::from_value::<Vec<ChatMessage>>(value.clone()).ok()
                    })
                })
                .unwrap_or(db_messages)
        };
        let mut partial = self
            .reconnect_ui
            .lock()
            .await
            .get(session_id)
            .map(|ui| {
                let mut msgs = ui.partial_messages.clone();
                // Flush any accumulated thinking/text deltas that haven't been
                // committed to partial_messages yet (they are only flushed when a
                // ToolCall arrives).  Without this, reconnecting during a pure
                // thinking/text phase — or between two tool calls — silently drops
                // the in-flight assistant content.
                let thinking = ui.thinking_text.clone();
                let text = ui.assistant_text.clone();
                if !thinking.is_empty() || !text.is_empty() {
                    let mut content = Vec::new();
                    if !thinking.is_empty() {
                        content.push(ChatContent::Thinking {
                            thinking: thinking.clone(),
                        });
                    }
                    if !text.is_empty() {
                        content.push(ChatContent::Text { text: text.clone() });
                    }
                    if reconnect_open_assistant_step(&msgs) {
                        // Append to the last open assistant message.
                        if let Some(last) = msgs.last_mut() {
                            last.content.extend(content);
                        }
                    } else {
                        msgs.push(ChatMessage {
                            role: "assistant".into(),
                            content,
                            tools: None,
                        });
                    }
                }
                msgs
            })
            .unwrap_or_default();
        let mut merged = base;
        merged.append(&mut partial);
        merged
    }

    async fn remember_pending_btw(&self, session_id: &str, snapshot: PendingBtwUi) {
        self.pending_btw
            .lock()
            .await
            .insert(session_id.to_string(), snapshot);
    }

    async fn clear_pending_btw(&self, session_id: &str) {
        self.pending_btw.lock().await.remove(session_id);
    }

    async fn pending_btw_for_session(&self, session_id: &str) -> Option<serde_json::Value> {
        let btw = self.pending_btw.lock().await.get(session_id)?.clone();
        Some(serde_json::json!({
            "agent_id": btw.agent_id,
            "question": btw.question,
            "answer": btw.answer,
            "thinking": btw.thinking,
            "streaming": btw.streaming,
            "retry_status": btw.retry_status,
            "turns": btw.turns,
        }))
    }

    /// The whole queue state for one session (empty state when nothing is
    /// queued — the client never has to distinguish "absent" from "empty").
    async fn prompt_queue_state(&self, session_id: &str) -> kkagent_protocol::PromptQueueState {
        self.prompt_queues
            .lock()
            .await
            .get(session_id)
            .cloned()
            .unwrap_or_default()
    }

    /// Push one item onto a session's queue and publish the new state.
    async fn push_prompt_queue_item(
        &self,
        session_id: &str,
        item: kkagent_protocol::QueuedPromptItem,
    ) -> Result<kkagent_protocol::PromptQueueState, (i32, String)> {
        self.mutate_prompt_queue(session_id, move |state| {
            // A client can enqueue in a loop; without a cap the map grows
            // without bound and every `PromptQueueUpdated` republishes the whole
            // state — including base64 images — to every attached client.
            if state.items.len() >= PROMPT_QUEUE_MAX_ITEMS {
                return Err(format!(
                    "Prompt queue is full ({} items)",
                    PROMPT_QUEUE_MAX_ITEMS
                ));
            }
            let bytes = state
                .items
                .iter()
                .map(queued_item_bytes)
                .sum::<usize>()
                .saturating_add(queued_item_bytes(&item));
            if bytes > PROMPT_QUEUE_MAX_BYTES {
                return Err(format!(
                    "Prompt queue payload limit reached ({} MiB)",
                    PROMPT_QUEUE_MAX_BYTES / (1024 * 1024)
                ));
            }
            state.items.push(item);
            Ok(())
        })
        .await
    }

    /// Read-modify-write a session's queue under one lock and publish the result.
    ///
    /// Every mutation goes through here: the read and the write used to be two
    /// separate lock acquisitions, so two concurrent enqueues both read `[A]`
    /// and each wrote back `[A, its own]` — one prompt vanished silently.
    async fn mutate_prompt_queue<F>(
        &self,
        session_id: &str,
        mutate: F,
    ) -> Result<kkagent_protocol::PromptQueueState, (i32, String)>
    where
        F: FnOnce(&mut kkagent_protocol::PromptQueueState) -> Result<(), String>,
    {
        let snapshot = {
            let mut queues = self.prompt_queues.lock().await;
            let mut state = queues.remove(session_id).unwrap_or_default();
            if let Err(error) = mutate(&mut state) {
                // A rejected mutation must leave the stored queue untouched.
                if !state.items.is_empty() || state.held {
                    queues.insert(session_id.to_string(), state);
                }
                return Err((-32602, error));
            }
            if state.items.is_empty() && !state.held {
                queues.remove(session_id);
            } else {
                queues.insert(session_id.to_string(), state.clone());
            }
            state
        };
        self.publish_prompt_queue(session_id, &snapshot).await;
        Ok(snapshot)
    }

    /// Publish the queue state so every attached client mirrors the same one.
    async fn publish_prompt_queue(
        &self,
        session_id: &str,
        state: &kkagent_protocol::PromptQueueState,
    ) {
        self.publish_rpc_event(Frame::Event {
            event: "agent".into(),
            scope: None,
            data: serde_json::to_value(AgentEvent::PromptQueueUpdated {
                session_id: session_id.to_string(),
                state: state.clone(),
            })
            .unwrap_or_default(),
        });
    }

    /// The queue slice of a `session.resume` payload.
    async fn prompt_queue_for_session(&self, session_id: &str) -> Option<serde_json::Value> {
        let state = self.prompt_queue_state(session_id).await;
        if state.is_empty() && !state.held {
            return None;
        }
        Some(serde_json::to_value(&state).unwrap_or_default())
    }

    /// Hold or release the queue: an interrupt pauses automatic flushing, so
    /// the rest of the queue does not immediately start a new request.
    async fn set_prompt_queue_held(&self, session_id: &str, held: bool) {
        let _ = self
            .mutate_prompt_queue(session_id, move |state| {
                state.held = held;
                Ok(())
            })
            .await;
    }

    /// Take every queued prompt for a session, in queue order, and publish the
    /// drained queue.
    ///
    /// A steer that also absorbs the queue needs this as a single server-side
    /// step. Letting the client drop the items from its mirror while the server
    /// still holds them loses the prompt twice over: the flush at the end of
    /// the turn sends what the user already steered with.
    async fn drain_prompt_queue(
        &self,
        session_id: &str,
    ) -> Vec<kkagent_protocol::QueuedPromptItem> {
        let mut drained = Vec::new();
        let mut taken = Vec::new();
        let _ = self
            .mutate_prompt_queue(session_id, |state| {
                if state.items.is_empty() {
                    return Ok(());
                }
                taken = std::mem::take(&mut state.items);
                Ok(())
            })
            .await;
        drained.append(&mut taken);
        drained
    }

    /// Put drained items back at the front of the queue, in their original order.
    ///
    /// The steer path drains the queue *before* it knows the turn can start, so
    /// every failure after that point has to give the items back — otherwise a
    /// steer that lost the race to a busy session drops prompts the user had
    /// already typed. A session that was torn down meanwhile must not get its
    /// queue entry back.
    async fn restore_prompt_queue_items(
        &self,
        session_id: &str,
        items: Vec<kkagent_protocol::QueuedPromptItem>,
    ) {
        if items.is_empty() {
            return;
        }
        if !self.sessions.lock().await.contains_key(session_id) {
            tracing::warn!(
                session_id,
                dropped = items.len(),
                "queued prompts dropped: the session was torn down"
            );
            return;
        }
        let _ = self
            .mutate_prompt_queue(session_id, move |restored| {
                for (index, item) in items.into_iter().enumerate() {
                    restored.items.insert(index, item);
                }
                Ok(())
            })
            .await;
    }

    async fn upsert_pending_subagent(&self, session_id: &str, entry: PendingSubagentUi) {
        let mut map = self.pending_subagents.lock().await;
        let list = map.entry(session_id.to_string()).or_default();
        if let Some(existing) = list
            .iter_mut()
            .find(|item| item.subagent_id == entry.subagent_id)
        {
            *existing = entry;
        } else {
            list.push(entry);
        }
    }

    async fn update_pending_subagent_status(
        &self,
        session_id: &str,
        subagent_id: &str,
        status: &str,
        detail: Option<String>,
    ) {
        let mut map = self.pending_subagents.lock().await;
        if let Some(list) = map.get_mut(session_id) {
            if let Some(entry) = list.iter_mut().find(|item| item.subagent_id == subagent_id) {
                entry.status = status.to_string();
                if detail.is_some() {
                    entry.detail = detail;
                }
            }
        }
    }

    async fn push_pending_subagent_child(&self, session_id: &str, subagent_id: &str, line: String) {
        let mut map = self.pending_subagents.lock().await;
        if let Some(list) = map.get_mut(session_id) {
            if let Some(entry) = list.iter_mut().find(|item| item.subagent_id == subagent_id) {
                entry.recent_child_events.push(line);
                const MAX_CHILD: usize = 12;
                if entry.recent_child_events.len() > MAX_CHILD {
                    let skip = entry.recent_child_events.len() - MAX_CHILD;
                    entry.recent_child_events.drain(0..skip);
                }
            }
        }
    }

    async fn clear_pending_subagents(&self, session_id: &str) {
        self.pending_subagents.lock().await.remove(session_id);
    }

    async fn pending_subagents_for_session(&self, session_id: &str) -> Option<serde_json::Value> {
        let list = self.pending_subagents.lock().await.get(session_id)?.clone();
        if list.is_empty() {
            return None;
        }
        Some(serde_json::json!(list
            .into_iter()
            .map(|item| serde_json::json!({
                "subagent_id": item.subagent_id,
                "subagent_name": item.subagent_name,
                "parent_tool_call_id": item.parent_tool_call_id,
                "description": item.description,
                "status": item.status,
                "detail": item.detail,
                "recent_child_events": item.recent_child_events,
                "model": item.model,
            }))
            .collect::<Vec<_>>()))
    }

    /// The model alias this session currently runs on: the shared handle while
    /// a turn owns the session, else the session record itself. `None` when the
    /// session has no alias of its own (the global default applies).
    async fn session_model_alias(&self, session_id: &str) -> Option<String> {
        let from_handle = {
            let aliases = self.model_aliases.lock().await;
            aliases
                .get(session_id)
                .map(|alias| alias.lock().unwrap_or_else(|e| e.into_inner()).clone())
                .filter(|alias| !alias.is_empty())
        };
        if from_handle.is_some() {
            return from_handle;
        }
        self.sessions
            .lock()
            .await
            .get(session_id)
            .map(|session| session.get_model_alias())
            .filter(|alias| !alias.is_empty())
    }

    /// Broadcast the resolved thinking effort for one session as a
    /// `SessionConfigChanged` frame. `source` names what changed it
    /// (`config_reload`, `rpc`, `acp`, …) so a client can tell the origins apart.
    fn publish_thinking_effort(&self, session_id: &str, effort: Option<String>, source: &str) {
        self.publish_rpc_event(Frame::Event {
            event: "agent".into(),
            scope: None,
            data: serde_json::to_value(AgentEvent::SessionConfigChanged {
                session_id: session_id.to_string(),
                permission_mode: None,
                model: None,
                plan_mode: None,
                working_dir: None,
                thinking: None,
                thinking_effort: thinking_effort_event_value(effort),
                extra_dirs: None,
                source: Some(source.into()),
            })
            .unwrap_or_default(),
        });
    }

    /// The effort this session will actually ask for, resolved against the
    /// live config: the shared model-alias and thinking-override handles are
    /// authoritative while a turn owns the session; a session that is only in
    /// `sessions` (no handles registered yet) reports its own values instead.
    ///
    /// Broadcast with `SessionConfigChanged` so every client shows the same
    /// value the agent loop will send, instead of each re-deriving it from its
    /// own config copy (which drifts after a reload or a model switch).
    async fn session_thinking_effort_for(&self, session_id: &str) -> Option<String> {
        let model_alias = {
            let aliases = self.model_aliases.lock().await;
            aliases
                .get(session_id)
                .map(|alias| alias.lock().unwrap_or_else(|e| e.into_inner()).clone())
                .filter(|alias| !alias.is_empty())
        };
        let override_ = {
            let handles = self.thinking_overrides.lock().await;
            handles
                .get(session_id)
                .map(|handle| handle.lock().unwrap_or_else(|e| e.into_inner()).clone())
        };
        // Handles exist only once a turn registered them (a turn owns the
        // session while it runs); an idle session that never went through that
        // path still knows its own alias and override.
        let from_session = if model_alias.is_none() || override_.is_none() {
            self.sessions.lock().await.get(session_id).map(|session| {
                (
                    Some(session.get_model_alias()).filter(|alias| !alias.is_empty()),
                    Some(session.get_thinking_override()),
                )
            })
        } else {
            None
        };
        let (session_alias, session_override) = from_session.unwrap_or((None, None));
        let override_ = override_.or(session_override);
        let config = self.config();
        let model_alias = model_alias
            .or(session_alias)
            .or_else(|| config.default_model_alias().map(str::to_string));
        session_thinking_effort(
            &config,
            model_alias.as_deref(),
            override_.as_ref().and_then(|o| o.as_ref()),
        )
    }

    async fn resume_status_for_session(
        &self,
        session_id: &str,
        turn_active: bool,
        has_pending_approval: bool,
        has_pending_question: bool,
    ) -> SessionStatus {
        if has_pending_approval {
            return SessionStatus::WaitingApproval;
        }
        if has_pending_question {
            return SessionStatus::WaitingQuestion;
        }
        if let Some(status) = self.reconnect_status_for_session(session_id).await {
            return status;
        }
        if turn_active {
            SessionStatus::Thinking
        } else {
            SessionStatus::Idle
        }
    }

    async fn resume_reconnect_fields(
        &self,
        session_id: &str,
    ) -> serde_json::Map<String, serde_json::Value> {
        let mut extra = serde_json::Map::new();
        if let Some(live) = self.reconnect_live_for_session(session_id).await {
            extra.insert("live_ui".into(), live);
        }
        if let Some(btw) = self.pending_btw_for_session(session_id).await {
            extra.insert("pending_btw".into(), btw);
        }
        if let Some(queue) = self.prompt_queue_for_session(session_id).await {
            extra.insert("prompt_queue".into(), queue);
        }
        if let Some(goal) = self.goal_for(session_id).await.get_goal().await {
            extra.insert(
                "goal".into(),
                serde_json::json!({
                    "status": goal.status,
                    "description": goal.description,
                }),
            );
        }
        if let Some(subagents) = self.pending_subagents_for_session(session_id).await {
            extra.insert("pending_subagents".into(), subagents);
        }

        // Include archived parent session data so the TUI can rebuild
        // the foldable CompactionHistory on resume.
        {
            let db = self.transcript.lock().await;
            if let Ok(Some(record)) = db.get_session(session_id) {
                if let Some(ref parent_id) = record.parent_session_id {
                    extra.insert(
                        "parent_session_id".into(),
                        serde_json::Value::String(parent_id.clone()),
                    );
                    if let Ok(parent_records) = db.load_messages(parent_id) {
                        let parent_messages = messages_from_records(&parent_records);
                        let archived: Vec<serde_json::Value> = parent_messages
                            .iter()
                            .filter_map(|m| serde_json::to_value(m).ok())
                            .collect();
                        extra.insert(
                            "archived_messages".into(),
                            serde_json::Value::Array(archived),
                        );
                    }
                }
            }
        }
        extra
    }

    async fn note_agent_event_for_resume(&self, evt: &AgentEvent) {
        match evt {
            AgentEvent::QuestionAsked {
                session_id,
                question,
            } => {
                self.remember_pending_question(session_id, question).await;
                self.set_reconnect_status(session_id, SessionStatus::WaitingQuestion)
                    .await;
            }
            AgentEvent::ApprovalRequested { request, .. } => {
                self.remember_pending_tool_approval(request.clone()).await;
                self.set_reconnect_status(&request.session_id, SessionStatus::WaitingApproval)
                    .await;
            }
            AgentEvent::StatusUpdate {
                session_id, status, ..
            } => {
                self.set_reconnect_status(session_id, *status).await;
                if matches!(
                    status,
                    SessionStatus::Thinking | SessionStatus::ToolExecuting
                ) {
                    let mut map = self.reconnect_ui.lock().await;
                    if let Some(ui) = map.get_mut(session_id) {
                        ui.llm_retry = None;
                    }
                }
            }
            AgentEvent::ThinkingDelta {
                session_id, text, ..
            } => {
                if !self.session_is_checked_out(session_id).await {
                    return;
                }
                let mut map = self.reconnect_ui.lock().await;
                let entry = map.entry(session_id.clone()).or_default();
                entry.thinking_text.push_str(text);
            }
            AgentEvent::MessageDelta {
                session_id, text, ..
            } => {
                if !self.session_is_checked_out(session_id).await {
                    return;
                }
                let mut map = self.reconnect_ui.lock().await;
                let entry = map.entry(session_id.clone()).or_default();
                entry.assistant_text.push_str(text);
            }
            AgentEvent::ToolCall {
                session_id,
                tool_call_id,
                tool_name,
                input,
                ..
            } => {
                if !self.session_is_checked_out(session_id).await {
                    return;
                }
                let mut map = self.reconnect_ui.lock().await;
                let entry = map.entry(session_id.clone()).or_default();
                reconnect_append_tool_call(
                    entry,
                    tool_call_id.clone(),
                    tool_name.clone(),
                    input.clone(),
                );
            }
            AgentEvent::ToolResult {
                session_id,
                tool_call_id,
                output,
                is_error,
                ..
            } => {
                self.clear_pending_tool_approval_for_tool_call(session_id, tool_call_id)
                    .await;
                if !self.session_is_checked_out(session_id).await {
                    return;
                }
                let mut map = self.reconnect_ui.lock().await;
                let entry = map.entry(session_id.clone()).or_default();
                entry.partial_messages.push(ChatMessage {
                    role: "user".into(),
                    content: vec![ChatContent::ToolResult {
                        tool_use_id: tool_call_id.clone(),
                        content: output.clone(),
                        is_error: *is_error,
                    }],
                    tools: None,
                });
            }
            AgentEvent::LlmRetry {
                session_id,
                retry_number,
                reason,
                remaining_seconds,
                ..
            } => {
                if !self.session_is_checked_out(session_id).await {
                    return;
                }
                let mut map = self.reconnect_ui.lock().await;
                let entry = map.entry(session_id.clone()).or_default();
                entry.llm_retry = Some(LlmRetryUi {
                    retry_number: *retry_number,
                    reason: reason.clone(),
                    remaining_seconds: *remaining_seconds,
                });
                entry.status = Some(SessionStatus::Thinking);
            }
            AgentEvent::TurnStart { session_id, .. } => {
                if !self.session_is_checked_out(session_id).await {
                    return;
                }
                let mut map = self.reconnect_ui.lock().await;
                let entry = map.entry(session_id.clone()).or_default();
                entry.thinking_text.clear();
                entry.assistant_text.clear();
                entry.llm_retry = None;
                entry.partial_messages.clear();
                entry.status = Some(SessionStatus::Thinking);
            }
            AgentEvent::TurnEnd { session_id, .. } => {
                self.clear_pending_question(session_id, None).await;
                self.clear_pending_tool_approval(session_id, None).await;
                self.clear_pending_subagents(session_id).await;
                // Do NOT drop the transcript tail here. TurnEnd is observed by
                // the event forwarding task, which races ahead of the turn
                // runner's persist + checkin. Clearing partial state in this
                // window made `get_session` return a stale pre-turn view and
                // silently dropped the whole turn's thinking/tool history on
                // reconnect. The entry is fully cleared by `checkin_session`
                // once the persisted history is back in place; only the
                // transient status fields are reset here.
                let mut map = self.reconnect_ui.lock().await;
                if let Some(entry) = map.get_mut(session_id) {
                    entry.status = None;
                    entry.llm_retry = None;
                }
            }
            AgentEvent::SubagentSpawned {
                session_id,
                subagent_id,
                subagent_name,
                parent_tool_call_id,
                description,
                model,
                ..
            } => {
                self.upsert_pending_subagent(
                    session_id,
                    PendingSubagentUi {
                        subagent_id: subagent_id.clone(),
                        subagent_name: subagent_name.clone(),
                        parent_tool_call_id: parent_tool_call_id.clone(),
                        description: description.clone().unwrap_or_default(),
                        status: "pending".into(),
                        detail: None,
                        recent_child_events: Vec::new(),
                        model: model.clone(),
                    },
                )
                .await;
            }
            AgentEvent::SubagentStarted {
                session_id,
                subagent_id,
                ..
            } => {
                self.update_pending_subagent_status(session_id, subagent_id, "running", None)
                    .await;
            }
            AgentEvent::SubagentCompleted {
                session_id,
                subagent_id,
                result_summary,
                ..
            } => {
                self.update_pending_subagent_status(
                    session_id,
                    subagent_id,
                    "complete",
                    Some(result_summary.chars().take(240).collect()),
                )
                .await;
            }
            AgentEvent::SubagentFailed {
                session_id,
                subagent_id,
                error,
                ..
            } => {
                self.update_pending_subagent_status(
                    session_id,
                    subagent_id,
                    "failed",
                    Some(error.chars().take(240).collect()),
                )
                .await;
            }
            AgentEvent::SubagentChildEvent {
                session_id,
                subagent_id,
                event,
                ..
            } => {
                let line = match event.as_ref() {
                    AgentEvent::ToolCall {
                        tool_name, input, ..
                    } => {
                        let brief = serde_json::to_string(input)
                            .unwrap_or_default()
                            .chars()
                            .take(80)
                            .collect::<String>();
                        Some(format!("tool {tool_name} {brief}"))
                    }
                    AgentEvent::ToolResult {
                        tool_name,
                        output,
                        is_error,
                        ..
                    } => {
                        let mark = if *is_error { "!" } else { "ok" };
                        Some(format!(
                            "{tool_name} [{mark}] {}",
                            output.chars().take(120).collect::<String>()
                        ))
                    }
                    AgentEvent::Error { message, .. } => Some(format!("error: {message}")),
                    _ => None,
                };
                if let Some(line) = line {
                    self.push_pending_subagent_child(session_id, subagent_id, line)
                        .await;
                }
            }
            AgentEvent::TodoUpdated {
                session_id, items, ..
            } => {
                let mut views = self.in_flight_views.lock().await;
                if let Some(object) = views
                    .get_mut(session_id)
                    .and_then(serde_json::Value::as_object_mut)
                {
                    object.insert(
                        "todos".into(),
                        serde_json::to_value(items).unwrap_or_default(),
                    );
                }
            }
            AgentEvent::CompactCompleted { session_id, .. } => {
                self.set_reconnect_status(session_id, SessionStatus::Idle)
                    .await;
            }
            AgentEvent::AutoCompactCompleted { session_id, .. } => {
                self.set_reconnect_status(session_id, SessionStatus::Thinking)
                    .await;
            }
            _ => {}
        }
    }

    async fn shutdown(&self) {
        self.http_runtime.abort().await;
        self.acp_backends.close_all().await;
        for (_, handle) in self.abort_registry.lock().await.drain() {
            handle.abort();
        }
        for handle in self.background_tasks.lock().await.drain(..) {
            handle.abort();
        }
    }
}

/// Keep live writers; drop closed ones. Full queues stay subscribed but skip
/// the frame — except lifecycle frames (issues/mcp_serve_task_issues.md #5):
/// token deltas may be shed under load, but `turn_start` / `turn_end` /
/// `turn_committed` / `status_update` / `error` / approval / question frames
/// drive downstream phase machines (e.g. the MCP delegate pump finalizes a
/// task only on `turn_committed`) and are delivered with backpressure via a
/// spawned await-send instead of being skipped. Turn-level volume is low, so
/// a stuck client holds at most a handful of tiny pending tasks, never an
/// unbounded buffer.
fn retain_rpc_event_subscribers(subscribers: &mut HashMap<u64, mpsc::Sender<Frame>>, frame: Frame) {
    let lifecycle = is_lifecycle_frame(&frame);
    subscribers.retain(|_, tx| match tx.try_send(frame.clone()) {
        Ok(()) => true,
        Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
            if lifecycle {
                let tx = tx.clone();
                let frame = frame.clone();
                tokio::spawn(async move {
                    // Closed between the try_send and here: nothing to do.
                    let _ = tx.send(frame).await;
                });
            }
            true
        }
        Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => false,
    });
}

/// Event frames whose loss could stall a downstream state machine. Deltas
/// and progress-only events are safe to shed.
fn is_lifecycle_frame(frame: &Frame) -> bool {
    let Frame::Event { event, data, .. } = frame else {
        return false;
    };
    // `mcp.status` is a state snapshot, not a delta: the client now learns
    // readiness from this push alone (it no longer polls), so shedding one
    // would leave the footer stuck on "connecting" until the next turn.
    if event == "mcp.status" {
        return true;
    }
    // Same contract for the background-task chip: it is derived from the
    // newest `background.tasks` snapshot alone, so a shed one would leave a
    // finished job showing in the footer until the next job happened to end.
    if event == "background.tasks" {
        return true;
    }
    matches!(
        data.get("type").and_then(|t| t.as_str()),
        Some(
            "turn_start"
                | "turn_end"
                | "turn_committed"
                | "status_update"
                | "error"
                | "approval_requested"
                | "question_asked"
                // A state snapshot like `mcp.status`, not a delta: it is the
                // only event that ever reports an idle session's delegated
                // spend, so shedding one would leave `/usage` short until
                // some later call happened to publish totals again.
                | "session_usage_totals"
                // The next-turn queue is mirrored from this snapshot alone
                // (re-read only on resume), so a shed frame left the client's
                // copy diverged from the server for the rest of the session.
                | "prompt_queue_updated"
        )
    )
}

fn configured_mcp_servers(config: &AppConfig) -> Vec<kkagent_mcp::McpServerConfig> {
    // Keep every configured server so /mcp can re-enable at runtime.
    config
        .mcp_servers
        .iter()
        .map(|(name, cfg)| kkagent_mcp::McpServerConfig::from_app(name.clone(), cfg))
        .collect()
}

async fn combined_mcp_servers(
    config: &AppConfig,
    plugins: &kkagent_core::PluginManager,
) -> Vec<kkagent_mcp::McpServerConfig> {
    let mut configs = configured_mcp_servers(config);
    configs.extend(plugins.mcp_server_configs().await);
    configs
}

/// Skill search roots beyond the built-in user/project ones: the user's
/// `extra_skill_dirs` plus the marketplace's managed skill packages.
fn skill_search_dirs(config: &AppConfig) -> Vec<String> {
    let mut dirs = config.extra_skill_dirs.clone();
    dirs.push(marketplace_skills_dir().display().to_string());
    dirs
}

fn marketplace_skills_dir() -> PathBuf {
    kkagent_config::default_config_dir()
        .join("plugins")
        .join("skills")
}

/// Marketplace-installed skills the user switched off live in the installed
/// records, not `disabled_skills`; seed them into the catalog so a restart
/// keeps them hidden from sessions.
async fn seed_marketplace_skill_state(
    skills: &kkagent_tools::SkillCatalog,
    plugins: &kkagent_core::PluginManager,
) {
    let disabled = plugins.disabled_skill_ids().await.unwrap_or_else(|error| {
        tracing::warn!(%error, "cannot read marketplace skill records");
        Vec::new()
    });
    for name in disabled {
        skills.set_skill_enabled(&name, false).await;
    }
}

fn configured_plugin_marketplace_catalogs(
    config: &AppConfig,
) -> Vec<kkagent_config::PluginMarketplaceCatalog> {
    let mut catalogs = config.plugin_marketplace_catalogs();
    if catalogs.is_empty() {
        let local = kkagent_config::default_config_dir()
            .join("plugins")
            .join("marketplace.json");
        if local.is_file() {
            catalogs.push(kkagent_config::PluginMarketplaceCatalog {
                source: local.display().to_string(),
                name: None,
            });
        }
    }
    catalogs
}

fn configured_plugin_marketplace(config: &AppConfig, explicit: Option<&str>) -> Result<String> {
    explicit
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .or_else(|| {
            configured_plugin_marketplace_catalogs(config)
                .into_iter()
                .next()
                .map(|catalog| catalog.source)
        })
        .ok_or_else(|| {
            anyhow::anyhow!(
                "plugin marketplace is not configured; set plugin_marketplace / plugin_marketplaces in config.toml, \
                 KKAGENT_PLUGIN_MARKETPLACE_URL, or pass a source"
            )
        })
}

async fn refresh_plugin_mcp(state: &ServerState) -> Result<(usize, usize)> {
    let configs = combined_mcp_servers(state.config().as_ref(), &state.plugins).await;
    let mut disabled: std::collections::HashSet<String> =
        state.mcp.disabled_names().await.into_iter().collect();
    disabled.extend(
        configs
            .iter()
            .filter(|server| !server.enabled)
            .map(|server| server.name.clone()),
    );
    state.mcp.set_disabled_names(disabled).await;
    state.mcp.replace_configs(configs).await?;
    // Plugin reload replaces the capability set: tell attached clients so the
    // footer/tool count does not keep describing the previous one.
    state.publish_mcp_status().await;
    // Prompt overrides are manifest-level: refresh them on every plugin
    // mutation so active sessions pick the change up on their next turn.
    kkagent_core::plugin_overrides::sync_system_prompt_override(&state.plugins).await;
    // Service overrides too: rebuild the web backends so the next turn's
    // WebTool uses the effective plugin-declared provider.
    rebuild_web_services(state).await;
    Ok((
        state.mcp.configured_count(),
        state.mcp.list_tools().await.len(),
    ))
}

/// Recompute `WebServicesConfig` from user config + plugin service overrides.
async fn rebuild_web_services(state: &ServerState) {
    let (svc_overrides, svc_losers) = state.plugins.service_overrides().await;
    for (service, names) in &svc_losers {
        tracing::warn!(
            service,
            losers = names.join(", "),
            "multiple plugins override the same service; first by plugin id wins"
        );
    }
    let mut web_cfg = kkagent_tools::WebServicesConfig::from_app(state.config().as_ref());
    let svc_as_config = kkagent_config::ServicesConfig {
        web_search: svc_overrides.web_search,
        web_fetch: svc_overrides.web_fetch,
        moonshot_search: None,
        moonshot_fetch: None,
        image_gen: None,
    };
    web_cfg.merge_plugin_overrides(&svc_as_config);
    *state.web.write().await = Arc::new(web_cfg);
}

async fn install_marketplace_plugin(
    state: &ServerState,
    id: &str,
    explicit_marketplace: Option<&str>,
) -> Result<kkagent_core::InstalledPluginRecord> {
    let cwd = std::env::current_dir()?;
    let mut sources = Vec::new();
    if let Some(explicit) = explicit_marketplace
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        sources.push(explicit.to_string());
    } else {
        for catalog in configured_plugin_marketplace_catalogs(state.config().as_ref()) {
            sources.push(catalog.source);
        }
        for marketplace in state.plugins.registered_marketplaces().await? {
            if !sources.iter().any(|source| source == &marketplace.source) {
                sources.push(marketplace.source);
            }
        }
    }
    if sources.is_empty() {
        anyhow::bail!(
            "plugin marketplace is not configured; set plugin_marketplace / plugin_marketplaces in config.toml, \
             KKAGENT_PLUGIN_MARKETPLACE_URL, or pass a source"
        );
    }
    for source in &sources {
        let marketplace = state.plugins.marketplace(source, &cwd).await?;
        if let Some(entry) = marketplace
            .plugins
            .iter()
            .find(|entry| entry.id == id)
            .cloned()
        {
            return state
                .plugins
                .install(&entry.source, Some((&marketplace.source, &entry)))
                .await;
        }
    }
    anyhow::bail!("plugin {id} was not found in {}", sources.join(", "))
}

/// Where `transcripts.db` lives: `KKAGENT_TRANSCRIPTS_DB`, else
/// `[storage] transcripts_path`, else `<config dir>/transcripts.db`. A relative
/// path is taken relative to the config dir.
fn resolve_transcripts_path(config: &AppConfig) -> PathBuf {
    transcripts_path_from(
        config,
        std::env::var_os("KKAGENT_TRANSCRIPTS_DB").filter(|value| !value.is_empty()),
    )
}

fn transcripts_path_from(config: &AppConfig, env_value: Option<std::ffi::OsString>) -> PathBuf {
    let configured = env_value
        .map(PathBuf::from)
        .or_else(|| config.storage.transcripts_path.clone());
    match configured {
        Some(path) if path.is_absolute() => path,
        Some(path) => kkagent_config::default_config_dir().join(path),
        None => kkagent_config::default_config_dir().join("transcripts.db"),
    }
}

/// Why opening the database may fail where the process looks fine from the
/// outside, and what to change.
const TRANSCRIPT_OPEN_HINT: &str = "SQLite looks at the metadata of every parent directory of the \
database path, which a strict sandbox profile can forbid (\"unable to open database file\"). \
Allow reading those directories, or move the database somewhere the process may reach with \
[storage] transcripts_path / KKAGENT_TRANSCRIPTS_DB, or let it run without persistence with \
[storage] allow_in_memory = true (KKAGENT_ALLOW_IN_MEMORY_TRANSCRIPTS=1), or keep sessions in \
the host with [storage] backend = \"host\"";

fn open_transcript_with_policy(
    path: &Path,
    allow_in_memory: bool,
) -> Result<(kkagent_core::SharedSqlite, bool, Option<String>)> {
    match kkagent_core::open_shared_sqlite(path) {
        Ok(database) => Ok((database, true, None)),
        Err(error) if allow_in_memory => {
            tracing::error!(
                "Failed to open transcript DB: {error}; explicitly entering in-memory degraded mode"
            );
            Ok((
                kkagent_core::open_shared_sqlite_memory().map_err(|memory_error| {
                    anyhow::anyhow!(
                        "cannot open transcript DB (durable={error}, memory={memory_error})"
                    )
                })?,
                false,
                Some(error.to_string()),
            ))
        }
        Err(error) => Err(anyhow::anyhow!(
            "cannot open durable transcript DB {}: {error}. {TRANSCRIPT_OPEN_HINT}",
            path.display()
        )),
    }
}

async fn build_server_state(
    config: Arc<AppConfig>,
    config_path: PathBuf,
) -> Result<Arc<ServerState>> {
    ensure_local_storage(&config)?;
    let (shutdown_tx, _) = watch::channel(false);
    let policy = default_process_policy(&config);
    build_server_state_with_shutdown(
        config,
        config_path,
        shutdown_tx,
        kkagent_rpc::HttpSecurityOptions::default(),
        None,
        None,
        policy,
    )
    .await
}

/// The process policy of entry points that take no role / extension flags:
/// no role, extensions exactly as configured in `[extensions]`.
fn default_process_policy(config: &AppConfig) -> kkagent_core::role::ProcessPolicy {
    kkagent_core::role::ProcessPolicy {
        role: None,
        extensions: config.extensions,
        storage: config.storage.backend,
    }
}

/// `--storage` values of `kkagent acp`.
#[derive(Debug, Clone, Copy, clap::ValueEnum)]
enum StorageArg {
    Sqlite,
    Host,
}

impl From<StorageArg> for kkagent_config::StorageBackend {
    fn from(value: StorageArg) -> Self {
        match value {
            StorageArg::Sqlite => kkagent_config::StorageBackend::Sqlite,
            StorageArg::Host => kkagent_config::StorageBackend::Host,
        }
    }
}

/// Entry points other than `kkagent acp` have no host to serve storage, so a
/// config asking for it is an error rather than a silent local fallback.
fn ensure_local_storage(config: &AppConfig) -> Result<()> {
    if config.storage.backend == kkagent_config::StorageBackend::Host {
        anyhow::bail!(
            "[storage] backend = \"host\" needs an embedding host and is only supported by `kkagent acp`"
        );
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn build_server_state_with_shutdown(
    config: Arc<AppConfig>,
    config_path: PathBuf,
    shutdown_tx: watch::Sender<bool>,
    http_security: kkagent_rpc::HttpSecurityOptions,
    // Test-only override for the transcript DB path. Production callers
    // pass None and get `<config dir>/transcripts.db`; tests must pass a
    // unique temp path so they neither race the shared schema nor touch
    // the user's real transcript data.
    transcript_db_override: Option<PathBuf>,
    // Test-only override for the plugin directory (production: `<config
    // dir>/plugins`), so tests can declare plugins without touching the
    // user's real ones.
    plugins_dir_override: Option<PathBuf>,
    // Process-wide role / extension ceiling (`kkagent acp --role ...`).
    policy: kkagent_core::role::ProcessPolicy,
) -> Result<Arc<ServerState>> {
    let startup_started = std::time::Instant::now();
    let (events, _) = tokio::sync::broadcast::channel(1024);
    let allow_in_memory = config.storage.allow_in_memory
        || std::env::var("KKAGENT_ALLOW_IN_MEMORY_TRANSCRIPTS")
            .map(|value| value == "1" || value.eq_ignore_ascii_case("true"))
            .unwrap_or(false);
    let transcript_path =
        transcript_db_override.unwrap_or_else(|| resolve_transcripts_path(&config));
    let (shared_sqlite, persistence_durable, persistence_error) = match policy.storage {
        kkagent_config::StorageBackend::Sqlite => {
            open_transcript_with_policy(&transcript_path, allow_in_memory)?
        }
        // The host is the only authority for session data, so nothing is
        // written to `transcripts.db`: the operational tables (usage, durable
        // tasks, subagent bookkeeping) live in memory. Durability of the
        // transcript is the host's responsibility.
        kkagent_config::StorageBackend::Host => {
            tracing::info!("host storage selected: transcript database kept in memory");
            (kkagent_core::open_shared_sqlite_memory()?, true, None)
        }
    };
    // Durable cross-session token usage history shares the transcript DB
    // (same WAL connection pool; one more table pair, no extra file).
    match kkagent_core::UsageStore::from_shared(shared_sqlite.clone()) {
        Ok(usage_store) => {
            kkagent_core::usage_store::set_global(usage_store);
            kkagent_core::usage_store::cleanup_expired_global();
        }
        Err(error) => tracing::warn!("usage history unavailable: {error:#}"),
    }
    // One Connection for transcript + durable HTTP + subagents (avoid triple open/busy_timeout).
    let transcript = TranscriptDb::from_shared(shared_sqlite.clone())?;
    // Second handle shares the already-migrated connection — skip DDL.
    let db_for_tool_results = TranscriptDb::wrap_shared(shared_sqlite.clone());
    let host_channel = Arc::new(kkagent_core::host_channel::HostChannelSlot::new());
    let host_llm = kkagent_core::host_llm::HostLlm::new(host_channel.clone());
    host_llm.install()?;
    let (session_store, event_store): (
        Arc<dyn kkagent_core::storage::SessionStore>,
        Option<Arc<dyn kkagent_core::storage::EventStore>>,
    ) = match policy.storage {
        kkagent_config::StorageBackend::Sqlite => (
            Arc::new(kkagent_core::storage::SqliteSessionStore::new(
                TranscriptDb::wrap_shared(shared_sqlite.clone()),
            )),
            None,
        ),
        kkagent_config::StorageBackend::Host => (
            Arc::new(kkagent_core::storage::HostSessionStore::new(
                host_channel.clone(),
            )),
            Some(Arc::new(kkagent_core::storage::HostEventStore::new(
                host_channel.clone(),
            ))),
        ),
    };
    let durable_http = kkagent_rpc::DurableHttpStore::from_shared(shared_sqlite.clone())?;
    let subagents = Arc::new(SubagentManager::from_shared(4, shared_sqlite)?);
    // Legacy cleanup: old builds persisted subagent runs as real sessions,
    // leaving empty `sub-*` entries in /sessions. Sweep them once at startup;
    // subagent sessions are ephemeral since SessionCreateSource::Subagent.
    match SessionStore::open_default().sweep_orphan_subagent_sessions() {
        Ok(swept) if !swept.is_empty() => {
            tracing::info!("swept {} orphan subagent session(s)", swept.len())
        }
        Ok(_) => {}
        Err(error) => tracing::warn!("orphan subagent session sweep failed: {error}"),
    }
    let sandbox_policy = kkagent_tools::sandbox::SandboxPolicy::from_app_config(&config)?;
    if let Some(reason) = sandbox_policy.auto_fallback_warning.as_ref() {
        kkagent_core::audit::record(&kkagent_core::audit::AuditEvent::SandboxFallback {
            at: &kkagent_core::audit::now_rfc3339(),
            configured: "auto",
            effective: sandbox_policy.mode_name(),
            reason,
        });
    }
    // Windows never gets filesystem isolation: surface the posture in the
    // audit trail instead of failing silently (task 8 short-term).
    if cfg!(windows) && sandbox_policy.mode == kkagent_tools::sandbox::SandboxMode::Process {
        kkagent_core::audit::record(&kkagent_core::audit::AuditEvent::SandboxFallback {
            at: &kkagent_core::audit::now_rfc3339(),
            configured: &sandbox_policy.configured_mode,
            effective: "process",
            reason: "filesystem sandbox unsupported on Windows; only resource limits apply",
        });
    }

    let plugins_dir = plugins_dir_override
        .unwrap_or_else(|| kkagent_config::default_config_dir().join("plugins"));
    let plugins = if policy.extensions.load_plugins {
        kkagent_core::PluginManager::discover(&plugins_dir).await
    } else {
        tracing::info!("plugin loading disabled ([extensions] load_plugins = false)");
        kkagent_core::PluginManager::disabled(&plugins_dir)
    };
    // Install any plugin base-prompt replacement before sessions are created.
    kkagent_core::plugin_overrides::sync_system_prompt_override(&plugins).await;
    let mcp_configs = combined_mcp_servers(&config, &plugins).await;
    let mcp_server_count = mcp_configs.len();
    let mcp_servers_configured = !mcp_configs.is_empty();
    let initially_disabled: Vec<String> = mcp_configs
        .iter()
        .filter(|server| {
            !server.enabled
                || config
                    .disabled_mcp_servers
                    .iter()
                    .any(|name| name == &server.name)
        })
        .map(|server| server.name.clone())
        .collect();
    let mcp = Arc::new(McpManager::new(mcp_configs));
    {
        mcp.set_disabled_names(initially_disabled).await;
    }

    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let mut hooks_mgr = if policy.extensions.load_hooks {
        kkagent_mcp::HookManager::new(&cwd)
    } else {
        tracing::info!("hook loading disabled ([extensions] load_hooks = false)");
        kkagent_mcp::HookManager::disabled(&cwd)
    };
    hooks_mgr.load_from_app_config(&config.hooks).await;
    let cron_path = kkagent_config::default_config_dir().join("cron.json");
    let mcp_connect = mcp.clone();
    let extra_skill_dirs = skill_search_dirs(&config);
    let merge_all_available_skills = config.merge_all_available_skills;
    let mut background_tasks = Vec::new();

    // MCP startup can involve subprocess launches, remote handshakes, or OAuth.
    // Begin it immediately, but do not keep the TUI's first frame waiting for it.
    // Agent turns synchronize on McpManager::wait_until_initialized below.
    // TUI discovers readiness via `mcp.status` polling / turn-time mcp.status events.
    if mcp_servers_configured {
        let task = tokio::spawn(async move {
            match mcp_connect.connect_all().await {
                Ok(()) => {
                    let n = mcp_connect.list_tools().await.len();
                    tracing::info!("MCP ready: {} server(s), {} tool(s)", mcp_server_count, n);
                }
                Err(e) => tracing::warn!("MCP connect_all error: {}", e),
            }
        });
        background_tasks.push(task.abort_handle());
    }

    // Only local state needed by session creation remains on the critical path.
    let (skills, hooks_discover, cron) = tokio::join!(
        kkagent_tools::SkillCatalog::configured(
            &cwd,
            &extra_skill_dirs,
            merge_all_available_skills,
        ),
        hooks_mgr.discover(),
        kkagent_tools::CronManager::with_persist(cron_path),
    );

    if let Err(e) = hooks_discover {
        tracing::warn!("hooks discover error: {e}");
    }

    let hooks = Arc::new(hooks_mgr);
    let skills = Arc::new(skills);
    skills.set_disabled(config.disabled_skills.clone()).await;
    seed_marketplace_skill_state(&skills, &plugins).await;
    let cron = Arc::new(cron);
    let goal_managers: Mutex<HashMap<String, Arc<kkagent_protocol::goal::GoalManager>>> =
        Mutex::new(HashMap::new());
    let goal_judge_records: Mutex<HashMap<String, Vec<kkagent_core::goal_judge::GoalJudgeRecord>>> =
        Mutex::new(HashMap::new());
    let judge_chat_history: Mutex<HashMap<String, Vec<JudgeChatTurn>>> = Mutex::new(HashMap::new());
    let judge_chat_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>> =
        Mutex::new(HashMap::new());
    // Web backends: user config + plugin service overrides. The lock is
    // written here at startup and by `rebuild_web_services` on plugin changes.
    let mut web_cfg = kkagent_tools::WebServicesConfig::from_app(&config);
    let (svc_overrides, _svc_losers) = plugins.service_overrides().await;
    let svc_as_config = kkagent_config::ServicesConfig {
        web_search: svc_overrides.web_search,
        web_fetch: svc_overrides.web_fetch,
        moonshot_search: None,
        moonshot_fetch: None,
        image_gen: None,
    };
    web_cfg.merge_plugin_overrides(&svc_as_config);
    let web = tokio::sync::RwLock::new(Arc::new(web_cfg));

    let cron_fires: Arc<Mutex<HashMap<Option<String>, Vec<String>>>> =
        Arc::new(Mutex::new(HashMap::new()));

    let di_root = ServiceContainer::new("kkagent-root");
    let telemetry = TelemetryService::new();
    telemetry.add_appender(Arc::new(ConsoleAppender)).await;
    telemetry
        .add_appender(Arc::new(FileAppender::new(
            kkagent_config::default_config_dir()
                .join("telemetry")
                .join("events.jsonl"),
        )))
        .await;
    let cloud_opts = CloudAppenderOptions {
        device_id: std::env::var("KKAGENT_DEVICE_ID")
            .unwrap_or_else(|_| uuid::Uuid::new_v4().to_string()),
        model: config.default_model.clone(),
        ..CloudAppenderOptions::default()
    };
    if std::env::var("KKAGENT_TELEMETRY_CLOUD")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
    {
        telemetry.add_appender(CloudAppender::new(cloud_opts)).await;
    }
    let _ = di_root.register_instance(telemetry.clone());
    let _ = di_root.register_instance(config.clone());
    let startup_telemetry = telemetry.clone();
    let task = tokio::spawn(async move {
        startup_telemetry
            .track_json(
                "app_started",
                serde_json::json!({
                        "mcp_servers": mcp_server_count as u64,
                }),
            )
            .await;
    });
    background_tasks.push(task.abort_handle());

    let acp_backends = kkagent_core::acp_backend::AcpBackendHub::new(plugins.clone());
    let state = Arc::new(ServerState {
        shared_config: StdRwLock::new(config.clone()),
        config_path,
        sandbox_policy: StdRwLock::new(sandbox_policy),
        workspace_trust: StdRwLock::new(config.workspace_trust.clone()),
        sessions: Mutex::new(HashMap::new()),
        session_load_gate: Mutex::new(()),
        approval_txs: Mutex::new(HashMap::new()),
        question_txs: Mutex::new(HashMap::new()),
        steer_mailboxes: Mutex::new(HashMap::new()),
        pending_usage_absorb: Mutex::new(std::collections::HashSet::new()),
        pending_effort_broadcast: Mutex::new(std::collections::HashSet::new()),
        active_btw_sessions: Mutex::new(HashMap::new()),
        interrupt_flags: Mutex::new(HashMap::new()),
        interrupt_sources: Mutex::new(HashMap::new()),
        model_aliases: Mutex::new(HashMap::new()),
        fallback_models: Mutex::new(HashMap::new()),
        thinking_overrides: Mutex::new(HashMap::new()),
        extra_dirs: Mutex::new(HashMap::new()),
        permission_modes: Mutex::new(HashMap::new()),
        plan_mode_requests: Mutex::new(HashMap::new()),
        plan_clear_requests: Mutex::new(HashMap::new()),
        abort_registry: Arc::new(Mutex::new(HashMap::new())),
        transcript: Mutex::new(transcript),
        session_store,
        event_store,
        host_events_enabled: AtomicBool::new(false),
        host_llm,
        host_channel,
        host_capabilities: StdRwLock::new(kkagent_protocol::host::HostCapabilities::default()),
        session_mcp: Mutex::new(HashMap::new()),
        tool_result_store: Arc::new(kkagent_core::agent_loop::ToolResultStore::new(
            kkagent_config::default_config_dir(),
            // Spill files stay local scratch; their trash-archival rows only
            // exist for local storage (a host owns the session data).
            (policy.storage == kkagent_config::StorageBackend::Sqlite)
                .then_some(db_for_tool_results),
        )),
        durable_http: durable_http.clone(),
        http_runtime: HttpServerManager::new(http_security, durable_http),
        subagents,
        mcp,
        bash_shells: Arc::new(kkagent_tools::builtin::BackgroundShellManager::new()),
        background_tasks_publish_lock: tokio::sync::Mutex::new(()),
        background_tasks_seq: std::sync::atomic::AtomicU64::new(0),
        cron,
        cron_fires,
        goal_managers,
        goal_judge_records,
        judge_chat_history,
        judge_chat_locks,
        hooks,
        skills,
        web,
        plugins,
        acp_backends,
        telemetry: telemetry.clone(),
        events,
        pending_questions: Mutex::new(HashMap::new()),
        pending_tool_approvals: Mutex::new(HashMap::new()),
        reconnect_ui: Mutex::new(HashMap::new()),
        in_flight_views: Mutex::new(HashMap::new()),
        pending_btw: Mutex::new(HashMap::new()),
        prompt_queues: Mutex::new(HashMap::new()),
        pending_subagents: Mutex::new(HashMap::new()),
        background_tasks: Mutex::new(background_tasks),
        remote: Arc::new(remote::RemoteRegistry::new()),
        turn_locks: SessionTurnLocks::default(),
        prompt_idempotency: Mutex::new(HashMap::new()),
        persistence_durable,
        persistence_error,
        started_at: std::time::Instant::now(),
        client_count: AtomicUsize::new(0),
        http_ws_clients: AtomicUsize::new(0),
        http_last_activity_ms: AtomicU64::new(0),
        shutdown_tx,
        rpc_event_subscribers: StdRwLock::new(HashMap::new()),
        rpc_event_subscriber_seq: AtomicUsize::new(0),
        process_policy: policy,
        session_roles: Mutex::new(HashMap::new()),
    });

    // Announce MCP readiness to attached clients.
    //
    // `connect_all` is spawned above, before this `ServerState` exists; it can
    // take tens of seconds (subprocess launches, remote handshakes, OAuth) and
    // used to leave the client polling `mcp.status` once a second until it
    // finished. Subscribe to the transition instead and push the snapshot once
    // when it flips — no polling, and nothing added to the startup path.
    if mcp_servers_configured && !state.mcp.is_initialized() {
        let ready_state = state.clone();
        let task = tokio::spawn(async move {
            ready_state.mcp.wait_until_initialized().await;
            ready_state.publish_mcp_status().await;
        });
        state
            .background_tasks
            .lock()
            .await
            .push(task.abort_handle());
    }

    // Push the running-background-shell snapshot whenever a session's set of
    // running jobs changes, so the TUI's footer chip needs no polling: it
    // appears on `start`, drops the job on `finish`, and nothing redraws
    // while the list is unchanged.
    //
    // Installed on the manager rather than the notification hub because the
    // hub fires only on *completion* — the chip also has to appear when a job
    // starts, before anything has finished.
    {
        // `Weak`, not a strong clone: the hook is stored inside
        // `state.bash_shells`, so a strong `Arc<ServerState>` captured here
        // closed the cycle `ServerState → bash_shells → change_hook →
        // ServerState` and the whole server could never be dropped. In a
        // process that starts and stops servers (integration tests, embedded
        // hosts) every instance leaked, hook and all.
        let tasks_state = Arc::downgrade(&state);
        state
            .bash_shells
            .set_change_hook(Some(Arc::new(move |session_id: &str| {
                // Gone means the server is already being torn down: there is
                // no client left to notify.
                let Some(publish_state) = tasks_state.upgrade() else {
                    return;
                };
                let session_id = session_id.to_string();
                // `finish` / `insert_running` run on tool threads; only spawn
                // when a runtime is present, and never block the caller.
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    handle.spawn(async move {
                        publish_state.publish_background_tasks(&session_id).await;
                    });
                } else {
                    tracing::warn!("background.tasks push skipped: no tokio runtime context");
                }
            })));
    }

    // Wake idle sessions when a background task (subagent / background Bash)
    // completes — the push half of the task contract. Without this, a
    // completion pushed into the notification hub after the turn ended would
    // sit there until the next unrelated user input. The hook spawns the
    // wake asynchronously so `push_notification` (called from tool threads)
    // never blocks; busy sessions are ignored because the live turn drains
    // the hub itself.
    //
    // `Weak`, like the background-tasks hook below: the hub is process-global
    // and holds this closure forever, so a strong `Arc<ServerState>` here kept
    // every server this process ever built alive. Gone means the server is
    // being torn down and there is nothing left to wake.
    let wake_state_anchor = Arc::downgrade(&state);
    kkagent_tools::task_notify::global_hub().set_wake_hook(Some(Arc::new(
        move |session_id: &str| {
            let Some(wake_state) = wake_state_anchor.upgrade() else {
                return;
            };
            let session_id = session_id.to_string();
            // push_notification may run on any thread; only spawn the wake
            // when a tokio runtime is available, never panic the caller.
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    wake_session_for_task_notifications(&wake_state, &session_id).await;
                });
            } else {
                tracing::warn!("task-notification wake skipped: no tokio runtime context");
            }
        },
    )));

    // A delegated run's spend has to reach an IDLE session's totals too: a
    // busy session's agent loop drains the hub itself, but an idle one has no
    // loop and no event pump, so without this the numbers would sit in the hub
    // until the user's next prompt and `/usage` would show a stale total.
    let usage_state_anchor = Arc::downgrade(&state);
    kkagent_tools::task_notify::global_hub().set_delegated_usage_hook(Some(Arc::new(
        move |session_id: &str| {
            let Some(usage_state) = usage_state_anchor.upgrade() else {
                return;
            };
            let session_id = session_id.to_string();
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    absorb_idle_delegated_usage(&usage_state, &session_id).await;
                });
            } else {
                tracing::warn!("delegated-usage absorb skipped: no tokio runtime context");
            }
        },
    )));
    // Same idle-session path for subagent file-change snapshots so a background
    // child finishing after the parent turn committed still lands in undo.jsonl.
    let changes_state_anchor = Arc::downgrade(&state);
    kkagent_tools::task_notify::global_hub().set_delegated_file_changes_hook(Some(Arc::new(
        move |session_id: &str| {
            let Some(changes_state) = changes_state_anchor.upgrade() else {
                return;
            };
            let session_id = session_id.to_string();
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    absorb_idle_delegated_usage(&changes_state, &session_id).await;
                });
            } else {
                tracing::warn!("delegated-file-changes absorb skipped: no tokio runtime context");
            }
        },
    )));

    // Cron scheduler: fire due jobs and deliver them to the session that
    // created each job — waking idle sessions directly and steering busy
    // ones mid-turn (see `deliver_cron_fire`). Unbound legacy jobs fall back
    // to the `None` bucket and are drained by whichever session turns next.
    {
        let state_cron = state.clone();
        let task = tokio::spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(15)).await;
                let due = match state_cron.cron.take_due().await {
                    Ok(due) => due,
                    Err(error) => {
                        tracing::warn!("cron dispatch skipped: {error:#}");
                        continue;
                    }
                };
                for (id, prompt, recurring, session_id) in due {
                    let xml = kkagent_tools::render_cron_fire_xml(
                        &id,
                        "scheduled",
                        &prompt,
                        recurring,
                        1,
                        false,
                    );
                    tracing::info!(
                        "Cron job {} due for session {:?}: {}",
                        id,
                        session_id,
                        prompt.chars().take(80).collect::<String>()
                    );
                    let handled =
                        deliver_cron_fire(&state_cron, session_id.as_deref(), xml.clone()).await;
                    if !handled {
                        state_cron
                            .cron_fires
                            .lock()
                            .await
                            .entry(session_id)
                            .or_default()
                            .push(xml);
                    }
                    let _ = state_cron
                        .hooks
                        .fire_notification(&format!("cron:{id}"))
                        .await;
                }
            }
        });
        state
            .background_tasks
            .lock()
            .await
            .push(task.abort_handle());
    }
    let recovery_state = state.clone();
    let recovery_task = tokio::spawn(async move {
        recover_subagents(recovery_state).await;
    });
    state
        .background_tasks
        .lock()
        .await
        .push(recovery_task.abort_handle());
    tracing::info!(
        elapsed_ms = startup_started.elapsed().as_millis() as u64,
        "Server state ready"
    );
    Ok(state)
}

async fn run_server_handler<T: kkagent_rpc::transport::AsyncTransport>(
    transport: T,
    config: Arc<AppConfig>,
    config_path: PathBuf,
) -> Result<()> {
    let state = build_server_state(config, config_path).await?;
    run_server_handler_with_state(transport, state).await;
    Ok(())
}

async fn run_server_handler_with_state<T: kkagent_rpc::transport::AsyncTransport>(
    transport: T,
    state: Arc<ServerState>,
) {
    let handler: kkagent_rpc::server::RequestHandler = {
        let state = state.clone();
        Arc::new(move |_id, method, params, event_tx| {
            let state = state.clone();
            Box::pin(async move { handle_rpc_call(state, &method, params, event_tx).await })
        })
    };

    let server = RpcServer::new(handler);
    let state_start = state.clone();
    let state_end = state.clone();
    let sub_id = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let sub_id_start = sub_id.clone();
    let sub_id_end = sub_id;
    server
        .serve_with_hooks(
            transport,
            move |write_tx| {
                let id = state_start.register_rpc_event_subscriber(write_tx);
                sub_id_start.store(id, Ordering::SeqCst);
            },
            move || {
                let id = sub_id_end.load(Ordering::SeqCst);
                if id != 0 {
                    state_end.unregister_rpc_event_subscriber(id);
                }
            },
        )
        .await;
}

fn permission_mode_from_config(config: &AppConfig) -> PermissionMode {
    config
        .effective_permission_mode()
        .parse()
        .unwrap_or(PermissionMode::Manual)
}

/// Start a background task that drains remote events and fans them out to
/// all connected TUI/RPC clients, translating remote session IDs to opaque
/// external IDs.
///
/// Idempotent per registry, not per process: the receiver lives in the
/// `RemoteRegistry`, so a second `ServerState` in the same process (tests,
/// embedded servers) needs its own forwarder. The old process-wide `STARTED`
/// flag skipped that second forwarder and left its channel filling up until
/// remote RPC readers blocked on the send.
fn start_remote_event_forwarder(registry: Arc<remote::RemoteRegistry>, state: Arc<ServerState>) {
    tokio::spawn(async move {
        // `take()` is the real guard: only one forwarder can own the receiver,
        // so the "already started" case returns here.
        let mut rx = match registry.remote_event_rx.lock().await.take() {
            Some(rx) => rx,
            None => return,
        };

        while let Some((server_id, frame)) = rx.recv().await {
            // Translate session IDs in the event. Gather every session id the
            // frame names, not just `data.session_id`: a `session.turns`-shaped
            // or scope-only payload would otherwise leak raw remote IDs.
            let frame = match &frame {
                Frame::Event { data, scope, .. } => {
                    let mut translated = frame.clone();
                    let mut named = Vec::new();
                    collect_session_ids(data, &mut named);
                    // A frame subscribed by scope carries the session id only in
                    // `scope`; without reading it here the ID was never mapped.
                    if let Some(scope_id) = scope.as_deref() {
                        if !scope_id.is_empty() && !named.iter().any(|s| s == scope_id) {
                            named.push(scope_id.to_string());
                        }
                    }
                    for remote_sid in named {
                        if let Some(external_id) = registry
                            .translate_remote_session_id(&server_id, &remote_sid)
                            .await
                        {
                            translated = remote::translate_event_session_id(
                                &translated,
                                &remote_sid,
                                &external_id,
                            );
                        }
                    }
                    translated
                }
                _ => frame,
            };

            // Fan out to every connected client. Reuse the server's own fan-out
            // so lifecycle frames (approval / question / turn_committed) are
            // delivered with backpressure instead of being dropped when a
            // client's queue happens to be full — a shed `approval_requested`
            // left the session wedged waiting for an answer nobody saw.
            let mut subs = state
                .rpc_event_subscribers
                .write()
                .unwrap_or_else(|e| e.into_inner());
            retain_rpc_event_subscribers(&mut subs, frame);
        }
    });
}

/// Collect the session IDs a payload names, at any depth.
fn collect_session_ids(value: &serde_json::Value, out: &mut Vec<String>) {
    match value {
        serde_json::Value::Object(map) => {
            for key in [
                "session_id",
                "source_session_id",
                "parent_session_id",
                "forked_from",
            ] {
                if let Some(id) = map.get(key).and_then(|v| v.as_str()) {
                    if !id.is_empty() && !out.iter().any(|seen| seen == id) {
                        out.push(id.to_string());
                    }
                }
            }
            for child in map.values() {
                if child.is_object() || child.is_array() {
                    collect_session_ids(child, out);
                }
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                collect_session_ids(item, out);
            }
        }
        _ => {}
    }
}

/// Push bridge state changes for one remote server to the attached clients.
///
/// The TUI drives a local aggregator, so a remote bridge dying is invisible to
/// it: every call simply fails, and a background reconnect that needs
/// interactive auth never announces itself. This watcher turns the connection's
/// watch channel into `remote.status_changed` events.
fn spawn_remote_state_watcher(
    conn: &Arc<remote::RemoteServerConnection>,
    state: &Arc<ServerState>,
    workspace_key: &str,
    host: &str,
) {
    let mut rx = conn.state_receiver();
    let state = Arc::clone(state);
    let workspace_key = workspace_key.to_string();
    let host = host.to_string();
    tokio::spawn(async move {
        loop {
            if rx.changed().await.is_err() {
                return;
            }
            let current = rx.borrow().clone();
            let data = match &current {
                remote::RemoteConnectionState::Connected => serde_json::json!({
                    "server_host": host,
                    "workspace_key": workspace_key,
                    "state": "connected",
                }),
                remote::RemoteConnectionState::Connecting => serde_json::json!({
                    "server_host": host,
                    "workspace_key": workspace_key,
                    "state": "connecting",
                }),
                remote::RemoteConnectionState::AuthenticationRequired => serde_json::json!({
                    "server_host": host,
                    "workspace_key": workspace_key,
                    "state": "authentication_required",
                    "message": "SSH authentication is required — run `kk ssh` again to reconnect.",
                }),
                remote::RemoteConnectionState::Disconnected { reason } => serde_json::json!({
                    "server_host": host,
                    "workspace_key": workspace_key,
                    "state": "disconnected",
                    "message": reason,
                }),
            };
            let frame = Frame::Event {
                event: "remote.status_changed".into(),
                scope: None,
                data,
            };
            let mut subs = state
                .rpc_event_subscribers
                .write()
                .unwrap_or_else(|e| e.into_inner());
            retain_rpc_event_subscribers(&mut subs, frame);
        }
    });
}

/// The session-running totals in the shape clients already parse
/// (`usage` in `session.resume`, `/api/v1/sessions/{id}`).
fn usage_json(
    total: &kkagent_core::usage::UsageSnapshot,
    context: Option<&kkagent_protocol::ContextBreakdownInfo>,
) -> serde_json::Value {
    let mut value = serde_json::json!({
        "input_tokens": total.input_tokens,
        "output_tokens": total.output_tokens,
        "cache_creation_tokens": total.cache_creation_input_tokens,
        "cache_read_tokens": total.cache_read_input_tokens,
        "steps": total.steps,
        "turns": total.turns,
    });
    if let Some(object) = value.as_object_mut() {
        // Provider semantics of the buckets above; the client cannot interpret
        // a cache ratio without it. `UsageService::snapshot` carries it, so it
        // survives undo/compaction wiping the last-step measurement.
        if let Some(flag) = total.input_includes_cache {
            object.insert("input_includes_cache".into(), serde_json::json!(flag));
        }
        if let Some(context) = context {
            object.insert("context".into(), serde_json::json!(context));
        }
    }
    value
}

/// The single most recent provider call — the "current context size" a client
/// displays. Omitted entirely when no call was ever measured: a zeroed
/// snapshot would read as an empty context instead of "unknown".
fn last_step_usage_json(
    last_step: &kkagent_core::usage::UsageSnapshot,
) -> Option<serde_json::Value> {
    if last_step == &kkagent_core::usage::UsageSnapshot::default() {
        return None;
    }
    Some(serde_json::json!({
        "input_tokens": last_step.input_tokens,
        "output_tokens": last_step.output_tokens,
        "cache_creation_tokens": last_step.cache_creation_input_tokens,
        "cache_read_tokens": last_step.cache_read_input_tokens,
        "input_includes_cache": last_step.input_includes_cache,
    }))
}

/// Insert `last_step_usage` into a resume payload only when the session has a
/// measurement. `json!({.., "last_step_usage": None})` would emit an explicit
/// `null`, which reads as "the server said zero" rather than "no data".
fn attach_last_step_usage(
    payload: &mut serde_json::Value,
    last_step: &kkagent_core::usage::UsageSnapshot,
) {
    let Some(value) = last_step_usage_json(last_step) else {
        return;
    };
    if let Some(object) = payload.as_object_mut() {
        object.insert("last_step_usage".into(), value);
    }
}

/// Insert the post-compaction context estimate. Present only when a compaction
/// invalidated the provider measurement and no later call has superseded it: it
/// is what the client shows until the next measured number arrives, and its
/// absence keeps the client on "unknown" rather than a guess.
fn attach_context_estimate(
    payload: &mut serde_json::Value,
    last_step: &kkagent_core::usage::UsageSnapshot,
    estimate: Option<u64>,
) {
    // A provider measurement always wins: the estimate described the history
    // right after compaction, not the prompt that was actually sent.
    if last_step != &kkagent_core::usage::UsageSnapshot::default() {
        return;
    }
    let Some(estimate) = estimate.filter(|tokens| *tokens > 0) else {
        return;
    };
    if let Some(object) = payload.as_object_mut() {
        object.insert("context_estimate".into(), serde_json::json!(estimate));
    }
}

fn http_session_json(session: &Session) -> serde_json::Value {
    let meta = session.services.metadata.read();
    let usage = session.usage.snapshot();
    let mut body = serde_json::json!({
        "session_id": session.id,
        "title": session.title,
        "workspace": session.working_dir.display().to_string(),
        "working_dir": session.working_dir.display().to_string(),
        "forked_from": meta.forked_from.clone(),
        "parent_id": meta.forked_from,
        "permission_mode": session.get_permission_mode().to_string(),
        "plan_mode": session.plan_mode,
        "model": session.get_model_alias(),
        "thinking": thinking_override_json(session.get_thinking_override().as_ref()),
        "extra_dirs": extra_dirs_json(&session.extra_dirs()),
        "messages": session.messages,
        "todos": session.todo_items(),
        "usage": usage_json(&usage, session.usage.last_context.as_ref()),
    });
    attach_last_step_usage(&mut body, &session.usage.last_step);
    attach_context_estimate(
        &mut body,
        &session.usage.last_step,
        session.usage.context_estimate(),
    );
    body
}

/// The `SessionConfigChanged.thinking` payload: an effort level, `"off"` when
/// the session turned thinking off, `"default"` when the override was cleared
/// and the model's `default_effort` / the global config apply again.
///
/// `"off"` and `"default"` must stay distinct — a client that treats both as
/// "no override" would show the global `[thinking]` level for a session that
/// actually asks for none.
fn thinking_config_event_value(thinking: Option<&kkagent_config::ThinkingConfig>) -> String {
    match thinking {
        None => "default".into(),
        Some(thinking) if !thinking.enabled => "off".into(),
        Some(thinking) => thinking.effort.clone().unwrap_or_else(|| "default".into()),
    }
}

/// How a session's runtime thinking override reads on the wire: an effort
/// level, `"off"` when the session turned thinking off, `null` when it has no
/// override (the model's `default_effort` / the global config apply).
fn extra_dirs_json(dirs: &[PathBuf]) -> serde_json::Value {
    serde_json::json!(dirs
        .iter()
        .map(|dir| dir.to_string_lossy().into_owned())
        .collect::<Vec<_>>())
}

fn thinking_override_json(override_: Option<&kkagent_config::ThinkingConfig>) -> serde_json::Value {
    match override_ {
        None => serde_json::Value::Null,
        Some(thinking) if !thinking.enabled => serde_json::json!("off"),
        Some(thinking) => thinking
            .effort
            .clone()
            .map(serde_json::Value::String)
            .unwrap_or(serde_json::Value::Null),
    }
}

/// The effort a session will actually ask for, resolved server-side from the
/// same inputs the agent loop uses: session override → the model's
/// `default_effort` → global `[thinking].effort` → the adaptive default.
///
/// Clients display this value instead of re-deriving it, so the indicator
/// cannot drift from what is sent (a client recomputing from its own config
/// copy would disagree after a config reload or a model switch).
fn session_thinking_effort(
    config: &kkagent_config::AppConfig,
    model_alias: Option<&str>,
    override_: Option<&kkagent_config::ThinkingConfig>,
) -> Option<String> {
    kkagent_core::effective_thinking_effort_label(override_, config, model_alias)
}

/// The `SessionConfigChanged.thinking_effort` payload: the resolved level, or
/// `"off"` when the session asks for no thinking at all.
///
/// `"off"` must be spelled out rather than left as `None`: the event omits
/// unset fields, so a client could not tell "thinking turned off" from "this
/// event is about something else" and would keep showing a level that is no
/// longer requested. Same convention as `SessionConfigChanged.thinking`.
fn thinking_effort_event_value(effort: Option<String>) -> Option<String> {
    Some(effort.unwrap_or_else(|| "off".into()))
}

fn persist_session_messages(db: &TranscriptDb, session: &mut Session) -> anyhow::Result<()> {
    // Delegate to the shared core implementation so per-step (persist_step)
    // and turn-end persistence stay in lockstep — no duplicated
    // rewrite/append/auto-title logic to drift apart.
    kkagent_core::transcript::persist_session_delta(db, session)
}

fn serialize_transcript_messages(
    messages: &[ChatMessage],
) -> anyhow::Result<Vec<(String, String)>> {
    messages
        .iter()
        .map(|message| {
            Ok((
                message.role.clone(),
                kkagent_core::transcript::encode_transcript_content(message)?,
            ))
        })
        .collect()
}

/// Undo / restore report the files they put back. Paths are workspace-relative
/// when they sit inside `working_dir`, so a remote client never receives the
/// server's absolute layout.
fn workspace_relative_paths(paths: &[PathBuf], working_dir: &Path) -> Vec<String> {
    paths
        .iter()
        .map(|path| {
            path.strip_prefix(working_dir)
                .unwrap_or(path)
                .to_string_lossy()
                .into_owned()
        })
        .collect()
}

/// Turn / tool / token tally for `sessions.timeline`.
///
/// Clients used to derive all of this by walking their own (possibly
/// truncated) display copy of the transcript. Counting here keeps one answer
/// for every client and uses the shared char/token estimator
/// (`kkagent_core::TokenCounter`) instead of a per-client guess.
fn timeline_summary(messages: &[ChatMessage]) -> serde_json::Value {
    use kkagent_llm::ChatContent;
    use std::collections::HashSet;
    let mut tool_calls = 0usize;
    let mut tool_errors = 0usize;
    let mut answered: HashSet<&str> = HashSet::new();
    for message in messages {
        for part in &message.content {
            match part {
                ChatContent::ToolUse { .. } => tool_calls += 1,
                ChatContent::ToolResult {
                    tool_use_id,
                    is_error,
                    ..
                } => {
                    if *is_error {
                        tool_errors += 1;
                    }
                    answered.insert(tool_use_id.as_str());
                }
                _ => {}
            }
        }
    }
    // A tool_use with no ToolResult came back yet: still running.
    let running_tools: Vec<&str> = messages
        .iter()
        .flat_map(|message| message.content.iter())
        .filter_map(|part| match part {
            ChatContent::ToolUse { id, name, .. } if !answered.contains(id.as_str()) => {
                Some(name.as_str())
            }
            _ => None,
        })
        .collect();
    serde_json::json!({
        "turns": kkagent_core::editable_turns(messages).len(),
        "messages": messages.len(),
        "tool_calls": tool_calls,
        "tool_errors": tool_errors,
        "running_tools": running_tools,
        "approx_tokens": kkagent_core::TokenCounter::estimate_messages(messages),
    })
}

/// Project instruction files under `dir`, as `/context` reports them.
///
/// `effective` is the file a session in this workspace injects; the candidate
/// list, precedence and truncation rule all come from
/// `kkagent_config::workspace_instructions`, the same module the session
/// runtime injects from.
///
/// `extensions` is the *narrowed* extension set the session actually runs
/// under (process policy ∩ session role ∩ `--no-project-instructions`), not the
/// raw config: reading `[extensions]` straight off the config reported
/// "enabled" for a process whose instructions were switched off.
fn workspace_instructions_for(
    dir: &Path,
    extensions: kkagent_config::ExtensionsConfig,
) -> serde_json::Value {
    let files = kkagent_config::discover_workspace_instructions(dir);
    serde_json::json!({
        "workspace": dir.display().to_string(),
        "enabled": extensions.load_project_instructions,
        "files": files,
    })
}

/// Git badge for a workspace: branch, dirty flag and ahead/behind counts, or
/// `{"repo": false}` when the directory is not a work tree or the trust record
/// forbids reading Git metadata.
///
/// The TUI asks for this over RPC instead of running `git` itself, so the
/// probe happens where the workspace lives (a remote workspace's path is not
/// even visible to the client).
async fn git_status_for_workspace(
    dir: &Path,
    trust: Option<&kkagent_config::WorkspaceTrust>,
) -> serde_json::Value {
    if !kkagent_config::git_metadata_accessible(trust) {
        return serde_json::json!({ "repo": false, "blocked": true });
    }
    let environment = kkagent_config::git_environment(trust);
    if !dir.join(".git").exists() && git_toplevel(dir, &environment).await.is_none() {
        return serde_json::json!({ "repo": false });
    }
    let run = |args: Vec<&'static str>| {
        let dir = dir.to_path_buf();
        let environment = environment.clone();
        async move {
            let mut command = tokio::process::Command::new("git");
            command.args(&args).current_dir(&dir).envs(environment);
            let out = command.output().await.ok()?;
            out.status
                .success()
                .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
        }
    };
    let branch = match run(vec!["rev-parse", "--abbrev-ref", "HEAD"]).await {
        Some(branch) if !branch.is_empty() && branch != "HEAD" => branch,
        _ => return serde_json::json!({ "repo": false }),
    };
    let dirty = run(vec!["status", "--porcelain"])
        .await
        .is_some_and(|status| !status.is_empty());
    let mut ahead = 0u32;
    let mut behind = 0u32;
    if let Some(counts) = run(vec![
        "rev-list",
        "--left-right",
        "--count",
        "@{upstream}...HEAD",
    ])
    .await
    {
        let parts: Vec<_> = counts.split_whitespace().collect();
        if parts.len() >= 2 {
            behind = parts[0].parse().unwrap_or(0);
            ahead = parts[1].parse().unwrap_or(0);
        }
    }
    serde_json::json!({
        "repo": true,
        "branch": branch,
        "dirty": dirty,
        "ahead": ahead,
        "behind": behind,
    })
}

/// `git rev-parse --show-toplevel`, for work trees whose `.git` is a file (a
/// linked worktree) rather than a directory.
///
/// Runs with the same isolated environment as every other probe: an untrusted
/// workspace must not be able to reach the user's global git config through
/// this step either.
async fn git_toplevel(dir: &Path, environment: &[(String, String)]) -> Option<PathBuf> {
    let out = tokio::process::Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .current_dir(dir)
        .envs(environment.iter().cloned())
        .output()
        .await
        .ok()?;
    out.status
        .success()
        .then(|| PathBuf::from(String::from_utf8_lossy(&out.stdout).trim()))
        .filter(|path| !path.as_os_str().is_empty())
}

/// The model alias a session runs on, for handlers that need the model's
/// declared capabilities/effort support. `None` when the session has no alias
/// of its own.
async fn session_model_alias(state: &Arc<ServerState>, session_id: &str) -> Option<String> {
    state.session_model_alias(session_id).await
}

/// Capability warnings for switching `session_id` to `model` (empty when
/// nothing is worth warning about).
///
/// Uses `kkagent_config::ModelCapability::precheck` — the same keyword tables
/// and wording the TUI's local precheck uses, so the two cannot disagree. The
/// session state lives on the server (image blocks in the transcript, the
/// measured context size), so this is the only side that can answer it for an
/// HTTP / web-UI client.
async fn session_model_precheck(
    state: &Arc<ServerState>,
    session_id: &str,
    model: &str,
) -> Vec<String> {
    let config = state.config();
    let Some((model_config, _)) = config.resolve_model(model) else {
        return Vec::new();
    };
    let (has_images, approx_tokens) = {
        let sessions = state.sessions.lock().await;
        match sessions.get(session_id) {
            Some(session) => (
                session.messages.iter().any(|message| {
                    message
                        .content
                        .iter()
                        .any(|part| matches!(part, kkagent_llm::ChatContent::Image { .. }))
                }),
                session.usage.last_step.token_usage().context_size().max(
                    kkagent_core::token_counting::TokenCounter::estimate_messages(
                        &session.messages,
                    ),
                ),
            ),
            // A session that is not loaded (a turn owns it, or it was never
            // resumed) has no context to compare against; only the model's own
            // declared capabilities are checked.
            None => (false, 0),
        }
    };
    kkagent_config::ModelCapability::precheck(model_config, has_images, approx_tokens, 2048)
}

/// The workspace a session runs in: the live handle when it is loaded,
/// otherwise the transcript record, otherwise the server's own directory.
///
/// `session.shell` and anything else that must run a command outside the agent
/// loop need this without holding a `Session`.
/// The workspace a session owns, for a caller that has to resolve a path
/// against it (`session.shell`, `session.add_dir`).
///
/// `Err` when the session is neither live nor in the store. It used to fall
/// back to `std::env::current_dir()`, i.e. the **server process's** working
/// directory: a relative `/add-dir ../sibling` (or a `!cmd`) for a session the
/// server could not find then resolved against whatever directory the daemon
/// was started in — a path the user never named, granted to a session that does
/// not exist. Guessing is worse than refusing here.
async fn session_working_dir_for(
    state: &Arc<ServerState>,
    session_id: &str,
) -> Result<PathBuf, (i32, String)> {
    if let Some(dir) = state
        .sessions
        .lock()
        .await
        .get(session_id)
        .map(|session| session.working_dir.clone())
    {
        return Ok(dir);
    }
    if let Some(dir) = state
        .session_store
        .get_session(session_id)
        .await
        .ok()
        .flatten()
        .map(|record| record.working_dir)
        .filter(|dir| !dir.trim().is_empty())
    {
        return Ok(PathBuf::from(dir));
    }
    Err((-32602, format!("Session not found: {session_id}")))
}

/// Full message list for a session: the live handle when it is loaded,
/// otherwise the transcript DB. `session.history` and the exporters share it
/// so every reader sees the same, complete transcript.
async fn collect_session_messages(
    state: &Arc<ServerState>,
    session_id: &str,
) -> Result<Vec<ChatMessage>, (i32, String)> {
    let in_memory = {
        let sessions = state.sessions.lock().await;
        sessions
            .get(session_id)
            .map(|session| session.messages.clone())
    };
    if let Some(messages) = in_memory {
        return Ok(messages);
    }
    let db = state.transcript.lock().await;
    let records = db
        .load_messages(session_id)
        .map_err(|error| (-32000, error.to_string()))?;
    if records.is_empty() && db.get_session(session_id).ok().flatten().is_none() {
        return Err((-32602, format!("Session not found: {session_id}")));
    }
    Ok(messages_from_records(&records))
}

fn messages_from_records(records: &[kkagent_core::transcript::MessageRecord]) -> Vec<ChatMessage> {
    let mut messages: Vec<ChatMessage> = records
        .iter()
        .filter_map(|r| {
            kkagent_core::transcript::message_from_transcript(r.role.clone(), &r.content_json)
        })
        .collect();
    repair_misplaced_tool_results(&mut messages);
    repair_orphan_tool_uses(&mut messages);
    messages
}

/// Move a tool-result message back next to the assistant `tool_use` it
/// answers when plain user text was recorded in between.
///
/// Older versions injected the swarm-mode reminder between an `Agent` /
/// `AgentSwarm` tool_use and its tool_result and persisted that order.
/// Providers reject it ("No tool output found for function call ..."), so such
/// a session failed every request, even after a restart. The text messages are
/// kept, just moved after the results.
fn repair_misplaced_tool_results(messages: &mut Vec<ChatMessage>) {
    fn is_plain_user_text(message: &ChatMessage) -> bool {
        message.role == "user"
            && !message.content.is_empty()
            && message
                .content
                .iter()
                .all(|block| matches!(block, ChatContent::Text { .. } | ChatContent::Image { .. }))
    }

    let mut index = 0;
    while index < messages.len() {
        let tool_use_ids: std::collections::HashSet<String> = if messages[index].role == "assistant"
        {
            messages[index]
                .content
                .iter()
                .filter_map(|block| match block {
                    ChatContent::ToolUse { id, .. } => Some(id.clone()),
                    _ => None,
                })
                .collect()
        } else {
            std::collections::HashSet::new()
        };
        if !tool_use_ids.is_empty() {
            let mut results_at = index + 1;
            while results_at < messages.len() && is_plain_user_text(&messages[results_at]) {
                results_at += 1;
            }
            let misplaced = results_at > index + 1
                && messages.get(results_at).is_some_and(|candidate| {
                    candidate.role == "user"
                        && candidate.content.iter().any(|block| {
                            matches!(
                                block,
                                ChatContent::ToolResult { tool_use_id, .. }
                                    if tool_use_ids.contains(tool_use_id)
                            )
                        })
                });
            if misplaced {
                tracing::warn!(
                    moved_over = results_at - index - 1,
                    "repairing tool_result recorded after unrelated user text"
                );
                let results = messages.remove(results_at);
                messages.insert(index + 1, results);
            }
        }
        index += 1;
    }
}

/// Synthesize error tool_results for tool_use blocks left unanswered by a
/// crash between per-message persistence points. Providers reject a
/// tool_use without its matching tool_result, so loading a crashed turn's
/// transcript must repair the tail before it can be replayed.
fn repair_orphan_tool_uses(messages: &mut Vec<ChatMessage>) {
    let Some(last) = messages.last() else {
        return;
    };
    if last.role != "assistant" {
        return;
    }
    // Only an unanswered trailing tool_use needs repair.
    if !last
        .content
        .iter()
        .any(|block| matches!(block, ChatContent::ToolUse { .. }))
    {
        return;
    }

    // Walk back over trailing tool_result messages collecting answered ids.
    let mut answered: std::collections::HashSet<&str> = std::collections::HashSet::new();
    for message in messages[..messages.len() - 1].iter().rev() {
        if message.role != "user" {
            break;
        }
        let only_results = message
            .content
            .iter()
            .all(|block| matches!(block, ChatContent::ToolResult { .. }));
        if !only_results {
            break;
        }
        for block in &message.content {
            if let ChatContent::ToolResult { tool_use_id, .. } = block {
                answered.insert(tool_use_id.as_str());
            }
        }
    }

    let missing: Vec<(String, String)> = last
        .content
        .iter()
        .filter_map(|block| match block {
            ChatContent::ToolUse { id, name, .. } if !answered.contains(id.as_str()) => {
                Some((id.clone(), name.clone()))
            }
            _ => None,
        })
        .collect();
    if missing.is_empty() {
        return;
    }
    tracing::warn!(
        count = missing.len(),
        "repairing orphan tool_use blocks from an interrupted turn"
    );
    messages.push(ChatMessage {
        role: "user".into(),
        content: missing
            .into_iter()
            .map(|(id, name)| ChatContent::ToolResult {
                tool_use_id: id,
                content: format!(
                    "Tool `{name}` was interrupted by a server restart; no result was recorded."
                ),
                is_error: true,
            })
            .collect(),
        tools: None,
    });
}

/// Render a session timestamp as RFC3339.
///
/// The two session sources store time differently — the on-disk session store
/// keeps epoch millis, the transcript DB keeps RFC3339 strings — and the two
/// `sessions.list` branches used to forward each in its own shape. Every
/// client then had to parse both. The server normalizes instead: one format on
/// the wire, so clients parse one thing.
///
/// A millis value that cannot be represented is reported as an RFC3339 string
/// anyway, never as a JSON number: the clients parse strings only, so a number
/// left the row with no time at all and its preview uncached.
fn rfc3339_or_raw(millis: i64) -> serde_json::Value {
    match chrono::DateTime::from_timestamp_millis(millis) {
        Some(time) => serde_json::json!(time.to_rfc3339()),
        None => serde_json::json!(rfc3339_or_epoch(millis)),
    }
}

/// RFC3339 for a millis value outside the representable range.
///
/// The unrepresentable extremes are clamped to the representable bounds and the
/// clock epoch is used otherwise — whatever a client can still format, rather
/// than `null` or a bare number it would drop on the floor.
fn rfc3339_or_epoch(millis: i64) -> String {
    let clamped = millis.clamp(
        chrono::DateTime::<chrono::Utc>::MIN_UTC.timestamp_millis(),
        chrono::DateTime::<chrono::Utc>::MAX_UTC.timestamp_millis(),
    );
    chrono::DateTime::from_timestamp_millis(clamped)
        .unwrap_or(chrono::DateTime::<chrono::Utc>::UNIX_EPOCH)
        .to_rfc3339()
}

fn http_session_list_item(
    summary: kkagent_core::session::store::SessionSummary,
    record: Option<&kkagent_core::transcript::SessionRecord>,
) -> serde_json::Value {
    let message_count = record.map(|item| item.message_count).unwrap_or(0);
    // The transcript auto-title can be committed before the journal summary
    // is refreshed. Prefer the summary's explicit/custom title, but fall back
    // to the authoritative transcript record instead of showing a raw ID in
    // the WebUI sidebar.
    let title = summary
        .title
        .clone()
        .or_else(|| record.and_then(|item| item.title.clone()));
    let preview = summary
        .last_prompt
        .as_deref()
        .or(summary.first_prompt.as_deref())
        .unwrap_or("")
        .chars()
        .take(80)
        .collect::<String>();
    let updated_at = chrono::DateTime::from_timestamp_millis(summary.updated_at)
        .map(|time| time.to_rfc3339())
        .or_else(|| record.map(|item| item.updated_at.clone()));
    serde_json::json!({
        "session_id": summary.id,
        "title": title,
        "workspace": summary.work_dir,
        "working_dir": summary.work_dir,
        "updated_at": updated_at,
        "preview": preview,
        "forked_from": summary.forked_from.clone(),
        "parent_id": summary.forked_from,
        "message_count": message_count,
        "empty": message_count == 0,
    })
}

fn http_messages_from_records(
    records: &[kkagent_core::transcript::MessageRecord],
) -> Vec<serde_json::Value> {
    // Deliberately raw (no orphan repair): the HTTP view mirrors the on-disk
    // transcript exactly, timestamps included. LLM-context correctness is
    // handled by `messages_from_records`, which repairs orphan tool_use.
    records
        .iter()
        .map(|record| {
            let content: serde_json::Value =
                serde_json::from_str(&record.content_json).unwrap_or(serde_json::Value::Null);
            serde_json::json!({
                "role": record.role,
                "content": content,
                "created_at": record.created_at,
            })
        })
        .collect()
}

async fn http_rpc(
    state: &Arc<ServerState>,
    method: &str,
    params: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let (tx, _rx) = mpsc::channel(16);
    handle_rpc_call(state.clone(), method, Some(params), tx)
        .await
        .map_err(|(_, message)| message)
}

async fn persist_disabled_extensions(state: &ServerState) -> Result<(), String> {
    let disabled_skills = state.skills.disabled_names().await;
    let disabled_mcp_servers: Vec<String> = state
        .mcp
        .list_server_status()
        .await
        .into_iter()
        .filter(|s| !s.enabled)
        .map(|s| s.name)
        .collect();
    DisabledState {
        disabled_skills,
        disabled_mcp_servers,
    }
    .save()
    .map_err(|e| e.to_string())
}

/// Shared turn spawn used by `session.prompt` and `skills.activate`.
///
/// Returns immediately after scheduling the turn. MCP discovery (which can take
/// seconds) runs inside the turn task so the RPC / TUI main loop stay responsive.
async fn spawn_session_agent_turn(
    state: Arc<ServerState>,
    session_id: String,
    turn_permit: tokio::sync::OwnedSemaphorePermit,
) -> Result<(), (i32, String)> {
    spawn_session_agent_turn_with_mode(state, session_id, turn_permit, false).await
}

/// Flush the next queued prompt for a session, if any.
///
/// The server owns the queue, so the server is what sends it: called whenever a
/// turn commits (the queue's "after this turn" condition) and whenever a client
/// asks to resume a paused queue. Returns `true` when a prompt was started.
///
/// Ordering matters — this is the whole reason the queue lives here rather than
/// in a client:
/// - a held queue (paused by an interrupt) is never flushed, so Esc really
///   means "stop" instead of starting the next request;
/// - the item is popped *before* the turn starts, so a crash between the two
///   cannot send the same prompt twice;
/// - the turn permit is acquired with a grace period, because the finishing
///   turn publishes `TurnEnd`/`TurnCommitted` a few milliseconds before it
///   releases its permit.
fn flush_prompt_queue<'a>(
    state: &'a Arc<ServerState>,
    session_id: &'a str,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + 'a>> {
    // Type-erased on purpose: a flush starts a turn, and a finished turn flushes
    // the queue — awaiting one inside the other would make the future type
    // self-referential. The box cuts that cycle at exactly one edge.
    Box::pin(async move { flush_prompt_queue_inner(state, session_id, true).await })
}

/// The same flush, but a start failure does not arm another retry — the retry
/// loop itself is what calls this, so rescheduling here would never terminate.
fn retry_flush_prompt_queue<'a>(
    state: &'a Arc<ServerState>,
    session_id: &'a str,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + 'a>> {
    Box::pin(async move { flush_prompt_queue_inner(state, session_id, false).await })
}

async fn flush_prompt_queue_inner(
    state: &Arc<ServerState>,
    session_id: &str,
    reschedule_on_failure: bool,
) -> bool {
    // A held queue stays put. `held` is cleared by a new prompt or an explicit
    // resume, never here. This check comes first: pressing Esc must really stop
    // the turn, not start the next request a millisecond later.
    let queue = state.prompt_queue_state(session_id).await;
    if queue.held || queue.items.is_empty() {
        return false;
    }
    if state.turn_locks.is_busy(session_id).await {
        // A turn is still running; it flushes the queue when it commits.
        return false;
    }
    // The finishing turn publishes `TurnEnd`/`TurnCommitted` before it releases
    // its permit, so a flush that races it needs the same short grace a queued
    // `session.prompt` uses.
    let Ok(turn_permit) = state
        .turn_locks
        .try_acquire_with_grace(session_id, TURN_PERMIT_GRACE)
        .await
    else {
        return false;
    };
    // Pop the item we are about to send *before* starting its turn, so a crash
    // between the two cannot deliver the same prompt twice. The pop and the
    // snapshot happen under one lock hold; the snapshot is only *published*, not
    // written back, so an item a client enqueues in between is never clobbered.
    let item = {
        let mut queues = state.prompt_queues.lock().await;
        let Some(queue) = queues.get_mut(session_id) else {
            return false;
        };
        if queue.held || queue.items.is_empty() {
            return false;
        }
        let item = queue.items.remove(0);
        let snapshot = queue.clone();
        if snapshot.items.is_empty() && !snapshot.held {
            queues.remove(session_id);
        }
        drop(queues);
        state.publish_prompt_queue(session_id, &snapshot).await;
        item
    };
    // `as_steer` is a display hint (and a record that this item started life as
    // a steer that lost the race against a step boundary). By the time the queue
    // flushes, the turn it wanted to steer is over, so it becomes a normal turn
    // — exactly how a late steer ends up in `session.prompt`.
    if let Err((_code, error)) = inject_prompt_and_start_turn(
        state,
        session_id,
        item.text.clone(),
        item.images.clone(),
        turn_permit,
        false,
    )
    .await
    {
        tracing::warn!(session_id, %error, "queued prompt could not start a turn");
        // Put it back so the prompt is not lost. The restore is a queue insert
        // under one lock hold, not a blind re-write of a snapshot read earlier:
        // a session torn down in between must not get its queue map entry back,
        // and an item enqueued meanwhile must survive.
        let session_still_live = state.sessions.lock().await.contains_key(session_id);
        if session_still_live {
            let _ = state
                .mutate_prompt_queue(session_id, |restored| {
                    restored.items.insert(0, item.clone());
                    Ok(())
                })
                .await;
            // Nothing re-enters the flush when the turn never started: no
            // `TurnCommitted` is published, so the restored prompt would sit
            // until the user typed or resumed. Give the transient causes
            // (a permit released a moment late, a session mid-teardown) a
            // bounded number of tries, with a growing delay, then let it rest.
            if reschedule_on_failure {
                schedule_prompt_queue_flush_retry(state.clone(), session_id.to_string());
            }
        } else {
            tracing::warn!(
                session_id,
                "queued prompt dropped: the session was torn down while its turn was starting"
            );
        }
        return false;
    }
    true
}

/// Give a restored queued prompt another go, a few times with backoff.
///
/// Spawned rather than awaited: the retry re-enters `flush_prompt_queue`, which
/// starts a turn, which is this same function — and the caller is holding the
/// turn permit's failure path, so blocking here would also hold the flush.
fn schedule_prompt_queue_flush_retry(state: Arc<ServerState>, session_id: String) {
    tokio::spawn(async move {
        let mut delay = PROMPT_QUEUE_FLUSH_RETRY_DELAY;
        for attempt in 1..=PROMPT_QUEUE_FLUSH_RETRIES {
            tokio::time::sleep(delay).await;
            // A teardown, a manual resume or the next turn's own commit may
            // have emptied the queue meanwhile; the flush is a no-op then.
            if !state.sessions.lock().await.contains_key(&session_id) {
                return;
            }
            let queue = state.prompt_queue_state(&session_id).await;
            if queue.held || queue.items.is_empty() {
                return;
            }
            // Someone else's turn owns this session again: its own commit
            // flushes the queue, so this retry must stand down rather than
            // compete for the permit.
            if state.turn_locks.is_busy(&session_id).await {
                return;
            }
            if retry_flush_prompt_queue(&state, &session_id).await {
                return;
            }
            tracing::debug!(
                session_id,
                attempt,
                "queued prompt retry did not start a turn yet"
            );
            delay = delay.saturating_mul(2);
        }
        tracing::warn!(
            session_id,
            "queued prompt still could not start a turn after {} retries; it stays queued",
            PROMPT_QUEUE_FLUSH_RETRIES
        );
    });
}

/// Checks a turn start depends on, run before the prompt is written.
///
/// `spawn_session_agent_turn_with_mode` refuses a session with no steer
/// mailbox, no resolvable model alias, or no permission mode. Those refusals
/// used to happen *after* `inject_prompt_and_start_turn` had already appended
/// the user message and persisted it, so the caller's restore-and-retry put a
/// second copy of the same prompt into the transcript. Answering the same
/// questions here means a refusal leaves the session untouched.
async fn preflight_turn_start(
    state: &Arc<ServerState>,
    session_id: &str,
) -> Result<(), (i32, String)> {
    if !state.steer_mailboxes.lock().await.contains_key(session_id) {
        return Err((-32602, format!("Session not found: {session_id}")));
    }
    let model_alias = {
        let aliases = state.model_aliases.lock().await;
        aliases
            .get(session_id)
            .map(|a| a.lock().unwrap_or_else(|e| e.into_inner()).clone())
            .filter(|a| !a.is_empty())
            .or_else(|| state.config().default_model_alias().map(|s| s.to_string()))
            .ok_or_else(|| (-32000, "No default_model in config".to_string()))?
    };
    state
        .validate_model_alias(&model_alias, format!("Model '{model_alias}' not found"))
        .await
        .map_err(|error| (-32000, error))?;
    let has_mode = state.permission_modes.lock().await.contains_key(session_id);
    if !has_mode {
        let sessions = state.sessions.lock().await;
        if !sessions.contains_key(session_id) {
            return Err((-32602, format!("Session not found: {session_id}")));
        }
    }
    Ok(())
}

/// Inject one user prompt into a session and start the turn that answers it.
///
/// Shared by `session.prompt` and the server's own prompt-queue flush: a queued
/// prompt must enter the session exactly like a typed one — same cron-fire
/// drain, same media notes, same transcript row, same generated title.
///
/// Everything that can fail is checked *before* the prompt is appended. The
/// caller restores a failed prompt to the queue and retries it, so a failure
/// after admission used to leave the text in the transcript and then inject
/// it again on the next attempt — one failure plus one retry meant two copies
/// of the same user message.
async fn inject_prompt_and_start_turn(
    state: &Arc<ServerState>,
    session_id: &str,
    text: String,
    images: Vec<(String, String)>,
    turn_permit: tokio::sync::OwnedSemaphorePermit,
    headless_mode: bool,
) -> Result<(), (i32, String)> {
    // The same checks `spawn_session_agent_turn_with_mode` performs, done
    // before anything is written so a refusal leaves no trace in the session.
    preflight_turn_start(state, session_id).await?;
    {
        let mut sessions = state.sessions.lock().await;
        if let Some(session) = sessions.get_mut(session_id) {
            session.clear_interrupt();
            // Drain due cron-fire XML into the conversation. Only this
            // session's own fires (or unbound legacy fires) are taken.
            let fires = {
                let mut g = state.cron_fires.lock().await;
                let mut taken = g.remove(&Some(session_id.to_string())).unwrap_or_default();
                if let Some(unbound) = g.remove(&None) {
                    taken.extend(unbound);
                }
                taken
            };
            for xml in fires {
                session.add_user_message(xml);
            }
            // Media @path refs → blob store note.
            let media_refs = kkagent_core::resolve_media_refs(&text, &session.working_dir);
            if !media_refs.is_empty() {
                let store = kkagent_core::BlobStore::session_store(&session.working_dir);
                let mut note = String::from("<system-reminder>\nAttached media paths:\n");
                for p in media_refs {
                    if let Ok(bytes) = std::fs::read(&p) {
                        let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("bin");
                        if let Ok((id, path)) = store.put(&bytes, ext).await {
                            note.push_str(&format!(
                                "- {} → blob:{id} ({})\n",
                                p.display(),
                                path.display()
                            ));
                        }
                    }
                }
                note.push_str("</system-reminder>");
                session.add_user_message(note);
            }
            session
                .add_user_message_with_images(text, images)
                .map_err(|error| (-32602, format!("Invalid image input: {error}")))?;
            session.begin_turn();
        } else {
            return Err((-32602, format!("Session not found: {}", session_id)));
        }
    }
    // Persist without holding `sessions` + `transcript` together (avoid deadlock)
    {
        let snapshot = {
            let sessions = state.sessions.lock().await;
            sessions.get(session_id).map(|s| {
                let rewrite = s.transcript_rewrite_required;
                let start = if rewrite {
                    0
                } else {
                    s.persisted_message_count.min(s.messages.len())
                };
                (
                    s.messages[start..].to_vec(),
                    start,
                    s.title.clone(),
                    rewrite,
                )
            })
        };
        if let Some((pending, start, title, rewrite)) = snapshot {
            let mut new_title = title;
            let persisted = {
                let db = state.transcript.lock().await;
                let result = if rewrite {
                    serialize_transcript_messages(&pending)
                        .and_then(|messages| db.replace_messages(session_id, &messages, None))
                } else {
                    serialize_transcript_messages(&pending)
                        .and_then(|messages| db.append_messages(session_id, &messages))
                };
                if result.is_ok() && new_title.is_none() {
                    if let Some(text) = pending.iter().find_map(|message| {
                        if message.role != "user" {
                            return None;
                        }
                        let text = message.content.iter().find_map(|c| match c {
                            ChatContent::Text { text } => Some(text.as_str()),
                            _ => None,
                        })?;
                        if kkagent_protocol::is_harness_only_user_text(text) {
                            return None;
                        }
                        let visible = kkagent_protocol::visible_user_text(text);
                        if visible.is_empty() {
                            None
                        } else {
                            Some(visible)
                        }
                    }) {
                        let title: String = text.chars().take(200).collect();
                        if db.set_title(session_id, &title).is_ok() {
                            new_title = Some(title);
                        }
                    }
                }
                if let Err(error) = &result {
                    tracing::warn!("Failed to persist session prompt: {error}");
                }
                result.is_ok()
            };
            if persisted {
                if let Some(session) = state.sessions.lock().await.get_mut(session_id) {
                    session.persisted_message_count = start + pending.len();
                    session.transcript_rewrite_required = false;
                    if session.title.is_none() {
                        session.title = new_title;
                    }
                }
            }
        }
    }

    // Boxed: the flush started by a finished turn re-enters this function, so
    // the future type would otherwise be self-referential.
    Box::pin(spawn_session_agent_turn_with_mode(
        state.clone(),
        session_id.to_string(),
        turn_permit,
        headless_mode,
    ))
    .await
}

async fn spawn_session_agent_turn_with_mode(
    state: Arc<ServerState>,
    session_id: String,
    turn_permit: tokio::sync::OwnedSemaphorePermit,
    headless_mode: bool,
) -> Result<(), (i32, String)> {
    let steer_mailbox = state
        .steer_mailboxes
        .lock()
        .await
        .get(&session_id)
        .cloned()
        .ok_or_else(|| (-32602, format!("Session not found: {session_id}")))?;
    let (agent_event_tx, mut agent_event_rx) = mpsc::channel::<AgentEvent>(256);

    let event_state = state.clone();
    let wire_dir = kkagent_config::default_config_dir()
        .join("sessions")
        .join(&session_id);
    let wire = kkagent_wire::WireJournal::open(&wire_dir);
    let telemetry_fwd = state.telemetry.clone();
    tokio::spawn(async move {
        let _ = wire.ensure_metadata().await;
        while let Some(evt) = agent_event_rx.recv().await {
            let data = serde_json::to_value(&evt).unwrap_or_default();
            if !matches!(
                &evt,
                AgentEvent::Heartbeat { .. } | AgentEvent::LlmRetry { .. }
            ) {
                let evt_type = data
                    .get("type")
                    .and_then(|v| v.as_str())
                    .unwrap_or("agent.event")
                    .to_string();
                let record = kkagent_wire::op_to_wire_record(
                    &evt_type,
                    data.clone(),
                    chrono::Utc::now().timestamp_millis(),
                );
                let _ = wire.append(&record).await;
                match &evt {
                    AgentEvent::TurnStart { .. } => {
                        telemetry_fwd
                            .track_json("turn_start", serde_json::json!({}))
                            .await;
                    }
                    AgentEvent::TurnEnd { .. } => {
                        telemetry_fwd
                            .track_json("turn_end", serde_json::json!({}))
                            .await;
                    }
                    AgentEvent::SubagentSpawned { subagent_id, .. } => {
                        telemetry_fwd
                            .track_json(
                                "subagent_created",
                                serde_json::json!({"subagent_id": subagent_id}),
                            )
                            .await;
                    }
                    _ => {}
                }
            }
            event_state.note_agent_event_for_resume(&evt).await;
            // Archive completion-judge verdicts per session (capped, oldest evicted).
            if let AgentEvent::GoalJudge {
                session_id: judge_sid,
                verdict,
                gaps,
                summary,
                model,
            } = &evt
            {
                const MAX_JUDGE_RECORDS: usize = 50;
                let mut records = event_state.goal_judge_records.lock().await;
                let entry = records.entry(judge_sid.clone()).or_default();
                entry.push(kkagent_core::goal_judge::GoalJudgeRecord {
                    verdict: *verdict,
                    gaps: gaps.clone(),
                    summary: summary.clone(),
                    model: model.clone(),
                    usage: None,
                });
                let excess = entry.len().saturating_sub(MAX_JUDGE_RECORDS);
                entry.drain(..excess);
            }
            // Fan-out to every attached TUI. Never stop draining when a client
            // disconnects — otherwise detach/reattach leaves Thinking stuck and
            // interrupt status updates never reach the new connection.
            event_state.publish_rpc_event(Frame::Event {
                event: "agent".into(),
                scope: None,
                data,
            });
        }
    });

    let model_alias = {
        let aliases = state.model_aliases.lock().await;
        aliases
            .get(&session_id)
            .map(|a| a.lock().unwrap_or_else(|e| e.into_inner()).clone())
            .filter(|a| !a.is_empty())
            .or_else(|| state.config().default_model_alias().map(|s| s.to_string()))
            .ok_or_else(|| (-32000, "No default_model in config".into()))?
    };
    state
        .validate_model_alias(&model_alias, format!("Model '{model_alias}' not found"))
        .await
        .map_err(|error| (-32000, error))?;

    let permission_rules = state
        .config()
        .permission
        .as_ref()
        .map(|p| p.rules.clone())
        .unwrap_or_default();
    let shared_mode = {
        let modes = state.permission_modes.lock().await;
        if let Some(arc) = modes.get(&session_id) {
            arc.clone()
        } else {
            let sessions = state.sessions.lock().await;
            sessions
                .get(&session_id)
                .map(|s| s.permission_mode.clone())
                .ok_or_else(|| (-32602, format!("Session not found: {session_id}")))?
        }
    };

    let active_btw = {
        let sessions = state.sessions.lock().await;
        let session = sessions
            .get(&session_id)
            .ok_or_else(|| (-32602, format!("Session not found: {session_id}")))?;
        ActiveBtwSession::from_session(session)
    };
    state
        .active_btw_sessions
        .lock()
        .await
        .insert(session_id.clone(), active_btw.clone());

    let state_clone = state.clone();
    let sid = session_id.clone();
    steer_mailbox.start_turn();
    tokio::spawn(async move {
        let _turn_permit = turn_permit;

        // Surface MCP wait to the TUI without blocking the prompt RPC.
        if !state_clone.mcp.is_initialized() && state_clone.mcp.configured_count() > 0 {
            let _ = agent_event_tx
                .send(AgentEvent::StatusUpdate {
                    session_id: sid.clone(),
                    status: SessionStatus::Thinking,
                })
                .await;
            state_clone.publish_mcp_status().await;

            let cancel = {
                let flags = state_clone.interrupt_flags.lock().await;
                flags.get(&sid).cloned()
            };
            let ready = if let Some(flag) = cancel {
                state_clone
                    .mcp
                    .wait_until_initialized_or_cancel(flag.as_ref())
                    .await
            } else {
                state_clone.mcp.wait_until_initialized().await;
                true
            };

            if !ready {
                let _ = agent_event_tx
                    .send(AgentEvent::Error {
                        session_id: sid.clone(),
                        message: "Interrupted while waiting for MCP".into(),
                    })
                    .await;
                let _ = agent_event_tx
                    .send(AgentEvent::StatusUpdate {
                        session_id: sid.clone(),
                        status: SessionStatus::Idle,
                    })
                    .await;
                let _ = agent_event_tx
                    .send(AgentEvent::TurnEnd {
                        session_id: sid.clone(),
                    })
                    .await;
                // The mailbox was opened before MCP discovery so steering can
                // be buffered during startup. Close it on this early-abort path
                // and persist anything accepted before the interrupt won.
                let session = state_clone.sessions.lock().await.remove(&sid);
                if let Some(mut session) = session {
                    if let Err(error) = session.close_and_apply_steers() {
                        tracing::error!("Failed to preserve pending steer input: {error}");
                    }
                    {
                        let db = state_clone.transcript.lock().await;
                        if let Err(error) = persist_session_messages(&db, &mut session) {
                            tracing::error!("Failed to persist interrupted turn: {error}");
                        }
                    }
                    // Mode / effort changes accepted while the turn waited on
                    // MCP start-up only reached their shared handles; flush
                    // them before the Session becomes visible again.
                    if let Err(error) = session.sync_requested_plan_mode() {
                        tracing::error!("Failed to persist requested plan mode: {error}");
                    }
                    if let Err(error) = session.sync_thinking_override_persisted() {
                        tracing::error!("Failed to persist requested thinking override: {error}");
                    }
                    if let Err(error) = session.sync_extra_dirs_persisted() {
                        tracing::error!("Failed to persist requested extra directories: {error}");
                    }
                    // Route through checkin so in_flight_views and the
                    // reconnect tail are cleaned up consistently.
                    state_clone.checkin_session(&sid, session).await;
                } else {
                    let dropped = steer_mailbox.close_and_drain().len();
                    if dropped > 0 {
                        tracing::error!(
                            "Could not preserve {dropped} steer message(s): session {sid} disappeared"
                        );
                    }
                }
                state_clone.active_btw_sessions.lock().await.remove(&sid);
                let _ = agent_event_tx
                    .send(AgentEvent::TurnCommitted {
                        session_id: sid.clone(),
                    })
                    .await;
                drop(_turn_permit);
                let flush_state = state_clone.clone();
                let flush_sid = sid.clone();
                tokio::spawn(async move {
                    flush_prompt_queue(&flush_state, &flush_sid).await;
                });
                return;
            }

            state_clone.publish_mcp_status().await;
        }

        let (todos, session_working_dir) = {
            let sessions = state_clone.sessions.lock().await;
            let working_dir = sessions
                .get(&sid)
                .map(|s| s.working_dir.clone())
                .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| ".".into()));
            (
                sessions
                    .get(&sid)
                    .map(Session::todo_items)
                    .unwrap_or_default(),
                working_dir,
            )
        };
        let tools = build_turn_tool_registry(
            &state_clone,
            agent_event_tx.clone(),
            todos,
            &sid,
            &session_working_dir,
        )
        .await;
        let permission = PermissionChain::with_shared_mode(shared_mode, permission_rules);
        let agent_loop = Arc::new(
            AgentLoop::new(
                state_clone.config(),
                Arc::new(tools),
                Arc::new(Mutex::new(permission)),
                agent_event_tx.clone(),
                state_clone.abort_registry.clone(),
            )
            .with_headless_mode(headless_mode)
            .with_optional_hooks(state_clone.hooks_for_session(&sid).await)
            .with_acp_backends(state_clone.acp_backends.clone())
            .with_goal_manager(state_clone.goal_for(&sid).await)
            .with_tool_result_store(state_clone.tool_result_store.clone())
            .with_transcript_db(state_clone.transcript.lock().await.clone()),
        );

        let mut session = match state_clone.checkout_session(&sid).await {
            Some(s) => s,
            None => {
                tracing::error!("Session {} disappeared before turn", sid);
                let dropped = steer_mailbox.close_and_drain().len();
                if dropped > 0 {
                    tracing::error!(
                        "Could not preserve {dropped} steer message(s): session {sid} disappeared"
                    );
                }
                state_clone.active_btw_sessions.lock().await.remove(&sid);
                return;
            }
        };
        if session.is_interrupted() {
            let _ = agent_event_tx
                .send(AgentEvent::Error {
                    session_id: sid.clone(),
                    message: "Interrupted".into(),
                })
                .await;
            let _ = agent_event_tx
                .send(AgentEvent::StatusUpdate {
                    session_id: sid.clone(),
                    status: SessionStatus::Idle,
                })
                .await;
            let _ = agent_event_tx
                .send(AgentEvent::TurnEnd {
                    session_id: sid.clone(),
                })
                .await;
            if let Err(error) = session.close_and_apply_steers() {
                tracing::error!("Failed to preserve pending steer input: {error}");
            }
            {
                let db = state_clone.transcript.lock().await;
                if let Err(error) = persist_session_messages(&db, &mut session) {
                    tracing::error!("Failed to persist interrupted turn: {error}");
                }
            }
            if let Err(error) = session.sync_requested_plan_mode() {
                tracing::error!("Failed to persist requested plan mode: {error}");
            }
            if let Err(error) = session.sync_thinking_override_persisted() {
                tracing::error!("Failed to persist requested thinking override: {error}");
            }
            if let Err(error) = session.sync_extra_dirs_persisted() {
                tracing::error!("Failed to persist requested extra directories: {error}");
            }
            state_clone.checkin_session(&sid, session).await;
            state_clone.active_btw_sessions.lock().await.remove(&sid);
            let _ = agent_event_tx
                .send(AgentEvent::TurnCommitted {
                    session_id: sid.clone(),
                })
                .await;
            drop(_turn_permit);
            let flush_state = state_clone.clone();
            let flush_sid = sid.clone();
            tokio::spawn(async move {
                flush_prompt_queue(&flush_state, &flush_sid).await;
            });
            return;
        }

        let mut run_turn_count = 0usize;
        loop {
            if let Err(e) = agent_loop.run_turn(&mut session).await {
                tracing::error!("Agent loop error: {}", e);
                let _ = agent_event_tx
                    .send(AgentEvent::Error {
                        session_id: sid.clone(),
                        message: e.to_string(),
                    })
                    .await;
            }
            run_turn_count += 1;
            // Steers that arrived while the turn was finishing must stay part
            // of this turn — a steer is injected after tool execution, never
            // silently demoted to a new turn. Two teardown races are covered:
            //   1. The steer already landed in the mailbox → drain + rerun.
            //   2. The steer is in flight (mailbox closed, permit still held):
            //      its rejected push knocked; reopen admission, let the client
            //      retry loop land it, then drain + rerun. Turns without a
            //      knock finish immediately — no teardown delay.
            // A hard cap guards against pathological client spam.
            let mut steers_applied = session
                .close_and_apply_steers()
                .map_err(|error| {
                    tracing::error!("Failed to preserve pending steer input: {error}");
                })
                .unwrap_or(0);
            if steers_applied == 0 && run_turn_count < 32 {
                let mailbox = state_clone.steer_mailboxes.lock().await.get(&sid).cloned();
                if let Some(mailbox) = mailbox {
                    if mailbox.take_knock() {
                        // An in-flight steer was rejected while the mailbox was
                        // closed. Reopen admission so the client's retry loop
                        // (still running: the permit is held) lands it…
                        mailbox.start_turn();
                        // …and wait briefly for the push to arrive.
                        let deadline = std::time::Instant::now() + Duration::from_millis(300);
                        while mailbox.is_empty() && std::time::Instant::now() < deadline {
                            tokio::time::sleep(Duration::from_millis(10)).await;
                        }
                        steers_applied = session
                            .close_and_apply_steers()
                            .map_err(|error| {
                                tracing::error!("Failed to preserve pending steer input: {error}");
                            })
                            .unwrap_or(0);
                    }
                }
            }
            if steers_applied > 0 && run_turn_count < 32 {
                tracing::info!(
                    "Continuing turn for {steers_applied} steer(s) that arrived during teardown"
                );
                continue;
            }
            break;
        }

        {
            let db = state_clone.transcript.lock().await;
            if let Err(error) = persist_session_messages(&db, &mut session) {
                tracing::error!("Failed to persist completed turn: {error}");
                let _ = agent_event_tx.try_send(AgentEvent::Error {
                    session_id: sid.clone(),
                    message: format!("turn persistence failed: {error}"),
                });
            }
        }

        if let Err(error) = session.sync_requested_plan_mode() {
            tracing::error!("Failed to persist requested plan mode: {error}");
            let _ = agent_event_tx.try_send(AgentEvent::Error {
                session_id: sid.clone(),
                message: format!("plan mode persistence failed: {error}"),
            });
        }
        if let Err(error) = session.sync_extra_dirs_persisted() {
            tracing::error!("Failed to persist requested extra directories: {error}");
        }
        if let Err(error) = session.sync_thinking_override_persisted() {
            tracing::error!("Failed to persist requested thinking override: {error}");
            let _ = agent_event_tx.try_send(AgentEvent::Error {
                session_id: sid.clone(),
                message: format!("thinking override persistence failed: {error}"),
            });
        }
        state_clone.checkin_session(&sid, session).await;
        state_clone.active_btw_sessions.lock().await.remove(&sid);
        // Durable signal for MCP / other UDS clients: TurnEnd arrives before
        // persist, so finalization must wait for this event.
        let _ = agent_event_tx
            .send(AgentEvent::TurnCommitted {
                session_id: sid.clone(),
            })
            .await;
        // The turn is over: the queue's "after this turn" condition is met. The
        // server sends the next queued prompt itself — that is what makes a
        // queued prompt survive a client crash, a detach, or a second client.
        // Drop the permit first (it is still held by this task) so the flush
        // does not have to wait out its own teardown.
        drop(_turn_permit);
        // Flush in its own task: the flush starts the next turn, which is this
        // same function — awaiting it here would make the future type
        // self-referential (and non-Send).
        let flush_state = state_clone.clone();
        let flush_sid = sid.clone();
        tokio::spawn(async move {
            flush_prompt_queue(&flush_state, &flush_sid).await;
        });
    });

    Ok(())
}

fn mcp_status_json(snap: &kkagent_mcp::McpStatusSnapshot) -> serde_json::Value {
    serde_json::json!({
        "configured": snap.configured,
        "initialized": snap.initialized,
        "connected": snap.connected,
        "enabled": snap.enabled,
        "total": snap.total,
        "tool_count": snap.tool_count,
        "servers": snap.servers.iter().map(|s| serde_json::json!({
            "name": s.name,
            "enabled": s.enabled,
            "connected": s.connected,
            "transport": s.transport,
        })).collect::<Vec<_>>(),
    })
}

fn btw_retry_delay(
    attempt: u32,
    server_retry_after: Option<Duration>,
    rate_limited: bool,
    rate_limit_base: Duration,
) -> Duration {
    server_retry_after.unwrap_or_else(|| {
        let exponent = attempt.saturating_sub(1).min(5);
        if rate_limited {
            rate_limit_base.saturating_mul(1_u32 << exponent)
        } else {
            Duration::from_millis(200_u64.saturating_mul(1_u64 << exponent))
        }
    })
}

struct BtwRetryNotice<'a> {
    session_id: &'a str,
    agent_id: &'a str,
    retry_number: u32,
    reason: &'a str,
    delay: Duration,
    remaining: Duration,
    initial: bool,
}

async fn send_btw_retry_notice(publish: &impl Fn(Frame), notice: BtwRetryNotice<'_>) {
    let ceil_seconds = |duration: Duration| {
        let milliseconds = duration.as_millis();
        u64::try_from(milliseconds.saturating_add(999) / 1_000).unwrap_or(u64::MAX)
    };
    publish(Frame::Event {
        event: "agent".into(),
        scope: None,
        data: serde_json::to_value(AgentEvent::BtwRetry {
            session_id: notice.session_id.to_string(),
            agent_id: notice.agent_id.to_string(),
            retry_number: notice.retry_number,
            reason: notice.reason.to_string(),
            wait_seconds: ceil_seconds(notice.delay),
            remaining_seconds: ceil_seconds(notice.remaining),
            initial: notice.initial,
        })
        .unwrap_or_default(),
    });
}

async fn wait_for_btw_retry(
    publish: &impl Fn(Frame),
    session_id: &str,
    agent_id: &str,
    retry_number: u32,
    reason: &str,
    delay: Duration,
    cancel: &AtomicBool,
) -> bool {
    let deadline = tokio::time::Instant::now() + delay;
    let mut displayed_seconds = u64::MAX;
    let mut initial = true;
    loop {
        if cancel.load(std::sync::atomic::Ordering::SeqCst) {
            return false;
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let remaining_seconds =
            u64::try_from(remaining.as_millis().saturating_add(999) / 1_000).unwrap_or(u64::MAX);
        if initial || remaining_seconds != displayed_seconds {
            displayed_seconds = remaining_seconds;
            send_btw_retry_notice(
                publish,
                BtwRetryNotice {
                    session_id,
                    agent_id,
                    retry_number,
                    reason,
                    delay,
                    remaining,
                    initial,
                },
            )
            .await;
            initial = false;
        }
        if remaining.is_zero() {
            return true;
        }
        tokio::time::sleep(remaining.min(Duration::from_millis(100))).await;
    }
}

fn is_visible_user_turn_start(message: &ChatMessage) -> bool {
    message.role == "user"
        && message.content.iter().any(|content| match content {
            ChatContent::Text { text } => {
                !kkagent_protocol::visible_user_text(text).trim().is_empty()
            }
            ChatContent::Image { .. } | ChatContent::Video { .. } => true,
            _ => false,
        })
}

fn aligned_message_page_start(messages: &[ChatMessage], desired_start: usize) -> usize {
    let mut start = desired_start.min(messages.len());
    while start > 0
        && messages
            .get(start)
            .is_some_and(|message| !is_visible_user_turn_start(message))
    {
        start -= 1;
    }
    start
}

/// Returns a recent display slice aligned to a complete user turn.
fn slice_recent_messages(
    messages: &[ChatMessage],
    display_limit: Option<usize>,
) -> (Vec<ChatMessage>, usize, bool) {
    let total = messages.len();
    let Some(limit) = display_limit else {
        return (messages.to_vec(), 0, false);
    };
    if total <= limit {
        return (messages.to_vec(), 0, false);
    }
    let start = aligned_message_page_start(messages, total - limit);
    (messages[start..].to_vec(), start, true)
}

fn reconnect_open_assistant_step(messages: &[ChatMessage]) -> bool {
    messages.last().is_some_and(|message| {
        message.role == "assistant"
            && message
                .content
                .last()
                .is_some_and(|block| matches!(block, ChatContent::ToolUse { .. }))
    })
}

fn reconnect_append_tool_call(
    entry: &mut SessionReconnectUi,
    tool_call_id: String,
    tool_name: String,
    input: serde_json::Value,
) {
    let thinking = std::mem::take(&mut entry.thinking_text);
    let text = std::mem::take(&mut entry.assistant_text);

    if reconnect_open_assistant_step(&entry.partial_messages) {
        if let Some(last) = entry.partial_messages.last_mut() {
            if !thinking.is_empty()
                && !last
                    .content
                    .iter()
                    .any(|block| matches!(block, ChatContent::Thinking { .. }))
            {
                last.content.insert(0, ChatContent::Thinking { thinking });
            }
            if !text.is_empty() {
                match last
                    .content
                    .iter_mut()
                    .find(|block| matches!(block, ChatContent::Text { .. }))
                {
                    Some(ChatContent::Text { text: existing }) => existing.push_str(&text),
                    _ => last.content.push(ChatContent::Text { text }),
                }
            }
            last.content.push(ChatContent::ToolUse {
                id: tool_call_id,
                name: tool_name,
                input,
            });
            return;
        }
    }

    let mut content = Vec::new();
    if !thinking.is_empty() {
        content.push(ChatContent::Thinking { thinking });
    }
    if !text.is_empty() {
        content.push(ChatContent::Text { text });
    }
    content.push(ChatContent::ToolUse {
        id: tool_call_id,
        name: tool_name,
        input,
    });
    entry.partial_messages.push(ChatMessage {
        role: "assistant".into(),
        content,
        tools: None,
    });
}

fn plan_state_json(plan: kkagent_core::SessionPlanState) -> serde_json::Value {
    serde_json::json!({
        "id": plan.id,
        "path": plan.path,
        "content": plan.content.unwrap_or_default(),
    })
}

fn slice_message_page(
    messages: &[ChatMessage],
    before: usize,
    limit: usize,
) -> (Vec<ChatMessage>, usize, bool) {
    let end = before.min(messages.len());
    let start = aligned_message_page_start(messages, end.saturating_sub(limit));
    (messages[start..end].to_vec(), start, start > 0)
}

fn resolve_session_id(db: &TranscriptDb, query: &str) -> Option<String> {
    if db.get_session(query).ok().flatten().is_some() {
        return Some(query.to_string());
    }
    let sessions = db.list_sessions(50).ok()?;
    let matches: Vec<_> = sessions
        .into_iter()
        .filter(|s| s.session_id.starts_with(query))
        .collect();
    if matches.len() == 1 {
        return Some(matches[0].session_id.clone());
    }
    // Disk store fallback — the session exists on disk but not in the transcript
    // DB (e.g. after a DB migration/reset or created by an older code path).
    // Backfill the DB record so subsequent message persistence works.
    if is_safe_session_id(query) {
        if let Ok(summary) = SessionStore::open_default().get(query) {
            let working_dir = summary.work_dir.clone();
            // Prefer an existing title, then the first user prompt, and only
            // fall back to the session id — never leave "unknown" behind.
            let title = summary
                .title
                .or(summary.first_prompt)
                .unwrap_or_else(|| query.to_string());
            if let Err(error) = db.create_session(query, "unknown", &working_dir) {
                tracing::warn!("backfill create_session({query}) failed: {error:#}");
            } else if let Err(error) = db.set_title(query, &title) {
                tracing::warn!("backfill set_title({query}) failed: {error:#}");
            }
            return Some(query.to_string());
        }
    }
    None
}

fn resolve_resume_working_dir(
    stored_working_dir: &str,
    requested_workspace: Option<&Path>,
) -> Result<PathBuf, String> {
    let requested = requested_workspace
        .map(std::fs::canonicalize)
        .transpose()
        .map_err(|error| format!("invalid current workspace: {error}"))?;
    let stored = PathBuf::from(stored_working_dir);
    let candidate = if stored.is_absolute() {
        stored
    } else if let Some(root) = requested.as_ref() {
        root.join(stored)
    } else {
        stored
    };
    let resolved = std::fs::canonicalize(&candidate).map_err(|error| {
        format!(
            "session working directory {} is unavailable: {error}",
            candidate.display()
        )
    })?;
    if requested.as_ref().is_some_and(|root| root != &resolved) {
        return Err(format!(
            "session was created under a different directory: {}. Start kkagent from that directory to resume it",
            resolved.display()
        ));
    }
    Ok(resolved)
}

async fn reload_server_config_from_disk(
    state: Arc<ServerState>,
) -> Result<serde_json::Value, (i32, String)> {
    let path = state.config_path.clone();
    // `{:#}` keeps the cause (the TOML line and column) behind "Failed to parse
    // config", which is what a client needs to show for a file that no longer loads.
    let mut next = load_config(Some(&path)).map_err(|error| (-32000, format!("{error:#}")))?;
    hydrate_provider_oauth(&mut next)
        .await
        .map_err(|error| (-32000, error.to_string()))?;
    let sandbox = kkagent_tools::sandbox::SandboxPolicy::from_app_config(&next)
        .map_err(|error| (-32000, error.to_string()))?;
    let model_count = next.models.len();
    let mcp_server_count = next.mcp_servers.len();
    let default_model = next.default_model.clone();
    let disabled_skills = next.disabled_skills.clone();
    let workspace_trust = next.workspace_trust.clone();
    let next = Arc::new(next);

    state.replace_config(next);
    *state
        .sandbox_policy
        .write()
        .unwrap_or_else(|error| error.into_inner()) = sandbox;
    *state
        .workspace_trust
        .write()
        .unwrap_or_else(|error| error.into_inner()) = workspace_trust;
    state.skills.set_disabled(disabled_skills).await;

    // `[thinking]`, `[models.*] default_effort` and `support_efforts` may have
    // changed, so every live session's resolved effort is re-published: a client
    // that cached the previous value would otherwise keep showing it.
    //
    // A session mid-turn is the exception. Its `AgentLoop` holds the config
    // snapshot the turn started with, so it keeps asking for the old level
    // until the turn ends; announcing the new one now would make the indicator
    // (and the footer) name a level no request uses. Those sessions get the
    // broadcast at checkin instead, when the next turn picks up the new config.
    let live_sessions: Vec<String> = state.model_aliases.lock().await.keys().cloned().collect();
    for session_id in live_sessions {
        if state.session_is_checked_out(&session_id).await {
            state
                .pending_effort_broadcast
                .lock()
                .await
                .insert(session_id);
            continue;
        }
        let effort = state.session_thinking_effort_for(&session_id).await;
        state.publish_thinking_effort(&session_id, effort, "config_reload");
    }

    tracing::info!(
        path = %path.display(),
        models = model_count,
        "Config reloaded from disk"
    );
    // The snapshot a client should adopt: taken *after* `hydrate_provider_oauth`
    // and with secrets redacted, so the TUI never has to re-read `config.toml`
    // (which would miss the OAuth hydrate and can trigger a migration write).
    let config = kkagent_config::redacted_config_json(state.config().as_ref());
    Ok(serde_json::json!({
        "ok": true,
        "path": path.display().to_string(),
        "models": model_count,
        "mcp_servers": mcp_server_count,
        "default_model": default_model,
        "mcp_hooks_restart_hint": true,
        "config": config,
    }))
}

async fn handle_rpc_call(
    state: Arc<ServerState>,
    method: &str,
    params: Option<serde_json::Value>,
    rpc_event_tx: mpsc::Sender<Frame>,
) -> Result<serde_json::Value, (i32, String)> {
    // Remote session routing: if this is a session-scoped method and the session
    // belongs to a remote server, forward the call transparently.
    if remote::SESSION_SCOPED_METHODS.contains(&method) {
        if let Some(session_id) = remote::extract_session_id(&params) {
            if let Some(route) = state.remote.session_route(&session_id).await {
                return state
                    .remote
                    .forward_session_call(&route, method, params)
                    .await;
            }
        }
    }

    // Engine-scoped calls (skills, MCP) read and write *the server's* state:
    // its skill directories, its MCP roster, its `disabled_skills`. In a remote
    // workspace the session runs on the remote host, so answering from the
    // aggregator showed the local machine's skills/MCP — and toggling one
    // changed the wrong machine. The client names the workspace it is showing.
    if remote::ENGINE_SCOPED_METHODS.contains(&method) {
        if let Some(workspace) = params
            .as_ref()
            .and_then(|p| p.get("workspace"))
            .and_then(|v| v.as_str())
            .filter(|value| !value.trim().is_empty())
        {
            if let Some(route) = state.remote.workspace_route(workspace).await {
                let mut forwarded = params.clone().unwrap_or_else(|| serde_json::json!({}));
                if let Some(obj) = forwarded.as_object_mut() {
                    obj.insert("workspace".into(), serde_json::json!(route.remote_path));
                }
                return state
                    .remote
                    .forward_workspace_call(&route, method, Some(forwarded))
                    .await;
            }
        }
    }

    match method {
        "runtime.status" => {
            let sandbox = state.sandbox_snapshot();
            let include_config = params
                .as_ref()
                .and_then(|p| p.get("include_config"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let mut result = serde_json::json!({
                "version": env!("CARGO_PKG_VERSION"),
                "sandbox": {
                    "mode": sandbox.mode_name(),
                    "network": sandbox.network,
                },
                "alive": true,
                "active_turns": state.turn_locks.active_count().await,
                "client_count": state.client_count(),
                "uptime_secs": state.started_at.elapsed().as_secs(),
                "pid": std::process::id(),
            });
            if include_config {
                let cfg = state.config();
                let mut config = serde_json::json!({
                    "models": cfg.models,
                    "providers": cfg.providers,
                    "default_model": cfg.default_model,
                });
                // Providers carry `api_key` / `custom_headers`; a client only
                // needs to know whether a credential is configured.
                kkagent_config::redact_config_secrets(&mut config);
                // The effective mode (not the raw `auto` string) rides along so
                // a client showing a *remote* server's config — `remote.config`
                // reads this snapshot — gets that server's sandbox, not the
                // one on this machine.
                config["sandbox_mode"] = serde_json::json!(sandbox.mode_name());
                result["config"] = config;
            }
            Ok(result)
        }
        "runtime.http.start" => {
            let value =
                params.ok_or_else(|| (-32602, "Missing runtime.http.start params".to_string()))?;
            let addr = value
                .get("addr")
                .and_then(serde_json::Value::as_str)
                .filter(|addr| !addr.trim().is_empty())
                .ok_or_else(|| (-32602, "Missing or empty 'addr'".to_string()))?
                .to_string();
            let provided_token = value
                .get("token")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
                .or_else(|| std::env::var("KKAGENT_HTTP_TOKEN").ok())
                .filter(|token| !token.trim().is_empty());
            if provided_token.is_none() {
                let resolved = tokio::net::lookup_host(&addr).await;
                let needs_token = match resolved {
                    Ok(sockets) => sockets.into_iter().any(|socket| !socket.ip().is_loopback()),
                    Err(_) => {
                        // Unresolvable addresses are rejected by bind_http anyway;
                        // require a token to stay conservative.
                        true
                    }
                };
                if needs_token {
                    return Err((
                        -32000,
                        "non-loopback HTTP listen address requires a token".into(),
                    ));
                }
            }
            // Spec: no token provided → load or generate a stable high-entropy one and return it.
            let token = provided_token.or_else(|| Some(load_or_generate_http_token()));
            let backend = Arc::new(AgentHttpBackend {
                state: state.clone(),
            });
            let info = match state.http_runtime.start(backend, &addr, token).await {
                Ok(Some(info)) => info,
                Ok(None) => {
                    return Err((-32000, "HTTP server is already running".into()));
                }
                Err(error) => {
                    return Err((-32000, format!("failed to start HTTP server: {error}")))
                }
            };
            // Same recovery semantics as `--http` startup.
            recover_durable_turns(Arc::new(AgentHttpBackend {
                state: state.clone(),
            }))
            .await;
            Ok(serde_json::json!({
                "address": info.address,
                "token": info.token.unwrap_or_default(),
            }))
        }
        "runtime.http.stop" => match state.http_runtime.stop().await {
            Ok(address) => Ok(serde_json::json!({ "stopped": true, "address": address })),
            Err(message) => Err((-32000, message)),
        },
        "runtime.http.status" => Ok(state.http_runtime.status().await),
        "runtime.version_check" => {
            // The check runs here, not in the client: the TUI used to call the
            // GitHub API itself, bypassing the server's outbound proxy policy
            // and comparing releases against the *client* binary even when it
            // was driving a remote server.
            let force = params
                .as_ref()
                .and_then(|p| p.get("force"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let check = kkagent_core::version_check::check(env!("CARGO_PKG_VERSION"), force).await;
            Ok(check.to_json())
        }
        "runtime.doctor" => {
            // `/doctor` used to read the config file, probe PATH and inspect
            // sandbox support in the TUI process — answers about the client's
            // machine when `--connect` / SSH is driving a remote server, and a
            // second copy of `kkagent doctor`'s checks. Run the server's own
            // report instead, against the config this server actually loaded.
            let live = params
                .as_ref()
                .and_then(|p| p.get("live"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            onboarding::doctor_report(Some(&state.config_path), live)
                .await
                .map_err(|error| (-32000, format!("{error:#}")))
        }
        "runtime.has_active_turns" => {
            let sessions = state.turn_locks.active_session_ids().await;
            Ok(serde_json::json!({
                "active": !sessions.is_empty(),
                "sessions": sessions,
            }))
        }
        "runtime.shutdown" => {
            if state.has_active_turns().await {
                return Err((
                    -32000,
                    "server has active agent turn(s); refuse to stop".into(),
                ));
            }
            state.request_shutdown();
            Ok(serde_json::json!({"ok": true}))
        }
        "config.reload" => reload_server_config_from_disk(state).await,
        "usage.history" => {
            let days = params
                .as_ref()
                .and_then(|p| p.get("days"))
                .and_then(|v| v.as_i64())
                .unwrap_or(30)
                .clamp(1, 365);
            // The sink lives in this (server) process; fall back to a direct
            // read of the shared DB for embedded/in-memory edge cases.
            let store = kkagent_core::usage_store::global_snapshot().or_else(|| {
                let path = resolve_transcripts_path(&state.config());
                kkagent_core::open_shared_sqlite(&path)
                    .ok()
                    .and_then(|shared| kkagent_core::UsageStore::from_shared(shared).ok())
            });
            let Some(store) = store else {
                return Ok(serde_json::json!({
                    "days": days,
                    "available": false,
                    "by_model": [],
                    "by_location": [],
                    "by_day": [],
                }));
            };
            Ok(serde_json::json!({
                "days": days,
                "available": true,
                "by_model": store.totals_by_model(days).unwrap_or_default(),
                "by_location": store.totals_by_location(days).unwrap_or_default(),
                "by_day": store.totals_by_day(days).unwrap_or_default(),
            }))
        }
        // ----- Remote workspace management -----
        "remote.register" => {
            let value =
                params.ok_or_else(|| (-32602, "Missing remote.register params".to_string()))?;
            let server_id = value
                .get("server_id")
                .and_then(|v| v.as_str())
                .ok_or_else(|| (-32602, "Missing server_id".to_string()))?
                .to_string();
            let host = value
                .get("host")
                .and_then(|v| v.as_str())
                .ok_or_else(|| (-32602, "Missing host".to_string()))?
                .to_string();
            let ssh_socket = value
                .get("ssh_socket")
                .and_then(|v| v.as_str())
                .ok_or_else(|| (-32602, "Missing ssh_socket".to_string()))?;
            let workspace = value
                .get("workspace")
                .and_then(|v| v.as_str())
                .unwrap_or("~")
                .to_string();
            // `host` reaches the ssh command line, where a leading `-` is read
            // as an option (`-oProxyCommand=...`). Reject it here too: this RPC
            // is reachable by any client of the local server.
            let port = value.get("port").and_then(|v| v.as_u64());
            let port =
                match port {
                    Some(p) => Some(u16::try_from(p).map_err(|_| {
                        (-32602, format!("port {p} is out of range for an SSH port"))
                    })?),
                    None => None,
                };
            if host.trim().is_empty() || host.trim_start().starts_with('-') {
                return Err((
                    -32602,
                    format!("invalid SSH host {host:?}: it must not start with '-'"),
                ));
            }

            let ssh_socket_path = std::path::PathBuf::from(ssh_socket);
            // The client names a remote workspace `{server_id}:{path}` (see
            // `run_ssh`), and `server_id` carries the port when one was given
            // (`host:2222`). Keying the route on `host` instead meant a
            // workspace reached on an explicit port registered under a
            // different key than the client asked for, so every lookup missed
            // and the session was created against the client's own machine.
            let workspace_key = format!("{server_id}:{workspace}");

            // Reuse the registered connection only when the ControlMaster
            // socket still matches; a stale entry from an older `kk ssh`
            // (different port or replaced master) must not be kept.
            let existing = state.remote.connection(&server_id).await;
            let reuse = existing.as_ref().is_some_and(|conn| {
                conn.ssh_socket() == ssh_socket_path
                    && matches!(
                        conn.connection_state(),
                        remote::RemoteConnectionState::Connected
                            | remote::RemoteConnectionState::Connecting
                    )
            });
            let conn = if let Some(conn) = existing.filter(|_| reuse) {
                // Same ControlMaster, but the bridge may have dropped while
                // the SSH master stayed alive — reconnect before continuing.
                if !matches!(
                    conn.connection_state(),
                    remote::RemoteConnectionState::Connected
                ) {
                    if let Err(e) = conn.connect().await {
                        tracing::warn!(%e, "bridge reconnect to {host} failed");
                    }
                }
                conn
            } else {
                let conn = state
                    .remote
                    .add_server(server_id.clone(), host.clone(), port, ssh_socket_path)
                    .await;
                // Connect the bridge.
                if let Err(e) = conn.connect().await {
                    tracing::warn!(%e, "initial bridge connect to {host} failed");
                }
                conn
            };

            state
                .remote
                .register_workspace(&workspace_key, &server_id, &workspace)
                .await;

            // Start event forwarding if not already running.
            start_remote_event_forwarder(state.remote.clone(), state.clone());

            // Push bridge state changes to the clients. Without this the TUI
            // only ever noticed a dead bridge indirectly (a call failing), and a
            // background reconnect that needed interactive auth stayed silent —
            // the user saw a normally-drawn TUI whose every action failed.
            spawn_remote_state_watcher(&conn, &state, &workspace_key, &host);

            // A registration whose bridge never came up is not a registration:
            // reporting `ok` here left `kk ssh` showing a TUI whose every call
            // failed with "remote server is not connected", and nothing would
            // ever schedule a reconnect because no bridge event stream existed
            // to end.
            if !matches!(
                conn.connection_state(),
                remote::RemoteConnectionState::Connected
            ) {
                return Err((
                    -32003,
                    format!(
                        "remote server {host} is not connected: {}",
                        match conn.connection_state() {
                            remote::RemoteConnectionState::Disconnected { reason } => reason,
                            remote::RemoteConnectionState::AuthenticationRequired =>
                                "SSH authentication is required (run kk ssh interactively)".into(),
                            other => format!("{other:?}"),
                        }
                    ),
                ));
            }

            // Query the remote server config so the TUI can display remote
            // models/providers instead of the local ones.
            let remote_config = match conn
                .call(
                    "runtime.status",
                    Some(serde_json::json!({"include_config": true})),
                )
                .await
            {
                Ok(v) => v.get("config").cloned(),
                Err(e) => {
                    tracing::warn!(
                        "Failed to fetch remote config from {host} (TUI will retry via remote.config): {}", e.1
                    );
                    None
                }
            };

            Ok(serde_json::json!({
                "ok": true,
                "server_id": server_id,
                "workspace_key": workspace_key,
                "state": format!("{:?}", conn.connection_state()),
                "remote_config": remote_config,
            }))
        }
        "remote.status" => {
            let workspaces = state.remote.list_workspaces().await;
            Ok(serde_json::json!({
                "workspaces": workspaces,
            }))
        }
        // Fetch model/provider config from a remote server so the TUI can
        // display the correct model list for SSH connections.
        //
        // `workspace` (or `server_id`) names the target: with several remote
        // servers registered, picking "the first connected one" showed another
        // host's models. A caller that names neither still works when there is
        // exactly one remote server; with several the call is an error, because
        // any answer would describe the wrong host.
        "remote.config" => {
            let server_id = params
                .as_ref()
                .and_then(|p| p.get("server_id"))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let workspace = params
                .as_ref()
                .and_then(|p| p.get("workspace"))
                .and_then(|v| v.as_str())
                .filter(|value| !value.trim().is_empty())
                .map(|s| s.to_string());
            let server_id = match server_id {
                Some(id) => Some(id),
                None => match workspace {
                    Some(workspace) => state
                        .remote
                        .workspace_route(&workspace)
                        .await
                        .map(|route| route.server_id),
                    None => None,
                },
            };
            let conn = if let Some(ref id) = server_id {
                state.remote.connection(id).await
            } else {
                state.remote.sole_connection().await
            };
            let conn = conn.ok_or_else(|| {
                (
                    -32003,
                    "No unambiguous remote server. Pass `workspace` or `server_id` to say which one.".to_string(),
                )
            })?;
            let result = conn
                .call(
                    "runtime.status",
                    Some(serde_json::json!({"include_config": true})),
                )
                .await
                .map_err(|e| (-32003, format!("Failed to fetch remote config: {}", e.1)))?;
            let config = result
                .get("config")
                .cloned()
                .unwrap_or(serde_json::json!({}));
            Ok(config)
        }
        // `/reload` in a remote workspace: the config that describes the
        // session lives on the remote host, so reloading the local aggregator
        // (which holds no models of its own for that workspace) would report a
        // successful reload while nothing the session uses had changed.
        "remote.reload_config" => {
            let workspace = params
                .as_ref()
                .and_then(|p| p.get("workspace"))
                .and_then(|v| v.as_str())
                .filter(|value| !value.trim().is_empty())
                .ok_or_else(|| (-32602, "Missing workspace".to_string()))?;
            let route = state
                .remote
                .workspace_route(workspace)
                .await
                .ok_or_else(|| (-32003, format!("Unknown remote workspace: {workspace}")))?;
            let conn = state
                .remote
                .connection(&route.server_id)
                .await
                .ok_or_else(|| {
                    (
                        -32003,
                        format!("Unknown remote server: {}", route.server_id),
                    )
                })?;
            conn.call("config.reload", None)
                .await
                .map_err(|e| (-32003, format!("Remote reload failed: {}", e.1)))
        }
        "remote.reconnect" => {
            let value =
                params.ok_or_else(|| (-32602, "Missing remote.reconnect params".to_string()))?;
            let server_id = value
                .get("server_id")
                .and_then(|v| v.as_str())
                .ok_or_else(|| (-32602, "Missing server_id".to_string()))?;
            state
                .remote
                .reconnect(server_id)
                .await
                .map_err(|e| (-32003, e.to_string()))?;
            Ok(serde_json::json!({"ok": true}))
        }
        "workspace.git_status" => {
            // Footer git badge. Runs on the server because that is where the
            // workspace lives: in `--connect` / SSH mode the TUI's own
            // `working_dir` is a remote path, so a local `git -C` either fails
            // or probes an unrelated local directory of the same name.
            let workspace = params
                .as_ref()
                .and_then(|p| p.get("workspace"))
                .and_then(|v| v.as_str())
                .filter(|value| !value.trim().is_empty())
                .ok_or_else(|| (-32602, "Missing workspace".to_string()))?
                .to_string();
            if let Some(route) = state.remote.workspace_route(&workspace).await {
                return state
                    .remote
                    .forward_workspace_call(
                        &route,
                        "workspace.git_status",
                        Some(serde_json::json!({"workspace": route.remote_path})),
                    )
                    .await;
            }
            let dir = PathBuf::from(&workspace);
            let trust = state.workspace_trust_for(&dir);
            Ok(git_status_for_workspace(&dir, trust.as_ref()).await)
        }
        "files.complete" => {
            // `@` path completion. The walk runs here, where the workspace is,
            // and goes through the same guards as every other file read:
            // workspace confinement (no `../` escape, symlinks resolved),
            // `is_sensitive_path` (`.env`, `id_rsa`, cloud credentials) and the
            // effective heavy-dir skip list, which honours the project's
            // `.kkagent/config.toml`. A client-side scan had none of these and
            // read `.kkagent/config.toml` off disk to get the skip list.
            let value = params
                .as_ref()
                .filter(|value| value.is_object())
                .ok_or_else(|| (-32602, "Missing files.complete params".to_string()))?;
            let workspace = value
                .get("workspace")
                .and_then(|v| v.as_str())
                .filter(|value| !value.trim().is_empty())
                .ok_or_else(|| (-32602, "Missing workspace".to_string()))?
                .to_string();
            if let Some(route) = state.remote.workspace_route(&workspace).await {
                // Rewrite the workspace key (client-side `server:path`) to the
                // remote path, like the other workspace-scoped handlers.
                let mut forwarded = value.clone();
                // The client sends its session alongside the workspace and the
                // remote side rejects a session it does not know
                // (`Session not found`). Translate it too, or `@` completion
                // fails for every remote session.
                let translated_session_id = match value.get("session_id").and_then(|v| v.as_str()) {
                    Some(session_id) => state
                        .remote
                        .session_route(session_id)
                        .await
                        .map(|session_route| session_route.remote_session_id),
                    None => None,
                };
                if let Some(obj) = forwarded.as_object_mut() {
                    obj.insert("workspace".into(), serde_json::json!(route.remote_path));
                    if let Some(remote_session_id) = translated_session_id {
                        obj.insert("session_id".into(), serde_json::json!(remote_session_id));
                    }
                }
                return state
                    .remote
                    .forward_workspace_call(&route, "files.complete", Some(forwarded))
                    .await;
            }
            let query = value
                .get("query")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            let smart = value
                .get("smart")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let max = value
                .get("max")
                .and_then(|v| v.as_u64())
                .map(|n| n as usize)
                .unwrap_or(kkagent_tools::DEFAULT_MAX_RESULTS);
            // A client-supplied workspace is not trusted input: resolve it,
            // require a directory, and require it to be a workspace this server
            // already knows (trusted or hosting a live session). Without this
            // any caller could walk an arbitrary directory — `/home/u` with
            // `.ssh/` included — simply by naming it as the "workspace".
            let dir = std::fs::canonicalize(&workspace)
                .map_err(|error| (-32602, format!("Invalid workspace {workspace}: {error}")))?;
            if !dir.is_dir() {
                return Err((-32602, format!("Not a directory: {}", dir.display())));
            }
            let session_id = value
                .get("session_id")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .map(str::to_string);
            // The workspace must be the one this session works in, when a
            // session is named, so a session can never enumerate a directory it
            // has no business in.
            if let Some(session_id) = session_id.as_deref() {
                let live_dir = state
                    .sessions
                    .lock()
                    .await
                    .get(session_id)
                    .map(|session| session.working_dir.clone());
                let known_dir = match live_dir {
                    Some(live_dir) => Some(live_dir),
                    None => state
                        .session_store
                        .get_session(session_id)
                        .await
                        .ok()
                        .flatten()
                        .map(|record| record.working_dir)
                        .filter(|dir| !dir.trim().is_empty())
                        .map(PathBuf::from),
                };
                let Some(known_dir) = known_dir else {
                    return Err((-32602, format!("Session not found: {session_id}")));
                };
                let known_dir = std::fs::canonicalize(&known_dir).unwrap_or(known_dir);
                if known_dir != dir {
                    return Err((
                        -32602,
                        format!("Session {session_id} does not work in {}", dir.display()),
                    ));
                }
            } else if !state.workspace_is_trusted(&dir) {
                return Err((
                    -32000,
                    format!("Workspace {} is not in trusted_workspaces", dir.display()),
                ));
            }
            let config = state.config();
            let tools = config.tools.clone();
            // `/add-dir` grants of the asking session, so `@` completion offers
            // the same files the tools are allowed to read. Read the live handle
            // here (async); the persisted fallback is a disk read and happens
            // inside `spawn_blocking` with the rest of the filesystem work.
            let live_grants = match session_id.as_deref() {
                Some(session_id) => state
                    .extra_dirs
                    .lock()
                    .await
                    .get(session_id)
                    .map(|handle| handle.read().unwrap_or_else(|e| e.into_inner()).clone()),
                None => None,
            };
            let session_id_for_blocking = session_id.clone();
            let dir_for_blocking = dir.clone();
            let items = tokio::task::spawn_blocking(move || {
                // The project's own `.kkagent/config.toml` may override heavy dirs.
                let mut tools = tools;
                tools.merge_project_overrides(&dir_for_blocking);
                let grants = match live_grants {
                    Some(dirs) => dirs,
                    None => match session_id_for_blocking.as_deref() {
                        Some(session_id) => kkagent_core::session::load_persisted_extra_dirs(
                            session_id,
                            &dir_for_blocking,
                        ),
                        None => Vec::new(),
                    },
                };
                for extra_dir in grants {
                    if !tools.additional_dirs.contains(&extra_dir) {
                        tools.additional_dirs.push(extra_dir);
                    }
                }
                let options = kkagent_tools::FileCompletionOptions {
                    additional_dirs: tools.additional_dirs.clone(),
                    heavy_dirs: tools.effective_heavy_dirs(),
                    max,
                };
                kkagent_tools::complete_files(&dir_for_blocking, &query, smart, &options)
            })
            .await
            .map_err(|error| (-32000, format!("file completion failed: {error}")))?;
            Ok(serde_json::json!({ "workspace": workspace, "items": items }))
        }
        "workspace.instructions" => {
            // Which project instruction file a session in this workspace would
            // inject. `/context` shows it, and the TUI must not scan the
            // directory itself: in `--connect` / SSH mode the workspace is
            // remote, and a client-side candidate list would drift from the one
            // the session runtime uses.
            let workspace = params
                .as_ref()
                .and_then(|p| p.get("workspace"))
                .and_then(|v| v.as_str())
                .filter(|value| !value.trim().is_empty())
                .ok_or_else(|| (-32602, "Missing workspace".to_string()))?
                .to_string();
            if let Some(route) = state.remote.workspace_route(&workspace).await {
                return state
                    .remote
                    .forward_workspace_call(
                        &route,
                        "workspace.instructions",
                        Some(serde_json::json!({"workspace": route.remote_path})),
                    )
                    .await;
            }
            let dir = PathBuf::from(&workspace);
            // Report what this process would actually inject: the narrowed
            // extension set, not the raw config (a `--no-project-instructions`
            // process or a role that switched instructions off reported
            // "enabled" here while injecting nothing).
            let extensions = state.process_policy.default_role().extensions;
            Ok(workspace_instructions_for(&dir, extensions))
        }
        "workspace.save_attachment" => {
            // Clipboard images were written straight into
            // `<workspace>/.kkagent/attachments/` by the TUI process — a client
            // write into the workspace, bypassing the server's path checks and
            // landing on the *client* machine in `--connect` / SSH mode (where
            // the agent then could not read it at all).
            //
            // Reading the clipboard is inherently local to the person pasting,
            // so the client still reads the bytes; where those bytes get stored
            // is the server's decision, here, under the same guards the file
            // tools use: workspace confinement and `is_sensitive_path`.
            let value = params
                .as_ref()
                .filter(|value| value.is_object())
                .ok_or_else(|| {
                    (
                        -32602,
                        "Missing workspace.save_attachment params".to_string(),
                    )
                })?;
            let workspace = value
                .get("workspace")
                .and_then(|v| v.as_str())
                .filter(|value| !value.trim().is_empty())
                .ok_or_else(|| (-32602, "Missing workspace".to_string()))?
                .to_string();
            if let Some(route) = state.remote.workspace_route(&workspace).await {
                let mut forwarded = value.clone();
                if let Some(obj) = forwarded.as_object_mut() {
                    obj.insert("workspace".into(), serde_json::json!(route.remote_path));
                }
                return state
                    .remote
                    .forward_workspace_call(&route, "workspace.save_attachment", Some(forwarded))
                    .await;
            }
            let data_b64 = value
                .get("data")
                .and_then(|v| v.as_str())
                .filter(|value| !value.trim().is_empty())
                .ok_or_else(|| (-32602, "Missing attachment data".to_string()))?;
            let dir = PathBuf::from(&workspace);
            kkagent_tools::save_workspace_attachment(&dir, data_b64)
                .map_err(|error| (-32000, error.to_string()))
        }
        "workspace.trust" => {
            let value = params.ok_or_else(|| (-32602, "Missing workspace trust".to_string()))?;
            let trust: kkagent_config::WorkspaceTrust = serde_json::from_value(value)
                .map_err(|error| (-32602, format!("Invalid workspace trust: {error}")))?;
            let workspace = trust.workspace.clone();
            state
                .apply_workspace_trust(trust)
                .map_err(|error| (-32602, error.to_string()))?;
            Ok(serde_json::json!({"ok": true, "workspace": workspace}))
        }
        "sessions.create" => {
            let requested_workspace = params
                .as_ref()
                .and_then(|p| p.get("workspace"))
                .and_then(|v| v.as_str())
                .filter(|value| !value.trim().is_empty())
                .ok_or_else(|| (-32602, "Missing workspace".to_string()))?
                .to_string();

            // Check if this workspace belongs to a remote server.
            if let Some(route) = state.remote.workspace_route(&requested_workspace).await {
                let remote_params = serde_json::json!({
                    "workspace": route.remote_path,
                    "permission_mode": params.as_ref().and_then(|p| p.get("permission_mode")).cloned(),
                });
                let (_external_id, result) = state
                    .remote
                    .create_remote_session(&route.server_id, remote_params)
                    .await?;
                return Ok(result);
            }

            let session_id = uuid::Uuid::new_v4().to_string();
            let workspace = std::fs::canonicalize(&requested_workspace).map_err(|error| {
                (
                    -32602,
                    format!("Invalid workspace {requested_workspace}: {error}"),
                )
            })?;
            let perm_mode: PermissionMode = params
                .as_ref()
                .and_then(|p| p.get("permission_mode"))
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_else(|| {
                    state
                        .config()
                        .effective_permission_mode()
                        .parse()
                        .unwrap_or_default()
                });

            let model_alias = state
                .config()
                .default_model_alias()
                .unwrap_or("default")
                .to_string();

            let mut session = Session::new(
                session_id.clone(),
                workspace.clone(),
                perm_mode,
                model_alias.clone(),
            );
            if !state.workspace_is_trusted(&session.working_dir) {
                return Err((
                    -32000,
                    format!(
                        "Workspace {} is not in trusted_workspaces",
                        session.working_dir.display()
                    ),
                ));
            }
            initialize_session_context(&state, &mut session).await;

            {
                let db = state.transcript.lock().await;
                db.create_session(&session_id, &model_alias, &workspace.to_string_lossy())
                    .map_err(|error| (-32000, error.to_string()))?;
            }

            state
                .interrupt_flags
                .lock()
                .await
                .insert(session_id.clone(), session.interrupted.clone());
            state
                .interrupt_sources
                .lock()
                .await
                .insert(session_id.clone(), session.interrupt_source.clone());
            state
                .model_aliases
                .lock()
                .await
                .insert(session_id.clone(), session.model_alias.clone());
            state
                .fallback_models
                .lock()
                .await
                .insert(session_id.clone(), session.fallback_model.clone());
            state
                .thinking_overrides
                .lock()
                .await
                .insert(session_id.clone(), session.thinking_override.clone());
            state
                .extra_dirs
                .lock()
                .await
                .insert(session_id.clone(), session.extra_dirs_handle());
            state
                .permission_modes
                .lock()
                .await
                .insert(session_id.clone(), session.permission_mode.clone());
            state
                .plan_mode_requests
                .lock()
                .await
                .insert(session_id.clone(), session.plan_mode_requested.clone());
            state
                .plan_clear_requests
                .lock()
                .await
                .insert(session_id.clone(), session.plan_clear_requested.clone());
            state
                .approval_txs
                .lock()
                .await
                .insert(session_id.clone(), session.approval_tx.clone());
            state
                .question_txs
                .lock()
                .await
                .insert(session_id.clone(), session.question_tx.clone());
            state
                .steer_mailboxes
                .lock()
                .await
                .insert(session_id.clone(), session.steer_mailbox.clone());
            session.services.on_created().await;
            let session_dir = session.session_dir().display().to_string();
            let plan_file_path = session.plan_file_path.display().to_string();
            state
                .sessions
                .lock()
                .await
                .insert(session_id.clone(), session);
            fire_session_hook(
                &state,
                kkagent_mcp::HookEvent::SessionStart,
                &session_id,
                &workspace,
            )
            .await;
            let context_window = context_window_for_model(&state.config(), &model_alias);
            Ok(serde_json::json!({
                "session_id": session_id,
                "session_dir": session_dir,
                "plan_file_path": plan_file_path,
                "model": model_alias,
                // Effort the first step will ask for, resolved here so a client
                // never re-derives it from its own config copy.
                "thinking_effort": session_thinking_effort(
                    &state.config(),
                    Some(&model_alias),
                    None,
                ),
                // Same window `usage_update` reports, so a client sizing the
                // context ring never needs the model catalog.
                "context_window": context_window,
            }))
        }
        "sessions.search" => {
            let query = params
                .as_ref()
                .and_then(|p| p.get("query").or_else(|| p.get("q")))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let limit = params
                .as_ref()
                .and_then(|p| p.get("limit"))
                .and_then(|v| v.as_u64())
                .unwrap_or(50) as usize;
            let title = params
                .as_ref()
                .and_then(|p| p.get("title"))
                .and_then(|v| v.as_str());
            let tool_name = params
                .as_ref()
                .and_then(|p| p.get("tool_name").or_else(|| p.get("tool")))
                .and_then(|v| v.as_str());
            let since = params
                .as_ref()
                .and_then(|p| p.get("since"))
                .and_then(|v| v.as_str());
            let until = params
                .as_ref()
                .and_then(|p| p.get("until"))
                .and_then(|v| v.as_str());
            // Unlike the session-scoped calls, a transcript search has no
            // `session_id` to route on: it is a whole-database query. The
            // client names the workspace it is showing instead, and the search
            // runs on the server whose transcript DB holds that workspace's
            // sessions — otherwise an SSH session searched the client's own DB.
            if let Some(workspace) = params
                .as_ref()
                .and_then(|p| p.get("workspace"))
                .and_then(|v| v.as_str())
                .filter(|value| !value.trim().is_empty())
            {
                if let Some(route) = state.remote.workspace_route(workspace).await {
                    let mut forwarded = params.clone().unwrap_or_else(|| serde_json::json!({}));
                    if let Some(obj) = forwarded.as_object_mut() {
                        obj.insert("workspace".into(), serde_json::json!(route.remote_path));
                    }
                    let mut hits = state
                        .remote
                        .forward_workspace_call(&route, "sessions.search", Some(forwarded))
                        .await?;
                    state
                        .remote
                        .localize_session_ids_in(&route.server_id, &mut hits)
                        .await;
                    return Ok(hits);
                }
            }
            let db = state.transcript.lock().await;
            let hits = db
                .search_messages(&query, limit, title, tool_name, since, until)
                .map_err(|e| (-32000, e.to_string()))?;
            Ok(serde_json::json!({"query": query, "hits": hits, "source": "fts"}))
        }
        "sessions.timeline" => {
            let session_id = params
                .as_ref()
                .and_then(|p| p.get("session_id"))
                .and_then(|v| v.as_str())
                .ok_or_else(|| (-32602, "Missing session_id".into()))?
                .to_string();
            // The live handle wins over the DB so a running turn's tools are
            // counted too — the same source `/context` and the exporters use.
            let messages = collect_session_messages(&state, &session_id).await?;
            let db = state.transcript.lock().await;
            let session = db
                .get_session(&session_id)
                .map_err(|e| (-32000, e.to_string()))?
                .ok_or_else(|| (-32000, format!("session not found: {session_id}")))?;
            let records = db
                .load_messages(&session_id)
                .map_err(|e| (-32000, e.to_string()))?;
            drop(db);
            let events: Vec<serde_json::Value> = records
                .into_iter()
                .map(|m| {
                    serde_json::json!({
                        "id": m.id,
                        "role": m.role,
                        "created_at": m.created_at,
                        "token_count": m.token_count,
                        "preview": m.content_json.chars().take(200).collect::<String>(),
                    })
                })
                .collect();
            Ok(serde_json::json!({
                "session": {
                    "session_id": session.session_id,
                    "title": session.title,
                    "model": session.model,
                    "working_dir": session.working_dir,
                    "created_at": session.created_at,
                    "updated_at": session.updated_at,
                    "message_count": session.message_count,
                },
                "events": events,
                "summary": timeline_summary(&messages),
                "format": "timeline/v1",
            }))
        }
        "sessions.list" => {
            let limit = params
                .as_ref()
                .and_then(|p| p.get("limit"))
                .and_then(|v| v.as_u64())
                .unwrap_or(20) as usize;
            let include_archived = params
                .as_ref()
                .and_then(|p| p.get("include_archived"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            // Prefer disk session store (kimi-aligned); fall back to transcript DB.
            if let Ok(summaries) = state.disk_session_summaries(include_archived, limit).await {
                if !summaries.is_empty() {
                    let db = state.transcript.lock().await;
                    let session_ids: Vec<String> =
                        summaries.iter().map(|summary| summary.id.clone()).collect();
                    let records = db.sessions_by_ids(&session_ids).unwrap_or_default();
                    let list: Vec<_> = summaries
                        .into_iter()
                        .map(|s| {
                            let message_count = records
                                .get(&s.id)
                                .map(|record| record.message_count)
                                .unwrap_or(0);
                            let empty = message_count == 0
                                && s.first_prompt
                                    .as_ref()
                                    .map(|p| {
                                        p.trim().is_empty()
                                            || kkagent_protocol::is_harness_only_user_text(p)
                                    })
                                    .unwrap_or(true)
                                && s.last_prompt
                                    .as_ref()
                                    .map(|p| {
                                        p.trim().is_empty()
                                            || kkagent_protocol::is_harness_only_user_text(p)
                                    })
                                    .unwrap_or(true);
                            serde_json::json!({
                                "session_id": s.id,
                                "title": s.title,
                                "is_custom_title": s.is_custom_title,
                                "working_dir": s.work_dir,
                                "session_dir": s.session_dir,
                                "archived": s.archived,
                                "last_prompt": s.last_prompt,
                                "first_prompt": s.first_prompt,
                                "created_at": rfc3339_or_raw(s.created_at),
                                "updated_at": rfc3339_or_raw(s.updated_at),
                                "forked_from": s.forked_from,
                                "message_count": message_count,
                                "empty": empty,
                            })
                        })
                        .collect();
                    let mut list = list;
                    // Append sessions that live on remote servers so the
                    // TUI resume picker can offer them (opaque IDs already
                    // routed by forward_session_call).
                    list.extend(
                        state
                            .remote
                            .list_remote_sessions(limit, include_archived)
                            .await,
                    );
                    return Ok(serde_json::json!({"sessions": list}));
                }
            }
            let db = state.transcript.lock().await;
            let sessions = db
                .list_sessions(limit)
                .map_err(|e| (-32000, e.to_string()))?;
            let list: Vec<_> = sessions
                .into_iter()
                .map(|s| {
                    let empty = s.message_count == 0;
                    let first_prompt = db.load_messages(&s.session_id).ok().and_then(|records| {
                        let texts: Vec<String> = records
                            .into_iter()
                            .filter(|r| r.role == "user")
                            .filter_map(|r| {
                                let content: Vec<ChatContent> =
                                    serde_json::from_str(&r.content_json).ok()?;
                                content.into_iter().find_map(|c| match c {
                                    ChatContent::Text { text } => Some(text),
                                    _ => None,
                                })
                            })
                            .collect();
                        kkagent_protocol::first_real_user_text(texts.iter().map(String::as_str))
                    });
                    serde_json::json!({
                        "session_id": s.session_id,
                        "title": s.title,
                        "model": s.model,
                        "working_dir": s.working_dir,
                        "created_at": s.created_at,
                        "updated_at": s.updated_at,
                        "message_count": s.message_count,
                        "empty": empty,
                        "first_prompt": first_prompt,
                    })
                })
                .collect();
            let mut list = list;
            list.extend(
                state
                    .remote
                    .list_remote_sessions(limit, include_archived)
                    .await,
            );
            Ok(serde_json::json!({"sessions": list}))
        }
        "sessions.status" => {
            // Liveness probe for one session (issues/mcp_serve_task_issues.md
            // #3): lets MCP-side restart reconciliation and cancel
            // confirmation tell "still running a turn" from "idle/unknown".
            // Unknown sessions report turn_active=false — callers treat that
            // as safe-to-confirm.
            let session_id = params
                .as_ref()
                .and_then(|p| p.get("session_id"))
                .and_then(|v| v.as_str())
                .ok_or_else(|| (-32602, "Missing session_id".into()))?
                .to_string();
            let in_memory = state.sessions.lock().await.contains_key(&session_id);
            let turn_active = state.turn_locks.is_busy(&session_id).await;
            Ok(serde_json::json!({
                "session_id": session_id,
                "known": in_memory,
                "turn_active": turn_active,
            }))
        }
        "sessions.fork" => {
            let source_id = params
                .as_ref()
                .and_then(|p| p.get("session_id"))
                .and_then(|v| v.as_str())
                .ok_or_else(|| (-32602, "Missing session_id".into()))?;
            let target_id = params
                .as_ref()
                .and_then(|p| p.get("target_id"))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
            let title = params
                .as_ref()
                .and_then(|p| p.get("title"))
                .and_then(|v| v.as_str());
            let turn_index = params
                .as_ref()
                .and_then(|p| p.get("turn_index"))
                .and_then(|v| v.as_u64())
                .map(|n| n as usize);
            let message_limit = params
                .as_ref()
                .and_then(|p| p.get("message_limit"))
                .and_then(|v| v.as_u64())
                .map(|n| {
                    usize::try_from(n).map_err(|_| (-32602, "message_limit is too large".into()))
                })
                .transpose()?;
            if turn_index.is_some() && message_limit.is_some() {
                return Err((
                    -32602,
                    "turn_index and message_limit are mutually exclusive".into(),
                ));
            }
            let store = SessionStore::open_default();
            if store.get(source_id).is_err() {
                // Index miss: the session may still exist in the transcript DB
                // (e.g. tombstoned by an over-eager discard, or a DB-only
                // copy from another machine). Fall back to the DB record and
                // backfill the disk-store index so fork can proceed.
                let record = {
                    let db = state.transcript.lock().await;
                    db.get_session(source_id)
                        .map_err(|e| (-32000, e.to_string()))?
                };
                if let Some(record) = record {
                    let work_dir = PathBuf::from(&record.working_dir);
                    let title = record.title;
                    store
                        .backfill(source_id, &work_dir)
                        .map_err(|e| (-32000, e.to_string()))?;
                    if let Some(title) = title.as_deref().filter(|t| !t.trim().is_empty()) {
                        let _ = store.rename(source_id, title);
                    }
                }
            }
            let summary = match message_limit {
                Some(limit) => store.fork_with_message_limit(source_id, &target_id, title, limit),
                None => store.fork(source_id, &target_id, title, turn_index),
            }
            .map_err(|e| (-32000, e.to_string()))?;
            let transcript_result = {
                let db = state.transcript.lock().await;
                match message_limit {
                    Some(limit) => db.fork_session_with_message_limit(
                        source_id,
                        &target_id,
                        summary.title.as_deref(),
                        limit,
                    ),
                    None => {
                        db.fork_session(source_id, &target_id, summary.title.as_deref(), turn_index)
                    }
                }
            };
            if let Err(error) = transcript_result {
                let _ = store.delete(&target_id);
                return Err((-32000, error.to_string()));
            }
            Ok(serde_json::json!({
                "session_id": summary.id,
                "session_dir": summary.session_dir,
                "forked_from": summary.forked_from,
                "title": summary.title,
            }))
        }
        "sessions.archive" => {
            let session_id = params
                .as_ref()
                .and_then(|p| p.get("session_id"))
                .and_then(|v| v.as_str())
                .ok_or_else(|| (-32602, "Missing session_id".into()))?;
            let archived = params
                .as_ref()
                .and_then(|p| p.get("archived"))
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            SessionStore::open_default()
                .archive(session_id, archived)
                .map_err(|e| (-32000, e.to_string()))?;
            {
                let db = state.transcript.lock().await;
                if let Err(error) = db.set_archived(session_id, archived) {
                    let _ = SessionStore::open_default().archive(session_id, !archived);
                    return Err((-32000, error.to_string()));
                }
            }
            if let Some(session) = state.sessions.lock().await.get_mut(session_id) {
                let _ = session.services.metadata.set_archived(archived);
                if archived {
                    session.services.on_close(SessionCloseReason::Archive).await;
                }
            }
            Ok(serde_json::json!({"session_id": session_id, "archived": archived}))
        }
        "sessions.delete" => {
            let session_id = params
                .as_ref()
                .and_then(|p| p.get("session_id"))
                .and_then(|v| v.as_str())
                .ok_or_else(|| (-32602, "Missing session_id".into()))?
                .to_string();
            let reason = params
                .as_ref()
                .and_then(|p| p.get("reason"))
                .and_then(|v| v.as_str())
                .unwrap_or("unspecified")
                .to_string();
            let _turn_permit = state
                .turn_locks
                .try_acquire(&session_id)
                .await
                .map_err(|message| (-32001, message))?;
            tracing::info!(%session_id, %reason, "sessions.delete: deleting session");
            // Asked before anything is removed: the store's delete clears the
            // marker too, and a client on another machine needs to know whether
            // this server was the one that had it.
            let marker_cleared =
                kkagent_config::active_session_marker_exists_for_session(&session_id);
            SessionStore::open_default()
                .delete(&session_id)
                .map_err(|e| (-32000, e.to_string()))?;
            remove_session_runtime(&state, &session_id).await;
            drop(_turn_permit);
            state.turn_locks.remove(&session_id).await;
            Ok(serde_json::json!({
                "session_id": session_id,
                "deleted": true,
                // Whether *this* server's config dir had a marker pointing at
                // the session — and therefore whether it is gone now. A client
                // on another machine still has to clear its own.
                "marker_cleared": marker_cleared,
            }))
        }
        "sessions.discard" => {
            // Auto-discard path used by the TUI for "empty" sessions. The
            // emptiness verdict is authoritative on the server: if the
            // transcript DB or the on-disk store still holds messages, the
            // delete is refused instead of silently dropping real history
            // (previously a fast exit before the transcript finished loading
            // could tombstone a session that was actually in use).
            let session_id = params
                .as_ref()
                .and_then(|p| p.get("session_id"))
                .and_then(|v| v.as_str())
                .ok_or_else(|| (-32602, "Missing session_id".into()))?
                .to_string();
            let reason = params
                .as_ref()
                .and_then(|p| p.get("reason"))
                .and_then(|v| v.as_str())
                .unwrap_or("unspecified")
                .to_string();
            let _turn_permit = state
                .turn_locks
                .try_acquire(&session_id)
                .await
                .map_err(|message| (-32001, message))?;
            let store = SessionStore::open_default();
            let store_entry = store.get(&session_id).ok();
            let db_record = {
                let db = state.transcript.lock().await;
                db.get_session(&session_id)
                    .map_err(|e| (-32000, e.to_string()))?
            };
            if store_entry.is_none() && db_record.is_none() {
                // Nothing on disk nor in the DB: treat as already discarded
                // so repeated auto-discards (e.g. resume race retries) stay
                // idempotent instead of surfacing "session not found".
                kkagent_config::clear_active_session_if(&session_id);
                drop(_turn_permit);
                state.turn_locks.remove(&session_id).await;
                return Ok(serde_json::json!({
                    "session_id": session_id,
                    "discarded": true,
                    "idempotent": true,
                }));
            }
            let db_messages = {
                let db = state.transcript.lock().await;
                db.load_messages(&session_id)
                    .map_err(|e| (-32000, e.to_string()))?
                    .len()
            };
            if db_messages > 0 {
                tracing::warn!(%session_id, %reason, db_messages, "sessions.discard: refused, transcript has messages");
                drop(_turn_permit);
                return Err((
                    -32000,
                    format!(
                        "refusing to discard session {session_id}: {db_messages} message(s) in transcript"
                    ),
                ));
            }
            if let Some(summary) = store_entry.as_ref() {
                let messages_path = Path::new(&summary.session_dir).join("messages.jsonl");
                if let Ok(text) = std::fs::read_to_string(&messages_path) {
                    if text.lines().any(|line| !line.trim().is_empty()) {
                        tracing::warn!(%session_id, %reason, "sessions.discard: refused, on-disk transcript is non-empty");
                        drop(_turn_permit);
                        return Err((
                            -32000,
                            format!(
                                "refusing to discard session {session_id}: non-empty on-disk transcript"
                            ),
                        ));
                    }
                }
            }
            tracing::info!(
                %session_id,
                %reason,
                indexed = store_entry.is_some(),
                "sessions.discard: discarding empty session"
            );
            // Probed before the delete: `SessionStore::delete` clears the
            // marker itself, so asking afterwards always answered `false` and
            // made the client clear a marker this server had already dropped.
            let marker_cleared =
                kkagent_config::active_session_marker_exists_for_session(&session_id);
            if store_entry.is_some() {
                store
                    .delete(&session_id)
                    .map_err(|e| (-32000, e.to_string()))?;
            }
            remove_session_runtime(&state, &session_id).await;
            drop(_turn_permit);
            state.turn_locks.remove(&session_id).await;
            Ok(serde_json::json!({
                "session_id": session_id,
                "discarded": true,
                "marker_cleared": marker_cleared,
            }))
        }
        "session.preview" => {
            let session_id = params
                .as_ref()
                .and_then(|p| p.get("session_id"))
                .and_then(|v| v.as_str())
                .ok_or_else(|| (-32602, "Missing session_id".into()))?
                .to_string();
            let limit = params
                .as_ref()
                .and_then(|p| p.get("limit"))
                .and_then(|v| v.as_u64())
                .unwrap_or(12) as usize;

            let (title, model, messages) = {
                let sessions = state.sessions.lock().await;
                if let Some(session) = sessions.get(&session_id) {
                    let msgs: Vec<_> = session
                        .messages
                        .iter()
                        .rev()
                        .filter(|m| m.role == "user" || m.role == "assistant")
                        .filter_map(|m| {
                            let text = m
                                .content
                                .iter()
                                .filter_map(|c| match c {
                                    ChatContent::Text { text } => Some(text.as_str()),
                                    _ => None,
                                })
                                .collect::<Vec<_>>()
                                .join("\n");
                            let text = if m.role == "user" {
                                if kkagent_protocol::is_harness_only_user_text(&text) {
                                    return None;
                                }
                                let visible = kkagent_protocol::visible_user_text(&text);
                                if visible.is_empty() {
                                    text
                                } else {
                                    visible
                                }
                            } else {
                                text
                            };
                            if text.trim().is_empty() {
                                return None;
                            }
                            Some(serde_json::json!({
                                "role": m.role,
                                "text": text.chars().take(240).collect::<String>(),
                            }))
                        })
                        .take(limit)
                        .collect::<Vec<_>>()
                        .into_iter()
                        .rev()
                        .collect();
                    (session.title.clone(), Some(session.get_model_alias()), msgs)
                } else {
                    drop(sessions);
                    let db = state.transcript.lock().await;
                    let sid =
                        resolve_session_id(&db, &session_id).unwrap_or_else(|| session_id.clone());
                    let record = db.get_session(&sid).map_err(|e| (-32000, e.to_string()))?;
                    let records = db
                        .load_messages(&sid)
                        .map_err(|e| (-32000, e.to_string()))?;
                    let chat = messages_from_records(&records);
                    let preview: Vec<_> = chat
                        .iter()
                        .rev()
                        .filter(|m| m.role == "user" || m.role == "assistant")
                        .filter_map(|m| {
                            let text = m
                                .content
                                .iter()
                                .filter_map(|c| match c {
                                    ChatContent::Text { text } => Some(text.as_str()),
                                    _ => None,
                                })
                                .collect::<Vec<_>>()
                                .join("\n");
                            let text = if m.role == "user" {
                                if kkagent_protocol::is_harness_only_user_text(&text) {
                                    return None;
                                }
                                let visible = kkagent_protocol::visible_user_text(&text);
                                if visible.is_empty() {
                                    text
                                } else {
                                    visible
                                }
                            } else {
                                text
                            };
                            if text.trim().is_empty() {
                                return None;
                            }
                            Some(serde_json::json!({
                                "role": m.role,
                                "text": text.chars().take(240).collect::<String>(),
                            }))
                        })
                        .take(limit)
                        .collect::<Vec<_>>()
                        .into_iter()
                        .rev()
                        .collect();
                    (
                        record.as_ref().and_then(|r| r.title.clone()),
                        record.as_ref().map(|r| r.model.clone()),
                        preview,
                    )
                }
            };

            Ok(serde_json::json!({
                "session_id": session_id,
                "title": title,
                "model": model,
                "messages": messages,
            }))
        }
        "sessions.rename" => {
            let session_id = params
                .as_ref()
                .and_then(|p| p.get("session_id"))
                .and_then(|v| v.as_str())
                .ok_or_else(|| (-32602, "Missing session_id".into()))?;
            let title = params
                .as_ref()
                .and_then(|p| p.get("title"))
                .and_then(|v| v.as_str())
                .ok_or_else(|| (-32602, "Missing title".into()))?;
            let store = SessionStore::open_default();
            let old_title = store
                .get(session_id)
                .map_err(|error| (-32000, error.to_string()))?
                .title
                .unwrap_or_else(|| session_id.to_string());
            store
                .rename(session_id, title)
                .map_err(|e| (-32000, e.to_string()))?;
            let transcript_result = {
                let db = state.transcript.lock().await;
                db.set_title(session_id, title)
            };
            if let Err(error) = transcript_result {
                let _ = store.rename(session_id, &old_title);
                return Err((-32000, error.to_string()));
            }
            if let Some(session) = state.sessions.lock().await.get_mut(session_id) {
                let _ = session.set_title_persisted(title);
            }
            Ok(serde_json::json!({"session_id": session_id, "title": title}))
        }
        "sessions.export_debug_bundle" => {
            // Debug bundle export: zip of transcript, audit trail, filtered log
            // and the on-disk session directory. Runs on the server because
            // that is where the session store, transcript DB and audit trail
            // live — a client must not open them (or export the wrong machine's
            // copy in remote mode).
            let session_id = params
                .as_ref()
                .and_then(|p| p.get("session_id"))
                .and_then(|v| v.as_str())
                .ok_or_else(|| (-32602, "Missing session_id".into()))?
                .to_string();
            let output_zip = params
                .as_ref()
                .and_then(|p| p.get("output_path"))
                .and_then(|v| v.as_str())
                .map(PathBuf::from);
            let (path, manifest) = tokio::task::spawn_blocking(move || {
                kkagent_core::session::export_session_debug_bundle_zip_by_id(
                    &session_id,
                    output_zip.as_deref(),
                )
            })
            .await
            .map_err(|error| (-32000, format!("export task failed: {error}")))?
            .map_err(|error| (-32000, format!("{error:#}")))?;
            serde_json::to_value(serde_json::json!({
                "output_path": path.display().to_string(),
                "manifest": manifest,
            }))
            .map_err(|error| (-32000, error.to_string()))
        }
        "sessions.export_markdown" => {
            // Full-transcript Markdown export. The server reads the whole
            // message list (memory or transcript DB), not the client's display
            // window, and keeps thinking / tool blocks.
            let session_id = params
                .as_ref()
                .and_then(|p| p.get("session_id"))
                .and_then(|v| v.as_str())
                .ok_or_else(|| (-32602, "Missing session_id".into()))?
                .to_string();
            let output = params
                .as_ref()
                .and_then(|p| p.get("output_path"))
                .and_then(|v| v.as_str())
                .map(PathBuf::from)
                .unwrap_or_else(|| {
                    kkagent_core::session::default_markdown_export_path(&session_id)
                });
            let messages = collect_session_messages(&state, &session_id).await?;
            let path =
                kkagent_core::session::export_session_markdown(&session_id, &messages, &output)
                    .map_err(|error| (-32000, format!("{error:#}")))?;
            Ok(serde_json::json!({
                "output_path": path.display().to_string(),
                "message_count": messages.len(),
            }))
        }
        "sessions.export" => {
            let session_id = params
                .as_ref()
                .and_then(|p| p.get("session_id"))
                .and_then(|v| v.as_str())
                .ok_or_else(|| (-32602, "Missing session_id".into()))?;
            let store = SessionStore::open_default();
            let summary = store.get(session_id).map_err(|e| (-32000, e.to_string()))?;
            let out = params
                .as_ref()
                .and_then(|p| p.get("output_path"))
                .and_then(|v| v.as_str())
                .map(PathBuf::from)
                .unwrap_or_else(|| {
                    std::env::current_dir()
                        .unwrap_or_else(|_| PathBuf::from("."))
                        .join(kkagent_core::default_export_dir_name(session_id))
                });
            let result = kkagent_core::export_session_directory(&summary, &out)
                .map_err(|e| (-32000, e.to_string()))?;
            Ok(serde_json::json!({
                "output_dir": result.output_dir.display().to_string(),
                "entries": result.entries,
                "manifest": result.manifest,
            }))
        }
        "session.resume" => {
            let query = params
                .as_ref()
                .and_then(|p| p.get("session_id"))
                .and_then(|v| v.as_str())
                .ok_or_else(|| (-32602, "Missing session_id".into()))?
                .to_string();
            // When set, only the most recent N messages are returned for the TUI
            // display; the full transcript remains loaded server-side for the agent.
            let display_limit = params
                .as_ref()
                .and_then(|p| p.get("display_limit").or_else(|| p.get("tail")))
                .and_then(|v| v.as_u64())
                .map(|n| n as usize);
            let requested_workspace = params
                .as_ref()
                .and_then(|p| p.get("workspace"))
                .and_then(|v| v.as_str())
                .filter(|value| !value.trim().is_empty())
                .map(PathBuf::from);

            let (record, messages) = {
                let db = state.transcript.lock().await;
                let sid = resolve_session_id(&db, &query)
                    .ok_or_else(|| (-32602, format!("Session not found: {}", query)))?;
                let record = db
                    .get_session(&sid)
                    .map_err(|e| (-32000, e.to_string()))?
                    .ok_or_else(|| (-32602, format!("Session not found: {}", sid)))?;
                let msgs = db
                    .load_messages(&sid)
                    .map_err(|e| (-32000, e.to_string()))?;
                (record, messages_from_records(&msgs))
            };

            let session_id = record.session_id.clone();
            let resumed_working_dir =
                resolve_resume_working_dir(&record.working_dir, requested_workspace.as_deref())
                    .map_err(|error| (-32602, error))?;
            let turn_active = state.turn_locks.is_busy(&session_id).await;

            // Prefer the disk-store first_prompt (200-char, stable) for the TUI
            // tab/picker label; fall back to the DB record title so the field is
            // always present even when the disk store is unavailable.
            let first_prompt = SessionStore::open_default()
                .get(&session_id)
                .ok()
                .and_then(|s| s.first_prompt)
                .or_else(|| record.title.clone());

            // If already in memory, prefer in-memory messages (may be ahead of DB)
            let in_memory = {
                let sessions = state.sessions.lock().await;
                sessions.get(&session_id).map(|existing| {
                    let model = existing.get_model_alias();
                    let override_ = existing.get_thinking_override();
                    (
                        existing.messages.clone(),
                        existing.usage.snapshot(),
                        existing.usage.last_step.clone(),
                        existing.usage.last_context.clone(),
                        existing.usage.by_model_entries(),
                        existing.usage.context_estimate(),
                        plan_state_json(existing.plan_state()),
                        existing.pending_plan_review(),
                        existing.todo_items(),
                        existing.plan_mode,
                        existing.get_permission_mode(),
                        model.clone(),
                        existing.working_dir.clone(),
                        thinking_override_json(override_.as_ref()),
                        session_thinking_effort(&state.config(), Some(&model), override_.as_ref()),
                        existing.extra_dirs(),
                    )
                })
            };
            if let Some((
                messages,
                usage,
                last_step_usage,
                usage_ctx,
                by_model,
                context_estimate,
                plan,
                plan_pending_approval,
                todos,
                plan_mode,
                permission_mode,
                model,
                working_dir,
                thinking,
                thinking_effort,
                extra_dirs,
            )) = in_memory
            {
                let pending_approval =
                    match state.pending_tool_approval_for_session(&session_id).await {
                        Some(request) => Some(request),
                        None => plan_pending_approval,
                    };
                let pending_question = state.pending_question_for_session(&session_id).await;
                let status = state
                    .resume_status_for_session(
                        &session_id,
                        turn_active,
                        pending_approval.is_some(),
                        pending_question.is_some(),
                    )
                    .await;
                let total = messages.len();
                let (display, oldest_index, older_available) =
                    slice_recent_messages(&messages, display_limit);
                let mut payload = serde_json::json!({
                    "session_id": session_id,
                    "messages": display,
                    "plan_mode": plan_mode,
                    "plan": plan,
                    "permission_mode": permission_mode,
                    "model": model,
                    "working_dir": working_dir,
                    "thinking": thinking,
                    "thinking_effort": thinking_effort,
                    "extra_dirs": extra_dirs_json(&extra_dirs),
                    "turn_active": turn_active,
                    "status": status,
                    "pending_approval": pending_approval,
                    "pending_approval_resumed": !turn_active,
                    "pending_question": pending_question,
                    "todos": todos,
                    "first_prompt": first_prompt,
                    "usage": usage_json(&usage, usage_ctx.as_ref()),
                    "by_model": by_model,
                    "history": {
                        "total": total,
                        "oldest_index": oldest_index,
                        "older_available": older_available,
                    },
                });
                attach_last_step_usage(&mut payload, &last_step_usage);
                attach_context_estimate(&mut payload, &last_step_usage, context_estimate);
                if let Some(obj) = payload.as_object_mut() {
                    obj.extend(state.resume_reconnect_fields(&session_id).await);
                }
                return Ok(payload);
            }

            let configured_perm_mode = state
                .config()
                .effective_permission_mode()
                .parse()
                .unwrap_or_default();
            let shared_permission = {
                let modes = state.permission_modes.lock().await;
                modes.get(&session_id).cloned()
            };
            let perm_mode = shared_permission
                .map(|mode| *mode.lock().unwrap_or_else(|e| e.into_inner()))
                .unwrap_or(configured_perm_mode);
            let resumed_model = {
                let aliases = state.model_aliases.lock().await;
                aliases
                    .get(&session_id)
                    .map(|alias| alias.lock().unwrap_or_else(|e| e.into_inner()).clone())
                    .filter(|alias| !alias.is_empty())
                    .unwrap_or_else(|| {
                        if record.model.is_empty() {
                            state
                                .config()
                                .default_model_alias()
                                .unwrap_or("default")
                                .to_string()
                        } else {
                            record.model.clone()
                        }
                    })
            };
            let resumed_thinking_config = {
                // The shared handle is authoritative while the session is live
                // (a turn may own it); otherwise the override lives in the
                // session metadata on disk.
                let live = state
                    .thinking_overrides
                    .lock()
                    .await
                    .get(&session_id)
                    .map(|handle| handle.lock().unwrap_or_else(|e| e.into_inner()).clone());
                match live {
                    Some(thinking) => thinking,
                    None => kkagent_core::session::load_persisted_thinking_override(
                        &session_id,
                        &resumed_working_dir,
                    ),
                }
            };
            let resumed_thinking = thinking_override_json(resumed_thinking_config.as_ref());
            // A session a running turn owns has no live handle read here; its
            // `/add-dir` grants live in the metadata (the turn's copy flushes
            // them at the end, and `session.add_dir` writes them through).
            let resumed_extra_dirs = {
                let live = state
                    .extra_dirs
                    .lock()
                    .await
                    .get(&session_id)
                    .map(|handle| handle.read().unwrap_or_else(|e| e.into_inner()).clone());
                match live {
                    Some(dirs) => dirs,
                    None => kkagent_core::session::load_persisted_extra_dirs(
                        &session_id,
                        &resumed_working_dir,
                    ),
                }
            };
            let resumed_thinking_effort = session_thinking_effort(
                &state.config(),
                Some(&resumed_model),
                resumed_thinking_config.as_ref(),
            );
            if turn_active {
                let plan_state =
                    kkagent_core::load_persisted_plan_state(&session_id, &resumed_working_dir);
                let pending_approval =
                    match state.pending_tool_approval_for_session(&session_id).await {
                        Some(request) => Some(request),
                        None => kkagent_core::load_persisted_pending_plan_review(
                            &session_id,
                            &resumed_working_dir,
                        ),
                    };
                let pending_question = state.pending_question_for_session(&session_id).await;
                let todos = kkagent_core::load_persisted_todos(&session_id, &resumed_working_dir);
                let status = state
                    .resume_status_for_session(
                        &session_id,
                        true,
                        pending_approval.is_some(),
                        pending_question.is_some(),
                    )
                    .await;
                let merged_messages = state
                    .resume_messages_for_active_turn(&session_id, messages.clone())
                    .await;
                let total = merged_messages.len();
                let (display, oldest_index, older_available) =
                    slice_recent_messages(&merged_messages, display_limit);
                // A turn owns the `Session` right now, so its live counters are
                // out of reach. Report what the provider last said (persisted
                // at the previous turn end) rather than zeros or an estimate;
                // the running turn's numbers arrive as `usage_update` events.
                let persisted =
                    kkagent_core::load_persisted_usage(&session_id, &resumed_working_dir);
                let mut payload = serde_json::json!({
                    "session_id": session_id,
                    "messages": display,
                    "plan_mode": plan_state.enabled,
                    "plan": plan_state_json(plan_state),
                    "permission_mode": perm_mode,
                    "model": resumed_model,
                    "working_dir": resumed_working_dir,
                    "thinking": resumed_thinking,
                    "thinking_effort": resumed_thinking_effort,
                    "extra_dirs": extra_dirs_json(&resumed_extra_dirs),
                    "turn_active": true,
                    "status": status,
                    "pending_approval": pending_approval,
                    "pending_approval_resumed": false,
                    "pending_question": pending_question,
                    "todos": todos,
                    "first_prompt": first_prompt,
                    "usage": usage_json(&persisted.total, None),
                    "by_model": persisted.by_model,
                    "history": {
                        "total": total,
                        "oldest_index": oldest_index,
                        "older_available": older_available,
                    },
                });
                attach_last_step_usage(&mut payload, &persisted.last_step);
                attach_context_estimate(
                    &mut payload,
                    &persisted.last_step,
                    persisted.context_estimate,
                );
                if let Some(obj) = payload.as_object_mut() {
                    obj.extend(state.resume_reconnect_fields(&session_id).await);
                }
                return Ok(payload);
            }
            // `Session::resume` re-indexes a session directory that lost its
            // index entry; remember whether that is what is about to happen.
            let was_indexed = SessionStore::open_default().get(&session_id).is_ok();
            let mut session = Session::resume(
                session_id.clone(),
                resumed_working_dir.clone(),
                perm_mode,
                resumed_model,
            );
            if record.is_archived && !was_indexed {
                // Soft-deleted (archived in the DB, tombstoned in the index) and
                // now explicitly resumed: restore it as a normal session instead
                // of leaving a working-but-invisible one behind.
                let restored = {
                    let db = state.transcript.lock().await;
                    db.set_archived(&session_id, false)
                };
                let _ = session.services.metadata.set_archived(false);
                match restored {
                    Ok(()) => tracing::warn!(
                        %session_id,
                        "session.resume: restored a discarded session record"
                    ),
                    Err(error) => tracing::warn!(
                        %session_id,
                        %error,
                        "session.resume: failed to restore a discarded session record"
                    ),
                }
            }
            session.set_fallback_model(SessionFallbackModel::from_persisted(
                record.fallback_model.as_deref(),
            ));
            let resumed_model = session.get_model_alias();
            initialize_session_context(&state, &mut session).await;
            session.messages = messages.clone();
            session.persisted_message_count = messages.len();
            if let Some(ref t) = record.title {
                let _ = session.set_title_persisted(t.clone());
            }
            session.services.create_source = SessionCreateSource::Resume;
            session.services.on_created().await;
            let plan_mode = session.plan_mode;
            let plan = plan_state_json(session.plan_state());
            let pending_approval = session.pending_plan_review();
            let pending_question = state.pending_question_for_session(&session_id).await;
            let todos = session.todo_items();
            let status = state
                .resume_status_for_session(
                    &session_id,
                    false,
                    pending_approval.is_some(),
                    pending_question.is_some(),
                )
                .await;

            state
                .interrupt_flags
                .lock()
                .await
                .insert(session_id.clone(), session.interrupted.clone());
            state
                .interrupt_sources
                .lock()
                .await
                .insert(session_id.clone(), session.interrupt_source.clone());
            state
                .model_aliases
                .lock()
                .await
                .insert(session_id.clone(), session.model_alias.clone());
            state
                .fallback_models
                .lock()
                .await
                .insert(session_id.clone(), session.fallback_model.clone());
            state
                .thinking_overrides
                .lock()
                .await
                .insert(session_id.clone(), session.thinking_override.clone());
            state
                .extra_dirs
                .lock()
                .await
                .insert(session_id.clone(), session.extra_dirs_handle());
            state
                .permission_modes
                .lock()
                .await
                .insert(session_id.clone(), session.permission_mode.clone());
            state
                .plan_mode_requests
                .lock()
                .await
                .insert(session_id.clone(), session.plan_mode_requested.clone());
            state
                .plan_clear_requests
                .lock()
                .await
                .insert(session_id.clone(), session.plan_clear_requested.clone());
            state
                .approval_txs
                .lock()
                .await
                .insert(session_id.clone(), session.approval_tx.clone());
            state
                .question_txs
                .lock()
                .await
                .insert(session_id.clone(), session.question_tx.clone());
            state
                .steer_mailboxes
                .lock()
                .await
                .insert(session_id.clone(), session.steer_mailbox.clone());
            state
                .sessions
                .lock()
                .await
                .insert(session_id.clone(), session);

            let total = messages.len();
            let (display, oldest_index, older_available) =
                slice_recent_messages(&messages, display_limit);
            // Usage was restored from `state.json` when the `Session` was
            // built, so the client gets the numbers the provider actually
            // reported before the restart. They are zeros only when the
            // session never recorded a call — the client shows "unknown",
            // never an estimate.
            let restored_usage = {
                let sessions = state.sessions.lock().await;
                sessions.get(&session_id).map(|session| {
                    (
                        session.usage.snapshot(),
                        session.usage.last_step.clone(),
                        session.usage.last_context.clone(),
                        session.usage.by_model_entries(),
                        session.usage.context_estimate(),
                    )
                })
            };
            let (total_usage, last_step_usage, usage_ctx, by_model, context_estimate) =
                restored_usage.unwrap_or_else(|| {
                    (
                        Default::default(),
                        Default::default(),
                        None,
                        Vec::new(),
                        None,
                    )
                });
            let mut payload = serde_json::json!({
                "session_id": session_id,
                "messages": display,
                "plan_mode": plan_mode,
                "plan": plan,
                "permission_mode": perm_mode,
                "model": resumed_model,
                "working_dir": resumed_working_dir,
                "thinking": resumed_thinking,
                "thinking_effort": resumed_thinking_effort,
                "extra_dirs": extra_dirs_json(&resumed_extra_dirs),
                "turn_active": false,
                "status": status,
                "pending_approval": pending_approval,
                "pending_approval_resumed": true,
                "pending_question": pending_question,
                "todos": todos,
                "first_prompt": first_prompt,
                "usage": usage_json(&total_usage, usage_ctx.as_ref()),
                "by_model": by_model,
                "history": {
                    "total": total,
                    "oldest_index": oldest_index,
                    "older_available": older_available,
                },
            });
            attach_last_step_usage(&mut payload, &last_step_usage);
            attach_context_estimate(&mut payload, &last_step_usage, context_estimate);
            if let Some(obj) = payload.as_object_mut() {
                obj.extend(state.resume_reconnect_fields(&session_id).await);
            }
            Ok(payload)
        }
        "session.history" => {
            let session_id = params
                .as_ref()
                .and_then(|p| p.get("session_id"))
                .and_then(|v| v.as_str())
                .ok_or_else(|| (-32602, "Missing session_id".into()))?
                .to_string();
            let before = params
                .as_ref()
                .and_then(|p| p.get("before"))
                .and_then(|v| v.as_u64())
                .unwrap_or(0) as usize;
            let limit = params
                .as_ref()
                .and_then(|p| p.get("limit"))
                .and_then(|v| v.as_u64())
                .unwrap_or(40) as usize;
            let limit = limit.clamp(1, 200);

            let messages = collect_session_messages(&state, &session_id).await?;
            let total = messages.len();
            let (page, start, older_available) = slice_message_page(&messages, before, limit);
            Ok(serde_json::json!({
                "session_id": session_id,
                "messages": page,
                "history": {
                    "total": total,
                    "oldest_index": start,
                    "older_available": older_available,
                    "before": before,
                },
            }))
        }
        "session.turns" => {
            let session_id = params
                .as_ref()
                .and_then(|p| p.get("session_id"))
                .and_then(|v| v.as_str())
                .ok_or_else(|| (-32602, "Missing session_id".into()))?;
            let sessions = state.sessions.lock().await;
            let session = sessions
                .get(session_id)
                .ok_or_else(|| (-32602, format!("Session not found: {session_id}")))?;

            // Transparently prepend turns from the archived parent session
            // so undo/fork can reach pre-compaction history.
            let mut all_turns = Vec::<serde_json::Value>::new();
            {
                let db = state.transcript.lock().await;
                if let Ok(Some(record)) = db.get_session(session_id) {
                    if let Some(parent_id) = &record.parent_session_id {
                        if let Ok(parent_records) = db.load_messages(parent_id) {
                            let parent_messages = messages_from_records(&parent_records);
                            let parent_editable = kkagent_core::editable_turns(&parent_messages);
                            for turn in parent_editable {
                                all_turns.push(serde_json::json!({
                                    "turn_index": turn.turn_index,
                                    "message_index": turn.message_index,
                                    "text": turn.text,
                                    "source_session_id": parent_id,
                                }));
                            }
                        }
                    }
                }
            }

            let current_turns = kkagent_core::editable_turns(&session.messages);
            for turn in current_turns {
                all_turns.push(serde_json::json!({
                    "turn_index": turn.turn_index,
                    "message_index": turn.message_index,
                    "text": turn.text,
                }));
            }
            Ok(serde_json::json!({
                "session_id": session_id,
                "turns": all_turns,
            }))
        }
        "session.prompt" | "session.steer" => {
            let steer_requested = method == "session.steer";
            let headless_mode = params
                .as_ref()
                .and_then(|p| p.get("headless_mode"))
                .and_then(|value| value.as_bool())
                .unwrap_or(false);
            let session_id = params
                .as_ref()
                .and_then(|p| p.get("session_id"))
                .and_then(|v| v.as_str())
                .ok_or_else(|| (-32602, "Missing session_id".into()))?
                .to_string();
            let mut text = params
                .as_ref()
                .and_then(|p| p.get("text"))
                .and_then(|v| v.as_str())
                .ok_or_else(|| (-32602, "Missing text".into()))?
                .to_string();
            let idempotency_key = params
                .as_ref()
                .and_then(|p| p.get("idempotency_key"))
                .and_then(|v| v.as_str())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            if let Some(ref key) = idempotency_key {
                let mut seen = state.prompt_idempotency.lock().await;
                // Drop entries older than 10 minutes.
                let cutoff = std::time::Instant::now() - std::time::Duration::from_secs(600);
                seen.retain(|_, at| *at > cutoff);
                let stamp = format!("{session_id}:{key}");
                if seen.contains_key(&stamp) {
                    return Ok(serde_json::json!({
                        "session_id": session_id,
                        "deduped": true,
                    }));
                }
                seen.insert(stamp, std::time::Instant::now());
            }
            // Queued prompts taken out by a steer that then failed to start a
            // turn; restored by whichever guard below catches the failure.
            let mut queued_for_restore: Vec<kkagent_protocol::QueuedPromptItem> = Vec::new();
            let mut images = params
                .as_ref()
                .and_then(|p| p.get("images"))
                .and_then(|value| value.as_array())
                .map(|images| {
                    images
                        .iter()
                        .map(|image| {
                            let media_type = image
                                .get("media_type")
                                .or_else(|| image.get("mime_type"))
                                .and_then(|value| value.as_str())
                                .ok_or_else(|| (-32602, "Image is missing media_type".into()))?;
                            let data = image
                                .get("data")
                                .and_then(|value| value.as_str())
                                .ok_or_else(|| (-32602, "Image is missing base64 data".into()))?;
                            Ok((media_type.to_string(), data.to_string()))
                        })
                        .collect::<Result<Vec<_>, _>>()
                })
                .transpose()?
                .unwrap_or_default();
            // A steer with an empty editor is legitimate: the queued prompts it
            // folds in are the message. Its emptiness check therefore runs
            // after the merge, below.
            if !steer_requested && text.trim().is_empty() && images.is_empty() {
                return Err((-32602, "Prompt text must not be empty".into()));
            }
            if steer_requested {
                let mailbox = state
                    .steer_mailboxes
                    .lock()
                    .await
                    .get(&session_id)
                    .cloned()
                    .ok_or_else(|| (-32602, format!("Session not found: {session_id}")))?;
                // Queued prompts ride along with the steer, in queue order,
                // ahead of what the user just typed — the same order the
                // transcript already shows them in. This has to happen here:
                // the queue is the server's, so a client that only dropped the
                // items from its own mirror would leave them to be flushed
                // again when this turn ends. Drained only once the session is
                // known to exist, so a failed lookup cannot lose them.
                let queued = state.drain_prompt_queue(&session_id).await;
                if !queued.is_empty() {
                    let mut merged: Vec<String> = queued
                        .iter()
                        .map(|item| item.text.trim().to_string())
                        .filter(|text| !text.is_empty())
                        .collect();
                    let draft = text.trim().to_string();
                    if !draft.is_empty() {
                        merged.push(draft);
                    }
                    let mut merged_images: Vec<(String, String)> = queued
                        .iter()
                        .flat_map(|item| item.images.iter().cloned())
                        .collect();
                    merged_images.extend(images.iter().cloned());
                    text = merged.join("\n\n");
                    images = merged_images;
                }
                if text.trim().is_empty() && images.is_empty() {
                    // The merge lost every prompt (an empty draft plus items whose
                    // text was blank) — put them back rather than dropping them.
                    state.restore_prompt_queue_items(&session_id, queued).await;
                    return Err((-32602, "Prompt text must not be empty".into()));
                }
                let steer_text = text.clone();
                match push_steer_tolerating_turn_start(
                    &mailbox,
                    &state.turn_locks,
                    &session_id,
                    SteerInput { text, images },
                    TURN_PERMIT_GRACE,
                )
                .await
                {
                    Ok(()) => {
                        let _ = rpc_event_tx
                            .send(Frame::Event {
                                event: "agent".into(),
                                scope: None,
                                data: serde_json::to_value(AgentEvent::SteerInput {
                                    session_id: session_id.clone(),
                                    text: steer_text,
                                    idempotency_key: idempotency_key.clone(),
                                })
                                .unwrap_or_default(),
                            })
                            .await;
                        return Ok(serde_json::json!({
                            "ok": true,
                            "session_id": session_id,
                            "steered": true,
                        }));
                    }
                    Err(input) => {
                        // The steer lost the race: the merged prompt becomes a
                        // normal new turn below, so the drained items now live in
                        // `text`/`images`. Nothing to restore unless that turn
                        // also fails, which the guard below handles.
                        text = input.text;
                        images = input.images;
                        queued_for_restore = queued;
                    }
                }
            }
            // A real prompt means the user is talking to the agent again: a
            // queue paused by an earlier interrupt resumes. Done before the
            // turn starts so the flush that runs when this turn commits finds
            // an unheld queue.
            if state.prompt_queue_state(&session_id).await.held {
                state.set_prompt_queue_held(&session_id, false).await;
            }
            let turn_permit = match state
                .turn_locks
                .try_acquire_with_grace(&session_id, TURN_PERMIT_GRACE)
                .await
            {
                Ok(permit) => permit,
                Err(message) => {
                    // The drained prompts never became a turn: give them back so
                    // the steer that lost the race does not lose the queue too.
                    state
                        .restore_prompt_queue_items(&session_id, queued_for_restore)
                        .await;
                    return Err((-32001, message));
                }
            };
            if let Err(error) = inject_prompt_and_start_turn(
                &state,
                &session_id,
                text,
                images,
                turn_permit,
                headless_mode,
            )
            .await
            {
                state
                    .restore_prompt_queue_items(&session_id, queued_for_restore)
                    .await;
                return Err(error);
            }
            Ok(serde_json::json!({"ok": true}))
        }
        "session.goal" => {
            let headless_mode = params
                .as_ref()
                .and_then(|p| p.get("headless_mode"))
                .and_then(|value| value.as_bool())
                .unwrap_or(false);
            let session_id = params
                .as_ref()
                .and_then(|p| p.get("session_id"))
                .and_then(|v| v.as_str())
                .ok_or_else(|| (-32602, "Missing session_id".into()))?
                .to_string();
            let action = params
                .as_ref()
                .and_then(|p| p.get("action"))
                .and_then(|v| v.as_str())
                .unwrap_or("status");
            let objective = params
                .as_ref()
                .and_then(|p| p.get("objective"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let budget_unit = params
                .as_ref()
                .and_then(|p| p.get("unit"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string);
            let budget_value = params.as_ref().and_then(|p| p.get("value"));

            async fn goal_snapshot(mgr: &kkagent_protocol::goal::GoalManager) -> serde_json::Value {
                match mgr.snapshot_with_budget().await {
                    Some((goal, budget)) => serde_json::json!({
                        "goal": goal,
                        "budget": budget,
                    }),
                    None => serde_json::json!({
                        "goal": null,
                        "budget": null,
                    }),
                }
            }

            let publish_goal = |sid: String, body: &serde_json::Value, change: &str| {
                state.publish_rpc_event(Frame::Event {
                    event: "agent".into(),
                    scope: None,
                    data: serde_json::to_value(AgentEvent::GoalUpdated {
                        session_id: sid,
                        goal: body.get("goal").cloned(),
                        budget: body.get("budget").cloned(),
                        change: change.to_string(),
                    })
                    .unwrap_or_default(),
                });
            };

            let goal_mgr = state.goal_for(&session_id).await;
            match action {
                "status" | "get" => Ok(goal_snapshot(&goal_mgr).await),
                // The discussion transcript the server keeps for this session.
                // The client used to build its own copy from `GoalJudgeChat`
                // events, which only reach a client that was attached while the
                // exchange happened: reattaching (or restarting) lost every
                // earlier exchange. The judge window asks for this when it opens.
                "discuss_history" => {
                    let history = state
                        .judge_chat_history
                        .lock()
                        .await
                        .get(&session_id)
                        .cloned()
                        .unwrap_or_default();
                    let messages: Vec<serde_json::Value> = history
                        .into_iter()
                        .map(|turn| {
                            serde_json::json!({
                                "role": turn.role,
                                "text": turn.text,
                                "criterion_note": turn.criterion_note,
                            })
                        })
                        .collect();
                    // The session id travels with the transcript so a client
                    // can tell whose discussion it is: the reply is async, and
                    // a switch in between used to let one session's history
                    // overwrite another's log.
                    Ok(serde_json::json!({
                        "session_id": session_id,
                        "messages": messages,
                    }))
                }
                "pause" => {
                    goal_mgr.pause_goal().await;
                    let body = goal_snapshot(&goal_mgr).await;
                    publish_goal(session_id, &body, "paused");
                    Ok(body)
                }
                "resume" => {
                    if !goal_mgr.resume_goal().await {
                        return Err((
                            -32000,
                            "Goal could not be resumed. It may already be active, missing, or still have an exhausted budget; increase/clear the budget or replace the goal first."
                                .into(),
                        ));
                    }
                    let body = goal_snapshot(&goal_mgr).await;
                    let should_prompt = goal_mgr.should_continue().await;
                    publish_goal(session_id.clone(), &body, "resumed");
                    if should_prompt {
                        let prompt = format!(
                            "<system-reminder>\n{}\n</system-reminder>",
                            kkagent_protocol::goal::GOAL_CONTINUATION_PROMPT
                        );
                        {
                            let mut sessions = state.sessions.lock().await;
                            if let Some(session) = sessions.get_mut(&session_id) {
                                session.clear_interrupt();
                                session.add_user_message(prompt);
                            }
                        }
                        match state.turn_locks.try_acquire(&session_id).await {
                            Ok(turn_permit) => {
                                let _ = spawn_session_agent_turn_with_mode(
                                    state.clone(),
                                    session_id,
                                    turn_permit,
                                    headless_mode,
                                )
                                .await;
                            }
                            Err(err) => tracing::warn!("goal resume turn skipped: {err}"),
                        }
                    }
                    Ok(body)
                }
                "budget" => {
                    let unit = budget_unit
                        .as_deref()
                        .ok_or_else(|| (-32602, "budget unit is required".into()))?;
                    let value = match budget_value {
                        Some(value) if value.is_null() => None,
                        Some(value) => {
                            Some(value.as_u64().filter(|value| *value > 0).ok_or_else(|| {
                                (
                                    -32602,
                                    "budget value must be a positive integer or null".into(),
                                )
                            })?)
                        }
                        None => return Err((-32602, "budget value is required".into())),
                    };
                    let Some(goal) = goal_mgr.get_goal().await else {
                        return Err((-32000, "No active goal.".into()));
                    };
                    let mut budget = goal.budget;
                    budget
                        .set_unit(unit, value)
                        .map_err(|error| (-32602, error))?;
                    goal_mgr.update_budget(budget).await;
                    let body = goal_snapshot(&goal_mgr).await;
                    publish_goal(session_id, &body, "budget_updated");
                    Ok(body)
                }
                "cancel" => {
                    let _ = goal_mgr.cancel_goal().await;
                    state.judge_chat_history.lock().await.remove(&session_id);
                    let body = goal_snapshot(&goal_mgr).await;
                    publish_goal(session_id.clone(), &body, "cancelled");
                    {
                        let mut sessions = state.sessions.lock().await;
                        if let Some(session) = sessions.get_mut(&session_id) {
                            session.add_user_message(format!(
                                "<system-reminder>\n{}\n</system-reminder>",
                                kkagent_protocol::goal::GOAL_CANCELLED_REMINDER
                            ));
                        }
                    }
                    Ok(body)
                }
                "criterion" => {
                    let text = params
                        .as_ref()
                        .and_then(|p| {
                            p.get("text")
                                .or_else(|| p.get("criterion"))
                                .or_else(|| p.get("completion_criterion"))
                        })
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .trim()
                        .to_string();
                    if text.is_empty() {
                        // Read semantics: snapshot includes the criterion.
                        return Ok(goal_snapshot(&goal_mgr).await);
                    }
                    if goal_mgr.get_goal().await.is_none() {
                        return Err((-32000, "No active goal.".into()));
                    }
                    goal_mgr.set_completion_criterion(&text).await;
                    let body = goal_snapshot(&goal_mgr).await;
                    publish_goal(session_id.clone(), &body, "criterion_updated");
                    Ok(body)
                }
                "discuss" => {
                    let text = params
                        .as_ref()
                        .and_then(|p| p.get("text"))
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .filter(|t| !t.is_empty())
                        .ok_or_else(|| (-32602, "discuss text is required".into()))?
                        .to_string();
                    if !state.config().goal.judge_enabled {
                        return Err((
                            -32000,
                            "Judge discussion requires [goal] judge_enabled = true.".into(),
                        ));
                    }
                    let working_dir = {
                        let sessions = state.sessions.lock().await;
                        sessions
                            .get(&session_id)
                            .map(|s| s.working_dir.clone())
                            .unwrap_or_else(|| std::env::current_dir().unwrap_or_default())
                    };
                    let judge_lock = {
                        let mut locks = state.judge_chat_locks.lock().await;
                        locks
                            .entry(session_id.clone())
                            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
                            .clone()
                    };
                    // One judge persona: discussion and verdict turns
                    // serialize on this lock. The verdict gate takes it via
                    // try-lock elsewhere; here we queue behind any verdict.
                    let _permit = judge_lock.lock().await;
                    let mut history: Vec<(String, String)> = {
                        let mut all = state.judge_chat_history.lock().await;
                        all.entry(session_id.clone())
                            .or_default()
                            .iter()
                            .map(|turn| (turn.role.clone(), turn.text.clone()))
                            .collect()
                    };
                    // Cap the rendered history to the last 20 exchanges.
                    if history.len() > 20 {
                        let skip = history.len() - 20;
                        history = history.split_off(skip);
                    }
                    let record = kkagent_core::goal_judge::run_goal_judge_discussion(
                        state.config(),
                        working_dir,
                        &goal_mgr,
                        &history,
                        &text,
                        None,
                    )
                    .await
                    .map_err(|error| (-32000, error))?;
                    {
                        let mut all = state.judge_chat_history.lock().await;
                        let entries = all.entry(session_id.clone()).or_default();
                        entries.push(JudgeChatTurn {
                            role: "user".to_string(),
                            text: text.clone(),
                            criterion_note: None,
                        });
                        entries.push(JudgeChatTurn {
                            role: "judge".to_string(),
                            text: record.reply.clone(),
                            criterion_note: record.criterion_note.clone(),
                        });
                    }
                    let reply = record.reply.clone();
                    state.publish_rpc_event(Frame::Event {
                        event: "agent".into(),
                        scope: None,
                        data: serde_json::to_value(AgentEvent::GoalJudgeChat {
                            session_id: session_id.clone(),
                            text: reply,
                            criterion_note: record.criterion_note.clone(),
                        })
                        .unwrap_or_default(),
                    });
                    Ok(serde_json::json!({
                        "reply": record.reply,
                        "criterion_note": record.criterion_note,
                        "criterion_updated": record.criterion_updated,
                    }))
                }
                "create" | "replace" | "start" => {
                    if objective.is_empty() {
                        return Err((-32602, "objective is required".into()));
                    }
                    let replace = action == "replace"
                        || params
                            .as_ref()
                            .and_then(|p| p.get("replace"))
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false);
                    if let Some(existing) = goal_mgr.get_goal().await {
                        if !existing.is_terminal() && !replace && action != "replace" {
                            return Err((
                                -32000,
                                format!(
                                    "A goal is already active ({}). Use action=replace.",
                                    existing.description
                                ),
                            ));
                        }
                    }
                    let goal = if replace || action == "replace" {
                        goal_mgr
                            .replace_goal(&objective, kkagent_protocol::goal::GoalBudget::default())
                            .await
                    } else {
                        goal_mgr
                            .create_goal(&objective, kkagent_protocol::goal::GoalBudget::default())
                            .await
                    };
                    let body = goal_snapshot(&goal_mgr).await;
                    publish_goal(session_id.clone(), &body, "created");
                    // A new goal starts with a fresh judge discussion.
                    state.judge_chat_history.lock().await.remove(&session_id);
                    let prompt = format!(
                        "Pursue this goal until complete or blocked.\n\n{}\n\n{}",
                        goal.untrusted_objective_xml(),
                        kkagent_protocol::goal::GOAL_CONTINUATION_PROMPT
                    );
                    // The session may be checked out of `sessions` mid-turn
                    // (owned by the agent loop). Fall back to steering the
                    // running turn instead of failing with "Session not
                    // found" — the goal prompt is applied at the next model
                    // step and the turn keeps running.
                    let delivered = {
                        let mut sessions = state.sessions.lock().await;
                        match sessions.get_mut(&session_id) {
                            Some(session) => {
                                // Idle session: this starts a fresh turn, so a
                                // previous Esc must not abort it on arrival.
                                session.clear_interrupt();
                                session.add_user_message(prompt);
                                true
                            }
                            None => {
                                drop(sessions);
                                let mailbox =
                                    state.steer_mailboxes.lock().await.get(&session_id).cloned();
                                match mailbox {
                                    Some(mailbox) => {
                                        // Starting a goal steers the running turn
                                        // but is not the user changing course
                                        // mid-command, so it must not detach a
                                        // foreground Bash command.
                                        match push_steer_tolerating_turn_start_with(
                                            &mailbox,
                                            &state.turn_locks,
                                            &session_id,
                                            SteerInput {
                                                text: prompt,
                                                images: Vec::new(),
                                            },
                                            TURN_PERMIT_GRACE,
                                            false,
                                        )
                                        .await
                                        {
                                            Ok(()) => true,
                                            Err(_) => false,
                                        }
                                    }
                                    None => false,
                                }
                            }
                        }
                    };
                    if !delivered {
                        return Err((-32602, format!("Session not found: {session_id}")));
                    }
                    let turn_permit = state.turn_locks.try_acquire(&session_id).await;
                    // Session was idle: run the goal turn immediately.
                    // Mid-turn acquisition fails, but the steer above already
                    // delivered the goal prompt into the running turn's
                    // mailbox.
                    if let Ok(turn_permit) = turn_permit {
                        spawn_session_agent_turn_with_mode(
                            state.clone(),
                            session_id,
                            turn_permit,
                            headless_mode,
                        )
                        .await?;
                    }
                    Ok(body)
                }
                other => Err((-32602, format!("Unknown goal action: {other}"))),
            }
        }
        "session.shell" => {
            // `!cmd` / Shell mode: one command in the session's workspace,
            // outside the agent loop. Runs on the server, through the same
            // sandbox policy and timeout/output constants as the Bash tool, so
            // `!` cannot be used to step outside the sandbox or, in
            // `--connect` / SSH mode, to run on the wrong machine.
            let session_id = params
                .as_ref()
                .and_then(|p| p.get("session_id"))
                .and_then(|v| v.as_str())
                .filter(|value| !value.is_empty())
                .ok_or_else(|| (-32602, "Missing session_id".into()))?
                .to_string();
            let command = params
                .as_ref()
                .and_then(|p| p.get("command"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| (-32602, "Missing command".into()))?
                .to_string();
            let working_dir = session_working_dir_for(&state, &session_id).await?;
            let sandbox = state.session_sandbox_policy(&session_id).await;
            let timeout_s = state
                .config()
                .background
                .as_ref()
                .and_then(|background| background.bash_task_timeout_s)
                // `0` would kill instantly; treat it as unset.
                .filter(|seconds| *seconds > 0)
                .unwrap_or(kkagent_tools::builtin::bash::DEFAULT_TIMEOUT_S);
            let kaos = {
                let config = state.config();
                let remote = kkagent_kaos::RemoteConfig {
                    enabled: config.remote.enabled,
                    host: config.remote.host.clone(),
                    port: config.remote.port,
                    user: config.remote.user.clone(),
                    identity_file: config.remote.identity_file.clone(),
                    remote_cwd: config.remote.remote_cwd.clone(),
                };
                kkagent_kaos::environment_from_remote(Some(&remote), working_dir.clone())
            };
            let run = kkagent_tools::builtin::bash::run_oneshot_shell(
                &command,
                &working_dir,
                &working_dir,
                &sandbox,
                timeout_s * 1000,
                &kaos,
            )
            .await
            .map_err(|error| (-32000, error.to_string()))?;
            Ok(serde_json::json!({
                "command": command,
                "exit_code": run.exit_code,
                "output": run.output,
                "duration_ms": run.duration_ms,
                "timed_out": run.timed_out,
                "working_dir": working_dir.display().to_string(),
            }))
        }
        "session.interrupt" => {
            let session_id = params
                .as_ref()
                .and_then(|p| p.get("session_id"))
                .and_then(|v| v.as_str())
                .ok_or_else(|| (-32602, "Missing session_id".into()))?
                .to_string();
            // Optional caller identity (`tui-esc`, `mcp-stop`, `http`, …)
            // surfaced in the "Turn interrupted" log and TurnEnd hook payload.
            let source = params
                .as_ref()
                .and_then(|p| p.get("source"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| "rpc".to_string());
            // Esc / stop interrupts the *turn* only. Background Bash jobs
            // (dev servers, watchers, long builds) keep running unless the
            // caller is tearing the whole session down and opts in: killing
            // them on every Esc made the model relaunch them on its next step
            // and turned each Esc into another LLM request.
            let cancel_background = params
                .as_ref()
                .and_then(|p| p.get("cancel_background"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false);

            // Always flip the cooperative cancel flag first (works while session is out of the map).
            if let Some(flag) = state.interrupt_flags.lock().await.get(&session_id) {
                flag.store(true, std::sync::atomic::Ordering::SeqCst);
            }
            state.clear_pending_question(&session_id, None).await;
            state.clear_pending_tool_approval(&session_id, None).await;
            state
                .set_reconnect_status(&session_id, SessionStatus::Cancelling)
                .await;
            // Esc means "stop": pause the next-turn queue so the interrupt does
            // not get followed by the next queued prompt a millisecond later.
            // Released by a new prompt (`session.prompt`) or an explicit
            // `resume`. Server-side because the queue is server state: a client
            // that detached after interrupting must not leave it running.
            if !state.prompt_queue_state(&session_id).await.is_empty() {
                state.set_prompt_queue_held(&session_id, true).await;
            }
            if let Some(session) = state.sessions.lock().await.get(&session_id) {
                session.request_interrupt_with_source(&source);
            }
            // Session is mid-turn and owned by the agent loop: record the
            // source on the shared handle so it survives the map round-trip.
            if let Some(slot) = state.interrupt_sources.lock().await.get(&session_id) {
                if let Ok(mut guard) = slot.lock() {
                    *guard = Some(source.clone());
                }
            }
            // Abort LLM stream task if still registered (no-op once tools are running).
            if let Some(handle) = state.abort_registry.lock().await.remove(&session_id) {
                handle.abort();
            }
            // Session teardown: kill the background Bash jobs it owns and say
            // which of them were really seen stopping.
            let background = if cancel_background {
                Some(
                    state
                        .bash_shells
                        .cancel_session_and_wait(
                            &session_id,
                            Duration::from_millis(HTTP_CANCEL_WAIT_MS),
                        )
                        .await
                        .as_json(),
                )
            } else {
                None
            };
            tracing::info!(
                "Interrupt requested for session {} (source: {}, cancel_background: {})",
                session_id,
                source,
                cancel_background
            );
            let mut reply = serde_json::json!({
                "ok": true,
                "source": source,
                "cancel_background": cancel_background,
            });
            if let Some(background) = background {
                reply["background"] = background;
            }
            Ok(reply)
        }
        "session.btw" => {
            let session_id = params
                .as_ref()
                .and_then(|p| p.get("session_id"))
                .and_then(|v| v.as_str())
                .ok_or_else(|| (-32602, "Missing session_id".into()))?
                .to_string();
            let question = params
                .as_ref()
                .and_then(|p| p.get("text").or_else(|| p.get("question")))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            if question.is_empty() {
                return Err((-32602, "BTW question must not be empty".into()));
            }

            let idle_target = {
                let sessions = state.sessions.lock().await;
                sessions.get(&session_id).map(|session| {
                    (
                        session.services.btw.clone(),
                        session.services.agents.clone(),
                        session.messages.clone(),
                        session.get_model_alias(),
                    )
                })
            };
            let (btw_service, agents, messages, model_alias) = if let Some(target) = idle_target {
                target
            } else {
                let active = state
                    .active_btw_sessions
                    .lock()
                    .await
                    .get(&session_id)
                    .cloned()
                    .ok_or_else(|| (-32602, format!("Session not found: {session_id}")))?;
                let messages = active
                    .history
                    .read()
                    .unwrap_or_else(|error| error.into_inner())
                    .clone();
                let model_alias = state
                    .model_aliases
                    .lock()
                    .await
                    .get(&session_id)
                    .map(|alias| {
                        alias
                            .lock()
                            .unwrap_or_else(|error| error.into_inner())
                            .clone()
                    })
                    .filter(|alias| !alias.is_empty())
                    .or_else(|| state.config().default_model_alias().map(str::to_owned))
                    .ok_or_else(|| (-32000, "No default_model in config".into()))?;
                (active.service, active.agents, messages, model_alias)
            };
            if !btw_service.try_begin() {
                return Err((
                    -32001,
                    "Wait for /btw to finish before sending another question.".into(),
                ));
            }
            let agent_id = btw_service.start(&agents);
            let history = btw_service.context_snapshot(&messages);
            let prior_turns = btw_service.turns();
            let cancel = btw_service.cancel_flag();
            cancel.store(false, std::sync::atomic::Ordering::SeqCst);

            state
                .remember_pending_btw(
                    &session_id,
                    PendingBtwUi {
                        agent_id: agent_id.clone(),
                        question: question.clone(),
                        answer: String::new(),
                        thinking: String::new(),
                        streaming: true,
                        turns: prior_turns.clone(),
                        retry_status: None,
                    },
                )
                .await;

            let rpc_state = state.clone();
            let config = state.config();
            let sid = session_id.clone();
            let q = question.clone();
            let event_agent_id = agent_id.clone();
            let task_btw_service = btw_service.clone();
            tokio::spawn(async move {
                let mut answer = String::new();
                let mut thinking = String::new();
                let mut stream_error: Option<String> = None;
                let max_attempts = config
                    .loop_control
                    .as_ref()
                    .map(|control| control.max_attempts_per_step)
                    .unwrap_or(3)
                    .max(1);
                let retry_base = Duration::from_secs(
                    config
                        .loop_control
                        .as_ref()
                        .map(|control| control.rate_limit_retry_base_seconds)
                        .unwrap_or(5),
                );

                for attempt in 1..=max_attempts {
                    let (stream_tx, mut stream_rx) =
                        mpsc::channel::<kkagent_llm::types::StreamEvent>(256);
                    let stream_task = {
                        let config = config.clone();
                        let history = history.clone();
                        let prior = prior_turns.clone();
                        let question = q.clone();
                        let model_alias = model_alias.clone();
                        let cancel = cancel.clone();
                        tokio::spawn(async move {
                            SessionBtwService::stream_side_question(
                                &config,
                                &model_alias,
                                &history,
                                &prior,
                                &question,
                                stream_tx,
                                cancel,
                            )
                            .await
                        })
                    };

                    let mut attempt_error: Option<String> = None;
                    let mut retry_after = None;
                    let mut rate_limited = false;
                    let mut emitted_output = false;
                    while let Some(evt) = stream_rx.recv().await {
                        match evt {
                            kkagent_llm::types::StreamEvent::TextDelta(text) => {
                                emitted_output = true;
                                answer.push_str(&text);
                                {
                                    let mut pending = rpc_state.pending_btw.lock().await;
                                    if let Some(btw) = pending.get_mut(&sid) {
                                        if btw.agent_id == event_agent_id {
                                            btw.answer.push_str(&text);
                                            btw.retry_status = None;
                                        }
                                    }
                                }
                                rpc_state.publish_rpc_event(Frame::Event {
                                    event: "agent".into(),
                                    scope: None,
                                    data: serde_json::to_value(AgentEvent::BtwDelta {
                                        session_id: sid.clone(),
                                        agent_id: event_agent_id.clone(),
                                        text,
                                    })
                                    .unwrap_or_default(),
                                });
                            }
                            kkagent_llm::types::StreamEvent::ThinkingDelta(text) => {
                                emitted_output = true;
                                thinking.push_str(&text);
                                {
                                    let mut pending = rpc_state.pending_btw.lock().await;
                                    if let Some(btw) = pending.get_mut(&sid) {
                                        if btw.agent_id == event_agent_id {
                                            btw.thinking.push_str(&text);
                                            btw.retry_status = None;
                                        }
                                    }
                                }
                                rpc_state.publish_rpc_event(Frame::Event {
                                    event: "agent".into(),
                                    scope: None,
                                    data: serde_json::to_value(AgentEvent::BtwThinkingDelta {
                                        session_id: sid.clone(),
                                        agent_id: event_agent_id.clone(),
                                        text,
                                    })
                                    .unwrap_or_default(),
                                });
                            }
                            kkagent_llm::types::StreamEvent::Error(message) => {
                                attempt_error = Some(message);
                            }
                            kkagent_llm::types::StreamEvent::RateLimited {
                                message,
                                retry_after: server_delay,
                            } => {
                                attempt_error = Some(message);
                                retry_after = server_delay;
                                rate_limited = true;
                            }
                            kkagent_llm::types::StreamEvent::MessageEnd { .. } => {}
                            _ => {}
                        }
                    }

                    if let Err(error) = stream_task.await.unwrap_or(Ok(())) {
                        if attempt_error.is_none() {
                            attempt_error = Some(error.to_string());
                        }
                    }
                    let retryable = attempt_error.is_some()
                        && !emitted_output
                        && attempt < max_attempts
                        && !cancel.load(std::sync::atomic::Ordering::SeqCst);
                    if retryable {
                        let delay = btw_retry_delay(attempt, retry_after, rate_limited, retry_base);
                        let reason = attempt_error.as_deref().unwrap_or("LLM request failed");
                        {
                            let mut pending = rpc_state.pending_btw.lock().await;
                            if let Some(btw) = pending.get_mut(&sid) {
                                if btw.agent_id == event_agent_id {
                                    btw.retry_status = Some(format!(
                                        "retry {attempt} in {}s: {reason}",
                                        delay.as_secs().max(1)
                                    ));
                                }
                            }
                        }
                        let publish = |frame: Frame| rpc_state.publish_rpc_event(frame);
                        if wait_for_btw_retry(
                            &publish,
                            &sid,
                            &event_agent_id,
                            attempt,
                            reason,
                            delay,
                            &cancel,
                        )
                        .await
                        {
                            continue;
                        }
                    }
                    stream_error = attempt_error;
                    break;
                }

                if stream_error.is_none()
                    && !answer.trim().is_empty()
                    && task_btw_service.is_current(&cancel)
                {
                    task_btw_service.push_turn(BtwTurn {
                        question: q.clone(),
                        answer: answer.clone(),
                    });
                }

                task_btw_service.end(&cancel);

                {
                    let mut pending = rpc_state.pending_btw.lock().await;
                    if let Some(btw) = pending.get_mut(&sid) {
                        if btw.agent_id == event_agent_id {
                            btw.streaming = false;
                            btw.retry_status = None;
                            btw.turns = task_btw_service.turns();
                            if stream_error.is_some() {
                                btw.answer = answer;
                                btw.thinking = thinking;
                            } else {
                                btw.question.clear();
                                btw.answer.clear();
                                btw.thinking.clear();
                            }
                        }
                    }
                }

                rpc_state.publish_rpc_event(Frame::Event {
                    event: "agent".into(),
                    scope: None,
                    data: serde_json::to_value(AgentEvent::BtwEnd {
                        session_id: sid,
                        agent_id: event_agent_id,
                        error: stream_error,
                    })
                    .unwrap_or_default(),
                });
            });

            Ok(serde_json::json!({
                "ok": true,
                "agent_id": agent_id,
                "question": question,
            }))
        }
        "session.btw_cancel" => {
            let session_id = params
                .as_ref()
                .and_then(|p| p.get("session_id"))
                .and_then(|v| v.as_str())
                .ok_or_else(|| (-32602, "Missing session_id".into()))?;
            let service = {
                let sessions = state.sessions.lock().await;
                sessions
                    .get(session_id)
                    .map(|session| session.services.btw.clone())
            };
            if let Some(service) = service {
                service.request_cancel();
            } else if let Some(active) = state.active_btw_sessions.lock().await.get(session_id) {
                active.service.request_cancel();
            }
            Ok(serde_json::json!({"ok": true}))
        }
        "session.btw_delete" => {
            let session_id = params
                .as_ref()
                .and_then(|p| p.get("session_id"))
                .and_then(|v| v.as_str())
                .ok_or_else(|| (-32602, "Missing session_id".into()))?;
            let target = {
                let sessions = state.sessions.lock().await;
                sessions.get(session_id).map(|session| {
                    (
                        session.services.btw.clone(),
                        session.services.agents.clone(),
                    )
                })
            };
            if let Some((service, agents)) = target {
                service.clear(&agents);
            } else if let Some(active) = state.active_btw_sessions.lock().await.get(session_id) {
                active.service.clear(&active.agents);
            }
            state.clear_pending_btw(session_id).await;
            Ok(serde_json::json!({"ok": true}))
        }
        "session.prompt_queue" => {
            // Queue operations. The queue is server state (see
            // `prompt_queue.rs`); a client mirrors it from
            // `AgentEvent::PromptQueueUpdated` and asks for edits here. Actions:
            //   enqueue  {item:{id?,text,images?,as_steer?}} -> append + publish
            //   hold     {} -> pause automatic flushing (after an interrupt)
            //   release  {} -> resume flushing (a new prompt, or Enter)
            //   resume   {} -> release *and* flush the next item now
            //   clear    {} -> drop the queue
            //   remove   {id} -> drop one item
            //   move     {id, delta} -> reorder one item
            // `state` is returned by every action so a caller never needs a
            // second round trip to learn what the queue looks like now.
            let session_id = params
                .as_ref()
                .and_then(|p| p.get("session_id"))
                .and_then(|v| v.as_str())
                .filter(|value| !value.is_empty())
                .ok_or_else(|| (-32602, "Missing session_id".into()))?
                .to_string();
            let action = params
                .as_ref()
                .and_then(|p| p.get("action"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| (-32602, "Missing action".into()))?
                .to_lowercase();
            // The queue is keyed by session id, so every action needs a session
            // that exists. Without this check a typo (or a client holding a
            // deleted session id) grows the map with queues nothing will ever
            // read — and `clear` on a dead session would be reported as success.
            ensure_session_loaded(&state, &session_id)
                .await
                .map_err(|error| {
                    if error == "session not found" {
                        (-32602, format!("Session not found: {session_id}"))
                    } else {
                        (-32000, error)
                    }
                })?;
            match action.as_str() {
                "enqueue" => {
                    let value = params
                        .as_ref()
                        .and_then(|p| p.get("item"))
                        .ok_or_else(|| (-32602, "Missing item".into()))?;
                    let text = value
                        .get("text")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_string();
                    let images = value
                        .get("images")
                        .and_then(|v| v.as_array())
                        .map(|images| {
                            images
                                .iter()
                                .filter_map(|image| {
                                    let media_type = image
                                        .get("media_type")
                                        .or_else(|| image.get("mime_type"))
                                        .and_then(|v| v.as_str())?
                                        .to_string();
                                    let data =
                                        image.get("data").and_then(|v| v.as_str())?.to_string();
                                    Some((media_type, data))
                                })
                                .collect::<Vec<_>>()
                        })
                        .unwrap_or_default();
                    if text.trim().is_empty() && images.is_empty() {
                        return Err((-32602, "Queued prompt must not be empty".into()));
                    }
                    let item = kkagent_protocol::QueuedPromptItem {
                        id: value
                            .get("id")
                            .and_then(|v| v.as_str())
                            .filter(|id| !id.is_empty())
                            .map(str::to_string)
                            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
                        text,
                        images,
                        as_steer: value
                            .get("as_steer")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false),
                    };
                    let state_now = state.push_prompt_queue_item(&session_id, item).await?;
                    Ok(serde_json::json!({ "ok": true, "state": state_now }))
                }
                "hold" => {
                    state.set_prompt_queue_held(&session_id, true).await;
                    let state_now = state.prompt_queue_state(&session_id).await;
                    Ok(serde_json::json!({ "ok": true, "state": state_now }))
                }
                "release" => {
                    state.set_prompt_queue_held(&session_id, false).await;
                    let state_now = state.prompt_queue_state(&session_id).await;
                    Ok(serde_json::json!({ "ok": true, "state": state_now }))
                }
                "resume" => {
                    // Release and flush: what Enter on an empty composer means
                    // when the queue was paused by an interrupt.
                    state.set_prompt_queue_held(&session_id, false).await;
                    let flushed = flush_prompt_queue(&state, &session_id).await;
                    let state_now = state.prompt_queue_state(&session_id).await;
                    Ok(serde_json::json!({
                        "ok": true,
                        "flushed": flushed,
                        "state": state_now,
                    }))
                }
                "clear" => {
                    let state_now = state
                        .mutate_prompt_queue(&session_id, |state_now| {
                            state_now.items.clear();
                            Ok(())
                        })
                        .await?;
                    Ok(serde_json::json!({ "ok": true, "state": state_now }))
                }
                "remove" => {
                    let id = params
                        .as_ref()
                        .and_then(|p| p.get("id"))
                        .and_then(|v| v.as_str())
                        .filter(|id| !id.is_empty())
                        .ok_or_else(|| (-32602, "Missing id".into()))?;
                    let state_now = state
                        .mutate_prompt_queue(&session_id, |state_now| {
                            let before = state_now.items.len();
                            state_now.items.retain(|item| item.id != id);
                            if state_now.items.len() == before {
                                return Err(format!("Queued prompt not found: {id}"));
                            }
                            Ok(())
                        })
                        .await?;
                    Ok(serde_json::json!({ "ok": true, "state": state_now }))
                }
                "move" => {
                    let id = params
                        .as_ref()
                        .and_then(|p| p.get("id"))
                        .and_then(|v| v.as_str())
                        .filter(|id| !id.is_empty())
                        .ok_or_else(|| (-32602, "Missing id".into()))?;
                    let delta = params
                        .as_ref()
                        .and_then(|p| p.get("delta"))
                        .and_then(|v| v.as_i64())
                        .unwrap_or(0);
                    let state_now = state
                        .mutate_prompt_queue(&session_id, |state_now| {
                            let Some(index) = state_now.items.iter().position(|item| item.id == id)
                            else {
                                return Err(format!("Queued prompt not found: {id}"));
                            };
                            let target = index
                                .saturating_add_signed(delta as isize)
                                .min(state_now.items.len().saturating_sub(1));
                            if target != index {
                                let item = state_now.items.remove(index);
                                state_now.items.insert(target, item);
                            }
                            Ok(())
                        })
                        .await?;
                    Ok(serde_json::json!({ "ok": true, "state": state_now }))
                }
                other => Err((
                    -32602,
                    format!(
                        "Unknown prompt_queue action `{other}` \
                         (expected enqueue, hold, release, resume, clear, remove, move)"
                    ),
                )),
            }
        }
        "session.set_permission_mode" => {
            let session_id = params
                .as_ref()
                .and_then(|p| p.get("session_id"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let mode: PermissionMode = params
                .as_ref()
                .and_then(|p| p.get("mode"))
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            // Always update the shared Arc (works mid-turn while session is out of the map).
            let mut updated = false;
            if let Some(arc) = state.permission_modes.lock().await.get(&session_id) {
                *arc.lock().unwrap_or_else(|e| e.into_inner()) = mode;
                updated = true;
            }
            if let Some(session) = state.sessions.lock().await.get(&session_id) {
                session.set_permission_mode(mode);
                updated = true;
            }
            if !updated {
                return Err((-32602, format!("Session not found: {}", session_id)));
            }
            tracing::info!("Session {} permission mode set to {}", session_id, mode);
            let _ = rpc_event_tx
                .send(Frame::Event {
                    event: "agent".into(),
                    scope: None,
                    data: serde_json::to_value(AgentEvent::SessionConfigChanged {
                        session_id: session_id.clone(),
                        permission_mode: Some(mode.to_string()),
                        model: None,
                        plan_mode: None,
                        working_dir: None,
                        thinking: None,
                        thinking_effort: None,
                        extra_dirs: None,
                        source: Some("rpc".into()),
                    })
                    .unwrap_or_default(),
                })
                .await;
            Ok(serde_json::json!({"ok": true, "mode": mode}))
        }
        "session.set_plan_mode" => {
            let session_id = params
                .as_ref()
                .and_then(|p| p.get("session_id"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let enabled = params
                .as_ref()
                .and_then(|p| p.get("enabled"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if session_id.is_empty() {
                return Err((-32602, "Missing session_id".into()));
            }

            let mut request = state
                .plan_mode_requests
                .lock()
                .await
                .get(&session_id)
                .cloned();
            if request.is_none() {
                ensure_session_loaded(&state, &session_id)
                    .await
                    .map_err(|error| {
                        if error == "session not found" {
                            (-32602, format!("Session not found: {session_id}"))
                        } else {
                            (-32000, error)
                        }
                    })?;
                request = state
                    .plan_mode_requests
                    .lock()
                    .await
                    .get(&session_id)
                    .cloned();
            }

            let request =
                request.ok_or_else(|| (-32602, format!("Session not found: {session_id}")))?;

            // `/plan clear` drops the plan as well as leaving plan mode. The
            // plan file is what a resume reads, so clearing only the client's
            // copy would bring the plan back on the next resume.
            let clear_plan = params
                .as_ref()
                .and_then(|p| p.get("clear_plan"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false);

            if clear_plan {
                // The clear goes through the *shared* handles for the same
                // reason a mid-turn mode change does: while a turn owns the
                // session, the only way to reach it is the handle the loop
                // reads back at its next sync point. Writing the file here
                // alone let the turn end overwrite it with the plan id it was
                // still holding ("the cleared plan came back").
                request.store(false, std::sync::atomic::Ordering::SeqCst);
                let clear = state
                    .plan_clear_requests
                    .lock()
                    .await
                    .get(&session_id)
                    .cloned();
                if let Some(clear) = clear {
                    clear.store(true, std::sync::atomic::Ordering::SeqCst);
                }
            } else {
                request.store(enabled, std::sync::atomic::Ordering::SeqCst);
            }

            // If the turn has already put the Session back, persist now. If it
            // is still running, AgentLoop (and its locked reinsertion path)
            // consumes the shared request without rejecting the RPC.
            let live = {
                let mut sessions = state.sessions.lock().await;
                match sessions.get_mut(&session_id) {
                    Some(session) => {
                        session
                            .sync_requested_plan_mode()
                            .map_err(|error| (-32000, error.to_string()))?;
                        true
                    }
                    None => false,
                }
            };
            if clear_plan && !live {
                // The session is inside a running turn. Clear what is on disk
                // right now so a resume that happens mid-turn does not resurrect
                // the plan; the shared `plan_clear_requests` handle set above is
                // what makes the clear stick once the turn hands the session
                // back, because the turn end writes its own plan state.
                let working_dir = state
                    .session_store
                    .get_session(&session_id)
                    .await
                    .ok()
                    .flatten()
                    .map(|record| PathBuf::from(record.working_dir))
                    .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| ".".into()));
                kkagent_core::session::clear_persisted_plan(&session_id, &working_dir)
                    .map_err(|error| (-32000, error.to_string()))?;
            }
            let _ = rpc_event_tx
                .send(Frame::Event {
                    event: "agent".into(),
                    scope: None,
                    data: serde_json::to_value(AgentEvent::SessionConfigChanged {
                        session_id: session_id.clone(),
                        permission_mode: None,
                        model: None,
                        plan_mode: Some(enabled),
                        working_dir: None,
                        thinking: None,
                        thinking_effort: None,
                        extra_dirs: None,
                        source: Some("rpc".into()),
                    })
                    .unwrap_or_default(),
                })
                .await;
            Ok(serde_json::json!({"ok": true}))
        }
        "session.set_model" => {
            let session_id = params
                .as_ref()
                .and_then(|p| p.get("session_id"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let model = params
                .as_ref()
                .and_then(|p| p.get("model"))
                .and_then(|v| v.as_str())
                .ok_or_else(|| (-32602, "Missing model".into()))?
                .to_string();
            state
                .validate_model_alias(&model, format!("Unknown model: {model}"))
                .await
                .map_err(|error| (-32602, error))?;
            // Always update the shared Arc (works mid-turn while session is out of the map).
            let mut updated = false;
            if let Some(arc) = state.model_aliases.lock().await.get(&session_id) {
                *arc.lock().unwrap_or_else(|e| e.into_inner()) = model.clone();
                updated = true;
            }
            if let Some(session) = state.sessions.lock().await.get(&session_id) {
                session.set_model_alias(model.clone());
                updated = true;
            }
            if !updated {
                return Err((-32602, format!("Session not found: {}", session_id)));
            }
            // Persist so resume restores this session's model (not global default).
            state
                .transcript
                .lock()
                .await
                .set_model(&session_id, &model)
                .map_err(|e| (-32000, e.to_string()))?;
            tracing::info!("Session {} model set to {}", session_id, model);
            // Switching the model can change the effective effort (the model's
            // `default_effort`), so the event carries the freshly resolved one.
            let effort_now = state.session_thinking_effort_for(&session_id).await;
            let _ = rpc_event_tx
                .send(Frame::Event {
                    event: "agent".into(),
                    scope: None,
                    data: serde_json::to_value(AgentEvent::SessionConfigChanged {
                        session_id: session_id.clone(),
                        permission_mode: None,
                        model: Some(model.clone()),
                        plan_mode: None,
                        working_dir: None,
                        thinking: None,
                        thinking_effort: thinking_effort_event_value(effort_now),
                        extra_dirs: None,
                        source: Some("rpc".into()),
                    })
                    .unwrap_or_default(),
                })
                .await;
            // A primary equal to the global `fallback_model` silently disables
            // the fallback (`SessionFallbackModel::resolve` drops it). Tell the
            // client so it can ask for an explicit policy instead of guessing
            // from its own config copy.
            let fallback_conflict = state
                .config()
                .fallback_model
                .as_deref()
                .is_some_and(|fallback| fallback == model.as_str());
            // Capability precheck, shared with the TUI through
            // `ModelCapability::precheck` so both sides say the same thing —
            // the docs already promised the server ran it, but only the TUI
            // did, so an HTTP / web-UI client switched to a model without
            // vision or with too small a window silently.
            let precheck = session_model_precheck(&state, &session_id, &model).await;
            // The new model's window: the client's footer ring is sized from it,
            // and the switch itself is what changed it — waiting for the next
            // `usage_update` would leave the old model's window on screen for a
            // whole turn.
            let context_window = context_window_for_model(&state.config(), &model);
            Ok(serde_json::json!({
                "ok": true,
                "model": model,
                "fallback_conflict": fallback_conflict,
                "precheck": precheck,
                "context_window": context_window,
            }))
        }
        "session.set_fallback_model" => {
            let session_id = params
                .as_ref()
                .and_then(|p| p.get("session_id"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let mode = params
                .as_ref()
                .and_then(|p| p.get("mode"))
                .and_then(|v| v.as_str())
                .ok_or_else(|| (-32602, "Missing fallback mode".into()))?;
            let fallback = match mode {
                "inherit" => SessionFallbackModel::Inherit,
                "disabled" => SessionFallbackModel::Disabled,
                "model" => {
                    let model = params
                        .as_ref()
                        .and_then(|p| p.get("model"))
                        .and_then(|v| v.as_str())
                        .filter(|model| !model.is_empty())
                        .ok_or_else(|| (-32602, "Missing fallback model".into()))?;
                    if state.config().resolve_model(model).is_none() {
                        return Err((-32602, format!("Unknown fallback model: {model}")));
                    }
                    let primary = state
                        .model_aliases
                        .lock()
                        .await
                        .get(&session_id)
                        .map(|alias| alias.lock().unwrap_or_else(|e| e.into_inner()).clone())
                        .or_else(|| {
                            state.sessions.try_lock().ok().and_then(|sessions| {
                                sessions.get(&session_id).map(Session::get_model_alias)
                            })
                        });
                    if primary.as_deref() == Some(model) {
                        return Err((
                            -32602,
                            "Fallback model must differ from the session model".into(),
                        ));
                    }
                    SessionFallbackModel::Model(model.to_string())
                }
                _ => return Err((-32602, format!("Unknown fallback mode: {mode}"))),
            };

            let mut updated = false;
            if let Some(handle) = state.fallback_models.lock().await.get(&session_id) {
                *handle.lock().unwrap_or_else(|e| e.into_inner()) = fallback.clone();
                updated = true;
            }
            if let Some(session) = state.sessions.lock().await.get(&session_id) {
                session.set_fallback_model(fallback.clone());
                updated = true;
            }
            if !updated {
                return Err((-32602, format!("Session not found: {session_id}")));
            }
            state
                .transcript
                .lock()
                .await
                .set_fallback_model(&session_id, fallback.persisted_value())
                .map_err(|e| (-32000, e.to_string()))?;
            tracing::info!(session_id, mode, "Session fallback model updated");
            Ok(serde_json::json!({
                "ok": true,
                "mode": mode,
                "model": fallback.persisted_value().filter(|model| !model.is_empty()),
            }))
        }
        "session.set_thinking" => {
            let session_id = params
                .as_ref()
                .and_then(|p| p.get("session_id"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            if session_id.is_empty() {
                return Err((-32602, "Missing session_id".into()));
            }
            // `effort: null` (or absent) clears the session override, so the
            // model's `default_effort` / the global `[thinking]` apply again.
            // `"off"` turns thinking off for this session.
            let raw_effort = params
                .as_ref()
                .and_then(|p| p.get("effort"))
                .and_then(|v| v.as_str())
                .map(|effort| effort.trim().to_lowercase())
                .filter(|effort| !effort.is_empty());
            ensure_session_loaded(&state, &session_id)
                .await
                .map_err(|error| {
                    if error == "session not found" {
                        (-32602, format!("Session not found: {session_id}"))
                    } else {
                        (-32000, error)
                    }
                })?;
            // The model's declared `support_efforts` is the authority on which
            // levels it takes. Validated here (not in a client) so every client
            // — TUI, HTTP, web UI — is held to the same rule, and a client
            // holding a stale config copy cannot make an unsupported request.
            if let Some(effort) = raw_effort.as_deref().filter(|e| *e != "off") {
                if !kkagent_config::is_known_effort(effort) {
                    return Err((
                        -32602,
                        format!(
                            "Unknown thinking effort '{effort}' (expected one of: {}, or off)",
                            kkagent_config::EFFORT_LADDER.join(", ")
                        ),
                    ));
                }
                // The model alias this session will actually run: its own when
                // it has one, else the process default. Skipping the check when
                // the session had no alias yet let an unsupported effort
                // through on a freshly-created session.
                let config = state.config();
                let alias = match session_model_alias(&state, &session_id).await {
                    Some(alias) => Some(alias),
                    None => config.default_model_alias().map(str::to_string),
                };
                let model_config = alias
                    .as_deref()
                    .and_then(|alias| config.resolve_model(alias).map(|(m, _)| m.clone()));
                if let Some(model_config) = model_config {
                    if !kkagent_config::model_supports_effort(&model_config, effort) {
                        let supported = kkagent_config::supported_efforts(&model_config)
                            .unwrap_or_default()
                            .join(", ");
                        return Err((
                            -32602,
                            format!(
                                "Model does not support effort '{effort}' (supported: {supported})"
                            ),
                        ));
                    }
                }
            }
            let thinking = match raw_effort.as_deref() {
                None => None,
                Some("off") => Some(kkagent_config::ThinkingConfig {
                    enabled: false,
                    effort: None,
                    keep: None,
                }),
                Some(effort) => Some(kkagent_config::ThinkingConfig {
                    enabled: true,
                    effort: Some(effort.to_string()),
                    keep: None,
                }),
            };
            // Persist before touching the shared handle: a failed metadata
            // write then leaves both the session and the handle on the old
            // value instead of half-applying the change. An idle session is in
            // the map and writes through; a turn that owns the session leaves
            // only the handle, and the turn end flushes it to the metadata.
            let mut updated = false;
            if let Some(session) = state.sessions.lock().await.get_mut(&session_id) {
                session
                    .set_thinking_override_persisted(thinking.clone())
                    .map_err(|error| (-32000, error.to_string()))?;
                updated = true;
            }
            if let Some(handle) = state.thinking_overrides.lock().await.get(&session_id) {
                *handle.lock().unwrap_or_else(|e| e.into_inner()) = thinking.clone();
                updated = true;
            }
            if !updated {
                return Err((-32602, format!("Session not found: {session_id}")));
            }
            tracing::info!(
                session_id,
                effort = raw_effort.as_deref().unwrap_or("default"),
                "Session thinking effort updated"
            );
            let effort_now = state.session_thinking_effort_for(&session_id).await;
            let _ = rpc_event_tx
                .send(Frame::Event {
                    event: "agent".into(),
                    scope: None,
                    data: serde_json::to_value(AgentEvent::SessionConfigChanged {
                        session_id: session_id.clone(),
                        permission_mode: None,
                        model: None,
                        plan_mode: None,
                        working_dir: None,
                        thinking: Some(thinking_config_event_value(thinking.as_ref())),
                        thinking_effort: thinking_effort_event_value(effort_now.clone()),
                        extra_dirs: None,
                        source: Some("rpc".into()),
                    })
                    .unwrap_or_default(),
                })
                .await;
            Ok(serde_json::json!({
                "ok": true,
                "effort": thinking.as_ref().filter(|t| t.enabled).and_then(|t| t.effort.clone()),
                "enabled": thinking.as_ref().is_none_or(|t| t.enabled),
                "thinking_effort": effort_now,
            }))
        }
        "session.add_dir" => {
            // Grant this session access to one more directory (`/add-dir`).
            // The path is resolved and validated here, not in a client: a
            // client cannot see the server's filesystem (remote mode) and must
            // not be able to widen a session's path policy on its own.
            let session_id = params
                .as_ref()
                .and_then(|p| p.get("session_id"))
                .and_then(|v| v.as_str())
                .filter(|value| !value.is_empty())
                .ok_or_else(|| (-32602, "Missing session_id".into()))?
                .to_string();
            let raw = params
                .as_ref()
                .and_then(|p| p.get("path"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| (-32602, "Missing path".into()))?;
            let workspace = session_working_dir_for(&state, &session_id).await?;
            // Relative paths resolve against the session workspace — the same
            // rule tool calls use, so `/add-dir ../sibling` means what the
            // user sees in the TUI.
            let requested = kkagent_config::expand_user_path(raw);
            let candidate = if requested.is_absolute() {
                requested
            } else {
                workspace.join(requested)
            };
            let resolved = std::fs::canonicalize(&candidate).map_err(|error| {
                (
                    -32602,
                    format!("Cannot resolve `{}`: {error}", candidate.display()),
                )
            })?;
            if !resolved.is_dir() {
                return Err((-32602, format!("Not a directory: {}", resolved.display())));
            }
            // The same sensitive-path rule the sandbox applies to extra roots:
            // HOME and credential directories (`.ssh`, `.aws`, …) stay closed
            // unless the server explicitly allows them.
            let config = state.config();
            if let Some(problem) = kkagent_config::sandbox_path_problem(
                &resolved,
                config.sandbox.allow_sensitive_extra_paths,
            ) {
                return Err((
                    -32602,
                    format!("Refusing `{}`: {problem}", resolved.display()),
                ));
            }
            // Both sides canonical: the stored workspace may be a symlinked
            // path (macOS `/var` → `/private/var`) while the grant resolved.
            let canonical_workspace =
                std::fs::canonicalize(&workspace).unwrap_or_else(|_| workspace.clone());
            if resolved == canonical_workspace {
                return Err((
                    -32602,
                    format!("`{}` is already the session workspace", resolved.display()),
                ));
            }
            ensure_session_loaded(&state, &session_id)
                .await
                .map_err(|error| {
                    if error == "session not found" {
                        (-32602, format!("Session not found: {session_id}"))
                    } else {
                        (-32000, error)
                    }
                })?;

            // The session (idle, in `sessions`) and the shared handle (a turn
            // that owns the Session) point at the same `Arc<RwLock<..>>`, so a
            // grant lands in both views at once. Persist through the idle
            // session when it is here; a mid-turn grant is flushed to the
            // metadata by the turn end (`sync_extra_dirs_persisted`).
            let mut added = false;
            let mut updated = false;
            if let Some(session) = state.sessions.lock().await.get_mut(&session_id) {
                added = session
                    .add_dir_persisted(resolved.clone())
                    .map_err(|error| (-32000, error.to_string()))?;
                tracing::info!(
                    session_id,
                    dir = %resolved.display(),
                    added,
                    "Session extra directory granted"
                );
                updated = true;
            } else if let Some(handle) = state.extra_dirs.lock().await.get(&session_id) {
                let mut dirs = handle.write().unwrap_or_else(|e| e.into_inner());
                if !dirs.contains(&resolved) {
                    dirs.push(resolved.clone());
                    added = true;
                }
                updated = true;
            }
            if !updated {
                return Err((-32602, format!("Session not found: {session_id}")));
            }
            // The idle session and the shared handle point at the same grants,
            // so read whichever exists (the handle is what a running turn
            // updates). Locks are taken one at a time.
            let from_session = state
                .sessions
                .lock()
                .await
                .get(&session_id)
                .map(|session| session.extra_dirs());
            let extra_dirs = match from_session {
                Some(dirs) => dirs,
                None => state
                    .extra_dirs
                    .lock()
                    .await
                    .get(&session_id)
                    .map(|handle| handle.read().unwrap_or_else(|e| e.into_inner()).clone())
                    .unwrap_or_default(),
            };
            let _ = rpc_event_tx
                .send(Frame::Event {
                    event: "agent".into(),
                    scope: None,
                    data: serde_json::to_value(AgentEvent::SessionConfigChanged {
                        session_id: session_id.clone(),
                        permission_mode: None,
                        model: None,
                        plan_mode: None,
                        working_dir: None,
                        thinking: None,
                        thinking_effort: None,
                        extra_dirs: Some(
                            extra_dirs
                                .iter()
                                .map(|dir| dir.to_string_lossy().into_owned())
                                .collect(),
                        ),
                        source: Some("rpc".into()),
                    })
                    .unwrap_or_default(),
                })
                .await;
            Ok(serde_json::json!({
                "ok": true,
                "path": resolved.to_string_lossy(),
                "added": added,
                "extra_dirs": extra_dirs
                    .iter()
                    .map(|dir| dir.to_string_lossy().into_owned())
                    .collect::<Vec<_>>(),
            }))
        }
        "session.cancel_tool" => {
            let session_id = params
                .as_ref()
                .and_then(|p| p.get("session_id"))
                .and_then(|v| v.as_str())
                .ok_or_else(|| (-32602, "Missing session_id".into()))?
                .to_string();
            let tool_call_id = params
                .as_ref()
                .and_then(|p| p.get("tool_call_id"))
                .and_then(|v| v.as_str())
                .ok_or_else(|| (-32602, "Missing tool_call_id".into()))?
                .to_string();
            // Best-effort: cancel matching background shell jobs for this session.
            let stopped = state.bash_shells.stop(&tool_call_id).await
                != kkagent_tools::builtin::bash::StopOutcome::NotFound;
            if !stopped {
                // Also try listing and stopping by description match — shell_id may differ.
                for (id, _desc, _status, running) in state.bash_shells.list_jobs().await {
                    if running && id.contains(&tool_call_id) {
                        let _ = state.bash_shells.stop(&id).await;
                    }
                }
            }
            let _ = rpc_event_tx
                .send(Frame::Event {
                    event: "agent".into(),
                    scope: None,
                    data: serde_json::to_value(AgentEvent::ToolCancelled {
                        session_id: session_id.clone(),
                        tool_call_id: tool_call_id.clone(),
                        reason: Some("cancelled by user".into()),
                    })
                    .unwrap_or_default(),
                })
                .await;
            Ok(serde_json::json!({
                "ok": true,
                "tool_call_id": tool_call_id,
                "stopped_shell": stopped,
            }))
        }
        "session.set_title" => {
            let session_id = params
                .as_ref()
                .and_then(|p| p.get("session_id"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let title = params
                .as_ref()
                .and_then(|p| p.get("title"))
                .and_then(|v| v.as_str())
                .ok_or_else(|| (-32602, "Missing title".into()))?
                .to_string();
            {
                let mut sessions = state.sessions.lock().await;
                if let Some(session) = sessions.get_mut(&session_id) {
                    session
                        .set_title_persisted(title.clone())
                        .map_err(|e| (-32000, e.to_string()))?;
                }
            }
            let _ = SessionStore::open_default().rename(&session_id, &title);
            let db = state.transcript.lock().await;
            let _ = db.set_title(&session_id, &title);
            Ok(serde_json::json!({"ok": true, "title": title}))
        }
        "session.undo" => {
            let session_id = params
                .as_ref()
                .and_then(|p| p.get("session_id"))
                .and_then(|v| v.as_str())
                .ok_or_else(|| (-32602, "Missing session_id".into()))?
                .to_string();
            let count = params
                .as_ref()
                .and_then(|p| p.get("count"))
                .and_then(|v| v.as_u64())
                .unwrap_or(1) as usize;

            let (undone, keep, warnings, restored_files) = {
                let mut sessions = state.sessions.lock().await;
                let session = sessions
                    .get_mut(&session_id)
                    .ok_or_else(|| (-32602, format!("Session not found: {}", session_id)))?;
                let result = kkagent_core::undo_turns(session, count);
                (
                    result.undone_turns,
                    result.message_count,
                    result.warnings,
                    result.restored_files,
                )
            };

            // If nothing could be undone in the current session and there is a
            // parent (archived) session, cross the compaction boundary by
            // forking from the parent.
            if undone == 0 {
                let parent_id = {
                    let db = state.transcript.lock().await;
                    db.get_session(&session_id)
                        .ok()
                        .flatten()
                        .and_then(|r| r.parent_session_id)
                };
                if let Some(parent_id) = parent_id {
                    // Fork the archived session so the user lands on a full
                    // pre-compaction branch. message_limit targets the last
                    // N user turns from the end.
                    let parent_messages = {
                        let db = state.transcript.lock().await;
                        db.load_messages(&parent_id)
                            .map(|r| messages_from_records(&r))
                            .unwrap_or_default()
                    };
                    let parent_turns = kkagent_core::editable_turns(&parent_messages);
                    let remaining = count.saturating_sub(undone);
                    let target_turn_idx = parent_turns.len().saturating_sub(remaining);
                    let message_limit = parent_turns
                        .get(target_turn_idx)
                        .map(|t| t.message_index)
                        .unwrap_or(parent_messages.len());

                    let fork_id = format!(
                        "{}::undo-{}",
                        session_id,
                        &uuid::Uuid::new_v4().to_string()[..8]
                    );
                    let db = state.transcript.lock().await;
                    match db.fork_session_with_message_limit(
                        &parent_id,
                        &fork_id,
                        None,
                        message_limit,
                    ) {
                        Ok(()) => {
                            return Ok(serde_json::json!({
                                "ok": true,
                                "undone": 0,
                                "message_count": keep,
                                "fork_session_id": fork_id,
                            }));
                        }
                        Err(error) => {
                            tracing::warn!("undo cross-compact fork failed: {error}");
                        }
                    }
                }
                return Err((-32000, "Nothing to undo".into()));
            }

            {
                let db = state.transcript.lock().await;
                let _ = db.truncate_messages(&session_id, keep);
            }
            let messages = {
                let sessions = state.sessions.lock().await;
                sessions
                    .get(&session_id)
                    .map(|s| s.messages.clone())
                    .unwrap_or_default()
            };
            let working_dir = {
                let sessions = state.sessions.lock().await;
                sessions
                    .get(&session_id)
                    .map(|s| s.working_dir.clone())
                    .unwrap_or_default()
            };
            let mut response = serde_json::json!({
                "ok": true,
                "undone": undone,
                "message_count": keep,
                "messages": messages,
            });
            if !restored_files.is_empty() {
                response["restored_files"] =
                    serde_json::json!(workspace_relative_paths(&restored_files, &working_dir));
            }
            if !warnings.is_empty() {
                response["warnings"] = serde_json::json!(warnings);
            }
            Ok(response)
        }
        "session.restore" => {
            let session_id = params
                .as_ref()
                .and_then(|p| p.get("session_id"))
                .and_then(|v| v.as_str())
                .ok_or_else(|| (-32602, "Missing session_id".into()))?
                .to_string();
            let turn_index = params
                .as_ref()
                .and_then(|p| p.get("turn_index"))
                .and_then(|v| v.as_u64())
                .ok_or_else(|| (-32602, "Missing turn_index".into()))?
                as usize;
            ensure_session_loaded(&state, &session_id)
                .await
                .map_err(|error| {
                    if error == "session not found" {
                        (-32602, format!("Session not found: {session_id}"))
                    } else {
                        (-32000, error)
                    }
                })?;
            let (undone, keep, already_current, warnings, restored_files) = {
                let mut sessions = state.sessions.lock().await;
                let session = sessions
                    .get_mut(&session_id)
                    .ok_or_else(|| (-32602, format!("Session not found: {}", session_id)))?;
                let starts = session.user_turn_starts();
                let keep_index = *starts
                    .get(turn_index)
                    .ok_or_else(|| (-32602, format!("Turn not found: {turn_index}")))?;
                if turn_index + 1 >= starts.len() {
                    (0usize, session.messages.len(), true, Vec::new(), Vec::new())
                } else {
                    let (undone, keep) = session
                        .restore_keeping_user_message(keep_index)
                        .map_err(|error| (-32000, error.to_string()))?;
                    (
                        undone,
                        keep,
                        false,
                        session.take_undo_warnings(),
                        session.take_undo_restored_files(),
                    )
                }
            };
            {
                let db = state.transcript.lock().await;
                let _ = db.truncate_messages(&session_id, keep);
            }
            let messages = {
                let sessions = state.sessions.lock().await;
                sessions
                    .get(&session_id)
                    .map(|s| s.messages.clone())
                    .unwrap_or_default()
            };
            let working_dir = {
                let sessions = state.sessions.lock().await;
                sessions
                    .get(&session_id)
                    .map(|s| s.working_dir.clone())
                    .unwrap_or_default()
            };
            let mut response = serde_json::json!({
                "ok": true,
                "restored": !already_current,
                "undone": undone,
                "turn_index": turn_index,
                "message_count": keep,
                "messages": messages,
            });
            if !restored_files.is_empty() {
                response["restored_files"] =
                    serde_json::json!(workspace_relative_paths(&restored_files, &working_dir));
            }
            if !warnings.is_empty() {
                response["warnings"] = serde_json::json!(warnings);
            }
            Ok(response)
        }
        "skills.list" => {
            let list = state.skills.list().await;
            let mut items = Vec::new();
            for e in list {
                let enabled = state.skills.is_enabled(&e.name).await;
                items.push(serde_json::json!({
                    "name": e.name,
                    "description": e.description,
                    "path": e.path.display().to_string(),
                    "triggers": e.triggers,
                    "enabled": enabled,
                }));
            }
            Ok(serde_json::json!({"skills": items}))
        }
        "skills.set_enabled" => {
            let name = params
                .as_ref()
                .and_then(|p| p.get("name"))
                .and_then(|v| v.as_str())
                .ok_or_else(|| (-32602, "Missing skill name".into()))?
                .trim()
                .to_string();
            if name.is_empty() {
                return Err((-32602, "Skill name must not be empty".into()));
            }
            let enabled = params
                .as_ref()
                .and_then(|p| p.get("enabled"))
                .and_then(|v| v.as_bool())
                .ok_or_else(|| (-32602, "Missing enabled bool".into()))?;
            let known = state
                .skills
                .list()
                .await
                .into_iter()
                .any(|e| e.name == name);
            if !known {
                return Err((-32602, format!("Skill not found: {name}")));
            }
            state.skills.set_skill_enabled(&name, enabled).await;
            persist_disabled_extensions(&state)
                .await
                .map_err(|e| (-32000, e))?;
            Ok(serde_json::json!({
                "name": name,
                "enabled": enabled,
            }))
        }
        "mcp.list" => {
            let snap = state.mcp.status_snapshot().await;
            Ok(mcp_status_json(&snap))
        }
        "mcp.status" => {
            let snap = state.mcp.status_snapshot().await;
            Ok(mcp_status_json(&snap))
        }
        "mcp.set_enabled" => {
            let name = params
                .as_ref()
                .and_then(|p| p.get("name"))
                .and_then(|v| v.as_str())
                .ok_or_else(|| (-32602, "Missing MCP server name".into()))?
                .trim()
                .to_string();
            if name.is_empty() {
                return Err((-32602, "MCP server name must not be empty".into()));
            }
            let enabled = params
                .as_ref()
                .and_then(|p| p.get("enabled"))
                .and_then(|v| v.as_bool())
                .ok_or_else(|| (-32602, "Missing enabled bool".into()))?;
            state
                .mcp
                .set_enabled(&name, enabled)
                .await
                .map_err(|e| (-32000, e.to_string()))?;
            state.publish_mcp_status().await;
            persist_disabled_extensions(&state)
                .await
                .map_err(|e| (-32000, e))?;
            Ok(serde_json::json!({
                "name": name,
                "enabled": enabled,
            }))
        }
        "skills.activate" => {
            let session_id = params
                .as_ref()
                .and_then(|p| p.get("session_id"))
                .and_then(|v| v.as_str())
                .ok_or_else(|| (-32602, "Missing session_id".into()))?
                .to_string();
            let skill_name = params
                .as_ref()
                .and_then(|p| p.get("name").or_else(|| p.get("skill_name")))
                .and_then(|v| v.as_str())
                .ok_or_else(|| (-32602, "Missing skill name".into()))?
                .trim()
                .to_string();
            if skill_name.is_empty() {
                return Err((-32602, "Skill name must not be empty".into()));
            }
            if !state.skills.is_enabled(&skill_name).await {
                return Err((
                    -32000,
                    format!("Skill \"{skill_name}\" is disabled. Enable it in /skills."),
                ));
            }
            let skill_args = params
                .as_ref()
                .and_then(|p| p.get("args"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();

            let turn_permit = state
                .turn_locks
                .try_acquire(&session_id)
                .await
                .map_err(|message| (-32001, message))?;

            let working_dir = {
                let sessions = state.sessions.lock().await;
                sessions
                    .get(&session_id)
                    .map(|s| s.working_dir.clone())
                    .ok_or_else(|| (-32602, format!("Session not found: {session_id}")))?
            };

            let (entry, content) = state
                .skills
                .load_for(&working_dir, &skill_name)
                .await
                .map_err(|e| (-32000, e.to_string()))?;
            let skill_dir = entry.root.to_string_lossy().to_string();
            let prompt = kkagent_tools::render_user_slash_skill_prompt(
                &entry.name,
                &skill_args,
                &content,
                Some(&skill_dir),
            );
            let resolved_name = entry.name.clone();

            {
                let mut sessions = state.sessions.lock().await;
                let session = sessions
                    .get_mut(&session_id)
                    .ok_or_else(|| (-32602, format!("Session not found: {session_id}")))?;
                session.clear_interrupt();
                session.add_user_message(prompt);
                session.begin_turn();
            }

            {
                let snapshot = {
                    let sessions = state.sessions.lock().await;
                    sessions.get(&session_id).map(|s| {
                        let rewrite = s.transcript_rewrite_required;
                        let start = if rewrite {
                            0
                        } else {
                            s.persisted_message_count.min(s.messages.len())
                        };
                        (s.messages[start..].to_vec(), start, rewrite)
                    })
                };
                if let Some((pending, start, rewrite)) = snapshot {
                    let persisted = {
                        let db = state.transcript.lock().await;
                        let result = if rewrite {
                            serialize_transcript_messages(&pending).and_then(|messages| {
                                db.replace_messages(&session_id, &messages, None)
                            })
                        } else {
                            serialize_transcript_messages(&pending)
                                .and_then(|messages| db.append_messages(&session_id, &messages))
                        };
                        if let Err(error) = &result {
                            tracing::warn!("Failed to persist skill activation: {error}");
                        }
                        result.is_ok()
                    };
                    if persisted {
                        if let Some(session) = state.sessions.lock().await.get_mut(&session_id) {
                            session.persisted_message_count = start + pending.len();
                            session.transcript_rewrite_required = false;
                            if session.title.is_none() {
                                let title: String =
                                    format!("/{resolved_name}").chars().take(200).collect();
                                let db = state.transcript.lock().await;
                                if db.set_title(&session_id, &title).is_ok() {
                                    session.title = Some(title);
                                }
                            }
                        }
                    }
                }
            }

            let activation_id = uuid::Uuid::new_v4().to_string();
            let _ = rpc_event_tx
                .send(Frame::Event {
                    event: "agent".into(),
                    scope: None,
                    data: serde_json::to_value(AgentEvent::SkillActivated {
                        session_id: session_id.clone(),
                        activation_id,
                        skill_name: resolved_name.clone(),
                        skill_args: if skill_args.trim().is_empty() {
                            None
                        } else {
                            Some(skill_args)
                        },
                        trigger: "user-slash".into(),
                    })
                    .unwrap_or_default(),
                })
                .await;

            spawn_session_agent_turn(state, session_id, turn_permit).await?;
            Ok(serde_json::json!({
                "activated": true,
                "skill_name": resolved_name,
            }))
        }
        "plugins.list" => {
            let list = state.plugins.list().await;
            Ok(serde_json::json!({"plugins": list}))
        }
        // Expand a plugin slash command's `promptTemplate` with the user's
        // arguments. The template is the plugin's declaration, so the expansion
        // is the server's: a client used to reimplement `{{args}}` / `{{argN}}`
        // itself, which meant the rules lived in a place that does not own them.
        "plugins.render_command" => {
            let command = params
                .as_ref()
                .and_then(|p| p.get("command"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| (-32602, "Missing command".into()))?;
            let args = params
                .as_ref()
                .and_then(|p| p.get("args"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            // Accept both the wire spelling (`plugin:ask`) and the bare name.
            let name = command.strip_prefix("plugin:").unwrap_or(command);
            let list = state.plugins.list().await;
            let mut found = None;
            'plugins: for plugin in &list {
                if !plugin.enabled {
                    continue;
                }
                for entry in &plugin.slash_commands {
                    let Some(template) = entry.prompt_template() else {
                        continue;
                    };
                    if entry.name() == name {
                        found = Some(kkagent_core::plugin::render_prompt_template(template, args));
                        break 'plugins;
                    }
                }
            }
            match found {
                Some(prompt) => Ok(serde_json::json!({ "prompt": prompt })),
                None => Err((
                    -32602,
                    format!("Plugin command `{command}` has no prompt template"),
                )),
            }
        }
        "plugins.reload" => {
            let count = state
                .plugins
                .reload()
                .await
                .map_err(|error| (-32000, error.to_string()))?;
            let (mcp_servers, tools) = refresh_plugin_mcp(&state)
                .await
                .map_err(|error| (-32000, error.to_string()))?;
            Ok(serde_json::json!({
                "plugins": count,
                "mcp_servers": mcp_servers,
                "tools": tools,
            }))
        }
        "plugins.marketplaces.list" => {
            let mut marketplaces = Vec::new();
            let mut sources = std::collections::HashSet::new();
            for (index, catalog) in configured_plugin_marketplace_catalogs(state.config().as_ref())
                .into_iter()
                .enumerate()
            {
                if !sources.insert(catalog.source.clone()) {
                    continue;
                }
                let id = if index == 0 {
                    "default".to_string()
                } else {
                    format!("config-{index}")
                };
                let name = catalog.name.unwrap_or_else(|| {
                    if index == 0 {
                        "Default marketplace".into()
                    } else {
                        format!("Marketplace {}", index + 1)
                    }
                });
                marketplaces.push(serde_json::json!({
                    "id": id,
                    "name": name,
                    "source": catalog.source,
                    "removable": false,
                }));
            }
            for marketplace in state
                .plugins
                .registered_marketplaces()
                .await
                .map_err(|error| (-32000, error.to_string()))?
            {
                if sources.insert(marketplace.source.clone()) {
                    marketplaces.push(serde_json::json!({
                        "id": marketplace.id,
                        "name": marketplace.name,
                        "source": marketplace.source,
                        "addedAt": marketplace.added_at,
                        "removable": true,
                    }));
                }
            }
            Ok(serde_json::json!({"marketplaces": marketplaces}))
        }
        "plugins.marketplaces.add" => {
            let source = params
                .as_ref()
                .and_then(|value| value.get("source"))
                .and_then(|value| value.as_str())
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| (-32602, "Missing plugin marketplace source".into()))?;
            let name = params
                .as_ref()
                .and_then(|value| value.get("name"))
                .and_then(|value| value.as_str());
            let cwd = std::env::current_dir().map_err(|error| (-32000, error.to_string()))?;
            let marketplace = state
                .plugins
                .add_marketplace(source, name, &cwd)
                .await
                .map_err(|error| (-32000, error.to_string()))?;
            serde_json::to_value(marketplace).map_err(|error| (-32000, error.to_string()))
        }
        "plugins.marketplaces.remove" => {
            let id = params
                .as_ref()
                .and_then(|value| value.get("id"))
                .and_then(|value| value.as_str())
                .ok_or_else(|| (-32602, "Missing plugin marketplace id".into()))?;
            state
                .plugins
                .remove_marketplace(id)
                .await
                .map_err(|error| (-32000, error.to_string()))?;
            Ok(serde_json::json!({"id": id, "removed": true}))
        }
        "plugins.marketplace" => {
            let explicit = params
                .as_ref()
                .and_then(|value| value.get("source"))
                .and_then(|value| value.as_str());
            let source = configured_plugin_marketplace(state.config().as_ref(), explicit)
                .map_err(|error| (-32602, error.to_string()))?;
            let cwd = std::env::current_dir().map_err(|error| (-32000, error.to_string()))?;
            let marketplace = state
                .plugins
                .marketplace(&source, &cwd)
                .await
                .map_err(|error| (-32000, error.to_string()))?;
            serde_json::to_value(marketplace).map_err(|error| (-32000, error.to_string()))
        }
        "plugins.install" => {
            let requested = params
                .as_ref()
                .and_then(|value| value.get("source"))
                .and_then(|value| value.as_str())
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| (-32602, "Missing plugin source or marketplace id".into()))?;
            let explicit_marketplace = params
                .as_ref()
                .and_then(|value| value.get("marketplace"))
                .and_then(|value| value.as_str());
            let local_source_exists = std::path::Path::new(requested).exists();
            let looks_like_url = requested.starts_with("http://")
                || requested.starts_with("https://")
                || requested.starts_with("file://");
            let record = if local_source_exists || looks_like_url {
                state
                    .plugins
                    .install(requested, None)
                    .await
                    .map_err(|error| (-32000, error.to_string()))?
            } else {
                install_marketplace_plugin(&state, requested, explicit_marketplace)
                    .await
                    .map_err(|error| (-32000, error.to_string()))?
            };
            let (mcp_servers, tools) = refresh_plugin_mcp(&state)
                .await
                .map_err(|error| (-32000, error.to_string()))?;
            Ok(serde_json::json!({
                "plugin": record,
                "mcp_servers": mcp_servers,
                "tools": tools,
            }))
        }
        "plugins.update" => {
            let id = params
                .as_ref()
                .and_then(|value| value.get("id"))
                .and_then(|value| value.as_str())
                .ok_or_else(|| (-32602, "Missing plugin id".into()))?;
            let managed = state
                .plugins
                .is_managed(id)
                .await
                .map_err(|error| (-32000, error.to_string()))?;
            let record = if managed {
                state
                    .plugins
                    .update(id)
                    .await
                    .map_err(|error| (-32000, error.to_string()))?
            } else {
                install_marketplace_plugin(&state, id, None)
                    .await
                    .map_err(|error| (-32000, error.to_string()))?
            };
            let (mcp_servers, tools) = refresh_plugin_mcp(&state)
                .await
                .map_err(|error| (-32000, error.to_string()))?;
            Ok(serde_json::json!({
                "plugin": record,
                "mcp_servers": mcp_servers,
                "tools": tools,
            }))
        }
        "plugins.enable" | "plugins.disable" => {
            let id = params
                .as_ref()
                .and_then(|value| value.get("id"))
                .and_then(|value| value.as_str())
                .ok_or_else(|| (-32602, "Missing plugin id".into()))?;
            let enabled = method == "plugins.enable";
            let kind = state
                .plugins
                .set_enabled(id, enabled)
                .await
                .map_err(|error| (-32000, error.to_string()))?;
            if kind == kkagent_core::plugin_marketplace::MarketplaceKind::Skill {
                // The record is what the marketplace lists, but the running
                // skill catalog decides what a session can load — keep both in
                // step, and let the config mirror the catalog.
                state.skills.set_skill_enabled(id, enabled).await;
                persist_disabled_extensions(&state)
                    .await
                    .map_err(|error| (-32000, error))?;
            }
            let (mcp_servers, tools) = refresh_plugin_mcp(&state)
                .await
                .map_err(|error| (-32000, error.to_string()))?;
            Ok(serde_json::json!({
                "id": id,
                "enabled": enabled,
                "mcp_servers": mcp_servers,
                "tools": tools,
            }))
        }
        "plugins.remove" => {
            let id = params
                .as_ref()
                .and_then(|value| value.get("id"))
                .and_then(|value| value.as_str())
                .ok_or_else(|| (-32602, "Missing plugin id".into()))?;
            state
                .plugins
                .remove(id)
                .await
                .map_err(|error| (-32000, error.to_string()))?;
            let (mcp_servers, tools) = refresh_plugin_mcp(&state)
                .await
                .map_err(|error| (-32000, error.to_string()))?;
            Ok(serde_json::json!({
                "id": id,
                "removed": true,
                "mcp_servers": mcp_servers,
                "tools": tools,
            }))
        }
        "plugins.info" => {
            let id = params
                .as_ref()
                .and_then(|value| value.get("id"))
                .and_then(|value| value.as_str())
                .ok_or_else(|| (-32602, "Missing plugin id".into()))?;
            let plugin = state
                .plugins
                .list()
                .await
                .into_iter()
                .find(|plugin| plugin.name == id)
                .ok_or_else(|| (-32000, format!("plugin {id} is not installed")))?;
            serde_json::to_value(plugin).map_err(|error| (-32000, error.to_string()))
        }
        "session.compact" => {
            let session_id = params
                .as_ref()
                .and_then(|p| p.get("session_id"))
                .and_then(|v| v.as_str())
                .ok_or_else(|| (-32602, "Missing session_id".into()))?
                .to_string();
            let instruction = params
                .as_ref()
                .and_then(|p| p.get("instruction"))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());

            // Same lock as turns: refuse while a turn (or another compact) is active.
            let turn_permit = state
                .turn_locks
                .try_acquire(&session_id)
                .await
                .map_err(|_| {
                    (
                        -32000,
                        "Cannot compact while a turn is active. Wait for it to finish, then retry."
                            .into(),
                    )
                })?;

            let (messages, session_model_alias) = {
                let sessions = state.sessions.lock().await;
                if let Some(session) = sessions.get(&session_id) {
                    (session.messages.clone(), Some(session.get_model_alias()))
                } else {
                    drop(sessions);
                    let db = state.transcript.lock().await;
                    let records = db
                        .load_messages(&session_id)
                        .map_err(|e| (-32000, e.to_string()))?;
                    (messages_from_records(&records), None)
                }
            };

            if messages.is_empty() {
                drop(turn_permit);
                return Err((-32000, "No messages to compact in current history.".into()));
            }

            let _ = state
                .set_reconnect_status(&session_id, SessionStatus::Compacting)
                .await;
            state.publish_rpc_event(Frame::Event {
                event: "agent".into(),
                scope: None,
                data: serde_json::to_value(AgentEvent::StatusUpdate {
                    session_id: session_id.clone(),
                    status: SessionStatus::Compacting,
                })
                .unwrap_or_default(),
            });

            // Fork the session to an archived copy before compaction so
            // undo/fork can transparently reach earlier turns.
            let pre_compaction_messages: Vec<serde_json::Value> = messages
                .iter()
                .filter_map(|m| serde_json::to_value(m).ok())
                .collect();
            let archive_session_id = {
                let db = state.transcript.lock().await;
                let short = &uuid::Uuid::new_v4().to_string()[..8];
                let archive_id = format!("{session_id}::compact-{short}");
                match db.fork_session(&session_id, &archive_id, None, None) {
                    Ok(()) => {
                        let _ = db.set_archived(&archive_id, true);
                        let _ = db.set_parent_session_id(&session_id, &archive_id);
                        Some(archive_id)
                    }
                    Err(error) => {
                        tracing::warn!("pre-compact fork failed: {error}");
                        None
                    }
                }
            };

            let state_clone = state.clone();
            let sid = session_id.clone();
            tokio::spawn(async move {
                let _turn_permit = turn_permit;
                let before = messages.len();
                let mut messages = messages;

                // LLM summary can take a while — do not hold the RPC handler.
                // The spawned task does not own the live session, so the
                // summarizer usage cannot be folded into its tracker here.
                let result = kkagent_core::compact_full_async(
                    state_clone.config(),
                    &mut messages,
                    instruction.as_deref(),
                    session_model_alias.as_deref(),
                    None,
                )
                .await;

                // Persist rebuilt history (kept users + summary). No assistant/tool
                // tails — avoids toolcall pairing 400s after resume.
                let replacement: Vec<(String, String)> = messages
                    .iter()
                    .filter_map(|m| {
                        let json = serde_json::to_string(&m.content).ok()?;
                        Some((m.role.clone(), json))
                    })
                    .collect();
                let persist_err = {
                    let db = state_clone.transcript.lock().await;
                    db.replace_messages(&sid, &replacement, Some(&result.summary))
                        .err()
                        .map(|e| e.to_string())
                };

                let completed = if let Some(err) = persist_err {
                    AgentEvent::CompactCompleted {
                        session_id: sid.clone(),
                        deleted: 0,
                        kept_user_message_count: 0,
                        messages: Vec::new(),
                        error: Some(format!("Failed to persist compacted history: {err}")),
                        archive_session_id: archive_session_id.clone(),
                        pre_compaction_messages: None,
                        context_tokens: None,
                    }
                } else {
                    let context_tokens = {
                        let mut sessions = state_clone.sessions.lock().await;
                        if let Some(session) = sessions.get_mut(&sid) {
                            session.messages = messages.clone();
                            session.persisted_message_count = session.messages.len();
                            session.transcript_rewrite_required = false;
                            session.invalidate_undo_message_indices();
                            // The last measurement described the pre-compaction
                            // history, which no longer exists.
                            session.usage.clear_last_step();
                            let after =
                                kkagent_core::TokenCounter::estimate_messages(&session.messages);
                            session.last_compacted_tokens = Some(after);
                            // What the client shows as the resulting context:
                            // the rewritten messages plus the system prompt they
                            // are sent with. The tool schemas are not at hand on
                            // this RPC path, so this slightly under-estimates;
                            // the next LLM call replaces it with the provider's
                            // own number. Without it the context indicator read
                            // `0%` right after every /compact.
                            let estimate = after
                                + kkagent_core::TokenCounter::estimate_text(
                                    &session.effective_system_prompt(),
                                );
                            session.usage.set_context_estimate(estimate);
                            session.persist_usage();
                            Some(estimate)
                        } else {
                            None
                        }
                    };
                    let deleted =
                        before.saturating_sub(result.kept_user_message_count.saturating_add(1));
                    let messages_json: Vec<serde_json::Value> = messages
                        .iter()
                        .filter_map(|m| serde_json::to_value(m).ok())
                        .collect();
                    AgentEvent::CompactCompleted {
                        session_id: sid.clone(),
                        deleted: deleted as u64,
                        kept_user_message_count: result.kept_user_message_count as u64,
                        messages: messages_json,
                        error: None,
                        archive_session_id: archive_session_id.clone(),
                        pre_compaction_messages: Some(pre_compaction_messages),
                        context_tokens,
                    }
                };

                state_clone.note_agent_event_for_resume(&completed).await;
                state_clone.publish_rpc_event(Frame::Event {
                    event: "agent".into(),
                    scope: None,
                    data: serde_json::to_value(&completed).unwrap_or_default(),
                });
                state_clone.publish_rpc_event(Frame::Event {
                    event: "agent".into(),
                    scope: None,
                    data: serde_json::to_value(AgentEvent::StatusUpdate {
                        session_id: sid,
                        status: SessionStatus::Idle,
                    })
                    .unwrap_or_default(),
                });
            });

            Ok(serde_json::json!({
                "ok": true,
                "started": true,
                "session_id": session_id,
            }))
        }
        "swarm.enter" => {
            let session_id = params
                .as_ref()
                .and_then(|p| p.get("session_id"))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let trigger = match params
                .as_ref()
                .and_then(|p| p.get("trigger"))
                .and_then(|v| v.as_str())
                .unwrap_or("slash")
            {
                "tool" => kkagent_core::SwarmModeTrigger::Tool,
                "auto" => kkagent_core::SwarmModeTrigger::Auto,
                _ => kkagent_core::SwarmModeTrigger::Slash,
            };
            let mut sessions = state.sessions.lock().await;
            let session = if let Some(id) = session_id {
                sessions
                    .get_mut(&id)
                    .ok_or_else(|| (-32602, format!("Session not found: {id}")))?
            } else {
                sessions
                    .values_mut()
                    .next()
                    .ok_or_else(|| (-32000, "No active session".into()))?
            };
            let reminder = session.swarm.enter(trigger);
            if let Some(r) = reminder {
                session.add_user_message(r.into());
            }
            Ok(serde_json::json!({
                "ok": true,
                "active": session.swarm.is_active(),
                "roster": session.swarm.roster().iter().map(|m| {
                    serde_json::json!({"id": m.id, "role": m.role, "status": m.status})
                }).collect::<Vec<_>>(),
            }))
        }
        "swarm.exit" => {
            let session_id = params
                .as_ref()
                .and_then(|p| p.get("session_id"))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let mut sessions = state.sessions.lock().await;
            let session = if let Some(id) = session_id {
                sessions
                    .get_mut(&id)
                    .ok_or_else(|| (-32602, format!("Session not found: {id}")))?
            } else {
                sessions
                    .values_mut()
                    .next()
                    .ok_or_else(|| (-32000, "No active session".into()))?
            };
            let reminder = session.swarm.exit();
            if let Some(r) = reminder {
                session.add_user_message(r.into());
            }
            Ok(serde_json::json!({"ok": true, "active": false}))
        }
        "session.usage" => {
            let session_id = params
                .as_ref()
                .and_then(|p| p.get("session_id"))
                .and_then(|v| v.as_str())
                .ok_or_else(|| (-32602, "Missing session_id".into()))?;
            let sessions = state.sessions.lock().await;
            let session = sessions
                .get(session_id)
                .ok_or_else(|| (-32602, format!("Session not found: {session_id}")))?;
            let snap = session.usage.snapshot();
            Ok(serde_json::json!({
                "input_tokens": snap.input_tokens,
                "output_tokens": snap.output_tokens,
                "cache_read_input_tokens": snap.cache_read_input_tokens,
                "cache_creation_input_tokens": snap.cache_creation_input_tokens,
                "steps": snap.steps,
                "turns": snap.turns,
                "cache_hit_ratio": snap.cache_hit_ratio(session.usage.input_includes_cache()),
            }))
        }
        "tasks.list" => {
            let all = state.subagents.list_all().await;
            let tasks: Vec<_> = all
                .into_iter()
                .map(|t| {
                    serde_json::json!({
                        "task_id": t.agent_id,
                        "description": t.description,
                        "status": t.status,
                        "result": t.result,
                        "error": t.error,
                        "turns_used": t.turns_used,
                    })
                })
                .collect();
            Ok(serde_json::json!({"tasks": tasks}))
        }
        "tasks.stop" => {
            let task_id = params
                .as_ref()
                .and_then(|p| p.get("task_id").or_else(|| p.get("agent_id")))
                .and_then(|v| v.as_str())
                .ok_or_else(|| (-32602, "Missing task_id".into()))?;
            match state.subagents.stop(task_id).await {
                Ok(state) => Ok(serde_json::json!({
                    "ok": true,
                    "task_id": state.agent_id,
                    "status": "cancelled",
                })),
                Err(e) => Err((-32000, e.to_string())),
            }
        }
        "ps.list" => {
            let session_id = params
                .as_ref()
                .and_then(|p| p.get("session_id"))
                .and_then(|v| v.as_str())
                .ok_or_else(|| (-32602, "Missing session_id".into()))?;
            // Keep a bounded tail of recently finished jobs visible too, so a
            // completed/failed task doesn't just vanish from /ps the instant
            // it stops running (issues/bash_background_issues.md #7 point 4).
            const RECENT_FINISHED_LIMIT: usize = 5;
            let processes: Vec<_> = state
                .bash_shells
                .list_for_session(session_id, RECENT_FINISHED_LIMIT)
                .await
                .into_iter()
                .map(|job| {
                    serde_json::json!({
                        "task_id": job.id,
                        "description": job.description,
                        "command": job.command,
                        "elapsed_secs": job.elapsed_secs,
                        "status": job.status,
                        "running": job.running,
                    })
                })
                .collect();
            Ok(serde_json::json!({ "processes": processes }))
        }
        "ps.output" => {
            let task_id = params
                .as_ref()
                .and_then(|p| p.get("task_id"))
                .and_then(|v| v.as_str())
                .ok_or_else(|| (-32602, "Missing task_id".into()))?;
            match state.bash_shells.snapshot_detail(task_id).await {
                Some(job) => Ok(serde_json::json!({
                    "task_id": job.id,
                    "description": job.description,
                    "command": job.command,
                    "status": job.status,
                    "elapsed_secs": job.elapsed_secs,
                    "exit_code": job.exit_code,
                    "running": job.running,
                    "output": job.output,
                    "log_path": job.log_path,
                })),
                None => Err((-32000, format!("Unknown task: {task_id}"))),
            }
        }
        "ps.stop" => {
            let task_id = params
                .as_ref()
                .and_then(|p| p.get("task_id"))
                .and_then(|v| v.as_str())
                .ok_or_else(|| (-32602, "Missing task_id".into()))?;
            match state.bash_shells.stop(task_id).await {
                kkagent_tools::builtin::bash::StopOutcome::Confirmed => Ok(serde_json::json!({
                    "ok": true,
                    "task_id": task_id,
                    "status": "cancelled",
                })),
                kkagent_tools::builtin::bash::StopOutcome::Requested => Ok(serde_json::json!({
                    "ok": true,
                    "task_id": task_id,
                    "status": "stop_requested",
                })),
                kkagent_tools::builtin::bash::StopOutcome::NotFound => {
                    Err((-32000, format!("Unknown or finished task: {task_id}")))
                }
            }
        }
        "cron.list" => {
            let jobs = state.cron.list().await;
            let mut sorted = jobs;
            sorted.sort_by_key(|job| job.next_run);
            let jobs_json: Vec<_> = sorted
                .iter()
                .map(|job| {
                    serde_json::json!({
                        "id": job.id,
                        "expression_or_delay": job.expression_or_delay,
                        "prompt": job.prompt,
                        "next_run": job.next_run.to_rfc3339(),
                        "created_at": job.created_at.to_rfc3339(),
                        "recurring": job.recurring,
                        "enabled": job.enabled,
                        "session_id": job.session_id,
                    })
                })
                .collect();
            Ok(serde_json::json!({ "jobs": jobs_json }))
        }
        "cron.delete" => {
            let id = params
                .as_ref()
                .and_then(|p| p.get("id"))
                .and_then(|v| v.as_str())
                .ok_or_else(|| (-32602, "Missing id".into()))?;
            match state.cron.delete(id).await {
                Ok(true) => Ok(serde_json::json!({ "ok": true, "id": id })),
                Ok(false) => Err((-32000, format!("Unknown cron id: {id}"))),
                Err(error) => Err((-32000, error.to_string())),
            }
        }
        "session.resolve_pending_plan_review" => {
            let params = params.ok_or_else(|| (-32602, "Missing approval response".into()))?;
            let session_id = params
                .get("session_id")
                .and_then(|value| value.as_str())
                .ok_or_else(|| (-32602, "Missing session_id".into()))?
                .to_string();
            let response =
                serde_json::from_value::<kkagent_protocol::ApprovalResponse>(params.clone())
                    .map_err(|error| (-32602, format!("Invalid approval response: {error}")))?;
            let turn_permit = state
                .turn_locks
                .try_acquire(&session_id)
                .await
                .map_err(|message| (-32001, message))?;

            let mut session = {
                let mut sessions = state.sessions.lock().await;
                sessions
                    .remove(&session_id)
                    .ok_or_else(|| (-32602, format!("Session not found: {session_id}")))?
            };
            let resolution = (|| -> Result<(bool, bool), (i32, String)> {
                let request = session
                    .pending_plan_review()
                    .ok_or_else(|| (-32602, "No persisted plan review for this session".into()))?;
                if request.approval_id != response.approval_id {
                    return Err((-32602, "Approval id no longer matches".into()));
                }
                let display = request
                    .tool_input_display
                    .as_ref()
                    .and_then(PlanReviewDisplay::from_display_json)
                    .ok_or_else(|| (-32602, "Persisted plan review is invalid".into()))?;
                let (output, exit_plan_mode) = resolve_exit_plan_approval(&response, &display);
                if exit_plan_mode {
                    session
                        .set_plan_mode_persisted(false)
                        .map_err(|error| (-32000, error.to_string()))?;
                } else {
                    session
                        .set_pending_plan_review(None)
                        .map_err(|error| (-32000, error.to_string()))?;
                }

                let turn_started = !output.stop_turn
                    && response.decision != kkagent_protocol::ApprovalDecision::Cancelled;
                if turn_started {
                    session.clear_interrupt();
                    session.add_user_message(format!(
                        "<system-reminder>\nThe application restarted while ExitPlanMode was awaiting review. The user has now resolved that saved review.\n\n{}\n\nContinue from this result. If revisions were requested, update the plan file and call ExitPlanMode again. If the plan was approved, execute the approved plan.\n</system-reminder>",
                        output.content
                    ));
                    session.begin_turn();
                }
                Ok((turn_started, exit_plan_mode))
            })();

            let (turn_started, plan_mode_changed) = match resolution {
                Ok(result) => result,
                Err(error) => {
                    state.sessions.lock().await.insert(session_id, session);
                    return Err(error);
                }
            };
            {
                let db = state.transcript.lock().await;
                if let Err(error) = persist_session_messages(&db, &mut session) {
                    tracing::warn!(%error, "failed to persist resumed plan review resolution");
                }
            }
            let plan_mode = session.plan_mode;
            state
                .sessions
                .lock()
                .await
                .insert(session_id.clone(), session);

            if plan_mode_changed {
                let data = serde_json::to_value(AgentEvent::PlanModeChanged {
                    session_id: session_id.clone(),
                    enabled: plan_mode,
                })
                .unwrap_or_default();
                let _ = rpc_event_tx
                    .send(Frame::Event {
                        event: "agent".into(),
                        scope: None,
                        data,
                    })
                    .await;
            }
            if turn_started {
                spawn_session_agent_turn(state, session_id.clone(), turn_permit).await?;
            }
            Ok(serde_json::json!({
                "ok": true,
                "session_id": session_id,
                "turn_started": turn_started,
                "plan_mode": plan_mode,
            }))
        }
        "approval.respond" => {
            if let Some(params) = params {
                if let Ok(response) =
                    serde_json::from_value::<kkagent_protocol::ApprovalResponse>(params.clone())
                {
                    // Prefer session_id from params if present
                    let session_id = params
                        .get("session_id")
                        .and_then(|v| v.as_str())
                        .map(String::from);
                    let mut pending = state.pending_tool_approvals.lock().await;
                    let sid = if let Some(sid) = session_id {
                        let is_current = pending
                            .get(&sid)
                            .is_some_and(|request| request.approval_id == response.approval_id);
                        if !is_current {
                            return Err((
                                -32000,
                                format!(
                                    "Approval {} {} for session {sid}",
                                    response.approval_id,
                                    kkagent_protocol::APPROVAL_NOT_PENDING
                                ),
                            ));
                        }
                        sid
                    } else {
                        let mut matches = pending
                            .iter()
                            .filter(|(_, request)| request.approval_id == response.approval_id)
                            .map(|(sid, _)| sid.clone());
                        let sid = matches.next().ok_or_else(|| {
                            (
                                -32000,
                                format!(
                                    "Approval {} {}",
                                    response.approval_id,
                                    kkagent_protocol::APPROVAL_NOT_PENDING
                                ),
                            )
                        })?;
                        if matches.next().is_some() {
                            return Err((
                                -32000,
                                format!(
                                    "Approval {} is ambiguous without a session_id",
                                    response.approval_id
                                ),
                            ));
                        }
                        sid
                    };

                    let tx = state
                        .approval_txs
                        .lock()
                        .await
                        .get(&sid)
                        .cloned()
                        .ok_or_else(|| {
                            (-32602, format!("No approval channel for session: {sid}"))
                        })?;
                    tx.try_send(response.clone()).map_err(|error| {
                        (
                            -32000,
                            format!("Failed to deliver approval response: {error}"),
                        )
                    })?;
                    pending.remove(&sid);
                    return Ok(serde_json::json!({"ok": true}));
                }
            }
            Err((-32602, "Invalid approval response".into()))
        }
        "question.respond" => {
            if let Some(params) = params {
                if let Ok(response) =
                    serde_json::from_value::<kkagent_protocol::QuestionResponse>(params.clone())
                {
                    let session_id = params
                        .get("session_id")
                        .and_then(|v| v.as_str())
                        .map(String::from);
                    let txs = state.question_txs.lock().await;
                    if let Some(sid) = session_id {
                        let tx = txs.get(&sid).ok_or_else(|| {
                            (-32602, format!("No question channel for session: {sid}"))
                        })?;
                        tx.try_send(response.clone()).map_err(|error| {
                            (
                                -32000,
                                format!("Failed to deliver question response: {error}"),
                            )
                        })?;
                        drop(txs);
                        state
                            .clear_pending_question(&sid, Some(response.question_id.as_str()))
                            .await;
                        return Ok(serde_json::json!({"ok": true}));
                    }
                    let mut delivered = 0usize;
                    for tx in txs.values() {
                        if tx.try_send(response.clone()).is_ok() {
                            delivered += 1;
                        }
                    }
                    return if delivered > 0 {
                        Ok(serde_json::json!({"ok": true, "delivered": delivered}))
                    } else {
                        Err((-32000, "No question channel accepted the response".into()))
                    };
                }
            }
            Err((-32602, "Invalid question response".into()))
        }
        _ => Err((-32601, format!("Method not found: {}", method))),
    }
}

#[cfg(test)]
mod http_path_tests {
    use super::*;
    use crate::runtime_http_tests::test_server_state;

    #[test]
    fn serializes_plan_resume_payload_with_full_content() {
        let value = plan_state_json(kkagent_core::SessionPlanState {
            enabled: true,
            id: "2026-08-11_resume_plan".into(),
            path: PathBuf::from("/sessions/s1/agents/main/plans/2026-08-11_resume_plan.md"),
            content: Some("# Resume plan\n\nFull body.\n".into()),
        });
        assert_eq!(value["id"], "2026-08-11_resume_plan");
        assert_eq!(value["content"], "# Resume plan\n\nFull body.\n");
        assert!(value["path"]
            .as_str()
            .unwrap()
            .contains("agents/main/plans"));
    }

    #[test]
    fn http_new_session_uses_configured_permission_mode() {
        let mut config = AppConfig::default();
        assert_eq!(permission_mode_from_config(&config), PermissionMode::Manual);
        config.default_permission_mode = Some("yolo".into());
        assert_eq!(permission_mode_from_config(&config), PermissionMode::Yolo);
        config.default_permission_mode = Some("auto".into());
        assert_eq!(permission_mode_from_config(&config), PermissionMode::Auto);
        config.default_permission_mode = Some("not-a-mode".into());
        assert_eq!(permission_mode_from_config(&config), PermissionMode::Manual);
    }

    fn text_message(role: &str, text: &str) -> ChatMessage {
        ChatMessage {
            role: role.into(),
            content: vec![ChatContent::Text { text: text.into() }],
            tools: None,
        }
    }

    fn tool_use_message(id: &str) -> ChatMessage {
        ChatMessage {
            role: "assistant".into(),
            content: vec![ChatContent::ToolUse {
                id: id.into(),
                name: "Read".into(),
                input: serde_json::json!({"path": "file.rs"}),
            }],
            tools: None,
        }
    }

    fn tool_result_message(id: &str) -> ChatMessage {
        ChatMessage {
            role: "user".into(),
            content: vec![ChatContent::ToolResult {
                tool_use_id: id.into(),
                content: "result".into(),
                is_error: false,
            }],
            tools: None,
        }
    }

    #[test]
    fn disable_sandbox_flag_overrides_only_the_runtime_config() {
        let cli = Cli::try_parse_from(["kkagent", "--disable-sandbox"]).unwrap();
        let mut config = AppConfig::default();
        config.sandbox.mode = "workspace".into();

        apply_runtime_overrides(&cli, &mut config);

        assert!(cli.disable_sandbox);
        assert_eq!(config.sandbox.mode, "disabled");
    }

    #[test]
    fn transcript_pages_keep_tool_calls_inside_complete_turns() {
        let messages = vec![
            text_message("user", "first"),
            tool_use_message("tool-a"),
            tool_result_message("tool-a"),
            text_message("assistant", "first done"),
            text_message("user", "second"),
            tool_use_message("tool-b"),
            tool_result_message("tool-b"),
        ];

        let (recent, oldest, older) = slice_recent_messages(&messages, Some(2));
        assert_eq!(oldest, 4);
        assert!(older);
        assert_eq!(recent.len(), 3);
        assert!(is_visible_user_turn_start(&recent[0]));
        assert!(matches!(
            recent[2].content.first(),
            Some(ChatContent::ToolResult { tool_use_id, .. }) if tool_use_id == "tool-b"
        ));

        let (older_page, oldest, older) = slice_message_page(&messages, 4, 2);
        assert_eq!(oldest, 0);
        assert!(!older);
        assert_eq!(older_page.len(), 4);
        assert!(matches!(
            older_page[2].content.first(),
            Some(ChatContent::ToolResult { tool_use_id, .. }) if tool_use_id == "tool-a"
        ));
    }

    #[tokio::test]
    async fn session_turn_lock_reports_active_turns() {
        let locks = SessionTurnLocks::default();
        assert!(!locks.is_busy("session").await);
        assert_eq!(locks.active_count().await, 0);
        let permit = locks.try_acquire("session").await.unwrap();
        assert!(locks.is_busy("session").await);
        assert_eq!(locks.active_count().await, 1);
        assert_eq!(
            locks.active_session_ids().await,
            vec!["session".to_string()]
        );
        drop(permit);
        assert!(!locks.is_busy("session").await);
        assert_eq!(locks.active_count().await, 0);
    }

    #[test]
    fn rpc_event_fanout_keeps_live_subscribers_and_drops_closed() {
        let mut subscribers = HashMap::new();
        let (live_tx, mut live_rx) = mpsc::channel(4);
        let (dead_tx, dead_rx) = mpsc::channel(4);
        drop(dead_rx);
        subscribers.insert(1, live_tx);
        subscribers.insert(2, dead_tx);

        retain_rpc_event_subscribers(
            &mut subscribers,
            Frame::Event {
                event: "agent".into(),
                scope: None,
                data: serde_json::json!({"type": "heartbeat"}),
            },
        );

        let got = live_rx
            .try_recv()
            .expect("live subscriber should get event");
        assert!(matches!(got, Frame::Event { .. }));
        assert_eq!(subscribers.len(), 1, "closed subscriber should be pruned");
        assert!(subscribers.contains_key(&1));
    }

    /// Lifecycle frames drive downstream phase machines (issues/
    /// mcp_serve_task_issues.md #5): they are delivered with backpressure on
    /// a full queue, while deltas are still shed.
    #[tokio::test]
    async fn rpc_event_fanout_sheds_deltas_but_awaits_lifecycle_frames() {
        let mut subscribers = HashMap::new();
        let (tx, mut rx) = mpsc::channel(1);
        subscribers.insert(1, tx);
        let event = |kind: &str| Frame::Event {
            event: "agent".into(),
            scope: None,
            data: serde_json::json!({"type": kind}),
        };

        // Fill the single slot, then overflow it: the second delta is shed.
        retain_rpc_event_subscribers(&mut subscribers, event("message_delta"));
        retain_rpc_event_subscribers(&mut subscribers, event("message_delta"));
        assert_eq!(subscribers.len(), 1, "full queue keeps the subscriber");
        // A lifecycle frame is not shed even though the queue is still full.
        retain_rpc_event_subscribers(&mut subscribers, event("turn_committed"));

        let first = rx.recv().await.expect("first (queued) frame");
        let Frame::Event {
            data: first_data, ..
        } = first
        else {
            panic!("expected an event frame");
        };
        assert_eq!(first_data["type"], "message_delta");
        // The awaited lifecycle frame arrives after the queued one.
        let committed = rx.recv().await.expect("lifecycle frame delivered");
        let Frame::Event {
            data: committed_data,
            ..
        } = committed
        else {
            panic!("expected an event frame");
        };
        assert_eq!(committed_data["type"], "turn_committed");
        // The shed delta never appears.
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(rx.try_recv().is_err(), "shed delta must stay dropped");
    }

    /// `mcp.status` is a state snapshot the client now relies on exclusively
    /// (it no longer polls `mcp.status`), so a full queue must not shed it —
    /// dropping one would leave the footer stuck on "connecting" until the
    /// next turn's own status push.
    #[tokio::test]
    async fn mcp_status_frames_are_not_shed_on_a_full_queue() {
        let mut subscribers = HashMap::new();
        let (tx, mut rx) = mpsc::channel(1);
        subscribers.insert(1, tx);
        let delta = Frame::Event {
            event: "agent".into(),
            scope: None,
            data: serde_json::json!({"type": "message_delta"}),
        };
        // Fill the single slot; a second delta is shed.
        retain_rpc_event_subscribers(&mut subscribers, delta.clone());
        retain_rpc_event_subscribers(&mut subscribers, delta);

        // The readiness snapshot is a state frame: it must still arrive.
        retain_rpc_event_subscribers(
            &mut subscribers,
            Frame::Event {
                event: "mcp.status".into(),
                scope: None,
                data: serde_json::json!({"configured": true, "initialized": true}),
            },
        );

        let first = rx.recv().await.expect("queued delta");
        assert!(matches!(first, Frame::Event { .. }));
        let ready = rx
            .recv()
            .await
            .expect("mcp.status delivered despite full queue");
        let Frame::Event { event, data, .. } = ready else {
            panic!("expected an event frame");
        };
        assert_eq!(event, "mcp.status");
        assert_eq!(data["initialized"], serde_json::json!(true));
    }

    #[test]
    fn btw_rate_limit_backoff_matches_main_agent_policy() {
        let base = Duration::from_secs(5);
        assert_eq!(btw_retry_delay(1, None, true, base), Duration::from_secs(5));
        assert_eq!(
            btw_retry_delay(2, None, true, base),
            Duration::from_secs(10)
        );
        assert_eq!(
            btw_retry_delay(3, None, true, base),
            Duration::from_secs(20)
        );
        assert_eq!(
            btw_retry_delay(1, Some(Duration::from_secs(17)), true, base),
            Duration::from_secs(17)
        );
    }

    #[tokio::test]
    async fn btw_retry_wait_publishes_countdown_event() {
        let (tx, mut rx) = mpsc::channel(2);
        let cancel = AtomicBool::new(false);
        let publish = |frame: Frame| {
            let _ = tx.try_send(frame);
        };

        assert!(
            wait_for_btw_retry(
                &publish,
                "session",
                "btw-agent",
                1,
                "HTTP 429 Too Many Requests",
                Duration::ZERO,
                &cancel,
            )
            .await
        );

        let Frame::Event { data, .. } = rx.recv().await.unwrap() else {
            panic!("expected retry event");
        };
        let event: AgentEvent = serde_json::from_value(data).unwrap();
        assert!(matches!(
            event,
            AgentEvent::BtwRetry {
                retry_number: 1,
                remaining_seconds: 0,
                initial: true,
                ..
            }
        ));
    }

    #[test]
    fn active_btw_handle_survives_session_leaving_idle_map() {
        let workspace =
            std::env::temp_dir().join(format!("kkagent-btw-active-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&workspace).unwrap();
        let mut session = Session::new(
            "btw-active".into(),
            workspace.clone(),
            PermissionMode::Manual,
            "model".into(),
        );
        session.add_user_message("main turn is running".into());

        let active = ActiveBtwSession::from_session(&session);
        drop(session);

        assert!(active.service.try_begin());
        let agent_id = active.service.start(&active.agents);
        let messages = active
            .history
            .read()
            .unwrap_or_else(|error| error.into_inner());
        let history = active.service.context_snapshot(&messages);
        assert_eq!(
            active.service.active_agent_id().as_deref(),
            Some(agent_id.as_str())
        );
        assert_eq!(history.len(), 1);
        assert!(active.service.is_busy());

        active.service.clear(&active.agents);
        assert!(!active.service.is_busy());
        std::fs::remove_dir_all(workspace).unwrap();
    }

    #[test]
    fn disable_sandbox_flag_rejects_remote_connections() {
        let cli = Cli::try_parse_from([
            "kkagent",
            "--disable-sandbox",
            "--connect",
            "/tmp/kkagent.sock",
        ])
        .unwrap();

        let error = validate_runtime_cli(&cli).unwrap_err();
        assert!(error.to_string().contains("configure the remote server"));
    }

    fn config_with_root(root: &std::path::Path) -> AppConfig {
        AppConfig {
            trusted_workspaces: vec![root.display().to_string()],
            ..AppConfig::default()
        }
    }

    #[test]
    fn resume_working_dir_is_scoped_to_the_requested_workspace() {
        let root =
            std::env::temp_dir().join(format!("kkagent-resume-workspace-{}", uuid::Uuid::new_v4()));
        let other =
            std::env::temp_dir().join(format!("kkagent-resume-workspace-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        let canonical_root = std::fs::canonicalize(&root).unwrap();

        assert_eq!(
            resolve_resume_working_dir(root.to_str().unwrap(), Some(&root)).unwrap(),
            canonical_root
        );
        assert_eq!(
            resolve_resume_working_dir(".", Some(&root)).unwrap(),
            canonical_root
        );

        let error = resolve_resume_working_dir(root.to_str().unwrap(), Some(&other)).unwrap_err();
        assert!(error.contains("different directory"));

        std::fs::remove_dir_all(root).unwrap();
        std::fs::remove_dir_all(other).unwrap();
    }

    #[test]
    fn auto_resume_precheck_detects_directory_mismatch() {
        let home_dir =
            std::env::temp_dir().join(format!("kkagent-resume-home-{}", uuid::Uuid::new_v4()));
        let other_dir =
            std::env::temp_dir().join(format!("kkagent-resume-other-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&home_dir).unwrap();
        std::fs::create_dir_all(&other_dir).unwrap();
        let session_id = format!("sess-{}", uuid::Uuid::new_v4().simple());

        let db = TranscriptDb::open_default().unwrap();
        db.create_session(&session_id, "unknown", home_dir.to_str().unwrap())
            .unwrap();

        // Same directory (even before canonicalization) is still resumable.
        assert!(!session_resume_unavailable_in(&session_id, &home_dir));
        // A different directory is silently skipped instead of erroring.
        assert!(session_resume_unavailable_in(&session_id, &other_dir));
        // Unknown sessions fall back to the normal resume path (no pre-check).
        assert!(!session_resume_unavailable_in(
            "sess-does-not-exist",
            &other_dir
        ));

        std::fs::remove_dir_all(home_dir).unwrap();
        std::fs::remove_dir_all(other_dir).unwrap();
    }

    fn auto_resume_test_session(db: &TranscriptDb, dir: &std::path::Path, tag: &str) -> String {
        let session_id = format!("auto-{tag}-{}", uuid::Uuid::new_v4().simple());
        db.create_session(&session_id, "unknown", dir.to_str().unwrap())
            .unwrap();
        db.append_message(
            &session_id,
            "user",
            r#"[{"type":"text","text":"hello"}]"#,
            None,
        )
        .unwrap();
        session_id
    }

    /// Regression for sessions "vanishing" after a detach: the default session
    /// must be per workspace, and a discarded (archived) session must never be
    /// auto-resumed again just because a marker still names it.
    #[test]
    fn auto_resume_is_per_workspace_and_skips_discarded_sessions() {
        if run_in_isolated_test_process(
            "http_path_tests::auto_resume_is_per_workspace_and_skips_discarded_sessions",
        ) {
            return;
        }
        let dir_a = std::env::temp_dir().join(format!("kkagent-auto-a-{}", uuid::Uuid::new_v4()));
        let dir_b = std::env::temp_dir().join(format!("kkagent-auto-b-{}", uuid::Uuid::new_v4()));
        let dir_c = std::env::temp_dir().join(format!("kkagent-auto-c-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir_a).unwrap();
        std::fs::create_dir_all(&dir_b).unwrap();
        std::fs::create_dir_all(&dir_c).unwrap();
        let db = TranscriptDb::open_default().unwrap();
        let sid_a = auto_resume_test_session(&db, &dir_a, "a");
        let sid_b = auto_resume_test_session(&db, &dir_b, "b");

        // Detach in A, then detach in B (which overwrites the legacy global marker).
        kkagent_config::save_active_session_for_dir(&dir_a, &sid_a).unwrap();
        kkagent_config::save_active_session_for_dir(&dir_b, &sid_b).unwrap();

        // An unrelated workspace falling back to B's global marker must not
        // remove B's own marker when the server is unavailable.
        let mut resume = None;
        maybe_auto_resume_in(&mut resume, false, Some(&dir_c));
        assert_eq!(resume, None);
        assert_eq!(
            kkagent_config::load_active_session_for_dir(&dir_b).as_deref(),
            Some(sid_b.as_str())
        );
        assert_eq!(
            kkagent_config::load_active_session().as_deref(),
            Some(sid_b.as_str())
        );

        // Back in A, A's own default session still wins.
        let mut resume = None;
        maybe_auto_resume_in(&mut resume, true, Some(&dir_a));
        assert_eq!(resume, Some(Some(sid_a.clone())));

        // A is discarded (soft-deleted: archived in the DB). The marker still
        // names it, but it must not be revived …
        db.archive_session(&sid_a).unwrap();
        assert!(!session_auto_resumable(&sid_a));
        let mut resume = None;
        maybe_auto_resume_in(&mut resume, true, Some(&dir_a));
        assert_eq!(resume, None, "a discarded session was auto-resumed");
        // … and the dangling marker is gone, so it cannot come back later.
        assert_ne!(
            kkagent_config::load_active_session_for_dir(&dir_a).as_deref(),
            Some(sid_a.as_str())
        );

        // B's default session was never touched, and A's directory does not
        // hijack it through the legacy global marker.
        let mut resume = None;
        maybe_auto_resume_in(&mut resume, true, Some(&dir_b));
        assert_eq!(resume, Some(Some(sid_b.clone())));
        let mut resume = None;
        maybe_auto_resume_in(&mut resume, true, Some(&dir_a));
        assert_eq!(resume, None);

        // An explicit `--resume` is never overridden.
        let mut resume = Some(Some("explicit".to_string()));
        maybe_auto_resume_in(&mut resume, true, Some(&dir_b));
        assert_eq!(resume, Some(Some("explicit".to_string())));

        kkagent_config::clear_active_session_if(&sid_a);
        kkagent_config::clear_active_session_if(&sid_b);
        std::fs::remove_dir_all(dir_a).unwrap();
        std::fs::remove_dir_all(dir_b).unwrap();
        std::fs::remove_dir_all(dir_c).unwrap();
    }

    #[test]
    fn session_auto_resumable_requires_a_live_record() {
        let dir = std::env::temp_dir().join(format!("kkagent-auto-live-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = TranscriptDb::open_default().unwrap();
        let sid = auto_resume_test_session(&db, &dir, "live");

        assert!(session_auto_resumable(&sid));
        assert!(!session_auto_resumable("auto-never-existed"));
        assert!(!session_auto_resumable("../not-a-safe-id"));
        db.archive_session(&sid).unwrap();
        assert!(!session_auto_resumable(&sid));

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn transcript_policy_fails_closed_unless_degraded_mode_is_explicit() {
        let directory =
            std::env::temp_dir().join(format!("kkagent-db-policy-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&directory).unwrap();
        let error = match open_transcript_with_policy(&directory, false) {
            Ok(_) => panic!("directory path unexpectedly opened as a transcript database"),
            Err(error) => error,
        };
        assert!(error
            .to_string()
            .contains("cannot open durable transcript DB"));
        let (_, durable, degraded_error) = open_transcript_with_policy(&directory, true).unwrap();
        assert!(!durable);
        assert!(degraded_error.is_some());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn rejects_paths_outside_trusted_workspace() {
        let root = std::env::temp_dir().join(format!("kkagent-http-root-{}", uuid::Uuid::new_v4()));
        let outside =
            std::env::temp_dir().join(format!("kkagent-http-out-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.txt"), "secret").unwrap();
        let err = resolve_http_fs_path(
            &config_with_root(&root),
            &outside.join("secret.txt").display().to_string(),
            false,
        )
        .unwrap_err();
        assert_eq!(err.kind, kkagent_rpc::FsErrorKind::Forbidden);
        assert!(err.message.contains("outside trusted workspaces"));
        std::fs::remove_dir_all(root).unwrap();
        std::fs::remove_dir_all(outside).unwrap();
    }

    #[test]
    fn an_unresolvable_trusted_workspace_does_not_break_the_others() {
        let root = std::env::temp_dir().join(format!("kkagent-http-root-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("a.txt"), "a").unwrap();
        let ghost =
            std::env::temp_dir().join(format!("kkagent-http-ghost-{}", uuid::Uuid::new_v4()));
        let config = AppConfig {
            trusted_workspaces: vec![ghost.display().to_string(), root.display().to_string()],
            ..AppConfig::default()
        };

        // The entry that does not exist is left out; the one that does still serves.
        let roots = trusted_http_roots(&config).unwrap();
        assert_eq!(roots, vec![std::fs::canonicalize(&root).unwrap()]);
        let inside =
            resolve_http_fs_path(&config, &root.join("a.txt").display().to_string(), false);
        assert!(inside.is_ok(), "{inside:?}");

        // When nothing configured resolves, nothing is trusted. It must not
        // fall back to the server's own directory: that is wider than what
        // was configured.
        let only_ghost = AppConfig {
            trusted_workspaces: vec![ghost.display().to_string()],
            ..AppConfig::default()
        };
        assert!(trusted_http_roots(&only_ghost).unwrap().is_empty());
        let refused = resolve_http_fs_path(
            &only_ghost,
            &std::env::current_dir().unwrap().display().to_string(),
            false,
        )
        .unwrap_err();
        assert_eq!(refused.kind, kkagent_rpc::FsErrorKind::Forbidden);
        std::fs::remove_dir_all(root).unwrap();
    }

    /// `POST /api/v1/config/reload` on the real backend: the trusted
    /// workspaces in the file on disk take effect without a restart, for the
    /// file API and for creating sessions, and a file that no longer loads is
    /// refused while the running configuration stays as it was.
    #[tokio::test]
    async fn http_config_reload_applies_trusted_workspaces_without_a_restart() {
        use kkagent_rpc::HttpBackend as _;
        let dir = std::env::temp_dir().join(format!("kkagent-reload-{}", uuid::Uuid::new_v4()));
        let (a, b) = (dir.join("a"), dir.join("b"));
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        let (a, b) = (
            std::fs::canonicalize(&a).unwrap(),
            std::fs::canonicalize(&b).unwrap(),
        );
        let config_path = dir.join("config.toml");
        let write_roots = |roots: &[&PathBuf]| {
            let list = roots
                .iter()
                .map(|root| format!("{:?}", root.display().to_string()))
                .collect::<Vec<_>>()
                .join(", ");
            // A model is configured (with a made-up key, nothing is ever
            // called): without a default model no session can be created at all.
            std::fs::write(
                &config_path,
                format!(
                    "default_model = \"main\"\ntrusted_workspaces = [{list}]\n\n\
                     [providers.p1]\ntype = \"openai\"\napi_key = \"FAKE-KEY-FOR-TEST\"\n\
                     base_url = \"http://127.0.0.1:9/v1\"\n\n\
                     [models.main]\nprovider = \"p1\"\nmodel = \"m\"\n"
                ),
            )
            .unwrap();
        };
        write_roots(&[&a]);

        let config = load_config(Some(&config_path)).unwrap();
        let (shutdown_tx, _) = watch::channel(false);
        let state = build_server_state_with_shutdown(
            Arc::new(config),
            config_path.clone(),
            shutdown_tx,
            kkagent_rpc::HttpSecurityOptions::default(),
            Some(dir.join("transcripts.db")),
            None,
            default_process_policy(&AppConfig::default()),
        )
        .await
        .unwrap();
        let backend = AgentHttpBackend {
            state: state.clone(),
        };
        let file_in_b = b.join("x.txt").display().to_string();
        let refused = |reason: &str| reason.contains("outside trusted");

        assert!(!state.workspace_is_trusted(&b));
        let error = backend
            .create_session(Some(b.display().to_string()), None)
            .await
            .unwrap_err();
        assert!(refused(&error), "{error}");
        assert_eq!(
            backend
                .fs_resolve(&file_in_b, false)
                .await
                .unwrap_err()
                .kind,
            kkagent_rpc::FsErrorKind::Forbidden
        );

        // Editing the file changes nothing until it is reloaded.
        write_roots(&[&a, &b]);
        assert!(!state.workspace_is_trusted(&b));

        let reply = backend.reload_config().await.unwrap();
        assert_eq!(reply["ok"], serde_json::json!(true));
        assert!(state.workspace_is_trusted(&b));
        let created = backend
            .create_session(Some(b.display().to_string()), None)
            .await
            .unwrap();
        assert!(created["session_id"]
            .as_str()
            .is_some_and(|id| !id.is_empty()));
        assert_eq!(
            backend
                .fs_resolve(&file_in_b, false)
                .await
                .unwrap_err()
                .kind,
            kkagent_rpc::FsErrorKind::NotFound,
            "inside the workspace now: the file is merely missing"
        );

        // A file that does not parse is refused and leaves the running
        // configuration alone.
        std::fs::write(&config_path, "trusted_workspaces = [\n").unwrap();
        let error = backend.reload_config().await.unwrap_err();
        assert!(
            error.contains("Failed to parse config") && error.contains("line 1"),
            "the reason names the line: {error}"
        );
        assert!(state.workspace_is_trusted(&b));

        state.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Everything `[sandbox.session_override]` promises, on a real server
    /// state: validated against the ceiling at creation (nothing is created
    /// on refusal), stored with the session, applied to its commands every
    /// turn, never wider after a reload lowers the ceiling, gone with the
    /// session.
    #[tokio::test]
    async fn a_session_sandbox_is_checked_stored_applied_and_follows_a_reload() {
        use kkagent_rpc::HttpBackend as _;
        let dir = std::env::temp_dir().join(format!("kkagent-sess-sbx-{}", uuid::Uuid::new_v4()));
        let names = ["ws", "sdk", "cache", "other"];
        for name in names {
            std::fs::create_dir_all(dir.join(name)).unwrap();
        }
        let [ws, sdk, cache, other] =
            names.map(|name| std::fs::canonicalize(dir.join(name)).unwrap());
        let config_path = dir.join("config.toml");
        let write_config = |write_roots: &[&PathBuf], ceiling: bool| {
            let roots = write_roots
                .iter()
                .map(|root| format!("{:?}", root.display().to_string()))
                .collect::<Vec<_>>()
                .join(", ");
            let ceiling = if ceiling {
                format!(
                    "[sandbox.session_override]\nallow_network = false\nread_roots = [{:?}]\nwrite_roots = [{roots}]\n\n",
                    sdk.display().to_string()
                )
            } else {
                String::new()
            };
            std::fs::write(
                &config_path,
                format!(
                    "default_model = \"main\"\ntrusted_workspaces = [{:?}]\n\n\
                     [sandbox]\nmode = \"auto\"\n\n{ceiling}\
                     [providers.p1]\ntype = \"openai\"\napi_key = \"FAKE-KEY-FOR-TEST\"\n\
                     base_url = \"http://127.0.0.1:9/v1\"\n\n\
                     [models.main]\nprovider = \"p1\"\nmodel = \"m\"\n",
                    ws.display().to_string()
                ),
            )
            .unwrap();
        };
        write_config(&[&cache], true);
        let config = load_config(Some(&config_path)).unwrap();
        let (shutdown_tx, _) = watch::channel(false);
        let state = build_server_state_with_shutdown(
            Arc::new(config),
            config_path.clone(),
            shutdown_tx,
            kkagent_rpc::HttpSecurityOptions::default(),
            Some(dir.join("transcripts.db")),
            None,
            default_process_policy(&AppConfig::default()),
        )
        .await
        .unwrap();
        if !kkagent_tools::sandbox::workspace_sandbox_available() {
            // No workspace sandbox on this machine (e.g. Linux without
            // bubblewrap): per-session limits cannot be enforced here.
            eprintln!("skipped: no workspace sandbox on this machine");
            state.shutdown().await;
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }
        let backend = AgentHttpBackend {
            state: state.clone(),
        };
        let request = |network: Option<bool>, read: &[&PathBuf], write: &[&PathBuf]| {
            let list = |paths: &[&PathBuf]| {
                Some(
                    paths
                        .iter()
                        .map(|path| path.display().to_string())
                        .collect::<Vec<_>>(),
                )
                .filter(|paths| !paths.is_empty())
            };
            kkagent_config::SessionSandboxRequest {
                network,
                extra_read_paths: list(read),
                extra_write_paths: list(write),
            }
        };
        let ws_arg = || Some(ws.display().to_string());

        // The health report tells a client what it may ask for.
        let health = backend.health().await;
        assert_eq!(health["sandbox"]["session_override"]["enabled"], true);
        assert_eq!(
            health["sandbox"]["session_override"]["allow_network"],
            false
        );

        // Refused: outside the ceiling / network not allowed. Nothing is made.
        let before = state.sessions.lock().await.len();
        let error = backend
            .create_session_with_sandbox(ws_arg(), None, Some(request(None, &[], &[&other])))
            .await
            .unwrap_err();
        assert!(error.contains("outside what this server allows"), "{error}");
        let error = backend
            .create_session_with_sandbox(ws_arg(), None, Some(request(Some(true), &[], &[])))
            .await
            .unwrap_err();
        assert!(error.contains("network is not allowed"), "{error}");
        assert_eq!(state.sessions.lock().await.len(), before);

        // Accepted: the session keeps its (normalized) override.
        let created = backend
            .create_session_with_sandbox(
                ws_arg(),
                None,
                Some(request(Some(false), &[&sdk], &[&cache])),
            )
            .await
            .unwrap();
        let id = created["session_id"].as_str().unwrap().to_string();
        assert_eq!(created["sandbox"]["network"], false);
        assert_eq!(
            created["sandbox"]["extra_write_paths"],
            serde_json::json!([cache.display().to_string()])
        );
        let shown = backend.get_session(&id).await.unwrap();
        assert_eq!(shown["sandbox"], created["sandbox"]);

        // Its commands run under the session policy; others under the server's.
        let policy = state.session_sandbox_policy(&id).await;
        assert!(!policy.network);
        assert_eq!(policy.extra_read_paths, vec![sdk.clone()]);
        assert_eq!(policy.extra_write_paths, vec![cache.clone()]);
        let plain = backend.create_session(ws_arg(), None).await.unwrap();
        assert!(plain.get("sandbox").is_none());
        let plain_id = plain["session_id"].as_str().unwrap();
        let plain_policy = state.session_sandbox_policy(plain_id).await;
        assert!(
            plain_policy.extra_read_paths.is_empty() && plain_policy.extra_write_paths.is_empty()
        );

        // The ceiling is lowered by a reload: the session never keeps more.
        write_config(&[&other], true);
        backend.reload_config().await.unwrap();
        let policy = state.session_sandbox_policy(&id).await;
        assert!(
            policy.extra_write_paths.is_empty(),
            "{:?}",
            policy.extra_write_paths
        );
        assert_eq!(
            policy.extra_read_paths,
            vec![sdk.clone()],
            "still within the read root"
        );
        // And without a ceiling at all the override can only narrow.
        write_config(&[], false);
        backend.reload_config().await.unwrap();
        let policy = state.session_sandbox_policy(&id).await;
        assert!(
            !policy.network
                && policy.extra_write_paths.is_empty()
                && policy.extra_read_paths.is_empty()
        );
        let error = backend
            .create_session_with_sandbox(ws_arg(), None, Some(request(Some(false), &[], &[])))
            .await
            .unwrap_err();
        assert!(error.contains("not enabled"), "{error}");
        assert_eq!(
            backend.health().await["sandbox"]["session_override"]["enabled"],
            false
        );

        // Gone with the session.
        backend.delete_session(&id).await.unwrap();
        assert!(state
            .transcript
            .lock()
            .await
            .get_session_sandbox(&id)
            .unwrap()
            .is_none());

        state.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_paths_are_not_found_inside_and_forbidden_outside() {
        use kkagent_rpc::FsErrorKind;
        let root = std::env::temp_dir().join(format!("kkagent-http-root-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let config = config_with_root(&root);

        let inside = resolve_http_fs_path(
            &config,
            &root.join("absent.txt").display().to_string(),
            false,
        )
        .unwrap_err();
        assert_eq!(inside.kind, FsErrorKind::NotFound, "{inside}");

        // Neither a missing nor an existing path outside tells the caller
        // anything about the file system beyond the workspace.
        let missing_outside =
            resolve_http_fs_path(&config, "/definitely/not/a/real/place.txt", false).unwrap_err();
        assert_eq!(missing_outside.kind, FsErrorKind::Forbidden);
        let climbing = resolve_http_fs_path(
            &config,
            &root.join("..").join("nowhere-at-all").display().to_string(),
            false,
        )
        .unwrap_err();
        assert_eq!(climbing.kind, FsErrorKind::Forbidden);

        // A new file may not climb out through `..` in the part that does
        // not exist yet.
        let escape = resolve_http_fs_path(
            &config,
            &root
                .join("new")
                .join("..")
                .join("..")
                .join("x")
                .display()
                .to_string(),
            true,
        )
        .unwrap_err();
        assert_eq!(escape.kind, FsErrorKind::Forbidden);

        let empty = resolve_http_fs_path(&config, "  ", false).unwrap_err();
        assert_eq!(empty.kind, FsErrorKind::BadRequest);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn allows_new_files_below_trusted_workspace() {
        let root = std::env::temp_dir().join(format!("kkagent-http-root-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let expected = root.join("new").join("file.txt");
        let actual = resolve_http_fs_path(
            &config_with_root(&root),
            &expected.display().to_string(),
            true,
        )
        .unwrap();
        assert_eq!(
            actual,
            std::fs::canonicalize(&root)
                .unwrap()
                .join("new")
                .join("file.txt")
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn serializes_turns_per_session_but_not_across_sessions() {
        let locks = SessionTurnLocks::default();
        let first = locks.try_acquire("session-a").await.unwrap();
        assert!(locks.try_acquire("session-a").await.is_err());
        let other = locks.try_acquire("session-b").await.unwrap();
        drop(first);
        assert!(locks.try_acquire("session-a").await.is_ok());
        drop(other);
    }

    #[tokio::test]
    async fn grace_acquire_waits_for_permit_release() {
        let locks = SessionTurnLocks::default();
        let permit = locks.try_acquire("session-a").await.unwrap();
        assert!(
            locks
                .try_acquire_with_grace("session-a", Duration::from_millis(10))
                .await
                .is_err(),
            "grace acquire must still fail while another turn holds the permit"
        );
        drop(permit);
        assert!(locks.try_acquire("session-a").await.is_ok());
    }

    #[tokio::test]
    async fn grace_acquire_acquires_shortly_after_idle_event() {
        let locks = SessionTurnLocks::default();
        let permit = locks.try_acquire("session-a").await.unwrap();
        // Simulate a turn that publishes idle, then releases its permit shortly
        // after (teardown/persistence window).
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            drop(permit);
        });
        let acquired = locks
            .try_acquire_with_grace("session-a", Duration::from_secs(2))
            .await;
        assert!(
            acquired.is_ok(),
            "grace acquire should succeed once the permit is released within the grace window"
        );
    }

    #[test]
    fn compacted_in_memory_history_atomically_replaces_transcript() {
        let workspace =
            std::env::temp_dir().join(format!("kkagent-persist-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&workspace).unwrap();
        let db = TranscriptDb::open_in_memory().unwrap();
        db.create_session("persist-test", "model", workspace.to_str().unwrap())
            .unwrap();
        let mut session = Session::new(
            "persist-test".into(),
            workspace.clone(),
            PermissionMode::Auto,
            "model".into(),
        );
        for index in 0..6 {
            session.add_user_message(format!("message {index}"));
        }
        persist_session_messages(&db, &mut session).unwrap();
        assert_eq!(db.load_messages("persist-test").unwrap().len(), 6);

        kkagent_core::compact_messages(&mut session.messages, 2, "durable digest");
        session.transcript_rewrite_required = true;
        persist_session_messages(&db, &mut session).unwrap();

        let records = db.load_messages("persist-test").unwrap();
        assert_eq!(records.len(), 3);
        assert!(records[0].content_json.contains("durable digest"));
        assert!(records[1].content_json.contains("message 4"));
        assert!(!session.transcript_rewrite_required);
        assert_eq!(session.persisted_message_count, 3);
        std::fs::remove_dir_all(workspace).unwrap();
    }

    #[test]
    fn idle_hold_follows_the_configured_guards() {
        let server = kkagent_config::ServerConfig::default();
        let nothing = IdleSnapshot::default();
        assert!(!idle_held(&server, &nothing));
        for (name, snapshot) in [
            (
                "turn",
                IdleSnapshot {
                    active_turns: true,
                    ..nothing
                },
            ),
            (
                "approval",
                IdleSnapshot {
                    pending_approvals: true,
                    ..nothing
                },
            ),
            (
                "background",
                IdleSnapshot {
                    background_tasks: true,
                    ..nothing
                },
            ),
            (
                "client",
                IdleSnapshot {
                    clients: true,
                    ..nothing
                },
            ),
            (
                "stream",
                IdleSnapshot {
                    http_streams: true,
                    ..nothing
                },
            ),
        ] {
            assert!(idle_held(&server, &snapshot), "{name} holds by default");
        }

        let relaxed = kkagent_config::ServerConfig {
            idle_hold_for_turns: false,
            idle_hold_for_approvals: false,
            idle_hold_for_background_tasks: false,
            ..server
        };
        assert!(!idle_held(
            &relaxed,
            &IdleSnapshot {
                active_turns: true,
                pending_approvals: true,
                background_tasks: true,
                ..nothing
            }
        ));
        // A connected client or open stream holds regardless.
        assert!(idle_held(
            &relaxed,
            &IdleSnapshot {
                clients: true,
                ..nothing
            }
        ));
        assert!(idle_held(
            &relaxed,
            &IdleSnapshot {
                http_streams: true,
                ..nothing
            }
        ));
    }

    #[test]
    fn transcripts_path_prefers_env_then_config_then_default() {
        let mut config = AppConfig::default();
        let default = kkagent_config::default_config_dir().join("transcripts.db");
        assert_eq!(transcripts_path_from(&config, None), default);

        config.storage.transcripts_path = Some(PathBuf::from("/data/kk/transcripts.db"));
        assert_eq!(
            transcripts_path_from(&config, None),
            PathBuf::from("/data/kk/transcripts.db")
        );
        assert_eq!(
            transcripts_path_from(&config, Some("/elsewhere/t.db".into())),
            PathBuf::from("/elsewhere/t.db"),
            "the environment wins over the config file"
        );

        config.storage.transcripts_path = Some(PathBuf::from("db/t.db"));
        assert_eq!(
            transcripts_path_from(&config, None),
            kkagent_config::default_config_dir().join("db/t.db"),
            "relative paths hang off the config directory"
        );
    }

    #[tokio::test]
    async fn http_activity_is_remembered_for_the_idle_watchdog() {
        let state = test_server_state().await;
        assert!(state.since_last_http_activity().is_none());
        state.note_http_activity();
        let since = state.since_last_http_activity().expect("activity recorded");
        assert!(since < Duration::from_secs(5));
        let snapshot = state.idle_snapshot().await;
        assert!(!snapshot.active_turns && !snapshot.http_streams);
        state.shutdown().await;
    }

    #[tokio::test]
    async fn open_event_streams_hold_the_server_up() {
        use kkagent_rpc::HttpBackend as _;
        let state = test_server_state().await;
        let backend = AgentHttpBackend {
            state: state.clone(),
        };
        assert!(!state.idle_snapshot().await.http_streams);
        backend.ws_connection_changed(true);
        assert!(state.idle_snapshot().await.http_streams);
        backend.ws_connection_changed(false);
        assert!(!state.idle_snapshot().await.http_streams);
        // A stray close never wraps the counter around.
        backend.ws_connection_changed(false);
        assert!(!state.idle_snapshot().await.http_streams);
        assert!(state.since_last_http_activity().is_some());
        state.shutdown().await;
    }

    #[tokio::test]
    async fn http_approvals_reach_only_the_session_waiting_for_them() {
        use kkagent_rpc::HttpBackend as _;
        let state = test_server_state().await;
        let backend = AgentHttpBackend {
            state: state.clone(),
        };
        let answer = |id: &'static str| {
            let backend = &backend;
            async move { backend.approve(id, "approve", None, None, None).await }
        };

        // An id nobody waits on is an error (404 over HTTP), not a success.
        let ghost = answer("ghost").await.unwrap_err();
        assert!(ghost.contains("no longer pending"), "{ghost}");

        let (tx_a, mut rx_a) = mpsc::channel(4);
        let (tx_b, mut rx_b) = mpsc::channel(4);
        {
            let mut txs = state.approval_txs.lock().await;
            txs.insert("sess-a".into(), tx_a);
            txs.insert("sess-b".into(), tx_b);
        }
        state
            .remember_pending_tool_approval(kkagent_protocol::ApprovalRequest {
                approval_id: "apr-1".into(),
                session_id: "sess-a".into(),
                tool_call_id: "call-1".into(),
                tool_name: "Bash".into(),
                action: "run".into(),
                tool_input_display: None,
                created_at: chrono::Utc::now(),
            })
            .await;
        let reply = answer("apr-1").await.unwrap();
        assert_eq!(reply["session_id"], "sess-a");
        assert_eq!(rx_a.try_recv().unwrap().approval_id, "apr-1");
        assert!(rx_b.try_recv().is_err(), "other sessions are not bothered");

        // Answered once, gone: a second answer is refused.
        let again = answer("apr-1").await.unwrap_err();
        assert!(again.contains("no longer pending"), "{again}");
        state.shutdown().await;
    }

    #[test]
    fn should_idle_shutdown_decision_matrix() {
        let timeout = Duration::from_secs(30);
        let idle = Duration::from_secs(31);
        let fresh = Duration::from_secs(5);
        // Idle timeout disabled -> never shut down.
        assert!(!should_idle_shutdown(Duration::ZERO, idle, false, false));
        // Quiet and past the deadline -> shut down.
        assert!(should_idle_shutdown(timeout, idle, false, false));
        // Not yet idle -> stay up.
        assert!(!should_idle_shutdown(timeout, fresh, false, false));
        // Exactly at the boundary counts as still active (strictly-greater check).
        assert!(!should_idle_shutdown(timeout, timeout, false, false));
        // Active turns or connected clients keep the server alive.
        assert!(!should_idle_shutdown(timeout, idle, true, false));
        assert!(!should_idle_shutdown(timeout, idle, false, true));
    }
}

#[cfg(test)]
mod runtime_http_tests {
    use super::*;
    use kkagent_rpc::HttpBackend;

    fn manager() -> HttpServerManager {
        HttpServerManager::new(
            kkagent_rpc::HttpSecurityOptions::default(),
            kkagent_rpc::DurableHttpStore::open_in_memory().unwrap(),
        )
    }

    fn manager_with_token(scoped_tokens: &[(&str, &[&str])]) -> HttpServerManager {
        let mut security = kkagent_rpc::HttpSecurityOptions::default();
        for (token, scopes) in scoped_tokens {
            security.scoped_tokens.insert(
                (*token).to_string(),
                scopes.iter().map(|s| s.to_string()).collect(),
            );
        }
        HttpServerManager::new(
            security,
            kkagent_rpc::DurableHttpStore::open_in_memory().unwrap(),
        )
    }

    fn memory_backend() -> Arc<dyn kkagent_rpc::HttpBackend> {
        Arc::new(kkagent_rpc::MemoryBackend::default())
    }

    #[tokio::test]
    async fn status_reports_not_running_initially() {
        let manager = manager();
        let status = manager.status().await;
        assert_eq!(status["running"], serde_json::json!(false));
        assert_eq!(status["address"], serde_json::Value::Null);
        assert_eq!(status["token_set"], serde_json::json!(false));
    }

    #[tokio::test]
    async fn stop_without_running_server_errors() {
        let manager = manager();
        let error = manager.stop().await.expect_err("stop should fail");
        assert_eq!(error, "HTTP server is not running");
    }

    #[tokio::test]
    async fn start_returns_bound_address_and_token() {
        let manager = manager();
        let info = manager
            .start(
                memory_backend(),
                "127.0.0.1:0",
                Some("an-explicit-token".into()),
            )
            .await
            .unwrap()
            .expect("first start should succeed");
        assert!(info.address.contains(':'), "actual bound address returned");
        assert_eq!(info.token.as_deref(), Some("an-explicit-token"));
        let status = manager.status().await;
        assert_eq!(status["running"], serde_json::json!(true));
        assert_eq!(status["address"], serde_json::json!(info.address));
        assert_eq!(status["token_set"], serde_json::json!(true));

        let address = manager.stop().await.unwrap();
        assert_eq!(address, info.address);
        let status = manager.status().await;
        assert_eq!(status["running"], serde_json::json!(false));
    }

    #[tokio::test]
    async fn second_start_is_rejected_while_running() {
        let manager = manager();
        manager
            .start(memory_backend(), "127.0.0.1:0", None)
            .await
            .unwrap()
            .expect("first start succeeds");
        let second = manager
            .start(memory_backend(), "127.0.0.1:0", Some("t2".into()))
            .await
            .unwrap();
        assert!(second.is_none(), "second start returns None while running");
    }

    #[tokio::test]
    async fn non_loopback_without_token_is_rejected() {
        let manager = manager();
        let error = manager
            .start(memory_backend(), "0.0.0.0:0", None)
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("token"),
            "bind must reject non-loopback without token: {error}"
        );
        // Still not running after failed start.
        assert_eq!(manager.status().await["running"], serde_json::json!(false));
    }

    #[tokio::test]
    async fn non_loopback_with_token_is_allowed() {
        let manager = manager();
        let info = manager
            .start(memory_backend(), "0.0.0.0:0", Some("secret-token".into()))
            .await
            .unwrap()
            .expect("non-loopback with token should start");
        assert_eq!(info.token.as_deref(), Some("secret-token"));
        manager.stop().await.unwrap();
    }

    #[tokio::test]
    async fn released_port_is_rebindable_after_stop() {
        let manager = manager();
        let first = manager
            .start(memory_backend(), "127.0.0.1:0", None)
            .await
            .unwrap()
            .unwrap();
        manager.stop().await.unwrap();
        // The port freed by stop must be immediately reusable.
        let second = manager
            .start(memory_backend(), &first.address, Some("tok".into()))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(second.address, first.address);
        manager.stop().await.unwrap();
    }

    #[tokio::test]
    async fn stopped_server_rejects_connections() {
        let manager = manager();
        let info = manager
            .start(memory_backend(), "127.0.0.1:0", Some("tok".into()))
            .await
            .unwrap()
            .unwrap();
        let token = info.token.clone().unwrap();
        let client = reqwest::Client::new();
        let url = format!("http://{}/api/v1/health", info.address);
        // While running the endpoint answers (any status; auth may 401).
        let _ = client.get(&url).send().await.unwrap();
        // The token is accepted.
        let response = client
            .get(&url)
            .query(&[("token", token)])
            .send()
            .await
            .unwrap();
        assert!(response.status().is_success());
        manager.stop().await.unwrap();
        // After stop the port is closed.
        tokio::time::sleep(Duration::from_millis(100)).await;
        let result = client.get(&url).send().await;
        assert!(
            result.is_err(),
            "connection to {} must fail after stop",
            info.address
        );
    }

    #[tokio::test]
    async fn runtime_http_start_requires_token_for_non_loopback() {
        let state = test_server_state().await;
        let error = handle_rpc_call(
            state.clone(),
            "runtime.http.start",
            Some(serde_json::json!({ "addr": "0.0.0.0:0" })),
            rpc_event_sink(),
        )
        .await
        .expect_err("non-loopback without token must fail");
        assert_eq!(error.0, -32000);
        assert!(error.1.contains("token"));
    }

    #[tokio::test]
    async fn runtime_http_lifecycle_through_rpc() {
        let state = test_server_state().await;

        // status: not running
        let status = handle_rpc_call(state.clone(), "runtime.http.status", None, rpc_event_sink())
            .await
            .unwrap();
        assert_eq!(status["running"], serde_json::json!(false));

        // start on an ephemeral loopback port
        let started = handle_rpc_call(
            state.clone(),
            "runtime.http.start",
            Some(serde_json::json!({ "addr": "127.0.0.1:0" })),
            rpc_event_sink(),
        )
        .await
        .unwrap();
        let address = started["address"].as_str().unwrap().to_string();
        let token = started["token"].as_str().unwrap().to_string();
        assert!(address.contains(':'));
        assert!(token.len() >= 32, "generated token is returned");

        // duplicate start is rejected
        let error = handle_rpc_call(
            state.clone(),
            "runtime.http.start",
            Some(serde_json::json!({ "addr": "127.0.0.1:0" })),
            rpc_event_sink(),
        )
        .await
        .expect_err("duplicate start must fail");
        assert_eq!(error.0, -32000);
        assert!(error.1.contains("already running"));

        // status reports the running server
        let status = handle_rpc_call(state.clone(), "runtime.http.status", None, rpc_event_sink())
            .await
            .unwrap();
        assert_eq!(status["running"], serde_json::json!(true));
        assert_eq!(status["address"], serde_json::json!(address));
        assert_eq!(status["token_set"], serde_json::json!(true));

        // the UI endpoint is reachable with the token
        let client = reqwest::Client::new();
        let response = client
            .get(format!("http://{address}/ui"))
            .query(&[("token", token)])
            .send()
            .await
            .unwrap();
        assert!(response.status().is_success());
        let body = response.text().await.unwrap();
        assert!(
            body.trim_start().starts_with("<!DOCTYPE html>"),
            "web UI index should be served, got: {}",
            &body[..body.len().min(80)]
        );

        // stop
        let stopped = handle_rpc_call(state.clone(), "runtime.http.stop", None, rpc_event_sink())
            .await
            .unwrap();
        assert_eq!(stopped["stopped"], serde_json::json!(true));

        // stop again errors
        let error = handle_rpc_call(state.clone(), "runtime.http.stop", None, rpc_event_sink())
            .await
            .expect_err("second stop must fail");
        assert_eq!(error.0, -32000);

        // status back to not running
        let status = handle_rpc_call(state.clone(), "runtime.http.status", None, rpc_event_sink())
            .await
            .unwrap();
        assert_eq!(status["running"], serde_json::json!(false));

        state.shutdown().await;
    }

    #[tokio::test]
    async fn runtime_http_start_missing_addr_is_invalid_params() {
        let state = test_server_state().await;
        let error = handle_rpc_call(
            state.clone(),
            "runtime.http.start",
            Some(serde_json::json!({})),
            rpc_event_sink(),
        )
        .await
        .expect_err("missing addr must fail");
        assert_eq!(error.0, -32602);
    }

    #[tokio::test]
    async fn kk_server_http_attaches_to_already_running_server() {
        // A real server listening on a temp UDS socket (short path: macOS
        // rejects socket paths longer than SUN_LEN).
        let socket_dir = std::env::temp_dir().join(format!(
            "kk-att-{}",
            &uuid::Uuid::new_v4().simple().to_string()[..8]
        ));
        std::fs::create_dir_all(&socket_dir).unwrap();
        let socket_path = socket_dir.join("s.sock");
        let listener = kkagent_rpc::transport::uds::bind_uds(&socket_path).unwrap();

        let state = test_server_state().await;
        let accept_state = state.clone();
        let server_task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let state = accept_state.clone();
                tokio::spawn(async move {
                    run_server_handler_with_state(stream, state).await;
                });
            }
        });

        // ...then `kk server --http` must attach via RPC instead of failing.
        let stream = kkagent_rpc::transport::uds::try_connect_uds(&socket_path)
            .await
            .unwrap();
        attach_http_to_running_server(stream, "127.0.0.1:0", None)
            .await
            .unwrap();

        // The HTTP server really runs on the already-running server now.
        let status = handle_rpc_call(state.clone(), "runtime.http.status", None, rpc_event_sink())
            .await
            .unwrap();
        assert_eq!(status["running"], serde_json::json!(true));
        handle_rpc_call(state.clone(), "runtime.http.stop", None, rpc_event_sink())
            .await
            .unwrap();

        server_task.abort();
        state.shutdown().await;
        let _ = std::fs::remove_dir_all(&socket_dir);
    }

    /// Minimal ServerState for RPC-level tests: default config, no plugins/MCP.
    /// Uses a unique temp transcript DB per call so parallel tests never share
    /// a SQLite schema (SQLITE_SCHEMA race) nor touch the user's real
    /// `~/.kkagent/transcripts.db`.
    pub(crate) async fn test_server_state() -> Arc<ServerState> {
        test_server_state_with(AppConfig::default(), None).await
    }

    /// [`test_server_state`] with a given config and, optionally, the plugins
    /// found in `plugins_dir` instead of whatever the machine has installed.
    async fn test_server_state_with(
        config: AppConfig,
        plugins_dir: Option<PathBuf>,
    ) -> Arc<ServerState> {
        let policy = default_process_policy(&config);
        test_server_state_with_policy(config, plugins_dir, policy).await
    }

    /// [`test_server_state_with`] under an explicit process role / extension
    /// ceiling (what `kkagent acp --role ...` builds).
    pub(crate) async fn test_server_state_with_policy(
        config: AppConfig,
        plugins_dir: Option<PathBuf>,
        policy: kkagent_core::role::ProcessPolicy,
    ) -> Arc<ServerState> {
        let (shutdown_tx, _) = watch::channel(false);
        let temp_db_dir =
            std::env::temp_dir().join(format!("kkagent-test-home-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&temp_db_dir).unwrap();
        build_server_state_with_shutdown(
            Arc::new(config),
            PathBuf::from("/tmp/kkagent-test-config.toml"),
            shutdown_tx,
            kkagent_rpc::HttpSecurityOptions::default(),
            Some(temp_db_dir.join("transcripts.db")),
            plugins_dir,
            policy,
        )
        .await
        .unwrap()
    }

    /// A plugins dir whose plugin `acp-plug` declares the ACP agent
    /// `acp-plug.stub` next to an internal subagent (never a `/model` entry).
    fn acp_plugins_dir() -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("kkagent-test-plugins-{}", uuid::Uuid::new_v4()));
        let root = dir.join("acp-plug");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("kk.plugin.json"),
            serde_json::json!({
                "name": "acp-plug",
                "slashCommands": [{
                    "name": "search",
                    "description": "Search with arguments",
                    "promptTemplate": "Search for {{args}} then summarise {{arg0}} and {{arg1}}"
                }],
                "subagents": [{
                    "name": "stub",
                    "transport": "acp",
                    "description": "Stub ACP agent",
                    "transportConfig": { "command": ["stub-agent", "acp"] }
                }, {
                    "name": "inner",
                    "transport": "internal",
                    "description": "Not an ACP agent"
                }]
            })
            .to_string(),
        )
        .unwrap();
        dir
    }

    /// A config with one ordinary model, `test/model`.
    fn config_with_a_model() -> AppConfig {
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
        config
    }

    /// Register an idle session (also in the transcript DB, as `session.new`
    /// does) and return its working directory.
    async fn register_session(state: &Arc<ServerState>, id: &str, model: &str) -> PathBuf {
        register_session_with_mode(state, id, model, PermissionMode::Manual).await
    }

    /// Same, with an explicit permission mode (the Esc tests drive turns that
    /// must not stop at a permission prompt).
    async fn register_session_with_mode(
        state: &Arc<ServerState>,
        id: &str,
        model: &str,
        mode: PermissionMode,
    ) -> PathBuf {
        let workspace =
            std::env::temp_dir().join(format!("kkagent-acp-session-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&workspace).unwrap();
        state
            .transcript
            .lock()
            .await
            .create_session(id, model, &workspace.display().to_string())
            .unwrap();
        // Register through the same path `session.new` uses: a fixture that
        // inserts the Session directly leaves the live handles unregistered and
        // tests a session that is only half-alive.
        register_live_session(
            state,
            Session::new(id.into(), workspace.clone(), mode, model.into()),
        )
        .await;
        workspace
    }

    /// A plugin command's prompt template is expanded by the server, not by
    /// each client: the template is the plugin's own declaration.
    #[tokio::test]
    async fn plugins_render_command_expands_the_manifest_template() {
        let plugins_dir = acp_plugins_dir();
        let state = test_server_state_with(config_with_a_model(), Some(plugins_dir.clone())).await;

        let reply = handle_rpc_call(
            state.clone(),
            "plugins.render_command",
            Some(serde_json::json!({
                "command": "plugin:search",
                "args": "rust async",
            })),
            rpc_event_sink(),
        )
        .await
        .unwrap();
        assert_eq!(
            reply["prompt"], "Search for rust async then summarise rust and async",
            "{{args}} is the whole argument string, {{argN}} its words"
        );

        // The bare name works too, and missing arguments expand to nothing
        // rather than leaving the placeholder in the prompt.
        let reply = handle_rpc_call(
            state.clone(),
            "plugins.render_command",
            Some(serde_json::json!({"command": "search", "args": ""})),
            rpc_event_sink(),
        )
        .await
        .unwrap();
        assert_eq!(
            reply["prompt"], "Search for  then summarise  and ",
            "an empty argument list leaves the placeholders empty, not literal"
        );

        // A command the registry does not have is an error, not an empty prompt.
        let error = handle_rpc_call(
            state.clone(),
            "plugins.render_command",
            Some(serde_json::json!({"command": "plugin:nope", "args": "x"})),
            rpc_event_sink(),
        )
        .await
        .unwrap_err();
        assert!(error.1.contains("no prompt template"), "{}", error.1);

        state.shutdown().await;
        let _ = std::fs::remove_dir_all(plugins_dir);
    }

    #[tokio::test]
    async fn validate_model_alias_accepts_configured_models_and_plugin_acp_agents() {
        let plugins_dir = acp_plugins_dir();
        let state = test_server_state_with(config_with_a_model(), Some(plugins_dir.clone())).await;
        let check = |alias: &'static str| {
            let state = state.clone();
            async move {
                state
                    .validate_model_alias(alias, format!("unknown:{alias}"))
                    .await
            }
        };

        // Ordinary models and the ACP agent a plugin declares.
        check("test/model").await.unwrap();
        check("acp:acp-plug.stub").await.unwrap();
        // The prefix is matched without regard to case.
        check("ACP:acp-plug.stub").await.unwrap();

        // Unknown plain alias → the caller's own message.
        assert_eq!(check("nope").await.unwrap_err(), "unknown:nope");
        // ACP aliases that cannot run: gone agent, non-ACP subagent, no id.
        for alias in ["acp:acp-plug.gone", "acp:acp-plug.inner", "acp:other.stub"] {
            let error = check(alias).await.unwrap_err();
            assert!(
                error.contains("is not available") && error.contains("/model"),
                "{alias}: {error}"
            );
        }
        let error = check("acp:").await.unwrap_err();
        assert!(error.contains("Invalid ACP model alias"), "{error}");

        // A thinking level rides along after '#'; only a plain level name does.
        check("acp:acp-plug.stub#max").await.unwrap();
        check("ACP:acp-plug.stub#X-High").await.unwrap();
        for alias in ["acp:acp-plug.stub#very high", "acp:acp-plug.stub#max#min"] {
            let error = check(alias).await.unwrap_err();
            assert!(
                error.contains("Invalid ACP model alias"),
                "{alias}: {error}"
            );
        }
        // The agent behind a suffixed alias is still checked.
        let error = check("acp:acp-plug.gone#max").await.unwrap_err();
        assert!(error.contains("is not available"), "{error}");

        state.shutdown().await;
        let _ = std::fs::remove_dir_all(plugins_dir);
    }

    #[tokio::test]
    async fn session_set_model_switches_a_session_to_an_acp_agent_and_back() {
        let plugins_dir = acp_plugins_dir();
        let state = test_server_state_with(config_with_a_model(), Some(plugins_dir.clone())).await;
        let workspace = register_session(&state, "acp-switch", "test/model").await;
        let set_model = |model: &'static str| {
            let state = state.clone();
            async move {
                handle_rpc_call(
                    state,
                    "session.set_model",
                    Some(serde_json::json!({"session_id": "acp-switch", "model": model})),
                    rpc_event_sink(),
                )
                .await
            }
        };
        let current = || {
            let state = state.clone();
            async move {
                let alias = state.sessions.lock().await["acp-switch"].get_model_alias();
                let stored = state
                    .transcript
                    .lock()
                    .await
                    .get_session("acp-switch")
                    .unwrap()
                    .unwrap()
                    .model;
                (alias, stored)
            }
        };

        let response = set_model("acp:acp-plug.stub").await.unwrap();
        assert_eq!(response["model"], "acp:acp-plug.stub");
        // Live session and the persisted record (what resume restores).
        assert_eq!(
            current().await,
            ("acp:acp-plug.stub".into(), "acp:acp-plug.stub".into())
        );

        // A plugin that no longer declares the agent is refused, nothing changes.
        let error = set_model("acp:acp-plug.gone").await.unwrap_err();
        assert_eq!(error.0, -32602);
        assert!(error.1.contains("is not available"), "{}", error.1);
        let error = set_model("nope").await.unwrap_err();
        assert_eq!((error.0, error.1.as_str()), (-32602, "Unknown model: nope"));
        assert_eq!(current().await.0, "acp:acp-plug.stub");

        // The thinking level asked of the agent is part of the alias, kept in
        // the live session and the persisted record alike.
        let response = set_model("acp:acp-plug.stub#max").await.unwrap();
        assert_eq!(response["model"], "acp:acp-plug.stub#max");
        assert_eq!(
            current().await,
            (
                "acp:acp-plug.stub#max".into(),
                "acp:acp-plug.stub#max".into()
            )
        );
        let error = set_model("acp:acp-plug.stub#very high").await.unwrap_err();
        assert_eq!(error.0, -32602);
        assert!(error.1.contains("Invalid ACP model alias"), "{}", error.1);
        assert_eq!(current().await.0, "acp:acp-plug.stub#max");

        // Back to an ordinary model: the session stays usable.
        set_model("test/model").await.unwrap();
        assert_eq!(current().await, ("test/model".into(), "test/model".into()));

        // A fallback model has to be a configured model, never an ACP agent.
        let error = handle_rpc_call(
            state.clone(),
            "session.set_fallback_model",
            Some(serde_json::json!({
                "session_id": "acp-switch", "mode": "model", "model": "acp:acp-plug.stub"
            })),
            rpc_event_sink(),
        )
        .await
        .unwrap_err();
        assert!(error.1.contains("Unknown fallback model"), "{}", error.1);

        state.shutdown().await;
        let _ = std::fs::remove_dir_all(plugins_dir);
        let _ = std::fs::remove_dir_all(workspace);
    }

    #[tokio::test]
    async fn session_set_thinking_stores_validates_and_clears_the_override() {
        let state = test_server_state_with(config_with_a_model(), None).await;
        let workspace = register_session(&state, "thinking-session", "test/model").await;
        let set = |effort: serde_json::Value| {
            let state = state.clone();
            async move {
                handle_rpc_call(
                    state,
                    "session.set_thinking",
                    Some(serde_json::json!({
                        "session_id": "thinking-session", "effort": effort
                    })),
                    rpc_event_sink(),
                )
                .await
            }
        };
        let current = || {
            let state = state.clone();
            async move {
                state.sessions.lock().await["thinking-session"]
                    .get_thinking_override()
                    .map(|t| (t.enabled, t.effort.clone()))
            }
        };

        // A level the model loop understands reaches the session.
        let response = set(serde_json::json!("max")).await.unwrap();
        assert_eq!(response["effort"], "max");
        assert_eq!(response["enabled"], true);
        assert_eq!(current().await, Some((true, Some("max".into()))));

        // `off` turns thinking off for this session.
        let response = set(serde_json::json!("off")).await.unwrap();
        assert_eq!(response["enabled"], false);
        assert_eq!(current().await, Some((false, None)));

        // `null` clears the override (back to model / global defaults).
        let response = set(serde_json::Value::Null).await.unwrap();
        assert!(response["effort"].is_null());
        assert_eq!(current().await, None);

        // An unknown level is refused and leaves the session untouched.
        set(serde_json::json!("medium")).await.unwrap();
        let error = set(serde_json::json!("turbo")).await.unwrap_err();
        assert!(error.1.contains("Unknown thinking effort"), "{}", error.1);
        assert_eq!(current().await, Some((true, Some("medium".into()))));

        state.shutdown().await;
        let _ = std::fs::remove_dir_all(workspace);
    }

    /// `/add-dir` used to only print a note in the TUI and change nothing. It
    /// is session state owned by the server now: the grant must reach the tool
    /// policy, persist across a resume, and stay inside the sensitive-path rule.
    #[tokio::test]
    async fn session_add_dir_grants_persists_and_refuses_sensitive_roots() {
        let state = test_server_state_with(config_with_a_model(), None).await;
        let workspace = register_session(&state, "add-dir-session", "test/model").await;
        let extra = std::env::temp_dir().join(format!("kkagent-extra-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&extra).unwrap();
        let extra_canonical = std::fs::canonicalize(&extra).unwrap();
        let add = |path: String| {
            let state = state.clone();
            async move {
                handle_rpc_call(
                    state,
                    "session.add_dir",
                    Some(serde_json::json!({
                        "session_id": "add-dir-session", "path": path
                    })),
                    rpc_event_sink(),
                )
                .await
            }
        };

        // A relative path resolves against the session workspace, like a tool
        // call would, and the reply reports the canonical root.
        let relative = format!(
            "../{}",
            extra_canonical.file_name().unwrap().to_string_lossy()
        );
        let response = add(relative).await.unwrap();
        assert_eq!(response["path"], extra_canonical.to_string_lossy().as_ref());
        assert_eq!(response["added"], true);
        assert_eq!(
            response["extra_dirs"],
            serde_json::json!([extra_canonical.to_string_lossy()]),
            "the grant list is reported back"
        );

        // The grant reaches the session, so the next tool call's path policy
        // allows the directory (it is in `tools.additional_dirs`).
        {
            let sessions = state.sessions.lock().await;
            let session = sessions.get("add-dir-session").expect("session");
            assert_eq!(session.extra_dirs(), vec![extra_canonical.clone()]);
        }
        let policy = {
            let config = state.config();
            let mut tools = config.tools.clone();
            kkagent_core::agent_loop::merge_session_extra_dirs(
                &mut tools,
                std::slice::from_ref(&extra_canonical),
            );
            tools
        };
        assert!(policy.additional_dirs.contains(&extra_canonical));
        let context = kkagent_tools::ToolContext {
            working_dir: workspace.clone(),
            session_id: "add-dir-session".into(),
            turn_id: "t".into(),
            plan_file_path: None,
            image: Default::default(),
            tool_call_id: None,
            interrupted: None,
            tools_config: policy,
            model_alias: None,
            steer_signal: None,
        };
        assert!(
            context.is_path_allowed(&extra_canonical.join("file.txt")),
            "the granted root is inside the path policy"
        );

        // The grant is persisted, so a resume keeps the access.
        assert_eq!(
            kkagent_core::session::load_persisted_extra_dirs("add-dir-session", &workspace),
            vec![extra_canonical.clone()]
        );

        // Re-adding is idempotent: no duplicate entry, and the reply says so.
        let response = add(extra_canonical.to_string_lossy().into_owned())
            .await
            .unwrap();
        assert_eq!(response["added"], false);
        assert_eq!(
            response["extra_dirs"],
            serde_json::json!([extra_canonical.to_string_lossy()])
        );

        // The sensitive-path rule applies: credential directories stay closed.
        let home = dirs::home_dir().expect("home");
        let ssh = home.join(".ssh");
        std::fs::create_dir_all(&ssh).unwrap();
        let error = add(ssh.to_string_lossy().into_owned()).await.unwrap_err();
        assert!(
            error.1.contains("sensitive path") || error.1.contains("HOME"),
            "{}",
            error.1
        );

        // A path that is not a directory (or does not exist) is refused, not
        // silently remembered.
        let file = extra.join("not-a-dir.txt");
        std::fs::write(&file, "x").unwrap();
        let error = add(file.to_string_lossy().into_owned()).await.unwrap_err();
        assert!(error.1.contains("Not a directory"), "{}", error.1);
        let missing = extra.join("missing").to_string_lossy().into_owned();
        let error = add(missing).await.unwrap_err();
        assert!(error.1.contains("Cannot resolve"), "{}", error.1);

        // The workspace itself is not a grant.
        let error = add(workspace.to_string_lossy().into_owned())
            .await
            .unwrap_err();
        assert!(
            error.1.contains("already the session workspace"),
            "{}",
            error.1
        );

        state.shutdown().await;
        let _ = std::fs::remove_dir_all(&workspace);
        let _ = std::fs::remove_dir_all(&extra);
    }

    /// `/export` used to run in the TUI process (reading the local transcript DB
    /// and session store). It is a server RPC now: the bundle comes from the
    /// machine that owns the session.
    #[tokio::test]
    async fn sessions_export_debug_bundle_runs_on_the_server() {
        let state = test_server_state_with(config_with_a_model(), None).await;
        let workspace = register_session(&state, "export-bundle", "test/model").await;
        let out_dir = std::env::temp_dir().join(format!("kkagent-bundle-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&out_dir).unwrap();
        let output_zip = out_dir.join("bundle.zip");

        let reply = handle_rpc_call(
            state.clone(),
            "sessions.export_debug_bundle",
            Some(serde_json::json!({
                "session_id": "export-bundle",
                "output_path": output_zip.display().to_string(),
            })),
            rpc_event_sink(),
        )
        .await
        .unwrap();

        assert_eq!(reply["output_path"], output_zip.display().to_string());
        assert!(output_zip.is_file(), "the bundle was written server-side");
        assert!(
            reply["manifest"]["files"]
                .as_array()
                .is_some_and(|files| !files.is_empty()),
            "the manifest lists the artifacts"
        );

        // An unknown session is a clear error, not a silent empty bundle.
        let error = handle_rpc_call(
            state.clone(),
            "sessions.export_debug_bundle",
            Some(serde_json::json!({"session_id": "no-such-session"})),
            rpc_event_sink(),
        )
        .await
        .unwrap_err();
        assert!(
            error.1.contains("no-such-session") || error.1.contains("not found"),
            "{:?}",
            error.1
        );

        state.shutdown().await;
        let _ = std::fs::remove_dir_all(&workspace);
        let _ = std::fs::remove_dir_all(&out_dir);
    }

    /// `/export-md` is a server RPC too, and it exports the **full** transcript
    /// with its structured blocks — not the client's truncated display window.
    #[tokio::test]
    async fn sessions_export_markdown_exports_the_full_transcript() {
        let state = test_server_state_with(config_with_a_model(), None).await;
        let workspace = register_session(&state, "export-md", "test/model").await;
        {
            let mut sessions = state.sessions.lock().await;
            let session = sessions.get_mut("export-md").expect("session");
            session.messages.push(ChatMessage::new(
                "user",
                vec![ChatContent::Text {
                    text: "hello".into(),
                }],
            ));
            session.messages.push(ChatMessage::new(
                "assistant",
                vec![
                    ChatContent::Thinking {
                        thinking: "pondering".into(),
                    },
                    ChatContent::Text {
                        text: "the answer".into(),
                    },
                    ChatContent::ToolUse {
                        id: "t1".into(),
                        name: "Read".into(),
                        input: serde_json::json!({"path": "a.rs"}),
                    },
                ],
            ));
            session.messages.push(ChatMessage::new(
                "user",
                vec![ChatContent::ToolResult {
                    tool_use_id: "t1".into(),
                    content: "fn main() {}".into(),
                    is_error: false,
                }],
            ));
        }
        let out_dir = std::env::temp_dir().join(format!("kkagent-md-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&out_dir).unwrap();
        let output = out_dir.join("session.md");

        let reply = handle_rpc_call(
            state.clone(),
            "sessions.export_markdown",
            Some(serde_json::json!({
                "session_id": "export-md",
                "output_path": output.display().to_string(),
            })),
            rpc_event_sink(),
        )
        .await
        .unwrap();
        assert_eq!(reply["output_path"], output.display().to_string());
        assert_eq!(reply["message_count"], serde_json::json!(3));

        let body = std::fs::read_to_string(&output).unwrap();
        assert!(body.contains("hello"), "{body}");
        assert!(body.contains("the answer"), "{body}");
        assert!(
            body.contains("Tool call") && body.contains("`Read`"),
            "structured tool blocks survive: {body}"
        );
        assert!(body.contains("pondering"), "thinking survives: {body}");
        assert!(
            body.contains("fn main() {}"),
            "tool result survives: {body}"
        );

        state.shutdown().await;
        let _ = std::fs::remove_dir_all(&workspace);
        let _ = std::fs::remove_dir_all(&out_dir);
    }

    /// `config.reload` hands the client a config snapshot with secrets
    /// redacted — the TUI must never hold an API key, and it must not need to
    /// re-read `config.toml` itself.
    #[tokio::test]
    async fn config_reload_returns_a_redacted_snapshot() {
        let dir =
            std::env::temp_dir().join(format!("kkagent-reload-snap-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let config_path = dir.join("config.toml");
        std::fs::write(
            &config_path,
            "default_model = \"main\"\n\n\
             [providers.p1]\ntype = \"openai\"\napi_key = \"FAKE-KEY-FOR-TEST\"\n\
             base_url = \"http://127.0.0.1:9/v1\"\n\
             [providers.p1.custom_headers]\nAuthorization = \"Bearer SECRET\"\n\n\
             [models.main]\nprovider = \"p1\"\nmodel = \"m\"\n",
        )
        .unwrap();
        let config = load_config(Some(&config_path)).unwrap();
        let (shutdown_tx, _) = watch::channel(false);
        let state = build_server_state_with_shutdown(
            Arc::new(config),
            config_path.clone(),
            shutdown_tx,
            kkagent_rpc::HttpSecurityOptions::default(),
            Some(dir.join("transcripts.db")),
            None,
            default_process_policy(&AppConfig::default()),
        )
        .await
        .unwrap();

        let reply = handle_rpc_call(state.clone(), "config.reload", None, rpc_event_sink())
            .await
            .unwrap();

        let snapshot = &reply["config"];
        assert!(
            snapshot["models"]["main"]["model"] == serde_json::json!("m"),
            "the model list is part of the snapshot"
        );
        assert_eq!(
            snapshot["providers"]["p1"]["api_key"],
            serde_json::json!("<redacted>"),
            "the key must not leave the server"
        );
        assert_eq!(
            snapshot["providers"]["p1"]["custom_headers"],
            serde_json::json!({}),
            "header tokens must not leave the server"
        );
        assert_eq!(snapshot["default_model"], serde_json::json!("main"));
        assert!(
            !reply.to_string().contains("FAKE-KEY-FOR-TEST")
                && !reply.to_string().contains("Bearer SECRET"),
            "no secret anywhere in the reply: {reply}"
        );

        state.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The config file a reload test writes, with the model's `default_effort`
    /// set to `effort` so a reload visibly changes the resolved level.
    fn write_reload_config(path: &std::path::Path, effort: &str) {
        std::fs::write(
            path,
            format!(
                "default_model = \"main\"\n\n\
                 [providers.p1]\ntype = \"openai\"\napi_key = \"test\"\n\
                 base_url = \"http://127.0.0.1:9/v1\"\n\n\
                 [models.main]\nprovider = \"p1\"\nmodel = \"claude-sonnet-4\"\n\
                 capabilities = [\"thinking\", \"tool_use\"]\ndefault_effort = \"{effort}\"\n",
            ),
        )
        .unwrap();
    }

    /// `config.reload` while a turn owns the session must not announce the new
    /// effort: the running `AgentLoop` still holds the config snapshot the turn
    /// started with, so the indicator would name a level no request uses. The
    /// broadcast lands at checkin instead, when the next turn resolves against
    /// the new config.
    #[tokio::test]
    async fn config_reload_defers_the_effort_broadcast_until_the_turn_ends() {
        let dir =
            std::env::temp_dir().join(format!("kkagent-reload-effort-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let config_path = dir.join("config.toml");
        write_reload_config(&config_path, "low");
        let config = load_config(Some(&config_path)).unwrap();
        let (shutdown_tx, _) = watch::channel(false);
        let state = build_server_state_with_shutdown(
            Arc::new(config),
            config_path.clone(),
            shutdown_tx,
            kkagent_rpc::HttpSecurityOptions::default(),
            Some(dir.join("transcripts.db")),
            None,
            default_process_policy(&AppConfig::default()),
        )
        .await
        .unwrap();
        let session_id = "reload-effort-midturn";
        register_live_session(
            &state,
            Session::new(
                session_id.into(),
                dir.clone(),
                PermissionMode::Manual,
                "main".into(),
            ),
        )
        .await;
        let (tx, mut rx) = mpsc::channel(16);
        state.register_rpc_event_subscriber(tx);

        // A turn is running: the session is checked out of `sessions`.
        let _permit = state.turn_locks.try_acquire(session_id).await.unwrap();
        let running = state
            .checkout_session(session_id)
            .await
            .expect("session checked out by the running turn");

        write_reload_config(&config_path, "max");
        handle_rpc_call(state.clone(), "config.reload", None, rpc_event_sink())
            .await
            .unwrap();

        assert!(
            drain_effort_frames(&mut rx).is_empty(),
            "no effort may be announced while the turn is still using the old config"
        );
        assert!(
            state
                .pending_effort_broadcast
                .lock()
                .await
                .contains(session_id),
            "the broadcast is owed to this session"
        );

        // The turn ends: the level the *next* turn will ask for is announced.
        state.checkin_session(session_id, running).await;

        assert_eq!(
            drain_effort_frames(&mut rx),
            ["max".to_string()],
            "the deferred level lands at the turn boundary"
        );
        assert!(
            !state
                .pending_effort_broadcast
                .lock()
                .await
                .contains(session_id),
            "the debt is settled"
        );

        // An idle session is announced at once (nothing owns the config it uses).
        write_reload_config(&config_path, "low");
        handle_rpc_call(state.clone(), "config.reload", None, rpc_event_sink())
            .await
            .unwrap();
        assert_eq!(drain_effort_frames(&mut rx), ["low".to_string()]);

        state.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The `thinking_effort` payloads broadcast so far, one per
    /// `SessionConfigChanged` frame; other agent events are skipped.
    fn drain_effort_frames(rx: &mut mpsc::Receiver<Frame>) -> Vec<String> {
        let mut efforts = Vec::new();
        while let Ok(frame) = rx.try_recv() {
            if let Frame::Event { event, data, .. } = frame {
                if event == "agent"
                    && data.get("type").and_then(|v| v.as_str()) == Some("session_config_changed")
                {
                    efforts.push(data["thinking_effort"].as_str().unwrap_or("").to_string());
                }
            }
        }
        efforts
    }

    /// `runtime.status{include_config}` feeds `remote.config` (the TUI's remote
    /// model list); it must redact secrets the same way.
    #[tokio::test]
    async fn runtime_status_config_is_redacted() {
        let state = test_server_state_with(config_with_a_model(), None).await;
        let status = handle_rpc_call(
            state.clone(),
            "runtime.status",
            Some(serde_json::json!({"include_config": true})),
            rpc_event_sink(),
        )
        .await
        .unwrap();
        assert_eq!(
            status["config"]["providers"]["test"]["api_key"],
            serde_json::json!("<redacted>"),
            "the api key must not cross the wire"
        );
        assert!(status["config"]["models"]["test/model"].is_object());

        state.shutdown().await;
        let _ = std::fs::remove_dir_all(state.config_path.parent().unwrap());
    }

    /// The release check runs on the server, and a fresh cache means the RPC
    /// answers without any network call — the TUI never fetches releases
    /// itself.
    #[tokio::test]
    async fn runtime_version_check_answers_from_the_server_cache() {
        let state = test_server_state_with(config_with_a_model(), None).await;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        kkagent_core::version_check::save_cache(&kkagent_core::version_check::VersionCache {
            checked_at_unix: now,
            source: Some(kkagent_core::version_check::LATEST_RELEASE_API.into()),
            latest: Some("v99.0.0".into()),
            note: None,
            release_url: Some("https://example.test/releases/tag/v99.0.0".into()),
            error: None,
        });

        let reply = handle_rpc_call(
            state.clone(),
            "runtime.version_check",
            Some(serde_json::json!({"force": false})),
            rpc_event_sink(),
        )
        .await
        .unwrap();

        assert_eq!(
            reply["current"],
            serde_json::json!(env!("CARGO_PKG_VERSION")),
            "the check compares against the server's own version"
        );
        assert_eq!(reply["latest"], serde_json::json!("v99.0.0"));
        assert_eq!(reply["update_available"], serde_json::json!(true));
        let hint = reply["hint"].as_str().unwrap_or_default();
        assert!(hint.contains("v99.0.0"), "{hint}");
        assert!(
            reply.get("error").is_none(),
            "a cached success must not report an error: {reply}"
        );

        state.shutdown().await;
        let _ = std::fs::remove_dir_all(state.config_path.parent().unwrap());
        let _ =
            std::fs::remove_file(kkagent_config::default_config_dir().join("version_check.json"));
    }

    /// `/doctor` asks the server: the report describes the machine that owns
    /// the config and the sandbox, and it is the same report `kkagent doctor`
    /// prints — not a client-side copy of the config.
    #[tokio::test]
    async fn runtime_doctor_reports_the_servers_own_checks() {
        let mut config = config_with_a_model();
        config.default_model = Some("main".into());
        let state = test_server_state_with(config, None).await;
        let config_path = state.config_path.clone();
        std::fs::write(
            &config_path,
            "default_model = \"main\"\n\n\
             [providers.p1]\ntype = \"openai\"\napi_key = \"FAKE-KEY-FOR-TEST\"\n\
             base_url = \"http://127.0.0.1:9/v1\"\n\n\
             [models.main]\nprovider = \"p1\"\nmodel = \"m\"\n",
        )
        .unwrap();

        let reply = handle_rpc_call(
            state.clone(),
            "runtime.doctor",
            Some(serde_json::json!({})),
            rpc_event_sink(),
        )
        .await
        .unwrap();

        let checks = reply["checks"].as_array().expect("checks");
        let config_check = checks
            .iter()
            .find(|check| check["name"] == "config")
            .expect("a config check");
        assert_eq!(config_check["status"], "ok");
        assert!(
            config_check["message"]
                .as_str()
                .unwrap_or_default()
                .contains(&config_path.display().to_string()),
            "the report names the config this server loaded: {config_check}"
        );
        // The same checks `kkagent doctor` runs, not the subset the TUI used
        // to guess at from its own config copy.
        for expected in ["dotenv", "config", "workspace", "shell", "storage", "model"] {
            assert!(
                checks.iter().any(|check| check["name"] == expected),
                "missing the `{expected}` check: {reply}"
            );
        }
        assert!(reply["summary"]["failures"].is_u64(), "{reply}");
        assert_eq!(reply["healthy"], serde_json::json!(true), "{reply}");
        assert!(
            !reply.to_string().contains("FAKE-KEY-FOR-TEST"),
            "the report must not leak the provider key: {reply}"
        );

        state.shutdown().await;
        let _ = std::fs::remove_dir_all(config_path.parent().unwrap());
    }

    /// `sessions.list` answers in one time format whichever source it read.
    ///
    /// The on-disk session store keeps epoch millis and the transcript DB keeps
    /// RFC3339 strings; the two branches used to forward each in its own shape,
    /// so every client had to parse both. The server normalizes now.
    #[tokio::test]
    async fn sessions_list_reports_rfc3339_timestamps() {
        let state = test_server_state_with(config_with_a_model(), None).await;
        let workspace = std::env::temp_dir().join(format!("kkagent-list-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&workspace).unwrap();
        // Same session in both sources: one row per branch.
        let id = format!("list-times-{}", uuid::Uuid::new_v4());
        {
            let store = kkagent_core::session::store::SessionStore::open_default();
            store
                .create(&id, &workspace)
                .expect("the disk session store takes a new session");
        }
        state
            .transcript
            .lock()
            .await
            .create_session(&id, "test/model", &workspace.display().to_string())
            .unwrap();

        let reply = handle_rpc_call(
            state.clone(),
            "sessions.list",
            Some(serde_json::json!({"limit": 50})),
            rpc_event_sink(),
        )
        .await
        .unwrap();
        let sessions = reply["sessions"].as_array().expect("a session list");
        for session in sessions {
            for field in ["created_at", "updated_at"] {
                let Some(value) = session.get(field) else {
                    continue;
                };
                let text = value
                    .as_str()
                    .unwrap_or_else(|| panic!("{field} must be an RFC3339 string, not {value:?}"));
                assert!(
                    chrono::DateTime::parse_from_rfc3339(text).is_ok(),
                    "{field} is not RFC3339: {text}"
                );
            }
        }

        state.shutdown().await;
        let _ = std::fs::remove_dir_all(&workspace);
    }

    /// The queue is server state now: a client enqueues, pauses, and resumes it
    /// over `session.prompt_queue`. A reattach payload carries the same state,
    /// so a queue paused by an interrupt cannot silently resume.
    #[tokio::test]
    async fn prompt_queue_rpc_enqueues_holds_and_reports_state() {
        let state = test_server_state_with(config_with_a_model(), None).await;
        let workspace = register_session(&state, "queue-held", "test/model").await;
        let call = |params: serde_json::Value| {
            let state = state.clone();
            async move {
                handle_rpc_call(
                    state,
                    "session.prompt_queue",
                    Some(params),
                    rpc_event_sink(),
                )
                .await
            }
        };

        // Enqueue: the server appends and answers with the whole state.
        let reply = call(serde_json::json!({
            "session_id": "queue-held",
            "action": "enqueue",
            "item": {"text": "after Esc", "as_steer": false},
        }))
        .await
        .unwrap();
        assert_eq!(reply["state"]["items"][0]["text"], "after Esc");
        assert_eq!(reply["state"]["held"], false);
        let id = reply["state"]["items"][0]["id"]
            .as_str()
            .expect("the server assigns an id")
            .to_string();

        // Hold: what an interrupt does — automatic flushing pauses.
        let reply = call(serde_json::json!({
            "session_id": "queue-held",
            "action": "hold",
        }))
        .await
        .unwrap();
        assert_eq!(reply["state"]["held"], true);
        let snapshot = state
            .prompt_queue_for_session("queue-held")
            .await
            .expect("resume payload carries the queue");
        assert_eq!(snapshot["held"], serde_json::json!(true));
        assert_eq!(snapshot["items"][0]["text"], serde_json::json!("after Esc"));

        // A second item, then reorder/remove operate on the ids the server gave.
        call(serde_json::json!({
            "session_id": "queue-held",
            "action": "enqueue",
            "item": {"text": "second"},
        }))
        .await
        .unwrap();
        let reply = call(serde_json::json!({
            "session_id": "queue-held",
            "action": "move",
            "id": id,
            "delta": 1,
        }))
        .await
        .unwrap();
        assert_eq!(reply["state"]["items"][1]["text"], "after Esc");
        let reply = call(serde_json::json!({
            "session_id": "queue-held",
            "action": "remove",
            "id": id,
        }))
        .await
        .unwrap();
        assert_eq!(reply["state"]["items"].as_array().map(Vec::len), Some(1));
        assert_eq!(reply["state"]["items"][0]["text"], "second");

        // An unknown id is refused, not silently ignored.
        let error = call(serde_json::json!({
            "session_id": "queue-held",
            "action": "remove",
            "id": "nope",
        }))
        .await
        .unwrap_err();
        assert!(error.1.contains("not found"), "{}", error.1);
        // So is an unknown action.
        let error = call(serde_json::json!({
            "session_id": "queue-held",
            "action": "explode",
        }))
        .await
        .unwrap_err();
        assert!(
            error.1.contains("Unknown prompt_queue action"),
            "{}",
            error.1
        );

        // Release clears the hold (resume is release+flush, covered below).
        let reply = call(serde_json::json!({
            "session_id": "queue-held",
            "action": "release",
        }))
        .await
        .unwrap();
        assert_eq!(reply["state"]["held"], false);
        // Clearing drops the items.
        let reply = call(serde_json::json!({
            "session_id": "queue-held",
            "action": "clear",
        }))
        .await
        .unwrap();
        assert_eq!(reply["state"]["items"].as_array().map(Vec::len), Some(0));

        state.shutdown().await;
        let _ = std::fs::remove_dir_all(&workspace);
    }

    /// A steer absorbs the queue: the queued prompts ride along ahead of the
    /// editor draft, and the server's queue is emptied in the same step.
    ///
    /// Doing this on the client instead leaves the server's copy behind, and
    /// the flush at the end of the turn sends the same prompts a second time.
    #[tokio::test]
    async fn a_steer_absorbs_the_prompt_queue_in_queue_order() {
        let state = test_server_state_with(config_with_a_model(), None).await;
        let workspace = register_session(&state, "queue-steer", "test/model").await;
        for text in ["queued first", "queued second"] {
            handle_rpc_call(
                state.clone(),
                "session.prompt_queue",
                Some(serde_json::json!({
                    "session_id": "queue-steer",
                    "action": "enqueue",
                    "item": {"text": text},
                })),
                rpc_event_sink(),
            )
            .await
            .unwrap();
        }
        // A steering turn is running: its mailbox is open, so the steer lands.
        let mailbox = state
            .steer_mailboxes
            .lock()
            .await
            .get("queue-steer")
            .cloned()
            .expect("registered session has a mailbox");
        mailbox.start_turn();

        handle_rpc_call(
            state.clone(),
            "session.steer",
            Some(serde_json::json!({
                "session_id": "queue-steer",
                "text": "editor draft",
            })),
            rpc_event_sink(),
        )
        .await
        .unwrap();

        let drained = mailbox.drain();
        assert_eq!(drained.len(), 1, "one steer, carrying everything");
        assert_eq!(
            drained[0].text, "queued first\n\nqueued second\n\neditor draft",
            "queued prompts first, in queue order, then the draft"
        );
        assert!(
            state.prompt_queue_state("queue-steer").await.is_empty(),
            "the absorbed items must not stay queued for the end-of-turn flush"
        );

        // An empty editor is legitimate when the queue carries the message.
        handle_rpc_call(
            state.clone(),
            "session.prompt_queue",
            Some(serde_json::json!({
                "session_id": "queue-steer",
                "action": "enqueue",
                "item": {"text": "queue only"},
            })),
            rpc_event_sink(),
        )
        .await
        .unwrap();
        handle_rpc_call(
            state.clone(),
            "session.steer",
            Some(serde_json::json!({
                "session_id": "queue-steer",
                "text": "",
            })),
            rpc_event_sink(),
        )
        .await
        .unwrap();
        let drained = mailbox.drain();
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].text, "queue only");
        assert!(state.prompt_queue_state("queue-steer").await.is_empty());

        // Nothing in the queue and nothing typed: still an error, not a no-op.
        let error = handle_rpc_call(
            state.clone(),
            "session.steer",
            Some(serde_json::json!({
                "session_id": "queue-steer",
                "text": "",
            })),
            rpc_event_sink(),
        )
        .await
        .unwrap_err();
        assert!(error.1.contains("must not be empty"), "{}", error.1);

        state.shutdown().await;
        let _ = std::fs::remove_dir_all(&workspace);
    }

    /// A steer that drains the queue and then cannot start its turn must give
    /// the items back. They used to vanish: drained, and no restore path — the
    /// flush has one, steer did not.
    #[tokio::test]
    async fn a_failed_steer_gives_the_drained_queue_back() {
        let state = test_server_state_with(config_with_a_model(), None).await;
        let workspace = register_session(&state, "queue-steer-fail", "test/model").await;
        handle_rpc_call(
            state.clone(),
            "session.prompt_queue",
            Some(serde_json::json!({
                "session_id": "queue-steer-fail",
                "action": "enqueue",
                "item": {"text": "queued first"},
            })),
            rpc_event_sink(),
        )
        .await
        .unwrap();

        // No turn is running: `session.steer` degrades to a normal turn, which
        // needs the permit. Hold it so the turn cannot start and the call fails.
        let held = state
            .turn_locks
            .try_acquire("queue-steer-fail")
            .await
            .expect("permit");
        let error = handle_rpc_call(
            state.clone(),
            "session.steer",
            Some(serde_json::json!({
                "session_id": "queue-steer-fail",
                "text": "editor draft",
            })),
            rpc_event_sink(),
        )
        .await
        .unwrap_err();
        assert!(error.1.contains("busy"), "{:?}", error.1);

        let queued = state.prompt_queue_state("queue-steer-fail").await;
        assert_eq!(
            queued.items.len(),
            1,
            "the drained prompt must be back in the queue: {:?}",
            queued.items.iter().map(|i| &i.text).collect::<Vec<_>>()
        );
        assert_eq!(queued.items[0].text, "queued first");

        drop(held);
        state.turn_locks.remove("queue-steer-fail").await;
        state.shutdown().await;
        let _ = std::fs::remove_dir_all(&workspace);
    }

    /// The server sends the next queued prompt itself when a turn ends. This is
    /// the behaviour that used to live in the TUI — and the reason a queued
    /// prompt was lost when the client crashed or detached.
    #[tokio::test]
    async fn flush_prompt_queue_starts_the_next_turn_and_pops_the_item() {
        let state = test_server_state_with(config_with_a_model(), None).await;
        let workspace = register_session(&state, "queue-flush", "test/model").await;
        handle_rpc_call(
            state.clone(),
            "session.prompt_queue",
            Some(serde_json::json!({
                "session_id": "queue-flush",
                "action": "enqueue",
                "item": {"text": "queued follow-up"},
            })),
            rpc_event_sink(),
        )
        .await
        .unwrap();

        // The session is idle and the queue is live: the server sends it.
        assert!(flush_prompt_queue(&state, "queue-flush").await);

        // The item left the queue (it is in the session now, not waiting).
        assert!(
            state.prompt_queue_state("queue-flush").await.is_empty(),
            "the flushed item must not stay queued"
        );
        // And it reached the session as a real user message of its own turn.
        let turn_locks = state.turn_locks.is_busy("queue-flush").await;
        assert!(turn_locks, "the flush started a turn for the queued prompt");
        {
            let sessions = state.sessions.lock().await;
            let session = sessions.get("queue-flush");
            if let Some(session) = session {
                assert!(
                    session.messages.iter().any(|message| {
                        message.role == "user"
                            && message.content.iter().any(|content| match content {
                                ChatContent::Text { text } => text == "queued follow-up",
                                _ => false,
                            })
                    }),
                    "the queued prompt became a user message"
                );
            }
        }

        state.shutdown().await;
        let _ = std::fs::remove_dir_all(&workspace);
    }

    /// A queued prompt whose turn could not start is retried on its own.
    ///
    /// Nothing re-enters the flush when the turn never started — no
    /// `TurnCommitted` is published — so before the retry the prompt sat in the
    /// queue until the user typed or resumed. Here the failure is the kind a
    /// retry can fix: the session's steer mailbox was missing at that instant.
    #[tokio::test]
    async fn a_queued_prompt_that_could_not_start_is_retried() {
        let state = test_server_state_with(config_with_a_model(), None).await;
        let workspace = register_session(&state, "queue-retry", "test/model").await;
        handle_rpc_call(
            state.clone(),
            "session.prompt_queue",
            Some(serde_json::json!({
                "session_id": "queue-retry",
                "action": "enqueue",
                "item": {"text": "queued follow-up"},
            })),
            rpc_event_sink(),
        )
        .await
        .unwrap();

        // A session whose mailbox is gone fails *after* the pop: the prompt is
        // restored at the front of the queue and a retry is armed.
        let mailbox = state
            .steer_mailboxes
            .lock()
            .await
            .remove("queue-retry")
            .expect("the session has a mailbox");
        assert!(
            !flush_prompt_queue(&state, "queue-retry").await,
            "the turn cannot start without the mailbox"
        );
        assert_eq!(
            state.prompt_queue_state("queue-retry").await.items.len(),
            1,
            "the prompt is back in the queue, not lost"
        );

        // Put the mailbox back without touching the queue or typing anything:
        // the armed retry is the only thing that can send it now.
        state
            .steer_mailboxes
            .lock()
            .await
            .insert("queue-retry".into(), mailbox);
        tokio::time::sleep(PROMPT_QUEUE_FLUSH_RETRY_DELAY * 2).await;

        assert!(
            state.prompt_queue_state("queue-retry").await.is_empty(),
            "the retry started the turn and popped the prompt"
        );
        // The turn owns the session while it runs, so wait for it to check the
        // session back in before reading the transcript. Count the copies: a
        // failed injection used to leave the prompt in the transcript *and*
        // restore it to the queue, so the retry injected a second one.
        let copies = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                if let Some(session) = state.sessions.lock().await.get("queue-retry") {
                    let copies = session
                        .messages
                        .iter()
                        .filter(|m| {
                            m.role == "user"
                                && m.content.iter().any(|c| {
                                    matches!(
                                        c,
                                        kkagent_llm::ChatContent::Text { text }
                                            if text.contains("queued follow-up")
                                    )
                                })
                        })
                        .count();
                    if copies > 0 {
                        return copies;
                    }
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await;
        assert_eq!(
            copies,
            Ok(1),
            "the prompt was injected exactly once across the failed flush and its retry"
        );

        state.shutdown().await;
        let _ = std::fs::remove_dir_all(&workspace);
    }

    /// A held queue is never flushed: Esc must really stop, not start the next
    /// request from the queue.
    #[tokio::test]
    async fn a_held_prompt_queue_is_not_flushed() {
        let state = test_server_state_with(config_with_a_model(), None).await;
        let workspace = register_session(&state, "queue-no-flush", "test/model").await;
        for (action, extra) in [
            (
                "enqueue",
                serde_json::json!({"item": {"text": "do not send"}}),
            ),
            ("hold", serde_json::json!({})),
        ] {
            let mut params = serde_json::json!({
                "session_id": "queue-no-flush",
                "action": action,
            });
            if let Some(object) = params.as_object_mut() {
                if let Some(extra) = extra.as_object() {
                    object.extend(extra.clone());
                }
            }
            handle_rpc_call(
                state.clone(),
                "session.prompt_queue",
                Some(params),
                rpc_event_sink(),
            )
            .await
            .unwrap();
        }

        assert!(
            !flush_prompt_queue(&state, "queue-no-flush").await,
            "a held queue must not flush"
        );
        assert_eq!(
            state.prompt_queue_state("queue-no-flush").await.items.len(),
            1,
            "the item stays queued while held"
        );
        assert!(!state.turn_locks.is_busy("queue-no-flush").await);

        state.shutdown().await;
        let _ = std::fs::remove_dir_all(&workspace);
    }

    /// A queue for a session that does not exist is refused, and leaves nothing
    /// behind: every action keys on the session id, so an unchecked call would
    /// accumulate queues nothing will ever read (or flush).
    #[tokio::test]
    async fn prompt_queue_refuses_a_session_that_does_not_exist() {
        let state = test_server_state_with(config_with_a_model(), None).await;
        for action in ["enqueue", "hold", "clear"] {
            let mut params = serde_json::json!({
                "session_id": "no-such-session",
                "action": action,
            });
            if action == "enqueue" {
                params["item"] = serde_json::json!({"text": "should not stick"});
            }
            let error = handle_rpc_call(
                state.clone(),
                "session.prompt_queue",
                Some(params),
                rpc_event_sink(),
            )
            .await
            .unwrap_err();
            assert!(
                error.1.contains("Session not found"),
                "{action}: {}",
                error.1
            );
        }
        // Nothing was created for the unknown id.
        assert!(state.prompt_queues.lock().await.is_empty());
        state.shutdown().await;
    }

    /// Two concurrent enqueues must both land. The queue used to be a
    /// read-modify-write across two lock acquisitions: both sides read `[A]`
    /// and each wrote `[A, its own]`, so one prompt vanished with no error.
    ///
    /// The default `#[tokio::test]` is single-threaded, so the eight tasks ran
    /// one after another and the racy implementation passed. This is a
    /// multi-threaded runtime with a barrier, so every enqueue reaches the
    /// queue at the same moment — which is the interleaving that used to lose a
    /// prompt.
    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    async fn concurrent_enqueues_keep_every_prompt() {
        const N: usize = 16;
        let state = test_server_state_with(config_with_a_model(), None).await;
        register_session(&state, "queue-concurrent", "test/model").await;
        let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(N));
        let mut handles = Vec::new();
        for index in 0..N {
            let state = state.clone();
            let barrier = barrier.clone();
            handles.push(tokio::spawn(async move {
                // Everyone waits for the same instant before enqueueing.
                barrier.wait().await;
                handle_rpc_call(
                    state,
                    "session.prompt_queue",
                    Some(serde_json::json!({
                        "session_id": "queue-concurrent",
                        "action": "enqueue",
                        "item": {"text": format!("prompt-{index}")},
                    })),
                    rpc_event_sink(),
                )
                .await
            }));
        }
        for handle in handles {
            handle.await.unwrap().unwrap();
        }
        let queued = state.prompt_queue_state("queue-concurrent").await;
        let texts: std::collections::BTreeSet<&str> =
            queued.items.iter().map(|i| i.text.as_str()).collect();
        assert_eq!(
            queued.items.len(),
            N,
            "every concurrent enqueue must survive: {:?}",
            queued.items.iter().map(|i| &i.text).collect::<Vec<_>>()
        );
        assert_eq!(texts.len(), N, "no prompt may be duplicated or replaced");
        state.shutdown().await;
    }

    /// The queue is republished in full on every change, so it is capped.
    #[tokio::test]
    async fn a_full_prompt_queue_is_refused_instead_of_growing() {
        let state = test_server_state_with(config_with_a_model(), None).await;
        register_session(&state, "queue-full", "test/model").await;
        for index in 0..PROMPT_QUEUE_MAX_ITEMS {
            handle_rpc_call(
                state.clone(),
                "session.prompt_queue",
                Some(serde_json::json!({
                    "session_id": "queue-full",
                    "action": "enqueue",
                    "item": {"text": format!("prompt-{index}")},
                })),
                rpc_event_sink(),
            )
            .await
            .unwrap();
        }
        let error = handle_rpc_call(
            state.clone(),
            "session.prompt_queue",
            Some(serde_json::json!({
                "session_id": "queue-full",
                "action": "enqueue",
                "item": {"text": "one too many"},
            })),
            rpc_event_sink(),
        )
        .await
        .unwrap_err();
        assert!(error.1.contains("Prompt queue is full"), "{:?}", error.1);
        assert_eq!(
            state.prompt_queue_state("queue-full").await.items.len(),
            PROMPT_QUEUE_MAX_ITEMS
        );

        assert_eq!(
            state.prompt_queue_state("queue-full").await.items.len(),
            PROMPT_QUEUE_MAX_ITEMS
        );

        // The byte cap is a separate limit and must be measured on a queue that
        // is *not* full: on the full queue the item-count check fires first, so
        // accepting either message let a missing byte cap pass. A fresh queue
        // has room for the item but not for its payload.
        register_session(&state, "queue-bytes", "test/model").await;
        let error = handle_rpc_call(
            state.clone(),
            "session.prompt_queue",
            Some(serde_json::json!({
                "session_id": "queue-bytes",
                "action": "enqueue",
                "item": {
                    "text": "huge",
                    "images": [{"media_type": "image/png", "data": "A".repeat(PROMPT_QUEUE_MAX_BYTES)}],
                },
            })),
            rpc_event_sink(),
        )
        .await
        .unwrap_err();
        assert!(
            error.1.contains("payload limit"),
            "the byte cap must be what refuses this, not the item count: {:?}",
            error.1
        );
        assert_eq!(
            state.prompt_queue_state("queue-bytes").await.items.len(),
            0,
            "a refused enqueue leaves no partial entry"
        );
        state.shutdown().await;
    }

    /// A torn-down session takes its queue with it. Otherwise a later resume of
    /// the same id would resurrect prompts the deleted session never sent.
    #[tokio::test]
    async fn tearing_a_session_down_drops_its_prompt_queue() {
        let state = test_server_state_with(config_with_a_model(), None).await;
        let workspace = register_session(&state, "queue-teardown", "test/model").await;
        handle_rpc_call(
            state.clone(),
            "session.prompt_queue",
            Some(serde_json::json!({
                "session_id": "queue-teardown",
                "action": "enqueue",
                "item": {"text": "left behind"},
            })),
            rpc_event_sink(),
        )
        .await
        .unwrap();
        assert_eq!(
            state.prompt_queue_state("queue-teardown").await.items.len(),
            1
        );

        remove_session_runtime(&state, "queue-teardown").await;
        assert!(
            state.prompt_queue_state("queue-teardown").await.is_empty(),
            "the queue must not outlive the session"
        );

        state.shutdown().await;
        let _ = std::fs::remove_dir_all(&workspace);
    }

    /// An empty queue is not carried in the resume payload at all (the client
    /// reads absence as "nothing queued").
    #[tokio::test]
    async fn an_empty_prompt_queue_is_absent_from_the_resume_payload() {
        let state = test_server_state_with(config_with_a_model(), None).await;
        let workspace = register_session(&state, "queue-empty", "test/model").await;
        assert!(state
            .prompt_queue_for_session("queue-empty")
            .await
            .is_none());
        state.shutdown().await;
        let _ = std::fs::remove_dir_all(&workspace);
    }

    /// Esc pauses the queue (server-side): an interrupt with items waiting
    /// must set `held`, or the interrupt would be followed by the next prompt.
    #[tokio::test]
    async fn interrupt_holds_a_non_empty_prompt_queue() {
        let state = test_server_state_with(config_with_a_model(), None).await;
        let workspace = register_session(&state, "queue-interrupt", "test/model").await;
        handle_rpc_call(
            state.clone(),
            "session.prompt_queue",
            Some(serde_json::json!({
                "session_id": "queue-interrupt",
                "action": "enqueue",
                "item": {"text": "next"},
            })),
            rpc_event_sink(),
        )
        .await
        .unwrap();
        assert!(!state.prompt_queue_state("queue-interrupt").await.held);

        handle_rpc_call(
            state.clone(),
            "session.interrupt",
            Some(serde_json::json!({
                "session_id": "queue-interrupt",
                "source": "tui-esc",
            })),
            rpc_event_sink(),
        )
        .await
        .unwrap();
        assert!(
            state.prompt_queue_state("queue-interrupt").await.held,
            "an interrupt must pause the queue"
        );

        // An empty queue is not "held": there is nothing to pause, and holding
        // it would surprise the next prompt.
        handle_rpc_call(
            state.clone(),
            "session.interrupt",
            Some(serde_json::json!({
                "session_id": "queue-interrupt",
                "source": "tui-esc",
            })),
            rpc_event_sink(),
        )
        .await
        .unwrap();
        assert!(state.prompt_queue_state("queue-interrupt").await.held);
        state.shutdown().await;
        let _ = std::fs::remove_dir_all(&workspace);
    }

    /// The footer git badge is probed on the server (`workspace.git_status`),
    /// where the workspace actually lives.
    #[tokio::test]
    async fn workspace_git_status_reports_branch_and_dirtiness() {
        let state = test_server_state_with(config_with_a_model(), None).await;
        let workspace = std::env::temp_dir().join(format!("kkagent-git-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&workspace).unwrap();

        // Before `git init` there is nothing to show.
        let before = handle_rpc_call(
            state.clone(),
            "workspace.git_status",
            Some(serde_json::json!({"workspace": workspace.display().to_string()})),
            rpc_event_sink(),
        )
        .await
        .unwrap();
        assert_eq!(before["repo"], serde_json::json!(false));

        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(&workspace)
                .output()
                .expect("git");
            assert!(out.status.success(), "git {args:?}: {out:?}");
        };
        git(&["init", "-q"]);
        git(&["config", "user.email", "t@example.test"]);
        git(&["config", "user.name", "t"]);
        std::fs::write(workspace.join("a.txt"), "one\n").unwrap();
        git(&["add", "a.txt"]);
        git(&["-c", "commit.gpgsign=false", "commit", "-qm", "init"]);

        let clean = handle_rpc_call(
            state.clone(),
            "workspace.git_status",
            Some(serde_json::json!({"workspace": workspace.display().to_string()})),
            rpc_event_sink(),
        )
        .await
        .unwrap();
        assert_eq!(clean["repo"], serde_json::json!(true));
        assert!(
            clean["branch"].as_str().is_some_and(|b| !b.is_empty()),
            "{clean}"
        );
        assert_eq!(clean["dirty"], serde_json::json!(false));

        // An untracked file makes it dirty.
        std::fs::write(workspace.join("b.txt"), "two\n").unwrap();
        let dirty = handle_rpc_call(
            state.clone(),
            "workspace.git_status",
            Some(serde_json::json!({"workspace": workspace.display().to_string()})),
            rpc_event_sink(),
        )
        .await
        .unwrap();
        assert_eq!(dirty["dirty"], serde_json::json!(true));

        // No workspace argument is a clear error, not an empty badge.
        let error = handle_rpc_call(
            state.clone(),
            "workspace.git_status",
            None,
            rpc_event_sink(),
        )
        .await
        .unwrap_err();
        assert!(error.1.contains("Missing workspace"), "{:?}", error.1);

        state.shutdown().await;
        let _ = std::fs::remove_dir_all(&workspace);
    }

    /// `!cmd` runs on the server, in the session's workspace — the TUI has no
    /// shell of its own, so in `--connect` / SSH mode the command lands on the
    /// machine that owns the workspace instead of the client.
    #[tokio::test]
    async fn session_shell_runs_in_the_sessions_workspace() {
        let state = test_server_state().await;
        let workspace = register_idle_session(&state, "shell-session").await;
        std::fs::write(workspace.join("a.txt"), "one\n").unwrap();

        let reply = handle_rpc_call(
            state.clone(),
            "session.shell",
            Some(serde_json::json!({
                "session_id": "shell-session",
                "command": "ls",
            })),
            rpc_event_sink(),
        )
        .await
        .unwrap();

        assert_eq!(
            reply["working_dir"],
            serde_json::json!(workspace.display().to_string()),
            "the command runs in the session's workspace: {reply}"
        );
        assert_eq!(reply["exit_code"], serde_json::json!(0));
        assert!(
            reply["output"].as_str().unwrap_or("").contains("a.txt"),
            "{reply}"
        );
        assert_eq!(reply["timed_out"], serde_json::json!(false));

        // A non-zero exit is reported, not swallowed.
        let failed = handle_rpc_call(
            state.clone(),
            "session.shell",
            Some(serde_json::json!({
                "session_id": "shell-session",
                "command": "exit 3",
            })),
            rpc_event_sink(),
        )
        .await
        .unwrap();
        assert_eq!(failed["exit_code"], serde_json::json!(3));

        // Missing arguments are clear errors.
        let error = handle_rpc_call(
            state.clone(),
            "session.shell",
            Some(serde_json::json!({"session_id": "shell-session"})),
            rpc_event_sink(),
        )
        .await
        .unwrap_err();
        assert!(error.1.contains("Missing command"), "{:?}", error.1);
        let error = handle_rpc_call(
            state.clone(),
            "session.shell",
            Some(serde_json::json!({"command": "ls"})),
            rpc_event_sink(),
        )
        .await
        .unwrap_err();
        assert!(error.1.contains("Missing session_id"), "{:?}", error.1);

        state.shutdown().await;
        let _ = std::fs::remove_dir_all(&workspace);
    }

    /// The `!` path follows the same sandbox policy as the Bash tool: a
    /// sandboxed workspace cannot be stepped outside with `!`.
    #[tokio::test]
    async fn session_shell_cannot_escape_the_sandbox() {
        let mut config = config_with_a_model();
        config.sandbox.mode = "workspace".into();
        let state = test_server_state_with(config, None).await;
        if !kkagent_tools::sandbox::workspace_sandbox_available() {
            // No workspace sandbox on this machine (e.g. Linux without
            // bubblewrap): there is nothing to confine. `mode` alone cannot
            // answer this — it is `workspace` here even on CI, where the
            // command builder is what fails.
            eprintln!("skipped: no workspace sandbox on this machine");
            state.shutdown().await;
            return;
        }
        let workspace = register_idle_session(&state, "shell-sandboxed").await;
        let outside =
            std::env::temp_dir().join(format!("kkagent-outside-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&outside).unwrap();
        let target = outside.join("escaped.txt");

        let reply = handle_rpc_call(
            state.clone(),
            "session.shell",
            Some(serde_json::json!({
                "session_id": "shell-sandboxed",
                "command": format!("echo escaped > {}", target.display()),
            })),
            rpc_event_sink(),
        )
        .await
        .unwrap();

        assert!(
            !target.exists(),
            "the sandbox must confine a `!` command: {reply}"
        );
        assert_ne!(
            reply["exit_code"],
            serde_json::json!(0),
            "writing outside the workspace must fail: {reply}"
        );

        // The same command inside the workspace still succeeds, so the
        // assertion above is about the sandbox and not a broken shell.
        let inside = format!("echo ok > {}", workspace.join("inside.txt").display());
        let reply = handle_rpc_call(
            state.clone(),
            "session.shell",
            Some(serde_json::json!({"session_id": "shell-sandboxed", "command": inside})),
            rpc_event_sink(),
        )
        .await
        .unwrap();
        assert_eq!(reply["exit_code"], serde_json::json!(0), "{reply}");
        assert!(workspace.join("inside.txt").exists(), "{reply}");

        state.shutdown().await;
        let _ = std::fs::remove_dir_all(&workspace);
        let _ = std::fs::remove_dir_all(&outside);
    }

    /// `/plan clear` must clear the plan where it lives. The plan file is what
    /// a resume reads, so clearing only the client's copy brought the plan
    /// back the next time the session was opened.
    #[tokio::test]
    async fn set_plan_mode_clear_plan_deletes_the_stored_plan() {
        let state = test_server_state().await;
        let workspace = register_idle_session(&state, "plan-clear").await;

        // Enter plan mode and write a plan file, as the agent would.
        handle_rpc_call(
            state.clone(),
            "session.set_plan_mode",
            Some(serde_json::json!({"session_id": "plan-clear", "enabled": true})),
            rpc_event_sink(),
        )
        .await
        .unwrap();
        let plan_path = {
            let mut sessions = state.sessions.lock().await;
            let session = sessions.get_mut("plan-clear").expect("session");
            session.plan_mode = true;
            std::fs::create_dir_all(session.plan_file_path.parent().unwrap()).unwrap();
            std::fs::write(&session.plan_file_path, "# Plan\n\nstep one\n").unwrap();
            session.plan_file_path.clone()
        };
        assert!(
            plan_path.is_file(),
            "plan file written at {}",
            plan_path.display()
        );

        // Leaving plan mode without clearing keeps the plan on disk.
        handle_rpc_call(
            state.clone(),
            "session.set_plan_mode",
            Some(serde_json::json!({"session_id": "plan-clear", "enabled": false})),
            rpc_event_sink(),
        )
        .await
        .unwrap();
        assert!(
            plan_path.is_file(),
            "a plain mode change must not delete the plan"
        );

        // `/plan clear` deletes it, and a resume sees no plan afterwards.
        handle_rpc_call(
            state.clone(),
            "session.set_plan_mode",
            Some(serde_json::json!({
                "session_id": "plan-clear", "enabled": false, "clear_plan": true
            })),
            rpc_event_sink(),
        )
        .await
        .unwrap();
        assert!(!plan_path.is_file(), "the plan file must be gone");
        let persisted = kkagent_core::session::load_persisted_plan_state("plan-clear", &workspace);
        assert!(
            persisted.content.is_none(),
            "a resume must not resurrect the plan: {persisted:?}"
        );

        // Clearing a session with no plan is a no-op, not an error.
        handle_rpc_call(
            state.clone(),
            "session.set_plan_mode",
            Some(serde_json::json!({
                "session_id": "plan-clear", "enabled": false, "clear_plan": true
            })),
            rpc_event_sink(),
        )
        .await
        .unwrap();

        state.shutdown().await;
        let _ = std::fs::remove_dir_all(&workspace);
    }

    /// A `workspace.trust` record is normalised on the way in: every granted
    /// path must exist and be canonical, and a denied global-config grant
    /// leaves no approved paths behind for the sandbox to honour.
    #[tokio::test]
    async fn workspace_trust_record_is_normalised_before_it_is_applied() {
        let state = test_server_state_with(config_with_a_model(), None).await;
        let workspace =
            std::env::temp_dir().join(format!("kkagent-trust-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&workspace).unwrap();
        let canonical = std::fs::canonicalize(&workspace).unwrap();

        // Trust the workspace but deny global Git config; the stale granted
        // paths in the payload must not survive.
        let mut record = kkagent_config::WorkspaceTrust::new(&workspace);
        record.global_git_config_allowed = Some(false);
        record.global_git_config_roots = vec!["/definitely/not/here".into()];
        record.global_git_config_paths = vec!["/also/not/here".into()];
        record.global_git_risks = vec!["external commands".into()];
        handle_rpc_call(
            state.clone(),
            "workspace.trust",
            Some(serde_json::to_value(&record).unwrap()),
            rpc_event_sink(),
        )
        .await
        .unwrap();

        let applied = state
            .workspace_trust_for(&canonical)
            .expect("the record was applied");
        assert_eq!(
            applied.workspace,
            canonical.to_string_lossy(),
            "the workspace path is canonical, not as sent"
        );
        assert_eq!(applied.global_git_config_allowed, Some(false));
        assert!(applied.global_git_config_roots.is_empty(), "{applied:?}");
        assert!(applied.global_git_config_paths.is_empty(), "{applied:?}");
        assert!(applied.global_git_risks.is_empty(), "{applied:?}");

        // A workspace path that does not exist is refused, not silently kept.
        let mut bogus = kkagent_config::WorkspaceTrust::new(&workspace.join("missing"));
        bogus.workspace = workspace.join("missing").display().to_string();
        let error = handle_rpc_call(
            state.clone(),
            "workspace.trust",
            Some(serde_json::to_value(&bogus).unwrap()),
            rpc_event_sink(),
        )
        .await
        .unwrap_err();
        assert!(error.1.contains("cannot resolve"), "{:?}", error.1);

        state.shutdown().await;
        let _ = std::fs::remove_dir_all(&workspace);
    }

    /// The local startup review is the other writer of the trust store, so it
    /// must normalise the record the same way the `workspace.trust` RPC does:
    /// what lands on disk is what the sandbox and the Git badge will read.
    #[test]
    fn the_local_review_stores_a_canonical_record() {
        let root =
            std::env::temp_dir().join(format!("kkagent-trust-local-{}", uuid::Uuid::new_v4()));
        let workspace = root.join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let canonical = std::fs::canonicalize(&workspace).unwrap();
        // `ws/.` resolves to `ws`; using the unresolved spelling as the
        // inherited record's key is what makes the normalisation observable on
        // every platform (no symlink privilege needed).
        let unresolved = workspace.join(".");
        assert_ne!(
            unresolved.to_string_lossy(),
            canonical.to_string_lossy(),
            "this test needs a spelling that differs from the canonical path"
        );
        let config_path = root.join("config.toml");

        // An inherited record answers both questions up front, so the review
        // needs no terminal prompt.
        let mut config = AppConfig::default();
        let mut inherited = kkagent_config::WorkspaceTrust::new(&unresolved);
        inherited.git_metadata_allowed = Some(false);
        inherited.global_git_config_allowed = Some(false);
        config.workspace_trust.upsert(inherited);

        let record = ensure_workspace_trust(&mut config, &config_path, &workspace, false)
            .expect("the review succeeds without prompting");

        assert_eq!(record.workspace, canonical.to_string_lossy());
        assert_eq!(record.git_metadata_allowed, Some(false));
        assert_eq!(record.global_git_config_allowed, Some(false));
        let stored = kkagent_config::WorkspaceTrustStore::load(&config_path).unwrap();
        assert_eq!(
            stored
                .exact(&workspace)
                .expect("the record was persisted")
                .workspace,
            canonical.to_string_lossy(),
            "the file on disk carries the canonical path too"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A pasted clipboard image is stored by the server, in the workspace —
    /// the TUI used to write `<workspace>/.kkagent/attachments/*.png` itself,
    /// which in `--connect` / SSH mode put the file on the client machine
    /// where the agent could not read it.
    #[tokio::test]
    async fn workspace_save_attachment_writes_into_the_workspace() {
        let state = test_server_state_with(config_with_a_model(), None).await;
        let workspace =
            std::env::temp_dir().join(format!("kkagent-attach-rpc-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&workspace).unwrap();
        // 1x1 PNG.
        let png: &[u8] = &[
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00,
            0x00, 0x90, 0x77, 0x53, 0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x08,
            0xD7, 0x63, 0xF8, 0xCF, 0xC0, 0x00, 0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xDD, 0x8D,
            0xB0, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
        ];
        use base64::Engine as _;
        let data = base64::engine::general_purpose::STANDARD.encode(png);

        let reply = handle_rpc_call(
            state.clone(),
            "workspace.save_attachment",
            Some(serde_json::json!({
                "workspace": workspace.display().to_string(),
                "data": data,
            })),
            rpc_event_sink(),
        )
        .await
        .unwrap();

        let path = reply["path"].as_str().expect("path");
        assert!(path.starts_with(".kkagent/attachments/"), "{path}");
        assert!(
            workspace.join(path).is_file(),
            "the attachment lands in the workspace the server owns"
        );

        // A payload that is not an image is refused, and leaves nothing behind.
        let error = handle_rpc_call(
            state.clone(),
            "workspace.save_attachment",
            Some(serde_json::json!({
                "workspace": workspace.display().to_string(),
                "data": base64::engine::general_purpose::STANDARD.encode(b"not an image"),
            })),
            rpc_event_sink(),
        )
        .await
        .unwrap_err();
        assert!(error.1.contains("not a supported image"), "{error:?}");

        state.shutdown().await;
        let _ = std::fs::remove_dir_all(&workspace);
        let _ = std::fs::remove_dir_all(state.config_path.parent().unwrap());
    }

    /// `@` path completion runs on the server, under the same guards as every
    /// other file read: no `../` escape and no credentials in the menu.
    #[tokio::test]
    async fn files_complete_guards_the_candidate_list() {
        let workspace =
            std::env::temp_dir().join(format!("kkagent-complete-rpc-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(workspace.join("src")).unwrap();
        std::fs::write(workspace.join("src/lib.rs"), "x").unwrap();
        std::fs::write(workspace.join(".env"), "SECRET=1").unwrap();
        std::fs::write(workspace.join("README.md"), "x").unwrap();
        // A workspace is only served once the server trusts it, so the test
        // config has to grant it (the default config trusts the server's own
        // directory only).
        let mut config = config_with_a_model();
        config.trusted_workspaces = vec![workspace.display().to_string()];
        let state = test_server_state_with(config, None).await;
        let request = |query: &str, smart: bool| {
            let state = state.clone();
            let workspace = workspace.display().to_string();
            let query = query.to_string();
            async move {
                handle_rpc_call(
                    state,
                    "files.complete",
                    Some(serde_json::json!({
                        "workspace": workspace, "query": query, "smart": smart
                    })),
                    rpc_event_sink(),
                )
                .await
            }
        };

        let top = request("", false).await.unwrap();
        let items = top["items"].as_array().cloned().unwrap_or_default();
        assert!(
            items
                .iter()
                .any(|i| i["insert"] == serde_json::json!("src/")),
            "{top}"
        );
        assert!(
            items
                .iter()
                .any(|i| i["insert"] == serde_json::json!("README.md")),
            "{top}"
        );
        // One level only: nested files wait for the user to type `/`.
        assert!(
            !items
                .iter()
                .any(|i| i["insert"].as_str().unwrap_or("").contains("lib.rs")),
            "{top}"
        );

        // Credentials never reach the menu, in either mode.
        let dot = request(".", false).await.unwrap();
        assert!(
            !dot["items"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .iter()
                .any(|i| i["insert"] == serde_json::json!(".env")),
            "{dot}"
        );
        let smart = request("env", true).await.unwrap();
        assert!(
            !smart["items"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .iter()
                .any(|i| i["insert"] == serde_json::json!(".env")),
            "{smart}"
        );

        // A `../` query must not list anything outside the workspace.
        let escape = request("../", false).await.unwrap();
        assert_eq!(escape["items"], serde_json::json!([]), "{escape}");

        // No workspace argument is a clear error.
        let error = handle_rpc_call(
            state.clone(),
            "files.complete",
            Some(serde_json::json!({ "query": "" })),
            rpc_event_sink(),
        )
        .await
        .unwrap_err();
        assert!(error.1.contains("Missing workspace"), "{:?}", error.1);

        // A directory the server does not trust is not walked, even when the
        // caller names it as the workspace.
        let untrusted = std::env::temp_dir().join(format!(
            "kkagent-complete-untrusted-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&untrusted).unwrap();
        std::fs::write(untrusted.join("leak.txt"), "x").unwrap();
        let error = handle_rpc_call(
            state.clone(),
            "files.complete",
            Some(serde_json::json!({
                "workspace": untrusted.display().to_string(), "query": ""
            })),
            rpc_event_sink(),
        )
        .await
        .unwrap_err();
        assert!(
            error.1.contains("not in trusted_workspaces"),
            "{:?}",
            error.1
        );
        // A path that is not a directory is refused as invalid input.
        let error = handle_rpc_call(
            state.clone(),
            "files.complete",
            Some(serde_json::json!({
                "workspace": untrusted.join("leak.txt").display().to_string(), "query": ""
            })),
            rpc_event_sink(),
        )
        .await
        .unwrap_err();
        assert!(error.1.contains("Not a directory"), "{:?}", error.1);

        state.shutdown().await;
        let _ = std::fs::remove_dir_all(&workspace);
        let _ = std::fs::remove_dir_all(&untrusted);
    }

    /// `/context` reports which instruction file a session injects. Both sides
    /// read the shared candidate table, so a blank `AGENTS.md` must not look
    /// effective while the session actually injects `CLAUDE.md`.
    #[tokio::test]
    async fn workspace_instructions_report_the_file_a_session_injects() {
        let state = test_server_state_with(config_with_a_model(), None).await;
        let workspace =
            std::env::temp_dir().join(format!("kkagent-instr-rpc-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&workspace).unwrap();
        let request = |workspace: &std::path::Path| {
            let state = state.clone();
            let workspace = workspace.display().to_string();
            async move {
                handle_rpc_call(
                    state,
                    "workspace.instructions",
                    Some(serde_json::json!({"workspace": workspace})),
                    rpc_event_sink(),
                )
                .await
            }
        };

        // Empty workspace: enabled, no candidates at all.
        let empty = request(&workspace).await.unwrap();
        assert_eq!(empty["enabled"], serde_json::json!(true));
        assert_eq!(empty["files"], serde_json::json!([]));
        assert!(kkagent_config::load_workspace_instruction(&workspace).is_none());

        // A whitespace-only AGENTS.md is skipped, so CLAUDE.md is effective —
        // exactly what the session runtime injects.
        std::fs::write(workspace.join("AGENTS.md"), "  \n").unwrap();
        std::fs::write(workspace.join("CLAUDE.md"), "claude rules").unwrap();
        let files = request(&workspace).await.unwrap()["files"].clone();
        assert_eq!(files[0]["name"], serde_json::json!("AGENTS.md"));
        assert_eq!(files[0]["empty"], serde_json::json!(true));
        assert_eq!(files[0]["effective"], serde_json::json!(false));
        assert_eq!(files[1]["name"], serde_json::json!("CLAUDE.md"));
        assert_eq!(files[1]["effective"], serde_json::json!(true));
        assert_eq!(
            kkagent_config::load_workspace_instruction(&workspace)
                .expect("injected file")
                .source
                .name,
            "CLAUDE.md"
        );

        // No workspace argument is a clear error, not an empty list.
        let error = handle_rpc_call(
            state.clone(),
            "workspace.instructions",
            None,
            rpc_event_sink(),
        )
        .await
        .unwrap_err();
        assert!(error.1.contains("Missing workspace"), "{:?}", error.1);

        state.shutdown().await;
        let _ = std::fs::remove_dir_all(&workspace);
    }

    #[tokio::test]
    async fn session_set_thinking_checks_the_models_supported_efforts() {
        let mut config = config_with_a_model();
        let model = config.models.get_mut("test/model").expect("model");
        model.support_efforts = vec!["low".into(), "high".into()];
        let state = test_server_state_with(config, None).await;
        let workspace = register_session(&state, "effort-support", "test/model").await;

        let set = |effort: serde_json::Value| {
            let state = state.clone();
            async move {
                handle_rpc_call(
                    state,
                    "session.set_thinking",
                    Some(serde_json::json!({
                        "session_id": "effort-support", "effort": effort
                    })),
                    rpc_event_sink(),
                )
                .await
            }
        };

        // A supported level goes through.
        set(serde_json::json!("high")).await.unwrap();
        // One the model does not declare is refused, and names what it takes.
        let error = set(serde_json::json!("max")).await.unwrap_err();
        assert!(
            error.1.contains("does not support effort 'max'"),
            "{}",
            error.1
        );
        assert!(error.1.contains("low, high"), "{}", error.1);
        // `off` is not a level and is never refused by support_efforts.
        set(serde_json::json!("off")).await.unwrap();

        state.shutdown().await;
        let _ = std::fs::remove_dir_all(&workspace);
    }

    /// `session.set_model` tells the client when the new primary equals the
    /// global fallback, so the UI can ask for a policy instead of guessing
    /// from its own config copy.
    #[tokio::test]
    async fn session_set_model_reports_a_global_fallback_conflict() {
        let mut config = config_with_a_model();
        config.fallback_model = Some("backup".into());
        config.models.insert(
            "backup".into(),
            serde_json::from_value(serde_json::json!({
                "provider": "test", "model": "backup-model",
            }))
            .unwrap(),
        );
        let state = test_server_state_with(config, None).await;
        let workspace = register_session(&state, "fallback-conflict", "test/model").await;

        let switch = |model: &'static str| {
            let state = state.clone();
            async move {
                handle_rpc_call(
                    state,
                    "session.set_model",
                    Some(serde_json::json!({
                        "session_id": "fallback-conflict", "model": model
                    })),
                    rpc_event_sink(),
                )
                .await
                .unwrap()
            }
        };

        assert_eq!(switch("test/model").await["fallback_conflict"], false);
        assert_eq!(
            switch("backup").await["fallback_conflict"],
            true,
            "the primary now equals the global fallback"
        );

        state.shutdown().await;
        let _ = std::fs::remove_dir_all(&workspace);
    }

    /// The capability precheck is shared with the TUI through
    /// `ModelCapability::precheck`, so the server has to run it too — the docs
    /// already said it did, but only the TUI evaluated it, so an HTTP / web-UI
    /// client switched to a model without tools (or with a tiny window)
    /// silently.
    #[tokio::test]
    async fn session_set_model_reports_the_capability_precheck() {
        let mut config = config_with_a_model();
        config.models.insert(
            "no-tools".into(),
            serde_json::from_value(serde_json::json!({
                "provider": "test",
                "model": "no-tools-model",
                "capabilities": ["no_tools"],
            }))
            .unwrap(),
        );
        let state = test_server_state_with(config, None).await;
        let workspace = register_session(&state, "precheck", "test/model").await;
        let switch = |model: &'static str| {
            let state = state.clone();
            async move {
                handle_rpc_call(
                    state,
                    "session.set_model",
                    Some(serde_json::json!({ "session_id": "precheck", "model": model })),
                    rpc_event_sink(),
                )
                .await
                .unwrap()
            }
        };

        let reply = switch("no-tools").await;
        let issues = reply["precheck"]
            .as_array()
            .expect("the reply carries the precheck");
        assert!(
            issues
                .iter()
                .any(|issue| issue.as_str().unwrap_or_default().contains("tool")),
            "a model without tool support must be reported: {issues:?}"
        );

        // A capable model reports nothing, so the client shows no note.
        let reply = switch("test/model").await;
        assert!(
            reply["precheck"].as_array().is_some_and(|a| a.is_empty()),
            "no issues to report: {reply}"
        );
        // The reply sizes the client's context ring from the model switched to:
        // `config_with_a_model` declares 128000 for `test/model`.
        assert_eq!(reply["context_window"], 128_000, "{reply}");

        state.shutdown().await;
        let _ = std::fs::remove_dir_all(&workspace);
    }

    /// The broadcast the client that made the call also receives: `off` and
    /// "cleared" must not collapse into the same payload, or `/effort off`
    /// would immediately be undone in the client's own state.
    #[tokio::test]
    async fn session_set_thinking_broadcasts_off_and_default_distinctly() {
        let state = test_server_state_with(config_with_a_model(), None).await;
        let workspace = register_session(&state, "thinking-broadcast", "test/model").await;
        let broadcast_for = |effort: serde_json::Value| {
            let state = state.clone();
            async move {
                let (tx, mut rx) = mpsc::channel(16);
                handle_rpc_call(
                    state,
                    "session.set_thinking",
                    Some(serde_json::json!({
                        "session_id": "thinking-broadcast", "effort": effort
                    })),
                    tx,
                )
                .await
                .unwrap();
                let frame = rx.try_recv().expect("a SessionConfigChanged broadcast");
                match frame {
                    Frame::Event { data, .. } => data["thinking"].clone(),
                    other => panic!("unexpected frame: {other:?}"),
                }
            }
        };

        assert_eq!(broadcast_for(serde_json::json!("max")).await, "max");
        assert_eq!(broadcast_for(serde_json::json!("off")).await, "off");
        assert_eq!(broadcast_for(serde_json::Value::Null).await, "default");

        state.shutdown().await;
        let _ = std::fs::remove_dir_all(workspace);
    }

    /// The client shows the effort the server resolved, so the RPC response and
    /// the broadcast both carry it — a client must never re-derive the level
    /// from its own config copy.
    #[tokio::test]
    async fn session_set_thinking_reports_the_resolved_effort() {
        let state = test_server_state_with(config_with_a_model(), None).await;
        let workspace = register_session(&state, "thinking-effort", "test/model").await;
        let set = |effort: serde_json::Value| {
            let state = state.clone();
            async move {
                let (tx, mut rx) = mpsc::channel(16);
                let response = handle_rpc_call(
                    state,
                    "session.set_thinking",
                    Some(serde_json::json!({
                        "session_id": "thinking-effort", "effort": effort
                    })),
                    tx,
                )
                .await
                .unwrap();
                let frame = rx.try_recv().expect("a SessionConfigChanged broadcast");
                let broadcast = match frame {
                    Frame::Event { data, .. } => data["thinking_effort"].clone(),
                    other => panic!("unexpected frame: {other:?}"),
                };
                (response, broadcast)
            }
        };

        // A level the session asked for is echoed back on both channels.
        let (response, broadcast) = set(serde_json::json!("max")).await;
        assert_eq!(response["thinking_effort"], "max");
        assert_eq!(broadcast, "max");

        // `/effort off` resolves to no effort at all: the event spells that out
        // as `"off"` so a client can tell it apart from an event that simply
        // does not touch thinking (those omit the field).
        let (response, broadcast) = set(serde_json::json!("off")).await;
        assert!(response["thinking_effort"].is_null(), "{response}");
        assert_eq!(broadcast, "off");

        state.shutdown().await;
        let _ = std::fs::remove_dir_all(workspace);
    }

    #[tokio::test]
    async fn http_models_list_the_acp_agents_of_enabled_plugins() {
        let plugins_dir = acp_plugins_dir();
        let state = test_server_state_with(config_with_a_model(), Some(plugins_dir.clone())).await;
        let backend = AgentHttpBackend {
            state: state.clone(),
        };
        let listed = kkagent_rpc::HttpBackend::list_models(&backend).await;
        let models = listed["models"].as_array().unwrap();

        let acp: Vec<_> = models.iter().filter(|m| m["kind"] == "acp").collect();
        assert_eq!(acp.len(), 1, "{models:?}");
        assert_eq!(acp[0]["alias"], "acp:acp-plug.stub");
        assert_eq!(acp[0]["id"], "acp:acp-plug.stub");
        assert_eq!(acp[0]["provider"], "acp");
        assert_eq!(acp[0]["description"], "Stub ACP agent");
        // Configured models are still listed, the internal subagent is not.
        assert!(models.iter().any(|m| m["alias"] == "test/model"));
        assert!(!models
            .iter()
            .any(|m| m["alias"].as_str().is_some_and(|a| a.contains("inner"))));

        state.shutdown().await;
        let _ = std::fs::remove_dir_all(plugins_dir);
    }

    #[tokio::test]
    async fn undoing_an_acp_turn_reports_that_the_agents_file_edits_stay() {
        let state = test_server_state().await;
        let workspace = register_session(&state, "acp-undo", "acp:acp-plug.stub").await;
        {
            let text = |role: &str, text: String| ChatMessage {
                role: role.into(),
                content: vec![ChatContent::Text { text }],
                tools: None,
            };
            let mut sessions = state.sessions.lock().await;
            let session = sessions.get_mut("acp-undo").unwrap();
            // What an ACP turn leaves behind: prompt, reply, activity summary.
            session
                .messages
                .push(text("user", "rename the module".into()));
            session.begin_turn();
            session.messages.push(text("assistant", "done".into()));
            session.messages.push(text(
                "user",
                kkagent_core::acp_backend::format_activity_summary(
                    "acp-plug.stub",
                    "stub",
                    &[kkagent_core::acp_backend::ToolActivity {
                        kind: "edit".into(),
                        title: "Edit lib.rs".into(),
                        status: "completed".into(),
                        locations: vec!["lib.rs".into()],
                    }],
                )
                .unwrap(),
            ));
            session.commit_turn();
        }

        let response = handle_rpc_call(
            state.clone(),
            "session.undo",
            Some(serde_json::json!({"session_id": "acp-undo", "count": 1})),
            rpc_event_sink(),
        )
        .await
        .unwrap();
        assert_eq!(response["undone"], 1);
        let warnings = response["warnings"].as_array().expect("warnings");
        assert_eq!(warnings.len(), 1, "{response}");
        let warning = warnings[0].as_str().unwrap();
        assert!(
            warning.contains("'stub'") && warning.contains("git"),
            "{warning}"
        );

        // An ordinary session reports nothing (the key is omitted entirely).
        register_session(&state, "plain-undo", "test/model").await;
        {
            let mut sessions = state.sessions.lock().await;
            let session = sessions.get_mut("plain-undo").unwrap();
            session.add_user_message("hello".into());
            session.begin_turn();
            session.messages.push(ChatMessage {
                role: "assistant".into(),
                content: vec![ChatContent::Text { text: "hi".into() }],
                tools: None,
            });
            session.commit_turn();
        }
        let response = handle_rpc_call(
            state.clone(),
            "session.undo",
            Some(serde_json::json!({"session_id": "plain-undo", "count": 1})),
            rpc_event_sink(),
        )
        .await
        .unwrap();
        assert_eq!(response["undone"], 1);
        assert!(response.get("warnings").is_none(), "{response}");

        state.shutdown().await;
        let _ = std::fs::remove_dir_all(workspace);
    }

    /// Undo reports the files its checkpoints actually put back, so a client
    /// never has to guess from tool names. Paths stay workspace-relative.
    #[tokio::test]
    async fn undo_reports_the_files_it_restored_workspace_relative() {
        let state = test_server_state().await;
        let workspace = register_session(&state, "restore-report", "test/model").await;
        let file = workspace.join("src/lib.rs");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "before\n").unwrap();
        {
            let mut sessions = state.sessions.lock().await;
            let session = sessions.get_mut("restore-report").unwrap();
            session.add_user_message("edit the module".into());
            session.begin_turn();
            session.record_pre_change(file.clone()).await;
            session.messages.push(ChatMessage {
                role: "assistant".into(),
                content: vec![ChatContent::Text {
                    text: "done".into(),
                }],
                tools: None,
            });
            session.commit_turn();
        }
        std::fs::write(&file, "after\n").unwrap();

        let response = handle_rpc_call(
            state.clone(),
            "session.undo",
            Some(serde_json::json!({"session_id": "restore-report", "count": 1})),
            rpc_event_sink(),
        )
        .await
        .unwrap();
        assert_eq!(response["undone"], 1, "{response}");
        assert_eq!(
            response["restored_files"],
            serde_json::json!(["src/lib.rs"]),
            "{response}"
        );
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "before\n");

        // Nothing left to undo: no restore claim either.
        state.shutdown().await;
        let _ = std::fs::remove_dir_all(workspace);
    }

    /// `/timeline` reads its numbers from one place: the server counts turns,
    /// tools, errors and tokens over the same transcript every client gets.
    #[tokio::test]
    async fn sessions_timeline_summarizes_turns_tools_and_tokens() {
        let state = test_server_state().await;
        let workspace = register_session(&state, "timeline-summary", "test/model").await;
        {
            let mut sessions = state.sessions.lock().await;
            let session = sessions.get_mut("timeline-summary").unwrap();
            session.add_user_message("run the tests".into());
            session.begin_turn();
            session.messages.push(ChatMessage {
                role: "assistant".into(),
                content: vec![
                    ChatContent::ToolUse {
                        id: "call-1".into(),
                        name: "Bash".into(),
                        input: serde_json::json!({"command": "cargo test"}),
                    },
                    ChatContent::ToolUse {
                        id: "call-2".into(),
                        name: "Read".into(),
                        input: serde_json::json!({"path": "src/lib.rs"}),
                    },
                ],
                tools: None,
            });
            session.messages.push(ChatMessage {
                role: "user".into(),
                content: vec![
                    ChatContent::ToolResult {
                        tool_use_id: "call-1".into(),
                        content: "boom".into(),
                        is_error: true,
                    },
                    ChatContent::ToolResult {
                        tool_use_id: "call-2".into(),
                        content: "fn main() {}".into(),
                        is_error: false,
                    },
                ],
                tools: None,
            });
            session.commit_turn();
        }

        let response = handle_rpc_call(
            state.clone(),
            "sessions.timeline",
            Some(serde_json::json!({"session_id": "timeline-summary"})),
            rpc_event_sink(),
        )
        .await
        .unwrap();
        let summary = &response["summary"];
        assert_eq!(summary["turns"], 1, "{response}");
        assert_eq!(summary["tool_calls"], 2, "{response}");
        assert_eq!(summary["tool_errors"], 1, "{response}");
        assert_eq!(
            summary["running_tools"],
            serde_json::json!([]),
            "{response}"
        );
        assert!(summary["approx_tokens"].as_u64().unwrap() > 0, "{response}");
        assert_eq!(response["format"], "timeline/v1");

        state.shutdown().await;
        let _ = std::fs::remove_dir_all(workspace);
    }

    /// The footer's background chip is push-only: a job starting and a job
    /// finishing each produce a `background.tasks` snapshot, so the client
    /// never polls and never needs a dismiss message.
    #[tokio::test]
    async fn background_tasks_are_pushed_on_start_and_finish() {
        let state = test_server_state().await;
        let session_id = "background-push";
        let workspace = register_idle_session(&state, session_id).await;
        let (tx, mut rx) = mpsc::channel(16);
        state.register_rpc_event_subscriber(tx);

        let bash = kkagent_tools::builtin::BashTool::new(
            state.bash_shells.clone(),
            kkagent_tools::builtin::BashOptions::default(),
        );
        let ctx = kkagent_tools::ToolContext {
            working_dir: workspace.clone(),
            session_id: session_id.into(),
            turn_id: "turn".into(),
            plan_file_path: None,
            image: kkagent_config::ImageConfig::default(),
            tool_call_id: None,
            interrupted: None,
            tools_config: kkagent_config::ToolsConfig::default(),
            model_alias: None,
            steer_signal: None,
        };
        let started = kkagent_tools::Tool::execute(
            &bash,
            serde_json::json!({
                "command": "sleep 30",
                "description": "short background job",
                "run_in_background": true,
            }),
            &ctx,
        )
        .await
        .expect("background start");
        assert!(!started.is_error, "{}", started.content);

        // First snapshot: the job the footer chip is meant to name.
        let started_frame = next_background_tasks_frame(&mut rx).await;
        assert_eq!(started_frame["session_id"], serde_json::json!(session_id));
        let processes = started_frame["processes"].as_array().expect("processes");
        assert_eq!(processes.len(), 1, "{started_frame}");
        assert_eq!(
            processes[0]["description"],
            serde_json::json!("short background job")
        );
        let task_id = processes[0]["task_id"]
            .as_str()
            .expect("task_id")
            .to_string();
        let start_seq = started_frame["seq"].as_u64().expect("start seq");

        // Explicitly stop the controlled job instead of racing `echo hi`.
        state.bash_shells.stop(&task_id).await;

        // The job exits: the next snapshot simply omits it, which is what
        // makes the chip disappear without a dismiss call, and carries a
        // strictly newer sequence number.
        let finished_frame = next_background_tasks_frame(&mut rx).await;
        assert_eq!(
            finished_frame["processes"],
            serde_json::json!([]),
            "{finished_frame}"
        );
        let finish_seq = finished_frame["seq"].as_u64().expect("finish seq");
        assert!(
            finish_seq > start_seq,
            "finish seq {finish_seq} must be greater than start seq {start_seq}"
        );

        state.shutdown().await;
        let _ = std::fs::remove_dir_all(workspace);
    }

    /// The change hook must not keep the server alive on its own.
    ///
    /// The hook is stored inside `state.bash_shells`, so capturing a strong
    /// `Arc<ServerState>` in it closed the cycle `ServerState → bash_shells →
    /// change_hook → ServerState`: even after every external holder let go —
    /// and after `shutdown()` aborted the tasks the state spawned — the server
    /// stayed in memory. A process that starts and stops servers (integration
    /// tests, embedded hosts) leaked one per instance.
    #[tokio::test]
    async fn the_background_tasks_hook_does_not_keep_the_server_alive() {
        let state = test_server_state().await;
        let weak = Arc::downgrade(&state);
        // Prove the hook is really installed: it is what pushes this frame.
        let (tx, mut rx) = mpsc::channel(16);
        state.register_rpc_event_subscriber(tx);
        state.publish_background_tasks("any-session").await;
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
                .await
                .is_ok(),
            "the background.tasks path must still work"
        );

        state.shutdown().await;
        drop(state);
        // `shutdown` only aborts the spawned tasks; cancellation lands on their
        // next poll, so give the runtime a chance to drop them.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while weak.upgrade().is_some() && std::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(
            weak.upgrade().is_none(),
            "nothing the server installed may keep it alive after shutdown"
        );
    }

    /// Next `background.tasks` frame, skipping the other events a run emits.
    async fn next_background_tasks_frame(rx: &mut mpsc::Receiver<Frame>) -> serde_json::Value {
        let deadline = std::time::Duration::from_secs(5);
        let waiting = async {
            loop {
                let frame = rx.recv().await.expect("frame");
                if let Frame::Event { event, data, .. } = frame {
                    if event == "background.tasks" {
                        return data;
                    }
                }
            }
        };
        tokio::time::timeout(deadline, waiting)
            .await
            .expect("a background.tasks snapshot should be pushed")
    }

    /// Readiness is pushed, not polled: a subscriber attached when the manager
    /// flips to initialized receives an `mcp.status` snapshot without asking.
    #[tokio::test]
    async fn mcp_readiness_is_pushed_when_initialization_flips() {
        let state = test_server_state_with(config_with_a_model(), None).await;
        let (tx, mut rx) = mpsc::channel(16);
        state.register_rpc_event_subscriber(tx);

        // `publish_mcp_status` is what the readiness listener calls; assert it
        // lands on an attached client as an `mcp.status` frame.
        state.publish_mcp_status().await;

        let frame = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
            .await
            .expect("mcp.status should be pushed")
            .expect("frame");
        let Frame::Event { event, data, .. } = frame else {
            panic!("expected an event frame");
        };
        assert_eq!(event, "mcp.status");
        assert!(data.get("initialized").is_some(), "{data}");
        assert!(data.get("configured").is_some(), "{data}");

        state.shutdown().await;
        let _ = std::fs::remove_dir_all(state.config_path.parent().unwrap());
    }

    pub(crate) fn rpc_event_sink() -> mpsc::Sender<Frame> {
        let (tx, _rx) = mpsc::channel(16);
        tx
    }

    #[test]
    fn session_list_item_falls_back_to_transcript_title() {
        let summary = kkagent_core::session::store::SessionSummary {
            id: "title-fallback".into(),
            session_dir: "/tmp/title-fallback".into(),
            work_dir: "/tmp".into(),
            title: None,
            is_custom_title: false,
            archived: false,
            last_prompt: Some("first prompt".into()),
            first_prompt: Some("first prompt".into()),
            created_at: 0,
            updated_at: 0,
            forked_from: None,
        };
        let record = kkagent_core::transcript::SessionRecord {
            session_id: "title-fallback".into(),
            title: Some("Generated title".into()),
            model: "model".into(),
            fallback_model: None,
            working_dir: "/tmp".into(),
            created_at: "1970-01-01T00:00:00Z".into(),
            updated_at: "1970-01-01T00:00:00Z".into(),
            message_count: 1,
            is_archived: false,
            parent_session_id: None,
        };

        let item = http_session_list_item(summary, Some(&record));
        assert_eq!(item["title"], "Generated title");
    }

    #[test]
    fn http_message_starts_fresh_turn_after_interrupt() {
        let mut session = Session::new(
            "http-after-interrupt".into(),
            std::env::temp_dir(),
            PermissionMode::Manual,
            "old-model".into(),
        );
        session.request_interrupt();
        assert!(session.is_interrupted());

        let message_count =
            prepare_http_user_message(&mut session, "continue with the newly selected model", &[])
                .expect("the next HTTP message should be accepted");

        assert!(!session.is_interrupted());
        assert_eq!(message_count, 1);
        assert_eq!(session.messages.len(), 1);
    }

    #[tokio::test]
    async fn tool_result_drops_the_timed_out_pending_approval() {
        let state = test_server_state().await;
        let request = |approval_id: &str, tool_call_id: &str| kkagent_protocol::ApprovalRequest {
            approval_id: approval_id.into(),
            session_id: "plan-session".into(),
            tool_call_id: tool_call_id.into(),
            tool_name: "ExitPlanMode".into(),
            action: "Ready to build with this plan?".into(),
            tool_input_display: None,
            created_at: chrono::Utc::now(),
        };
        let tool_result = |tool_call_id: &str| AgentEvent::ToolResult {
            session_id: "plan-session".into(),
            tool_call_id: tool_call_id.into(),
            tool_name: "ExitPlanMode".into(),
            output: "User rejected the plan. Feedback:\n\napproval timed out after 900 seconds"
                .into(),
            is_error: false,
            changes: Vec::new(),
        };

        state
            .remember_pending_tool_approval(request("approval-1", "call-1"))
            .await;
        // A result for an unrelated tool call must not touch the live prompt.
        state
            .note_agent_event_for_resume(&tool_result("other-call"))
            .await;
        assert!(state
            .pending_tool_approval_for_session("plan-session")
            .await
            .is_some());

        // The waiter timed out and the tool produced its result: nobody is
        // waiting on `approval-1` any more, so a reattaching client must not
        // be handed it again.
        state
            .note_agent_event_for_resume(&tool_result("call-1"))
            .await;
        assert!(state
            .pending_tool_approval_for_session("plan-session")
            .await
            .is_none());

        // The model resubmits the plan: the new approval is remembered and a
        // late response to the expired one is rejected as stale.
        state
            .remember_pending_tool_approval(request("approval-2", "call-2"))
            .await;
        let error = handle_rpc_call(
            state.clone(),
            "approval.respond",
            Some(serde_json::json!({
                "session_id": "plan-session",
                "approval_id": "approval-1",
                "decision": "approved"
            })),
            rpc_event_sink(),
        )
        .await
        .expect_err("the expired approval must be rejected");
        assert!(kkagent_protocol::is_stale_approval_error(&error.1));
        assert_eq!(
            state
                .pending_tool_approval_for_session("plan-session")
                .await
                .map(|request| request.approval_id),
            Some("approval-2".to_string())
        );
        state.shutdown().await;
    }

    #[tokio::test]
    async fn approval_response_requires_the_matching_pending_request() {
        let state = test_server_state().await;
        let params = serde_json::json!({
            "session_id": "approval-session",
            "approval_id": "approval-1",
            "decision": "approved"
        });

        let error = handle_rpc_call(
            state.clone(),
            "approval.respond",
            Some(params.clone()),
            rpc_event_sink(),
        )
        .await
        .expect_err("an orphaned approval response must be rejected");
        assert_eq!(error.0, -32000);
        assert!(error.1.contains("expired"));

        let (approval_tx, mut approval_rx) = mpsc::channel(1);
        state
            .approval_txs
            .lock()
            .await
            .insert("approval-session".into(), approval_tx);
        state
            .remember_pending_tool_approval(kkagent_protocol::ApprovalRequest {
                approval_id: "approval-1".into(),
                session_id: "approval-session".into(),
                tool_call_id: "tool-call-1".into(),
                tool_name: "Bash".into(),
                action: "run command".into(),
                tool_input_display: None,
                created_at: chrono::Utc::now(),
            })
            .await;

        let result = handle_rpc_call(
            state.clone(),
            "approval.respond",
            Some(params.clone()),
            rpc_event_sink(),
        )
        .await
        .expect("the matching pending approval should be delivered");
        assert_eq!(result["ok"], serde_json::json!(true));
        let response = approval_rx
            .recv()
            .await
            .expect("approval response delivered");
        assert_eq!(response.approval_id, "approval-1");
        assert_eq!(
            response.decision,
            kkagent_protocol::ApprovalDecision::Approved
        );
        assert!(state
            .pending_tool_approval_for_session("approval-session")
            .await
            .is_none());

        let error = handle_rpc_call(
            state.clone(),
            "approval.respond",
            Some(params),
            rpc_event_sink(),
        )
        .await
        .expect_err("a duplicate approval response must be rejected");
        assert!(error.1.contains("expired"));
        state.shutdown().await;
    }

    /// An unknown session must not resolve its paths against the server
    /// process's working directory.
    ///
    /// `session_working_dir_for` fell back to `std::env::current_dir()`, so a
    /// relative `/add-dir ../sibling` for a session the server could not find
    /// was resolved against whatever directory the daemon was started in — a
    /// path the user never named. Both callers now surface "Session not found"
    /// instead.
    #[tokio::test]
    async fn an_unknown_sessions_working_dir_is_not_the_server_cwd() {
        let state = test_server_state().await;
        let missing = "no-such-session-dir";
        let error = session_working_dir_for(&state, missing)
            .await
            .expect_err("an unknown session has no workspace to guess");
        assert_eq!(error.0, -32602, "an unknown session is an invalid request");
        assert!(
            error.1.contains(missing),
            "the error names the session: {}",
            error.1
        );
        assert_ne!(
            error.1,
            std::env::current_dir().unwrap().display().to_string(),
            "the failure must not hand back the process cwd as a workspace"
        );
        state.shutdown().await;
    }

    /// Register an idle session the way `sessions.create` / `session.resume`
    /// do (handle maps + `sessions` entry + transcript row), so the shadow
    /// loader in `ensure_session_loaded` would succeed if it were reached.
    async fn register_idle_session(state: &Arc<ServerState>, session_id: &str) -> PathBuf {
        register_session_with_mode(state, session_id, "test-model", PermissionMode::Yolo).await
    }

    async fn interrupt_rpc(
        state: &Arc<ServerState>,
        session_id: &str,
        extra: serde_json::Value,
    ) -> serde_json::Value {
        let mut params = serde_json::json!({"session_id": session_id, "source": "tui-esc"});
        if let (Some(base), Some(extra)) = (params.as_object_mut(), extra.as_object()) {
            for (key, value) in extra {
                base.insert(key.clone(), value.clone());
            }
        }
        handle_rpc_call(
            state.clone(),
            "session.interrupt",
            Some(params),
            rpc_event_sink(),
        )
        .await
        .expect("interrupt rpc succeeds")
    }

    /// `/plan clear` while a turn owns the session. The running turn holds its
    /// own `Session`, so the RPC can only reach it through the shared handles.
    /// Without that, the turn end wrote its stale plan id back and the cleared
    /// plan reappeared once the turn handed the session back.
    #[tokio::test]
    async fn clear_plan_mid_turn_sticks_after_the_turn_checks_in() {
        let state = test_server_state().await;
        let session_id = "plan-clear-midturn";
        let workspace = register_idle_session(&state, session_id).await;

        // Enter plan mode and write a plan file, as the agent would.
        handle_rpc_call(
            state.clone(),
            "session.set_plan_mode",
            Some(serde_json::json!({"session_id": session_id, "enabled": true})),
            rpc_event_sink(),
        )
        .await
        .unwrap();
        let plan_path = {
            let mut sessions = state.sessions.lock().await;
            let session = sessions.get_mut(session_id).expect("session");
            std::fs::create_dir_all(session.plan_file_path.parent().unwrap()).unwrap();
            std::fs::write(&session.plan_file_path, "# Plan\n\nstep one\n").unwrap();
            session.plan_file_path.clone()
        };
        assert!(plan_path.is_file());

        // A turn is running: the session is checked out of `sessions`, so the
        // RPC below only sees the shared handles.
        let _permit = state.turn_locks.try_acquire(session_id).await.unwrap();
        let mut running = state
            .checkout_session(session_id)
            .await
            .expect("session checked out by the running turn");
        assert!(!state.sessions.lock().await.contains_key(session_id));

        handle_rpc_call(
            state.clone(),
            "session.set_plan_mode",
            Some(serde_json::json!({
                "session_id": session_id, "enabled": false, "clear_plan": true
            })),
            rpc_event_sink(),
        )
        .await
        .unwrap();

        // The turn end writes its own plan state, then the loop syncs whatever
        // the handles asked for.
        running.set_plan_mode_persisted(false).unwrap();
        running.sync_requested_plan_mode().unwrap();
        state.checkin_session(session_id, running).await;

        assert!(
            !plan_path.is_file(),
            "the plan file must not come back at {}",
            plan_path.display()
        );
        let persisted = kkagent_core::session::load_persisted_plan_state(session_id, &workspace);
        assert!(
            persisted.content.is_none(),
            "a resume must not resurrect the plan: {persisted:?}"
        );

        state.shutdown().await;
        let _ = std::fs::remove_dir_all(&workspace);
    }

    /// Regression: a background-task wake that landed mid-turn used to resume
    /// a *second* copy of the checked-out session from the transcript and
    /// overwrite the shared interrupt flag, so the next Esc flipped a flag the
    /// running turn never read ("Esc can't stop it").
    #[tokio::test]
    async fn wake_mid_turn_must_not_detach_the_interrupt_flag() {
        let state = test_server_state().await;
        let session_id = "wake-mid-turn";
        let workspace = register_idle_session(&state, session_id).await;

        // A turn is running: permit held, session checked out of `sessions`.
        let _permit = state.turn_locks.try_acquire(session_id).await.unwrap();
        let running = state
            .checkout_session(session_id)
            .await
            .expect("session checked out by the running turn");
        let handle_before = state.interrupt_flags.lock().await.get(session_id).cloned();

        // A background job finishes mid-turn -> wake hook fires.
        wake_session_for_task_notifications(&state, session_id).await;

        assert!(
            !state.sessions.lock().await.contains_key(session_id),
            "wake must not resume a second copy of a session a turn has checked out"
        );
        let handle_after = state.interrupt_flags.lock().await.get(session_id).cloned();
        assert!(
            Arc::ptr_eq(
                handle_before.as_ref().expect("flag registered"),
                handle_after.as_ref().expect("flag still registered"),
            ),
            "the shared interrupt flag must survive a mid-turn wake"
        );

        interrupt_rpc(&state, session_id, serde_json::json!({})).await;
        assert!(
            running.is_interrupted(),
            "Esc did not reach the running turn: the interrupt flag was detached"
        );

        state.checkin_session(session_id, running).await;
        state.shutdown().await;
        let _ = std::fs::remove_dir_all(workspace);
    }

    /// Same hazard through every other caller of `ensure_session_loaded`
    /// (cron fire, `/model`, HTTP helpers): loading is a no-op for a session
    /// that exists only as a running turn's checked-out copy.
    #[tokio::test]
    async fn ensure_session_loaded_is_a_no_op_for_a_running_turn() {
        let state = test_server_state().await;
        let session_id = "ensure-mid-turn";
        let workspace = register_idle_session(&state, session_id).await;
        let _permit = state.turn_locks.try_acquire(session_id).await.unwrap();
        let running = state
            .checkout_session(session_id)
            .await
            .expect("checked out");

        ensure_session_loaded(&state, session_id)
            .await
            .expect("running session counts as loaded");
        assert!(!state.sessions.lock().await.contains_key(session_id));

        // A turn task that died without checking in (permit gone, session
        // lost) must stay recoverable by a reload from the transcript.
        drop(_permit);
        drop(running);
        ensure_session_loaded(&state, session_id)
            .await
            .expect("reload after the turn vanished");
        assert!(state.sessions.lock().await.contains_key(session_id));

        state.shutdown().await;
        let _ = std::fs::remove_dir_all(workspace);
    }

    /// Esc means "stop": a background-task completion arriving after the
    /// interrupt must not restart the model. The notification stays pending
    /// for the user's next prompt.
    #[tokio::test]
    async fn wake_is_skipped_after_a_user_interrupt() {
        let state = test_server_state().await;
        let session_id = "wake-after-interrupt";
        let workspace = register_idle_session(&state, session_id).await;
        interrupt_rpc(&state, session_id, serde_json::json!({})).await;

        kkagent_tools::task_notify::global_hub().push_notification(
            session_id,
            kkagent_tools::task_notify::TaskNotification {
                task_id: "bg-wake-after-interrupt".into(),
                kind: kkagent_tools::task_notify::TaskKind::Bash,
                status: "completed".into(),
                description: "finished after Esc".into(),
                summary: None,
            },
        );
        wake_session_for_task_notifications(&state, session_id).await;

        assert!(
            !state.turn_locks.is_busy(session_id).await,
            "an interrupted session must not be woken into a new turn"
        );
        assert!(
            state
                .sessions
                .lock()
                .await
                .get(session_id)
                .is_some_and(|session| session.is_turn_boundary()),
            "wake must not begin a turn on an interrupted session"
        );
        assert!(
            kkagent_tools::task_notify::global_hub().has_pending(session_id),
            "the notification must wait for the next user prompt"
        );

        kkagent_tools::task_notify::global_hub().forget_session(session_id);
        state.shutdown().await;
        let _ = std::fs::remove_dir_all(workspace);
    }

    /// Esc interrupts the turn only: background Bash jobs (dev servers,
    /// watchers) survive unless the caller opts into session teardown.
    #[cfg(unix)]
    #[tokio::test]
    async fn interrupt_keeps_background_jobs_unless_cancel_requested() {
        static LOG_ROOT: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
        let logs = LOG_ROOT.get_or_init(|| tempfile::tempdir().expect("bg log dir"));
        kkagent_tools::output_log::set_root_for_tests(Some(Arc::from(logs.path())));

        let state = test_server_state().await;
        let session_id = "interrupt-bg-jobs";
        let workspace = register_idle_session(&state, session_id).await;

        let bash = kkagent_tools::builtin::BashTool::new(
            state.bash_shells.clone(),
            kkagent_tools::builtin::BashOptions::default(),
        );
        let ctx = kkagent_tools::ToolContext {
            working_dir: workspace.clone(),
            session_id: session_id.into(),
            turn_id: "turn".into(),
            plan_file_path: None,
            image: kkagent_config::ImageConfig::default(),
            tool_call_id: None,
            interrupted: None,
            tools_config: kkagent_config::ToolsConfig::default(),
            model_alias: None,
            steer_signal: None,
        };
        let started = kkagent_tools::Tool::execute(
            &bash,
            serde_json::json!({
                "command": "sleep 30",
                "description": "long running dev server",
                "run_in_background": true,
            }),
            &ctx,
        )
        .await
        .expect("background start");
        assert!(!started.is_error, "{}", started.content);
        assert_eq!(
            state
                .bash_shells
                .list_running_for_session(session_id)
                .await
                .len(),
            1
        );

        // Plain Esc: the job keeps running.
        let reply = interrupt_rpc(&state, session_id, serde_json::json!({})).await;
        assert_eq!(reply["cancel_background"], false);
        assert!(reply.get("background").is_none());
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(
            state
                .bash_shells
                .list_running_for_session(session_id)
                .await
                .len(),
            1,
            "Esc must not kill background jobs"
        );

        // Explicit teardown asks for them to be cancelled.
        let reply = interrupt_rpc(
            &state,
            session_id,
            serde_json::json!({"cancel_background": true}),
        )
        .await;
        assert_eq!(reply["cancel_background"], true);
        assert_eq!(
            reply["background"]["requested"].as_array().map(Vec::len),
            Some(1),
            "the reply names the job it cancelled: {reply}"
        );
        assert_eq!(
            reply["background"]["stopped"], reply["background"]["requested"],
            "and says it was seen stopping: {reply}"
        );
        assert_eq!(reply["background"]["still_running"], serde_json::json!([]));
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !state
            .bash_shells
            .list_running_for_session(session_id)
            .await
            .is_empty()
        {
            assert!(
                std::time::Instant::now() < deadline,
                "cancel_background must stop the job"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        state.shutdown().await;
        let _ = std::fs::remove_dir_all(workspace);
    }

    #[tokio::test]
    async fn interrupt_then_next_turn_approval_reaches_the_current_waiter() {
        let state = test_server_state().await;
        let session_id = "approval-after-interrupt";
        let workspace =
            std::env::temp_dir().join(format!("kkagent-approval-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&workspace).unwrap();
        let session = Session::new(
            session_id.into(),
            workspace.clone(),
            PermissionMode::Manual,
            "test-model".into(),
        );
        state
            .interrupt_flags
            .lock()
            .await
            .insert(session_id.into(), session.interrupted.clone());
        state
            .interrupt_sources
            .lock()
            .await
            .insert(session_id.into(), session.interrupt_source.clone());
        state
            .approval_txs
            .lock()
            .await
            .insert(session_id.into(), session.approval_tx.clone());
        state
            .question_txs
            .lock()
            .await
            .insert(session_id.into(), session.question_tx.clone());
        state
            .sessions
            .lock()
            .await
            .insert(session_id.into(), session);

        handle_rpc_call(
            state.clone(),
            "session.interrupt",
            Some(serde_json::json!({"session_id": session_id})),
            rpc_event_sink(),
        )
        .await
        .expect("interrupt should succeed");

        let mut session = state
            .sessions
            .lock()
            .await
            .remove(session_id)
            .expect("session remains available after interrupt");
        assert!(session.is_interrupted());
        session.clear_interrupt();

        state
            .remember_pending_tool_approval(kkagent_protocol::ApprovalRequest {
                approval_id: "next-turn-approval".into(),
                session_id: session_id.into(),
                tool_call_id: "bash-call".into(),
                tool_name: "Bash".into(),
                action: "run command".into(),
                tool_input_display: None,
                created_at: chrono::Utc::now(),
            })
            .await;
        handle_rpc_call(
            state.clone(),
            "approval.respond",
            Some(serde_json::json!({
                "session_id": session_id,
                "approval_id": "next-turn-approval",
                "decision": "approved"
            })),
            rpc_event_sink(),
        )
        .await
        .expect("next-turn approval should be accepted");

        let response = tokio::time::timeout(
            Duration::from_secs(1),
            session.wait_approval("next-turn-approval"),
        )
        .await
        .expect("next-turn waiter should receive its approval");
        assert_eq!(response.approval_id, "next-turn-approval");
        assert_eq!(
            response.decision,
            kkagent_protocol::ApprovalDecision::Approved
        );

        state.shutdown().await;
        let _ = std::fs::remove_dir_all(workspace);
    }

    #[tokio::test]
    async fn scoped_tokens_authorize_requests() {
        let manager = manager_with_token(&[("read-only", &["read"])]);
        let info = manager
            .start(memory_backend(), "127.0.0.1:0", Some("admin-token".into()))
            .await
            .unwrap()
            .unwrap();
        let client = reqwest::Client::new();
        // Missing token -> 401
        let response = client
            .get(format!("http://{}/api/v1/sessions", info.address))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::UNAUTHORIZED);
        // Scoped token with read access -> 200
        let response = client
            .get(format!("http://{}/api/v1/sessions", info.address))
            .header("authorization", "Bearer read-only")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        manager.stop().await.unwrap();
    }

    /// The session body carries the effective context window, so a host can
    /// size the context ring from one `GET /sessions/{id}` without the model
    /// catalog. Unknown models omit the field instead of guessing.
    #[tokio::test]
    async fn session_body_carries_the_context_window_of_its_model() {
        let state = test_server_state_with(config_with_a_model(), None).await;
        let workspace =
            std::env::temp_dir().join(format!("kkagent-window-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&workspace).unwrap();
        state
            .transcript
            .lock()
            .await
            .create_session(
                "window-session",
                "test/model",
                &workspace.display().to_string(),
            )
            .unwrap();
        state.sessions.lock().await.insert(
            "window-session".into(),
            Session::new(
                "window-session".into(),
                workspace.clone(),
                PermissionMode::Manual,
                "test/model".into(),
            ),
        );
        let backend = AgentHttpBackend {
            state: state.clone(),
        };
        let body = backend.get_session("window-session").await.unwrap();
        assert_eq!(body["model"], "test/model");
        assert_eq!(body["context_window"], 128_000, "the config's value wins");

        // A configured alias whose model is in the builtin catalog still gets a
        // window when the config does not declare one.
        let mut config = config_with_a_model();
        config.models.insert(
            "fast".into(),
            serde_json::from_value(serde_json::json!({
                "provider": "test", "model": "gpt-4.1", "capabilities": ["tool_use"]
            }))
            .unwrap(),
        );
        let state = test_server_state_with(config, None).await;
        state
            .transcript
            .lock()
            .await
            .create_session("catalog-session", "fast", &workspace.display().to_string())
            .unwrap();
        state.sessions.lock().await.insert(
            "catalog-session".into(),
            Session::new(
                "catalog-session".into(),
                workspace,
                PermissionMode::Manual,
                "fast".into(),
            ),
        );
        let backend = AgentHttpBackend {
            state: state.clone(),
        };
        let body = backend.get_session("catalog-session").await.unwrap();
        assert_eq!(body["context_window"], 1_047_576);

        // Nothing known: the field is absent rather than a made-up number.
        let state = test_server_state().await;
        state
            .transcript
            .lock()
            .await
            .create_session("unknown-session", "nobody/knows", "/tmp")
            .unwrap();
        let backend = AgentHttpBackend { state };
        let body = backend.get_session("unknown-session").await.unwrap();
        assert!(body.get("context_window").is_none());
    }

    #[tokio::test]
    async fn get_session_keeps_history_while_turn_owns_session() {
        let state = test_server_state().await;
        let workspace =
            std::env::temp_dir().join(format!("kkagent-inflight-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&workspace).unwrap();
        let mut session = Session::new(
            "inflight-session".into(),
            workspace.clone(),
            PermissionMode::Manual,
            "model".into(),
        );
        session.add_user_message("keep the earlier turns".into());
        session.messages.push(ChatMessage {
            role: "assistant".into(),
            content: vec![
                ChatContent::Thinking {
                    thinking: "old thought".into(),
                },
                ChatContent::Text {
                    text: "done".into(),
                },
            ],
            tools: None,
        });
        session.add_user_message("current prompt".into());
        state
            .sessions
            .lock()
            .await
            .insert(session.id.clone(), session);

        let taken = state
            .checkout_session("inflight-session")
            .await
            .expect("session should check out");
        assert!(state
            .sessions
            .lock()
            .await
            .get("inflight-session")
            .is_none());

        let backend = AgentHttpBackend {
            state: state.clone(),
        };
        let got = backend
            .get_session("inflight-session")
            .await
            .expect("in-flight session should remain readable");
        let messages = got["messages"].as_array().expect("messages array");
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[0]["content"][0]["text"], "keep the earlier turns");
        assert_eq!(messages[1]["content"][0]["thinking"], "old thought");
        assert_eq!(messages[2]["content"][0]["text"], "current prompt");

        state.reconnect_ui.lock().await.insert(
            "inflight-session".into(),
            SessionReconnectUi {
                status: Some(SessionStatus::Thinking),
                thinking_text: "live thought".into(),
                assistant_text: "partial answer".into(),
                llm_retry: None,
                partial_messages: Vec::new(),
            },
        );
        let live = backend
            .get_session("inflight-session")
            .await
            .expect("live ui should attach");
        assert_eq!(live["live_ui"]["thinking_text"], "live thought");
        assert_eq!(live["live_ui"]["assistant_text"], "partial answer");

        state.checkin_session("inflight-session", taken).await;
        assert!(state
            .sessions
            .lock()
            .await
            .get("inflight-session")
            .is_some());
        std::fs::remove_dir_all(workspace).unwrap();
    }

    #[tokio::test]
    async fn get_session_flushes_pending_deltas_during_active_turn() {
        let state = test_server_state().await;
        let workspace =
            std::env::temp_dir().join(format!("kkagent-resume-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&workspace).unwrap();
        let mut session = Session::new(
            "resume-session".into(),
            workspace.clone(),
            PermissionMode::Manual,
            "model".into(),
        );
        session.add_user_message("current prompt".into());
        state
            .sessions
            .lock()
            .await
            .insert(session.id.clone(), session);

        let taken = state
            .checkout_session("resume-session")
            .await
            .expect("session should check out");

        // Hold the turn lock so get_session treats the session as mid-turn.
        let _permit = state
            .turn_locks
            .try_acquire("resume-session")
            .await
            .expect("turn lock should be free");

        // Live streaming phase: thinking/text deltas arrived, but no ToolCall
        // yet, so nothing was committed to partial_messages.
        state.reconnect_ui.lock().await.insert(
            "resume-session".into(),
            SessionReconnectUi {
                status: Some(SessionStatus::Thinking),
                thinking_text: "in-flight thought".into(),
                assistant_text: "partial answer".into(),
                llm_retry: None,
                partial_messages: Vec::new(),
            },
        );

        let backend = AgentHttpBackend {
            state: state.clone(),
        };
        let got = backend
            .get_session("resume-session")
            .await
            .expect("in-flight session should remain readable");
        let messages = got["messages"].as_array().expect("messages array");
        // The flushed assistant message must survive the reconnect merge.
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0]["content"][0]["text"], "current prompt");
        assert_eq!(messages[1]["role"], "assistant");
        assert_eq!(messages[1]["content"][0]["thinking"], "in-flight thought");
        assert_eq!(messages[1]["content"][1]["text"], "partial answer");

        state.checkin_session("resume-session", taken).await;
        std::fs::remove_dir_all(workspace).unwrap();
    }

    #[tokio::test]
    async fn get_session_keeps_tool_steps_between_calls_during_active_turn() {
        let state = test_server_state().await;
        let workspace =
            std::env::temp_dir().join(format!("kkagent-resume2-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&workspace).unwrap();
        let mut session = Session::new(
            "resume-tools".into(),
            workspace.clone(),
            PermissionMode::Manual,
            "model".into(),
        );
        session.add_user_message("run tools".into());
        state
            .sessions
            .lock()
            .await
            .insert(session.id.clone(), session);

        let taken = state
            .checkout_session("resume-tools")
            .await
            .expect("session should check out");
        let _permit = state
            .turn_locks
            .try_acquire("resume-tools")
            .await
            .expect("turn lock should be free");

        // The session was checked out mid-turn and no reconnect_ui entry exists
        // yet (fresh server restart or TurnEnd cleanup raced with late tool
        // events). Tool events must create the entry instead of being dropped.
        state.reconnect_ui.lock().await.remove("resume-tools");
        let event_state = state.clone();
        event_state
            .note_agent_event_for_resume(&AgentEvent::ThinkingDelta {
                session_id: "resume-tools".into(),
                text: "step one thought".into(),
            })
            .await;
        event_state
            .note_agent_event_for_resume(&AgentEvent::MessageDelta {
                session_id: "resume-tools".into(),
                text: "step one answer".into(),
            })
            .await;
        event_state
            .note_agent_event_for_resume(&AgentEvent::ToolCall {
                session_id: "resume-tools".into(),
                tool_call_id: "call-1".into(),
                tool_name: "bash".into(),
                input: serde_json::json!({"command": "ls"}),
            })
            .await;
        event_state
            .note_agent_event_for_resume(&AgentEvent::ThinkingDelta {
                session_id: "resume-tools".into(),
                text: "step two thought".into(),
            })
            .await;
        event_state
            .note_agent_event_for_resume(&AgentEvent::MessageDelta {
                session_id: "resume-tools".into(),
                text: "step two answer".into(),
            })
            .await;
        event_state
            .note_agent_event_for_resume(&AgentEvent::ToolResult {
                session_id: "resume-tools".into(),
                tool_call_id: "call-1".into(),
                tool_name: "bash".into(),
                output: "file list".into(),
                is_error: false,
                changes: Vec::new(),
            })
            .await;

        let backend = AgentHttpBackend {
            state: state.clone(),
        };
        let got = backend
            .get_session("resume-tools")
            .await
            .expect("in-flight session should remain readable");
        let messages = got["messages"].as_array().expect("messages array");
        assert_eq!(messages.len(), 4);
        assert_eq!(messages[0]["content"][0]["text"], "run tools");
        assert_eq!(messages[1]["content"][0]["thinking"], "step one thought");
        assert_eq!(messages[1]["content"][1]["text"], "step one answer");
        assert_eq!(messages[1]["content"][2]["type"], "tool_use");
        assert_eq!(messages[1]["content"][2]["id"], "call-1");
        assert_eq!(
            messages[2]["content"][0]["type"], "tool_result",
            "tool result must survive after its reconnect_ui entry was recreated"
        );
        assert_eq!(messages[2]["content"][0]["tool_use_id"], "call-1");
        assert_eq!(messages[3]["content"][0]["thinking"], "step two thought");
        assert_eq!(messages[3]["content"][1]["text"], "step two answer");

        state.checkin_session("resume-tools", taken).await;
        std::fs::remove_dir_all(workspace).unwrap();
    }

    #[tokio::test]
    async fn get_session_keeps_live_config_todos_and_status_while_checked_out() {
        let state = test_server_state().await;
        let workspace =
            std::env::temp_dir().join(format!("kkagent-resume-todos-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&workspace).unwrap();
        let mut session = Session::new(
            "resume-todos".into(),
            workspace.clone(),
            PermissionMode::Manual,
            "model".into(),
        );
        session.add_user_message("update todos".into());
        state
            .model_aliases
            .lock()
            .await
            .insert(session.id.clone(), session.model_alias.clone());
        state
            .permission_modes
            .lock()
            .await
            .insert(session.id.clone(), session.permission_mode.clone());
        state
            .plan_mode_requests
            .lock()
            .await
            .insert(session.id.clone(), session.plan_mode_requested.clone());
        state
            .plan_clear_requests
            .lock()
            .await
            .insert(session.id.clone(), session.plan_clear_requested.clone());
        state
            .thinking_overrides
            .lock()
            .await
            .insert(session.id.clone(), session.thinking_override.clone());
        state
            .extra_dirs
            .lock()
            .await
            .insert(session.id.clone(), session.extra_dirs_handle());
        state
            .sessions
            .lock()
            .await
            .insert(session.id.clone(), session);

        let taken = state
            .checkout_session("resume-todos")
            .await
            .expect("session should check out");
        let _permit = state
            .turn_locks
            .try_acquire("resume-todos")
            .await
            .expect("turn lock should be free");
        *state.model_aliases.lock().await["resume-todos"]
            .lock()
            .unwrap() = "switched-model".into();
        *state.permission_modes.lock().await["resume-todos"]
            .lock()
            .unwrap() = PermissionMode::Yolo;
        state.plan_mode_requests.lock().await["resume-todos"]
            .store(true, std::sync::atomic::Ordering::SeqCst);
        // A `/effort` change made while the turn owns the session reaches the
        // shared handle; the HTTP view must not keep showing the snapshot.
        *state.thinking_overrides.lock().await["resume-todos"]
            .lock()
            .unwrap() = Some(kkagent_config::ThinkingConfig {
            enabled: true,
            effort: Some("max".into()),
            keep: None,
        });
        state
            .note_agent_event_for_resume(&AgentEvent::TodoUpdated {
                session_id: "resume-todos".into(),
                items: vec![kkagent_protocol::TodoItemEvent {
                    id: "1".into(),
                    content: "Preserve current list".into(),
                    status: "in_progress".into(),
                }],
            })
            .await;

        let backend = AgentHttpBackend {
            state: state.clone(),
        };
        let got = backend
            .get_session("resume-todos")
            .await
            .expect("checked-out session should remain readable");
        assert_eq!(got["status"], "thinking");
        assert_eq!(got["model"], "switched-model");
        assert_eq!(got["permission_mode"], "yolo");
        assert_eq!(got["plan_mode"], true);
        assert_eq!(got["thinking"], "max");
        assert_eq!(got["todos"][0]["content"], "Preserve current list");
        assert_eq!(got["todos"][0]["status"], "in_progress");

        state.checkin_session("resume-todos", taken).await;
        std::fs::remove_dir_all(workspace).unwrap();
    }

    #[tokio::test]
    async fn turn_end_keeps_transcript_until_checkin() {
        let state = test_server_state().await;
        let workspace =
            std::env::temp_dir().join(format!("kkagent-resume3-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&workspace).unwrap();
        let mut session = Session::new(
            "resume-race".into(),
            workspace.clone(),
            PermissionMode::Manual,
            "model".into(),
        );
        session.add_user_message("race prompt".into());
        state
            .sessions
            .lock()
            .await
            .insert(session.id.clone(), session);

        let taken = state
            .checkout_session("resume-race")
            .await
            .expect("session should check out");
        let _permit = state
            .turn_locks
            .try_acquire("resume-race")
            .await
            .expect("turn lock should be free");

        state
            .note_agent_event_for_resume(&AgentEvent::ThinkingDelta {
                session_id: "resume-race".into(),
                text: "deep thought".into(),
            })
            .await;
        state
            .note_agent_event_for_resume(&AgentEvent::ToolCall {
                session_id: "resume-race".into(),
                tool_call_id: "call-9".into(),
                tool_name: "read".into(),
                input: serde_json::json!({"path": "x"}),
            })
            .await;
        state
            .note_agent_event_for_resume(&AgentEvent::ToolResult {
                session_id: "resume-race".into(),
                tool_call_id: "call-9".into(),
                tool_name: "read".into(),
                output: "data".into(),
                is_error: false,
                changes: Vec::new(),
            })
            .await;

        // The forwarding task observes TurnEnd before the runner finishes
        // persisting and checking the session back in. This is the exact
        // window where the whole turn used to vanish from `get_session`.
        state
            .note_agent_event_for_resume(&AgentEvent::TurnEnd {
                session_id: "resume-race".into(),
            })
            .await;

        let backend = AgentHttpBackend {
            state: state.clone(),
        };
        let got = backend
            .get_session("resume-race")
            .await
            .expect("session should remain readable mid-checkin");
        let messages = got["messages"].as_array().expect("messages array");
        assert_eq!(
            messages.len(),
            3,
            "turn output must survive the TurnEnd -> checkin window"
        );
        assert_eq!(messages[1]["content"][0]["thinking"], "deep thought");
        assert_eq!(messages[1]["content"][1]["type"], "tool_use");
        assert_eq!(messages[2]["content"][0]["type"], "tool_result");

        // Once checkin restores the persisted history, the tail is dropped.
        state.checkin_session("resume-race", taken).await;
        assert!(state.reconnect_ui.lock().await.get("resume-race").is_none());
        std::fs::remove_dir_all(workspace).unwrap();
    }

    #[tokio::test]
    async fn http_config_exposes_default_permission_mode() {
        let state = test_server_state().await;
        let mut config = (*state.config()).clone();
        config.default_permission_mode = Some("yolo".into());
        state.replace_config(Arc::new(config));
        let backend = AgentHttpBackend {
            state: state.clone(),
        };
        let value = backend.get_config().await;
        assert_eq!(value["default_permission_mode"], "yolo");
    }

    fn msg_record(role: &str, content_json: &str) -> kkagent_core::transcript::MessageRecord {
        kkagent_core::transcript::MessageRecord {
            id: 0,
            session_id: String::new(),
            role: role.into(),
            content_json: content_json.into(),
            token_count: None,
            created_at: "2026-01-01T00:00:00Z".into(),
        }
    }

    #[test]
    fn repair_orphan_tool_uses_adds_error_result() {
        let records = vec![
            msg_record("user", r#"[{"type":"text","text":"go"}]"#),
            msg_record(
                "assistant",
                r#"[{"type":"text","text":"calling tool"},{"type":"tool_use","id":"call-1","name":"bash","input":{}}]"#,
            ),
        ];
        let messages = messages_from_records(&records);
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[2].role, "user");
        let result = &messages[2].content[0];
        match result {
            ChatContent::ToolResult {
                tool_use_id,
                is_error,
                ..
            } => {
                assert_eq!(tool_use_id, "call-1");
                assert!(*is_error);
            }
            other => panic!("expected ToolResult, got {other:?}"),
        }
    }

    /// Regression: the swarm-mode reminder used to be recorded between an
    /// `Agent` tool_use and its tool_result. Providers answer that order with
    /// HTTP 400 "No tool output found for function call", and since it was
    /// persisted, restarting never helped. Loading must put the results back.
    #[test]
    fn repair_misplaced_tool_results_moves_reminder_after_the_results() {
        let records = vec![
            msg_record("user", r#"[{"type":"text","text":"go"}]"#),
            msg_record(
                "assistant",
                r#"[{"type":"tool_use","id":"call-agent","name":"Agent","input":{}}]"#,
            ),
            msg_record(
                "user",
                r#"[{"type":"text","text":"<system-reminder>Swarm mode is active.</system-reminder>"}]"#,
            ),
            msg_record(
                "user",
                r#"[{"type":"tool_result","tool_use_id":"call-agent","content":"started","is_error":false}]"#,
            ),
            msg_record("assistant", r#"[{"type":"text","text":"waiting"}]"#),
        ];
        let messages = messages_from_records(&records);
        assert_eq!(messages.len(), 5, "nothing is dropped");
        assert_eq!(messages[1].role, "assistant");
        assert!(
            matches!(
                &messages[2].content[0],
                ChatContent::ToolResult { tool_use_id, .. } if tool_use_id == "call-agent"
            ),
            "the tool_result must directly follow its tool_use: {:?}",
            messages[2]
        );
        assert!(
            matches!(
                &messages[3].content[0],
                ChatContent::Text { text } if text.contains("Swarm mode is active")
            ),
            "the reminder keeps its place right after the results"
        );
        assert_eq!(messages[4].role, "assistant");
    }

    #[test]
    fn repair_misplaced_tool_results_leaves_ordinary_transcripts_alone() {
        let records = vec![
            msg_record("user", r#"[{"type":"text","text":"go"}]"#),
            msg_record(
                "assistant",
                r#"[{"type":"tool_use","id":"call-1","name":"bash","input":{}}]"#,
            ),
            msg_record(
                "user",
                r#"[{"type":"tool_result","tool_use_id":"call-1","content":"ok","is_error":false}]"#,
            ),
            msg_record("user", r#"[{"type":"text","text":"steer"}]"#),
            msg_record("assistant", r#"[{"type":"text","text":"done"}]"#),
        ];
        let messages = messages_from_records(&records);
        let roles: Vec<&str> = messages.iter().map(|m| m.role.as_str()).collect();
        assert_eq!(roles, ["user", "assistant", "user", "user", "assistant"]);
        assert!(matches!(
            &messages[2].content[0],
            ChatContent::ToolResult { .. }
        ));
        assert!(matches!(&messages[3].content[0], ChatContent::Text { .. }));
    }

    #[test]
    fn repair_orphan_tool_uses_skips_complete_transcript() {
        let records = vec![
            msg_record("user", r#"[{"type":"text","text":"go"}]"#),
            msg_record("assistant", r#"[{"type":"text","text":"done"}]"#),
        ];
        let messages = messages_from_records(&records);
        assert_eq!(
            messages.len(),
            2,
            "no repair needed for complete transcript"
        );
    }

    #[test]
    fn repair_orphan_tool_uses_skips_answered_tool_use() {
        let records = vec![
            msg_record(
                "assistant",
                r#"[{"type":"tool_use","id":"call-1","name":"bash","input":{}}]"#,
            ),
            msg_record(
                "user",
                r#"[{"type":"tool_result","tool_use_id":"call-1","content":"ok","is_error":false}]"#,
            ),
            msg_record("assistant", r#"[{"type":"text","text":"finalized"}]"#),
        ];
        let messages = messages_from_records(&records);
        assert_eq!(
            messages.len(),
            3,
            "no repair when tool_use already answered"
        );
    }
}

#[cfg(test)]
mod steer_admission_tests {
    use super::*;

    fn input(text: &str) -> SteerInput {
        SteerInput {
            text: text.into(),
            images: Vec::new(),
        }
    }

    /// The core regression: a steer that arrives while a turn permit is held
    /// but steer admission is still closed (the new turn has not reached its
    /// `start_turn()` yet) must be retried until the turn reopens admission —
    /// not degraded to `session.prompt`, which would fail with -32001
    /// "busy with another turn" and lose the input.
    #[tokio::test]
    async fn steer_waits_for_a_starting_turn_to_reopen_admission() {
        let mailbox = SessionSteerMailbox::default();
        let locks = SessionTurnLocks::default();
        // Simulate the starting turn: permit acquired (busy) but the mailbox
        // is still closed. Admission reopens shortly after.
        let _permit = locks.try_acquire("s1").await.unwrap();
        assert!(locks.is_busy("s1").await);

        let opener_mailbox = mailbox.clone();
        let opener = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(80)).await;
            opener_mailbox.start_turn();
        });
        let steered = push_steer_tolerating_turn_start(
            &mailbox,
            &locks,
            "s1",
            input("mid-start steer"),
            TURN_PERMIT_GRACE,
        )
        .await;
        opener.await.unwrap();

        assert!(
            steered.is_ok(),
            "steer must land in the mailbox once the starting turn reopens admission"
        );
    }

    /// Idle sessions (no permit held) keep the Kimi-compatible degrade: the
    /// steer becomes a normal new-turn prompt instead of blocking.
    #[tokio::test]
    async fn steer_degrades_to_prompt_when_session_is_idle() {
        let mailbox = SessionSteerMailbox::default();
        let locks = SessionTurnLocks::default();
        assert!(!locks.is_busy("s1").await);
        let result = push_steer_tolerating_turn_start(
            &mailbox,
            &locks,
            "s1",
            input("late steer"),
            TURN_PERMIT_GRACE,
        )
        .await;
        assert_eq!(
            result.unwrap_err().text,
            "late steer",
            "idle session must degrade immediately so the prompt path takes over"
        );
    }

    /// If the permit is held but admission never reopens within the grace
    /// window, the input still degrades instead of hanging forever.
    #[tokio::test]
    async fn steer_gives_up_after_the_grace_window() {
        let mailbox = SessionSteerMailbox::default();
        let locks = SessionTurnLocks::default();
        let _permit = locks.try_acquire("s1").await.unwrap();
        let result = push_steer_tolerating_turn_start(
            &mailbox,
            &locks,
            "s1",
            input("stuck steer"),
            Duration::from_millis(60),
        )
        .await;
        assert!(
            result.is_err(),
            "grace expiry must degrade to the prompt path"
        );
    }
}

#[cfg(test)]
mod discard_rpc_tests {
    use super::runtime_http_tests::{rpc_event_sink, test_server_state};
    use super::*;

    #[tokio::test]
    async fn discard_refuses_session_with_db_history() {
        let state = test_server_state().await;
        let sid = format!("discard-db-{}", uuid::Uuid::new_v4());
        {
            let db = state.transcript.lock().await;
            db.create_session(&sid, "test", "/tmp").unwrap();
            db.append_message(&sid, "user", r#"[{"type":"text","text":"hi"}]"#, None)
                .unwrap();
        }

        let error = handle_rpc_call(
            state.clone(),
            "sessions.discard",
            Some(serde_json::json!({ "session_id": sid })),
            rpc_event_sink(),
        )
        .await
        .expect_err("session with transcript history must not be discarded");
        assert_eq!(error.0, -32000);
        assert!(error.1.contains("refusing to discard"));
        assert!(error.1.contains("message(s) in transcript"));

        // History is intact after the refused discard.
        let messages = {
            let db = state.transcript.lock().await;
            db.load_messages(&sid).unwrap()
        };
        assert_eq!(messages.len(), 1);
    }

    #[tokio::test]
    async fn discard_refuses_session_with_non_empty_disk_transcript() {
        let state = test_server_state().await;
        let sid = format!("discard-disk-{}", uuid::Uuid::new_v4());
        let work = std::env::temp_dir().join(format!("kkagent-discard-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&work).unwrap();
        let summary = SessionStore::open_default().create(&sid, &work).unwrap();
        std::fs::write(
            Path::new(&summary.session_dir).join("messages.jsonl"),
            "{\"role\":\"user\"}\n",
        )
        .unwrap();

        let error = handle_rpc_call(
            state.clone(),
            "sessions.discard",
            Some(serde_json::json!({ "session_id": sid })),
            rpc_event_sink(),
        )
        .await
        .expect_err("session with on-disk transcript must not be discarded");
        assert_eq!(error.0, -32000);
        assert!(error.1.contains("non-empty on-disk transcript"));
        assert!(Path::new(&summary.session_dir).is_dir());

        let _ = std::fs::remove_dir_all(&work);
    }

    #[tokio::test]
    async fn discard_removes_truly_empty_session() {
        let state = test_server_state().await;
        let sid = format!("discard-empty-{}", uuid::Uuid::new_v4());
        let work = std::env::temp_dir().join(format!("kkagent-discard-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&work).unwrap();
        let summary = SessionStore::open_default().create(&sid, &work).unwrap();

        let result = handle_rpc_call(
            state.clone(),
            "sessions.discard",
            Some(serde_json::json!({ "session_id": sid })),
            rpc_event_sink(),
        )
        .await
        .unwrap();
        assert_eq!(result["discarded"], serde_json::json!(true));
        assert!(!Path::new(&summary.session_dir).exists());

        // Second discard is idempotent even though the session is gone.
        let again = handle_rpc_call(
            state.clone(),
            "sessions.discard",
            Some(serde_json::json!({ "session_id": sid })),
            rpc_event_sink(),
        )
        .await
        .unwrap();
        assert_eq!(again["idempotent"], serde_json::json!(true));

        let _ = std::fs::remove_dir_all(&work);
    }

    #[tokio::test]
    async fn discard_missing_session_is_idempotent() {
        let state = test_server_state().await;
        let result = handle_rpc_call(
            state,
            "sessions.discard",
            Some(serde_json::json!({ "session_id": "never-existed" })),
            rpc_event_sink(),
        )
        .await
        .unwrap();
        assert_eq!(result["idempotent"], serde_json::json!(true));
    }

    /// Regression: closing a live session while discarding it used to flush its
    /// logs back into the directory that had just been removed. The resurrected,
    /// un-indexed directory was then adopted by the next auto-resume and the
    /// session silently vanished from `/session`.
    #[tokio::test]
    async fn discard_of_live_session_does_not_resurrect_directory_or_marker() {
        if run_in_isolated_test_process(
            "discard_rpc_tests::discard_of_live_session_does_not_resurrect_directory_or_marker",
        ) {
            return;
        }
        let state = test_server_state().await;
        let sid = format!("discard-live-{}", uuid::Uuid::new_v4().simple());
        let work = std::env::temp_dir().join(format!("kkagent-discard-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&work).unwrap();
        let session = Session::new(
            sid.clone(),
            work.clone(),
            PermissionMode::Manual,
            "test-model".into(),
        );
        let session_dir = session.services.context.session_dir.clone();
        assert!(session_dir.is_dir());
        kkagent_config::save_active_session_for_dir(&work, &sid).unwrap();
        state.sessions.lock().await.insert(sid.clone(), session);

        let result = handle_rpc_call(
            state.clone(),
            "sessions.discard",
            Some(serde_json::json!({ "session_id": sid, "reason": "test" })),
            rpc_event_sink(),
        )
        .await
        .unwrap();
        assert_eq!(result["discarded"], serde_json::json!(true));
        assert_eq!(
            result["marker_cleared"],
            serde_json::json!(true),
            "the probe must run before the store delete, which clears the marker itself: {result}"
        );

        assert!(
            !session_dir.exists(),
            "closing a discarded session re-created its directory"
        );
        assert!(SessionStore::open_default().get(&sid).is_err());
        assert_ne!(
            kkagent_config::load_active_session_for_dir(&work).as_deref(),
            Some(sid.as_str()),
            "the active-session marker still names the discarded session"
        );
        assert!(state.sessions.lock().await.get(&sid).is_none());

        let _ = std::fs::remove_dir_all(&work);
    }

    /// `sessions.delete` must also forget the session's `active-session` marker.
    #[tokio::test]
    async fn delete_clears_active_session_marker() {
        if run_in_isolated_test_process("discard_rpc_tests::delete_clears_active_session_marker") {
            return;
        }
        let state = test_server_state().await;
        let sid = format!("delete-marker-{}", uuid::Uuid::new_v4().simple());
        let work = std::env::temp_dir().join(format!("kkagent-delete-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&work).unwrap();
        let summary = SessionStore::open_default().create(&sid, &work).unwrap();
        kkagent_config::save_active_session_for_dir(&work, &sid).unwrap();

        let reply = handle_rpc_call(
            state.clone(),
            "sessions.delete",
            Some(serde_json::json!({ "session_id": sid, "reason": "test" })),
            rpc_event_sink(),
        )
        .await
        .unwrap();

        assert!(!Path::new(&summary.session_dir).exists());
        assert_ne!(
            kkagent_config::load_active_session_for_dir(&work).as_deref(),
            Some(sid.as_str())
        );
        // The reply says the marker is gone, so a client knows it does not have
        // to clear a copy of its own.
        assert_eq!(reply["marker_cleared"], serde_json::json!(true), "{reply}");
        let _ = std::fs::remove_dir_all(&work);
    }

    /// Explicitly resuming a soft-deleted session (archived in the transcript DB,
    /// tombstoned in the index, directory left behind) restores it so it shows up
    /// in `/session` again.
    #[tokio::test]
    async fn resume_restores_soft_deleted_session() {
        let state = test_server_state().await;
        let sid = format!("resume-restore-{}", uuid::Uuid::new_v4().simple());
        let work = std::env::temp_dir().join(format!("kkagent-restore-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&work).unwrap();
        {
            let db = state.transcript.lock().await;
            db.create_session(&sid, "test-model", work.to_str().unwrap())
                .unwrap();
            db.append_message(&sid, "user", r#"[{"type":"text","text":"hi"}]"#, None)
                .unwrap();
            db.archive_session(&sid).unwrap();
        }
        // The zombie state: index tombstone plus a directory a late close
        // handler re-created.
        let store = SessionStore::open_default();
        let summary = store.create(&sid, &work).unwrap();
        store.delete(&sid).unwrap();
        let dir = PathBuf::from(&summary.session_dir);
        std::fs::create_dir_all(dir.join("logs")).unwrap();
        assert!(store.get(&sid).is_err());

        handle_rpc_call(
            state.clone(),
            "session.resume",
            Some(serde_json::json!({ "session_id": sid })),
            rpc_event_sink(),
        )
        .await
        .unwrap();

        assert!(
            store.get(&sid).is_ok(),
            "resumed session was not re-indexed"
        );
        let record = state
            .transcript
            .lock()
            .await
            .get_session(&sid)
            .unwrap()
            .unwrap();
        assert!(!record.is_archived, "resumed session is still archived");

        let _ = store.delete(&sid);
        let _ = std::fs::remove_dir_all(&work);
    }

    /// A session that never recorded a provider call reports nothing — the
    /// client shows "unknown". It used to send a chars/4 estimate in
    /// `last_step_usage`, which the client rendered as the provider's context
    /// size — a long transcript read as more than the model's whole window.
    #[tokio::test]
    async fn resume_of_an_unloaded_session_reports_no_context_size() {
        let state = test_server_state().await;
        let sid = format!("resume-no-usage-{}", uuid::Uuid::new_v4().simple());
        let work = std::env::temp_dir().join(format!("kkagent-nousage-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&work).unwrap();
        {
            let db = state.transcript.lock().await;
            db.create_session(&sid, "test-model", work.to_str().unwrap())
                .unwrap();
            // A transcript big enough that a chars/4 estimate looks like a
            // context size far beyond any window.
            for i in 0..40 {
                let body = serde_json::json!([{
                    "type": "text",
                    "text": format!("message {i} {}", "x".repeat(4_000)),
                }]);
                db.append_message(&sid, "user", &body.to_string(), None)
                    .unwrap();
            }
        }
        assert!(
            !state.sessions.lock().await.contains_key(&sid),
            "precondition: the session is not loaded"
        );

        let payload = handle_rpc_call(
            state.clone(),
            "session.resume",
            Some(serde_json::json!({ "session_id": sid })),
            rpc_event_sink(),
        )
        .await
        .unwrap();

        assert!(
            payload.get("last_step_usage").is_none(),
            "no measurement exists for an unloaded session: {payload}"
        );
        assert_eq!(
            payload["usage"]["input_tokens"], 0,
            "session totals stay empty instead of holding an estimate"
        );

        let _ = SessionStore::open_default().delete(&sid);
        let _ = std::fs::remove_dir_all(&work);
    }

    /// A delegated run that finishes while the session is idle must still
    /// land in the session's totals: an idle session has no agent loop and no
    /// event pump, so the hook absorbs the spend and publishes the new
    /// totals itself.
    #[tokio::test]
    async fn idle_session_absorbs_delegated_usage() {
        let state = test_server_state().await;
        let sid = format!("idle-delegated-{}", uuid::Uuid::new_v4().simple());
        let work = std::env::temp_dir().join(format!("kkagent-idle-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&work).unwrap();
        let session = Session::new(
            sid.clone(),
            work.clone(),
            PermissionMode::Manual,
            "test-model".into(),
        );
        state.sessions.lock().await.insert(sid.clone(), session);

        kkagent_tools::task_notify::global_hub().report_delegated_usage(
            &sid,
            kkagent_tools::task_notify::DelegatedUsage {
                model: "test-model".into(),
                calls: 5,
                model_usage: kkagent_protocol::TokenUsage::from_buckets(
                    3_000,
                    250,
                    0,
                    0,
                    Some(true),
                ),
            },
        );
        absorb_idle_delegated_usage(&state, &sid).await;

        {
            let sessions = state.sessions.lock().await;
            let session = sessions.get(&sid).expect("session still loaded");
            assert_eq!(
                session.usage.snapshot().input_tokens,
                3_000,
                "the idle session absorbed the child's spend"
            );
            assert_eq!(session.usage.snapshot().steps, 5);
            let subagent = session
                .usage
                .by_model_entries()
                .into_iter()
                .find(|e| e.location == kkagent_core::usage::usage_location::SUBAGENT)
                .expect("a subagent row");
            assert_eq!(subagent.input_tokens, 3_000);
        }

        // Absorbing twice must not double-count — the queue was drained.
        absorb_idle_delegated_usage(&state, &sid).await;
        {
            let sessions = state.sessions.lock().await;
            assert_eq!(
                sessions.get(&sid).unwrap().usage.snapshot().input_tokens,
                3_000
            );
        }

        let _ = SessionStore::open_default().delete(&sid);
        let _ = std::fs::remove_dir_all(&work);
    }

    /// A delegated run that reports while a turn owns the session is replayed
    /// when the turn checks the session back in. The hook is one-shot and only
    /// fires once, so without the replay a subagent finishing during the turn's
    /// tail stayed in the hub and `/usage` kept under-reporting it.
    #[tokio::test]
    async fn a_report_that_arrives_during_a_turn_is_replayed_at_checkin() {
        let state = test_server_state().await;
        let sid = format!("busy-delegated-{}", uuid::Uuid::new_v4().simple());
        let work = std::env::temp_dir().join(format!("kkagent-busy-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&work).unwrap();
        let session = Session::new(
            sid.clone(),
            work.clone(),
            PermissionMode::Manual,
            "test-model".into(),
        );
        state.sessions.lock().await.insert(sid.clone(), session);

        // Take the turn permit, then take the session out of the map the way a
        // turn does: the hook sees a busy session and must not drop the report.
        let permit = state.turn_locks.try_acquire(&sid).await.expect("permit");
        let session = state
            .sessions
            .lock()
            .await
            .remove(&sid)
            .expect("session checked out");
        kkagent_tools::task_notify::global_hub().report_delegated_usage(
            &sid,
            kkagent_tools::task_notify::DelegatedUsage {
                model: "test-model".into(),
                calls: 2,
                model_usage: kkagent_protocol::TokenUsage::from_buckets(
                    9_000,
                    400,
                    0,
                    0,
                    Some(true),
                ),
            },
        );
        absorb_idle_delegated_usage(&state, &sid).await;
        assert!(
            state.pending_usage_absorb.lock().await.contains(&sid),
            "a busy session must be remembered for replay"
        );

        // The turn finishes: the session is checked back in, the report is
        // folded and the new totals are published. No explicit replay call —
        // `checkin_session` is what every turn path (RPC, HTTP, its several
        // exits) goes through, so that is where the replay has to happen; a
        // test that called the replay itself could not see the RPC path
        // missing it.
        state.checkin_session(&sid, session).await;
        {
            let sessions = state.sessions.lock().await;
            let session = sessions.get(&sid).expect("session checked in");
            assert_eq!(
                session.usage.snapshot().input_tokens,
                9_000,
                "the report survived the turn and was folded at checkin"
            );
            assert_eq!(session.usage.snapshot().steps, 2);
        }
        assert!(
            !state.pending_usage_absorb.lock().await.contains(&sid),
            "the replay is one-shot too"
        );
        // It is durable too: the absorb ran outside a turn, so nothing else
        // would have written these tokens to `state.json`. Compare against the
        // in-memory snapshot so the assertion is about durability, not about
        // which buckets the delegated fold puts in `total_consumed`.
        let in_memory = state
            .sessions
            .lock()
            .await
            .get(&sid)
            .expect("session checked in")
            .usage
            .persisted()
            .total_consumed;
        let persisted = kkagent_core::session::load_persisted_usage(&sid, &work);
        assert!(
            in_memory > 0,
            "the delegated report must have moved the lifetime total"
        );
        assert_eq!(
            persisted.total_consumed, in_memory,
            "the delegated spend outlives a restart"
        );
        // Replaying again must not double-count.
        state.replay_pending_usage_absorb(&sid).await;
        {
            let sessions = state.sessions.lock().await;
            assert_eq!(
                sessions.get(&sid).unwrap().usage.snapshot().input_tokens,
                9_000
            );
        }
        drop(permit);
        state.turn_locks.remove(&sid).await;
        let _ = SessionStore::open_default().delete(&sid);
        let _ = std::fs::remove_dir_all(&work);
    }

    /// Resuming must report the numbers the provider actually reported before
    /// the restart: they are persisted in `state.json` alongside todos/plan, so
    /// the client gets real usage instead of zeros.
    #[tokio::test]
    async fn resume_reads_the_persisted_provider_usage() {
        let state = test_server_state().await;
        let sid = format!("resume-usage-{}", uuid::Uuid::new_v4().simple());
        let work = std::env::temp_dir().join(format!("kkagent-usage-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&work).unwrap();
        {
            let db = state.transcript.lock().await;
            db.create_session(&sid, "test-model", work.to_str().unwrap())
                .unwrap();
        }
        // Boot the session once so its `state.json` exists, record a
        // provider-measured step, and persist it the way a turn end does.
        {
            let session_store = SessionStore::open_default();
            let summary = session_store
                .get(&sid)
                .or_else(|_| session_store.create(&sid, &work))
                .unwrap();
            let session_dir = PathBuf::from(&summary.session_dir);
            let mut metadata = kkagent_core::session::SessionMetadataService::load_or_create(
                &session_dir,
                &sid,
                &work,
            )
            .unwrap();
            let persisted = kkagent_core::usage::PersistedUsage {
                total: kkagent_core::usage::UsageSnapshot {
                    input_tokens: 1_200,
                    output_tokens: 340,
                    cache_creation_input_tokens: 0,
                    cache_read_input_tokens: 0,
                    input_includes_cache: Some(true),
                    steps: 7,
                    turns: 3,
                },
                last_step: kkagent_core::usage::UsageSnapshot {
                    input_tokens: 120,
                    output_tokens: 30,
                    cache_creation_input_tokens: 0,
                    cache_read_input_tokens: 0,
                    input_includes_cache: Some(true),
                    steps: 1,
                    turns: 0,
                },
                by_model: vec![kkagent_protocol::ModelUsageEntry {
                    model: "test-model".into(),
                    location: "main".into(),
                    calls: 7,
                    input_tokens: 1_200,
                    output_tokens: 340,
                    cache_creation_input_tokens: 0,
                    cache_read_input_tokens: 0,
                    input_includes_cache: Some(true),
                }],
                // The lifetime spend as recorded, so the resumed session's
                // per-turn baseline matches.
                total_consumed: 1_540,
                // No compaction happened in this session: the measurement above
                // is the number the client shows.
                context_estimate: None,
            };
            let mut custom = metadata.read().custom.clone();
            custom.insert("usage".into(), serde_json::to_value(&persisted).unwrap());
            metadata
                .update(
                    kkagent_core::session::SessionMetaPatch {
                        custom: Some(custom),
                        ..Default::default()
                    },
                    false,
                )
                .unwrap();
        }

        let payload = handle_rpc_call(
            state.clone(),
            "session.resume",
            Some(serde_json::json!({ "session_id": sid })),
            rpc_event_sink(),
        )
        .await
        .unwrap();

        assert_eq!(
            payload["usage"]["input_tokens"], 1_200,
            "totals come back from disk: {payload}"
        );
        assert_eq!(payload["usage"]["steps"], 7);
        assert_eq!(
            payload["last_step_usage"]["input_tokens"], 120,
            "the last provider step is the context size: {payload}"
        );
        assert_eq!(payload["last_step_usage"]["output_tokens"], 30);
        assert_eq!(
            payload["by_model"][0]["model"], "test-model",
            "/usage keeps its per-model rows across a restart: {payload}"
        );
        assert!(
            payload.get("context_estimate").is_none(),
            "a measured step is the number to show, not an estimate: {payload}"
        );

        let _ = SessionStore::open_default().delete(&sid);
        let _ = std::fs::remove_dir_all(&work);
    }

    /// A session that was compacted and then resumed before its next LLM call
    /// has no provider measurement — `last_step` was invalidated by the
    /// compaction. The payload carries the estimate of the compressed history
    /// so the footer shows a real size instead of `0%`.
    #[tokio::test]
    async fn resume_after_compaction_carries_the_context_estimate() {
        let state = test_server_state().await;
        let sid = format!("resume-est-{}", uuid::Uuid::new_v4().simple());
        let work = std::env::temp_dir().join(format!("kkagent-est-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&work).unwrap();
        {
            let db = state.transcript.lock().await;
            db.create_session(&sid, "test-model", work.to_str().unwrap())
                .unwrap();
        }
        {
            let session_store = SessionStore::open_default();
            let summary = session_store
                .get(&sid)
                .or_else(|_| session_store.create(&sid, &work))
                .unwrap();
            let session_dir = PathBuf::from(&summary.session_dir);
            let mut metadata = kkagent_core::session::SessionMetadataService::load_or_create(
                &session_dir,
                &sid,
                &work,
            )
            .unwrap();
            // Exactly what the compaction paths persist: totals kept, the
            // last measured step cleared, and the estimate alongside it.
            let persisted = kkagent_core::usage::PersistedUsage {
                total: kkagent_core::usage::UsageSnapshot {
                    input_tokens: 900_000,
                    output_tokens: 40_000,
                    cache_creation_input_tokens: 0,
                    cache_read_input_tokens: 0,
                    input_includes_cache: Some(true),
                    steps: 30,
                    turns: 9,
                },
                last_step: kkagent_core::usage::UsageSnapshot::default(),
                by_model: Vec::new(),
                total_consumed: 940_000,
                context_estimate: Some(37_500),
            };
            let mut custom = metadata.read().custom.clone();
            custom.insert("usage".into(), serde_json::to_value(&persisted).unwrap());
            metadata
                .update(
                    kkagent_core::session::SessionMetaPatch {
                        custom: Some(custom),
                        ..Default::default()
                    },
                    false,
                )
                .unwrap();
        }

        let payload = handle_rpc_call(
            state.clone(),
            "session.resume",
            Some(serde_json::json!({ "session_id": sid })),
            rpc_event_sink(),
        )
        .await
        .unwrap();

        assert!(
            payload.get("last_step_usage").is_none(),
            "compaction invalidated the measurement: {payload}"
        );
        assert_eq!(
            payload["context_estimate"], 37_500,
            "the compressed history's estimate reaches the client: {payload}"
        );
        assert_eq!(
            payload["usage"]["input_tokens"], 900_000,
            "cumulative spend is untouched by compaction: {payload}"
        );

        let _ = SessionStore::open_default().delete(&sid);
        let _ = std::fs::remove_dir_all(&work);
    }
}

#[cfg(test)]
mod cron_rpc_tests {
    use super::runtime_http_tests::{rpc_event_sink, test_server_state};
    use super::*;

    #[tokio::test]
    async fn cron_list_and_delete_round_trip() {
        let state = test_server_state().await;
        let job = state
            .cron
            .create(
                "10s".into(),
                "ping the user".into(),
                false,
                Some("sess-cron".into()),
            )
            .await
            .expect("create cron job");

        let listed = handle_rpc_call(state.clone(), "cron.list", None, rpc_event_sink())
            .await
            .expect("cron.list");
        let jobs = listed["jobs"].as_array().expect("jobs array");
        assert!(jobs.iter().any(|item| item["id"] == job.id));
        let matched = jobs
            .iter()
            .find(|item| item["id"] == job.id)
            .expect("created job in list");
        assert_eq!(matched["prompt"], "ping the user");
        assert_eq!(matched["session_id"], "sess-cron");
        assert_eq!(matched["recurring"], false);

        let deleted = handle_rpc_call(
            state.clone(),
            "cron.delete",
            Some(serde_json::json!({ "id": job.id })),
            rpc_event_sink(),
        )
        .await
        .expect("cron.delete");
        assert_eq!(deleted["ok"], true);

        let listed = handle_rpc_call(state.clone(), "cron.list", None, rpc_event_sink())
            .await
            .expect("cron.list after delete");
        let jobs = listed["jobs"].as_array().expect("jobs array");
        assert!(!jobs.iter().any(|item| item["id"] == job.id));

        let missing = handle_rpc_call(
            state,
            "cron.delete",
            Some(serde_json::json!({ "id": job.id })),
            rpc_event_sink(),
        )
        .await
        .expect_err("unknown cron id");
        assert_eq!(missing.0, -32000);
        assert!(missing.1.contains("Unknown cron id"));
    }
}

#[cfg(test)]
mod mcp_daemon_lifecycle_tests {
    use super::*;

    fn sample_state(
        phase: McpDaemonPhase,
        claimed_at_unix: u64,
        start_token: &str,
    ) -> McpDaemonState {
        McpDaemonState {
            pid: std::process::id(),
            addr: "127.0.0.1:1".into(),
            tunnel_id: None,
            phase,
            claimed_at_unix,
            start_token: start_token.into(),
        }
    }

    #[test]
    fn starting_live_pid_kept_during_grace_without_healthz() {
        let state = sample_state(McpDaemonPhase::Starting, 100, "lstart:test");
        assert!(mcp_daemon_state_should_keep(
            &state,
            true,
            false,
            100 + MCP_DAEMON_STARTUP_GRACE_SECS
        ));
        assert!(!mcp_daemon_state_should_keep(
            &state,
            true,
            false,
            100 + MCP_DAEMON_STARTUP_GRACE_SECS + 1
        ));
        assert!(!mcp_daemon_state_should_keep(&state, false, false, 100));
    }

    #[test]
    fn dead_or_mismatched_identity_is_always_stale() {
        let state = sample_state(McpDaemonPhase::Running, 1, "lstart:test");
        assert!(!mcp_daemon_state_should_keep(&state, false, true, 999));
    }

    #[test]
    fn running_identity_kept_even_if_healthz_blips() {
        let state = sample_state(McpDaemonPhase::Running, 1, "lstart:test");
        assert!(mcp_daemon_state_should_keep(&state, true, false, 999_999));
        assert!(mcp_daemon_state_should_keep(&state, true, true, 999_999));
    }

    #[test]
    fn claim_is_atomic_and_unix_mode_is_0600() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mcp-http-daemon.json");
        let state = McpDaemonState {
            pid: 42,
            addr: "127.0.0.1:8788".into(),
            tunnel_id: None,
            phase: McpDaemonPhase::Starting,
            claimed_at_unix: 10,
            start_token: "lstart:fixture".into(),
        };
        claim_mcp_daemon_state_at(&path, &state).unwrap();
        let err = claim_mcp_daemon_state_at(&path, &state).unwrap_err();
        assert!(
            err.to_string().contains("exists")
                || err
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|e| e.kind() == std::io::ErrorKind::AlreadyExists),
            "second claim must fail atomically: {err}"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let loaded = read_mcp_daemon_state_at(&path).unwrap();
        assert_eq!(loaded.pid, 42);
        assert_eq!(loaded.phase, McpDaemonPhase::Starting);
        assert_eq!(loaded.start_token, "lstart:fixture");
    }

    #[tokio::test]
    async fn legacy_state_without_start_token_is_deleted_without_kill() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mcp-http-daemon.json");
        std::fs::write(
            &path,
            r#"{"pid":1,"addr":"127.0.0.1:1","tunnel_id":null,"phase":"running","claimed_at_unix":1}"#,
        )
        .unwrap();
        assert!(clear_mcp_daemon_state_if_stale_at(&path).await.is_none());
        assert!(!path.exists(), "legacy state must be removed");
    }

    #[tokio::test]
    async fn alive_pid_with_mismatched_identity_is_deleted_without_kill() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mcp-http-daemon.json");
        let pid = std::process::id();
        let state = McpDaemonState {
            pid,
            addr: "127.0.0.1:1".into(),
            tunnel_id: None,
            phase: McpDaemonPhase::Running,
            claimed_at_unix: 1,
            start_token: "lstart:definitely-not-this-process".into(),
        };
        write_mcp_daemon_state_at(&path, &state).unwrap();
        assert!(
            clear_mcp_daemon_state_if_stale_at(&path).await.is_none(),
            "mismatched identity must be treated as stale"
        );
        assert!(!path.exists());
        // If cleanup had signalled us, this assertion would never run.
        assert_eq!(std::process::id(), pid);
    }

    #[tokio::test]
    async fn running_daemon_with_matching_identity_kept_when_healthz_fails() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mcp-http-daemon.json");
        let pid = std::process::id();
        let start_token = mcp_daemon_process_start_token(pid).expect("fingerprint self");
        let state = McpDaemonState {
            pid,
            // Nothing listens here → healthz fails.
            addr: "127.0.0.1:1".into(),
            tunnel_id: None,
            phase: McpDaemonPhase::Running,
            claimed_at_unix: 1,
            start_token,
        };
        write_mcp_daemon_state_at(&path, &state).unwrap();
        let kept = clear_mcp_daemon_state_if_stale_at(&path)
            .await
            .expect("matching Running daemon must be kept through healthz blips");
        assert_eq!(kept.pid, pid);
        assert!(path.exists());
    }

    #[tokio::test]
    async fn cleanup_does_not_signal_mismatched_identity() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mcp-http-daemon.json");
        let pid = std::process::id();
        let state = McpDaemonState {
            pid,
            addr: "127.0.0.1:1".into(),
            tunnel_id: None,
            phase: McpDaemonPhase::Starting,
            claimed_at_unix: unix_now_secs(),
            start_token: "lstart:wrong".into(),
        };
        write_mcp_daemon_state_at(&path, &state).unwrap();
        cleanup_failed_mcp_daemon_launch(&state, &path).await;
        assert!(!path.exists());
        assert_eq!(
            std::process::id(),
            pid,
            "cleanup must not SIGTERM a mismatched identity"
        );
    }
}

#[cfg(test)]
mod host_tests;
#[cfg(test)]
mod role_tests;
