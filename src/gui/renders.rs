//! Render Link's main dashboard: compute pool jobs (running, queued, recent),
//! load-guard status across every pool computer, detected host render/encode/
//! build/compute processes, and a lightweight browser for rendered objects
//! (images, 3D models, videos, and audio).
//!
//! Designed for minimal resource usage:
//! - Fast polls use Render Link's HTTP guard endpoint + local disk reads
//!   (no periodic SSH subprocesses) and pause whenever the window is
//!   unfocused/minimized.
//! - Remote worker job history (`render-link pool jobs`) runs only on startup,
//!   manual Refresh, or when live guard run IDs change (debounced).
//! - Thumbnails decode lazily one at a time on a background thread at most
//!   160×100 px (<= 12 textures in GPU memory, files > 32 MiB skipped).

mod dashboard;
mod frames;
mod timeline;
mod workspace;

use dashboard::{Page, Preferences};

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use eframe::egui::{
    self, Align2, Color32, CornerRadius, CursorIcon, Rect, RichText, Sense, Stroke, StrokeKind,
    TextureHandle, TextureOptions, Ui, pos2, vec2,
};

use super::task::{BgTask, PollState};
use super::widgets::{self, Button, Icon, Kind, Spinner};
use super::{Gui, theme};
use crate::pool::PoolConfig;
use crate::pool::guard::{self, GuardSnapshot, GuardState};
use crate::pool::jobs::{self, CancelReport, JobsReport, LogsReport};
use crate::util::open_in_file_manager;

/// Maximum number of image records indexed separately from the object gallery.
const MAX_FRAMES: usize = 512;
/// Minimum interval between automatic Tailscale peer discovery refreshes.
const TAILSCALE_DISCOVERY_TTL: Duration = Duration::from_secs(30);
/// Minimum interval between automatic remote SSH `list_jobs` refreshes when
/// live guard run IDs change.
const REMOTE_AUTO_DEBOUNCE: Duration = Duration::from_secs(10);
/// Maximum number of recent pool jobs requested.
const JOB_LIMIT: usize = 30;
/// Maximum number of rendered objects tracked in the view.
const MAX_OBJECTS: usize = 24;
/// Maximum job folders scanned under `~/<staging_root>/` for rendered objects.
const MAX_SCAN_DIRS: usize = 40;
/// Maximum number of decoded thumbnail textures kept in GPU memory at once.
const MAX_THUMBS: usize = 12;
/// Maximum thumbnail dimensions in pixels (kept small to cap VRAM/RAM < 1 MiB).
const THUMB_MAX_W: u32 = 160;
const THUMB_MAX_H: u32 = 100;
/// Skip thumbnail decoding for source images larger than 32 MiB.
const MAX_DECODE_BYTES: u64 = 32 * 1024 * 1024;
/// Reject huge images before full decode allocation.
const MAX_DECODE_DIM: u32 = 16_384;
/// Maximum cached log tails kept in memory.
const MAX_CACHED_LOGS: usize = 8;
/// Number of log lines fetched when opening a job's logs.
const LOG_TAIL_LINES: usize = 80;
const ROW: f32 = 30.0;

#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
enum Filter {
    #[default]
    All,
    Active,
    Recent,
    Objects,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum ObjectCategory {
    Image,
    Model3D,
    Video,
    Audio,
}

impl ObjectCategory {
    fn badge(self) -> &'static str {
        match self {
            Self::Image => "IMG",
            Self::Model3D => "3D",
            Self::Video => "VIDEO",
            Self::Audio => "AUDIO",
        }
    }

