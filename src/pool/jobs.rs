//! Detached async pool jobs (`cl pool submit/jobs/logs/wait/cancel` and MCP `pool_*`).
//!
//! Remote workers with `render-worker.py` (e.g. `room-pc`) execute detached jobs
//! inside a Windows Job Object so they survive SSH disconnects and tool timeouts.
//! Local detached jobs run via a hidden `cl pool run-detached <spec.json>` child
//! process, giving identical submit/logs/wait/cancel semantics on Linux, Windows,
//! and macOS.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::process::Command;

use super::exec::{
    ActiveJobGuard, DEFAULT_EXCLUDES, LocalJobStageLock, RunOptions, admit_local_job, bound_output,
    collect_out_files, default_local_python, job_resources_for, markdown_images_for,
    missing_program_error, pick_target_worker, readable_job_label, run_cl_sync,
    shared_name_from_arg, short_id, stage_local_inputs, stage_remote_inputs, validate_job_name,
};
use super::guard::{self, JobResources};
use super::workloads::infer_kind;
use super::{
    LockMode, PoolConfig, WorkerConfig, current_exe_or_cl, hide_window, home_dir, local_memory_mib,
};
use crate::util::Route;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubmitReport {
    pub run_id: String,
    pub job: String,
    pub target: String,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub log_file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote_job_rel: Option<String>,
    pub upload_s: f64,
    /// Who started the job (thread title, `--owner`, or the user name).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub owner: String,
    /// Absolute local folder `pool wait` puts the results in when `--out` was given.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub out_dir: Option<String>,
    /// The command that waits for this job and collects its results.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub wait_command: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobRecord {
    pub run_id: String,
    pub job: String,
    pub target: String,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lane: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finished_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub log_file: Option<String>,
    /// Who started the job.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    /// A readable name: the job name, or the command when the name was generated.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cmd: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub queued_ms: Option<u64>,
    /// Why the job failed, when the worker recorded a reason.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Absolute local folder holding this job's results, once they are on this computer.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub out_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub out_files: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub markdown_images: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct JobsReport {
    pub active: Vec<JobRecord>,
    pub recent: Vec<JobRecord>,
}

