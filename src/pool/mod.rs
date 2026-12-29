//! Multi-machine parallel compute pool (`cl pool`, `cl map`, `cl pipeline`).
//!
//! Parallelizes arbitrary commands, item fan-outs, and multi-stage DAG pipelines
//! across this computer and trusted Computer Link peers (e.g. Ubuntu + Room-PC)
//! over LAN/Tailscale. Works on Linux, Windows, and macOS.

mod cpu;
pub mod dag;
pub mod exec;
pub mod guard;
pub mod jobs;
pub(crate) mod membership;
pub mod participation;
pub(crate) mod workloads;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use anyhow::{Context, Result, ensure};
use clap::{Args as ClapArgs, Subcommand, ValueEnum};
use serde::{Deserialize, Serialize};
use tokio::process::Command;

use crate::process as activity;
use crate::util::Route;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LockMode {
    Auto,
    Cpu,
    Gpu,
    None,
}

impl LockMode {
    pub fn as_str(self) -> &'static str {
        match self {
            LockMode::Auto => "auto",
            LockMode::Cpu => "cpu",
            LockMode::Gpu => "gpu",
            LockMode::None => "none",
        }
    }

    pub fn parse(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(LockMode::Auto),
            "cpu" | "light" => Ok(LockMode::Cpu),
            "gpu" | "heavy" => Ok(LockMode::Gpu),
            "none" => Ok(LockMode::None),
            other => anyhow::bail!("invalid lock mode `{other}`: use auto, cpu, gpu, or none"),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkerConfig {
    pub name: String,
    pub device: String,
    #[serde(default = "default_os")]
    pub os: String,
    #[serde(default = "default_cpu_slots")]
    pub cpu_slots: usize,
    #[serde(default = "default_gpu_slots")]
    pub gpu_slots: u8,
    #[serde(default = "default_true")]
    pub uses_worker_script: bool,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

fn default_os() -> String {
    "windows".to_owned()
}
fn default_cpu_slots() -> usize {
    2
}
fn default_gpu_slots() -> u8 {
    1
}
fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PoolConfig {
    #[serde(default = "default_version")]
    pub version: u32,
    #[serde(default = "default_via")]
    pub default_via: String,
    #[serde(default = "default_staging_root")]
    pub remote_staging_root: String,
    #[serde(default = "default_local_min_ram")]
    pub local_min_free_mib: u64,
    #[serde(default)]
    pub mount_local: Option<String>,
    #[serde(default)]
    pub excluded: Vec<String>,
    #[serde(default)]
    pub workers: Vec<WorkerConfig>,
}

fn default_version() -> u32 {
    1
}
fn default_via() -> String {
    "auto".to_owned()
}
fn default_staging_root() -> String {
    "cl-renders".to_owned()
}
fn default_local_min_ram() -> u64 {
    if cfg!(target_os = "macos") {
        3584
    } else {
        5120
    }
}

impl PoolConfig {
    pub fn config_path() -> Result<PathBuf> {
        let home = home_dir().context("could not locate user home directory")?;
        Ok(home.join(".config").join("render-link").join("pool.json"))
    }

    fn legacy_computer_link_config_path() -> Option<PathBuf> {
        Some(
            home_dir()?
                .join(".config")
                .join("computer-link")
                .join("pool.json"),
        )
    }

    pub fn load() -> Result<Self> {
        let path = Self::config_path()?;
        if path.is_file() {
            let text = std::fs::read_to_string(&path)
                .with_context(|| format!("could not read {}", path.display()))?;
            let mut cfg: Self = serde_json::from_str(&text)
                .with_context(|| format!("could not parse {}", path.display()))?;
            if cfg.mount_local.is_none() {
                cfg.mount_local = detect_local_mount();
            }
            return Ok(cfg);
        }

        // Seamless migration from ~/.config/computer-link/pool.json when present.
        if let Some(legacy) = Self::legacy_computer_link_config_path()
            && legacy.is_file()
        {
            let text = std::fs::read_to_string(&legacy)
                .with_context(|| format!("could not read {}", legacy.display()))?;
            let mut cfg: Self = serde_json::from_str(&text)
                .with_context(|| format!("could not parse {}", legacy.display()))?;
            if cfg.mount_local.is_none() {
                cfg.mount_local = detect_local_mount();
            }
            return Ok(cfg);
        }

        // Seamless migration from ~/.config/render-offload/workers.json when present.
        if let Some(imported) = Self::import_render_offload_config() {
            return Ok(imported);
        }

        Ok(Self {
            version: 1,
            default_via: "auto".to_owned(),
            remote_staging_root: "cl-renders".to_owned(),
            local_min_free_mib: default_local_min_ram(),
            mount_local: detect_local_mount(),
            excluded: Vec::new(),
            workers: Vec::new(),
        })
    }

    pub fn save(&self) -> Result<()> {
        let path = Self::config_path()?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&path, serde_json::to_vec_pretty(self)?)?;
        Ok(())
    }

    fn import_render_offload_config() -> Option<Self> {
        let legacy = home_dir()?
            .join(".config")
            .join("render-offload")
            .join("workers.json");
        let text = std::fs::read_to_string(legacy).ok()?;
        let raw: serde_json::Value = serde_json::from_str(&text).ok()?;
        let excluded: Vec<String> = raw
            .get("excluded")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        let mut workers = Vec::new();
        let mut staging_root = "cl-renders".to_owned();
        if let Some(map) = raw.get("workers").and_then(|v| v.as_object()) {
            for (name, val) in map {
                if val.get("kind").and_then(|v| v.as_str()) == Some("local") {
                    continue;
                }
                let device = val
                    .get("device")
                    .and_then(|v| v.as_str())
                    .unwrap_or(name)
                    .to_owned();
                let os = val
                    .get("os")
                    .and_then(|v| v.as_str())
                    .unwrap_or("windows")
                    .to_owned();
                if let Some(sr) = val.get("staging_root").and_then(|v| v.as_str()) {
                    staging_root = sr.to_owned();
                }
                workers.push(WorkerConfig {
                    name: name.clone(),
                    device,
                    os,
                    cpu_slots: 2,
                    gpu_slots: 1,
                    uses_worker_script: val.get("worker_script").is_some(),
                    enabled: true,
                });
            }
        }
        Some(Self {
            version: 1,
            default_via: raw
                .get("default_via")
                .and_then(|v| v.as_str())
                .unwrap_or("auto")
                .to_owned(),
            remote_staging_root: staging_root,
            local_min_free_mib: 5120,
            mount_local: detect_local_mount(),
            excluded,
            workers,
        })
    }

    pub fn is_excluded(&self, name: &str) -> bool {
        self.excluded
            .iter()
            .any(|e| e.eq_ignore_ascii_case(name.trim()))
    }

    // Filter before choosing even a busy fallback. Result collection and
    // cancellation deliberately use the configured worker list instead.
    fn eligible_worker(&self, node: &NodeStatus) -> Option<WorkerConfig> {
        if !node.online || !node.pool_enabled || node.error.is_some() {
            return None;
        }
        self.find_worker(&node.name)
    }

    pub fn find_worker(&self, query: &str) -> Option<WorkerConfig> {
        let q = query.trim();
        if self.is_excluded(q) {
            return None;
        }
        self.workers
            .iter()
            .find(|w| {
                w.enabled && (w.name.eq_ignore_ascii_case(q) || w.device.eq_ignore_ascii_case(q))
            })
            .cloned()
    }
}

fn detect_local_mount() -> Option<String> {
    let p = Path::new("/mnt/room-pc");
    if p.is_dir() && std::fs::read_dir(p).is_ok() {
        Some(p.to_string_lossy().into_owned())
    } else {
        None
    }
}

pub fn home_dir() -> Option<PathBuf> {
    // Match Path.home() used by the worker, including Windows shells that set HOME.
    let (first, second) = if cfg!(windows) {
        ("USERPROFILE", "HOME")
    } else {
        ("HOME", "USERPROFILE")
    };
    std::env::var_os(first)
        .or_else(|| std::env::var_os(second))
        .map(PathBuf::from)
}

pub fn current_exe_or_cl() -> PathBuf {
    crate::util::cl_exe()
}

/// Ensures delegated pool helper commands and worker jobs never flash or open
/// a console window on Windows.
pub(super) fn hide_window(cmd: &mut Command) {
    #[cfg(windows)]
    cmd.creation_flags(crate::CREATE_NO_WINDOW);
    #[cfg(not(windows))]
    let _ = cmd;
}

#[derive(Debug, Clone, Serialize)]
pub struct NodeStatus {
    pub pool_enabled: bool,
    #[serde(default)]
    pub job_scope: participation::JobScope,
    pub name: String,
    pub device: String,
    pub os: String,
    pub online: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hosting: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub route_path: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub can_wake: bool,
    pub cpu_count: usize,
    pub ram_total_mib: Option<u64>,
    pub ram_free_mib: Option<u64>,
    pub busy: bool,
    pub cpu_busy: bool,
    pub cpu_slots_used: usize,
    pub cpu_slots_total: usize,
    pub queued_jobs: usize,
    pub active_jobs: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gpu_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vram_free_mib: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vram_total_mib: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub guard: Option<guard::GuardSnapshot>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PoolStatus {
    pub local: NodeStatus,
    pub remotes: Vec<NodeStatus>,
    pub excluded: Vec<String>,
    pub mount_local: Option<String>,
}

/// Cross-platform `(total_mib, available_mib)` RAM reading.
pub fn local_memory_mib() -> (Option<u64>, Option<u64>) {
    #[cfg(target_os = "linux")]
    {
        let Ok(text) = std::fs::read_to_string("/proc/meminfo") else {
            return (None, None);
        };
        let mut total = None;
        let mut avail = None;
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("MemTotal:") {
                total = rest
                    .split_whitespace()
                    .next()
                    .and_then(|v| v.parse::<u64>().ok())
                    .map(|kib| kib / 1024);
            } else if let Some(rest) = line.strip_prefix("MemAvailable:") {
                avail = rest
                    .split_whitespace()
                    .next()
                    .and_then(|v| v.parse::<u64>().ok())
                    .map(|kib| kib / 1024);
            }
        }
        (total, avail)
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
        let mut stat: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
        stat.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
        if unsafe { GlobalMemoryStatusEx(&mut stat) } != 0 {
            (
                Some(stat.ullTotalPhys / (1024 * 1024)),
                Some(stat.ullAvailPhys / (1024 * 1024)),
            )
        } else {
            (None, None)
        }
    }
    #[cfg(target_os = "macos")]
    {
        crate::util::macos_memory_mib()
    }
    #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
    {
        (None, None)
    }
}

/// Cross-platform `(total_mib, available_mib)` commit/pagefile memory reading.
/// Returns `(Some, Some)` on Windows (where allocations fail at commit limit
/// even while physical RAM is free) and `(None, None)` on other platforms.
pub fn local_commit_memory_mib() -> (Option<u64>, Option<u64>) {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
        let mut stat: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
        stat.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
        if unsafe { GlobalMemoryStatusEx(&mut stat) } != 0 {
            (
                Some(stat.ullTotalPageFile / (1024 * 1024)),
                Some(stat.ullAvailPageFile / (1024 * 1024)),
            )
        } else {
            (None, None)
        }
    }
    #[cfg(not(windows))]
    {
        (None, None)
    }
}