    fn colors(self) -> (Color32, Color32) {
        match self {
            Self::Image => (theme::ACCENT, theme::ACCENT_SOFT),
            Self::Model3D => (theme::GREEN, theme::GREEN_SOFT),
            Self::Video => (theme::AMBER, theme::AMBER_SOFT),
            Self::Audio => (theme::TEXT, theme::RAISED),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct RenderedObject {
    pub(super) path: PathBuf,
    pub(super) name: String,
    pub(super) ext: String,
    pub(super) category: ObjectCategory,
    pub(super) job: String,
    pub(super) computer: String,
    pub(super) size_bytes: u64,
    pub(super) modified_ms: u64,
}

impl RenderedObject {
    fn supports_thumbnail(&self) -> bool {
        matches!(self.ext.as_str(), "png" | "jpg" | "jpeg")
    }
}

/// Unified pool job row combining live `GuardSnapshot` data and `JobRecord` history.
#[derive(Clone, Debug)]
struct PoolJobItem {
    run_id: String,
    label: String,
    computer: String,
    status: String,
    kind: String,
    lane: String,
    owner: String,
    priority: Option<u8>,
    pid: Option<u32>,
    exit_code: Option<i32>,
    rss_mib: Option<u64>,
    reserved_ram_mib: Option<u64>,
    reserved_vram_mib: Option<u64>,
    whole_gpu: bool,
    reason: Option<String>,
    queued_ms: Option<u64>,
    started_ms: Option<u64>,
    finished_ms: Option<u64>,
    cmd: Option<String>,
    error: Option<String>,
    out_dir: Option<String>,
    out_files: Vec<String>,
    cancelable: bool,
}

impl PoolJobItem {
    fn is_active(&self) -> bool {
        matches!(
            self.status.as_str(),
            "running" | "paused" | "queued" | "waiting"
        )
    }

    fn sort_time_ms(&self) -> u64 {
        self.started_ms
            .or(self.queued_ms)
            .or(self.finished_ms)
            .unwrap_or(0)
    }
}

/// Active render, encode, build, or heavy compute process detected outside the
/// pool queue (report-only).
#[derive(Clone, Debug)]
struct DetectedProcessItem {
    computer: String,
    name: String,
    kind: String,
    detail: String,
    memory_bytes: u64,
    outside_lock: bool,
    hover: String,
}

struct FastSnapshot {
    peers: Vec<dashboard::Peer>,
    discovered_devices: Option<Vec<crate::transport::PeerDevice>>,
    latest_join: Option<crate::pool::membership::Join>,
    config_error: Option<String>,
    guards: HashMap<String, GuardSnapshot>,
    local_jobs: JobsReport,
    objects: Vec<RenderedObject>,
    staging_root: String,
    remote_worker_count: usize,
}

enum ThumbState {
    Ready {
        texture: TextureHandle,
        size: [usize; 2],
        touched: u64,
    },
    Skipped(&'static str),
    Failed,
}

enum ThumbDecodeResult {
    Decoded {
        rgba: Vec<u8>,
        width: usize,
        height: usize,
    },
    Skipped(&'static str),
    Failed,
}

#[derive(Default)]
struct ThumbCache {
    entries: HashMap<PathBuf, ThumbState>,
    in_flight: Option<PathBuf>,
    job: BgTask<(PathBuf, ThumbDecodeResult)>,
    tick: u64,
}

impl ThumbCache {
    fn poll(&mut self, ctx: &egui::Context) {
        if let PollState::Ready((path, result)) = self.job.poll_state() {
            self.in_flight = None;
            self.tick = self.tick.saturating_add(1);
            let state = match result {
                ThumbDecodeResult::Decoded {
                    rgba,
                    width,
                    height,
                } => {
                    let image = egui::ColorImage::from_rgba_unmultiplied([width, height], &rgba);
                    let tex_name = format!("render-thumb:{}", path.display());
                    let texture = ctx.load_texture(tex_name, image, TextureOptions::LINEAR);
                    ThumbState::Ready {
                        texture,
                        size: [width, height],
                        touched: self.tick,
                    }
                }
                ThumbDecodeResult::Skipped(why) => ThumbState::Skipped(why),
                ThumbDecodeResult::Failed => ThumbState::Failed,
            };
            self.entries.insert(path, state);
            self.evict_if_over_cap();
        }
    }

    fn evict_if_over_cap(&mut self) {
        let ready_count = self
            .entries
            .values()
            .filter(|s| matches!(s, ThumbState::Ready { .. }))
            .count();
        if ready_count <= MAX_THUMBS {
            return;
        }
        let mut ready: Vec<(PathBuf, u64)> = self
            .entries
            .iter()
            .filter_map(|(path, state)| match state {
                ThumbState::Ready { touched, .. } => Some((path.clone(), *touched)),
                _ => None,
            })
            .collect();
        ready.sort_by_key(|(_, touched)| *touched);
        for (path, _) in ready.into_iter().take(ready_count - MAX_THUMBS) {
            self.entries.remove(&path);
        }
    }

    fn touch_or_queue(&mut self, ctx: &egui::Context, path: &Path) -> Option<&ThumbState> {
        if let Some(ThumbState::Ready { touched, .. }) = self.entries.get_mut(path) {
            self.tick = self.tick.saturating_add(1);
            *touched = self.tick;
        }
        if self.entries.contains_key(path) {
            return self.entries.get(path);
        }
        if !self.job.is_running() && self.in_flight.is_none() {
            let owned = path.to_path_buf();
            self.in_flight = Some(owned.clone());
            self.job = BgTask::spawn_thread(ctx, move || {
                let res = decode_thumbnail(&owned);
                (owned, res)
            });
        }
        None
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.in_flight = None;
        self.job.clear();
    }
}

pub(super) struct RendersView {
    page: Page,
    workspace: workspace::Workspace,
    preferences: Preferences,
    peers: Vec<dashboard::Peer>,
    discovered_devices: Vec<crate::transport::PeerDevice>,
    discovered_at: Option<Instant>,
    seen_discovered: HashSet<String>,
    latest_join: Option<crate::pool::membership::Join>,
    config_error: Option<String>,
    selected_node: Option<String>,
    selected_run: Option<String>,
    timeline_minutes: u64,
    frames: frames::Frames,
    guards: HashMap<String, GuardSnapshot>,
    local_jobs: JobsReport,
    remote_jobs: JobsReport,
    objects: Vec<RenderedObject>,
    staging_root: String,
    remote_worker_count: usize,
    fast_job: BgTask<FastSnapshot>,
    remote_job: BgTask<Result<JobsReport, String>>,
    asked_fast: Option<Instant>,
    heard_fast: Option<Instant>,
    asked_remote: Option<Instant>,
    remote_loaded: bool,
    remote_error: Option<String>,
    switches: HashMap<String, dashboard::RemoteSwitch>,
    switch_errors: HashMap<String, String>,
    local_enabled: Option<bool>,
    local_scope: Option<crate::pool::participation::JobScope>,
    last_live_signature: Vec<String>,
    filter: Filter,
    open_jobs: HashSet<String>,
    confirm_cancel: Option<String>,
    cancel_job: BgTask<(String, Result<CancelReport, String>)>,
    cancel_feedback: Option<(String, bool)>,
    logs: HashMap<String, Result<LogsReport, String>>,
    log_order: Vec<String>,
    log_job: BgTask<(String, Result<LogsReport, String>)>,
    log_loading: Option<String>,
    thumbs: ThumbCache,
    open_error: Option<String>,
}

impl Default for RendersView {
    fn default() -> Self {
        Self {
            page: Page::default(),
            workspace: workspace::Workspace::default(),
            preferences: Preferences::default(),
            peers: Vec::new(),
            discovered_devices: Vec::new(),
            discovered_at: None,
            seen_discovered: HashSet::new(),
            latest_join: None,
            config_error: None,
            selected_node: None,
            selected_run: None,
            timeline_minutes: 0,
            frames: frames::Frames::default(),
            guards: HashMap::new(),
            local_jobs: JobsReport {
                active: Vec::new(),
                recent: Vec::new(),
            },
            remote_jobs: JobsReport {
                active: Vec::new(),
                recent: Vec::new(),
            },
            objects: Vec::new(),
            staging_root: "rl-renders".to_owned(),
            remote_worker_count: 0,
            fast_job: BgTask::default(),
            remote_job: BgTask::default(),
            asked_fast: None,
            heard_fast: None,
            asked_remote: None,
            remote_loaded: false,
            remote_error: None,
            switches: HashMap::new(),
            switch_errors: HashMap::new(),
            local_enabled: None,
            local_scope: None,
            last_live_signature: Vec::new(),
            filter: Filter::All,
            open_jobs: HashSet::new(),
            confirm_cancel: None,
            cancel_job: BgTask::default(),
            cancel_feedback: None,
            logs: HashMap::new(),
            log_order: Vec::new(),
            log_job: BgTask::default(),
            log_loading: None,
            thumbs: ThumbCache::default(),
            open_error: None,
        }
    }
}

impl RendersView {
    /// Drops GPU thumbnail textures and pending decodes.
    pub(super) fn release_idle_resources(&mut self) {
        if !self.thumbs.entries.is_empty() || self.thumbs.job.is_running() {
            self.thumbs.clear();
        }
    }
}

impl Gui {
    /// Triggers fast HTTP + local disk polling and change-driven remote worker
    /// history polling while the Renders tab is visible.
    fn refresh_renders(&mut self, ctx: &egui::Context, force_remote: bool) {
        self.renders.thumbs.poll(ctx);

        if let PollState::Ready(snap) = self.renders.fast_job.poll_state() {
            let new_sig = live_signature(&snap.guards);
            let live_changed =
                self.renders.heard_fast.is_some() && new_sig != self.renders.last_live_signature;
            self.renders.last_live_signature = new_sig;
            self.renders.guards = snap.guards;
            self.renders.confirm_switches();
            self.renders.local_jobs = snap.local_jobs;
            if let Some(devices) = snap.discovered_devices {
                self.renders.discovered_devices = devices;
                self.renders.discovered_at = Some(Instant::now());
            }
            for peer in &snap.peers {
                if !peer.configured && peer.response.is_some() {
                    self.renders.seen_discovered.insert(peer.device.clone());
                }
            }
            self.renders.peers = snap.peers;
            self.renders.latest_join = snap.latest_join;
            self.renders.config_error = snap.config_error;
            // A render can overwrite an existing path or finish a partial file.
            // Retry failed previews and invalidate changed thumbnails on refresh.
            self.renders.thumbs.entries.retain(|path, state| {
                !matches!(state, ThumbState::Failed)
                    && self.renders.frames.unchanged(path, &snap.objects)
            });
            self.renders.frames.update(&snap.objects);
            self.renders.objects = snap.objects;
            self.renders.objects.truncate(MAX_OBJECTS);
            self.renders.staging_root = snap.staging_root;
            self.renders.remote_worker_count = snap.remote_worker_count;
            self.renders.heard_fast = Some(Instant::now());

            // Refresh remote job history automatically when a live job starts or finishes.
            let debounce_ok = self
                .renders
                .asked_remote
                .is_none_or(|at| at.elapsed() >= REMOTE_AUTO_DEBOUNCE);
            if live_changed
                && debounce_ok
                && self.renders.remote_worker_count > 0
                && !self.renders.remote_job.is_running()
            {
                self.spawn_remote_jobs_fetch(ctx);
            }
        }

        if let PollState::Ready(res) = self.renders.remote_job.poll_state() {
            self.renders.remote_loaded = true;
            match res {
                Ok(report) => {
                    self.renders.remote_jobs = report;
                    self.renders.remote_error = None;
                    // Re-index pulled files on the background scanner, never on the UI thread.
                    self.renders.asked_fast = None;
                }
                Err(e) => {
                    self.renders.remote_error = Some(e);
                }
            }
        }

        if let PollState::Ready((run_id, res)) = self.renders.log_job.poll_state() {
            if self.renders.log_loading.as_deref() == Some(run_id.as_str()) {
                self.renders.log_loading = None;
            }
            self.renders.logs.insert(run_id.clone(), res);
            self.renders.log_order.retain(|id| id != &run_id);
            self.renders.log_order.push(run_id);
            while self.renders.log_order.len() > MAX_CACHED_LOGS {
                let oldest = self.renders.log_order.remove(0);
                self.renders.logs.remove(&oldest);
            }
        }

        if let PollState::Ready((run_id, res)) = self.renders.cancel_job.poll_state() {
            match res {
                Ok(rep) if rep.ambiguous => {
                    self.renders.cancel_feedback = Some((
                        rep.error
                            .unwrap_or_else(|| format!("Multiple runs matched {run_id}")),
                        true,
                    ));
                }
                Ok(rep) if !rep.canceled.is_empty() => {
                    self.renders.cancel_feedback =
                        Some((format!("Cancel requested for {run_id}"), false));
                    // Force a prompt refresh on the next frame.
                    self.renders.asked_fast = None;
                }
                Ok(rep) => {
                    let msg = rep
                        .error
                        .unwrap_or_else(|| format!("No live run found for {run_id}"));
                    self.renders.cancel_feedback = Some((msg, true));
                }
                Err(e) => {
                    self.renders.cancel_feedback =
                        Some((format!("Could not cancel {run_id}: {e}"), true));
                }
            }
        }

        self.renders.poll_switches();
        // The tray and header check local participation more often than the map.
        let (local_enabled, local_scope) = {
            let desktop = self.desktop.borrow();
            (desktop.pool.enabled(), desktop.pool.job_scope())
        };
        let mut local_changed = false;
        if let Some(enabled) = local_enabled
            && self
                .renders
                .local_enabled
                .replace(enabled)
                .is_some_and(|old| old != enabled)
        {
            local_changed = true;
        }
        if let Some(scope) = local_scope
            && self
                .renders
                .local_scope
                .replace(scope)
                .is_some_and(|old| old != scope)
        {
            local_changed = true;
        }
        if local_changed {
            self.renders.fast_job.clear();
            self.renders.asked_fast = None;
        }

        let should_fetch_remote = !self.renders.remote_job.is_running()
            && (force_remote
                || (!self.renders.remote_loaded
                    && self.renders.remote_worker_count > 0
                    && self.renders.asked_remote.is_none()));
        if should_fetch_remote {
            self.spawn_remote_jobs_fetch(ctx);
        }

        let minimized = ctx.input(|i| i.viewport().minimized == Some(true));
        let focused = ctx.input(|i| i.viewport().focused != Some(false));
        let refresh_every = if focused {
            self.renders.preferences.interval()
        } else {
            self.renders
                .preferences
                .interval()
                .max(Duration::from_secs(5))
        };
        let due_fast = force_remote
            || (self
                .renders
                .asked_fast
                .is_none_or(|at| at.elapsed() >= refresh_every)
                && self
                    .renders
                    .heard_fast
                    .is_none_or(|at| at.elapsed() >= refresh_every));
        if minimized {
            self.renders.release_idle_resources();
            return;
        }
        if self.renders.fast_job.is_running() || !due_fast {
            return;
        }
        self.renders.asked_fast = Some(Instant::now());
        let me = self.local_device_name().to_ascii_lowercase();
        let port = self.guard_port;
        let existing_remote = self.renders.remote_jobs.clone();
        let refresh_discovery = force_remote
            || self
                .renders
                .discovered_at
                .is_none_or(|at| at.elapsed() >= TAILSCALE_DISCOVERY_TTL);
        let cached_devices = self.renders.discovered_devices.clone();
        let seen_discovered = self.renders.seen_discovered.clone();
        self.renders.fast_job = BgTask::spawn(self.rt.handle(), ctx, async move {
            let local_name = me.clone();
            let mut asks = tokio::task::JoinSet::new();
            let local_handle = tokio::task::spawn_blocking(move || {
                let config = PoolConfig::load();
                let config_error = config.as_ref().err().map(|e| format!("{e:#}"));
                let cfg = config.ok();
                let staging_root = cfg
                    .as_ref()
                    .map(|c| c.remote_staging_root.clone())
                    .unwrap_or_else(|| "rl-renders".to_owned());
                let remote_worker_count = cfg
                    .as_ref()
                    .map(|c| {
                        c.workers
                            .iter()
                            .filter(|w| {
                                w.enabled && w.uses_worker_script && !c.is_excluded(&w.name)
                            })
                            .count()
                    })
                    .unwrap_or(0);
                let guard_snap = guard::local_snapshot();
                let (local_jobs, targets) =
                    jobs::read_local_jobs_snapshot(&staging_root, &local_name, JOB_LIMIT);
                let objects = collect_rendered_objects(
                    &local_jobs,
                    &existing_remote,
                    &staging_root,
                    &local_name,
                );
                (
                    guard_snap,
                    targets,
                    local_jobs,
                    objects,
                    staging_root,
                    remote_worker_count,
                    cfg,
                    config_error,
                )
            });

            let discovery_handle = async {
                if refresh_discovery {
                    crate::transport::discover_devices(Duration::from_secs(5)).await
                } else {
                    None
                }
            };

            let (local_res, fresh_devices) = tokio::join!(local_handle, discovery_handle);
            let (
                local_guard,
                targets,
                local_jobs,
                objects,
                staging_root,
                remote_worker_count,
                cfg,
                config_error,
            ) = local_res.unwrap_or_else(|_| {
                (
                    guard::local_snapshot(),
                    HashMap::new(),
                    JobsReport {
                        active: Vec::new(),
                        recent: Vec::new(),
                    },
                    Vec::new(),
                    "rl-renders".to_owned(),
                    0,
                    None,
                    Some("Local pool check interrupted".to_owned()),
                )
            });

            let active_devices = fresh_devices.as_deref().unwrap_or(&cached_devices);
            let candidates = discover_monitor_peers(cfg.as_ref(), &me, active_devices);

            for (mut peer, probe_host) in candidates {
                asks.spawn(async move {
                    let start = Instant::now();
                    let snap = tokio::time::timeout(guard::PROBE_TIMEOUT, async {
                        if let Some(host) = probe_host.as_deref() {
                            guard::fetch_snapshot_at(host, &peer.device, port).await
                        } else {
                            guard::fetch_remote_snapshot(&peer.device, port).await
                        }
                    })
                    .await
                    .ok()
                    .and_then(Result::ok);
                    peer.response = snap.as_ref().map(|_| start.elapsed());
                    (peer, snap)
                });
            }

            let mut guards = HashMap::new();
            let key = if me.is_empty() {
                local_guard.node.to_ascii_lowercase()
            } else {
                me
            };
            guards.insert(key.clone(), local_guard);
            let mut peers = Vec::new();
            for (mut peer, snap) in asks.join_all().await {
                if let Some(mut snap) = snap {
                    if !peer.configured {
                        let node_key = crate::transport::hint_key(&snap.node);
                        if !node_key.is_empty() && node_key != key {
                            peer.device = node_key;
                        }
                        if !snap.os.is_empty() {
                            peer.os = snap.os.clone();
                        }
                    }
                    // A matching local submission identifies the sender on older workers.
                    for (id, sender) in snap
                        .running
                        .iter_mut()
                        .map(|j| (&j.run_id, &mut j.submitted_by))
                        .chain(
                            snap.waiting
                                .iter_mut()
                                .map(|j| (&j.run_id, &mut j.submitted_by)),
                        )
                    {
                        if sender.is_none()
                            && targets.get(id).is_some_and(|target| {
                                target.eq_ignore_ascii_case(&peer.alias)
                                    || target.eq_ignore_ascii_case(&peer.device)
                            })
                        {
                            *sender = Some(key.clone());
                        }
                    }
                    guards.insert(peer.device.clone(), snap);
                    peers.push(peer);
                } else if peer.configured || seen_discovered.contains(&peer.device) {
                    peers.push(peer);
                }
            }
            peers.sort_by(|a, b| {
                a.device
                    .cmp(&b.device)
                    .then_with(|| b.configured.cmp(&a.configured))
            });
            peers.dedup_by(|a, b| a.device == b.device);

            FastSnapshot {
                latest_join: crate::pool::membership::changes(None)
                    .ok()
                    .and_then(|mut c| c.joins.pop()),
                peers,
                discovered_devices: fresh_devices,
                config_error,
                guards,
                local_jobs,
                objects,
                staging_root,
                remote_worker_count,
            }
        });
    }

    fn spawn_remote_jobs_fetch(&mut self, ctx: &egui::Context) {
        self.renders.asked_remote = Some(Instant::now());
        self.renders.remote_job = BgTask::spawn(self.rt.handle(), ctx, async move {
            let cfg = PoolConfig::load().map_err(|e| format!("{e:#}"))?;
            let has_remote = cfg
                .workers
                .iter()
                .any(|w| w.enabled && w.uses_worker_script && !cfg.is_excluded(&w.name));
            if !has_remote {
                return Ok(JobsReport {
                    active: Vec::new(),
                    recent: Vec::new(),
                });
            }
            jobs::list_jobs(&cfg, JOB_LIMIT)
                .await
                .map_err(|e| format!("{e:#}"))
        });
    }

    fn request_job_logs(&mut self, ctx: &egui::Context, run_id: String, computer: String) {
        self.renders.log_loading = Some(run_id.clone());
        let local_name = self.local_device_name();
        self.renders.log_job = BgTask::spawn(self.rt.handle(), ctx, async move {
            let res = async {
                let cfg = PoolConfig::load().map_err(|e| format!("{e:#}"))?;
                let hint = if computer.eq_ignore_ascii_case(&local_name)
                    || computer.eq_ignore_ascii_case("local")
                {
                    None
                } else {
                    Some(computer.as_str())
                };
                jobs::job_logs(&cfg, &run_id, hint, LOG_TAIL_LINES)
                    .await
                    .map_err(|e| format!("{e:#}"))
            }
            .await;
            (run_id, res)
        });
    }

    fn request_cancel_job(&mut self, ctx: &egui::Context, run_id: String) {
        self.renders.confirm_cancel = None;
        self.renders.cancel_feedback = None;
        self.renders.cancel_job = BgTask::spawn(self.rt.handle(), ctx, async move {
            let res = async {
                let cfg = PoolConfig::load().map_err(|e| format!("{e:#}"))?;
                jobs::cancel_job(&cfg, &run_id)
                    .await
                    .map_err(|e| format!("{e:#}"))
            }
            .await;
            (run_id, res)
        });
    }

    /// Share one pool snapshot across the workspace and the selected view.
    pub(super) fn renders_well(&mut self, ui: &mut Ui, rect: Rect) {
        let ctx = ui.ctx().clone();
        self.refresh_renders(&ctx, false);

        let local_name = self.local_device_name().to_ascii_lowercase();
        let pool_jobs = merge_pool_jobs(
            &self.renders.guards,
            &self.renders.local_jobs,
            &self.renders.remote_jobs,
            &local_name,
        );
        let detected = collect_detected_processes(&self.renders.guards);
        let active_jobs: Vec<&PoolJobItem> = pool_jobs.iter().filter(|j| j.is_active()).collect();
        let recent_jobs: Vec<&PoolJobItem> = pool_jobs.iter().filter(|j| !j.is_active()).collect();
        let has_live = !active_jobs.is_empty() || !detected.is_empty();

        // Low-resource repaint policy: tick at 1 Hz while live work is running
        // and focused, or at a gentler cadence while visible and unfocused so
        // the monitor never freezes out of date behind another window.
        let (minimized, focused) = ctx.input(|i| {
            (
                i.viewport().minimized == Some(true),
                i.viewport().focused != Some(false),
            )
        });
        if !minimized {
            let wake_in = if has_live && focused {
                Duration::from_secs(1)
            } else if focused {
                self.renders.preferences.interval()
            } else {
                self.renders
                    .preferences
                    .interval()
                    .max(Duration::from_secs(5))
            };
            ctx.request_repaint_after(wake_in);
        }

        let (inner, refresh) = self.workspace(ui, rect, &local_name, &active_jobs);
        if refresh {
            self.refresh_renders(&ctx, true);
        }
        let mut ui = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(inner)
                .layout(egui::Layout::top_down(egui::Align::Min)),
        );
        ui.set_clip_rect(inner.intersect(ui.clip_rect()));
        let ui = &mut ui;

        // Optional sleep-after-renders countdown/status banner.
        {
            let mut cancel_sleep = false;
            let mut dismiss_sleep_err = false;
            let (sleep_status, sleep_err) = {
                let desktop = self.desktop.borrow();
                (
                    desktop.sleep.status_text(Instant::now()),
                    desktop.sleep.error().map(str::to_owned),
                )
            };
            if let Some(status) = sleep_status {
                egui::Frame::NONE
                    .fill(theme::AMBER_SOFT)
                    .stroke(Stroke::new(1.0, theme::AMBER))
                    .corner_radius(CornerRadius::same(6))
                    .inner_margin(egui::Margin::symmetric(10, 6))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            widgets::icon(ui, Icon::Moon, 15.0, theme::AMBER);
                            ui.label(
                                RichText::new(status)
                                    .font(theme::semibold(12.0))
                                    .color(theme::AMBER),
                            );
                            ui.weak("· New pool jobs paused");
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if ui.add(Button::new("Cancel sleep").height(24.0)).clicked() {
                                        cancel_sleep = true;
                                    }
                                },
                            );
                        });
                    });
                ui.add_space(6.0);
            } else if let Some(err) = sleep_err {
                egui::Frame::NONE
                    .fill(theme::RED_SOFT)
                    .stroke(Stroke::new(1.0, theme::RED))
                    .corner_radius(CornerRadius::same(6))
                    .inner_margin(egui::Margin::symmetric(10, 6))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.colored_label(theme::RED, err);
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if ui.add(Button::new("Dismiss").height(24.0)).clicked() {
                                        dismiss_sleep_err = true;
                                    }
                                },
                            );
                        });
                    });
                ui.add_space(6.0);
            }
            if cancel_sleep {
                self.desktop.borrow_mut().sleep.cancel();
            }
            if dismiss_sleep_err {
                self.desktop.borrow_mut().sleep.clear_error();
            }
        }

        if self.renders.page == Page::Settings {
            self.renders
                .settings(ui, &mut self.desktop.borrow_mut().updates);
            return;
        }
        if let Some(error) = &self.renders.config_error {
            ui.colored_label(theme::AMBER, error);
        }
        if self.renders.page == Page::Jobs {
            self.jobs_toolbar(
                ui,
                &local_name,
                active_jobs.len() + detected.len(),
                recent_jobs.len(),
            );
        }

        // Optional status/error banner (cancel feedback, open error, or remote warning).
        if let Some((msg, is_err)) = &self.renders.cancel_feedback {
            ui.add_space(4.0);
            let color = if *is_err { theme::AMBER } else { theme::GREEN };
            ui.label(RichText::new(msg).small().color(color));
        }
        if let Some(err) = &self.renders.open_error {
            ui.add_space(2.0);
            ui.label(RichText::new(err).small().color(theme::AMBER));
        }

        ui.add_space(4.0);

        let footer = if self.renders.remote_error.is_some() {
            20.0
        } else {
            0.0
        };
        let list_height = (ui.available_height() - footer).max(0.0);

        let mut action_logs: Option<(String, String)> = None;
        let mut action_cancel: Option<String> = None;
        let mut action_open: Option<PathBuf> = None;
        let mut switch_to_objects = false;
        let now = now_ms();

        egui::ScrollArea::vertical()
            .id_salt(("renders-body", self.renders.page))
            .max_height(list_height)
            .min_scrolled_height(list_height)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                match self.renders.page {
                    Page::Connections => {
                        self.renders.connections(
                            ui,
                            &local_name,
                            &active_jobs,
                            &mut self.desktop.borrow_mut().pool,
                            self.rt.handle(),
                        );
                        let node = self.renders.selected_node.as_deref().unwrap_or(&local_name);
                        let jobs: Vec<_> = pool_jobs
                            .iter()
                            .filter(|j| self.renders.on_node(&j.computer, node))
                            .collect();
                        let processes: Vec<_> = detected
                            .iter()
                            .filter(|p| p.computer.eq_ignore_ascii_case(node))
                            .collect();
                        if !jobs.is_empty() {
                            section_heading(ui, "Jobs on this computer", jobs.len());
                            for job in jobs {
                                paint_pool_job(
                                    ui,
                                    job,
                                    now,
                                    &mut self.renders,
                                    &mut action_logs,
                                    &mut action_cancel,
                                    &mut action_open,
                                );
                            }
                        }
                        if !processes.is_empty() {
                            section_heading(ui, "Detected processes", processes.len());
                            for process in processes {
                                paint_detected_row(ui, process);
                            }
                        }
                        return;
                    }
                    Page::Timeline => {
                        if let Some(job) = self.renders.timeline(ui, &pool_jobs, now, &local_name) {
                            paint_pool_job(
                                ui,
                                job,
                                now,
                                &mut self.renders,
                                &mut action_logs,
                                &mut action_cancel,
                                &mut action_open,
                            );
                        }
                        return;
                    }
                    Page::Frames => {
                        self.renders.show_frames(ui, &local_name, &mut action_open);
                        return;
                    }
                    Page::Settings => return,
                    Page::Jobs => {}
                }
                let filter = self.renders.filter;
                let live = matches!(filter, Filter::All | Filter::Active);
                let history = matches!(filter, Filter::All | Filter::Recent);
                let outputs = matches!(filter, Filter::All | Filter::Objects);
                let has_objects = outputs && !self.renders.objects.is_empty();
                if !(live && has_live || history && !recent_jobs.is_empty() || has_objects) {
                    let note = if self.renders.heard_fast.is_none() {
                        "Checking computers in the pool…"
                    } else {
                        match filter {
                            Filter::All => "No render jobs or outputs found yet across the pool.",
                            Filter::Active => {
                                "No active render or compute jobs across the pool right now."
                            }
                            Filter::Recent => "No finished pool jobs yet.",
                            Filter::Objects => {
                                "No images, models, videos, or audio found in local or retrieved outputs."
                            }
                        }
                    };
                    empty_note(ui, note);
                    return;
                }
                if live && !active_jobs.is_empty() {
                    section_heading(ui, "Active pool jobs", active_jobs.len());
                    for job in active_jobs {
                        paint_pool_job(
                            ui,
                            job,
                            now,
                            &mut self.renders,
                            &mut action_logs,
                            &mut action_cancel,
                            &mut action_open,
                        );
                    }
                    ui.add_space(8.0);
                }
                if live && !detected.is_empty() {
                    section_heading(ui, "Detected host processes", detected.len());
                    for item in &detected {
                        paint_detected_row(ui, item);
                    }
                    ui.add_space(8.0);
                }
                if has_objects {
                    let count = self.renders.objects.len();
                    let limit = if filter == Filter::All {
                        ui.horizontal(|ui| {
                            section_heading(ui, "Rendered objects", count);
                            if count > 6 {
                                let label = format!("View all {count}");
                                switch_to_objects = ui
                                    .add(Button::new(&label).kind(Kind::Ghost).height(22.0))
                                    .clicked();
                            }
                        });
                        count.min(6)
                    } else {
                        count
                    };
                    paint_objects_grid(
                        ui,
                        &ctx,
                        &self.renders.objects[..limit],
                        self.renders.preferences.thumbnails,
                        &mut self.renders.thumbs,
                        &mut action_open,
                    );
                    ui.add_space(8.0);
                }
                if history && !recent_jobs.is_empty() {
                    if filter == Filter::All {
                        section_heading(ui, "Recent pool jobs", recent_jobs.len());
                    }
                    for job in recent_jobs {
                        paint_pool_job(
                            ui,
                            job,
                            now,
                            &mut self.renders,
                            &mut action_logs,
                            &mut action_cancel,
                            &mut action_open,
                        );
                    }
                }
            });

        if let Some(err) = &self.renders.remote_error {
            ui.add(
                egui::Label::new(
                    RichText::new(format!("Remote worker history: {err}"))
                        .small()
                        .color(theme::AMBER),
                )
                .truncate(),
            )
            .on_hover_text(err);
        }

        if switch_to_objects {
            self.renders.filter = Filter::Objects;
        }
        if let Some((run_id, computer)) = action_logs {
            self.request_job_logs(&ctx, run_id, computer);
        }
        if let Some(run_id) = action_cancel {
            self.request_cancel_job(&ctx, run_id);
        }
        if let Some(path) = action_open {
            match open_in_file_manager(&path) {
                Ok(()) => self.renders.open_error = None,
                Err(e) => self.renders.open_error = Some(format!("{e:#}")),
            }
        }
    }

    fn jobs_toolbar(
        &mut self,
        ui: &mut Ui,
        local_name: &str,
        active_total: usize,
        recent_total: usize,
    ) {
        // 1. Pool & Load Guard overview across all pool computers.
        self.renders_pool_strip(ui, local_name);
        ui.add_space(6.0);

        // 2. Toolbar: segmented filters + Thumbnails toggle + Refresh.

        let object_count = self.renders.objects.len();
        let all_total = active_total + recent_total;
        let labels = [
            format!("All {all_total}"),
            format!("Active {active_total}"),
            format!("Recent {recent_total}"),
            format!("Objects {object_count}"),
        ];
        let mut trigger_refresh = false;
        let toolbar_wide = ui.available_width() >= 540.0;
        let show_right_controls = |ui: &mut Ui,
                                   thumbs_enabled: &mut bool,
                                   thumbs: &mut ThumbCache,
                                   trigger_refresh: &mut bool,
                                   loading: bool,
                                   heard: Option<Instant>| {
            if ui
                .add(Button::icon_only(Icon::Refresh, "Refresh renders").height(24.0))
                .clicked()
            {
                *trigger_refresh = true;
            }
            if object_count > 0 {
                let thumb_label = if *thumbs_enabled {
                    "Thumbs: On"
                } else {
                    "Thumbs: Off"
                };
                if ui
                    .add(Button::new(thumb_label).kind(Kind::Ghost).height(24.0))
                    .on_hover_text(
                        "Toggle lightweight 160x100 image thumbnails (max 12 cached in memory)",
                    )
                    .clicked()
                {
                    *thumbs_enabled = !*thumbs_enabled;
                    if !*thumbs_enabled {
                        thumbs.clear();
                    }
                }
            }
            if loading {
                ui.add(Spinner::default());
            } else if let Some(heard) = heard {
                ui.label(
                    RichText::new(format!("Updated {}", ago(heard.elapsed())))
                        .small()
                        .color(theme::FAINT),
                );
            }
        };

        let loading = (self.renders.fast_job.is_running() && self.renders.heard_fast.is_none())
            || self.renders.remote_job.is_running();
        let heard = self.renders.heard_fast;
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(8.0, 4.0);
            widgets::segmented(
                ui,
                &mut self.renders.filter,
                "Renders filter",
                &[
                    (
                        Filter::All,
                        &labels[0],
                        "Active jobs, detected render processes, recent runs, and rendered objects",
                    ),
                    (
                        Filter::Active,
                        &labels[1],
                        "Running and queued pool jobs plus detected host render/build processes",
                    ),
                    (Filter::Recent, &labels[2], "Finished pool jobs"),
                    (
                        Filter::Objects,
                        &labels[3],
                        "Rendered images, 3D objects, videos, and audio on disk",
                    ),
                ],
            );
            if toolbar_wide {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    show_right_controls(
                        ui,
                        &mut self.renders.preferences.thumbnails,
                        &mut self.renders.thumbs,
                        &mut trigger_refresh,
                        loading,
                        heard,
                    );
                });
            } else {
                show_right_controls(
                    ui,
                    &mut self.renders.preferences.thumbnails,
                    &mut self.renders.thumbs,
                    &mut trigger_refresh,
                    loading,
                    heard,
                );
            }
        });

        if trigger_refresh {
            self.refresh_renders(ui.ctx(), true);
        }
    }

    /// Pool-wide Load Guard & resource strip across every computer in the pool.
    fn renders_pool_strip(&self, ui: &mut Ui, local_name: &str) {
        if self.renders.guards.is_empty() {
            return;
        }
        let mut nodes: Vec<(&String, &GuardSnapshot)> = self.renders.guards.iter().collect();
        nodes.sort_by(|a, b| {
            let a_local = a.0.eq_ignore_ascii_case(local_name);
            let b_local = b.0.eq_ignore_ascii_case(local_name);
            b_local.cmp(&a_local).then_with(|| a.0.cmp(b.0))
        });

        egui::Frame::NONE
            .fill(theme::RAISED)
            .stroke(Stroke::new(1.0, theme::LINE))
            .corner_radius(CornerRadius::same(6))
            .inner_margin(egui::Margin::symmetric(8, 6))
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = vec2(8.0, 4.0);
                    ui.label(RichText::new("Pool").small().color(theme::FAINT));
                    for (name, snap) in &nodes {
                        let (fg, bg) = match snap.state {
                            GuardState::Ok => (theme::GREEN, theme::GREEN_SOFT),
                            GuardState::Warning => (theme::AMBER, theme::AMBER_SOFT),
                            GuardState::Holding | GuardState::Acting => {
                                (theme::RED, theme::RED_SOFT)
                            }
                        };
                        let ram = match (snap.effective_ram_free_mib, snap.ram_free_mib) {
                            (Some(eff), Some(raw)) if eff != raw => {
                                format!("{:.1}G eff", eff as f64 / 1024.0)
                            }
                            (_, Some(raw)) => format!("{:.1}G RAM", raw as f64 / 1024.0),
                            _ => "RAM ?".to_owned(),
                        };
                        let mut parts = vec![
                            format!(
                                "{name}: {}",
                                if snap.pool_enabled == Some(false) {
                                    "POOL OFF".to_owned()
                                } else {
                                    snap.state.as_str().to_uppercase()
                                }
                            ),
                            ram,
                        ];
                        if let (Some(vfree), Some(vtot)) = (snap.vram_free_mib, snap.vram_total_mib)
                            && vtot > 0
                        {
                            parts.push(format!(
                                "{:.1}/{:.0}G VRAM",
                                vfree as f64 / 1024.0,
                                vtot as f64 / 1024.0
                            ));
                        }
                        if !snap.running.is_empty() || !snap.waiting.is_empty() {
                            parts.push(format!(
                                "{} run / {} wait",
                                snap.running.len(),
                                snap.waiting.len()
                            ));
                        }
                        let label = parts.join(" · ");

                        let mut hover = format!(
                            "{name} ({}) — warn < {} MiB, act < {} MiB\nReserved RAM: {} MiB",
                            snap.os,
                            snap.policy.warn_mib,
                            snap.policy.act_mib,
                            snap.reserved_ram_mib
                        );
                        if let Some(gpu) = &snap.gpu_name {
                            hover.push_str(&format!("\nGPU: {gpu}"));
                        }
                        if !snap.running.is_empty() {
                            hover.push_str("\nRunning:");
                            for j in &snap.running {
                                hover.push_str(&format!(
                                    "\n  {} (owner={}, prio={}, {}, {} MiB)",
                                    j.job, j.owner, j.priority, j.status, j.rss_mib
                                ));
                            }
                        }
                        if !snap.waiting.is_empty() {
                            hover.push_str("\nWaiting:");
                            for w in &snap.waiting {
                                hover.push_str(&format!(
                                    "\n  {} (owner={}, {} MiB — {})",
                                    w.job, w.owner, w.reserved_ram_mib, w.reason
                                ));
                            }
                        }
                        if !snap.external_heavy.is_empty() {
                            hover.push_str("\nExternal heavy (report-only):");
                            for e in &snap.external_heavy {
                                hover.push_str(&format!(
                                    "\n  {}x{} {} MiB{}",
                                    e.process_count,
                                    e.group,
                                    e.rss_mib,
                                    if e.outside_lock {
                                        " [outside lock]"
                                    } else {
                                        ""
                                    }
                                ));
                            }
                        }
                        if let Some(last) = &snap.last_action {
                            hover.push_str(&format!("\nLast action: {last}"));
                        }
                        widgets::pill(ui, &label, fg, bg).on_hover_text(hover);
                    }
                });
                if let Some((_, snap)) = nodes
                    .iter()
                    .filter(|(_, s)| s.last_action.is_some())
                    .max_by_key(|(_, s)| s.last_action_ms.unwrap_or(0))
                    && let Some(action) = &snap.last_action
                {
                    ui.add_space(2.0);
                    ui.add(
                        egui::Label::new(
                            RichText::new(format!("Last guard action: {action}"))
                                .small()
                                .color(theme::MUTED),
                        )
                        .truncate(),
                    );
                }
            });
    }
}

