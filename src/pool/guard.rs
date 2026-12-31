//! Lightweight built-in two-PC load guard, memory reservation accounting,
//! process-group pause/resume under RAM pressure, hard per-job memory limits,
//! and cross-machine alert watching.
//!
//! Runs via `render-link guard` on Linux, Windows, and macOS. Compatible with
//! `~/.local/share/Alterra/heavy.lock`, `~/.local/share/Alterra/active-jobs/*.json`,
//! `render-offload`, and `workload.py`.
//!
//! Hard rules:
//! - Never kills or pauses a process that Render Link's pool did not start.
//! - External heavy jobs (Blender, Python, Unreal, Cargo/rustc, Bob) are grouped
//!   across worker processes and counted/reported only.
//! - Never modifies OS swap or system settings.

use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;

use crate::process::{self as activity, ProcessInfo};

/// Default TCP port for Render Link's read-only HTTP load-guard snapshot server.
pub const DEFAULT_GUARD_PORT: u16 = 47825;
/// Includes a cold Tailscale device lookup and the guard HTTP request.
pub(crate) const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

use super::{
    LockMode, PoolConfig, home_dir, jobs::is_local_pid_alive, local_commit_memory_mib,
    local_memory_mib,
};

const GUARD_STATE_FILE: &str = "guard-state.json";
const GUARD_EVENTS_FILE: &str = "guard-events.jsonl";
const MAX_RECENT_EVENTS: usize = 12;
const MAX_EVENTS_LOG_BYTES: u64 = 256 * 1024;
const IDLE_TICK: Duration = Duration::from_secs(5);
const ACTIVE_TICK: Duration = Duration::from_secs(2);
const GPU_SAMPLE_EVERY: Duration = Duration::from_secs(60);
const STATE_WRITE_IDLE_EVERY: Duration = Duration::from_secs(25);
const STATE_FRESH_MS: u64 = 35_000;
const STALE_ACTIVE_GRACE: Duration = Duration::from_secs(5);
const STALE_CANCEL_AGE: Duration = Duration::from_secs(3600);
const ROOM_QUEUE_BACKLOG_WARN: usize = 9;

/// Per-machine memory guard thresholds (in MiB).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuardPolicy {
    pub warn_mib: u64,
    pub act_mib: u64,
    pub critical_mib: u64,
    pub resume_mib: u64,
    pub unreal_min_free_mib: u64,
    pub external_warn_mib: u64,
    pub max_heavy_jobs: usize,
}

impl GuardPolicy {
    /// Picks defaults appropriate for this machine's total RAM and OS:
    /// - macOS (unified memory): single heavy lane, conservative headroom to keep
    ///   WindowServer and Metal smooth without swap thrashing.
    /// - Linux/Windows up to 18 GiB (e.g. 16 GB Ubuntu): warn < 3 GB, act < 1.5 GB,
    ///   keep 6 GB free for Unreal.
    /// - Linux/Windows over 18 GiB (e.g. 32 GB Room-PC): warn < 4 GB, act < 2.5 GB.
    pub fn for_machine(ram_total_mib: Option<u64>) -> Self {
        let mut policy = if cfg!(target_os = "macos") {
            if ram_total_mib.unwrap_or(16_384) <= 18_432 {
                Self {
                    warn_mib: 3584,
                    act_mib: 2048,
                    critical_mib: 1024,
                    resume_mib: 4096,
                    unreal_min_free_mib: 6144,
                    external_warn_mib: 2500,
                    max_heavy_jobs: 1,
                }
            } else {
                Self {
                    warn_mib: 4096,
                    act_mib: 2560,
                    critical_mib: 1280,
                    resume_mib: 4608,
                    unreal_min_free_mib: 6144,
                    external_warn_mib: 4096,
                    max_heavy_jobs: 1,
                }
            }
        } else if ram_total_mib.unwrap_or(16_384) <= 18_432 {
            Self {
                warn_mib: 3072,
                act_mib: 1536,
                critical_mib: 768,
                resume_mib: 3584,
                unreal_min_free_mib: 6144,
                external_warn_mib: 2500,
                max_heavy_jobs: 2,
            }
        } else {
            Self {
                warn_mib: 4096,
                act_mib: 2560,
                critical_mib: 1280,
                resume_mib: 4608,
                unreal_min_free_mib: 6144,
                external_warn_mib: 4096,
                max_heavy_jobs: 2,
            }
        };
        if let Some(v) = env_u64("RL_GUARD_WARN_MIB") {
            policy.warn_mib = v;
            policy.resume_mib = v.saturating_add(512);
        }
        if let Some(v) = env_u64("RL_GUARD_ACT_MIB") {
            policy.act_mib = v;
        }
        if let Some(v) = env_u64("RL_GUARD_CRITICAL_MIB") {
            policy.critical_mib = v;
        }
        if let Some(v) = env_u64("RL_GUARD_EXTERNAL_WARN_MIB") {
            policy.external_warn_mib = v;
        }
        policy
    }
}

/// Resource declaration for a pool job used for reservation accounting,
/// admission control, hard memory limits, and pause priority ordering.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobResources {
    pub reserve_ram_mib: u64,
    pub reserve_vram_mib: u64,
    pub memory_limit_mib: Option<u64>,
    /// 0..=100; lower-priority pool jobs are paused first under RAM pressure.
    pub priority: u8,
    pub owner: String,
    /// True when the job requires the entire GPU card (e.g. Unreal on Room-PC).
    pub whole_gpu: bool,
}

impl JobResources {
    #[allow(clippy::too_many_arguments)]
    pub fn defaults_for(
        kind: &str,
        command: &[String],
        target_ram_total_mib: Option<u64>,
        reserve_ram_override: Option<u64>,
        reserve_vram_override: Option<u64>,
        memory_limit_override: Option<u64>,
        priority_override: Option<u8>,
        owner_override: Option<&str>,
        whole_gpu_override: bool,
    ) -> Self {
        let big_box = target_ram_total_mib.unwrap_or(16_384) > 18_432;
        // Keep the Unreal safety margin for wrapped commands with a generic tag.
        let profile = if super::workloads::is_unreal_job(kind, command)
            && !matches!(
                kind.to_ascii_lowercase().as_str(),
                "unreal-build" | "unreal-headless"
            ) {
            "unreal"
        } else {
            kind
        };
        let (def_ram, def_vram, def_limit) =
            super::workloads::defaults(profile, big_box, whole_gpu_override);
        let owner = owner_override
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(default_owner);
        Self {
            reserve_ram_mib: reserve_ram_override.unwrap_or(def_ram),
            reserve_vram_mib: reserve_vram_override.unwrap_or(def_vram),
            memory_limit_mib: match memory_limit_override {
                Some(0) => None,
                Some(v) => Some(v),
                None => Some(def_limit),
            },
            priority: priority_override.unwrap_or(50).min(100),
            owner,
            whole_gpu: whole_gpu_override,
        }
    }
}

pub fn default_owner() -> String {
    for key in [
        "RL_JOB_OWNER",
        "T3_THREAD_TITLE",
        "T3_THREAD_NAME",
        "T3_THREAD_ID",
        "USER",
        "USERNAME",
    ] {
        if let Ok(val) = std::env::var(key) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return trimmed.chars().take(64).collect();
            }
        }
    }
    "unknown".to_owned()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GuardState {
    Ok,
    Warning,
    Holding,
    Acting,
}

