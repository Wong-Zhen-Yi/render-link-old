//! Terminal views use the same pool, job records and signed releases as the desktop.

use anyhow::{Result, ensure};
use serde::Serialize;
use serde_json::json;

use crate::{
    pool::{self, NodeStatus, PoolConfig, guard, jobs, participation},
    transport, update, util,
};

fn state(node: &NodeStatus) -> &'static str {
    if !node.online {
        "offline"
    } else if node.error.is_some() {
        "unavailable"
    } else if !node.pool_enabled {
        "pool off"
    } else if node.guard.as_ref().is_some_and(|g| g.holding_new_jobs) {
        "holding"
    } else if node.busy || node.cpu_busy || !node.active_jobs.is_empty() {
        if node.job_scope.is_simple_only() {
            "busy (simple)"
        } else {
            "busy"
        }
    } else if node.job_scope.is_simple_only() {
        "ready (simple)"
    } else {
        "ready"
    }
}

pub async fn devices(as_json: bool) -> Result<i32> {
    let status = pool::gather_status(&PoolConfig::load()?).await;
    let devices: Vec<_> = std::iter::once(&status.local)
        .chain(&status.remotes)
        .collect();
    if as_json {
        println!("{}", json!({"devices":devices, "excluded":status.excluded}));
    } else {
        let width = devices
            .iter()
            .map(|d| d.name.len())
            .max()
            .unwrap_or(0)
            .max(6);
        println!(
            "{:width$}  {:<10}  {:<12}  {:>4}  {:>6}  Device",
            "Target", "OS", "Pool", "Jobs", "Queued"
        );
        for d in devices {
            println!(
                "{:width$}  {:<10}  {:<12}  {:>4}  {:>6}  {}",
                d.name,
                d.os,
                state(d),
                d.active_jobs.len(),
                d.queued_jobs,
                d.device
            );
        }
        if !status.excluded.is_empty() {
            println!("Excluded: {}", status.excluded.join(", "));
        }
    }
    Ok(0)
}

pub fn workloads(as_json: bool) -> Result<i32> {
    let profiles = pool::workloads::PROFILES;
    let simple_limits = pool::workloads::SimpleJobLimits::DEFAULT;
    if as_json {
        println!(
            "{}",
            json!({"workloads": profiles, "simple_limits": simple_limits})
        );
    } else {
        println!(
            "{:<16} {:<7} {:>5} {:>5}  Jobs",
            "Kind", "Tier", "RAM", "VRAM"
        );
        for p in profiles {
            println!(
                "{:<16} {:<7} {:>5} {:>5}  {}",
                p.kind, p.tier, p.reserve_ram_mib, p.reserve_vram_mib, p.jobs
            );
        }
        println!(
            "Simple-only limits: {}.",
            pool::workloads::SimpleJobLimits::SUMMARY
        );
        println!(
            "Estimates in MiB. Use --kind with run, submit or map. Pin model jobs to a prepared target."
        );
        println!("Only independent non-Blender commands can use map. See rl map --help.");
    }
    Ok(0)
}

pub fn history(query: Option<&str>, limit: usize, as_json: bool) -> Result<i32> {
    let cfg = PoolConfig::load()?;
    let query = query.unwrap_or_default().to_lowercase();
    let (snapshot, _) = jobs::read_local_jobs_snapshot(&cfg.remote_staging_root, "local", 100);
    let records: Vec<_> = snapshot
        .recent
        .iter()
        .filter(|job| {
            [
                &job.run_id,
                &job.job,
                &job.target,
                &job.status,
                job.owner.as_deref().unwrap_or_default(),
                job.kind.as_deref().unwrap_or_default(),
                job.label.as_deref().unwrap_or_default(),
            ]
            .iter()
            .any(|value| value.to_lowercase().contains(&query))
        })
        .take(limit)
        .collect();
    if as_json {
        println!("{}", json!({"jobs":records}));
    } else if records.is_empty() {
        println!("No matching jobs in local history.");
    } else {
        for job in records {
            println!(
                "{:<12}  {:<12}  {}  {}",
                job.target,
                job.status,
                job.run_id,
                job.label.as_deref().unwrap_or(&job.job)
            );
        }
    }
    Ok(0)
}

pub fn check_config(as_json: bool) -> Result<i32> {
    let cfg = PoolConfig::load()?;
    util::Route::from_arg(&cfg.default_via)?;
    ensure!(
        !cfg.remote_staging_root.trim().is_empty(),
        "Missing remote staging root"
    );
    let mut targets = std::collections::HashSet::new();
    for worker in &cfg.workers {
        let name = worker.name.trim().to_lowercase();
        ensure!(
            !name.is_empty() && !worker.device.trim().is_empty(),
            "Each worker needs a name and device"
        );
        ensure!(
            !matches!(name.as_str(), "auto" | "local"),
            "Reserved worker name: {name}"
        );
        ensure!(
            targets.insert(name.clone()),
            "Duplicate worker name: {name}"
        );
    }
    if as_json {
        println!("{}", json!({"ok":true, "config":cfg}));
    } else {
        println!(
            "Pool configuration OK. {} workers configured, {} excluded.",
            cfg.workers.len(),
            cfg.excluded.len()
        );
    }
    Ok(0)
}

#[derive(Serialize)]
#[serde(untagged)]
enum GuardHealth {
    Online {
        state: &'static str,
        running: usize,
        waiting: usize,
        #[serde(skip_serializing_if = "Option::is_none")]
        version: Option<String>,
    },
    Unavailable {
        error: String,
    },
}

