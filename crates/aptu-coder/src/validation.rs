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
/// requiring the target to exist. When `None`, delegates to [`validate_path`]
/// and enriches missing-path errors with the base directory tried while
/// preserving the `"path not found"` prefix so [`path_error_subtype`] still
/// classifies them as `"path_not_found"`.
pub(crate) fn resolve_analyze_path(
    path: &str,
    working_dir: Option<&str>,
) -> Result<std::path::PathBuf, ErrorData> {
    if let Some(wd) = working_dir {
        validate_path_relative_to(path, true, std::path::Path::new(wd))
    } else {
        validate_path(path, true).map_err(|mut err| {
            if err.message.starts_with("path not found") {
                let base_dir = canonical_cwd()
                    .ok()
                    .or_else(|| std::env::current_dir().ok());
                if let Some(base) = base_dir {
                    err.message = format!(
                        "{} (tried base directory: {}); pass working_dir if the file is outside server CWD",
                        err.message,
                        base.display()
                    )
                    .into();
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
        let err = resolve_analyze_path("nonexistent_resolve_analyze_path_test.rs", None)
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
    }
}
