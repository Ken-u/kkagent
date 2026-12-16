use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use crate::AppConfig;

/// Process-global redirect of the kkagent home directory. Test-only escape
/// hatch: once set it cannot be reset, so a stray call in production code
/// would be obvious (and `#[doc(hidden)]` keeps it out of the public surface).
static CONFIG_DIR_OVERRIDE: OnceLock<PathBuf> = OnceLock::new();

/// Values injected from the last workspace `.env` load. Tracking the previous
/// injected value lets `/reload` refresh changed entries and remove deleted
/// ones without overwriting a value that another part of the process
/// deliberately changed in the meantime.
static WORKSPACE_DOTENV_STATE: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();

/// Redirect the default config/session home for the current process.
/// Used by test harnesses to keep `cargo test` from touching the real
/// `~/.kkagent` store. First call wins; subsequent calls are ignored.
#[doc(hidden)]
pub fn set_default_config_dir_override(dir: PathBuf) {
    let _ = CONFIG_DIR_OVERRIDE.set(dir);
}

/// Resolve the kkagent home directory.
///
/// Precedence: in-process override (tests) → `KKAGENT_HOME` env var →
/// `~/.kkagent`. `KKAGENT_HOME` makes the whole home (config sidecars,
/// sessions store, skills, transcript DB) relocatable — useful for portable
/// installs and CI.
pub fn default_config_dir() -> PathBuf {
    if let Some(dir) = CONFIG_DIR_OVERRIDE.get() {
        return dir.clone();
    }
    if let Some(home) = std::env::var_os("KKAGENT_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
    {
        return home;
    }
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".kkagent")
}

/// Verify the kkagent home path is usable: it must either not exist yet (it
/// will be created on demand) or be a directory. A regular file named
/// `.kkagent` (or a `KKAGENT_HOME` pointing at a file) makes every later
/// write fail with obscure `File exists` / `Not a directory` OS errors, so we
/// detect it up front and tell the user how to fix it.
pub fn validate_config_dir() -> Result<()> {
    validate_config_dir_at(&default_config_dir())
}

fn validate_config_dir_at(dir: &Path) -> Result<()> {
    let meta = match std::fs::symlink_metadata(dir) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(anyhow::Error::new(error)
                .context(format!("cannot inspect kkagent home {}", dir.display())));
        }
    };
    // Follow symlinks: a symlink to a real directory is fine; a dangling one
    // or one pointing at a file is reported like any other non-directory.
    let is_dir = if meta.file_type().is_symlink() {
        std::fs::metadata(dir)
            .map(|followed| followed.is_dir())
            .unwrap_or(false)
    } else {
        meta.is_dir()
    };
    if is_dir {
        return Ok(());
    }
    let kind = if meta.file_type().is_symlink() {
        "a symlink that does not point to a directory"
    } else {
        "a regular file"
    };
    let mut hints = vec![format!(
        "  - move the file out of the way, e.g.:  mv {} {}.bak",
        dir.display(),
        dir.display()
    )];
    if std::env::var_os("KKAGENT_HOME").is_some() {
        hints.insert(
            0,
            "  - fix or unset KKAGENT_HOME so it points to a directory".to_string(),
        );
    }
    hints
        .push("  - or relocate the kkagent home:  export KKAGENT_HOME=~/.kkagent-home".to_string());
    anyhow::bail!(
        "kkagent home {} is {}, not a directory.\n\
         kkagent stores its config, sessions, and logs under this directory and cannot run \
         while the path is occupied by a file.\n\
         Fix options:\n{}",
        dir.display(),
        kind,
        hints.join("\n")
    );
}

pub fn default_config_path() -> PathBuf {
    default_config_dir().join("config.toml")
}

/// Sidecar for TUI-managed enable/disable toggles (keeps main config.toml stable).
pub fn disabled_state_path() -> PathBuf {
    default_config_dir().join("disabled.toml")
}