fn section_heading(ui: &mut Ui, title: &str, count: usize) {
    ui.horizontal(|ui| {
        ui.label(
            RichText::new(format!("{title} ({count})"))
                .font(theme::semibold(12.0))
                .color(theme::MUTED),
        );
    });
    ui.add_space(2.0);
}

fn empty_note(ui: &mut Ui, text: &str) {
    ui.add_space(20.0);
    ui.vertical_centered(|ui| {
        ui.label(RichText::new(text).color(theme::FAINT));
    });
}

fn paint_pool_job(
    ui: &mut Ui,
    item: &PoolJobItem,
    now: u64,
    view: &mut RendersView,
    action_logs: &mut Option<(String, String)>,
    action_cancel: &mut Option<String>,
    action_open: &mut Option<PathBuf>,
) {
    let open = view.open_jobs.contains(&item.run_id);
    if job_row(ui, item, now, open) {
        if open {
            view.open_jobs.remove(&item.run_id);
        } else {
            view.open_jobs.insert(item.run_id.clone());
        }
    }
    if open {
        job_detail(ui, item, view, action_logs, action_cancel, action_open);
    }
}

/// One pool job row. Returns whether it was clicked.
fn job_row(ui: &mut Ui, item: &PoolJobItem, now: u64, open: bool) -> bool {
    let (rect, response) = widgets::row(ui, ROW, Sense::click());
    let response = response.on_hover_cursor(CursorIcon::PointingHand);
    let painter = ui.painter_at(rect);
    if open {
        painter.rect_filled(rect, CornerRadius::same(4), theme::RAISED);
    } else if response.hovered() {
        painter.rect_filled(rect, CornerRadius::same(4), theme::HOVER);
    }
    if response.has_focus() {
        painter.rect_stroke(
            rect,
            CornerRadius::same(4),
            Stroke::new(2.0, theme::ACCENT),
            StrokeKind::Inside,
        );
    }

    let y = rect.center().y;
    let small = theme::regular(11.5);
    let mut x = rect.left() + 8.0;

    // Status glyph.
    let status_pos = pos2(x + 6.0, y);
    match item.status.as_str() {
        "running" => {
            let mut child = ui.new_child(
                egui::UiBuilder::new()
                    .max_rect(Rect::from_center_size(status_pos, vec2(14.0, 14.0))),
            );
            child.add(Spinner::default().color(theme::ACCENT));
        }
        "queued" | "waiting" | "paused" => {
            painter.circle_filled(status_pos, 4.0, theme::AMBER);
        }
        "done" => {
            widgets::paint_icon(
                &painter,
                Rect::from_center_size(status_pos, vec2(12.0, 12.0)),
                Icon::Check,
                theme::GREEN,
            );
        }
        "failed" | "timed_out" | "lost" => {
            let stroke = Stroke::new(1.6, theme::RED);
            let d = vec2(3.5, 3.5);
            painter.line_segment([status_pos - d, status_pos + d], stroke);
            painter.line_segment(
                [status_pos + vec2(-d.x, d.y), status_pos + vec2(d.x, -d.y)],
                stroke,
            );
        }
        _ => {
            painter.text(
                status_pos,
                Align2::CENTER_CENTER,
                "-",
                small.clone(),
                theme::FAINT,
            );
        }
    }
    x += 20.0;

    // Right side: timing + computer badge.
    let right = rect.right() - 8.0;
    let compact = rect.width() < 420.0;
    let time_w = if compact { 52.0 } else { 68.0 };
    let timing = job_timing_text(item, now);
    widgets::text(
        &painter,
        pos2(right, y),
        Align2::RIGHT_CENTER,
        timing,
        small.clone(),
        theme::FAINT,
        time_w,
    );

    let comp_right = (right - time_w - 8.0).max(x);
    let comp_w = (if compact { 76.0_f32 } else { 112.0_f32 }).min((comp_right - x).max(0.0));
    if comp_w >= 36.0 {
        widgets::text(
            &painter,
            pos2(comp_right, y),
            Align2::RIGHT_CENTER,
            item.computer.as_str(),
            small.clone(),
            theme::ACCENT,
            comp_w,
        );
    }
    let mid_right = (comp_right - comp_w - 8.0).max(x);

    // Job title.
    let name_w = 180.0_f32.min((mid_right - x).max(0.0));
    widgets::text(
        &painter,
        pos2(x, y),
        Align2::LEFT_CENTER,
        item.label.as_str(),
        theme::semibold(12.5),
        theme::TEXT,
        name_w,
    );
    x += name_w + 8.0;

    // Middle metadata summary: status / kind / rss / outputs / owner.
    let meta_w = (mid_right - x).max(0.0);
    if meta_w >= 32.0 {
        let mut meta = Vec::new();
        if !item.kind.is_empty() {
            meta.push(item.kind.clone());
        }
        if matches!(
            item.status.as_str(),
            "queued" | "waiting" | "paused" | "failed" | "timed_out" | "lost" | "canceled"
        ) {
            meta.push(item.status.clone());
        }
        if let Some(rss) = item.rss_mib
            && rss > 0
        {
            meta.push(format_mib(rss));
        }
        if !item.out_files.is_empty() {
            meta.push(format!(
                "{} file{}",
                item.out_files.len(),
                if item.out_files.len() == 1 { "" } else { "s" }
            ));
        }
        if !item.owner.is_empty() {
            meta.push(item.owner.clone());
        }
        widgets::text(
            &painter,
            pos2(x, y),
            Align2::LEFT_CENTER,
            meta.join(" · "),
            small,
            theme::MUTED,
            meta_w,
        );
    }

    let hover = format!(
        "{} ({}) on {} — {}",
        item.label, item.run_id, item.computer, item.status
    );
    let response = response.on_hover_text(hover);
    let activate = response.has_focus()
        && ui.input(|i| i.key_pressed(egui::Key::Enter) || i.key_pressed(egui::Key::Space));
    response.clicked() || activate
}

