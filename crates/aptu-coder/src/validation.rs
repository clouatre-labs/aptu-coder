// SPDX-FileCopyrightText: 2026 aptu-coder contributors
// SPDX-License-Identifier: Apache-2.0
//! Path validation helpers used by the edit_overwrite and edit_replace tool handlers.

use rmcp::model::ErrorData;

use crate::tools::common::error_meta;

/// Validates that the parent directory of `path` exists, is a directory,
/// and is within `root`.  Returns the resolved path (canonical_parent.join(file_name)).
fn validate_parent_in_root(
    path: &str,
    root: &std::path::Path,
) -> Result<std::path::PathBuf, ErrorData> {
    let p = std::path::Path::new(path);

    // Reject paths where file_name is None (bare '..', '.', or trailing slash).
    let file_name = p.file_name().ok_or_else(|| {
        ErrorData::new(
            rmcp::model::ErrorCode::INVALID_PARAMS,
            "path must include a filename component".to_string(),
            Some(error_meta(
                "validation",
                false,
                "provide a path with a filename, not ending in '..' or '/'",
            )),
        )
    })?;

    // Extract parent; empty or '.' maps to root directly.
    // Note: if `path` is absolute, `root.join(parent)` discards `root` and returns
    // the absolute path as-is (standard Rust Path::join behaviour).  The
    // `starts_with(root)` check below then rejects it, so absolute paths that
    // escape root are handled correctly without a separate is_absolute() guard.
    let parent = p.parent().unwrap_or(std::path::Path::new(""));
    let parent_path = if parent.as_os_str().is_empty() || parent == std::path::Path::new(".") {
        root.to_path_buf()
    } else {
        root.join(parent)
    };

    // Canonicalize parent.
    let canonical_parent = std::fs::canonicalize(&parent_path).map_err(|e| {
        io_error_to_path_error(
            &e,
            parent.to_str().unwrap_or("(invalid utf-8)"),
            "provide a valid parent directory within the working directory",
        )
    })?;

    // Verify canonicalized parent is within root.
    if !canonical_parent.starts_with(root) {
        return Err(ErrorData::new(
            rmcp::model::ErrorCode::INVALID_PARAMS,
            "path is outside the working directory".to_string(),
            Some(error_meta(
                "validation",
                false,
                "provide a path within the working directory",
            )),
        ));
    }

    // Verify canonicalized parent is a directory, not a file.
    if !std::fs::metadata(&canonical_parent)
        .map(|m| m.is_dir())
        .unwrap_or(false)
    {
        return Err(ErrorData::new(
            rmcp::model::ErrorCode::INVALID_PARAMS,
            "parent path is not a directory".to_string(),
            Some(error_meta(
                "validation",
                false,
                "provide a path whose parent is a directory",
            )),
        ));
    }

    // Join parent with file_name to form the resolved path.
    let resolved_path = canonical_parent.join(file_name);

    // Final security check: resolved path must be within root.
    if !resolved_path.starts_with(root) {
        return Err(ErrorData::new(
            rmcp::model::ErrorCode::INVALID_PARAMS,
            "path is outside the working directory".to_string(),
            Some(error_meta(
                "validation",
                false,
                "provide a path within the working directory",
            )),
        ));
    }

    Ok(resolved_path)
}

