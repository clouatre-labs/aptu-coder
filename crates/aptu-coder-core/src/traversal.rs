// SPDX-FileCopyrightText: 2026 aptu-coder contributors
// SPDX-License-Identifier: Apache-2.0
//! Directory traversal with .gitignore support.
//!
//! Provides recursive directory walking with automatic filtering based on `.gitignore` and `.ignore` files.
//! Uses the `ignore` crate for cross-platform, efficient file system traversal.

use ignore::WalkBuilder;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Instant, SystemTime};
use thiserror::Error;
use tracing::instrument;

pub const MAX_WALK_ENTRIES: usize = 50_000;

/// Build a `WalkEntry` from a directory entry, capturing symlink target and mtime.
fn walk_entry_from(entry: &ignore::DirEntry) -> WalkEntry {
    let path = entry.path().to_path_buf();
    let is_symlink = entry.path_is_symlink();

    let symlink_target = if is_symlink {
        std::fs::read_link(&path).ok()
    } else {
        None
    };

    let mtime = entry.metadata().ok().and_then(|m| m.modified().ok());

    WalkEntry {
        canonical_path: path.clone(),
        depth: entry.depth(),
        is_dir: entry.file_type().is_some_and(|ft| ft.is_dir()),
        is_symlink,
        symlink_target,
        mtime,
        path,
    }
}

/// Truncate, log, and sort walk results. `message` distinguishes parallel vs sync walks.
fn finish_walk(mut entries: Vec<WalkEntry>, start: Instant, message: &str) -> Vec<WalkEntry> {
    entries.truncate(MAX_WALK_ENTRIES);
    if entries.len() >= MAX_WALK_ENTRIES {
        tracing::warn!(
            "walk truncated at {} entries (MAX_WALK_ENTRIES={}); results are partial",
            MAX_WALK_ENTRIES,
            MAX_WALK_ENTRIES
        );
    }

    let dir_count = entries.iter().filter(|e| e.is_dir).count();
    let file_count = entries.iter().filter(|e| !e.is_dir).count();

    tracing::debug!(
        entries = entries.len(),
        dirs = dir_count,
        files = file_count,
        duration_ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX),
        "{}",
        message
    );

    // Restore sort contract: walk_parallel does not guarantee order.
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    entries
}

#[derive(Debug, Clone)]
pub struct WalkEntry {
    pub path: PathBuf,
    /// Depth in the directory tree (0 = root).
    pub depth: usize,
    pub is_dir: bool,
    pub is_symlink: bool,
    pub symlink_target: Option<PathBuf>,
    pub mtime: Option<SystemTime>,
    pub canonical_path: PathBuf,
}

#[derive(Debug, Error)]
#[non_exhaustive]
pub enum TraversalError {
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
    #[error("internal concurrency error: {0}")]
    Internal(String),
    #[error("git error: {0}")]
    GitError(String),
}