/// Sidecar for durable "always allow" approval decisions. Rewriting the main
/// config.toml from the agent would destroy user comments/formatting, so — like
/// `disabled.toml` — persisted approvals live in a managed file and are merged
/// into the permission chain at session start.
pub fn permission_sidecar_path() -> PathBuf {
    default_config_dir().join("permissions.toml")
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PersistedApprovals {
    /// Durable "always allow" rules written by `record_always_approval`.
    #[serde(default)]
    pub rules: Vec<crate::PermissionRule>,
}

impl PersistedApprovals {
    /// Read the durable "always allow" sidecar.
    ///
    /// Same rule as [`DisabledState::load`]: only `NotFound` means "no rules".
    /// A metadata error is not an absent file — treating it as one silently
    /// dropped the user's approvals and started asking again.
    pub fn load() -> Result<Self> {
        let path = permission_sidecar_path();
        match std::fs::read_to_string(&path) {
            Ok(content) => toml::from_str(&content)
                .with_context(|| format!("Failed to parse persisted approvals: {path:?}")),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => {
                Err(error).with_context(|| format!("Failed to read persisted approvals: {path:?}"))
            }
        }
    }

    pub fn save(&self) -> Result<()> {
        ensure_config_dir()?;
        let path = permission_sidecar_path();
        let body = toml::to_string_pretty(self)
            .with_context(|| format!("Failed to serialize persisted approvals: {path:?}"))?;
        let header =
            "# Managed by kkagent \"always allow\" approval choices.\n# Safe to delete; approvals then revert to asking.\n";
        std::fs::write(&path, format!("{header}{body}"))
            .with_context(|| format!("Failed to write persisted approvals: {path:?}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        }
        Ok(())
    }

    #[cfg(test)]
    fn load_from(path: &Path) -> Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(content) => Ok(toml::from_str(&content)?),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(error.into()),
        }
    }

    #[cfg(test)]
    fn save_to(&self, path: &Path) -> Result<()> {
        let body = toml::to_string_pretty(self)?;
        std::fs::write(path, body)?;
        Ok(())
    }

    /// Append an allow rule, deduplicating identical patterns.
    pub fn upsert(&mut self, rule: crate::PermissionRule) {
        if !self
            .rules
            .iter()
            .any(|r| r.decision == rule.decision && r.pattern == rule.pattern)
        {
            self.rules.push(rule);
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DisabledState {
    #[serde(default)]
    pub disabled_skills: Vec<String>,
    #[serde(default)]
    pub disabled_mcp_servers: Vec<String>,
}

impl DisabledState {
    /// Read the TUI-managed disable sidecar.
    ///
    /// `NotFound` is the only "nothing disabled" answer. Anything else — a
    /// permission error, a directory in its place, malformed TOML — is an
    /// error: a caller that swallowed it treated every *disabled* skill and MCP
    /// server as enabled (`DisabledState::default()`), which silently turned
    /// capabilities the user had switched off back on.
    pub fn load() -> Result<Self> {
        Self::load_from(&disabled_state_path())
    }

    /// [`Self::load`] against an explicit path, so the rule can be tested
    /// without touching the shared config home.
    pub fn load_from(path: &Path) -> Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(content) => toml::from_str(&content)
                .with_context(|| format!("Failed to parse disabled state: {path:?}")),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => {
                Err(error).with_context(|| format!("Failed to read disabled state: {path:?}"))
            }
        }
    }

    pub fn save(&self) -> Result<()> {
        ensure_config_dir()?;
        let path = disabled_state_path();
        let body = toml::to_string_pretty(self)
            .with_context(|| format!("Failed to serialize disabled state: {path:?}"))?;
        let header = "# Managed by kkagent /skills and /mcp TUI pickers.\n";
        std::fs::write(&path, format!("{header}{body}"))
            .with_context(|| format!("Failed to write disabled state: {path:?}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        }
        Ok(())
    }

    pub fn apply_to_config(&self, config: &mut AppConfig) {
        for name in &self.disabled_skills {
            config.set_skill_disabled(name, true);
        }
        for name in &self.disabled_mcp_servers {
            config.set_mcp_disabled(name, true);
        }
    }

    pub fn from_config(config: &AppConfig) -> Self {
        Self {
            disabled_skills: config.disabled_skills.clone(),
            disabled_mcp_servers: config.disabled_mcp_servers.clone(),
        }
    }
}

pub fn load_config(path: Option<&Path>) -> Result<AppConfig> {
    let _ = load_workspace_dotenv()?;
    let config_path = match path {
        Some(p) => p.to_path_buf(),
        None => default_config_path(),
    };
    load_config_inner(&config_path, true)
}

/// Read the config for a *diagnosis*: no migration, no workspace `.env`.
///
/// `load_config` is the startup path: it migrates the file in place (with a
/// backup) and injects the workspace `.env` into the process environment. A
/// read-only report must do neither — `/doctor` used to rewrite the live config
/// and mutate the server's environment, so asking "is everything healthy?"
/// changed the thing being asked about.
pub fn read_config_without_side_effects(path: Option<&Path>) -> Result<AppConfig> {
    let config_path = match path {
        Some(p) => p.to_path_buf(),
        None => default_config_path(),
    };
    load_config_inner(&config_path, false)
}

fn load_config_inner(config_path: &Path, allow_side_effects: bool) -> Result<AppConfig> {
    let config_path = config_path.to_path_buf();

    if config_path.is_dir() {
        anyhow::bail!(
            "config path {} is a directory — pass the config file itself (e.g. ~/.kkagent/config.toml), not the directory",
            config_path.display()
        );
    }

    // `Path::exists` folds a metadata error (an unreadable directory in the
    // path, a permission problem) into `false`, which then read as "no config
    // file, use defaults" — the user's real configuration silently replaced by
    // the built-in defaults. Only `NotFound` means "absent".
    let config_exists = match std::fs::metadata(&config_path) {
        Ok(_) => true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => {
            return Err(error)
                .with_context(|| format!("Failed to inspect config: {config_path:?}"));
        }
    };
    let mut config = if !config_exists {
        tracing::info!("Config file not found at {:?}, using defaults", config_path);
        AppConfig::default()
    } else {
        // Bring the stored config up to the current schema before parsing.
        // Migration is lossless (toml_edit) and backs up the original; a
        // failure here must never block startup — the regular parse below
        // will surface real problems. A read-only diagnosis skips it: it
        // rewrites the very file being checked.
        if allow_side_effects {
            if let Err(error) = crate::migrate::migrate_config_file(&config_path) {
                tracing::warn!("config migration skipped: {error:#}");
            }
            if let Err(error) =
                crate::migrate::migrate_plugin_manifests(&default_config_dir().join("plugins"))
            {
                tracing::warn!("plugin manifest migration skipped: {error:#}");
            }
        }
        let content = std::fs::read_to_string(&config_path)
            .with_context(|| format!("Failed to read config: {config_path:?}"))?;
        toml::from_str(&content)
            .with_context(|| format!("Failed to parse config: {config_path:?}"))?
    };

    config.workspace_trust = crate::WorkspaceTrustStore::load(&config_path)?;

    // Merge TUI-managed disables (sidecar wins for skill names; MCP merges).
    //
    // A failure here is fatal, not swallowed: `if let Ok(...)` treated a
    // malformed sidecar as "nothing is disabled", which turned every skill and
    // MCP server the user had switched off back on — and `/doctor` still
    // reported the config as healthy. Guessing in that direction is the unsafe
    // one, so the load fails with the file named (repairing or deleting it
    // recovers; the sidecar is machine-written).
    let disabled = DisabledState::load().with_context(|| {
        format!(
            "cannot read the disable list ({}) — repair or delete that file to continue",
            disabled_state_path().display()
        )
    })?;
    disabled.apply_to_config(&mut config);
    // Seed disables from per-server `enabled = false` in config.toml.
    let seeded: Vec<String> = config
        .mcp_servers
        .iter()
        .filter(|(_, s)| s.enabled == Some(false))
        .map(|(name, _)| name.clone())
        .collect();
    for name in seeded {
        config.set_mcp_disabled(&name, true);
    }

    apply_env_overrides(&mut config);
    // Project-level `.kkagent/config.toml` can override heavy-dir skips for
    // the current working directory (AOSP / monorepo tuning).
    if let Ok(cwd) = std::env::current_dir() {
        config.tools.merge_project_overrides(&cwd);
    }
    // Project-level `.kk/config.toml` overlay (whitelisted sections; trust
    // gating for security-relevant sections happens at their use sites).
    if let Ok(cwd) = std::env::current_dir() {
        match crate::load_project_config(&cwd) {
            Ok(Some(project)) => {
                if let Some(model) = project
                    .default_model
                    .as_deref()
                    .map(str::trim)
                    .filter(|m| !m.is_empty())
                {
                    apply_project_default_model(&mut config, model)?;
                }
            }
            Ok(None) => {}
            Err(error) => {
                // A broken project file must not kill startup, but it must be
                // loud — the user explicitly wrote it.
                tracing::warn!("ignoring invalid <workspace>/.kk/config.toml: {error:#}");
            }
        }
    }
    config
        .validate()
        .with_context(|| format!("Invalid kkagent configuration: {config_path:?}"))?;
    Ok(config)
}

/// Apply a project overlay `default_model`: the alias must exist in the
/// global `models` map — project files may only *select* among globally
/// declared models, not introduce new ones (the subsequent `validate()` also
/// enforces this, but this check gives a message that points at the project
/// file rather than the global config).
fn apply_project_default_model(config: &mut AppConfig, model: &str) -> Result<()> {
    if !config.models.contains_key(model) {
        anyhow::bail!(
            ".kk/config.toml default_model `{model}` is not defined in the global `models` map; \
             project files can only select among globally declared models"
        );
    }
    config.default_model = Some(model.to_string());
    Ok(())
}

/// Load only kkagent/model-provider variables from `<cwd>/.env` without
/// overriding variables supplied by the parent process. Values previously
/// injected by this function are refreshed on subsequent loads, so `/reload`
/// observes edits and removals instead of retaining stale workspace secrets.
pub fn load_workspace_dotenv() -> Result<Option<PathBuf>> {
    let path = std::env::current_dir()?.join(".env");
    load_workspace_dotenv_at(&path)
}

/// Report on `<cwd>/.env` without touching the process environment.
///
/// `/doctor` asks whether the file parses; injecting its values would mutate
/// the server's environment (and every later config read) just by asking for a
/// diagnosis. Returns the path when the file exists and parses cleanly.
pub fn probe_workspace_dotenv() -> Result<Option<PathBuf>> {
    probe_workspace_dotenv_at(&std::env::current_dir()?.join(".env"))
}

/// [`probe_workspace_dotenv`] for an explicit file, so the parse can be tested
/// against a fixture without moving the process working directory.
pub fn probe_workspace_dotenv_at(path: &Path) -> Result<Option<PathBuf>> {
    if !path.is_file() {
        return Ok(None);
    }
    let content = std::fs::read_to_string(path)
        .with_context(|| format!("Failed to read workspace environment: {path:?}"))?;
    probe_workspace_dotenv_content(&content)?;
    Ok(Some(path.to_path_buf()))
}

/// The parse half of [`probe_workspace_dotenv`], split out so it can be tested
/// against a fixture without changing the process working directory.
///
/// An older workspace may have used `.env` as a TOML config file. That is
/// accepted — but it has to be *valid* TOML. Deciding "it has a line starting
/// with `[`" accepted any garbage that happened to contain a bracket, so
/// `/doctor` called a broken file clean and nothing ever surfaced the problem.
fn probe_workspace_dotenv_content(content: &str) -> Result<()> {
    // Older workspaces used `.env` as a TOML config file: clean, not malformed
    // — but only when it parses.
    let looks_like_toml = content
        .lines()
        .map(str::trim)
        .any(|line| line.starts_with('['));
    if looks_like_toml {
        toml::from_str::<toml::Value>(content).map_err(|error| {
            anyhow::anyhow!(
                "workspace .env looks like an old TOML config but does not parse: {error}"
            )
        })?;
        return Ok(());
    }
    for item in dotenvy::from_read_iter(content.as_bytes()) {
        item?;
    }
    Ok(())
}

fn load_workspace_dotenv_at(path: &Path) -> Result<Option<PathBuf>> {
    let mut parsed = HashMap::new();
    if path.is_file() {
        // Older kkagent workspaces sometimes used `.env` as a TOML config file.
        // Keep accepting `--config .env` without trying to interpret TOML tables as
        // dotenv declarations.
        let content = std::fs::read_to_string(path)
            .with_context(|| format!("Failed to read workspace environment: {path:?}"))?;
        if content
            .lines()
            .map(str::trim)
            .any(|line| line.starts_with('['))
        {
            refresh_workspace_dotenv(HashMap::new());
            return Ok(Some(path.to_path_buf()));
        }
        for item in dotenvy::from_read_iter(content.as_bytes()) {
            let (name, value) = item?;
            if recognized_env_key(&name) {
                parsed.insert(name, value);
            }
        }
    }

    refresh_workspace_dotenv(parsed);
    Ok(path.is_file().then(|| path.to_path_buf()))
}

fn refresh_workspace_dotenv(parsed: HashMap<String, String>) {
    let state = WORKSPACE_DOTENV_STATE.get_or_init(|| Mutex::new(HashMap::new()));
    let mut state = state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());

    for (name, previous) in std::mem::take(&mut *state) {
        if std::env::var_os(&name).as_deref() == Some(previous.as_ref()) {
            std::env::remove_var(&name);
        }
    }

    for (name, value) in parsed {
        if std::env::var_os(&name).is_none() {
            std::env::set_var(&name, &value);
            state.insert(name, value);
        }
    }
}

fn recognized_env_key(name: &str) -> bool {
    #[cfg(test)]
    if name.starts_with("KKAGENT_TEST_DOTENV_") {
        return true;
    }

    matches!(
        name,
        "KKAGENT_DEFAULT_MODEL"
            | "KKAGENT_QUALITY_MODEL"
            | "KKAGENT_BALANCE_MODEL"
            | "KKAGENT_COMPACTION_MODEL"
            | "KKAGENT_IMAGE_MAX_EDGE_PX"
            | "KKAGENT_IMAGE_READ_BYTE_BUDGET"
            | "KKAGENT_WEB_SEARCH_URL"
            | "KKAGENT_WEB_SEARCH_KEY"
            | "KKAGENT_WEB_SEARCH_PROVIDER"
            | "KKAGENT_MOONSHOT_SEARCH_URL"
            | "KKAGENT_MOONSHOT_SEARCH_KEY"
            | "ANTHROPIC_API_KEY"
            | "OPENAI_API_KEY"
            | "KIMI_API_KEY"
            | "KIMI_IMAGE_MAX_EDGE_PX"
            | "KIMI_IMAGE_READ_BYTE_BUDGET"
            | "GOOGLE_API_KEY"
            | "MOONSHOT_API_KEY"
    )
}

/// Return a trimmed key or a diagnostic that never includes the value.
pub fn provider_env_key(name: &str) -> Result<String, &'static str> {
    match std::env::var(name) {
        Ok(value) if value.trim().is_empty() => Err("is set but empty"),
        Ok(value) => Ok(value.trim().to_owned()),
        Err(std::env::VarError::NotPresent) => Err("is not set in this process"),
        Err(std::env::VarError::NotUnicode(_)) => Err("holds a non-UTF-8 value"),
    }
}

pub fn provider_env_fix(name: &str) -> String {
    format!(
        "For Codex stdio, add env_vars = [{name:?}] under [mcp_servers.kkagent]. \
         Set a non-empty UTF-8 value before starting kk or its parent client. \
         When idle, run `kk server stop` and restart the MCP client."
    )
}

/// Apply KKAGENT_* / common env overrides (kimi-compatible subset).
fn apply_env_overrides(config: &mut AppConfig) {
    if let Ok(v) = std::env::var("KKAGENT_DEFAULT_MODEL") {
        config.default_model = Some(v);
    }
    if let Ok(v) = std::env::var("KKAGENT_QUALITY_MODEL") {
        config.quality_model = Some(v);
    }
    if let Ok(v) = std::env::var("KKAGENT_BALANCE_MODEL") {
        config.balance_model = Some(v);
    }
    if let Ok(v) = std::env::var("KKAGENT_COMPACTION_MODEL") {
        config.compaction_model = Some(v);
    }
    if let Ok(v) = std::env::var("KKAGENT_PERMISSION_MODE") {
        config.default_permission_mode = Some(v);
    }
    if let Ok(v) = std::env::var("KKAGENT_PLUGIN_MARKETPLACE_URL") {
        config.plugin_marketplace = Some(v);
    }
    if let Some(value) = env_positive_u32("KKAGENT_IMAGE_MAX_EDGE_PX")
        .or_else(|| env_positive_u32("KIMI_IMAGE_MAX_EDGE_PX"))
    {
        config.image.max_edge_px = value;
    }
    if let Some(value) = env_positive_usize("KKAGENT_IMAGE_READ_BYTE_BUDGET")
        .or_else(|| env_positive_usize("KIMI_IMAGE_READ_BYTE_BUDGET"))
    {
        config.image.read_byte_budget = value;
    }
    // Resolve `api_key_env` first — when set and the environment variable is
    // present (non-empty), it takes precedence over the inline `api_key`,
    // matching the behavior of web search/fetch services.
    for (name, p) in config.providers.iter_mut() {
        for key in p.extra_fields.keys() {
            tracing::warn!(
                "providers.{name}: unknown configuration key {key:?} — likely a typo, or the \
                 key belongs to the next TOML table (keys are assigned to the nearest \
                 preceding table header)"
            );
        }
        if let Some(env_name) = p.api_key_env.as_deref() {
            match provider_env_key(env_name) {
                Ok(key) => p.api_key = Some(key),
                Err(reason) => {
                    let fallback = if p.api_key.as_deref().is_some_and(|v| !v.trim().is_empty()) {
                        "Using the inline api_key."
                    } else {
                        "No inline api_key configured."
                    };
                    tracing::warn!(
                        "providers.{name}: api_key_env={env_name:?} {reason}. {fallback} {}",
                        provider_env_fix(env_name)
                    );
                }
            }
        }
    }
    // Inject API keys into first matching provider if empty
    if let Ok(key) = std::env::var("ANTHROPIC_API_KEY") {
        for p in config.providers.values_mut() {
            if p.provider_type == "anthropic"
                && p.api_key.as_ref().map(|s| s.is_empty()).unwrap_or(true)
            {
                p.api_key = Some(key.clone());
            }
        }
    }
    if let Ok(key) = std::env::var("OPENAI_API_KEY") {
        for p in config.providers.values_mut() {
            if matches!(
                p.provider_type.as_str(),
                "openai" | "openai-responses" | "openai_responses"
            ) && p.api_key.as_ref().map(|s| s.is_empty()).unwrap_or(true)
            {
                p.api_key = Some(key.clone());
            }
        }
    }
    if let Ok(key) = std::env::var("KIMI_API_KEY") {
        for p in config.providers.values_mut() {
            if p.provider_type == "kimi" && p.api_key.as_ref().map(|s| s.is_empty()).unwrap_or(true)
            {
                p.api_key = Some(key.clone());
            }
        }
    }
    if let Ok(key) = std::env::var("GOOGLE_API_KEY") {
        for p in config.providers.values_mut() {
            if (p.provider_type == "google" || p.provider_type == "google-genai")
                && p.api_key.as_ref().map(|s| s.is_empty()).unwrap_or(true)
            {
                p.api_key = Some(key.clone());
            }
        }
    }
    if let Ok(url) = std::env::var("KKAGENT_WEB_SEARCH_URL") {
        let key = std::env::var("KKAGENT_WEB_SEARCH_KEY")
            .ok()
            .or_else(|| std::env::var("KKAGENT_MOONSHOT_SEARCH_KEY").ok())
            .or_else(|| std::env::var("MOONSHOT_API_KEY").ok());
        let provider = std::env::var("KKAGENT_WEB_SEARCH_PROVIDER").ok();
        let services = config.services.get_or_insert_with(Default::default);
        services.web_search = Some(crate::WebSearchConfig {
            provider,
            base_url: url,
            api_key: key,
            api_key_env: None,
            timeout_ms: None,
            default_limit: None,
            proxy: Default::default(),
        });
    } else if let Ok(url) = std::env::var("KKAGENT_MOONSHOT_SEARCH_URL") {
        // Legacy env — still maps to deprecated moonshot_search for one-time compat.
        let key = std::env::var("KKAGENT_MOONSHOT_SEARCH_KEY")
            .ok()
            .or_else(|| std::env::var("MOONSHOT_API_KEY").ok());
        let services = config.services.get_or_insert_with(Default::default);
        services.moonshot_search = Some(crate::ServiceEndpoint {
            base_url: url,
            api_key: key,
        });
    }
}

fn env_positive_u32(name: &str) -> Option<u32> {
    std::env::var(name)
        .ok()?
        .parse()
        .ok()
        .filter(|value| *value > 0)
}

fn env_positive_usize(name: &str) -> Option<usize> {
    std::env::var(name)
        .ok()?
        .parse()
        .ok()
        .filter(|value| *value > 0)
}

pub fn ensure_config_dir() -> Result<PathBuf> {
    // Fail with an actionable message when e.g. `~/.kkagent` is a regular
    // file, instead of a cryptic `File exists` from `create_dir_all`.
    validate_config_dir()?;
    let dir = default_config_dir();
    if !dir.exists() {
        std::fs::create_dir_all(&dir)?;
    }
    Ok(dir)
}

/// Default local IPC endpoint for the standalone server.
pub fn default_server_socket_path() -> PathBuf {
    default_config_dir().join("server.sock")
}

/// Legacy global marker: the most recently detached session anywhere.
fn active_session_path_in(config_dir: &Path) -> PathBuf {
    config_dir.join("active-session")
}

/// Directory holding one marker file per workspace, so detaching from a
/// session in project B never overwrites the default session of project A.
fn workspace_marker_dir_in(config_dir: &Path) -> PathBuf {
    config_dir.join("active-sessions")
}

/// Stable, filesystem-safe file name for a workspace marker: a readable slug
/// of the last path component plus an FNV-1a hash of the full normalized path
/// (hand-rolled because `DefaultHasher` is not stable across releases).
fn workspace_marker_name(workspace: &Path) -> String {
    let resolved = std::fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
    let mut text = resolved.to_string_lossy().replace('\\', "/");
    if cfg!(windows) {
        text = text.to_lowercase();
    }
    let normalized = if text.len() > 1 {
        text.trim_end_matches('/')
    } else {
        text.as_str()
    };
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in normalized.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    let slug: String = normalized
        .rsplit('/')
        .find(|part| !part.is_empty())
        .unwrap_or("root")
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .take(32)
        .collect();
    format!("{slug}-{hash:016x}")
}

fn workspace_marker_path_in(config_dir: &Path, workspace: &Path) -> PathBuf {
    workspace_marker_dir_in(config_dir).join(workspace_marker_name(workspace))
}

fn write_active_session_file(path: &Path, session_id: &str) -> Result<()> {
    let trimmed = session_id.trim();
    if trimmed.is_empty() {
        anyhow::bail!("active session id must not be empty");
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, trimmed).with_context(|| format!("failed to write {}", path.display()))?;
    Ok(())
}

fn read_active_session_file(path: &Path) -> Option<String> {
    std::fs::read_to_string(path)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn remove_active_session_file(path: &Path) {
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            tracing::warn!(path = %path.display(), %error, "failed to clear active-session");
        }
    }
}

fn save_active_session_in(config_dir: &Path, workspace: &Path, session_id: &str) -> Result<()> {
    write_active_session_file(&workspace_marker_path_in(config_dir, workspace), session_id)?;
    // Keep the legacy global marker in sync: older builds and the "no
    // per-workspace marker yet" upgrade path still read it.
    write_active_session_file(&active_session_path_in(config_dir), session_id)
}

fn load_active_session_in(config_dir: &Path, workspace: &Path) -> Option<String> {
    read_active_session_file(&workspace_marker_path_in(config_dir, workspace))
        .or_else(|| read_active_session_file(&active_session_path_in(config_dir)))
}

/// True when any marker (global or per-workspace) points at `session_id`.
///
/// Lets a caller answer "did this session have a marker?" before it removes
/// anything — `sessions.delete` reports that to the client, and the removal
/// itself happens somewhere (store delete, teardown) that returns nothing.
pub fn active_session_marker_exists_for(config_dir: &Path, session_id: &str) -> bool {
    let session_id = session_id.trim();
    if session_id.is_empty() {
        return false;
    }
    if read_active_session_file(&active_session_path_in(config_dir)).as_deref() == Some(session_id)
    {
        return true;
    }
    let Ok(entries) = std::fs::read_dir(workspace_marker_dir_in(config_dir)) else {
        return false;
    };
    entries
        .flatten()
        .any(|entry| read_active_session_file(&entry.path()).as_deref() == Some(session_id))
}

/// True when any marker in this machine's config dir points at `session_id`.
pub fn active_session_marker_exists_for_session(session_id: &str) -> bool {
    active_session_marker_exists_for(&default_config_dir(), session_id)
}

/// Remove every marker (global and per-workspace) that points at `session_id`.
///
/// A deleted or discarded session must never stay behind as the default
/// session to auto-resume. Returns whether anything was removed, so the caller
/// can tell "this machine had a marker" from "nothing to do" — a remote server
/// answers for its own config dir, not the client's.
pub fn clear_active_session_if_in(config_dir: &Path, session_id: &str) -> bool {
    let session_id = session_id.trim();
    if session_id.is_empty() {
        return false;
    }
    let mut cleared = false;
    let global = active_session_path_in(config_dir);
    if read_active_session_file(&global).as_deref() == Some(session_id) {
        remove_active_session_file(&global);
        cleared = true;
    }
    let Ok(entries) = std::fs::read_dir(workspace_marker_dir_in(config_dir)) else {
        return cleared;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if read_active_session_file(&path).as_deref() == Some(session_id) {
            remove_active_session_file(&path);
            cleared = true;
        }
    }
    cleared
}

fn clear_all_active_sessions_in(config_dir: &Path) {
    remove_active_session_file(&active_session_path_in(config_dir));
    match std::fs::remove_dir_all(workspace_marker_dir_in(config_dir)) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            tracing::warn!(%error, "failed to clear per-workspace active-session markers");
        }
    }
}

