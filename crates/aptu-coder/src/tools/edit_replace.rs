// SPDX-FileCopyrightText: 2026 aptu-coder contributors
// SPDX-License-Identifier: Apache-2.0
//! Extracted handler for the `edit_replace` MCP tool.
//!
//! See `tools/mod.rs` for the extraction pattern rules.

use aptu_coder_core::types::{EditReplaceOutput, EditReplaceParams};
use rmcp::model::{CallToolResult, ContentBlock, ErrorData};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tracing::instrument;

use crate::EditReplaceOutputMetadata;
use crate::tools::EditHandlerContext;
use crate::tools::common::{err_to_tool_result, error_meta, no_cache_meta};
use crate::validation::{canonical_cwd, validate_path_relative_to, with_base_dir_hint};

/// Number of consecutive not_found or ambiguous edit_replace failures on the same
/// (session_id, canonical_path) pair before returning a stale-context directive error.
pub(crate) const EDIT_STALE_THRESHOLD: u8 = 5;

/// Maximum number of (session_id, canonical_path) entries in the failure counter map.
/// When the map reaches this size, it is cleared entirely to prevent unbounded growth.
/// The circuit breaker is advisory, so a full clear is safe: the worst case is one
/// missed trip per session per path after an eviction cycle.
pub(crate) const EDIT_FAILURE_MAP_CAP: usize = 1024;

/// Per-session circuit breaker for consecutive edit_replace failures on a single path.
///
/// ## Invariants
///
/// - Tracks consecutive `not_found` or `ambiguous` failures per `(session_id, canonical_path)`.
/// - When the map reaches `EDIT_FAILURE_MAP_CAP` entries it is cleared entirely; the circuit
///   breaker is advisory so a full eviction is safe (worst case: one missed trip per session
///   per path after an eviction).
/// - A successful edit resets the counter for that `(session_id, canonical_path)` pair via
///   [`StaleContextGuard::reset`].
/// - Owns an `Arc` clone of the shared map and a copy of the session ID string so it can be
///   constructed before `ctx` is partially moved into closures or async blocks.
struct StaleContextGuard {
    sid: String,
    counts: Arc<Mutex<HashMap<(String, String), u8>>>,
}

impl StaleContextGuard {
    fn new(sid: Option<String>, counts: Arc<Mutex<HashMap<(String, String), u8>>>) -> Self {
        Self {
            sid: sid.unwrap_or_default(),
            counts,
        }
    }

    /// Increments the failure counter for `canonical` and returns `true` when the
    /// circuit breaker threshold has been reached.
    fn increment(&mut self, canonical: &str) -> bool {
        let mut counts = super::common::lock_or_recover(&self.counts, "edit_failure_counts");
        if counts.len() >= EDIT_FAILURE_MAP_CAP {
            counts.clear();
        }
        let entry = counts
            .entry((self.sid.clone(), canonical.to_owned()))
            .or_insert(0);
        *entry = entry.saturating_add(1);
        *entry >= EDIT_STALE_THRESHOLD
    }

    /// Resets the failure counter for `canonical` after a successful edit.
    fn reset(&mut self, canonical: &str) {
        let mut counts = super::common::lock_or_recover(&self.counts, "edit_failure_counts");
        counts.remove(&(self.sid.clone(), canonical.to_owned()));
    }
}

/// Resolves and validates the target path for an edit operation.
///
/// Returns `Ok(PathBuf)` on success, or `Err((CallToolResult, subtype))` when path
/// validation fails, with the telemetry subtype classified from the validation
/// error. Directory-path errors are detected inside `edit_replace_block_inner`
/// (running in spawn_blocking) rather than here, to avoid a blocking metadata
/// syscall in the async context.
#[allow(clippy::result_large_err)]
fn resolve_edit_path(
    path: &str,
    working_dir: Option<&str>,
    client_cwd: Option<&std::path::Path>,
    span: &tracing::Span,
) -> Result<PathBuf, (CallToolResult, &'static str)> {
    let resolved = if let Some(wd) = working_dir {
        match validate_path_relative_to(path, true, std::path::Path::new(wd)) {
            Ok(p) => p,
            Err(e) => {
                span.record("error", true);
                span.record("error.type", "invalid_params");
                let subtype = crate::validation::path_error_subtype(&e);
                return Err((err_to_tool_result(e), subtype));
            }
        }
    } else {
        let resolved = match client_cwd {
            Some(cwd) => validate_path_relative_to(path, true, cwd)
                .map_err(|e| with_base_dir_hint(e, cwd, path)),
            None => canonical_cwd().and_then(|cwd| {
                validate_path_relative_to(path, true, &cwd)
                    .map_err(|e| with_base_dir_hint(e, &cwd, path))
            }),
        };
        match resolved {
            Ok(p) => p,
            Err(e) => {
                span.record("error", true);
                span.record("error.type", "invalid_params");
                let subtype = crate::validation::path_error_subtype(&e);
                return Err((err_to_tool_result(e), subtype));
            }
        }
    };

    Ok(resolved)
}

