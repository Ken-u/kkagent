//! Release version check: fetch the latest GitHub release, compare and cache.
//!
//! Runs server-side. A client must not reach the network itself: the TUI used
//! to call the GitHub API directly, which bypassed the server's outbound proxy
//! policy and compared against the *client* binary's version even when it was
//! driving a remote server over `--connect` / SSH.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Cache lifetime after a successful check.
pub const CACHE_HOURS: u64 = 24;
/// Retry window after a failed check — shorter so a transient error does not
/// hide an available release for a whole day.
pub const ERROR_RETRY_HOURS: u64 = 1;

/// The GitHub Releases endpoint the check reads. Stored in the cache so a
/// cache written by a different source is never mistaken for a release record.
pub const LATEST_RELEASE_API: &str = "https://api.github.com/repos/Ken-u/kkagent/releases/latest";

const REQUEST_TIMEOUT_MS: u64 = 5_000;

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct LatestRelease {
    #[serde(rename = "tag_name")]
    pub version: String,
    #[serde(rename = "html_url")]
    pub release_url: String,
    #[serde(default)]
    pub body: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct VersionCache {
    pub checked_at_unix: u64,
    #[serde(default)]
    pub source: Option<String>,
    pub latest: Option<String>,
    pub note: Option<String>,
    #[serde(default)]
    pub release_url: Option<String>,
    pub error: Option<String>,
}

/// The answer of one version check, cache-backed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VersionCheck {
    /// Version of the running server binary — the thing that would be upgraded.
    pub current: String,
    /// Latest published release tag, when known.
    pub latest: Option<String>,
    /// Release page URL, when known.
    pub release_url: Option<String>,
    /// Whether the published release is newer than `current`.
    pub update_available: bool,
    /// Ready-to-print one-line hint, present exactly when `update_available`.
    pub hint: Option<String>,
    /// When the cached answer was produced.
    pub checked_at_unix: u64,
    /// Why the last check failed, if it did.
    pub error: Option<String>,
}

impl VersionCheck {
    pub fn to_json(&self) -> serde_json::Value {
        let mut value = serde_json::json!({
            "current": self.current,
            "update_available": self.update_available,
            "checked_at_unix": self.checked_at_unix,
        });
        if let Some(latest) = &self.latest {
            value["latest"] = serde_json::json!(latest);
        }
        if let Some(url) = &self.release_url {
            value["release_url"] = serde_json::json!(url);
        }
        if let Some(hint) = &self.hint {
            value["hint"] = serde_json::json!(hint);
        }
        if let Some(error) = &self.error {
            value["error"] = serde_json::json!(error);
        }
        value
    }
}

fn cache_path() -> PathBuf {
    kkagent_config::default_config_dir().join("version_check.json")
}