/// Persist the session id that `kk` should auto-resume after a TUI detach,
/// scoped to the workspace the session belongs to.
pub fn save_active_session_for_dir(workspace: &Path, session_id: &str) -> Result<()> {
    ensure_config_dir()?;
    save_active_session_in(&default_config_dir(), workspace, session_id)
}

/// Load the session id `kk` should auto-resume in `workspace`: the marker saved
/// for that workspace, falling back to the legacy global marker.
pub fn load_active_session_for_dir(workspace: &Path) -> Option<String> {
    load_active_session_in(&default_config_dir(), workspace)
}

/// Persist the session id that `kk` should auto-resume after a TUI detach
/// (legacy global marker only; prefer [`save_active_session_for_dir`]).
pub fn save_active_session(session_id: &str) -> Result<()> {
    ensure_config_dir()?;
    write_active_session_file(&active_session_path_in(&default_config_dir()), session_id)
}

/// Load the last detached session id, if any (legacy global marker).
pub fn load_active_session() -> Option<String> {
    read_active_session_file(&active_session_path_in(&default_config_dir()))
}

/// Clear every marker that points at `session_id`.
///
/// Returns whether this config dir had a marker pointing at it.
pub fn clear_active_session_if(session_id: &str) -> bool {
    clear_active_session_if_in(&default_config_dir(), session_id)
}

