use std::process::Command;

#[test]
fn help_lists_primary_subcommands() {
    let output = Command::new(env!("CARGO_BIN_EXE_render-link"))
        .arg("--help")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{stdout}");
    for sub in [
        "gui",
        "health",
        "devices",
        "history",
        "restart",
        "update",
        "tray",
        "guard",
        "mcp",
        "status",
        "run",
        "submit",
        "jobs",
        "logs",
        "wait",
        "cancel",
        "watch",
        "map",
        "pipeline",
        "participation",
        "config",
    ] {
        assert!(stdout.contains(sub), "missing `{sub}` in help:\n{stdout}");
    }

    // Legacy `pool` subcommand group also stays supported.
    let pool_help = Command::new(env!("CARGO_BIN_EXE_render-link"))
        .args(["pool", "--help"])
        .output()
        .unwrap();
    assert!(
        pool_help.status.success(),
        "{}",
        String::from_utf8_lossy(&pool_help.stderr)
    );

    // Console `rl` binary exposes the same CLI.
    let rl_help = Command::new(env!("CARGO_BIN_EXE_rl"))
        .arg("--help")
        .output()
        .unwrap();
    assert!(
        rl_help.status.success(),
        "{}",
        String::from_utf8_lossy(&rl_help.stderr)
    );
}

#[test]
fn run_json_keeps_stdout_valid_json() {
    let home = tempfile::tempdir().unwrap();
    let (prog, args): (&str, &[&str]) = if cfg!(windows) {
        ("cmd", &["/C", "echo child-stdout-line"])
    } else {
        (
            "sh",
            &["-c", "echo child-stdout-line; echo child-stderr-line >&2"],
        )
    };
    let output = Command::new(env!("CARGO_BIN_EXE_rl"))
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .env("RL_GUARD_FAKE_FREE_MIB", "16384")
        .args([
            "run",
            "--target",
            "local",
            "--lock",
            "none",
            "--owner",
            "cli-test",
            "--job",
            "cli-json",
            "--local-min-free-mib",
            "0",
            "--json",
            "--",
            prog,
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let doc: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|e| {
        panic!(
            "stdout was not valid JSON ({e}):\n{}",
            String::from_utf8_lossy(&output.stdout)
        )
    });
    assert_eq!(doc["exit_code"], 0);
    assert!(
        doc["stdout"]
            .as_str()
            .unwrap_or("")
            .contains("child-stdout-line"),
        "expected captured stdout in JSON: {doc}"
    );
}

#[test]
fn pipeline_json_keeps_stdout_valid_json() {
    let home = tempfile::tempdir().unwrap();
    let pipe = home.path().join("pipe.json");
    let cmd = if cfg!(windows) {
        serde_json::json!(["cmd", "/C", "echo pipe-child-out"])
    } else {
        serde_json::json!(["sh", "-c", "echo pipe-child-out"])
    };
    let spec = serde_json::json!({
        "name": "cli-test-pipe",
        "tasks": [
            {
                "id": "s1",
                "target": "local",
                "lock": "none",
                "local_min_free_mib": 0,
                "cmd": cmd
            }
        ]
    });
    std::fs::write(&pipe, serde_json::to_vec(&spec).unwrap()).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_rl"))
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .env("RL_GUARD_FAKE_FREE_MIB", "16384")
        .args(["pipeline", "--json"])
        .arg(&pipe)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let doc: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|e| {
        panic!(
            "stdout was not valid JSON ({e}):\n{}",
            String::from_utf8_lossy(&output.stdout)
        )
    });
    assert_eq!(doc["ok"], true);
    assert_eq!(doc["tasks"][0]["id"], "s1");
    assert_eq!(doc["tasks"][0]["status"], "done");
}

#[test]
fn render_worker_script_passes_its_own_tests() {
    let (python, args): (&str, &[&str]) = if cfg!(windows) {
        ("py", &["-3"])
    } else {
        ("python3", &[])
    };
    let script = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/scripts/render-offload/test_render_worker.py"
    );
    let output = match Command::new(python)
        .args(args)
        .args(["-B", script])
        .env("RL_TEST_POOL_BINARY", env!("CARGO_BIN_EXE_render-link"))
        .output()
    {
        Ok(output) => output,
        Err(error) => {
            eprintln!("skipped: {python} did not start: {error}");
            return;
        }
    };
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn isolated(home: &std::path::Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rl"));
    cmd.env("HOME", home)
        .env("USERPROFILE", home)
        .env("RL_GUARD_FAKE_FREE_MIB", "16384");
    cmd
}

fn report(home: &std::path::Path, args: &[&str]) -> serde_json::Value {
    let result = isolated(home).args(args).output().unwrap();
    assert!(
        result.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    serde_json::from_slice(&result.stdout).unwrap()
}

#[test]
fn device_first_runs_preserve_child_flags_and_exit_codes() {
    let home = tempfile::tempdir().unwrap();
    let program = if cfg!(windows) {
        vec!["cmd", "/C", "exit 23"]
    } else {
        vec!["sh", "-c", "exit 23"]
    };
    let out = isolated(home.path())
        .args([
            "run",
            "--lock",
            "none",
            "--local-min-free-mib",
            "0",
            "--json",
            "local",
        ])
        .args(program)
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(23),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let value: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(value["exit_code"], 23);
}

#[test]
fn inspect_local_jobs_and_configuration_without_changing_them() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join("rl-renders/_runs");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("render.json"),
        r#"{"job":"Dawn","run_id":"abc","status":"done","owner":"Art","exit_code":0}"#,
    )
    .unwrap();
    let path = home.path();
    let history = report(path, &["history", "dAWn", "--json"]);
    assert_eq!(history["jobs"][0]["run_id"], "abc");
    assert_eq!(
        report(path, &["history", "missing", "--json"])["jobs"],
        serde_json::json!([])
    );
    assert_eq!(report(path, &["config", "--check", "--json"])["ok"], true);
    let invalid = isolated(path)
        .args(["config", "--check", "--exclude", "test"])
        .output()
        .unwrap();
    assert_eq!(invalid.status.code(), Some(2));
    assert!(!path.join(".config/render-link/pool.json").exists());
    let devices = report(path, &["devices", "--json"]);
    assert_eq!(devices["devices"][0]["name"], "local");
    let health = report(path, &["health", "--port", "0", "--json"]);
    assert_eq!(health["guard_port"], 0);
    assert_eq!(health["participation"]["enabled"], true);
    assert!(health["guards"]["local"].is_object());
}

