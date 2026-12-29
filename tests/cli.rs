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
        .env("CL_GUARD_FAKE_FREE_MIB", "16384")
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
        .env("CL_GUARD_FAKE_FREE_MIB", "16384")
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
        .env("CL_TEST_POOL_BINARY", env!("CARGO_BIN_EXE_render-link"))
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