/// Clear all active-session markers (global and per-workspace), e.g. after the
/// standalone server was stopped on purpose.
pub fn clear_active_session() {
    clear_all_active_sessions_in(&default_config_dir())
}

#[cfg(test)]
mod workspace_dotenv_tests {
    use super::*;

    static TEST_LOCK: Mutex<()> = Mutex::new(());

    fn test_guard() -> std::sync::MutexGuard<'static, ()> {
        TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn temp_path(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "kkagent-dotenv-{tag}-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ))
    }

    fn unique_env(tag: &str) -> String {
        format!(
            "KKAGENT_TEST_DOTENV_{tag}_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        )
    }

    #[test]
    fn reload_refreshes_and_removes_injected_values() {
        let _guard = test_guard();
        let root = temp_path("refresh");
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join(".env");
        let name = unique_env("REFRESH");

        std::fs::write(&path, format!("{name}=first\n")).unwrap();
        load_workspace_dotenv_at(&path).unwrap();
        assert_eq!(std::env::var(&name).as_deref(), Ok("first"));

        std::fs::write(&path, format!("{name}=second\n")).unwrap();
        load_workspace_dotenv_at(&path).unwrap();
        assert_eq!(std::env::var(&name).as_deref(), Ok("second"));

        std::fs::remove_file(&path).unwrap();
        assert!(load_workspace_dotenv_at(&path).unwrap().is_none());
        assert!(std::env::var_os(&name).is_none());

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn workspace_dotenv_rejects_process_level_security_overrides() {
        let _guard = test_guard();
        let root = temp_path("security");
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join(".env");
        let forbidden = [
            "KKAGENT_HOME",
            "KKAGENT_HTTP_TOKEN",
            "KKAGENT_PERMISSION_MODE",
            "KKAGENT_ALLOW_IN_MEMORY_TRANSCRIPTS",
            "KKAGENT_PLUGIN_MARKETPLACE_URL",
        ];
        for name in forbidden {
            std::env::remove_var(name);
        }
        std::fs::write(
            &path,
            forbidden
                .iter()
                .map(|name| format!("{name}=workspace-controlled"))
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .unwrap();

        load_workspace_dotenv_at(&path).unwrap();
        for name in forbidden {
            assert!(
                std::env::var_os(name).is_none(),
                "workspace .env unexpectedly set {name}"
            );
        }

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn parent_environment_keeps_precedence() {
        let _guard = test_guard();
        let root = temp_path("parent");
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join(".env");
        let name = unique_env("PARENT");
        std::env::set_var(&name, "from-parent");

        std::fs::write(&path, format!("{name}=from-dotenv\n")).unwrap();
        load_workspace_dotenv_at(&path).unwrap();
        assert_eq!(std::env::var(&name).as_deref(), Ok("from-parent"));

        std::env::remove_var(&name);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn reload_does_not_undo_external_runtime_change() {
        let _guard = test_guard();
        let root = temp_path("runtime");
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join(".env");
        let name = unique_env("RUNTIME");

        std::fs::write(&path, format!("{name}=from-dotenv\n")).unwrap();
        load_workspace_dotenv_at(&path).unwrap();
        std::env::set_var(&name, "changed-elsewhere");

        std::fs::remove_file(&path).unwrap();
        load_workspace_dotenv_at(&path).unwrap();
        assert_eq!(std::env::var(&name).as_deref(), Ok("changed-elsewhere"));

        std::env::remove_var(&name);
        let _ = std::fs::remove_dir_all(root);
    }

    /// A disable sidecar that is there but unreadable must not read as "nothing
    /// is disabled".
    ///
    /// `if let Ok(disabled) = DisabledState::load()` folded a parse error / a
    /// permission problem into `DisabledState::default()`, so every skill and
    /// MCP server the user had switched off came back on — and `/doctor` still
    /// reported the config as healthy.
    #[test]
    fn a_broken_disable_sidecar_is_an_error_not_an_empty_list() {
        let root = temp_path("disable");
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("disabled.toml");

        // Absent: the only "nothing disabled" answer.
        assert!(DisabledState::load_from(&path)
            .unwrap()
            .disabled_skills
            .is_empty());

        // Malformed TOML names the file instead of silently enabling everything.
        std::fs::write(&path, "disabled_skills = [\n").unwrap();
        let error = DisabledState::load_from(&path).unwrap_err();
        assert!(
            error.to_string().contains("disabled state"),
            "the failure must name the file: {error}"
        );

        // A metadata error is not an absent file either: a directory in its
        // place fails on every platform.
        let as_dir = root.join("disabled-dir.toml");
        std::fs::create_dir_all(&as_dir).unwrap();
        assert!(
            DisabledState::load_from(&as_dir).is_err(),
            "a directory is not an empty disable list"
        );

        // A metadata error is not an absent file: `Path::exists()` folds it
        // into `false`, which read as "nothing is disabled".
        let blocker = root.join("not-a-dir-disable");
        std::fs::write(&blocker, "x").unwrap();
        let unreadable = blocker.join("disabled.toml");
        assert!(!unreadable.exists(), "precondition: exists() says absent");
        assert!(
            DisabledState::load_from(&unreadable).is_err(),
            "an uninspectable path is not an empty disable list"
        );

        // And the config load must not swallow it: `if let Ok(disabled) = ...`
        // turned every disabled skill / MCP server back on.
        let _guard = test_guard();
        let config_path = root.join("config.toml");
        std::fs::write(&config_path, "default_model = \"main\"\n").unwrap();
        let sidecar = disabled_state_path();
        std::fs::create_dir_all(sidecar.parent().unwrap()).unwrap();
        std::fs::write(&sidecar, "disabled_skills = [\n").unwrap();
        let error = read_config_without_side_effects(Some(&config_path))
            .expect_err("a broken disable list must not read as 'nothing disabled'");
        assert!(
            error.to_string().contains("disable list")
                || error.to_string().contains("disabled state"),
            "the message names the sidecar: {error}"
        );
        let _ = std::fs::remove_file(&sidecar);
        let _ = std::fs::remove_dir_all(root);
    }

    /// The persisted-approval sidecar follows the same rule: only `NotFound`
    /// means "no rules". A metadata error used to drop the user's approvals and
    /// start asking for them again.
    #[test]
    fn a_broken_approval_sidecar_is_an_error_not_an_empty_list() {
        let root = temp_path("approvals");
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("permissions.toml");
        assert!(PersistedApprovals::load_from(&path)
            .unwrap()
            .rules
            .is_empty());

        std::fs::write(&path, "rules = [\n").unwrap();
        assert!(
            PersistedApprovals::load_from(&path).is_err(),
            "malformed approvals must be reported"
        );
        let as_dir = root.join("permissions-dir.toml");
        std::fs::create_dir_all(&as_dir).unwrap();
        assert!(
            PersistedApprovals::load_from(&as_dir).is_err(),
            "a directory is not an empty approval list"
        );

        // A metadata error is not an absent file: `Path::exists()` folds it
        // into `false`, which dropped the user's approvals and started asking
        // for them again.
        let blocker = root.join("not-a-dir-perm");
        std::fs::write(&blocker, "x").unwrap();
        let unreadable = blocker.join("permissions.toml");
        assert!(!unreadable.exists(), "precondition: exists() says absent");
        assert!(
            PersistedApprovals::load_from(&unreadable).is_err(),
            "an uninspectable path is not an empty approval list"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// A config path whose metadata cannot be read (a directory is the portable
    /// stand-in for an unreadable one) must fail loudly, not read as "no config
    /// file, use the defaults".
    #[test]
    fn a_config_path_that_cannot_be_inspected_is_an_error() {
        let _guard = test_guard();
        let root = temp_path("broken-dir");
        std::fs::create_dir_all(&root).unwrap();
        // A regular *file* where a directory has to be: `metadata` on the path
        // below it fails with ENOTDIR / "not a directory", not `NotFound`.
        // `Path::exists()` folds that into `false`, which read as "no config
        // file, use the defaults" and silently discarded the user's setup.
        let blocker = root.join("not-a-dir");
        std::fs::write(&blocker, "x").unwrap();
        let config_path = blocker.join("config.toml");
        assert!(!config_path.exists(), "precondition: exists() says absent");
        let error = read_config_without_side_effects(Some(&config_path))
            .expect_err("an unreadable config path must not read as 'no config file'");
        let text = format!("{error:#}");
        assert!(
            text.contains("inspect config"),
            "the metadata check itself must fail (an absent file reads as the \
             built-in defaults instead): {text}"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// `/doctor` asks whether the workspace `.env` parses. The TOML-shaped
    /// legacy file was accepted on a *bracket sniff* (`any line starts with
    /// '['`), so a broken file was reported clean and the problem never
    /// surfaced.
    #[test]
    fn a_broken_toml_shaped_dotenv_is_reported() {
        // A valid legacy TOML file is still fine.
        assert!(probe_workspace_dotenv_content("[providers.p]\ntype = \"openai\"\n").is_ok());
        // A bracket in a broken file is not a clean bill of health.
        let error = probe_workspace_dotenv_content("[providers.p\nnot toml at all = =\n")
            .expect_err("a broken TOML-shaped .env must be reported");
        assert!(
            error.to_string().contains("does not parse"),
            "the message names the problem: {error}"
        );
        // An ordinary KEY=VALUE dotenv still parses (and a malformed one fails).
        assert!(probe_workspace_dotenv_content("OPENAI_API_KEY=sk-test\n").is_ok());
        assert!(probe_workspace_dotenv_content("this line has no equals sign\n").is_err());
    }

    /// `/doctor` must not rewrite the config it is describing, and must not
    /// inject the workspace `.env` into the process environment. A read-only
    /// read leaves both untouched.
    #[test]
    fn the_read_only_config_read_has_no_side_effects() {
        let _guard = test_guard();
        let root = temp_path("readonly");
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("config.toml");
        // An old-schema file: a normal `load_config` would migrate it in place
        // (`secondary_model` → `balance_model`) and add the schema-version key.
        std::fs::write(
            &path,
            "default_model = \"main\"\nsecondary_model = \"main\"\n\n\
             [providers.p]\ntype = \"openai-chat\"\napi_key = \"k\"\nbase_url = \"http://127.0.0.1:9\"\n\n\
             [models.main]\nprovider = \"p\"\nmodel = \"m\"\n",
        )
        .unwrap();
        let before = std::fs::read_to_string(&path).unwrap();

        let _ = read_config_without_side_effects(Some(&path)).unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            before,
            "a diagnosis must not rewrite the config file"
        );

        // Migration would have left a `.bak` beside the config, so its absence
        // is the positive evidence that the read-only path skipped it. The
        // fixture is confirmed to be old-schema through the pure string
        // migration rather than a real `load_config`: that call rewrites the
        // file *and* pushes into the process-wide `STARTUP_NOTICES` queue, which
        // a parallel test draining it (`config_file_migration_writes_backup_and_notices`)
        // would then see. This file's tests run concurrently.
        let backup = path.with_extension("toml.bak");
        assert!(
            !backup.exists(),
            "a diagnosis must not migrate (that writes a .bak and rewrites the file)"
        );
        let (_, changes, _) = crate::migrate::migrate_config_str(&before).unwrap();
        assert!(
            !changes.is_empty(),
            "precondition: this fixture is old-schema, so a migrating read would rewrite it"
        );

        // The `.env` probe parses the fixture's file and injects nothing.
        // (`probe_workspace_dotenv_at` takes the path: probing the process
        // working directory tested nothing, because the fixture never lived
        // there.)
        let dotenv = root.join(".env");
        let name = unique_env("PROBE");
        std::env::remove_var(&name);
        std::fs::write(&dotenv, format!("{name}=secret\n")).unwrap();
        assert_eq!(
            probe_workspace_dotenv_at(&dotenv).unwrap().as_deref(),
            Some(dotenv.as_path()),
            "the fixture's .env parses"
        );
        assert!(
            std::env::var_os(&name).is_none(),
            "probing must not set process environment variables"
        );
        // A malformed one is reported, not accepted.
        std::fs::write(&dotenv, "this line has no equals sign\n").unwrap();
        assert!(probe_workspace_dotenv_at(&dotenv).is_err());
        let _ = std::fs::remove_dir_all(root);
    }
}

#[cfg(test)]
mod active_session_tests {
    use super::*;

    #[test]
    fn save_load_clear_active_session_roundtrip() {
        let dir = std::env::temp_dir().join(format!(
            "kkagent-active-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("active-session");

        assert!(read_active_session_file(&path).is_none());
        write_active_session_file(&path, "  sess-123  ").unwrap();
        assert_eq!(read_active_session_file(&path).as_deref(), Some("sess-123"));
        remove_active_session_file(&path);
        assert!(read_active_session_file(&path).is_none());
        remove_active_session_file(&path);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_empty_active_session_id() {
        let path = std::env::temp_dir().join(format!(
            "kkagent-active-empty-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        assert!(write_active_session_file(&path, "   ").is_err());
    }

    fn temp_config_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "kkagent-active-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Detaching in project B must not hide project A's default session.
    #[test]
    fn markers_are_scoped_per_workspace() {
        let config = temp_config_dir("scoped");
        let proj_a = config.join("proj-a");
        let proj_b = config.join("proj-b");
        std::fs::create_dir_all(&proj_a).unwrap();
        std::fs::create_dir_all(&proj_b).unwrap();

        save_active_session_in(&config, &proj_a, "session-a").unwrap();
        save_active_session_in(&config, &proj_b, "session-b").unwrap();

        assert_eq!(
            load_active_session_in(&config, &proj_a).as_deref(),
            Some("session-a")
        );
        assert_eq!(
            load_active_session_in(&config, &proj_b).as_deref(),
            Some("session-b")
        );
        // The legacy global marker still tracks the most recent detach.
        assert_eq!(
            read_active_session_file(&active_session_path_in(&config)).as_deref(),
            Some("session-b")
        );
        let _ = std::fs::remove_dir_all(&config);
    }

    /// Without a per-workspace marker (upgrade from an older build) the legacy
    /// global marker is still honoured.
    #[test]
    fn load_falls_back_to_legacy_global_marker() {
        let config = temp_config_dir("legacy");
        let proj = config.join("proj");
        std::fs::create_dir_all(&proj).unwrap();
        write_active_session_file(&active_session_path_in(&config), "legacy-session").unwrap();

        assert_eq!(
            load_active_session_in(&config, &proj).as_deref(),
            Some("legacy-session")
        );
        let _ = std::fs::remove_dir_all(&config);
    }

    /// Deleting/discarding a session drops every marker pointing at it, and
    /// leaves other workspaces' markers alone.
    #[test]
    fn clear_if_removes_only_markers_for_that_session() {
        let config = temp_config_dir("clear-if");
        let proj_a = config.join("proj-a");
        let proj_b = config.join("proj-b");
        std::fs::create_dir_all(&proj_a).unwrap();
        std::fs::create_dir_all(&proj_b).unwrap();
        save_active_session_in(&config, &proj_a, "session-a").unwrap();
        save_active_session_in(&config, &proj_b, "session-b").unwrap();

        clear_active_session_if_in(&config, "session-a");

        // A's per-workspace marker is gone (and A has no global fallback
        // either, because the global one now points at B's session).
        assert_eq!(
            read_active_session_file(&workspace_marker_path_in(&config, &proj_a)),
            None
        );
        assert_eq!(
            read_active_session_file(&workspace_marker_path_in(&config, &proj_b)).as_deref(),
            Some("session-b")
        );

        clear_active_session_if_in(&config, "session-b");
        assert_eq!(load_active_session_in(&config, &proj_b), None);
        assert_eq!(load_active_session_in(&config, &proj_a), None);

        // Empty ids never match anything.
        save_active_session_in(&config, &proj_a, "session-a").unwrap();
        clear_active_session_if_in(&config, "  ");
        assert_eq!(
            load_active_session_in(&config, &proj_a).as_deref(),
            Some("session-a")
        );
        let _ = std::fs::remove_dir_all(&config);
    }

    #[test]
    fn clear_all_removes_global_and_workspace_markers() {
        let config = temp_config_dir("clear-all");
        let proj = config.join("proj");
        std::fs::create_dir_all(&proj).unwrap();
        save_active_session_in(&config, &proj, "session-x").unwrap();

        clear_all_active_sessions_in(&config);

        assert_eq!(load_active_session_in(&config, &proj), None);
        // Clearing when nothing exists is a no-op.
        clear_all_active_sessions_in(&config);
        let _ = std::fs::remove_dir_all(&config);
    }

    #[test]
    fn workspace_marker_name_is_stable_and_path_safe() {
        let a = workspace_marker_name(Path::new("/nonexistent/proj/a b"));
        assert_eq!(
            a,
            workspace_marker_name(Path::new("/nonexistent/proj/a b/"))
        );
        assert_ne!(a, workspace_marker_name(Path::new("/nonexistent/proj/a-b")));
        assert!(a.starts_with("a_b-"), "{a}");
        assert!(!a.contains('/') && !a.contains('\\'));
        assert!(workspace_marker_name(Path::new("/")).starts_with("root-"));
    }
}

#[cfg(test)]
mod persisted_approval_tests {
    use super::*;

    #[test]
    fn upsert_dedupes_and_roundtrips() {
        let dir =
            std::env::temp_dir().join(format!("kkagent-perm-{:?}", std::time::SystemTime::now()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("permissions.toml");

        let mut a = PersistedApprovals::default();
        let rule = crate::PermissionRule {
            decision: "allow".into(),
            pattern: "Bash:git push".into(),
            scope: Some("always".into()),
        };
        a.upsert(rule.clone());
        a.upsert(rule.clone()); // duplicate ignored
        assert_eq!(a.rules.len(), 1);
        a.save_to(&path).unwrap();

        let b = PersistedApprovals::load_from(&path).unwrap();
        assert_eq!(b.rules.len(), 1);
        assert_eq!(b.rules[0].pattern, "Bash:git push");
        assert_eq!(b.rules[0].decision, "allow");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

#[cfg(test)]
mod validate_config_dir_tests {
    use super::*;

    fn temp_root(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "kkagent-validate-{}-{}",
            tag,
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn missing_path_is_ok() {
        let root = temp_root("missing");
        let target = root.join(".kkagent");
        assert!(validate_config_dir_at(&target).is_ok());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn directory_is_ok() {
        let root = temp_root("dir");
        let target = root.join(".kkagent");
        std::fs::create_dir_all(&target).unwrap();
        assert!(validate_config_dir_at(&target).is_ok());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The customer-reported case: `~/.kkagent` exists but is a regular file.
    #[test]
    fn regular_file_is_rejected_with_actionable_error() {
        let root = temp_root("file");
        let target = root.join(".kkagent");
        std::fs::write(&target, "stray file").unwrap();

        let err = validate_config_dir_at(&target).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("not a directory"), "message: {msg}");
        assert!(
            msg.contains(target.display().to_string().as_str()),
            "message: {msg}"
        );
        // Must tell the user how to fix it, not just that it failed.
        assert!(msg.contains("mv"), "message: {msg}");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn symlink_to_directory_is_ok() {
        let root = temp_root("symlink-dir");
        let real = root.join("real-home");
        std::fs::create_dir_all(&real).unwrap();
        let link = root.join(".kkagent");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(validate_config_dir_at(&link).is_ok());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn symlink_to_file_is_rejected() {
        let root = temp_root("symlink-file");
        let file = root.join("stray.txt");
        std::fs::write(&file, "x").unwrap();
        let link = root.join(".kkagent");
        std::os::unix::fs::symlink(&file, &link).unwrap();
        assert!(validate_config_dir_at(&link).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn dangling_symlink_is_rejected() {
        let root = temp_root("symlink-dangling");
        let link = root.join(".kkagent");
        std::os::unix::fs::symlink(root.join("does-not-exist"), &link).unwrap();
        assert!(validate_config_dir_at(&link).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn load_config_rejects_directory_path() {
        let root = temp_root("load-dir");
        let err = load_config(Some(&root)).unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("is a directory"),
            "unexpected error message: {msg}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod api_key_env_tests {
    use super::*;
    use crate::schema::{AppConfig, ProviderConfig};
    use std::collections::HashMap;

    fn make_config(api_key: Option<&str>, api_key_env: Option<&str>) -> AppConfig {
        let mut providers = HashMap::new();
        providers.insert(
            "test".to_string(),
            ProviderConfig {
                provider_type: "openai".to_string(),
                api_key: api_key.map(str::to_string),
                api_key_env: api_key_env.map(str::to_string),
                base_url: None,
                custom_headers: HashMap::new(),
                oauth: None,
                first_token_timeout_ms: None,
                request_timeout_ms: None,
                read_timeout_ms: None,
                extra_fields: Default::default(),
            },
        );
        AppConfig {
            providers,
            ..Default::default()
        }
    }

    /// `api_key_env` wins over inline `api_key` when the variable is set.
    #[test]
    fn env_var_takes_precedence_over_inline() {
        let name = format!(
            "KKAGENT_TEST_KEY_ENV_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        );
        std::env::set_var(&name, "secret-from-env");

        let mut config = make_config(Some("inline-secret"), Some(&name));
        apply_env_overrides(&mut config);

        assert_eq!(
            config.providers["test"].api_key.as_deref(),
            Some("secret-from-env")
        );

        std::env::remove_var(&name);
    }

    /// Falls back to inline `api_key` when the env var is unset.
    #[test]
    fn falls_back_to_inline_when_env_absent() {
        let mut config = make_config(Some("inline-secret"), Some("KKAGENT_TEST_KEY_NEVER_SET_42"));
        apply_env_overrides(&mut config);

        assert_eq!(
            config.providers["test"].api_key.as_deref(),
            Some("inline-secret")
        );
    }

    /// Empty env var value is ignored, falling back to inline.
    #[test]
    fn empty_env_value_falls_back_to_inline() {
        let name = format!(
            "KKAGENT_TEST_KEY_EMPTY_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        );
        std::env::set_var(&name, "   ");

        let mut config = make_config(Some("inline-secret"), Some(&name));
        apply_env_overrides(&mut config);

        assert_eq!(
            config.providers["test"].api_key.as_deref(),
            Some("inline-secret")
        );

        std::env::remove_var(&name);
    }

    /// Unknown keys inside a `[providers.*]` table are captured into
    /// `extra_fields` instead of being silently dropped, so typos and keys
    /// misplaced under the wrong TOML table header become visible.
    #[test]
    fn unknown_provider_key_is_captured() {
        let raw = r#"
[providers.oai]
type = "openai"
api_key = "k"
api_key_envx = "OAI_API_KEY"
"#;
        let config: AppConfig = toml::from_str(raw).unwrap();
        let provider = &config.providers["oai"];
        assert!(provider.api_key_env.is_none());
        assert_eq!(
            provider.extra_fields.get("api_key_envx"),
            Some(&toml::Value::String("OAI_API_KEY".into()))
        );
    }

    /// A key physically placed after the *next* table header belongs to that
    /// table — TOML semantics — and the provider must not see it.
    #[test]
    fn key_after_next_table_header_is_not_provider_field() {
        let raw = r#"
[providers.oai]
type = "openai"
api_key = "k"

[models."oai/mini"]
provider = "oai"
model = "mini"
api_key_env = "OAI_API_KEY"
"#;
        let config: AppConfig = toml::from_str(raw).unwrap();
        assert!(config.providers["oai"].api_key_env.is_none());
        assert!(config.providers["oai"].extra_fields.is_empty());
    }
}

#[cfg(test)]
mod project_overlay_tests {
    use super::*;
    use crate::ProjectConfigFile;

    fn config_with_model(alias: &str) -> AppConfig {
        let raw = format!(
            r#"
default_model = "fallback"

[providers.oai]
type = "openai"
api_key = "k"

[models."oai/fallback"]
provider = "oai"
model = "fallback"

[models."oai/{alias}"]
provider = "oai"
model = "{alias}"
"#
        );
        toml::from_str(&raw).unwrap()
    }

    #[test]
    fn project_default_model_overrides_when_globally_declared() {
        let mut config = config_with_model("mini");
        apply_project_default_model(&mut config, "oai/mini").unwrap();
        assert_eq!(config.default_model.as_deref(), Some("oai/mini"));
    }

    #[test]
    fn project_default_model_must_reference_global_models() {
        let mut config = config_with_model("mini");
        let err = apply_project_default_model(&mut config, "oai/does-not-exist").unwrap_err();
        assert!(err.to_string().contains(".kk/config.toml"));
        // Original value untouched on failure.
        assert_eq!(config.default_model.as_deref(), Some("fallback"));
    }

    #[test]
    fn project_config_file_parses_default_model() {
        let raw = r#"
default_model = "oai/mini"

[services.image_gen]
base_url = "http://127.0.0.1:8317/v1"
"#;
        let project: ProjectConfigFile = toml::from_str(raw).unwrap();
        assert_eq!(project.default_model.as_deref(), Some("oai/mini"));
        assert!(project.services.unwrap().image_gen.is_some());
    }

    #[test]
    fn project_config_rejects_models_and_providers_sections() {
        for raw in [
            "[models.x]\nprovider = \"p\"\nmodel = \"m\"\n",
            "[providers.p]\ntype = \"openai\"\n",
            "[permission]\nmode = \"yolo\"\n",
        ] {
            let result: Result<ProjectConfigFile, _> = toml::from_str(raw);
            assert!(result.is_err(), "must reject: {raw}");
        }
    }
}