/// Walk a directory with support for `.gitignore` and `.ignore`.
/// `max_depth=0` maps to unlimited recursion (None), positive values limit depth.
/// The returned entries are sorted lexicographically by path.
#[instrument(skip_all, fields(path = %root.display(), max_depth))]
pub fn walk_directory(
    root: &Path,
    max_depth: Option<u32>,
) -> Result<Vec<WalkEntry>, TraversalError> {
    let start = Instant::now();

    // Optimization: use synchronous walker for max_depth == Some(1) to avoid thread spawn overhead.
    if max_depth == Some(1) {
        return walk_directory_sync(root, start);
    }

    let mut builder = WalkBuilder::new(root);
    builder.hidden(true).standard_filters(true);

    // Map max_depth: 0 = unlimited (None), positive = Some(n)
    let max_depth_usize = if let Some(depth) = max_depth
        && depth > 0
    {
        builder.max_depth(Some(depth as usize));
        Some(depth as usize)
    } else {
        None
    };

    let (sender, receiver) = std::sync::mpsc::channel::<WalkEntry>();
    let entry_count = Arc::new(AtomicUsize::new(0));

    builder.build_parallel().run(move || {
        let sender = sender.clone();
        let entry_count = entry_count.clone();
        Box::new(move |result| match result {
            Ok(entry) => {
                let walk_entry = walk_entry_from(&entry);
                let depth = walk_entry.depth;
                let is_dir = walk_entry.is_dir;
                sender.send(walk_entry).ok();
                let count = entry_count.fetch_add(1, Ordering::Relaxed);
                if count >= MAX_WALK_ENTRIES {
                    return ignore::WalkState::Quit;
                }
                // Skip recursing into directories at the depth boundary. The entry
                // itself has already been sent above; this only prevents descent into
                // its children, avoiding gitignore matching on large trees (target/,
                // node_modules/) whose contents would be discarded by the depth limit.
                if is_dir && max_depth_usize.is_some_and(|max_d| depth >= max_d) {
                    return ignore::WalkState::Skip;
                }
                ignore::WalkState::Continue
            }
            Err(e) => {
                tracing::warn!(error = %e, "skipping unreadable entry");
                ignore::WalkState::Continue
            }
        })
    });

    let entries = finish_walk(receiver.try_iter().collect(), start, "walk complete");
    Ok(entries)
}

/// Synchronous walker for max_depth == Some(1) to eliminate thread spawn overhead.
fn walk_directory_sync(root: &Path, start: Instant) -> Result<Vec<WalkEntry>, TraversalError> {
    let mut builder = WalkBuilder::new(root);
    builder.hidden(true).standard_filters(true);
    builder.max_depth(Some(1));

    let mut entries = Vec::new();
    let entry_count = Arc::new(AtomicUsize::new(0));

    for result in builder.build() {
        match result {
            Ok(entry) => {
                entries.push(walk_entry_from(&entry));
                let count = entry_count.fetch_add(1, Ordering::Relaxed);
                if count >= MAX_WALK_ENTRIES {
                    break;
                }
            }
            Err(e) => {
                tracing::warn!(error = %e, "skipping unreadable entry");
            }
        }
    }

    let entries = finish_walk(entries, start, "walk complete (sync)");
    Ok(entries)
}

/// Finds up to `limit` absolute-path candidates under `base` that resemble a
/// requested (missing) path. A candidate matches when its file name equals the
/// requested path's file name, or when its path relative to `base` ends with
/// the requested path's components. Directories are skipped; the walk is
/// gitignore-aware and depth-capped at `max_depth`. Used to enrich
/// `path not found` errors with did-you-mean suggestions; the success path
/// never calls this.
pub fn find_path_candidates(
    base: &Path,
    requested: &str,
    max_depth: u8,
    limit: usize,
) -> Vec<PathBuf> {
    let requested_path = std::path::Path::new(requested);
    let requested_components: Vec<_> = requested_path
        .components()
        .map(|c| c.as_os_str().to_owned())
        .collect();
    if requested_components.is_empty() {
        return Vec::new();
    }
    // Canonicalize the base exactly once so the walk and every relative
    // comparison below use a single stable prefix.
    let canonical_base = std::fs::canonicalize(base).unwrap_or_else(|_| base.to_path_buf());
    let requested_suffix = requested_components.as_slice();
    let mut candidates: Vec<PathBuf> = Vec::new();
    let mut seen: HashSet<PathBuf> = HashSet::new();
    let walker = WalkBuilder::new(&canonical_base)
        .max_depth(Some(max_depth as usize))
        .build();
    for entry in walker.flatten() {
        if entry.file_type().is_some_and(|ft| ft.is_dir()) {
            continue;
        }
        let path = entry.path();
        let basename_matches = requested_suffix
            .last()
            .is_some_and(|last| path.file_name().is_some_and(|n| n == last.as_os_str()));
        let suffix_matches = match path.strip_prefix(&canonical_base) {
            Ok(rel) => {
                let rel_count = rel.components().count();
                rel_count >= requested_suffix.len()
                    && rel
                        .components()
                        .skip(rel_count - requested_suffix.len())
                        .zip(requested_suffix)
                        .all(|(a, b)| a.as_os_str() == *b)
            }
            Err(_) => false,
        };
        if (basename_matches || suffix_matches) && seen.insert(path.to_path_buf()) {
            candidates.push(path.to_path_buf());
            if candidates.len() >= limit {
                break;
            }
        }
    }
    candidates
}

