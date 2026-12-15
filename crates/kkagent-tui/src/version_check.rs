//! Release version check — the check itself runs on the server.
//!
//! The TUI used to query the GitHub Releases API directly. That bypassed the
//! server's outbound proxy policy, and compared releases against the *client*
//! binary even when it was driving a remote server over `--connect` / SSH. Now
//! the TUI only asks `runtime.version_check` and renders what it answers; there
//! is no HTTP client and no cache in this crate.

use serde_json::Value;

/// One `runtime.version_check` answer.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VersionStatus {
    /// Version of the server binary that answered.
    pub current: String,
    /// Latest published release tag, when known.
    pub latest: Option<String>,
    /// Release page URL, when known.
    pub release_url: Option<String>,
    /// The server's ready-to-print one-line hint.
    pub hint: Option<String>,
    /// Whether the published release is newer than the server's version.
    pub update_available: bool,
    /// Why the last check failed, if it did.
    pub error: Option<String>,
}

impl VersionStatus {
    /// Parse a `runtime.version_check` reply. A reply without a usable hint or
    /// version says nothing, so `None` rather than an empty status.
    pub fn from_rpc(value: &Value) -> Option<Self> {
        let current = value.get("current").and_then(|v| v.as_str())?.to_string();
        if current.trim().is_empty() {
            return None;
        }
        let text = |key: &str| {
            value
                .get(key)
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
        };
        Some(Self {
            current,
            latest: text("latest"),
            release_url: text("release_url"),
            hint: text("hint"),
            update_available: value
                .get("update_available")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            error: text("error"),
        })
    }

    /// The one-line message to show, when there is something to say.
    ///
    /// A failed check stays silent: it is decoration, not an error worth a
    /// startup notice.
    pub fn notice(&self) -> Option<String> {
        if self.error.is_some() {
            return None;
        }
        self.update_available.then(|| self.hint.clone()).flatten()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reads_an_available_update_from_the_reply() {
        let status = VersionStatus::from_rpc(&json!({
            "current": "0.6.8",
            "latest": "v0.7.0",
            "release_url": "https://github.com/Ken-u/kkagent/releases/tag/v0.7.0",
            "update_available": true,
            "hint": "update available: v0.7.0 (current 0.6.8); run kkagent-update to upgrade",
            "checked_at_unix": 1_700_000_000u64,
        }))
        .expect("status");
        assert!(status.update_available);
        let notice = status.notice().expect("notice");
        assert!(notice.contains("v0.7.0"), "{notice}");
        assert!(notice.contains("kkagent-update"), "{notice}");
    }

    #[test]
    fn an_up_to_date_server_says_nothing() {
        let status = VersionStatus::from_rpc(&json!({
            "current": "0.6.8", "latest": "v0.6.8", "update_available": false
        }))
        .expect("status");
        assert!(!status.update_available);
        assert!(status.notice().is_none());
    }

    #[test]
    fn a_failed_check_is_kept_but_not_shown() {
        let status = VersionStatus::from_rpc(&json!({
            "current": "0.6.8",
            "latest": "v0.7.0",
            "update_available": true,
            "hint": "update available: v0.7.0",
            "error": "dns failure",
        }))
        .expect("status");
        assert_eq!(status.error.as_deref(), Some("dns failure"));
        assert!(
            status.notice().is_none(),
            "a failed check must not turn into a startup notice"
        );
    }

    #[test]
    fn a_reply_without_a_version_is_ignored() {
        // An older server that does not implement the RPC, or a malformed
        // answer, must not produce a notice.
        assert!(VersionStatus::from_rpc(&json!({"error": "unknown method"})).is_none());
        assert!(VersionStatus::from_rpc(&json!({"current": "  "})).is_none());
        assert!(VersionStatus::from_rpc(&Value::Null).is_none());
    }
}