/// Sends an error metric for the `edit_replace` tool.
#[allow(clippy::too_many_arguments)]
fn send_replace_error_metric(
    ctx: &EditHandlerContext<'_>,
    t_start: std::time::Instant,
    param_path: &str,
    error_type: &str,
    error_subtype: Option<&'static str>,
    working_dir_used: bool,
    client_cwd_used: bool,
    edit_count: usize,
) {
    let dur = t_start.elapsed().as_millis().try_into().unwrap_or(u64::MAX);
    ctx.metrics_tx.send(
        crate::metrics::MetricEventBuilder::new("edit_replace", "error", dur)
            .param_path_depth(crate::metrics::path_component_count(param_path))
            .error_type(Some(error_type.to_string()))
            .error_subtype(error_subtype.map(std::string::ToString::to_string))
            .session_id(ctx.sid.clone())
            .seq(Some(ctx.seq))
            .working_dir_used(working_dir_used)
            .client_cwd_used(client_cwd_used)
            .edit_count(edit_count)
            .build(),
    );
}

/// Builds the diagnostic hint message for a `not_found` failure.
///
/// Returns a short message when `first_20_lines` is empty, or a longer message with
/// the nearest-matching line from the file when it has content. Shows only 3 lines
/// centered on the best-match line (clamped to file bounds) to reduce token waste.
fn build_not_found_message(first_20_lines: &str, old_text_for_hint: &str) -> String {
    if first_20_lines.is_empty() {
        return "old_text not found (0 matches). Re-read the file with analyze_file or analyze_module to obtain the current content, then derive old_text from the live file before retrying.".to_string();
    }

    let all_lines: Vec<&str> = first_20_lines.lines().collect();
    let total_lines = all_lines.len();
    let first_old_line = old_text_for_hint.lines().next().unwrap_or("");
    let mut best_line_idx = 0usize;
    let mut best_line = all_lines.first().copied().unwrap_or("");
    let mut best_lcp = 0usize;

    for (i, file_line) in all_lines.iter().enumerate() {
        let lcp = file_line
            .chars()
            .zip(first_old_line.chars())
            .take_while(|(a, b)| a == b)
            .count();
        if lcp > best_lcp {
            best_lcp = lcp;
            best_line = file_line;
            best_line_idx = i;
        }
    }

    // Show 3 lines centered on best_line_idx (clamped to file bounds), skipping
    // the best line itself so it appears only once, in the Nearest match sentence.
    let start = best_line_idx.saturating_sub(1);
    let end = (start + 3).min(total_lines);
    let start = end.saturating_sub(3).min(start);

    let numbered_lines: String = all_lines[start..end]
        .iter()
        .enumerate()
        .filter(|(i, _)| start + i != best_line_idx)
        .map(|(i, line)| format!("  Line {}: {}", start + i + 1, line))
        .collect::<Vec<_>>()
        .join("\n");

    let best_line_num = best_line_idx + 1;
    format!(
        "old_text not found (0 matches). File has {total_lines} lines.\nThe file around line {best_line_num}:\n{numbered_lines}\n\nNearest match: line {best_line_num} contains \"{best_line}\" which shares {best_lcp} characters with the start of old_text.\nRe-read the file with analyze_file or analyze_module to obtain the current content, then derive old_text from the live file before retrying."
    )
}

/// Returns the stale-context directive error message string.
///
/// Used in both `not_found` and `ambiguous` circuit-breaker trip paths to avoid
/// duplicating the format string.
fn stale_context_error_msg(threshold: u8, param_path: &str) -> String {
    format!(
        "EDIT_STALE_CONTEXT: {} consecutive not_found/ambiguous failures on '{}' in this session. The file content has drifted from your context. Call analyze_file or analyze_module on this path first, then retry edit_replace with old_text taken verbatim from that response. Do not retry edit_replace on this path without re-reading first.",
        threshold, param_path,
    )
}

