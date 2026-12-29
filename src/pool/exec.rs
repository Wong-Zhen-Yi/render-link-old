//! Local + remote task execution and dynamic work-stealing `cl map` engine.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail, ensure};
use serde::Serialize;
use serde_json::json;
use tokio::process::Command;
use tokio::sync::Mutex;
use tokio::task::JoinSet;

use super::guard::{self, JobResources, LocalLane, WaitingGuard, WaitingReservation};
use super::workloads::{infer_kind, is_unreal_job};
use super::{
    LockMode, PoolConfig, WorkerConfig, current_exe_or_cl, gather_for, hide_window, home_dir,
    local_memory_mib, participation,
};
use crate::util::Route;

/// How long `pool run` waits in the queue by default.
pub const RUN_WAIT_SECS: u64 = 300;
/// How long a submitted job may wait in the queue by default. Detached jobs
/// queue behind long renders, so giving up after minutes loses work.
pub const SUBMIT_WAIT_SECS: u64 = 86_400;

pub(super) const DEFAULT_EXCLUDES: &[&str] = &[
    ".git",
    "__pycache__",
    "*.pyc",
    "node_modules",
    ".venv",
    "venv",
    "target",
    ".mypy_cache",
    ".pytest_cache",
    ".ruff_cache",
    ".DS_Store",
];

const OUTPUT_HEAD_BYTES: usize = 4 * 1024;
const OUTPUT_TAIL_BYTES: usize = 12 * 1024;
const MAX_OUT_FILES: usize = 50;

#[derive(Debug, Clone)]
pub struct RunOptions {
    pub target: String,
    pub via: Route,
    pub job: Option<String>,
    pub sync_in: Vec<PathBuf>,
    pub files: Vec<PathBuf>,
    pub excludes: Vec<String>,
    pub sync_delete: bool,
    pub checksum: bool,
    pub out: Option<PathBuf>,
    pub shared_dir: Option<String>,
    pub cwd: Option<String>,
    pub env: HashMap<String, String>,
    pub lock: LockMode,
    pub gpu_slots: u8,
    pub kind: Option<String>,
    pub py_env: Option<String>,
    pub py_deps: Vec<String>,
    pub wait_secs: u64,
    pub timeout_secs: Option<u64>,
    pub local_min_free_mib: u64,
    pub reserve_ram_mib: Option<u64>,
    pub reserve_vram_mib: Option<u64>,
    pub memory_limit_mib: Option<u64>,
    pub priority: Option<u8>,
    pub owner: Option<String>,
    pub whole_gpu: bool,
    pub keep_remote: bool,
    pub dry_run: bool,
    /// When true (MCP mode), capture child stdout/stderr instead of writing to
    /// this process's stdio stream (which carries JSON-RPC frames).
    pub capture_output: bool,
    pub command: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ResourcePlan {
    pub kind: String,
    pub target: String,
    pub lock: LockMode,
    #[serde(flatten)]
    pub resources: JobResources,
}

impl RunOptions {
    // Resolve auto before sending the worker spec so the local scheduler,
    // dry run and remote worker agree even across versions.
    pub(super) fn effective_lock(&self, resources: &JobResources) -> LockMode {
        match self.lock {
            LockMode::None => LockMode::None,
            _ if resources.whole_gpu => LockMode::Gpu,
            LockMode::Auto if resources.reserve_vram_mib > 0 => LockMode::Gpu,
            LockMode::Auto => LockMode::Cpu,
            mode => mode,
        }
    }

