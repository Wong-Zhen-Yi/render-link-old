#!/usr/bin/env python3
"""Remote compute & render worker executed on Windows, Linux or macOS over Computer Link.

Provides:
  - `status`: JSON host telemetry (CPU, RAM, disk, GPU/VRAM, locks, active jobs, toolchains)
  - `exec <job.json> [--run-id ID]`: acquires lock lane BEFORE clearing out/, sets up
    per-job Cycles GPU hook / Python env, tracks active-job metadata for mobile GUI &
    cancellation, wraps child in a Windows Job Object (zero orphans), streams output
    to stdout + job.log, and records state.
  - `submit <job.json> [--run-id ID]`: launches `exec` completely detached so long jobs
    survive SSH drops and 120s timeouts.
  - `jobs`: lists active and recent runs on this worker.
  - `job-status <run_id>`: returns JSON state for one run.
  - `logs <run_id> [--tail N]`: returns log lines for one run.
  - `cancel <run_id_or_job>`: triggers clean process-tree termination via cancel file.
  - `setup-py-sci [--packages ...]`: creates/updates the pre-warmed scientific Python venv.
  - `prune [--older-than-hours N] [--dry-run] [--force]`: cleans stale staging dirs safely.
"""

from __future__ import annotations

import argparse
import contextlib
import ctypes
import fnmatch
import json
import os
import platform
import shutil
import signal
import socket
import subprocess
import sys
import threading
import time
import uuid
from pathlib import Path


def _configure_utf8_stdio() -> None:
    """Force UTF-8 stdio so non-ASCII child output never crashes on Windows cp1252."""
    for stream in (sys.stdout, sys.stderr):
        try:
            if hasattr(stream, "reconfigure"):
                stream.reconfigure(encoding="utf-8", errors="replace")
        except Exception:
            pass


def _safe_write(stream, text: str) -> bool:
    """Write text to a text stream without ever raising Unicode or pipe errors."""
    try:
        stream.write(text)
        stream.flush()
        return True
    except UnicodeEncodeError:
        try:
            buf = getattr(stream, "buffer", None)
            if buf is not None:
                buf.write(text.encode("utf-8", "replace"))
                buf.flush()
                return True
        except Exception:
            return False
        return False
    except Exception:
        return False


_configure_utf8_stdio()

MIB = 1024 * 1024
HOME = Path.home()
ALTERRA_DIR = HOME / ".local" / "share" / "Alterra"
LOCK_PATH = Path(os.environ.get("ASSET_GALLERY_LOCK") or (ALTERRA_DIR / "heavy.lock"))
HEAVY_SLOT1_PATH = LOCK_PATH.with_name("heavy-1.lock")
GPU_PARALLEL_MIN_VRAM_MIB = 4200
GPU_PARALLEL_MIN_RAM_MIB = 8192
SLOT_FITS_EVERY_S = 2.0
CPU_LOCK_PATH = LOCK_PATH.with_name("cpu-light.lock")
CPU_LIGHT_SLOTS = 2
CPU_LIGHT_MIN_RAM_FOR_PARALLEL_MIB = 8192
ACTIVE_JOBS_DIR = ALTERRA_DIR / "active-jobs"
STAGING_ROOT = HOME / "cl-renders"
SHARED_ROOT = STAGING_ROOT / "_shared"
STATE_ROOT = STAGING_ROOT / "_runs"
# Not named *.json, because every reader of STATE_ROOT treats those as run records.
SETTLED_INDEX = STATE_ROOT / "settled-runs.index"
RUBICON_RUNTIME = STAGING_ROOT / "rubicon-runtime"
PY_SCI_DIR = HOME / ".local" / "share" / "render-offload" / "py-sci"
DEFAULT_SCI_PACKAGES = [
    "numpy",
    "scipy",
    "trimesh",
    "python-fcl",
    "pillow",
]

AUTO_OPTIX_CODE = r"""
import os
import bpy
import sys
from bpy.app.handlers import persistent


def _configure_cycles_prefs():
    if os.environ.get("RENDER_OFFLOAD_CPU") == "1":
        return None
    prefs = bpy.context.preferences.addons.get("cycles")
    if prefs is None:
        return None
    cprefs = prefs.preferences
    backends = ("METAL",) if sys.platform == "darwin" else ("OPTIX", "CUDA")
    for backend in backends:
        try:
            cprefs.compute_device_type = backend
            cprefs.get_devices()
            gpus = [d for d in cprefs.devices if d.type == backend]
            if gpus:
                for d in cprefs.devices:
                    d.use = (d.type == backend)
                return backend
        except Exception:
            continue
    return None


def _enable_cycles_gpu(scene=None):
    if os.environ.get("RENDER_OFFLOAD_CPU") == "1":
        return
    backend = _configure_cycles_prefs()
    if not backend:
        return
    scenes = [scene] if scene is not None else list(bpy.data.scenes)
    for sc in scenes:
        if sc is None:
            continue
        # Set GPU device even if the scene hasn't switched to CYCLES yet so
        # subsequent scripts that switch engine and call bpy.ops.object.bake()
        # immediately inherit the GPU without needing render_pre.
        try:
            sc.cycles.device = "GPU"
        except Exception:
            pass
        if backend == "OPTIX" and hasattr(sc.cycles, "denoiser"):
            try:
                sc.cycles.denoiser = "OPTIX"
            except Exception:
                pass


@persistent
def _render_pre_gpu(scene, *_args):
    _enable_cycles_gpu(scene)


@persistent
def _load_post_gpu(*_args):
    _enable_cycles_gpu()


if _render_pre_gpu not in bpy.app.handlers.render_pre:
    bpy.app.handlers.render_pre.append(_render_pre_gpu)
if _load_post_gpu not in bpy.app.handlers.load_post:
    bpy.app.handlers.load_post.append(_load_post_gpu)
_enable_cycles_gpu()
""".lstrip()


def py_sci_python() -> Path | None:
    cand = (
        PY_SCI_DIR / "Scripts" / "python.exe"
        if os.name == "nt"
        else PY_SCI_DIR / "bin" / "python"
    )
    return cand if cand.is_file() else None


def extra_bin_dirs() -> list[Path]:
    dirs: list[Path] = []
    # Prefer direct native executables (blender.exe, magick.exe, clang++.exe)
    # ahead of ~/.local/bin .CMD shims so child PIDs match the actual worker process.
    local_app = Path(os.environ.get("LOCALAPPDATA", str(HOME / "AppData" / "Local")))
    alterra = local_app / "Programs" / "Alterra"
    if alterra.is_dir():
        for name in (
            "blender-5.0.1-windows-x64",
            "llvm-mingw-20261215-ucrt-x86_64/bin",
        ):
            p = alterra / name
            if p.is_dir():
                dirs.append(p)

    pf = Path(os.environ.get("ProgramFiles", r"C:\Program Files"))
    if pf.is_dir():
        for entry in sorted(pf.glob("ImageMagick*")):
            if entry.is_dir():
                dirs.append(entry)
                break

    cargo_bin = HOME / ".cargo" / "bin"
    if cargo_bin.is_dir():
        dirs.append(cargo_bin)

    local_bin = HOME / ".local" / "bin"
    if local_bin.is_dir():
        dirs.append(local_bin)

    appdata = Path(os.environ.get("APPDATA", str(HOME / "AppData" / "Roaming")))
    npm_bin = appdata / "npm"
    if npm_bin.is_dir():
        dirs.append(npm_bin)

    if sys.platform == "darwin":
        # Non-interactive SSH sessions do not source the user's shell profile.
        for d in ("/Applications/Blender.app/Contents/MacOS", "/opt/homebrew/bin", "/usr/local/bin"):
            if Path(d).is_dir():
                dirs.append(Path(d))
    return dirs


def hidden_windows_kwargs(*, detached: bool = False) -> dict:
    """Suppress console and startup GUI windows for delegated jobs on Windows."""
    if os.name != "nt":
        return {}
    CREATE_NEW_PROCESS_GROUP = 0x00000200
    CREATE_BREAKAWAY_FROM_JOB = 0x01000000
    CREATE_NO_WINDOW = 0x08000000
    si = subprocess.STARTUPINFO()
    si.dwFlags |= subprocess.STARTF_USESHOWWINDOW
    si.wShowWindow = 0  # SW_HIDE
    flags = CREATE_NO_WINDOW
    if detached:
        flags |= CREATE_NEW_PROCESS_GROUP | CREATE_BREAKAWAY_FROM_JOB
    return {"creationflags": flags, "startupinfo": si}


def build_env(extra_env: dict[str, str] | None = None, *, py_env: str | None = None) -> dict[str, str]:
    env = os.environ.copy()
    env.pop("ELECTRON_RUN_AS_NODE", None)
    env["PYTHONUTF8"] = "1"
    env["PYTHONIOENCODING"] = "utf-8"
    env.setdefault("MPLBACKEND", "Agg")
    env.setdefault("QT_QPA_PLATFORM", "offscreen")
    prepend = [str(p) for p in extra_bin_dirs()]
    if py_env == "sci":
        sci_py = py_sci_python()
        if sci_py is not None:
            prepend.insert(0, str(sci_py.parent))
            env["VIRTUAL_ENV"] = str(PY_SCI_DIR)
    current_path = env.get("PATH", "")
    env["PATH"] = os.pathsep.join(prepend + ([current_path] if current_path else []))
    if extra_env:
        for k, v in extra_env.items():
            env[str(k)] = str(v)
    return env


def is_pid_alive(pid: int) -> bool:
    if pid <= 0:
        return False
    if os.name == "nt":
        PROCESS_QUERY_LIMITED_INFORMATION = 0x1000
        STILL_ACTIVE = 259
        k32 = ctypes.WinDLL("kernel32", use_last_error=True)
        k32.OpenProcess.argtypes = [ctypes.c_uint32, ctypes.c_int, ctypes.c_uint32]
        k32.OpenProcess.restype = ctypes.c_void_p
        k32.GetExitCodeProcess.argtypes = [ctypes.c_void_p, ctypes.POINTER(ctypes.c_uint32)]
        k32.GetExitCodeProcess.restype = ctypes.c_int
        k32.CloseHandle.argtypes = [ctypes.c_void_p]
        k32.CloseHandle.restype = ctypes.c_int
        handle = k32.OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid)
        if not handle:
            # SSH workers in another logon session may deny access. Only
            # ERROR_INVALID_PARAMETER means this PID no longer exists.
            return ctypes.get_last_error() != 87
        try:
            code = ctypes.c_uint32(0)
            if k32.GetExitCodeProcess(handle, ctypes.byref(code)):
                return code.value == STILL_ACTIVE
            return True
        finally:
            k32.CloseHandle(handle)
    try:
        os.kill(pid, 0)
        return True
    except PermissionError:
        return True
    except OSError:
        return False


def mac_memory_mib() -> tuple[int | None, int | None]:
    # Match src/hardware.rs: exclude reclaimable file cache and purgeable pages.
    try:
        total = int(subprocess.check_output(["/usr/sbin/sysctl", "-n", "hw.memsize"], timeout=3))
        stats = subprocess.check_output(["/usr/bin/vm_stat"], text=True, timeout=3)
        pages = {}
        for line in stats.splitlines():
            key, sep, value = line.partition(":")
            if sep and value.strip().rstrip(".").isdigit():
                pages[key] = int(value.strip().rstrip("."))
        used = (max(0, pages["Anonymous pages"] - pages["Pages purgeable"])
                + pages["Pages wired down"] + pages["Pages occupied by compressor"])
        return total // MIB, max(0, total - used * os.sysconf("SC_PAGE_SIZE")) // MIB
    except (OSError, subprocess.SubprocessError, KeyError, ValueError):
        return None, None