/// Validates that a path is within the current working directory.
/// For `require_exists=true`, the path must exist and be canonicalizable.
/// For `require_exists=false`, the parent directory must exist and be canonicalizable.
pub(crate) fn validate_path(
    path: &str,
    require_exists: bool,
) -> Result<std::path::PathBuf, ErrorData> {
    // Canonicalize the allowed root (CWD) to resolve symlinks
    let cwd = std::env::current_dir().map_err(|_| {
        ErrorData::new(
            rmcp::model::ErrorCode::INVALID_PARAMS,
            "path is outside the working directory".to_string(),
            Some(error_meta(
                "validation",
                false,
                "ensure the working directory is accessible",
            )),
        )
    })?;
    let allowed_root = std::fs::canonicalize(&cwd).map_err(|_| {
        ErrorData::new(
            rmcp::model::ErrorCode::INVALID_PARAMS,
            "path is outside the working directory".to_string(),
            Some(error_meta(
                "validation",
                false,
                "ensure the working directory is accessible",
            )),
        )
    })?;

    let canonical_path = if require_exists {
        std::fs::canonicalize(path).map_err(|e| {
            let msg = match e.kind() {
                std::io::ErrorKind::NotFound => "path not found".to_string(),
                std::io::ErrorKind::PermissionDenied => "permission denied".to_string(),
                _ => "path is outside the working directory".to_string(),
            };
            ErrorData::new(
                rmcp::model::ErrorCode::INVALID_PARAMS,
                msg,
                Some(error_meta(
                    "validation",
                    false,
                    "provide a valid path within the working directory",
                )),
            )
        })?
    } else {
        validate_parent_in_root(path, &allowed_root)?
    };

    if !canonical_path.starts_with(&allowed_root) {
        return Err(ErrorData::new(
            rmcp::model::ErrorCode::INVALID_PARAMS,
            "path is outside the working directory".to_string(),
            Some(error_meta(
                "validation",
                false,
                "provide a path within the current working directory",
            )),
        ));
    }

    Ok(canonical_path)
}

/// Maps an io::Error to an ErrorData with kind-specific message and preserved context.
pub(crate) fn io_error_to_path_error(
    err: &std::io::Error,
    path_context: &str,
    suggested_action: &'static str,
) -> ErrorData {
    let msg = match err.kind() {
        std::io::ErrorKind::NotFound => format!("path not found: {path_context}"),
        std::io::ErrorKind::PermissionDenied => format!("permission denied: {path_context}"),
        _ => format!("path is invalid: {path_context}"),
    };
    let mut meta = error_meta("validation", false, suggested_action);
    // Preserve io::Error context in data field
    if let Some(obj) = meta.as_object_mut() {
        obj.insert(
            "ioErrorKind".to_string(),
            serde_json::json!(format!("{:?}", err.kind())),
        );
        obj.insert(
            "ioErrorSource".to_string(),
            serde_json::json!(err.to_string()),
        );
    }
    ErrorData::new(rmcp::model::ErrorCode::INVALID_PARAMS, msg, Some(meta))
}

/// `_meta` key by which an MCP client declares its current working directory.
const CLIENT_CWD_META_KEY: &str = "agent-working-dir";

/// Returns the client-declared working directory from the request `_meta`, if any.
///
/// The value must be a non-empty, absolute path to an existing directory; anything
/// else (absent key, non-string, relative, missing, or not a directory) yields `None`
/// so callers fall back to the process CWD. An invalid value never produces an error.
pub(crate) fn client_declared_cwd(
    meta: Option<&rmcp::model::RequestMetaObject>,
) -> Option<std::path::PathBuf> {
    let raw = meta?.0.get(CLIENT_CWD_META_KEY)?.as_str()?;
    if raw.is_empty() {
        return None;
    }
    let path = std::path::Path::new(raw);
    if !path.is_absolute() {
        return None;
    }
    let canonical = std::fs::canonicalize(path).ok()?;
    if !canonical.is_dir() {
        return None;
    }
    Some(canonical)
}

/// Returns the canonicalized current working directory, or an `ErrorData` if it is
/// inaccessible.  Used by edit tools when no `working_dir` parameter is supplied so
/// they resolve paths the same way `validate_path_relative_to` does -- without a
/// containment check -- deferring access control to the operator/orchestrator.
pub(crate) fn canonical_cwd() -> Result<std::path::PathBuf, ErrorData> {
    std::env::current_dir()
        .and_then(|cwd| std::fs::canonicalize(&cwd))
        .map_err(|_| {
            ErrorData::new(
                rmcp::model::ErrorCode::INVALID_PARAMS,
                "current working directory is inaccessible".to_string(),
                Some(error_meta(
                    "validation",
                    false,
                    "ensure the working directory is accessible",
                )),
            )
        })
}