    fn plan(&self, remote: bool) -> ResourcePlan {
        let resources = job_resources_for(
            self,
            if remote {
                Some(32_768)
            } else {
                local_memory_mib().0
            },
        );
        ResourcePlan {
            kind: infer_kind(&self.command, self.kind.as_deref()),
            target: self.target.clone(),
            lock: self.effective_lock(&resources),
            resources,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct RunReport {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan: Option<ResourcePlan>,
    pub target: String,
    pub job: String,
    pub run_id: String,
    pub exit_code: i32,
    pub elapsed_s: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stdout: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stderr: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stdout_truncated: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stderr_truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub out_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub out_files: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub markdown_images: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct MapOptions {
    pub items: Vec<String>,
    pub chunk_size: usize,
    pub split: bool,
    pub room_workers: usize,
    pub retries: u32,
    pub fail_fast: bool,
    pub run: RunOptions,
}

#[derive(Debug, Clone, Serialize)]
pub struct ChunkFailure {
    pub chunk: usize,
    pub items: Vec<String>,
    pub node: String,
    pub exit_code: i32,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct MapReport {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan: Option<ResourcePlan>,
    pub ok: bool,
    pub job: String,
    pub total_items: usize,
    pub total_chunks: usize,
    pub completed_by_node: HashMap<String, usize>,
    pub failed_chunks: usize,
    pub failures: Vec<ChunkFailure>,
    pub elapsed_s: f64,
}

/// Expands items from `--items`, `--items-file`, `--glob`, and `--range`.
pub fn expand_item_list(
    raw_items: &[String],
    items_file: Option<&str>,
    glob_pattern: Option<&str>,
    range_spec: Option<&str>,
) -> Result<Vec<String>> {
    let mut items = Vec::new();
    for raw in raw_items {
        for part in raw.split(',') {
            let trimmed = part.trim();
            if !trimmed.is_empty() {
                items.push(trimmed.to_owned());
            }
        }
    }
    if let Some(file_arg) = items_file {
        let text = if file_arg == "-" {
            use std::io::Read;
            let mut buf = String::new();
            std::io::stdin()
                .read_to_string(&mut buf)
                .context("could not read items from stdin")?;
            buf
        } else {
            std::fs::read_to_string(file_arg)
                .with_context(|| format!("could not read items file `{file_arg}`"))?
        };
        for line in text.lines() {
            let trimmed = line.trim();
            if !trimmed.is_empty() && !trimmed.starts_with('#') {
                items.push(trimmed.to_owned());
            }
        }
    }
    if let Some(pat) = glob_pattern {
        let mut matched = expand_glob(pat)?;
        matched.sort();
        items.extend(matched);
    }
    if let Some(spec) = range_spec {
        items.extend(expand_range(spec)?);
    }
    ensure!(
        !items.is_empty(),
        "supply at least one item via --items, --items-file, --glob, or --range"
    );
    Ok(items)
}

/// Parses `START..END` (inclusive) or `START..END:STEP` (e.g. `1..16` or `0..100:10`).
pub fn expand_range(spec: &str) -> Result<Vec<String>> {
    let (range_part, step_part) = match spec.split_once(':') {
        Some((r, s)) => (r, Some(s)),
        None => (spec, None),
    };
    let (start_s, end_s) = range_part.split_once("..").with_context(|| {
        format!("invalid range `{spec}`: expected START..END or START..END:STEP")
    })?;
    let start: i64 = start_s
        .trim()
        .parse()
        .with_context(|| format!("invalid range start `{start_s}`"))?;
    let end: i64 = end_s
        .trim()
        .parse()
        .with_context(|| format!("invalid range end `{end_s}`"))?;
    let step: i64 = match step_part {
        Some(s) => s
            .trim()
            .parse()
            .with_context(|| format!("invalid range step `{s}`"))?,
        None => 1,
    };
    ensure!(step > 0, "range step must be > 0");
    ensure!(start <= end, "range start ({start}) must be <= end ({end})");
    let count = ((end - start) / step) + 1;
    ensure!(
        count <= 100_000,
        "range too large ({count} items; max 100000)"
    );
    let mut out = Vec::with_capacity(count as usize);
    let mut cur = start;
    while cur <= end {
        out.push(cur.to_string());
        cur += step;
    }
    Ok(out)
}

/// Matches files in a directory with simple `*` and `?` wildcards (e.g. `./frames/*.png`).
pub fn expand_glob(pattern: &str) -> Result<Vec<String>> {
    let path = Path::new(pattern);
    let (dir, file_pat) = match (path.parent(), path.file_name()) {
        (Some(d), Some(name)) => {
            let d = if d.as_os_str().is_empty() {
                Path::new(".")
            } else {
                d
            };
            (d, name.to_string_lossy().into_owned())
        }
        _ => bail!("invalid glob pattern `{pattern}`"),
    };
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).with_context(|| {
        format!(
            "could not read directory `{}` for glob `{pattern}`",
            dir.display()
        )
    })? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if wildcard_match(&file_pat, &name) {
            out.push(entry.path().to_string_lossy().into_owned());
        }
    }
    Ok(out)
}

fn wildcard_match(pattern: &str, text: &str) -> bool {
    let (p, t): (Vec<char>, Vec<char>) = (pattern.chars().collect(), text.chars().collect());
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star, mut match_ti) = (None::<usize>, 0usize);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            pi += 1;
            match_ti = ti;
        } else if let Some(s) = star {
            pi = s + 1;
            match_ti += 1;
            ti = match_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

pub fn expand_chunk_tokens(tmpl: &[String], chunk_idx: usize, chunk: &[String]) -> Vec<String> {
    let first = chunk.first().map(String::as_str).unwrap_or("");
    let stem = Path::new(first)
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| first.to_owned());
    let item_val = if chunk.len() == 1 {
        first.to_owned()
    } else {
        chunk.join(",")
    };
    let items_csv = chunk.join(",");
    let items_space = chunk.join(" ");
    let chunk_s = chunk_idx.to_string();
    tmpl.iter()
        .map(|tok| {
            tok.replace("{item}", &item_val)
                .replace("{item_stem}", &stem)
                .replace("{items_csv}", &items_csv)
                .replace("{items_space}", &items_space)
                .replace("{chunk}", &chunk_s)
                .replace("{index}", &chunk_s)
        })
        .collect()
}

pub(super) fn validate_job_name(name: &str) -> Result<()> {
    ensure!(
        !name.is_empty()
            && name.len() <= 64
            && !name.contains("..")
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
            && name
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphanumeric()),
        "invalid --job name `{name}`: use 1-64 characters from [A-Za-z0-9._-]"
    );
    Ok(())
}

pub(super) fn short_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mixed = (nanos as u64) ^ ((std::process::id() as u64).wrapping_mul(0x9e3779b97f4a7c15));
    format!("{:06x}", mixed & 0xff_ffff)
}

pub(super) struct ActiveJobGuard {
    path: Option<PathBuf>,
}

impl ActiveJobGuard {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn register_managed(
        run_id: &str,
        job: &str,
        kind: &str,
        lane: &str,
        pid: u32,
        pgid: u32,
        cmd: &str,
        res: &JobResources,
        cancel_file: Option<&Path>,
    ) -> Self {
        let Some(dir) = guard::active_jobs_dir() else {
            return Self { path: None };
        };
        if std::fs::create_dir_all(&dir).is_err() {
            return Self { path: None };
        }
        let path = dir.join(format!("{run_id}.json"));
        let started_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let mut payload = json!({
            "run_id": run_id,
            "job": job,
            "owner": res.owner,
            "priority": res.priority,
            "kind": kind,
            "lane": lane,
            "pid": pid,
            "pgid": pgid,
            "worker_pid": std::process::id(),
            "reserved_ram_mib": res.reserve_ram_mib,
            "reserved_vram_mib": res.reserve_vram_mib,
            "memory_limit_mib": res.memory_limit_mib,
            "managed_by_pool": true,
            "whole_gpu": res.whole_gpu,
            "started_ms": started_ms,
            "cmd": cmd.chars().take(200).collect::<String>(),
        });
        if let Some(cf) = cancel_file {
            payload["cancel_file"] = json!(cf.to_string_lossy());
        }
        if crate::util::atomic_write(&path, |file| {
            serde_json::to_writer_pretty(file, &payload)?;
            Ok(())
        })
        .is_ok()
        {
            Self { path: Some(path) }
        } else {
            Self { path: None }
        }
    }
}

impl Drop for ActiveJobGuard {
    fn drop(&mut self) {
        if let Some(p) = &self.path {
            let _ = std::fs::remove_file(p);
        }
    }
}

pub(super) fn bound_output(text: &str) -> (String, bool) {
    let bytes = text.as_bytes();
    if bytes.len() <= OUTPUT_HEAD_BYTES + OUTPUT_TAIL_BYTES {
        return (text.to_owned(), false);
    }
    let mut head_end = OUTPUT_HEAD_BYTES.min(bytes.len());
    while head_end > 0 && !text.is_char_boundary(head_end) {
        head_end -= 1;
    }
    let mut tail_start = bytes.len().saturating_sub(OUTPUT_TAIL_BYTES);
    while tail_start < bytes.len() && !text.is_char_boundary(tail_start) {
        tail_start += 1;
    }
    let omitted = tail_start.saturating_sub(head_end);
    (
        format!(
            "{}\n[… {omitted} bytes omitted …]\n{}",
            &text[..head_end],
            &text[tail_start..]
        ),
        true,
    )
}

pub(super) fn collect_out_files(dir: &Path) -> Vec<String> {
    fn walk(cur: &Path, out: &mut Vec<String>) {
        if out.len() >= MAX_OUT_FILES {
            return;
        }
        let Ok(entries) = std::fs::read_dir(cur) else {
            return;
        };
        let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
        paths.sort();
        for p in paths {
            if out.len() >= MAX_OUT_FILES {
                return;
            }
            if p.is_dir() {
                walk(&p, out);
            } else {
                let abs = crate::util::simplify(p.canonicalize().unwrap_or(p));
                out.push(abs.to_string_lossy().into_owned());
            }
        }
    }
    let mut out = Vec::new();
    let base = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
    if base.is_dir() {
        walk(&base, &mut out);
    }
    out
}

/// Markdown image tags for the pictures among `paths`, ready to paste into a reply.
pub(super) fn markdown_images_for(paths: &[String]) -> Vec<String> {
    paths
        .iter()
        .filter_map(|p| {
            // Forward slashes work in Markdown on every platform, and the name is
            // taken from the text so a Windows path reads the same on Linux.
            let md_path = p.replace('\\', "/");
            let name = md_path.rsplit('/').next().unwrap_or(&md_path);
            let (stem, ext) = name.rsplit_once('.')?;
            if !matches!(
                ext.to_ascii_lowercase().as_str(),
                "png" | "jpg" | "jpeg" | "webp" | "gif"
            ) {
                return None;
            }
            let alt = if stem.is_empty() { "image" } else { stem };
            // A destination with spaces or brackets needs angle brackets.
            if md_path.contains([' ', '(', ')']) {
                Some(format!("![{alt}](<{md_path}>)"))
            } else {
                Some(format!("![{alt}]({md_path})"))
            }
        })
        .collect()
}

pub(super) fn readable_job_label(job: &str, cmd: Option<&str>) -> String {
    let looks_auto = job
        .strip_prefix("job-")
        .is_some_and(|rest| rest.len() == 6 && rest.chars().all(|c| c.is_ascii_hexdigit()));
    if !looks_auto {
        return job.to_owned();
    }
    if let Some(c) = cmd {
        let trimmed = c.trim();
        if !trimmed.is_empty() {
            let mut parts = trimmed.split_whitespace();
            if let Some(first) = parts.next() {
                let prog = Path::new(first)
                    .file_name()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_else(|| first.to_owned());
                let rest: Vec<&str> = parts.take(3).collect();
                let joined = if rest.is_empty() {
                    prog
                } else {
                    format!("{prog} {}", rest.join(" "))
                };
                return joined.chars().take(64).collect();
            }
        }
    }
    job.to_owned()
}

/// Why `prog` cannot be started from `cwd`, when it is plainly missing.
/// Checked before the command is wrapped in a memory limit, because the
/// wrapper would start fine and bury the real reason in the log.
pub(super) fn missing_program_error(prog: &str, cwd: &Path) -> Option<String> {
    let has_dir = prog.contains('/') || (cfg!(windows) && prog.contains('\\'));
    let found = if has_dir {
        let p = Path::new(prog);
        if p.is_absolute() {
            p.is_file()
        } else {
            cwd.join(p).is_file()
        }
    } else {
        let exts: Vec<String> = if cfg!(windows) {
            std::env::var("PATHEXT")
                .unwrap_or_else(|_| ".EXE;.CMD;.BAT;.COM".to_owned())
                .split(';')
                .map(str::to_owned)
                .chain(std::iter::once(String::new()))
                .collect()
        } else {
            vec![String::new()]
        };
        // Windows also looks next to the running program before it tries `PATH`.
        let beside_exe = std::env::current_exe()
            .ok()
            .filter(|_| cfg!(windows))
            .and_then(|exe| exe.parent().map(Path::to_path_buf));
        let mut path_dirs: Vec<PathBuf> = std::env::var_os("PATH")
            .map(|paths| std::env::split_paths(&paths).collect())
            .unwrap_or_default();
        #[cfg(target_os = "macos")]
        for extra in crate::util::MACOS_EXTRA_PATH_DIRS {
            let dir = PathBuf::from(extra);
            if dir.is_dir() && !path_dirs.iter().any(|p| p == &dir) {
                path_dirs.push(dir);
            }
        }
        beside_exe.iter().chain(path_dirs.iter()).any(|dir| {
            exts.iter()
                .any(|ext| dir.join(format!("{prog}{ext}")).is_file())
        })
    };
    (!found).then(|| format!("could not start `{prog}`: program not found"))
}

pub(super) fn shared_name_from_arg(shared_dir: Option<&str>) -> Option<String> {
    shared_dir.map(|s| match s.rsplit_once(':') {
        Some((_, n)) if !Path::new(s).exists() => n.to_owned(),
        _ => Path::new(s)
            .file_name()
            .map(|x| x.to_string_lossy().into_owned())
            .unwrap_or_else(|| "shared".to_owned()),
    })
}

/// Runs a single command on `local`, a specific remote peer, or `auto`.
pub async fn run_single(cfg: &PoolConfig, opts: RunOptions) -> Result<RunReport> {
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

    if opts.dry_run {
        return Ok(RunReport {
            plan: Some(opts.plan(chosen_worker.is_some())),
            target: chosen_worker
                .as_ref()
                .map(|w| w.name.clone())
                .unwrap_or_else(|| "local".to_owned()),
            job: job_id,
            run_id,
            exit_code: 0,
            elapsed_s: 0.0,
            stdout: None,
            stderr: None,
            stdout_truncated: false,
            stderr_truncated: false,
            error: None,
            out_dir: None,
            out_files: Vec::new(),
            markdown_images: Vec::new(),
        });
    }

    match chosen_worker {
        None => run_local_task(cfg, &opts, &job_id, &run_id).await,
        Some(worker) => {
            run_remote_task(
                cfg, &worker, &opts, &job_id, &run_id, None, false, false, None,
            )
            .await
        }
    }
}

pub const BLENDER_POOLING_DISABLED_MSG: &str = "Blender jobs cannot be pooled or fanned out across machines; \
delegate a single Blender job with `cl pool run` / `cl pool submit` (or MCP `pool_run` / `pool_submit`) instead.";

fn is_blender_token(raw: &str) -> bool {
    let trimmed =
        raw.trim_matches(|c: char| matches!(c, '"' | '\'' | '{' | '}' | ';' | ',' | '(' | ')'));
    if trimmed.is_empty() {
        return false;
    }
    if let Some((_, rhs)) = trimmed.split_once('=')
        && is_blender_token(rhs)
    {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.ends_with(".blend") || lower.contains("bpy.ops.") {
        return true;
    }
    let name = lower.rsplit(['/', '\\']).next().unwrap_or(&lower);
    let stem = name.strip_suffix(".exe").unwrap_or(name);
    stem == "blender"
        || stem == "blender-launcher"
        || stem
            .strip_prefix("blender-")
            .is_some_and(|rest| rest.chars().next().is_some_and(|c| c.is_ascii_digit()))
}

/// Returns true when a command, explicit kind, or staged file list invokes Blender.
pub(crate) fn is_blender_job(
    explicit_kind: Option<&str>,
    argv: &[String],
    files: &[PathBuf],
) -> bool {
    if explicit_kind.is_some_and(|k| k.trim().eq_ignore_ascii_case("blender")) {
        return true;
    }
    if files.iter().any(|p| {
        p.extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("blend"))
    }) {
        return true;
    }
    argv.iter()
        .any(|arg| is_blender_token(arg) || arg.split_whitespace().any(is_blender_token))
}

/// Returns true for rendering, baking, and Unreal workloads that must never
/// silently fall back to a low-RAM local machine (e.g. 16 GB swapless Ubuntu)
/// when `target == "auto"`. Explicit `--target local` still overrides this.
pub(crate) fn is_remote_only_in_auto(
    explicit_kind: Option<&str>,
    inferred_kind: &str,
    argv: &[String],
) -> bool {
    if is_unreal_job(inferred_kind, argv) || is_blender_job(explicit_kind, argv, &[]) {
        return true;
    }
    if let Some(k) = explicit_kind {
        let lower = k.trim().to_ascii_lowercase();
        if matches!(lower.as_str(), "render" | "blender" | "bake" | "unreal") {
            return true;
        }
    }
    matches!(
        inferred_kind.to_ascii_lowercase().as_str(),
        "blender" | "bake" | "unreal"
    )
}

pub(super) fn job_resources_for(
    opts: &RunOptions,
    target_ram_total_mib: Option<u64>,
) -> JobResources {
    let kind = infer_kind(&opts.command, opts.kind.as_deref());
    JobResources::defaults_for(
        &kind,
        &opts.command,
        target_ram_total_mib,
        opts.reserve_ram_mib,
        opts.reserve_vram_mib,
        opts.memory_limit_mib,
        opts.priority,
        opts.owner.as_deref(),
        opts.whole_gpu,
    )
}

pub(super) struct LocalAdmission {
    pub(super) lane: LocalLane,
    _locks: Vec<std::fs::File>,
    starting: Option<WaitingGuard>,
}

impl LocalAdmission {
    pub(super) fn started(&mut self, active: &ActiveJobGuard) {
        // If the active file could not be published, keep the full starting
        // reservation until the command finishes.
        if active.path.is_some() {
            self.starting.take();
        }
    }
}

/// Only an admitted job owns resources. Don't wait for memory while holding
/// a lock another job needs, or count waiters against the next job to start.
#[allow(clippy::too_many_arguments)]
pub(super) async fn admit_local_job(
    generation: u64,
    run_id: &str,
    job_id: &str,
    kind: &str,
    argv: &[String],
    lock: LockMode,
    wait_secs: u64,
    local_min_free_mib: u64,
    res: &JobResources,
    cancel_file: Option<&Path>,
) -> Result<LocalAdmission> {
    participation::check(generation)?;
    let is_unreal = is_unreal_job(kind, argv);
    guard::accepts_job_scope(
        &crate::util::local_hostname(),
        participation::job_scope(),
        res,
        is_unreal,
    )
    .map_err(anyhow::Error::msg)?;
    let deadline = Instant::now() + Duration::from_secs(wait_secs);
    let policy = guard::GuardPolicy::for_machine(local_memory_mib().0);
    let lane = LocalLane::for_job(lock, res, policy.max_heavy_jobs);
    let heavy = guard::heavy_lock_path().context("missing pool lock directory")?;
    if lane != LocalLane::Unlocked
        && let Some(parent) = heavy.parent()
    {
        std::fs::create_dir_all(parent)?;
    }
    let dir = guard::waiting_jobs_dir().context("missing pool waiting directory")?;
    let mut ticket = WaitingReservation {
        retry_after_ms: 0,
        lane: lane.name().to_owned(),
        run_id: run_id.to_owned(),
        job: job_id.to_owned(),
        owner: res.owner.clone(),
        priority: res.priority,
        kind: kind.to_owned(),
        pid: std::process::id(),
        reserved_ram_mib: res.reserve_ram_mib,
        reserved_vram_mib: res.reserve_vram_mib,
        whole_gpu: res.whole_gpu,
        reason: guard::LANE_QUEUE.to_owned(),
        queued_ms: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0),
    };
    let waiting = WaitingGuard::register(&ticket)?;
    // A live supervisor can be waiting for more memory, a second slot, or
    // even be suspended. Give it first use of a free slot, not a veto until
    // its (possibly day-long) queue timeout. Every starter still needs the
    // actual locks, admission gate and a fresh guard check.
    let mut free_since = None;

