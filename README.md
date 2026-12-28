# Render Link

Multi-machine render offload, compute pool scheduler, RAM/VRAM load guard, MCP server, and desktop monitor across **Linux, Windows, and macOS**.

Extracted from [Computer Link](https://github.com/Wong-Zhen-Yi/computer-link) so remote desktop & file transport stay focused while heavy render/bake/Unreal/build scheduling lives in its own dedicated app. Render Link uses Computer Link (`cl run`, `cl send`, `cl get`, `cl sync`, `cl devices`) as its LAN/Tailscale transport layer.

## Features

- **Desktop Monitor (`render-link` / `render-link gui`):** standalone `eframe`/`egui` app showing pool-wide load-guard status, active/queued/recent jobs with live logs and cancel controls, local **Compute pool** participation toggle, detected non-pool heavy processes, and a bounded-memory browser for rendered images, 3D models, and videos.
- **Compute Pool CLI (`render-link pool`, `render-link map`, `render-link pipeline`):**
  - `render-link pool status` — machines, RAM, GPU/VRAM, load-guard state, locks, shared mount, active jobs.
  - `render-link pool run` / `submit` / `wait` / `jobs` / `logs` / `cancel` / `watch` / `config` / `participation`.
  - Lock-lane scheduling (`auto`, `cpu`, `gpu`, `none`), RAM/VRAM reservations (`--reserve-ram-mib`, `--reserve-vram-mib`, `--whole-gpu`), per-job memory limits (`systemd-run` `MemoryMax` on Linux, Job Object limits on Windows), and single-machine Blender delegation.
- **Standalone Load Guard (`render-link guard`):** background RAM/VRAM monitor that holds new jobs and pauses/resumes pool-started jobs under memory pressure, serving read-only snapshots on `GET /guard` (default port `47825`).
- **Coding-Agent MCP Server (`render-link mcp`):** JSON-RPC 2.0 stdio server exposing `pool_status`, `pool_watch`, `pool_run`, `pool_submit`, `pool_jobs`, `pool_logs`, `pool_wait`, `pool_cancel`, `pool_map`, and `pool_pipeline`.
- **Worker Scripts (`scripts/render-offload/`):** cross-platform Python worker (`render-worker.py`) and `render-offload` CLI wrapper.

## Compatibility

Render Link reads `~/.config/render-link/pool.json` and falls back seamlessly to `~/.config/computer-link/pool.json` and `~/.config/render-offload/workers.json`. It shares the `~/.local/share/Alterra/` lock, guard-state, and participation files with `render-worker.py` and also reads existing `~/.cache/computer-link/` job records so active jobs are never interrupted during transition.

## Build & Check

```bash
bash scripts/check.sh          # cargo fmt --check, clippy, and all tests
cargo build --release          # builds target/release/render-link
```

## License

Dual-licensed under MIT or Apache-2.0 (`LICENSE-MIT`, `LICENSE-APACHE`).
