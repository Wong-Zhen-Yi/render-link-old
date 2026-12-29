# Render Link

Multi-machine render offload, compute pool scheduler, RAM/VRAM load guard, MCP server, and desktop monitor across **Linux, Windows, and macOS**.

Extracted from [Computer Link](https://github.com/Wong-Zhen-Yi/computer-link) so remote desktop & file transport stay focused while heavy render/bake/Unreal/build scheduling lives in its own dedicated app. Render Link uses Computer Link (`cl run`, `cl send`, `cl get`, `cl sync`, `cl devices`) as its LAN/Tailscale transport layer.

## Features

- **Desktop Monitor (`rl` / `render-link` / `rl gui`):** standalone `eframe`/`egui` app showing pool-wide load-guard status, active/queued/recent jobs with live logs and cancel controls, per-computer participation switches, detected non-pool heavy processes, and a bounded-memory browser for rendered images, 3D models, videos, and audio.
- **System tray (`rl tray`):** start with just the tray icon. Its menu shows whether this computer is accepting or finishing work. Choose **Open Render Link**, **Join compute pool** or **Leave compute pool**, or **Quit Render Link**. On Windows, right-click for the menu or double-click to open the monitor.
- **Agent-Friendly CLI (`rl` / `render-link`):**
  - `rl status [--json]` — machines, RAM, GPU/VRAM, load-guard state, locks, shared mount, active jobs.
  - `rl workloads [--json]` — job kinds, simple/heavy tier, examples, simple-job limits, and initial RAM and VRAM estimates.
  - `rl run` / `rl submit` / `rl wait <run_id> --json` / `rl jobs --json` / `rl logs <run_id>` / `rl cancel <run_id>` / `rl watch --json` / `rl config` / `rl participation [on|off|simple|all] [--scope all|simple]`.
  - `rl map` / `rl pipeline` — parallel work-stealing fan-out and DAG pipelines.
  - `render-link pool <subcommand>` also remains supported as a backwards-compatible alias.
  - Lock-lane scheduling (`auto`, `cpu`, `gpu`, `none`), RAM/VRAM reservations (`--reserve-ram-mib`, `--reserve-vram-mib`, `--whole-gpu`), per-job memory limits (`systemd-run` `MemoryMax` on Linux, Job Object limits on Windows), and single-machine Blender delegation.
- **Standalone Load Guard (`render-link guard`):** background RAM/VRAM monitor that holds new jobs and pauses/resumes pool-started jobs under memory pressure, serving read-only snapshots on `GET /guard` (default port `47825`).
- **Coding-Agent MCP Server (`render-link mcp`):** JSON-RPC 2.0 stdio server exposing `pool_status`, `pool_workloads`, `pool_joins`, `pool_watch`, `pool_run`, `pool_submit`, `pool_jobs`, `pool_logs`, `pool_wait`, `pool_cancel`, `pool_map`, and `pool_pipeline`.
- **Worker Scripts (`scripts/render-offload/`):** cross-platform Python worker (`render-worker.py`) and `render-offload` CLI wrapper.

## Terminal quick start

Like Computer Link, Render Link accepts a computer name followed by a command. Use `local` for this computer, a target from `rl devices` for a specific worker, or `auto` to let the scheduler choose. Put Render Link options before the target. Arguments after the program name belong to that program.

```sh
rl devices
rl health
rl config --check
rl run local ffmpeg -version
rl run --via lan room-pc blender --version
rl submit --job preview --sync-in ./scene auto blender -b {in}/scene.blend -f 1
rl history preview
```

`rl run` returns the program's exit code. `rl submit` returns a run ID for `rl logs`, `rl wait` and `rl cancel`. The original `rl run --target local -- ffmpeg -version` and `rl submit -- COMMAND` forms still work. Render Link passes an executable and arguments to the worker. For shell syntax, invoke a shell explicitly, for example `rl run local sh -c 'echo hello'` on Unix.

Use `rl devices --json` for the pool inventory and `rl status` for detailed resource readings. `rl health [--port PORT]` checks the local installation and queries the local and enabled peer guards. `rl config --check` validates the configuration without saving changes. `rl history [QUERY]` searches the latest 100 locally recorded jobs without contacting workers. Use `rl jobs` for a live pool-wide list. Each command also accepts `--json`.

## Choosing and queuing workloads

Use `rl workloads` to choose a profile for `run`, `submit`, or `map`. Pass `--kind` for scripts whose executable hides what they do. Add `--dry-run` to inspect planned resources before launching. See the [Alpha Inferium guide](docs/alpha-inferium.md) for Bob, rigging, Unreal, voice and audio jobs and a [runnable check pipeline](examples/alpha-inferium-checks.json).

Pin a batch with `rl map --target local` or `--target WORKER` when only one computer has the project or model. A specific target overrides `--split`, including in pipeline tasks. Each chunk needs its own output names. Use `--target auto --split` only when the inputs and tools work on all participating machines.

Set `--wait` for queueing and `--timeout` for execution, both in seconds. A waiting job that cannot fit yields to eligible jobs. A command that keeps running can occupy its slot until it finishes, times out or is canceled. Update the CLI and the [worker script](scripts/render-offload/README.md) on participating computers to use the queue changes.

## Pool join notifications

Run the updated guard on participating computers and reconnect each agent's Render Link MCP server. On a receiving computer, the guard and MCP servers share one background survey. The guard keeps recording joins while agents are disconnected. **Connections** shows the latest join for one minute.

The first survey establishes a quiet baseline. Render Link checks configured peers' guards on port 47825 about every 10 seconds and refreshes Computer Link's list of online hosts about once a minute. A new computer must report that its pool switch is on. An off/on cycle counts as a rejoin. A missed response alone does not. Disabled workers and excluded devices are skipped. Discovery never adds workers or changes permissions. A join with `configured: false` means the computer still needs a local worker entry before it can receive jobs from here. For workers without a guard, participation is checked when an agent calls `pool_status`.

- Initialized MCP sessions receive a `notifications/message` notice with `data.event` set to `pool_joined`. Clients can filter these with `logging/setLevel`. A notice may appear only in a client log and cannot wake a closed agent.
- `pool_status` includes the three most recent joins and a `join_cursor`. Call `pool_joins` with `{}` to read up to 32 events retained on this computer, including after a restart.
- For a reliable agent response, call `pool_joins` with e.g. `{"after": 12, "timeout_seconds": 120}`, replacing 12 with the last cursor. Save the returned `cursor` for the next call. An empty `joins` array means no new events arrived. If `history_gap` is true, refresh `pool_status`. Each agent can follow events independently.

## Desktop and tray

The monitor opens on **Connections**. Search the sidebar for a computer, or select it on the graph. The details panel shows the selected computer’s memory, GPU and current jobs. Use the panel buttons in the header to make more room for the graph or timeline. Narrow windows collapse the sidebar to icons and show details below the graph. Link times measure guard requests, including address lookup. A missing response means guard data is unavailable.

Use the switch on a computer’s card to let it accept pool jobs or take it out of the pool. Switching off lets running work finish and blocks queued and new jobs. The guard and Computer Link stay available so you can switch the computer back on. The header and tray switches control this computer only.

Remote switches appear when a configured computer’s guard reports its participation setting. They use Computer Link SSH access to run `rl participation on` or `off` from the remote account’s `.local/bin` directory. The monitor checks the setting again through the guard after each change.

- **Frames** groups numbered image files by job, output folder, prefix, and extension. Select a frame or follow the newest file. Gaps indicate numbers absent from the scan. The monitor indexes up to 512 recent outputs on this computer, including retrieved remote results.
- **Timeline** compares queue and execution intervals across computers. Select a job to open its details. Records without enough timing data remain available in **Jobs**, alongside logs, cancellation controls, and the output browser.
- **Settings** saves the opening view, refresh interval, animation, image previews, and close-to-tray preference on this computer.

From an interactive terminal, `rl` and `rl gui` open the window and return control to the shell. Use `rl gui --foreground` to keep logs attached. `rl restart` closes and reopens the desktop while leaving the guard and jobs running. Use `rl --skip-checks gui`, `rl --skip-checks restart` or `RENDER_LINK_SKIP_CHECKS=1` to skip the startup check without changing saved preferences.

By default, closing the monitor leaves the tray running and stops remote polling. Run `rl gui` again to reopen the same monitor. **Quit Render Link** exits the desktop app. The separate load guard, saved participation setting, and detached jobs are unaffected.

The tray uses the Windows notification area, macOS menu bar, or a Linux StatusNotifierItem host. If a tray is unavailable, the monitor opens as a regular window and closing it exits the app. To start the tray at sign-in, add `render-link tray` to your desktop’s startup applications.

## Software updates

Run `rl update --check` to check for a signed release or `rl update` to install it without opening a window. The terminal installer exits with an error if the local pool is busy. Use the desktop to wait for an idle period automatically.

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