/// Resolve a path relative to a working directory, without containment check.
///
/// This function is similar to `validate_path_in_dir`, but it removes the final
/// `starts_with` containment check. The caller is responsible for enforcing any
/// scope boundaries. This aligns with MCP 2025-11-25 spec intent: path resolution
/// is a convenience; containment is operator responsibility.
///
/// # Arguments
/// - `path`: The relative or absolute path to resolve
/// - `require_exists`: If true, the path must exist and be accessible
/// - `working_dir`: The base directory for relative path resolution
///
/// # Returns
/// - `Ok(PathBuf)`: The resolved absolute path
/// - `Err(ErrorData)`: If working_dir is invalid or path resolution fails.
///   Path resolution only. No containment check. The caller
///   (orchestrator/operator) is responsible for access control.
pub(crate) fn validate_path_relative_to(
    path: &str,
    require_exists: bool,
    working_dir: &std::path::Path,
) -> Result<std::path::PathBuf, ErrorData> {
    // Canonicalize the working_dir to resolve symlinks
    let canonical_working_dir = std::fs::canonicalize(working_dir).map_err(|e| {
        io_error_to_path_error(&e, "working_dir", "provide a valid working directory")
    })?;

    // Verify working_dir is actually a directory
    if !std::fs::metadata(&canonical_working_dir)
        .map(|m| m.is_dir())
        .unwrap_or(false)
    {
        return Err(ErrorData::new(
            rmcp::model::ErrorCode::INVALID_PARAMS,
            "working_dir must be a directory".to_string(),
            Some(error_meta(
                "validation",
                false,
                "provide a valid directory path",
            )),
        ));
    }

    // Resolve the target path relative to working_dir
    let canonical_path = if require_exists {
        let target_path = canonical_working_dir.join(path);
        std::fs::canonicalize(&target_path).map_err(|e| {
            io_error_to_path_error(
                &e,
                path,
                "provide a valid path within the working directory",
            )
        })?
    } else {
        // For new files (require_exists=false), resolve the path against
        // canonical_working_dir with no containment check: the caller's
        // working_dir is the operator-defined scope, and canonicalize requires
        // the parent directory to exist.
        let p = std::path::Path::new(path);
        let file_name = p.file_name().ok_or_else(|| {
            ErrorData::new(
                rmcp::model::ErrorCode::INVALID_PARAMS,
                "path must include a filename component".to_string(),
                Some(error_meta(
                    "validation",
                    false,
                    "provide a path with a filename, not ending in '..' or '/'",
                )),
            )
        })?;

        let raw_parent =
            canonical_working_dir.join(p.parent().unwrap_or_else(|| std::path::Path::new("")));
        let canonical_parent = std::fs::canonicalize(&raw_parent).map_err(|e| {
            io_error_to_path_error(&e, path, "provide a path with an existing parent directory")
        })?;
        if !canonical_parent.is_dir() {
            return Err(ErrorData::new(
                rmcp::model::ErrorCode::INVALID_PARAMS,
                "parent path exists but is not a directory".to_string(),
                Some(error_meta(
                    "validation",
                    false,
                    "provide a path whose parent is an existing directory, not a file",
                )),
            ));
        }

        canonical_parent.join(file_name)
    };

    Ok(canonical_path)
}

/// Resolves a target path for `analyze_file` and `analyze_module`.
///
/// When `working_dir` is `Some`, delegates to [`validate_path_relative_to`]
/// requiring the target to exist. When `None`, resolves against `client_cwd`
/// Appends the base directory tried and the `working_dir` hint to a
/// `path not found` error from an unset-`working_dir` resolution. The
/// `"path not found"` prefix is preserved so [`path_error_subtype`] still
/// classifies the message as `"path_not_found"`; any other message passes
/// through unchanged.
/// candidates is appended. The `"path not found"` prefix is preserved so
/// [`path_error_subtype`] still classifies the message as
/// `"path_not_found"`; any other message passes through unchanged.
pub(crate) fn with_base_dir_hint(
    mut err: ErrorData,
    base: &std::path::Path,
    requested: &str,
) -> ErrorData {
    if err.message.starts_with("path not found") {
        let candidates = aptu_coder_core::find_path_candidates(base, requested, 6, 5);
        err.message = format!(
            "{} (tried base directory: {}); pass working_dir or an absolute path",
            err.message,
            base.display()
        )
        .into();
        if !candidates.is_empty() {
            let list: Vec<String> = candidates.iter().map(|p| p.display().to_string()).collect();
            err.message = format!("{}\nDid you mean: {}", err.message, list.join(", ")).into();
        }
    }
    err
}

