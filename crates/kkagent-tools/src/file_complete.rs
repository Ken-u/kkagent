//! `@` path completion — the candidate list behind the `files.complete` RPC.
//!
//! Lives on the server so the walk happens where the workspace is (a remote
//! workspace's path does not exist on the client), and so the candidate list
//! goes through the same guards as every other file read: workspace
//! confinement, the sensitive-path filter and the effective heavy-dir skip
//! list. The client's own version scanned the local filesystem with none of
//! those, which put `.env` in the completion menu.

use crate::path_policy::{is_sensitive_path, is_within_workspace};
use kkagent_protocol::fuzzy::fuzzy_match;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Default candidate cap, and the range the RPC accepts.
pub const DEFAULT_MAX_RESULTS: usize = 24;
pub const MAX_RESULTS_CAP: usize = 200;

/// Depth and entry budget for the recursive (smart) walk. AOSP-sized trees
/// must not turn one keystroke into a full-tree scan.
const SMART_MAX_DEPTH: usize = 8;
const SMART_SCAN_BUDGET: usize = 8_000;

/// One completion candidate, relative to the workspace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileCompletionItem {
    /// Text shown in the menu (the file name, directories get a `/`).
    pub label: String,
    /// Path to insert, `/`-separated and relative to the workspace. Directories
    /// end with `/` so the caller can descend without guessing.
    pub insert: String,
    pub is_directory: bool,
}

impl FileCompletionItem {
    fn file(label: impl Into<String>, insert: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            insert: insert.into(),
            is_directory: false,
        }
    }

    fn dir(label: impl Into<String>, insert: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            insert: insert.into(),
            is_directory: true,
        }
    }
}

/// What the caller (the server handler) resolved for this workspace.
#[derive(Debug, Clone, Default)]
pub struct FileCompletionOptions {
    /// Extra directories the workspace grants access to (`tools.additional_dirs`).
    pub additional_dirs: Vec<PathBuf>,
    /// Effective heavy-dir skip list (`ToolsConfig::effective_heavy_dirs`,
    /// project overrides included).
    pub heavy_dirs: Vec<String>,
    /// Candidate cap.
    pub max: usize,
}

impl FileCompletionOptions {
    fn limit(&self) -> usize {
        match self.max {
            0 => DEFAULT_MAX_RESULTS,
            n => n.min(MAX_RESULTS_CAP),
        }
    }
}

/// Complete `query` (a workspace-relative path fragment) under `workspace`.
///
/// `smart = false` (default) lists one directory level at a time — type `/` to
/// descend. `smart = true` walks the tree (bounded depth and entry budget) and
/// keeps paths whose name fuzzy-matches the query.
pub fn complete_files(
    workspace: &Path,
    query: &str,
    smart: bool,
    options: &FileCompletionOptions,
) -> Vec<FileCompletionItem> {
    let query = to_display_path(query);
    let mut items = if smart {
        smart_complete(workspace, &query, options)
    } else {
        level_complete(workspace, &query, options)
    };
    if smart {
        items.sort_by_key(|item| score(&item.insert, &query));
    }
    items.truncate(options.limit());
    items
}

/// Rank key: an exact name match beats a prefix, a prefix beats a substring,
/// directories come first, then alphabetical. Lower is better.
fn score(path: &str, query: &str) -> (i32, i32, String) {
    let q = query.to_lowercase();
    let path_lower = path.to_lowercase();
    let base = Path::new(&path_lower)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_lowercase();
    let exact = if base == q { 0 } else { 1 };
    let prefix = if base.starts_with(&q) { 0 } else { 1 };
    let dir_first = if path.ends_with('/') { 0 } else { 1 };
    (exact + prefix, dir_first, path_lower)
}

