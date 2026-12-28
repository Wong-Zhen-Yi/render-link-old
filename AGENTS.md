# Repository Guidelines

## Platform Support

Every feature must work on Windows, Linux, and macOS unless the user explicitly narrows the scope. Use platform-specific implementations where needed to provide the same user-facing behavior. Verify each platform and report any verification gaps before calling the feature complete.

## Project Structure

Render Link is a Rust 2024 project extracted from Computer Link's render/compute-pool subsystem.

- `src/lib.rs` — CLI entry point (`gui`, `guard`, `pool`, `map`, `pipeline`, `mcp`)
- `src/pool/` — compute pool scheduler, execution (`exec.rs`), detached job tracking (`jobs.rs`), load guard + HTTP snapshot server (`guard.rs`), DAG pipelines (`dag.rs`), and participation switch (`participation.rs`)
- `src/gui/` — standalone `eframe`/`egui` desktop monitor (`renders.rs`, `pool_control.rs`, `theme.rs`, `widgets.rs`, `task.rs`)
- `src/mcp.rs` — stdio MCP server exposing the `pool_*` tools
- `src/process.rs` — cross-platform process snapshot and active-job registry reader
- `src/util.rs` — cross-platform helpers and Computer Link (`cl`) transport binary discovery
- `scripts/render-offload/` — Python worker (`render-worker.py`), `render-offload` CLI, installer, and tests

## Build and Development

- `bash scripts/check.sh [TEST FILTER]` runs formatting, clippy, and tests with the dev profile.
- `cargo build --release` builds `target/release/render-link`.
- Never run cargo commands in parallel on memory-constrained machines; set `CARGO_BUILD_JOBS=1` when heavy renders or builds are active.

## Coding Conventions

Use rustfmt's four-space indentation, `snake_case` for Rust modules and functions, and `PascalCase` for Rust types. Keep `render-worker.py` compatible with Linux, Windows (`py -3`), and macOS (`python3`).
