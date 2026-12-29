//! Per-account admission shared with render-worker.py and render-offload.
//! The short exclusive lock orders launch against switching off. The shared
//! lock lasts through native output finalization, never through queue waits.
use std::fs::{self, File, TryLockError};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
struct State {
    enabled: bool,
    generation: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Status {
    pub enabled: bool,
    pub finishing: bool,
    pub worker_update_required: bool,
}

fn root() -> Result<PathBuf> {
    Ok(super::home_dir()
        .context("missing home directory")?
        .join(".local/share/Alterra"))
}

fn read(dir: &Path) -> Result<State> {
    match fs::read(dir.join("pool-participation.json")) {
        Ok(bytes) => {
            Ok(serde_json::from_slice(&bytes).context("invalid pool participation setting")?)
        }
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(State {
            enabled: true,
            generation: 0,
        }),
        Err(e) => Err(e.into()),
    }
}

fn open(dir: &Path, name: &str) -> Result<File> {
    fs::create_dir_all(dir)?;
    Ok(File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join(name))?)
}

fn gate(dir: &Path) -> Result<File> {
    let file = open(dir, "pool-launch.lock")?;
    file.lock()?;
    Ok(file)
}

/// Serialize the short reservation check and publication with other native
/// admissions and Python launches. Never block a lane waiting for the gate.
pub(super) fn try_admission_gate() -> Result<Option<File>> {
    let file = open(&root()?, "pool-launch.lock")?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(e)) => Err(e.into()),
    }
}

pub fn enabled() -> bool {
    generation().is_ok()
}

pub fn generation() -> Result<u64> {
    let state = read(&root()?)?;
    ensure!(state.enabled, "This computer is out of the compute pool");
    Ok(state.generation)
}

pub(super) fn check(expected: u64) -> Result<()> {
    ensure!(
        generation()? == expected,
        "This computer left the compute pool while the job was queued"
    );
    Ok(())
}

pub fn set(enabled: bool) -> Result<()> {
    set_in(&root()?, enabled)
}