/// One directory level of `query`: everything under `query`'s parent whose name
/// starts with `query`'s last segment.
fn level_complete(
    workspace: &Path,
    partial: &str,
    options: &FileCompletionOptions,
) -> Vec<FileCompletionItem> {
    let partial = partial.trim_start_matches("./");
    // Split textually: `Path::file_name()` returns `None` for `.` and `..`,
    // which would silently turn a leading-dot query into an empty prefix and
    // hide every dotfile.
    let (base, file_prefix) = match partial.rsplit_once('/') {
        Some((dir, file)) => (PathBuf::from(dir), file.to_string()),
        None => (PathBuf::new(), partial.to_string()),
    };
    let subdir = if partial.ends_with('/') {
        partial.to_string()
    } else {
        base.to_string_lossy().into_owned()
    };
    let file_prefix = if partial.ends_with('/') {
        String::new()
    } else {
        file_prefix
    };
    let dir = if subdir.is_empty() {
        workspace.to_path_buf()
    } else {
        workspace.join(&subdir)
    };
    if !dir_allowed(workspace, &options.additional_dirs, &dir) {
        return Vec::new();
    }
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let prefix_lower = file_prefix.to_lowercase();
    // Bounded top-N, in the same order the menu shows: directories first, then
    // by label. A large directory must not be materialized in full — this runs
    // on every keystroke of an `@` path — and reading only the first N entries
    // would make the menu depend on filesystem order.
    let limit = options.limit().max(1);
    let mut items: std::collections::BinaryHeap<std::cmp::Reverse<RankedItem>> =
        std::collections::BinaryHeap::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == "." || name == ".." {
            continue;
        }
        // Hide dotfiles unless the user is already typing a leading `.`.
        if name.starts_with('.') && !prefix_lower.starts_with('.') {
            continue;
        }
        if options.heavy_dirs.iter().any(|heavy| heavy == &name) {
            continue;
        }
        if is_sensitive_path(&entry.path()) {
            continue;
        }
        if !prefix_lower.is_empty() && !name.to_lowercase().starts_with(&prefix_lower) {
            continue;
        }
        let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
        let joined = if subdir.is_empty() {
            PathBuf::from(&name)
        } else {
            PathBuf::from(&subdir).join(&name)
        };
        let mut insert = to_display_path(&joined.to_string_lossy());
        if is_dir && !insert.ends_with('/') {
            insert.push('/');
        }
        let item = if is_dir {
            FileCompletionItem::dir(format!("{name}/"), insert)
        } else {
            FileCompletionItem::file(name, insert)
        };
        items.push(std::cmp::Reverse(RankedItem(item)));
        if items.len() > limit {
            items.pop();
        }
    }
    let mut items: Vec<FileCompletionItem> = items
        .into_sorted_vec()
        .into_iter()
        .map(|ranked| ranked.0 .0)
        .collect();
    items.sort_by(|a, b| {
        b.is_directory
            .cmp(&a.is_directory)
            .then_with(|| a.label.cmp(&b.label))
    });
    items.truncate(limit);
    items
}

/// A completion item ordered the way the menu shows it, so a bounded top-N
/// keeps exactly the entries a full sort would have kept.
struct RankedItem(FileCompletionItem);

impl PartialEq for RankedItem {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == std::cmp::Ordering::Equal
    }
}

impl Eq for RankedItem {}

impl PartialOrd for RankedItem {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for RankedItem {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        // Greater = *better*: directories first, then the lexicographically
        // smaller label. The heap is a max-heap of `Reverse<RankedItem>`, so
        // `pop` removes the smallest `RankedItem` — the worst candidate —
        // when the bound is exceeded: a file (not a directory) with the largest
        // label.
        self.0
            .is_directory
            .cmp(&other.0.is_directory)
            .then_with(|| other.0.label.cmp(&self.0.label))
    }
}

/// Recursive walk with fuzzy matching, bounded in depth and entries.
fn smart_complete(
    workspace: &Path,
    query: &str,
    options: &FileCompletionOptions,
) -> Vec<FileCompletionItem> {
    let mut items = walk_complete(workspace, query, options);
    // A query with a separator is a path prefix, not a fuzzy fragment: the
    // shallow listing is the more useful answer, so offer both.
    if query.contains('/') {
        for extra in level_complete(workspace, query, options) {
            if !items.iter().any(|item| item.insert == extra.insert) {
                items.push(extra);
            }
        }
    }
    items
}

