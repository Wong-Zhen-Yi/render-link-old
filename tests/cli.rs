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