/// Emits the stale-context trip metric and builds the EDIT_STALE_CONTEXT error response.
///
/// Shared by the not_found/ambiguous trip arms in `handle_edit_error` and the batch
/// coordinator's stale trip path.
fn stale_context_trip_result(
    ctx: &EditHandlerContext<'_>,
    dur: u64,
    param_path: &str,
    working_dir_used: bool,
    client_cwd_used: bool,
    edit_count: usize,
) -> CallToolResult {
    ctx.metrics_tx.send(
        crate::metrics::MetricEventBuilder::new("edit_replace", "error", dur)
            .param_path_depth(crate::metrics::path_component_count(param_path))
            .error_type(Some("invalid_params".to_string()))
            .error_subtype(Some("stale_context".to_string()))
            .session_id(ctx.sid.clone())
            .seq(Some(ctx.seq))
            .working_dir_used(working_dir_used)
            .client_cwd_used(client_cwd_used)
            .edit_count(edit_count)
            .build(),
    );
    err_to_tool_result(ErrorData::new(
        rmcp::model::ErrorCode::INVALID_PARAMS,
        stale_context_error_msg(EDIT_STALE_THRESHOLD, param_path),
        Some(error_meta(
            "validation",
            false,
            "re-read the file with analyze_file or analyze_module, then retry with old_text from the live content",
        )),
    ))
}