fn is_lock_file_busy(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    let Ok(file) = std::fs::File::open(path) else {
        return false;
    };
    matches!(
        file.try_lock_shared(),
        Err(std::fs::TryLockError::WouldBlock)
    )
}

pub fn probe_local_node(_cfg: &PoolConfig) -> NodeStatus {
    let snap = guard::local_snapshot();
    let jobs = activity::registered_jobs();
    let active_names: Vec<String> = if !snap.running.is_empty() {
        snap.running
            .iter()
            .map(|j| {
                format!(
                    "{}({}/{}, owner={}, prio={}, {})",
                    j.job, j.kind, j.lane, j.owner, j.priority, j.status
                )
            })
            .collect()
    } else {
        jobs.iter()
            .map(|j| format!("{}({}/{})", j.name, j.kind, j.lane))
            .collect()
    };
    let heavy = guard::heavy_lock_path();
    let split = guard::LocalLane::split(snap.policy.max_heavy_jobs);
    let busy = snap.heavy_lock_held
        || heavy.as_deref().is_some_and(is_lock_file_busy)
        || snap
            .running
            .iter()
            .any(|j| !split || !j.lane.starts_with("cpu"))
        || jobs.iter().any(|j| !split || !j.lane.starts_with("cpu"));
    let cpu_busy = if split {
        heavy.is_some_and(|path| {
            is_lock_file_busy(&path.with_file_name("cpu.lock"))
                || is_lock_file_busy(&path.with_file_name("heavy-1.lock"))
        }) || snap
            .running
            .iter()
            .any(|j| j.lane == "cpu" || j.lane == "heavy-1")
    } else {
        busy
    };
    let cpu_count = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    let host = snap.node.clone();

    NodeStatus {
        pool_enabled: snap.pool_enabled != Some(false),
        job_scope: snap.job_scope.unwrap_or_default(),
        name: "local".to_owned(),
        device: host,
        os: std::env::consts::OS.to_owned(),
        online: true,
        hosting: None,
        commit: None,
        route_path: Some("local".to_owned()),
        can_wake: false,
        cpu_count,
        ram_total_mib: snap.ram_total_mib,
        ram_free_mib: snap.ram_free_mib,
        busy,
        cpu_busy,
        cpu_slots_used: usize::from(cpu_busy),
        cpu_slots_total: 1,
        queued_jobs: snap.waiting.len(),
        active_jobs: active_names,
        gpu_name: snap.gpu_name.clone(),
        vram_free_mib: snap.vram_free_mib,
        vram_total_mib: snap.vram_total_mib,
        guard: Some(snap),
        error: None,
    }
}

#[derive(Default, Clone)]
struct DeviceSurveyHint {
    online: bool,
    hosting: Option<bool>,
    commit: Option<String>,
    route_path: Option<String>,
    can_wake: bool,
}

/// Runs `cmd` to completion (with an optional timeout) and collects its stdout
/// and stderr, terminating the entire process tree if the timeout expires or
/// the future is dropped.
///
/// On Windows, stdout and stderr are redirected to temporary files instead of
/// anonymous pipes to avoid the Win32-OpenSSH `ssh.exe` exit hang when stdout
/// is piped, and the child is assigned to a kill-on-close Job Object so
/// grandchildren (`ssh.exe`) are never leaked on timeout or cancellation.
pub(crate) async fn run_command_output(
    cmd: &mut Command,
    timeout: Option<std::time::Duration>,
) -> Result<std::process::Output> {
    #[cfg(windows)]
    {
        use std::io::{Read, Seek, SeekFrom};

        let mut out_file = tempfile::tempfile().context("could not create temp stdout file")?;
        let mut err_file = tempfile::tempfile().context("could not create temp stderr file")?;
        let out_dup = out_file
            .try_clone()
            .context("could not clone temp stdout file")?;
        let err_dup = err_file
            .try_clone()
            .context("could not clone temp stderr file")?;
        cmd.stdout(Stdio::from(out_dup))
            .stderr(Stdio::from(err_dup));

        let mut child = cmd.spawn().context("could not spawn command")?;
        let job = guard::WindowsMemoryJob::new(None).ok();
        if let Some(ref j) = job {
            let _ = j.assign_child(&child);
        }

        let status = match timeout {
            Some(dur) => match tokio::time::timeout(dur, child.wait()).await {
                Ok(res) => res?,
                Err(_) => {
                    if let Some(ref j) = job {
                        j.terminate();
                    }
                    let _ = child.kill().await;
                    let _ = child.wait().await;
                    anyhow::bail!("command timed out after {}s", dur.as_secs());
                }
            },
            None => child.wait().await?,
        };
        drop(job);

        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let _ = out_file.seek(SeekFrom::Start(0));
        let _ = out_file.read_to_end(&mut stdout);
        let _ = err_file.seek(SeekFrom::Start(0));
        let _ = err_file.read_to_end(&mut stderr);
        Ok(std::process::Output {
            status,
            stdout,
            stderr,
        })
    }

    #[cfg(unix)]
    {
        struct UnixPgroupGuard(Option<u32>);
        impl Drop for UnixPgroupGuard {
            fn drop(&mut self) {
                if let Some(pid) = self.0.take() {
                    // SAFETY: negative pid signals the child's own process group
                    // created via `process_group(0)`.
                    unsafe {
                        libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
                    }
                }
            }
        }

        cmd.process_group(0)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().context("could not spawn command")?;
        let mut guard = UnixPgroupGuard(child.id());
        let out_pipe = child.stdout.take().expect("piped stdout");
        let err_pipe = child.stderr.take().expect("piped stderr");

        let wait_fut = async {
            let (exit_tx, exit_rx) = tokio::sync::watch::channel(());
            let (status, (stdout, out_incomplete), (stderr, err_incomplete)) = tokio::join!(
                async {
                    let result = child.wait().await;
                    drop(exit_tx);
                    result
                },
                exec::read_job_log(out_pipe, exit_rx.clone()),
                exec::read_job_log(err_pipe, exit_rx),
            );
            if out_incomplete || err_incomplete {
                log::warn!("Computer Link exited with incomplete output");
            }
            Ok::<_, std::io::Error>(std::process::Output {
                status: status?,
                stdout,
                stderr,
            })
        };

        let output = match timeout {
            Some(dur) => match tokio::time::timeout(dur, wait_fut).await {
                Ok(res) => res?,
                Err(_) => {
                    drop(guard);
                    let _ = child.kill().await;
                    let _ = child.wait().await;
                    anyhow::bail!("command timed out after {}s", dur.as_secs());
                }
            },
            None => wait_fut.await?,
        };
        guard.0 = None;
        Ok(output)
    }
}