/// (from the request `_meta`, see [`client_declared_cwd`]) when available, else
/// delegates to [`validate_path`]. In both unset-`working_dir` branches,
/// missing-path errors are enriched with the base directory tried and a hint
/// while preserving the `"path not found"` prefix so [`path_error_subtype`] still
/// classifies them as `"path_not_found"`.
pub(crate) fn resolve_analyze_path(
    path: &str,
    working_dir: Option<&str>,
    client_cwd: Option<&std::path::Path>,
) -> Result<std::path::PathBuf, ErrorData> {
    if let Some(wd) = working_dir {
        validate_path_relative_to(path, true, std::path::Path::new(wd))
            .map_err(|err| with_base_dir_hint(err, std::path::Path::new(wd), path))
    } else if let Some(cwd) = client_cwd {
        validate_path_relative_to(path, true, cwd).map_err(|err| with_base_dir_hint(err, cwd, path))
    } else {
        validate_path(path, true).map_err(|mut err| {
            if err.message.starts_with("path not found") {
                let base_dir = canonical_cwd()
                    .ok()
                    .or_else(|| std::env::current_dir().ok());
                if let Some(base) = base_dir {
                    err = with_base_dir_hint(err, &base, path);
                }
            }
            err
        })
    }
}

/// Stable telemetry subtype for a path-validation `invalid_params` error,
/// classified by the error's message. Messages are crate-internal constants
/// (see `validate_path` / `validate_parent_in_root` above); the unit test in
/// this module pins the mapping so a message edit cannot silently shift the
/// subtype taxonomy.
pub(crate) fn path_error_subtype(e: &ErrorData) -> &'static str {
    let msg: &str = &e.message;
    if msg.starts_with("path not found") {
        "path_not_found"
    } else if msg.starts_with("permission denied") {
        "permission_denied"
    } else if msg.starts_with("path is outside the working directory") {
        "path_outside_working_dir"
    } else if msg.starts_with("path must include a filename component") {
        "path_missing_filename"
    } else if msg.starts_with("parent path is not a directory") {
        "parent_not_directory"
    } else {
        "path_invalid"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_path_no_trailing_slash() {
        // Arrange: a multi-component path for a non-existent file
        let input = "subdir/new_file.txt";

        // Act: validate with require_exists=false
        let result = validate_path(input, false);

        // Assert: resolved path must not have a trailing slash
        // The old bug (PathBuf::from(file_name).join(&suffix) with an empty
        // PathBuf as the initial suffix) injected a trailing separator,
        // producing ".../subdir/new_file.txt/" instead of
        // ".../subdir/new_file.txt".
        if let Ok(resolved) = result {
            let path_str = resolved.to_string_lossy();
            // PathBuf::to_string_lossy surrogates the trailing separator as "",
            // but the canonical representation still carries it.  Check both.
            assert!(
                !path_str.ends_with('/'),
                "resolved path must not end with trailing slash: {path_str}"
            );
            assert_eq!(
                resolved.extension(),
                Some(std::ffi::OsStr::new("txt")),
                "file extension should be txt, path has trailing separator"
            );
        }
    }

    #[test]
    fn path_error_subtype_classifies_all_validate_path_messages() {
        // Arrange: every static message validate_path / validate_parent_in_root
        // can produce, including the io-kind-prefixed variants.
        let cases: Vec<(ErrorData, &str)> = vec![
            (
                ErrorData::new(
                    rmcp::model::ErrorCode::INVALID_PARAMS,
                    "path not found: foo.rs".to_string(),
                    None,
                ),
                "path_not_found",
            ),
            (
                ErrorData::new(
                    rmcp::model::ErrorCode::INVALID_PARAMS,
                    "permission denied: foo.rs".to_string(),
                    None,
                ),
                "permission_denied",
            ),
            (
                ErrorData::new(
                    rmcp::model::ErrorCode::INVALID_PARAMS,
                    "path is outside the working directory".to_string(),
                    None,
                ),
                "path_outside_working_dir",
            ),
            (
                ErrorData::new(
                    rmcp::model::ErrorCode::INVALID_PARAMS,
                    "path must include a filename component".to_string(),
                    None,
                ),
                "path_missing_filename",
            ),
            (
                ErrorData::new(
                    rmcp::model::ErrorCode::INVALID_PARAMS,
                    "parent path is not a directory".to_string(),
                    None,
                ),
                "parent_not_directory",
            ),
            (
                ErrorData::new(
                    rmcp::model::ErrorCode::INVALID_PARAMS,
                    "path is invalid: foo.rs".to_string(),
                    None,
                ),
                "path_invalid",
            ),
        ];

        for (error, expected) in cases {
            // Act + Assert
            assert_eq!(path_error_subtype(&error), expected);
        }
    }

    #[test]
    fn resolve_analyze_path_unset_working_dir_missing_path_preserves_subtype() {
        // Arrange: a relative path that does not exist in server CWD
        let expected_base = canonical_cwd()
            .ok()
            .or_else(|| std::env::current_dir().ok())
            .expect("should determine current working directory");
        let expected_base_str = expected_base.display().to_string();

        // Act
        let err = resolve_analyze_path("nonexistent_resolve_analyze_path_test.rs", None, None)
            .expect_err("missing path should return error");

        // Assert: subtype stays path_not_found and tried base dir is included
        assert_eq!(path_error_subtype(&err), "path_not_found");
        assert!(
            err.message.starts_with("path not found"),
            "message must preserve 'path not found' prefix: {}",
            err.message
        );
        assert!(
            err.message.contains(&expected_base_str),
            "message must include tried base directory '{expected_base_str}': {}",
            err.message
        );
        assert!(
            err.message.contains("pass working_dir or an absolute path"),
            "message must include the working_dir hint: {}",
            err.message
        );
    }

    #[test]
    fn with_base_dir_hint_leaves_other_messages_unchanged() {
        // Arrange: a non-`path not found` error
        let err = ErrorData::new(
            rmcp::model::ErrorCode::INVALID_PARAMS,
            "current working directory is inaccessible".to_string(),
            None,
        );

        // Act
        let out = with_base_dir_hint(err, std::path::Path::new("/tmp"), "x.txt");

        // Assert
        assert_eq!(out.message, "current working directory is inaccessible");
    }

    #[test]
    fn with_base_dir_hint_appends_did_you_mean_with_absolute_candidates() {
        // Arrange: a temp base dir containing one basename match
        let tmp = tempfile::TempDir::new().expect("temp dir");
        let target = tmp.path().join("sample.rs");
        std::fs::write(&target, b"fn main() {}").expect("write");
        let err = ErrorData::new(
            rmcp::model::ErrorCode::INVALID_PARAMS,
            "path not found: sample.rs".to_string(),
            None,
        );

        // Act
        let out = with_base_dir_hint(err, tmp.path(), "sample.rs");

        // Assert: prefix preserved, base dir hint kept, candidate is absolute
        assert!(out.message.starts_with("path not found"));
        assert!(out.message.contains("tried base directory"));
        assert!(out.message.contains("Did you mean:"));
        let expected = std::fs::canonicalize(&target).expect("canonical");
        assert!(out.message.contains(&expected.display().to_string()));
    }

    #[test]
    fn with_base_dir_hint_without_candidates_keeps_message_and_prefix() {
        // Arrange: temp base dir with no match
        let tmp = tempfile::TempDir::new().expect("temp dir");
        std::fs::write(tmp.path().join("other.rs"), b"x").expect("write");
        let err = ErrorData::new(
            rmcp::model::ErrorCode::INVALID_PARAMS,
            "path not found: missing.rs".to_string(),
            None,
        );

        // Act
        let out = with_base_dir_hint(err, tmp.path(), "missing.rs");

        // Assert: enriched with base dir but no candidate line; prefix kept
        assert!(out.message.starts_with("path not found"));
        assert!(!out.message.contains("Did you mean"));
        assert_eq!(path_error_subtype(&out), "path_not_found");
    }

    #[test]
    fn path_error_subtype_still_classifies_candidate_enriched_errors() {
        // Arrange: candidate-enriched message via a real match
        let tmp = tempfile::TempDir::new().expect("temp dir");
        std::fs::write(tmp.path().join("hit.rs"), b"x").expect("write");
        let err = ErrorData::new(
            rmcp::model::ErrorCode::INVALID_PARAMS,
            "path not found: hit.rs".to_string(),
            None,
        );
        let out = with_base_dir_hint(err, tmp.path(), "hit.rs");

        // Act + Assert
        assert_eq!(path_error_subtype(&out), "path_not_found");
    }

    /// Builds a `RequestMetaObject` carrying the given `_meta` value for the
    /// `agent-working-dir` key.
    fn meta_with(value: serde_json::Value) -> rmcp::model::RequestMetaObject {
        let mut obj = rmcp::model::MetaObject::new();
        obj.insert(CLIENT_CWD_META_KEY.to_string(), value);
        rmcp::model::RequestMetaObject(obj)
    }

    #[test]
    fn client_declared_cwd_returns_canonical_path_for_absolute_existing_dir() {
        // Arrange
        let dir = tempfile::TempDir::new().expect("temp dir");
        let meta = meta_with(serde_json::json!(dir.path()));

        // Act
        let result = client_declared_cwd(Some(&meta));

        // Assert
        let expected = std::fs::canonicalize(dir.path()).expect("canonical");
        assert_eq!(result.as_deref(), Some(expected.as_path()));
    }

    #[test]
    fn client_declared_cwd_returns_none_for_invalid_or_absent_values() {
        // Arrange
        let dir = tempfile::TempDir::new().expect("temp dir");
        let file = dir.path().join("file.txt");
        std::fs::write(&file, "x").expect("write");
        let cases: Vec<Option<rmcp::model::RequestMetaObject>> = vec![
            None,
            Some(meta_with(serde_json::json!("relative/path"))),
            Some(meta_with(serde_json::json!(""))),
            Some(meta_with(serde_json::json!(dir.path().join("missing")))),
            Some(meta_with(serde_json::json!(file))),
            Some(meta_with(serde_json::json!(42))),
        ];

        // Act + Assert
        for meta in &cases {
            assert_eq!(
                client_declared_cwd(meta.as_ref()),
                None,
                "expected None for {meta:?}"
            );
        }
    }

    #[test]
    fn resolve_analyze_path_unset_working_dir_uses_client_cwd() {
        // Arrange: file exists only under the client cwd
        let dir = tempfile::TempDir::new().expect("temp dir");
        std::fs::write(dir.path().join("only_here.rs"), "fn main() {}\n").expect("write");
        let base = std::fs::canonicalize(dir.path()).expect("canonical");

        // Act
        let result = resolve_analyze_path("only_here.rs", None, Some(base.as_path()));

        // Assert
        assert_eq!(
            result.as_deref().ok(),
            Some(base.join("only_here.rs").as_path())
        );

        // Act: missing path names the client base directory and the hint
        let err = resolve_analyze_path("missing.rs", None, Some(base.as_path()))
            .expect_err("missing path should error");

        // Assert
        assert_eq!(path_error_subtype(&err), "path_not_found");
        assert!(
            err.message.contains(&base.display().to_string()),
            "{}",
            err.message
        );
        assert!(
            err.message.contains("pass working_dir or an absolute path"),
            "{}",
            err.message
        );
    }
}