impl GuardState {
    pub fn as_str(self) -> &'static str {
        match self {
            GuardState::Ok => "ok",
            GuardState::Warning => "warning",
            GuardState::Holding => "holding",
            GuardState::Acting => "acting",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManagedJobInfo {
    pub run_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submitted_by: Option<String>,
    pub job: String,
    #[serde(default)]
    pub owner: String,
    #[serde(default = "default_priority")]
    pub priority: u8,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub lane: String,
    #[serde(default = "default_running_status")]
    pub status: String,
    pub pid: u32,
    #[serde(default)]
    pub pgid: u32,
    #[serde(default)]
    pub rss_mib: u64,
    #[serde(default)]
    pub reserved_ram_mib: u64,
    #[serde(default)]
    pub reserved_vram_mib: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_limit_mib: Option<u64>,
    #[serde(default)]
    pub managed_by_pool: bool,
    #[serde(default)]
    pub whole_gpu: bool,
    #[serde(default)]
    pub started_ms: Option<u64>,
}

fn default_priority() -> u8 {
    50
}
fn default_running_status() -> String {
    "running".to_owned()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WaitingJobInfo {
    pub run_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submitted_by: Option<String>,
    pub job: String,
    #[serde(default)]
    pub owner: String,
    #[serde(default = "default_priority")]
    pub priority: u8,
    #[serde(default)]
    pub kind: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub lane: String,
    #[serde(default)]
    pub reserved_ram_mib: u64,
    #[serde(default)]
    pub reserved_vram_mib: u64,
    #[serde(default)]
    pub whole_gpu: bool,
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub queued_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExternalHeavyGroup {
    pub group: String,
    pub process_count: usize,
    pub rss_mib: u64,
    pub outside_lock: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub sample_cmd: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GuardEvent {
    pub ts_ms: u64,
    pub level: String,
    pub kind: String,
    pub node: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GuardSnapshot {
    /// Absent on older hosts. Running Render Link version serving this snapshot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// Absent on older hosts. Always refreshed when serving a cached snapshot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pool_enabled: Option<bool>,
    /// Detect an off/on cycle even when both changes fell between surveys.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pool_generation: Option<u64>,
    /// Absent on older hosts. Indicates whether this computer accepts all jobs
    /// or only quantified simple jobs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_scope: Option<super::participation::JobScope>,
    pub node: String,
    pub os: String,
    #[serde(default)]
    pub cpu_count: usize,
    /// System-wide utilization, absent during warm-up or on older guards.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_percent: Option<u8>,
    pub updated_ms: u64,
    pub state: GuardState,
    pub holding_new_jobs: bool,
    pub policy: GuardPolicy,
    pub ram_total_mib: Option<u64>,
    pub ram_free_mib: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_total_mib: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_free_mib: Option<u64>,
    pub reserved_ram_mib: u64,
    pub effective_ram_free_mib: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vram_total_mib: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vram_free_mib: Option<u64>,
    pub reserved_vram_mib: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effective_vram_free_mib: Option<u64>,
    pub gpu_exclusive_busy: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_pressure_full_avg10: Option<f32>,
    pub heavy_lock_held: bool,
    pub running: Vec<ManagedJobInfo>,
    pub waiting: Vec<WaitingJobInfo>,
    pub external_heavy: Vec<ExternalHeavyGroup>,
    pub external_heavy_total_mib: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_action: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_action_ms: Option<u64>,
    #[serde(default)]
    pub recent_events: Vec<GuardEvent>,
}

#[derive(Debug, Clone, Deserialize)]
struct ActiveJobMeta {
    #[serde(default)]
    run_id: Option<String>,
    #[serde(default)]
    submitted_by: Option<String>,
    job: String,
    #[serde(default)]
    owner: Option<String>,
    #[serde(default)]
    priority: Option<u8>,
    #[serde(default)]
    kind: String,
    #[serde(default)]
    lane: String,
    pid: u32,
    #[serde(default)]
    pgid: Option<u32>,
    #[serde(default)]
    worker_pid: Option<u32>,
    #[serde(default)]
    reserved_ram_mib: Option<u64>,
    #[serde(default)]
    reserved_vram_mib: Option<u64>,
    #[serde(default)]
    memory_limit_mib: Option<u64>,
    #[serde(default)]
    managed_by_pool: bool,
    #[serde(default)]
    whole_gpu: bool,
    #[serde(default)]
    started_ms: Option<u64>,
    #[serde(default)]
    cancel_file: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WaitingReservation {
    // Remain a non-reserving lane waiter, including for older guards. During
    // the retry delay another job can use a slot we just found unsuitable.
    #[serde(default)]
    pub retry_after_ms: u64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub lane: String,
    pub run_id: String,
    pub job: String,
    pub owner: String,
    pub priority: u8,
    pub kind: String,
    pub pid: u32,
    pub reserved_ram_mib: u64,
    pub reserved_vram_mib: u64,
    pub whole_gpu: bool,
    pub reason: String,
    pub queued_ms: u64,
}

pub(super) const LANE_QUEUE: &str = "queued for worker lane";

/// Keep the reservation visible from admission until the active job is published.
pub(super) struct WaitingGuard {
    path: PathBuf,
}

impl WaitingGuard {
    pub(super) fn register(res: &WaitingReservation) -> Result<Self> {
        let dir = waiting_jobs_dir().context("missing pool waiting directory")?;
        fs::create_dir_all(&dir)?;
        let guard = Self {
            path: dir.join(format!("{}.json", res.run_id)),
        };
        guard.write(res)?;
        Ok(guard)
    }

    pub(super) fn write(&self, res: &WaitingReservation) -> Result<()> {
        crate::util::atomic_write(&self.path, |f| {
            serde_json::to_writer_pretty(f, res)?;
            Ok(())
        })
    }
}

impl Drop for WaitingGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

pub fn alterra_dir() -> Option<PathBuf> {
    if let Ok(custom) = std::env::var("RL_GUARD_STATE_DIR") {
        let trimmed = custom.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed));
        }
    }
    Some(home_dir()?.join(".local").join("share").join("Alterra"))
}

pub fn active_jobs_dir() -> Option<PathBuf> {
    Some(alterra_dir()?.join("active-jobs"))
}

pub fn waiting_jobs_dir() -> Option<PathBuf> {
    Some(alterra_dir()?.join("waiting-jobs"))
}

pub fn guard_state_path() -> Option<PathBuf> {
    Some(alterra_dir()?.join(GUARD_STATE_FILE))
}

pub fn guard_events_path() -> Option<PathBuf> {
    Some(alterra_dir()?.join(GUARD_EVENTS_FILE))
}

fn lock_override() -> Option<PathBuf> {
    let raw = std::env::var("ASSET_GALLERY_LOCK").ok()?;
    let path = raw.trim();
    (!path.is_empty()).then(|| PathBuf::from(path))
}

pub fn heavy_lock_path() -> Option<PathBuf> {
    lock_override().or_else(|| Some(alterra_dir()?.join("heavy.lock")))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LocalLane {
    Heavy,
    Cpu,
    Gpu,
    Unlocked,
}

impl LocalLane {
    pub(super) fn split(slots: usize) -> bool {
        slots > 1 && !cfg!(target_os = "macos") && lock_override().is_none()
    }

    pub(super) fn for_job(mode: LockMode, res: &JobResources, slots: usize) -> Self {
        Self::resolve(mode, res, Self::split(slots))
    }

    fn resolve(mode: LockMode, res: &JobResources, split: bool) -> Self {
        match mode {
            LockMode::None => Self::Unlocked,
            _ if !split => Self::Heavy,
            _ if res.whole_gpu => Self::Gpu,
            LockMode::Gpu => Self::Gpu,
            LockMode::Auto if res.reserve_vram_mib > 0 => Self::Gpu,
            LockMode::Auto | LockMode::Cpu => Self::Cpu,
        }
    }

    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Heavy => "heavy",
            Self::Cpu => "cpu",
            Self::Gpu => "gpu",
            Self::Unlocked => "none",
        }
    }

    /// Never wait with a partial set. render-worker.py owns heavy.lock and
    /// heavy-1.lock. Use those same slots even with older workers.
    /// A whole-GPU job and a CPU job without VRAM can share the *second*
    /// lock with each other, but both exclude an exclusive render there.
    /// A GPU job that finds the first slot taken runs in the second one, as
    /// a Python render does. Admission decides whether both fit the card.
    pub(super) fn try_acquire(self, heavy: &Path, res: &JobResources) -> Result<Option<Vec<File>>> {
        let mut locks = Vec::new();
        let take = |locks: &mut Vec<File>, path: &Path, shared| -> Result<bool> {
            let file = OpenOptions::new()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(path)
                .with_context(|| format!("could not open {}", path.display()))?;
            match if shared {
                file.try_lock_shared()
            } else {
                file.try_lock()
            } {
                Ok(()) => {
                    locks.push(file);
                    Ok(true)
                }
                Err(fs::TryLockError::WouldBlock) => Ok(false),
                Err(fs::TryLockError::Error(e)) => {
                    Err(e).with_context(|| format!("could not lock {}", path.display()))
                }
            }
        };
        let second = heavy.with_file_name("heavy-1.lock");
        let acquired = match self {
            Self::Unlocked => true,
            Self::Cpu => {
                take(&mut locks, &heavy.with_file_name("cpu.lock"), false)?
                    && take(&mut locks, &second, res.reserve_vram_mib == 0)?
            }
            Self::Gpu => {
                let first = take(&mut locks, heavy, false)?
                    && take(&mut locks, &heavy.with_file_name("gpu.lock"), false)?
                    && (!res.whole_gpu || take(&mut locks, &second, true)?);
                first || {
                    locks.clear();
                    !res.whole_gpu && take(&mut locks, &second, false)?
                }
            }
            Self::Heavy => {
                take(&mut locks, heavy, false)?
                    && (!res.whole_gpu || heavy == second || take(&mut locks, &second, false)?)
            }
        };
        Ok(acquired.then_some(locks))
    }
}

impl WaitingReservation {
    /// Order live contenders by priority, then arrival and run ID. A missing
    /// process in a partial OS snapshot isn't sufficient evidence to unlink it.
    pub(super) fn has_predecessor(&self, dir: &Path) -> bool {
        if self.lane == LocalLane::Unlocked.name() {
            return false;
        }
        let now = now_ms();
        native_waiters(dir).any(|(_, other)| {
            other.run_id != self.run_id
                && other.reason == LANE_QUEUE
                && other.retry_after_ms <= now
                && other.lane == self.lane
                && (other.priority > self.priority
                    || (other.priority == self.priority
                        && (other.queued_ms, &other.run_id) < (self.queued_ms, &self.run_id)))
                && is_local_pid_alive(other.pid)
        })
    }
}

fn native_waiters(dir: &Path) -> impl Iterator<Item = (PathBuf, WaitingReservation)> {
    fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            if path.extension()? != "json" {
                return None;
            }
            let res = serde_json::from_slice(&fs::read(&path).ok()?).ok()?;
            Some((path, res))
        })
}

pub(super) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn env_u64(key: &str) -> Option<u64> {
    std::env::var(key).ok()?.trim().parse::<u64>().ok()
}

fn local_hostname() -> String {
    crate::util::local_hostname()
}

fn read_memory_pressure_full_avg10() -> Option<f32> {
    #[cfg(target_os = "linux")]
    {
        let text = fs::read_to_string("/proc/pressure/memory").ok()?;
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("full ") {
                for tok in rest.split_whitespace() {
                    if let Some(val) = tok.strip_prefix("avg10=") {
                        return val.parse::<f32>().ok();
                    }
                }
            }
        }
        None
    }
    #[cfg(target_os = "macos")]
    {
        // Map macOS VM memory pressure levels (1=normal, 2=warn, 4=critical)
        // onto the same 0..100 pressure scale used by Linux PSI (`>= 25.0` triggers action).
        match crate::util::macos_memory_pressure_level()? {
            0 | 1 => Some(0.0),
            2 => Some(25.0),
            _ => Some(80.0),
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        None
    }
}

#[derive(Debug, Clone, Default)]
pub struct GpuSample {
    pub name: Option<String>,
    pub vram_free_mib: Option<u64>,
    pub vram_total_mib: Option<u64>,
}

fn sample_nvidia_gpu() -> GpuSample {
    #[cfg(target_os = "macos")]
    {
        // Apple Silicon shares unified memory with Metal; report the GPU name
        // without double-counting unified RAM as separate VRAM.
        #[cfg(target_arch = "aarch64")]
        if let Some(chip) = crate::util::macos_chip_brand() {
            return GpuSample {
                name: Some(format!("{chip} (Metal)")),
                vram_free_mib: None,
                vram_total_mib: None,
            };
        }
        GpuSample::default()
    }
    #[cfg(not(target_os = "macos"))]
    {
        let mut cmd = std::process::Command::new("nvidia-smi");
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(crate::CREATE_NO_WINDOW);
        }
        // Admission may be holding the launch gate. A stuck driver must not
        // keep the next CPU job from starting. The query returns one short
        // CSV row per card, so we can wait before reading the pipe.
        let Ok(mut probe) = cmd
            .args([
                "--query-gpu=name,memory.free,memory.total",
                "--format=csv,noheader,nounits",
            ])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
        else {
            return GpuSample::default();
        };
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match probe.try_wait() {
                Ok(Some(status)) if status.success() => break,
                Ok(Some(_)) => return GpuSample::default(),
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(25));
                }
                _ => {
                    let _ = probe.kill();
                    let _ = probe.wait();
                    return GpuSample::default();
                }
            }
        }
        let Ok(out) = probe.wait_with_output() else {
            return GpuSample::default();
        };
        let text = String::from_utf8_lossy(&out.stdout);
        let Some(first) = text.lines().next() else {
            return GpuSample::default();
        };
        let parts: Vec<&str> = first.split(',').map(str::trim).collect();
        if parts.len() < 3 {
            return GpuSample::default();
        }
        GpuSample {
            name: Some(parts[0].to_owned()),
            vram_free_mib: parts[1].parse::<f64>().ok().map(|v| v.max(0.0) as u64),
            vram_total_mib: parts[2].parse::<f64>().ok().map(|v| v.max(0.0) as u64),
        }
    }
}

fn is_heavy_lock_busy() -> bool {
    heavy_lock_path().is_some_and(|path| super::is_lock_file_busy(&path))
}

/// Computes all descendant PIDs of `root_pid` using the process snapshot's
/// `ppid` links.
fn process_tree_pids(root_pid: u32, procs: &[ProcessInfo]) -> HashSet<u32> {
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    for p in procs {
        if p.ppid > 0 {
            children.entry(p.ppid).or_default().push(p.pid);
        }
    }
    let mut set = HashSet::new();
    if root_pid <= 1 {
        return set;
    }
    let mut queue = VecDeque::new();
    set.insert(root_pid);
    queue.push_back(root_pid);
    while let Some(pid) = queue.pop_front() {
        if let Some(kids) = children.get(&pid) {
            for &kid in kids {
                if set.insert(kid) {
                    queue.push_back(kid);
                }
            }
        }
    }
    set
}

fn heavy_family(proc: &ProcessInfo) -> Option<&'static str> {
    let lower = proc.name.to_ascii_lowercase();
    let base = lower.trim_end_matches(".exe");
    if base.starts_with("blender") {
        Some("blender")
    } else if base.starts_with("unrealeditor") || base.contains("unrealbuildtool") {
        Some("unreal")
    } else if base == "python" || base == "python3" || base.starts_with("python3.") || base == "py"
    {
        Some("python")
    } else if base == "cargo" || base == "rustc" {
        Some("cargo")
    } else if matches!(
        base,
        "ollama" | "llama-server" | "llama-cli" | "ollama_llama_server"
    ) {
        Some("llm")
    } else if base == "piper" {
        Some("voice")
    } else if base == "ffmpeg" {
        Some("ffmpeg")
    } else if base == "bob" {
        Some("bob")
    } else {
        None
    }
}

/// Groups heavy non-pool processes (Blender, Python, Unreal, Cargo/rustc, Bob)
/// by family, summing RSS across all workers. Never includes pool-managed PIDs.
fn detect_external_heavy(
    procs: &[ProcessInfo],
    pool_pids: &HashSet<u32>,
    heavy_lock_held: bool,
) -> (Vec<ExternalHeavyGroup>, u64) {
    let mut grouped: HashMap<&'static str, (usize, u64, String)> = HashMap::new();
    for proc in procs {
        if pool_pids.contains(&proc.pid) {
            continue;
        }
        let Some(family) = heavy_family(proc) else {
            continue;
        };
        let rss_mib = proc.rss_bytes / (1024 * 1024);
        // Ignore tiny idle wrappers (e.g. a 15 MB python shim) unless part of a
        // larger family.
        if rss_mib < 24 {
            continue;
        }
        let entry = grouped
            .entry(family)
            .or_insert_with(|| (0, 0, String::new()));
        entry.0 += 1;
        entry.1 = entry.1.saturating_add(rss_mib);
        if entry.2.is_empty() {
            let sample = if !proc.cmdline.is_empty() {
                proc.cmdline.chars().take(120).collect()
            } else {
                proc.name.clone()
            };
            entry.2 = sample;
        }
    }
    let mut groups: Vec<ExternalHeavyGroup> = grouped
        .into_iter()
        .filter(|(_, (_, rss, _))| *rss >= 128)
        .map(
            |(family, (count, rss_mib, sample_cmd))| ExternalHeavyGroup {
                group: family.to_owned(),
                process_count: count,
                rss_mib,
                outside_lock: !heavy_lock_held,
                sample_cmd,
            },
        )
        .collect();
    groups.sort_by(|a, b| {
        b.rss_mib
            .cmp(&a.rss_mib)
            .then_with(|| a.group.cmp(&b.group))
    });
    let total = groups.iter().map(|g| g.rss_mib).sum();
    (groups, total)
}