/// Asks `worker` for its readings. The survey fields (`hosting`, `commit`,
/// `route_path`, `can_wake`) are left for `node_with_final_hint` to fill in.
async fn probe_remote_node(worker: &WorkerConfig, tool: Option<&str>, via: Route) -> NodeStatus {
    let port = guard::DEFAULT_GUARD_PORT;
    let remote_guard = guard::fetch_remote_snapshot(&worker.device, port)
        .await
        .ok();

    // Fast path: when the remote host answered with a live GuardSnapshot that
    // already carries cpu_count, skip spawning SSH + Python `render-worker.py
    // status` (which can stall for 12+ seconds on a busy Windows machine).
    if let Some(gs) = remote_guard.as_ref()
        && gs.cpu_count > 0
        && (gs.pool_enabled == Some(false) || (gs.pool_enabled.is_some() && tool.is_none()))
    {
        return node_from_guard(worker, gs.clone());
    }

    let cl = current_exe_or_cl();
    let probe_cmd = if worker.uses_worker_script && worker.os.eq_ignore_ascii_case("windows") {
        r#"py -3 "%USERPROFILE%\.local\bin\render-worker.py" status"#.to_owned()
    } else if worker.uses_worker_script {
        "python3 ~/.local/bin/render-worker.py status".to_owned()
    } else {
        r#"if [ -e "$HOME/.local/share/Alterra/pool-participation.json" ]; then cat "$HOME/.local/share/Alterra/pool-participation.json"; else echo __ONLINE__; fi"#.to_owned()
    };

    let mut probe = Command::new(&cl);
    hide_window(&mut probe);
    probe
        .args(["run", "--via", via.as_arg(), &worker.device, &probe_cmd])
        .stdin(Stdio::null());
    // When the guard snapshot already arrived (older host without cpu_count),
    // cap the fallback SSH wait so busy workers never stall pool_status for 12 s.
    let timeout = if remote_guard.is_some() && tool.is_none() {
        std::time::Duration::from_secs(3)
    } else {
        std::time::Duration::from_secs(12)
    };
    let res = run_command_output(&mut probe, Some(timeout)).await;

    let Ok(output) = res else {
        if let Some(gs) = remote_guard
            && gs.pool_enabled.is_some()
            && tool.is_none()
        {
            return node_from_guard(worker, gs);
        }
        return node_without_readings(worker, false, Some("probe timed out or failed".to_owned()));
    };

    if !output.status.success() {
        if let Some(gs) = remote_guard
            && gs.pool_enabled.is_some()
            && tool.is_none()
        {
            return node_from_guard(worker, gs);
        }
        return node_without_readings(
            worker,
            true,
            Some(String::from_utf8_lossy(&output.stderr).trim().to_owned()),
        );
    }

    if let Ok(doc) = serde_json::from_slice::<serde_json::Value>(&output.stdout) {
        let gpu = doc.get("gpu");
        let active_jobs = doc
            .get("active_jobs")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .map(|j| {
                        format!(
                            "{}({}/{})",
                            j.get("job").and_then(|x| x.as_str()).unwrap_or("?"),
                            j.get("kind").and_then(|x| x.as_str()).unwrap_or("?"),
                            j.get("lane").and_then(|x| x.as_str()).unwrap_or("?")
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();
        let queued = doc.get("queued_jobs").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
        let queued_jobs = remote_guard
            .as_ref()
            .map(|g| queued.max(g.waiting.len()))
            .unwrap_or(queued);
        let pool_enabled = remote_guard
            .as_ref()
            .is_none_or(|gs| gs.pool_enabled != Some(false))
            && doc
                .get(if worker.uses_worker_script {
                    "pool_enabled"
                } else {
                    "enabled"
                })
                .is_none_or(|value| value.as_bool() == Some(true));
        let error = tool
            .filter(|name| {
                worker.uses_worker_script
                    && doc["renderers"].is_object()
                    && doc["renderers"][*name].as_str().is_none()
            })
            .map(|name| format!("worker is missing {name}"));
        let job_scope = remote_guard
            .as_ref()
            .and_then(|gs| gs.job_scope)
            .or_else(|| {
                doc.get("job_scope")
                    .and_then(|v| v.as_str())
                    .and_then(|s| participation::JobScope::parse(s).ok())
            })
            .unwrap_or_default();
        return NodeStatus {
            pool_enabled,
            job_scope,
            name: worker.name.clone(),
            device: worker.device.clone(),
            os: doc
                .get("os")
                .and_then(|v| v.as_str())
                .unwrap_or(&worker.os)
                .to_owned(),
            online: true,
            hosting: None,
            commit: None,
            route_path: None,
            can_wake: false,
            cpu_count: doc.get("cpu_count").and_then(|v| v.as_u64()).unwrap_or(0) as usize,
            ram_total_mib: doc
                .get("ram_total_mib")
                .and_then(|v| v.as_u64())
                .or_else(|| remote_guard.as_ref().and_then(|g| g.ram_total_mib)),
            ram_free_mib: doc
                .get("ram_free_mib")
                .and_then(|v| v.as_u64())
                .or_else(|| remote_guard.as_ref().and_then(|g| g.ram_free_mib)),
            busy: doc.get("busy").and_then(|v| v.as_bool()).unwrap_or(false),
            cpu_busy: doc
                .get("cpu_busy")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            cpu_slots_used: doc
                .get("cpu_slots_used")
                .and_then(|v| v.as_u64())
                .unwrap_or(0) as usize,
            cpu_slots_total: doc
                .get("cpu_slots_total")
                .and_then(|v| v.as_u64())
                .unwrap_or(worker.cpu_slots as u64) as usize,
            queued_jobs,
            active_jobs,
            gpu_name: gpu
                .and_then(|g| g.get("name"))
                .and_then(|v| v.as_str())
                .map(str::to_owned)
                .or_else(|| remote_guard.as_ref().and_then(|g| g.gpu_name.clone())),
            vram_free_mib: gpu
                .and_then(|g| g.get("vram_free_mib"))
                .and_then(|v| v.as_u64())
                .or_else(|| remote_guard.as_ref().and_then(|g| g.vram_free_mib)),
            vram_total_mib: gpu
                .and_then(|g| g.get("vram_total_mib"))
                .and_then(|v| v.as_u64())
                .or_else(|| remote_guard.as_ref().and_then(|g| g.vram_total_mib)),
            guard: remote_guard,
            error,
        };
    }

    if !worker.uses_worker_script && output.stdout.starts_with(b"__ONLINE__") {
        return node_without_readings(worker, true, None);
    }
    node_without_readings(worker, true, Some("invalid worker status".into()))
}

fn node_without_readings(worker: &WorkerConfig, online: bool, error: Option<String>) -> NodeStatus {
    NodeStatus {
        pool_enabled: online && error.is_none(),
        job_scope: participation::JobScope::All,
        name: worker.name.clone(),
        device: worker.device.clone(),
        os: worker.os.clone(),
        online,
        hosting: None,
        commit: None,
        route_path: None,
        can_wake: false,
        cpu_count: 0,
        ram_total_mib: None,
        ram_free_mib: None,
        busy: false,
        cpu_busy: false,
        cpu_slots_used: 0,
        cpu_slots_total: worker.cpu_slots,
        queued_jobs: 0,
        active_jobs: Vec::new(),
        gpu_name: None,
        vram_free_mib: None,
        vram_total_mib: None,
        guard: None,
        error,
    }
}

fn node_from_guard(worker: &WorkerConfig, gs: guard::GuardSnapshot) -> NodeStatus {
    let active_jobs: Vec<String> = gs
        .running
        .iter()
        .map(|j| format!("{}({}/{}, owner={})", j.job, j.kind, j.lane, j.owner))
        .collect();
    let is_cpu_lane = |lane: &str| lane.to_ascii_lowercase().starts_with("cpu");
    let cpu_slots_used = gs.running.iter().filter(|j| is_cpu_lane(&j.lane)).count();
    let cpu_slots_total = worker.cpu_slots.max(1);
    let cpu_busy = cpu_slots_used >= cpu_slots_total;
    let busy = gs.heavy_lock_held || gs.running.iter().any(|j| !is_cpu_lane(&j.lane));
    NodeStatus {
        pool_enabled: gs.pool_enabled != Some(false),
        job_scope: gs.job_scope.unwrap_or_default(),
        name: worker.name.clone(),
        device: worker.device.clone(),
        os: gs.os.clone(),
        online: true,
        hosting: None,
        commit: None,
        route_path: None,
        can_wake: false,
        cpu_count: gs.cpu_count,
        ram_total_mib: gs.ram_total_mib,
        ram_free_mib: gs.ram_free_mib,
        busy,
        cpu_busy,
        cpu_slots_used,
        cpu_slots_total,
        queued_jobs: gs.waiting.len(),
        active_jobs,
        gpu_name: gs.gpu_name.clone(),
        vram_free_mib: gs.vram_free_mib,
        vram_total_mib: gs.vram_total_mib,
        guard: Some(gs),
        error: None,
    }
}

/// Runs `probe` while the survey is still working out the final hint.
///
/// `start_early` is what the device looked like before the survey. The final
/// hint decides: an offline device drops the probe or its result, and a
/// device that only the survey found online is probed then.
async fn node_with_final_hint(
    worker: &WorkerConfig,
    start_early: bool,
    final_hint: impl Future<Output = DeviceSurveyHint>,
    probe: impl Future<Output = NodeStatus>,
) -> NodeStatus {
    tokio::pin!(final_hint, probe);
    let mut early = None;
    let hint = tokio::select! {
        hint = &mut final_hint => hint,
        node = &mut probe, if start_early => {
            early = Some(node);
            final_hint.await
        }
    };
    let node = if !hint.online {
        node_without_readings(worker, false, Some("offline".to_owned()))
    } else if let Some(node) = early {
        node
    } else {
        probe.await
    };
    NodeStatus {
        hosting: hint.hosting,
        commit: hint.commit,
        route_path: hint.route_path,
        can_wake: hint.can_wake,
        ..node
    }
}

/// The key hints are stored under: the device's short name in lower case.
fn hint_key(name: &str) -> String {
    name.split('.').next().unwrap_or(name).to_ascii_lowercase()
}

/// Workers that `pool status` reports on.
fn status_workers(cfg: &PoolConfig) -> Vec<WorkerConfig> {
    cfg.workers
        .iter()
        .filter(|w| w.enabled && !cfg.is_excluded(&w.name))
        .cloned()
        .collect()
}

/// Whether the survey entry `name` is the device of one of `workers`.
fn is_worker_device(workers: &[WorkerConfig], name: &str) -> bool {
    let key = hint_key(name);
    workers.iter().any(|w| w.device.to_ascii_lowercase() == key)
}

/// Device entry parsed from `cl devices --json`.
#[derive(Debug, Clone, Deserialize)]
struct DeviceEntry {
    name: String,
    #[serde(default)]
    address: Option<String>,
    #[serde(default)]
    path: String,
    #[serde(default, alias = "computer_link")]
    app: Option<String>,
    #[serde(default)]
    commit: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum DevicesPayload {
    Wrapped { devices: Vec<DeviceEntry> },
    List(Vec<DeviceEntry>),
}

fn parse_cl_devices_json(bytes: &[u8]) -> Option<Vec<DeviceEntry>> {
    match serde_json::from_slice::<DevicesPayload>(bytes).ok()? {
        DevicesPayload::Wrapped { devices } => Some(devices),
        DevicesPayload::List(devices) => Some(devices),
    }
}

fn short_commit(raw: &str) -> String {
    raw.chars().take(7).collect()
}

/// Puts the survey's answers over existing device hints. When two devices share
/// a short name, the later one wins.
fn merge_survey(
    hints: &mut HashMap<String, DeviceSurveyHint>,
    devices: Vec<DeviceEntry>,
    can_wake: impl Fn(&str, &str) -> bool,
) {
    for d in devices {
        let key = hint_key(&d.name);
        let hint = hints.entry(key.clone()).or_default();
        hint.online = d.path != "offline";
        hint.hosting = d.app.as_deref().map(|a| a.starts_with("hosting"));
        hint.commit = d.commit.as_deref().map(short_commit);
        hint.route_path = Some(d.path);
        if !hint.can_wake {
            hint.can_wake = can_wake(&key, &d.name);
        }
    }
}

fn hint_for(hints: &HashMap<String, DeviceSurveyHint>, worker: &WorkerConfig) -> DeviceSurveyHint {
    hints
        .get(&worker.device.to_ascii_lowercase())
        .cloned()
        .unwrap_or_else(|| DeviceSurveyHint {
            online: true,
            ..Default::default()
        })
}

async fn query_cl_devices() -> Option<Vec<DeviceEntry>> {
    // Computer Link can spend five seconds probing an online PC that isn't
    // hosting. Allow time for it to return the device's address afterwards.
    survey_devices(std::time::Duration::from_secs(8)).await
}

async fn survey_devices(timeout: std::time::Duration) -> Option<Vec<DeviceEntry>> {
    let cl = current_exe_or_cl();
    let mut cmd = Command::new(&cl);
    hide_window(&mut cmd);
    cmd.args(["devices", "--json"]).stdin(Stdio::null());
    let out = run_command_output(&mut cmd, Some(timeout)).await.ok()?;
    if !out.status.success() {
        return None;
    }
    let devices = parse_cl_devices_json(&out.stdout)?;
    cache_device_addresses(&devices);
    Some(devices)
}

type AddrCache = (std::time::Instant, HashMap<String, String>);

fn addr_cache() -> &'static std::sync::Mutex<Option<AddrCache>> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<Option<AddrCache>>> =
        std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(None))
}

fn cache_device_addresses(devices: &[DeviceEntry]) {
    let mut map = HashMap::new();
    for d in devices {
        if let Some(addr) = d
            .address
            .as_deref()
            .map(str::trim)
            .filter(|a| !a.is_empty())
        {
            map.insert(hint_key(&d.name), addr.to_owned());
        }
    }
    if !map.is_empty()
        && let Ok(mut guard) = addr_cache().lock()
    {
        *guard = Some((std::time::Instant::now(), map));
    }
}

/// Resolves a Computer Link device name (e.g. `room-pc`) to its Tailscale IP
/// address using a 60-second cache backed by `cl devices --json`.
pub(crate) async fn resolve_device_address(device: &str) -> Option<String> {
    if device.parse::<std::net::IpAddr>().is_ok() {
        return Some(device.to_owned());
    }
    let key = hint_key(device);
    if let Ok(guard) = addr_cache().lock()
        && let Some((ts, map)) = guard.as_ref()
        && ts.elapsed() < std::time::Duration::from_secs(60)
    {
        return map.get(&key).cloned();
    }
    let devices = query_cl_devices().await?;
    devices
        .into_iter()
        .find(|d| hint_key(&d.name) == key)
        .and_then(|d| d.address)
        .map(|a| a.trim().to_owned())
        .filter(|a| !a.is_empty())
}

pub async fn gather_status(cfg: &PoolConfig) -> PoolStatus {
    gather_for(cfg, None, Route::Auto).await
}

async fn gather_for(cfg: &PoolConfig, tool: Option<&'static str>, via: Route) -> PoolStatus {
    let local = probe_local_node(cfg);
    let workers = status_workers(cfg);
    if workers.is_empty() {
        return PoolStatus {
            local,
            remotes: Vec::new(),
            excluded: cfg.excluded.clone(),
            mount_local: cfg.mount_local.clone(),
        };
    }
    let mut hints: HashMap<String, DeviceSurveyHint> = HashMap::new();

    let mut set = tokio::task::JoinSet::new();
    let mut waiting = Vec::new();
    for worker in &workers {
        let w = worker.clone();
        let start_early = hint_for(&hints, worker).online;
        let (tx, rx) = tokio::sync::oneshot::channel();
        waiting.push((worker, tx));
        set.spawn(async move {
            let final_hint = async { rx.await.unwrap_or_default() };
            node_with_final_hint(
                &w,
                start_early,
                final_hint,
                probe_remote_node(&w, tool, via),
            )
            .await
        });
    }

    if let Some(devices) = query_cl_devices().await {
        let filtered: Vec<DeviceEntry> = devices
            .into_iter()
            .filter(|d| is_worker_device(&workers, &d.name))
            .collect();
        merge_survey(&mut hints, filtered, |_, _| false);
    }
    for (worker, tx) in waiting {
        let _ = tx.send(hint_for(&hints, worker));
    }

    let mut remotes = Vec::new();
    while let Some(Ok(node)) = set.join_next().await {
        remotes.push(node);
    }
    remotes.sort_by(|a, b| a.name.cmp(&b.name));

    PoolStatus {
        local,
        remotes,
        excluded: cfg.excluded.clone(),
        mount_local: cfg.mount_local.clone(),
    }
}

// ---------------------------------------------------------------------------
// CLI definitions
// ---------------------------------------------------------------------------

#[derive(Subcommand)]
pub enum PoolCommand {
    /// List computers in the pool and their availability.
    Devices {
        /// Print JSON instead of a table, for scripts and agents.
        #[arg(long)]
        json: bool,
    },
    /// Search recent local job records by name, computer, owner or result.
    History {
        query: Option<String>,
        /// Maximum number of matches from the last 100 records.
        #[arg(long, default_value_t = 20)]
        limit: usize,
        #[arg(long)]
        json: bool,
    },
    /// Join or leave the compute pool, limit it to simple jobs, or show the current setting.
    Participation {
        #[arg(value_parser = ["on", "off", "simple", "all"])]
        state: Option<String>,
        /// Restrict accepted pool jobs without changing on/off state (`all` or `simple`).
        #[arg(long, value_parser = ["all", "simple"])]
        scope: Option<String>,
    },
    /// Supervise a staged command on a Unix peer without the Python worker.
    #[command(hide = true)]
    WorkerExec {
        #[arg(last = true, required = true)]
        command: Vec<String>,
    },
    /// Show detailed resources, load guards and active jobs across the pool.
    Status {
        /// Output machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// List delegatable job kinds and their default memory reservations.
    Workloads {
        #[arg(long)]
        json: bool,
    },
    /// Run a command on a computer and return its exit code.
    ///
    /// Put Render Link options before the device. Use auto to choose a computer.
    /// The original form with --target DEVICE -- COMMAND also works.
    #[command(
        allow_missing_positional = true,
        after_help = "Examples:
  rl run local ffmpeg -version
  rl run --via lan room-pc blender --version
  rl run --target local -- cargo test"
    )]
    Run(PoolRunArgs),
    /// Start a job in the background and print its run ID.
    ///
    /// Put Render Link options before the device. Use rl logs and rl wait
    /// with the returned ID. The --target DEVICE -- COMMAND form also works.
    #[command(
        allow_missing_positional = true,
        after_help = "Example:
  rl submit --job preview --sync-in ./scene auto blender -b {in}/scene.blend -f 1"
    )]
    Submit(PoolRunArgs),
    /// List active and recent jobs across the pool.
    Jobs {
        #[arg(long, default_value_t = 20)]
        limit: usize,
        #[arg(long)]
        json: bool,
    },
    /// Show recent log output for a job.
    Logs {
        run_id: String,
        #[arg(long)]
        target: Option<String>,
        #[arg(long, default_value_t = 80)]
        tail: usize,
        #[arg(long)]
        json: bool,
    },
    /// Wait for a job to finish and retrieve its outputs.
    ///
    /// Results go to --out or the folder given to submit, even if the job fails.
    Wait {
        run_id: String,
        #[arg(long)]
        target: Option<String>,
        #[arg(long)]
        out: Option<PathBuf>,
        #[arg(long, value_enum, default_value_t = Route::Auto)]
        via: Route,
        /// Seconds to wait before giving up (exit code 124; the job keeps running).
        #[arg(long, default_value_t = 86_400)]
        timeout: u64,
        #[arg(long, default_value_t = 2000)]
        poll_ms: u64,
        #[arg(long)]
        json: bool,
    },
    /// Cancel a job by run ID or unique job name.
    ///
    /// If several live jobs share the same name, list them and return exit code 2.
    Cancel {
        target: String,
        #[arg(long)]
        json: bool,
    },
    /// Wait for a memory, queue or load-guard alert.
    Watch {
        /// Maximum seconds to wait before returning.
        #[arg(long, default_value_t = 600)]
        timeout: u64,
        /// Output machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Internal entrypoint used to supervise a detached local job.
    #[command(hide = true)]
    RunDetached { spec: PathBuf },
    /// Split a command across items, files or numeric ranges.
    ///
    /// Use run or submit for individual Blender jobs.
    Map(PoolMapArgs),
    /// Run a multi-stage pipeline from a JSON file.
    Pipeline(PoolPipelineArgs),
    /// Check or change the pool configuration.
    Config {
        /// Validate the pool configuration without changing it.
        #[arg(long, conflicts_with_all = ["include", "exclude"])]
        check: bool,
        /// Exclude a device name from pool scheduling.
        #[arg(long)]
        exclude: Option<String>,
        /// Remove a device name from the exclusion list.
        #[arg(long)]
        include: Option<String>,
        /// Output JSON.
        #[arg(long)]
        json: bool,
    },
}

