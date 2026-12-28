# render-offload and its worker

Two Python scripts that run heavy jobs on a second computer over Computer Link.

| File | Runs on | Installed as |
| --- | --- | --- |
| `render-offload` | the computer you work on | `~/.local/bin/render-offload` |
| `render-worker.py` | the worker (Windows, Linux or macOS) | `~/.local/bin/render-worker.py` on the worker; the copy to deploy is kept in `~/.local/share/render-offload/` |

`render-link pool` and Render Link's `pool_*` MCP tools use the same worker, so
both must be the version in this folder. Computer Link (`cl`) provides the
underlying LAN/Tailscale transport (`cl run`, `cl send`, `cl get`, `cl sync`).

## Add a Mac to a Computer Link pool

On the Mac, from this checkout, install the worker when it is idle:

```sh
mkdir -p ~/.local/bin
install -m 755 scripts/render-offload/render-worker.py ~/.local/bin/render-worker.py
python3 ~/.local/bin/render-worker.py status
```

On the submitting computer, verify that `cl run <device> 'python3 ~/.local/bin/render-worker.py status'`
works without prompting. Save the Mac username in Computer Link's Terminal if
the accounts differ. In `~/.config/render-link/pool.json`, keep the existing
workers and add an entry like the following to `workers`, substituting the
Mac's device name. If that file does not exist, start from `cl pool config --json`
to preserve imported workers. Remove the Mac from `excluded`.

```json
{"name":"my-mac","device":"my-mac","os":"macos","cpu_slots":1,"gpu_slots":1,"uses_worker_script":true,"enabled":true}
```

Check `cl pool status` and test with `cl pool run --target my-mac -- blender --version`.
On the submitting computer, `cl pool config --exclude my-mac` and
`--include my-mac` only affect that scheduler.

## Participation and upgrades

On the worker itself, turn off **This computer → Compute pool** or run
`cl pool participation off`. Leave the computer awake until
`cl pool participation` reports `enabled`, `finishing` and
`worker_update_required` all false. Waiting jobs fail without starting.
Current jobs finish, and their logs and results remain available while off.
Use `cl pool participation on` to resume. This setting is independent of
hosting, the worker script, and the scheduler's list of workers.

Upgrade the launcher, CLI and host on each worker and update the submitting
clients. When **Update pool worker** appears, allow old running and queued
jobs to finish first. The button backs up the installed script beside it as
`render-worker.py.<id>.bak` and installs the bundled version. The launcher
does not install a missing worker. For a manual install, use the command
above or copy the script into `%USERPROFILE%\.local\bin` on Windows.
Verify `render-worker.py status` reports `pool_enabled` using `python3`
or `py -3`. Update the Linux `render-offload` controller and deployment
template too, especially before using `deploy-worker` again.

An older scheduler can still try an off worker. The updated worker refuses
even an old job spec. Previously started supervisors, old or rolled-back
workers, and older clients running a raw shell command without a worker
cannot enforce a new setting. Keep those clients idle during upgrades.
The switch only controls pool work. Ordinary SSH and `cl run` still work.

## Install or update

```sh
scripts/render-offload/install.sh            # this computer only
render-offload deploy-worker                 # then the worker
```

`install.sh` keeps the previous local worker as `render-worker.py.bak`.
`deploy-worker` refuses while the worker has running or queued jobs (`--force`
overrides), keeps the copy it replaces as `render-worker.py.bak` on the worker,
and `render-offload deploy-worker --rollback` puts that copy back.

Machine names, addresses and paths are not in these scripts. They come from
`~/.config/render-offload/workers.json` and, optionally, the environment
variables `RENDER_OFFLOAD_MOUNT` (shared drive mount point) and
`RENDER_OFFLOAD_RUBICON_DIR` (Rubicon checkout).

Test the worker with `python3 scripts/render-offload/test_render_worker.py`
(`py -3` on Windows). It uses a temporary home folder. `cargo test` runs it too.

How jobs, folders and run records work is described in
[`docs/design.md`](../../docs/design.md) under "Compute pool jobs".
