# AGENTS.md

## Project structure

Rust workspace with two crates:

- core library -- parsing, analysis, formatting, graph, pagination, types
- server crate -- MCP server, tool handlers, logging, metrics

MCP tool surface and parameter schemas are documented by the tools themselves; do not duplicate them here. Tool handler logic lives in the server crate's `src/tools/<tool>.rs`. Path validation lives in `src/validation.rs`; shell detection in `src/shell.rs`; exec output filtering (built-in rules, project-local `filters.toml`, `schema_version` enforcement) in `src/filters.rs`. Read the relevant handler or module before touching those subsystems.
Rust edition 2024, async with tokio, latest MCP protocol via `rmcp`. Supported languages are listed in the core library's `lang.rs`.
All CI jobs run on `ubuntu-26.04-arm` (ARM64).

## Commands

```
cargo build
cargo test
cargo clippy -- -D warnings
cargo fmt --check
cargo deny check advisories licenses
cargo bench
```

Workspace lints enforced in CI (deny): undocumented_unsafe_blocks, unwrap_used, expect_used. Both unwrap_used and expect_used have test-code exemptions via cfg_attr in each crate's lib.rs.
Dependency freshness: new Cargo.lock entries must be >=7 days old; bypass with SKIP_PACKAGE_AGE_CHECK=true.

## API & compatibility policy

Do not rely on training data for `rmcp`, `schemars`, or `thiserror` APIs. The server crate's `src/lib.rs` is shim-only (MCP wiring, `#[tool(...)]` decorators, thin forwarding calls); handler logic lives in `src/tools/<tool>.rs`.
Keep the parameter surface strict: the tool schema is the contract -- no legacy fields, no silently ignored inputs, no deprecation windows. Breaking changes ship directly (alpha software).
Do not reference host-specific tools, clients, or environment variables in tool descriptions or server instructions.

## Observability

Two parallel telemetry channels; neither blocks tool execution.

- **JSONL (always-on):** daily-rotated files under `$XDG_DATA_HOME`; 30-day retention.
- **OpenTelemetry (opt-in):** set `OTEL_EXPORTER_OTLP_ENDPOINT` to enable OTLP/HTTP export; noop providers when unset. W3C Trace Context extracted from MCP `_meta` so tool spans appear as children in the calling agent's distributed trace.

Schema, jq analysis recipes, and `scripts/mcp-metrics.py` usage live in [docs/METRICS.md](docs/METRICS.md).

## Integration tests

Integration tests for the server crate live in its `tests/` directory. A shared MCP harness in `tests/common/mod.rs` provides `make_test_analyzer()` and `call_tool_raw(tool_name, params)` -- use these in new integration tests rather than duplicating the server setup.

## rmcp footguns

Patterns contributors consistently get wrong:

- Use `ContentBlock`, not `Content` or `RawContent`
- Every `#[tool(...)]` requires `output_schema = schema_for_type::<T>()` and `title = "..."`. Sole exception: `exec_command` declares no output schema because its `structuredContent` is conditional (attached only when metadata adds information the text block lacks); MCP forbids omitting `structuredContent` from a result when the tool declares an output schema, and spec-compliant clients (pi) reject such results.
- Tool methods take `_context: RequestContext<RoleServer>` as second parameter
- `#[tool_router]` goes on `impl CodeAnalyzer`; `#[tool_handler]` goes on `impl ServerHandler for CodeAnalyzer` -- they are separate impls
- Apply `.with_meta(Some(no_cache_meta()))` on every `CallToolResult::success(...)` response

## Adding a language

Follow an existing handler in the core library's `languages/` module. The extension map is in its `lang.rs`; the `LanguageInfo` registry with queries is in `languages/mod.rs`.

## Releases & CI

- Cut releases via a version-bump PR merged to `main`, then a GPG-signed annotated tag (`git tag -s vX.Y.Z`) pushed to trigger the release workflow; never `gh release create`
- The release pipeline is draft-first (required by owner-enforced immutable releases): create draft → upload all assets to the draft → publish last. Assets and the tag lock permanently at publish; never delete and re-create a release tag — cut `X.Y.Z+1` instead. See CONTRIBUTING.md "Releasing" for the full validated methodology
- Never revert `release.yml` `update-homebrew` to full formula regeneration; it must update URLs and SHA256s in-place so that structural changes in the Homebrew tap formula survive releases
- `README.md` links must be absolute (based on the repository's GitHub URL), never relative, so they resolve on crates.io, docs.rs, and other mirrors

## Do not

- Add dependencies without justification in the PR description
- Use `unsafe` code without a `// SAFETY:` comment (enforced by `clippy::undocumented_unsafe_blocks = "deny"`)
- Implement features not specified in the assigned issue
- Modify files outside the scope of the assigned issue
- Assume any API exists based on training data; verify against installed crate versions
- Embed metrics analysis recipes in this file; [docs/METRICS.md](docs/METRICS.md) is the single source