#[derive(Debug, Clone, Serialize)]
pub struct LogsReport {
    pub run_id: String,
    pub target: String,
    pub lines: usize,
    pub text: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct WaitReport {
    pub run_id: String,
    pub job: String,
    pub target: String,
    pub status: String,
    pub timed_out: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub out_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub out_files: Vec<String>,
    /// Ready-to-paste Markdown image tags for the pictures among `out_files`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub markdown_images: Vec<String>,
    /// Why the job failed, when a reason is known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub log_tail: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CancelMatch {
    pub run_id: String,
    pub job: String,
    pub target: String,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CancelReport {
    pub target: String,
    pub canceled: HashMap<String, Vec<String>>,
    /// True when a job name matched several live runs and nothing was cancelled.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ambiguous: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub matches: Vec<CancelMatch>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// What this computer remembers about a job it submitted, so `pool wait` and
/// `pool jobs` know where the results belong without being told again.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct SubmitRecord {
    run_id: String,
    job: String,
    target: String,
    #[serde(default)]
    owner: String,
    #[serde(default)]
    cmd: String,
    /// Absolute local folder for the results (`--out` at submit time).
    #[serde(default)]
    out: Option<String>,
    /// Folder under the remote job folder that holds this run's output.
    #[serde(default)]
    out_rel: Option<String>,
    #[serde(default)]
    submitted_ms: u64,
    /// Set once the results were copied into `out`.
    #[serde(default)]
    pulled: bool,
}

fn submit_record_path(run_id: &str) -> Result<PathBuf> {
    let home = home_dir().context("could not locate user home directory")?;
    Ok(home
        .join(".cache")
        .join("render-link")
        .join("pool-submits")
        .join(format!("{run_id}.json")))
}

fn legacy_submit_record_path(run_id: &str) -> Option<PathBuf> {
    let home = home_dir()?;
    Some(
        home.join(".cache")
            .join("computer-link")
            .join("pool-submits")
            .join(format!("{run_id}.json")),
    )
}

fn load_submit_record(run_id: &str) -> Option<SubmitRecord> {
    if let Ok(path) = submit_record_path(run_id)
        && let Ok(text) = fs::read_to_string(path)
        && let Ok(rec) = serde_json::from_str(&text)
    {
        return Some(rec);
    }
    let legacy = legacy_submit_record_path(run_id)?;
    serde_json::from_str(&fs::read_to_string(legacy).ok()?).ok()
}

fn save_submit_record(rec: &SubmitRecord) {
    if let Ok(path) = submit_record_path(&rec.run_id) {
        let _ = write_json_atomic(&path, rec);
        prune_submit_records(path.parent());
    }
}

/// Keeps the newest 500 records; they are only hints, never the job itself.
fn prune_submit_records(dir: Option<&Path>) {
    let Some(dir) = dir else { return };
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<(SystemTime, PathBuf)> = entries
        .flatten()
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .collect();
    if files.len() <= 500 {
        return;
    }
    files.sort_by_key(|f| std::cmp::Reverse(f.0));
    for (_, path) in files.into_iter().skip(500) {
        let _ = fs::remove_file(path);
    }
}

fn absolute_out(out: &Path) -> String {
    let _ = fs::create_dir_all(out);
    let absolute = out
        .canonicalize()
        .unwrap_or_else(|_| std::path::absolute(out).unwrap_or_else(|_| out.to_path_buf()));
    crate::util::simplify(absolute)
        .to_string_lossy()
        .into_owned()
}

const ACTIVE_STATUSES: [&str; 3] = ["queued", "waiting", "running"];
const FINISHED_STATUSES: [&str; 5] = ["done", "failed", "canceled", "timed_out", "lost"];

fn is_active_status(status: &str) -> bool {
    ACTIVE_STATUSES.contains(&status)
}

fn is_finished_status(status: &str) -> bool {
    FINISHED_STATUSES.contains(&status)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct LocalDetachedSpec {
    #[serde(default)]
    generation: u64,
    run_id: String,
    job: String,
    kind: String,
    work_dir: PathBuf,
    in_dir: PathBuf,
    out_dir: PathBuf,
    shared_str: String,
    mount_str: String,
    cwd: Option<String>,
    env: HashMap<String, String>,
    command: Vec<String>,
    min_free_mib: u64,
    #[serde(default = "default_lock_auto")]
    lock: LockMode,
    #[serde(default = "default_wait_secs")]
    wait_secs: u64,
    #[serde(default)]
    timeout_secs: Option<u64>,
    #[serde(default)]
    resources: Option<JobResources>,
    log_file: PathBuf,
    state_file: PathBuf,
    cancel_file: PathBuf,
}

fn default_lock_auto() -> LockMode {
    LockMode::Auto
}
fn default_wait_secs() -> u64 {
    300
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct LocalRunState {
    run_id: String,
    job: String,
    kind: String,
    status: String,
    worker_pid: u32,
    pid: Option<u32>,
    queued_ms: u64,
    started_ms: Option<u64>,
    finished_ms: Option<u64>,
    exit_code: Option<i32>,
    work_dir: String,
    out_dir: String,
    log_file: String,
    cancel_file: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    owner: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cmd: Option<String>,
}

impl LocalRunState {
    /// A state file still says the job is going, but its supervisor is gone.
    fn mark_lost_if_dead(&mut self) {
        if is_active_status(&self.status) && !is_local_pid_alive(self.worker_pid) {
            self.status = "lost".to_owned();
            if self.error.is_none() {
                self.error =
                    Some("the process supervising this job is no longer running".to_owned());
            }
        }
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn local_runs_root() -> Result<PathBuf> {
    let home = home_dir().context("could not locate user home directory")?;
    Ok(home.join(".cache").join("render-link").join("pool-runs"))
}

fn legacy_local_runs_root() -> Option<PathBuf> {
    let home = home_dir()?;
    Some(home.join(".cache").join("computer-link").join("pool-runs"))
}

fn local_state_file(run_id: &str) -> Result<PathBuf> {
    Ok(local_runs_root()?.join(format!("{run_id}.json")))
}

fn active_jobs_dir() -> Result<PathBuf> {
    let home = home_dir().context("could not locate user home directory")?;
    Ok(home
        .join(".local")
        .join("share")
        .join("Alterra")
        .join("active-jobs"))
}

fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    crate::util::atomic_write(path, |file| {
        serde_json::to_writer_pretty(file, value)?;
        Ok(())
    })
}

pub(super) fn is_local_pid_alive(pid: u32) -> bool {
    if pid <= 1 {
        return false;
    }
    #[cfg(unix)]
    {
        // SAFETY: kill with signal 0 only checks process existence.
        let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
        rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::{
            GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        };
        const STILL_ACTIVE: u32 = 259;
        // SAFETY: Standard Win32 process-liveness check; handle is closed before returning.
        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if handle.is_null() {
                // A worker in another Windows logon session can deny queries.
                // Only ERROR_INVALID_PARAMETER establishes that the PID is gone.
                return std::io::Error::last_os_error().raw_os_error()
                    != Some(windows_sys::Win32::Foundation::ERROR_INVALID_PARAMETER as i32);
            }
            let mut code = 0u32;
            let ok = GetExitCodeProcess(handle, &mut code) != 0;
            CloseHandle(handle);
            !ok || code == STILL_ACTIVE
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = pid;
        false
    }
}

fn worker_script_cmd(worker: &WorkerConfig, args: &str) -> String {
    if worker.os.eq_ignore_ascii_case("windows") {
        format!(r#"py -3 -X utf8 "%USERPROFILE%\.local\bin\render-worker.py" {args}"#)
    } else {
        format!("python3 ~/.local/bin/render-worker.py {args}")
    }
}

/// The job file on the worker, to go inside double quotes. A shell expands
/// `$HOME` there, but not `~`.
fn remote_spec_path(os: &str, root: &str, job_id: &str, spec_name: &str) -> String {
    if os.eq_ignore_ascii_case("windows") {
        format!(r#"%USERPROFILE%\{root}\{job_id}\{spec_name}"#)
    } else {
        format!("$HOME/{root}/{job_id}/{spec_name}")
    }
}

async fn worker_json_call(worker: &WorkerConfig, via: Route, args: &str) -> Result<Value> {
    let cl = current_exe_or_cl();
    let cmd = worker_script_cmd(worker, args);
    let mut call_cmd = Command::new(&cl);
    hide_window(&mut call_cmd);
    call_cmd
        .args(["run", "--via", via.as_arg(), &worker.device, &cmd])
        .stdin(Stdio::null());
    let output = super::run_command_output(&mut call_cmd, Some(Duration::from_secs(30)))
        .await
        .with_context(|| format!("could not run `cl run` for {}", worker.name))?;

    let raw_out = String::from_utf8_lossy(&output.stdout);
    // The worker answers some questions with JSON and a non-zero exit code
    // (unknown run, ambiguous cancel). That is an answer, not a transport failure.
    if !output.status.success()
        && let Some(start) = raw_out.find('{')
        && let Ok(doc) = serde_json::from_str::<Value>(&raw_out[start..])
        && doc.is_object()
    {
        return Ok(doc);
    }
    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr);
        let out = String::from_utf8_lossy(&output.stdout);
        let msg = if !err.trim().is_empty() {
            err.trim().to_owned()
        } else {
            out.trim().to_owned()
        };
        bail!("worker {} failed: {msg}", worker.name);
    }
    let raw = String::from_utf8_lossy(&output.stdout);
    let start = raw.find('{').with_context(|| {
        format!(
            "unexpected worker output from {}: {}",
            worker.name,
            raw.trim()
        )
    })?;
    serde_json::from_str(&raw[start..])
        .with_context(|| format!("invalid JSON from worker {}", worker.name))
}

/// Submits a detached async job to `auto`, `local`, or a specific pool peer.
pub async fn submit(cfg: &PoolConfig, opts: RunOptions) -> Result<SubmitReport> {
    ensure!(!opts.command.is_empty(), "supply a command after `--`");
    if let Some(job) = &opts.job {
        validate_job_name(job)?;
    }

    let chosen_worker = pick_target_worker(cfg, &opts).await?;
    let job_id = opts
        .job
        .clone()
        .unwrap_or_else(|| format!("job-{}", short_id()));
    let run_id = format!("{job_id}-{}", short_id());

    match chosen_worker {
        Some(worker) if worker.uses_worker_script => {
            submit_remote_worker(cfg, &worker, &opts, &job_id, &run_id).await
        }
        Some(worker) => {
            bail!(
                "detached `pool submit` requires render-worker.py on `{}`; use `pool run` for peers without it",
                worker.name
            );
        }
        None => submit_local(cfg, &opts, &job_id, &run_id),
    }
}

async fn submit_remote_worker(
    cfg: &PoolConfig,
    worker: &WorkerConfig,
    opts: &RunOptions,
    job_id: &str,
    run_id: &str,
) -> Result<SubmitReport> {
    let t0 = Instant::now();
    let cl = current_exe_or_cl();
    let via = opts.via;
    let root = &cfg.remote_staging_root;
    let remote_job_rel = format!("{root}/{job_id}");

    // Held until the worker has the run on record, so a second submit with the
    // same job name sees this one and uploads into its own folder.
    let stage_lock = LocalJobStageLock::acquire(&worker.name, job_id, opts.wait_secs).await?;
    let plan = stage_remote_inputs(cfg, worker, opts, job_id, run_id, false).await?;

    let shared_name = shared_name_from_arg(opts.shared_dir.as_deref());
    let spec_name = format!("job.{run_id}.json");
    let res = job_resources_for(opts, Some(32_768));
    let effective_gpu_slots = if res.whole_gpu {
        1
    } else {
        opts.gpu_slots.clamp(1, 2)
    };
    let staged_excludes: Vec<String> = if plan.staged_in_rel.is_some() {
        DEFAULT_EXCLUDES
            .iter()
            .map(|s| (*s).to_owned())
            .chain(opts.excludes.iter().cloned())
            .collect()
    } else {
        Vec::new()
    };
    let spec = json!({
        "job_name": job_id,
        "submitted_by": crate::util::local_hostname(),
        "run_id": run_id,
        "owner": res.owner,
        "priority": res.priority,
        "kind": infer_kind(&opts.command, opts.kind.as_deref()),
        "argv": opts.command,
        "cwd": opts.cwd.as_deref().unwrap_or("{work}"),
        "env": opts.env,
        "wait_lock": opts.wait_secs,
        "timeout_secs": opts.timeout_secs.filter(|&s| s > 0),
        "min_free_mib": 4096,
        "min_disk_mib": 1024,
        "reserved_ram_mib": res.reserve_ram_mib,
        "reserved_vram_mib": res.reserve_vram_mib,
        "memory_limit_mib": res.memory_limit_mib,
        "managed_by_pool": true,
        "whole_gpu": res.whole_gpu,
        "lock_mode": opts.effective_lock(&res).as_str(),
        "gpu_slots": effective_gpu_slots,
        "py_env": opts.py_env,
        "py_deps": opts.py_deps,
        "clear_out": true,
        "shared_name": shared_name,
        "out_subdir": plan.out_subdir,
        "staged_in_rel": plan.staged_in_rel,
        "staged_in_delete": opts.sync_delete && plan.staged_in_rel.is_some(),
        "staged_in_excludes": staged_excludes,
    });
    let tmp = tempfile::Builder::new()
        .prefix("cl-pool-submit-")
        .tempdir()?;
    let spec_path = tmp.path().join(&spec_name);
    fs::write(&spec_path, serde_json::to_vec_pretty(&spec)?)?;

    let mut send_cmd = Command::new(&cl);
    hide_window(&mut send_cmd);
    let send_out = send_cmd
        .args([
            "send",
            &worker.device,
            &spec_path.to_string_lossy(),
            "--to",
            &remote_job_rel,
            "--replace",
            "--via",
            via.as_arg(),
        ])
        .stdin(Stdio::null())
        .output()
        .await?;
    ensure!(
        send_out.status.success(),
        "could not send job spec to {}: {}",
        worker.name,
        String::from_utf8_lossy(&send_out.stderr).trim()
    );

    let spec_remote = remote_spec_path(&worker.os, root, job_id, &spec_name);
    let info = worker_json_call(
        worker,
        via,
        &format!(r#"submit "{spec_remote}" --run-id "{run_id}""#),
    )
    .await?;
    drop(stage_lock);
    if info.get("run_id").is_none() {
        bail!(
            "worker {} did not accept the job: {}",
            worker.name,
            info.get("error")
                .and_then(Value::as_str)
                .unwrap_or("no run id returned")
        );
    }

    let final_run_id = info
        .get("run_id")
        .and_then(Value::as_str)
        .unwrap_or(run_id)
        .to_owned();
    let out_abs = opts.out.as_deref().map(absolute_out);
    save_submit_record(&SubmitRecord {
        run_id: final_run_id.clone(),
        job: job_id.to_owned(),
        target: worker.name.clone(),
        owner: res.owner.clone(),
        cmd: opts.command.join(" ").chars().take(300).collect(),
        out: out_abs.clone(),
        out_rel: Some(plan.out_subdir.clone()),
        submitted_ms: now_ms(),
        pulled: false,
    });

    Ok(SubmitReport {
        wait_command: wait_command_for(&final_run_id, out_abs.as_deref()),
        run_id: final_run_id,
        job: job_id.to_owned(),
        target: worker.name.clone(),
        status: "queued".to_owned(),
        log_file: info
            .get("log_file")
            .and_then(Value::as_str)
            .map(str::to_owned),
        remote_job_rel: Some(remote_job_rel),
        upload_s: round2(t0.elapsed().as_secs_f64()),
        owner: res.owner,
        out_dir: out_abs,
    })
}

fn wait_command_for(run_id: &str, out: Option<&str>) -> String {
    match out {
        Some(_) => format!("rl wait {run_id} --json"),
        None => format!("rl wait {run_id} --out <dir> --json"),
    }
}

/// The reason a finished remote run failed, as its worker recorded it.
pub(super) async fn remote_run_error(
    worker: &WorkerConfig,
    via: Route,
    run_id: &str,
) -> Option<String> {
    let doc = worker_json_call(worker, via, &format!(r#"job-status "{run_id}""#))
        .await
        .ok()?;
    doc.get("status")?;
    doc.get("error").and_then(Value::as_str).map(str::to_owned)
}

fn submit_local(
    cfg: &PoolConfig,
    opts: &RunOptions,
    job_id: &str,
    run_id: &str,
) -> Result<SubmitReport> {
    let t0 = Instant::now();
    let generation = super::participation::generation()?;
    let (total_mib, avail_mib) = local_memory_mib();
    let kind = infer_kind(&opts.command, opts.kind.as_deref());
    let res = job_resources_for(opts, total_mib);
    guard::accepts_job_scope(
        &crate::util::local_hostname(),
        super::participation::job_scope(),
        &res,
        super::workloads::is_unreal_job(&kind, &opts.command),
    )
    .map_err(anyhow::Error::msg)?;
    if let Some(avail) = avail_mib {
        ensure!(
            avail >= opts.local_min_free_mib,
            "local available RAM ({avail} MiB) is below --local-min-free-mib ({} MiB)",
            opts.local_min_free_mib
        );
    }

    let runs_root = local_runs_root()?;
    let work_dir = runs_root.join(run_id);
    let in_dir = work_dir.join("in");
    fs::create_dir_all(&in_dir)?;
    let out_dir = match &opts.out {
        Some(p) => {
            fs::create_dir_all(p)?;
            crate::util::simplify(p.canonicalize().unwrap_or_else(|_| p.clone()))
        }
        None => {
            let p = work_dir.join("out");
            fs::create_dir_all(&p)?;
            p
        }
    };
    stage_local_inputs(&opts.sync_in, &opts.files, &in_dir)?;

    let mount_str = cfg
        .mount_local
        .clone()
        .unwrap_or_else(|| work_dir.to_string_lossy().into_owned());
    let shared_str = opts
        .shared_dir
        .as_deref()
        .map(|s| s.split(':').next().unwrap_or(s).to_owned())
        .unwrap_or_else(|| mount_str.clone());
    let log_file = work_dir.join("job.log");
    let state_file = local_state_file(run_id)?;
    let cancel_file = active_jobs_dir()?.join(format!("{run_id}.cancel"));
    let kind = infer_kind(&opts.command, opts.kind.as_deref());

    let (ram_total_mib, _) = local_memory_mib();
    let resources = job_resources_for(opts, ram_total_mib);
    let spec = LocalDetachedSpec {
        generation,
        run_id: run_id.to_owned(),
        job: job_id.to_owned(),
        kind: kind.clone(),
        work_dir: work_dir.clone(),
        in_dir,
        out_dir: out_dir.clone(),
        shared_str,
        mount_str,
        cwd: opts.cwd.clone(),
        env: opts.env.clone(),
        command: opts.command.clone(),
        min_free_mib: opts.local_min_free_mib,
        lock: opts.lock,
        wait_secs: opts.wait_secs,
        timeout_secs: opts.timeout_secs.filter(|&s| s > 0),
        resources: Some(resources.clone()),
        log_file: log_file.clone(),
        state_file: state_file.clone(),
        cancel_file: cancel_file.clone(),
    };
    let spec_path = work_dir.join("spec.json");
    write_json_atomic(&spec_path, &spec)?;

    // Written before the supervisor starts: it replaces this with its own state,
    // and a reader never finds the run missing in between.
    let cmd_preview: String = opts.command.join(" ").chars().take(300).collect();
    let mut initial = LocalRunState {
        run_id: run_id.to_owned(),
        job: job_id.to_owned(),
        kind: kind.clone(),
        status: "queued".to_owned(),
        worker_pid: std::process::id(),
        pid: None,
        queued_ms: now_ms(),
        started_ms: None,
        finished_ms: None,
        exit_code: None,
        work_dir: work_dir.to_string_lossy().into_owned(),
        out_dir: out_dir.to_string_lossy().into_owned(),
        log_file: log_file.to_string_lossy().into_owned(),
        cancel_file: cancel_file.to_string_lossy().into_owned(),
        error: None,
        owner: Some(resources.owner.clone()),
        cmd: Some(cmd_preview),
    };
    write_json_atomic(&state_file, &initial)?;

    let exe = crate::util::current_exe();
    let mut cmd = std::process::Command::new(&exe);
    cmd.args(["pool", "run-detached"])
        .arg(&spec_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let child = match crate::util::spawn_detached_hidden(&mut cmd) {
        Ok(child) => child,
        Err(e) => {
            let _ = fs::remove_file(&state_file);
            return Err(e).with_context(|| {
                format!(
                    "could not launch detached pool worker via {}",
                    exe.display()
                )
            });
        }
    };

    // The supervisor may already have written its own state; only fill in its
    // process id while the file still holds the placeholder above.
    if let Ok(text) = fs::read_to_string(&state_file)
        && let Ok(cur) = serde_json::from_str::<LocalRunState>(&text)
        && cur.worker_pid == std::process::id()
    {
        initial.worker_pid = child.id();
        let _ = write_json_atomic(&state_file, &initial);
    }

    Ok(SubmitReport {
        run_id: run_id.to_owned(),
        job: job_id.to_owned(),
        target: "local".to_owned(),
        status: "queued".to_owned(),
        log_file: Some(log_file.to_string_lossy().into_owned()),
        remote_job_rel: None,
        upload_s: round2(t0.elapsed().as_secs_f64()),
        owner: resources.owner,
        out_dir: Some(out_dir.to_string_lossy().into_owned()),
        wait_command: format!("rl wait {run_id} --json"),
    })
}

/// Executes a detached local job spec (invoked by hidden `cl pool run-detached`).
pub async fn run_detached_spec(spec_path: &Path) -> Result<i32> {
    let text = fs::read_to_string(spec_path)
        .with_context(|| format!("could not read detached spec {}", spec_path.display()))?;
    let spec: LocalDetachedSpec = serde_json::from_str(&text)?;
    let python_bin = default_local_python();
    let expand = |s: &str| -> String {
        s.replace("{in}", &spec.in_dir.to_string_lossy())
            .replace("{out}", &spec.out_dir.to_string_lossy())
            .replace("{work}", &spec.work_dir.to_string_lossy())
            .replace("{shared}", &spec.shared_str)
            .replace("{mount}", &spec.mount_str)
            .replace("{python}", &python_bin)
    };

    let mut argv: Vec<String> = spec.command.iter().map(|a| expand(a)).collect();
    if let Some(first) = argv.first_mut()
        && matches!(first.as_str(), "python" | "python3")
    {
        *first = python_bin.clone();
    }
    let cwd = spec
        .cwd
        .as_deref()
        .map(expand)
        .unwrap_or_else(|| spec.work_dir.to_string_lossy().into_owned());

    let (ram_total_mib, _) = local_memory_mib();
    let res = spec.resources.clone().unwrap_or_else(|| {
        JobResources::defaults_for(
            &spec.kind,
            &argv,
            ram_total_mib,
            None,
            None,
            None,
            None,
            None,
            false,
        )
    });

    let mut state = LocalRunState {
        run_id: spec.run_id.clone(),
        job: spec.job.clone(),
        kind: spec.kind.clone(),
        status: "waiting".to_owned(),
        worker_pid: std::process::id(),
        pid: None,
        queued_ms: now_ms(),
        started_ms: None,
        finished_ms: None,
        exit_code: None,
        work_dir: spec.work_dir.to_string_lossy().into_owned(),
        out_dir: spec.out_dir.to_string_lossy().into_owned(),
        log_file: spec.log_file.to_string_lossy().into_owned(),
        cancel_file: spec.cancel_file.to_string_lossy().into_owned(),
        error: None,
        owner: Some(res.owner.clone()),
        cmd: Some(argv.join(" ").chars().take(300).collect()),
    };
    if let Ok(text) = fs::read_to_string(&spec.state_file)
        && let Ok(prev) = serde_json::from_str::<LocalRunState>(&text)
    {
        state.queued_ms = prev.queued_ms;
    }
    let _ = write_json_atomic(&spec.state_file, &state);

    if let Some(msg) = argv
        .first()
        .and_then(|p| missing_program_error(p, Path::new(&cwd)))
    {
        if let Some(parent) = spec.log_file.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let _ = fs::write(
            &spec.log_file,
            format!("[rl-pool:local:{}] ERROR: {msg}\n", spec.job),
        );
        state.status = "failed".to_owned();
        state.exit_code = Some(127);
        state.finished_ms = Some(now_ms());
        state.error = Some(msg);
        let _ = write_json_atomic(&spec.state_file, &state);
        return Ok(127);
    }

    let mut admission = match admit_local_job(
        spec.generation,
        &spec.run_id,
        &spec.job,
        &spec.kind,
        &argv,
        spec.lock,
        spec.wait_secs,
        spec.min_free_mib,
        &res,
        Some(&spec.cancel_file),
    )
    .await
    {
        Ok(lock) => lock,
        Err(e) => {
            let was_canceled = spec.cancel_file.exists();
            let _ = fs::remove_file(&spec.cancel_file);
            state.status = if was_canceled { "canceled" } else { "failed" }.to_owned();
            state.exit_code = Some(if was_canceled { 130 } else { 1 });
            state.finished_ms = Some(now_ms());
            state.error = Some(format!("{e:#}"));
            let _ = write_json_atomic(&spec.state_file, &state);
            return Ok(if was_canceled { 130 } else { 1 });
        }
    };

    state.status = "running".to_owned();
    state.started_ms = Some(now_ms());

    if let Some(parent) = spec.log_file.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let mut log_fh = File::create(&spec.log_file)?;
    let _ = writeln!(
        log_fh,
        "[rl-pool:local:{}] owner={} priority={} limit={:?}MiB cwd={} cmd={}",
        spec.job,
        res.owner,
        res.priority,
        res.memory_limit_mib,
        cwd,
        argv.join(" ")
    );
    let stdout_fh = log_fh.try_clone()?;
    let stderr_fh = log_fh.try_clone()?;

    let (prog, prog_args) =
        guard::wrap_memory_limited_command(&argv, res.memory_limit_mib, &spec.run_id);
    let mut cmd = Command::new(&prog);
    hide_window(&mut cmd);
    cmd.args(&prog_args)
        .current_dir(&cwd)
        .env("RENDER_IN", &spec.in_dir)
        .env("RENDER_OUT", &spec.out_dir)
        .env("RENDER_WORK", &spec.work_dir)
        .env("RENDER_SHARED", &spec.shared_str)
        .env("RENDER_MOUNT", &spec.mount_str)
        .env("CL_POOL_NODE", "local")
        .env("CL_JOB_OWNER", &res.owner)
        .env("MPLBACKEND", "Agg")
        .env("QT_QPA_PLATFORM", "offscreen")
        .env("NO_AT_BRIDGE", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout_fh))
        .stderr(Stdio::from(stderr_fh));
    guard::apply_platform_job_env(&mut cmd, &spec.env);
    for (k, v) in &spec.env {
        cmd.env(k, expand(v));
    }
    #[cfg(unix)]
    unsafe {
        cmd.pre_exec(|| {
            libc::setpgid(0, 0);
            Ok(())
        });
    }

    let (mut child, _running) =
        match super::participation::launch(spec.generation, || Ok(cmd.spawn()?)) {
            Ok(c) => c,
            Err(e) => {
                let code = if e
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound)
                {
                    127
                } else {
                    1
                };
                let msg = format!("could not start `{prog}`: {e}");
                let _ = writeln!(log_fh, "[rl-pool:local:{}] ERROR: {msg}", spec.job);
                state.status = "failed".to_owned();
                state.exit_code = Some(code);
                state.finished_ms = Some(now_ms());
                state.error = Some(msg);
                let _ = write_json_atomic(&spec.state_file, &state);
                return Ok(code);
            }
        };
    #[cfg(windows)]
    let win_job = guard::WindowsMemoryJob::new(res.memory_limit_mib)
        .ok()
        .inspect(|job| {
            let _ = job.assign_child(&child);
        });
    let pid = child.id().unwrap_or(0);
    state.pid = Some(pid);
    let _ = write_json_atomic(&spec.state_file, &state);
    let _guard = ActiveJobGuard::register_managed(
        &spec.run_id,
        &spec.job,
        &spec.kind,
        admission.lane.name(),
        pid,
        pid,
        &argv.join(" "),
        &res,
        Some(&spec.cancel_file),
    );
    admission.started(&_guard);

    let deadline = spec
        .timeout_secs
        .filter(|&t| t > 0)
        .map(|t| Instant::now() + Duration::from_secs(t));
    let mut canceled = false;
    let mut timed_out = false;
    let exit_code = loop {
        if let Some(status) = child.try_wait()? {
            break status.code().unwrap_or(1);
        }
        let cancel_now = spec.cancel_file.exists();
        let timeout_now = deadline.is_some_and(|d| Instant::now() >= d);
        if cancel_now || timeout_now {
            canceled = cancel_now;
            timed_out = !cancel_now;
            let _ = writeln!(
                log_fh,
                "[rl-pool:local:{}] {}; ending the whole process tree",
                spec.job,
                if cancel_now {
                    "cancel requested".to_owned()
                } else {
                    format!("time limit of {}s reached", spec.timeout_secs.unwrap_or(0))
                }
            );
            #[cfg(windows)]
            if let Some(job) = &win_job {
                job.terminate();
            }
            #[cfg(unix)]
            if pid > 1 {
                // SAFETY: signals the job's own process group, created by `setpgid` above.
                unsafe {
                    libc::kill(-(pid as libc::pid_t), libc::SIGTERM);
                }
                let _ = tokio::time::timeout(Duration::from_millis(1500), child.wait()).await;
                // SAFETY: as above; whatever ignored SIGTERM is killed.
                unsafe {
                    libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
                }
            }
            let _ = child.kill().await;
            let _ = child.wait().await;
            break if cancel_now { 130 } else { 124 };
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    };

    let _ = fs::remove_file(&spec.cancel_file);
    state.status = if canceled {
        "canceled"
    } else if timed_out {
        "timed_out"
    } else if exit_code == 0 {
        "done"
    } else {
        "failed"
    }
    .to_owned();
    if timed_out {
        state.error = Some(format!(
            "job timed out after {}s",
            spec.timeout_secs.unwrap_or(0)
        ));
    }
    state.exit_code = Some(exit_code);
    state.finished_ms = Some(now_ms());
    let _ = write_json_atomic(&spec.state_file, &state);
    Ok(exit_code)
}

/// Result files already on this computer, capped so a job list stays readable.
fn local_results(dir: &str) -> (Vec<String>, Vec<String>) {
    let mut files = collect_out_files(Path::new(dir));
    files.truncate(40);
    let images = markdown_images_for(&files);
    (files, images)
}

fn find_existing_local_state_file(run_id: &str) -> Option<PathBuf> {
    if let Ok(path) = local_state_file(run_id)
        && path.is_file()
    {
        return Some(path);
    }
    let legacy = legacy_local_runs_root()?.join(format!("{run_id}.json"));
    legacy.is_file().then_some(legacy)
}

fn read_local_states() -> Vec<LocalRunState> {
    let mut roots = Vec::new();
    if let Ok(root) = local_runs_root() {
        roots.push(root);
    }
    if let Some(legacy) = legacy_local_runs_root() {
        roots.push(legacy);
    }
    let mut files: Vec<(SystemTime, PathBuf)> = Vec::new();
    for root in roots {
        let Ok(entries) = fs::read_dir(&root) else {
            continue;
        };
        for p in entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("json"))
        {
            let mtime = fs::metadata(&p)
                .and_then(|m| m.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            files.push((mtime, p));
        }
    }
    files.sort_by_key(|a| std::cmp::Reverse(a.0));
    let mut seen = std::collections::HashSet::new();
    files
        .into_iter()
        .filter_map(|(_, path)| {
            let mut st: LocalRunState =
                serde_json::from_str(&fs::read_to_string(&path).ok()?).ok()?;
            if !seen.insert(st.run_id.clone()) {
                return None;
            }
            st.mark_lost_if_dead();
            Some(st)
        })
        .collect()
}

fn read_local_runs(limit: usize) -> (Vec<JobRecord>, Vec<JobRecord>) {
    let mut active = Vec::new();
    let mut recent = Vec::new();
    for st in read_local_states() {
        let live = is_active_status(&st.status);
        if !live && recent.len() >= limit {
            continue;
        }
        let (out_files, markdown_images) = if is_finished_status(&st.status) {
            local_results(&st.out_dir)
        } else {
            (Vec::new(), Vec::new())
        };
        let rec = JobRecord {
            label: Some(readable_job_label(&st.job, st.cmd.as_deref())),
            run_id: st.run_id,
            job: st.job,
            target: "local".to_owned(),
            status: st.status,
            kind: Some(st.kind),
            lane: Some("local".to_owned()),
            pid: st.pid,
            exit_code: st.exit_code,
            started_ms: st.started_ms,
            finished_ms: st.finished_ms,
            log_file: Some(st.log_file),
            owner: st.owner,
            cmd: st.cmd,
            queued_ms: Some(st.queued_ms),
            error: st.error,
            out_dir: Some(st.out_dir),
            out_files,
            markdown_images,
        };
        if live {
            active.push(rec.clone());
        }
        if recent.len() < limit {
            recent.push(rec);
        }
    }
    (active, recent)
}

fn parse_remote_job(worker_name: &str, v: &Value, default_status: &str) -> JobRecord {
    let text = |key: &str| v.get(key).and_then(Value::as_str).map(str::to_owned);
    let run_id = text("run_id").unwrap_or_else(|| "?".to_owned());
    let job = text("job").unwrap_or_else(|| "?".to_owned());
    let record = load_submit_record(&run_id);
    let cmd = text("cmd").or_else(|| record.as_ref().map(|r| r.cmd.clone()));
    let owner = text("owner").or_else(|| {
        record
            .as_ref()
            .map(|r| r.owner.clone())
            .filter(|o| !o.is_empty())
    });
    let status = text("status").unwrap_or_else(|| default_status.to_owned());
    // Results count as local only after `pool wait` copied them here.
    let out_dir = record.as_ref().and_then(|r| r.out.clone());
    let (out_files, markdown_images) = match (&record, &out_dir) {
        (Some(r), Some(dir)) if r.pulled => local_results(dir),
        _ => (Vec::new(), Vec::new()),
    };
    JobRecord {
        label: Some(readable_job_label(&job, cmd.as_deref())),
        run_id,
        job,
        target: worker_name.to_owned(),
        status,
        kind: text("kind"),
        lane: text("lane"),
        pid: v.get("pid").and_then(Value::as_u64).map(|p| p as u32),
        exit_code: v.get("exit_code").and_then(Value::as_i64).map(|c| c as i32),
        started_ms: v.get("started_ms").and_then(Value::as_u64),
        finished_ms: v.get("finished_ms").and_then(Value::as_u64),
        log_file: text("log_file"),
        owner,
        cmd,
        queued_ms: v.get("queued_ms").and_then(Value::as_u64),
        error: text("error"),
        out_dir,
        out_files,
        markdown_images,
    }
}

/// Lists active and recent detached pool jobs across local and remote workers.
pub async fn list_jobs(cfg: &PoolConfig, limit: usize) -> Result<JobsReport> {
    let limit = limit.clamp(1, 100);
    let (mut active, mut recent) = read_local_runs(limit);
    merge_local_guard_jobs(&mut active, &super::guard::local_snapshot(), "local");

    for worker in cfg
        .workers
        .iter()
        .filter(|w| w.enabled && w.uses_worker_script && !cfg.is_excluded(&w.name))
    {
        if let Ok(doc) =
            worker_json_call(worker, Route::Auto, &format!("jobs --limit {limit}")).await
        {
            // Running jobs come from the worker's live list; queued ones only
            // exist as run records, so both are merged here by run id.
            let mut seen = std::collections::HashSet::new();
            let records: Vec<JobRecord> = doc
                .get("recent")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .map(|item| parse_remote_job(&worker.name, item, "unknown"))
                        .collect()
                })
                .unwrap_or_default();
            if let Some(arr) = doc.get("active").and_then(Value::as_array) {
                for item in arr {
                    let mut rec = parse_remote_job(&worker.name, item, "running");
                    if let Some(full) = records.iter().find(|r| r.run_id == rec.run_id) {
                        rec.queued_ms = full.queued_ms;
                        rec.log_file = rec.log_file.or_else(|| full.log_file.clone());
                    }
                    seen.insert(rec.run_id.clone());
                    active.push(rec);
                }
            }
            for rec in &records {
                if is_active_status(&rec.status) && seen.insert(rec.run_id.clone()) {
                    active.push(rec.clone());
                }
            }
            recent.extend(records);
        }
    }
    recent.sort_by_key(|a| std::cmp::Reverse(a.started_ms.or(a.queued_ms)));
    recent.truncate(limit);
    Ok(JobsReport { active, recent })
}

fn read_tail_lines(path: &Path, tail: usize) -> Result<(usize, String)> {
    if !path.is_file() {
        return Ok((0, "(no log output yet)".to_owned()));
    }
    // A job may print bytes that are not UTF-8; the log is still worth showing.
    let text = String::from_utf8_lossy(&fs::read(path)?).into_owned();
    let all: Vec<&str> = text.lines().collect();
    let slice = if tail > 0 && all.len() > tail {
        &all[all.len() - tail..]
    } else {
        &all[..]
    };
    let joined = slice.join("\n");
    let (bounded, _) = bound_output(&joined);
    Ok((slice.len(), bounded))
}

#[derive(Debug, Clone, Deserialize)]
struct WorkerRunRecord {
    run_id: String,
    job: String,
    #[serde(default)]
    owner: Option<String>,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    lane: Option<String>,
    #[serde(default)]
    status: String,
    #[serde(default)]
    worker_pid: Option<u32>,
    #[serde(default)]
    pid: Option<u32>,
    #[serde(default)]
    queued_ms: Option<u64>,
    #[serde(default)]
    started_ms: Option<u64>,
    #[serde(default)]
    finished_ms: Option<u64>,
    #[serde(default)]
    exit_code: Option<i32>,
    #[serde(default)]
    out_dir: Option<String>,
    #[serde(default)]
    cmd: Option<String>,
    #[serde(default)]
    log_file: Option<String>,
    #[serde(default)]
    cancel_file: Option<String>,
    #[serde(default)]
    error: Option<String>,
}

fn local_worker_runs_dir(staging_root: &str) -> Option<PathBuf> {
    Some(home_dir()?.join(staging_root).join("_runs"))
}

fn read_worker_runs_in(
    runs_dir: &Path,
    target_name: &str,
    limit: usize,
) -> (Vec<JobRecord>, Vec<JobRecord>) {
    let Ok(entries) = fs::read_dir(runs_dir) else {
        return (Vec::new(), Vec::new());
    };
    let mut files: Vec<(SystemTime, PathBuf)> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("json"))
        .map(|p| {
            let mtime = fs::metadata(&p)
                .and_then(|m| m.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            (mtime, p)
        })
        .collect();
    files.sort_by_key(|a| std::cmp::Reverse(a.0));
    // Cap disk reads so a worker with thousands of old runs stays instantaneous.
    let read_cap = limit.saturating_mul(2).clamp(24, 120);
    let mut active = Vec::new();
    let mut recent = Vec::new();
    for (_, path) in files.into_iter().take(read_cap) {
        let Some(mut st) = fs::read_to_string(&path)
            .ok()
            .and_then(|text| serde_json::from_str::<WorkerRunRecord>(&text).ok())
        else {
            continue;
        };
        if is_active_status(&st.status)
            && let Some(wp) = st.worker_pid
            && !is_local_pid_alive(wp)
        {
            st.status = "lost".to_owned();
            if st.error.is_none() {
                st.error = Some("the worker process for this job is no longer running".to_owned());
            }
        }
        let live = is_active_status(&st.status);
        if !live && recent.len() >= limit {
            continue;
        }
        let (out_files, markdown_images) = match &st.out_dir {
            Some(dir) if is_finished_status(&st.status) => local_results(dir),
            _ => (Vec::new(), Vec::new()),
        };
        let rec = JobRecord {
            label: Some(readable_job_label(&st.job, st.cmd.as_deref())),
            run_id: st.run_id,
            job: st.job,
            target: target_name.to_owned(),
            status: st.status,
            kind: st.kind,
            lane: st.lane,
            pid: st.pid,
            exit_code: st.exit_code,
            started_ms: st.started_ms,
            finished_ms: st.finished_ms,
            log_file: st.log_file,
            owner: st.owner,
            cmd: st.cmd,
            queued_ms: st.queued_ms,
            error: st.error,
            out_dir: st.out_dir,
            out_files,
            markdown_images,
        };
        if live {
            active.push(rec.clone());
        }
        if recent.len() < limit {
            recent.push(rec);
        }
    }
    (active, recent)
}

fn read_local_submit_records(limit: usize) -> Vec<SubmitRecord> {
    let Some(home) = home_dir() else {
        return Vec::new();
    };
    let mut files: Vec<(SystemTime, PathBuf)> = Vec::new();
    for app in ["render-link", "computer-link"] {
        let dir = home.join(".cache").join(app).join("pool-submits");
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        for p in entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("json"))
        {
            let mtime = fs::metadata(&p)
                .and_then(|m| m.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            files.push((mtime, p));
        }
    }
    files.sort_by_key(|a| std::cmp::Reverse(a.0));
    let mut seen = std::collections::HashSet::new();
    files
        .into_iter()
        .filter_map(|(_, path)| {
            serde_json::from_str::<SubmitRecord>(&fs::read_to_string(path).ok()?).ok()
        })
        .filter(|rec| seen.insert(rec.run_id.clone()))
        .take(limit.clamp(16, 80))
        .collect()
}

/// Merges live foreground (`rl run` / `cl pool run`) and waiting jobs reported
/// by the local load guard into `active`, skipping any `run_id` already present
/// from detached `pool-runs` state files.
fn merge_local_guard_jobs(
    active: &mut Vec<JobRecord>,
    snap: &super::guard::GuardSnapshot,
    target: &str,
) {
    let mut seen: std::collections::HashSet<String> =
        active.iter().map(|r| r.run_id.clone()).collect();
    for j in &snap.running {
        if !seen.insert(j.run_id.clone()) {
            continue;
        }
        active.push(JobRecord {
            label: Some(j.job.clone()),
            run_id: j.run_id.clone(),
            job: j.job.clone(),
            target: target.to_owned(),
            status: j.status.clone(),
            kind: Some(j.kind.clone()),
            lane: Some(j.lane.clone()),
            pid: Some(j.pid),
            exit_code: None,
            started_ms: j.started_ms,
            finished_ms: None,
            log_file: None,
            owner: (!j.owner.is_empty()).then(|| j.owner.clone()),
            cmd: None,
            queued_ms: j.started_ms,
            error: None,
            out_dir: None,
            out_files: Vec::new(),
            markdown_images: Vec::new(),
        });
    }
    for w in &snap.waiting {
        if !seen.insert(w.run_id.clone()) {
            continue;
        }
        active.push(JobRecord {
            label: Some(w.job.clone()),
            run_id: w.run_id.clone(),
            job: w.job.clone(),
            target: target.to_owned(),
            status: "queued".to_owned(),
            kind: Some(w.kind.clone()),
            lane: Some(w.lane.clone()),
            pid: None,
            exit_code: None,
            started_ms: None,
            finished_ms: None,
            log_file: None,
            owner: (!w.owner.is_empty()).then(|| w.owner.clone()),
            cmd: None,
            queued_ms: Some(w.queued_ms),
            error: None,
            out_dir: None,
            out_files: Vec::new(),
            markdown_images: Vec::new(),
        });
    }
}

/// Fast, purely local snapshot of pool runs on this computer: detached local
/// runs (`pool-runs`), local worker runs (`~/<staging_root>/_runs`), and
/// locally pulled submit records (`pool-submits`). Also return recent dispatch
/// targets for older workers that omit the submitting host. Never spawns SSH.
pub(crate) fn read_local_jobs_snapshot(
    staging_root: &str,
    local_name: &str,
    limit: usize,
) -> (JobsReport, HashMap<String, String>) {
    let limit = limit.clamp(1, 100);
    let target = if local_name.trim().is_empty() {
        "local"
    } else {
        local_name.trim()
    };
    let (mut active, mut recent) = read_local_runs(limit);
    for rec in active.iter_mut().chain(recent.iter_mut()) {
        rec.target = target.to_owned();
    }
    let mut seen: std::collections::HashSet<String> = active
        .iter()
        .chain(recent.iter())
        .map(|r| r.run_id.clone())
        .collect();

    if let Some(runs_dir) = local_worker_runs_dir(staging_root) {
        let (w_active, w_recent) = read_worker_runs_in(&runs_dir, target, limit);
        for rec in w_active {
            if seen.insert(rec.run_id.clone()) {
                active.push(rec);
            }
        }
        for rec in w_recent {
            if !recent.iter().any(|r| r.run_id == rec.run_id) {
                recent.push(rec);
            }
        }
    }

    // Include pulled remote submits so their rendered outputs stay visible even
    // when the remote worker is offline or before a remote SSH refresh runs.
    let mut targets = HashMap::new();
    for sub in read_local_submit_records(limit) {
        targets.insert(sub.run_id.clone(), sub.target.clone());
        if !sub.pulled {
            continue;
        }
        let Some(out_dir) = sub.out.as_deref() else {
            continue;
        };
        if recent.iter().any(|r| r.run_id == sub.run_id) {
            continue;
        }
        let (out_files, markdown_images) = local_results(out_dir);
        if out_files.is_empty() {
            continue;
        }
        let cmd = (!sub.cmd.is_empty()).then_some(sub.cmd);
        let owner = (!sub.owner.is_empty()).then_some(sub.owner);
        recent.push(JobRecord {
            label: Some(readable_job_label(&sub.job, cmd.as_deref())),
            run_id: sub.run_id,
            job: sub.job,
            target: sub.target,
            status: "done".to_owned(),
            kind: None,
            lane: None,
            pid: None,
            exit_code: Some(0),
            started_ms: Some(sub.submitted_ms),
            finished_ms: None,
            log_file: None,
            owner,
            cmd,
            queued_ms: Some(sub.submitted_ms),
            error: None,
            out_dir: Some(out_dir.to_owned()),
            out_files,
            markdown_images,
        });
    }

    active.sort_by_key(|a| std::cmp::Reverse(a.started_ms.or(a.queued_ms)));
    recent.sort_by_key(|a| std::cmp::Reverse(a.started_ms.or(a.queued_ms)));
    recent.truncate(limit);
    (JobsReport { active, recent }, targets)
}

/// Fetches log tail for a detached job by `run_id`.
pub async fn job_logs(
    cfg: &PoolConfig,
    run_id: &str,
    target_hint: Option<&str>,
    tail: usize,
) -> Result<LogsReport> {
    if let Some(sf) = find_existing_local_state_file(run_id) {
        let st: LocalRunState = serde_json::from_str(&fs::read_to_string(&sf)?)?;
        let (lines, text) = read_tail_lines(Path::new(&st.log_file), tail)?;
        return Ok(LogsReport {
            run_id: run_id.to_owned(),
            target: "local".to_owned(),
            lines,
            text,
        });
    }
    // Check local worker runs (`~/<staging_root>/_runs/<run_id>.json`) so log
    // inspection works directly on worker hosts (e.g. Windows) without SSH.
    if let Some(runs_dir) = local_worker_runs_dir(&cfg.remote_staging_root) {
        let wf = runs_dir.join(format!("{run_id}.json"));
        if wf.is_file()
            && let Ok(st) = serde_json::from_str::<WorkerRunRecord>(&fs::read_to_string(&wf)?)
            && let Some(log_file) = st.log_file
        {
            let (lines, text) = read_tail_lines(Path::new(&log_file), tail)?;
            return Ok(LogsReport {
                run_id: run_id.to_owned(),
                target: "local".to_owned(),
                lines,
                text,
            });
        }
    }

    let cl = current_exe_or_cl();
    for worker in matching_workers(cfg, target_hint) {
        let cmd = worker_script_cmd(&worker, &format!(r#"logs "{run_id}" --tail {tail}"#));
        let mut log_cmd = Command::new(&cl);
        hide_window(&mut log_cmd);
        log_cmd
            .args(["run", "--via", "auto", &worker.device, &cmd])
            .stdin(Stdio::null());
        let out = super::run_command_output(&mut log_cmd, Some(Duration::from_secs(20))).await;
        if let Ok(res) = out
            && res.status.success()
        {
            let raw = String::from_utf8_lossy(&res.stdout).into_owned();
            let (bounded, _) = bound_output(&raw);
            let lines = bounded.lines().count();
            return Ok(LogsReport {
                run_id: run_id.to_owned(),
                target: worker.name,
                lines,
                text: bounded,
            });
        }
    }
    bail!("unknown run_id `{run_id}` across local and online pool workers");
}

fn matching_workers(cfg: &PoolConfig, hint: Option<&str>) -> Vec<WorkerConfig> {
    cfg.workers
        .iter()
        .filter(|w| w.enabled && w.uses_worker_script && !cfg.is_excluded(&w.name))
        .filter(|w| {
            hint.is_none_or(|h| w.name.eq_ignore_ascii_case(h) || w.device.eq_ignore_ascii_case(h))
        })
        .cloned()
        .collect()
}

/// Waits for a detached job to complete (or returns `timed_out: true` when
/// `timeout_secs` elapses) and pulls `{out}` into `out_dir`, or into the folder
/// given as `--out` when the job was submitted. Results of a failed job are
/// collected too, so its partial output and logs can be inspected.
pub async fn wait_job(
    cfg: &PoolConfig,
    run_id: &str,
    target_hint: Option<&str>,
    out_dir: Option<&Path>,
    via: Route,
    timeout_secs: u64,
    poll_ms: u64,
) -> Result<WaitReport> {
    let deadline = Instant::now() + Duration::from_secs(timeout_secs.max(1));
    let poll = Duration::from_millis(poll_ms.clamp(200, 10_000));

    if target_hint.is_none_or(|t| t.eq_ignore_ascii_case("local"))
        && let Some(sf) = find_existing_local_state_file(run_id)
    {
        loop {
            // The supervisor replaces this file atomically, but be patient with a
            // reader that catches it between two states.
            let Some(mut st) = fs::read_to_string(&sf)
                .ok()
                .and_then(|t| serde_json::from_str::<LocalRunState>(&t).ok())
            else {
                ensure!(
                    Instant::now() < deadline,
                    "could not read the state of `{run_id}`"
                );
                tokio::time::sleep(poll).await;
                continue;
            };
            st.mark_lost_if_dead();
            let finished = is_finished_status(&st.status);
            if finished || Instant::now() >= deadline {
                let mut out_files = Vec::new();
                let mut effective_out = None;
                if finished {
                    let src_out = PathBuf::from(&st.out_dir);
                    if let Some(dest) = out_dir
                        && dest.canonicalize().ok() != src_out.canonicalize().ok()
                    {
                        fs::create_dir_all(dest)?;
                        copy_dir_contents(&src_out, dest)?;
                        out_files = collect_out_files(dest);
                        effective_out = Some(absolute_out(dest));
                    } else if src_out.is_dir() {
                        out_files = collect_out_files(&src_out);
                        effective_out = Some(absolute_out(&src_out));
                    }
                }
                let log_tail = read_tail_lines(Path::new(&st.log_file), 40)
                    .ok()
                    .map(|(_, t)| t);
                return Ok(WaitReport {
                    run_id: run_id.to_owned(),
                    job: st.job,
                    target: "local".to_owned(),
                    status: st.status,
                    timed_out: !finished,
                    exit_code: st.exit_code,
                    out_dir: effective_out,
                    markdown_images: markdown_images_for(&out_files),
                    out_files,
                    error: st.error,
                    owner: st.owner,
                    log_tail,
                });
            }
            tokio::time::sleep(poll).await;
        }
    }

    let record = load_submit_record(run_id);
    // Ask the worker that took the job first, when this computer submitted it.
    let mut workers = matching_workers(cfg, target_hint);
    if let Some(rec) = &record {
        workers.sort_by_key(|w| !w.name.eq_ignore_ascii_case(&rec.target));
    }
    ensure!(
        !workers.is_empty(),
        "unknown run_id `{run_id}`: no local run with that id and no pool worker to ask"
    );
    let mut found_worker = None;
    let mut last_doc = None;
    let mut unreachable = Vec::new();
    // Retry transient SSH/transport failures (such as a banner timeout on a
    // busy worker) a couple of times before giving up on the initial lookup.
    for attempt in 0..3 {
        unreachable.clear();
        for w in &workers {
            match worker_json_call(w, via, &format!(r#"job-status "{run_id}""#)).await {
                // A worker that has the run always reports its status; an answer
                // without one means it does not know the id.
                Ok(doc) if doc.get("status").is_some() => {
                    found_worker = Some(w.clone());
                    last_doc = Some(doc);
                    break;
                }
                Ok(_) => {}
                Err(e) => unreachable.push(format!("{}: {e:#}", w.name)),
            }
        }
        if found_worker.is_some()
            || unreachable.is_empty()
            || attempt == 2
            || Instant::now() >= deadline
        {
            break;
        }
        tokio::time::sleep(poll.min(Duration::from_secs(2))).await;
    }
    let Some(worker) = found_worker else {
        if unreachable.is_empty() {
            bail!("unknown run_id `{run_id}` across local and online pool workers");
        }
        bail!(
            "could not look up run `{run_id}`: {}. The run may still exist; try again when \
             the worker is reachable",
            unreachable.join("; ")
        );
    };

    loop {
        let doc = match last_doc.take() {
            Some(d) => d,
            None => {
                match worker_json_call(&worker, via, &format!(r#"job-status "{run_id}""#)).await {
                    Ok(d) if d.get("status").is_some() => d,
                    // A dropped connection while polling is not the job failing.
                    other => {
                        if Instant::now() >= deadline {
                            let why = match other {
                                Err(e) => format!("{e:#}"),
                                Ok(_) => "the worker no longer lists this run".to_owned(),
                            };
                            return Ok(WaitReport {
                                run_id: run_id.to_owned(),
                                job: record.as_ref().map_or("?", |r| r.job.as_str()).to_owned(),
                                target: worker.name,
                                status: "unknown".to_owned(),
                                timed_out: true,
                                exit_code: None,
                                out_dir: None,
                                out_files: Vec::new(),
                                markdown_images: Vec::new(),
                                error: Some(format!("could not read the job's status: {why}")),
                                owner: record.map(|r| r.owner).filter(|o| !o.is_empty()),
                                log_tail: None,
                            });
                        }
                        tokio::time::sleep(poll).await;
                        continue;
                    }
                }
            }
        };
        let text = |key: &str| doc.get(key).and_then(Value::as_str).map(str::to_owned);
        let status = text("status").unwrap_or_else(|| "unknown".to_owned());
        let job = text("job").unwrap_or_else(|| "?".to_owned());
        let exit_code = doc
            .get("exit_code")
            .and_then(Value::as_i64)
            .map(|c| c as i32);
        let finished = is_finished_status(&status);

        if finished || Instant::now() >= deadline {
            let mut out_files = Vec::new();
            let mut effective_out = None;
            let mut error = text("error");
            if status == "lost" && error.is_none() {
                error = Some(
                    "the worker process for this job disappeared before it finished".to_owned(),
                );
            }
            let dest = out_dir.map(Path::to_path_buf).or_else(|| {
                record
                    .as_ref()
                    .and_then(|r| r.out.clone())
                    .map(PathBuf::from)
            });
            if finished && let Some(dest) = dest {
                fs::create_dir_all(&dest)?;
                let out_rel = record
                    .as_ref()
                    .and_then(|r| r.out_rel.clone())
                    .or_else(|| text("out_rel"))
                    .unwrap_or_else(|| "out".to_owned());
                let remote_out_rel = format!("{}/{}/{}", cfg.remote_staging_root, job, out_rel);
                let cl = current_exe_or_cl();
                let pulled = run_cl_sync(
                    &cl,
                    &worker.device,
                    &dest,
                    &remote_out_rel,
                    via.as_arg(),
                    true,
                )
                .await;
                match pulled {
                    Ok(()) => {
                        if let Some(mut rec) = record.clone() {
                            rec.out = Some(absolute_out(&dest));
                            rec.pulled = true;
                            save_submit_record(&rec);
                        }
                    }
                    // A job that succeeded but whose results did not arrive is an error;
                    // for a failed job the missing output is only worth a note.
                    Err(e) if exit_code == Some(0) => return Err(e),
                    Err(e) => {
                        let note = format!("output could not be collected: {e:#}");
                        error = Some(match error {
                            Some(prev) => format!("{prev}; {note}"),
                            None => note,
                        });
                    }
                }
                out_files = collect_out_files(&dest);
                effective_out = Some(absolute_out(&dest));
            }
            let log_tail = job_logs(cfg, run_id, Some(&worker.name), 40)
                .await
                .ok()
                .map(|l| l.text);
            return Ok(WaitReport {
                run_id: run_id.to_owned(),
                job,
                target: worker.name,
                status,
                timed_out: !finished,
                exit_code,
                out_dir: effective_out,
                markdown_images: markdown_images_for(&out_files),
                out_files,
                error,
                owner: text("owner").or_else(|| record.map(|r| r.owner).filter(|o| !o.is_empty())),
                log_tail,
            });
        }
        tokio::time::sleep(poll).await;
    }
}

fn copy_dir_contents(src: &Path, dst: &Path) -> Result<()> {
    if !src.is_dir() {
        return Ok(());
    }
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let target = dst.join(entry.file_name());
        if entry.path().is_dir() {
            copy_dir_contents(&entry.path(), &target)?;
        } else {
            fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

fn write_cancel_file(path: &Path) -> bool {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    fs::write(path, b"cancel\n").is_ok()
}

struct LocalLive {
    run_id: String,
    job: String,
    status: String,
    owner: Option<String>,
    cancel_file: PathBuf,
}

pub(crate) fn has_live_local_jobs() -> bool {
    !local_live_jobs("cl-renders").is_empty()
}

/// Every local job that can still be cancelled: detached runs that are queued,
/// waiting for admission or running, and jobs started with `pool run`.
fn local_live_jobs(staging_root: &str) -> Vec<LocalLive> {
    let mut live: Vec<LocalLive> = read_local_states()
        .into_iter()
        .filter(|st| is_active_status(&st.status))
        .map(|st| LocalLive {
            run_id: st.run_id,
            job: st.job,
            status: st.status,
            owner: st.owner,
            cancel_file: PathBuf::from(st.cancel_file),
        })
        .collect();
    if let Ok(dir) = active_jobs_dir()
        && let Ok(entries) = fs::read_dir(&dir)
    {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) != Some("json") {
                continue;
            }
            let Some(v) = fs::read_to_string(&path)
                .ok()
                .and_then(|t| serde_json::from_str::<Value>(&t).ok())
            else {
                continue;
            };
            let text = |key: &str| v.get(key).and_then(Value::as_str).map(str::to_owned);
            let Some(rid) = text("run_id").filter(|r| !r.is_empty()) else {
                continue;
            };
            if live.iter().any(|l| l.run_id == rid) {
                continue;
            }
            let pid = v.get("pid").and_then(Value::as_u64).unwrap_or(0) as u32;
            if !is_local_pid_alive(pid) {
                continue;
            }
            live.push(LocalLive {
                cancel_file: text("cancel_file")
                    .map(PathBuf::from)
                    .unwrap_or_else(|| dir.join(format!("{rid}.cancel"))),
                run_id: rid,
                job: text("job").unwrap_or_default(),
                status: "running".to_owned(),
                owner: text("owner"),
            });
        }
    }
    if let Some(runs_dir) = local_worker_runs_dir(staging_root)
        && let Ok(entries) = fs::read_dir(&runs_dir)
    {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) != Some("json") {
                continue;
            }
            let Some(st) = fs::read_to_string(&path)
                .ok()
                .and_then(|text| serde_json::from_str::<WorkerRunRecord>(&text).ok())
            else {
                continue;
            };
            if !is_active_status(&st.status)
                || live.iter().any(|l| l.run_id == st.run_id)
                || st.worker_pid.is_some_and(|wp| !is_local_pid_alive(wp))
            {
                continue;
            }
            let cancel_file = st
                .cancel_file
                .map(PathBuf::from)
                .or_else(|| {
                    active_jobs_dir()
                        .ok()
                        .map(|d| d.join(format!("{}.cancel", st.run_id)))
                })
                .unwrap_or_else(|| runs_dir.join(format!("{}.cancel", st.run_id)));
            live.push(LocalLive {
                run_id: st.run_id,
                job: st.job,
                status: st.status,
                owner: st.owner,
                cancel_file,
            });
        }
    }
    live
}

/// Cancels a running, waiting or queued job by `run_id`, or by job name when
/// exactly one live run has that name. Several live runs with one name may
/// belong to different agents, so nothing is cancelled and they are listed.
pub async fn cancel_job(cfg: &PoolConfig, target_id: &str) -> Result<CancelReport> {
    let mut canceled: HashMap<String, Vec<String>> = HashMap::new();
    let local = local_live_jobs(&cfg.remote_staging_root);

    // Live remote runs, so a job name can be checked across every machine first.
    let mut remote: Vec<(WorkerConfig, CancelMatch)> = Vec::new();
    let workers = matching_workers(cfg, None);
    for worker in &workers {
        let Ok(doc) = worker_json_call(worker, Route::Auto, "jobs --limit 100").await else {
            continue;
        };
        for key in ["active", "recent"] {
            for item in doc.get(key).and_then(Value::as_array).into_iter().flatten() {
                let rec = parse_remote_job(&worker.name, item, "running");
                if is_active_status(&rec.status)
                    && !remote.iter().any(|(_, m)| m.run_id == rec.run_id)
                {
                    remote.push((
                        worker.clone(),
                        CancelMatch {
                            run_id: rec.run_id,
                            job: rec.job,
                            target: worker.name.clone(),
                            status: rec.status,
                            owner: rec.owner,
                        },
                    ));
                }
            }
        }
    }

    let exact_local = local.iter().find(|l| l.run_id == target_id);
    let exact_remote = remote.iter().find(|(_, m)| m.run_id == target_id);
    let by_name_local: Vec<&LocalLive> = local.iter().filter(|l| l.job == target_id).collect();
    let by_name_remote: Vec<&(WorkerConfig, CancelMatch)> =
        remote.iter().filter(|(_, m)| m.job == target_id).collect();

    let (local_pick, remote_pick) = if exact_local.is_some() || exact_remote.is_some() {
        (exact_local, exact_remote)
    } else if by_name_local.len() + by_name_remote.len() > 1 {
        let matches: Vec<CancelMatch> = by_name_local
            .iter()
            .map(|l| CancelMatch {
                run_id: l.run_id.clone(),
                job: l.job.clone(),
                target: "local".to_owned(),
                status: l.status.clone(),
                owner: l.owner.clone(),
            })
            .chain(by_name_remote.iter().map(|(_, m)| m.clone()))
            .collect();
        let ids: Vec<String> = matches
            .iter()
            .map(|m| {
                format!(
                    "{} ({} on {}, owner {})",
                    m.run_id,
                    m.status,
                    m.target,
                    m.owner.as_deref().unwrap_or("unknown")
                )
            })
            .collect();
        return Ok(CancelReport {
            target: target_id.to_owned(),
            canceled,
            ambiguous: true,
            error: Some(format!(
                "{} live runs are named `{target_id}`: {}. Nothing was cancelled; pass the \
                 run_id of the one you started",
                matches.len(),
                ids.join(", ")
            )),
            matches,
        });
    } else {
        (
            by_name_local.first().copied(),
            by_name_remote.first().copied(),
        )
    };

    if let Some(l) = local_pick
        && write_cancel_file(&l.cancel_file)
    {
        canceled.insert("local".to_owned(), vec![l.run_id.clone()]);
    }
    let mut error = None;
    if let Some((worker, m)) = remote_pick {
        match worker_json_call(worker, Route::Auto, &format!(r#"cancel "{}""#, m.run_id)).await {
            Ok(doc) => {
                let ids = string_array(&doc, "canceled");
                if !ids.is_empty() {
                    canceled.insert(worker.name.clone(), ids);
                }
            }
            Err(e) => error = Some(format!("{}: {e:#}", worker.name)),
        }
    } else if local_pick.is_none() {
        // Nothing listed under that id: still ask the workers, which also know
        // jobs started by other tools (`render-offload`).
        for worker in &workers {
            if let Ok(doc) =
                worker_json_call(worker, Route::Auto, &format!(r#"cancel "{target_id}""#)).await
            {
                if doc.get("ambiguous").and_then(Value::as_bool) == Some(true) {
                    return Ok(CancelReport {
                        target: target_id.to_owned(),
                        canceled,
                        ambiguous: true,
                        matches: Vec::new(),
                        error: doc.get("error").and_then(Value::as_str).map(str::to_owned),
                    });
                }
                let ids = string_array(&doc, "canceled");
                if !ids.is_empty() {
                    canceled.insert(worker.name.clone(), ids);
                }
            }
        }
    }

    Ok(CancelReport {
        target: target_id.to_owned(),
        canceled,
        ambiguous: false,
        matches: Vec::new(),
        error,
    })
}

fn string_array(doc: &Value, key: &str) -> Vec<String> {
    doc.get(key)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn result_paths_have_no_windows_prefix() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a.png"), b"x").unwrap();
        let out = absolute_out(dir.path());
        assert!(
            Path::new(&out).is_absolute() && !out.starts_with(r"\\?\"),
            "{out}"
        );
        let files = collect_out_files(dir.path());
        assert_eq!(files.len(), 1);
        assert!(files[0].starts_with(&out), "{files:?}");
    }

    #[test]
    fn job_file_path_expands_inside_quotes_on_every_worker() {
        assert_eq!(
            remote_spec_path("linux", "cl-renders", "job", "job.1.json"),
            "$HOME/cl-renders/job/job.1.json"
        );
        assert_eq!(
            remote_spec_path("windows", "cl-renders", "job", "job.1.json"),
            r"%USERPROFILE%\cl-renders\job\job.1.json"
        );
    }

    #[test]
    fn worker_script_cmd_uses_platform_python_launcher() {
        let win = WorkerConfig {
            name: "room-pc".into(),
            device: "room-pc".into(),
            os: "windows".into(),
            cpu_slots: 2,
            gpu_slots: 1,
            uses_worker_script: true,
            enabled: true,
        };
        assert!(worker_script_cmd(&win, "jobs --limit 5").starts_with("py -3 -X utf8 "));

        let lin = WorkerConfig {
            os: "linux".into(),
            ..win
        };
        assert!(worker_script_cmd(&lin, "jobs --limit 5").starts_with("python3 "));
    }

    #[test]
    fn waiting_and_timed_out_are_known_job_states() {
        for s in ["queued", "waiting", "running"] {
            assert!(is_active_status(s) && !is_finished_status(s), "{s}");
        }
        for s in ["done", "failed", "canceled", "timed_out", "lost"] {
            assert!(is_finished_status(s) && !is_active_status(s), "{s}");
        }
    }

    #[test]
    fn a_job_whose_supervisor_died_is_reported_lost_with_a_reason() {
        let mut st = LocalRunState {
            run_id: "r".into(),
            job: "j".into(),
            kind: "compute".into(),
            status: "waiting".into(),
            // No process has this id, so the supervisor counts as gone.
            worker_pid: 0,
            pid: None,
            queued_ms: 0,
            started_ms: None,
            finished_ms: None,
            exit_code: None,
            work_dir: String::new(),
            out_dir: String::new(),
            log_file: String::new(),
            cancel_file: String::new(),
            error: None,
            owner: None,
            cmd: None,
        };
        st.mark_lost_if_dead();
        assert_eq!(st.status, "lost");
        assert!(st.error.is_some());

        st.status = "done".into();
        st.error = None;
        st.mark_lost_if_dead();
        assert_eq!(st.status, "done");
    }

    #[test]
    fn read_tail_lines_survives_bytes_that_are_not_utf8() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let log = dir.path().join("job.log");
        fs::write(&log, b"ok\n\xff\xfe broken\n\xe4\xbd\xa0\xe5\xa5\xbd\n")?;
        let (count, text) = read_tail_lines(&log, 10)?;
        assert_eq!(count, 3);
        assert!(text.ends_with("\u{4f60}\u{597d}"), "{text}");
        Ok(())
    }

    #[test]
    fn read_tail_lines_returns_only_requested_tail() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let log = dir.path().join("job.log");
        fs::write(&log, "l1\nl2\nl3\nl4\nl5\n")?;
        let (count, text) = read_tail_lines(&log, 2)?;
        assert_eq!(count, 2);
        assert_eq!(text, "l4\nl5");
        Ok(())
    }

    #[test]
    fn read_worker_runs_loads_finished_outputs_and_marks_dead_active_runs_lost() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let runs = dir.path().join("_runs");
        let out = dir.path().join("hero/runs/r-done/out");
        fs::create_dir_all(&runs)?;
        fs::create_dir_all(&out)?;
        fs::write(out.join("frame01.png"), b"png")?;
        fs::write(out.join("mesh.glb"), b"glb")?;

        fs::write(
            runs.join("r-done.json"),
            serde_json::to_vec(&json!({
                "run_id": "r-done",
                "job": "hero-render",
                "owner": "alice",
                "kind": "render",
                "lane": "gpu",
                "status": "done",
                "exit_code": 0,
                "queued_ms": 1000,
                "started_ms": 1100,
                "finished_ms": 2500,
                "out_dir": out.to_string_lossy(),
                "cmd": "blender -b hero.blend -f 1",
                "log_file": dir.path().join("job.r-done.log").to_string_lossy(),
            }))?,
        )?;
        fs::write(
            runs.join("r-dead.json"),
            serde_json::to_vec(&json!({
                "run_id": "r-dead",
                "job": "stale-bake",
                "status": "running",
                "worker_pid": 0,
                "queued_ms": 500,
            }))?,
        )?;

        let (active, recent) = read_worker_runs_in(&runs, "room-pc", 10);
        assert!(active.is_empty(), "dead worker run should not be active");
        assert_eq!(recent.len(), 2);
        let done = recent.iter().find(|r| r.run_id == "r-done").unwrap();
        assert_eq!(done.target, "room-pc");
        assert_eq!(done.status, "done");
        assert_eq!(done.out_files.len(), 2);
        assert_eq!(done.markdown_images.len(), 1);
        let dead = recent.iter().find(|r| r.run_id == "r-dead").unwrap();
        assert_eq!(dead.status, "lost");
        assert!(dead.error.is_some());
        Ok(())
    }
}
