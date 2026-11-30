//! KK plugin marketplace catalogs, managed installation, and persisted state.
//!
//! A catalog entry installs either a plugin (`kk.plugin.json` manifest, under
//! `plugins/managed/`) or a skill (`SKILL.md`, under `plugins/skills/`).

use anyhow::{Context, Result};
#[cfg(feature = "http")]
use futures::StreamExt;
use serde::{Deserialize, Serialize};
#[cfg(feature = "zip")]
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};

const INSTALLED_VERSION: u32 = 1;
const MARKETPLACES_VERSION: u32 = 1;
const SKILL_MANIFEST: &str = "SKILL.md";
const MAX_CATALOG_BYTES: usize = 4 * 1024 * 1024;
const MAX_ARCHIVE_BYTES: usize = 64 * 1024 * 1024;
const MAX_EXTRACTED_BYTES: u64 = 256 * 1024 * 1024;
const MAX_ARCHIVE_FILES: usize = 10_000;

/// What a catalog entry installs as. `plugin` packages carry a
/// `kk.plugin.json` manifest and land in `plugins/managed/`; `skill` packages
/// carry a `SKILL.md` and land in `plugins/skills/`, which the server adds to
/// its skill search roots.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MarketplaceKind {
    #[default]
    Plugin,
    Skill,
}