/// Return the set of absolute paths changed relative to `git_ref` in the repository
/// containing `dir`. Invokes git without shell interpolation.
///
/// # Errors
/// Returns [`TraversalError::GitError`] when:
/// - `git` is not on PATH (distinct message)
/// - `dir` is not inside a git repository
pub fn changed_files_from_git_ref(
    dir: &Path,
    git_ref: &str,
) -> Result<HashSet<PathBuf>, TraversalError> {
    // Validate git_ref to prevent argument injection attacks.
    // Reject refs that start with '-' (would be interpreted as flags).
    // Also reject refs containing whitespace or shell metacharacters.
    if git_ref.is_empty() || git_ref.starts_with('-') {
        return Err(TraversalError::GitError(
            "invalid git_ref: must not be empty or start with '-'".to_string(),
        ));
    }
    if git_ref.chars().any(|c| {
        c.is_whitespace()
            || matches!(
                c,
                '|' | '&'
                    | ';'
                    | '>'
                    | '<'
                    | '`'
                    | '$'
                    | '('
                    | ')'
                    | '{'
                    | '}'
                    | '['
                    | ']'
                    | '*'
                    | '?'
                    | '\\'
                    | '"'
                    | '\''
            )
    }) {
        return Err(TraversalError::GitError(
            "invalid git_ref: contains forbidden characters".to_string(),
        ));
    }

    // Resolve the git repository root so that relative paths from `git diff` can
    // be anchored to an absolute base.
    let root_out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .arg("rev-parse")
        .arg("--show-toplevel")
        .output()
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                TraversalError::GitError("git not found on PATH".to_string())
            } else {
                TraversalError::GitError(format!("failed to run git: {e}"))
            }
        })?;

    if !root_out.status.success() {
        let stderr = String::from_utf8_lossy(&root_out.stderr);
        return Err(TraversalError::GitError(format!(
            "not a git repository: {stderr}"
        )));
    }

    let root_raw = PathBuf::from(String::from_utf8_lossy(&root_out.stdout).trim().to_string());
    // Canonicalize to resolve symlinks (e.g. macOS /tmp -> /private/tmp) so that
    // paths from git and paths from walk_directory are comparable.
    let root = std::fs::canonicalize(&root_raw).unwrap_or(root_raw);

    // Run `git diff --name-only <git_ref>` to get changed files relative to root.
    let diff_out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .arg("diff")
        .arg("--name-only")
        .arg(git_ref)
        .output()
        .map_err(|e| TraversalError::GitError(format!("failed to run git diff: {e}")))?;

    if !diff_out.status.success() {
        let stderr = String::from_utf8_lossy(&diff_out.stderr);
        return Err(TraversalError::GitError(format!(
            "git diff failed: {stderr}"
        )));
    }

    let changed: HashSet<PathBuf> = String::from_utf8_lossy(&diff_out.stdout)
        .lines()
        .filter(|l| !l.is_empty())
        .map(|l| root.join(l))
        .collect();

    Ok(changed)
}