#[derive(ClapArgs, Clone)]
pub struct PoolRunArgs {
    /// Alternative to DEVICE. Follow the options with -- COMMAND.
    #[arg(long, default_value = "auto")]
    pub target: String,
    /// Network route for remote execution and sync: auto, lan, or tailscale.
    #[arg(long, value_enum, default_value_t = Route::Auto)]
    pub via: Route,
    /// Stable job name [A-Za-z0-9._-] for fast incremental remote syncs.
    #[arg(long)]
    pub job: Option<String>,
    /// Local directory to sync into `{in}` (repeatable).
    #[arg(long = "sync-in")]
    pub sync_in: Vec<PathBuf>,
    /// Local file to send into `{in}` (repeatable).
    #[arg(long = "file")]
    pub files: Vec<PathBuf>,
    /// Extra pattern to exclude when syncing `--sync-in` (repeatable).
    #[arg(long = "exclude")]
    pub excludes: Vec<String>,
    /// Delete remote files missing locally when syncing `--sync-in`.
    #[arg(long = "sync-delete")]
    pub sync_delete: bool,
    /// Compare inputs by SHA-256 as well, so an edit that keeps a file's size and time is still sent.
    #[arg(long)]
    pub checksum: bool,
    /// Local directory to pull `{out}` back into (`submit` remembers it for `pool wait`).
    #[arg(long)]
    pub out: Option<PathBuf>,
    /// Shared read-only asset dir synced once to `{shared}` (PATH or PATH:NAME).
    #[arg(long = "shared-dir")]
    pub shared_dir: Option<String>,
    /// Working directory on the runner (supports `{in}`, `{out}`, `{work}`, `{shared}`, `{mount}`).
    #[arg(long)]
    pub cwd: Option<String>,
    /// Extra KEY=VALUE environment variable (repeatable).
    #[arg(long = "env")]
    pub env: Vec<String>,
    /// Concurrency lock lane on local and remote workers.
    #[arg(long, value_enum, default_value_t = LockMode::Auto)]
    pub lock: LockMode,
    /// A worker runs a second heavy job beside the first whenever both fit.
    /// 2 also allows that on a card whose memory cannot be measured.
    #[arg(long = "gpu-slots", default_value_t = 1, value_parser = clap::value_parser!(u8).range(1..=2))]
    pub gpu_slots: u8,
    /// Schedule by job kind. See `rl workloads` for defaults.
    /// With `--target auto`, render, bake and unreal jobs wait for a remote worker
    /// and never fall back to a low-memory local machine.
    #[arg(long)]
    pub kind: Option<String>,
    /// Pre-warmed remote Python environment (e.g. sci).
    #[arg(long = "py-env")]
    pub py_env: Option<String>,
    /// Ad-hoc Python packages via `uv run --with` (repeatable).
    #[arg(long = "py-deps")]
    pub py_deps: Vec<String>,
    /// Seconds a job may wait in the queue for a busy lock or for memory
    /// (default: 300 for `run`, 86400 for `submit`).
    #[arg(long)]
    pub wait: Option<u64>,
    /// Seconds the command may run before its whole process tree is ended (exit code 124).
    #[arg(long)]
    pub timeout: Option<u64>,
    /// Minimum local free RAM (MiB) required to run locally (protects 0-swap machines).
    #[arg(long = "local-min-free-mib")]
    pub local_min_free_mib: Option<u64>,
    #[command(flatten)]
    pub resources: ResourceArgs,
    /// Keep ephemeral remote folder after finishing.
    #[arg(long = "keep-remote")]
    pub keep_remote: bool,
    /// Print the chosen target without executing.
    #[arg(long = "dry-run")]
    pub dry_run: bool,
    /// Output machine-readable JSON report.
    #[arg(long)]
    pub json: bool,
    /// Pool computer name, local or auto. Use -- to omit this argument.
    // An explicit separator skips DEVICE. Its terminator also prevents
    // clap from interpreting a lone device as an auto-routed executable.
    #[arg(value_terminator = "--", conflicts_with = "target")]
    pub device: Option<String>,
    /// Program and its arguments, passed through unchanged.
    #[arg(required = true, trailing_var_arg = true)]
    pub command: Vec<String>,
}