#[test]
fn workloads_and_dry_runs_share_estimates_without_submitting() {
    let home = tempfile::tempdir().unwrap();
    let profiles = report(home.path(), &["workloads", "--json"]);
    for (kind, gpu) in [
        ("bob", false),
        ("mesh", false),
        ("motion", false),
        ("rig", false),
        ("audio", false),
        ("unreal-build", false),
        ("unreal-headless", false),
        ("unreal", true),
        ("voice", true),
        ("llm", true),
    ] {
        let p = profiles["workloads"]
            .as_array()
            .unwrap()
            .iter()
            .find(|w| w["kind"] == kind)
            .unwrap();
        let result = report(
            home.path(),
            &[
                "submit",
                "--kind",
                kind,
                "--dry-run",
                "local",
                "placeholder",
            ],
        );
        let plan = &result["plan"];
        assert_eq!(plan["kind"], kind);
        assert_eq!(plan["reserve_ram_mib"], p["reserve_ram_mib"]);
        assert_eq!(plan["reserve_vram_mib"], p["reserve_vram_mib"]);
        assert_eq!(plan["lock"], if gpu { "gpu" } else { "cpu" });
    }
    assert!(!home.path().join(".cache/render-link/pool-runs").exists());
}

#[test]
fn model_batches_honor_target_and_reservation_overrides() {
    let home = tempfile::tempdir().unwrap();
    let args = [
        "map",
        "--items",
        "a,b",
        "--split",
        "--target",
        "local",
        "--kind",
        "tts",
        "--reserve-ram-mib",
        "7000",
        "--reserve-vram-mib",
        "5000",
        "--memory-limit-mib",
        "9100",
        "--whole-gpu",
        "--owner",
        "dialogue",
        "--priority",
        "73",
        "--dry-run",
        "--",
        "python",
        "take.py",
        "{item}",
    ];
    let report = report(home.path(), &args);
    let plan = &report["plan"];
    assert_eq!(plan["target"], "local");
    assert_eq!(plan["kind"], "voice");
    assert_eq!(plan["lock"], "gpu");
    assert_eq!(plan["reserve_ram_mib"], 7000);
    assert_eq!(plan["reserve_vram_mib"], 5000);
    assert_eq!(plan["memory_limit_mib"], 9100);
    assert_eq!(plan["priority"], 73);
    assert_eq!(plan["owner"], "dialogue");
    assert_eq!(plan["whole_gpu"], true);
    assert_eq!(report["total_chunks"], 2);
}

#[test]
fn local_map_continues_after_failed_item_and_remains_on_target() {
    let home = tempfile::tempdir().unwrap();
    let mut cmd = isolated(home.path());
    cmd.args([
        "map",
        "--target",
        "local",
        "--kind",
        "audio",
        "--items",
        "1,0,0",
        "--wait",
        "8",
        "--memory-limit-mib",
        "0",
        "--json",
        "--",
    ]);
    if cfg!(windows) {
        cmd.args(["cmd", "/C", "exit", "{item}"]);
    } else {
        cmd.args(["sh", "-c", "exit {item}"]);
    }
    let result = cmd.output().unwrap();
    let doc: serde_json::Value = serde_json::from_slice(&result.stdout)
        .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&result.stderr)));
    assert_eq!(doc["failed_chunks"], 1, "{doc}");
    assert_eq!(doc["completed_by_node"], serde_json::json!({"local": 2}));
    assert_eq!(result.status.code(), Some(1));
}

#[test]
fn simple_only_participation_blocks_heavy_jobs_and_allows_simple_jobs() {
    let home = tempfile::tempdir().unwrap();
    let status = report(home.path(), &["participation", "simple"]);
    assert_eq!(status["enabled"], true);
    assert_eq!(status["job_scope"], "simple_only");
    assert_eq!(status["simple_limits"]["max_ram_mib"], 2560);
    assert_eq!(status["simple_limits"]["max_vram_mib"], 1536);

    let simple_plan = report(
        home.path(),
        &["run", "--kind", "test", "--dry-run", "local", "echo", "hi"],
    );
    assert_eq!(simple_plan["target"], "local");

    let mut heavy = isolated(home.path());
    heavy.args([
        "run",
        "--kind",
        "render",
        "--dry-run",
        "--json",
        "local",
        "blender",
    ]);
    let out = heavy.output().unwrap();
    assert!(!out.status.success());
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        combined.contains("only accepts simple jobs"),
        "expected simple-only rejection, got: {combined}"
    );

    let all_status = report(home.path(), &["participation", "--scope", "all"]);
    assert_eq!(all_status["enabled"], true);
    assert_eq!(all_status["job_scope"], "all");
    let heavy_plan = report(
        home.path(),
        &["run", "--kind", "render", "--dry-run", "local", "blender"],
    );
    assert_eq!(heavy_plan["target"], "local");
}