pub fn load_cache() -> VersionCache {
    let Ok(raw) = std::fs::read_to_string(cache_path()) else {
        return VersionCache::default();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

pub fn save_cache(cache: &VersionCache) {
    let path = cache_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let Ok(body) = serde_json::to_string_pretty(cache) else {
        return;
    };
    write_atomic(&path, &body);
}

/// Replace `path` with `body` in one rename, without a torn intermediate.
///
/// Every TUI startup checks, and a concurrent `force` check can write at the
/// same time. A torn file parses as `VersionCache::default()`, which reads as
/// "no cache" and re-fetches the release API for nothing.
///
/// The temporary name has to be **unique per writer**. A fixed
/// `version_check.json.tmp` meant two concurrent writers shared one file: the
/// first renamed it away and the second kept writing into the file handle it
/// already held, so a reader could pick up half a JSON document.
fn write_atomic(path: &Path, body: &str) {
    let Some(tmp) = unique_tmp_path(path) else {
        return;
    };
    if std::fs::write(&tmp, body).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return;
    }
    // `std::fs::rename` replaces the destination on both platforms (it calls
    // `MoveFileEx(.., MOVEFILE_REPLACE_EXISTING)` on Windows), so the old
    // `remove_file` first — which opened a window with no cache at all and lost
    // the existing file if the rename then failed — is gone.
    if std::fs::rename(&tmp, path).is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
}

/// A unique temporary name beside `path` (`<stem>.<pid>-<nanos>.tmp`).
///
/// `None` when the name cannot be built, which is a reason not to write at all
/// rather than to share a fixed name with another writer.
fn unique_tmp_path(path: &Path) -> Option<PathBuf> {
    let stem = path.file_stem()?.to_str()?;
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    // The counter makes two writers in the same process (a test, or two checks
    // racing on one machine) distinct even within the same nanosecond.
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let name = format!("{stem}.{}-{nanos}-{seq}.tmp", std::process::id());
    Some(path.with_file_name(name))
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Whether the cached answer is too old to reuse.
pub fn cache_is_stale_at(cache: &VersionCache, now: u64) -> bool {
    if cache.checked_at_unix == 0 || cache.source.as_deref() != Some(LATEST_RELEASE_API) {
        return true;
    }
    // A timestamp from the future means the clock was rolled back: treat it as
    // stale instead of letting `saturating_sub` pin a stale `latest` forever.
    if cache.checked_at_unix > now {
        return true;
    }
    let max_age = if cache.error.is_some() {
        ERROR_RETRY_HOURS
    } else {
        CACHE_HOURS
    };
    now.saturating_sub(cache.checked_at_unix) > max_age * 3600
}

pub fn cache_is_stale() -> bool {
    cache_is_stale_at(&load_cache(), now_unix())
}

/// Turn a cached record into the RPC answer for `current`.
pub fn outcome_from_cache(current: &str, cache: &VersionCache) -> VersionCheck {
    let latest = cache
        .latest
        .clone()
        .filter(|value| !value.trim().is_empty());
    let release_url = cache
        .release_url
        .clone()
        .filter(|value| !value.trim().is_empty());
    let update_available = latest
        .as_deref()
        .is_some_and(|latest| version_newer(latest, current));
    VersionCheck {
        current: current.to_string(),
        hint: update_available.then(|| {
            update_hint(
                current,
                latest.as_deref().unwrap_or_default(),
                release_url.as_deref(),
            )
        }),
        latest,
        release_url,
        update_available,
        checked_at_unix: cache.checked_at_unix,
        error: cache.error.clone(),
    }
}

/// Check for a newer release, reusing the cache when it is still fresh.
///
/// `force` re-checks even inside the cache window (`/check-update`).
pub async fn check(current: &str, force: bool) -> VersionCheck {
    let cache = load_cache();
    if !force && !cache_is_stale_at(&cache, now_unix()) {
        return outcome_from_cache(current, &cache);
    }
    match fetch_latest().await {
        Ok(release) => {
            record_latest(&release);
            outcome_from_cache(current, &load_cache())
        }
        Err(error) => {
            record_check_error(&error.to_string());
            outcome_from_cache(current, &load_cache())
        }
    }
}

pub async fn fetch_latest() -> anyhow::Result<LatestRelease> {
    // Same outbound path as every other web service: the endpoint's proxy
    // policy applies instead of an ad-hoc client.
    let client = kkagent_tools::web_providers::build_web_client(
        LATEST_RELEASE_API,
        REQUEST_TIMEOUT_MS,
        kkagent_config::WebProxyMode::Auto,
    )?;
    let release = client
        .get(LATEST_RELEASE_API)
        .header(
            reqwest::header::USER_AGENT,
            concat!("kkagent/", env!("CARGO_PKG_VERSION")),
        )
        .header(reqwest::header::ACCEPT, "application/vnd.github+json")
        .send()
        .await?
        .error_for_status()?
        .json::<LatestRelease>()
        .await?;
    if release.version.trim().is_empty() || release.release_url.trim().is_empty() {
        anyhow::bail!("latest release response is missing tag_name or html_url");
    }
    Ok(release)
}

fn update_hint(current: &str, latest: &str, release_url: Option<&str>) -> String {
    let suffix = release_url
        .filter(|url| !url.is_empty())
        .map(|url| format!(" — {url}"))
        .unwrap_or_default();
    let updater = if cfg!(windows) {
        "kkagent-update.ps1"
    } else {
        "kkagent-update"
    };
    format!("update available: {latest} (current {current}); run {updater} to upgrade{suffix}")
}

/// Record a freshly fetched latest version.
pub fn record_latest(release: &LatestRelease) {
    let cache = VersionCache {
        checked_at_unix: now_unix(),
        source: Some(LATEST_RELEASE_API.into()),
        latest: Some(release.version.clone()),
        note: (!release.body.is_empty()).then(|| release.body.clone()),
        release_url: Some(release.release_url.clone()),
        error: None,
    };
    save_cache(&cache);
}

pub fn record_check_error(err: &str) {
    let mut cache = load_cache();
    if cache.source.as_deref() != Some(LATEST_RELEASE_API) {
        cache.latest = None;
        cache.note = None;
        cache.release_url = None;
    }
    cache.checked_at_unix = now_unix();
    cache.source = Some(LATEST_RELEASE_API.into());
    cache.error = Some(err.to_string());
    save_cache(&cache);
}

pub fn version_newer(a: &str, b: &str) -> bool {
    let parse = |value: &str| semver::Version::parse(value.trim().trim_start_matches('v'));
    matches!((parse(a), parse(b)), (Ok(latest), Ok(current)) if latest > current)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The temporary file used for the atomic replace must be unique per
    /// writer. A fixed `version_check.json.tmp` let two concurrent writers
    /// share one file: the first renamed it away while the second kept writing
    /// into the handle it held, so a reader could see half a JSON document.
    #[test]
    fn the_atomic_replace_uses_a_unique_temporary_name() {
        let dir = std::env::temp_dir().join(format!("kkagent-vc-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("version_check.json");

        let first = unique_tmp_path(&path).expect("a name");
        let second = unique_tmp_path(&path).expect("a name");
        assert_ne!(first, second, "two writers must not share a temporary file");
        assert_ne!(first, path, "the temporary name is not the destination");
        assert_eq!(
            first.parent(),
            path.parent(),
            "the temp file sits beside the destination so the rename is same-volume"
        );
        assert_eq!(
            first.extension().and_then(|e| e.to_str()),
            Some("tmp"),
            "a leftover temp file is recognisable: {}",
            first.display()
        );
        assert!(
            !first.to_string_lossy().contains("version_check.json."),
            "the name is not the fixed `<path>.tmp`: {}",
            first.display()
        );

        // A concurrent replace leaves a whole document behind: one of the two
        // bodies wins and the file still parses.
        write_atomic(&path, r#"{"a": 1}"#);
        write_atomic(&path, r#"{"a": 2}"#);
        let raw = std::fs::read_to_string(&path).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert!(
            parsed["a"] == 1 || parsed["a"] == 2,
            "a concurrent replace must not tear the file: {raw}"
        );
        // No temporary files survive the replace.
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn cache_with(latest: &str, checked_at: u64, error: Option<&str>) -> VersionCache {
        VersionCache {
            checked_at_unix: checked_at,
            source: Some(LATEST_RELEASE_API.into()),
            latest: Some(latest.into()),
            note: None,
            release_url: Some("https://example.test/releases/tag/v0.3.0".into()),
            error: error.map(str::to_string),
        }
    }

    #[test]
    fn compares_semver() {
        assert!(version_newer("0.2.0", "0.1.9"));
        assert!(version_newer("v1.0.1", "1.0.0"));
        assert!(version_newer("1.0.0", "1.0.0-beta.1"));
        assert!(!version_newer("0.1.0", "0.1.0"));
        assert!(!version_newer("not-a-version", "0.1.0"));
    }

    #[test]
    fn builds_an_actionable_release_hint() {
        let release = LatestRelease {
            version: "v0.3.0".into(),
            release_url: "https://github.com/example/releases/tag/v0.3.0".into(),
            body: String::new(),
        };
        let hint = update_hint("0.2.0", &release.version, Some(&release.release_url));
        assert!(hint.contains(if cfg!(windows) {
            "run kkagent-update.ps1"
        } else {
            "run kkagent-update"
        }));
        assert!(hint.contains(&release.release_url));
        assert!(!version_newer("0.3.0", &release.version));
    }

    #[test]
    fn cache_is_fresh_inside_the_window_and_stale_after_it() {
        let now = 10_000_000;
        assert!(!cache_is_stale_at(
            &cache_with("v0.9.0", now - 3600, None),
            now
        ));
        assert!(cache_is_stale_at(
            &cache_with("v0.9.0", now - 25 * 3600, None),
            now
        ));
        // A failed check retries after an hour, not a day.
        assert!(cache_is_stale_at(
            &cache_with("v0.9.0", now - 2 * 3600, Some("offline")),
            now
        ));
        assert!(!cache_is_stale_at(
            &cache_with("v0.9.0", now - 60, Some("offline")),
            now
        ));
        // A cache from another source is never reused.
        let mut foreign = cache_with("v0.9.0", now, None);
        foreign.source = Some("https://example.test/elsewhere".into());
        assert!(cache_is_stale_at(&foreign, now));
        // A timestamp from the future means the clock was rolled back: the
        // cache must not stay "fresh" forever on a `saturating_sub`.
        assert!(cache_is_stale_at(
            &cache_with("v0.9.0", now + 3600, None),
            now
        ));
    }

    #[test]
    fn outcome_reports_the_hint_only_when_a_newer_release_exists() {
        let now = now_unix();
        let newer = outcome_from_cache("0.2.0", &cache_with("v0.3.0", now, None));
        assert!(newer.update_available);
        let hint = newer.hint.expect("hint");
        assert!(hint.contains("v0.3.0"), "{hint}");
        assert!(hint.contains("current 0.2.0"), "{hint}");

        let same = outcome_from_cache("0.3.0", &cache_with("v0.3.0", now, None));
        assert!(!same.update_available);
        assert!(same.hint.is_none());
        assert_eq!(same.latest.as_deref(), Some("v0.3.0"));
    }

    #[test]
    fn a_failed_check_keeps_the_previous_release_in_the_answer() {
        let now = now_unix();
        let check = outcome_from_cache("0.2.0", &cache_with("v0.3.0", now, Some("dns failure")));
        assert_eq!(check.error.as_deref(), Some("dns failure"));
        assert_eq!(check.latest.as_deref(), Some("v0.3.0"));
        let json = check.to_json();
        assert_eq!(json["error"], serde_json::json!("dns failure"));
        assert_eq!(json["update_available"], serde_json::json!(true));
    }
}