def memory_info_mib() -> tuple[int | None, int | None]:
    if os.name == "nt":
        class MEMORYSTATUSEX(ctypes.Structure):
            _fields_ = [
                ("dwLength", ctypes.c_ulong),
                ("dwMemoryLoad", ctypes.c_ulong),
                ("ullTotalPhys", ctypes.c_ulonglong),
                ("ullAvailPhys", ctypes.c_ulonglong),
                ("ullTotalPageFile", ctypes.c_ulonglong),
                ("ullAvailPageFile", ctypes.c_ulonglong),
                ("ullTotalVirtual", ctypes.c_ulonglong),
                ("ullAvailVirtual", ctypes.c_ulonglong),
                ("ullAvailExtendedVirtual", ctypes.c_ulonglong),
            ]

        stat = MEMORYSTATUSEX()
        stat.dwLength = ctypes.sizeof(MEMORYSTATUSEX)
        if ctypes.windll.kernel32.GlobalMemoryStatusEx(ctypes.byref(stat)):
            return int(stat.ullTotalPhys // MIB), int(stat.ullAvailPhys // MIB)
        return None, None
    if sys.platform == "darwin":
        return mac_memory_mib()
    try:
        total = avail = None
        for line in Path("/proc/meminfo").read_text().splitlines():
            if line.startswith("MemTotal:"):
                total = int(line.split()[1]) // 1024
            elif line.startswith("MemAvailable:"):
                avail = int(line.split()[1]) // 1024
        return total, avail
    except OSError:
        return None, None


def gpu_info(env: dict[str, str]) -> dict[str, object] | None:
    if sys.platform == "darwin" and platform.machine() == "arm64":
        # Apple silicon uses unified memory. Do not report it twice as VRAM.
        try:
            chip = subprocess.check_output(["/usr/sbin/sysctl", "-n", "machdep.cpu.brand_string"], text=True, timeout=3)
            return {"name": chip.strip() + " (Metal)"}
        except (OSError, subprocess.SubprocessError):
            return None
    smi = shutil.which("nvidia-smi", path=env.get("PATH"))
    if not smi:
        return None
    try:
        out = subprocess.check_output(
            [
                smi,
                "--query-gpu=name,utilization.gpu,memory.used,memory.free,memory.total",
                "--format=csv,noheader,nounits",
            ],
            text=True,
            timeout=5,
            env=env,
            stderr=subprocess.DEVNULL,
            **hidden_windows_kwargs(),
        ).strip()
        first = out.splitlines()[0] if out else ""
        parts = [p.strip() for p in first.split(",")]
        if len(parts) >= 5:
            return {
                "name": parts[0],
                "util_pct": int(float(parts[1])),
                "vram_used_mib": int(float(parts[2])),
                "vram_free_mib": int(float(parts[3])),
                "vram_total_mib": int(float(parts[4])),
            }
    except Exception:
        return None
    return None


def probe_lock_busy(lock_path: Path) -> bool:
    if not lock_path.exists():
        return False
    if os.name == "nt":
        import msvcrt

        with lock_path.open("a+b") as fh:
            fh.seek(0)
            try:
                msvcrt.locking(fh.fileno(), msvcrt.LK_NBLCK, 1)
                fh.seek(0)
                msvcrt.locking(fh.fileno(), msvcrt.LK_UNLCK, 1)
                return False
            except OSError:
                return True
    else:
        import fcntl

        with lock_path.open("rb") as fh:
            try:
                fcntl.flock(fh, fcntl.LOCK_EX | fcntl.LOCK_NB)
                fcntl.flock(fh, fcntl.LOCK_UN)
                return False
            except BlockingIOError:
                return True


def second_heavy_slot_fits(reserve_vram_mib: int, asked: bool, env: dict[str, str]) -> bool:
    """Whether a job may start in heavy-1.lock beside the job in heavy.lock.

    Asked each time the slot looks free, not once when the job is queued, so a
    job that arrived while the computer was full still uses the slot later.
    """
    _, ram_free = memory_info_mib()
    if ram_free is not None and ram_free < GPU_PARALLEL_MIN_RAM_MIB:
        return False
    active = read_active_jobs(clean_stale=False)
    if probe_lock_busy(LOCK_PATH) and not any(str(j.get("lane") or "") in ("heavy", "gpu") for j in active):
        # The other job has not said what it reserves yet, or is not a pool job.
        return False
    if reserve_vram_mib <= 0:
        return True
    gpu = gpu_info(env) or {}
    free, total = gpu.get("vram_free_mib"), gpu.get("vram_total_mib")
    if free is None or total is None:
        # A card that cannot be measured is shared only by a job that asked for it.
        return asked
    reserved = sum(int(j.get("reserved_vram_mib") or 0) for j in active)
    return free >= max(GPU_PARALLEL_MIN_VRAM_MIB, reserve_vram_mib) and total - reserved >= reserve_vram_mib


def cpu_slot_lock_paths(*, ram_free_mib: int | None = None) -> list[Path]:
    slots = 1 if sys.platform == "darwin" else CPU_LIGHT_SLOTS
    if ram_free_mib is not None and ram_free_mib < CPU_LIGHT_MIN_RAM_FOR_PARALLEL_MIB:
        slots = 1
    return [LOCK_PATH.with_name(f"cpu-light-{i}.lock") for i in range(slots)]


def describe_active_holders(lane_prefix: str | None = None) -> str:
    active = read_active_jobs(clean_stale=True)
    now_ms = int(time.time() * 1000)
    parts: list[str] = []
    for j in active:
        j_lane = str(j.get("lane") or "")
        if lane_prefix and not j_lane.startswith(lane_prefix):
            continue
        elapsed = ""
        if j.get("started_ms"):
            sec = max(0, int((now_ms - int(j["started_ms"])) / 1000))
            elapsed = f" ({sec}s elapsed)"
        parts.append(f"{j.get('job') or '?'}{elapsed}")
    if not parts and active:
        for j in active:
            parts.append(str(j.get("job") or "?"))
    return ", ".join(parts) or "another job"


def acquire_lock(lock_path: Path, wait_sec: int, *, cancel_file: Path | None = None, on_wait=None, generation=None):
    return acquire_any_lock(
        [lock_path],
        wait_sec,
        cancel_file=cancel_file,
        on_wait=on_wait,
        lane_label=lock_path.name,
        generation=generation,
    )[0]


def has_older_lane_waiter(
    fifo_lane: str,
    lock_name: str,
    run_id: str,
    priority: int,
    queued_ms: int,
) -> bool:
    """Return True if an older (or higher-priority) live queued worker is waiting for `lock_name`."""
    my_key = (-priority, queued_ms, run_id)
    for q in read_queued_jobs():
        q_id = str(q.get("run_id") or "")
        if not q_id or q_id == run_id:
            continue
        if q.get("waiting_for_lane") is False:
            continue
        q_lane = str(q.get("lane") or "")
        if fifo_lane == "heavy":
            if not q_lane.startswith("heavy"):
                continue
        elif fifo_lane == "cpu-light":
            if not q_lane.startswith("cpu-light"):
                continue
        elif q_lane != fifo_lane:
            continue

        # Check whether the older queued job can actually use this specific lock slot.
        if fifo_lane == "heavy" and q.get("whole_gpu") and HEAVY_SLOT1_PATH != LOCK_PATH:
            other = HEAVY_SLOT1_PATH if lock_name == LOCK_PATH.name else LOCK_PATH
            if probe_lock_busy(other):
                continue
        q_slots = q.get("lane_slots")
        if isinstance(q_slots, list) and q_slots:
            if lock_name not in q_slots:
                continue
        else:
            # Backwards compatibility with queued state written by older render-worker.py
            if lock_name == HEAVY_SLOT1_PATH.name and int(q.get("gpu_slots") or 1) < 2:
                continue

        q_prio = int(q.get("priority") or 50)
        q_ms = int(q.get("queued_ms") or 0)
        if (-q_prio, q_ms, q_id) < my_key:
            return True
    return False


def try_lock(path: Path):
    fh = path.open("a+b")
    try:
        if os.name == "nt":
            import msvcrt

            fh.seek(0)
            msvcrt.locking(fh.fileno(), msvcrt.LK_NBLCK, 1)
        else:
            import fcntl

            fcntl.flock(fh, fcntl.LOCK_EX | fcntl.LOCK_NB)
        return fh
    except OSError:
        fh.close()
        return None


def acquire_any_lock(
    lock_paths: list[Path],
    wait_sec: int,
    *,
    cancel_file: Path | None = None,
    generation: int | None = None,
    on_wait=None,
    lane_label: str = "lock",
    run_id: str | None = None,
    queued_ms: int | None = None,
    priority: int = 50,
    fifo_lane: str | None = None,
    slot_fits: dict[Path, object] | None = None,
    paired_lock: Path | None = None,
    deadline: float | None = None,
):
    for lp in lock_paths:
        lp.parent.mkdir(parents=True, exist_ok=True)
    if deadline is None:
        deadline = time.monotonic() + max(0, wait_sec)
    announced = False
    free_since: dict[Path, float] = {}
    refused_at: dict[Path, float] = {}
    while True:
        if generation is not None:
            require_pool(generation)
        if cancel_file is not None and cancel_file.exists():
            raise KeyboardInterrupt("Canceled while waiting for lock")
        now = time.monotonic()
        for lp in lock_paths:
            if paired_lock and probe_lock_busy(paired_lock):
                free_since.pop(lp, None)
                continue
            if slot_fits and lp in slot_fits:
                # The check starts nvidia-smi: only for a free slot, and not again for 2 s.
                if probe_lock_busy(lp) or now - refused_at.get(lp, -SLOT_FITS_EVERY_S) < SLOT_FITS_EVERY_S:
                    continue
                if not slot_fits[lp]():
                    refused_at[lp] = now
                    continue
            if fifo_lane and run_id and queued_ms is not None:
                if has_older_lane_waiter(fifo_lane, lp.name, run_id, priority, queued_ms) or (
                    paired_lock and has_older_lane_waiter(fifo_lane, paired_lock.name, run_id, priority, queued_ms)
                ):
                    if not probe_lock_busy(lp):
                        since = free_since.setdefault(lp, now)
                        if now - since < 3.0:
                            continue
                    else:
                        free_since.pop(lp, None)
                        continue
            fh = try_lock(lp)
            if fh is None:
                continue
            if not paired_lock:
                return fh, lp
            # Another worker can take the companion between the probe and
            # our claim. Never wait for it while holding the primary lane.
            try:
                other = try_lock(paired_lock)
            except BaseException:
                release_lock(fh)
                raise
            if other is not None:
                return (fh, other), lp
            release_lock(fh)
        if not announced and on_wait is not None:
            announced = True
            try:
                on_wait()
            except Exception:
                pass
        if time.monotonic() >= deadline:
            holders = describe_active_holders(lane_label.split(".")[0].split("-")[0] if lane_label else None)
            raise SystemExit(
                f"Worker busy: {lane_label} held by {holders} (waited {wait_sec}s)"
            )
        time.sleep(0.25)


def release_lock(fh) -> None:
    if isinstance(fh, tuple):
        for held in reversed(fh):
            release_lock(held)
        return
    try:
        if os.name == "nt":
            import msvcrt

            fh.seek(0)
            msvcrt.locking(fh.fileno(), msvcrt.LK_UNLCK, 1)
        else:
            import fcntl

            fcntl.flock(fh, fcntl.LOCK_UN)
    except OSError:
        pass
    finally:
        fh.close()


def read_active_jobs(*, clean_stale: bool = True) -> list[dict]:
    if not ACTIVE_JOBS_DIR.is_dir():
        return []
    live: list[dict] = []
    for f in sorted(ACTIVE_JOBS_DIR.glob("*.json")):
        try:
            data = json.loads(f.read_text(encoding="utf-8"))
        except Exception:
            if clean_stale:
                f.unlink(missing_ok=True)
            continue
        wpid = int(data.get("worker_pid") or data.get("pid") or 0)
        if not is_pid_alive(wpid) and not is_pid_alive(int(data.get("pid") or 0)):
            if clean_stale:
                f.unlink(missing_ok=True)
                cancel = data.get("cancel_file")
                if cancel:
                    Path(cancel).unlink(missing_ok=True)
            continue
        live.append(data)
    return live


def write_json_atomic(path: Path, payload: dict) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_suffix(path.suffix + f".{os.getpid()}.tmp")
    data = json.dumps(payload, indent=2)
    tmp.write_text(data, encoding="utf-8")
    for delay in (0.05, 0.1, 0.2, 0.4, 0.8):
        try:
            tmp.replace(path)
            return
        except PermissionError:
            time.sleep(delay)
    tmp.replace(path)


def detect_renderers(env: dict[str, str]) -> dict[str, str | None]:
    path = env.get("PATH")
    tools = {
        "blender": shutil.which("blender", path=path),
        "bob": shutil.which("bob", path=path),
        "ffmpeg": shutil.which("ffmpeg", path=path),
        "ffprobe": shutil.which("ffprobe", path=path),
        "magick": shutil.which("magick", path=path),
        "gltfpack": shutil.which("gltfpack", path=path),
        "gltf-transform": shutil.which("gltf-transform", path=path),
        "g++": shutil.which("g++", path=path),
        "cargo": shutil.which("cargo", path=path),
        "node": shutil.which("node", path=path),
        "python3": sys.executable,
        "uv": shutil.which("uv", path=path),
    }
    sci = py_sci_python()
    tools["py-sci"] = str(sci) if sci else None
    rubicon_entry = RUBICON_RUNTIME / "src" / "model-render.ts"
    tools["rubicon"] = str(rubicon_entry) if rubicon_entry.is_file() else None
    return tools


# Records known not to be queued: file name -> [mtime_ns, size]. Loaded from
# SETTLED_INDEX once per process. A record is skipped only while both still match,
# so a run that is queued again under the same id is always read. The index is only
# a cache: if it is missing, damaged or out of date, the records are read instead.
_settled: dict[str, list[int]] | None = None
_settled_unsaved = 0
SETTLED_SAVE_EVERY = 16
# Two writes this close together could share an mtime on a coarse file system.
SETTLED_MIN_AGE_NS = 3_000_000_000


def load_settled_index() -> dict[str, list[int]]:
    try:
        data = json.loads(SETTLED_INDEX.read_text(encoding="utf-8"))
    except (OSError, ValueError, RecursionError):
        return {}
    return data if isinstance(data, dict) else {}


def save_settled_index(settled: dict[str, list[int]]) -> None:
    """Replace the index in one step. Failure is harmless: a later run saves it."""
    tmp = SETTLED_INDEX.with_name(f"{SETTLED_INDEX.name}.{os.getpid()}.tmp")
    try:
        tmp.write_text(json.dumps(settled, separators=(",", ":")), encoding="utf-8")
        tmp.replace(SETTLED_INDEX)
    except OSError:
        try:
            tmp.unlink(missing_ok=True)
        except OSError:
            pass


def read_queued_jobs() -> list[dict]:
    global _settled, _settled_unsaved
    try:
        with os.scandir(STATE_ROOT) as it:
            entries = [e for e in it if e.name.endswith(".json")]
    except OSError:
        return []
    if _settled is None:
        _settled = load_settled_index()
    settled: dict[str, list[int]] = {}
    newest_settled_ns = time.time_ns() - SETTLED_MIN_AGE_NS
    queued: list[dict] = []
    for entry in entries:
        try:
            # Taken before the read, so a record replaced in between is read again next time.
            st = entry.stat()
            key = [st.st_mtime_ns, st.st_size]
            if _settled.get(entry.name) == key:
                settled[entry.name] = key
                continue
            data = json.loads(Path(entry.path).read_text(encoding="utf-8"))
        except Exception:
            continue
        if data.get("status") != "queued":
            if st.st_mtime_ns <= newest_settled_ns:
                settled[entry.name] = key
                _settled_unsaved += 1
            continue
        wpid = data.get("worker_pid")
        if isinstance(wpid, int) and is_pid_alive(wpid):
            queued.append(data)
    _settled = settled
    if _settled_unsaved >= SETTLED_SAVE_EVERY:
        _settled_unsaved = 0
        save_settled_index(settled)
    queued.sort(key=lambda r: r.get("queued_ms") or 0)
    return queued


# Version 3 adds quantified simple-jobs-only job_scope enforcement alongside
# priority handoff and whole-GPU acquisition. Older controllers also read this marker.
POOL_PARTICIPATION_VERSION = 3

SIMPLE_MAX_RAM_MIB = 2560
SIMPLE_MAX_VRAM_MIB = 1536

# Mirrors src/pool/workloads.rs defaults so legacy clients that omit explicit
# reservations are still evaluated accurately under simple-only mode.
WORKLOAD_DEFAULTS: dict[str, tuple[int, int]] = {
    "bob": (2048, 0),
    "mesh": (2048, 0),
    "rig": (4096, 0),
    "motion": (2048, 0),
    "render": (2560, 3500),
    "blender": (2560, 3500),
    "bake": (2560, 3500),
    "unreal-build": (3072, 0),
    "unreal-headless": (5120, 0),
    "unreal": (6144, 4000),
    "llm": (4096, 6144),
    "voice": (4096, 4096),
    "audio": (2048, 0),
    "encode": (1024, 1500),
    "media": (1024, 1500),
    "build": (2560, 0),
    "cargo": (2560, 0),
    "test": (1024, 0),
    "compute": (1024, 0),
}


def _read_participation_state() -> dict | None:
    try:
        state = json.loads((ALTERRA_DIR / "pool-participation.json").read_text(encoding="utf-8"))
    except FileNotFoundError:
        return {"enabled": True, "generation": 0, "job_scope": "all"}
    except (OSError, ValueError):
        return None
    return state if isinstance(state, dict) else None


def pool_generation() -> int | None:
    """Missing means an existing installation. Invalid or unreadable means closed."""
    state = _read_participation_state()
    if state is not None and state.get("enabled") is True:
        generation = state.get("generation")
        if type(generation) is int and 0 <= generation < 2**64:
            return generation
    return None


def pool_job_scope() -> str:
    """Returns 'simple_only' when restricted to simple jobs, otherwise 'all'."""
    state = _read_participation_state()
    if state is not None and str(state.get("job_scope") or "").strip().lower() in ("simple_only", "simple"):
        return "simple_only"
    return "all"


def require_pool(expected: int | None = None) -> int:
    generation = pool_generation()
    if generation is None or (expected is not None and expected != generation):
        raise SystemExit("Compute pool is off or was switched off while this job was waiting")
    return generation


def check_simple_job(spec: dict, kind: str) -> str | None:
    """Returns an error string if the job exceeds quantified simple-job limits."""
    low_kind = str(kind or "compute").strip().lower()
    if low_kind in ("unreal", "unreal-build", "unreal-headless"):
        return "Unreal Engine jobs are excluded in simple-only mode"
    if bool(spec.get("whole_gpu", False)):
        return "whole-GPU jobs are excluded in simple-only mode"
    def_ram, def_vram = WORKLOAD_DEFAULTS.get(low_kind, (1024, 0))
    ram = int(spec["reserved_ram_mib"]) if spec.get("reserved_ram_mib") is not None else def_ram
    vram = int(spec["reserved_vram_mib"]) if spec.get("reserved_vram_mib") is not None else def_vram
    if ram > SIMPLE_MAX_RAM_MIB:
        return f"requests {ram} MiB RAM (simple-job max is {SIMPLE_MAX_RAM_MIB} MiB)"
    if vram > SIMPLE_MAX_VRAM_MIB:
        return f"requests {vram} MiB VRAM (simple-job max is {SIMPLE_MAX_VRAM_MIB} MiB)"
    return None


def require_job_scope(spec: dict, kind: str) -> None:
    if pool_job_scope() != "simple_only":
        return
    reason = check_simple_job(spec, kind)
    if reason is not None:
        raise SystemExit(f"{socket.gethostname()} only accepts simple jobs ({reason})")


@contextlib.contextmanager
def launch_gate():
    # Same byte as std::fs::File::lock on Windows, flock on Unix. Never wait
    # for a job, RAM, lane, or output while holding this short lock.
    gate = acquire_lock(ALTERRA_DIR / "pool-launch.lock", 30)
    try:
        yield
    finally:
        release_lock(gate)


def cmd_status() -> int:
    env = build_env()
    STAGING_ROOT.mkdir(parents=True, exist_ok=True)
    ram_total, ram_free = memory_info_mib()
    disk_free = shutil.disk_usage(STAGING_ROOT).free // MIB
    active = read_active_jobs(clean_stale=True)
    queued = read_queued_jobs()
    cpu_locks = cpu_slot_lock_paths(ram_free_mib=ram_free)
    cpu_used = sum(1 for lp in cpu_locks if probe_lock_busy(lp))
    heavy0_busy = probe_lock_busy(LOCK_PATH)
    heavy1_busy = probe_lock_busy(HEAVY_SLOT1_PATH)
    info = {
        "pool_enabled": pool_generation() is not None,
        "job_scope": pool_job_scope(),
        "hostname": socket.gethostname(),
        "os": platform.system().lower(),
        "home": str(HOME),
        "staging_root": str(STAGING_ROOT),
        "shared_root": str(SHARED_ROOT),
        "cpu_count": os.cpu_count(),
        "ram_total_mib": ram_total,
        "ram_free_mib": ram_free,
        "disk_free_mib": disk_free,
        "gpu": gpu_info(env),
        "lock": str(LOCK_PATH),
        "busy": heavy0_busy,
        "gpu_slots_used": int(heavy0_busy) + int(heavy1_busy),
        "cpu_busy": cpu_used >= len(cpu_locks),
        "cpu_slots_used": cpu_used,
        "cpu_slots_total": len(cpu_locks),
        "active_jobs": active,
        "queued_jobs": len(queued),
        "renderers": detect_renderers(env),
    }
    print(json.dumps(info, indent=2))
    return 0


def expand_placeholders(value: str, mapping: dict[str, str]) -> str:
    out = value
    for key, replacement in mapping.items():
        out = out.replace("{" + key + "}", replacement)
    return out


def resolve_executable(cmd0: str, env: dict[str, str], *, py_env: str | None = None) -> str:
    low = cmd0.lower()
    if low in ("python", "python3", "python.exe", "python3.exe"):
        if py_env == "sci":
            sci = py_sci_python()
            if sci is not None:
                return str(sci)
        if os.name == "nt" or sys.platform == "darwin":
            return sys.executable
    found = shutil.which(cmd0, path=env.get("PATH"))
    return found or cmd0


# Blender CLI options before `--` that consume a following argument.
BLENDER_VALUE_FLAGS = {
    "-t", "--threads",
    "--python-exit-code",
    "-E", "--engine",
    "-S", "--scene",
    "-F", "--render-format",
    "-o", "--render-output",
    "-f", "--render-frame",
    "-s", "--frame-start",
    "-e", "--frame-end",
    "-j", "--frame-jump",
    "-P", "--python",
    "--python-text",
    "--python-expr",
    "--addons",
    "--log",
    "--log-level",
    "--log-file",
    "--gpu-backend",
    "--cycles-device",
    "--env-system-datafiles",
    "--env-system-scripts",
    "--env-system-extensions",
    "--env-system-python",
}

# Flags that should execute BEFORE `_auto_optix.py` (background, factory reset,
# threads, exit code, and opening the `.blend` file).
BLENDER_SETUP_BOOL_FLAGS = {
    "-b", "--background",
    "--factory-startup",
    "--noaudio",
    "--enable-autoexec",
    "-y",
    "--disable-autoexec",
    "-Y",
    "--python-use-system-env",
    "--offline-mode",
}

BLENDER_SETUP_VALUE_FLAGS = {
    "-t", "--threads",
    "--python-exit-code",
    "-E", "--engine",
    "-S", "--scene",
    "--gpu-backend",
    "--log",
    "--log-level",
    "--log-file",
}


def inject_blender_gpu(resolved: list[str], env: dict[str, str], work_dir: Path, run_id: str | None = None) -> tuple[list[str], Path | None]:
    """Ensure Blender Cycles jobs automatically use Metal on macOS or OptiX/CUDA elsewhere.

    Places `-P <work_dir>/_auto_optix.<run_id>.py` AFTER `-b`, `--factory-startup`,
    `-t N`, and `<file.blend>`, and BEFORE user `-P` scripts, `-f`/`-a`, and `--`.
    """
    if env.get("RENDER_OFFLOAD_CPU") == "1" or not resolved:
        return resolved, None
    stem = Path(resolved[0]).stem.lower()
    if stem != "blender":
        return resolved, None
    if any(a in ("--version", "-v", "--help", "-h") for a in resolved[1:]):
        return resolved, None

    suffix = f".{run_id}" if run_id else ""
    script_path = work_dir / f"_auto_optix{suffix}.py"
    script_path.write_text(AUTO_OPTIX_CODE, encoding="utf-8")

    # Scan arguments before `--` to find the latest setup flag or `.blend` file
    # occurring before the first user script or render trigger.
    insert_at = 1
    i = 1
    while i < len(resolved):
        tok = resolved[i]
        if tok == "--":
            break
        if tok in ("-P", "--python", "--python-text", "--python-expr", "-f", "--render-frame", "-a", "--render-anim"):
            break
        if tok in BLENDER_SETUP_BOOL_FLAGS:
            insert_at = i + 1
            i += 1
            continue
        if tok in BLENDER_SETUP_VALUE_FLAGS:
            step = 2 if (i + 1) < len(resolved) else 1
            insert_at = i + step
            i += step
            continue
        if any(tok.startswith(f + "=") for f in BLENDER_SETUP_VALUE_FLAGS):
            insert_at = i + 1
            i += 1
            continue
        if tok in BLENDER_VALUE_FLAGS:
            i += 2 if (i + 1) < len(resolved) else 1
            continue
        if not tok.startswith("-") and tok.lower().endswith(".blend"):
            insert_at = i + 1
            i += 1
            continue
        i += 1

    return resolved[:insert_at] + ["-P", str(script_path)] + resolved[insert_at:], script_path


def single_heavy_slot() -> bool:
    # Not decided by the size of the computer: what the jobs reserve and what is
    # free decide whether a second one starts (second_heavy_slot_fits).
    return sys.platform == "darwin" or bool(os.environ.get("ASSET_GALLERY_LOCK", "").strip())


CPU_PROFILES = ("bob", "rig", "motion", "mesh", "audio", "unreal-build", "unreal-headless")
GPU_PROFILES = ("voice", "llm", "blender")


def command_name(cmd0: str | None) -> str:
    # A controller and its worker can use different path separators.
    return (cmd0 or "").replace("\\", "/").rsplit("/", 1)[-1].strip("\"'{}").lower()


def choose_lock_path(spec: dict, resolved_cmd0: str | None) -> Path | None:
    mode = str(spec.get("lock_mode") or "auto").lower()
    if mode == "none":
        return None
    if single_heavy_slot() or spec.get("whole_gpu") or mode in ("gpu", "heavy"):
        return LOCK_PATH
    if int(spec.get("reserved_vram_mib") or 0) > 0:
        # CPU imports with VRAM share the native CPU slot, which a whole-GPU
        # capture also claims. They cannot use an independent cpu-light slot.
        return HEAVY_SLOT1_PATH if mode in ("cpu", "light") else LOCK_PATH
    if mode in ("cpu", "light"):
        return CPU_LOCK_PATH
    kind = infer_job_kind(spec, resolved_cmd0)
    if kind in CPU_PROFILES:
        return CPU_LOCK_PATH
    if kind in GPU_PROFILES:
        return LOCK_PATH
    stem = Path(command_name(resolved_cmd0)).stem
    if stem in ("bob", "magick", "ffmpeg", "ffprobe", "gltfpack", "gltf-transform", "g++", "gcc", "clang++"):
        return CPU_LOCK_PATH
    return LOCK_PATH


def infer_job_kind(spec: dict, resolved_cmd0: str | None) -> str:
    explicit = str(spec.get("kind") or "").strip().lower()
    explicit = {"tts": "voice", "rigging": "rig"}.get(explicit, explicit)
    if explicit in (*CPU_PROFILES, *GPU_PROFILES, "render", "encode", "build",
                    "compute", "unreal", "bake", "test", "media"):
        return explicit
    argv = [str(a).lower() for a in (spec.get("argv") or [])]
    argv.extend(str(spec.get("shell_command") or "").lower().split())
    stem = command_name(resolved_cmd0 or (argv[0] if argv else None)).removesuffix(".exe").removesuffix(".cmd")
    if stem.startswith("unrealbuildtool"):
        return "unreal-build"
    unreal = stem.startswith(("unrealeditor", "runuat"))
    for i, arg in enumerate(argv):
        name = command_name(arg)
        if name.startswith("unrealbuildtool") or (name == "ue.sh" and argv[i + 1:i + 2] == ["build"]):
            return "unreal-build"
        if ("unrealeditor" in arg or "unrealbuildtool" in arg or "runuat" in arg
                or name.endswith(".uproject") or name == "ue.sh"):
            unreal = True
    if unreal:
        return "unreal-headless" if "-nullrhi" in argv else "unreal"
    if stem == "bob":
        return "bob"
    if stem in ("gltfpack", "gltf-transform"):
        return "mesh"
    if stem == "llama-cli" or (stem == "ollama" and len(argv) > 1 and argv[1] == "run"):
        return "llm"
    if stem == "piper":
        return "voice"
    if stem in ("blender", "magick", "node"):
        return "render"
    if stem in ("ffmpeg", "ffprobe"):
        return "encode"
    if stem in ("cargo", "rustc", "g++", "gcc", "clang", "clang++", "cmake", "ninja", "msbuild"):
        return "build"
    return "compute"


def queued_reservations(spec: dict) -> dict[str, int]:
    # The guard supplies defaults for legacy clients. Keep explicit zero reservations.
    return {key: int(spec[key]) for key in ("reserved_ram_mib", "reserved_vram_mib") if spec.get(key) is not None}


class WindowsJobObject:
    """Binds a child process to a Windows Job Object with KILL_ON_JOB_CLOSE
    and optional JOB_OBJECT_LIMIT_JOB_MEMORY so runaway jobs fail alone."""

    def __init__(self, memory_limit_mib: int | None = None) -> None:
        self.handle = None
        if os.name != "nt":
            return

        class IO_COUNTERS(ctypes.Structure):
            _fields_ = [
                ("ReadOperationCount", ctypes.c_uint64),
                ("WriteOperationCount", ctypes.c_uint64),
                ("OtherOperationCount", ctypes.c_uint64),
                ("ReadTransferCount", ctypes.c_uint64),
                ("WriteTransferCount", ctypes.c_uint64),
                ("OtherTransferCount", ctypes.c_uint64),
            ]

        class JOBOBJECT_BASIC_LIMIT_INFORMATION(ctypes.Structure):
            _fields_ = [
                ("PerProcessUserTimeLimit", ctypes.c_int64),
                ("PerJobUserTimeLimit", ctypes.c_int64),
                ("LimitFlags", ctypes.c_uint32),
                ("MinimumWorkingSetSize", ctypes.c_size_t),
                ("MaximumWorkingSetSize", ctypes.c_size_t),
                ("ActiveProcessLimit", ctypes.c_uint32),
                ("Affinity", ctypes.c_size_t),
                ("PriorityClass", ctypes.c_uint32),
                ("SchedulingClass", ctypes.c_uint32),
            ]

        class JOBOBJECT_EXTENDED_LIMIT_INFORMATION(ctypes.Structure):
            _fields_ = [
                ("BasicLimitInformation", JOBOBJECT_BASIC_LIMIT_INFORMATION),
                ("IoInfo", IO_COUNTERS),
                ("ProcessMemoryLimit", ctypes.c_size_t),
                ("JobMemoryLimit", ctypes.c_size_t),
                ("PeakProcessMemoryUsed", ctypes.c_size_t),
                ("PeakJobMemoryUsed", ctypes.c_size_t),
            ]

        k32 = ctypes.windll.kernel32
        k32.CreateJobObjectW.argtypes = [ctypes.c_void_p, ctypes.c_wchar_p]
        k32.CreateJobObjectW.restype = ctypes.c_void_p
        k32.SetInformationJobObject.argtypes = [ctypes.c_void_p, ctypes.c_int, ctypes.c_void_p, ctypes.c_uint32]
        k32.SetInformationJobObject.restype = ctypes.c_int
        k32.AssignProcessToJobObject.argtypes = [ctypes.c_void_p, ctypes.c_void_p]
        k32.AssignProcessToJobObject.restype = ctypes.c_int
        k32.TerminateJobObject.argtypes = [ctypes.c_void_p, ctypes.c_uint32]
        k32.TerminateJobObject.restype = ctypes.c_int
        k32.CloseHandle.argtypes = [ctypes.c_void_p]
        k32.CloseHandle.restype = ctypes.c_int

        h = k32.CreateJobObjectW(None, None)
        if not h:
            return
        info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION()
        flags = 0x2000  # JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
        if memory_limit_mib and int(memory_limit_mib) > 0:
            flags |= 0x0200  # JOB_OBJECT_LIMIT_JOB_MEMORY
            info.JobMemoryLimit = int(memory_limit_mib) * MIB
        info.BasicLimitInformation.LimitFlags = flags
        if not k32.SetInformationJobObject(h, 9, ctypes.byref(info), ctypes.sizeof(info)):
            k32.CloseHandle(h)
            return
        self.handle = h
        self._k32 = k32

    def assign(self, proc: subprocess.Popen) -> None:
        if not self.handle or os.name != "nt":
            return
        proc_handle = getattr(proc, "_handle", None)
        if proc_handle:
            self._k32.AssignProcessToJobObject(self.handle, ctypes.c_void_p(int(proc_handle)))

    def terminate(self) -> None:
        if self.handle and os.name == "nt":
            self._k32.TerminateJobObject(self.handle, 1)

    def close(self) -> None:
        if self.handle and os.name == "nt":
            self._k32.CloseHandle(self.handle)
            self.handle = None


def terminate_tree(proc: subprocess.Popen, job_obj: WindowsJobObject) -> None:
    if os.name == "nt":
        job_obj.terminate()
        if proc.poll() is None:
            try:
                proc.kill()
            except OSError:
                pass
    else:
        try:
            os.killpg(proc.pid, signal.SIGTERM)
        except OSError:
            try:
                proc.terminate()
            except OSError:
                pass
        for _ in range(15):
            if proc.poll() is not None:
                return
            time.sleep(0.1)
        try:
            os.killpg(proc.pid, signal.SIGKILL)
        except OSError:
            try:
                proc.kill()
            except OSError:
                pass


def _is_excluded_rel(rel_parts: tuple[str, ...], patterns: list[str]) -> bool:
    for part in rel_parts:
        for pat in patterns:
            if fnmatch.fnmatch(part, pat):
                return True
    return False


def promote_staged_inputs(
    staged_in: Path,
    in_dir: Path,
    *,
    delete: bool = False,
    excludes: list[str] | None = None,
) -> None:
    """Promote a per-run staged input directory into the persistent job `in/` dir under `.job.lock`."""
    if not staged_in.is_dir():
        return
    in_dir.mkdir(parents=True, exist_ok=True)
    staged_rels: set[Path] = set()
    for src in staged_in.rglob("*"):
        rel = src.relative_to(staged_in)
        if src.is_dir():
            (in_dir / rel).mkdir(parents=True, exist_ok=True)
            continue
        staged_rels.add(rel)
        dst = in_dir / rel
        dst.parent.mkdir(parents=True, exist_ok=True)
        try:
            shutil.move(str(src), str(dst))
        except Exception:
            shutil.copy2(src, dst)
        try:
            # Stamp promoted files with current remote time so incremental builds
            # (UBT, Cargo, Make, Ninja) always treat updated inputs as newer.
            os.utime(dst, None)
        except OSError:
            pass

    if delete and staged_rels:
        excl = list(excludes or [])
        for existing in sorted(in_dir.rglob("*"), reverse=True):
            rel = existing.relative_to(in_dir)
            if _is_excluded_rel(rel.parts, excl):
                continue
            if existing.is_file() and rel not in staged_rels:
                try:
                    existing.unlink()
                except OSError:
                    pass
            elif existing.is_dir():
                try:
                    if not any(existing.iterdir()):
                        existing.rmdir()
                except OSError:
                    pass

    shutil.rmtree(staged_in, ignore_errors=True)


def has_older_job_waiter(job_label: str, run_id: str, queued_ms: int) -> bool:
    """Return True if an older live queued run is waiting on the same `--job` lock."""
    my_key = (queued_ms, run_id)
    for q in read_queued_jobs():
        q_id = str(q.get("run_id") or "")
        if not q_id or q_id == run_id:
            continue
        if str(q.get("job") or "") != job_label:
            continue
        if q.get("waiting_for_job_lock") is False:
            continue
        q_ms = int(q.get("queued_ms") or 0)
        if (q_ms, q_id) < my_key:
            return True
    return False


def acquire_job_lock(
    lock_path: Path,
    wait_sec: int,
    *,
    job_label: str,
    run_id: str,
    queued_ms: int,
    cancel_file: Path | None = None,
    generation: int | None = None,
    on_wait=None,
):
    lock_path.parent.mkdir(parents=True, exist_ok=True)
    deadline = time.monotonic() + max(0, wait_sec)
    announced = False
    free_since: float | None = None
    while True:
        if generation is not None:
            require_pool(generation)
        if cancel_file is not None and cancel_file.exists():
            raise KeyboardInterrupt("Canceled while waiting for job lock")
        now = time.monotonic()
        if has_older_job_waiter(job_label, run_id, queued_ms):
            if not probe_lock_busy(lock_path):
                if free_since is None:
                    free_since = now
                if now - free_since < 3.0:
                    time.sleep(0.2)
                    continue
            else:
                free_since = None
                if not announced and on_wait is not None:
                    announced = True
                    try:
                        on_wait()
                    except Exception:
                        pass
                if time.monotonic() >= deadline:
                    raise SystemExit(
                        f"Worker busy: job `{job_label}` lock held (waited {wait_sec}s)"
                    )
                time.sleep(0.25)
                continue
        fh = lock_path.open("a+b")
        try:
            if os.name == "nt":
                import msvcrt

                fh.seek(0)
                msvcrt.locking(fh.fileno(), msvcrt.LK_NBLCK, 1)
            else:
                import fcntl

                fcntl.flock(fh, fcntl.LOCK_EX | fcntl.LOCK_NB)
            return fh
        except OSError:
            fh.close()
        if not announced and on_wait is not None:
            announced = True
            try:
                on_wait()
            except Exception:
                pass
        if time.monotonic() >= deadline:
            raise SystemExit(f"Worker busy: job `{job_label}` lock held (waited {wait_sec}s)")
        time.sleep(0.25)


STAGE_MARKER_TTL_S = 900.0


def stage_marker(job_dir: Path, run_id: str) -> Path:
    return job_dir / ".staging" / f"{run_id}.stage"


def other_stage_markers(job_dir: Path, run_id: str) -> bool:
    """True when another run reserved this job's `in/` and has not started (or expired) yet."""
    marker_dir = job_dir / ".staging"
    if not marker_dir.is_dir():
        return False
    cutoff = time.time() - STAGE_MARKER_TTL_S
    found = False
    for marker in marker_dir.glob("*.stage"):
        if marker.stem == run_id:
            continue
        try:
            if marker.stat().st_mtime < cutoff:
                marker.unlink(missing_ok=True)
            else:
                found = True
        except OSError:
            pass
    return found


def cmd_prepare_stage(
    job_name: str,
    run_id: str,
    shared_name: str | None = None,
    *,
    direct: bool = False,
) -> int:
    """Create the folders for one run in a single round trip.

    The job's `in/` folder stays between runs, so incremental syncs and builds keep
    working. When another run with the same job name is queued, running or still
    uploading, this run uploads into its own `runs/<run_id>/in_stage` instead; the
    worker moves those files into `in/` once it holds the job lock. Output always goes
    to `runs/<run_id>/out`, so two runs never share results.
    """
    require_pool()
    job_dir = STAGING_ROOT / job_name
    in_dir = job_dir / "in"
    out_rel_local = f"runs/{run_id}/out"
    (job_dir / "runs" / run_id / "out").mkdir(parents=True, exist_ok=True)
    in_dir.mkdir(parents=True, exist_ok=True)
    if shared_name:
        (SHARED_ROOT / shared_name).mkdir(parents=True, exist_ok=True)

    root_name = STAGING_ROOT.name
    staged_rel_local = None
    if not direct:
        guard_fh = None
        try:
            guard_fh = acquire_lock(job_dir / ".stage.lock", 20)
        except BaseException:
            guard_fh = None
        try:
            job_busy = (
                any(str(j.get("job") or "") == job_name for j in read_active_jobs(clean_stale=True))
                or any(
                    str(q.get("job") or "") == job_name and str(q.get("run_id") or "") != run_id
                    for q in read_queued_jobs()
                )
                or probe_lock_busy(job_dir / ".job.lock")
                or other_stage_markers(job_dir, run_id)
            )
            if job_busy:
                staged_rel_local = f"runs/{run_id}/in_stage"
                (job_dir / "runs" / run_id / "in_stage").mkdir(parents=True, exist_ok=True)
            marker = stage_marker(job_dir, run_id)
            marker.parent.mkdir(parents=True, exist_ok=True)
            marker.write_text(str(int(time.time())), encoding="utf-8")
        finally:
            if guard_fh is not None:
                release_lock(guard_fh)

    payload = {
        "mode": "staged" if staged_rel_local else "direct",
        "in_rel": f"{root_name}/{job_name}/{staged_rel_local or 'in'}",
        "staged_in_rel": staged_rel_local,
        "out_rel": f"{root_name}/{job_name}/{out_rel_local}",
        "out_subdir": out_rel_local,
        "now_ms": int(time.time() * 1000),
    }
    print(json.dumps(payload))
    return 0


MAC_HEADROOM_MIB = 3072


def mac_job_budget(spec: dict, min_free_mib: int, deadline: float, cancel_file: Path,
                   generation: int | None = None, *, wait: bool = True) -> int | None:
    """Check the working set plus desktop headroom. Only wait outside a lane."""
    reserve = max(0, int(spec.get("reserved_ram_mib", 2560)))
    needed = max(min_free_mib, reserve + MAC_HEADROOM_MIB)
    while True:
        require_pool(generation)
        if cancel_file.exists():
            raise KeyboardInterrupt("Canceled while waiting for memory")
        total, free = memory_info_mib()
        if free is None or total is None:
            raise SystemExit("Cannot measure available macOS memory")
        if free >= needed and free > MAC_HEADROOM_MIB:
            budget = free - MAC_HEADROOM_MIB
            return min(budget, int(spec.get("memory_limit_mib") or budget))
        if needed > total or time.monotonic() >= deadline:
            raise SystemExit(f"Insufficient macOS RAM: {free} MiB free, need {needed} MiB including desktop headroom")
        if not wait:
            return None
        time.sleep(min(2, max(0, deadline - time.monotonic())))


def mac_background_threads() -> int:
    total = os.cpu_count() or 2
    half = max(1, total // 2)
    try:
        eff = int(subprocess.check_output(["/usr/sbin/sysctl", "-n", "hw.perflevel1.physicalcpu"], timeout=2).strip())
        if eff > 0:
            return max(1, min(eff, half))
    except (OSError, subprocess.SubprocessError, ValueError):
        pass
    return half


def mac_background_command(command, use_shell: bool, budget_mib: int) -> list[str]:
    # taskpolicy execs the program, preserving the process group for cancel/timeout.
    # -d throttle caps background disk I/O so interactive macOS apps stay smooth.
    args = ["/bin/sh", "-c", command] if use_shell else list(command)
    if Path(args[0]).stem.lower() == "blender":
        flags = args[1:args.index("--") if "--" in args else len(args)]
        if not any(f in ("-t", "--threads") or f.startswith("--threads=") for f in flags):
            args[1:1] = ["--threads", str(mac_background_threads())]
    return ["/usr/sbin/taskpolicy", "-b", "-c", "utility", "-d", "throttle", "-m", str(budget_mib), *args]


def cmd_exec(job_file: Path, *, run_id: str | None = None, quiet_stdout: bool = False,
             generation: int | None = None) -> int:
    if generation is None:
        generation = require_pool()
    spec = json.loads(job_file.read_text(encoding="utf-8"))
    job_dir = job_file.resolve().parent
    in_dir = Path(spec.get("in_dir") or (job_dir / "in"))
    work_dir = Path(spec.get("work_dir") or job_dir)
    job_label = str(spec.get("job_name") or job_dir.name)
    run_id = run_id or str(spec.get("run_id") or f"{job_label}-{uuid.uuid4().hex[:8]}")
    if spec.get("out_subdir"):
        out_rel_str = str(spec["out_subdir"]).replace("\\", "/").strip("/")
        out_dir = (job_dir / out_rel_str).resolve()
    elif spec.get("out_dir"):
        out_dir = Path(spec["out_dir"]).resolve()
        try:
            out_rel_str = out_dir.relative_to(job_dir).as_posix()
        except ValueError:
            out_rel_str = "out"
    else:
        # Specs from clients that predate per-run output folders still pull `<job>/out`.
        out_rel_str = "out"
        out_dir = (job_dir / out_rel_str).resolve()

    STATE_ROOT.mkdir(parents=True, exist_ok=True)
    ACTIVE_JOBS_DIR.mkdir(parents=True, exist_ok=True)
    state_file = STATE_ROOT / f"{run_id}.json"
    active_file = ACTIVE_JOBS_DIR / f"{run_id}.json"
    cancel_file = ACTIVE_JOBS_DIR / f"{run_id}.cancel"
    log_path = work_dir / f"job.{run_id}.log"
    latest_log = work_dir / "job.log"

    py_env = spec.get("py_env")
    env = build_env(py_env=py_env)
    renderers = detect_renderers(env)
    shared_name = spec.get("shared_name")
    shared_dir = (SHARED_ROOT / shared_name) if shared_name else SHARED_ROOT
    placeholders = {
        "in": str(in_dir),
        "out": str(out_dir),
        "work": str(work_dir),
        "shared": str(shared_dir),
        "mount": str(SHARED_ROOT),
        "rubicon": str(RUBICON_RUNTIME),
        "py_sci": str(renderers.get("py-sci") or sys.executable),
        "python": str(renderers.get("py-sci") if py_env == "sci" and renderers.get("py-sci") else (renderers.get("python3") or sys.executable)),
        "blender": str(renderers.get("blender") or "blender"),
        "bob": str(renderers.get("bob") or "bob"),
        "ffmpeg": str(renderers.get("ffmpeg") or "ffmpeg"),
        "magick": str(renderers.get("magick") or "magick"),
        "node": str(renderers.get("node") or "node"),
        "cargo": str(renderers.get("cargo") or "cargo"),
    }
    env["RENDER_IN"] = str(in_dir)
    env["RENDER_OUT"] = str(out_dir)
    env["RENDER_WORK"] = str(work_dir)
    env["RENDER_SHARED"] = str(shared_dir)
    env["RENDER_MOUNT"] = str(SHARED_ROOT)
    env["RENDER_RUBICON"] = str(RUBICON_RUNTIME)
    env.setdefault("UV_PYTHON_PREFERENCE", "only-system")
    env.setdefault("UV_PYTHON", str(renderers.get("python3") or sys.executable))
    if renderers.get("py-sci"):
        env["RENDER_PY_SCI"] = str(renderers["py-sci"])
    for k, v in (spec.get("env") or {}).items():
        env[str(k)] = expand_placeholders(str(v), placeholders)

    cwd = expand_placeholders(spec.get("cwd") or "{work}", placeholders)
    wait_sec = int(spec.get("wait_lock", 300))
    min_free_mib = int(spec.get("min_free_mib", 1024))
    min_disk_mib = int(spec.get("min_disk_mib", 1024))
    py_deps = [str(p) for p in (spec.get("py_deps") or []) if str(p).strip()]

    argv = spec.get("argv")
    shell_cmd = spec.get("shell_command")
    cmd0_resolved = None
    if argv:
        resolved = [expand_placeholders(str(a), placeholders) for a in argv]
        if py_deps:
            uv_bin = renderers.get("uv") or "uv"
            uv_prefix = [uv_bin, "run", "--no-project", "--python", sys.executable]
            for dep in py_deps:
                uv_prefix.extend(["--with", dep])
            resolved = uv_prefix + resolved
        resolved[0] = resolve_executable(resolved[0], env, py_env=py_env)
        cmd0_resolved = resolved[0]
        use_shell = False
    elif shell_cmd:
        resolved = expand_placeholders(str(shell_cmd), placeholders)
        use_shell = True
    else:
        raise SystemExit("job.json must contain either 'argv' or 'shell_command'")

    target_lock = choose_lock_path(spec, cmd0_resolved)
    is_cpu_lane = target_lock == CPU_LOCK_PATH
    lane = "cpu-light" if is_cpu_lane else (target_lock.name if target_lock else "unlocked")
    kind = infer_job_kind(spec, cmd0_resolved)
    require_job_scope(spec, kind)
    priority = int(spec.get("priority", 50))
    owner = str(spec.get("owner") or os.environ.get("CL_JOB_OWNER") or "render-offload")
    whole_gpu = bool(spec.get("whole_gpu", False))
    # Any heavy job may use the second slot when it fits. `gpu_slots: 2` only
    # still matters for a card whose memory cannot be measured.
    req_gpu_slots = 1 if whole_gpu or single_heavy_slot() else 2
    timeout_secs_raw = spec.get("timeout_secs")
    timeout_secs = float(timeout_secs_raw) if timeout_secs_raw is not None and float(timeout_secs_raw) > 0 else None
    queued_ms = int(time.time() * 1000)
    cmd_preview = (" ".join(resolved) if not use_shell else str(resolved))[:300]

    state = {
        "submitted_by": spec.get("submitted_by"),
        "run_id": run_id,
        "job": job_label,
        "owner": owner,
        "kind": kind,
        "lane": lane,
        "priority": priority,
        "gpu_slots": req_gpu_slots,
        "whole_gpu": whole_gpu,
        **queued_reservations(spec),
        "waiting_for_job_lock": True,
        "waiting_for_lane": False,
        "status": "queued",
        "worker_pid": os.getpid(),
        "pid": None,
        "queued_ms": queued_ms,
        "started_ms": None,
        "finished_ms": None,
        "exit_code": None,
        "job_dir": str(job_dir),
        "out_dir": str(out_dir),
        "out_rel": out_rel_str,
        "cmd": cmd_preview,
        "log_file": str(log_path),
        "cancel_file": str(cancel_file),
    }
    # Serialize with the detached submitter's initial queued record.
    with launch_gate():
        write_json_atomic(state_file, state)

    # Acquire per-job lock + global lane lock BEFORE touching out/ or _auto_optix.py!
    job_lock_path = job_dir / ".job.lock"
    job_lock_fh = None
    lane_lock_fh = None
    memory_limit_mib = spec.get("memory_limit_mib")
    job_obj = WindowsJobObject(memory_limit_mib=memory_limit_mib)
    lock_t0 = time.monotonic()
    lock_wait_s = 0.0
    exec_only_s = 0.0
    lock_acquired = False
    started_ms: int | None = None
    auto_optix_script: Path | None = None

    try:
        def announce_wait() -> None:
            if quiet_stdout:
                return
            queued = [q for q in read_queued_jobs() if q.get("run_id") != run_id and q.get("lane") == lane]
            holders = describe_active_holders("cpu" if is_cpu_lane else "heavy")
            extra = f" ({len(queued)} ahead)" if queued else ""
            _safe_write(
                sys.stderr,
                f"[render-worker:{socket.gethostname()}] Queued `{job_label}` on {lane} behind {holders}{extra}...\n",
            )

        require_pool(generation)
        skip_job_lock = bool(spec.get("skip_job_lock", False))
        if not skip_job_lock:
            job_lock_fh = acquire_job_lock(
                job_lock_path,
                wait_sec,
                job_label=job_label,
                run_id=run_id,
                queued_ms=queued_ms,
                cancel_file=cancel_file,
                on_wait=announce_wait,
                generation=generation,
            )
        state["waiting_for_job_lock"] = False
        if is_cpu_lane:
            _, cur_ram_free = memory_info_mib()
            slot_paths = cpu_slot_lock_paths(ram_free_mib=cur_ram_free)
            state["lane_slots"] = [lp.name for lp in slot_paths]
            state["waiting_for_lane"] = True
            write_json_atomic(state_file, state)
            lane_lock_fh, acquired_lp = acquire_any_lock(
                slot_paths,
                wait_sec,
                cancel_file=cancel_file,
                on_wait=announce_wait,
                generation=generation,
                lane_label="cpu-light",
                run_id=run_id,
                queued_ms=queued_ms,
                priority=priority,
                fifo_lane="cpu-light",
            )
            lane = acquired_lp.stem
            # Share CPU cores cleanly across concurrent cpu-light slots unless overridden.
            if len(slot_paths) > 1:
                per_slot_threads = str(max(2, (os.cpu_count() or 8) // len(slot_paths)))
                for var in ("OMP_NUM_THREADS", "OPENBLAS_NUM_THREADS", "MKL_NUM_THREADS", "NUMEXPR_NUM_THREADS", "RAYON_NUM_THREADS"):
                    env.setdefault(var, per_slot_threads)
        elif target_lock is not None:
            gpu_slot_paths = [target_lock]
            slot_fits = None
            if target_lock == LOCK_PATH and req_gpu_slots == 2:
                gpu_slot_paths.append(HEAVY_SLOT1_PATH)
                reserve_vram = int(spec.get("reserved_vram_mib", 3500))
                asked = int(spec.get("gpu_slots", 1)) >= 2
                slot_fits = {HEAVY_SLOT1_PATH: lambda: second_heavy_slot_fits(reserve_vram, asked, env)}
            paired = HEAVY_SLOT1_PATH if whole_gpu and HEAVY_SLOT1_PATH != LOCK_PATH else None
            state["lane_slots"] = [lp.name for lp in gpu_slot_paths]
            if paired:
                state["lane_slots"].append(paired.name)
            while True:
                state["waiting_for_lane"] = True
                write_json_atomic(state_file, state)
                lane_lock_fh, acquired_lp = acquire_any_lock(
                    gpu_slot_paths,
                    wait_sec,
                    deadline=lock_t0 + wait_sec if sys.platform == "darwin" else None,
                    cancel_file=cancel_file,
                    on_wait=announce_wait,
                    generation=generation,
                    lane_label="heavy",
                    run_id=run_id,
                    queued_ms=queued_ms,
                    priority=priority,
                    fifo_lane="heavy",
                    slot_fits=slot_fits,
                    paired_lock=paired,
                )
                lane = acquired_lp.stem
                if sys.platform != "darwin":
                    break
                # Memory may have changed since our last check. Revalidate
                # with the lane held, but release it before waiting for RAM.
                memory_limit_mib = mac_job_budget(spec, min_free_mib, lock_t0 + wait_sec, cancel_file, generation, wait=False)
                if memory_limit_mib is not None:
                    break
                release_lock(lane_lock_fh)
                lane_lock_fh = None
                state["waiting_for_lane"] = False
                write_json_atomic(state_file, state)
                mac_job_budget(spec, min_free_mib, lock_t0 + wait_sec, cancel_file, generation)
        elif sys.platform == "darwin":
            memory_limit_mib = mac_job_budget(spec, min_free_mib, lock_t0 + wait_sec, cancel_file, generation)
        state["waiting_for_lane"] = False
        require_pool(generation)
        lock_acquired = True
        lock_wait_s = round(time.monotonic() - lock_t0, 2)
        if lock_wait_s >= 1.0 and not quiet_stdout:
            _safe_write(
                sys.stderr,
                f"[render-worker:{socket.gethostname()}] Acquired {lane} for `{job_label}` after {lock_wait_s:.1f}s\n",
            )

        in_dir.mkdir(parents=True, exist_ok=True)
        staged_in_rel = spec.get("staged_in_rel")
        if staged_in_rel:
            promote_staged_inputs(
                (job_dir / str(staged_in_rel)).resolve(),
                in_dir,
                delete=bool(spec.get("staged_in_delete", False)),
                excludes=list(spec.get("staged_in_excludes") or []),
            )
        work_dir.mkdir(parents=True, exist_ok=True)

        if not use_shell:
            # A CPU rig or motion pass may use Blender alongside a whole-GPU job.
            if not (is_cpu_lane and kind in CPU_PROFILES):
                resolved, auto_optix_script = inject_blender_gpu(resolved, env, work_dir, run_id)
            cmd_display = " ".join(resolved)
        else:
            cmd_display = str(resolved)

        _, ram_free = memory_info_mib()
        disk_free = shutil.disk_usage(work_dir).free // MIB
        if ram_free is not None and ram_free < min_free_mib:
            raise SystemExit(
                f"Insufficient RAM on {socket.gethostname()}: {ram_free} MiB < {min_free_mib} MiB"
            )
        if disk_free < min_disk_mib:
            raise SystemExit(
                f"Insufficient disk on {socket.gethostname()}: {disk_free} MiB < {min_disk_mib} MiB"
            )

        if sys.platform == "darwin":
            mac_threads = str(mac_background_threads())
            for var in ("OMP_NUM_THREADS", "OPENBLAS_NUM_THREADS", "MKL_NUM_THREADS", "NUMEXPR_NUM_THREADS", "RAYON_NUM_THREADS", "CARGO_BUILD_JOBS"):
                env.setdefault(var, mac_threads)
            resolved = mac_background_command(resolved, use_shell, memory_limit_mib)
            use_shell = False
            cmd_display = " ".join(resolved)
        started_ms = int(time.time() * 1000)
        popen_kwargs: dict = {
            "cwd": cwd,
            "env": env,
            "shell": use_shell,
            "stdout": subprocess.PIPE,
            "stderr": subprocess.STDOUT,
            "text": True,
            "encoding": "utf-8",
            "errors": "replace",
        }
        if os.name != "nt":
            popen_kwargs["start_new_session"] = True
        else:
            popen_kwargs.update(hidden_windows_kwargs())

        with log_path.open("w", encoding="utf-8", errors="replace") as logf:
            header = f"[render-worker:{socket.gethostname()}:{lane}:{job_label}] cwd={cwd} cmd={cmd_display}\n"
            logf.write(header)
            logf.flush()
            with launch_gate():
                require_pool(generation)
                require_job_scope(spec, kind)
                if cancel_file.exists():
                    raise KeyboardInterrupt("Canceled before launch")
                # Even old specs may share out/ with a previous finished run.
                # Never clear it for a waiter that lost admission.
                if spec.get("clear_out", True) and out_dir.exists():
                    shutil.rmtree(out_dir, ignore_errors=True)
                out_dir.mkdir(parents=True, exist_ok=True)
                try:
                    proc = subprocess.Popen(resolved, **popen_kwargs)
                except OSError as exc:
                    err_msg = f"Could not start `{resolved[0] if not use_shell else cmd_display}`: {exc}"
                    logf.write(f"[render-worker:{socket.gethostname()}] ERROR: {err_msg}\n")
                    logf.flush()
                    if not quiet_stdout:
                        _safe_write(sys.stderr, f"[render-worker:{socket.gethostname()}] ERROR: {err_msg}\n")
                    finished_ms = int(time.time() * 1000)
                    code = 127 if isinstance(exc, FileNotFoundError) else 1
                    state.update(
                        {
                            "status": "failed",
                            "started_ms": started_ms,
                            "finished_ms": finished_ms,
                            "lock_wait_s": lock_wait_s,
                            "exec_s": 0.0,
                            "exit_code": code,
                            "error": err_msg,
                        }
                    )
                    write_json_atomic(state_file, state)
                    try:
                        shutil.copy2(log_path, latest_log)
                    except OSError:
                        pass
                    return code
                job_obj.assign(proc)

                active_payload = {
                    "submitted_by": spec.get("submitted_by"),
                    "run_id": run_id,
                    "job": job_label,
                    "owner": owner,
                    "priority": int(spec.get("priority", 50)),
                    "kind": kind,
                    "lane": lane.replace(".lock", ""),
                    "pid": proc.pid,
                    "worker_pid": os.getpid(),
                    "reserved_ram_mib": int(spec.get("reserved_ram_mib", 2560)),
                    "reserved_vram_mib": int(spec.get("reserved_vram_mib", 3500 if target_lock == LOCK_PATH else 0)),
                    "memory_limit_mib": int(memory_limit_mib) if memory_limit_mib else None,
                    "pool_worker": True,
                    "managed_by_pool": bool(spec.get("managed_by_pool", True)),
                    "whole_gpu": whole_gpu,
                    "started_ms": started_ms,
                    "cmd": cmd_display[:200],
                    "cancel_file": str(cancel_file),
                }
                write_json_atomic(active_file, active_payload)
            state.update(
                {
                    "status": "running",
                    "lane": lane.replace(".lock", ""),
                    "pid": proc.pid,
                    "started_ms": started_ms,
                    "lock_wait_s": lock_wait_s,
                    "cmd": cmd_display[:300],
                }
            )
            write_json_atomic(state_file, state)

            def pump_output() -> None:
                assert proc.stdout is not None
                stdout_alive = not quiet_stdout
                try:
                    for line in proc.stdout:
                        try:
                            logf.write(line)
                            logf.flush()
                        except Exception:
                            pass
                        if stdout_alive:
                            if not _safe_write(sys.stdout, line):
                                stdout_alive = False
                except Exception:
                    # Drain any remaining bytes so the child can never block on a full pipe.
                    try:
                        while proc.stdout.read(4096):
                            pass
                    except Exception:
                        pass
                finally:
                    proc.stdout.close()

            reader = threading.Thread(target=pump_output, daemon=True)
            reader.start()

            canceled = False
            timed_out = False
            exec_deadline = (time.monotonic() + timeout_secs) if timeout_secs is not None else None
            while proc.poll() is None:
                if cancel_file.exists():
                    canceled = True
                    msg = f"\n[render-worker:{socket.gethostname()}] Cancel requested for {run_id}; terminating process tree.\n"
                    try:
                        logf.write(msg)
                        logf.flush()
                    except Exception:
                        pass
                    if not quiet_stdout:
                        _safe_write(sys.stdout, msg)
                    terminate_tree(proc, job_obj)
                    break
                if exec_deadline is not None and time.monotonic() >= exec_deadline:
                    timed_out = True
                    msg = f"\n[render-worker:{socket.gethostname()}] Timeout ({int(timeout_secs)}s) reached for {run_id}; terminating process tree.\n"
                    try:
                        logf.write(msg)
                        logf.flush()
                    except Exception:
                        pass
                    if not quiet_stdout:
                        _safe_write(sys.stdout, msg)
                    terminate_tree(proc, job_obj)
                    break
                time.sleep(0.2)

            rc = proc.wait()
            reader.join(timeout=3.0)

        try:
            shutil.copy2(log_path, latest_log)
        except OSError:
            pass

        finished_ms = int(time.time() * 1000)
        final_rc = 130 if canceled else (124 if timed_out else rc)
        exec_only_s = round(max(0.0, (finished_ms - started_ms) / 1000.0), 2)
        final_status = (
            "canceled"
            if canceled
            else ("timed_out" if timed_out else ("done" if final_rc == 0 else "failed"))
        )
        state.update(
            {
                "status": final_status,
                "finished_ms": finished_ms,
                "lock_wait_s": lock_wait_s,
                "exec_s": exec_only_s,
                "exit_code": final_rc,
            }
        )
        if timed_out:
            state["error"] = f"Job timed out after {int(timeout_secs)}s"
        write_json_atomic(state_file, state)
        return final_rc

    except KeyboardInterrupt as exc:
        if not lock_acquired:
            lock_wait_s = round(time.monotonic() - lock_t0, 2)
            exec_only_s = 0.0
        elif started_ms is not None:
            exec_only_s = round(max(0.0, (time.time() * 1000 - started_ms) / 1000.0), 2)
        state.update(
            {
                "status": "canceled",
                "finished_ms": int(time.time() * 1000),
                "lock_wait_s": lock_wait_s,
                "exec_s": exec_only_s,
                "exit_code": 130,
                "error": str(exc),
            }
        )
        write_json_atomic(state_file, state)
        return 130
    except BaseException as exc:
        if not lock_acquired:
            lock_wait_s = round(time.monotonic() - lock_t0, 2)
            exec_only_s = 0.0
        elif started_ms is not None:
            exec_only_s = round(max(0.0, (time.time() * 1000 - started_ms) / 1000.0), 2)
        code = exc.code if isinstance(exc, SystemExit) and isinstance(exc.code, int) else 1
        state.update(
            {
                "status": "failed",
                "finished_ms": int(time.time() * 1000),
                "lock_wait_s": lock_wait_s,
                "exec_s": exec_only_s,
                "exit_code": code,
                "error": str(exc),
            }
        )
        write_json_atomic(state_file, state)
        raise
    finally:
        if not quiet_stdout:
            try:
                sys.stderr.write(
                    f"__RENDER_METRICS__ {json.dumps({'run_id': run_id, 'lock_wait_s': lock_wait_s, 'exec_s': exec_only_s})}\n"
                )
                sys.stderr.flush()
            except Exception:
                pass
        # Clean up this run's spec file + any stale job.*.json older than 24h.
        try:
            if job_file.name.startswith("job.") and job_file.name.endswith(".json"):
                job_file.unlink(missing_ok=True)
            stale_cut = time.time() - 86400.0
            for old_spec in job_dir.glob("job.*.json"):
                try:
                    if old_spec.stat().st_mtime < stale_cut:
                        old_spec.unlink(missing_ok=True)
                except OSError:
                    pass
        except OSError:
            pass
        if auto_optix_script is not None:
            try:
                auto_optix_script.unlink(missing_ok=True)
            except OSError:
                pass
        try:
            stage_marker(job_dir, run_id).unlink(missing_ok=True)
        except OSError:
            pass
        active_file.unlink(missing_ok=True)
        cancel_file.unlink(missing_ok=True)
        job_obj.close()
        if lane_lock_fh is not None:
            release_lock(lane_lock_fh)
        if job_lock_fh is not None:
            release_lock(job_lock_fh)


def cmd_submit(job_file: Path, run_id: str | None) -> int:
    generation = require_pool()
    spec = json.loads(job_file.read_text(encoding="utf-8"))
    job_dir = job_file.resolve().parent
    job_label = str(spec.get("job_name") or job_dir.name)
    run_id = run_id or str(spec.get("run_id") or f"{job_label}-{uuid.uuid4().hex[:8]}")

    STATE_ROOT.mkdir(parents=True, exist_ok=True)
    worker_script = Path(__file__).resolve()
    cmd = [sys.executable, str(worker_script), "exec", str(job_file.resolve()), "--run-id", run_id, "--quiet", "--generation", str(generation)]

    kwargs: dict = {
        "cwd": str(job_dir),
        "stdin": subprocess.DEVNULL,
        "stdout": subprocess.DEVNULL,
        "stderr": subprocess.DEVNULL,
        "close_fds": True,
    }
    if os.name == "nt":
        kwargs.update(hidden_windows_kwargs(detached=True))
    else:
        kwargs["start_new_session"] = True

    with launch_gate():
        require_pool(generation)
        try:
            proc = subprocess.Popen(cmd, **kwargs)
        except PermissionError:
            # Inside a Windows Job Object without JOB_OBJECT_LIMIT_BREAKAWAY_OK
            # (e.g. sshd or nested runners), CREATE_BREAKAWAY_FROM_JOB raises
            # WinError 5 (Access is denied); fall back without breakaway.
            CREATE_BREAKAWAY_FROM_JOB = 0x01000000
            if os.name == "nt" and (kwargs.get("creationflags", 0) & CREATE_BREAKAWAY_FROM_JOB):
                kwargs["creationflags"] &= ~CREATE_BREAKAWAY_FROM_JOB
                proc = subprocess.Popen(cmd, **kwargs)
            else:
                raise
        state_file = STATE_ROOT / f"{run_id}.json"
        out_rel_str = (
            str(spec["out_subdir"]).replace("\\", "/").strip("/")
            if spec.get("out_subdir")
            else "out"
        )
        owner = str(spec.get("owner") or os.environ.get("CL_JOB_OWNER") or "render-offload")
        if not state_file.exists():
            write_json_atomic(
                state_file,
                {
                    "submitted_by": spec.get("submitted_by"),
                    "run_id": run_id,
                    "job": job_label,
                    "owner": owner,
                    "kind": infer_job_kind(spec, (spec.get("argv") or [None])[0]),
                    "priority": int(spec.get("priority", 50)),
                    "whole_gpu": bool(spec.get("whole_gpu", False)),
                    **queued_reservations(spec),
                    "status": "queued",
                    "worker_pid": proc.pid,
                    "pid": None,
                    "queued_ms": int(time.time() * 1000),
                    "job_dir": str(job_dir),
                    "out_dir": str((job_dir / out_rel_str).resolve()),
                    "out_rel": out_rel_str,
                    "cmd": (" ".join(str(a) for a in (spec.get("argv") or [])) or str(spec.get("shell_command") or ""))[:300],
                    "log_file": str(job_dir / f"job.{run_id}.log"),
                    "cancel_file": str(ACTIVE_JOBS_DIR / f"{run_id}.cancel"),
                },
            )
    print(
        json.dumps(
            {
                "run_id": run_id,
                "job": job_label,
                "owner": owner,
                "out_rel": out_rel_str,
                "worker_pid": proc.pid,
                "state_file": str(state_file),
                "log_file": str(job_dir / f"job.{run_id}.log"),
            },
            indent=2,
        )
    )
    return 0


def cmd_jobs(limit: int) -> int:
    active = read_active_jobs(clean_stale=True)
    recent: list[dict] = []
    if STATE_ROOT.is_dir():
        files = sorted(STATE_ROOT.glob("*.json"), key=lambda p: p.stat().st_mtime, reverse=True)
        for f in files[:limit]:
            try:
                data = json.loads(f.read_text(encoding="utf-8"))
            except Exception:
                continue
            if data.get("status") in ("queued", "running"):
                wpid = int(data.get("worker_pid") or 0)
                if wpid and not is_pid_alive(wpid):
                    data["status"] = "lost"
            recent.append(data)
    print(json.dumps({"active": active, "recent": recent}, indent=2))
    return 0


def cmd_job_status(run_id: str) -> int:
    state_file = STATE_ROOT / f"{run_id}.json"
    if not state_file.is_file():
        print(json.dumps({"error": f"Unknown run_id: {run_id}", "not_found": True}, indent=2))
        return 1
    data = json.loads(state_file.read_text(encoding="utf-8"))
    if data.get("status") in ("queued", "waiting", "running"):
        wpid = int(data.get("worker_pid") or 0)
        if wpid and not is_pid_alive(wpid):
            data["status"] = "lost"
    print(json.dumps(data, indent=2))
    return 0


def cmd_logs(run_id: str, tail: int) -> int:
    state_file = STATE_ROOT / f"{run_id}.json"
    if not state_file.is_file():
        raise SystemExit(f"Unknown run_id: {run_id}")
    data = json.loads(state_file.read_text(encoding="utf-8"))
    log_path = Path(data.get("log_file") or "")
    if not log_path.is_file():
        _safe_write(sys.stdout, "(no log output yet)\n")
        return 0
    lines = log_path.read_text(encoding="utf-8", errors="replace").splitlines()
    for line in lines[-tail:] if tail > 0 else lines:
        _safe_write(sys.stdout, line + "\n")
    return 0


def cmd_cancel(target: str) -> int:
    ACTIVE_JOBS_DIR.mkdir(parents=True, exist_ok=True)
    # Collect all live active + queued runs keyed by run_id.
    live_by_id: dict[str, dict] = {}
    for q in read_queued_jobs():
        rid = str(q.get("run_id") or "")
        if rid:
            live_by_id[rid] = {
                "run_id": rid,
                "job": str(q.get("job") or ""),
                "owner": str(q.get("owner") or "unknown"),
                "status": str(q.get("status") or "queued"),
                "cancel_file": str(q.get("cancel_file") or (ACTIVE_JOBS_DIR / f"{rid}.cancel")),
            }
    for job in read_active_jobs(clean_stale=True):
        rid = str(job.get("run_id") or "")
        if rid:
            live_by_id[rid] = {
                "run_id": rid,
                "job": str(job.get("job") or ""),
                "owner": str(job.get("owner") or "unknown"),
                "status": "running",
                "cancel_file": str(job.get("cancel_file") or (ACTIVE_JOBS_DIR / f"{rid}.cancel")),
            }

    # Exact run_id match always wins cleanly.
    if target in live_by_id:
        match = live_by_id[target]
        cf = Path(match["cancel_file"])
        cf.parent.mkdir(parents=True, exist_ok=True)
        cf.write_text("cancel\n", encoding="utf-8")
        print(json.dumps({"target": target, "canceled": [target]}, indent=2))
        return 0

    # Otherwise match by job name across both running and queued jobs.
    by_name = [m for m in live_by_id.values() if m["job"] == target]
    if len(by_name) > 1:
        ids = ", ".join(f"{m['run_id']} ({m['status']}, owner={m['owner']})" for m in by_name)
        print(
            json.dumps(
                {
                    "target": target,
                    "canceled": [],
                    "ambiguous": True,
                    "matches": [
                        {
                            "run_id": m["run_id"],
                            "job": m["job"],
                            "status": m["status"],
                            "owner": m["owner"],
                        }
                        for m in by_name
                    ],
                    "error": f"Multiple live runs match job `{target}`: {ids}. Pass a specific run_id instead.",
                },
                indent=2,
            )
        )
        return 2
    if len(by_name) == 1:
        match = by_name[0]
        cf = Path(match["cancel_file"])
        cf.parent.mkdir(parents=True, exist_ok=True)
        cf.write_text("cancel\n", encoding="utf-8")
        print(json.dumps({"target": target, "canceled": [match["run_id"]]}, indent=2))
        return 0

    print(json.dumps({"target": target, "canceled": []}, indent=2))
    return 1


def cmd_setup_py_sci(packages: list[str]) -> int:
    env = build_env()
    uv_bin = shutil.which("uv", path=env.get("PATH"))
    if not uv_bin:
        raise SystemExit("uv not found on PATH")
    pkgs = packages or DEFAULT_SCI_PACKAGES
    PY_SCI_DIR.parent.mkdir(parents=True, exist_ok=True)
    if not py_sci_python():
        subprocess.run(
            [uv_bin, "venv", "--python", sys.executable, str(PY_SCI_DIR)],
            env=env,
            check=True,
            **hidden_windows_kwargs(),
        )
    sci_py = py_sci_python()
    assert sci_py is not None
    subprocess.run(
        [uv_bin, "pip", "install", "--python", str(sci_py), *pkgs],
        env=env,
        check=True,
        **hidden_windows_kwargs(),
    )
    print(json.dumps({"py_sci": str(sci_py), "packages": pkgs}, indent=2))
    return 0


def cmd_seed(src_job: str, dst_job: str) -> int:
    src_in = STAGING_ROOT / src_job / "in"
    dst_in = STAGING_ROOT / dst_job / "in"
    if not src_in.is_dir():
        print(json.dumps({"seeded": False, "reason": f"source job not found: {src_job}"}))
        return 0
    dst_in.mkdir(parents=True, exist_ok=True)
    copied = 0
    copied_bytes = 0
    for f in src_in.rglob("*"):
        if not f.is_file():
            continue
        rel = f.relative_to(src_in)
        target = dst_in / rel
        if target.exists():
            continue
        target.parent.mkdir(parents=True, exist_ok=True)
        try:
            shutil.copy2(f, target)
            copied += 1
            copied_bytes += f.stat().st_size
        except OSError:
            continue
    print(
        json.dumps(
            {
                "seeded": True,
                "src": src_job,
                "dst": dst_job,
                "files": copied,
                "mb": round(copied_bytes / MIB, 1),
            }
        )
    )
    return 0


def cmd_prune(older_than_hours: float, dry_run: bool, force: bool, max_gb: float | None = None) -> int:
    STAGING_ROOT.mkdir(parents=True, exist_ok=True)
    active = read_active_jobs(clean_stale=True)
    queued = read_queued_jobs()
    now = time.time()
    cutoff = now - max(0.0, older_than_hours) * 3600.0
    protected = (
        {"rubicon-runtime", "_runs", "_shared"}
        | {str(j.get("job")) for j in active}
        | {str(q.get("job")) for q in queued}
    )
    removed = []
    kept = []
    evictable: list[tuple[float, int, Path]] = []

    for entry in sorted(STAGING_ROOT.iterdir()):
        if not entry.is_dir():
            continue
        if entry.name in protected:
            kept.append({"job": entry.name, "reason": "protected"})
            continue
        if not force and probe_lock_busy(entry / ".job.lock"):
            kept.append({"job": entry.name, "reason": "in-use"})
            continue
        newest = entry.stat().st_mtime
        size_bytes = 0
        for f in entry.rglob("*"):
            try:
                st = f.stat()
                if st.st_mtime > newest:
                    newest = st.st_mtime
                if f.is_file():
                    size_bytes += st.st_size
            except OSError:
                continue
        age_hours = round((now - newest) / 3600.0, 2)
        size_mb = round(size_bytes / MIB, 1)
        if newest < cutoff:
            if not dry_run:
                shutil.rmtree(entry, ignore_errors=True)
            removed.append({"job": entry.name, "age_hours": age_hours, "size_mb": size_mb, "reason": "age"})
        else:
            evictable.append((newest, size_bytes, entry))

    if max_gb is not None and max_gb > 0:
        budget_bytes = int(max_gb * 1024 * MIB)
        evictable.sort(key=lambda t: t[0])
        total_kept_bytes = sum(t[1] for t in evictable)
        remaining = []
        for newest, size_bytes, entry in evictable:
            age_hours = round((now - newest) / 3600.0, 2)
            size_mb = round(size_bytes / MIB, 1)
            if total_kept_bytes > budget_bytes:
                if not dry_run:
                    shutil.rmtree(entry, ignore_errors=True)
                total_kept_bytes -= size_bytes
                removed.append({"job": entry.name, "age_hours": age_hours, "size_mb": size_mb, "reason": "max-gb"})
            else:
                remaining.append({"job": entry.name, "age_hours": age_hours, "size_mb": size_mb})
        kept.extend(remaining)
    else:
        for newest, size_bytes, entry in evictable:
            kept.append(
                {
                    "job": entry.name,
                    "age_hours": round((now - newest) / 3600.0, 2),
                    "size_mb": round(size_bytes / MIB, 1),
                }
            )

    # Also prune old per-run subdirs (`<job>/runs/<run_id>`) inside kept/protected job folders.
    live_run_ids = {str(j.get("run_id")) for j in active} | {str(q.get("run_id")) for q in queued}
    if not dry_run:
        for entry in STAGING_ROOT.iterdir():
            runs_dir = entry / "runs"
            if not runs_dir.is_dir():
                continue
            for rdir in runs_dir.iterdir():
                if not rdir.is_dir() or rdir.name in live_run_ids:
                    continue
                try:
                    if rdir.stat().st_mtime < cutoff:
                        shutil.rmtree(rdir, ignore_errors=True)
                except OSError:
                    pass

    # Also prune old run state files older than max(older_than_hours, 24h) cutoff.
    state_cutoff = min(cutoff, now - 24.0 * 3600.0)
    if STATE_ROOT.is_dir() and not dry_run:
        for sf in STATE_ROOT.glob("*.json"):
            try:
                if sf.stat().st_mtime < state_cutoff:
                    sf.unlink(missing_ok=True)
            except OSError:
                pass

    print(
        json.dumps(
            {
                "dry_run": dry_run,
                "older_than_hours": older_than_hours,
                "max_gb": max_gb,
                "reclaimed_mb": round(sum(r["size_mb"] for r in removed), 1),
                "removed": removed,
                "kept": kept,
            },
            indent=2,
        )
    )
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="action", required=True)
    sub.add_parser("status")

    ex = sub.add_parser("exec")
    ex.add_argument("job_file", type=Path)
    ex.add_argument("--run-id", default=None)
    ex.add_argument("--quiet", action="store_true")
    ex.add_argument("--generation", type=int, help=argparse.SUPPRESS)

    sm = sub.add_parser("submit")
    sm.add_argument("job_file", type=Path)
    sm.add_argument("--run-id", default=None)

    jb = sub.add_parser("jobs")
    jb.add_argument("--limit", type=int, default=20)

    js = sub.add_parser("job-status")
    js.add_argument("run_id")

    lg = sub.add_parser("logs")
    lg.add_argument("run_id")
    lg.add_argument("--tail", type=int, default=80)

    cn = sub.add_parser("cancel")
    cn.add_argument("target")

    sp = sub.add_parser("setup-py-sci")
    sp.add_argument("--packages", nargs="*", default=[])

    sd = sub.add_parser("seed")
    sd.add_argument("src_job")
    sd.add_argument("dst_job")

    ps = sub.add_parser("prepare-stage")
    ps.add_argument("job_name")
    ps.add_argument("run_id")
    ps.add_argument("--shared", default=None)
    ps.add_argument("--direct", action="store_true", help="Always upload straight into in/ (used by pool map)")

    pr = sub.add_parser("prune")
    pr.add_argument("--older-than-hours", type=float, default=24.0)
    pr.add_argument("--max-gb", type=float, default=None)
    pr.add_argument("--dry-run", action="store_true")
    pr.add_argument("--force", action="store_true")

    args = parser.parse_args()
    if args.action == "status":
        return cmd_status()
    if args.action == "exec":
        return cmd_exec(args.job_file, run_id=args.run_id, quiet_stdout=args.quiet, generation=args.generation)
    if args.action == "submit":
        return cmd_submit(args.job_file, args.run_id)
    if args.action == "jobs":
        return cmd_jobs(args.limit)
    if args.action == "job-status":
        return cmd_job_status(args.run_id)
    if args.action == "logs":
        return cmd_logs(args.run_id, args.tail)
    if args.action == "cancel":
        return cmd_cancel(args.target)
    if args.action == "setup-py-sci":
        return cmd_setup_py_sci(args.packages)
    if args.action == "seed":
        return cmd_seed(args.src_job, args.dst_job)
    if args.action == "prepare-stage":
        return cmd_prepare_stage(args.job_name, args.run_id, args.shared, direct=args.direct)
    if args.action == "prune":
        return cmd_prune(args.older_than_hours, args.dry_run, args.force, args.max_gb)
    return 2


if __name__ == "__main__":
    sys.exit(main())