    loop {
        let mut retry = Duration::from_millis(200);
        participation::check(generation)?;
        guard::accepts_job_scope(
            &crate::util::local_hostname(),
            participation::job_scope(),
            res,
            is_unreal,
        )
        .map_err(anyhow::Error::msg)?;
        if cancel_file.is_some_and(Path::exists) {
            bail!("canceled while waiting for local load guard admission");
        }
        let locks = lane.try_acquire(&heavy, res)?;
        let yield_turn = if locks.is_some() {
            free_since.get_or_insert_with(Instant::now).elapsed() < Duration::from_secs(3)
                && ticket.has_predecessor(&dir)
        } else {
            free_since = None;
            false
        };
        if let Some(locks) = locks.filter(|_| !yield_turn)
            && let Some(_gate) = participation::try_admission_gate()?
        {
            participation::check(generation)?;
            let snap = tokio::task::spawn_blocking(guard::admission_snapshot).await?;
            let eff = snap
                .effective_ram_free_mib
                .or(snap.ram_free_mib)
                .unwrap_or(0);
            let admission = guard::can_admit(&snap, res, is_unreal).and_then(|()| {
                if eff < local_min_free_mib {
                    Err(format!(
                        "local effective free RAM ({eff} MiB) is below --local-min-free-mib ({local_min_free_mib} MiB)"
                    ))
                } else {
                    Ok(())
                }
            });
            match admission {
                Ok(()) => {
                    ticket.reason = "starting local job".to_owned();
                    waiting.write(&ticket)?;
                    return Ok(LocalAdmission {
                        lane,
                        _locks: locks,
                        starting: Some(waiting),
                    });
                }
                Err(why) if Instant::now() >= deadline => {
                    return Err(QueueTimeoutError(format!(
                        "local load guard refused `{job_id}`: {why}"
                    ))
                    .into());
                }
                // A slot was free but the job does not fit yet. Each try reads
                // every process, so don't take that from the job that is running.
                Err(_) => {
                    retry = Duration::from_secs(1);
                    ticket.retry_after_ms = guard::now_ms() + retry.as_millis() as u64;
                    waiting.write(&ticket)?;
                }
            }
        } else if Instant::now() >= deadline {
            return Err(QueueTimeoutError(format!(
                "timed out after {wait_secs}s waiting for the {} lane or pool admission",
                lane.name()
            ))
            .into());
        }
        tokio::time::sleep(retry).await;
    }
}

/// Typed error returned when waiting for a local lane lock, staging lock, or
/// load-guard admission times out before the command starts (mapped to exit
/// code `EXIT_QUEUE_TIMEOUT` = 75, `EX_TEMPFAIL`).
#[derive(Debug)]
pub struct QueueTimeoutError(pub String);

impl std::fmt::Display for QueueTimeoutError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for QueueTimeoutError {}

/// Process exit code for a temporary pool queue/lock wait timeout (`EX_TEMPFAIL`).
pub const EXIT_QUEUE_TIMEOUT: i32 = 75;

/// Client-side per-job staging lock so concurrent runs/submits with the same
/// `--job` never race while checking busy state and staging inputs.
pub(super) struct LocalJobStageLock {
    _file: std::fs::File,
}