fn job_detail(
    ui: &mut Ui,
    item: &PoolJobItem,
    view: &mut RendersView,
    action_logs: &mut Option<(String, String)>,
    action_cancel: &mut Option<String>,
    action_open: &mut Option<PathBuf>,
) {
    let left_margin = if ui.available_width() < 420.0 { 12 } else { 28 };
    egui::Frame::new()
        .fill(theme::RAISED)
        .stroke(Stroke::new(1.0, theme::LINE))
        .corner_radius(CornerRadius::same(6))
        .inner_margin(egui::Margin {
            left: left_margin,
            right: 10,
            top: 6,
            bottom: 8,
        })
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            let line = |ui: &mut Ui, label: &str, value: RichText| {
                ui.horizontal_wrapped(|ui| {
                    ui.add_sized(
                        vec2(78.0, 16.0),
                        egui::Label::new(RichText::new(label).small().color(theme::FAINT)),
                    );
                    ui.add(egui::Label::new(value).wrap());
                });
            };

            line(
                ui,
                "Run ID",
                RichText::new(&item.run_id).monospace().color(theme::TEXT),
            );
            let where_text = if item.lane.is_empty() {
                item.computer.clone()
            } else {
                format!("{} · lane {}", item.computer, item.lane)
            };
            line(
                ui,
                "Computer",
                RichText::new(where_text).color(theme::MUTED),
            );
            if !item.owner.is_empty() {
                line(ui, "Owner", RichText::new(&item.owner).color(theme::MUTED));
            }
            let status_color = match item.status.as_str() {
                "running" => theme::ACCENT,
                "done" => theme::GREEN,
                "queued" | "waiting" | "paused" => theme::AMBER,
                "failed" | "timed_out" | "lost" => theme::RED,
                _ => theme::MUTED,
            };
            let mut status_text = item.status.clone();
            if let Some(code) = item.exit_code {
                status_text.push_str(&format!(" (exit {code})"));
            }
            if let Some(reason) = &item.reason
                && !reason.is_empty()
            {
                status_text.push_str(&format!(" — {reason}"));
            }
            if let Some(err) = &item.error
                && !err.is_empty()
            {
                status_text.push_str(&format!(": {err}"));
            }
            line(ui, "Status", RichText::new(status_text).color(status_color));

            if item.rss_mib.is_some()
                || item.reserved_ram_mib.is_some()
                || item.reserved_vram_mib.is_some()
            {
                let mut res = Vec::new();
                if let Some(rss) = item.rss_mib
                    && rss > 0
                {
                    res.push(format!("RSS {}", format_mib(rss)));
                }
                if let Some(ram) = item.reserved_ram_mib
                    && ram > 0
                {
                    res.push(format!("reserved RAM {}", format_mib(ram)));
                }
                if let Some(vram) = item.reserved_vram_mib
                    && vram > 0
                {
                    res.push(format!("VRAM {}", format_mib(vram)));
                }
                if item.whole_gpu {
                    res.push("whole GPU".to_owned());
                }
                if let Some(prio) = item.priority {
                    res.push(format!("priority {prio}"));
                }
                if !res.is_empty() {
                    line(
                        ui,
                        "Resources",
                        RichText::new(res.join(" · ")).color(theme::MUTED),
                    );
                }
            }

            if let Some(cmd) = &item.cmd
                && !cmd.is_empty()
            {
                line(
                    ui,
                    "Command",
                    RichText::new(cmd).monospace().color(theme::TEXT),
                );
            }

            let local_out_dir = item
                .out_dir
                .as_deref()
                .map(PathBuf::from)
                .filter(|p| p.is_dir());
            if let Some(dir) = &item.out_dir {
                line(
                    ui,
                    "Outputs",
                    RichText::new(dir).monospace().color(theme::MUTED),
                );
            }

            // Action bar: View/Refresh logs, Open folder, Cancel (with inline confirm).
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                let loading_this = view.log_loading.as_deref() == Some(item.run_id.as_str());
                let has_logs = view.logs.contains_key(&item.run_id);
                let log_label = if loading_this {
                    "Loading logs…"
                } else if has_logs {
                    "Refresh logs"
                } else {
                    "View logs"
                };
                if ui
                    .add_enabled(
                        !loading_this && !view.log_job.is_running(),
                        Button::new(log_label).icon(Icon::Terminal).height(26.0),
                    )
                    .clicked()
                {
                    *action_logs = Some((item.run_id.clone(), item.computer.clone()));
                }

                if let Some(dir) = &local_out_dir
                    && ui
                        .add(Button::new("Open folder").icon(Icon::Folder).height(26.0))
                        .clicked()
                {
                    *action_open = Some(dir.clone());
                }

                if item.cancelable && item.is_active() {
                    let asking = view.confirm_cancel.as_deref() == Some(item.run_id.as_str());
                    if asking {
                        if ui
                            .add_enabled(
                                !view.cancel_job.is_running(),
                                Button::new("Confirm cancel")
                                    .kind(Kind::Danger)
                                    .height(26.0),
                            )
                            .clicked()
                        {
                            *action_cancel = Some(item.run_id.clone());
                        }
                        if ui
                            .add(Button::new("Keep").kind(Kind::Ghost).height(26.0))
                            .clicked()
                        {
                            view.confirm_cancel = None;
                        }
                    } else if ui
                        .add_enabled(
                            !view.cancel_job.is_running(),
                            Button::new("Cancel job").kind(Kind::Danger).height(26.0),
                        )
                        .clicked()
                    {
                        view.confirm_cancel = Some(item.run_id.clone());
                    }
                }
            });

            // Clickable output files produced by this job.
            if !item.out_files.is_empty() {
                ui.add_space(6.0);
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = vec2(6.0, 4.0);
                    for file in item.out_files.iter().take(6) {
                        let path = PathBuf::from(file);
                        let name = path_file_name(file);
                        let exists = path.is_file();
                        let btn = ui
                            .add_enabled(
                                exists,
                                Button::new(&name)
                                    .icon(Icon::File)
                                    .kind(Kind::Normal)
                                    .height(24.0),
                            )
                            .on_hover_text(file);
                        if btn.clicked() {
                            *action_open = Some(path);
                        }
                    }
                    if item.out_files.len() > 6 {
                        ui.label(
                            RichText::new(format!("+{} more", item.out_files.len() - 6))
                                .small()
                                .color(theme::FAINT),
                        );
                    }
                });
            }

            // Lazy log output panel.
            if let Some(log_res) = view.logs.get(&item.run_id) {
                ui.add_space(6.0);
                match log_res {
                    Ok(rep) => {
                        egui::Frame::NONE
                            .fill(theme::BG)
                            .stroke(Stroke::new(1.0, theme::LINE))
                            .corner_radius(CornerRadius::same(4))
                            .inner_margin(egui::Margin::symmetric(8, 6))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                egui::ScrollArea::vertical()
                                    .id_salt(("render-log", &item.run_id))
                                    .max_height(150.0)
                                    .show(ui, |ui| {
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(&rep.text)
                                                    .font(theme::mono(11.0))
                                                    .color(theme::TEXT),
                                            )
                                            .selectable(true)
                                            .wrap(),
                                        );
                                    });
                            });
                    }
                    Err(e) => {
                        ui.label(
                            RichText::new(format!("Couldn't load logs: {e}"))
                                .small()
                                .color(theme::AMBER),
                        );
                    }
                }
            }
        });
    ui.add_space(4.0);
}

