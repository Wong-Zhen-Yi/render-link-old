# Render Link Design

Render Link owns multi-machine render offload, compute-pool job scheduling, the RAM/VRAM load guard, the desktop Renders monitor, and the `pool_*` MCP server.

## Boundary with Computer Link

- **Computer Link (`cl`)** handles Tailscale/LAN discovery, authenticated desktop sessions, SSH execution (`cl run`), fast LAN file transfers (`cl send`, `cl get`), and folder sync (`cl sync`).
- **Render Link (`render-link`)** delegates remote command execution and input/output transfers to `cl`, while owning all pool scheduling, lock lanes, RAM/VRAM reservations, load-guard enforcement, participation state, rendered-object browsing, and `pool_*` MCP tools.

## State and Migration

- Config: `~/.config/render-link/pool.json` (read fallback: `~/.config/computer-link/pool.json`, then `~/.config/render-offload/workers.json`).
- Shared lock, participation, and load-guard state: `~/.local/share/Alterra/` (`pool-participation.json`, `pool-launch.lock`, `pool-running.lock`, `guard-state.json`, `guard-events.jsonl`, `active-jobs/`, `waiting-jobs/`, `cpu.lock`, `gpu.lock`, `heavy.lock`).
- Job caches: writes to `~/.cache/render-link/pool-submits/` and `~/.cache/render-link/pool-runs/`, while reading legacy `~/.cache/computer-link/` caches too so in-flight jobs remain visible.
- Load-guard network endpoint: `render-link guard` listens on TCP port `47825` (configurable) serving `GET /guard` with the current `GuardSnapshot` JSON. Remote probes fall back to `cl run <device> ... render-worker.py status` when the guard port is not running.
