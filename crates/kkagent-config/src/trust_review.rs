//! Git trust discovery and review planning.
//!
//! Security-critical policy: what a workspace may reach outside its own root
//! (Git metadata, global Git configuration) and which grants a user still has
//! to approve. It lives here, not in the TUI crate, so the binary that starts
//! the server does not depend on a client for its trust decisions, and so the
//! question set has exactly one definition.
//!
//! [`plan_review`] computes a [`WorkspaceTrustReview`] from the grants already
//! in force (`AppConfig::workspace_trust`, which the caller loaded) plus a
//! fresh discovery; a UI renders its [`TrustQuestion`]s and hands the answers
//! back to [`WorkspaceTrustReview::apply_answers`].
//!
//! The review never reads or writes the trust store, and it does not
//! normalise: applying and persisting the result is the caller's job, and there
//! are two callers — the server when it accepts a `workspace.trust` RPC, and
//! the binary's local startup review (`ensure_workspace_trust`). Both run the
//! record through [`crate::canonicalize_workspace_trust`] before using it, so
//! what is in force and what is on disk agree; only the local startup review
//! writes the file, because the RPC exists to hand the server a record the
//! client already loaded from it.

use crate::workspace_trust::{git_environment, WorkspaceTrust};
use crate::AppConfig;
use anyhow::{Context, Result};
use std::collections::{BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Command;

const MAX_CONFIG_INCLUDE_FILES: usize = 64;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GitTrustDiscovery {
    pub external_metadata: Vec<String>,
    pub config_roots: Vec<String>,
    pub repo_config_path: Option<String>,
    pub config_paths: Vec<String>,
    pub ignore_path: Option<String>,
    pub attributes_path: Option<String>,
    pub risks: Vec<String>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrustQuestionKind {
    Workspace,
    GitMetadata,
    GlobalGitConfig,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrustQuestion {
    pub kind: TrustQuestionKind,
    pub title: String,
    pub summary: String,
    pub details: Vec<String>,
    pub allow_label: String,
    pub deny_label: String,
}

/// The questions a workspace still needs answered, plus everything needed to
/// turn the answers into the record to store.
#[derive(Debug, Clone)]
pub struct WorkspaceTrustReview {
    workspace: PathBuf,
    discovery: GitTrustDiscovery,
    record: WorkspaceTrust,
    questions: Vec<TrustQuestion>,
}

impl WorkspaceTrustReview {
    pub fn workspace(&self) -> &Path {
        &self.workspace
    }

    pub fn discovery(&self) -> &GitTrustDiscovery {
        &self.discovery
    }

    /// The record the answers will be applied to (the inherited record, or a
    /// fresh one for a workspace that has never been reviewed).
    pub fn record(&self) -> &WorkspaceTrust {
        &self.record
    }

    pub fn questions(&self) -> &[TrustQuestion] {
        &self.questions
    }

    pub fn needs_answers(&self) -> bool {
        !self.questions.is_empty()
    }

    /// Apply one answer per question and produce the record to store.
    ///
    /// A missing answer counts as a denial — a UI that stopped early must not
    /// accidentally grant what the user was never asked about. Denying the
    /// workspace question aborts: an untrusted workspace does not proceed.
    pub fn apply_answers(&self, answers: &[bool]) -> Result<WorkspaceTrust> {
        let mut record = self.record.clone();
        for (index, question) in self.questions.iter().enumerate() {
            let allowed = answers.get(index).copied().unwrap_or(false);
            match question.kind {
                TrustQuestionKind::Workspace if !allowed => {
                    anyhow::bail!("Workspace was not trusted")
                }
                TrustQuestionKind::Workspace => {}
                TrustQuestionKind::GitMetadata => record.git_metadata_allowed = Some(allowed),
                TrustQuestionKind::GlobalGitConfig => {
                    record.global_git_config_allowed = Some(allowed)
                }
            }
        }

        let discovery = &self.discovery;
        if discovery.external_metadata.is_empty() {
            record.git_metadata_allowed.get_or_insert(true);
        }
        record.git_metadata_paths = discovery.external_metadata.clone();

        if record.global_git_config_allowed == Some(true) {
            record.global_git_config_roots = discovery.config_roots.clone();
            record.repo_config_path = discovery.repo_config_path.clone();
            record.global_git_config_paths = discovery.config_paths.clone();
            record.global_git_ignore_path = discovery.ignore_path.clone();
            record.global_git_attributes_path = discovery.attributes_path.clone();
            record.global_git_risks = discovery.risks.clone();
        } else if record.global_git_config_allowed == Some(false) {
            record.global_git_config_roots.clear();
            record.repo_config_path = None;
            record.global_git_config_paths.clear();
            record.global_git_ignore_path = None;
            record.global_git_attributes_path = None;
            record.global_git_risks.clear();
        }
        Ok(record)
    }
}

/// Work out what a workspace still has to be asked about.
///
/// The grants already on record (from a previous review, or from
/// `trusted_workspaces`) are inherited, so a subdirectory of a trusted root is
/// never re-prompted and an earlier denial is never re-asked.
pub fn plan_review(config: &AppConfig, workspace: &Path) -> Result<WorkspaceTrustReview> {
    let workspace = std::fs::canonicalize(workspace)
        .with_context(|| format!("Cannot resolve workspace {}", workspace.display()))?;
    let discovery = discover_git_trust(&workspace);
    let inherited = config.workspace_trust.matching(&workspace).cloned();
    let record = inherited
        .clone()
        .unwrap_or_else(|| WorkspaceTrust::new(&workspace));

    let configured_trust = config.trusted_workspaces.iter().any(|root| {
        let root = PathBuf::from(root);
        let root = std::fs::canonicalize(&root).unwrap_or(root);
        workspace.starts_with(root)
    });
    let mut questions = Vec::new();
    if inherited.is_none() && !configured_trust {
        questions.push(TrustQuestion {
            kind: TrustQuestionKind::Workspace,
            title: "Trust this workspace?".into(),
            summary: format!(
                "Allow kkagent to load project instructions and run commands in {}",
                workspace.display()
            ),
            details: vec![
                "Only trust repositories whose code and AGENTS/MCP/Hook configuration you accept."
                    .into(),
            ],
            allow_label: "Trust workspace".into(),
            deny_label: "Cancel".into(),
        });
    }

    if metadata_needs_review(&record, &discovery.external_metadata) {
        let mut details = abbreviated_paths(&discovery.external_metadata);
        details
            .push("Read/write access is required for status, commit, rebase and repo sync.".into());
        questions.push(TrustQuestion {
            kind: TrustQuestionKind::GitMetadata,
            title: "External Git metadata".into(),
            summary: "This workspace resolves Git state outside its trusted root.".into(),
            details,
            allow_label: "Allow read/write Git metadata".into(),
            deny_label: "Keep external metadata blocked".into(),
        });
    }

    if global_config_needs_review(&record, &discovery) {
        let mut details = abbreviated_paths(&discovery.config_paths);
        if let Some(path) = &discovery.ignore_path {
            details.push(format!("global ignore: {path}"));
        }
        if let Some(path) = &discovery.attributes_path {
            details.push(format!("global attributes: {path}"));
        }
        if let Some(path) = &discovery.repo_config_path {
            details.push(format!("AOSP repo user config: {path}"));
        }
        if !discovery.risks.is_empty() {
            details.push(format!(
                "Capabilities present: {}",
                discovery.risks.join(", ")
            ));
        }
        details.extend(discovery.warnings.iter().cloned());
        details.push(
            "Read-only config access does not grant .ssh, .git-credentials, .gnupg or keychain files."
                .into(),
        );
        questions.push(TrustQuestion {
            kind: TrustQuestionKind::GlobalGitConfig,
            title: "Global Git configuration".into(),
            summary: "Allow Git and the agent to read the listed global preferences?".into(),
            details,
            allow_label: "Allow read-only Git config".into(),
            deny_label: "Use isolated Git config".into(),
        });
    }

    Ok(WorkspaceTrustReview {
        workspace,
        discovery,
        record,
        questions,
    })
}

pub fn metadata_needs_review(record: &WorkspaceTrust, discovered: &[String]) -> bool {
    if discovered.is_empty() || record.git_metadata_allowed == Some(false) {
        return false;
    }
    record.git_metadata_allowed.is_none()
        || discovered
            .iter()
            .any(|path| !record.git_metadata_paths.contains(path))
}

pub fn global_config_needs_review(record: &WorkspaceTrust, discovery: &GitTrustDiscovery) -> bool {
    let has_global = !discovery.config_paths.is_empty()
        || discovery.ignore_path.is_some()
        || discovery.attributes_path.is_some();
    if !has_global || record.global_git_config_allowed == Some(false) {
        return false;
    }
    record.global_git_config_allowed.is_none()
        || discovery
            .config_paths
            .iter()
            .any(|path| !record.global_git_config_paths.contains(path))
        || discovery
            .risks
            .iter()
            .any(|risk| !record.global_git_risks.contains(risk))
        || discovery.repo_config_path != record.repo_config_path
        || discovery.ignore_path != record.global_git_ignore_path
        || discovery.attributes_path != record.global_git_attributes_path
}

pub fn discover_git_trust(workspace: &Path) -> GitTrustDiscovery {
    let mut discovery = GitTrustDiscovery {
        external_metadata: discover_external_git_metadata(workspace),
        ..Default::default()
    };
    discover_global_git_config(workspace, &mut discovery);
    discovery
}

/// Git directories this workspace points at but that live outside it (a linked
/// worktree, a submodule's common dir, AOSP's `.repo`), as canonical paths.
pub fn discover_external_git_metadata(workspace: &Path) -> Vec<String> {
    if let Some(repo_dir) = workspace
        .ancestors()
        .map(|ancestor| ancestor.join(".repo"))
        .find(|path| path.is_dir())
    {
        if let Ok(repo_dir) = std::fs::canonicalize(repo_dir) {
            if !repo_dir.starts_with(workspace) {
                return vec![repo_dir.to_string_lossy().into_owned()];
            }
        }
        return Vec::new();
    }

    let mut paths = BTreeSet::new();
    for args in [
        &["rev-parse", "--path-format=absolute", "--git-dir"][..],
        &["rev-parse", "--path-format=absolute", "--git-common-dir"][..],
        &[
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            "objects",
        ][..],
    ] {
        if let Some(path) = git_path(workspace, args) {
            insert_external_path(&mut paths, workspace, &path);
        }
    }
    if paths.is_empty() {
        if let Some(path) = git_path(workspace, &["rev-parse", "--absolute-git-dir"]) {
            insert_external_path(&mut paths, workspace, &path);
        }
    }

    if let Some(objects) = git_path(
        workspace,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            "objects",
        ],
    ) {
        let alternates = objects.join("info").join("alternates");
        if let Ok(body) = std::fs::read_to_string(alternates) {
            for line in body.lines().map(str::trim).filter(|line| !line.is_empty()) {
                let path = PathBuf::from(line);
                let path = if path.is_absolute() {
                    path
                } else {
                    objects.join(path)
                };
                insert_external_path(&mut paths, workspace, &path);
            }
        }
    }
    paths.into_iter().collect()
}

fn insert_external_path(paths: &mut BTreeSet<String>, workspace: &Path, path: &Path) {
    let path = absolutize(workspace, path);
    let path = std::fs::canonicalize(&path).unwrap_or(path);
    if !path.starts_with(workspace) {
        paths.insert(path.to_string_lossy().into_owned());
    }
}

fn git_path(workspace: &Path, args: &[&str]) -> Option<PathBuf> {
    let output = isolated_git(workspace).args(args).output().ok()?;
    if !output.status.success() {
        return None;
    }
    let value = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if value.is_empty() {
        None
    } else {
        Some(absolutize(workspace, Path::new(&value)))
    }
}

/// Git for a workspace that has not been trusted yet.
///
/// Uses the same isolation environment as every other workspace Git call
/// ([`git_environment`] with no grant): system and global config, the global
/// excludes and the global attributes file are all redirected to the null
/// device, so probing a repository cannot execute or read anything the user
/// has not approved.
fn isolated_git(workspace: &Path) -> Command {
    let mut command = Command::new("git");
    command.current_dir(workspace).envs(git_environment(None));
    // Nulling the config files is not enough on its own: a repository-local
    // `core.fsmonitor` / `core.hooksPath` / `credential.helper` is *not* global
    // config, so it would survive the isolation and could execute
    // repository-controlled commands the moment any probe touches the index
    // or the work tree. Turn those off explicitly.
    let null_device = if cfg!(windows) { "NUL" } else { "/dev/null" };
    let count = command
        .get_envs()
        .filter(|(key, _)| key.to_string_lossy().starts_with("GIT_CONFIG_KEY_"))
        .count();
    command
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_COUNT", (count + 3).to_string())
        .env(format!("GIT_CONFIG_KEY_{count}"), "core.fsmonitor")
        .env(format!("GIT_CONFIG_VALUE_{count}"), "false")
        .env(format!("GIT_CONFIG_KEY_{}", count + 1), "core.hooksPath")
        .env(format!("GIT_CONFIG_VALUE_{}", count + 1), null_device)
        .env(format!("GIT_CONFIG_KEY_{}", count + 2), "credential.helper")
        .env(format!("GIT_CONFIG_VALUE_{}", count + 2), "");
    command
}

fn discover_global_git_config(workspace: &Path, discovery: &mut GitTrustDiscovery) {
    let Some(home) = dirs::home_dir() else {
        discovery
            .warnings
            .push("Home directory could not be determined.".into());
        return;
    };
    let xdg = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .unwrap_or_else(|| home.join(".config"));
    let candidates = [xdg.join("git/config"), home.join(".gitconfig")];
    for candidate in candidates {
        if let Some(path) = canonical_file(&candidate) {
            push_unique(&mut discovery.config_roots, path);
        }
    }

    let repo_config_base = std::env::var_os("REPO_CONFIG_DIR")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .unwrap_or_else(|| home.clone());
    discovery.repo_config_path = canonical_file(&repo_config_base.join(".repoconfig/config"));

    let mut queue: VecDeque<PathBuf> = discovery.config_roots.iter().map(PathBuf::from).collect();
    if let Some(path) = &discovery.repo_config_path {
        queue.push_back(PathBuf::from(path));
    }
    let mut visited = BTreeSet::new();
    while let Some(path) = queue.pop_front() {
        if visited.len() >= MAX_CONFIG_INCLUDE_FILES {
            discovery.warnings.push(format!(
                "Stopped after {MAX_CONFIG_INCLUDE_FILES} recursively included Git config files."
            ));
            break;
        }
        let canonical = std::fs::canonicalize(&path).unwrap_or(path);
        let key = canonical.to_string_lossy().into_owned();
        if !visited.insert(key.clone()) {
            continue;
        }
        discovery.config_paths.push(key);
        scan_config_risks(&canonical, &mut discovery.risks);
        for include in config_includes(&canonical) {
            let include = if include.is_absolute() {
                include
            } else {
                canonical.parent().unwrap_or(Path::new(".")).join(include)
            };
            if include.is_file() {
                queue.push_back(include);
            } else {
                discovery.warnings.push(format!(
                    "Git config include is unavailable: {}",
                    include.display()
                ));
            }
        }
    }
    discovery.config_paths.sort();
    discovery.config_paths.dedup();
    discovery.risks.sort();
    discovery.risks.dedup();

    discovery.ignore_path = configured_git_path(workspace, "core.excludesFile")
        .or_else(|| canonical_file(&xdg.join("git/ignore")));
    discovery.attributes_path = configured_git_path(workspace, "core.attributesFile")
        .or_else(|| canonical_file(&xdg.join("git/attributes")));
}

fn config_includes(path: &Path) -> Vec<PathBuf> {
    let Ok(output) = Command::new("git")
        .args([
            "config",
            "--file",
            &path.to_string_lossy(),
            "--no-includes",
            "--path",
            "--get-regexp",
            r"^include(if\..*)?\.path$",
        ])
        .output()
    else {
        return Vec::new();
    };
    if !output.status.success() && output.status.code() != Some(1) {
        return Vec::new();
    }
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| {
            line.split_once(char::is_whitespace)
                .map(|(_, value)| value.trim())
        })
        .filter(|value| !value.is_empty())
        .map(expand_home)
        .collect()
}

/// Capability categories present in one Git config file. Only the category is
/// recorded — never the value, which may be a credential.
fn scan_config_risks(path: &Path, risks: &mut Vec<String>) {
    let Ok(output) = Command::new("git")
        .args([
            "config",
            "--file",
            &path.to_string_lossy(),
            "--no-includes",
            "--name-only",
            "-z",
            "--list",
        ])
        .output()
    else {
        return;
    };
    for key in output.stdout.split(|byte| *byte == 0) {
        let key = String::from_utf8_lossy(key).to_ascii_lowercase();
        let category = if key.starts_with("credential.") || key == "core.askpass" {
            Some("credential helpers")
        } else if key == "http.extraheader" || key == "http.cookiefile" || key == "http.sslkey" {
            Some("HTTP secrets or client keys")
        } else if key.starts_with("alias.")
            || key == "core.hookspath"
            || key == "core.fsmonitor"
            || key.ends_with(".command")
            || key.ends_with(".driver")
            || key.ends_with(".clean")
            || key.ends_with(".smudge")
            || key.ends_with(".process")
        {
            Some("external commands")
        } else if key.starts_with("include.") || key.starts_with("includeif.") {
            Some("included config files")
        } else if key.starts_with("url.") || key.ends_with(".proxy") {
            Some("URL rewrites or proxies")
        } else {
            None
        };
        if let Some(category) = category {
            risks.push(category.into());
        }
    }
}

fn configured_git_path(workspace: &Path, key: &str) -> Option<String> {
    let output = Command::new("git")
        .args(["config", "--global", "--includes", "--path", "--get", key])
        .current_dir(workspace)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    canonical_file(&expand_home(String::from_utf8_lossy(&output.stdout).trim()))
}

fn canonical_file(path: &Path) -> Option<String> {
    path.is_file()
        .then(|| std::fs::canonicalize(path).ok())
        .flatten()
        .map(|path| path.to_string_lossy().into_owned())
}

fn expand_home(value: impl AsRef<str>) -> PathBuf {
    let value = value.as_ref();
    if value == "~" {
        return dirs::home_dir().unwrap_or_else(|| PathBuf::from(value));
    }
    if let Some(rest) = value.strip_prefix("~/") {
        if let Some(home) = dirs::home_dir() {
            return home.join(rest);
        }
    }
    PathBuf::from(value)
}

fn absolutize(base: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        base.join(path)
    }
}