fn paint_detected_row(ui: &mut Ui, item: &DetectedProcessItem) {
    let (rect, response) = widgets::row(ui, ROW, Sense::hover());
    let painter = ui.painter_at(rect);
    if response.hovered() {
        painter.rect_filled(rect, CornerRadius::same(4), theme::HOVER);
    }

    let y = rect.center().y;
    let small = theme::regular(11.5);
    let mut x = rect.left() + 8.0;

    let dot_color = if item.outside_lock {
        theme::AMBER
    } else {
        theme::GREEN
    };
    painter.circle_filled(pos2(x + 6.0, y), 4.0, dot_color);
    x += 20.0;

    let right = rect.right() - 8.0;
    let mem_w = 72.0;
    if item.memory_bytes > 0 {
        widgets::text(
            &painter,
            pos2(right, y),
            Align2::RIGHT_CENTER,
            format_bytes(item.memory_bytes),
            small.clone(),
            theme::FAINT,
            mem_w,
        );
    }
    let comp_right = (right - mem_w - 8.0).max(x);
    let comp_w = 104.0_f32.min((comp_right - x).max(0.0));
    if comp_w >= 36.0 {
        widgets::text(
            &painter,
            pos2(comp_right, y),
            Align2::RIGHT_CENTER,
            item.computer.as_str(),
            small.clone(),
            theme::ACCENT,
            comp_w,
        );
    }
    let mid_right = (comp_right - comp_w - 8.0).max(x);

    let name_w = 180.0_f32.min((mid_right - x).max(0.0));
    widgets::text(
        &painter,
        pos2(x, y),
        Align2::LEFT_CENTER,
        item.name.as_str(),
        theme::semibold(12.5),
        theme::TEXT,
        name_w,
    );
    x += name_w + 8.0;

    let detail_w = (mid_right - x).max(0.0);
    if detail_w >= 28.0 {
        let mut text = item.kind.clone();
        if !item.detail.is_empty() {
            text.push_str(" · ");
            text.push_str(&item.detail);
        }
        if item.outside_lock {
            text.push_str(" · outside lock");
        }
        widgets::text(
            &painter,
            pos2(x, y),
            Align2::LEFT_CENTER,
            text,
            small,
            theme::MUTED,
            detail_w,
        );
    }

    response.on_hover_text(&item.hover);
}

fn paint_objects_grid(
    ui: &mut Ui,
    ctx: &egui::Context,
    objects: &[RenderedObject],
    thumbs_enabled: bool,
    thumbs: &mut ThumbCache,
    action_open: &mut Option<PathBuf>,
) {
    let avail = ui.available_width().max(160.0);
    let gap = 8.0;
    let card_w = ((avail - gap * 2.0) / 3.0).clamp(150.0, 210.0);
    let cols = ((avail + gap) / (card_w + gap)).floor().max(1.0) as usize;
    let thumb_h = 92.0;

    for row_items in objects.chunks(cols) {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = gap;
            for obj in row_items {
                paint_object_card(
                    ui,
                    ctx,
                    obj,
                    card_w,
                    thumb_h,
                    thumbs_enabled,
                    thumbs,
                    action_open,
                );
            }
        });
        ui.add_space(gap);
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_object_card(
    ui: &mut Ui,
    ctx: &egui::Context,
    obj: &RenderedObject,
    card_w: f32,
    thumb_h: f32,
    thumbs_enabled: bool,
    thumbs: &mut ThumbCache,
    action_open: &mut Option<PathBuf>,
) {
    let card_h = thumb_h + 52.0;
    let (rect, response) = ui.allocate_exact_size(vec2(card_w, card_h), Sense::click());
    let response = response.on_hover_cursor(CursorIcon::PointingHand);
    let painter = ui.painter_at(rect);

    let fill = if response.hovered() {
        theme::HOVER
    } else {
        theme::RAISED
    };
    let border = if response.has_focus() {
        Stroke::new(2.0, theme::ACCENT)
    } else if response.hovered() {
        Stroke::new(1.0, theme::LINE_STRONG)
    } else {
        Stroke::new(1.0, theme::LINE)
    };
    painter.rect(
        rect,
        CornerRadius::same(6),
        fill,
        border,
        StrokeKind::Inside,
    );

    // Preview well at top of card.
    let preview_rect = Rect::from_min_size(
        pos2(rect.left() + 6.0, rect.top() + 6.0),
        vec2(card_w - 12.0, thumb_h - 6.0),
    );
    painter.rect_filled(preview_rect, CornerRadius::same(4), theme::BG);

    let mut drew_image = false;
    let mut skip_note: Option<&str> = None;
    if thumbs_enabled && obj.supports_thumbnail() {
        match thumbs.touch_or_queue(ctx, &obj.path) {
            Some(ThumbState::Ready { texture, size, .. }) => {
                let [w, h] = *size;
                if w > 0 && h > 0 {
                    let scale =
                        (preview_rect.width() / w as f32).min(preview_rect.height() / h as f32);
                    let fit = vec2(w as f32 * scale, h as f32 * scale);
                    let at = Rect::from_center_size(preview_rect.center(), fit);
                    egui::Image::new((texture.id(), fit))
                        .corner_radius(3)
                        .paint_at(ui, at);
                    drew_image = true;
                }
            }
            Some(ThumbState::Skipped(why)) => {
                skip_note = Some(why);
            }
            Some(ThumbState::Failed) => {
                skip_note = Some("preview unavailable");
            }
            None => {
                skip_note = Some("loading…");
            }
        }
    }

    if !drew_image {
        let (fg, bg) = obj.category.colors();
        let tag = format!(
            "{} · {}",
            obj.category.badge(),
            obj.ext.to_ascii_uppercase()
        );
        let tag_rect = Rect::from_center_size(
            preview_rect.center() - vec2(0.0, if skip_note.is_some() { 7.0 } else { 0.0 }),
            vec2((preview_rect.width() - 16.0).min(108.0), 22.0),
        );
        painter.rect_filled(tag_rect, CornerRadius::same(11), bg);
        widgets::text(
            &painter,
            tag_rect.center(),
            Align2::CENTER_CENTER,
            tag,
            theme::semibold(11.0),
            fg,
            tag_rect.width() - 8.0,
        );
        if let Some(note) = skip_note {
            widgets::text(
                &painter,
                pos2(preview_rect.center().x, tag_rect.bottom() + 10.0),
                Align2::CENTER_CENTER,
                note,
                theme::regular(10.5),
                theme::FAINT,
                preview_rect.width() - 8.0,
            );
        }
    }

    // File name & metadata below preview.
    let text_left = rect.left() + 8.0;
    let text_w = (card_w - 16.0).max(20.0);
    widgets::text(
        &painter,
        pos2(text_left, preview_rect.bottom() + 12.0),
        Align2::LEFT_CENTER,
        obj.name.as_str(),
        theme::semibold(12.0),
        theme::TEXT,
        text_w,
    );

    let sub = format!(
        "{} · {}",
        if obj.job.is_empty() {
            obj.computer.as_str()
        } else {
            obj.job.as_str()
        },
        format_bytes(obj.size_bytes)
    );
    widgets::text(
        &painter,
        pos2(text_left, preview_rect.bottom() + 28.0),
        Align2::LEFT_CENTER,
        sub,
        theme::regular(11.0),
        theme::MUTED,
        text_w,
    );

    let hover = format!(
        "{}\nJob: {} ({})\nSize: {}\nClick to open · Right-click for folder",
        obj.path.display(),
        if obj.job.is_empty() { "—" } else { &obj.job },
        obj.computer,
        format_bytes(obj.size_bytes),
    );
    let response = response.on_hover_text(hover);
    response.context_menu(|ui| {
        if ui.button("Open file").clicked() {
            *action_open = Some(obj.path.clone());
            ui.close();
        }
        if let Some(parent) = obj.path.parent()
            && ui.button("Open folder").clicked()
        {
            *action_open = Some(parent.to_path_buf());
            ui.close();
        }
    });
    let activate = response.has_focus()
        && ui.input(|i| i.key_pressed(egui::Key::Enter) || i.key_pressed(egui::Key::Space));
    if response.clicked() || activate {
        *action_open = Some(obj.path.clone());
    }
}

