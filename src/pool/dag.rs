//! Multi-stage parallel DAG pipeline scheduler for `cl pipeline`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use tokio::task::JoinSet;

use super::exec::{MapOptions, RunOptions, expand_item_list, run_map, run_single};
use super::{LockMode, PoolConfig};
use crate::util::Route;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PipelineSpec {
    #[serde(default = "default_pipeline_name")]
    pub name: String,
    #[serde(default)]
    pub sync_in: Vec<PathBuf>,
    #[serde(default)]
    pub files: Vec<PathBuf>,
    #[serde(default)]
    pub excludes: Vec<String>,
    #[serde(default)]
    pub sync_delete: bool,
    #[serde(default)]
    pub out: Option<PathBuf>,
    #[serde(default)]
    pub shared_dir: Option<String>,
    #[serde(default)]
    pub via: Option<String>,
    #[serde(default)]
    pub fail_fast: bool,
    pub tasks: Vec<PipelineTask>,
}

fn default_pipeline_name() -> String {
    "pipeline".to_owned()
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PipelineTask {
    pub id: String,
    #[serde(default)]
    pub after: Vec<String>,
    pub cmd: Vec<String>,
    #[serde(default)]
    pub target: Option<String>,
    #[serde(default)]
    pub lock: Option<String>,
    #[serde(default)]
    pub gpu_slots: Option<u8>,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub env: HashMap<String, String>,
    #[serde(default)]
    pub sync_in: Option<Vec<PathBuf>>,
    #[serde(default)]
    pub files: Option<Vec<PathBuf>>,
    #[serde(default)]
    pub excludes: Option<Vec<String>>,
    #[serde(default)]
    pub sync_delete: Option<bool>,
    #[serde(default)]
    pub checksum: Option<bool>,
    #[serde(default)]
    pub out: Option<PathBuf>,
    #[serde(default)]
    pub shared_dir: Option<String>,
    #[serde(default)]
    pub py_env: Option<String>,
    #[serde(default)]
    pub py_deps: Vec<String>,
    #[serde(default)]
    pub retries: u32,
    #[serde(default)]
    pub wait_secs: Option<u64>,
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    #[serde(default)]
    pub local_min_free_mib: Option<u64>,
    #[serde(default)]
    pub map: Vec<String>,
    #[serde(default)]
    pub map_file: Option<String>,
    #[serde(default)]
    pub map_glob: Option<String>,
    #[serde(default)]
    pub map_range: Option<String>,
    #[serde(default)]
    pub chunk_size: Option<usize>,
    #[serde(default)]
    pub split: Option<bool>,
    #[serde(default)]
    pub room_workers: Option<usize>,
}

impl PipelineTask {
    pub fn is_map(&self) -> bool {
        !self.map.is_empty()
            || self.map_file.is_some()
            || self.map_glob.is_some()
            || self.map_range.is_some()
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct TaskOutcome {
    pub id: String,
    pub status: String,
    pub exit_code: Option<i32>,
    pub elapsed_s: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PipelineReport {
    pub name: String,
    pub ok: bool,
    pub elapsed_s: f64,
    pub tasks: Vec<TaskOutcome>,
}

/// Validates task IDs, dependency references, and acyclicity (Kahn's algorithm).
/// Returns a valid topological order of task IDs.
pub fn validate_dag(spec: &PipelineSpec) -> Result<Vec<String>> {
    ensure!(
        !spec.tasks.is_empty(),
        "pipeline must contain at least one task"
    );

    let mut seen = HashSet::new();
    for task in &spec.tasks {
        let id = task.id.as_str();
        ensure!(
            !id.is_empty() && id == id.trim(),
            "every pipeline task id must be non-empty without surrounding whitespace"
        );
        ensure!(
            id.len() <= 64
                && !id.contains("..")
                && id
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
                && id.chars().next().is_some_and(|c| c.is_ascii_alphanumeric()),
            "invalid task id `{id}`: use 1-64 characters from [A-Za-z0-9._-] starting with a letter or digit"
        );
        ensure!(
            seen.insert(id.to_owned()),
            "duplicate pipeline task id `{id}`"
        );
        ensure!(!task.cmd.is_empty(), "task `{id}` has an empty `cmd`");
        if task.is_map() {
            let task_files = task.files.as_deref().unwrap_or(&spec.files);
            ensure!(
                !super::exec::is_blender_job(task.kind.as_deref(), &task.cmd, task_files),
                "pipeline task `{id}` cannot pool or fan out Blender jobs across machines; \
                 run a single Blender task (without `map`) or delegate a single job with \
                 `cl pool run` / `cl pool submit`"
            );
        }
        if let Some(lock) = task.lock.as_deref() {
            LockMode::parse(lock).with_context(|| format!("invalid lock mode on task `{id}`"))?;
        }
    }

    let mut indegree: HashMap<&str, usize> = HashMap::new();
    let mut dependents: HashMap<&str, Vec<&str>> = HashMap::new();
    for task in &spec.tasks {
        indegree.insert(task.id.as_str(), 0);
        dependents.insert(task.id.as_str(), Vec::new());
    }
    for task in &spec.tasks {
        let mut unique_deps = HashSet::new();
        for dep in &task.after {
            ensure!(
                seen.contains(dep.as_str()),
                "task `{}` depends on unknown task `{dep}`",
                task.id
            );
            ensure!(
                dep != &task.id,
                "task `{}` cannot depend on itself",
                task.id
            );
            if unique_deps.insert(dep.as_str()) {
                *indegree.get_mut(task.id.as_str()).unwrap() += 1;
                dependents
                    .get_mut(dep.as_str())
                    .unwrap()
                    .push(task.id.as_str());
            }
        }
    }

    let mut q: VecDeque<&str> = spec
        .tasks
        .iter()
        .filter(|t| indegree[t.id.as_str()] == 0)
        .map(|t| t.id.as_str())
        .collect();
    let mut order = Vec::with_capacity(spec.tasks.len());
    while let Some(id) = q.pop_front() {
        order.push(id.to_owned());
        for &next in &dependents[id] {
            let deg = indegree.get_mut(next).unwrap();
            *deg -= 1;
            if *deg == 0 {
                q.push_back(next);
            }
        }
    }

    if order.len() != spec.tasks.len() {
        let stuck: Vec<&str> = spec
            .tasks
            .iter()
            .filter(|t| indegree[t.id.as_str()] > 0)
            .map(|t| t.id.as_str())
            .collect();
        bail!(
            "pipeline contains a dependency cycle involving: {}",
            stuck.join(", ")
        );
    }
    Ok(order)
}

pub async fn run_pipeline(
    cfg: &PoolConfig,
    spec: PipelineSpec,
    dry_run: bool,
    override_via: Option<Route>,
    capture_output: bool,
) -> Result<PipelineReport> {
    let order = validate_dag(&spec)?;
    let started = Instant::now();

    if dry_run {
        let tasks = order
            .into_iter()
            .map(|id| {
                let t = spec.tasks.iter().find(|x| x.id == id).unwrap();
                TaskOutcome {
                    id,
                    status: if t.is_map() {
                        "dry-run (map)".to_owned()
                    } else {
                        "dry-run".to_owned()
                    },
                    exit_code: Some(0),
                    elapsed_s: 0.0,
                    target: t.target.clone().or_else(|| Some("auto".to_owned())),
                    error: None,
                }
            })
            .collect();
        return Ok(PipelineReport {
            name: spec.name,
            ok: true,
            elapsed_s: 0.0,
            tasks,
        });
    }

    let default_via = match override_via {
        Some(v) => v,
        None => match spec.via.as_deref() {
            Some(v) => {
                Route::from_arg(v).with_context(|| format!("invalid pipeline `via`: `{v}`"))?
            }
            None => Route::Auto,
        },
    };

    let task_map: HashMap<String, PipelineTask> = spec
        .tasks
        .iter()
        .cloned()
        .map(|t| (t.id.clone(), t))
        .collect();
    let mut pending: HashSet<String> = task_map.keys().cloned().collect();
    let mut done_ok: HashSet<String> = HashSet::new();
    let mut failed_or_skipped: HashSet<String> = HashSet::new();
    let mut outcomes: HashMap<String, TaskOutcome> = HashMap::new();
    let mut running: JoinSet<TaskOutcome> = JoinSet::new();
    let cfg = Arc::new(cfg.clone());
    let pipeline_name = spec.name.clone();
    let shared_sync_in = spec.sync_in.clone();
    let shared_files = spec.files.clone();
    let shared_excludes = spec.excludes.clone();
    let shared_sync_delete = spec.sync_delete;
    let shared_out = spec.out.clone();
    let shared_dir_default = spec.shared_dir.clone();

    eprintln!(
        "[rl pipeline] Starting `{}` ({} task(s), topological order: {})",
        pipeline_name,
        task_map.len(),
        order.join(" -> ")
    );

    loop {
        // Propagate skips to a fixed point so multi-hop chains (A -> B -> C)
        // never stall when an upstream task fails.
        loop {
            let to_skip: Vec<String> = pending
                .iter()
                .filter(|id| {
                    let t = &task_map[*id];
                    t.after.iter().any(|dep| failed_or_skipped.contains(dep))
                        || (spec.fail_fast && !failed_or_skipped.is_empty())
                })
                .cloned()
                .collect();
            if to_skip.is_empty() {
                break;
            }
            for id in to_skip {
                pending.remove(&id);
                failed_or_skipped.insert(id.clone());
                eprintln!("[rl pipeline] Skipped `{id}` (upstream dependency failed)");
                outcomes.insert(
                    id.clone(),
                    TaskOutcome {
                        id,
                        status: "skipped".to_owned(),
                        exit_code: None,
                        elapsed_s: 0.0,
                        target: None,
                        error: Some("upstream dependency failed".to_owned()),
                    },
                );
            }
        }

        // Launch every pending task whose dependencies have all succeeded.
        let ready: Vec<String> = order
            .iter()
            .filter(|id| {
                pending.contains(*id) && task_map[*id].after.iter().all(|dep| done_ok.contains(dep))
            })
            .cloned()
            .collect();

        for id in ready {
            pending.remove(&id);
            let task = task_map[&id].clone();
            let cfg_c = Arc::clone(&cfg);
            let p_name = pipeline_name.clone();
            let def_sync = shared_sync_in.clone();
            let def_files = shared_files.clone();
            let def_excludes = shared_excludes.clone();
            let def_sync_delete = shared_sync_delete;
            let def_out = shared_out.clone();
            let def_shared = shared_dir_default.clone();
            eprintln!("[rl pipeline] Launching `{id}`...");
            running.spawn(async move {
                execute_pipeline_task(
                    &cfg_c,
                    &p_name,
                    task,
                    default_via,
                    def_sync,
                    def_files,
                    def_excludes,
                    def_sync_delete,
                    def_out,
                    def_shared,
                    capture_output,
                )
                .await
            });
        }

        if let Some(joined) = running.join_next().await {
            let outcome = match joined {
                Ok(o) => o,
                Err(e) => TaskOutcome {
                    id: "unknown".to_owned(),
                    status: "failed".to_owned(),
                    exit_code: Some(1),
                    elapsed_s: 0.0,
                    target: None,
                    error: Some(format!("task panicked: {e}")),
                },
            };
            let ok = outcome.status == "done";
            eprintln!(
                "[rl pipeline] Finished `{}`: {} ({:.1}s)",
                outcome.id, outcome.status, outcome.elapsed_s
            );
            if ok {
                done_ok.insert(outcome.id.clone());
            } else {
                failed_or_skipped.insert(outcome.id.clone());
            }
            outcomes.insert(outcome.id.clone(), outcome);
        } else if pending.is_empty() {
            break;
        } else {
            bail!("pipeline stalled with unresolved tasks: {:?}", pending);
        }
    }

    let ordered_outcomes: Vec<TaskOutcome> = order
        .into_iter()
        .filter_map(|id| outcomes.remove(&id))
        .collect();
    let all_ok = ordered_outcomes.iter().all(|o| o.status == "done");
    Ok(PipelineReport {
        name: pipeline_name,
        ok: all_ok,
        elapsed_s: round2(started.elapsed().as_secs_f64()),
        tasks: ordered_outcomes,
    })
}

fn pipeline_job_name(pipeline_name: &str, task_id: &str) -> String {
    let sanitize = |raw: &str| -> String {
        let mut out = String::with_capacity(raw.len());
        let mut prev_dot = false;
        for ch in raw.chars() {
            let mapped = if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') {
                ch
            } else {
                '-'
            };
            if mapped == '.' && prev_dot {
                continue;
            }
            prev_dot = mapped == '.';
            out.push(mapped);
        }
        out.trim_matches(|c: char| !c.is_ascii_alphanumeric())
            .to_owned()
    };

    let p = sanitize(pipeline_name);
    let t = sanitize(task_id);
    let mut combined = match (p.is_empty(), t.is_empty()) {
        (false, false) => format!("{p}-{t}"),
        (true, false) => t,
        (false, true) => p,
        (true, true) => "pipeline".to_owned(),
    };
    if combined.len() > 64 {
        combined.truncate(64);
        combined = combined
            .trim_end_matches(|c: char| !c.is_ascii_alphanumeric())
            .to_owned();
    }
    if combined
        .chars()
        .next()
        .is_none_or(|c| !c.is_ascii_alphanumeric())
    {
        combined.insert(0, 'p');
        combined.truncate(64);
    }
    combined
}

#[allow(clippy::too_many_arguments)]
async fn execute_pipeline_task(
    cfg: &PoolConfig,
    pipeline_name: &str,
    task: PipelineTask,
    via: Route,
    default_sync_in: Vec<PathBuf>,
    default_files: Vec<PathBuf>,
    default_excludes: Vec<String>,
    default_sync_delete: bool,
    default_out: Option<PathBuf>,
    default_shared: Option<String>,
    capture_output: bool,
) -> TaskOutcome {
    let t0 = Instant::now();
    let job_name = pipeline_job_name(pipeline_name, &task.id);
    let lock = match task.lock.as_deref() {
        Some(v) => LockMode::parse(v).unwrap_or(LockMode::Auto),
        None => LockMode::Auto,
    };
    let sync_in = task.sync_in.clone().unwrap_or(default_sync_in);
    let files = task.files.clone().unwrap_or(default_files);
    let excludes = task.excludes.clone().unwrap_or(default_excludes);
    let sync_delete = task.sync_delete.unwrap_or(default_sync_delete);
    let out = task.out.clone().or(default_out);
    let shared_dir = task.shared_dir.clone().or(default_shared);

    if task.is_map() {
        let items = match expand_item_list(
            &task.map,
            task.map_file.as_deref(),
            task.map_glob.as_deref(),
            task.map_range.as_deref(),
        ) {
            Ok(v) => v,
            Err(e) => {
                return TaskOutcome {
                    id: task.id,
                    status: "failed".to_owned(),
                    exit_code: Some(1),
                    elapsed_s: round2(t0.elapsed().as_secs_f64()),
                    target: Some("map".to_owned()),
                    error: Some(format!("{e:#}")),
                };
            }
        };
        let opts = MapOptions {
            items,
            chunk_size: task.chunk_size.unwrap_or(1),
            split: task.split.unwrap_or(true),
            room_workers: task.room_workers.unwrap_or(2),
            gpu_slots: task.gpu_slots.unwrap_or(1),
            lock,
            via,
            job: Some(job_name),
            sync_in,
            files,
            excludes,
            sync_delete,
            checksum: task.checksum.unwrap_or(false),
            out,
            shared_dir,
            cwd: task.cwd,
            env: task.env,
            kind: task.kind,
            py_env: task.py_env,
            py_deps: task.py_deps,
            retries: task.retries,
            fail_fast: false,
            wait_secs: task.wait_secs.unwrap_or(3600),
            timeout_secs: task.timeout_secs,
            local_min_free_mib: task.local_min_free_mib.unwrap_or(cfg.local_min_free_mib),
            keep_remote: true,
            dry_run: false,
            capture_output,
            command: task.cmd,
        };
        return match run_map(cfg, opts).await {
            Ok(rep) => TaskOutcome {
                id: task.id,
                status: if rep.ok { "done" } else { "failed" }.to_owned(),
                exit_code: Some(if rep.ok { 0 } else { 1 }),
                elapsed_s: round2(t0.elapsed().as_secs_f64()),
                target: Some(format!("map ({} chunks)", rep.total_chunks)),
                error: if rep.ok {
                    None
                } else {
                    Some(format!("{} chunk(s) failed", rep.failed_chunks))
                },
            },
            Err(e) => TaskOutcome {
                id: task.id,
                status: "failed".to_owned(),
                exit_code: Some(1),
                elapsed_s: round2(t0.elapsed().as_secs_f64()),
                target: Some("map".to_owned()),
                error: Some(format!("{e:#}")),
            },
        };
    }

    let opts = RunOptions {
        target: task.target.unwrap_or_else(|| "auto".to_owned()),
        via,
        job: Some(job_name),
        sync_in,
        files,
        excludes,
        sync_delete,
        checksum: task.checksum.unwrap_or(false),
        out,
        shared_dir,
        cwd: task.cwd,
        env: task.env,
        lock,
        gpu_slots: task.gpu_slots.unwrap_or(1),
        kind: task.kind,
        py_env: task.py_env,
        py_deps: task.py_deps,
        wait_secs: task.wait_secs.unwrap_or(300),
        timeout_secs: task.timeout_secs,
        local_min_free_mib: task.local_min_free_mib.unwrap_or(cfg.local_min_free_mib),
        reserve_ram_mib: None,
        reserve_vram_mib: None,
        memory_limit_mib: None,
        priority: None,
        owner: None,
        whole_gpu: false,
        keep_remote: true,
        dry_run: false,
        capture_output,
        command: task.cmd,
    };
    let mut attempts = 0;
    loop {
        attempts += 1;
        match run_single(cfg, opts.clone()).await {
            Ok(res) if res.exit_code == 0 => {
                return TaskOutcome {
                    id: task.id,
                    status: "done".to_owned(),
                    exit_code: Some(0),
                    elapsed_s: round2(t0.elapsed().as_secs_f64()),
                    target: Some(res.target),
                    error: None,
                };
            }
            Ok(res) if attempts > task.retries => {
                return TaskOutcome {
                    id: task.id,
                    status: "failed".to_owned(),
                    exit_code: Some(res.exit_code),
                    elapsed_s: round2(t0.elapsed().as_secs_f64()),
                    target: Some(res.target),
                    error: Some(format!("exited with code {}", res.exit_code)),
                };
            }
            Err(e) if attempts > task.retries => {
                return TaskOutcome {
                    id: task.id,
                    status: "failed".to_owned(),
                    exit_code: Some(1),
                    elapsed_s: round2(t0.elapsed().as_secs_f64()),
                    target: None,
                    error: Some(format!("{e:#}")),
                };
            }
            _ => {
                eprintln!(
                    "[rl pipeline] Retrying `{}` (attempt {}/{})...",
                    task.id,
                    attempts + 1,
                    task.retries + 1
                );
            }
        }
    }
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_task(id: &str, after: &[&str]) -> PipelineTask {
        PipelineTask {
            id: id.into(),
            after: after.iter().map(|s| (*s).to_owned()).collect(),
            cmd: vec!["echo".into(), id.into()],
            target: None,
            lock: None,
            gpu_slots: None,
            kind: None,
            cwd: None,
            env: HashMap::new(),
            sync_in: None,
            files: None,
            excludes: None,
            sync_delete: None,
            checksum: None,
            out: None,
            shared_dir: None,
            py_env: None,
            py_deps: Vec::new(),
            retries: 0,
            wait_secs: None,
            timeout_secs: None,
            local_min_free_mib: None,
            map: Vec::new(),
            map_file: None,
            map_glob: None,
            map_range: None,
            chunk_size: None,
            split: None,
            room_workers: None,
        }
    }

    fn mk_spec(tasks: Vec<PipelineTask>) -> PipelineSpec {
        PipelineSpec {
            name: "test".into(),
            sync_in: Vec::new(),
            files: Vec::new(),
            excludes: Vec::new(),
            sync_delete: false,
            out: None,
            shared_dir: None,
            via: None,
            fail_fast: false,
            tasks,
        }
    }

    #[test]
    fn validates_diamond_dag_order() {
        let spec = mk_spec(vec![
            mk_task("prep", &[]),
            mk_task("sweep", &["prep"]),
            mk_task("render", &["prep"]),
            mk_task("encode", &["sweep", "render"]),
        ]);
        let order = validate_dag(&spec).unwrap();
        assert_eq!(order[0], "prep");
        assert_eq!(order[3], "encode");
        assert_eq!(order.len(), 4);
    }

    #[test]
    fn rejects_cycle_in_dag() {
        let spec = mk_spec(vec![mk_task("a", &["b"]), mk_task("b", &["a"])]);
        let err = validate_dag(&spec).unwrap_err().to_string();
        assert!(err.contains("cycle"), "{err}");
    }

    #[test]
    fn rejects_unknown_dependency() {
        let spec = mk_spec(vec![mk_task("a", &["ghost"])]);
        let err = validate_dag(&spec).unwrap_err().to_string();
        assert!(err.contains("unknown task"), "{err}");
    }

    #[test]
    fn rejects_invalid_task_id_and_lock_mode() {
        let mut bad_lock = mk_task("a", &[]);
        bad_lock.lock = Some("bogus".into());
        assert!(validate_dag(&mk_spec(vec![bad_lock])).is_err());

        assert!(validate_dag(&mk_spec(vec![mk_task("..bad", &[])])).is_err());
        assert!(validate_dag(&mk_spec(vec![mk_task(" spaced ", &[])])).is_err());
    }

    #[test]
    fn rejects_blender_map_stage_but_allows_single_blender_task() {
        let mut single = mk_task("render-one", &[]);
        single.cmd = vec![
            "blender".into(),
            "-b".into(),
            "scene.blend".into(),
            "-f".into(),
            "1".into(),
        ];
        assert!(validate_dag(&mk_spec(vec![single])).is_ok());

        let mut mapped = mk_task("render-many", &[]);
        mapped.cmd = vec![
            "blender".into(),
            "-b".into(),
            "scene.blend".into(),
            "-f".into(),
            "{item}".into(),
        ];
        mapped.map_range = Some("1..4".into());
        let err = validate_dag(&mk_spec(vec![mapped]))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("render-many") && err.contains("Blender"),
            "{err}"
        );

        let mut inherited_blend = mk_task("bake-many", &[]);
        inherited_blend.cmd = vec!["python".into(), "bake.py".into(), "{item}".into()];
        inherited_blend.map = vec!["a".into(), "b".into()];
        let mut spec = mk_spec(vec![inherited_blend]);
        spec.files = vec![PathBuf::from("asset.blend")];
        assert!(validate_dag(&spec).is_err());
    }

    #[test]
    fn sanitizes_pipeline_job_names_within_64_chars() {
        let name = pipeline_job_name("My Asset Pipeline / v2..3", "step_1");
        assert_eq!(name, "My-Asset-Pipeline---v2.3-step_1");
        assert!(name.len() <= 64);

        let long = pipeline_job_name(&"a".repeat(50), &"b".repeat(30));
        assert!(long.len() <= 64);
        assert!(long.chars().next().unwrap().is_ascii_alphanumeric());
    }

    #[tokio::test]
    async fn skips_multi_hop_downstream_tasks_without_stalling() {
        let mut a = mk_task("a", &[]);
        a.target = Some("local".into());
        a.lock = Some("none".into());
        a.wait_secs = Some(2);
        a.cmd = vec!["definitely-nonexistent-binary-cl-test".into()];
        let mut b = mk_task("b", &["a"]);
        b.target = Some("local".into());
        b.lock = Some("none".into());
        let mut c = mk_task("c", &["b"]);
        c.target = Some("local".into());
        c.lock = Some("none".into());

        let cfg = PoolConfig {
            version: 1,
            default_via: "auto".into(),
            remote_staging_root: "cl-renders".into(),
            local_min_free_mib: 0,
            mount_local: None,
            excluded: Vec::new(),
            workers: Vec::new(),
        };
        let rep = run_pipeline(&cfg, mk_spec(vec![a, b, c]), false, None, true)
            .await
            .expect("pipeline must return a report instead of stalling");
        assert!(!rep.ok);
        assert_eq!(rep.tasks.len(), 3);
        assert_eq!(rep.tasks[0].status, "failed");
        assert_eq!(rep.tasks[1].status, "skipped");
        assert_eq!(rep.tasks[2].status, "skipped");
    }
}