/// Converts an `aptu_coder_core::EditError` into a `CallToolResult` and sends the
/// appropriate metric event.
///
/// This keeps the `edit_replace` coordinator function short by moving the per-error-variant
/// span recording, metric emission, and error response construction into one place.
#[allow(clippy::too_many_arguments)]
fn handle_edit_error(
    err: aptu_coder_core::EditError,
    span: &tracing::Span,
    t_start: std::time::Instant,
    param_path: &str,
    old_text_for_hint: &str,
    guard: &mut StaleContextGuard,
    ctx: &EditHandlerContext<'_>,
    working_dir_used: bool,
    client_cwd_used: bool,
    edit_count: usize,
) -> CallToolResult {
    span.record("error", true);
    let dur = t_start.elapsed().as_millis().try_into().unwrap_or(u64::MAX);

    match err {
        aptu_coder_core::EditError::NotFound {
            path: notfound_path,
            first_20_lines,
        } => {
            span.record("error.type", "invalid_params");
            let tripped = guard.increment(&notfound_path);
            if tripped {
                return stale_context_trip_result(
                    ctx,
                    dur,
                    param_path,
                    working_dir_used,
                    client_cwd_used,
                    edit_count,
                );
            }
            ctx.metrics_tx.send(
                crate::metrics::MetricEventBuilder::new("edit_replace", "error", dur)
                    .param_path_depth(crate::metrics::path_component_count(param_path))
                    .error_type(Some("invalid_params".to_string()))
                    .error_subtype(Some("not_found".to_string()))
                    .session_id(ctx.sid.clone())
                    .seq(Some(ctx.seq))
                    .working_dir_used(working_dir_used)
                    .client_cwd_used(client_cwd_used)
                    .edit_count(edit_count)
                    .build(),
            );
            let message = build_not_found_message(&first_20_lines, old_text_for_hint);
            let mut meta = error_meta(
                "validation",
                false,
                "re-read the file with analyze_file or analyze_module, then derive old_text from the live content",
            );
            if let Some(obj) = meta.as_object_mut() {
                obj.insert("path".to_string(), serde_json::json!(notfound_path));
            }
            err_to_tool_result(ErrorData::new(
                rmcp::model::ErrorCode::INVALID_PARAMS,
                message,
                Some(meta),
            ))
        }
        aptu_coder_core::EditError::Ambiguous {
            count,
            path: ambiguous_path,
            match_lines,
        } => {
            span.record("error.type", "invalid_params");
            let tripped = guard.increment(&ambiguous_path);
            if tripped {
                return stale_context_trip_result(
                    ctx,
                    dur,
                    param_path,
                    working_dir_used,
                    client_cwd_used,
                    edit_count,
                );
            }
            ctx.metrics_tx.send(
                crate::metrics::MetricEventBuilder::new("edit_replace", "error", dur)
                    .param_path_depth(crate::metrics::path_component_count(param_path))
                    .error_type(Some("invalid_params".to_string()))
                    .error_subtype(Some("ambiguous".to_string()))
                    .session_id(ctx.sid.clone())
                    .seq(Some(ctx.seq))
                    .working_dir_used(working_dir_used)
                    .client_cwd_used(client_cwd_used)
                    .edit_count(edit_count)
                    .build(),
            );
            let line_numbers_csv = match_lines
                .iter()
                .map(usize::to_string)
                .collect::<Vec<_>>()
                .join(", ");
            let mut meta = error_meta(
                "validation",
                false,
                "extend old_text with more surrounding context, or re-read with analyze_file to confirm the exact text",
            );
            if let Some(obj) = meta.as_object_mut() {
                obj.insert("path".to_string(), serde_json::json!(ambiguous_path));
            }
            err_to_tool_result(ErrorData::new(
                rmcp::model::ErrorCode::INVALID_PARAMS,
                format!(
                    "old_text matched {count} locations.\nOccurrences at lines: {line_numbers_csv}\nExtend old_text with more surrounding context to make it unique, or re-read with analyze_file to confirm the exact text."
                ),
                Some(meta),
            ))
        }
        aptu_coder_core::EditError::NotAFile(_) => {
            span.record("error.type", "invalid_params");
            ctx.metrics_tx.send(
                crate::metrics::MetricEventBuilder::new("edit_replace", "error", dur)
                    .param_path_depth(crate::metrics::path_component_count(param_path))
                    .error_type(Some("invalid_params".to_string()))
                    .error_subtype(Some("path_not_a_file".to_string()))
                    .session_id(ctx.sid.clone())
                    .seq(Some(ctx.seq))
                    .working_dir_used(working_dir_used)
                    .client_cwd_used(client_cwd_used)
                    .edit_count(edit_count)
                    .build(),
            );
            err_to_tool_result(ErrorData::new(
                rmcp::model::ErrorCode::INVALID_PARAMS,
                "path is a directory".to_string(),
                Some(error_meta(
                    "validation",
                    false,
                    "provide a file path, not a directory",
                )),
            ))
        }
        aptu_coder_core::EditError::InvalidParams(msg) => {
            span.record("error.type", "invalid_params");
            ctx.metrics_tx.send(
                crate::metrics::MetricEventBuilder::new("edit_replace", "error", dur)
                    .param_path_depth(crate::metrics::path_component_count(param_path))
                    .error_type(Some("invalid_params".to_string()))
                    .error_subtype(Some("invalid_edit_params".to_string()))
                    .session_id(ctx.sid.clone())
                    .seq(Some(ctx.seq))
                    .working_dir_used(working_dir_used)
                    .client_cwd_used(client_cwd_used)
                    .edit_count(edit_count)
                    .build(),
            );
            err_to_tool_result(ErrorData::new(
                rmcp::model::ErrorCode::INVALID_PARAMS,
                msg,
                Some(error_meta(
                    "validation",
                    false,
                    "old_text must not be empty when replace_all is true",
                )),
            ))
        }
        aptu_coder_core::EditError::StaleContentHash {
            expected,
            actual,
            path: stale_path,
        } => {
            span.record("error.type", "invalid_params");
            ctx.metrics_tx.send(
                crate::metrics::MetricEventBuilder::new("edit_replace", "error", dur)
                    .param_path_depth(crate::metrics::path_component_count(param_path))
                    .error_type(Some("invalid_params".to_string()))
                    .error_subtype(Some("stale_content_hash".to_string()))
                    .session_id(ctx.sid.clone())
                    .seq(Some(ctx.seq))
                    .working_dir_used(working_dir_used)
                    .client_cwd_used(client_cwd_used)
                    .edit_count(edit_count)
                    .build(),
            );
            let mut meta = error_meta(
                "validation",
                false,
                "re-read the file with analyze_file or analyze_module, then retry with the current content hash",
            );
            if let Some(obj) = meta.as_object_mut() {
                obj.insert("path".to_string(), serde_json::json!(stale_path));
            }
            err_to_tool_result(ErrorData::new(
                rmcp::model::ErrorCode::INVALID_PARAMS,
                format!(
                    "Content hash mismatch: the file has changed since you last read it.\nExpected hash: {expected}\nActual hash:   {actual}"
                ),
                Some(meta),
            ))
        }
        aptu_coder_core::EditError::BatchValidationFailed { failures } => {
            // Circuit breaker was already incremented once by the coordinator for the
            // entire batch; this arm only formats the combined per-index diagnostic.
            span.record("error.type", "invalid_params");
            // Per-class telemetry: split the dominant batch_validation_failed bucket
            // by the class of the first (lowest-index) failure; batches mixing classes
            // are attributed to their earliest failure. Model-visible text is unchanged.
            let subtype = failures
                .first()
                .map(|f| f.class.as_str())
                .unwrap_or("batch_validation_failed");
            ctx.metrics_tx.send(
                crate::metrics::MetricEventBuilder::new("edit_replace", "error", dur)
                    .param_path_depth(crate::metrics::path_component_count(param_path))
                    .error_type(Some("invalid_params".to_string()))
                    .error_subtype(Some(subtype.to_string()))
                    .session_id(ctx.sid.clone())
                    .seq(Some(ctx.seq))
                    .working_dir_used(working_dir_used)
                    .client_cwd_used(client_cwd_used)
                    .edit_count(edit_count)
                    .build(),
            );
            let per_index = failures
                .iter()
                .map(|f| format!("  edit {}: {}", f.index, f.message))
                .collect::<Vec<_>>()
                .join("\n");
            err_to_tool_result(ErrorData::new(
                rmcp::model::ErrorCode::INVALID_PARAMS,
                format!(
                    "batch edits failed validation; the file was not modified:\n{per_index}\nFix the failed edits and retry."
                ),
                Some(error_meta(
                    "validation",
                    true,
                    "fix the failed edits and retry; the file was not modified",
                )),
            ))
        }
        aptu_coder_core::EditError::Io(io_err) => {
            span.record("error.type", "internal_error");
            ctx.metrics_tx.send(
                crate::metrics::MetricEventBuilder::new("edit_replace", "error", dur)
                    .param_path_depth(crate::metrics::path_component_count(param_path))
                    .error_type(Some("internal_error".to_string()))
                    .error_subtype(Some("io_error".to_string()))
                    .session_id(ctx.sid.clone())
                    .seq(Some(ctx.seq))
                    .working_dir_used(working_dir_used)
                    .client_cwd_used(client_cwd_used)
                    .edit_count(edit_count)
                    .build(),
            );
            let mut meta = error_meta("resource", false, "check file path and permissions");
            if let Some(obj) = meta.as_object_mut() {
                obj.insert("path".to_string(), serde_json::json!(param_path));
                obj.insert(
                    "ioErrorKind".to_string(),
                    serde_json::json!(format!("{:?}", io_err.kind())),
                );
                obj.insert(
                    "ioErrorSource".to_string(),
                    serde_json::json!(io_err.to_string()),
                );
            }
            err_to_tool_result(ErrorData::new(
                rmcp::model::ErrorCode::INTERNAL_ERROR,
                "I/O error editing file; check file path and permissions".to_string(),
                Some(meta),
            ))
        }
        e => {
            span.record("error.type", "internal_error");
            ctx.metrics_tx.send(
                crate::metrics::MetricEventBuilder::new("edit_replace", "error", dur)
                    .param_path_depth(crate::metrics::path_component_count(param_path))
                    .error_type(Some("internal_error".to_string()))
                    .error_subtype(Some("unexpected".to_string()))
                    .session_id(ctx.sid.clone())
                    .seq(Some(ctx.seq))
                    .edit_count(edit_count)
                    .build(),
            );
            err_to_tool_result(ErrorData::new(
                rmcp::model::ErrorCode::INTERNAL_ERROR,
                e.to_string(),
                Some(error_meta(
                    "resource",
                    false,
                    "check file path and permissions",
                )),
            ))
        }
    }
}