fn discover_monitor_peers(
    cfg: Option<&PoolConfig>,
    local_name: &str,
    devices: &[crate::transport::PeerDevice],
) -> Vec<(dashboard::Peer, Option<String>)> {
    use std::net::IpAddr;

    let mut out = Vec::new();
    let mut known_keys = HashSet::new();
    let local_key = crate::transport::hint_key(local_name);
    if !local_key.is_empty() {
        known_keys.insert(local_key);
    }

    if let Some(c) = cfg {
        for excluded in &c.excluded {
            known_keys.insert(crate::transport::hint_key(excluded));
        }
        for w in &c.workers {
            let dev_key = crate::transport::hint_key(&w.device);
            let alias_key = crate::transport::hint_key(&w.name);
            if !w.enabled || c.is_excluded(&w.name) || c.is_excluded(&w.device) {
                known_keys.insert(dev_key);
                known_keys.insert(alias_key);
                continue;
            }
            if known_keys.contains(&dev_key) {
                continue;
            }
            known_keys.insert(dev_key.clone());
            known_keys.insert(alias_key);
            if let Some(host) = &w.host {
                known_keys.insert(crate::transport::hint_key(host));
                if let Ok(ip) = host.trim().parse::<IpAddr>() {
                    known_keys.insert(ip.to_string());
                }
            }
            out.push((
                dashboard::Peer {
                    device: w.device.to_ascii_lowercase(),
                    alias: w.name.clone(),
                    os: w.os.clone(),
                    response: None,
                    configured: true,
                },
                None,
            ));
        }
    }

    for d in devices {
        if !d.online || d.path == "offline" {
            continue;
        }
        let os = d.os.as_deref().unwrap_or("").trim().to_ascii_lowercase();
        if matches!(os.as_str(), "ios" | "android") {
            continue;
        }
        let Some(addr_str) = d.address.as_deref().map(str::trim) else {
            continue;
        };
        let Ok(ip) = addr_str.parse::<IpAddr>() else {
            continue;
        };
        if ip.is_loopback() {
            continue;
        }
        let ip_str = ip.to_string();
        let raw_key = crate::transport::hint_key(&d.name);
        let dns_key = d
            .dns_name
            .as_deref()
            .map(crate::transport::hint_key)
            .filter(|s| !s.is_empty());
        if known_keys.contains(&ip_str)
            || known_keys.contains(&raw_key)
            || dns_key.as_ref().is_some_and(|k| known_keys.contains(k))
        {
            known_keys.insert(ip_str);
            known_keys.insert(raw_key);
            if let Some(k) = dns_key {
                known_keys.insert(k);
            }
            continue;
        }
        let clean_raw = !raw_key.is_empty()
            && raw_key != "localhost"
            && raw_key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'));
        let display = if clean_raw {
            raw_key.clone()
        } else {
            dns_key.clone().unwrap_or_else(|| raw_key.clone())
        };
        if display.is_empty() {
            continue;
        }
        known_keys.insert(ip_str.clone());
        known_keys.insert(raw_key);
        known_keys.insert(display.clone());
        if let Some(k) = dns_key {
            known_keys.insert(k);
        }
        out.push((
            dashboard::Peer {
                device: display,
                alias: String::new(),
                os,
                response: None,
                configured: false,
            },
            Some(ip_str),
        ));
    }
    out
}

fn live_signature(guards: &HashMap<String, GuardSnapshot>) -> Vec<String> {
    let mut sig = Vec::new();
    for (node, snap) in guards {
        for j in &snap.running {
            sig.push(format!("{node}:r:{}:{}", j.run_id, j.status));
        }
        for w in &snap.waiting {
            sig.push(format!("{node}:w:{}", w.run_id));
        }
    }
    sig.sort_unstable();
    sig
}

fn merge_pool_jobs(
    guards: &HashMap<String, GuardSnapshot>,
    local_jobs: &JobsReport,
    remote_jobs: &JobsReport,
    local_name: &str,
) -> Vec<PoolJobItem> {
    let mut by_id: HashMap<String, PoolJobItem> = HashMap::new();

    // 1. Seed with known local & remote job records (have cmd, out_dir, out_files, exit_code).
    for rec in local_jobs
        .active
        .iter()
        .chain(local_jobs.recent.iter())
        .chain(remote_jobs.active.iter())
        .chain(remote_jobs.recent.iter())
    {
        let computer = if rec.target.eq_ignore_ascii_case("local") && !local_name.is_empty() {
            local_name.to_owned()
        } else {
            rec.target.clone()
        };
        let label = rec
            .label
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| rec.job.clone());
        let entry = PoolJobItem {
            run_id: rec.run_id.clone(),
            label,
            computer,
            status: rec.status.clone(),
            kind: rec.kind.clone().unwrap_or_default(),
            lane: rec.lane.clone().unwrap_or_default(),
            owner: rec.owner.clone().unwrap_or_default(),
            priority: None,
            pid: rec.pid,
            exit_code: rec.exit_code,
            rss_mib: None,
            reserved_ram_mib: None,
            reserved_vram_mib: None,
            whole_gpu: false,
            reason: None,
            queued_ms: rec.queued_ms,
            started_ms: rec.started_ms,
            finished_ms: rec.finished_ms,
            cmd: rec.cmd.clone(),
            error: rec.error.clone(),
            out_dir: rec.out_dir.clone(),
            out_files: rec.out_files.clone(),
            cancelable: matches!(rec.status.as_str(), "running" | "queued" | "waiting"),
        };
        by_id
            .entry(rec.run_id.clone())
            .and_modify(|existing| {
                if existing.out_files.is_empty() && !entry.out_files.is_empty() {
                    existing.out_files = entry.out_files.clone();
                }
                if existing.out_dir.is_none() && entry.out_dir.is_some() {
                    existing.out_dir = entry.out_dir.clone();
                }
                if existing.cmd.is_none() && entry.cmd.is_some() {
                    existing.cmd = entry.cmd.clone();
                }
                if existing.error.is_none() && entry.error.is_some() {
                    existing.error = entry.error.clone();
                }
                if existing.finished_ms.is_none() && entry.finished_ms.is_some() {
                    existing.finished_ms = entry.finished_ms;
                    existing.status = entry.status.clone();
                    existing.exit_code = entry.exit_code;
                }
            })
            .or_insert(entry);
    }

    // 2. Overlay authoritative live GuardSnapshot running & waiting jobs.
    for (node, snap) in guards {
        for j in &snap.running {
            let entry = by_id
                .entry(j.run_id.clone())
                .or_insert_with(|| PoolJobItem {
                    run_id: j.run_id.clone(),
                    label: j.job.clone(),
                    computer: node.clone(),
                    status: j.status.clone(),
                    kind: j.kind.clone(),
                    lane: j.lane.clone(),
                    owner: j.owner.clone(),
                    priority: Some(j.priority),
                    pid: Some(j.pid),
                    exit_code: None,
                    rss_mib: Some(j.rss_mib),
                    reserved_ram_mib: Some(j.reserved_ram_mib),
                    reserved_vram_mib: Some(j.reserved_vram_mib),
                    whole_gpu: j.whole_gpu,
                    reason: None,
                    queued_ms: j.started_ms,
                    started_ms: j.started_ms,
                    finished_ms: None,
                    cmd: None,
                    error: None,
                    out_dir: None,
                    out_files: Vec::new(),
                    cancelable: j.managed_by_pool,
                });
            entry.computer = node.clone();
            entry.status = j.status.clone();
            if !j.kind.is_empty() {
                entry.kind = j.kind.clone();
            }
            if !j.lane.is_empty() {
                entry.lane = j.lane.clone();
            }
            if !j.owner.is_empty() {
                entry.owner = j.owner.clone();
            }
            entry.priority = Some(j.priority);
            entry.pid = Some(j.pid);
            entry.rss_mib = Some(j.rss_mib);
            entry.reserved_ram_mib = Some(j.reserved_ram_mib);
            entry.reserved_vram_mib = Some(j.reserved_vram_mib);
            entry.whole_gpu = j.whole_gpu;
            if entry.started_ms.is_none() {
                entry.started_ms = j.started_ms;
            }
            entry.cancelable = j.managed_by_pool || entry.cancelable;
        }
        for w in &snap.waiting {
            let entry = by_id
                .entry(w.run_id.clone())
                .or_insert_with(|| PoolJobItem {
                    run_id: w.run_id.clone(),
                    label: w.job.clone(),
                    computer: node.clone(),
                    status: "queued".to_owned(),
                    kind: w.kind.clone(),
                    lane: String::new(),
                    owner: w.owner.clone(),
                    priority: Some(w.priority),
                    pid: None,
                    exit_code: None,
                    rss_mib: None,
                    reserved_ram_mib: Some(w.reserved_ram_mib),
                    reserved_vram_mib: Some(w.reserved_vram_mib),
                    whole_gpu: w.whole_gpu,
                    reason: Some(w.reason.clone()),
                    queued_ms: (w.queued_ms > 0).then_some(w.queued_ms),
                    started_ms: None,
                    finished_ms: None,
                    cmd: None,
                    error: None,
                    out_dir: None,
                    out_files: Vec::new(),
                    cancelable: true,
                });
            if !entry.status.eq_ignore_ascii_case("running") {
                entry.status = "queued".to_owned();
            }
            entry.computer = node.clone();
            entry.reserved_ram_mib = Some(w.reserved_ram_mib);
            entry.reserved_vram_mib = Some(w.reserved_vram_mib);
            entry.whole_gpu = w.whole_gpu;
            entry.reason = Some(w.reason.clone());
            entry.cancelable = true;
        }
    }

    let mut list: Vec<PoolJobItem> = by_id.into_values().collect();
    list.sort_by(|a, b| {
        status_sort_rank(&a.status)
            .cmp(&status_sort_rank(&b.status))
            .then_with(|| b.sort_time_ms().cmp(&a.sort_time_ms()))
            .then_with(|| a.run_id.cmp(&b.run_id))
    });
    list
}