#[derive(ClapArgs, Clone)]
pub struct ResourceArgs {
    /// Expected peak RAM (MiB) to reserve before starting (prevents concurrent bursts from OOMing).
    #[arg(long = "reserve-ram-mib")]
    pub reserve_ram_mib: Option<u64>,
    /// Expected VRAM (MiB) to reserve on GPU nodes.
    #[arg(long = "reserve-vram-mib")]
    pub reserve_vram_mib: Option<u64>,
    /// Hard per-job memory cap in MiB (`systemd-run MemoryMax` on Linux, Job Object limit on Windows; 0 = unlimited).
    #[arg(long = "memory-limit-mib")]
    pub memory_limit_mib: Option<u64>,
    /// Job priority (0-100, default 50; lowest priority pool jobs pause first under RAM pressure).
    #[arg(long, value_parser = clap::value_parser!(u8).range(0..=100))]
    pub priority: Option<u8>,
    /// Owner label (e.g. thread name or agent ID) shown in `pool status` and guard alerts.
    #[arg(long)]
    pub owner: Option<String>,
    /// Reserve the entire GPU exclusively, so no other GPU job runs next to this one
    /// (off by default, also for Unreal).
    #[arg(long = "whole-gpu")]
    pub whole_gpu: bool,
}

#[derive(ClapArgs, Clone)]
pub struct PoolMapArgs {
    /// Pin every chunk to local or one named worker. Overrides --split.
    #[arg(long, default_value = "auto")]
    pub target: String,
    #[command(flatten)]
    pub resources: ResourceArgs,
    /// Comma-separated items (repeatable).
    #[arg(long = "items")]
    pub items: Vec<String>,
    /// File with one item per line, or `-` for stdin.
    #[arg(long = "items-file")]
    pub items_file: Option<String>,
    /// Local glob pattern to expand into items (e.g. `./frames/*.png`).
    #[arg(long = "glob")]
    pub glob: Option<String>,
    /// Inclusive numeric range `START..END` or `START..END:STEP` (e.g. `1..32`).
    #[arg(long = "range")]
    pub range: Option<String>,
    /// Number of items grouped per worker invocation.
    #[arg(long = "chunk-size", default_value_t = 1)]
    pub chunk_size: usize,
    /// Also steal chunks on the local machine alongside remote peers (RAM-guarded).
    #[arg(long)]
    pub split: bool,
    /// Max concurrent CPU workers per remote peer.
    #[arg(long = "room-workers", default_value_t = 2)]
    pub room_workers: usize,
    /// GPU chunks to send to one remote worker at once. They still have to fit there.
    #[arg(long = "gpu-slots", default_value_t = 1, value_parser = clap::value_parser!(u8).range(1..=2))]
    pub gpu_slots: u8,
    /// Concurrency lock lane on local and remote workers.
    #[arg(long, value_enum, default_value_t = LockMode::Auto)]
    pub lock: LockMode,
    /// Network route: auto, lan, or tailscale.
    #[arg(long, value_enum, default_value_t = Route::Auto)]
    pub via: Route,
    /// Stable job name [A-Za-z0-9._-] on remote peers.
    #[arg(long)]
    pub job: Option<String>,
    /// Local directory to stage once into `{in}` (repeatable).
    #[arg(long = "sync-in")]
    pub sync_in: Vec<PathBuf>,
    /// Local file to stage once into `{in}` (repeatable).
    #[arg(long = "file")]
    pub files: Vec<PathBuf>,
    /// Extra pattern to exclude when syncing `--sync-in` (repeatable).
    #[arg(long = "exclude")]
    pub excludes: Vec<String>,
    /// Delete remote files missing locally when syncing `--sync-in`.
    #[arg(long = "sync-delete")]
    pub sync_delete: bool,
    /// Compare inputs by SHA-256 as well, so an edit that keeps a file's size and time is still sent.
    #[arg(long)]
    pub checksum: bool,
    /// Local directory to merge per-chunk outputs into.
    #[arg(long)]
    pub out: Option<PathBuf>,
    /// Shared read-only asset dir synced once to `{shared}` (PATH or PATH:NAME).
    #[arg(long = "shared-dir")]
    pub shared_dir: Option<String>,
    /// Working directory on runners.
    #[arg(long)]
    pub cwd: Option<String>,
    /// Extra KEY=VALUE environment variable (repeatable).
    #[arg(long = "env")]
    pub env: Vec<String>,
    /// Schedule each chunk by job kind. See `rl workloads` for defaults.
    #[arg(long)]
    pub kind: Option<String>,
    /// Pre-warmed remote Python environment (e.g. sci).
    #[arg(long = "py-env")]
    pub py_env: Option<String>,
    /// Ad-hoc Python packages via `uv run --with`.
    #[arg(long = "py-deps")]
    pub py_deps: Vec<String>,
    /// Automatic retries per failed chunk.
    #[arg(long, default_value_t = 0)]
    pub retries: u32,
    /// Stop dispatching new chunks after the first chunk failure.
    #[arg(long = "fail-fast")]
    pub fail_fast: bool,
    /// Seconds to wait on remote locks.
    #[arg(long, default_value_t = 300)]
    pub wait: u64,
    /// Seconds each chunk may run before its whole process tree is ended.
    #[arg(long)]
    pub timeout: Option<u64>,
    /// Pause local worker if free RAM drops below this (MiB).
    #[arg(long = "local-min-free-mib")]
    pub local_min_free_mib: Option<u64>,
    /// Keep ephemeral remote folder after finishing.
    #[arg(long = "keep-remote")]
    pub keep_remote: bool,
    /// Print plan without executing.
    #[arg(long = "dry-run")]
    pub dry_run: bool,
    /// Output machine-readable JSON report.
    #[arg(long)]
    pub json: bool,
    /// Command template (put after `--`; supports `{item}`, `{item_stem}`, `{items_csv}`, `{chunk}`, `{in}`, `{out}`, `{mount}`).
    #[arg(required = true, last = true)]
    pub command: Vec<String>,
}

#[derive(ClapArgs, Clone)]
pub struct PoolPipelineArgs {
    /// Path to pipeline JSON file, or `-` to read JSON from stdin.
    pub file: String,
    /// Override network route for all tasks.
    #[arg(long, value_enum)]
    pub via: Option<Route>,
    /// Validate DAG and print topological execution plan without running.
    #[arg(long = "dry-run")]
    pub dry_run: bool,
    /// Output machine-readable JSON report.
    #[arg(long)]
    pub json: bool,
}

