# Render Link Design

Render Link is a standalone app that owns multi-machine render offload, compute-pool job scheduling, the RAM/VRAM load guard, the desktop monitor, built-in Tailscale + OpenSSH transport, and the `pool_*` MCP server.

## Built-in Transport

- **Peer discovery (`src/transport.rs`):** discovers peers directly via `tailscale status --json`, with optional per-worker `host`, `user`, and `ssh_port` overrides in `pool.json` and full support for `~/.ssh/config`.
- **Command execution & file sync:** runs remote commands over OpenSSH (`ssh`) and streams POSIX ustar/PAX tar archives over `ssh` for file uploads (`send_files`) and directory sync (`sync_push` / `sync_pull`) across Linux, Windows, and macOS.

## State and Storage

- Config: `~/.config/render-link/pool.json` (fallback: `~/.config/render-offload/workers.json`).
- Shared lock, participation, and load-guard state: `~/.local/share/Alterra/` (`pool-participation.json`, `pool-launch.lock`, `pool-running.lock`, `guard-state.json`, `guard-events.jsonl`, `active-jobs/`, `waiting-jobs/`, `cpu.lock`, `gpu.lock`, `heavy.lock`).
- Job caches: `~/.cache/render-link/pool-submits/`, `~/.cache/render-link/pool-runs/`, and `~/.cache/render-link/pool-joins.json`.
- Remote staging root: `~/rl-renders` by default (configurable via `remote_staging_root`).
- Load-guard network endpoint: `render-link guard` listens on TCP port `47825` (configurable) serving `GET /guard` with the current `GuardSnapshot` JSON. Remote probes fall back to `ssh <device> ... render-worker.py status` when the guard port is not running.
