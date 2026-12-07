// SPDX-FileCopyrightText: 2026 aptu-coder contributors
// SPDX-License-Identifier: Apache-2.0
//! Integration tests: the MCP request `_meta["agent-working-dir"]` key is
//! honored as the base for relative paths when `working_dir` is unset.
//!
//! Precedence: explicit `working_dir` > `_meta` key > server process CWD.
//! Invalid `_meta` values (relative, missing, file, non-string) are ignored
//! and behave exactly like an absent key.

mod common;

use common::{call_tool_raw_with_meta, make_test_analyzer_with_metrics, send_raw_request};
use serde_json::json;

/// Create a temp dir (outside the crate CWD) containing one Rust file and
/// return `(guard, canonical path)`.
fn make_dir_with_sample(rel_path: &str) -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let file = dir.path().join(rel_path);
    if let Some(parent) = file.parent() {
        std::fs::create_dir_all(parent).expect("parent dir");
    }
    std::fs::write(&file, "fn greet() {}\n").expect("write sample");
    let canon = std::fs::canonicalize(dir.path()).expect("canonical");
    (dir, canon)
}

fn text_of(resp: &serde_json::Value) -> String {
    resp["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

fn cwd_meta(dir: &std::path::Path) -> serde_json::Value {
    json!({ "agent-working-dir": dir })
}

async fn recv_edit_overwrite_ok(
    rx: &mut tokio::sync::mpsc::Receiver<aptu_coder::MetricEvent>,
) -> aptu_coder::MetricEvent {
    while let Some(event) = rx.recv().await {
        if event.tool == "edit_overwrite" && event.result == "ok" {
            return event;
        }
    }
    panic!("no edit_overwrite ok metric event");
}

/// analyze_file resolves a relative path that exists only under the _meta dir.
#[tokio::test]
async fn analyze_file_with_meta_cwd_resolves_relative_path() {
    // Arrange
    let (_guard, base) = make_dir_with_sample("src/sample.rs");

    // Act
    let resp = call_tool_raw_with_meta(
        "analyze_file",
        json!({ "path": "src/sample.rs" }),
        cwd_meta(&base),
    )
    .await;

    // Assert
    assert_ne!(resp["result"]["isError"], true, "{resp}");
    let text = text_of(&resp);
    assert!(
        text.contains("greet"),
        "expected analyzed content, got: {text}"
    );
}

/// edit_overwrite writes the file under the _meta dir.
#[tokio::test]
async fn edit_overwrite_with_meta_cwd_writes_under_dir() {
    // Arrange
    let (_guard, base) = make_dir_with_sample("placeholder.rs");

    // Act
    let resp = call_tool_raw_with_meta(
        "edit_overwrite",
        json!({ "path": "new.txt", "content": "hello meta" }),
        cwd_meta(&base),
    )
    .await;

    // Assert
    assert_ne!(resp["result"]["isError"], true, "{resp}");
    let written =
        std::fs::read_to_string(base.join("new.txt")).expect("file written under _meta dir");
    assert_eq!(written, "hello meta");
}

/// exec_command runs with the _meta dir as its working directory.
#[tokio::test]
async fn exec_command_with_meta_cwd_runs_in_dir() {
    // Arrange
    let (_guard, base) = make_dir_with_sample("placeholder.rs");

    // Act
    let resp =
        call_tool_raw_with_meta("exec_command", json!({ "command": "pwd" }), cwd_meta(&base)).await;

    // Assert
    assert_ne!(resp["result"]["isError"], true, "{resp}");
    let text = text_of(&resp);
    assert!(
        text.contains(&base.display().to_string()),
        "expected pwd to print {}, got: {text}",
        base.display()
    );
}

/// Explicit working_dir wins over a conflicting _meta value (analyze_file and edit_overwrite).
#[tokio::test]
async fn explicit_working_dir_takes_precedence_over_meta_cwd() {
    // Arrange
    let (_meta_guard, meta_base) = make_dir_with_sample("only_in_meta.rs");
    let (_wd_guard, wd_base) = make_dir_with_sample("only_in_wd.rs");

    // Act: analyze_file
    let resp = call_tool_raw_with_meta(
        "analyze_file",
        json!({ "path": "only_in_wd.rs", "working_dir": wd_base }),
        cwd_meta(&meta_base),
    )
    .await;

    // Assert
    assert_ne!(resp["result"]["isError"], true, "{resp}");

    // Act: edit_overwrite
    let resp = call_tool_raw_with_meta(
        "edit_overwrite",
        json!({ "path": "from_wd.txt", "content": "wd", "working_dir": wd_base }),
        cwd_meta(&meta_base),
    )
    .await;

    // Assert
    assert_ne!(resp["result"]["isError"], true, "{resp}");
    assert!(
        wd_base.join("from_wd.txt").exists(),
        "file must land under explicit working_dir"
    );
    assert!(
        !meta_base.join("from_wd.txt").exists(),
        "file must not land under _meta dir"
    );
}

/// Invalid or absent _meta values behave exactly like today: path_not_found naming
/// the process CWD as the tried base directory.
#[tokio::test]
async fn invalid_meta_cwd_is_ignored_and_reports_process_cwd_base() {
    // Arrange
    let (_guard, base) = make_dir_with_sample("src/sample.rs");
    let cwd = std::fs::canonicalize(std::env::current_dir().unwrap()).unwrap();
    let cases = [
        None,
        Some(json!({ "agent-working-dir": "relative/path" })),
        Some(json!({ "agent-working-dir": base.join("missing") })),
        Some(json!({ "agent-working-dir": base.join("src/sample.rs") })),
        Some(json!({ "agent-working-dir": 42 })),
    ];

    // Act + Assert
    for meta in cases {
        let resp = match meta {
            Some(m) => {
                call_tool_raw_with_meta("analyze_file", json!({ "path": "src/sample.rs" }), m).await
            }
            None => {
                send_raw_request(
                    common::make_test_analyzer(),
                    "tools/call",
                    json!({ "name": "analyze_file", "arguments": { "path": "src/sample.rs" } }),
                )
                .await
            }
        };
        assert_eq!(resp["result"]["isError"], true, "expected error: {resp}");
        let text = text_of(&resp);
        assert!(text.starts_with("path not found"), "got: {text}");
        assert!(
            text.contains(&format!("tried base directory: {}", cwd.display())),
            "expected process cwd as tried base, got: {text}"
        );
    }
}

/// edit_replace and edit_overwrite with `working_dir` unset report the tried
/// base directory and the `working_dir` hint on a missing relative path: the
/// process CWD without _meta, the _meta directory when it is valid (#1878).
#[tokio::test]
async fn edit_tools_unset_working_dir_missing_path_report_base_dir_hint() {
    // Arrange
    let (_guard, base) = make_dir_with_sample("placeholder.rs");
    let cwd = std::fs::canonicalize(std::env::current_dir().unwrap()).unwrap();
    let missing = "missing_dir/nonexistent.rs";

    // Act + Assert
    for tool in ["edit_replace", "edit_overwrite"] {
        let args = match tool {
            "edit_replace" => json!({ "path": missing, "old_text": "a", "new_text": "b" }),
            _ => json!({ "path": missing, "content": "x" }),
        };

        let without_meta = send_raw_request(
            common::make_test_analyzer(),
            "tools/call",
            json!({ "name": tool, "arguments": args }),
        )
        .await;
        let text = text_of(&without_meta);
        assert!(
            text.starts_with("path not found"),
            "{tool} without _meta, got: {text}"
        );
        assert!(
            text.contains(&format!("tried base directory: {}", cwd.display())),
            "{tool} without _meta must name process cwd, got: {text}"
        );
        assert!(
            text.contains("pass working_dir or an absolute path"),
            "{tool} without _meta must include hint, got: {text}"
        );

        let with_meta = call_tool_raw_with_meta(tool, args, cwd_meta(&base)).await;
        let text = text_of(&with_meta);
        assert!(
            text.starts_with("path not found"),
            "{tool} with _meta, got: {text}"
        );
        assert!(
            text.contains(&format!("tried base directory: {}", base.display())),
            "{tool} with _meta must name the _meta directory, got: {text}"
        );
    }
}

/// edit_overwrite metrics carry `client_cwd_used: true` when _meta was used and
/// omit it (false) otherwise.
#[tokio::test]
async fn edit_overwrite_metric_records_client_cwd_used() {
    // Arrange
    let (_guard, base) = make_dir_with_sample("placeholder.rs");

    // Act: with _meta
    let (analyzer, mut rx) = make_test_analyzer_with_metrics();
    let resp = send_raw_request(
        analyzer,
        "tools/call",
        json!({
            "name": "edit_overwrite",
            "arguments": { "path": "a.txt", "content": "a" },
            "_meta": cwd_meta(&base)
        }),
    )
    .await;
    assert_ne!(resp["result"]["isError"], true, "{resp}");
    let event = recv_edit_overwrite_ok(&mut rx).await;

    // Assert
    assert!(
        event.client_cwd_used,
        "expected client_cwd_used=true: {event:?}"
    );
    assert!(!event.working_dir_used);

    // Act: without _meta (absolute path so no file lands in the crate CWD)
    let (analyzer, mut rx) = make_test_analyzer_with_metrics();
    let resp = send_raw_request(
        analyzer,
        "tools/call",
        json!({
            "name": "edit_overwrite",
            "arguments": { "path": base.join("b.txt"), "content": "b" }
        }),
    )
    .await;
    assert_ne!(resp["result"]["isError"], true, "{resp}");
    let event = recv_edit_overwrite_ok(&mut rx).await;

    // Assert
    assert!(
        !event.client_cwd_used,
        "expected client_cwd_used=false: {event:?}"
    );
}