fn read_active_jobs(
    procs: &[ProcessInfo],
    paused_ids: &HashSet<String>,
    clean_stale: bool,
) -> (Vec<ManagedJobInfo>, HashSet<u32>) {
    let Some(dir) = active_jobs_dir() else {
        return (Vec::new(), HashSet::new());
    };
    let Ok(entries) = fs::read_dir(&dir) else {
        return (Vec::new(), HashSet::new());
    };
    let by_pid: HashMap<u32, &ProcessInfo> = procs.iter().map(|p| (p.pid, p)).collect();
    let mut jobs = Vec::new();
    let mut pool_pids = HashSet::new();
    let now = SystemTime::now();

    for entry in entries.flatten() {
        let path = entry.path();
        let ext = path.extension().and_then(|s| s.to_str());
        if ext == Some("cancel") {
            if clean_stale
                && !path.with_extension("json").exists()
                && entry
                    .metadata()
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .and_then(|t| now.duration_since(t).ok())
                    .is_some_and(|age| age >= STALE_CANCEL_AGE)
            {
                let _ = fs::remove_file(&path);
            }
            continue;
        }
        if ext != Some("json") {
            continue;
        }
        let Ok(bytes) = fs::read(&path) else {
            continue;
        };
        let Ok(meta) = serde_json::from_slice::<ActiveJobMeta>(&bytes) else {
            continue;
        };
        let pid_alive = meta.pid > 1 && by_pid.contains_key(&meta.pid);
        let worker_alive = meta
            .worker_pid
            .is_some_and(|wp| wp > 1 && by_pid.contains_key(&wp));
        if !pid_alive
            && !worker_alive
            && !is_local_pid_alive(meta.pid)
            && !meta.worker_pid.is_some_and(is_local_pid_alive)
        {
            if clean_stale
                && entry
                    .metadata()
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .and_then(|t| now.duration_since(t).ok())
                    .is_some_and(|age| age >= STALE_ACTIVE_GRACE)
            {
                let _ = fs::remove_file(&path);
                if let Some(cf) = meta.cancel_file.as_deref().filter(|s| !s.is_empty()) {
                    let _ = fs::remove_file(cf);
                } else {
                    let _ = fs::remove_file(path.with_extension("cancel"));
                }
            }
            continue;
        }
        let run_id = meta.run_id.unwrap_or_else(|| {
            path.file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| meta.job.clone())
        });
        let mut tree = process_tree_pids(meta.pid, procs);
        if let Some(wp) = meta.worker_pid {
            tree.extend(process_tree_pids(wp, procs));
        }
        let rss_bytes: u64 = tree
            .iter()
            .filter_map(|p| by_pid.get(p))
            .map(|p| p.rss_bytes)
            .sum();
        pool_pids.extend(tree);
        let pgid = meta
            .pgid
            .filter(|&g| g > 0)
            .or_else(|| by_pid.get(&meta.pid).map(|p| p.pgid))
            .unwrap_or(meta.pid);
        let status = if paused_ids.contains(&run_id) {
            "paused".to_owned()
        } else {
            "running".to_owned()
        };
        let whole_gpu = meta.whole_gpu;
        let (ram, vram, _) = super::workloads::defaults(&meta.kind, false, whole_gpu);
        let reserved_ram_mib = meta.reserved_ram_mib.unwrap_or(ram);
        let reserved_vram_mib = meta.reserved_vram_mib.unwrap_or(vram);
        jobs.push(ManagedJobInfo {
            submitted_by: meta.submitted_by,
            run_id,
            job: meta.job,
            owner: meta.owner.unwrap_or_else(|| "unknown".to_owned()),
            priority: meta.priority.unwrap_or(50),
            kind: meta.kind,
            lane: meta.lane,
            status,
            pid: meta.pid,
            pgid,
            rss_mib: rss_bytes / (1024 * 1024),
            reserved_ram_mib,
            reserved_vram_mib,
            memory_limit_mib: meta.memory_limit_mib,
            managed_by_pool: meta.managed_by_pool,
            whole_gpu,
            started_ms: meta.started_ms,
        });
    }
    jobs.sort_by(|a, b| {
        a.started_ms
            .cmp(&b.started_ms)
            .then_with(|| a.run_id.cmp(&b.run_id))
    });
    (jobs, pool_pids)
}

#[derive(Debug, Clone, Deserialize)]
struct WorkerRunState {
    run_id: String,
    #[serde(default)]
    submitted_by: Option<String>,
    job: String,
    #[serde(default)]
    owner: Option<String>,
    #[serde(default)]
    priority: Option<u8>,
    #[serde(default)]
    kind: String,
    #[serde(default)]
    status: String,
    #[serde(default)]
    worker_pid: Option<u32>,
    #[serde(default)]
    reserved_ram_mib: Option<u64>,
    #[serde(default)]
    reserved_vram_mib: Option<u64>,
    #[serde(default)]
    whole_gpu: bool,
    #[serde(default)]
    queued_ms: u64,
}

/// Finished run files by name, with the mtime and size they had when read.
type FinishedRuns = HashMap<OsString, (SystemTime, u64)>;

/// Reads the queued runs in render-worker.py's state folder, skipping files in
/// `finished` that have not changed since they were read.
///
/// The folder keeps every past run, so nearly all of its files are finished.
/// The same run ID can be queued again, so a name alone never proves that a
/// run is still finished.
fn read_queued_runs(runs_dir: &Path, finished: &mut FinishedRuns) -> Vec<WorkerRunState> {
    let mut queued = Vec::new();
    let Ok(entries) = fs::read_dir(runs_dir) else {
        return queued;
    };
    // Holds only names still in the folder, so deleted runs drop out.
    let mut still_finished = FinishedRuns::with_capacity(finished.len());
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        let name = entry.file_name();
        // Taken before the read: if the file is replaced in between, the next
        // tick sees a different stamp and reads it again. A link's own stamp
        // says nothing about its target, so only regular files count.
        let stamp = entry
            .metadata()
            .ok()
            .filter(|meta| meta.is_file())
            .and_then(|meta| Some((meta.modified().ok()?, meta.len())));
        if let Some(stamp) = stamp
            && finished.get(&name) == Some(&stamp)
        {
            still_finished.insert(name, stamp);
            continue;
        }
        let Ok(bytes) = fs::read(&path) else {
            continue;
        };
        let Ok(run) = serde_json::from_slice::<WorkerRunState>(&bytes) else {
            continue;
        };
        match run.status.as_str() {
            "queued" => queued.push(run),
            "done" | "failed" | "canceled" | "timed_out" => {
                if let Some(stamp) = stamp {
                    still_finished.insert(name, stamp);
                }
            }
            _ => {}
        }
    }
    *finished = still_finished;
    queued
}

fn read_waiting_jobs(
    live_pids: &HashSet<u32>,
    finished_runs: Option<&mut FinishedRuns>,
) -> (Vec<WaitingJobInfo>, HashSet<u32>) {
    let mut out = Vec::new();
    let mut seen_ids = HashSet::new();
    let mut waiting_pids = HashSet::new();

    if let Some(dir) = waiting_jobs_dir() {
        for (path, res) in native_waiters(&dir) {
            if res.pid > 1 && !live_pids.contains(&res.pid) && !is_local_pid_alive(res.pid) {
                let _ = fs::remove_file(&path);
                continue;
            }
            if res.pid > 1 {
                waiting_pids.insert(res.pid);
            }
            seen_ids.insert(res.run_id.clone());
            out.push(WaitingJobInfo {
                submitted_by: None,
                run_id: res.run_id,
                job: res.job,
                owner: res.owner,
                priority: res.priority,
                kind: res.kind,
                lane: res.lane,
                reserved_ram_mib: res.reserved_ram_mib,
                reserved_vram_mib: res.reserved_vram_mib,
                whole_gpu: res.whole_gpu,
                reason: res.reason,
                queued_ms: res.queued_ms,
            });
        }
    }

    // Also inspect render-worker.py's queued runs in ~/rl-renders/_runs/*.json
    // so remote Windows/Linux workers report render-offload queued jobs in the
    // same unified waiting list and never miscount queued render-worker.py
    // processes as unlocked external Python.
    if let Some(finished_runs) = finished_runs
        && std::env::var_os("RL_GUARD_STATE_DIR").is_none()
        && let Some(home) = home_dir()
    {
        let runs_dir = home.join("rl-renders").join("_runs");
        for st in read_queued_runs(&runs_dir, finished_runs) {
            if seen_ids.contains(&st.run_id) {
                continue;
            }
            let Some(wp) = st
                .worker_pid
                .filter(|&p| p > 1 && (live_pids.contains(&p) || is_local_pid_alive(p)))
            else {
                continue;
            };
            waiting_pids.insert(wp);
            seen_ids.insert(st.run_id.clone());
            let whole_gpu = st.whole_gpu;
            let (ram, vram, _) = super::workloads::defaults(&st.kind, false, whole_gpu);
            let reserved_ram_mib = st.reserved_ram_mib.unwrap_or(ram);
            let reserved_vram_mib = st.reserved_vram_mib.unwrap_or(vram);
            out.push(WaitingJobInfo {
                submitted_by: st.submitted_by,
                run_id: st.run_id,
                job: st.job,
                owner: st.owner.unwrap_or_else(|| "render-offload".to_owned()),
                priority: st.priority.unwrap_or(50),
                kind: st.kind,
                lane: String::new(),
                reserved_ram_mib,
                reserved_vram_mib,
                whole_gpu,
                reason: LANE_QUEUE.to_owned(),
                queued_ms: st.queued_ms,
            });
        }
    }

    out.sort_by_key(|w| w.queued_ms);
    (out, waiting_pids)
}

/// Computes `(reserved_ram_mib, unmaterialized_ram_mib, reserved_vram_mib, gpu_exclusive_busy)`.
///
/// Unmaterialized RAM = `sum(max(0, reserved - current_rss))` for running jobs
/// plus full `reserved_ram_mib` for starting/admission-waiting jobs. Jobs that
/// are strictly blocked behind a worker lane lock (`reason == "queued for worker lane"`)
/// cannot allocate RAM/VRAM until a running job exits and releases the lock, so
/// they are excluded from active reservations to prevent phantom OOM holds when
/// a queue builds up.
pub fn compute_reservations(
    running: &[ManagedJobInfo],
    waiting: &[WaitingJobInfo],
) -> (u64, u64, u64, bool) {
    let mut reserved_ram = 0u64;
    let mut unmaterialized_ram = 0u64;
    let mut reserved_vram = 0u64;
    let mut gpu_exclusive_busy = false;
    for job in running {
        reserved_ram = reserved_ram.saturating_add(job.reserved_ram_mib);
        unmaterialized_ram =
            unmaterialized_ram.saturating_add(job.reserved_ram_mib.saturating_sub(job.rss_mib));
        reserved_vram = reserved_vram.saturating_add(job.reserved_vram_mib);
        if job.whole_gpu {
            gpu_exclusive_busy = true;
        }
    }
    for job in waiting {
        if job.reason == LANE_QUEUE {
            continue;
        }
        reserved_ram = reserved_ram.saturating_add(job.reserved_ram_mib);
        unmaterialized_ram = unmaterialized_ram.saturating_add(job.reserved_ram_mib);
        reserved_vram = reserved_vram.saturating_add(job.reserved_vram_mib);
        if job.whole_gpu {
            gpu_exclusive_busy = true;
        }
    }
    (
        reserved_ram,
        unmaterialized_ram,
        reserved_vram,
        gpu_exclusive_busy,
    )
}

/// Pauses a pool-started job's process tree (Unix `-pgid` `SIGSTOP`, Windows
/// `NtSuspendProcess`). NEVER call this on non-pool processes.
pub fn pause_pool_job(pid: u32, pgid: u32) -> Result<()> {
    #[cfg(unix)]
    {
        let target = if pgid > 1 {
            -(pgid as libc::pid_t)
        } else {
            pid as libc::pid_t
        };
        // SAFETY: sending SIGSTOP to a pool-owned process group/pid borrows nothing.
        let rc = unsafe { libc::kill(target, libc::SIGSTOP) };
        if rc != 0 && pgid > 1 {
            let rc2 = unsafe { libc::kill(pid as libc::pid_t, libc::SIGSTOP) };
            if rc2 != 0 {
                return Err(std::io::Error::last_os_error())
                    .with_context(|| format!("could not SIGSTOP pid {pid}"));
            }
        } else if rc != 0 {
            return Err(std::io::Error::last_os_error())
                .with_context(|| format!("could not SIGSTOP pid {pid}"));
        }
        Ok(())
    }
    #[cfg(windows)]
    {
        let _ = pgid;
        windows_suspend_or_resume_tree(pid, true)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (pid, pgid);
        anyhow::bail!("process pause is unsupported on this OS")
    }
}

/// Resumes a previously paused pool-started job's process tree.
pub fn resume_pool_job(pid: u32, pgid: u32) -> Result<()> {
    #[cfg(unix)]
    {
        let target = if pgid > 1 {
            -(pgid as libc::pid_t)
        } else {
            pid as libc::pid_t
        };
        // SAFETY: sending SIGCONT to a pool-owned process group/pid borrows nothing.
        let rc = unsafe { libc::kill(target, libc::SIGCONT) };
        if rc != 0 && pgid > 1 {
            let rc2 = unsafe { libc::kill(pid as libc::pid_t, libc::SIGCONT) };
            if rc2 != 0 {
                return Err(std::io::Error::last_os_error())
                    .with_context(|| format!("could not SIGCONT pid {pid}"));
            }
        } else if rc != 0 {
            return Err(std::io::Error::last_os_error())
                .with_context(|| format!("could not SIGCONT pid {pid}"));
        }
        Ok(())
    }
    #[cfg(windows)]
    {
        let _ = pgid;
        windows_suspend_or_resume_tree(pid, false)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (pid, pgid);
        anyhow::bail!("process resume is unsupported on this OS")
    }
}