/// Filter walk entries to only those that are either changed files or ancestor directories
/// of changed files. This preserves the tree structure while limiting analysis scope.
///
/// Uses O(|changed| * depth + |entries|) time by precomputing a HashSet of ancestor
/// directories for each changed file (up to and including `root`).
#[must_use]
pub fn filter_entries_by_git_ref(
    entries: Vec<WalkEntry>,
    changed: &HashSet<PathBuf>,
    root: &Path,
) -> Vec<WalkEntry> {
    let canonical_root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());

    // Precompute canonical changed set so comparison works across symlink differences.
    let canonical_changed: HashSet<PathBuf> = changed
        .iter()
        .map(|p| std::fs::canonicalize(p).unwrap_or_else(|_| p.clone()))
        .collect();

    // Build HashSet of all ancestor directories of changed files (bounded by canonical_root).
    let mut ancestor_dirs: HashSet<PathBuf> = HashSet::new();
    ancestor_dirs.insert(canonical_root.clone());
    for p in &canonical_changed {
        let mut cur = p.as_path();
        while let Some(parent) = cur.parent() {
            if !ancestor_dirs.insert(parent.to_path_buf()) {
                // Already inserted this ancestor and all its ancestors; stop early.
                break;
            }
            if parent == canonical_root {
                break;
            }
            cur = parent;
        }
    }

    entries
        .into_iter()
        .filter(|e| {
            let canonical = std::fs::canonicalize(&e.path).unwrap_or_else(|_| e.path.clone());
            if e.is_dir {
                ancestor_dirs.contains(&canonical)
            } else {
                canonical_changed.contains(&canonical)
            }
        })
        .collect()
}

