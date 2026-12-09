// SPDX-FileCopyrightText: 2026 aptu-coder contributors
// SPDX-License-Identifier: Apache-2.0

mod common;

use common::call_tool_raw;

fn write_temp_sample(rel_path: &str, content: &str) -> (tempfile::TempDir, String) {
    let temp_dir = tempfile::TempDir::new().expect("should create temp dir outside cwd");
    let file_path = temp_dir.path().join(rel_path);
    if let Some(parent) = file_path.parent() {
        std::fs::create_dir_all(parent).expect("should create parent dir");
    }
    std::fs::write(&file_path, content).expect("should write sample file");
    let working_dir = temp_dir
        .path()
        .to_str()
        .expect("temp dir path is valid UTF-8")
        .to_string();
    (temp_dir, working_dir)
}

async fn assert_missing_path_reports_base_dir(tool: &str, missing_path: &str) {
    let cwd = std::env::current_dir().expect("should get cwd");
    let expected_base = std::fs::canonicalize(&cwd)
        .unwrap_or(cwd)
        .display()
        .to_string();

    let resp = call_tool_raw(tool, serde_json::json!({ "path": missing_path })).await;

    assert!(
        resp["result"]["isError"].as_bool().unwrap_or(false),
        "expected error but got success: {resp}"
    );
    let msg = resp["result"]["content"][0]["text"]
        .as_str()
        .expect("should have error text");
    assert!(
        msg.starts_with("path not found"),
        "expected 'path not found' prefix, got: {msg}"
    );
    assert!(
        msg.contains(&expected_base),
        "expected tried base directory '{expected_base}' in error message, got: {msg}"
    );
}

/// analyze_file resolves a relative path inside an explicit working_dir outside server CWD.
#[tokio::test]
async fn analyze_file_working_dir_resolves_relative_path_outside_cwd() {
    // Arrange
    let (_temp_dir, working_dir) = write_temp_sample(
        "src/sample.rs",
        "fn greet(name: &str) -> String {\n    format!(\"hello {name}\")\n}\n",
    );

    // Act
    let resp = call_tool_raw(
        "analyze_file",
        serde_json::json!({
            "path": "src/sample.rs",
            "working_dir": working_dir
        }),
    )
    .await;

    // Assert
    assert!(
        !resp["result"]["isError"].as_bool().unwrap_or(false),
        "expected success but got error: {resp}"
    );
    let text = resp["result"]["content"][0]["text"]
        .as_str()
        .expect("should have text content");
    assert!(
        text.contains("FILE: src/sample.rs"),
        "expected FILE header with caller-supplied relative path, got: {text}"
    );
    assert!(
        text.contains("greet"),
        "expected analyzed function 'greet' in output, got: {text}"
    );
}

/// analyze_file reports the tried base directory when working_dir is unset and path is missing.
#[tokio::test]
async fn analyze_file_missing_path_without_working_dir_reports_base_dir() {
    assert_missing_path_reports_base_dir(
        "analyze_file",
        "nonexistent_analyze_file_working_dir_test.rs",
    )
    .await;
}

/// analyze_module resolves a relative path inside an explicit working_dir outside server CWD.
#[tokio::test]
async fn analyze_module_working_dir_resolves_relative_path_outside_cwd() {
    // Arrange
    let (_temp_dir, working_dir) =
        write_temp_sample("src/sample.rs", "use std::fmt;\n\nfn greet() {}\n");

    // Act
    let resp = call_tool_raw(
        "analyze_module",
        serde_json::json!({
            "path": "src/sample.rs",
            "working_dir": working_dir
        }),
    )
    .await;

    // Assert
    assert!(
        !resp["result"]["isError"].as_bool().unwrap_or(false),
        "expected success but got error: {resp}"
    );
    let text = resp["result"]["content"][0]["text"]
        .as_str()
        .expect("should have text content");
    assert!(
        text.contains("sample.rs"),
        "expected module file name 'sample.rs' in output, got: {text}"
    );
    assert!(
        text.contains("greet"),
        "expected function 'greet' in module output, got: {text}"
    );
}

/// analyze_module reports the tried base directory when working_dir is unset and path is missing.
#[tokio::test]
async fn analyze_module_missing_path_without_working_dir_reports_base_dir() {
    assert_missing_path_reports_base_dir(
        "analyze_module",
        "nonexistent_analyze_module_working_dir_test.rs",
    )
    .await;
}

/// analyze_file suggests did-you-mean candidates when a guessed relative path
/// misses but a basename match exists under the working_dir.
#[tokio::test]
async fn analyze_file_suggests_did_you_mean_on_path_not_found() {
    // Arrange
    let (temp_dir, working_dir) = write_temp_sample("src/target.rs", "fn greet() {}\n");

    // Act: request a wrong relative path whose basename matches
    let resp = call_tool_raw(
        "analyze_file",
        serde_json::json!({
            "path": "src/typo/target.rs",
            "working_dir": working_dir
        }),
    )
    .await;

    // Assert
    assert!(
        resp["result"]["isError"].as_bool().unwrap_or(false),
        "expected error but got success: {resp}"
    );
    let msg = resp["result"]["content"][0]["text"]
        .as_str()
        .expect("should have error text");
    assert!(
        msg.starts_with("path not found"),
        "expected 'path not found' prefix, got: {msg}"
    );
    assert!(
        msg.contains("Did you mean:"),
        "expected 'Did you mean:' line in error message, got: {msg}"
    );
    let expected = std::fs::canonicalize(temp_dir.path().join("src/target.rs"))
        .expect("should canonicalize candidate");
    assert!(
        msg.contains(&expected.display().to_string()),
        "expected absolute candidate '{}' in error message, got: {msg}",
        expected.display()
    );
    drop(temp_dir);
}