#[cfg(windows)]
fn windows_suspend_or_resume_tree(root_pid: u32, suspend: bool) -> Result<()> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_SUSPEND_RESUME};

    type NtProcessFn = unsafe extern "system" fn(windows_sys::Win32::Foundation::HANDLE) -> i32;

    let procs = activity::process_snapshot();
    let pids = process_tree_pids(root_pid, &procs);
    if pids.is_empty() {
        anyhow::bail!("no live process found for pid {root_pid}");
    }
    let proc_name: &[u8] = if suspend {
        b"NtSuspendProcess\0"
    } else {
        b"NtResumeProcess\0"
    };
    // SAFETY: ntdll.dll is always loaded in every Windows process; symbol name is NUL-terminated.
    let func: NtProcessFn = unsafe {
        let ntdll = GetModuleHandleW(windows_sys::core::w!("ntdll.dll"));
        if ntdll.is_null() {
            anyhow::bail!("could not locate ntdll.dll");
        }
        let Some(sym) = GetProcAddress(ntdll, proc_name.as_ptr()) else {
            anyhow::bail!("could not resolve NtSuspend/ResumeProcess");
        };
        std::mem::transmute::<unsafe extern "system" fn() -> isize, NtProcessFn>(sym)
    };
    let mut touched = 0usize;
    for pid in pids {
        // SAFETY: standard Win32 OpenProcess + NtSuspend/ResumeProcess + CloseHandle.
        unsafe {
            let handle = OpenProcess(PROCESS_SUSPEND_RESUME, 0, pid);
            if handle.is_null() {
                continue;
            }
            let status = func(handle);
            CloseHandle(handle);
            if status >= 0 {
                touched += 1;
            }
        }
    }
    if touched == 0 {
        anyhow::bail!("could not change suspend state for pid {root_pid}");
    }
    Ok(())
}

/// Returns `(program, args)` wrapped with `systemd-run --user --scope` on Linux
/// when a per-job `memory_limit_mib` is requested and the user systemd bus is
/// reachable. macOS uses the same background policy as render-worker.py.
pub fn wrap_memory_limited_command(
    argv: &[String],
    memory_limit_mib: Option<u64>,
    scope_tag: &str,
) -> (String, Vec<String>) {
    let Some(first) = argv.first() else {
        return (String::new(), Vec::new());
    };
    #[cfg(target_os = "linux")]
    if let Some(limit_mib) = memory_limit_mib
        && limit_mib > 0
        && linux_systemd_scope_available()
    {
        let unit = format!(
            "rl-pool-{}.scope",
            scope_tag
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                    c
                } else {
                    '-'
                })
                .collect::<String>()
        );
        let mut args = vec![
            "--user".to_owned(),
            "--scope".to_owned(),
            "--quiet".to_owned(),
            "--unit".to_owned(),
            unit,
            "-p".to_owned(),
            format!("MemoryMax={limit_mib}M"),
            "-p".to_owned(),
            "MemorySwapMax=0".to_owned(),
            "--".to_owned(),
        ];
        args.extend(argv.iter().cloned());
        return ("systemd-run".to_owned(), args);
    }
    let _ = (memory_limit_mib, scope_tag);
    #[cfg(target_os = "macos")]
    {
        // Run background pool jobs at utility QoS with throttled disk I/O and
        // a dynamic memory budget so macOS remains responsive on Apple Silicon.
        let mut args = vec![
            "-b".to_owned(),
            "-c".to_owned(),
            "utility".to_owned(),
            "-d".to_owned(),
            "throttle".to_owned(),
        ];
        if let Some(free) = local_memory_mib().1 {
            let budget = free.saturating_sub(3072).max(1);
            let limit = memory_limit_mib.unwrap_or(budget).min(budget);
            args.extend(["-m".to_owned(), limit.to_string()]);
        }
        args.push(first.clone());
        if Path::new(first)
            .file_name()
            .is_some_and(|name| name.eq_ignore_ascii_case("blender"))
            && !argv
                .iter()
                .take_while(|arg| *arg != "--")
                .any(|arg| arg == "-t" || arg == "--threads" || arg.starts_with("--threads="))
        {
            let threads = crate::util::macos_background_threads();
            args.extend(["--threads".to_owned(), threads.to_string()]);
        }
        args.extend_from_slice(&argv[1..]);
        ("/usr/sbin/taskpolicy".to_owned(), args)
    }
    #[cfg(not(target_os = "macos"))]
    (first.clone(), argv[1..].to_vec())
}

#[cfg(target_os = "linux")]
fn linux_systemd_scope_available() -> bool {
    if std::env::var_os("CL_NO_SYSTEMD_SCOPE").is_some() {
        return false;
    }
    let has_bus = std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some()
        || std::env::var_os("XDG_RUNTIME_DIR")
            .map(|d| PathBuf::from(d).join("bus").exists())
            .unwrap_or(false);
    if !has_bus {
        return false;
    }
    for dir in ["/usr/bin/systemd-run", "/bin/systemd-run"] {
        if Path::new(dir).is_file() {
            return true;
        }
    }
    false
}

/// Windows Job Object with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` and optional
/// hard `JOB_OBJECT_LIMIT_JOB_MEMORY` so a runaway pool job fails alone
/// without freezing Windows.
#[cfg(windows)]
pub struct WindowsMemoryJob {
    handle: windows_sys::Win32::Foundation::HANDLE,
}

#[cfg(windows)]
// SAFETY: Win32 job object handles are kernel handles safe to send/share across threads.
unsafe impl Send for WindowsMemoryJob {}
#[cfg(windows)]
// SAFETY: Win32 job object handles are kernel handles safe to send/share across threads.
unsafe impl Sync for WindowsMemoryJob {}

#[cfg(windows)]
impl WindowsMemoryJob {
    pub fn new(memory_limit_mib: Option<u64>) -> Result<Self> {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::JobObjects::{
            CreateJobObjectW, JOB_OBJECT_LIMIT_JOB_MEMORY, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
            SetInformationJobObject,
        };
        // SAFETY: CreateJobObjectW allocates an unnamed job object handle.
        let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if handle.is_null() {
            return Err(std::io::Error::last_os_error()).context("CreateJobObjectW failed");
        }
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        if let Some(limit_mib) = memory_limit_mib
            && limit_mib > 0
        {
            info.BasicLimitInformation.LimitFlags |= JOB_OBJECT_LIMIT_JOB_MEMORY;
            info.JobMemoryLimit = (limit_mib as usize).saturating_mul(1024 * 1024);
        }
        // SAFETY: `info` matches JobObjectExtendedLimitInformation size and layout.
        let ok = unsafe {
            SetInformationJobObject(
                handle,
                JobObjectExtendedLimitInformation,
                (&raw const info).cast(),
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };
        if ok == 0 {
            let err = std::io::Error::last_os_error();
            unsafe { CloseHandle(handle) };
            return Err(err).context("SetInformationJobObject failed");
        }
        Ok(Self { handle })
    }

    pub fn assign_child(&self, child: &tokio::process::Child) -> Result<()> {
        use windows_sys::Win32::System::JobObjects::AssignProcessToJobObject;
        let Some(raw) = child.raw_handle() else {
            return Ok(());
        };
        // SAFETY: `self.handle` is a live job object and `raw` is the child's process handle.
        let ok = unsafe { AssignProcessToJobObject(self.handle, raw.cast()) };
        if ok == 0 {
            return Err(std::io::Error::last_os_error()).context("AssignProcessToJobObject failed");
        }
        Ok(())
    }

    pub fn terminate(&self) {
        use windows_sys::Win32::System::JobObjects::TerminateJobObject;
        if !self.handle.is_null() {
            // SAFETY: `self.handle` is a live job object handle owned by `self`.
            unsafe {
                TerminateJobObject(self.handle, 124);
            }
        }
    }
}

#[cfg(windows)]
impl Drop for WindowsMemoryJob {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            // SAFETY: handle came from CreateJobObjectW and is closed once.
            unsafe { windows_sys::Win32::Foundation::CloseHandle(self.handle) };
        }
    }
}

/// Stateful memory-pressure evaluator shared by the background host guard loop
/// and deterministic unit tests.
pub struct GuardMonitor {
    node: String,
    policy: GuardPolicy,
    paused_runs: HashSet<String>,
    low_streak: u32,
    recovery_streak: u32,
    pressure_streak: u32,
    external_streak: u32,
    last_state: GuardState,
    last_action: Option<String>,
    last_action_ms: Option<u64>,
    recent_events: VecDeque<GuardEvent>,
    gpu_cache: Option<(Instant, GpuSample)>,
    last_written_summary: Option<(GuardState, bool, usize, usize, u64, Option<u64>)>,
    last_write_at: Option<Instant>,
    finished_runs: FinishedRuns,
}

impl GuardMonitor {
    pub fn new(ram_total_mib: Option<u64>) -> Self {
        Self {
            node: local_hostname(),
            policy: GuardPolicy::for_machine(ram_total_mib),
            paused_runs: HashSet::new(),
            low_streak: 0,
            recovery_streak: 0,
            pressure_streak: 0,
            external_streak: 0,
            last_state: GuardState::Ok,
            last_action: None,
            last_action_ms: None,
            recent_events: VecDeque::with_capacity(MAX_RECENT_EVENTS),
            gpu_cache: None,
            last_written_summary: None,
            last_write_at: None,
            finished_runs: FinishedRuns::new(),
        }
    }

    #[cfg(test)]
    pub fn with_policy(node: &str, policy: GuardPolicy) -> Self {
        Self {
            node: node.to_owned(),
            policy,
            ..Self::new(None)
        }
    }

    fn record_event(
        &mut self,
        level: &str,
        kind: &str,
        message: String,
        job: Option<String>,
        owner: Option<String>,
        persist: bool,
    ) {
        let ev = GuardEvent {
            ts_ms: now_ms(),
            level: level.to_owned(),
            kind: kind.to_owned(),
            node: self.node.clone(),
            message: message.clone(),
            job,
            owner,
        };
        if self.recent_events.len() >= MAX_RECENT_EVENTS {
            self.recent_events.pop_front();
        }
        self.recent_events.push_back(ev.clone());
        if persist {
            append_guard_event(&ev);
        }
    }