fn status_sort_rank(status: &str) -> u8 {
    match status {
        "running" => 0,
        "paused" => 1,
        "queued" | "waiting" => 2,
        _ => 3,
    }
}

fn collect_detected_processes(guards: &HashMap<String, GuardSnapshot>) -> Vec<DetectedProcessItem> {
    let mut out = Vec::new();
    let mut nodes: Vec<(&String, &GuardSnapshot)> = guards.iter().collect();
    nodes.sort_by(|a, b| a.0.cmp(b.0));
    for (node, snap) in nodes {
        for ext in &snap.external_heavy {
            let label = if ext.process_count > 1 {
                format!("{}x {}", ext.process_count, ext.group)
            } else {
                ext.group.clone()
            };
            let kind = match ext.group.to_ascii_lowercase().as_str() {
                "blender" => "render",
                "bob" => "bob",
                "unreal" => "unreal",
                "llm" => "llm",
                "voice" => "voice",
                "ffmpeg" => "encode",
                "cargo" => "build",
                _ => "compute",
            };
            let detail = if ext.sample_cmd.is_empty() {
                "report-only".to_owned()
            } else {
                compact_inline(&ext.sample_cmd)
            };
            let hover = format!(
                "{label} on {node} — {} MiB{}",
                ext.rss_mib,
                if ext.sample_cmd.is_empty() {
                    String::new()
                } else {
                    format!("\n{}", ext.sample_cmd)
                }
            );
            out.push(DetectedProcessItem {
                computer: node.clone(),
                name: label,
                kind: kind.to_owned(),
                detail,
                memory_bytes: ext.rss_mib * 1024 * 1024,
                outside_lock: ext.outside_lock,
                hover,
            });
        }
    }

    out.sort_by(|a, b| {
        b.memory_bytes
            .cmp(&a.memory_bytes)
            .then_with(|| a.name.cmp(&b.name))
    });
    out
}

pub(super) fn classify_rendered_object(path: &Path) -> Option<(ObjectCategory, String)> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    let cat = match ext.as_str() {
        "png" | "jpg" | "jpeg" | "webp" | "exr" | "hdr" | "tif" | "tiff" | "bmp" | "gif" => {
            ObjectCategory::Image
        }
        "glb" | "gltf" | "obj" | "fbx" | "usd" | "usdz" | "usda" | "usdc" | "stl" | "ply"
        | "blend" => ObjectCategory::Model3D,
        "mp4" | "webm" | "mov" | "mkv" => ObjectCategory::Video,
        "wav" | "wave" | "flac" | "ogg" | "oga" | "opus" | "mp3" | "m4a" | "aac" | "aif"
        | "aiff" => ObjectCategory::Audio,
        _ => return None,
    };
    Some((cat, ext))
}

fn collect_rendered_objects(
    local_jobs: &JobsReport,
    remote_jobs: &JobsReport,
    staging_root: &str,
    local_name: &str,
) -> Vec<RenderedObject> {
    let mut seen: HashSet<PathBuf> = HashSet::new();
    let mut objects = Vec::new();

    // Job records cap their output lists and omit in-progress files. Read only
    // local output directories, including results that have been pulled here.
    let mut scanned = HashSet::new();
    for rec in local_jobs.active.iter().chain(&local_jobs.recent) {
        if let Some(dir) = rec
            .out_dir
            .as_deref()
            .filter(|d| Path::new(d).is_absolute())
            && scanned.insert(dir)
        {
            let computer = if rec.target.eq_ignore_ascii_case("local") {
                local_name
            } else {
                &rec.target
            };
            scan_out_dir(
                Path::new(dir),
                &rec.job,
                computer,
                2,
                &mut seen,
                &mut objects,
            );
        }
    }

    // Also include individual outputs without a local directory.
    for rec in local_jobs
        .recent
        .iter()
        .chain(local_jobs.active.iter())
        .chain(remote_jobs.recent.iter())
        .chain(remote_jobs.active.iter())
    {
        let comp = if rec.target.eq_ignore_ascii_case("local") && !local_name.is_empty() {
            local_name
        } else {
            rec.target.as_str()
        };
        for file in &rec.out_files {
            push_rendered_object(Path::new(file), &rec.job, comp, &mut seen, &mut objects);
        }
    }

    // Bounded scan of local `~/<staging_root>/` job output folders (for worker hosts
    //    like Windows room-pc where renders live in `~/rl-renders/<job>/runs/*/out`).
    if let Some(home) = crate::pool::home_dir() {
        let root = home.join(staging_root);
        scan_staging_root_objects(&root, local_name, &mut seen, &mut objects);
    }

    objects.sort_by(|a, b| {
        b.modified_ms
            .cmp(&a.modified_ms)
            .then_with(|| a.name.cmp(&b.name))
    });
    objects.truncate(MAX_FRAMES);
    objects
}

fn scan_staging_root_objects(
    root: &Path,
    computer: &str,
    seen: &mut HashSet<PathBuf>,
    out: &mut Vec<RenderedObject>,
) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    let mut job_dirs: Vec<(SystemTime, PathBuf, String)> = entries
        .flatten()
        .filter_map(|e| {
            let path = e.path();
            if !path.is_dir() {
                return None;
            }
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with('_') || name.starts_with('.') {
                return None;
            }
            let mtime = fs::metadata(&path)
                .and_then(|m| m.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            Some((mtime, path, name))
        })
        .collect();
    job_dirs.sort_by_key(|a| std::cmp::Reverse(a.0));

    for (_, job_dir, job_name) in job_dirs.into_iter().take(MAX_SCAN_DIRS) {
        let legacy_out = job_dir.join("out");
        if legacy_out.is_dir() {
            scan_out_dir(&legacy_out, &job_name, computer, 2, seen, out);
        }
        let runs_dir = job_dir.join("runs");
        if let Ok(runs) = fs::read_dir(&runs_dir) {
            let mut run_outs: Vec<(SystemTime, PathBuf)> = runs
                .flatten()
                .filter_map(|e| {
                    let out_dir = e.path().join("out");
                    if !out_dir.is_dir() {
                        return None;
                    }
                    let mtime = fs::metadata(&out_dir)
                        .and_then(|m| m.modified())
                        .unwrap_or(SystemTime::UNIX_EPOCH);
                    Some((mtime, out_dir))
                })
                .collect();
            run_outs.sort_by_key(|a| std::cmp::Reverse(a.0));
            for (_, out_dir) in run_outs.into_iter().take(4) {
                scan_out_dir(&out_dir, &job_name, computer, 2, seen, out);
            }
        }
    }
}

fn scan_out_dir(
    dir: &Path,
    job_name: &str,
    computer: &str,
    depth_left: usize,
    seen: &mut HashSet<PathBuf>,
    out: &mut Vec<RenderedObject>,
) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten().take(MAX_FRAMES) {
        if out.len() >= MAX_FRAMES * 2 {
            break;
        }
        let path = entry.path();
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_symlink() {
            continue;
        }
        if kind.is_dir() {
            if depth_left > 0 {
                scan_out_dir(&path, job_name, computer, depth_left - 1, seen, out);
            }
        } else {
            push_rendered_object(&path, job_name, computer, seen, out);
        }
    }
}

fn push_rendered_object(
    path: &Path,
    job_name: &str,
    computer: &str,
    seen: &mut HashSet<PathBuf>,
    out: &mut Vec<RenderedObject>,
) {
    let Some((category, ext)) = classify_rendered_object(path) else {
        return;
    };
    let Ok(meta) = fs::metadata(path) else {
        return;
    };
    if !meta.is_file() {
        return;
    }
    let key = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    if !seen.insert(key.clone()) {
        return;
    }
    let name = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string());
    let modified_ms = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_millis() as u64);
    out.push(RenderedObject {
        path: crate::util::simplify(key),
        name,
        ext,
        category,
        job: job_name.to_owned(),
        computer: if computer.is_empty() {
            "local".to_owned()
        } else {
            computer.to_owned()
        },
        size_bytes: meta.len(),
        modified_ms,
    });
}

/// Decodes and downscales a PNG/JPEG file to at most `THUMB_MAX_W x THUMB_MAX_H`
/// RGBA on a worker thread, rejecting oversized files/dimensions before decode.
fn decode_thumbnail(path: &Path) -> ThumbDecodeResult {
    let Ok(meta) = fs::metadata(path) else {
        return ThumbDecodeResult::Failed;
    };
    if meta.len() == 0 {
        return ThumbDecodeResult::Failed;
    }
    if meta.len() > MAX_DECODE_BYTES {
        return ThumbDecodeResult::Skipped("large file");
    }
    let Ok(reader) = image::ImageReader::open(path) else {
        return ThumbDecodeResult::Failed;
    };
    let Ok(reader) = reader.with_guessed_format() else {
        return ThumbDecodeResult::Failed;
    };
    if let Ok((w, h)) = reader.into_dimensions() {
        if w == 0 || h == 0 {
            return ThumbDecodeResult::Failed;
        }
        if w > MAX_DECODE_DIM || h > MAX_DECODE_DIM {
            return ThumbDecodeResult::Skipped("too wide");
        }
    }
    let Ok(reader) = image::ImageReader::open(path) else {
        return ThumbDecodeResult::Failed;
    };
    let Ok(reader) = reader.with_guessed_format() else {
        return ThumbDecodeResult::Failed;
    };
    let Ok(img) = reader.decode() else {
        return ThumbDecodeResult::Failed;
    };
    let thumb = if img.width() > THUMB_MAX_W || img.height() > THUMB_MAX_H {
        img.resize(
            THUMB_MAX_W,
            THUMB_MAX_H,
            image::imageops::FilterType::Triangle,
        )
    } else {
        img
    };
    let rgba = thumb.to_rgba8();
    let (width, height) = rgba.dimensions();
    ThumbDecodeResult::Decoded {
        rgba: rgba.into_raw(),
        width: width as usize,
        height: height as usize,
    }
}

fn job_timing_text(item: &PoolJobItem, now: u64) -> String {
    if item.is_active() {
        if let Some(start) = item.started_ms.or(item.queued_ms) {
            return age_text(Duration::from_millis(now.saturating_sub(start)));
        }
        return item.status.clone();
    }
    if let (Some(start), Some(end)) = (item.started_ms, item.finished_ms) {
        return duration_ms(end.saturating_sub(start));
    }
    if let Some(ts) = item.finished_ms.or(item.started_ms).or(item.queued_ms) {
        return age_text(Duration::from_millis(now.saturating_sub(ts)));
    }
    String::new()
}

fn path_file_name(raw: &str) -> String {
    raw.rsplit(['/', '\\'])
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or(raw)
        .to_owned()
}

