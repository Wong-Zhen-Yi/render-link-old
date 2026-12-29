# Render Link

Multi-machine render offload, compute pool scheduler, RAM/VRAM load guard, MCP server, and desktop monitor across **Linux, Windows, and macOS**.

Extracted from [Computer Link](https://github.com/Wong-Zhen-Yi/computer-link) so remote desktop & file transport stay focused while heavy render/bake/Unreal/build scheduling lives in its own dedicated app. Render Link uses Computer Link (`cl run`, `cl send`, `cl get`, `cl sync`, `cl devices`) as its LAN/Tailscale transport layer.

## Features

- **Desktop Monitor (`rl` / `render-link` / `rl gui`):** standalone `eframe`/`egui` app showing pool-wide load-guard status, active/queued/recent jobs with live logs and cancel controls, local **Compute pool** participation toggle, detected non-pool heavy processes, and a bounded-memory browser for rendered images, 3D models, and videos.
- **System tray (`rl tray`):** start with just the tray icon. Its menu shows whether this computer is accepting or finishing work. Choose **Open Render Link**, **Join compute pool** or **Leave compute pool**, or **Quit Render Link**. On Windows, right-click for the menu or double-click to open the monitor.
- **Agent-Friendly CLI (`rl` / `render-link`):**
  - `rl status [--json]` — machines, RAM, GPU/VRAM, load-guard state, locks, shared mount, active jobs.
  - `rl run` / `rl submit` / `rl wait <run_id> --json` / `rl jobs --json` / `rl logs <run_id>` / `rl cancel <run_id>` / `rl watch --json` / `rl config` / `rl participation [on|off]`.
  - `rl map` / `rl pipeline` — parallel work-stealing fan-out and DAG pipelines.
  - `render-link pool <subcommand>` also remains supported as a backwards-compatible alias.
  - Lock-lane scheduling (`auto`, `cpu`, `gpu`, `none`), RAM/VRAM reservations (`--reserve-ram-mib`, `--reserve-vram-mib`, `--whole-gpu`), per-job memory limits (`systemd-run` `MemoryMax` on Linux, Job Object limits on Windows), and single-machine Blender delegation.
- **Standalone Load Guard (`render-link guard`):** background RAM/VRAM monitor that holds new jobs and pauses/resumes pool-started jobs under memory pressure, serving read-only snapshots on `GET /guard` (default port `47825`).
- **Coding-Agent MCP Server (`render-link mcp`):** JSON-RPC 2.0 stdio server exposing `pool_status`, `pool_watch`, `pool_run`, `pool_submit`, `pool_jobs`, `pool_logs`, `pool_wait`, `pool_cancel`, `pool_map`, and `pool_pipeline`.
- **Worker Scripts (`scripts/render-offload/`):** cross-platform Python worker (`render-worker.py`) and `render-offload` CLI wrapper.

## Desktop and tray

The monitor opens on **Connections**. Search the sidebar for a computer, or select it on the graph. The details panel shows the selected computer’s memory, GPU and current jobs. Use the panel buttons in the header to make more room for the graph or timeline. Narrow windows collapse the sidebar to icons and show details below the graph. Link times measure guard requests, including address lookup. A missing response means guard data is unavailable.

- **Frames** groups numbered image files by job, output folder, prefix, and extension. Select a frame or follow the newest file. Gaps indicate numbers absent from the scan. The monitor indexes up to 512 recent outputs on this computer, including retrieved remote results.
- **Timeline** compares queue and execution intervals across computers. Select a job to open its details. Records without enough timing data remain available in **Jobs**, alongside logs, cancellation controls, and the output browser.
- **Settings** saves the opening view, refresh interval, animation, image previews, and close-to-tray preference on this computer.

By default, closing the monitor leaves the tray running and stops remote polling. Run `rl gui` again to reopen the same monitor. **Quit Render Link** exits the desktop app. The separate load guard, saved participation setting, and detached jobs are unaffected.

The tray uses the Windows notification area, macOS menu bar, or a Linux StatusNotifierItem host. If a tray is unavailable, the monitor opens as a regular window and closing it exits the app. To start the tray at sign-in, add `render-link tray` to your desktop’s startup applications.

## Software updates

**Settings → Software updates** checks GitHub Releases through the signed-in GitHub CLI. Release builds check on startup and every six hours. Enable automatic installation to apply signed updates when local jobs have finished, or use **Check for updates** and **Install when idle**. See [setup and release signing](docs/updates.md).

## Compatibility

Render Link reads `~/.config/render-link/pool.json` and falls back seamlessly to `~/.config/computer-link/pool.json` and `~/.config/render-offload/workers.json`. It shares the `~/.local/share/Alterra/` lock, guard-state, and participation files with `render-worker.py` and also reads existing `~/.cache/computer-link/` job records so active jobs are never interrupted during transition.

## Build & Check

```bash
bash scripts/check.sh          # cargo fmt --check, clippy, and all tests
cargo build --release          # builds target/release/render-link
```

## License

Dual-licensed under MIT or Apache-2.0 (`LICENSE-MIT`, `LICENSE-APACHE`).