fn parse_env_pairs(pairs: &[String]) -> Result<HashMap<String, String>> {
    let mut out = HashMap::new();
    for pair in pairs {
        let (k, v) = pair
            .split_once('=')
            .with_context(|| format!("invalid --env `{pair}`: expected KEY=VALUE"))?;
        ensure!(
            !k.trim().is_empty(),
            "empty environment variable name in `{pair}`"
        );
        out.insert(k.to_owned(), v.to_owned());
    }
    Ok(out)
}

pub async fn main(command: PoolCommand) -> Result<i32> {
    match command {
        PoolCommand::Participation { state, scope } => {
            let explicit_scope = scope
                .as_deref()
                .map(participation::JobScope::parse)
                .transpose()?;
            let (enabled, scope) = match state.as_deref() {
                Some("on") => (Some(true), explicit_scope),
                Some("off") => (Some(false), explicit_scope),
                Some("simple") => (Some(true), Some(participation::JobScope::SimpleOnly)),
                Some("all") => (Some(true), Some(participation::JobScope::All)),
                _ => (None, explicit_scope),
            };
            if enabled.is_some() || scope.is_some() {
                participation::set_state(enabled, scope)?;
            }
            println!("{}", serde_json::to_string(&participation::status()?)?);
            Ok(0)
        }
        PoolCommand::WorkerExec { command } => {
            let generation = participation::generation()?;
            let kind = workloads::infer_kind(&command, None);
            let is_unreal = workloads::is_unreal_job(&kind, &command);
            let res = guard::JobResources::defaults_for(
                &kind,
                &command,
                local_memory_mib().0,
                None,
                None,
                None,
                None,
                None,
                false,
            );
            guard::accepts_job_scope(
                &crate::util::local_hostname(),
                participation::job_scope(),
                &res,
                is_unreal,
            )
            .map_err(anyhow::Error::msg)?;
            let (program, args) = guard::wrap_memory_limited_command(&command, None, "worker");
            let mut cmd = Command::new(program);
            cmd.args(args);
            guard::apply_platform_job_env(&mut cmd, &HashMap::new());
            let (mut child, _running) = participation::launch(generation, || Ok(cmd.spawn()?))?;
            Ok(child.wait().await?.code().unwrap_or(1))
        }
        PoolCommand::Devices { json } => crate::cli::devices(json).await,
        PoolCommand::History { query, limit, json } => {
            crate::cli::history(query.as_deref(), limit, json)
        }
        PoolCommand::Status { json } => cmd_status(json).await,
        PoolCommand::Workloads { json } => crate::cli::workloads(json),
        PoolCommand::Run(args) => cmd_run(args).await,
        PoolCommand::Submit(args) => cmd_submit(args).await,
        PoolCommand::Jobs { limit, json } => cmd_jobs(limit, json).await,
        PoolCommand::Logs {
            run_id,
            target,
            tail,
            json,
        } => cmd_logs(&run_id, target.as_deref(), tail, json).await,
        PoolCommand::Wait {
            run_id,
            target,
            out,
            via,
            timeout,
            poll_ms,
            json,
        } => {
            cmd_wait(
                &run_id,
                target.as_deref(),
                out.as_deref(),
                via,
                timeout,
                poll_ms,
                json,
            )
            .await
        }
        PoolCommand::Cancel { target, json } => cmd_cancel(&target, json).await,
        PoolCommand::Watch { timeout, json } => cmd_watch(timeout, json).await,
        PoolCommand::RunDetached { spec } => jobs::run_detached_spec(&spec).await,
        PoolCommand::Map(args) => cmd_map(args).await,
        PoolCommand::Pipeline(args) => cmd_pipeline(args).await,
        PoolCommand::Config {
            check: true, json, ..
        } => crate::cli::check_config(json),
        PoolCommand::Config {
            check: false,
            exclude,
            include,
            json,
        } => cmd_config(exclude, include, json),
    }
}

pub async fn cmd_status(as_json: bool) -> Result<i32> {
    let cfg = PoolConfig::load()?;
    let st = gather_status(&cfg).await;
    if as_json {
        println!("{}", serde_json::to_string_pretty(&st)?);
        return Ok(0);
    }
    println!(
        "Render Link Compute Pool (excluded: {})",
        if st.excluded.is_empty() {
            "none".to_owned()
        } else {
            st.excluded.join(", ")
        }
    );
    if let Some(m) = &st.mount_local {
        println!("Shared mount: {m} ({{mount}} / $RENDER_MOUNT)");
    }
    println!();
    for node in std::iter::once(&st.local).chain(st.remotes.iter()) {
        let scope_tag = if node.pool_enabled && node.job_scope.is_simple_only() {
            " · SIMPLE ONLY"
        } else {
            ""
        };
        let state = if !node.online {
            "OFFLINE".to_owned()
        } else if node.error.is_some() {
            "UNAVAILABLE".to_owned()
        } else if !node.pool_enabled {
            "POOL OFF".to_owned()
        } else if node.busy {
            format!(
                "BUSY (cpu {}/{}){scope_tag}",
                node.cpu_slots_used, node.cpu_slots_total
            )
        } else if node.cpu_slots_used > 0 {
            format!(
                "READY (cpu {}/{}){scope_tag}",
                node.cpu_slots_used, node.cpu_slots_total
            )
        } else {
            format!("READY{scope_tag}")
        };
        let ram = match (node.ram_free_mib, node.ram_total_mib) {
            (Some(f), Some(t)) => format!("{f}/{t} MiB RAM free"),
            _ => "RAM unknown".to_owned(),
        };
        println!(
            "  {:<10} [{}]  device={} ({}, {}T, {})",
            node.name, state, node.device, node.os, node.cpu_count, ram
        );
        if let Some(gpu) = &node.gpu_name {
            let vram = match (node.vram_free_mib, node.vram_total_mib) {
                (Some(f), Some(t)) => format!(" ({f}/{t} MiB VRAM free)"),
                _ => String::new(),
            };
            println!("             GPU: {gpu}{vram}");
        }
        if !node.active_jobs.is_empty() || node.queued_jobs > 0 {
            let q = if node.queued_jobs > 0 {
                format!(" (+{} queued)", node.queued_jobs)
            } else {
                String::new()
            };
            println!(
                "             Jobs: {}{q}",
                if node.active_jobs.is_empty() {
                    "none".to_owned()
                } else {
                    node.active_jobs.join(", ")
                }
            );
        }
        if let Some(gs) = &node.guard {
            let eff = gs
                .effective_ram_free_mib
                .map(|v| format!("{v} MiB eff"))
                .unwrap_or_else(|| "-".to_owned());
            let psi = gs
                .memory_pressure_full_avg10
                .map(|p| format!(", PSI {p:.1}%"))
                .unwrap_or_default();
            println!(
                "             Guard: [{}] {} (reserved {} MiB, warn <{} / act <{} MiB{psi})",
                gs.state.as_str().to_uppercase(),
                eff,
                gs.reserved_ram_mib,
                gs.policy.warn_mib,
                gs.policy.act_mib
            );
            if !gs.waiting.is_empty() {
                let waits: Vec<String> = gs
                    .waiting
                    .iter()
                    .map(|w| format!("{} (owner={}, {} MiB)", w.job, w.owner, w.reserved_ram_mib))
                    .collect();
                println!("             Waiting: {}", waits.join(", "));
            }
            if !gs.external_heavy.is_empty() {
                let exts: Vec<String> = gs
                    .external_heavy
                    .iter()
                    .map(|e| {
                        let tag = if e.outside_lock {
                            " [outside lock]"
                        } else {
                            ""
                        };
                        format!("{}x{} {} MiB{tag}", e.process_count, e.group, e.rss_mib)
                    })
                    .collect();
                println!(
                    "             External heavy (report-only): {}",
                    exts.join(", ")
                );
            }
            if let Some(last) = &gs.last_action {
                println!("             Last guard action: {last}");
            }
        }
        if let Some(err) = &node.error {
            println!("             Error: {err}");
        }
    }
    Ok(0)
}

async fn cmd_watch(timeout_secs: u64, as_json: bool) -> Result<i32> {
    let cfg = PoolConfig::load()?;
    let alert =
        guard::watch_alerts(&cfg, std::time::Duration::from_secs(timeout_secs.max(1))).await;
    if as_json {
        println!("{}", serde_json::to_string_pretty(&alert)?);
    } else if alert.triggered {
        println!(
            "ALERT [{}]: {}",
            alert.node.as_deref().unwrap_or("pool"),
            alert.reason
        );
    } else {
        println!("No load-guard alerts during {timeout_secs}s.");
    }
    Ok(0)
}

pub async fn cmd_run(args: PoolRunArgs) -> Result<i32> {
    let cfg = PoolConfig::load()?;
    let env = parse_env_pairs(&args.env)?;
    let opts = exec::RunOptions {
        target: args.device.unwrap_or(args.target),
        via: args.via,
        job: args.job,
        sync_in: args.sync_in,
        files: args.files,
        excludes: args.excludes,
        sync_delete: args.sync_delete,
        checksum: args.checksum,
        out: args.out,
        shared_dir: args.shared_dir,
        cwd: args.cwd,
        env,
        lock: args.lock,
        gpu_slots: args.gpu_slots,
        kind: args.kind,
        py_env: args.py_env,
        py_deps: args.py_deps,
        wait_secs: args.wait.unwrap_or(exec::RUN_WAIT_SECS),
        timeout_secs: args.timeout,
        local_min_free_mib: args.local_min_free_mib.unwrap_or(cfg.local_min_free_mib),
        reserve_ram_mib: args.resources.reserve_ram_mib,
        reserve_vram_mib: args.resources.reserve_vram_mib,
        memory_limit_mib: args.resources.memory_limit_mib,
        priority: args.resources.priority,
        owner: args.resources.owner,
        whole_gpu: args.resources.whole_gpu,
        keep_remote: args.keep_remote,
        dry_run: args.dry_run,
        capture_output: args.json,
        command: args.command,
    };
    match exec::run_single(&cfg, opts).await {
        Ok(rep) => {
            if args.json || args.dry_run {
                println!("{}", serde_json::to_string_pretty(&rep)?);
            } else if let Some(err) = &rep.error {
                eprintln!("rl: `{}` on {}: {err}", rep.job, rep.target);
            }
            Ok(rep.exit_code)
        }
        Err(err) => {
            let busy = err.downcast_ref::<exec::QueueTimeoutError>().is_some();
            let code = if busy { exec::EXIT_QUEUE_TIMEOUT } else { 1 };
            if args.json || args.dry_run {
                let payload = serde_json::json!({
                    "ok": false,
                    "timed_out": busy,
                    "reason": if busy { "queue_timeout" } else { "error" },
                    "exit_code": code,
                    "error": format!("{err:#}"),
                });
                println!("{}", serde_json::to_string_pretty(&payload)?);
                eprintln!("[rl ERROR] {err:#}");
                Ok(code)
            } else if busy {
                eprintln!("[rl ERROR] {err:#}");
                Ok(code)
            } else {
                Err(err)
            }
        }
    }
}