impl LocalJobStageLock {
    pub(super) async fn acquire(worker_name: &str, job_id: &str, wait_secs: u64) -> Result<Self> {
        let dir = home_dir()
            .context("could not locate user home directory")?
            .join(".cache")
            .join("render-link")
            .join("job-locks");
        std::fs::create_dir_all(&dir)?;
        let safe_worker: String = worker_name
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let path = dir.join(format!("{safe_worker}-{job_id}.lock"));
        let deadline = Instant::now() + Duration::from_secs(wait_secs.max(30));
        loop {
            let file = std::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(&path)
                .with_context(|| format!("could not open staging lock {}", path.display()))?;
            match file.try_lock() {
                Ok(()) => return Ok(Self { _file: file }),
                Err(std::fs::TryLockError::WouldBlock) => {
                    if Instant::now() >= deadline {
                        return Err(QueueTimeoutError(format!(
                            "timed out waiting for local staging lock on job `{job_id}`"
                        ))
                        .into());
                    }
                    tokio::time::sleep(Duration::from_millis(150)).await;
                }
                Err(std::fs::TryLockError::Error(e)) => {
                    return Err(e).with_context(|| format!("could not lock {}", path.display()));
                }
            }
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct StagePlan {
    pub(super) out_subdir: String,
    pub(super) staged_in_rel: Option<String>,
}

// Only ask for programs that the Python worker actually inventories.
// Staged paths, wrappers and arbitrary commands remain eligible.
fn required_tool(argv: &[String]) -> Option<&'static str> {
    let name = argv.first()?.trim_matches(['{', '}']).to_ascii_lowercase();
    let name = name.strip_suffix(".exe").unwrap_or(&name);
    [
        "blender",
        "bob",
        "magick",
        "ffmpeg",
        "ffprobe",
        "gltfpack",
        "gltf-transform",
        "g++",
        "cargo",
        "node",
        "uv",
    ]
    .into_iter()
    .find(|tool| *tool == name)
}

fn is_local_target(target: &str) -> bool {
    target.eq_ignore_ascii_case("local")
        || target.eq_ignore_ascii_case("ubuntu") && cfg!(target_os = "linux")
}

pub(super) async fn pick_target_worker(
    cfg: &PoolConfig,
    opts: &RunOptions,
) -> Result<Option<WorkerConfig>> {
    let req = opts.target.trim();
    let kind = infer_kind(&opts.command, opts.kind.as_deref());
    let is_unreal = is_unreal_job(&kind, &opts.command);
    if is_local_target(req) {
        participation::generation()?;
        let res = job_resources_for(opts, local_memory_mib().0);
        guard::accepts_job_scope(
            &crate::util::local_hostname(),
            participation::job_scope(),
            &res,
            is_unreal,
        )
        .map_err(anyhow::Error::msg)?;
        return Ok(None);
    }
    if cfg.is_excluded(req) {
        bail!("target `{req}` is excluded in pool config");
    }
    if !req.eq_ignore_ascii_case("auto") {
        let w = cfg
            .find_worker(req)
            .with_context(|| format!("unknown or disabled pool worker `{req}`"))?;
        let node = super::probe_remote_node(&w, None, opts.via).await;
        ensure!(
            node.online && node.error.is_none(),
            "cannot check {req}: {}",
            node.error.as_deref().unwrap_or("offline")
        );
        ensure!(node.pool_enabled, "{req} is out of the compute pool");
        let res = job_resources_for(opts, node.ram_total_mib);
        guard::accepts_job_scope(&node.name, node.job_scope, &res, is_unreal)
            .map_err(anyhow::Error::msg)?;
        return Ok(Some(w));
    }

    // Auto selection: evaluate free RAM, reserved RAM/VRAM, job scope,
    // whole-GPU exclusivity, and guard hold state across all nodes. Prefer an
    // online remote peer with headroom; spill to local only when local accepts
    // the job scope, has headroom, and is not busy or holding.
    let status = gather_for(cfg, required_tool(&opts.command), opts.via).await;
    let remote_only_auto = is_remote_only_in_auto(opts.kind.as_deref(), &kind, &opts.command)
        && status.local.ram_total_mib.unwrap_or(16_384) <= 18_432;

    let mut fallback_remote: Option<WorkerConfig> = None;
    let mut best_admitted: Option<(u64, WorkerConfig)> = None;
    let mut scope_rejected_remotes: Vec<String> = Vec::new();
    for node in &status.remotes {
        let Some(w) = cfg.eligible_worker(node) else {
            continue;
        };
        let res = job_resources_for(opts, node.ram_total_mib);
        if let Err(why) = guard::accepts_job_scope(&node.name, node.job_scope, &res, is_unreal) {
            scope_rejected_remotes.push(why);
            continue;
        }
        if fallback_remote.is_none() {
            fallback_remote = Some(w.clone());
        }
        if let Some(gs) = &node.guard
            && guard::can_admit(gs, &res, is_unreal).is_err()
        {
            continue;
        }
        let remote_busy = if opts.effective_lock(&res) == LockMode::Cpu {
            node.cpu_busy
        } else {
            node.busy || node.queued_jobs > 0
        };
        if !remote_busy {
            let eff_ram = node
                .guard
                .as_ref()
                .and_then(|g| g.effective_ram_free_mib)
                .or(node.ram_free_mib)
                .unwrap_or(0);
            if best_admitted
                .as_ref()
                .is_none_or(|(best_ram, _)| eff_ram > *best_ram)
            {
                best_admitted = Some((eff_ram, w));
            }
        }
    }
    if let Some((_, w)) = best_admitted {
        return Ok(Some(w));
    }

    if remote_only_auto {
        if let Some(w) = fallback_remote {
            return Ok(Some(w));
        }
        if !scope_rejected_remotes.is_empty() {
            bail!(
                "no eligible remote worker for this {kind} job: {}",
                scope_rejected_remotes.join("; ")
            );
        }
        bail!(
            "no online remote pool worker is available for this {kind} job (auto-routing refuses \
             to fall back to this low-memory machine; wait for a remote worker or pass \
             `--target local` explicitly)"
        );
    }

    let local_res = job_resources_for(opts, status.local.ram_total_mib);
    let local_scope_res = guard::accepts_job_scope(
        &status.local.device,
        status.local.job_scope,
        &local_res,
        is_unreal,
    );
    let local_eff_free = status
        .local
        .guard
        .as_ref()
        .and_then(|g| g.effective_ram_free_mib)
        .or(status.local.ram_free_mib)
        .unwrap_or(0);
    let local_admitted = local_scope_res.is_ok()
        && status
            .local
            .guard
            .as_ref()
            .is_none_or(|g| guard::can_admit(g, &local_res, is_unreal).is_ok());
    if status.local.pool_enabled
        && !local_lane_busy(&status.local, opts.lock, &local_res)
        && local_admitted
        && local_eff_free >= opts.local_min_free_mib
    {
        return Ok(None);
    }
    if let Some(w) = fallback_remote {
        return Ok(Some(w));
    }
    ensure!(
        status.local.pool_enabled,
        "No eligible worker. This computer is out of the compute pool"
    );
    local_scope_res.map_err(anyhow::Error::msg)?;
    Ok(None)
}

fn local_lane_busy(node: &super::NodeStatus, mode: LockMode, res: &JobResources) -> bool {
    let slots = guard::GuardPolicy::for_machine(node.ram_total_mib).max_heavy_jobs;
    match LocalLane::for_job(mode, res, slots) {
        LocalLane::Cpu => node.cpu_busy,
        // The second slot is free while nothing holds heavy-1.lock.
        LocalLane::Gpu if !res.whole_gpu => node.busy && node.cpu_busy,
        LocalLane::Unlocked => false,
        _ => node.busy,
    }
}

// Let both streams drain concurrently. If a descendant inherited a pipe,
// stop waiting three seconds after the parent exits and keep what we read.
pub(super) async fn read_job_log(
    mut pipe: impl tokio::io::AsyncRead + Unpin,
    mut exited: tokio::sync::watch::Receiver<()>,
) -> (Vec<u8>, bool) {
    use tokio::io::AsyncReadExt;
    let mut bytes = Vec::new();
    let incomplete = tokio::select! {
        result = pipe.read_to_end(&mut bytes) => result.is_err(),
        _ = async {
            let _ = exited.changed().await;
            tokio::time::sleep(Duration::from_secs(3)).await;
        } => true,
    };
    (bytes, incomplete)
}

async fn run_local_task(
    cfg: &PoolConfig,
    opts: &RunOptions,
    job_id: &str,
    run_id: &str,
) -> Result<RunReport> {
    let started = Instant::now();
    let (ram_total_mib, _) = local_memory_mib();
    let kind = infer_kind(&opts.command, opts.kind.as_deref());
    let res = job_resources_for(opts, ram_total_mib);
    let generation = participation::generation()?;
    let mut admission = admit_local_job(
        generation,
        run_id,
        job_id,
        &kind,
        &opts.command,
        opts.lock,
        opts.wait_secs,
        opts.local_min_free_mib,
        &res,
        None,
    )
    .await?;

    let work_tmp = tempfile::Builder::new()
        .prefix("cl-pool-local-")
        .tempdir()
        .context("could not create local work directory")?;
    let work_dir = work_tmp.path().to_path_buf();
    let in_dir = work_dir.join("in");
    std::fs::create_dir_all(&in_dir)?;
    let out_dir = match &opts.out {
        Some(p) => {
            std::fs::create_dir_all(p)?;
            crate::util::simplify(p.canonicalize().unwrap_or_else(|_| p.clone()))
        }
        None => {
            let p = work_dir.join("out");
            std::fs::create_dir_all(&p)?;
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
    let python_bin = default_local_python();

    let expand = |s: &str| -> String {
        s.replace("{in}", &in_dir.to_string_lossy())
            .replace("{out}", &out_dir.to_string_lossy())
            .replace("{work}", &work_dir.to_string_lossy())
            .replace("{shared}", &shared_str)
            .replace("{mount}", &mount_str)
            .replace("{python}", &python_bin)
    };

    let mut argv: Vec<String> = opts.command.iter().map(|a| expand(a)).collect();
    if let Some(first) = argv.first_mut()
        && matches!(first.as_str(), "python" | "python3")
    {
        *first = python_bin.clone();
    }
    let cwd = opts
        .cwd
        .as_deref()
        .map(expand)
        .unwrap_or_else(|| work_dir.to_string_lossy().into_owned());

    if let Some(msg) = argv
        .first()
        .and_then(|p| missing_program_error(p, Path::new(&cwd)))
    {
        return Ok(RunReport {
            plan: None,
            target: "local".to_owned(),
            job: job_id.to_owned(),
            run_id: run_id.to_owned(),
            exit_code: 127,
            elapsed_s: 0.0,
            stdout: None,
            stderr: None,
            stdout_truncated: false,
            stderr_truncated: false,
            error: Some(msg),
            out_dir: None,
            out_files: Vec::new(),
            markdown_images: Vec::new(),
        });
    }

    let (prog, prog_args) = guard::wrap_memory_limited_command(&argv, res.memory_limit_mib, run_id);
    let mut cmd = Command::new(&prog);
    hide_window(&mut cmd);
    cmd.args(&prog_args)
        .current_dir(&cwd)
        .env("RENDER_IN", &in_dir)
        .env("RENDER_OUT", &out_dir)
        .env("RENDER_WORK", &work_dir)
        .env("RENDER_SHARED", &shared_str)
        .env("RENDER_MOUNT", &mount_str)
        .env("CL_POOL_NODE", "local")
        .env("CL_JOB_OWNER", &res.owner)
        .env("MPLBACKEND", "Agg")
        .env("QT_QPA_PLATFORM", "offscreen")
        .env("NO_AT_BRIDGE", "1")
        .stdin(Stdio::null());
    guard::apply_platform_job_env(&mut cmd, &opts.env);
    for (k, v) in &opts.env {
        cmd.env(k, expand(v));
    }
    #[cfg(unix)]
    unsafe {
        cmd.pre_exec(|| {
            libc::setpgid(0, 0);
            Ok(())
        });
    }

    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let (mut child, _running) = participation::launch(generation, || {
        cmd.spawn()
            .with_context(|| format!("could not start local command `{prog}`"))
    })?;
    #[cfg(windows)]
    let win_job = guard::WindowsMemoryJob::new(res.memory_limit_mib)
        .ok()
        .inspect(|job| {
            let _ = job.assign_child(&child);
        });
    let pid = child.id().unwrap_or(0);
    let _guard = ActiveJobGuard::register_managed(
        run_id,
        job_id,
        &kind,
        admission.lane.name(),
        pid,
        pid,
        &argv.join(" "),
        &res,
        None,
    );

    admission.started(&_guard);
    let (exit_tx, exit_rx) = tokio::sync::watch::channel(());
    let out_reader = tokio::spawn(read_job_log(
        child.stdout.take().expect("piped stdout"),
        exit_rx.clone(),
    ));
    let err_reader = tokio::spawn(read_job_log(
        child.stderr.take().expect("piped stderr"),
        exit_rx,
    ));

    let timeout_limit = opts.timeout_secs.filter(|&s| s > 0);
    let mut timed_out = false;
    let exit_code = if let Some(secs) = timeout_limit {
        match tokio::time::timeout(Duration::from_secs(secs), child.wait()).await {
            Ok(Ok(st)) => st.code().unwrap_or(1),
            Ok(Err(e)) => return Err(e.into()),
            Err(_) => {
                timed_out = true;
                #[cfg(windows)]
                if let Some(ref j) = win_job {
                    j.terminate();
                }
                #[cfg(unix)]
                if pid > 1 {
                    unsafe {
                        libc::kill(-(pid as libc::pid_t), libc::SIGTERM);
                    }
                    let _ = tokio::time::timeout(Duration::from_millis(1200), child.wait()).await;
                    unsafe {
                        libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
                    }
                }
                let _ = child.kill().await;
                let _ = child.wait().await;
                124
            }
        }
    } else {
        child.wait().await?.code().unwrap_or(1)
    };
    // Descendants can inherit a pipe and keep it open after the command
    // exits. Don't hold a worker slot while collecting the last log lines.
    drop(_guard);
    drop(admission);
    drop(exit_tx);
    let (stdout_bytes, out_incomplete) = out_reader.await?;
    let (stderr_bytes, err_incomplete) = err_reader.await?;
    if out_incomplete || err_incomplete {
        log::warn!("Incomplete output from {job_id} after the command exited");
    }

    let (stdout, stdout_truncated, stderr, stderr_truncated) = if opts.capture_output {
        let out_raw = String::from_utf8_lossy(&stdout_bytes);
        let err_raw = String::from_utf8_lossy(&stderr_bytes);
        let (out_b, out_t) = bound_output(&out_raw);
        let (err_b, err_t) = bound_output(&err_raw);
        (Some(out_b), out_t, Some(err_b), err_t)
    } else {
        if !stdout_bytes.is_empty() {
            let _ = std::io::Write::write_all(&mut std::io::stdout(), &stdout_bytes);
        }
        if !stderr_bytes.is_empty() {
            let _ = std::io::Write::write_all(&mut std::io::stderr(), &stderr_bytes);
        }
        (None, false, None, false)
    };
    let out_files = if opts.out.is_some() {
        collect_out_files(&out_dir)
    } else {
        Vec::new()
    };
    let markdown_images = markdown_images_for(&out_files);
    let abs_out_dir = opts
        .out
        .as_ref()
        .map(|_| out_dir.to_string_lossy().into_owned());

    Ok(RunReport {
        plan: None,
        target: "local".to_owned(),
        job: job_id.to_owned(),
        run_id: run_id.to_owned(),
        exit_code,
        elapsed_s: round2(started.elapsed().as_secs_f64()),
        stdout,
        stderr,
        stdout_truncated: stdout_truncated || out_incomplete,
        stderr_truncated: stderr_truncated || err_incomplete,
        error: timed_out.then(|| format!("job timed out after {}s", timeout_limit.unwrap_or(0))),
        out_dir: abs_out_dir,
        out_files,
        markdown_images,
    })
}

pub(super) fn default_local_python() -> String {
    if cfg!(windows) {
        "python".to_owned()
    } else {
        "python3".to_owned()
    }
}

pub(super) fn stage_local_inputs(
    sync_in: &[PathBuf],
    files: &[PathBuf],
    in_dir: &Path,
) -> Result<()> {
    for dir in sync_in {
        let abs = dir
            .canonicalize()
            .with_context(|| format!("--sync-in directory not found: {}", dir.display()))?;
        if sync_in.len() == 1 && files.is_empty() {
            for entry in std::fs::read_dir(&abs)? {
                let entry = entry?;
                link_or_copy(&entry.path(), &in_dir.join(entry.file_name()))?;
            }
        } else if let Some(name) = abs.file_name() {
            link_or_copy(&abs, &in_dir.join(name))?;
        }
    }
    for f in files {
        let abs = f
            .canonicalize()
            .with_context(|| format!("--file not found: {}", f.display()))?;
        if let Some(name) = abs.file_name() {
            link_or_copy(&abs, &in_dir.join(name))?;
        }
    }
    Ok(())
}

fn link_or_copy(src: &Path, dst: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        if std::os::unix::fs::symlink(src, dst).is_ok() {
            return Ok(());
        }
    }
    if src.is_dir() {
        std::fs::create_dir_all(dst)?;
        for entry in std::fs::read_dir(src)? {
            let entry = entry?;
            link_or_copy(&entry.path(), &dst.join(entry.file_name()))?;
        }
    } else {
        std::fs::copy(src, dst)?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn stage_remote_inputs(
    cfg: &PoolConfig,
    worker: &WorkerConfig,
    opts: &RunOptions,
    job_id: &str,
    run_id: &str,
    direct: bool,
) -> Result<StagePlan> {
    let cl = current_exe_or_cl();
    let root = &cfg.remote_staging_root;
    let via = opts.via.as_arg();
    let remote_job_rel = format!("{root}/{job_id}");
    let shared_name = shared_name_from_arg(opts.shared_dir.as_deref());

    let mut remote_in_rel = format!("{remote_job_rel}/in");
    let mut out_subdir = format!("runs/{run_id}/out");
    let mut staged_in_rel: Option<String> = None;
    let mut remote_now_ms: Option<i64> = None;
    let mut prepared = false;

    if worker.uses_worker_script {
        let shared_arg = shared_name
            .as_deref()
            .map(|n| format!(r#" --shared "{n}""#))
            .unwrap_or_default();
        let direct_arg = if direct { " --direct" } else { "" };
        let prep_args = format!(r#"prepare-stage "{job_id}" "{run_id}"{shared_arg}{direct_arg}"#);
        let prep_cmd = if worker.os.eq_ignore_ascii_case("windows") {
            format!(r#"py -3 -X utf8 "%USERPROFILE%\.local\bin\render-worker.py" {prep_args}"#)
        } else {
            format!("python3 ~/.local/bin/render-worker.py {prep_args}")
        };
        let mut cmd = Command::new(&cl);
        hide_window(&mut cmd);
        if let Ok(Ok(out)) = tokio::time::timeout(
            Duration::from_secs(25),
            cmd.args(["run", "--via", via, &worker.device, &prep_cmd])
                .stdin(Stdio::null())
                .output(),
        )
        .await
        {
            if !out.status.success()
                && String::from_utf8_lossy(&out.stderr).contains("Compute pool is off")
            {
                bail!("{} is out of the compute pool", worker.name);
            }
            let raw = String::from_utf8_lossy(&out.stdout);
            if out.status.success()
                && let Some(start) = raw.find('{')
                && let Ok(doc) = serde_json::from_str::<serde_json::Value>(&raw[start..])
            {
                if let Some(v) = doc.get("in_rel").and_then(serde_json::Value::as_str) {
                    remote_in_rel = v.to_owned();
                }
                if let Some(v) = doc.get("out_subdir").and_then(serde_json::Value::as_str) {
                    out_subdir = v.to_owned();
                }
                staged_in_rel = doc
                    .get("staged_in_rel")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned);
                remote_now_ms = doc.get("now_ms").and_then(serde_json::Value::as_i64);
                prepared = true;
            }
        }
    }

    if !prepared {
        // Fallback for older workers or peers without render-worker.py.
        let mkdir_cmd = if worker.os.eq_ignore_ascii_case("windows") {
            let shared_part = if opts.shared_dir.is_some() {
                format!(
                    r#" & (if not exist "%USERPROFILE%\{root}\_shared" mkdir "%USERPROFILE%\{root}\_shared")"#
                )
            } else {
                String::new()
            };
            format!(
                r#"(if not exist "%USERPROFILE%\{root}\{job_id}\in" mkdir "%USERPROFILE%\{root}\{job_id}\in") & (if not exist "%USERPROFILE%\{root}\{job_id}\runs\{run_id}\out" mkdir "%USERPROFILE%\{root}\{job_id}\runs\{run_id}\out"){shared_part} && echo __MKDIR_OK__"#
            )
        } else {
            let shared_part = if opts.shared_dir.is_some() {
                format!(" ~/{root}/_shared")
            } else {
                String::new()
            };
            format!(
                "mkdir -p ~/{remote_job_rel}/in ~/{remote_job_rel}/runs/{run_id}/out{shared_part} && echo __MKDIR_OK__"
            )
        };
        let mut mkdir = Command::new(&cl);
        hide_window(&mut mkdir);
        let status = mkdir
            .args(["run", "--via", via, &worker.device, &mkdir_cmd])
            .stdout(Stdio::null())
            .status()
            .await
            .context("failed to create remote job directories")?;
        ensure!(
            status.success(),
            "failed to prepare remote dirs on {}",
            worker.name
        );
    }

    if let Some(shared) = &opts.shared_dir {
        let (local_s, name_s) = match shared.rsplit_once(':') {
            Some((l, n)) if !Path::new(shared).exists() => (PathBuf::from(l), n.to_owned()),
            _ => {
                let p = PathBuf::from(shared);
                let n = p
                    .file_name()
                    .map(|x| x.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "shared".to_owned());
                (p, n)
            }
        };
        let target_rel = format!("{root}/_shared/{name_s}");
        run_cl_sync_with_options(
            &cl,
            &worker.device,
            &local_s,
            &target_rel,
            via,
            false,
            &opts.excludes,
            false,
            opts.checksum,
            false,
            None,
        )
        .await?;
    }

    for dir in &opts.sync_in {
        let abs = dir
            .canonicalize()
            .with_context(|| format!("--sync-in directory not found: {}", dir.display()))?;
        let target_rel = if opts.sync_in.len() == 1 && opts.files.is_empty() {
            remote_in_rel.clone()
        } else {
            let name = abs
                .file_name()
                .map(|x| x.to_string_lossy().into_owned())
                .unwrap_or_else(|| "dir".to_owned());
            format!("{remote_in_rel}/{name}")
        };
        run_cl_sync_with_options(
            &cl,
            &worker.device,
            &abs,
            &target_rel,
            via,
            false,
            &opts.excludes,
            opts.sync_delete && staged_in_rel.is_none(),
            opts.checksum,
            true,
            remote_now_ms,
        )
        .await?;
    }

    if !opts.files.is_empty() {
        let mut cmd = Command::new(&cl);
        hide_window(&mut cmd);
        cmd.args(["send", &worker.device]);
        for f in &opts.files {
            cmd.arg(
                f.canonicalize()
                    .with_context(|| format!("--file not found: {}", f.display()))?,
            );
        }
        cmd.args(["--to", &remote_in_rel, "--replace", "--via", via]);
        let st = cmd.output().await?;
        ensure!(
            st.status.success(),
            "cl send failed for {}: {}",
            worker.name,
            String::from_utf8_lossy(&st.stderr).trim()
        );
    }
    Ok(StagePlan {
        out_subdir,
        staged_in_rel,
    })
}

pub(super) async fn run_cl_sync(
    cl: &Path,
    device: &str,
    local: &Path,
    remote_rel: &str,
    via: &str,
    pull: bool,
) -> Result<()> {
    run_cl_sync_with_options(
        cl,
        device,
        local,
        remote_rel,
        via,
        pull,
        &[],
        false,
        false,
        false,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn run_cl_sync_with_options(
    cl: &Path,
    device: &str,
    local: &Path,
    remote_rel: &str,
    via: &str,
    pull: bool,
    extra_excludes: &[String],
    delete: bool,
    checksum: bool,
    fresh_mtime: bool,
    remote_now_ms: Option<i64>,
) -> Result<()> {
    let mut cmd = Command::new(cl);
    hide_window(&mut cmd);
    cmd.args([
        "sync",
        device,
        &local.to_string_lossy(),
        remote_rel,
        "--via",
        via,
    ]);
    if pull {
        cmd.arg("--pull");
    } else {
        if delete {
            cmd.arg("--delete");
        }
        if checksum {
            cmd.arg("--verify");
        }
        if fresh_mtime {
            cmd.arg("--fresh-mtime");
            if let Some(ms) = remote_now_ms {
                cmd.args(["--remote-now-ms", &ms.to_string()]);
            }
        }
        for pat in DEFAULT_EXCLUDES {
            cmd.args(["--exclude", pat]);
        }
        for pat in extra_excludes {
            if !pat.trim().is_empty() {
                cmd.args(["--exclude", pat.trim()]);
            }
        }
    }
    let out = cmd.output().await.context("could not start `cl sync`")?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        bail!(
            "cl sync {} failed: {}",
            if pull { "pull" } else { "push" },
            err.trim()
        );
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn run_remote_task(
    cfg: &PoolConfig,
    worker: &WorkerConfig,
    opts: &RunOptions,
    job_id: &str,
    run_id: &str,
    out_subdir: Option<&str>,
    skip_job_lock: bool,
    skip_inputs: bool,
    pull_lock: Option<Arc<Mutex<()>>>,
) -> Result<RunReport> {
    let started = Instant::now();
    let cl = current_exe_or_cl();
    let via = opts.via.as_arg();
    let root = &cfg.remote_staging_root;
    let remote_job_rel = format!("{root}/{job_id}");

    let _stage_lock = if !skip_inputs && !skip_job_lock {
        Some(LocalJobStageLock::acquire(&worker.name, job_id, opts.wait_secs).await?)
    } else {
        None
    };

    let stage_plan = if !skip_inputs {
        Some(stage_remote_inputs(cfg, worker, opts, job_id, run_id, false).await?)
    } else {
        None
    };
    let effective_out_subdir = out_subdir
        .map(str::to_owned)
        .or_else(|| stage_plan.as_ref().map(|p| p.out_subdir.clone()))
        .unwrap_or_else(|| format!("runs/{run_id}/out"));
    let staged_in_rel = stage_plan.as_ref().and_then(|p| p.staged_in_rel.clone());

    let shared_name = opts
        .shared_dir
        .as_deref()
        .map(|s| match s.rsplit_once(':') {
            Some((_, n)) if !Path::new(s).exists() => n.to_owned(),
            _ => Path::new(s)
                .file_name()
                .map(|x| x.to_string_lossy().into_owned())
                .unwrap_or_else(|| "shared".to_owned()),
        });

    let (exit_code, stdout, stdout_truncated, stderr, stderr_truncated) = if worker
        .uses_worker_script
    {
        let spec_name = format!("job.{run_id}.json");
        let res = job_resources_for(opts, Some(32_768));
        let effective_gpu_slots = if res.whole_gpu {
            1
        } else {
            opts.gpu_slots.clamp(1, 2)
        };
        let mut staged_excludes: Vec<String> =
            DEFAULT_EXCLUDES.iter().map(|s| (*s).to_owned()).collect();
        staged_excludes.extend(opts.excludes.iter().cloned());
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
            "out_subdir": effective_out_subdir,
            "staged_in_rel": staged_in_rel,
            "staged_in_delete": opts.sync_delete && staged_in_rel.is_some(),
            "staged_in_excludes": if staged_in_rel.is_some() { staged_excludes } else { Vec::new() },
            "skip_job_lock": skip_job_lock,
        });
        let tmp = tempfile::Builder::new().prefix("cl-pool-spec-").tempdir()?;
        let spec_path = tmp.path().join(&spec_name);
        std::fs::write(&spec_path, serde_json::to_vec_pretty(&spec)?)?;
        let mut send_cmd = Command::new(&cl);
        hide_window(&mut send_cmd);
        let send_st = send_cmd
            .args([
                "send",
                &worker.device,
                &spec_path.to_string_lossy(),
                "--to",
                &remote_job_rel,
                "--replace",
                "--via",
                via,
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await?;
        ensure!(
            send_st.success(),
            "could not send job spec to {}",
            worker.name
        );
        // Release local staging lock once the spec is uploaded; worker's own
        // `.job.lock` + per-run `runs/<run_id>/out` handles execution serialization.
        drop(_stage_lock);

        let exec_cmd = if worker.os.eq_ignore_ascii_case("windows") {
            format!(
                r#"py -3 -X utf8 "%USERPROFILE%\.local\bin\render-worker.py" exec "%USERPROFILE%\{root}\{job_id}\{spec_name}" --run-id "{run_id}""#
            )
        } else {
            format!(
                r#"python3 ~/.local/bin/render-worker.py exec ~/{remote_job_rel}/{spec_name} --run-id "{run_id}""#
            )
        };
        run_cl_remote_command(&cl, via, &worker.device, &exec_cmd, opts.capture_output).await?
    } else {
        drop(_stage_lock);
        // Pure cross-platform fallback for any Linux/macOS Computer Link peer
        // without render-worker.py installed.
        let out_rel = format!("{remote_job_rel}/{effective_out_subdir}");
        let remote_cmd = build_fallback_unix_command(
            &opts.command,
            root,
            &remote_job_rel,
            &out_rel,
            shared_name.as_deref(),
        );
        run_cl_remote_command(&cl, via, &worker.device, &remote_cmd, opts.capture_output).await?
    };

    let mut out_files = Vec::new();
    let mut abs_out_dir = None;
    if let Some(out_dir) = &opts.out {
        std::fs::create_dir_all(out_dir)?;
        let remote_out_rel = format!("{remote_job_rel}/{effective_out_subdir}");
        let sync_res = if let Some(lock) = pull_lock {
            let _g = lock.lock().await;
            run_cl_sync(&cl, &worker.device, out_dir, &remote_out_rel, via, true).await
        } else {
            run_cl_sync(&cl, &worker.device, out_dir, &remote_out_rel, via, true).await
        };
        if exit_code == 0 {
            sync_res?;
        }
        out_files = collect_out_files(out_dir);
        abs_out_dir = Some(
            crate::util::simplify(out_dir.canonicalize().unwrap_or_else(|_| out_dir.clone()))
                .to_string_lossy()
                .into_owned(),
        );
        if let Some(sub) = out_subdir {
            let cleanup = if worker.os.eq_ignore_ascii_case("windows") {
                let win_sub = sub.replace('/', "\\");
                format!(r#"rmdir /s /q "%USERPROFILE%\{root}\{job_id}\{win_sub}" 2>nul & echo OK"#)
            } else {
                format!("rm -rf ~/{remote_job_rel}/{sub}")
            };
            let mut clean_cmd = Command::new(&cl);
            hide_window(&mut clean_cmd);
            let _ = clean_cmd
                .args(["run", "--via", via, &worker.device, &cleanup])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .await;
        }
    }
    let markdown_images = markdown_images_for(&out_files);
    let error = if exit_code != 0 && worker.uses_worker_script {
        super::jobs::remote_run_error(worker, opts.via, run_id).await
    } else {
        None
    };

    if !skip_inputs && opts.job.is_none() && !opts.keep_remote {
        let cleanup = if worker.os.eq_ignore_ascii_case("windows") {
            format!(r#"rmdir /s /q "%USERPROFILE%\{root}\{job_id}" 2>nul & echo OK"#)
        } else {
            format!("rm -rf ~/{remote_job_rel}")
        };
        let mut clean_cmd = Command::new(&cl);
        hide_window(&mut clean_cmd);
        let _ = clean_cmd
            .args(["run", "--via", via, &worker.device, &cleanup])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
    }

    Ok(RunReport {
        plan: None,
        target: worker.name.clone(),
        job: job_id.to_owned(),
        run_id: run_id.to_owned(),
        exit_code,
        elapsed_s: round2(started.elapsed().as_secs_f64()),
        stdout,
        stderr,
        stdout_truncated,
        stderr_truncated,
        error,
        out_dir: abs_out_dir,
        out_files,
        markdown_images,
    })
}

/// Removes internal `__RENDER_METRICS__ {...}` protocol lines emitted by
/// `render-worker.py` so they never leak into user stdout/stderr or JSON output.
pub(crate) fn strip_render_metrics(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for chunk in text.split_inclusive('\n') {
        if chunk
            .trim_end_matches(['\r', '\n'])
            .starts_with("__RENDER_METRICS__ ")
        {
            continue;
        }
        out.push_str(chunk);
    }
    out
}

async fn run_cl_remote_command(
    cl: &Path,
    via: &str,
    device: &str,
    remote_cmd: &str,
    capture_output: bool,
) -> Result<(i32, Option<String>, bool, Option<String>, bool)> {
    let mut cmd = Command::new(cl);
    hide_window(&mut cmd);
    cmd.args(["run", "--via", via, device, remote_cmd]);
    if capture_output {
        cmd.stdin(Stdio::null());
        let out = super::run_command_output(&mut cmd, None).await?;
        let out_clean = strip_render_metrics(&String::from_utf8_lossy(&out.stdout));
        let err_clean = strip_render_metrics(&String::from_utf8_lossy(&out.stderr));
        let (out_b, out_t) = bound_output(&out_clean);
        let (err_b, err_t) = bound_output(&err_clean);
        Ok((
            out.status.code().unwrap_or(1),
            Some(out_b),
            out_t,
            Some(err_b),
            err_t,
        ))
    } else {
        #[cfg(windows)]
        {
            use std::io::IsTerminal;
            if !std::io::stdout().is_terminal() || !std::io::stderr().is_terminal() {
                cmd.stdin(Stdio::null());
                let out = super::run_command_output(&mut cmd, None).await?;
                let out_clean = strip_render_metrics(&String::from_utf8_lossy(&out.stdout));
                let err_clean = strip_render_metrics(&String::from_utf8_lossy(&out.stderr));
                if !out_clean.is_empty() {
                    let _ = std::io::Write::write_all(&mut std::io::stdout(), out_clean.as_bytes());
                }
                if !err_clean.is_empty() {
                    let _ = std::io::Write::write_all(&mut std::io::stderr(), err_clean.as_bytes());
                }
                return Ok((out.status.code().unwrap_or(1), None, false, None, false));
            }
            let status = cmd.status().await?;
            Ok((status.code().unwrap_or(1), None, false, None, false))
        }
        #[cfg(not(windows))]
        {
            use tokio::io::{AsyncBufReadExt, BufReader};
            cmd.stderr(Stdio::piped());
            let mut child = cmd.spawn()?;
            let err_pipe = child.stderr.take();
            let mut err_task = tokio::spawn(async move {
                let Some(pipe) = err_pipe else { return };
                let mut reader = BufReader::new(pipe);
                let mut line = String::new();
                while let Ok(n) = reader.read_line(&mut line).await {
                    if n == 0 {
                        break;
                    }
                    if !line
                        .trim_end_matches(['\r', '\n'])
                        .starts_with("__RENDER_METRICS__ ")
                    {
                        let _ = std::io::Write::write_all(&mut std::io::stderr(), line.as_bytes());
                    }
                    line.clear();
                }
            });
            let status = child.wait().await?;
            if tokio::time::timeout(Duration::from_secs(3), &mut err_task)
                .await
                .is_err()
            {
                err_task.abort();
                log::warn!("Computer Link exited with the error stream still open");
            }
            Ok((status.code().unwrap_or(1), None, false, None, false))
        }
    }
}

// Restrict both probing and staging. An explicit map target must never
// silently spill model inputs or project data to another worker.
fn map_pool(cfg: &PoolConfig, target: &str, split: bool) -> Result<(PoolConfig, bool)> {
    let target = target.trim();
    let mut selected = cfg.clone();
    let local = if target.eq_ignore_ascii_case("auto") {
        split
    } else if is_local_target(target) {
        selected.workers.clear();
        true
    } else {
        let worker = cfg
            .find_worker(target)
            .with_context(|| format!("unknown, disabled or excluded pool worker `{target}`"))?;
        ensure!(
            !cfg.is_excluded(&worker.name) && !cfg.is_excluded(&worker.device),
            "target `{target}` is excluded in pool config"
        );
        selected.workers = vec![worker];
        false
    };
    Ok((selected, local))
}

/// Dynamic work-stealing parallel fan-out across remote pool peer(s) and local machine.
pub async fn run_map(cfg: &PoolConfig, map: MapOptions) -> Result<MapReport> {
    let mut opts = map.run;
    ensure!(
        !opts.command.is_empty(),
        "supply a command template after `--`"
    );
    ensure!(
        !is_blender_job(opts.kind.as_deref(), &opts.command, &opts.files),
        "{BLENDER_POOLING_DISABLED_MSG}"
    );
    ensure!(!map.items.is_empty(), "map requires at least one item");
    if let Some(job) = &opts.job {
        validate_job_name(job)?;
    }

    let chunk_size = map.chunk_size.max(1);
    let chunks: Vec<(usize, Vec<String>)> = map
        .items
        .chunks(chunk_size)
        .enumerate()
        .map(|(i, c)| (i, c.to_vec()))
        .collect();
    let total_chunks = chunks.len();
    let job_id = opts
        .job
        .clone()
        .unwrap_or_else(|| format!("map-{}", short_id()));
    let ephemeral = opts.job.is_none();

    let (selected, allow_local) = map_pool(cfg, &opts.target, map.split)?;
    let pinned_local = is_local_target(opts.target.trim());
    let plan = opts.plan(!pinned_local);
    opts.lock = plan.lock;
    if opts.dry_run {
        return Ok(MapReport {
            plan: Some(plan),
            ok: true,
            job: job_id,
            total_items: map.items.len(),
            total_chunks,
            completed_by_node: HashMap::new(),
            failed_chunks: 0,
            failures: Vec::new(),
            elapsed_s: 0.0,
        });
    }

    let started = Instant::now();
    let status = gather_for(&selected, required_tool(&opts.command), opts.via).await;
    let map_kind = infer_kind(&opts.command, opts.kind.as_deref());
    let map_is_unreal = is_unreal_job(&map_kind, &opts.command);
    let mut remote_workers: Vec<(WorkerConfig, usize)> = Vec::new();
    for node in &status.remotes {
        if let Some(w) = selected.eligible_worker(node) {
            let res = job_resources_for(&opts, node.ram_total_mib);
            if guard::accepts_job_scope(&node.name, node.job_scope, &res, map_is_unreal).is_err() {
                continue;
            }
            let slots = if plan.resources.whole_gpu {
                1
            } else if matches!(opts.lock, LockMode::Cpu | LockMode::None) {
                map.room_workers.max(1).min(total_chunks)
            } else {
                (opts.gpu_slots.clamp(1, 2) as usize).min(total_chunks)
            };
            remote_workers.push((w, slots));
        }
    }

    let local_node = &status.local;
    let local_res = job_resources_for(&opts, local_node.ram_total_mib);
    let local_scope_ok = guard::accepts_job_scope(
        &local_node.device,
        local_node.job_scope,
        &local_res,
        map_is_unreal,
    );
    let mut use_local = local_node.pool_enabled
        && allow_local
        && local_scope_ok.is_ok()
        && (total_chunks > 1 || remote_workers.is_empty());
    if use_local
        && !pinned_local
        && let Some(free_mib) = local_node.ram_free_mib
        && free_mib < opts.local_min_free_mib
    {
        eprintln!(
            "[rl map] Skipping local worker (free RAM {free_mib} MiB < {} MiB)",
            opts.local_min_free_mib
        );
        use_local = false;
    }
    if pinned_local {
        local_scope_ok.map_err(anyhow::Error::msg)?;
    }
    ensure!(
        !remote_workers.is_empty() || use_local,
        "no eligible workers online for `rl map`"
    );

    // Stage inputs ONCE on each participating remote worker before launching chunks.
    let keep_remote = opts.keep_remote;
    opts.job = Some(job_id.clone());
    opts.keep_remote = true;
    if use_local && !remote_workers.is_empty() {
        let res = job_resources_for(&opts, local_node.ram_total_mib);
        if local_lane_busy(local_node, opts.lock, &res) {
            eprintln!("[rl map] Local lane busy; remote peers will handle all chunks.");
            use_local = false;
        }
    }
    let map_stage_id = format!("{job_id}-stage-{}", short_id());
    for (worker, _) in &remote_workers {
        stage_remote_inputs(cfg, worker, &opts, &job_id, &map_stage_id, true).await?;
    }

    let worker_desc: Vec<String> = remote_workers
        .iter()
        .map(|(w, s)| format!("{} x{s}", w.name))
        .chain(use_local.then(|| "local x1".to_owned()))
        .collect();
    eprintln!(
        "[rl map] Dispatching {} item(s) in {total_chunks} chunk(s) [{} | lock={} | job={job_id}]",
        map.items.len(),
        worker_desc.join(" + "),
        opts.lock.as_str()
    );

    let queue = Arc::new(Mutex::new(VecDeque::from(chunks)));
    let pull_lock = Arc::new(Mutex::new(()));
    let completed = Arc::new(Mutex::new(HashMap::<String, usize>::new()));
    let failures = Arc::new(Mutex::new(Vec::<ChunkFailure>::new()));
    let abort_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let cfg_arc = Arc::new(cfg.clone());
    let base_arc = Arc::new(opts);
    let mut join_set = JoinSet::new();

    for (worker, slots) in &remote_workers {
        for _ in 0..*slots {
            let w = worker.clone();
            let q = Arc::clone(&queue);
            let pl = Arc::clone(&pull_lock);
            let comp = Arc::clone(&completed);
            let fails = Arc::clone(&failures);
            let abort = Arc::clone(&abort_flag);
            let cfg_c = Arc::clone(&cfg_arc);
            let base_c = Arc::clone(&base_arc);
            let jid = job_id.clone();
            let retries = map.retries;
            let fail_fast = map.fail_fast;

            join_set.spawn(async move {
                loop {
                    if abort.load(std::sync::atomic::Ordering::Relaxed) {
                        return;
                    }
                    let next = { q.lock().await.pop_front() };
                    let Some((idx, chunk)) = next else {
                        return;
                    };
                    let mut chunk_opts = (*base_c).clone();
                    chunk_opts.command = expand_chunk_tokens(&base_c.command, idx, &chunk);
                    let mut attempt = 0u32;
                    loop {
                        attempt += 1;
                        let run_id = format!("{jid}-c{idx}-{}", short_id());
                        let out_sub = format!("out_chunks/c{idx}-{}", short_id());
                        let res = run_remote_task(
                            &cfg_c,
                            &w,
                            &chunk_opts,
                            &jid,
                            &run_id,
                            Some(&out_sub),
                            true,
                            true,
                            Some(Arc::clone(&pl)),
                        )
                        .await;
                        match res {
                            Ok(rep) if rep.exit_code == 0 => {
                                *comp.lock().await.entry(w.name.clone()).or_insert(0) += 1;
                                break;
                            }
                            Ok(rep) if attempt > retries => {
                                fails.lock().await.push(ChunkFailure {
                                    chunk: idx,
                                    items: chunk.clone(),
                                    node: w.name.clone(),
                                    exit_code: rep.exit_code,
                                    error: None,
                                });
                                if fail_fast {
                                    abort.store(true, std::sync::atomic::Ordering::Relaxed);
                                }
                                break;
                            }
                            Err(e) if attempt > retries => {
                                fails.lock().await.push(ChunkFailure {
                                    chunk: idx,
                                    items: chunk.clone(),
                                    node: w.name.clone(),
                                    exit_code: 1,
                                    error: Some(format!("{e:#}")),
                                });
                                if fail_fast {
                                    abort.store(true, std::sync::atomic::Ordering::Relaxed);
                                }
                                break;
                            }
                            _ => {
                                tokio::time::sleep(Duration::from_millis(250)).await;
                            }
                        }
                    }
                }
            });
        }
    }

    if use_local {
        let q = Arc::clone(&queue);
        let comp = Arc::clone(&completed);
        let fails = Arc::clone(&failures);
        let abort = Arc::clone(&abort_flag);
        let cfg_c = Arc::clone(&cfg_arc);
        let base_c = Arc::clone(&base_arc);
        let jid = job_id.clone();
        let min_ram = base_c.local_min_free_mib;
        let retries = map.retries;
        let fail_fast = map.fail_fast;

        join_set.spawn(async move {
            loop {
                if abort.load(std::sync::atomic::Ordering::Relaxed) {
                    return;
                }
                if !participation::enabled() { return; }
                if !pinned_local && let (_, Some(avail)) = local_memory_mib()
                    && avail < min_ram
                {
                    eprintln!(
                        "[rl map] Local worker pausing (free RAM {avail} MiB < {min_ram} MiB); remote peers finishing remaining chunks."
                    );
                    return;
                }
                let next = { q.lock().await.pop_front() };
                let Some((idx, chunk)) = next else {
                    return;
                };
                let mut chunk_opts = (*base_c).clone();
                chunk_opts.command = expand_chunk_tokens(&base_c.command, idx, &chunk);
                let mut attempt = 0u32;
                loop {
                    attempt += 1;
                    let run_id = format!("{jid}-local-c{idx}-{}", short_id());
                    let res = run_local_task(&cfg_c, &chunk_opts, &jid, &run_id).await;
                    match res {
                        Ok(rep) if rep.exit_code == 0 => {
                            *comp.lock().await.entry("local".to_owned()).or_insert(0) += 1;
                            break;
                        }
                        Ok(rep) if attempt > retries => {
                            fails.lock().await.push(ChunkFailure {
                                chunk: idx,
                                items: chunk.clone(),
                                node: "local".to_owned(),
                                exit_code: rep.exit_code,
                                error: None,
                            });
                            if fail_fast {
                                abort.store(true, std::sync::atomic::Ordering::Relaxed);
                            }
                            break;
                        }
                        Err(e) if attempt > retries => {
                            fails.lock().await.push(ChunkFailure {
                                chunk: idx,
                                items: chunk.clone(),
                                node: "local".to_owned(),
                                exit_code: 1,
                                error: Some(format!("{e:#}")),
                            });
                            if fail_fast {
                                abort.store(true, std::sync::atomic::Ordering::Relaxed);
                            }
                            break;
                        }
                        _ => {
                            tokio::time::sleep(Duration::from_millis(250)).await;
                        }
                    }
                }
            }
        });
    }

    while let Some(res) = join_set.join_next().await {
        if let Err(e) = res {
            failures.lock().await.push(ChunkFailure {
                chunk: 0,
                items: Vec::new(),
                node: "worker".to_owned(),
                exit_code: 1,
                error: Some(format!("worker task panicked: {e}")),
            });
        }
    }

    if ephemeral && !keep_remote {
        let cl = current_exe_or_cl();
        let via = base_arc.via.as_arg();
        let root = &cfg.remote_staging_root;
        for (worker, _) in &remote_workers {
            let cleanup = if worker.os.eq_ignore_ascii_case("windows") {
                format!(r#"rmdir /s /q "%USERPROFILE%\{root}\{job_id}" 2>nul & echo OK"#)
            } else {
                format!("rm -rf ~/{root}/{job_id}")
            };
            let mut clean_cmd = Command::new(&cl);
            hide_window(&mut clean_cmd);
            let _ = clean_cmd
                .args(["run", "--via", via, &worker.device, &cleanup])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .await;
        }
    }

    let comp_map = completed.lock().await.clone();
    let mut fail_vec = failures.lock().await.clone();
    // If every worker left, unclaimed chunks must not be reported as successes.
    for (chunk, items) in queue.lock().await.drain(..) {
        fail_vec.push(ChunkFailure {
            chunk,
            items,
            node: "unassigned".into(),
            exit_code: 1,
            error: Some("No remaining worker to run this chunk".into()),
        });
    }
    let elapsed_s = round2(started.elapsed().as_secs_f64());
    let ok = fail_vec.is_empty();
    eprintln!(
        "[rl map] Done in {elapsed_s:.1}s: {:?}, failures={}",
        comp_map,
        fail_vec.len()
    );

    Ok(MapReport {
        plan: None,
        ok,
        job: job_id,
        total_items: map.items.len(),
        total_chunks,
        completed_by_node: comp_map,
        failed_chunks: fail_vec.len(),
        failures: fail_vec,
        elapsed_s,
    })
}

fn unix_shell_quote(value: &str) -> String {
    if value.is_empty() {
        return "''".to_owned();
    }
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn build_fallback_unix_command(
    command: &[String],
    root: &str,
    remote_job_rel: &str,
    out_rel: &str,
    shared_name: Option<&str>,
) -> String {
    let shared_rel = match shared_name {
        Some(name) => format!("{root}/_shared/{name}"),
        None => format!("{root}/_shared"),
    };
    let joined = command
        .iter()
        .map(|arg| {
            unix_shell_quote(arg)
                .replace("{in}", "'\"$RENDER_IN\"'")
                .replace("{out}", "'\"$RENDER_OUT\"'")
                .replace("{work}", "'\"$RENDER_WORK\"'")
                .replace("{shared}", "'\"$RENDER_SHARED\"'")
                .replace("{mount}", "'\"$RENDER_MOUNT\"'")
                .replace("{python}", "'python3'")
        })
        .collect::<Vec<_>>()
        .join(" ");
    format!(
        "RENDER_IN=\"$HOME/{remote_job_rel}/in\" RENDER_OUT=\"$HOME/{out_rel}\" \
         RENDER_WORK=\"$HOME/{remote_job_rel}\" RENDER_SHARED=\"$HOME/{shared_rel}\" \
         RENDER_MOUNT=\"$HOME/{root}/_shared\" && \
         export RENDER_IN RENDER_OUT RENDER_WORK RENDER_SHARED RENDER_MOUNT && \
         mkdir -p \"$RENDER_OUT\" && cd \"$RENDER_WORK\" && \
         if [ -x \"$HOME/.local/bin/render-link\" ] && \"$HOME/.local/bin/render-link\" pool participation --help >/dev/null 2>&1; then \
             \"$HOME/.local/bin/render-link\" pool worker-exec -- {joined}; \
         elif [ -x \"$HOME/.local/bin/cl\" ] && \"$HOME/.local/bin/cl\" pool participation --help >/dev/null 2>&1; then \
             \"$HOME/.local/bin/cl\" pool worker-exec -- {joined}; \
         elif [ ! -e \"$HOME/.local/share/Alterra/pool-participation.json\" ]; then {joined}; \
         else echo 'Install render-link on this worker to run pool jobs' >&2; exit 1; fi"
    )
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn inherited_log_pipe_preserves_output_and_cannot_stall_a_batch() {
        use tokio::io::AsyncWriteExt;
        let (mut writer, reader) = tokio::io::duplex(64);
        writer.write_all(b"job finished").await.unwrap();
        let (parent, exited) = tokio::sync::watch::channel(());
        drop(parent);
        let (bytes, truncated) =
            tokio::time::timeout(Duration::from_secs(5), read_job_log(reader, exited))
                .await
                .expect("worker never advanced past the inherited pipe");
        assert!(truncated);
        assert_eq!(bytes, b"job finished");
        drop(writer);
    }

    #[test]
    fn explicit_map_target_restricts_staging_and_workers() {
        let cfg: PoolConfig = serde_json::from_value(json!({
            "excluded": ["off"],
            "workers": [
                {"name": "a", "device": "host-a"},
                {"name": "b", "device": "host-b"},
                {"name": "off", "device": "host-off"}
            ]
        }))
        .unwrap();
        let (local, split) = map_pool(&cfg, "local", false).unwrap();
        assert!(split && local.workers.is_empty());
        let (peer, split) = map_pool(&cfg, "host-b", true).unwrap();
        assert!(!split);
        assert_eq!(peer.workers.len(), 1);
        assert_eq!(peer.workers[0].name, "b");
        assert!(map_pool(&cfg, "unknown", true).is_err());
        assert!(map_pool(&cfg, "off", true).is_err());
        assert!(map_pool(&cfg, "host-off", true).is_err());
    }

    #[test]
    fn fallback_unix_command_quotes_arguments_and_expands_placeholders() {
        let cmd = build_fallback_unix_command(
            &[
                "{python}".into(),
                "-c".into(),
                "print('hi world')".into(),
                "{in}/my file.txt".into(),
                "{shared}/kit".into(),
            ],
            "cl-renders",
            "cl-renders/job1",
            "cl-renders/job1/out",
            Some("assets"),
        );
        assert!(cmd.contains("RENDER_SHARED=\"$HOME/cl-renders/_shared/assets\""));
        assert!(cmd.contains("'print('\\''hi world'\\'')'"));
        assert!(cmd.contains("'\"$RENDER_IN\"'/my file.txt'"));
        assert!(cmd.contains("'\"$RENDER_SHARED\"'/kit'"));
        assert!(cmd.contains("'python3'"));
    }

    #[test]
    fn render_bake_and_unreal_jobs_never_fall_back_to_local_in_auto() {
        let argv = |items: &[&str]| items.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        let blender = argv(&["blender", "-b", "scene.blend", "-f", "1"]);
        assert!(is_remote_only_in_auto(
            None,
            &infer_kind(&blender, None),
            &blender
        ));
        let wrapped = argv(&["python", "run.py", "/opt/blender/blender", "scene.blend"]);
        assert!(is_remote_only_in_auto(None, "compute", &wrapped));
        let unreal = argv(&["bash", "Tools/ue.sh", "build"]);
        assert!(is_remote_only_in_auto(None, "compute", &unreal));
        let script = argv(&["python", "sweep.py"]);
        assert!(is_remote_only_in_auto(Some("bake"), "bake", &script));
        assert!(is_remote_only_in_auto(Some("Unreal"), "Unreal", &script));
        assert!(is_remote_only_in_auto(Some("render"), "render", &script));

        // Light work may still run here: plain scripts, builds, and image tools
        // whose kind was only inferred.
        assert!(!is_remote_only_in_auto(None, "compute", &script));
        let magick = argv(&["magick", "a.png", "b.jpg"]);
        assert!(!is_remote_only_in_auto(
            None,
            &infer_kind(&magick, None),
            &magick
        ));
        let cargo = argv(&["cargo", "test"]);
        assert!(!is_remote_only_in_auto(
            None,
            &infer_kind(&cargo, None),
            &cargo
        ));
    }

    #[test]
    fn result_pictures_get_markdown_tags_with_absolute_paths() {
        let files = vec![
            "/tmp/out/frame 0001.png".to_owned(),
            "/tmp/out/log.txt".to_owned(),
            r"C:\out\shot.JPG".to_owned(),
        ];
        assert_eq!(
            markdown_images_for(&files),
            vec![
                "![frame 0001](</tmp/out/frame 0001.png>)".to_owned(),
                "![shot](C:/out/shot.JPG)".to_owned(),
            ]
        );
    }

    #[test]
    fn a_missing_program_is_named_before_the_job_starts() {
        let dir = tempfile::tempdir().unwrap();
        let err = missing_program_error("no-such-program-xyz-123", dir.path()).unwrap();
        assert!(err.contains("no-such-program-xyz-123") && err.contains("not found"));
        assert!(missing_program_error("./tool.sh", dir.path()).is_some());
        std::fs::write(dir.path().join("tool.sh"), "#!/bin/sh\n").unwrap();
        assert!(missing_program_error("./tool.sh", dir.path()).is_none());
        let on_path = if cfg!(windows) { "cmd" } else { "sh" };
        assert!(missing_program_error(on_path, dir.path()).is_none());
    }

    #[test]
    fn generated_job_names_are_replaced_by_the_command() {
        assert_eq!(
            readable_job_label("nightly-bake", Some("blender -b x")),
            "nightly-bake"
        );
        assert_eq!(
            readable_job_label(
                "job-a1b2c3",
                Some("/usr/bin/python3 sweep.py --n 4 --seed 1 --x")
            ),
            "python3 sweep.py --n 4"
        );
        assert_eq!(readable_job_label("job-a1b2c3", None), "job-a1b2c3");
    }

    #[test]
    fn expands_numeric_ranges_with_optional_step() {
        assert_eq!(expand_range("1..4").unwrap(), vec!["1", "2", "3", "4"]);
        assert_eq!(expand_range("0..6:2").unwrap(), vec!["0", "2", "4", "6"]);
        assert!(expand_range("5..2").is_err());
        assert!(expand_range("1..5:0").is_err());
    }

    #[test]
    fn expands_chunk_placeholders() {
        let tmpl = vec![
            "python".into(),
            "run.py".into(),
            "{item}".into(),
            "{item_stem}".into(),
            "{items_csv}".into(),
            "{chunk}".into(),
        ];
        let out = expand_chunk_tokens(&tmpl, 2, &["clips/slide.npz".into()]);
        assert_eq!(
            out,
            vec![
                "python",
                "run.py",
                "clips/slide.npz",
                "slide",
                "clips/slide.npz",
                "2"
            ]
        );
    }

    #[test]
    fn blender_job_detection_handles_paths_placeholders_files_and_non_blender_tools() {
        let argv = |items: &[&str]| items.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        assert!(is_blender_job(
            None,
            &argv(&["blender", "-b", "scene.blend", "-f", "1"]),
            &[]
        ));
        assert!(is_blender_job(
            None,
            &argv(&[
                r"C:\Program Files\Blender Foundation\Blender 5.0\blender.exe",
                "-b"
            ]),
            &[]
        ));
        assert!(is_blender_job(
            None,
            &argv(&[
                "/Applications/Blender.app/Contents/MacOS/Blender",
                "-f",
                "1"
            ]),
            &[]
        ));
        assert!(is_blender_job(
            None,
            &argv(&["/opt/blender-5.0.1/blender-5.0.1", "-b"]),
            &[]
        ));
        assert!(is_blender_job(None, &argv(&["{blender}", "-b"]), &[]));
        assert!(is_blender_job(
            None,
            &argv(&["sh", "-c", r#"blender -b "{in}/hero.blend" -f 1"#]),
            &[]
        ));
        assert!(is_blender_job(
            None,
            &argv(&["python", "-c", "import bpy; bpy.ops.render.render()"]),
            &[]
        ));
        assert!(is_blender_job(
            Some("blender"),
            &argv(&["python", "render.py"]),
            &[]
        ));
        assert!(is_blender_job(
            None,
            &argv(&["python", "render.py"]),
            &[PathBuf::from("assets/scene.blend")]
        ));

        assert!(!is_blender_job(
            Some("render"),
            &argv(&["bob", "codex", "a.pipe"]),
            &[]
        ));
        assert!(!is_blender_job(
            None,
            &argv(&["magick", "my_blended_texture.png", "out.jpg"]),
            &[]
        ));
        assert!(!is_blender_job(
            None,
            &argv(&["cat", "blender-notes.txt"]),
            &[]
        ));
    }

    #[tokio::test]
    async fn pool_map_rejects_blender_jobs_while_allowing_non_blender_maps() {
        let cfg = PoolConfig {
            version: 1,
            default_via: "auto".into(),
            remote_staging_root: "cl-renders".into(),
            local_min_free_mib: 0,
            mount_local: None,
            excluded: Vec::new(),
            workers: Vec::new(),
        };
        let make_opts = |command: &[&str], kind: Option<&str>, files: Vec<PathBuf>| MapOptions {
            items: vec!["1".into(), "2".into()],
            chunk_size: 1,
            split: true,
            room_workers: 2,
            retries: 0,
            fail_fast: false,
            run: RunOptions {
                target: "auto".into(),
                reserve_ram_mib: None,
                reserve_vram_mib: None,
                memory_limit_mib: None,
                owner: None,
                priority: None,
                whole_gpu: false,
                gpu_slots: 1,
                lock: LockMode::Gpu,
                via: Route::Auto,
                job: Some("map-test".into()),
                sync_in: Vec::new(),
                files,
                excludes: Vec::new(),
                sync_delete: false,
                checksum: false,
                out: None,
                shared_dir: None,
                cwd: None,
                env: HashMap::new(),
                kind: kind.map(str::to_owned),
                py_env: None,
                py_deps: Vec::new(),

                wait_secs: 60,
                timeout_secs: None,
                local_min_free_mib: 0,
                keep_remote: false,
                dry_run: true,
                capture_output: true,
                command: command.iter().map(|s| (*s).to_owned()).collect(),
            },
        };

        for opts in [
            make_opts(
                &["blender", "-b", "scene.blend", "-f", "{item}"],
                None,
                vec![],
            ),
            make_opts(&["python", "render.py", "{item}"], Some("blender"), vec![]),
            make_opts(
                &["python", "render.py", "{item}"],
                None,
                vec![PathBuf::from("hero.blend")],
            ),
            make_opts(
                &["sh", "-c", "blender -b scene.blend -f {item}"],
                None,
                vec![],
            ),
        ] {
            let err = run_map(&cfg, opts).await.unwrap_err().to_string();
            assert!(
                err.contains("Blender jobs cannot be pooled"),
                "unexpected error: {err}"
            );
        }

        let ok = run_map(
            &cfg,
            make_opts(&["bob", "codex", "{item}.pipe"], Some("render"), vec![]),
        )
        .await
        .expect("non-Blender map dry-run should still succeed");
        assert!(ok.ok);
        assert_eq!(ok.total_chunks, 2);
    }

    #[test]
    fn wildcard_matching_handles_star_and_question() {
        assert!(wildcard_match("*.png", "frame_001.png"));
        assert!(!wildcard_match("*.png", "frame_001.jpg"));
        assert!(wildcard_match("clip_?.npz", "clip_a.npz"));
        assert!(!wildcard_match("clip_?.npz", "clip_ab.npz"));
    }

    #[test]
    fn strip_render_metrics_removes_protocol_lines_only() {
        let raw =
            "hello-win-ok\r\n__RENDER_METRICS__ {\"run_id\": \"abc\", \"exec_s\": 0.2}\r\nsecond\n";
        assert_eq!(strip_render_metrics(raw), "hello-win-ok\r\nsecond\n");

        let only_metrics = "__RENDER_METRICS__ {\"run_id\": \"abc\"}\n";
        assert_eq!(strip_render_metrics(only_metrics), "");

        let plain = "line1\nline2";
        assert_eq!(strip_render_metrics(plain), "line1\nline2");
    }
}