#[derive(Debug, Clone, Serialize)]
pub struct PluginMarketplace {
    pub source: String,
    pub version: Option<String>,
    pub plugins: Vec<PluginMarketplaceEntry>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginMarketplaceEntry {
    pub id: String,
    #[serde(default)]
    pub display_name: String,
    pub source: String,
    #[serde(default)]
    pub kind: MarketplaceKind,
    #[serde(default)]
    pub tier: Option<String>,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub homepage: Option<String>,
    #[serde(default)]
    pub keywords: Vec<String>,
    pub installed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub installed_version: Option<String>,
    pub update_available: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstalledPluginsFile {
    pub version: u32,
    #[serde(default)]
    pub plugins: Vec<InstalledPluginRecord>,
}

impl Default for InstalledPluginsFile {
    fn default() -> Self {
        Self {
            version: INSTALLED_VERSION,
            plugins: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InstalledPluginRecord {
    pub id: String,
    pub root: String,
    pub source: String,
    pub enabled: bool,
    pub installed_at: String,
    /// `skill` for marketplace-installed skills; `plugin` (the default) keeps
    /// pre-0.4 state files readable.
    #[serde(default)]
    pub kind: MarketplaceKind,
    #[serde(default)]
    pub updated_at: Option<String>,
    #[serde(default)]
    pub original_source: Option<String>,
    #[serde(default)]
    pub marketplace_source: Option<String>,
    #[serde(default)]
    pub marketplace_version: Option<String>,
    #[serde(default)]
    pub version: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginMarketplacesFile {
    pub version: u32,
    #[serde(default)]
    pub marketplaces: Vec<RegisteredPluginMarketplace>,
}

impl Default for PluginMarketplacesFile {
    fn default() -> Self {
        Self {
            version: MARKETPLACES_VERSION,
            marketplaces: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RegisteredPluginMarketplace {
    pub id: String,
    pub name: String,
    pub source: String,
    pub added_at: String,
}

#[derive(Debug, Deserialize)]
struct RawMarketplace {
    #[serde(default)]
    version: Option<String>,
    plugins: Vec<RawMarketplaceEntry>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawMarketplaceEntry {
    id: String,
    #[serde(default, alias = "name")]
    display_name: Option<String>,
    #[serde(default, alias = "url", alias = "downloadUrl")]
    source: Option<String>,
    #[serde(default, rename = "type")]
    entry_type: Option<String>,
    #[serde(default)]
    tier: Option<String>,
    #[serde(default)]
    version: Option<String>,
    #[serde(default, alias = "shortDescription")]
    description: Option<String>,
    #[serde(default, alias = "websiteURL")]
    homepage: Option<String>,
    #[serde(default)]
    keywords: Vec<String>,
}

#[derive(Debug, Clone)]
enum CatalogLocation {
    Remote(url::Url),
    Local(PathBuf),
}

pub async fn load_marketplace(source: &str, work_dir: &Path) -> Result<PluginMarketplace> {
    let location = resolve_catalog_location(source, work_dir)?;
    let (raw, resolved_source, location) = match location {
        CatalogLocation::Remote(url) => {
            let (bytes, resolved) = fetch_remote_marketplace(&url).await?;
            let resolved_url = url::Url::parse(&resolved)
                .with_context(|| format!("invalid resolved marketplace URL {resolved}"))?;
            (bytes, resolved, CatalogLocation::Remote(resolved_url))
        }
        CatalogLocation::Local(path) => {
            let bytes = tokio::fs::read(&path)
                .await
                .with_context(|| format!("cannot read plugin marketplace {}", path.display()))?;
            if bytes.len() > MAX_CATALOG_BYTES {
                anyhow::bail!("plugin marketplace exceeds 4 MiB")
            }
            let resolved = path.display().to_string();
            (bytes, resolved, CatalogLocation::Local(path))
        }
    };
    let parsed: RawMarketplace = serde_json::from_slice(&raw)
        .with_context(|| format!("invalid plugin marketplace {resolved_source}"))?;
    let mut plugins = Vec::with_capacity(parsed.plugins.len());
    let mut ids = std::collections::HashSet::new();
    for raw_entry in parsed.plugins {
        super::plugin::validate_plugin_name(&raw_entry.id)?;
        if !ids.insert(raw_entry.id.clone()) {
            anyhow::bail!("duplicate marketplace plugin id {}", raw_entry.id)
        }
        if let Some(entry_type) = raw_entry.entry_type.as_deref() {
            if !matches!(entry_type, "plugin" | "skill") {
                anyhow::bail!(
                    "marketplace plugin {} has unsupported type {entry_type}",
                    raw_entry.id
                )
            }
        }
        let kind = match raw_entry.entry_type.as_deref() {
            Some("skill") => MarketplaceKind::Skill,
            _ => MarketplaceKind::Plugin,
        };
        if let Some(tier) = raw_entry.tier.as_deref() {
            if !matches!(tier, "official" | "curated") {
                anyhow::bail!(
                    "marketplace plugin {} has unsupported tier {tier}",
                    raw_entry.id
                )
            }
        }
        if let Some(version) = raw_entry.version.as_deref() {
            semver::Version::parse(version.trim_start_matches('v')).with_context(|| {
                format!("marketplace plugin {} has invalid version", raw_entry.id)
            })?;
        }
        let source = raw_entry
            .source
            .as_deref()
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| anyhow::anyhow!("marketplace plugin {} has no source", raw_entry.id))?;
        plugins.push(PluginMarketplaceEntry {
            display_name: raw_entry
                .display_name
                .filter(|value| !value.trim().is_empty())
                .unwrap_or_else(|| raw_entry.id.clone()),
            source: resolve_entry_source(source, &location)?,
            kind,
            id: raw_entry.id,
            tier: raw_entry.tier,
            version: raw_entry.version,
            description: raw_entry.description,
            homepage: raw_entry.homepage,
            keywords: raw_entry.keywords,
            installed: false,
            installed_version: None,
            update_available: false,
        });
    }
    plugins.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(PluginMarketplace {
        source: resolved_source,
        version: parsed.version,
        plugins,
    })
}

pub async fn read_installed(plugins_dir: &Path) -> Result<InstalledPluginsFile> {
    let path = plugins_dir.join("installed.json");
    let text = match tokio::fs::read_to_string(&path).await {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(InstalledPluginsFile::default())
        }
        Err(error) => return Err(error).with_context(|| format!("cannot read {}", path.display())),
    };
    let installed: InstalledPluginsFile = serde_json::from_str(&text)
        .with_context(|| format!("invalid installed plugin state {}", path.display()))?;
    if installed.version != INSTALLED_VERSION {
        anyhow::bail!(
            "unsupported installed plugin state version {}",
            installed.version
        )
    }
    Ok(installed)
}

pub async fn read_marketplaces(plugins_dir: &Path) -> Result<PluginMarketplacesFile> {
    let path = plugins_dir.join("marketplaces.json");
    let text = match tokio::fs::read_to_string(&path).await {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(PluginMarketplacesFile::default());
        }
        Err(error) => return Err(error).with_context(|| format!("cannot read {}", path.display())),
    };
    let marketplaces: PluginMarketplacesFile = serde_json::from_str(&text)
        .with_context(|| format!("invalid plugin marketplace registry {}", path.display()))?;
    if marketplaces.version != MARKETPLACES_VERSION {
        anyhow::bail!(
            "unsupported plugin marketplace registry version {}",
            marketplaces.version
        )
    }
    Ok(marketplaces)
}

pub async fn add_marketplace(
    plugins_dir: &Path,
    source: &str,
    name: Option<&str>,
    work_dir: &Path,
) -> Result<RegisteredPluginMarketplace> {
    let catalog = load_marketplace(source, work_dir).await?;
    let mut marketplaces = read_marketplaces(plugins_dir).await?;
    if marketplaces
        .marketplaces
        .iter()
        .any(|marketplace| marketplace.source == catalog.source)
    {
        anyhow::bail!("plugin marketplace is already added")
    }
    let name = name
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| marketplace_name(&catalog.source));
    if name.chars().count() > 80 {
        anyhow::bail!("plugin marketplace name must be at most 80 characters")
    }
    let record = RegisteredPluginMarketplace {
        id: uuid::Uuid::new_v4().to_string(),
        name,
        source: catalog.source,
        added_at: chrono::Utc::now().to_rfc3339(),
    };
    marketplaces.marketplaces.push(record.clone());
    marketplaces
        .marketplaces
        .sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));
    write_marketplaces(plugins_dir, &marketplaces).await?;
    Ok(record)
}

pub async fn remove_marketplace(plugins_dir: &Path, id: &str) -> Result<()> {
    let mut marketplaces = read_marketplaces(plugins_dir).await?;
    let old_len = marketplaces.marketplaces.len();
    marketplaces.marketplaces.retain(|entry| entry.id != id);
    if marketplaces.marketplaces.len() == old_len {
        anyhow::bail!("plugin marketplace {id} is not registered")
    }
    write_marketplaces(plugins_dir, &marketplaces).await
}

fn marketplace_name(source: &str) -> String {
    url::Url::parse(source)
        .ok()
        .and_then(|url| {
            url.host_str().map(|host| {
                let tail = url
                    .path_segments()
                    .and_then(|mut segments| segments.next_back())
                    .filter(|value| !value.is_empty() && *value != "marketplace.json");
                tail.map_or_else(|| host.to_string(), |value| format!("{host}/{value}"))
            })
        })
        .or_else(|| {
            Path::new(source)
                .parent()
                .and_then(Path::file_name)
                .or_else(|| Path::new(source).file_stem())
                .and_then(|value| value.to_str())
                .map(str::to_string)
        })
        .unwrap_or_else(|| "Plugin marketplace".into())
}

pub async fn install_plugin(
    plugins_dir: &Path,
    source: &str,
    marketplace: Option<(&str, &PluginMarketplaceEntry)>,
) -> Result<InstalledPluginRecord> {
    tokio::fs::create_dir_all(plugins_dir).await?;
    let declared = marketplace.map(|(_, entry)| entry.kind);
    let download_staging = plugins_dir.join(format!(".download-{}", uuid::Uuid::new_v4()));
    let mut cleanup_download = false;
    let source_root_result: Result<PathBuf> = async {
        if is_http_source(source) {
            cleanup_download = true;
            materialize_http_plugin(source, download_staging.clone(), declared).await
        } else {
            let path = source_path(source)?;
            let metadata = tokio::fs::metadata(&path)
                .await
                .with_context(|| format!("cannot access plugin source {}", path.display()))?;
            if metadata.is_dir() {
                Ok(tokio::fs::canonicalize(path).await?)
            } else {
                cleanup_download = true;
                let archive = tokio::fs::read(&path).await?;
                if archive.len() > MAX_ARCHIVE_BYTES {
                    anyhow::bail!("plugin archive exceeds 64 MiB")
                }
                extract_archive(archive, download_staging.clone(), None, declared).await
            }
        }
    }
    .await;

    let source_root = match source_root_result {
        Ok(source_root) => source_root,
        Err(error) => {
            if cleanup_download {
                let _ = tokio::fs::remove_dir_all(&download_staging).await;
            }
            return Err(error);
        }
    };

    let result = install_from_directory(plugins_dir, source, &source_root, marketplace).await;
    if cleanup_download {
        let _ = tokio::fs::remove_dir_all(&download_staging).await;
    }
    result
}

pub async fn set_plugin_enabled(
    plugins_dir: &Path,
    id: &str,
    enabled: bool,
) -> Result<MarketplaceKind> {
    super::plugin::validate_plugin_name(id)?;
    let mut installed = read_installed(plugins_dir).await?;
    let record = installed
        .plugins
        .iter_mut()
        .find(|record| record.id == id)
        .ok_or_else(|| anyhow::anyhow!("plugin {id} is not managed by the marketplace"))?;
    record.enabled = enabled;
    record.updated_at = Some(chrono::Utc::now().to_rfc3339());
    let kind = record.kind;
    write_installed(plugins_dir, &installed).await?;
    Ok(kind)
}

pub async fn remove_plugin(plugins_dir: &Path, id: &str) -> Result<()> {
    super::plugin::validate_plugin_name(id)?;
    let mut installed = read_installed(plugins_dir).await?;
    let record = installed
        .plugins
        .iter()
        .find(|record| record.id == id)
        .ok_or_else(|| anyhow::anyhow!("plugin {id} is not managed by the marketplace"))?
        .clone();
    if record.kind == MarketplaceKind::Skill {
        // Unlike a plugin — whose leftover directory stays invisible while
        // installed.json exists — skills are discovered by directory scan, so
        // an uninstalled skill must be taken off disk to stop loading.
        let skill_root = managed_skills_dir(plugins_dir).join(id);
        let target = PathBuf::from(&record.root);
        if target == skill_root {
            let _ = tokio::fs::remove_dir_all(&skill_root).await;
        }
    }
    installed.plugins.retain(|record| record.id != id);
    write_installed(plugins_dir, &installed).await
}

/// Marketplace-installed skills live here so they never collide with the
/// user's own `~/.kkagent/skills/` packages.
pub fn managed_skills_dir(plugins_dir: &Path) -> PathBuf {
    plugins_dir.join("skills")
}

fn resolve_catalog_location(source: &str, work_dir: &Path) -> Result<CatalogLocation> {
    let source = source.trim();
    if source.is_empty() {
        anyhow::bail!("plugin marketplace source must not be empty")
    }
    if source.starts_with("http://") || source.starts_with("https://") {
        return Ok(CatalogLocation::Remote(url::Url::parse(source)?));
    }
    if source.starts_with("file://") {
        let url = url::Url::parse(source)?;
        let path = url
            .to_file_path()
            .map_err(|_| anyhow::anyhow!("invalid file URL {source}"))?;
        return Ok(CatalogLocation::Local(path));
    }
    let path = PathBuf::from(source);
    Ok(CatalogLocation::Local(if path.is_absolute() {
        path
    } else {
        work_dir.join(path)
    }))
}

fn resolve_entry_source(source: &str, location: &CatalogLocation) -> Result<String> {
    let source = source.trim();
    if source.starts_with("http://") || source.starts_with("https://") {
        return Ok(url::Url::parse(source)?.to_string());
    }
    if source.starts_with("file://") {
        return Ok(url::Url::parse(source)?
            .to_file_path()
            .map_err(|_| anyhow::anyhow!("invalid plugin file URL {source}"))?
            .display()
            .to_string());
    }
    let path = PathBuf::from(source);
    if path.is_absolute() {
        return Ok(path.display().to_string());
    }
    match location {
        CatalogLocation::Remote(url) => Ok(url.join(source)?.to_string()),
        CatalogLocation::Local(path) => Ok(path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join(path_from_urlish(source))
            .display()
            .to_string()),
    }
}

fn path_from_urlish(source: &str) -> PathBuf {
    if cfg!(windows) {
        PathBuf::from(source.replace('/', "\\"))
    } else {
        PathBuf::from(source)
    }
}

fn is_http_source(source: &str) -> bool {
    source.starts_with("http://") || source.starts_with("https://")
}

fn source_path(source: &str) -> Result<PathBuf> {
    if source.starts_with("file://") {
        return url::Url::parse(source)?
            .to_file_path()
            .map_err(|_| anyhow::anyhow!("invalid plugin file URL {source}"));
    }
    let path = PathBuf::from(source);
    Ok(if path.is_absolute() {
        path
    } else {
        std::env::current_dir()?.join(path)
    })
}

#[cfg(feature = "http")]
async fn fetch_remote_marketplace(url: &url::Url) -> Result<(Vec<u8>, String)> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::limited(10))
        .build()?;
    let mut candidates = vec![url.clone()];
    candidates.extend(marketplace_catalog_fallbacks(url));
    let mut errors = Vec::new();
    for candidate in candidates {
        match fetch_marketplace_candidate(&client, &candidate).await {
            Ok(bytes) => return Ok((bytes, candidate.to_string())),
            Err(error) => errors.push(format!("{candidate}: {error}")),
        }
    }
    anyhow::bail!(
        "cannot load plugin marketplace from {url}: {}",
        errors.join("; ")
    )
}

#[cfg(feature = "http")]
async fn fetch_marketplace_candidate(client: &reqwest::Client, url: &url::Url) -> Result<Vec<u8>> {
    let response = client.get(url.clone()).send().await?.error_for_status()?;
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    let bytes = read_response_limited(response, MAX_CATALOG_BYTES, "plugin marketplace").await?;
    if content_type.contains("text/html")
        || bytes.as_slice().starts_with(b"<!DOCTYPE")
        || bytes.as_slice().starts_with(b"<html")
    {
        anyhow::bail!("response is HTML, not a marketplace catalog")
    }
    let _: RawMarketplace = serde_json::from_slice(&bytes).context("invalid marketplace JSON")?;
    Ok(bytes)
}

#[cfg(not(feature = "http"))]
async fn fetch_remote_marketplace(url: &url::Url) -> Result<(Vec<u8>, String)> {
    anyhow::bail!(
        "cannot load plugin marketplace from {url}: this build has no HTTP client \
         (cargo feature `http` of kkagent-core); use a local path or a file:// URL"
    )
}

#[cfg(feature = "http")]
fn marketplace_catalog_fallbacks(url: &url::Url) -> Vec<url::Url> {
    let path = url.path().trim_end_matches('/');
    if path.ends_with(".json") {
        return Vec::new();
    }
    let mut base = url.clone();
    base.set_path(&format!("{path}/"));
    ["main", "master"]
        .into_iter()
        .filter_map(|branch| {
            base.join(&format!("raw/{branch}/marketplace.json"))
                .ok()
                .filter(|candidate| candidate.as_str() != url.as_str())
        })
        .collect()
}

async fn materialize_http_plugin(
    source: &str,
    destination: PathBuf,
    declared: Option<MarketplaceKind>,
) -> Result<PathBuf> {
    let mut last_error = None;
    for attempt in forge_download_attempts(source)? {
        match download_bytes(&attempt.download_url).await {
            Ok(archive) => {
                match extract_archive(archive, destination.clone(), attempt.subdir, declared).await
                {
                    Ok(root) => return Ok(root),
                    Err(error) => last_error = Some(error),
                }
            }
            Err(error) => last_error = Some(error),
        }
        let _ = tokio::fs::remove_dir_all(&destination).await;
    }
    Err(last_error.unwrap_or_else(|| anyhow::anyhow!("cannot download plugin from {source}")))
}

#[cfg(feature = "http")]
async fn download_bytes(url: &str) -> Result<Vec<u8>> {
    let response = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(120))
        .redirect(reqwest::redirect::Policy::limited(10))
        .build()?
        .get(url)
        .send()
        .await?
        .error_for_status()?;
    read_response_limited(response, MAX_ARCHIVE_BYTES, "plugin archive").await
}

#[cfg(feature = "http")]
async fn read_response_limited(
    response: reqwest::Response,
    limit: usize,
    label: &str,
) -> Result<Vec<u8>> {
    if response
        .content_length()
        .is_some_and(|size| size > limit as u64)
    {
        anyhow::bail!("{label} exceeds {} MiB", limit / 1024 / 1024)
    }
    let mut stream = response.bytes_stream();
    let mut bytes = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        if bytes.len().saturating_add(chunk.len()) > limit {
            anyhow::bail!("{label} exceeds {} MiB", limit / 1024 / 1024)
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

#[cfg(not(feature = "http"))]
async fn download_bytes(url: &str) -> Result<Vec<u8>> {
    anyhow::bail!(
        "cannot download {url}: this build has no HTTP client (cargo feature `http` of \
         kkagent-core); install from a local path instead"
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ForgeDownloadAttempt {
    download_url: String,
    subdir: Option<String>,
}

fn forge_download_attempts(source: &str) -> Result<Vec<ForgeDownloadAttempt>> {
    let url = url::Url::parse(source)?;
    if url.path().ends_with(".zip") {
        return Ok(vec![ForgeDownloadAttempt {
            download_url: source.to_string(),
            subdir: None,
        }]);
    }
    let Some(parsed) = parse_forge_repo_url(&url)? else {
        return Ok(vec![ForgeDownloadAttempt {
            download_url: source.to_string(),
            subdir: None,
        }]);
    };
    let mut attempts = Vec::new();
    if let Some(subdir) = &parsed.subdir {
        attempts.push(ForgeDownloadAttempt {
            download_url: forge_archive_download_url(&parsed, &parsed.reference)?,
            subdir: Some(subdir.clone()),
        });
        if parsed.reference_is_prefix {
            let full_ref = format!("{}/{}", parsed.reference, subdir);
            attempts.push(ForgeDownloadAttempt {
                download_url: forge_archive_download_url(&parsed, &full_ref)?,
                subdir: None,
            });
        }
    } else {
        attempts.push(ForgeDownloadAttempt {
            download_url: forge_archive_download_url(&parsed, &parsed.reference)?,
            subdir: None,
        });
    }
    Ok(attempts)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedForgeRepo {
    origin: String,
    owner: String,
    repo: String,
    reference: String,
    subdir: Option<String>,
    /// `true` when `reference` is only the first path segment after `tree/` and
    /// `subdir` holds the remainder — used to retry slash-containing branch names.
    reference_is_prefix: bool,
    github: bool,
}

fn parse_forge_repo_url(url: &url::Url) -> Result<Option<ParsedForgeRepo>> {
    if !matches!(url.scheme(), "http" | "https") {
        return Ok(None);
    }
    let host = url
        .host_str()
        .ok_or_else(|| anyhow::anyhow!("plugin URL has no host"))?;
    let segments: Vec<&str> = url
        .path_segments()
        .map(|segments| segments.filter(|part| !part.is_empty()).collect())
        .unwrap_or_default();
    if segments.len() < 2 {
        return Ok(None);
    }
    // Ignore raw/blob file endpoints and API paths — those are not repo archives.
    if matches!(segments.get(2).copied(), Some("raw" | "api")) {
        return Ok(None);
    }
    let owner = segments[0].to_string();
    let repo = segments[1].trim_end_matches(".git").to_string();
    let github = matches!(host, "github.com" | "www.github.com");
    let origin = forge_origin(url)?;
    let rest = &segments[2..];
    let (reference, subdir, reference_is_prefix) = match rest {
        [] => ("HEAD".to_string(), None, false),
        ["tree", first, rest @ ..] => {
            if rest.is_empty() {
                ((*first).to_string(), None, false)
            } else {
                (
                    (*first).to_string(),
                    Some(rest.join("/")),
                    true, // may actually be a slash-containing ref; retry without subdir
                )
            }
        }
        ["commit", sha] => ((*sha).to_string(), None, false),
        ["releases", "tag", tag @ ..] if !tag.is_empty() => (tag.join("/"), None, false),
        ["archive", file] if file.ends_with(".zip") => {
            let reference = file.trim_end_matches(".zip").to_string();
            if reference.is_empty() {
                anyhow::bail!("unsupported plugin archive URL {url}");
            }
            return Ok(Some(ParsedForgeRepo {
                origin,
                owner,
                repo,
                reference,
                subdir: None,
                reference_is_prefix: false,
                github,
            }));
        }
        _ => return Ok(None),
    };
    Ok(Some(ParsedForgeRepo {
        origin,
        owner,
        repo,
        reference,
        subdir,
        reference_is_prefix,
        github,
    }))
}

fn forge_origin(url: &url::Url) -> Result<String> {
    let host = url
        .host_str()
        .ok_or_else(|| anyhow::anyhow!("plugin URL has no host"))?;
    let mut origin = format!("{}://{}", url.scheme(), host);
    if let Some(port) = url.port() {
        origin.push(':');
        origin.push_str(&port.to_string());
    }
    Ok(origin)
}

fn forge_archive_download_url(parsed: &ParsedForgeRepo, reference: &str) -> Result<String> {
    if parsed.github {
        return Ok(format!(
            "https://codeload.github.com/{}/{}/zip/{reference}",
            parsed.owner, parsed.repo
        ));
    }
    Ok(format!(
        "{}/{}/{}/archive/{reference}.zip",
        parsed.origin, parsed.owner, parsed.repo
    ))
}

/// Compatibility wrapper used by `source_kind` and older tests.
fn github_archive_url(source: &str) -> Result<Option<String>> {
    let url = match url::Url::parse(source) {
        Ok(url) if matches!(url.host_str(), Some("github.com" | "www.github.com")) => url,
        _ => return Ok(None),
    };
    let Some(parsed) = parse_forge_repo_url(&url)? else {
        return Ok(None);
    };
    // Preserve historical behavior for slash-containing branch names on GitHub:
    // `tree/release/1.x` maps to the full ref when no successful subdir install is implied.
    let reference = match (&parsed.subdir, parsed.reference_is_prefix) {
        (Some(subdir), true) => format!("{}/{}", parsed.reference, subdir),
        _ => parsed.reference.clone(),
    };
    Ok(Some(forge_archive_download_url(&parsed, &reference)?))
}

async fn extract_archive(
    bytes: Vec<u8>,
    destination: PathBuf,
    subdir: Option<String>,
    declared: Option<MarketplaceKind>,
) -> Result<PathBuf> {
    tokio::task::spawn_blocking(move || {
        extract_archive_blocking(bytes, &destination, subdir.as_deref(), declared)
    })
    .await?
}

#[cfg(not(feature = "zip"))]
fn extract_archive_blocking(
    _bytes: Vec<u8>,
    _destination: &Path,
    _subdir: Option<&str>,
    _declared: Option<MarketplaceKind>,
) -> Result<PathBuf> {
    anyhow::bail!(
        "cannot unpack a plugin archive: this build has no ZIP support (cargo feature `zip` of \
         kkagent-core); install from a directory instead"
    )
}

#[cfg(feature = "zip")]
fn extract_archive_blocking(
    bytes: Vec<u8>,
    destination: &Path,
    subdir: Option<&str>,
    declared: Option<MarketplaceKind>,
) -> Result<PathBuf> {
    std::fs::create_dir_all(destination)?;
    let mut archive = zip::ZipArchive::new(Cursor::new(bytes)).context("invalid plugin ZIP")?;
    if archive.len() > MAX_ARCHIVE_FILES {
        anyhow::bail!("plugin archive contains too many files")
    }
    let mut extracted_bytes = 0u64;
    for index in 0..archive.len() {
        let file = archive.by_index(index)?;
        let enclosed = file
            .enclosed_name()
            .ok_or_else(|| anyhow::anyhow!("plugin archive contains an unsafe path"))?;
        if file
            .unix_mode()
            .is_some_and(|mode| mode & 0o170000 == 0o120000)
        {
            anyhow::bail!("plugin archive contains a symbolic link")
        }
        extracted_bytes = extracted_bytes.saturating_add(file.size());
        if extracted_bytes > MAX_EXTRACTED_BYTES {
            anyhow::bail!("plugin archive expands beyond 256 MiB")
        }
        let output = destination.join(enclosed);
        if file.is_dir() {
            std::fs::create_dir_all(&output)?;
            continue;
        }
        if let Some(parent) = output.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut output_file = std::fs::File::create(&output)?;
        #[cfg(unix)]
        if let Some(mode) = file.unix_mode() {
            use std::os::unix::fs::PermissionsExt;
            output_file.set_permissions(std::fs::Permissions::from_mode(mode & 0o777))?;
        }
        std::io::copy(&mut file.take(MAX_EXTRACTED_BYTES + 1), &mut output_file)?;
    }
    let search_root = match subdir {
        Some(subdir) => resolve_archive_subdir(destination, subdir)?,
        None => destination.to_path_buf(),
    };
    detect_package_root(&search_root, declared)
}

#[cfg(feature = "zip")]
fn resolve_archive_subdir(extracted: &Path, subdir: &str) -> Result<PathBuf> {
    let subdir_path = path_from_urlish(subdir);
    if subdir_path
        .components()
        .any(|component| matches!(component, std::path::Component::ParentDir))
    {
        anyhow::bail!("plugin archive subdirectory must not contain '..'")
    }
    let mut candidates = Vec::new();
    let direct = extracted.join(&subdir_path);
    if direct.is_dir() {
        candidates.push(direct);
    }
    for entry in std::fs::read_dir(extracted)? {
        let entry = entry?;
        let path = entry.path();
        let metadata = std::fs::symlink_metadata(&path)?;
        if metadata.file_type().is_symlink() {
            anyhow::bail!("plugin archive contains a symbolic link")
        }
        if metadata.is_dir() {
            let nested = path.join(&subdir_path);
            if nested.is_dir() {
                candidates.push(nested);
            }
        }
    }
    candidates.sort_by_key(|path| path.components().count());
    candidates
        .into_iter()
        .next()
        .ok_or_else(|| anyhow::anyhow!("plugin archive has no subdirectory {subdir}"))
}

#[cfg(feature = "zip")]
fn detect_package_root(extracted: &Path, declared: Option<MarketplaceKind>) -> Result<PathBuf> {
    let (label, mut candidates) = match declared {
        Some(MarketplaceKind::Skill) => (
            "SKILL.md",
            find_package_roots(extracted, MarketplaceKind::Skill)?,
        ),
        Some(MarketplaceKind::Plugin) => (
            "kk.plugin.json manifest",
            find_package_roots(extracted, MarketplaceKind::Plugin)?,
        ),
        None => {
            let plugins = find_package_roots(extracted, MarketplaceKind::Plugin)?;
            if plugins.is_empty() {
                (
                    "SKILL.md",
                    find_package_roots(extracted, MarketplaceKind::Skill)?,
                )
            } else {
                ("kk.plugin.json manifest", plugins)
            }
        }
    };
    candidates.sort_by_key(|path| path.components().count());
    let Some(root) = candidates.first() else {
        anyhow::bail!("plugin archive has no {label}")
    };
    let depth = root.components().count();
    if candidates
        .iter()
        .skip(1)
        .any(|candidate| candidate.components().count() == depth)
    {
        anyhow::bail!("plugin archive contains multiple plugin roots")
    }
    Ok(root.clone())
}

#[cfg(feature = "zip")]
/// Shallowest-first search for package roots of `kind` inside `root`.
fn find_package_roots(root: &Path, kind: MarketplaceKind) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    collect_package_roots(root, root, 0, kind, &mut out)?;
    Ok(out)
}

#[cfg(feature = "zip")]
fn collect_package_roots(
    root: &Path,
    current: &Path,
    depth: usize,
    kind: MarketplaceKind,
    out: &mut Vec<PathBuf>,
) -> Result<()> {
    if depth > 8 {
        return Ok(());
    }
    let is_package = match kind {
        MarketplaceKind::Plugin => super::plugin::select_manifest(current).is_some(),
        MarketplaceKind::Skill => current.join(SKILL_MANIFEST).is_file(),
    };
    if is_package {
        out.push(current.to_path_buf());
        return Ok(());
    }
    for entry in std::fs::read_dir(current)? {
        let entry = entry?;
        let path = entry.path();
        let metadata = std::fs::symlink_metadata(&path)?;
        if metadata.file_type().is_symlink() {
            anyhow::bail!("plugin archive contains a symbolic link")
        }
        if metadata.is_dir() && path.starts_with(root) {
            collect_package_roots(root, &path, depth + 1, kind, out)?;
        }
    }
    Ok(())
}

async fn install_from_directory(
    plugins_dir: &Path,
    original_source: &str,
    source_root: &Path,
    marketplace: Option<(&str, &PluginMarketplaceEntry)>,
) -> Result<InstalledPluginRecord> {
    let kind = match marketplace {
        Some((_, entry)) => entry.kind,
        None if super::plugin::select_manifest(source_root).is_some() => MarketplaceKind::Plugin,
        None => MarketplaceKind::Skill,
    };
    let (name, version) = match kind {
        MarketplaceKind::Plugin => {
            let manifest_path = super::plugin::select_manifest(source_root)
                .ok_or_else(|| anyhow::anyhow!("plugin source has no kk.plugin.json manifest"))?;
            let manifest_text = tokio::fs::read_to_string(&manifest_path).await?;
            let manifest: super::plugin::PluginManifest = serde_json::from_str(&manifest_text)?;
            super::plugin::validate_plugin_name(&manifest.name)?;
            let version = (!manifest.version.is_empty()).then_some(manifest.version);
            (manifest.name, version)
        }
        MarketplaceKind::Skill => read_skill_package(source_root).await?,
    };
    if let Some((_, entry)) = marketplace {
        if entry.id != name {
            anyhow::bail!(
                "marketplace id {} does not match {} name {}",
                entry.id,
                kind.label(),
                name
            )
        }
    }

    let packages_dir = match kind {
        MarketplaceKind::Plugin => plugins_dir.join("managed"),
        MarketplaceKind::Skill => managed_skills_dir(plugins_dir),
    };
    tokio::fs::create_dir_all(&packages_dir).await?;
    let target = packages_dir.join(&name);
    let staging = packages_dir.join(format!(".staging-{}-{}", name, uuid::Uuid::new_v4()));
    if let Err(error) = copy_directory(source_root, &staging).await {
        let _ = tokio::fs::remove_dir_all(&staging).await;
        return Err(error);
    }

    let backup = packages_dir.join(format!(".backup-{}-{}", name, uuid::Uuid::new_v4()));
    let had_target = tokio::fs::metadata(&target).await.is_ok();
    if had_target {
        tokio::fs::rename(&target, &backup).await?;
    }
    if let Err(error) = tokio::fs::rename(&staging, &target).await {
        let _ = tokio::fs::remove_dir_all(&staging).await;
        if had_target {
            let _ = tokio::fs::rename(&backup, &target).await;
        }
        return Err(error.into());
    }

    let mut installed = read_installed(plugins_dir).await?;
    let previous = installed
        .plugins
        .iter()
        .find(|record| record.id == name)
        .cloned();
    let now = chrono::Utc::now().to_rfc3339();
    let record = InstalledPluginRecord {
        id: name.clone(),
        root: target.display().to_string(),
        source: source_kind(original_source).into(),
        enabled: previous
            .as_ref()
            .map(|record| record.enabled)
            .unwrap_or(true),
        kind,
        installed_at: previous
            .as_ref()
            .map(|record| record.installed_at.clone())
            .unwrap_or_else(|| now.clone()),
        updated_at: Some(now),
        original_source: Some(original_source.to_string()),
        marketplace_source: marketplace
            .map(|(source, _)| source.to_string())
            .or_else(|| {
                previous
                    .as_ref()
                    .and_then(|record| record.marketplace_source.clone())
            }),
        marketplace_version: marketplace
            .and_then(|(_, entry)| entry.version.clone())
            .or_else(|| {
                previous
                    .as_ref()
                    .and_then(|record| record.marketplace_version.clone())
            }),
        version,
    };
    installed
        .plugins
        .retain(|existing| existing.id != record.id);
    installed.plugins.push(record.clone());
    installed.plugins.sort_by(|a, b| a.id.cmp(&b.id));
    if let Err(error) = write_installed(plugins_dir, &installed).await {
        let _ = tokio::fs::remove_dir_all(&target).await;
        if had_target {
            let _ = tokio::fs::rename(&backup, &target).await;
        }
        return Err(error);
    }
    if had_target {
        let _ = tokio::fs::remove_dir_all(backup).await;
    }
    Ok(record)
}

impl MarketplaceKind {
    fn label(self) -> &'static str {
        match self {
            Self::Plugin => "plugin",
            Self::Skill => "skill",
        }
    }
}

/// Read a skill package's identity from its `SKILL.md` frontmatter, falling
/// back to the directory name. The name doubles as the installed directory, so
/// it must satisfy the plugin id rules too.
async fn read_skill_package(root: &Path) -> Result<(String, Option<String>)> {
    let manifest = root.join(SKILL_MANIFEST);
    if !manifest.is_file() {
        anyhow::bail!("skill source {} has no {SKILL_MANIFEST}", root.display());
    }
    let text = tokio::fs::read_to_string(&manifest).await?;
    let metadata = kkagent_tools::builtin::skill::parse_frontmatter(&text);
    let name = metadata
        .name
        .filter(|value| !value.trim().is_empty())
        .or_else(|| {
            root.file_name()
                .and_then(|value| value.to_str())
                .map(str::to_string)
        });
    let name =
        name.ok_or_else(|| anyhow::anyhow!("cannot derive a skill name from {}", root.display()))?;
    super::plugin::validate_plugin_name(&name)?;
    let version = metadata
        .version
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
    Ok((name, version))
}

fn source_kind(source: &str) -> &'static str {
    if github_archive_url(source).ok().flatten().is_some() {
        "github"
    } else if url::Url::parse(source)
        .ok()
        .and_then(|url| parse_forge_repo_url(&url).ok().flatten())
        .is_some()
    {
        "git-forge"
    } else if is_http_source(source) || source.ends_with(".zip") {
        "zip-url"
    } else {
        "local-path"
    }
}

async fn copy_directory(source: &Path, destination: &Path) -> Result<()> {
    let source = source.to_path_buf();
    let destination = destination.to_path_buf();
    tokio::task::spawn_blocking(move || copy_directory_blocking(&source, &destination)).await?
}

fn copy_directory_blocking(source: &Path, destination: &Path) -> Result<()> {
    let source = std::fs::canonicalize(source)?;
    std::fs::create_dir_all(destination)?;
    let mut stack = vec![(source.clone(), destination.to_path_buf())];
    let mut files = 0usize;
    let mut bytes = 0u64;
    while let Some((from, to)) = stack.pop() {
        for entry in std::fs::read_dir(&from)? {
            let entry = entry?;
            let from_path = entry.path();
            let to_path = to.join(entry.file_name());
            let metadata = std::fs::symlink_metadata(&from_path)?;
            if metadata.file_type().is_symlink() {
                anyhow::bail!("plugin source contains a symbolic link")
            }
            if metadata.is_dir() {
                std::fs::create_dir_all(&to_path)?;
                stack.push((from_path, to_path));
            } else if metadata.is_file() {
                files += 1;
                bytes = bytes.saturating_add(metadata.len());
                if files > MAX_ARCHIVE_FILES || bytes > MAX_EXTRACTED_BYTES {
                    anyhow::bail!("plugin source is too large")
                }
                std::fs::copy(from_path, to_path)?;
            }
        }
    }
    Ok(())
}

async fn write_installed(plugins_dir: &Path, installed: &InstalledPluginsFile) -> Result<()> {
    tokio::fs::create_dir_all(plugins_dir).await?;
    let target = plugins_dir.join("installed.json");
    let staging = plugins_dir.join(format!(".installed-{}.tmp", uuid::Uuid::new_v4()));
    let bytes = serde_json::to_vec_pretty(installed)?;
    tokio::fs::write(&staging, bytes).await?;
    let backup = plugins_dir.join(format!(".installed-{}.backup", uuid::Uuid::new_v4()));
    let had_target = tokio::fs::metadata(&target).await.is_ok();
    if had_target {
        if let Err(error) = tokio::fs::rename(&target, &backup).await {
            let _ = tokio::fs::remove_file(&staging).await;
            return Err(error.into());
        }
    }
    if let Err(error) = tokio::fs::rename(&staging, &target).await {
        let _ = tokio::fs::remove_file(&staging).await;
        if had_target {
            let _ = tokio::fs::rename(&backup, &target).await;
        }
        return Err(error.into());
    }
    if had_target {
        let _ = tokio::fs::remove_file(backup).await;
    }
    Ok(())
}

async fn write_marketplaces(
    plugins_dir: &Path,
    marketplaces: &PluginMarketplacesFile,
) -> Result<()> {
    tokio::fs::create_dir_all(plugins_dir).await?;
    let target = plugins_dir.join("marketplaces.json");
    let staging = plugins_dir.join(format!(".marketplaces-{}.tmp", uuid::Uuid::new_v4()));
    tokio::fs::write(&staging, serde_json::to_vec_pretty(marketplaces)?).await?;
    if let Err(error) = replace_file(&staging, &target, plugins_dir, "marketplaces").await {
        let _ = tokio::fs::remove_file(&staging).await;
        return Err(error);
    }
    Ok(())
}

async fn replace_file(staging: &Path, target: &Path, dir: &Path, prefix: &str) -> Result<()> {
    let backup = dir.join(format!(".{prefix}-{}.backup", uuid::Uuid::new_v4()));
    let had_target = tokio::fs::metadata(target).await.is_ok();
    if had_target {
        tokio::fs::rename(target, &backup).await?;
    }
    if let Err(error) = tokio::fs::rename(staging, target).await {
        if had_target {
            let _ = tokio::fs::rename(&backup, target).await;
        }
        return Err(error.into());
    }
    if had_target {
        let _ = tokio::fs::remove_file(backup).await;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn temp_dir() -> PathBuf {
        std::env::temp_dir().join(format!("kkagent-marketplace-{}", uuid::Uuid::new_v4()))
    }

    #[tokio::test]
    async fn resolves_local_marketplace_sources() {
        let root = temp_dir();
        tokio::fs::create_dir_all(root.join("plugins/demo"))
            .await
            .unwrap();
        tokio::fs::write(
            root.join("plugins/demo/kk.plugin.json"),
            r#"{"name":"demo","version":"1.0.0"}"#,
        )
        .await
        .unwrap();
        tokio::fs::write(
            root.join("marketplace.json"),
            r#"{"version":"1","plugins":[{"id":"demo","source":"./plugins/demo"}]}"#,
        )
        .await
        .unwrap();
        let catalog = load_marketplace("marketplace.json", &root).await.unwrap();
        assert_eq!(catalog.plugins.len(), 1);
        assert_eq!(catalog.plugins[0].display_name, "demo");
        assert_eq!(
            PathBuf::from(&catalog.plugins[0].source),
            root.join("./plugins/demo")
        );
        let manager = crate::plugin::PluginManager::discover(&root.join("plugins")).await;
        let catalog = manager
            .marketplace("marketplace.json", &root)
            .await
            .unwrap();
        assert!(catalog.plugins[0].installed);
        assert_eq!(
            catalog.plugins[0].installed_version.as_deref(),
            Some("1.0.0")
        );
        let _ = tokio::fs::remove_dir_all(root).await;
    }

    #[tokio::test]
    async fn adds_and_removes_a_marketplace_registry_entry() {
        let root = temp_dir();
        tokio::fs::create_dir_all(&root).await.unwrap();
        tokio::fs::write(root.join("marketplace.json"), r#"{"plugins":[]}"#)
            .await
            .unwrap();

        let added = add_marketplace(
            &root.join("plugins"),
            "marketplace.json",
            Some("Local test"),
            &root,
        )
        .await
        .unwrap();
        assert_eq!(added.name, "Local test");
        assert!(
            add_marketplace(&root.join("plugins"), "marketplace.json", None, &root,)
                .await
                .unwrap_err()
                .to_string()
                .contains("already added")
        );
        assert_eq!(
            read_marketplaces(&root.join("plugins"))
                .await
                .unwrap()
                .marketplaces
                .len(),
            1
        );
        remove_marketplace(&root.join("plugins"), &added.id)
            .await
            .unwrap();
        assert!(read_marketplaces(&root.join("plugins"))
            .await
            .unwrap()
            .marketplaces
            .is_empty());
        let _ = tokio::fs::remove_dir_all(root).await;
    }

    #[tokio::test]
    async fn installs_and_disables_a_local_plugin() {
        let root = temp_dir();
        let source = root.join("source");
        let plugins = root.join("home/plugins");
        tokio::fs::create_dir_all(&source).await.unwrap();
        tokio::fs::write(
            source.join("kk.plugin.json"),
            r#"{"name":"demo","version":"1.2.3"}"#,
        )
        .await
        .unwrap();
        tokio::fs::write(
            root.join("marketplace.json"),
            format!(
                r#"{{"plugins":[{{"id":"demo","version":"1.2.3","source":{}}}]}}"#,
                serde_json::to_string(source.to_str().unwrap()).unwrap()
            ),
        )
        .await
        .unwrap();
        let initial_catalog = load_marketplace("marketplace.json", &root).await.unwrap();
        let record = install_plugin(
            &plugins,
            &initial_catalog.plugins[0].source,
            Some((&initial_catalog.source, &initial_catalog.plugins[0])),
        )
        .await
        .unwrap();
        assert_eq!(record.id, "demo");
        assert!(plugins.join("managed/demo/kk.plugin.json").is_file());
        set_plugin_enabled(&plugins, "demo", false).await.unwrap();
        assert!(!read_installed(&plugins).await.unwrap().plugins[0].enabled);
        let manager = crate::plugin::PluginManager::discover(&plugins).await;
        let listed = manager.list().await;
        assert_eq!(listed.len(), 1);
        assert!(!listed[0].enabled);
        assert!(listed[0].managed);
        tokio::fs::write(
            source.join("kk.plugin.json"),
            r#"{"name":"demo","version":"2.0.0"}"#,
        )
        .await
        .unwrap();
        tokio::fs::write(
            root.join("marketplace.json"),
            format!(
                r#"{{"plugins":[{{"id":"demo","version":"2.0.0","source":{}}}]}}"#,
                serde_json::to_string(source.to_str().unwrap()).unwrap()
            ),
        )
        .await
        .unwrap();
        let catalog = manager
            .marketplace("marketplace.json", &root)
            .await
            .unwrap();
        assert!(catalog.plugins[0].installed);
        assert_eq!(
            catalog.plugins[0].installed_version.as_deref(),
            Some("1.2.3")
        );
        assert!(catalog.plugins[0].update_available);
        let updated = manager.update("demo").await.unwrap();
        assert_eq!(updated.version.as_deref(), Some("2.0.0"));
        assert!(!updated.enabled);
        assert_eq!(
            updated.marketplace_source.as_deref(),
            Some(initial_catalog.source.as_str())
        );
        remove_plugin(&plugins, "demo").await.unwrap();
        assert!(read_installed(&plugins).await.unwrap().plugins.is_empty());
        assert!(plugins.join("managed/demo").is_dir());
        manager.reload().await.unwrap();
        assert!(manager.list().await.is_empty());
        let _ = tokio::fs::remove_dir_all(root).await;
    }

    #[tokio::test]
    async fn installs_updates_and_removes_a_marketplace_skill() {
        let root = temp_dir();
        let source = root.join("source").join("release-notes");
        tokio::fs::create_dir_all(source.join("references"))
            .await
            .unwrap();
        tokio::fs::write(
            source.join("SKILL.md"),
            "---\nname: release-notes\ndescription: Draft notes\nversion: 1.0.0\n---\nDraft them.",
        )
        .await
        .unwrap();
        tokio::fs::write(source.join("references/checklist.md"), "Checklist")
            .await
            .unwrap();
        let catalog_path = root.join("marketplace.json");
        let catalog_text = |version: &str| {
            let entry_source = serde_json::to_string(source.to_str().unwrap()).unwrap();
            format!(
                r#"{{"plugins":[{{"id":"release-notes","type":"skill","version":"{version}","source":{entry_source}}}]}}"#
            )
        };
        tokio::fs::write(&catalog_path, catalog_text("1.0.0"))
            .await
            .unwrap();

        let catalog = load_marketplace("marketplace.json", &root).await.unwrap();
        assert_eq!(catalog.plugins[0].kind, MarketplaceKind::Skill);

        let plugins = root.join("plugins");
        let record = install_plugin(
            &plugins,
            &catalog.plugins[0].source,
            Some((&catalog.source, &catalog.plugins[0])),
        )
        .await
        .unwrap();
        assert_eq!(record.kind, MarketplaceKind::Skill);
        assert_eq!(record.version.as_deref(), Some("1.0.0"));
        let installed_skill = managed_skills_dir(&plugins).join("release-notes");
        assert!(installed_skill.join("SKILL.md").is_file());
        assert!(installed_skill.join("references/checklist.md").is_file());

        // A skill is not a plugin: discovery must not surface it as one.
        let manager = crate::plugin::PluginManager::discover(&plugins).await;
        assert!(manager.list().await.is_empty());
        let refreshed = manager
            .marketplace("marketplace.json", &root)
            .await
            .unwrap();
        assert!(refreshed.plugins[0].installed);
        assert!(!refreshed.plugins[0].update_available);

        // Bumping both the package and the catalog entry reads as an update.
        tokio::fs::write(
            source.join("SKILL.md"),
            "---\nname: release-notes\nversion: 2.0.0\n---\nNewer.",
        )
        .await
        .unwrap();
        tokio::fs::write(&catalog_path, catalog_text("2.0.0"))
            .await
            .unwrap();
        let refreshed = manager
            .marketplace("marketplace.json", &root)
            .await
            .unwrap();
        assert!(refreshed.plugins[0].update_available);
        let updated = manager.update("release-notes").await.unwrap();
        assert_eq!(updated.version.as_deref(), Some("2.0.0"));
        assert_eq!(updated.kind, MarketplaceKind::Skill);

        // Disabling records the kind so the server can mirror it into the
        // skill catalog.
        assert_eq!(
            set_plugin_enabled(&plugins, "release-notes", false)
                .await
                .unwrap(),
            MarketplaceKind::Skill
        );
        assert!(!read_installed(&plugins).await.unwrap().plugins[0].enabled);

        // Unlike plugins, an uninstalled skill has to leave the disk or the
        // catalog would keep discovering it.
        remove_plugin(&plugins, "release-notes").await.unwrap();
        assert!(read_installed(&plugins).await.unwrap().plugins.is_empty());
        assert!(!installed_skill.exists());
        let _ = tokio::fs::remove_dir_all(root).await;
    }

    #[tokio::test]
    async fn skill_entry_without_a_skill_md_fails() {
        let root = temp_dir();
        let source = root.join("source").join("not-a-skill");
        tokio::fs::create_dir_all(&source).await.unwrap();
        tokio::fs::write(source.join("README.md"), "nothing here")
            .await
            .unwrap();
        tokio::fs::write(
            root.join("marketplace.json"),
            format!(
                r#"{{"plugins":[{{"id":"not-a-skill","type":"skill","source":{}}}]}}"#,
                serde_json::to_string(source.to_str().unwrap()).unwrap()
            ),
        )
        .await
        .unwrap();
        let catalog = load_marketplace("marketplace.json", &root).await.unwrap();
        let error = install_plugin(
            &root.join("plugins"),
            &catalog.plugins[0].source,
            Some((&catalog.source, &catalog.plugins[0])),
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("SKILL.md"), "{error}");
        let _ = tokio::fs::remove_dir_all(root).await;
    }

    #[tokio::test]
    async fn rejects_unknown_marketplace_entry_types() {
        let root = temp_dir();
        tokio::fs::create_dir_all(&root).await.unwrap();
        tokio::fs::write(
            root.join("marketplace.json"),
            r#"{"plugins":[{"id":"mystery","type":"theme","source":"./mystery"}]}"#,
        )
        .await
        .unwrap();
        let error = load_marketplace("marketplace.json", &root)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("unsupported type theme"));
        let _ = tokio::fs::remove_dir_all(root).await;
    }

    #[tokio::test]
    async fn rejects_archive_path_traversal() {
        let root = temp_dir();
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        writer
            .start_file("../escaped", zip::write::SimpleFileOptions::default())
            .unwrap();
        writer.write_all(b"unsafe").unwrap();
        let archive = writer.finish().unwrap().into_inner();
        let error = extract_archive(archive, root.join("extract"), None, None)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("unsafe path"));
        assert!(!root.join("escaped").exists());
        let _ = tokio::fs::remove_dir_all(root).await;
    }

    #[tokio::test]
    async fn installs_a_nested_zip_plugin() {
        let root = temp_dir();
        tokio::fs::create_dir_all(&root).await.unwrap();
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        writer
            .start_file(
                "demo-release/kk.plugin.json",
                zip::write::SimpleFileOptions::default()
                    .compression_method(zip::CompressionMethod::Deflated),
            )
            .unwrap();
        writer
            .write_all(br#"{"name":"zip-demo","version":"1.0.0"}"#)
            .unwrap();
        let archive = writer.finish().unwrap().into_inner();
        let archive_path = root.join("demo.zip");
        tokio::fs::write(&archive_path, archive).await.unwrap();
        let plugins = root.join("plugins");
        let record = install_plugin(&plugins, archive_path.to_str().unwrap(), None)
            .await
            .unwrap();
        assert_eq!(record.id, "zip-demo");
        assert!(plugins.join("managed/zip-demo/kk.plugin.json").is_file());
        let _ = tokio::fs::remove_dir_all(root).await;
    }

    #[tokio::test]
    async fn marketplace_installs_multiple_plugins() {
        let root = temp_dir();
        let workspace = root.join("marketplace-root");
        for (name, version) in [("alpha-demo", "1.0.0"), ("beta-demo", "2.0.0")] {
            tokio::fs::create_dir_all(workspace.join(format!("plugins/{name}")))
                .await
                .unwrap();
            tokio::fs::write(
                workspace.join(format!("plugins/{name}/kk.plugin.json")),
                format!(r#"{{"name":"{name}","version":"{version}"}}"#),
            )
            .await
            .unwrap();
        }
        tokio::fs::write(
            workspace.join("marketplace.json"),
            r#"{
  "version": "1",
  "plugins": [
    {"id": "alpha-demo", "source": "./plugins/alpha-demo"},
    {"id": "beta-demo", "source": "./plugins/beta-demo"}
  ]
}"#,
        )
        .await
        .unwrap();

        let catalog_path = workspace.join("marketplace.json");
        let catalog = load_marketplace(catalog_path.to_str().unwrap(), &workspace)
            .await
            .unwrap();
        assert_eq!(catalog.plugins.len(), 2);

        let plugins_dir = root.join("plugins");
        for entry in &catalog.plugins {
            install_plugin(&plugins_dir, &entry.source, Some((&catalog.source, entry)))
                .await
                .unwrap();
        }
        let manager = crate::plugin::PluginManager::discover(&plugins_dir).await;
        let listed = manager.list().await;
        assert_eq!(
            listed
                .iter()
                .map(|plugin| plugin.name.as_str())
                .collect::<Vec<_>>(),
            vec!["alpha-demo", "beta-demo"]
        );
        assert!(listed.iter().all(|plugin| plugin.managed && plugin.enabled));
        let refreshed = manager
            .marketplace(catalog_path.to_str().unwrap(), &workspace)
            .await
            .unwrap();
        assert!(refreshed.plugins.iter().all(|entry| entry.installed));
        assert!(refreshed
            .plugins
            .iter()
            .all(|entry| !entry.update_available));
        let _ = tokio::fs::remove_dir_all(root).await;
    }

    #[test]
    fn resolves_supported_github_sources_without_api_calls() {
        assert_eq!(
            github_archive_url("https://github.com/acme/demo")
                .unwrap()
                .unwrap(),
            "https://codeload.github.com/acme/demo/zip/HEAD"
        );
        assert_eq!(
            github_archive_url("https://github.com/acme/demo/tree/release/1.x")
                .unwrap()
                .unwrap(),
            "https://codeload.github.com/acme/demo/zip/release/1.x"
        );
        assert_eq!(
            github_archive_url("https://github.com/acme/demo/releases/tag/v1.2.3")
                .unwrap()
                .unwrap(),
            "https://codeload.github.com/acme/demo/zip/v1.2.3"
        );
    }

    #[test]
    fn resolves_gitbucket_style_tree_subdir_downloads() {
        let attempts =
            forge_download_attempts("http://10.10.10.205:8091/bjc/kk-plugins/tree/main/codesearch")
                .unwrap();
        assert_eq!(
            attempts,
            vec![
                ForgeDownloadAttempt {
                    download_url: "http://10.10.10.205:8091/bjc/kk-plugins/archive/main.zip".into(),
                    subdir: Some("codesearch".into()),
                },
                ForgeDownloadAttempt {
                    download_url:
                        "http://10.10.10.205:8091/bjc/kk-plugins/archive/main/codesearch.zip".into(),
                    subdir: None,
                },
            ]
        );
    }

    #[test]
    fn marketplace_repo_root_falls_back_to_raw_catalog() {
        let url = url::Url::parse("http://10.10.10.205:8091/bjc/kk-plugins").unwrap();
        let fallbacks = marketplace_catalog_fallbacks(&url);
        assert_eq!(
            fallbacks
                .iter()
                .map(|value| value.as_str())
                .collect::<Vec<_>>(),
            vec![
                "http://10.10.10.205:8091/bjc/kk-plugins/raw/main/marketplace.json",
                "http://10.10.10.205:8091/bjc/kk-plugins/raw/master/marketplace.json",
            ]
        );
        assert!(marketplace_catalog_fallbacks(
            &url::Url::parse("http://10.10.10.205:8091/bjc/kk-plugins/raw/main/marketplace.json")
                .unwrap()
        )
        .is_empty());
    }

    #[tokio::test]
    async fn installs_plugin_from_multi_root_zip_subdir() {
        let root = temp_dir();
        tokio::fs::create_dir_all(&root).await.unwrap();
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        for (path, body) in [
            (
                "repo-main/codesearch/kk.plugin.json",
                br#"{"name":"codesearch","version":"1.0.0"}"#,
            ),
            (
                "repo-main/web-search/kk.plugin.json",
                br#"{"name":"web-search","version":"1.0.0"}"#,
            ),
        ] {
            writer
                .start_file(
                    path,
                    zip::write::SimpleFileOptions::default()
                        .compression_method(zip::CompressionMethod::Deflated),
                )
                .unwrap();
            writer.write_all(body).unwrap();
        }
        let archive = writer.finish().unwrap().into_inner();
        let extracted = extract_archive(
            archive,
            root.join("extract"),
            Some("codesearch".into()),
            None,
        )
        .await
        .unwrap();
        assert!(extracted.join("kk.plugin.json").is_file());
        assert!(extracted.ends_with("codesearch"));
        let _ = tokio::fs::remove_dir_all(root).await;
    }
}