async fn cmd_submit(args: PoolRunArgs) -> Result<i32> {
    if args.dry_run {
        return cmd_run(args).await;
    }
    let cfg = PoolConfig::load()?;
    let env = parse_env_pairs(&args.env)?;
    let opts = exec::RunOptions {
        target: args.device.unwrap_or(args.target),
        via: args.via,
        job: args.job,
        sync_in: args.sync_in,
        files: args.files,
        excludes: args.excludes,
        sync_delete: args.sync_delete,
        checksum: args.checksum,
        out: args.out,
        shared_dir: args.shared_dir,
        cwd: args.cwd,
        env,
        lock: args.lock,
        gpu_slots: args.gpu_slots,
        kind: args.kind,
        py_env: args.py_env,
        py_deps: args.py_deps,
        wait_secs: args.wait.unwrap_or(exec::SUBMIT_WAIT_SECS),
        timeout_secs: args.timeout,
        local_min_free_mib: args.local_min_free_mib.unwrap_or(cfg.local_min_free_mib),
        reserve_ram_mib: args.resources.reserve_ram_mib,
        reserve_vram_mib: args.resources.reserve_vram_mib,
        memory_limit_mib: args.resources.memory_limit_mib,
        priority: args.resources.priority,
        owner: args.resources.owner,
        whole_gpu: args.resources.whole_gpu,
        keep_remote: true,
        dry_run: args.dry_run,
        capture_output: true,
        command: args.command,
    };
    let rep = match jobs::submit(&cfg, opts).await {
        Ok(rep) => rep,
        Err(err) => {
            let busy = err.downcast_ref::<exec::QueueTimeoutError>().is_some();
            let code = if busy { exec::EXIT_QUEUE_TIMEOUT } else { 1 };
            if args.json {
                let payload = serde_json::json!({
                    "ok": false,
                    "timed_out": busy,
                    "reason": if busy { "queue_timeout" } else { "error" },
                    "exit_code": code,
                    "error": format!("{err:#}"),
                });
                println!("{}", serde_json::to_string_pretty(&payload)?);
                eprintln!("[rl ERROR] {err:#}");
                return Ok(code);
            } else if busy {
                eprintln!("[rl ERROR] {err:#}");
                return Ok(code);
            }
            return Err(err);
        }
    };
    if args.json {
        println!("{}", serde_json::to_string_pretty(&rep)?);
    } else {
        println!(
            "Submitted `{}` on {} (run_id={}, upload {:.1}s)\n  Logs:   rl logs {}\n  Wait:   {}\n  Cancel: rl cancel {}",
            rep.job, rep.target, rep.run_id, rep.upload_s, rep.run_id, rep.wait_command, rep.run_id
        );
        if let Some(out) = &rep.out_dir {
            println!("  Results will be collected into {out}");
        }
    }
    Ok(0)
}

async fn cmd_jobs(limit: usize, as_json: bool) -> Result<i32> {
    let cfg = PoolConfig::load()?;
    let rep = jobs::list_jobs(&cfg, limit).await?;
    if as_json {
        println!("{}", serde_json::to_string_pretty(&rep)?);
        return Ok(0);
    }
    println!("=== Active pool jobs ===");
    if rep.active.is_empty() {
        println!("  (none)");
    } else {
        for j in &rep.active {
            println!(
                "  [{}] {}  {}  status={}  owner={}  pid={}",
                j.target,
                j.run_id,
                j.label.as_deref().unwrap_or(&j.job),
                j.status,
                j.owner.as_deref().unwrap_or("-"),
                j.pid.map_or_else(|| "-".to_owned(), |p| p.to_string())
            );
        }
    }
    if !rep.recent.is_empty() {
        println!("\n=== Recent pool jobs ===");
        for j in &rep.recent {
            println!(
                "  {:<30} {:<8} {:<9} exit={:<4} owner={}{}",
                j.run_id,
                j.target,
                j.status,
                j.exit_code
                    .map_or_else(|| "-".to_owned(), |c| c.to_string()),
                j.owner.as_deref().unwrap_or("-"),
                j.error
                    .as_deref()
                    .map(|e| format!("  ({e})"))
                    .unwrap_or_default()
            );
        }
    }
    Ok(0)
}

async fn cmd_logs(run_id: &str, target: Option<&str>, tail: usize, as_json: bool) -> Result<i32> {
    let cfg = PoolConfig::load()?;
    let rep = jobs::job_logs(&cfg, run_id, target, tail).await?;
    if as_json {
        println!("{}", serde_json::to_string_pretty(&rep)?);
    } else {
        println!("{}", rep.text);
    }
    Ok(0)
}

async fn cmd_wait(
    run_id: &str,
    target: Option<&str>,
    out: Option<&Path>,
    via: Route,
    timeout: u64,
    poll_ms: u64,
    as_json: bool,
) -> Result<i32> {
    let cfg = PoolConfig::load()?;
    let rep = jobs::wait_job(&cfg, run_id, target, out, via, timeout, poll_ms).await?;
    if as_json {
        println!("{}", serde_json::to_string_pretty(&rep)?);
    } else {
        println!(
            "{} on {}: {} (exit={})",
            rep.run_id,
            rep.target,
            rep.status,
            rep.exit_code
                .map_or_else(|| "-".to_owned(), |c| c.to_string())
        );
        if let Some(err) = &rep.error {
            println!("Reason: {err}");
        }
        if let Some(out) = &rep.out_dir {
            println!("Results: {out} ({} file(s))", rep.out_files.len());
        }
        for img in &rep.markdown_images {
            println!("{img}");
        }
    }
    Ok(if rep.timed_out {
        124
    } else {
        rep.exit_code.unwrap_or(1)
    })
}

async fn cmd_cancel(target: &str, as_json: bool) -> Result<i32> {
    let cfg = PoolConfig::load()?;
    let rep = jobs::cancel_job(&cfg, target).await?;
    if as_json {
        println!("{}", serde_json::to_string_pretty(&rep)?);
    } else if rep.ambiguous {
        println!("{}", rep.error.as_deref().unwrap_or("several jobs match"));
    } else if rep.canceled.is_empty() {
        println!("No matching active or queued job for `{}`.", rep.target);
    } else {
        for (node, ids) in &rep.canceled {
            println!("Canceled on {node}: {}", ids.join(", "));
        }
    }
    Ok(if rep.ambiguous {
        2
    } else if rep.canceled.is_empty() {
        1
    } else {
        0
    })
}

pub async fn cmd_map(args: PoolMapArgs) -> Result<i32> {
    let cfg = PoolConfig::load()?;
    let items = exec::expand_item_list(
        &args.items,
        args.items_file.as_deref(),
        args.glob.as_deref(),
        args.range.as_deref(),
    )?;
    let env = parse_env_pairs(&args.env)?;
    let opts = exec::MapOptions {
        items,
        chunk_size: args.chunk_size,
        split: args.split,
        room_workers: args.room_workers,
        retries: args.retries,
        fail_fast: args.fail_fast,
        run: exec::RunOptions {
            target: args.target,
            reserve_ram_mib: args.resources.reserve_ram_mib,
            reserve_vram_mib: args.resources.reserve_vram_mib,
            memory_limit_mib: args.resources.memory_limit_mib,
            priority: args.resources.priority,
            owner: args.resources.owner,
            whole_gpu: args.resources.whole_gpu,
            gpu_slots: args.gpu_slots,
            lock: args.lock,
            via: args.via,
            job: args.job,
            sync_in: args.sync_in,
            files: args.files,
            excludes: args.excludes,
            sync_delete: args.sync_delete,
            checksum: args.checksum,
            out: args.out,
            shared_dir: args.shared_dir,
            cwd: args.cwd,
            env,
            kind: args.kind,
            py_env: args.py_env,
            py_deps: args.py_deps,

            wait_secs: args.wait,
            timeout_secs: args.timeout,
            local_min_free_mib: args.local_min_free_mib.unwrap_or(cfg.local_min_free_mib),
            keep_remote: args.keep_remote,
            dry_run: args.dry_run,
            capture_output: args.json,
            command: args.command,
        },
    };
    let rep = exec::run_map(&cfg, opts).await?;
    if args.json || args.dry_run {
        println!("{}", serde_json::to_string_pretty(&rep)?);
    }
    Ok(if rep.ok { 0 } else { 1 })
}

pub async fn cmd_pipeline(args: PoolPipelineArgs) -> Result<i32> {
    let cfg = PoolConfig::load()?;
    let raw = if args.file == "-" {
        use std::io::Read;
        let mut buf = String::new();
        std::io::stdin()
            .read_to_string(&mut buf)
            .context("could not read pipeline JSON from stdin")?;
        buf
    } else {
        std::fs::read_to_string(&args.file)
            .with_context(|| format!("could not read pipeline file `{}`", args.file))?
    };
    let spec: dag::PipelineSpec =
        serde_json::from_str(&raw).context("could not parse pipeline JSON")?;
    let rep = dag::run_pipeline(&cfg, spec, args.dry_run, args.via, args.json).await?;
    if args.json || args.dry_run {
        println!("{}", serde_json::to_string_pretty(&rep)?);
    }
    Ok(if rep.ok { 0 } else { 1 })
}