async fn probe_guard(host: &str, port: u16) -> GuardHealth {
    match tokio::time::timeout(
        guard::PROBE_TIMEOUT,
        guard::fetch_remote_snapshot(host, port),
    )
    .await
    {
        Ok(Ok(s)) => GuardHealth::Online {
            state: if s.pool_enabled == Some(false) {
                "pool off"
            } else {
                s.state.as_str()
            },
            running: s.running.len(),
            waiting: s.waiting.len(),
            version: s.version,
        },
        Ok(Err(e)) => GuardHealth::Unavailable {
            error: e.to_string(),
        },
        Err(_) => GuardHealth::Unavailable {
            error: "timed out".into(),
        },
    }
}

pub async fn health(port: u16, as_json: bool) -> Result<()> {
    let cfg = PoolConfig::load()?;
    let participation = participation::status()?;
    let mut probes = tokio::task::JoinSet::new();
    let peers = cfg
        .workers
        .iter()
        .filter(|w| w.enabled && !cfg.is_excluded(&w.name))
        .map(|w| (w.name.clone(), w.device.clone()));
    for (name, host) in std::iter::once(("local".to_owned(), "127.0.0.1".to_owned())).chain(peers) {
        probes.spawn(async move { (name, probe_guard(&host, port).await) });
    }
    let mut guards = std::collections::BTreeMap::new();
    while let Some(result) = probes.join_next().await {
        let (name, status) = result?;
        guards.insert(name, status);
    }
    let transport_health = transport::health();
    if as_json {
        println!(
            "{}",
            json!({"version":update::VERSION, "transport":transport_health, "participation":participation, "guard_port":port, "guards":guards})
        );
    } else {
        println!(
            "Render Link {} on {}",
            update::VERSION,
            util::local_hostname()
        );
        println!(
            "SSH              {}",
            transport_health
                .ssh
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "not found (needed for remote jobs)".into())
        );
        println!(
            "Tailscale        {}",
            transport_health
                .tailscale
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "not found (optional peer discovery)".into())
        );
        println!(
            "Local pool       {}",
            match (
                participation.enabled,
                participation.job_scope.is_simple_only()
            ) {
                (true, true) => "on (simple jobs only)",
                (true, false) => "on (all jobs)",
                (false, true) => "off (simple jobs only when on)",
                (false, false) => "off",
            }
        );
        if participation.worker_update_required {
            println!("The installed Python worker needs an update.");
        }
        println!("Load guards on port {port}");
        for (name, status) in guards {
            match status {
                GuardHealth::Online {
                    state,
                    running,
                    waiting,
                    version,
                } => {
                    let ver = match version.as_deref() {
                        Some(v) if v != update::VERSION => {
                            format!(" · v{v} (differs from local v{})", update::VERSION)
                        }
                        Some(v) => format!(" · v{v}"),
                        None => String::new(),
                    };
                    println!("  {name:<15} {state} · {running} running, {waiting} waiting{ver}");
                }
                GuardHealth::Unavailable { error } => {
                    println!("  {name:<15} unavailable ({error})")
                }
            }
        }
    }
    Ok(())
}

pub fn update(
    check_only: bool,
    local: Option<Option<std::path::PathBuf>>,
    dir: Option<std::path::PathBuf>,
    no_peers: bool,
    as_json: bool,
) -> Result<()> {
    if let Some(source) = local {
        let installed = update::install_local(source.as_deref(), dir.as_deref(), as_json)?;
        let message = format!(
            "Installed local Render Link {} to {}. Running guard and desktop from that folder will restart automatically when idle.",
            installed.version,
            installed.install_dir.display()
        );
        if as_json {
            println!(
                "{}",
                json!({
                    "version": installed.version,
                    "source": installed.source_dir,
                    "install_dir": installed.install_dir,
                    "installed": true,
                    "local": true,
                    "message": message,
                })
            );
        } else {
            println!("{message}");
        }
        return Ok(());
    }
    let mut latest = None;
    let status = match update::check()? {
        update::Check::NoReleases => "No stable releases published yet.",
        update::Check::Current => "Render Link is up to date.",
        update::Check::Available(release) => {
            latest = Some(release.version().to_owned());
            if check_only {
                "A signed update is available. Run rl update to install it."
            } else {
                let staged = release.download()?;
                ensure!(
                    staged.prepare()?,
                    "Local jobs are active. Run rl update again when idle."
                );
                let gate = participation::idle_gate()?
                    .ok_or_else(|| anyhow::anyhow!("The pool is busy. Try again when idle."))?;
                staged.commit(gate)?;
                "Installed the signed update."
            }
        }
    };
    let installed = !check_only && latest.is_some();
    let local_version = if installed {
        latest.as_deref().unwrap_or(update::VERSION)
    } else {
        update::VERSION
    };
    let peers = if no_peers || update::peers::peer_updates_disabled() {
        Vec::new()
    } else {
        update::sync_peers_blocking(local_version, check_only, guard::DEFAULT_GUARD_PORT)?
    };
    if as_json {
        println!(
            "{}",
            json!({
                "version": update::VERSION,
                "update": latest,
                "installed": installed,
                "message": status,
                "peers": peers,
            })
        );
    } else {
        if let Some(version) = latest {
            println!("Render Link {} → {version}", update::VERSION);
        }
        println!("{status}");
        if !peers.is_empty() {
            println!("Peers");
            for peer in &peers {
                println!("  {:<15} {}", peer.name, peer.message);
            }
        }
    }
    Ok(())
}