    /// Evaluates one guard tick with caller-supplied telemetry and pause/resume
    /// callbacks (so unit tests can verify every state transition without real
    /// memory pressure).
    #[allow(clippy::too_many_arguments)]
    pub fn evaluate_tick(
        &mut self,
        ram_total_mib: Option<u64>,
        ram_free_mib: Option<u64>,
        pressure_full_avg10: Option<f32>,
        gpu: GpuSample,
        heavy_lock_held: bool,
        mut running: Vec<ManagedJobInfo>,
        waiting: Vec<WaitingJobInfo>,
        external_heavy: Vec<ExternalHeavyGroup>,
        persist_events: bool,
        mut on_pause: impl FnMut(&ManagedJobInfo) -> Result<()>,
        mut on_resume: impl FnMut(&ManagedJobInfo) -> Result<()>,
    ) -> GuardSnapshot {
        // Drop paused IDs whose job already exited.
        let active_ids: HashSet<&str> = running.iter().map(|j| j.run_id.as_str()).collect();
        self.paused_runs
            .retain(|id| active_ids.contains(id.as_str()));
        for job in &mut running {
            if self.paused_runs.contains(&job.run_id) {
                job.status = "paused".to_owned();
            }
        }

        let external_heavy_total_mib: u64 = external_heavy.iter().map(|g| g.rss_mib).sum();
        let unlocked_external_mib: u64 = external_heavy
            .iter()
            .filter(|g| g.outside_lock)
            .map(|g| g.rss_mib)
            .sum();

        if unlocked_external_mib >= self.policy.external_warn_mib {
            self.external_streak = self.external_streak.saturating_add(1);
            if self.external_streak == 2 {
                let groups: Vec<String> = external_heavy
                    .iter()
                    .filter(|g| g.outside_lock)
                    .map(|g| format!("{}x{} ({} MiB)", g.process_count, g.group, g.rss_mib))
                    .collect();
                let msg = format!(
                    "Unlocked heavy jobs outside heavy.lock on {}: {} ({unlocked_external_mib} MiB total; report-only)",
                    self.node,
                    groups.join(", ")
                );
                self.record_event("warn", "external_unlocked", msg, None, None, persist_events);
            }
        } else {
            self.external_streak = 0;
        }

        let free = ram_free_mib.unwrap_or(u64::MAX);
        let below_warn = free < self.policy.warn_mib;
        let below_act = free < self.policy.act_mib;
        let below_critical = free < self.policy.critical_mib;
        let high_psi = pressure_full_avg10.is_some_and(|p| p >= 25.0);

        if below_act {
            self.low_streak = self.low_streak.saturating_add(1);
        } else {
            self.low_streak = 0;
        }
        if high_psi {
            self.pressure_streak = self.pressure_streak.saturating_add(1);
        } else {
            self.pressure_streak = 0;
        }
        if free >= self.policy.resume_mib && !high_psi {
            self.recovery_streak = self.recovery_streak.saturating_add(1);
        } else {
            self.recovery_streak = 0;
        }

        let should_act = below_critical || self.low_streak >= 2 || self.pressure_streak >= 3;
        let mut acted_now = false;

        if should_act {
            // Pause the lowest-priority running pool-started job (tie-breaker:
            // highest RSS, then newest). Never touch jobs the pool didn't start.
            if let Some(victim_idx) = running
                .iter()
                .enumerate()
                .filter(|(_, j)| j.managed_by_pool && j.status == "running")
                .min_by(|(_, a), (_, b)| {
                    a.priority
                        .cmp(&b.priority)
                        .then_with(|| b.rss_mib.cmp(&a.rss_mib))
                        .then_with(|| b.started_ms.cmp(&a.started_ms))
                })
                .map(|(i, _)| i)
            {
                let victim = running[victim_idx].clone();
                if let Err(e) = on_pause(&victim) {
                    log::debug!("load guard could not pause {}: {e:#}", victim.run_id);
                } else {
                    self.paused_runs.insert(victim.run_id.clone());
                    running[victim_idx].status = "paused".to_owned();
                    acted_now = true;
                    let trigger = if free < self.policy.act_mib {
                        format!(
                            "{} had {} MiB free RAM (< {} MiB)",
                            self.node, free, self.policy.act_mib
                        )
                    } else if high_psi {
                        format!(
                            "{} hit sustained memory pressure (PSI full avg10={:.2}, {} MiB free RAM)",
                            self.node,
                            pressure_full_avg10.unwrap_or(0.0),
                            free
                        )
                    } else {
                        format!("{} had {} MiB free RAM", self.node, free)
                    };
                    let msg = format!(
                        "Paused pool job `{}` (run {}, owner {}, priority {}, {} MiB RSS) because {trigger}",
                        victim.job, victim.run_id, victim.owner, victim.priority, victim.rss_mib,
                    );
                    self.last_action = Some(msg.clone());
                    self.last_action_ms = Some(now_ms());
                    self.record_event(
                        "act",
                        "job_paused",
                        msg,
                        Some(victim.job),
                        Some(victim.owner),
                        persist_events,
                    );
                }
            }
        } else if !self.paused_runs.is_empty() && self.recovery_streak >= 2 {
            // Resume highest-priority paused pool job, one at a time.
            if let Some(target_idx) = running
                .iter()
                .enumerate()
                .filter(|(_, j)| j.managed_by_pool && j.status == "paused")
                .max_by(|(_, a), (_, b)| {
                    a.priority
                        .cmp(&b.priority)
                        .then_with(|| b.started_ms.cmp(&a.started_ms))
                })
                .map(|(i, _)| i)
            {
                let target = running[target_idx].clone();
                if let Err(e) = on_resume(&target) {
                    log::debug!("load guard could not resume {}: {e:#}", target.run_id);
                } else {
                    self.paused_runs.remove(&target.run_id);
                    running[target_idx].status = "running".to_owned();
                    self.recovery_streak = 0;
                    let msg = format!(
                        "Resumed pool job `{}` (run {}, owner {}) after {} recovered to {} MiB free RAM",
                        target.job, target.run_id, target.owner, self.node, free
                    );
                    self.last_action = Some(msg.clone());
                    self.last_action_ms = Some(now_ms());
                    self.record_event(
                        "info",
                        "job_resumed",
                        msg,
                        Some(target.job),
                        Some(target.owner),
                        persist_events,
                    );
                }
            }
        }

        let state = if acted_now || !self.paused_runs.is_empty() || should_act {
            GuardState::Acting
        } else if below_act {
            GuardState::Holding
        } else if below_warn {
            GuardState::Warning
        } else {
            GuardState::Ok
        };
        let holding_new_jobs = matches!(
            state,
            GuardState::Warning | GuardState::Holding | GuardState::Acting
        );

        if state != self.last_state {
            match state {
                GuardState::Warning | GuardState::Holding => {
                    let msg = format!(
                        "Low memory on {}: {} MiB free (warn < {} MiB); holding new pool jobs",
                        self.node, free, self.policy.warn_mib
                    );
                    self.last_action = Some(msg.clone());
                    self.last_action_ms = Some(now_ms());
                    self.record_event("warn", "low_memory", msg, None, None, persist_events);
                }
                GuardState::Ok if self.last_state != GuardState::Ok => {
                    let msg = format!(
                        "Memory recovered on {}: {} MiB free; accepting pool jobs",
                        self.node, free
                    );
                    self.record_event("info", "memory_recovered", msg, None, None, persist_events);
                }
                _ => {}
            }
            self.last_state = state;
        }

        let (reserved_ram_mib, unmaterialized_ram, reserved_vram_mib, gpu_exclusive_busy) =
            compute_reservations(&running, &waiting);
        let effective_ram_free_mib = ram_free_mib.map(|f| f.saturating_sub(unmaterialized_ram));
        let effective_vram_free_mib = gpu
            .vram_free_mib
            .map(|f| f.saturating_sub(reserved_vram_mib));

        GuardSnapshot {
            version: Some(crate::update::VERSION.to_owned()),
            pool_enabled: None,
            pool_generation: None,
            job_scope: None,
            node: self.node.clone(),
            os: std::env::consts::OS.to_owned(),
            cpu_count: std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(1),
            cpu_percent: None,
            updated_ms: now_ms(),
            state,
            holding_new_jobs,
            policy: self.policy.clone(),
            ram_total_mib,
            ram_free_mib,
            commit_total_mib: None,
            commit_free_mib: None,
            reserved_ram_mib,
            effective_ram_free_mib,
            gpu_name: gpu.name,
            vram_total_mib: gpu.vram_total_mib,
            vram_free_mib: gpu.vram_free_mib,
            reserved_vram_mib,
            effective_vram_free_mib,
            gpu_exclusive_busy,
            memory_pressure_full_avg10: pressure_full_avg10,
            heavy_lock_held,
            running,
            waiting,
            external_heavy,
            external_heavy_total_mib,
            last_action: self.last_action.clone(),
            last_action_ms: self.last_action_ms,
            recent_events: self.recent_events.iter().cloned().collect(),
        }
    }

    /// Runs one real tick against live OS telemetry and persists
    /// `guard-state.json` when anything meaningful changed.
    pub fn sample_and_enforce(&mut self) -> GuardSnapshot {
        let (ram_total_mib, real_free) = local_memory_mib();
        let ram_free_mib = env_u64("RL_GUARD_FAKE_FREE_MIB").or(real_free);
        let psi = read_memory_pressure_full_avg10();
        let heavy_lock_held = is_heavy_lock_busy();
        let procs = activity::process_snapshot();
        let live_pids: HashSet<u32> = procs.iter().map(|p| p.pid).collect();
        let (mut waiting, waiting_pids) =
            read_waiting_jobs(&live_pids, Some(&mut self.finished_runs));
        let (running, mut pool_pids) = read_active_jobs(&procs, &self.paused_runs, true);
        waiting.retain(|w| !running.iter().any(|j| j.run_id == w.run_id));
        pool_pids.extend(waiting_pids);
        let (external_heavy, _) = detect_external_heavy(&procs, &pool_pids, heavy_lock_held);

        let needs_gpu = running
            .iter()
            .any(|j| j.reserved_vram_mib > 0 || j.whole_gpu)
            || waiting
                .iter()
                .any(|j| j.reserved_vram_mib > 0 || j.whole_gpu);
        let gpu = match &self.gpu_cache {
            Some((at, sample)) if at.elapsed() < GPU_SAMPLE_EVERY && !needs_gpu => sample.clone(),
            Some((at, sample)) if at.elapsed() < Duration::from_secs(6) => sample.clone(),
            _ => {
                // Re-sample when GPU jobs exist, on first tick, or after the 30s
                // idle TTL expires on machines that have an NVIDIA GPU so VRAM
                // readings recover promptly once a render finishes.
                let had_gpu = self
                    .gpu_cache
                    .as_ref()
                    .is_some_and(|(_, s)| s.name.is_some());
                if needs_gpu || self.gpu_cache.is_none() || had_gpu {
                    let s = sample_nvidia_gpu();
                    self.gpu_cache = Some((Instant::now(), s.clone()));
                    s
                } else {
                    self.gpu_cache
                        .as_ref()
                        .map(|(_, s)| s.clone())
                        .unwrap_or_default()
                }
            }
        };

        let mut snapshot = self.evaluate_tick(
            ram_total_mib,
            ram_free_mib,
            psi,
            gpu,
            heavy_lock_held,
            running,
            waiting,
            external_heavy,
            true,
            |job| pause_pool_job(job.pid, job.pgid),
            |job| resume_pool_job(job.pid, job.pgid),
        );
        let (commit_total, commit_free) = local_commit_memory_mib();
        snapshot.commit_total_mib = commit_total;
        snapshot.commit_free_mib = commit_free;

        snapshot.cpu_percent = super::cpu::usage_percent();
        let summary = (
            snapshot.state,
            snapshot.holding_new_jobs,
            snapshot.running.len(),
            snapshot.waiting.len(),
            snapshot.external_heavy_total_mib / 128,
            snapshot.last_action_ms,
        );
        let should_write = self.last_written_summary.as_ref() != Some(&summary)
            || self
                .last_write_at
                .is_none_or(|at| at.elapsed() >= STATE_WRITE_IDLE_EVERY);
        if should_write {
            write_guard_state(&snapshot);
            self.last_written_summary = Some(summary);
            self.last_write_at = Some(Instant::now());
        }
        snapshot
    }

    /// Resumes any pool jobs currently paused by this guard monitor (called on
    /// host shutdown/restart so a host upgrade never leaves a pool job frozen).
    pub fn resume_all_paused(&mut self) {
        if self.paused_runs.is_empty() {
            return;
        }
        let procs = activity::process_snapshot();
        let (running, _) = read_active_jobs(&procs, &self.paused_runs, false);
        for job in running {
            if job.managed_by_pool && self.paused_runs.contains(&job.run_id) {
                let _ = resume_pool_job(job.pid, job.pgid);
            }
        }
        self.paused_runs.clear();
    }
}

fn write_guard_state(snapshot: &GuardSnapshot) {
    let Some(path) = guard_state_path() else {
        return;
    };
    let _ = crate::util::atomic_write(&path, |file| {
        serde_json::to_writer_pretty(file, snapshot)?;
        Ok(())
    });
}

fn append_guard_event(event: &GuardEvent) {
    let Some(path) = guard_events_path() else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if fs::metadata(&path).is_ok_and(|m| m.len() > MAX_EVENTS_LOG_BYTES) {
        let _ = fs::rename(&path, path.with_extension("jsonl.1"));
    }
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(&path)
        && let Ok(line) = serde_json::to_string(event)
    {
        let _ = writeln!(file, "{line}");
    }
}

/// Lightweight background task run inside `render-link guard`.
/// Uses 5s ticks when completely idle and 2s ticks when jobs are running or
/// memory is below the warn threshold.
pub async fn run_guard_loop(shutdown: Arc<Notify>) {
    run_guard_loop_with_cache(shutdown, None).await;
}

async fn run_guard_loop_with_cache(
    shutdown: Arc<Notify>,
    latest: Option<Arc<std::sync::RwLock<Option<GuardSnapshot>>>>,
) {
    let (ram_total, _) = local_memory_mib();
    let monitor = Arc::new(std::sync::Mutex::new(GuardMonitor::new(ram_total)));
    loop {
        let m = monitor.clone();
        let snap = tokio::task::spawn_blocking(move || m.lock().unwrap().sample_and_enforce())
            .await
            .ok();
        if let (Some(cache), Some(s)) = (&latest, &snap)
            && let Ok(mut guard) = cache.write()
        {
            *guard = Some(s.clone());
        }
        let wait = match snap {
            Some(s)
                if s.state != GuardState::Ok
                    || !s.running.is_empty()
                    || !s.waiting.is_empty()
                    || s.external_heavy_total_mib >= 1024 =>
            {
                ACTIVE_TICK
            }
            _ => IDLE_TICK,
        };
        tokio::select! {
            _ = shutdown.notified() => {
                let m = monitor.clone();
                let _ = tokio::task::spawn_blocking(move || m.lock().unwrap().resume_all_paused()).await;
                return;
            }
            _ = tokio::time::sleep(wait) => {}
        }
    }
}

fn overlay_live_participation(mut snapshot: GuardSnapshot) -> GuardSnapshot {
    snapshot.version = Some(crate::update::VERSION.to_owned());
    snapshot.cpu_percent = super::cpu::usage_percent().or(snapshot.cpu_percent);
    snapshot.pool_generation = super::participation::generation().ok();
    let enabled = snapshot.pool_generation.is_some();
    snapshot.pool_enabled = Some(enabled);
    snapshot.job_scope = Some(super::participation::job_scope());
    // Also signal a hold to clients predating pool_enabled. Never feed this
    // preference back into the memory monitor's pause/resume decisions.
    snapshot.holding_new_jobs |= !enabled;
    snapshot
}

/// Returns the local host's latest `GuardSnapshot`, reading the fresh
/// `guard-state.json` maintained by `host --managed` when recent (< 35 s) or
/// sampling live on demand when the host isn't running.
pub fn local_snapshot() -> GuardSnapshot {
    overlay_live_participation(load_snapshot(false))
}

/// A cached guard tick can predate the previous launch. Keep the monitor's
/// pressure hold, but read reservations and available RAM again under the
/// admission gate. Queued Python workers never consume a reservation.
pub(super) fn admission_snapshot() -> GuardSnapshot {
    let mut snap = load_snapshot(true);
    snap.job_scope = Some(super::participation::job_scope());
    snap
}