fn cmd_config(exclude: Option<String>, include: Option<String>, as_json: bool) -> Result<i32> {
    let mut cfg = PoolConfig::load()?;
    let mut changed = false;
    if let Some(dev) = exclude {
        let dev = dev.trim().to_owned();
        if !dev.is_empty() && !cfg.is_excluded(&dev) {
            cfg.excluded.push(dev);
            changed = true;
        }
    }
    if let Some(dev) = include {
        let before = cfg.excluded.len();
        cfg.excluded.retain(|e| !e.eq_ignore_ascii_case(dev.trim()));
        if cfg.excluded.len() != before {
            changed = true;
        }
    }
    if changed {
        cfg.save()?;
    }
    if as_json || !changed {
        println!("{}", serde_json::to_string_pretty(&cfg)?);
    } else {
        println!("Saved {}", PoolConfig::config_path()?.display());
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_held_heavy_lock_file() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let lock_path = dir.path().join("heavy.lock");
        assert!(!is_lock_file_busy(&lock_path));

        let holder = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)?;
        assert!(!is_lock_file_busy(&lock_path));

        holder.try_lock()?;
        assert!(is_lock_file_busy(&lock_path));

        drop(holder);
        assert!(!is_lock_file_busy(&lock_path));
        Ok(())
    }

    fn worker(name: &str, device: &str) -> WorkerConfig {
        serde_json::from_value(serde_json::json!({ "name": name, "device": device })).unwrap()
    }

    fn device(name: &str, path: &str, app: Option<&str>, commit: Option<&str>) -> DeviceEntry {
        DeviceEntry {
            name: name.into(),
            address: None,
            path: path.into(),
            app: app.map(str::to_owned),
            commit: commit.map(str::to_owned),
        }
    }

    fn hint(online: bool) -> DeviceSurveyHint {
        DeviceSurveyHint {
            online,
            hosting: Some(true),
            commit: Some("abc".into()),
            route_path: Some("direct".into()),
            can_wake: true,
        }
    }

    fn assert_has_hint(node: &NodeStatus) {
        assert_eq!(node.hosting, Some(true));
        assert_eq!(node.commit.as_deref(), Some("abc"));
        assert_eq!(node.route_path.as_deref(), Some("direct"));
        assert!(node.can_wake);
    }

    #[test]
    fn disabled_guard_stays_visible_but_never_becomes_a_busy_fallback() {
        let worker = worker("mac", "macbook");
        let cfg = PoolConfig {
            workers: vec![worker.clone()],
            ..serde_json::from_str("{}").unwrap()
        };
        let mut snap = guard::local_snapshot();
        snap.heavy_lock_held = true;
        snap.pool_enabled = Some(false);
        let node = node_from_guard(&worker, snap.clone());
        assert!(node.online && node.busy);
        assert!(cfg.eligible_worker(&node).is_none());
        assert!(cfg.find_worker("mac").is_some());
        snap.pool_enabled = Some(true);
        assert!(
            cfg.eligible_worker(&node_from_guard(&worker, snap))
                .is_some()
        );
    }

    #[test]
    fn only_enabled_and_included_workers_are_surveyed() {
        let mut off = worker("off", "off-pc");
        off.enabled = false;
        let cfg = PoolConfig {
            excluded: vec!["Skipped".into()],
            workers: vec![worker("main", "Work-PC"), off, worker("skipped", "skip-pc")],
            ..serde_json::from_str("{}").unwrap()
        };
        let workers = status_workers(&cfg);
        assert!(is_worker_device(&workers, "work-pc"));
        assert!(is_worker_device(&workers, "WORK-PC.local"));
        for name in ["off-pc", "skip-pc", "main", "work-pc-2", "laptop"] {
            assert!(!is_worker_device(&workers, name), "{name}");
        }
    }

    #[test]
    fn survey_answers_replace_the_status_hints() {
        let mut hints = HashMap::from([
            ("a".to_owned(), hint(true)),
            ("untouched".to_owned(), hint(true)),
        ]);
        merge_survey(
            &mut hints,
            vec![
                device("A", "offline", None, None),
                device(
                    "lan-only",
                    "offline",
                    Some("hosting, ready (LAN only)"),
                    None,
                ),
                device("idle", "direct", Some("not hosting"), None),
            ],
            |key, _| key == "idle",
        );
        let a = &hints["a"];
        assert!(!a.online && a.can_wake);
        assert_eq!((a.hosting, a.commit.as_deref()), (None, None));
        assert_eq!(a.route_path.as_deref(), Some("offline"));
        assert!(!hints["lan-only"].online);
        assert_eq!(hints["lan-only"].hosting, Some(true));
        assert!(hints["idle"].online && hints["idle"].can_wake);
        assert_eq!(hints["idle"].hosting, Some(false));
        assert_eq!(hints["untouched"].commit.as_deref(), Some("abc"));
    }

    #[test]
    fn the_last_survey_entry_wins_for_a_shared_short_name() {
        let mut hints = HashMap::new();
        merge_survey(
            &mut hints,
            vec![
                device("pc", "direct", Some("hosting, ready"), Some("1111111")),
                device("pc", "offline", None, None),
            ],
            |_, _| false,
        );
        assert!(!hints["pc"].online);
        assert_eq!(hints["pc"].hosting, None);
        assert_eq!(hints["pc"].commit, None);
    }

    #[tokio::test]
    async fn an_early_probe_result_gets_the_final_hint() {
        let w = worker("a", "a");
        let (tx, rx) = tokio::sync::oneshot::channel();
        // The survey only answers after the probe has finished.
        let probe = async {
            tx.send(hint(true)).ok().unwrap();
            node_from_guard(&w, guard::local_snapshot())
        };
        let node = node_with_final_hint(&w, true, async { rx.await.unwrap() }, probe).await;
        assert!(node.online && node.guard.is_some());
        assert_has_hint(&node);
    }

    #[tokio::test]
    async fn a_device_the_survey_finds_offline_drops_its_probe() {
        let w = worker("a", "a");
        // Finished before the survey.
        let (tx, rx) = tokio::sync::oneshot::channel();
        let probe = async {
            tx.send(hint(false)).ok().unwrap();
            node_without_readings(&w, true, None)
        };
        let node = node_with_final_hint(&w, true, async { rx.await.unwrap() }, probe).await;
        assert!(!node.online);
        assert_eq!(node.error.as_deref(), Some("offline"));
        assert_has_hint(&node);
        // Still running when the survey ends.
        let node =
            node_with_final_hint(&w, true, async { hint(false) }, std::future::pending()).await;
        assert_eq!(node.error.as_deref(), Some("offline"));
    }

    #[tokio::test]
    async fn a_device_only_the_survey_finds_online_is_probed_after_it() {
        let w = worker("a", "a");
        let surveyed = std::cell::Cell::new(false);
        let final_hint = async {
            tokio::task::yield_now().await;
            surveyed.set(true);
            hint(true)
        };
        let probe = async {
            assert!(surveyed.get(), "probed before the survey");
            node_without_readings(&w, true, None)
        };
        let node = node_with_final_hint(&w, false, final_hint, probe).await;
        assert!(node.online);
        assert_has_hint(&node);
    }

    #[test]
    fn node_from_guard_carries_cpu_count_and_separates_cpu_from_heavy_lanes() {
        let mut w = worker("room-pc", "room-pc");
        w.cpu_slots = 2;
        let mut snap = guard::local_snapshot();
        assert!(snap.cpu_count >= 1);
        snap.heavy_lock_held = false;
        snap.running = vec![guard::ManagedJobInfo {
            submitted_by: None,
            run_id: "cpu-1".into(),
            job: "build".into(),
            owner: "test".into(),
            priority: 50,
            kind: "build".into(),
            lane: "cpu0".into(),
            status: "running".into(),
            pid: 1,
            pgid: 1,
            rss_mib: 512,
            reserved_ram_mib: 1024,
            reserved_vram_mib: 0,
            memory_limit_mib: None,
            managed_by_pool: true,
            whole_gpu: false,
            started_ms: None,
        }];
        let node = node_from_guard(&w, snap.clone());
        assert_eq!(node.cpu_count, snap.cpu_count);
        assert_eq!(node.cpu_slots_used, 1);
        assert_eq!(node.cpu_slots_total, 2);
        assert!(
            !node.cpu_busy,
            "one CPU job on a 2-slot worker leaves a slot free"
        );
        assert!(
            !node.busy,
            "a CPU-lane job should not mark the heavy/GPU lane busy"
        );
    }

    #[test]
    fn parse_cl_devices_json_handles_wrapped_and_bare_payloads() {
        let wrapped = br#"{
          "devices": [
            {
              "address": "100.84.147.92",
              "commit": "7f55ba6ddaf44fc3464731fb21237e9b90dcc552",
              "computer_link": "hosting, ready",
              "name": "room-pc",
              "path": "direct"
            }
          ]
        }"#;
        let devs = parse_cl_devices_json(wrapped).expect("wrapped devices JSON should parse");
        assert_eq!(devs.len(), 1);
        assert_eq!(devs[0].name, "room-pc");
        assert_eq!(devs[0].path, "direct");
        assert_eq!(devs[0].app.as_deref(), Some("hosting, ready"));
        assert_eq!(
            devs[0].commit.as_deref(),
            Some("7f55ba6ddaf44fc3464731fb21237e9b90dcc552")
        );

        let bare = br#"[{"name":"mac","path":"offline","app":null,"commit":null}]"#;
        let devs2 = parse_cl_devices_json(bare).expect("bare array JSON should parse");
        assert_eq!(devs2.len(), 1);
        assert_eq!(devs2[0].name, "mac");
        assert_eq!(devs2[0].path, "offline");
    }
}