// Use the configured SSH transport even when the target is out of the pool.
// The guard is read-only, and a queued job couldn't turn its own worker back on.
fn remote_command(
    cfg: &super::PoolConfig,
    device: &str,
    enabled: bool,
) -> Result<tokio::process::Command> {
    let worker = cfg
        .workers
        .iter()
        .find(|w| {
            w.device.eq_ignore_ascii_case(device)
                && w.enabled
                && !cfg.is_excluded(&w.name)
                && !cfg.is_excluded(device)
        })
        .context("Computer is no longer an enabled pool worker")?;
    ensure!(
        !device.is_empty()
            && !device.starts_with('-')
            && !device.eq_ignore_ascii_case(&crate::util::local_hostname()),
        "Invalid remote computer"
    );
    let via = crate::util::Route::from_arg(&cfg.default_via)?;
    let state = if enabled { "on" } else { "off" };
    let (shell, exe) = if worker.os.eq_ignore_ascii_case("windows") {
        ("cmd", r#""%USERPROFILE%\.local\bin\rl.exe""#)
    } else {
        ("sh", r#""$HOME/.local/bin/rl""#)
    };
    let mut cmd = tokio::process::Command::new(super::current_exe_or_cl());
    super::hide_window(&mut cmd);
    cmd.args([
        "run",
        "--via",
        via.as_arg(),
        "--shell",
        shell,
        &worker.device,
    ])
    .arg(format!("{exe} participation {state}"))
    .stdin(std::process::Stdio::null());
    Ok(cmd)
}

pub(crate) async fn set_remote(device: &str, enabled: bool) -> Result<Status> {
    let mut cmd = remote_command(&super::PoolConfig::load()?, device, enabled)?;
    let output = super::run_command_output(&mut cmd, Some(std::time::Duration::from_secs(15)))
        .await
        .context("Could not run Computer Link")?;
    ensure!(
        output.status.success(),
        "Computer Link failed ({}): {}",
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    );
    let status: Status =
        serde_json::from_slice(&output.stdout).context("Unexpected response from Render Link")?;
    ensure!(
        status.enabled == enabled,
        "Computer reported a different pool setting"
    );
    Ok(status)
}

fn set_in(dir: &Path, enabled: bool) -> Result<()> {
    let _gate = gate(dir)?;
    let mut state = read(dir)?;
    if state.enabled != enabled {
        state.enabled = enabled;
        state.generation = state
            .generation
            .checked_add(1)
            .context("invalid pool generation")?;
        crate::util::atomic_write(&dir.join("pool-participation.json"), |file| {
            serde_json::to_writer(&mut *file, &state)?;
            file.sync_all()?;
            Ok(())
        })?;
    }
    Ok(())
}

pub(super) fn launch<T>(expected: u64, spawn: impl FnOnce() -> Result<T>) -> Result<(T, File)> {
    let dir = root()?;
    let _gate = gate(&dir)?;
    check(expected)?;
    let running = open(&dir, "pool-running.lock")?;
    running.lock_shared()?;
    Ok((spawn()?, running))
}

fn finishing(dir: &Path) -> Result<bool> {
    match File::options()
        .read(true)
        .write(true)
        .open(dir.join("pool-running.lock"))
    {
        Ok(file) => match file.try_lock() {
            Err(TryLockError::WouldBlock) => return Ok(true),
            Err(TryLockError::Error(e)) => return Err(e.into()),
            Ok(()) => {}
        },
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    // Python supervisors publish before releasing pool-launch.lock and
    // remove the record only after logs and terminal state are committed.
    let entries = match fs::read_dir(dir.join("active-jobs")) {
        Ok(entries) => entries,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    for entry in entries {
        let path = entry?.path();
        if path.extension().is_none_or(|ext| ext != "json") {
            continue;
        }
        let bytes = match fs::read(path) {
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            other => other?,
        };
        let meta: serde_json::Value = serde_json::from_slice(&bytes)?;
        if meta["managed_by_pool"] != true && meta["pool_worker"] != true {
            continue;
        }
        if ["worker_pid", "pid"].iter().any(|key| {
            meta[*key]
                .as_u64()
                .and_then(|p| u32::try_from(p).ok())
                .is_some_and(super::jobs::is_local_pid_alive)
        }) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Keep new launches out until both executables have been replaced.
pub(crate) fn idle_gate() -> Result<Option<File>> {
    let Some(gate) = try_admission_gate()? else {
        return Ok(None);
    };
    if finishing(&root()?)? || super::jobs::has_live_local_jobs() {
        return Ok(None);
    }
    Ok(Some(gate))
}

fn worker_path() -> Result<PathBuf> {
    Ok(super::home_dir()
        .context("missing home directory")?
        .join(".local/bin/render-worker.py"))
}

fn needs_update(worker: &Path) -> Result<bool> {
    match fs::read_to_string(worker) {
        Ok(text) => Ok(!text.lines().any(|line| {
            line.strip_prefix("POOL_PARTICIPATION_VERSION = ")
                .and_then(|version| version.trim().parse::<u32>().ok())
                .is_some_and(|version| version >= 2)
        })),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// Explicit upgrade only. Never install Python or opt a new machine into
/// remote execution as a side effect of opening the launcher.
pub fn update_worker() -> Result<()> {
    let path = worker_path()?;
    ensure!(
        needs_update(&path)? && path.symlink_metadata()?.is_file(),
        "Expected an older installed worker"
    );
    ensure!(
        !super::jobs::has_live_local_jobs(),
        "Wait for running and queued jobs to finish before updating"
    );
    let dir = root()?;
    let _gate = gate(&dir)?;
    ensure!(!finishing(&dir)?, "Pool worker is busy");
    replace_worker(&path)
}

fn replace_worker(path: &Path) -> Result<()> {
    let backup = path.with_extension(format!("py.{}.bak", super::exec::short_id()));
    fs::hard_link(path, &backup).context("could not back up the installed pool worker")?;
    crate::util::atomic_write(path, |file| {
        file.write_all(include_bytes!(
            "../../scripts/render-offload/render-worker.py"
        ))?;
        file.set_permissions(fs::metadata(path)?.permissions())?;
        Ok(())
    })
}

pub fn status() -> Result<Status> {
    let dir = root()?;
    let worker_update_required = needs_update(&worker_path()?)?;
    // Opening the launcher for the first time must not create pool files.
    let _gate = if dir.join("pool-launch.lock").try_exists()? {
        Some(gate(&dir)?)
    } else {
        None
    };
    Ok(Status {
        enabled: read(&dir)?.enabled,
        finishing: finishing(&dir)?,
        worker_update_required,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_switch_uses_configured_device_shell_and_route() -> Result<()> {
        let mut cfg: crate::pool::PoolConfig = serde_json::from_value(serde_json::json!({
            "default_via": "lan",
            "workers": [{"name":"studio", "device":"Test-Worker", "os":"windows"}]
        }))?;
        let args = |cmd: tokio::process::Command| {
            cmd.as_std()
                .get_args()
                .map(|s| s.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            args(remote_command(&cfg, "test-worker", false)?),
            [
                "run",
                "--via",
                "lan",
                "--shell",
                "cmd",
                "Test-Worker",
                r#""%USERPROFILE%\.local\bin\rl.exe" participation off"#
            ]
        );
        for os in ["linux", "macos"] {
            cfg.workers[0].os = os.into();
            assert_eq!(
                args(remote_command(&cfg, "test-worker", true)?),
                [
                    "run",
                    "--via",
                    "lan",
                    "--shell",
                    "sh",
                    "Test-Worker",
                    r#""$HOME/.local/bin/rl" participation on"#
                ]
            );
        }
        assert!(remote_command(&cfg, "studio", true).is_err());
        cfg.excluded.push("studio".into());
        assert!(remote_command(&cfg, "test-worker", true).is_err());
        cfg.excluded.clear();
        cfg.workers[0].enabled = false;
        assert!(remote_command(&cfg, "test-worker", true).is_err());
        Ok(())
    }

    #[test]
    fn offer_queue_update_for_v1_workers_without_downgrading_newer_ones() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let worker = dir.path().join("render-worker.py");
        assert!(!needs_update(&worker)?);
        for version in [1, 2, 3] {
            fs::write(
                &worker,
                format!("POOL_PARTICIPATION_VERSION = {version}\r\n"),
            )?;
            assert_eq!(needs_update(&worker)?, version < 2);
        }
        Ok(())
    }

    #[test]
    fn upgrading_a_legacy_worker_backs_it_up_and_preserves_off() -> Result<()> {
        let home = tempfile::tempdir()?;
        let dir = home.path();
        let worker = dir.join("render-worker.py");
        fs::write(&worker, b"legacy")?;
        set_in(dir, false)?;
        assert!(needs_update(&worker)?);
        replace_worker(&worker)?;
        assert!(!needs_update(&worker)?);
        assert!(!read(dir)?.enabled);
        let backup = fs::read_dir(dir)?
            .flatten()
            .map(|e| e.path())
            .find(|p| p.extension().is_some_and(|e| e == "bak"))
            .unwrap();
        assert_eq!(fs::read(backup)?, b"legacy");
        Ok(())
    }

    #[test]
    fn status_tracks_finalization_and_ignores_unmanaged_processes() -> Result<()> {
        let home = tempfile::tempdir()?;
        let dir = home.path();
        let active = dir.join("active-jobs");
        fs::create_dir(&active)?;
        let record = active.join("job.json");
        let mut job =
            serde_json::json!({"managed_by_pool":false, "worker_pid": std::process::id()});
        fs::write(&record, job.to_string())?;
        assert!(!finishing(dir)?);
        job["pool_worker"] = true.into();
        fs::write(&record, job.to_string())?;
        assert!(finishing(dir)?);
        fs::remove_file(record)?;
        assert!(!finishing(dir)?);
        Ok(())
    }
}