fn push_unique(paths: &mut Vec<String>, path: String) {
    if !paths.contains(&path) {
        paths.push(path);
    }
}

/// Detail lines for a path set, abbreviated so a trust prompt stays readable.
pub fn abbreviated_paths(paths: &[String]) -> Vec<String> {
    let mut lines: Vec<String> = paths
        .iter()
        .take(6)
        .map(|path| format!("• {path}"))
        .collect();
    if paths.len() > 6 {
        lines.push(format!("• … and {} more", paths.len() - 6));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "kkagent-trust-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn detects_new_grants_without_reprompting_denials() {
        let mut record = WorkspaceTrust::new(Path::new("/workspace"));
        let paths = vec!["/outside/git".to_string()];
        assert!(metadata_needs_review(&record, &paths));
        record.git_metadata_allowed = Some(false);
        assert!(!metadata_needs_review(&record, &paths));

        let discovery = GitTrustDiscovery {
            config_paths: vec!["/home/user/.gitconfig".into()],
            risks: vec!["external commands".into()],
            ..Default::default()
        };
        assert!(global_config_needs_review(&record, &discovery));
        record.global_git_config_allowed = Some(false);
        assert!(!global_config_needs_review(&record, &discovery));
    }

    #[test]
    fn abbreviates_large_path_sets() {
        let paths = (0..8).map(|i| format!("/path/{i}")).collect::<Vec<_>>();
        let lines = abbreviated_paths(&paths);
        assert_eq!(lines.len(), 7);
        assert!(lines.last().unwrap().contains("2 more"));
    }

    #[test]
    fn detects_aosp_repo_metadata_above_a_subproject() {
        let root = temp_dir("aosp");
        let project = root.join("frameworks/base");
        std::fs::create_dir_all(root.join(".repo/projects/frameworks/base.git")).unwrap();
        std::fs::create_dir_all(&project).unwrap();
        let paths = discover_external_git_metadata(&project);
        assert_eq!(
            paths,
            vec![std::fs::canonicalize(root.join(".repo"))
                .unwrap()
                .to_string_lossy()
                .into_owned()]
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn follows_unconditional_and_conditional_git_config_includes() {
        let root = temp_dir("includes");
        let config = root.join("config");
        let child = root.join("child.conf");
        let conditional = root.join("conditional.conf");
        std::fs::write(&child, "[user]\n\temail = test@example.test\n").unwrap();
        std::fs::write(&conditional, "[alias]\n\tdanger = !echo test\n").unwrap();
        std::fs::write(
            &config,
            format!(
                "[include]\n\tpath = {}\n[includeIf \"gitdir:/a/**\"]\n\tpath = {}\n",
                child.display(),
                conditional.display()
            ),
        )
        .unwrap();

        let includes = config_includes(&config);
        assert_eq!(includes.len(), 2);
        assert!(includes.contains(&child));
        assert!(includes.contains(&conditional));
        let mut risks = Vec::new();
        scan_config_risks(&conditional, &mut risks);
        assert!(risks.contains(&"external commands".to_string()));
        std::fs::remove_dir_all(root).unwrap();
    }

    /// Probing an untrusted workspace must not read the user's global Git
    /// config or global excludes/attributes file.
    ///
    /// This used to check that some `GIT_CONFIG_KEY_*` carries `core.fsmonitor`
    /// and that *some* `GIT_CONFIG_VALUE_*` carries `false` — without pairing
    /// them by index, and without checking `GIT_CONFIG_COUNT`. A mismatched index
    /// (`KEY_3` with no `VALUE_3`, or a count that stops short of the highest
    /// index) makes Git silently ignore the setting, and both assertions above
    /// still passed. Here the pairs are read the way Git reads them.
    #[test]
    fn the_untrusted_git_environment_nulls_every_global_source() {
        let root = temp_dir("isolated");
        let environment: Vec<(String, String)> = isolated_git(&root)
            .get_envs()
            .filter_map(|(key, value)| {
                Some((
                    key.to_string_lossy().into_owned(),
                    value?.to_string_lossy().into_owned(),
                ))
            })
            .collect();
        let lookup = |name: &str| -> Option<&str> {
            environment
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.as_str())
        };
        let null = if cfg!(windows) { "NUL" } else { "/dev/null" };

        // `GIT_CONFIG_COUNT` is what Git actually iterates: entries past it are
        // ignored, and an entry missing its partner is ignored too.
        let count: usize = lookup("GIT_CONFIG_COUNT")
            .expect("the config count is set")
            .parse()
            .expect("the config count is a number");
        let mut entries: Vec<(String, String)> = Vec::new();
        for index in 0..count {
            let key = lookup(&format!("GIT_CONFIG_KEY_{index}")).unwrap_or_else(|| {
                panic!("GIT_CONFIG_COUNT={count} but GIT_CONFIG_KEY_{index} is missing: {environment:?}")
            });
            let value = lookup(&format!("GIT_CONFIG_VALUE_{index}")).unwrap_or_else(|| {
                panic!("GIT_CONFIG_KEY_{index} has no GIT_CONFIG_VALUE_{index}: {environment:?}")
            });
            entries.push((key.to_string(), value.to_string()));
        }
        assert_eq!(
            entries.len(),
            count,
            "every counted index must be present: {environment:?}"
        );
        // No index outside the count: a `KEY_{count}` that Git would ignore is
        // the same failure as not setting it at all.
        assert!(
            !environment
                .iter()
                .any(|(key, _)| key == &format!("GIT_CONFIG_KEY_{count}")),
            "an entry beyond GIT_CONFIG_COUNT={count} is ignored by Git: {environment:?}"
        );

        assert_eq!(
            lookup("GIT_CONFIG_SYSTEM"),
            Some(null),
            "the system config is nulled: {environment:?}"
        );
        assert_eq!(
            lookup("GIT_CONFIG_GLOBAL"),
            Some(null),
            "the global config is nulled: {environment:?}"
        );
        assert_eq!(
            lookup("GIT_CONFIG_NOSYSTEM"),
            Some("1"),
            "the system config is not consulted: {environment:?}"
        );
        // The global excludes and attributes files are neutralised through the
        // paired entries, not merely present somewhere.
        for (key, value) in [("core.excludesFile", null), ("core.attributesFile", null)] {
            assert!(
                entries.iter().any(|(k, v)| k == key && v == value),
                "{key} must be set to {value} in a counted entry: {entries:?}"
            );
        }
        // Repository-local hooks / fsmonitor / credentials are not global
        // config, so nulling the global files does not disable them.
        for (key, value) in [
            ("core.fsmonitor", "false"),
            ("core.hooksPath", null),
            ("credential.helper", ""),
        ] {
            assert!(
                entries.iter().any(|(k, v)| k == key && v == value),
                "{key} must be neutralised at index pairing: {entries:?}"
            );
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    /// A fresh workspace is asked about; denying the workspace aborts, and a
    /// missing answer counts as a denial rather than a grant.
    #[test]
    fn a_denied_workspace_aborts_and_missing_answers_deny() {
        let root = temp_dir("plan");
        let config = AppConfig::default();
        let review = plan_review(&config, &root).unwrap();
        assert!(
            review
                .questions()
                .iter()
                .any(|q| q.kind == TrustQuestionKind::Workspace),
            "{:?}",
            review.questions()
        );

        let error = review.apply_answers(&[false]).unwrap_err();
        assert!(error.to_string().contains("not trusted"), "{error}");

        // The workspace question allowed, but nothing else answered: the
        // workspace is trusted and every optional grant stays denied.
        let record = review.apply_answers(&[true]).unwrap();
        assert_eq!(record.workspace, review.workspace().display().to_string());
        assert!(
            record.git_metadata_allowed != Some(true) || record.git_metadata_paths.is_empty(),
            "{record:?}"
        );
        assert!(record.global_git_config_paths.is_empty(), "{record:?}");
        std::fs::remove_dir_all(root).unwrap();
    }

    /// An inherited grant is never re-asked: a subdirectory of a trusted
    /// workspace needs no review.
    #[test]
    fn an_inherited_grant_is_not_asked_again() {
        let root = temp_dir("inherited");
        let child = root.join("nested");
        std::fs::create_dir_all(&child).unwrap();
        let mut config = AppConfig::default();
        let mut record = WorkspaceTrust::new(&root);
        record.git_metadata_allowed = Some(false);
        record.global_git_config_allowed = Some(false);
        config.workspace_trust.upsert(record);

        let review = plan_review(&config, &child).unwrap();
        assert!(
            !review.needs_answers(),
            "nothing to ask: {:?}",
            review.questions()
        );
        let record = review.apply_answers(&[]).unwrap();
        assert_eq!(record.git_metadata_allowed, Some(false));
        assert_eq!(record.global_git_config_allowed, Some(false));
        std::fs::remove_dir_all(root).unwrap();
    }

    /// `trusted_workspaces` covers the workspace too, so the first question is
    /// skipped for a configured root.
    #[test]
    fn a_configured_trusted_workspace_skips_the_workspace_question() {
        let root = temp_dir("configured");
        let child = root.join("sub");
        std::fs::create_dir_all(&child).unwrap();
        let config = AppConfig {
            trusted_workspaces: vec![root.display().to_string()],
            ..Default::default()
        };

        let review = plan_review(&config, &child).unwrap();
        assert!(
            !review
                .questions()
                .iter()
                .any(|q| q.kind == TrustQuestionKind::Workspace),
            "{:?}",
            review.questions()
        );
        std::fs::remove_dir_all(root).unwrap();
    }
}