fn load_snapshot(admission: bool) -> GuardSnapshot {
    let mut cached = None;
    if env_u64("RL_GUARD_FAKE_FREE_MIB").is_none()
        && let Some(path) = guard_state_path()
        && let Ok(bytes) = fs::read(&path)
        && let Ok(mut snap) = serde_json::from_slice::<GuardSnapshot>(&bytes)
        && now_ms().saturating_sub(snap.updated_ms) <= STATE_FRESH_MS
    {
        if snap.cpu_count == 0 {
            snap.cpu_count = std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(1);
        }
        if !admission {
            return snap;
        }
        cached = Some(snap);
    }
    let (ram_total, real_free) = local_memory_mib();
    let ram_free_mib = env_u64("RL_GUARD_FAKE_FREE_MIB").or(real_free);
    let mut monitor = GuardMonitor::new(ram_total);
    let psi = read_memory_pressure_full_avg10();
    let heavy_lock_held = is_heavy_lock_busy();
    let procs = activity::process_snapshot();
    let live_pids: HashSet<u32> = procs.iter().map(|p| p.pid).collect();
    // A starter publishes active before removing waiting. Read in the
    // opposite order, then deduplicate, so we cannot miss the handoff.
    let mut finished = FinishedRuns::new();
    let (mut waiting, waiting_pids) =
        read_waiting_jobs(&live_pids, (!admission).then_some(&mut finished));
    let (running, mut pool_pids) = read_active_jobs(&procs, &HashSet::new(), false);
    waiting.retain(|w| !running.iter().any(|j| j.run_id == w.run_id));
    pool_pids.extend(waiting_pids);
    let (external_heavy, _) = detect_external_heavy(&procs, &pool_pids, heavy_lock_held);
    let gpu = match &cached {
        Some(s) => GpuSample {
            name: s.gpu_name.clone(),
            vram_free_mib: s.vram_free_mib,
            vram_total_mib: s.vram_total_mib,
        },
        None => sample_nvidia_gpu(),
    };
    let mut snapshot = monitor.evaluate_tick(
        ram_total,
        ram_free_mib,
        psi,
        gpu,
        heavy_lock_held,
        running,
        waiting,
        external_heavy,
        false,
        |_| Ok(()),
        |_| Ok(()),
    );
    snapshot.holding_new_jobs |= cached.is_some_and(|s| s.holding_new_jobs);
    let (commit_total, commit_free) = local_commit_memory_mib();
    snapshot.commit_total_mib = commit_total;
    snapshot.commit_free_mib = commit_free;
    snapshot
}