#[instrument(skip(params, ctx, span, t_start), fields(path = %params.path))]
pub(crate) async fn edit_replace(
    params: EditReplaceParams,
    ctx: EditHandlerContext<'_>,
    span: &tracing::Span,
    t_start: std::time::Instant,
) -> Result<CallToolResult, ErrorData> {
    span.record("gen_ai.tool.name", "edit_replace");
    span.record("path", &params.path);

    let param_path = params.path.clone();
    let working_dir_used = params.working_dir.is_some();
    let client_cwd_used = params.working_dir.is_none() && ctx.client_cwd.is_some();
    // Batch calls carry edits[].len(); the single-edit form counts as 1.
    let edit_count = params.edits.as_ref().map_or(1, Vec::len);
    let resolved_path = match resolve_edit_path(
        &param_path,
        params.working_dir.as_deref(),
        ctx.client_cwd.as_deref(),
        span,
    ) {
        Ok(p) => p,
        Err((result, subtype)) => {
            send_replace_error_metric(
                &ctx,
                t_start,
                &param_path,
                "invalid_params",
                Some(subtype),
                working_dir_used,
                client_cwd_used,
                edit_count,
            );
            return Ok(result);
        }
    };

    // Look up or create the per-path mutex from the registry.
    // The lock is acquired INSIDE spawn_blocking so the async worker is never blocked.
    let path_lock = {
        let mut locks =
            super::common::lock_registry_or_recover(ctx.file_edit_locks, "file_edit_locks");
        Arc::clone(
            locks
                .entry(resolved_path.clone())
                .or_insert_with(|| Arc::new(Mutex::new(()))),
        )
    };

    // Mutual exclusion and emptiness validation for the batch vs single-edit forms.
    let invalid_params_msg = match (
        params.edits.is_some(),
        params.old_text.is_some(),
        params.edits.as_ref().is_some_and(|e| e.is_empty()),
    ) {
        (true, true, _) => Some(
            "invalid params: provide either edits[] (batch) or old_text/new_text (single edit), not both",
        ),
        (false, false, _) => Some(
            "invalid params: provide either edits[] (batch) or old_text/new_text (single edit)",
        ),
        (_, _, true) => Some("invalid params: edits[] must not be empty when provided"),
        _ => None,
    };

    let mut guard = StaleContextGuard::new(ctx.sid.clone(), Arc::clone(ctx.edit_failure_counts));

    if let Some(msg) = invalid_params_msg {
        return Ok(handle_edit_error(
            aptu_coder_core::EditError::InvalidParams(msg.to_string()),
            span,
            t_start,
            &param_path,
            params.old_text.as_deref().unwrap_or_default(),
            &mut guard,
            &ctx,
            working_dir_used,
            client_cwd_used,
            edit_count,
        ));
    }

    let batch_edits = params.edits;
    let resolved_path_for_batch = resolved_path.clone();
    let old_text = params.old_text.clone();
    let old_text_for_errors = old_text.clone();
    let new_text = params.new_text.clone();
    let replace_all = params.replace_all.unwrap_or(false);
    let expected_content_hash = params.expected_content_hash.clone();
    let is_batch = batch_edits.is_some();
    let handle = tokio::task::spawn_blocking(move || {
        // Acquire the per-path lock as the first line inside spawn_blocking,
        // holding it across the entire read-modify-write cycle (and across the
        // entire batch read-validate-write when batching).
        let _guard = super::common::lock_or_recover(&path_lock, "per-path edit lock");
        if let Some(edits) = &batch_edits {
            aptu_coder_core::edit_replace_batch(
                &resolved_path,
                edits,
                expected_content_hash.as_deref(),
            )
        } else {
            aptu_coder_core::edit_replace_block(
                &resolved_path,
                old_text.as_deref().unwrap_or_default(),
                new_text.as_deref().unwrap_or_default(),
                replace_all,
                expected_content_hash.as_deref(),
            )
        }
    });

    let output: EditReplaceOutput = match handle.await {
        Ok(Ok(v)) => v,
        Ok(Err(edit_err)) => {
            // For batches, BatchValidationFailed/StaleContentHash increment the guard exactly
            // once here (their arms do not increment); NotFound/Ambiguous increment once
            // inside handle_edit_error. Single-edit behavior is unchanged: stale-hash failures
            // do not count toward the circuit breaker.
            if is_batch
                && matches!(
                    edit_err,
                    aptu_coder_core::EditError::BatchValidationFailed { .. }
                        | aptu_coder_core::EditError::StaleContentHash { .. }
                )
                && guard.increment(&resolved_path_for_batch.display().to_string())
            {
                let dur = t_start.elapsed().as_millis().try_into().unwrap_or(u64::MAX);
                return Ok(stale_context_trip_result(
                    &ctx,
                    dur,
                    &param_path,
                    working_dir_used,
                    client_cwd_used,
                    edit_count,
                ));
            }
            return Ok(handle_edit_error(
                edit_err,
                span,
                t_start,
                &param_path,
                &old_text_for_errors.unwrap_or_default(),
                &mut guard,
                &ctx,
                working_dir_used,
                client_cwd_used,
                edit_count,
            ));
        }
        Err(e) => {
            span.record("error", true);
            span.record("error.type", "internal_error");
            send_replace_error_metric(
                &ctx,
                t_start,
                &param_path,
                "internal_error",
                Some("unexpected"),
                working_dir_used,
                client_cwd_used,
                edit_count,
            );
            return Ok(err_to_tool_result(ErrorData::new(
                rmcp::model::ErrorCode::INTERNAL_ERROR,
                e.to_string(),
                Some(error_meta(
                    "resource",
                    false,
                    "check file path and permissions",
                )),
            )));
        }
    };

    let text = if is_batch {
        format!(
            "Edited {}: {} bytes -> {} bytes ({} batch edits applied)",
            output.path,
            output.bytes_before,
            output.bytes_after,
            output.edits.as_ref().map_or(0, Vec::len)
        )
    } else {
        format!(
            "Edited {}: {} bytes -> {} bytes",
            output.path, output.bytes_before, output.bytes_after
        )
    };
    let structured_value = match serde_json::to_value(EditReplaceOutputMetadata::from(&output))
        .map_err(|e| {
            ErrorData::new(
                rmcp::model::ErrorCode::INTERNAL_ERROR,
                format!("serialization failed: {e}"),
                Some(error_meta("internal", false, "report this as a bug")),
            )
        }) {
        Ok(v) => v,
        Err(e) => return Ok(err_to_tool_result(e)),
    };

    let mut result = CallToolResult::success(vec![ContentBlock::text(text.clone())])
        .with_meta(Some(no_cache_meta()));
    result.structured_content = Some(structured_value);
    ctx.cache
        .invalidate_file(&std::path::PathBuf::from(&param_path));
    let dur = t_start.elapsed().as_millis().try_into().unwrap_or(u64::MAX);
    guard.reset(&output.path);
    ctx.metrics_tx.send(
        crate::metrics::MetricEventBuilder::new("edit_replace", "ok", dur)
            .output_chars(text.len())
            .param_path_depth(crate::metrics::path_component_count(&param_path))
            .session_id(ctx.sid)
            .seq(Some(ctx.seq))
            .working_dir_used(working_dir_used)
            .client_cwd_used(client_cwd_used)
            .edit_count(edit_count)
            .build(),
    );
    Ok(result)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    #[test]
    fn build_not_found_message_empty_file() {
        let msg = build_not_found_message("", "fn foo() {}");
        assert!(msg.contains("0 matches"));
        assert!(msg.contains("analyze_file or analyze_module"));
        assert!(!msg.contains("The file begins"));
    }

    #[test]
    fn build_not_found_message_empty_file_no_panic() {
        // Regression: a file whose lines() yields nothing (e.g. only a newline)
        // must produce the not-found diagnostic without panicking.
        let msg = build_not_found_message("\n", "fn foo() {}");
        assert!(msg.contains("0 matches"));
        assert!(msg.contains("analyze_file or analyze_module"));
    }

    #[test]
    fn build_not_found_message_with_content() {
        let file_content = "fn foo() {\n    let x = 1;\n}\n";
        let old_text = "fn foo()";
        let msg = build_not_found_message(file_content, old_text);
        assert!(msg.contains("The file around line"));
        assert!(msg.contains("Nearest match"));
        assert!(msg.contains("fn foo()"));
    }

    #[test]
    fn stale_context_guard_below_threshold_returns_false() {
        let counts: Arc<Mutex<HashMap<(String, String), u8>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let mut guard = StaleContextGuard::new(Some("session1".to_string()), Arc::clone(&counts));
        for _ in 0..(EDIT_STALE_THRESHOLD - 1) {
            let tripped = guard.increment("some/path.rs");
            assert!(!tripped);
        }
    }

    #[test]
    fn stale_context_guard_at_threshold_trips() {
        let counts: Arc<Mutex<HashMap<(String, String), u8>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let mut guard = StaleContextGuard::new(Some("session1".to_string()), Arc::clone(&counts));
        let mut tripped = false;
        for _ in 0..EDIT_STALE_THRESHOLD {
            tripped = guard.increment("some/path.rs");
        }
        assert!(tripped);
    }

    #[test]
    fn stale_context_guard_clears_at_capacity() {
        let counts: Arc<Mutex<HashMap<(String, String), u8>>> =
            Arc::new(Mutex::new(HashMap::new()));
        {
            let mut c = counts.lock().unwrap();
            for i in 0..EDIT_FAILURE_MAP_CAP {
                c.insert((format!("sid{i}"), format!("path{i}")), 1);
            }
        }
        let mut guard = StaleContextGuard::new(Some("newsid".to_string()), Arc::clone(&counts));
        let tripped = guard.increment("new/path.rs");
        assert!(!tripped);
        let c = counts.lock().unwrap();
        assert_eq!(c.len(), 1);
    }

    /// Regression test for issue 1572: file.txt and its symlink must resolve to
    /// the same canonical path so the StaleContextGuard counts failures under a
    /// single (session, canonical path) key regardless of which path was used.
    #[cfg(unix)]
    #[test]
    fn symlink_and_target_resolve_to_same_stale_guard_key() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("file.txt");
        std::fs::write(&target, "hello").unwrap();
        let link = dir.path().join("link.txt");
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            symlink(&target, &link).unwrap();
        }

        let span = tracing::Span::none();
        let wd = dir.path().to_str().unwrap();
        let resolved_target = resolve_edit_path("file.txt", Some(wd), None, &span).unwrap();
        let resolved_link = resolve_edit_path("link.txt", Some(wd), None, &span).unwrap();
        // Both paths canonicalize to the same target.
        assert_eq!(resolved_target, resolved_link);

        // The edit succeeds through each path.
        let via_target =
            aptu_coder_core::edit_replace_block(&resolved_target, "hello", "hi", false, None)
                .unwrap();
        assert_eq!(via_target.occurrences_replaced, 1);
        std::fs::write(&target, "hello").unwrap();
        let via_link =
            aptu_coder_core::edit_replace_block(&resolved_link, "hello", "hi", false, None)
                .unwrap();
        assert_eq!(via_link.occurrences_replaced, 1);

        // Stale-context failures through either path share one guard key.
        let counts: Arc<Mutex<HashMap<(String, String), u8>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let mut guard = StaleContextGuard::new(Some("sid".to_string()), Arc::clone(&counts));
        for _ in 0..(EDIT_STALE_THRESHOLD - 1) {
            assert!(!guard.increment(&resolved_link.display().to_string()));
        }
        assert!(guard.increment(&resolved_target.display().to_string()));
        assert_eq!(counts.lock().unwrap().len(), 1);
    }

    /// Edge case: a deliberately poisoned counts mutex recovers via lock_or_recover
    /// instead of panicking; increment and reset still work and the edit path succeeds.
    #[test]
    fn stale_context_guard_poisoned_counts_mutex_recovers() {
        let counts: Arc<Mutex<HashMap<(String, String), u8>>> =
            Arc::new(Mutex::new(HashMap::new()));
        // Poison the mutex by panicking while holding the guard.
        {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _guard = counts.lock().unwrap();
                panic!("deliberate poison");
            }));
            assert!(result.is_err(), "panic must poison the mutex");
        }
        let mut guard = StaleContextGuard::new(Some("session1".to_string()), Arc::clone(&counts));
        // After poisoning, every lock recovers to a fresh empty map (the mutex
        // stays poisoned permanently), so increments never accumulate and the
        // circuit breaker cannot trip -- the stale-state cost is bounded and
        // benign by design. reset still succeeds.
        assert!(!guard.increment("some/path.rs"));
        assert!(!guard.increment("some/path.rs"));
        guard.reset("some/path.rs");
        let recovered = crate::tools::common::lock_or_recover(&counts, "edit_failure_counts");
        assert!(
            recovered.is_empty(),
            "recovered map stays empty; counters do not accumulate post-poison"
        );
    }
}

