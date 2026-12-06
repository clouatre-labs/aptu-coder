// SPDX-FileCopyrightText: 2026 aptu-coder contributors
// SPDX-License-Identifier: Apache-2.0
//! Integration tests: `edit_overwrite` emits an error metric event when path
//! validation fails (both with and without `working_dir`).
//!
//! `edit_overwrite` validates with `require_exists=false`, so a missing file is
//! a legitimate new-file write; the `path_not_found` failure is produced by a
//! parent directory that does not exist.

mod common;

use serde_json::json;

/// Drain the one-time `schema_surface` event so later events belong to the
/// tool call under test.
fn drain_schema_surface(metrics_rx: &mut tokio::sync::mpsc::Receiver<aptu_coder::MetricEvent>) {
    while let Ok(event) = metrics_rx.try_recv() {
        assert_eq!(event.tool, "schema_surface");
    }
}

/// Receive the next `edit_overwrite` event with `result == "error"`, skipping
/// unrelated dispatcher events.
async fn recv_error_event(
    metrics_rx: &mut tokio::sync::mpsc::Receiver<aptu_coder::MetricEvent>,
) -> aptu_coder::MetricEvent {
    while let Some(event) = metrics_rx.recv().await {
        if event.tool == "edit_overwrite" && event.result == "error" {
            return event;
        }
    }
    panic!("no edit_overwrite error metric event");
}

#[tokio::test]
async fn edit_overwrite_path_validation_error_with_working_dir_emits_metric() {
    // Arrange
    let (analyzer, mut metrics_rx) = common::make_test_analyzer_with_metrics();
    let tmp = tempfile::TempDir::new_in(std::env::current_dir().unwrap()).unwrap();
    drain_schema_surface(&mut metrics_rx);

    // Act
    let result = common::send_raw_request(
        analyzer,
        "tools/call",
        json!({
            "name": "edit_overwrite",
            "arguments": {
                "path": "no-such-dir/missing.txt",
                "content": "x",
                "working_dir": tmp.path()
            }
        }),
    )
    .await;

    // Assert
    assert_eq!(result["result"]["isError"], true, "{result}");
    let event = recv_error_event(&mut metrics_rx).await;
    assert_eq!(event.error_type.as_deref(), Some("invalid_params"));
    assert_eq!(event.error_subtype.as_deref(), Some("path_not_found"));
    assert!(event.working_dir_used);
    assert_eq!(event.param_path_depth, 2);
}

#[tokio::test]
async fn edit_overwrite_path_validation_error_without_working_dir_emits_metric() {
    // Arrange
    let (analyzer, mut metrics_rx) = common::make_test_analyzer_with_metrics();
    drain_schema_surface(&mut metrics_rx);

    // Act
    let result = common::send_raw_request(
        analyzer,
        "tools/call",
        json!({
            "name": "edit_overwrite",
            "arguments": {
                "path": "no-such-dir/missing.txt",
                "content": "x"
            }
        }),
    )
    .await;

    // Assert
    assert_eq!(result["result"]["isError"], true, "{result}");
    let event = recv_error_event(&mut metrics_rx).await;
    assert_eq!(event.error_type.as_deref(), Some("invalid_params"));
    assert_eq!(event.error_subtype.as_deref(), Some("path_not_found"));
    assert!(!event.working_dir_used);
}