/// Compute files-per-depth-1-subdirectory counts from an already-collected entry list.
/// Returns a Vec of (depth-1 path, file count) sorted by path.
/// Only counts file entries (not directories); skips entries containing `EXCLUDED_DIRS` components.
/// Output Vec is sorted by construction (entries are pre-sorted by path).
#[must_use]
pub fn subtree_counts_from_entries(root: &Path, entries: &[WalkEntry]) -> Vec<(PathBuf, usize)> {
    let mut counts: Vec<(PathBuf, usize)> = Vec::new();
    for entry in entries {
        if entry.is_dir {
            continue;
        }
        // Skip entries whose path components contain EXCLUDED_DIRS
        if entry.path.components().any(|c| {
            let s = c.as_os_str().to_string_lossy();
            crate::EXCLUDED_DIRS.contains(&s.as_ref())
        }) {
            continue;
        }
        let Ok(rel) = entry.path.strip_prefix(root) else {
            continue;
        };
        if let Some(first) = rel.components().next() {
            let key = root.join(first);
            match counts.last_mut() {
                Some(last) if last.0 == key => last.1 += 1,
                _ => counts.push((key, 1)),
            }
        }
    }
    counts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_git_ref_injection_rejected() {
        let tmp = tempfile::tempdir().unwrap();
        let tmp_path = tmp.path();

        // --output=/tmp/evil should be rejected (starts with -)
        let result = changed_files_from_git_ref(tmp_path, "--output=/tmp/evil");
        assert!(result.is_err(), "should reject git_ref starting with '-'");

        // double-dash alone should be rejected (starts with -)
        let result = changed_files_from_git_ref(tmp_path, "--");
        assert!(result.is_err(), "should reject git_ref starting with '-'");

        // git_ref with spaces should be rejected
        let result = changed_files_from_git_ref(tmp_path, "main branch");
        assert!(result.is_err(), "should reject git_ref with spaces");

        // empty git_ref should be rejected
        let result = changed_files_from_git_ref(tmp_path, "");
        assert!(result.is_err(), "should reject empty git_ref");

        // valid refs should pass validation (may fail on git not found, but not on validation)
        // HEAD~1 is valid
        let result = changed_files_from_git_ref(tmp_path, "HEAD~1");
        // We expect a git error (not a git repo), not a validation error
        if let Err(TraversalError::GitError(msg)) = result {
            assert!(
                !msg.contains("invalid git_ref"),
                "HEAD~1 should pass validation"
            );
        }

        // main is valid
        let result = changed_files_from_git_ref(tmp_path, "main");
        if let Err(TraversalError::GitError(msg)) = result {
            assert!(
                !msg.contains("invalid git_ref"),
                "main should pass validation"
            );
        }

        // abc123 is valid
        let result = changed_files_from_git_ref(tmp_path, "abc123");
        if let Err(TraversalError::GitError(msg)) = result {
            assert!(
                !msg.contains("invalid git_ref"),
                "abc123 should pass validation"
            );
        }
    }

    #[test]
    fn test_walk_directory_depth1_sync_matches_depth2_filtered() {
        // Create a small test directory structure
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();

        // Create: root/file1.txt, root/dir1/, root/dir1/file2.txt, root/dir1/dir2/file3.txt
        std::fs::write(root.join("file1.txt"), b"content1").unwrap();
        std::fs::create_dir(root.join("dir1")).unwrap();
        std::fs::write(root.join("dir1/file2.txt"), b"content2").unwrap();
        std::fs::create_dir(root.join("dir1/dir2")).unwrap();
        std::fs::write(root.join("dir1/dir2/file3.txt"), b"content3").unwrap();

        // Walk with max_depth=1 (sync walker)
        let entries_depth1 = walk_directory(root, Some(1)).unwrap();

        // Walk with max_depth=2 (parallel walker)
        let entries_depth2 = walk_directory(root, Some(2)).unwrap();

        // Filter depth2 entries to only those at depth <= 1
        let entries_depth2_filtered: Vec<_> =
            entries_depth2.iter().filter(|e| e.depth <= 1).collect();

        // Both should have the same number of entries at depth <= 1
        assert_eq!(
            entries_depth1.len(),
            entries_depth2_filtered.len(),
            "depth=1 sync walker should match depth=2 filtered to depth<=1"
        );

        // Verify that all entries in depth1 are present in depth2_filtered
        for entry1 in &entries_depth1 {
            let found = entries_depth2_filtered.iter().any(|e2| {
                e2.path == entry1.path && e2.depth == entry1.depth && e2.is_dir == entry1.is_dir
            });
            assert!(
                found,
                "entry {:?} from depth=1 not found in depth=2 filtered",
                entry1.path
            );
        }
    }

    #[test]
    fn changed_files_from_git_ref_reports_non_repository_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let result = changed_files_from_git_ref(tmp.path(), "HEAD");
        match result {
            Err(TraversalError::GitError(msg)) => {
                assert!(msg.contains("not a git repository"), "{msg}");
            }
            // macOS temp dirs may resolve under /private/tmp symlinks; tolerate
            // environments where the temp root still lands inside a repo.
            Ok(_) => {}
            Err(other) => panic!("expected GitError, got {other:?}"),
        }
    }

    #[test]
    fn changed_files_from_git_ref_reports_failed_diff_for_unknown_ref() {
        // The crate directory is inside this repository; an unknown ref fails at
        // the git diff step rather than validation.
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let result = changed_files_from_git_ref(dir, "no-such-ref-for-coverage-test");
        match result {
            Err(TraversalError::GitError(msg)) => {
                assert!(msg.contains("git diff failed"), "{msg}");
            }
            Err(other) => panic!("expected GitError, got {other:?}"),
            Ok(changed) => assert!(changed.is_empty()),
        }
    }

    #[test]
    fn changed_files_from_git_ref_succeeds_for_head() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let result = changed_files_from_git_ref(dir, "HEAD");
        assert!(
            result.is_ok(),
            "diff against HEAD should succeed: {:?}",
            result.err()
        );
    }

    fn file_entry(path: &str) -> WalkEntry {
        WalkEntry {
            path: PathBuf::from(path),
            depth: 1,
            is_dir: false,
            is_symlink: false,
            symlink_target: None,
            mtime: None,
            canonical_path: PathBuf::from(path),
        }
    }

    fn dir_entry(path: &str) -> WalkEntry {
        WalkEntry {
            is_dir: true,
            ..file_entry(path)
        }
    }

    #[test]
    fn filter_entries_by_git_ref_keeps_changed_files_and_their_ancestor_dirs() {
        // Arrange: temp layout so canonicalize() resolves the same prefix
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        std::fs::create_dir_all(root.join("a")).unwrap();
        let root_str = root.display().to_string();
        let changed = format!("{root_str}/a/mod.rs");
        std::fs::write(&changed, b"fn main() {}\n").unwrap();
        std::fs::write(format!("{root_str}/untouched.rs"), b"// x\n").unwrap();

        let entries = vec![
            dir_entry(&format!("{root_str}/a")),
            file_entry(&changed),
            file_entry(&format!("{root_str}/untouched.rs")),
        ];
        let mut changed_set = std::collections::HashSet::new();
        changed_set.insert(PathBuf::from(&changed));

        // Act
        let kept = filter_entries_by_git_ref(entries, &changed_set, &root);

        // Assert: changed file and its ancestor dir kept; unrelated file dropped
        let paths: Vec<_> = kept.iter().map(|e| e.path.display().to_string()).collect();
        assert!(paths.contains(&changed));
        assert!(paths.contains(&format!("{root_str}/a")));
        assert!(!paths.iter().any(|p| p.ends_with("untouched.rs")));
    }

    #[test]
    fn subtree_counts_from_entries_counts_files_per_top_dir_and_skips_excluded() {
        // Arrange
        let root = Path::new("/tmp/proj");
        let entries = vec![
            file_entry("/tmp/proj/README.md"),
            dir_entry("/tmp/proj/src"),
            file_entry("/tmp/proj/src/main.rs"),
            file_entry("/tmp/proj/src/lib.rs"),
            file_entry("/tmp/proj/target/out.rs"),
        ];

        // Act
        let counts = subtree_counts_from_entries(root, &entries);

        // Assert: sorted, dirs ignored, EXCLUDED_DIRS (target) skipped
        assert_eq!(
            counts,
            vec![
                (PathBuf::from("/tmp/proj/README.md"), 1),
                (PathBuf::from("/tmp/proj/src"), 2),
            ]
        );
    }

    fn write_file(path: &Path, contents: &[u8]) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, contents).unwrap();
    }

    #[test]
    fn find_path_candidates_returns_unique_basename_match_as_absolute_path() {
        // Arrange
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("src/target.rs");
        write_file(&target, b"fn main() {}");
        write_file(&tmp.path().join("other.rs"), b"// x");

        // Act
        let found = find_path_candidates(tmp.path(), "target.rs", 6, 5);

        // Assert
        let canonical = std::fs::canonicalize(&target).unwrap();
        assert_eq!(found, vec![canonical]);
    }

    #[test]
    fn find_path_candidates_returns_multiple_matches_up_to_limit_without_duplicates() {
        // Arrange
        let tmp = tempfile::tempdir().unwrap();
        for i in 0..7 {
            // put a dup.rs in each of 7 dirs (depth 2)
            write_file(&tmp.path().join(format!("dir{i}/dup.rs")), b"x");
        }

        // Act
        let found = find_path_candidates(tmp.path(), "dup.rs", 6, 5);

        // Assert: capped at 5, no duplicates, all absolute
        assert_eq!(found.len(), 5);
        let mut sorted = found.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(sorted.len(), 5);
        assert!(found.iter().all(|p| p.is_absolute()));
    }

    #[test]
    fn find_path_candidates_returns_empty_and_respects_gitignore_and_depth_cap() {
        // Arrange: git repo with gitignored match (skipped) and a match beyond depth 6 (skipped)
        let tmp = tempfile::tempdir().unwrap();
        std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(tmp.path())
            .output()
            .unwrap();
        write_file(&tmp.path().join(".gitignore"), b"ignored.rs\n");
        write_file(&tmp.path().join("ignored.rs"), b"x");
        let deep = tmp.path().join("d1/d2/d3/d4/d5/d6/deep.rs");
        write_file(&deep, b"x");
        write_file(&tmp.path().join("unrelated.rs"), b"x");

        // Act
        let none = find_path_candidates(tmp.path(), "missing.rs", 6, 5);
        let ignored = find_path_candidates(tmp.path(), "ignored.rs", 6, 5);
        let too_deep = find_path_candidates(tmp.path(), "deep.rs", 6, 5);

        // Assert
        assert!(none.is_empty());
        assert!(ignored.is_empty());
        assert!(too_deep.is_empty());
    }
}
