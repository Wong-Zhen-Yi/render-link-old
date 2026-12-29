"""Tests for render-worker.py's resource policy and settled run index.

Run with `python3 scripts/render-offload/test_render_worker.py` (`py -3` on Windows).
The home folder is a temporary one, so real run records are never touched.
"""

import contextlib
import importlib.machinery
import importlib.util
import io
import json
import os
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from pathlib import Path
from unittest import mock

WORKER = Path(__file__).with_name("render-worker.py")


class WorkerTestCase(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.home = Path(tmp.name).resolve()
        env = mock.patch.dict(os.environ, {"HOME": tmp.name, "USERPROFILE": tmp.name})
        env.start()
        self.addCleanup(env.stop)
        os.environ.pop("ASSET_GALLERY_LOCK", None)
        self.w = self.new_process()
        self.runs = self.w.STATE_ROOT
        self.runs.mkdir(parents=True)

    def new_process(self):
        """A fresh module, which starts with nothing in memory like a new worker process."""
        spec = importlib.util.spec_from_file_location("render_worker", WORKER)
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
        self.assertTrue(module.STATE_ROOT.resolve().is_relative_to(self.home))
        self.assertTrue(module.ACTIVE_JOBS_DIR.resolve().is_relative_to(self.home))
        return module


class ParticipationTest(WorkerTestCase):
    def setUp(self):
        super().setUp()
        self.setting = self.w.ALTERRA_DIR / "pool-participation.json"
        self.w.ALTERRA_DIR.mkdir(parents=True)
        self.cl = os.environ.get("RL_TEST_POOL_BINARY")

    def switch(self, enabled):
        if self.cl:
            return self.pool("participation", "on" if enabled else "off")
        with self.w.launch_gate():
            old = json.loads(self.setting.read_text()) if self.setting.exists() else {"generation": 0}
            self.w.write_json_atomic(self.setting, {"enabled": enabled, "generation": old["generation"] + 1})

    def pool(self, *args):
        result = subprocess.run([self.cl, "pool", *args], capture_output=True, text=True, timeout=15)
        self.assertEqual(result.returncode, 0, result.stderr)
        return json.loads(result.stdout)

    def spec(self, name, body, **extra):
        path = self.home / "rl-renders" / name / "spec.json"
        self.w.write_json_atomic(path, {
            "argv": [self.w.sys.executable, "-c", "from pathlib import Path; " + body],
            "run_id": name, "out_subdir": f"runs/{name}/out", "kind": "render",
            "min_free_mib": 0, "min_disk_mib": 0, "reserved_ram_mib": 0,
            "wait_lock": 12, "timeout_secs": 25, **extra,
        })
        return path

    def wait_for(self, path, statuses):
        deadline = time.monotonic() + 18
        state = {}
        while time.monotonic() < deadline:
            if path.exists():
                state = json.loads(path.read_text(encoding="utf-8"))
                if state["status"] in statuses:
                    return state
                if state["status"] in ("failed", "canceled", "timed_out", "done"):
                    break
            time.sleep(0.05)
        self.fail(f"expected {path} to reach {statuses}, got {state}")

    def submit_worker(self, spec):
        completed = subprocess.run([self.w.sys.executable, str(WORKER), "submit", str(spec)],
                                   capture_output=True, text=True, timeout=15)
        self.assertEqual(completed.returncode, 0, completed.stderr)

    @unittest.skipIf(os.name == "nt", "legacy controller uses Linux flock")
    def test_legacy_controller_skips_disabled_workers_including_remote_only_fallback(self):
        import runpy
        legacy = runpy.run_path(str(WORKER.with_name("render-offload")))
        self.switch(False)
        self.assertIsNone(legacy["local_generation"]())
        statuses = {name: dict(name=name, online=True, hosting=True, pool_enabled=False)
                    for name in ("room-pc", "ubuntu")}
        for target, kind in [("auto", "render"), ("auto", "compute"), ("room-pc", "compute")]:
            with self.assertRaises(SystemExit):
                legacy["pick_worker"](statuses, requested=target, kind=kind, min_free_mib=0, min_vram_mib=0)
        statuses["room-pc"]["pool_enabled"] = True
        self.assertEqual(legacy["pick_worker"](statuses, requested="auto", min_free_mib=0, min_vram_mib=0),
                         "room-pc")

    def test_idle_disable_survives_restart_and_blocks_old_clients_even_without_locks(self):
        self.assertEqual(self.w.pool_generation(), 0)
        spec = self.spec("next", "Path('unexpected').touch()", lock_mode="none", skip_job_lock=True)
        status = self.switch(False)
        if self.cl:
            self.assertFalse(status["enabled"] or status["finishing"])
        worker = self.new_process()
        for fn, args in [(worker.cmd_exec, (spec,)), (worker.cmd_submit, (spec, None)),
                         (worker.cmd_prepare_stage, ("another", "id"))]:
            with self.assertRaisesRegex(SystemExit, "Compute pool"):
                fn(*args)
        output = io.StringIO()
        with contextlib.redirect_stdout(output):
            worker.cmd_status()
        self.assertFalse(json.loads(output.getvalue())["pool_enabled"])
        self.assertFalse((spec.parent / "unexpected").exists())
        self.switch(True)
        self.assertIsNotNone(self.new_process().pool_generation())
        self.setting.write_text('{"enabled":true}')
        self.assertIsNone(worker.pool_generation())

    def test_disable_between_lane_and_spawn_then_reenable_does_not_resurrect_waiter(self):
        spec = self.spec("racing", "Path('unexpected').touch()", lock_mode="none")
        previous = spec.parent / "runs/racing/out/frame.png"
        previous.parent.mkdir(parents=True)
        previous.write_bytes(b"previous")
        def change(*args):
            self.switch(False)
            self.switch(True)
            return args[0], None
        with mock.patch.object(self.w, "inject_blender_gpu", side_effect=change), \
             mock.patch.object(self.w, "mac_job_budget", return_value=1024):
            with self.assertRaisesRegex(SystemExit, "Compute pool"):
                self.w.cmd_exec(spec, quiet_stdout=True)
        self.assertFalse((spec.parent / "unexpected").exists())
        self.assertEqual(json.loads((self.runs / "racing.json").read_text())["status"], "failed")
        self.assertEqual(previous.read_bytes(), b"previous")

    def test_mid_render_drains_and_publishes_result_without_starting_queued_job(self):
        current = self.spec("current", """import time
for _ in range(400):
    if Path('finish').exists(): break
    time.sleep(0.05)
Path(r'{out}/frame.png').write_bytes(b'finished frame')
""", submitted_by="studio")
        next_job = self.spec("next", "Path('unexpected').touch()", submitted_by="studio")
        self.submit_worker(current)
        try:
            self.wait_for(self.runs / "current.json", ["running"])
            self.submit_worker(next_job)
            queued = self.wait_for(self.runs / "next.json", ["queued"])
            self.assertEqual(queued["submitted_by"], "studio")
            active = json.loads((self.w.ACTIVE_JOBS_DIR / "current.json").read_text(encoding="utf-8"))
            self.assertEqual(active["submitted_by"], "studio")
            status = self.switch(False)
            if self.cl:
                self.assertTrue(status["finishing"])
                self.assertFalse(status["enabled"])
            self.wait_for(self.runs / "next.json", ["failed"])
            self.assertFalse((next_job.parent / "unexpected").exists())
        finally:
            (current.parent / "finish").touch()
        self.wait_for(self.runs / "current.json", ["done"])
        output = io.StringIO()
        with contextlib.redirect_stdout(output):
            self.new_process().cmd_job_status("current")
        result = json.loads(output.getvalue())
        self.assertEqual(result["exit_code"], 0)
        self.assertEqual((current.parent / result["out_rel"] / "frame.png").read_bytes(), b"finished frame")
        if self.cl:
            self.assertFalse(self.pool("participation")["finishing"])
        self.assertIsNone(self.new_process().pool_generation())

    def test_native_status_and_auto_map_respect_off_with_no_scheduler_config(self):
        if not self.cl:
            self.skipTest("cargo test supplies the native binary")
        os.environ.pop("RL_GUARD_STATE_DIR", None)
        self.switch(False)
        status = self.pool("status", "--json")
        self.assertFalse(status["local"]["pool_enabled"])
        self.assertTrue(status["local"]["guard"]["holding_new_jobs"])
        self.assertEqual(status["remotes"], [])
        for args in (["run", "--target", "auto"], ["map", "--items", "a,b", "--split"],
                     ["worker-exec"]):
            command = [self.cl, "pool", *args, "--", self.w.sys.executable, "-c", "pass"]
            rejected = subprocess.run(command, capture_output=True, timeout=15)
            self.assertNotEqual(rejected.returncode, 0)
            expected = b"no eligible workers" if args[0] == "map" else b"out of the compute pool"
            self.assertIn(expected, rejected.stderr.lower())
        self.switch(True)
        self.assertTrue(self.pool("status", "--json")["local"]["pool_enabled"])

    @unittest.skipUnless(os.environ.get("RL_TEST_POOL_BINARY"), "needs the native binary")
    def test_oversized_waiter_cannot_stall_smaller_jobs_or_hold_the_lane_after_cancel(self):
        os.environ["RL_GUARD_FAKE_FREE_MIB"] = "16384"
        os.environ.pop("RL_GUARD_STATE_DIR", None)
        args = ["--target", "local", "--lock", "cpu", "--memory-limit-mib", "0", "--json"]
        command = ["--", self.w.sys.executable, "-c", "pass"]
        native = self.home / ".cache/render-link/pool-runs"
        head = self.pool("submit", *args, "--job", "large", "--wait", "30", "--priority", "90",
                         "--reserve-ram-mib", "32768", *command)["run_id"]
        try:
            self.wait_for(native / (head + ".json"), ["waiting"])
            next_job = self.pool("run", *args, "--kind", "audio", "--wait", "8", *command)
            self.assertEqual(next_job["exit_code"], 0)
            self.assertEqual(json.loads((native / (head + ".json")).read_text())["status"], "waiting")
        finally:
            self.pool("cancel", head, "--json")
        self.wait_for(native / (head + ".json"), ["canceled"])
        self.assertFalse((self.w.ALTERRA_DIR / "waiting-jobs" / (head + ".json")).exists())
        self.assertEqual(self.pool("run", *args, "--wait", "3", *command)["exit_code"], 0)

    @unittest.skipUnless(os.environ.get("RL_TEST_POOL_BINARY"), "needs the native binary")
    def test_next_job_runs_after_timeout_or_failure(self):
        os.environ["RL_GUARD_FAKE_FREE_MIB"] = "16384"
        os.environ.pop("RL_GUARD_STATE_DIR", None)
        args = ["--target", "local", "--lock", "cpu", "--memory-limit-mib", "0", "--json"]
        command = ["--", self.w.sys.executable, "-c"]
        native = self.home / ".cache/render-link/pool-runs"
        first = self.pool("submit", *args, "--timeout", "1", *command, "import time; time.sleep(15)")
        self.wait_for(native / (first["run_id"] + ".json"), ["running"])
        queued = self.pool("submit", *args, "--wait", "9", *command, "raise SystemExit(3)")
        self.wait_for(native / (first["run_id"] + ".json"), ["timed_out"])
        failed = self.wait_for(native / (queued["run_id"] + ".json"), ["failed"])
        self.assertEqual(failed["exit_code"], 3)
        self.assertEqual(self.pool("run", *args, "--wait", "3", *command, "pass")["exit_code"], 0)

    def test_native_submit_wait_collects_while_off_and_rejects_new_work(self):
        if not self.cl:
            self.skipTest("cargo test supplies the native binary")
        os.environ["RL_GUARD_FAKE_FREE_MIB"] = "16384"
        os.environ.pop("RL_GUARD_STATE_DIR", None)
        release = self.home / "release"
        body = """from pathlib import Path
import time, sys
for _ in range(400):
    if Path(sys.argv[1]).exists(): break
    time.sleep(0.05)
Path(sys.argv[2]).write_bytes(b'complete')
"""
        args = ["--target", "local", "--json", "--memory-limit-mib", "0", "--local-min-free-mib", "0",
                "--", self.w.sys.executable, "-c"]
        native = self.home / ".cache" / "render-link" / "pool-runs"
        first = self.pool("submit", *args, body, str(release), "{out}/image.png")
        try:
            self.wait_for(native / (first["run_id"] + ".json"), ["running"])
            second = self.pool("submit", *args, "raise Exception('must not start')")
            self.wait_for(native / (second["run_id"] + ".json"), ["waiting"])
            self.assertTrue(self.switch(False)["finishing"])
            rejected = self.wait_for(native / (second["run_id"] + ".json"), ["failed"])
            self.assertIsNone(rejected["pid"])
            for mode in ("run", "submit"):
                failed = subprocess.run([self.cl, "pool", mode, *args, "pass"], capture_output=True, timeout=10)
                self.assertNotEqual(failed.returncode, 0)
                self.assertIn(b"out of the compute pool", failed.stderr)
        finally:
            release.touch()
        dest = self.home / "collected"
        result = self.pool("wait", first["run_id"], "--out", str(dest), "--json")
        self.assertEqual(result["status"], "done")
        self.assertEqual((dest / "image.png").read_bytes(), b"complete")
        self.assertFalse(self.pool("participation")["finishing"])
        self.switch(True)
        self.assertEqual(self.pool("run", *args, "pass")["exit_code"], 0)


@unittest.skipUnless(os.environ.get("RL_TEST_POOL_BINARY"), "cargo test supplies the native binary")
class NativeAdmissionTest(WorkerTestCase):
    def setUp(self):
        super().setUp()
        os.environ.pop("RL_GUARD_STATE_DIR", None)
        os.environ["RL_GUARD_FAKE_FREE_MIB"] = "16384"
        self.cl = os.environ["RL_TEST_POOL_BINARY"]

    def command(self, *opts, body="pass", wait=0):
        return [self.cl, "pool", "run", "--target", "local", "--kind", "test",
                "--local-min-free-mib", "0", "--memory-limit-mib", "0", "--wait", str(wait),
                *opts, "--", self.w.sys.executable, "-c", body]

    def attempt(self, *opts, allowed=True):
        result = subprocess.run(self.command(*opts), capture_output=True, text=True, timeout=15)
        self.assertEqual(result.returncode == 0, allowed, result.stderr or result.stdout)
        if not allowed:
            self.assertRegex(result.stderr, "timed out|load guard refused")

    def test_live_but_stalled_predecessor_cannot_block_an_idle_lane_forever(self):
        os.environ["ASSET_GALLERY_LOCK"] = str(self.w.LOCK_PATH)
        record = {"run_id": "stalled", "job": "stalled", "kind": "rig", "pid": os.getpid(),
                  "owner": "test", "priority": 90, "reason": "queued for worker lane",
                  "lane": "heavy", "queued_ms": 1, "reserved_ram_mib": 1024,
                  "reserved_vram_mib": 0, "whole_gpu": False}
        self.w.write_json_atomic(self.w.ALTERRA_DIR / "waiting-jobs/stalled.json", record)
        self.attempt("--lock", "cpu", allowed=False)
        result = subprocess.run(self.command("--lock", "cpu", wait=7), capture_output=True, timeout=12)
        self.assertEqual(result.returncode, 0, result.stderr)

    @unittest.skipUnless(sys.platform.startswith("linux"), "Linux GPU probe fixture")
    def test_hung_gpu_probe_does_not_wedge_cpu_admission(self):
        marker = self.home / "probed"
        probe = self.home / "nvidia-smi"
        probe.write_text('#!/bin/sh\ntouch "$HOME/probed"\nexec sleep 30\n')
        probe.chmod(0o755)
        os.environ["PATH"] = str(self.home) + os.pathsep + os.environ["PATH"]
        result = subprocess.run(self.command("--lock", "cpu"), capture_output=True, timeout=8)
        self.assertTrue(marker.exists())
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_whole_gpu_does_not_wait_for_render_queued_behind_its_lock(self):
        # A queued Python worker cannot run until this native job releases heavy.lock.
        self.w.write_json_atomic(self.runs / "render.json", {
            "run_id": "render", "job": "render", "status": "queued", "kind": "render",
            "worker_pid": os.getpid(), "waiting_for_lane": True, "reserved_vram_mib": 3500,
        })
        os.environ["ASSET_GALLERY_LOCK"] = str(self.w.LOCK_PATH)
        self.attempt("--lock", "gpu", "--whole-gpu")

    def test_new_reservation_closes_stale_idle_snapshot_until_active_handoff(self):
        # Admission must see a just-accepted import before the next guard tick.
        snap = json.loads(subprocess.check_output([self.cl, "pool", "status", "--json"]))["local"]["guard"]
        os.environ.pop("RL_GUARD_FAKE_FREE_MIB")
        self.w.write_json_atomic(self.w.ALTERRA_DIR / "guard-state.json", snap)
        record = {"run_id": "import", "job": "import", "kind": "build", "pid": os.getpid(),
                  "owner": "test", "priority": 50, "reason": "starting local job", "queued_ms": 1,
                  "reserved_ram_mib": 1024, "reserved_vram_mib": 64, "whole_gpu": False}
        waiting = self.w.ALTERRA_DIR / "waiting-jobs/import.json"
        self.w.write_json_atomic(waiting, record)
        self.attempt("--lock", "gpu", "--whole-gpu", allowed=False)
        active = self.w.ACTIVE_JOBS_DIR / "import.json"
        self.w.write_json_atomic(active, record)
        waiting.unlink()
        self.attempt("--lock", "gpu", "--whole-gpu", allowed=False)
        active.unlink()
        self.attempt("--lock", "gpu", "--whole-gpu")

    def test_native_overlap_and_worker_locks(self):
        split = self.w.sys.platform != "darwin"
        release = self.home / "release"
        body = f"""from pathlib import Path
import time
for _ in range(600):
    if Path({str(release)!r}).exists(): break
    time.sleep(0.05)
"""
        with subprocess.Popen(self.command("--lock", "gpu", "--whole-gpu", body=body),
                              stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True) as gpu:
            try:
                deadline = time.monotonic() + 10
                while not list(self.w.ACTIVE_JOBS_DIR.glob("*.json")):
                    if gpu.poll() is not None or time.monotonic() > deadline:
                        self.fail("GPU command never started")
                    time.sleep(0.05)
                self.assertTrue(self.w.probe_lock_busy(self.w.LOCK_PATH))
                self.attempt("--lock", "cpu", allowed=split)
                self.attempt("--lock", "gpu", allowed=False)
                self.attempt("--lock", "cpu", "--reserve-vram-mib", "64", allowed=False)
                self.attempt("--lock", "cpu", "--reserve-ram-mib", "15000", allowed=False)
                self.assertTrue(self.w.probe_lock_busy(self.w.HEAVY_SLOT1_PATH))
            finally:
                release.touch()
                _, stderr = gpu.communicate(timeout=10)
            self.assertEqual(gpu.returncode, 0, stderr)
        self.attempt("--lock", "cpu", "--reserve-vram-mib", "64")


class WorkloadProfileTest(WorkerTestCase):
    def test_explicit_workload_takes_precedence_over_the_executable(self):
        for kind in ("bob", "rig", "motion", "mesh", "voice", "llm", "audio", "unreal-build",
                     "unreal-headless", "blender", "compute", "render"):
            with self.subTest(kind=kind):
                self.assertEqual(self.w.infer_job_kind({"kind": kind}, "ffmpeg"), kind)
        self.assertEqual(self.w.infer_job_kind({"kind": " TTS "}, "python"), "voice")
        self.assertEqual(self.w.infer_job_kind({"kind": "Rigging"}, "blender"), "rig")

    def test_inference_accepts_worker_and_controller_paths(self):
        # The legacy CLI and remote worker are deployed as separate standalone scripts.
        if os.name != "nt":
            import runpy
            legacy = runpy.run_path(str(WORKER.with_name("render-offload")))
        for argv, expected in (
            ([r"C:\Program Files\Bob\BOB.EXE", "codex"], "bob"),
            (["{bob}", "codex"], "bob"),
            (["/bin/gltfpack"], "mesh"),
            ([r"C:\Tools\gltf-transform.cmd"], "mesh"),
            (["dotnet", "Engine/UnrealBuildTool.dll"], "unreal-build"),
            (["Tools/ue.sh", "build"], "unreal-build"),
            (["bash", r"Tools\ue.sh", "BUILD"], "unreal-build"),
            ([r"C:\UE\UnrealEditor-Cmd.exe", "Project.uproject", "-NullRHI"], "unreal-headless"),
            (["bash", "Tools/ue.sh", "shot"], "unreal"),
            (["UnrealEditor", "-nullrhi-disabled"], "unreal"),
            (["python", "script.py", "-nullrhi"], "compute"),
            (["/bin/ollama", "run"], "llm"),
            (["ollama", "list"], "compute"),
            ([r"C:\LLM\llama-cli.exe"], "llm"),
            (["/bin/piper"], "voice"),
            (["blender"], "render"),
            (["ffmpeg"], "encode"),
        ):
            with self.subTest(argv=argv):
                self.assertEqual(self.w.infer_job_kind({"argv": argv}, argv[0]), expected)
                if os.name != "nt":
                    self.assertEqual(legacy["infer_kind_from_argv"](argv), expected)
                    if expected.startswith("unreal"):
                        self.assertTrue(legacy["is_remote_only_in_auto"](argv))
                        self.assertTrue(legacy["is_remote_only_in_auto"](["python"], kind=expected))

    def test_auto_lanes_respect_reservations_and_manual_locks(self):
        w = self.w
        for platform in ("linux", "win32", "darwin"):
            with mock.patch.object(w.sys, "platform", platform):
                cpu = w.LOCK_PATH if platform == "darwin" else w.CPU_LOCK_PATH
                for kind in ("bob", "rigging", "motion", "mesh", "audio", "unreal-build", "unreal-headless"):
                    spec = {"kind": kind, "reserved_vram_mib": 0}
                    with self.subTest(platform=platform, kind=kind):
                        self.assertEqual(w.choose_lock_path(spec, "python"), cpu)
                        self.assertEqual(w.choose_lock_path(dict(spec, whole_gpu=True), "python"), w.LOCK_PATH)
                        self.assertEqual(w.choose_lock_path(dict(spec, lock_mode="gpu"), "python"), w.LOCK_PATH)
                        self.assertEqual(w.choose_lock_path(dict(spec, reserved_vram_mib=64), "python"), w.LOCK_PATH)
                        self.assertIsNone(w.choose_lock_path(dict(spec, lock_mode="none"), "python"))
                self.assertEqual(w.choose_lock_path({}, r"C:\UE\UnrealBuildTool.exe"), cpu)
                for kind in ("tts", "voice", "llm"):
                    self.assertEqual(w.choose_lock_path({"kind": kind}, "ffmpeg"), w.LOCK_PATH)
                    self.assertEqual(w.choose_lock_path({"kind": kind, "lock_mode": "cpu"}, "python"), cpu)

    def test_submit_and_exec_publish_only_declared_reservations_while_queued(self):
        w = self.w
        path = self.home / "job" / "spec.json"
        for run, resources in (("rig", {"reserved_ram_mib": 2700, "reserved_vram_mib": 0}),
                               ("voice", {"reserved_ram_mib": 0, "reserved_vram_mib": 5300}),
                               ("legacy", {})):
            state = self.runs / f"{run}.json"
            w.write_json_atomic(path, {"argv": ["python", "script.py"], "kind": run, **resources})
            with mock.patch.object(subprocess, "Popen") as spawn, contextlib.redirect_stdout(io.StringIO()):
                spawn.return_value.pid = os.getpid()
                w.cmd_submit(path, run)
                submitted = json.loads(state.read_text(encoding="utf-8"))
                with mock.patch.object(w, "WindowsJobObject", side_effect=RuntimeError("stop before locking")):
                    with self.assertRaisesRegex(RuntimeError, "stop before locking"):
                        w.cmd_exec(path, run_id=run)
                spawn.assert_called_once()
            for record in (submitted, json.loads(state.read_text(encoding="utf-8"))):
                self.assertEqual(record["status"], "queued")
                self.assertEqual({k: v for k, v in record.items() if k.startswith("reserved_")}, resources)

    def test_blender_cpu_pass_does_not_inject_a_gpu_script(self):
        w = self.w
        path = self.home / "job" / "spec.json"
        for kind, vram in (("rig", 0), ("motion", 0), ("rig", 1024), ("bake", 3000)):
            w.write_json_atomic(path, {"argv": ["blender", "-b"], "kind": kind, "reserved_vram_mib": vram})
            with mock.patch.object(w, "single_heavy_slot", return_value=False), \
                 mock.patch.object(w, "memory_info_mib", return_value=(16384, 13000)), \
                 mock.patch.object(subprocess, "Popen", side_effect=FileNotFoundError) as spawn:
                self.assertEqual(w.cmd_exec(path, run_id=kind, quiet_stdout=True), 127)
                self.assertEqual("-P" in spawn.call_args.args[0], bool(vram))


class QueueProgressTest(WorkerTestCase):
    def spec(self, **extra):
        path = self.home / "job" / "spec.json"
        self.w.write_json_atomic(path, {
            "argv": ["python", "script.py"], "run_id": "older", "lock_mode": "gpu",
            "wait_lock": 10, "min_disk_mib": 0, "min_free_mib": 0, **extra,
        })
        return path

    def assert_later_job_can_start(self):
        w = self.w
        state = json.loads((self.runs / "older.json").read_text(encoding="utf-8"))
        self.assertEqual(state["status"], "queued")
        held, slot = w.acquire_any_lock([w.LOCK_PATH], 0, run_id="later",
                                        queued_ms=state["queued_ms"] + 1, fifo_lane="heavy")
        w.release_lock(held)
        self.assertEqual(slot, w.LOCK_PATH)

    def test_whole_gpu_waiter_yields_primary_then_claims_both_in_order(self):
        w = self.w
        other = w.acquire_lock(w.HEAVY_SLOT1_PATH, 0)
        self.addCleanup(lambda: not other.closed and w.release_lock(other))

        def during_wait(_):
            self.assert_later_job_can_start()
            w.release_lock(other)
            # With both lanes free, the older job has priority on both again.
            for path in (w.LOCK_PATH, w.HEAVY_SLOT1_PATH):
                self.assertTrue(w.has_older_lane_waiter("heavy", path.name, "later", 50, 2**63))

        def check_launch(*args, **kwargs):
            self.assertTrue(w.probe_lock_busy(w.LOCK_PATH))
            self.assertTrue(w.probe_lock_busy(w.HEAVY_SLOT1_PATH))
            raise FileNotFoundError

        with mock.patch.object(time, "sleep", side_effect=during_wait) as sleep, \
             mock.patch.object(w, "memory_info_mib", return_value=(16384, 13000)), \
             mock.patch.object(subprocess, "Popen", side_effect=check_launch):
            self.assertEqual(w.cmd_exec(self.spec(whole_gpu=True), quiet_stdout=True), 127)
            sleep.assert_called_once()
        self.assertFalse(w.probe_lock_busy(w.LOCK_PATH))
        self.assertFalse(w.probe_lock_busy(w.HEAVY_SLOT1_PATH))

    def test_lost_companion_race_releases_primary_even_on_timeout(self):
        w = self.w
        other = w.acquire_lock(w.HEAVY_SLOT1_PATH, 0)
        self.addCleanup(w.release_lock, other)
        # Simulate the other worker acquiring the companion just after our probe.
        with mock.patch.object(w, "probe_lock_busy", return_value=False), \
             self.assertRaisesRegex(SystemExit, "Worker busy"):
            w.acquire_any_lock([w.LOCK_PATH], 0, paired_lock=w.HEAVY_SLOT1_PATH)
        self.assertFalse(w.probe_lock_busy(w.LOCK_PATH))
        self.assertTrue(w.probe_lock_busy(w.HEAVY_SLOT1_PATH))

    def test_companion_wait_honors_cancel_and_pool_generation(self):
        w = self.w
        other = w.acquire_lock(w.HEAVY_SLOT1_PATH, 0)
        self.addCleanup(w.release_lock, other)
        cancel = self.home / "cancel"
        with mock.patch.object(time, "sleep", side_effect=lambda _: cancel.touch()), \
             self.assertRaisesRegex(KeyboardInterrupt, "Canceled"):
            w.acquire_any_lock([w.LOCK_PATH], 10, paired_lock=w.HEAVY_SLOT1_PATH, cancel_file=cancel)
        with mock.patch.object(w, "pool_generation", side_effect=[1, 2]), \
             mock.patch.object(time, "sleep"), self.assertRaisesRegex(SystemExit, "Compute pool"):
            w.acquire_any_lock([w.LOCK_PATH], 10, paired_lock=w.HEAVY_SLOT1_PATH, generation=1)
        self.assertFalse(w.probe_lock_busy(w.LOCK_PATH))

    def test_mac_memory_wait_releases_lanes_and_rechecks_budget_before_launch(self):
        w = self.w
        free = 4000

        def during_wait(_):
            nonlocal free
            self.assert_later_job_can_start()
            self.assertFalse(w.probe_lock_busy(w.HEAVY_SLOT1_PATH))
            free = 6400

        def check_launch(command, **kwargs):
            self.assertTrue(w.probe_lock_busy(w.LOCK_PATH))
            self.assertTrue(w.probe_lock_busy(w.HEAVY_SLOT1_PATH))
            self.assertEqual(command[command.index("-m") + 1], str(free - w.MAC_HEADROOM_MIB))
            raise FileNotFoundError

        with mock.patch.object(w.sys, "platform", "darwin"), \
             mock.patch.object(time, "sleep", side_effect=during_wait) as sleep, \
             mock.patch.object(w, "memory_info_mib", side_effect=lambda: (16384, free)), \
             mock.patch.object(subprocess, "Popen", side_effect=check_launch):
            self.assertEqual(w.cmd_exec(self.spec(whole_gpu=True), quiet_stdout=True), 127)
            sleep.assert_called_once()


class MacWorkerTest(WorkerTestCase):
    def test_reclaimable_cache_is_available_and_compressed_pages_are_used(self):
        stats = ("Anonymous pages: 100.\nPages purgeable: 20.\nPages wired down: 40.\n"
                 "Pages occupied by compressor: 8.\nFile-backed pages: 512.\n")
        with mock.patch.object(subprocess, "check_output", side_effect=[b"16777216", stats]), \
             mock.patch.object(os, "sysconf", create=True, return_value=16384):
            self.assertEqual(self.w.mac_memory_mib(), (16, 14))

    def test_mac_jobs_wait_for_headroom_respect_lower_limit_and_honor_cancel(self):
        cancel = self.home / "cancel"
        spec = {"reserved_ram_mib": 2048, "memory_limit_mib": 2200}
        deadline = time.monotonic() + 30
        with mock.patch.object(self.w, "memory_info_mib", side_effect=[(16384, 5000), (16384, 6144)]), \
             mock.patch.object(time, "sleep") as wait:
            self.assertEqual(self.w.mac_job_budget(spec, 4096, deadline, cancel), 2200)
            wait.assert_called_once()
        with mock.patch.object(self.w, "memory_info_mib", return_value=(16384, 5400)):
            self.assertEqual(self.w.mac_job_budget({"reserved_ram_mib": 2048}, 4096, deadline, cancel), 2328)
            with self.assertRaisesRegex(SystemExit, "Insufficient"):
                self.w.mac_job_budget({}, 4096, 0, cancel)
        cancel.touch()
        with self.assertRaises(KeyboardInterrupt):
            self.w.mac_job_budget({}, 4096, deadline, cancel)

    def test_mac_blender_threads_preserve_cli_and_script_arguments(self):
        args = ["blender", "-b", "x.blend", "--", "-t", "7"]
        with mock.patch.object(os, "cpu_count", return_value=8):
            cmd = self.w.mac_background_command(args, False, 2200)
        self.assertEqual(cmd[cmd.index("blender"):], ["blender", "--threads", "4", *args[1:]])
        explicit = ["blender", "-t", "2", "-b", "x.blend"]
        self.assertEqual(self.w.mac_background_command(explicit, False, 2200)[-len(explicit):], explicit)
        shell = self.w.mac_background_command("echo 'hello world'", True, 1024)
        self.assertEqual(shell[-3:], ["/bin/sh", "-c", "echo 'hello world'"])

    def test_mac_cpu_and_render_jobs_share_a_lock_and_other_systems_keep_their_lanes(self):
        with mock.patch.object(self.w.sys, "platform", "darwin"):
            self.assertEqual(self.w.choose_lock_path({"lock_mode": "cpu"}, "ffmpeg"),
                             self.w.choose_lock_path({}, "blender"))
        for system in ("linux", "win32"):
            # Also on a 16 GB computer: its size does not put every job in one lane.
            with mock.patch.object(self.w.sys, "platform", system), \
                 mock.patch.object(self.w, "memory_info_mib", return_value=(16384, 12000)):
                cpu = {"lock_mode": "cpu"}
                self.assertNotEqual(self.w.choose_lock_path(cpu, "ffmpeg"), self.w.choose_lock_path({}, "blender"))
                self.assertEqual(self.w.choose_lock_path(dict(cpu, whole_gpu=True), "test"), self.w.LOCK_PATH)
                self.assertEqual(self.w.choose_lock_path(dict(cpu, reserved_vram_mib=64), "test"),
                                 self.w.HEAVY_SLOT1_PATH)


class SecondSlotTest(WorkerTestCase):
    """Two heavy jobs run together when both fit. Otherwise the second one waits."""

    RUNNING = {"lane": "heavy", "reserved_vram_mib": 3900}

    def fits(self, reserve, *, asked=False, ram_free=11620, card=(11635, 12288), active=(RUNNING,)):
        gpu = card and {"vram_free_mib": card[0], "vram_total_mib": card[1]}
        with mock.patch.object(self.w, "memory_info_mib", return_value=(15908, ram_free)), \
             mock.patch.object(self.w, "gpu_info", return_value=gpu), \
             mock.patch.object(self.w, "read_active_jobs", return_value=list(active)):
            return self.w.second_heavy_slot_fits(reserve, asked, {})

    def test_second_job_starts_only_when_it_fits_beside_the_first(self):
        first = self.w.acquire_lock(self.w.LOCK_PATH, 0)
        self.addCleanup(self.w.release_lock, first)
        # The 16 GB worker with a 12 GB card, then an 8 GB card.
        self.assertTrue(self.fits(3900))
        self.assertTrue(self.fits(3900, card=(4300, 8151)))
        self.assertFalse(self.fits(4500, card=(4300, 8151)))
        self.assertFalse(self.fits(3900, card=(3000, 12288)))
        self.assertFalse(self.fits(3900, ram_free=6000))
        # A card that cannot be measured is shared only on request.
        self.assertFalse(self.fits(3900, card=None))
        self.assertTrue(self.fits(3900, card=None, asked=True))
        # A build needs no card, but must know what the other job reserves.
        self.assertTrue(self.fits(0, card=None))
        self.assertFalse(self.fits(0, active=()))

    def test_waiter_takes_the_second_slot_when_allowed_and_keeps_waiting_when_not(self):
        first = self.w.acquire_lock(self.w.LOCK_PATH, 0)
        self.addCleanup(self.w.release_lock, first)
        slots = [self.w.LOCK_PATH, self.w.HEAVY_SLOT1_PATH]
        with self.assertRaisesRegex(SystemExit, "Worker busy"):
            self.w.acquire_any_lock(slots, 0, slot_fits={self.w.HEAVY_SLOT1_PATH: lambda: False})
        held, slot = self.w.acquire_any_lock(slots, 0, slot_fits={self.w.HEAVY_SLOT1_PATH: lambda: True})
        self.addCleanup(self.w.release_lock, held)
        self.assertEqual(slot, self.w.HEAVY_SLOT1_PATH)

    def test_two_renders_overlap_on_a_small_computer(self):
        specs = []
        for name in ("one", "two"):
            path = self.home / "rl-renders" / name / "spec.json"
            self.w.write_json_atomic(path, {
                "argv": [self.w.sys.executable, "-c", """from pathlib import Path
import time
Path('started').touch()
other = Path('..') / ('two' if Path.cwd().name == 'one' else 'one') / 'started'
for _ in range(200):
    if other.exists(): break
    time.sleep(0.05)
else:
    raise SystemExit('the other render never ran beside this one')
"""],
                "run_id": name, "out_subdir": f"runs/{name}/out", "kind": "render", "lock_mode": "gpu",
                "min_free_mib": 0, "min_disk_mib": 0, "reserved_vram_mib": 3900, "wait_lock": 20,
            })
            specs.append(path)
        results = {}
        with mock.patch.object(self.w.sys, "platform", "linux" if os.name != "nt" else "win32"), \
             mock.patch.object(self.w, "memory_info_mib", return_value=(15908, 11620)), \
             mock.patch.object(self.w, "gpu_info", return_value={"vram_free_mib": 11635, "vram_total_mib": 12288}):
            threads = [threading.Thread(target=lambda p=p: results.update({p.parent.name: self.w.cmd_exec(p, quiet_stdout=True)}))
                       for p in specs]
            for t in threads:
                t.start()
            for t in threads:
                t.join(30)
        self.assertEqual(results, {"one": 0, "two": 0})
        lanes = {json.loads((self.runs / f"{n}.json").read_text())["lane"] for n in ("one", "two")}
        self.assertEqual(lanes, {"heavy", "heavy-1"})


class SettledIndexTest(WorkerTestCase):
    @unittest.skipUnless(os.name == "nt", "Windows logon sessions")
    def test_access_denied_does_not_delete_another_sessions_active_record(self):
        record = self.w.ACTIVE_JOBS_DIR / "ssh.json"
        self.w.write_json_atomic(record, {"pid": 5332, "worker_pid": 24392, "job": "ssh"})
        with mock.patch.object(self.w.ctypes, "WinDLL") as dll, \
             mock.patch.object(self.w.ctypes, "get_last_error", return_value=5) as error:
            dll.return_value.OpenProcess.return_value = None
            self.assertEqual([j["job"] for j in self.w.read_active_jobs()], ["ssh"])
            self.assertTrue(record.exists())
            error.return_value = 87
            self.assertEqual(self.w.read_active_jobs(), [])
            self.assertFalse(record.exists())

    def write(self, run_id, status, *, pid=0, age=3600, **extra):
        path = self.runs / f"{run_id}.json"
        record = {"run_id": run_id, "job": "j", "status": status, "worker_pid": pid, "queued_ms": 1}
        self.w.write_json_atomic(path, record | extra)
        if age:
            then = time.time() - age
            os.utime(path, (then, then))
        return path

    def finish(self, count):
        for i in range(count):
            self.write(f"old-{i}", "done")

    def scan(self, module):
        """The queued run ids and how many records were opened to find them."""
        opened = []
        real = Path.read_text

        def read_text(path, *args, **kwargs):
            if path.suffix == ".json":
                opened.append(path.name)
            return real(path, *args, **kwargs)

        with mock.patch.object(Path, "read_text", read_text):
            ids = [q["run_id"] for q in module.read_queued_jobs()]
        return ids, len(opened)

    def output(self, command, *args):
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            command(*args)
        return json.loads(out.getvalue())

    def test_finished_records_are_opened_once_across_processes(self):
        self.finish(40)
        before = {p.name: (p.read_bytes(), p.stat().st_mtime_ns) for p in self.runs.glob("*.json")}
        self.write("waiting", "queued", pid=os.getpid(), age=0)
        self.assertEqual(self.scan(self.w), (["waiting"], 41))
        self.assertEqual(self.scan(self.w), (["waiting"], 1))
        self.assertEqual(self.scan(self.new_process()), (["waiting"], 1))
        after = {p.name: (p.read_bytes(), p.stat().st_mtime_ns) for p in self.runs.glob("old-*.json")}
        self.assertEqual(before, after)

    def test_run_queued_again_under_the_same_id_wins_over_the_index(self):
        self.finish(20)
        size = self.write("again", "done", pid=os.getpid(), pad="xx").stat().st_size
        self.scan(self.w)
        self.assertIn("again.json", self.w.load_settled_index())
        self.write("again", "queued", pid=os.getpid(), age=0)
        self.assertEqual(self.scan(self.w), (["again"], 1))
        self.assertEqual(self.scan(self.new_process()), (["again"], 1))

        # The same size is not enough to match either.
        same = self.write("again", "queued", pid=os.getpid(), age=0, pad="")
        self.assertEqual(same.stat().st_size, size)
        self.assertEqual(self.scan(self.new_process()), (["again"], 1))

    def test_index_that_is_missing_or_damaged_only_costs_a_rescan(self):
        self.finish(20)
        self.write("waiting", "queued", pid=os.getpid(), age=0)
        self.scan(self.w)
        good = self.w.SETTLED_INDEX.read_bytes()
        for bad in (None, b"", b"\0" * 64, b"\xff\xfe", good[:-9], b"[]", b"null", b'{"old-0.json":1,"waiting.json":[]}'):
            with self.subTest(bad=bad):
                if bad is None:
                    self.w.SETTLED_INDEX.unlink()
                else:
                    self.w.SETTLED_INDEX.write_bytes(bad)
                self.assertEqual(self.scan(self.new_process()), (["waiting"], 21))
                self.assertEqual(self.scan(self.new_process()), (["waiting"], 1))

    def test_index_that_cannot_be_replaced_changes_nothing_else(self):
        self.finish(20)
        self.write("waiting", "queued", pid=os.getpid(), age=0)
        with mock.patch.object(Path, "replace", side_effect=PermissionError):
            self.assertEqual(self.scan(self.w), (["waiting"], 21))
        self.assertEqual(self.scan(self.w), (["waiting"], 1))
        self.assertEqual([p.name for p in self.runs.iterdir() if p.suffix != ".json"], [])

    def test_record_written_moments_ago_is_not_trusted_to_stay_finished(self):
        self.write("fresh", "done", age=0)
        self.assertEqual(self.scan(self.w), ([], 1))
        self.assertEqual(self.scan(self.w), ([], 1))

    def test_crashed_workers_are_still_detected(self):
        gone = subprocess.Popen([self.w.sys.executable, "-c", ""])
        gone.wait()
        self.finish(20)
        self.write("crashed-queued", "queued", pid=gone.pid)
        self.write("crashed-running", "running", pid=gone.pid)
        for module in (self.w, self.new_process()):
            with mock.patch.object(module, "is_pid_alive", side_effect=lambda pid: pid != gone.pid):
                self.assertEqual(self.scan(module)[0], [])
                for run_id in ("crashed-queued", "crashed-running"):
                    self.assertEqual(self.output(module.cmd_job_status, run_id)["status"], "lost")
        self.assertNotIn("crashed-queued.json", self.w.load_settled_index())

    def test_jobs_cancel_and_prune_work_beside_the_index(self):
        self.finish(20)
        self.write("waiting", "queued", pid=os.getpid(), age=0)
        self.scan(self.w)
        w = self.new_process()
        self.assertEqual(len(self.output(w.cmd_jobs, 100)["recent"]), 21)
        self.assertEqual(self.output(w.cmd_cancel, "waiting")["canceled"], ["waiting"])
        self.assertTrue((w.ACTIVE_JOBS_DIR / "waiting.cancel").exists())
        for i in range(20):
            os.utime(self.runs / f"old-{i}.json", (1, 1))
        self.output(w.cmd_prune, 24.0, False, False)
        self.assertEqual([p.name for p in self.runs.glob("*.json")], ["waiting.json"])
        self.assertEqual(self.scan(w), (["waiting"], 1))
        self.assertEqual(self.scan(self.new_process()), (["waiting"], 1))


class BlenderDelegationTest(WorkerTestCase):
    def setUp(self):
        super().setUp()
        self.cl = os.environ.get("RL_TEST_POOL_BINARY")

    def load_render_offload(self):
        script = Path(__file__).with_name("render-offload")
        loader = importlib.machinery.SourceFileLoader("render_offload_under_test", str(script))
        spec = importlib.util.spec_from_loader("render_offload_under_test", loader)
        module = importlib.util.module_from_spec(spec)
        loader.exec_module(module)
        return module

    @unittest.skipIf(os.name == "nt", "render-offload CLI is Linux/Unix-only")
    def test_render_offload_allows_single_blender_job_but_rejects_split_map_and_batch(self):
        ro = self.load_render_offload()
        blend = self.home / "scene.blend"
        blend.write_bytes(b"BLENDER")
        out_dir = self.home / "out"
        cfg = {
            "default_via": "auto",
            "excluded": [],
            "workers": {
                "ubuntu": {"kind": "local"},
                "room-pc": {"device": "room-pc", "os": "windows", "staging_root": "rl-renders"},
            },
        }
        parser = ro.build_parser()

        split_args = parser.parse_args(
            ["blender", "--out", str(out_dir), "--start", "1", "--end", "4", "--split", str(blend)]
        )
        split_args.extra = []
        with self.assertRaises(SystemExit) as ctx:
            ro.cmd_blender(split_args, cfg)
        self.assertIn("Blender jobs cannot be pooled or split", str(ctx.exception))

        single_args = parser.parse_args(
            ["blender", "--out", str(out_dir), "--frame", "1", "--target", "room-pc", str(blend)]
        )
        single_args.extra = []
        with mock.patch.object(ro, "resolve_target", return_value="room-pc"), \
                mock.patch.object(ro, "run_on_room_pc", return_value=0) as mock_run:
            self.assertEqual(ro.cmd_blender(single_args, cfg), 0)
            mock_run.assert_called_once()

        for raw_args, trailing in (
            (["map", "--items", "1,2"], ["blender", "-b", str(blend), "-f", "{item}"]),
            (["map", "--items", "1,2", "--kind", "blender"], ["python3", "run.py", "{item}"]),
            (["map", "--items", "1,2", "--file", str(blend)], ["python3", "run.py", "{item}"]),
        ):
            map_args = parser.parse_args(raw_args)
            map_args.command = trailing
            with self.assertRaises(SystemExit) as ctx:
                ro.cmd_map(map_args, cfg)
            self.assertIn("Blender jobs cannot be pooled or split", str(ctx.exception))

        batch_file = self.home / "batch.json"
        batch_file.write_text(json.dumps([{"argv": ["blender", "-b", str(blend), "-f", "1"]}]), encoding="utf-8")
        batch_args = parser.parse_args(["batch", str(batch_file)])
        with self.assertRaises(SystemExit) as ctx:
            ro.cmd_batch(batch_args, cfg)
        self.assertIn("Blender jobs cannot be pooled or split", str(ctx.exception))

    def test_native_cli_allows_single_blender_job_but_rejects_pool_map(self):
        if not self.cl:
            self.skipTest("cargo test supplies the native binary")
        rejected = subprocess.run(
            [self.cl, "pool", "map", "--items", "1,2", "--dry-run", "--", "blender", "-b", "scene.blend", "-f", "{item}"],
            capture_output=True,
            text=True,
            timeout=15,
        )
        self.assertNotEqual(rejected.returncode, 0)
        self.assertIn("Blender jobs cannot be pooled", rejected.stderr)

        single = subprocess.run(
            [self.cl, "pool", "run", "--target", "local", "--dry-run", "--json", "--", "blender", "-b", "scene.blend", "-f", "1"],
            capture_output=True,
            text=True,
            timeout=15,
        )
        self.assertEqual(single.returncode, 0, single.stderr)
        self.assertEqual(json.loads(single.stdout)["target"], "local")


class SimpleScopeAndMacOptimizationTest(WorkerTestCase):
    def test_simple_only_scope_accepts_simple_and_rejects_heavy_jobs(self):
        w = self.w
        w.ALTERRA_DIR.mkdir(parents=True, exist_ok=True)
        (w.ALTERRA_DIR / "pool-participation.json").write_text(
            json.dumps({"enabled": True, "generation": 1, "job_scope": "simple_only"}),
            encoding="utf-8",
        )
        self.assertEqual(w.pool_job_scope(), "simple_only")
        self.assertIsNone(w.check_simple_job({}, "test"))
        self.assertIsNone(w.check_simple_job({}, "encode"))
        self.assertIsNone(w.check_simple_job({}, "build"))
        self.assertIsNone(w.check_simple_job({"reserved_ram_mib": 1536, "reserved_vram_mib": 1024}, "render"))
        self.assertIsNotNone(w.check_simple_job({}, "render"))
        self.assertIsNotNone(w.check_simple_job({}, "llm"))
        self.assertIsNotNone(w.check_simple_job({}, "unreal"))
        self.assertIsNotNone(w.check_simple_job({"whole_gpu": True}, "compute"))
        self.assertIsNotNone(w.check_simple_job({"reserved_ram_mib": 4096}, "compute"))
        with self.assertRaises(SystemExit) as ctx:
            w.require_job_scope({}, "render")
        self.assertIn("only accepts simple jobs", str(ctx.exception))

    def test_mac_background_command_applies_io_throttle_and_thread_cap(self):
        w = self.w
        with mock.patch.object(w, "mac_background_threads", return_value=4):
            cmd = w.mac_background_command(["blender", "-b", "scene.blend", "-f", "1"], False, 4096)
        self.assertEqual(
            cmd[:8],
            ["/usr/sbin/taskpolicy", "-b", "-c", "utility", "-d", "throttle", "-m", "4096"],
        )
        self.assertIn("--threads", cmd)
        self.assertEqual(cmd[cmd.index("--threads") + 1], "4")


if __name__ == "__main__":
    unittest.main()