/// Runs the standalone Render Link load-guard loop together with a lightweight
/// read-only HTTP snapshot server (`GET /guard` -> `GuardSnapshot` JSON).
pub async fn run_daemon(port: u16) -> Result<()> {
    let update = crate::update::InstalledUpdate::new()?;
    let mut poll = tokio::time::interval(Duration::from_secs(5));
    let shutdown = Arc::new(Notify::new());
    let latest: Arc<std::sync::RwLock<Option<GuardSnapshot>>> =
        Arc::new(std::sync::RwLock::new(None));
    let guard_shutdown = shutdown.clone();
    let guard_task = tokio::spawn(run_guard_loop_with_cache(
        guard_shutdown,
        Some(latest.clone()),
    ));

    let listener = TcpListener::bind(("0.0.0.0", port))
        .await
        .with_context(|| format!("could not bind Render Link guard server on port {port}"))?;
    log::info!("Render Link load guard listening on 0.0.0.0:{port}");

    let membership = tokio::spawn(super::membership::monitor());
    let restart_gate = loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                log::info!("Shutting down Render Link load guard");
                break None;
            }
            _ = poll.tick() => {
                match update.ready() {
                    Ok(Some(gate)) => break Some(gate),
                    Ok(None) => {}
                    Err(e) => log::warn!("Guard restart deferred: {e:#}"),
                }
            }
            accepted = listener.accept() => {
                let Ok((mut stream, _addr)) = accepted else {
                    continue;
                };
                let latest = latest.clone();
                tokio::spawn(async move {
                    let mut req_buf = [0u8; 512];
                    let _ = tokio::time::timeout(
                        Duration::from_secs(2),
                        stream.read(&mut req_buf),
                    )
                    .await;
                    let req = String::from_utf8_lossy(&req_buf);
                    let first_line = req.lines().next().unwrap_or("");
                    let body = if first_line.starts_with("GET /guard") || first_line.starts_with("GET / ") {
                        let cached = if env_u64("RL_GUARD_FAKE_FREE_MIB").is_none() {
                            latest.read().ok().and_then(|g| g.clone())
                        } else {
                            None
                        };
                        let snap = match cached {
                            Some(s) => Some(overlay_live_participation(s)),
                            None => tokio::task::spawn_blocking(local_snapshot).await.ok(),
                        };
                        match snap.and_then(|s| serde_json::to_string(&s).ok()) {
                            Some(json) => Some((200, "OK", json)),
                            None => Some((500, "Internal Server Error", r#"{"error":"snapshot failed"}"#.to_owned())),
                        }
                    } else {
                        Some((404, "Not Found", r#"{"error":"not found"}"#.to_owned()))
                    };
                    if let Some((code, status, json)) = body {
                        let resp = format!(
                            "HTTP/1.1 {code} {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            json.len(),
                            json
                        );
                        let _ = stream.write_all(resp.as_bytes()).await;
                        let _ = stream.shutdown().await;
                    }
                });
            }
        }
    };

    membership.abort();
    shutdown.notify_one();
    let _ = guard_task.await;
    drop(listener);
    if let Some(_gate) = restart_gate {
        crate::update::restart(&update.exe, &["guard", "--port", &port.to_string()])?;
    }
    Ok(())
}

/// Queries a remote machine's Render Link guard HTTP endpoint (`GET /guard`)
/// for its live `GuardSnapshot`.
pub async fn fetch_remote_snapshot(device: &str, port: u16) -> Result<GuardSnapshot> {
    let host = super::resolve_device_address(device)
        .await
        .unwrap_or_else(|| device.to_owned());
    fetch_snapshot_at(&host, device, port).await
}

pub(crate) async fn fetch_snapshot_at(
    host: &str,
    device: &str,
    port: u16,
) -> Result<GuardSnapshot> {
    let addr = (host, port);
    let mut stream = tokio::time::timeout(Duration::from_millis(1500), TcpStream::connect(addr))
        .await
        .with_context(|| format!("timed out connecting to Render Link guard at {host}:{port}"))?
        .with_context(|| format!("could not connect to Render Link guard at {host}:{port}"))?;
    let req = format!("GET /guard HTTP/1.1\r\nHost: {device}\r\nConnection: close\r\n\r\n");
    tokio::time::timeout(Duration::from_secs(2), stream.write_all(req.as_bytes()))
        .await
        .context("timed out sending guard request")??;
    let mut raw = Vec::with_capacity(4096);
    tokio::time::timeout(
        Duration::from_secs(3),
        stream.take(4 * 1024 * 1024).read_to_end(&mut raw),
    )
    .await
    .context("timed out reading remote guard snapshot")??;
    let text = String::from_utf8_lossy(&raw);
    let (_, body) = text
        .split_once("\r\n\r\n")
        .or_else(|| text.split_once("\n\n"))
        .context("invalid HTTP response from remote guard server")?;
    serde_json::from_str::<GuardSnapshot>(body).context("invalid remote GuardSnapshot JSON")
}

/// Checks whether a node's configured `job_scope` permits running `req`.
/// Returns `Err` immediately when the node is in `simple_only` mode and the job
/// exceeds the quantified simple-job thresholds.
pub fn accepts_job_scope(
    node_name: &str,
    scope: super::participation::JobScope,
    req: &JobResources,
    is_unreal: bool,
) -> Result<(), String> {
    if scope.is_simple_only() {
        super::workloads::check_simple_job(
            req.reserve_ram_mib,
            req.reserve_vram_mib,
            req.whole_gpu,
            is_unreal,
        )
        .map_err(|why| format!("{node_name} only accepts simple jobs ({why})"))?;
    }
    Ok(())
}

/// Applies platform-specific environment defaults for local background pool jobs.
/// On macOS, ensures Homebrew/Blender paths are visible and caps common CPU thread
/// pools to efficiency/half cores unless overridden by the caller.
pub(super) fn apply_platform_job_env(
    cmd: &mut tokio::process::Command,
    explicit_env: &HashMap<String, String>,
) {
    #[cfg(target_os = "macos")]
    {
        let threads = crate::util::macos_background_threads().to_string();
        for key in [
            "OMP_NUM_THREADS",
            "OPENBLAS_NUM_THREADS",
            "MKL_NUM_THREADS",
            "NUMEXPR_NUM_THREADS",
            "RAYON_NUM_THREADS",
            "CARGO_BUILD_JOBS",
        ] {
            if !explicit_env.contains_key(key) && std::env::var_os(key).is_none() {
                cmd.env(key, &threads);
            }
        }
        if !explicit_env.contains_key("PATH") {
            let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
                .map(|p| std::env::split_paths(&p).collect())
                .unwrap_or_default();
            for extra in crate::util::MACOS_EXTRA_PATH_DIRS {
                let p = PathBuf::from(extra);
                if p.is_dir() && !dirs.iter().any(|d| d == &p) {
                    dirs.push(p);
                }
            }
            if let Ok(joined) = std::env::join_paths(dirs) {
                cmd.env("PATH", joined);
            }
        }
    }
    #[cfg(not(target_os = "macos"))]
    let _ = (cmd, explicit_env);
}

/// Evaluates whether a node's `GuardSnapshot` has enough effective headroom
/// (accounting for running + waiting reservations, job scope, and whole-GPU
/// exclusivity) to admit a job with `req`.
pub fn can_admit(snap: &GuardSnapshot, req: &JobResources, is_unreal: bool) -> Result<(), String> {
    if snap.pool_enabled == Some(false) {
        return Err(format!("{} is out of the compute pool", snap.node));
    }
    if let Some(scope) = snap.job_scope {
        accepts_job_scope(&snap.node, scope, req, is_unreal)?;
    }
    if snap.holding_new_jobs {
        return Err(format!(
            "{} load guard is {} ({} MiB free < {} MiB warn)",
            snap.node,
            snap.state.as_str(),
            snap.ram_free_mib.unwrap_or(0),
            snap.policy.warn_mib
        ));
    }
    let eff_ram = snap
        .effective_ram_free_mib
        .or(snap.ram_free_mib)
        .unwrap_or(0);
    let headroom = if matches!(snap.os.as_str(), "macos" | "darwin") {
        snap.policy.act_mib.max(3072)
    } else {
        snap.policy.act_mib
    };
    let needed_ram = if is_unreal {
        snap.policy
            .unreal_min_free_mib
            .max(headroom.saturating_add(req.reserve_ram_mib))
    } else {
        headroom.saturating_add(req.reserve_ram_mib)
    };
    if eff_ram < needed_ram {
        return Err(format!(
            "{} effective free RAM {} MiB (raw {:?} MiB, reserved {} MiB) < needed {} MiB",
            snap.node, eff_ram, snap.ram_free_mib, snap.reserved_ram_mib, needed_ram
        ));
    }
    if req.whole_gpu {
        let gpu_busy = snap.gpu_exclusive_busy
            || snap
                .running
                .iter()
                .any(|j| j.reserved_vram_mib > 0 || j.whole_gpu)
            || snap
                .waiting
                .iter()
                .any(|j| j.reason != LANE_QUEUE && (j.reserved_vram_mib > 0 || j.whole_gpu));
        if gpu_busy {
            return Err(format!(
                "{} GPU is busy (whole-GPU job cannot share the card with another GPU/render job)",
                snap.node
            ));
        }
    }
    if req.reserve_vram_mib > 0 {
        if snap.gpu_exclusive_busy {
            return Err(format!(
                "{} GPU is held exclusively by a whole-GPU job (e.g. Unreal)",
                snap.node
            ));
        }
        match snap.effective_vram_free_mib {
            Some(eff_vram) if eff_vram < req.reserve_vram_mib => {
                return Err(format!(
                    "{} effective free VRAM {} MiB < requested {} MiB",
                    snap.node, eff_vram, req.reserve_vram_mib
                ));
            }
            // Two jobs may share a card only when its memory can be measured.
            None if snap.reserved_vram_mib > 0 => {
                return Err(format!(
                    "{} cannot measure VRAM, so GPU jobs run one at a time there",
                    snap.node
                ));
            }
            _ => {}
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize)]
pub struct WatchAlert {
    pub triggered: bool,
    pub reason: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub event: Option<GuardEvent>,
    pub snapshots: Vec<GuardSnapshot>,
}

/// Blocks quietly until a load-guard alert happens on either this PC or any
/// enabled pool peer (low RAM warning/action, pool job paused, unlocked
/// external heavy jobs, or queue backlog >= 9), or until `timeout` expires.
/// Lets agents wait for alerts without writing a polling script.
pub async fn watch_alerts(cfg: &PoolConfig, timeout: Duration) -> WatchAlert {
    let deadline = Instant::now() + timeout;
    let started_ms = now_ms();
    let port = DEFAULT_GUARD_PORT;

    loop {
        let mut snapshots = vec![local_snapshot()];
        for worker in cfg
            .workers
            .iter()
            .filter(|w| w.enabled && !cfg.is_excluded(&w.name))
        {
            if let Ok(remote) = fetch_remote_snapshot(&worker.device, port).await {
                snapshots.push(remote);
            }
        }

        for snap in &snapshots {
            if let Some(ev) = snap
                .recent_events
                .iter()
                .rev()
                .find(|e| e.ts_ms >= started_ms && matches!(e.level.as_str(), "warn" | "act"))
            {
                return WatchAlert {
                    triggered: true,
                    reason: ev.message.clone(),
                    node: Some(snap.node.clone()),
                    event: Some(ev.clone()),
                    snapshots,
                };
            }
            if matches!(
                snap.state,
                GuardState::Warning | GuardState::Holding | GuardState::Acting
            ) {
                let reason = snap.last_action.clone().unwrap_or_else(|| {
                    format!(
                        "{} is in {} state ({:?} MiB free RAM)",
                        snap.node,
                        snap.state.as_str(),
                        snap.ram_free_mib
                    )
                });
                return WatchAlert {
                    triggered: true,
                    reason,
                    node: Some(snap.node.clone()),
                    event: None,
                    snapshots,
                };
            }
            let unlocked_mib: u64 = snap
                .external_heavy
                .iter()
                .filter(|g| g.outside_lock)
                .map(|g| g.rss_mib)
                .sum();
            if unlocked_mib >= snap.policy.external_warn_mib {
                return WatchAlert {
                    triggered: true,
                    reason: format!(
                        "Unlocked heavy processes outside heavy.lock on {}: {} MiB",
                        snap.node, unlocked_mib
                    ),
                    node: Some(snap.node.clone()),
                    event: None,
                    snapshots,
                };
            }
            if snap.waiting.len() >= ROOM_QUEUE_BACKLOG_WARN {
                return WatchAlert {
                    triggered: true,
                    reason: format!(
                        "Queue backlog on {}: {} waiting jobs",
                        snap.node,
                        snap.waiting.len()
                    ),
                    node: Some(snap.node.clone()),
                    event: None,
                    snapshots,
                };
            }
        }

        if Instant::now() >= deadline {
            return WatchAlert {
                triggered: false,
                reason: "timeout".to_owned(),
                node: None,
                event: None,
                snapshots,
            };
        }
        let sleep =
            (deadline.saturating_duration_since(Instant::now())).min(Duration::from_secs(3));
        tokio::time::sleep(sleep).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_job(
        run_id: &str,
        job: &str,
        owner: &str,
        priority: u8,
        rss_mib: u64,
        reserved_ram_mib: u64,
        managed_by_pool: bool,
    ) -> ManagedJobInfo {
        ManagedJobInfo {
            submitted_by: None,
            run_id: run_id.to_owned(),
            job: job.to_owned(),
            owner: owner.to_owned(),
            priority,
            kind: "compute".to_owned(),
            lane: "local".to_owned(),
            status: "running".to_owned(),
            pid: 1000,
            pgid: 1000,
            rss_mib,
            reserved_ram_mib,
            reserved_vram_mib: 0,
            memory_limit_mib: Some(4096),
            managed_by_pool,
            whole_gpu: false,
            started_ms: Some(1_700_000_000_000),
        }
    }

    #[test]
    fn reservations_count_unmaterialized_running_and_waiting_jobs() {
        // Two jobs just started: reserved 2048 MiB each, only 200 MiB RSS so far.
        // Plus one waiting job reserving 1500 MiB.
        let running = vec![
            sample_job("r1", "py-check-1", "thread-a", 50, 200, 2048, true),
            sample_job("r2", "py-check-2", "thread-b", 50, 200, 2048, true),
        ];
        let waiting = vec![WaitingJobInfo {
            submitted_by: None,
            run_id: "w1".into(),
            job: "py-check-3".into(),
            owner: "thread-c".into(),
            priority: 50,
            kind: "compute".into(),
            lane: String::new(),
            reserved_ram_mib: 1500,
            reserved_vram_mib: 0,
            whole_gpu: false,
            reason: "waiting for RAM".into(),
            queued_ms: 1,
        }];
        let (reserved, unmat, vram, excl) = compute_reservations(&running, &waiting);
        assert_eq!(reserved, 2048 + 2048 + 1500);
        assert_eq!(unmat, (2048 - 200) + (2048 - 200) + 1500);
        assert_eq!(vram, 0);
        assert!(!excl);

        // Even with 6500 MiB raw free RAM, effective free RAM is only 1304 MiB,
        // so admitting another 1024 MiB job is refused!
        let mut monitor =
            GuardMonitor::with_policy("ubuntu", GuardPolicy::for_machine(Some(16384)));
        let snap = monitor.evaluate_tick(
            Some(16384),
            Some(6500),
            Some(0.0),
            GpuSample::default(),
            true,
            running,
            waiting,
            Vec::new(),
            false,
            |_| Ok(()),
            |_| Ok(()),
        );
        assert_eq!(snap.effective_ram_free_mib, Some(6500 - unmat));
        let req = JobResources::defaults_for(
            "compute",
            &["python3".into()],
            Some(16384),
            Some(1024),
            None,
            None,
            None,
            Some("thread-d"),
            false,
        );
        assert!(can_admit(&snap, &req, false).is_err());
    }

    #[test]
    fn lane_queued_waiting_jobs_do_not_inflate_active_reservations() {
        let mut r1 = sample_job("r1", "bake-a", "render-offload", 50, 1800, 2560, true);
        r1.reserved_vram_mib = 3500;
        let running = vec![r1];
        let waiting = vec![
            WaitingJobInfo {
                submitted_by: None,
                run_id: "q1".into(),
                job: "rebels-game-C".into(),
                owner: "render-offload".into(),
                priority: 50,
                kind: "render".into(),
                lane: "gpu".into(),
                reserved_ram_mib: 2560,
                reserved_vram_mib: 3500,
                whole_gpu: false,
                reason: "queued for worker lane".into(),
                queued_ms: 1,
            },
            WaitingJobInfo {
                submitted_by: None,
                run_id: "q2".into(),
                job: "unreal".into(),
                owner: "render-offload".into(),
                priority: 50,
                kind: "unreal".into(),
                lane: "gpu".into(),
                reserved_ram_mib: 6144,
                reserved_vram_mib: 7500,
                whole_gpu: true,
                reason: "queued for worker lane".into(),
                queued_ms: 2,
            },
        ];
        let (reserved, unmat, vram, excl) = compute_reservations(&running, &waiting);
        assert_eq!(reserved, 2560);
        assert_eq!(unmat, 2560 - 1800);
        assert_eq!(vram, 3500);
        assert!(!excl);
    }

    #[test]
    fn lane_locks_share_only_compatible_worker_slots() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let heavy = dir.path().join("heavy.lock");
        let mut cpu = JobResources::defaults_for(
            "build",
            &[],
            Some(32768),
            None,
            None,
            None,
            None,
            None,
            false,
        );
        let mut gpu = cpu.clone();
        gpu.reserve_vram_mib = 3400;
        let acquire = |mode, res: &JobResources, split| {
            LocalLane::resolve(mode, res, split).try_acquire(&heavy, res)
        };
        // A child that another test starts holds a copy of every open lock
        // until it execs, so a lock released a moment ago can still look taken.
        fn eventually<T>(mut attempt: impl FnMut() -> Result<Option<T>>) -> Result<T> {
            for _ in 0..400 {
                if let Some(got) = attempt()? {
                    return Ok(got);
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            anyhow::bail!("the lock stayed taken")
        }
        let heavy_is_free = || Ok((!super::super::is_lock_file_busy(&heavy)).then_some(()));
        // macOS and an explicit shared path serialize both types.
        let single = acquire(LockMode::Auto, &gpu, false)?.unwrap();
        assert!(acquire(LockMode::Cpu, &cpu, false)?.is_none());
        assert!(acquire(LockMode::None, &cpu, false)?.is_some());
        drop(single);
        eventually(heavy_is_free)?;

        let capture = acquire(LockMode::Auto, &gpu, true)?.unwrap();
        // A second render takes the other slot. A third job of either type waits.
        let render = acquire(LockMode::Gpu, &gpu, true)?.unwrap();
        assert!(acquire(LockMode::Gpu, &gpu, true)?.is_none());
        assert!(acquire(LockMode::Auto, &cpu, true)?.is_none());
        drop(render);
        let build = eventually(|| acquire(LockMode::Auto, &cpu, true))?;
        assert!(acquire(LockMode::Cpu, &cpu, true)?.is_none());
        assert!(acquire(LockMode::Gpu, &gpu, true)?.is_none());
        let second = File::options()
            .read(true)
            .write(true)
            .open(dir.path().join("heavy-1.lock"))?;
        assert!(matches!(
            second.try_lock(),
            Err(fs::TryLockError::WouldBlock)
        ));
        drop(build);
        // A Python render in slot 1 stops a third job and a whole-GPU job.
        eventually(|| Ok(second.try_lock().ok()))?;
        assert!(acquire(LockMode::Cpu, &cpu, true)?.is_none());
        drop(capture);
        gpu.whole_gpu = true;
        assert!(acquire(LockMode::Gpu, &gpu, true)?.is_none());
        eventually(heavy_is_free)?;
        drop(second);

        cpu.reserve_vram_mib = 64;
        let import = eventually(|| acquire(LockMode::Cpu, &cpu, true))?;
        assert!(acquire(LockMode::Cpu, &gpu, true)?.is_none());
        gpu.whole_gpu = false;
        eventually(|| acquire(LockMode::Gpu, &gpu, true))?;
        drop(import);
        Ok(())
    }

    #[test]
    fn native_queue_orders_live_peers_only_within_the_same_lane() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut ticket = WaitingReservation {
            retry_after_ms: 0,
            run_id: "build".into(),
            job: "build".into(),
            owner: "test".into(),
            kind: "build".into(),
            lane: "cpu".into(),
            priority: 50,
            queued_ms: 10,
            pid: std::process::id(),
            reason: LANE_QUEUE.into(),
            reserved_ram_mib: 1024,
            reserved_vram_mib: 0,
            whole_gpu: false,
        };
        let mut other = ticket.clone();
        other.run_id = "earlier".into();
        other.queued_ms = 5;
        fs::write(dir.path().join("other.json"), serde_json::to_vec(&other)?)?;
        assert!(ticket.has_predecessor(dir.path()));
        ticket.priority = 80;
        assert!(!ticket.has_predecessor(dir.path()));
        ticket.queued_ms = 1;
        ticket.priority = 40;
        assert!(ticket.has_predecessor(dir.path()));
        ticket.lane = "gpu".into();
        assert!(!ticket.has_predecessor(dir.path()));
        Ok(())
    }

    #[test]
    fn whole_gpu_ignores_only_queued_work_and_respects_admitted_imports() {
        let mut monitor = GuardMonitor::new(Some(16384));
        let mut import = WaitingJobInfo {
            submitted_by: None,
            run_id: "import".into(),
            job: "import".into(),
            owner: "test".into(),
            kind: "build".into(),
            lane: "cpu".into(),
            priority: 50,
            queued_ms: 10,
            reason: LANE_QUEUE.into(),
            reserved_ram_mib: 5000,
            reserved_vram_mib: 64,
            whole_gpu: false,
        };
        let gpu = GpuSample {
            name: None,
            vram_free_mib: Some(4000),
            vram_total_mib: Some(8151),
        };
        let mut snapshot = |job| {
            monitor.evaluate_tick(
                Some(16384),
                Some(11500),
                None,
                gpu.clone(),
                true,
                vec![],
                vec![job],
                vec![],
                false,
                |_| Ok(()),
                |_| Ok(()),
            )
        };
        let mut req = JobResources::defaults_for(
            "render",
            &[],
            Some(16384),
            None,
            Some(4000),
            None,
            None,
            None,
            true,
        );
        assert!(can_admit(&snapshot(import.clone()), &req, false).is_ok());
        import.reason = "starting local job".into();
        let snap = snapshot(import);
        assert!(
            can_admit(&snap, &req, false)
                .unwrap_err()
                .contains("whole-GPU")
        );
        req.whole_gpu = false;
        assert!(can_admit(&snap, &req, false).unwrap_err().contains("VRAM"));
        req.reserve_vram_mib = 3900;
        assert!(can_admit(&snap, &req, false).is_ok());
    }

    #[test]
    fn a_small_machine_runs_two_renders_when_both_fit_and_the_card_is_measured() {
        // The 16 GB Ubuntu worker with one render running: 11.6 GB available.
        let policy = GuardPolicy::for_machine(Some(15908));
        let mut running = sample_job("first", "stills", "trailer", 5, 587, 4600, true);
        running.reserved_vram_mib = 3900;
        let req = JobResources::defaults_for(
            "render",
            &[],
            Some(15908),
            Some(4600),
            Some(3900),
            None,
            None,
            None,
            false,
        );
        let snapshot = |free, gpu| {
            let mut snap = GuardMonitor::with_policy("ubuntu", policy.clone()).evaluate_tick(
                Some(15908),
                Some(free),
                None,
                gpu,
                true,
                vec![running.clone()],
                vec![],
                vec![],
                false,
                |_| Ok(()),
                |_| Ok(()),
            );
            // A Mac keeps more memory back, whichever computer runs this test.
            snap.os = "linux".into();
            snap
        };
        let card = GpuSample {
            name: None,
            vram_free_mib: Some(11635),
            vram_total_mib: Some(12288),
        };
        assert!(can_admit(&snapshot(11620, card.clone()), &req, false).is_ok());
        // The first render has not grown into its reservation yet.
        assert!(
            can_admit(&snapshot(9000, card), &req, false)
                .unwrap_err()
                .contains("effective free RAM")
        );
        assert!(
            can_admit(&snapshot(11620, GpuSample::default()), &req, false)
                .unwrap_err()
                .contains("cannot measure VRAM")
        );
    }

    #[test]
    fn guard_warns_holds_pauses_lowest_priority_and_resumes_with_hysteresis() {
        let policy = GuardPolicy::for_machine(Some(16384));
        let mut monitor = GuardMonitor::with_policy("ubuntu", policy);
        let low = sample_job("run-low", "sweep-low", "weapons", 20, 800, 1024, true);
        let high = sample_job("run-high", "bake-high", "shrike", 80, 1200, 2048, true);
        let external = sample_job("ext-ue", "UnrealEditor", "user", 10, 5000, 6144, false);
        let mut paused: Vec<String> = Vec::new();
        let mut resumed: Vec<String> = Vec::new();

        // Tick 1: below warn (2500 MiB) -> Warning + holding_new_jobs, nothing paused yet.
        let s1 = monitor.evaluate_tick(
            Some(16384),
            Some(2500),
            Some(0.0),
            GpuSample::default(),
            true,
            vec![low.clone(), high.clone(), external.clone()],
            Vec::new(),
            Vec::new(),
            false,
            |j| {
                paused.push(j.run_id.clone());
                Ok(())
            },
            |j| {
                resumed.push(j.run_id.clone());
                Ok(())
            },
        );
        assert_eq!(s1.state, GuardState::Warning);
        assert!(s1.holding_new_jobs);
        assert!(paused.is_empty());

        // Tick 2: first tick below act (1400 MiB) -> Holding (waits 2 ticks to avoid spikes).
        let s2 = monitor.evaluate_tick(
            Some(16384),
            Some(1400),
            Some(0.0),
            GpuSample::default(),
            true,
            vec![low.clone(), high.clone(), external.clone()],
            Vec::new(),
            Vec::new(),
            false,
            |j| {
                paused.push(j.run_id.clone());
                Ok(())
            },
            |j| {
                resumed.push(j.run_id.clone());
                Ok(())
            },
        );
        assert_eq!(s2.state, GuardState::Holding);
        assert!(paused.is_empty());

        // Tick 3: sustained below act (1350 MiB) -> pauses lowest-priority pool job (`run-low`),
        // NEVER touches `ext-ue` even though its priority is lower!
        let s3 = monitor.evaluate_tick(
            Some(16384),
            Some(1350),
            Some(0.0),
            GpuSample::default(),
            true,
            vec![low.clone(), high.clone(), external.clone()],
            Vec::new(),
            Vec::new(),
            false,
            |j| {
                paused.push(j.run_id.clone());
                Ok(())
            },
            |j| {
                resumed.push(j.run_id.clone());
                Ok(())
            },
        );
        assert_eq!(s3.state, GuardState::Acting);
        assert_eq!(paused, vec!["run-low"]);
        assert!(
            s3.last_action
                .as_deref()
                .is_some_and(|a| a.contains("sweep-low") && a.contains("weapons"))
        );

        let recovered_mib = monitor.policy.resume_mib + 128;

        // Tick 4: recovered above resume_mib (1st recovery tick -> wait for hysteresis).
        let _ = monitor.evaluate_tick(
            Some(16384),
            Some(recovered_mib),
            Some(0.0),
            GpuSample::default(),
            true,
            vec![low.clone(), high.clone(), external.clone()],
            Vec::new(),
            Vec::new(),
            false,
            |_| Ok(()),
            |j| {
                resumed.push(j.run_id.clone());
                Ok(())
            },
        );
        assert!(resumed.is_empty());

        // Tick 5: still above resume_mib (2nd recovery tick -> resumes `run-low`).
        let s5 = monitor.evaluate_tick(
            Some(16384),
            Some(recovered_mib),
            Some(0.0),
            GpuSample::default(),
            true,
            vec![low, high, external],
            Vec::new(),
            Vec::new(),
            false,
            |_| Ok(()),
            |j| {
                resumed.push(j.run_id.clone());
                Ok(())
            },
        );
        assert_eq!(resumed, vec!["run-low"]);
        assert_eq!(s5.state, GuardState::Ok);
        assert!(!s5.holding_new_jobs);
    }

    #[test]
    fn unreal_whole_gpu_blocks_concurrent_blender_on_room_pc() {
        let policy = GuardPolicy::for_machine(Some(32_768));
        let mut monitor = GuardMonitor::with_policy("room-pc", policy);
        let mut ue_job = sample_job("ue-1", "ue-cook", "gameplay", 70, 3000, 6144, true);
        ue_job.kind = "unreal".into();
        ue_job.whole_gpu = true;
        ue_job.reserved_vram_mib = 7500;
        let snap = monitor.evaluate_tick(
            Some(32_768),
            Some(20_000),
            None,
            GpuSample {
                name: Some("RTX 5060 Ti".into()),
                vram_free_mib: Some(6000),
                vram_total_mib: Some(8151),
            },
            true,
            vec![ue_job],
            Vec::new(),
            Vec::new(),
            false,
            |_| Ok(()),
            |_| Ok(()),
        );
        assert!(snap.gpu_exclusive_busy);
        let blender_req = JobResources::defaults_for(
            "render",
            &["blender".into()],
            Some(32_768),
            None,
            None,
            None,
            None,
            Some("weapons"),
            false,
        );
        let err = can_admit(&snap, &blender_req, false).unwrap_err();
        assert!(err.contains("exclusively"), "{err}");

        // Without whole_gpu, Unreal does not block another GPU job when VRAM allows.
        let ue_default = JobResources::defaults_for(
            "unreal",
            &["ue.sh".into()],
            Some(32_768),
            None,
            None,
            None,
            None,
            Some("gameplay"),
            false,
        );
        assert!(!ue_default.whole_gpu);
        let ue_excl = JobResources::defaults_for(
            "unreal",
            &["ue.sh".into()],
            Some(32_768),
            None,
            None,
            None,
            None,
            Some("gameplay"),
            true,
        );
        assert!(ue_excl.whole_gpu);
    }

    #[test]
    fn external_heavy_groups_workers_and_ignores_pool_pids() {
        let procs = vec![
            ProcessInfo {
                pid: 100,
                ppid: 1,
                pgid: 100,
                name: "python3".into(),
                rss_bytes: 700 << 20,
                cmdline: "python3 check1.py".into(),
            },
            ProcessInfo {
                pid: 101,
                ppid: 1,
                pgid: 101,
                name: "python3".into(),
                rss_bytes: 900 << 20,
                cmdline: "python3 check2.py".into(),
            },
            ProcessInfo {
                pid: 200,
                ppid: 1,
                pgid: 200,
                name: "python3".into(),
                rss_bytes: 1200 << 20,
                cmdline: "python3 pool_job.py".into(),
            },
        ];
        let pool_pids: HashSet<u32> = [200].into_iter().collect();
        let (groups, total) = detect_external_heavy(&procs, &pool_pids, false);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].group, "python");
        assert_eq!(groups[0].process_count, 2);
        assert_eq!(groups[0].rss_mib, 1600);
        assert!(groups[0].outside_lock);
        assert_eq!(total, 1600);
    }

    fn write_run(dir: &Path, name: &str, status: &str) -> PathBuf {
        let path = dir.join(name);
        fs::write(
            &path,
            format!(r#"{{"run_id":"{name}","job":"j","status":"{status}"}}"#),
        )
        .unwrap();
        path
    }

    fn queued_ids(dir: &Path, finished: &mut FinishedRuns) -> Vec<String> {
        read_queued_runs(dir, finished)
            .into_iter()
            .map(|run| run.run_id)
            .collect()
    }

    #[test]
    fn unchanged_finished_run_is_not_read_again() {
        let dir = tempfile::tempdir().unwrap();
        let mut finished = FinishedRuns::new();
        let path = write_run(dir.path(), "a.json", "failed");
        assert!(queued_ids(dir.path(), &mut finished).is_empty());

        // Same size and mtime but now queued: only a read could tell.
        let mtime = fs::metadata(&path).unwrap().modified().unwrap();
        write_run(dir.path(), "a.json", "queued");
        File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
        assert!(queued_ids(dir.path(), &mut finished).is_empty());
        assert_eq!(
            queued_ids(dir.path(), &mut FinishedRuns::new()),
            ["a.json"],
            "an empty cache reads every file"
        );
    }

    #[test]
    fn finished_run_queued_again_is_seen() {
        let dir = tempfile::tempdir().unwrap();
        let mut finished = FinishedRuns::new();
        let path = write_run(dir.path(), "a.json", "failed");
        assert!(queued_ids(dir.path(), &mut finished).is_empty());

        // Same size, so only the mtime differs. Set it, as a coarse file
        // system clock could give both writes the same one.
        let mtime = fs::metadata(&path).unwrap().modified().unwrap();
        write_run(dir.path(), "a.json", "queued");
        File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(mtime + Duration::from_secs(2))
            .unwrap();
        assert_eq!(queued_ids(dir.path(), &mut finished), ["a.json"]);
        assert!(finished.is_empty());
    }

    #[test]
    fn only_finished_statuses_are_remembered() {
        let dir = tempfile::tempdir().unwrap();
        let mut finished = FinishedRuns::new();
        for status in [
            "done",
            "failed",
            "canceled",
            "timed_out",
            "queued",
            "running",
            "",
            "unknown",
        ] {
            write_run(dir.path(), &format!("s-{status}.json"), status);
        }
        assert_eq!(queued_ids(dir.path(), &mut finished), ["s-queued.json"]);
        let mut names: Vec<_> = finished.keys().filter_map(|name| name.to_str()).collect();
        names.sort_unstable();
        assert_eq!(
            names,
            [
                "s-canceled.json",
                "s-done.json",
                "s-failed.json",
                "s-timed_out.json"
            ]
        );
    }

    #[test]
    fn half_written_run_is_retried() {
        let dir = tempfile::tempdir().unwrap();
        let mut finished = FinishedRuns::new();
        fs::write(
            dir.path().join("a.json"),
            r#"{"run_id":"a","status":"done""#,
        )
        .unwrap();
        assert!(queued_ids(dir.path(), &mut finished).is_empty());
        assert!(finished.is_empty());

        write_run(dir.path(), "a.json", "queued");
        assert_eq!(queued_ids(dir.path(), &mut finished), ["a.json"]);
    }

    #[test]
    fn deleted_run_leaves_the_cache() {
        let dir = tempfile::tempdir().unwrap();
        let mut finished = FinishedRuns::new();
        let path = write_run(dir.path(), "a.json", "done");
        write_run(dir.path(), "b.json", "done");
        queued_ids(dir.path(), &mut finished);
        assert_eq!(finished.len(), 2);

        fs::remove_file(path).unwrap();
        queued_ids(dir.path(), &mut finished);
        assert_eq!(finished.keys().collect::<Vec<_>>(), ["b.json"]);
    }

    #[cfg(unix)]
    #[test]
    fn pause_and_resume_pool_job_stops_and_resumes_child_safely() {
        use std::io::{BufRead, BufReader};
        use std::os::unix::process::CommandExt;
        use std::process::Stdio;

        let mut cmd = std::process::Command::new("/bin/sh");
        cmd.args(["-c", "echo ready; exec sleep 5"])
            .stdout(Stdio::piped());
        // SAFETY: setpgid(0, 0) is async-signal-safe in pre_exec.
        unsafe {
            cmd.pre_exec(|| {
                libc::setpgid(0, 0);
                Ok(())
            });
        }
        let mut child = cmd.spawn().expect("spawn sh");
        // Wait until the child has completed exec (closing O_CLOEXEC fds from
        // concurrent tests) before sending SIGSTOP.
        let mut line = String::new();
        let stdout = child.stdout.take().expect("piped stdout");
        BufReader::new(stdout).read_line(&mut line).expect("ready");
        assert_eq!(line.trim(), "ready");
        let pid = child.id();
        pause_pool_job(pid, pid).expect("SIGSTOP");
        resume_pool_job(pid, pid).expect("SIGCONT");
        let _ = child.kill();
        let _ = child.wait();
    }

    #[test]
    fn simple_only_guard_admits_simple_jobs_and_rejects_heavy_jobs() {
        let mut monitor =
            GuardMonitor::with_policy("macbook", GuardPolicy::for_machine(Some(16384)));
        let mut snap = monitor.evaluate_tick(
            Some(16384),
            Some(10_000),
            Some(0.0),
            GpuSample::default(),
            false,
            Vec::new(),
            Vec::new(),
            Vec::new(),
            false,
            |_| Ok(()),
            |_| Ok(()),
        );
        snap.pool_enabled = Some(true);
        snap.job_scope = Some(super::super::participation::JobScope::SimpleOnly);

        let simple = JobResources::defaults_for(
            "encode",
            &["ffmpeg".into()],
            Some(16384),
            None,
            None,
            None,
            None,
            None,
            false,
        );
        assert!(can_admit(&snap, &simple, false).is_ok());

        let heavy_render = JobResources::defaults_for(
            "render",
            &["blender".into()],
            Some(16384),
            None,
            None,
            None,
            None,
            None,
            false,
        );
        let err = can_admit(&snap, &heavy_render, false).unwrap_err();
        assert!(err.contains("only accepts simple jobs"), "{err}");

        let light_preview = JobResources::defaults_for(
            "render",
            &["blender".into()],
            Some(16384),
            Some(1536),
            Some(1024),
            None,
            None,
            None,
            false,
        );
        assert!(can_admit(&snap, &light_preview, false).is_ok());

        let unreal = JobResources::defaults_for(
            "compute",
            &["UnrealEditor".into(), "Game.uproject".into()],
            Some(16384),
            Some(1024),
            Some(0),
            None,
            None,
            None,
            false,
        );
        assert!(can_admit(&snap, &unreal, true).is_err());
    }
}