fn walk_complete(
    workspace: &Path,
    query: &str,
    options: &FileCompletionOptions,
) -> Vec<FileCompletionItem> {
    if query.is_empty() {
        // Nothing typed yet: the top level is the answer, not a deep scan.
        // Decided *before* the walk — walking up to the whole scan budget and
        // throwing the result away is paid on the first `@` keystroke.
        return level_complete(workspace, "", options);
    }
    let mut items = Vec::new();
    // `hidden(false)` is required for `.github`-style entries, but it also
    // re-enables `.repo/`, which holds millions of entries in an AOSP checkout.
    // Prune heavy and metadata dirs explicitly instead.
    let heavy: Vec<String> = options.heavy_dirs.clone();
    let walker = ignore::WalkBuilder::new(workspace)
        .hidden(false)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .max_depth(Some(SMART_MAX_DEPTH))
        .follow_links(false)
        .filter_entry(move |entry| {
            if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                let name = entry.file_name().to_string_lossy();
                !heavy.iter().any(|dir| dir.as_str() == name.as_ref())
            } else {
                true
            }
        })
        .build();
    let q_lower = query.to_lowercase();
    let mut scanned = 0usize;
    for entry in walker.flatten() {
        scanned += 1;
        if scanned > SMART_SCAN_BUDGET {
            break;
        }
        let path = entry.path();
        if path == workspace {
            continue;
        }
        let Ok(rel) = path.strip_prefix(workspace) else {
            continue;
        };
        let mut display = to_display_path(&rel.to_string_lossy());
        if display.is_empty() || display == ".git" || display.starts_with(".git/") {
            continue;
        }
        if is_sensitive_path(path) {
            continue;
        }
        let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
        if is_dir && !display.ends_with('/') {
            display.push('/');
        }
        if !q_lower.is_empty() {
            let hay = display.to_lowercase();
            let base = Path::new(display.trim_end_matches('/'))
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .to_lowercase();
            let matches = hay.contains(&q_lower)
                || fuzzy_match(&q_lower, &base).matches
                || fuzzy_match(&q_lower, &hay).matches;
            if !matches {
                continue;
            }
        }
        let name = Path::new(display.trim_end_matches('/'))
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(display.trim_end_matches('/'))
            .to_string();
        items.push(if is_dir {
            FileCompletionItem::dir(format!("{name}/"), display)
        } else {
            FileCompletionItem::file(name, display)
        });
        if items.len() >= options.limit().saturating_mul(3) {
            // Collect a little extra, then rank and truncate.
            break;
        }
    }
    items
}

/// Whether `dir` may be listed: inside the workspace (or an allowed extra dir)
/// and, once resolved, still inside it — a symlink must not lead out.
fn dir_allowed(workspace: &Path, additional_dirs: &[PathBuf], dir: &Path) -> bool {
    if !is_within_workspace(workspace, additional_dirs, dir) {
        return false;
    }
    let Ok(real_dir) = std::fs::canonicalize(dir) else {
        return false;
    };
    std::iter::once(workspace.to_path_buf())
        .chain(additional_dirs.iter().cloned())
        .any(|root| {
            std::fs::canonicalize(&root)
                .map(|real| real_dir.starts_with(&real))
                .unwrap_or(false)
        })
}