/// Error-subtype telemetry contract: every `edit_replace` error metric event
/// must carry a non-null `error_subtype`.
#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod error_subtype_tests {
    use super::*;

    fn test_ctx<'a>(
        cache: &'a aptu_coder_core::cache::AnalysisCache,
        counts: &'a std::sync::Arc<
            std::sync::Mutex<std::collections::HashMap<(String, String), u8>>,
        >,
        locks: &'a crate::tools::FileEditLockRegistry,
        tx: &'a crate::metrics::MetricsSender,
    ) -> EditHandlerContext<'a> {
        EditHandlerContext {
            sid: Some("test-session".to_string()),
            seq: 1,
            cache,
            metrics_tx: tx,
            edit_failure_counts: counts,
            file_edit_locks: locks,
            client_cwd: None,
        }
    }

    #[tokio::test]
    async fn edit_replace_error_event_carries_non_null_subtype() {
        // Arrange: target a directory so the handler fails path validation.
        let dir = tempfile::TempDir::new().unwrap();
        let cache = aptu_coder_core::cache::AnalysisCache::new(4);
        let counts = std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
        let locks: crate::tools::FileEditLockRegistry =
            std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
        let (tx, mut rx) = tokio::sync::mpsc::channel(crate::metrics::METRICS_CHANNEL_CAPACITY);
        let tx = crate::metrics::MetricsSender(tx);
        let ctx = test_ctx(&cache, &counts, &locks, &tx);
        let params: EditReplaceParams = serde_json::from_value(serde_json::json!({
            "path": dir.path().to_str().unwrap(),
            "old_text": "a",
            "new_text": "b",
        }))
        .unwrap();
        let span = tracing::Span::none();

        // Act
        let result = edit_replace(params, ctx, &span, std::time::Instant::now())
            .await
            .unwrap();

        // Assert: error result plus a metric event with non-null subtype.
        assert!(result.is_error.is_some_and(|e| e));
        let event = rx.try_recv().unwrap();
        assert_eq!(event.result, "error");
        assert!(event.error_subtype.is_some(), "subtype must be non-null");
    }
}
