# Delegating Alpha Inferium jobs

Run `rl workloads` for the current scheduling estimates and `rl status` for live availability. A profile picks an initial reservation. The worker still needs the programs, project files and any models. For Python, shell scripts and other wrappers, pass `--kind` explicitly.

## Start with the project checks

From the Alpha Inferium root, substitute the path to this checkout's [example](../examples/alpha-inferium-checks.json). These checks use the local computer, need Bob, Python, a C++20 compiler and the game's LFS assets, and leave the game assets alone. On Windows use a Visual Studio developer prompt so the rules checker finds the MSVC compiler.

```sh
rl pipeline --dry-run /path/to/render-link/examples/alpha-inferium-checks.json
rl pipeline /path/to/render-link/examples/alpha-inferium-checks.json
```

The first command validates task order. The second checks the Volute clasp as a Bob solid, validates the installed audio bank and runs six independent gameplay checks without launching Unreal. The checks cover outfits, soldiers, motion, the crawler, weapons and operations.

To delegate just the clasp check to Room-PC, send its single source file from the same project root. The result includes the watertightness of each part.

```sh
rl run --kind bob --file models/volute/clasp.pipe --wait 45 --timeout 45 room-pc bob codex --solid "{in}/clasp.pipe"
```

## What to queue

| Kind | Unit of work | How to divide it |
| --- | --- | --- |
| `bob`, `mesh` | Procedural part, solid check, GLB export, LOD or compression pass | One self-contained asset per item. Include referenced files and use unique output names. |
| `rig`, `motion` | Manny or Quinn outfit fit, bone and bind checks, retargeting or a pose test | Prepare body references once. Split standalone scripts by character, clip or pose. |
| `render`, `bake` | Turntable, material bake, character or weapon preview | Use a single `run` or `submit` per Blender command. Blender fan-out is disabled. |
| `unreal-build`, `unreal-headless` | C++ build, shader compilation, NullRHI import or gameplay test | Keep one writer per project copy. Finish the build before the import or test. |
| `unreal` | Screenshot, camera sequence, film or frame timing run | Use the game's capture wrapper. Reserve the whole GPU for timing comparisons. |
| `llm`, `voice` | Dialogue draft or text check, then a spoken take from an approved line | Pin to a host with the appropriate model. A text model and speech synthesis are separate steps. |
| `audio`, `encode` | Radio processing, loudness checks, film mix, cue validation or video conversion | Split independent source files. Rebuild shared banks and mix each film after its inputs finish. |
| `build`, `test`, `compute` | Packaging, offline rule checks or numerical sweeps | Use independent build directories, test groups or parameter sets. |

**Avoid nested queues.** From the game's `unreal` directory, run `py -3 Tools/lane.py build` in a Room-PC development copy or `UE_ON=room-pc Tools/ue.sh build` from Ubuntu. These wrappers already coordinate the queue and project locks. Call them directly. A parent holding a slot while its child asks for that same slot can stall both. Keep the playable installation separate. Serialize changes to shared `Content`, `Binaries`, `Saved` and import folders.

## Try a rig batch

Run from the project root with a Python environment containing NumPy and SciPy. The prepared Manny and Quinn body references must exist in `work/people/bodies`. Pick a new scratch output folder. The two items fit the same rebel to different skeletons and check the resulting GLBs.

```sh
rl map --target local --kind rig --items man,woman --cwd . --out ./work/fit-trial --env OPENBLAS_NUM_THREADS=1 --env OMP_NUM_THREADS=1 --wait 120 --timeout 120 -- python -B models/people/fit.py "{item}" work/people/bodies models/rebels/game/ordinary-A.glb "{out}/ordinary-A-{item}.glb"
```

Use the environment's absolute Python executable in place of `python` if needed. A remote batch needs the same project layout and dependencies on that worker. Local staged inputs can be symlinks. Write only to `{out}` or a separate scratch copy.

## Voice and audio

The existing 41 radio calls can be checked with `audio/check.py --installed`. Reprocessing them with `audio/radio.py` needs the dry recordings, NumPy, SciPy and FFmpeg with the rubberband filter. That script writes project-relative files, so give it a dedicated working copy.

For dialogue drafts, use `rl run --kind llm --timeout 120 local ollama run MODEL "Suggest three short radio checks"` with a model already available on that host. Review the wording before synthesizing a take.

The [voice pipeline](../examples/alpha-inferium-voice.json) runs the [Piper CLI](https://github.com/OHF-Voice/piper1-gpl/blob/main/docs/CLI.md) locally on CPU. From a scratch folder, use a Python environment where `python -m piper_tts --help` works. Put a compatible voice and configuration at `voice.onnx` and `voice.onnx.json`, and put one approved line each in `lines/line001.txt` and `lines/line002.txt`. Change the `map` array for other line IDs. Use a new output folder for each round of takes.

```sh
rl pipeline --dry-run /path/to/render-link/examples/alpha-inferium-voice.json
rl pipeline /path/to/render-link/examples/alpha-inferium-voice.json
```

Each job writes a separate WAV under `takes/`. Dry runs check the task graph only. For another speech engine replace `cmd` with its noninteractive command. For GPU synthesis, enable GPU use in the engine and change `lock` to `gpu`. Set `reserve_ram_mib` and `reserve_vram_mib` from the model's measured peak. Review takes before mixing and importing. The desktop **Objects** tab recognizes audio in scanned job outputs.

## Keeping work moving

- Use `--wait` for how long the job may queue and `--timeout` for how long the command may run once started. In pipeline tasks use `wait_secs` and `timeout_secs`. Set a realistic execution timeout for each unattended job.
- A memory-blocked local job yields its place while it waits. A whole-GPU worker releases a partial claim and retries. An older waiting entry has a short grace period on an idle slot. Every new job still has to take the real locks and pass admission.
- Use `rl jobs`, `rl logs RUN_ID` and `rl cancel RUN_ID` for a stuck submission. Check `rl status` for a disabled worker or memory pressure. A running job, a dependency or a lock on a shared work folder can legitimately keep another job waiting.
- A failed map item is reported and the next item runs by default. Use `--fail-fast` only when later items should stop. Pipeline tasks with failed dependencies cannot safely run.