fn to_display_path(s: &str) -> String {
    s.replace('\\', "/")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_workspace(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "kkagent-files-complete-{tag}-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn options() -> FileCompletionOptions {
        FileCompletionOptions {
            additional_dirs: Vec::new(),
            heavy_dirs: kkagent_config::ToolsConfig::DEFAULT_HEAVY_DIRS
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
            max: DEFAULT_MAX_RESULTS,
        }
    }

    #[test]
    fn lists_one_level_and_descends_with_a_slash() {
        let dir = temp_workspace("level");
        std::fs::create_dir_all(dir.join("src/deep")).unwrap();
        std::fs::write(dir.join("README.md"), "x").unwrap();
        std::fs::write(dir.join("src/deep/nested.rs"), "x").unwrap();
        let opts = options();

        let top = complete_files(&dir, "", false, &opts);
        assert!(top.iter().any(|i| i.insert == "README.md"), "{top:?}");
        assert!(top.iter().any(|i| i.is_directory && i.insert == "src/"));
        // Nested files must not appear until the user descends with `/`.
        assert!(!top.iter().any(|i| i.insert.contains("nested")), "{top:?}");
        // Directories sort first.
        assert!(top[0].is_directory, "{top:?}");

        let nested = complete_files(&dir, "src/", false, &opts);
        assert!(nested.iter().any(|i| i.insert == "src/deep/"), "{nested:?}");
        assert!(!nested.iter().any(|i| i.insert.contains("nested.rs")));

        let deep = complete_files(&dir, "src/deep/", false, &opts);
        assert!(deep.iter().any(|i| i.insert == "src/deep/nested.rs"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn filters_by_prefix_on_the_current_level() {
        let dir = temp_workspace("prefix");
        std::fs::write(dir.join("alpha.rs"), "x").unwrap();
        std::fs::write(dir.join("beta.rs"), "x").unwrap();
        let opts = options();

        let items = complete_files(&dir, "alp", false, &opts);
        assert!(items.iter().any(|i| i.insert == "alpha.rs"), "{items:?}");
        assert!(!items.iter().any(|i| i.insert == "beta.rs"), "{items:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The completion menu must not offer credentials — the old client-side
    /// scan had no such filter, so `.env` showed up in `@` completion.
    #[test]
    fn hides_sensitive_files_from_the_menu() {
        let dir = temp_workspace("sensitive");
        std::fs::write(dir.join(".env"), "SECRET=1").unwrap();
        std::fs::write(dir.join(".env.example"), "SECRET=").unwrap();
        std::fs::write(dir.join("id_rsa"), "key").unwrap();
        std::fs::write(dir.join("id_rsa.pub"), "pub").unwrap();
        std::fs::write(dir.join("notes.md"), "x").unwrap();
        let opts = options();

        // Dotfiles need an explicit leading `.` to be listed at all.
        let dot = complete_files(&dir, ".", false, &opts);
        assert!(
            !dot.iter().any(|i| i.insert == ".env"),
            ".env must never be offered: {dot:?}"
        );
        assert!(
            dot.iter().any(|i| i.insert == ".env.example"),
            "the template is not a secret: {dot:?}"
        );

        let items = complete_files(&dir, "", false, &opts);
        assert!(items.iter().any(|i| i.insert == "notes.md"), "{items:?}");
        assert!(
            items.iter().any(|i| i.insert == "id_rsa.pub"),
            "public keys are not secrets: {items:?}"
        );

        // The recursive walk applies the same filter.
        let smart = complete_files(&dir, "env", true, &opts);
        assert!(
            !smart.iter().any(|i| i.insert == ".env"),
            "smart mode must filter too: {smart:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hides_heavy_directories() {
        let dir = temp_workspace("heavy");
        std::fs::create_dir_all(dir.join("node_modules/pkg")).unwrap();
        std::fs::write(dir.join("node_modules/pkg/index.js"), "x").unwrap();
        std::fs::write(dir.join("main.rs"), "x").unwrap();
        let opts = options();

        let items = complete_files(&dir, "", false, &opts);
        assert!(!items.iter().any(|i| i.insert.contains("node_modules")));

        let smart = complete_files(&dir, "index", true, &opts);
        assert!(
            !smart.iter().any(|i| i.insert.contains("node_modules")),
            "{smart:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn refuses_to_list_outside_the_workspace() {
        let workspace = temp_workspace("guard-ws");
        let outside = temp_workspace("guard-outside");
        std::fs::write(outside.join("secret.txt"), "x").unwrap();
        std::fs::write(workspace.join("inside.txt"), "x").unwrap();
        let opts = options();

        // `../` must not escape the workspace.
        let escape = complete_files(&workspace, "../", false, &opts);
        assert!(escape.is_empty(), "{escape:?}");
        let escape_smart = complete_files(&workspace, "../secret", true, &opts);
        assert!(escape_smart.is_empty(), "{escape_smart:?}");

        let _ = std::fs::remove_dir_all(&workspace);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[test]
    fn smart_mode_finds_nested_paths_without_a_slash() {
        let dir = temp_workspace("smart");
        std::fs::create_dir_all(dir.join("src/deep")).unwrap();
        std::fs::write(dir.join("src/deep/nested.rs"), "x").unwrap();
        let opts = options();

        let items = complete_files(&dir, "nested", true, &opts);
        assert!(
            items.iter().any(|i| i.insert == "src/deep/nested.rs"),
            "{items:?}"
        );
        assert!(!items[0].insert.starts_with('@'), "no `@` on the wire");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_empty_smart_query_stays_at_the_top_level() {
        let dir = temp_workspace("smart-empty");
        std::fs::create_dir_all(dir.join("src/deep")).unwrap();
        std::fs::write(dir.join("src/deep/nested.rs"), "x").unwrap();
        let opts = options();

        let items = complete_files(&dir, "", true, &opts);
        assert!(items.iter().any(|i| i.insert == "src/"), "{items:?}");
        assert!(!items.iter().any(|i| i.insert.contains("nested")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn caps_the_candidate_count() {
        let dir = temp_workspace("cap");
        for i in 0..12 {
            std::fs::write(dir.join(format!("file{i:02}.txt")), "x").unwrap();
        }
        let mut opts = options();
        opts.max = 5;

        assert_eq!(complete_files(&dir, "", false, &opts).len(), 5);
        // A wild `max` is clamped, not honoured verbatim.
        opts.max = 10_000;
        assert_eq!(complete_files(&dir, "", false, &opts).len(), 12);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_directory_yields_nothing_rather_than_an_error() {
        let dir = temp_workspace("missing");
        let opts = options();
        assert!(complete_files(&dir, "no/such/dir/", false, &opts).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A big directory answers with the same entries a full listing would have
    /// produced: the bound must not depend on the order `read_dir` happens to
    /// return, or the menu would change between keystrokes.
    ///
    /// (The ordering half was already tested here; the old version could not
    /// tell the bounded heap from "collect everything, sort, truncate", because
    /// both produce the same answer. `the_bounded_heap_ranks_the_same_way_as_a_full_sort`
    /// is the part that actually pins the heap.)
    #[test]
    fn a_large_directory_keeps_the_ordered_top_of_the_listing() {
        let dir = temp_workspace("large");
        for i in 0..200 {
            std::fs::write(dir.join(format!("file{i:03}.txt")), "x").unwrap();
        }
        std::fs::create_dir_all(dir.join("zdir")).unwrap();
        std::fs::create_dir_all(dir.join("adir")).unwrap();
        let mut opts = options();
        opts.max = 5;

        let first = complete_files(&dir, "", false, &opts);
        assert_eq!(first.len(), 5, "the cap holds");
        // Directories sort before files, by label.
        assert_eq!(first[0].label, "adir/");
        assert_eq!(first[1].label, "zdir/");
        assert_eq!(first[2].label, "file000.txt");
        assert_eq!(first[4].label, "file002.txt");
        // Stable across repeated calls.
        let second = complete_files(&dir, "", false, &opts);
        assert_eq!(
            first.iter().map(|i| &i.label).collect::<Vec<_>>(),
            second.iter().map(|i| &i.label).collect::<Vec<_>>()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The bounded heap must rank exactly like the full sort the menu would do,
    /// for a large number of items and an arbitrary insertion order.
    ///
    /// This is the half `a_large_directory_keeps_the_ordered_top_of_the_listing`
    /// cannot see: "collect everything, sort, truncate" gives the same answer,
    /// so a broken `RankedItem::cmp` (or a dropped `Reverse`) passed that test.
    /// Here the heap's eviction order is compared against a full sort directly.
    #[test]
    fn the_bounded_heap_ranks_the_same_way_as_a_full_sort() {
        // Deterministic pseudo-random mix of directories and files.
        let mut seed = 0x2545F4914F6CDD1Du64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let all: Vec<FileCompletionItem> = (0..2_000)
            .map(|_| {
                let dir = next() % 3 == 0;
                // Labels with a shared prefix so the comparison is not trivial.
                let name = format!("pre{:04}{}", next() % 997, if dir { "/" } else { ".txt" });
                if dir {
                    FileCompletionItem::dir(name.clone(), name)
                } else {
                    FileCompletionItem::file(name.clone(), name)
                }
            })
            .collect();

        for limit in [1usize, 5, 17, 64] {
            // What the bounded heap keeps.
            let mut heap: std::collections::BinaryHeap<std::cmp::Reverse<RankedItem>> =
                std::collections::BinaryHeap::new();
            for item in all.clone() {
                heap.push(std::cmp::Reverse(RankedItem(item)));
                if heap.len() > limit {
                    heap.pop();
                }
            }
            let kept: Vec<FileCompletionItem> = heap
                .into_sorted_vec()
                .into_iter()
                .map(|ranked| ranked.0 .0)
                .collect();

            // What a full sort would show, truncated to the same bound.
            let mut sorted = all.clone();
            sorted.sort_by(|a, b| {
                b.is_directory
                    .cmp(&a.is_directory)
                    .then_with(|| a.label.cmp(&b.label))
            });
            sorted.truncate(limit);

            assert_eq!(
                kept.iter().map(|i| &i.label).collect::<Vec<_>>(),
                sorted.iter().map(|i| &i.label).collect::<Vec<_>>(),
                "limit {limit}: the heap must keep exactly the top of a full sort"
            );
        }
    }
}