fn compact_inline(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn format_mib(mib: u64) -> String {
    if mib >= 1024 {
        format!("{:.1} GB", mib as f64 / 1024.0)
    } else {
        format!("{mib} MB")
    }
}

fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.1} GB", b / GIB)
    } else if b >= MIB {
        format!("{:.1} MB", b / MIB)
    } else if b >= KIB {
        format!("{:.0} KB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

fn ago(age: Duration) -> String {
    format!("{} ago", age_text(age))
}

fn age_text(age: Duration) -> String {
    let s = age.as_secs();
    match s {
        0..60 => format!("{s} s"),
        60..3600 => format!("{} min", s / 60),
        3600..86_400 => format!("{} h", s / 3600),
        _ => format!("{} d", s / 86_400),
    }
}

fn duration_ms(ms: u64) -> String {
    if ms < 1000 {
        format!("{ms} ms")
    } else if ms < 60_000 {
        format!("{:.1} s", ms as f64 / 1000.0)
    } else {
        format!("{} min {} s", ms / 60_000, ms / 1000 % 60)
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pool::guard::{ExternalHeavyGroup, GuardPolicy, ManagedJobInfo, WaitingJobInfo};
    use crate::pool::jobs::JobRecord;

    pub(super) fn sample_guard(node: &str) -> GuardSnapshot {
        GuardSnapshot {
            version: Some(crate::update::VERSION.into()),
            pool_enabled: Some(true),
            pool_generation: Some(0),
            job_scope: Some(crate::pool::participation::JobScope::All),
            node: node.into(),
            os: "windows".into(),
            cpu_count: 16,
            cpu_percent: Some(42),
            updated_ms: 10_000,
            state: GuardState::Ok,
            holding_new_jobs: false,
            policy: GuardPolicy::for_machine(Some(32_768)),
            ram_total_mib: Some(32_768),
            ram_free_mib: Some(14_000),
            commit_total_mib: None,
            commit_free_mib: None,
            reserved_ram_mib: 2560,
            effective_ram_free_mib: Some(12_000),
            gpu_name: Some("NVIDIA GeForce RTX 5060 Ti".into()),
            vram_total_mib: Some(8192),
            vram_free_mib: Some(4200),
            reserved_vram_mib: 3500,
            effective_vram_free_mib: Some(4200),
            gpu_exclusive_busy: false,
            memory_pressure_full_avg10: None,
            heavy_lock_held: true,
            running: vec![ManagedJobInfo {
                submitted_by: None,
                run_id: "hero-1".into(),
                job: "hero-render".into(),
                owner: "alice".into(),
                priority: 50,
                kind: "render".into(),
                lane: "gpu".into(),
                status: "running".into(),
                pid: 4242,
                pgid: 4242,
                rss_mib: 2200,
                reserved_ram_mib: 2560,
                reserved_vram_mib: 3500,
                memory_limit_mib: Some(12_288),
                managed_by_pool: true,
                whole_gpu: false,
                started_ms: Some(9_000),
            }],
            waiting: vec![WaitingJobInfo {
                submitted_by: None,
                run_id: "hero-2".into(),
                job: "turntable".into(),
                owner: "bob".into(),
                priority: 40,
                kind: "render".into(),
                lane: "gpu".into(),
                reserved_ram_mib: 2560,
                reserved_vram_mib: 3500,
                whole_gpu: false,
                reason: "queued for worker lane".into(),
                queued_ms: 9_500,
            }],
            external_heavy: vec![ExternalHeavyGroup {
                group: "unreal".into(),
                process_count: 1,
                rss_mib: 5120,
                outside_lock: true,
                sample_cmd: "UnrealEditor.exe".into(),
            }],
            external_heavy_total_mib: 5120,
            last_action: None,
            last_action_ms: None,
            recent_events: Vec::new(),
        }
    }

    #[test]
    fn merge_pool_jobs_combines_live_guard_and_finished_records_without_duplicates() {
        let mut guards = HashMap::new();
        guards.insert("room-pc".into(), sample_guard("room-pc"));
        let local = JobsReport {
            active: vec![],
            recent: vec![
                JobRecord {
                    run_id: "hero-1".into(),
                    job: "hero-render".into(),
                    target: "room-pc".into(),
                    status: "running".into(),
                    kind: Some("render".into()),
                    lane: Some("gpu".into()),
                    pid: Some(4242),
                    exit_code: None,
                    started_ms: Some(9_000),
                    finished_ms: None,
                    log_file: None,
                    owner: Some("alice".into()),
                    label: Some("hero-render".into()),
                    cmd: Some("blender -b scene.blend".into()),
                    queued_ms: Some(8_900),
                    error: None,
                    out_dir: Some("/tmp/out".into()),
                    out_files: vec![],
                    markdown_images: vec![],
                },
                JobRecord {
                    run_id: "done-1".into(),
                    job: "props-bake".into(),
                    target: "local".into(),
                    status: "done".into(),
                    kind: Some("bake".into()),
                    lane: Some("local".into()),
                    pid: None,
                    exit_code: Some(0),
                    started_ms: Some(5_000),
                    finished_ms: Some(7_500),
                    log_file: None,
                    owner: Some("alice".into()),
                    label: Some("props-bake".into()),
                    cmd: None,
                    queued_ms: Some(4_900),
                    error: None,
                    out_dir: Some("/tmp/bake".into()),
                    out_files: vec!["/tmp/bake/albedo.png".into()],
                    markdown_images: vec![],
                },
            ],
        };
        let remote = JobsReport {
            active: vec![],
            recent: vec![],
        };

        let merged = merge_pool_jobs(&guards, &local, &remote, "ubuntu");
        assert_eq!(merged.len(), 3);
        assert_eq!(merged[0].run_id, "hero-1");
        assert_eq!(merged[0].rss_mib, Some(2200));
        assert_eq!(merged[0].cmd.as_deref(), Some("blender -b scene.blend"));
        assert_eq!(merged[1].run_id, "hero-2");
        assert_eq!(merged[1].status, "queued");
        assert_eq!(merged[2].run_id, "done-1");
        assert_eq!(merged[2].computer, "ubuntu");
    }

    #[test]
    fn classify_and_scan_rendered_objects_picks_images_models_and_videos() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("scene/runs/r1/out");
        fs::create_dir_all(&out).unwrap();
        fs::write(out.join("beauty.png"), b"png").unwrap();
        fs::write(out.join("chair.glb"), b"glb").unwrap();
        fs::write(out.join("turntable.mp4"), b"mp4").unwrap();
        fs::write(out.join("job.log"), b"ignored").unwrap();

        let mut seen = HashSet::new();
        let mut objects = Vec::new();
        scan_staging_root_objects(dir.path(), "room-pc", &mut seen, &mut objects);
        assert_eq!(objects.len(), 3);
        assert!(
            objects
                .iter()
                .any(|o| o.name == "beauty.png" && o.category == ObjectCategory::Image)
        );
        assert!(
            objects
                .iter()
                .any(|o| o.name == "chair.glb" && o.category == ObjectCategory::Model3D)
        );
        assert!(
            objects
                .iter()
                .any(|o| o.name == "turntable.mp4" && o.category == ObjectCategory::Video)
        );
    }

    #[test]
    fn scanned_voice_takes_get_audio_cards_without_image_previews() {
        let dir = tempfile::tempdir().unwrap();
        let takes = dir.path().join("dialogue/runs/r1/out/takes");
        fs::create_dir_all(&takes).unwrap();
        let formats = ["WAV", "flac", "ogg", "mp3", "opus", "m4a"];
        for ext in formats {
            fs::write(takes.join(format!("line_001.{ext}")), b"audio").unwrap();
        }
        fs::write(takes.join("line_001.wav.tmp"), b"partial").unwrap();

        let mut objects = Vec::new();
        scan_staging_root_objects(dir.path(), "room-pc", &mut HashSet::new(), &mut objects);
        assert_eq!(objects.len(), formats.len());
        for take in objects {
            assert_eq!(take.category, ObjectCategory::Audio);
            assert_eq!(take.ext, take.ext.to_ascii_lowercase());
            assert_eq!(take.job, "dialogue");
            assert!(!take.supports_thumbnail());
        }
    }

    #[test]
    fn decode_thumbnail_downscales_png_within_bounds() {
        let dir = tempfile::tempdir().unwrap();
        let img_path = dir.path().join("render.png");
        let buf: image::RgbaImage = image::ImageBuffer::from_fn(320, 200, |x, y| {
            image::Rgba([(x % 256) as u8, (y % 256) as u8, 128, 255])
        });
        buf.save(&img_path).unwrap();

        match decode_thumbnail(&img_path) {
            ThumbDecodeResult::Decoded {
                rgba,
                width,
                height,
            } => {
                assert!(width <= THUMB_MAX_W as usize && height <= THUMB_MAX_H as usize);
                assert_eq!(rgba.len(), width * height * 4);
            }
            other => panic!(
                "expected Decoded thumbnail, got {:?}",
                matches!(other, ThumbDecodeResult::Failed)
            ),
        }
    }

    #[test]
    fn monitor_pages_show_guard_failures_jobs_and_settings() {
        let ctx = egui::Context::default();
        let mut app = Gui::new(
            &eframe::CreationContext::_new_kittest(ctx.clone()),
            Default::default(),
        )
        .unwrap();
        let local = app.local_name.to_ascii_lowercase();
        app.renders.heard_fast = Some(Instant::now());
        app.renders.asked_fast = Some(Instant::now());
        app.renders.remote_loaded = true;
        app.renders
            .guards
            .insert(local.clone(), sample_guard(&local));
        app.renders.peers.push(dashboard::Peer {
            device: "peer".into(),
            alias: "studio".into(),
            os: "windows".into(),
            response: None,
            configured: true,
        });
        assert_eq!(app.renders.page, Page::Connections);
        assert!(app.renders.on_node("STUDIO", "peer"));
        for (page, label) in [
            (Page::Connections, "Guard unavailable"),
            (Page::Frames, "Rendered frames"),
            (Page::Timeline, "Job timeline"),
            (Page::Settings, "Monitor preferences"),
        ] {
            app.renders.page = page;
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(640.0, 460.0))),
                    ..Default::default()
                },
                |ui| app.renders_well(ui, ui.available_rect_before_wrap()),
            );
            output.textures_delta.clear();
            assert!(
                output
                    .shapes
                    .iter()
                    .any(|s| matches!(&s.shape,egui::Shape::Text(t) if t.galley.job.text==label)),
                "missing {label} on {page:?}"
            );
        }
    }

    #[test]
    fn renders_well_paints_pool_strip_jobs_detected_processes_and_objects() {
        let ctx = egui::Context::default();
        theme::apply(&ctx);
        let mut app = Gui::new(
            &eframe::CreationContext::_new_kittest(ctx.clone()),
            Default::default(),
        )
        .unwrap();
        app.renders.page = Page::Jobs;
        app.renders.heard_fast = Some(Instant::now());
        app.renders.asked_fast = Some(Instant::now());
        app.renders.remote_loaded = true;
        app.renders
            .guards
            .insert("room-pc".into(), sample_guard("room-pc"));
        app.renders.objects.push(RenderedObject {
            path: PathBuf::from("/tmp/chair.glb"),
            name: "chair.glb".into(),
            ext: "glb".into(),
            category: ObjectCategory::Model3D,
            job: "hero-render".into(),
            computer: "room-pc".into(),
            size_bytes: 2_400_000,
            modified_ms: 10_000,
        });

        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(920.0, 520.0))),
                ..Default::default()
            },
            |ui| {
                let rect = Rect::from_min_size(egui::Pos2::ZERO, vec2(920.0, 520.0));
                app.renders_well(ui, rect);
            },
        );
        output.textures_delta.clear();
        let texts: Vec<_> = output
            .shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                egui::Shape::Text(text) => Some(text.galley.job.text.clone()),
                _ => None,
            })
            .collect();
        assert!(
            texts.iter().any(|t| t.contains("room-pc: OK")),
            "expected pool load guard pill; got {texts:?}"
        );
        assert!(
            texts.iter().any(|t| t == "hero-render"),
            "expected active pool job row; got {texts:?}"
        );
        assert!(
            texts.iter().any(|t| t == "unreal"),
            "expected detected host process row; got {texts:?}"
        );
        assert!(
            texts.iter().any(|t| t == "chair.glb"),
            "expected rendered object card; got {texts:?}"
        );
    }

    #[test]
    fn discover_monitor_peers_includes_online_tailscale_desktops_without_pool_json() {
        let devices = vec![
            crate::transport::PeerDevice {
                name: "Windows-PC".into(),
                dns_name: Some("windows-pc.tailnet.ts.net".into()),
                address: Some("100.84.147.92".into()),
                os: Some("windows".into()),
                online: true,
                path: "direct".into(),
            },
            crate::transport::PeerDevice {
                name: "wong2014-MS-7D14".into(),
                dns_name: Some("wong2014-ms-7d14.tailnet.ts.net".into()),
                address: Some("100.86.235.83".into()),
                os: Some("linux".into()),
                online: true,
                path: "direct".into(),
            },
            crate::transport::PeerDevice {
                name: "Wong\u{2019}s MacBook Air".into(),
                dns_name: Some("wongs-macbook-air.tailnet.ts.net".into()),
                address: Some("100.78.134.53".into()),
                os: Some("macOS".into()),
                online: true,
                path: "direct".into(),
            },
            crate::transport::PeerDevice {
                name: "localhost".into(),
                dns_name: Some("iphone-15.tailnet.ts.net".into()),
                address: Some("100.95.114.15".into()),
                os: Some("iOS".into()),
                online: true,
                path: "tailscale".into(),
            },
            crate::transport::PeerDevice {
                name: "RBN".into(),
                dns_name: Some("rbn.tailnet.ts.net".into()),
                address: Some("100.126.31.26".into()),
                os: Some("windows".into()),
                online: false,
                path: "offline".into(),
            },
        ];

        let peers = discover_monitor_peers(None, "windows-pc", &devices);
        assert_eq!(peers.len(), 2);
        assert_eq!(peers[0].0.device, "wong2014-ms-7d14");
        assert_eq!(peers[0].0.os, "linux");
        assert!(!peers[0].0.configured);
        assert_eq!(peers[0].1.as_deref(), Some("100.86.235.83"));
        assert_eq!(peers[1].0.device, "wongs-macbook-air");
        assert_eq!(peers[1].0.os, "macos");
        assert!(!peers[1].0.configured);
        assert_eq!(peers[1].1.as_deref(), Some("100.78.134.53"));
    }
}
