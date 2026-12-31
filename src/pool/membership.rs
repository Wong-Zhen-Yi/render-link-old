//! One read-only guard survey per account, shared by the daemon and stdio servers.
//! Each MCP session keeps its own cursor. Reading an event never consumes it.
use std::collections::{BTreeMap, VecDeque};
use std::fs::{self, File, TryLockError};
use std::net::IpAddr;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tokio::time::{Instant, sleep};

use super::{DeviceEntry, PoolConfig, PoolStatus, guard};

const HISTORY: usize = 32;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Join {
    pub id: u64,
    pub observed_ms: u64,
    pub device: String,
    pub configured: bool,
}

impl Join {
    pub fn message(&self) -> String {
        let mut message = format!("{} joined the render pool.", self.device);
        if !self.configured {
            message.push_str(" This computer has no worker configured for it.");
        }
        message
    }
}

#[derive(Serialize)]
pub(crate) struct Changes {
    pub cursor: u64,
    pub joins: Vec<Join>,
    pub history_gap: bool,
}

#[derive(Default, Serialize, Deserialize)]
struct Journal {
    initialized: bool,
    known: BTreeMap<String, Participation>,
    joins: VecDeque<Join>,
}

#[derive(Clone, Copy, PartialEq, Serialize, Deserialize)]
struct Participation {
    enabled: bool,
    generation: Option<u64>,
}

struct Observation {
    device: String,
    configured: bool,
    state: Participation,
}

impl Journal {
    fn cursor(&self) -> u64 {
        self.joins.back().map_or(0, |join| join.id)
    }

    fn observe(&mut self, observations: Vec<Observation>, complete: bool) -> bool {
        let mut changed = false;
        for Observation {
            device,
            configured,
            mut state,
        } in observations
        {
            let previous = self.known.get(&device).copied();
            // Old guards and worker scripts don't publish a generation.
            if state.enabled && state.generation.is_none() {
                state.generation = previous.and_then(|p| p.generation);
            }
            if previous == Some(state) {
                continue;
            }
            let joined = previous.map_or(self.initialized, |p| {
                !p.enabled
                    || matches!((p.generation, state.generation), (Some(a), Some(b)) if b > a)
            });
            if state.enabled && joined {
                self.joins.push_back(Join {
                    id: self.cursor() + 1,
                    observed_ms: guard::now_ms(),
                    device: device.clone(),
                    configured,
                });
                if self.joins.len() > HISTORY {
                    self.joins.pop_front();
                }
            }
            self.known.insert(device, state);
            changed = true;
        }
        // A failed connection is unknown, never evidence of leaving the pool.
        if complete && !self.initialized {
            self.initialized = true;
            changed = true;
        }
        changed
    }

    fn changes(self, after: Option<u64>) -> Changes {
        let cursor = self.cursor();
        let history_gap = after.is_some_and(|id| {
            id > cursor
                || self
                    .joins
                    .front()
                    .is_some_and(|j| j.id > id.saturating_add(1))
        });
        let joins = self
            .joins
            .into_iter()
            .filter(|j| history_gap || after.is_none_or(|id| j.id > id))
            .collect();
        Changes {
            cursor,
            joins,
            history_gap,
        }
    }
}

fn directory() -> Result<PathBuf> {
    Ok(super::home_dir()
        .context("missing home directory")?
        .join(".cache/render-link"))
}

fn open_lock(name: &str) -> Result<File> {
    let dir = directory()?;
    fs::create_dir_all(&dir)?;
    Ok(File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join(name))?)
}

fn read() -> Result<Journal> {
    match fs::read(directory()?.join("pool-joins.json")) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Journal::default()),
        Err(e) => Err(e.into()),
    }
}

fn record(observations: Vec<Observation>, complete: bool) -> Result<()> {
    // Only serialize the local read/modify/write, never hold this across network I/O.
    let lock = open_lock("pool-joins.lock")?;
    lock.lock()?;
    let mut journal = read()?;
    if journal.observe(observations, complete) {
        crate::util::atomic_write(&directory()?.join("pool-joins.json"), |file| {
            Ok(serde_json::to_writer(file, &journal)?)
        })?;
    }
    Ok(())
}

pub(crate) fn changes(after: Option<u64>) -> Result<Changes> {
    Ok(read()?.changes(after))
}

/// Lightweight `(mtime, size)` stamp for `pool-joins.json` so idle MCP loops
/// skip reading and parsing the journal when nothing changed.
pub(crate) fn journal_stamp() -> Option<(std::time::SystemTime, u64)> {
    let meta = fs::metadata(directory().ok()?.join("pool-joins.json")).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

// Reuse explicit status checks for script-only workers. An idle MCP session
// must never launch remote commands just to discover participation.
pub(crate) fn record_workers(status: &PoolStatus) -> Result<()> {
    let local = key(&crate::util::local_hostname());
    let observations: Vec<_> = status
        .remotes
        .iter()
        .filter(|n| {
            n.online
                && n.error.is_none()
                && key(&n.device) != local
                && !status
                    .excluded
                    .iter()
                    .any(|excluded| key(excluded) == key(&n.device))
                && n.guard.as_ref().is_none_or(|g| g.pool_enabled.is_none())
        })
        .map(|n| Observation {
            device: key(&n.device),
            configured: true,
            state: Participation {
                enabled: n.pool_enabled,
                generation: None,
            },
        })
        .collect();
    if !observations.is_empty() {
        record(observations, false)?;
    }
    Ok(())
}

fn key(device: &str) -> String {
    device
        .parse::<IpAddr>()
        .map(|ip| ip.to_string())
        .unwrap_or_else(|_| super::hint_key(device))
}

struct Peer {
    host: String,
    configured: bool,
}

fn peers(cfg: &PoolConfig, devices: &[DeviceEntry], local: &str) -> BTreeMap<String, Peer> {
    let mut peers = BTreeMap::new();
    let mut blocked: Vec<_> = cfg.excluded.iter().map(|s| key(s)).collect();
    blocked.push(key(local));
    for worker in &cfg.workers {
        if !worker.enabled || cfg.is_excluded(&worker.name) {
            blocked.push(key(&worker.device));
        }
    }
    for worker in &cfg.workers {
        let name = key(&worker.device);
        if !blocked.contains(&name) {
            peers.insert(
                name,
                Peer {
                    host: worker.device.clone(),
                    configured: true,
                },
            );
        }
    }
    for device in devices {
        let name = key(&device.name);
        let Some(address) = device
            .address
            .as_deref()
            .and_then(|a| a.parse::<IpAddr>().ok())
        else {
            continue;
        };
        let host = address.to_string();
        if blocked.contains(&name) || blocked.contains(&host) {
            peers.remove(&name);
            peers.remove(&host);
            continue;
        }
        if let Some(peer) = peers.get_mut(&name) {
            peer.host = host;
        } else if device.online
            && device.path != "offline"
            && !peers.contains_key(&host)
            && !address.is_loopback()
        {
            peers.insert(
                name,
                Peer {
                    host,
                    configured: false,
                },
            );
        }
    }
    peers
}

async fn survey(peers: BTreeMap<String, Peer>, port: u16) -> Vec<Observation> {
    let mut tasks = tokio::task::JoinSet::new();
    let mut observations = Vec::new();
    for (device, peer) in peers {
        if tasks.len() >= 8
            && let Some(Ok(Some(obs))) = tasks.join_next().await
        {
            observations.push(obs);
        }
        tasks.spawn(async move {
            let snapshot = guard::fetch_snapshot_at(&peer.host, &peer.host, port)
                .await
                .ok()?;
            Some(Observation {
                device,
                configured: peer.configured,
                state: Participation {
                    enabled: snapshot.pool_enabled?,
                    generation: snapshot.pool_generation,
                },
            })
        });
    }
    while let Some(result) = tasks.join_next().await {
        if let Ok(Some(obs)) = result {
            observations.push(obs);
        }
    }
    observations
}

async fn lead() -> Result<bool> {
    let leader = open_lock("pool-survey.lock")?;
    match leader.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => return Ok(false),
        Err(TryLockError::Error(e)) => return Err(e.into()),
    }
    let local = crate::util::local_hostname();
    let mut devices = Vec::new();
    let mut refresh = Instant::now();
    loop {
        if Instant::now() >= refresh {
            if let Some(found) = super::survey_devices(Duration::from_secs(10)).await {
                devices = found;
            }
            refresh = Instant::now() + Duration::from_secs(60);
        }
        let cfg = PoolConfig::load()?;
        let observations = survey(peers(&cfg, &devices, &local), guard::DEFAULT_GUARD_PORT).await;
        record(observations, true)?;
        sleep(Duration::from_secs(10)).await;
    }
}

pub(crate) async fn monitor() {
    loop {
        let wait = match lead().await {
            Ok(false) => Duration::from_secs(30),
            Ok(true) => Duration::from_secs(10),
            Err(e) => {
                log::warn!("Could not check render pool membership: {e:#}");
                Duration::from_secs(10)
            }
        };
        sleep(wait).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn observation(device: &str, enabled: bool, generation: Option<u64>) -> Observation {
        Observation {
            device: device.into(),
            configured: true,
            state: Participation {
                enabled,
                generation,
            },
        }
    }

    #[test]
    fn quiet_baseline_and_no_duplicates_after_timeout_or_restart() {
        let mut journal = Journal::default();
        journal.observe(
            vec![
                observation("existing", true, None),
                observation("pc", false, None),
            ],
            true,
        );
        assert_eq!(journal.cursor(), 0);
        journal.observe(
            vec![
                observation("existing", true, Some(0)),
                observation("pc", true, Some(2)),
            ],
            true,
        );
        assert_eq!(journal.cursor(), 1);
        assert_eq!(journal.joins[0].device, "pc");
        journal.observe(vec![], true);
        let mut journal: Journal =
            serde_json::from_slice(&serde_json::to_vec(&journal).unwrap()).unwrap();
        journal.observe(
            vec![
                observation("pc", true, None),
                observation("pc", true, Some(2)),
            ],
            true,
        );
        assert_eq!(journal.cursor(), 1);
        journal.observe(
            vec![
                observation("pc", true, Some(4)),
                observation("new", true, None),
            ],
            true,
        );
        let changes = journal.changes(Some(1));
        assert!(!changes.history_gap);
        assert_eq!(changes.cursor, 3);
        assert_eq!(changes.joins[0].device, "pc");
        assert_eq!(changes.joins[1].device, "new");
    }

    #[test]
    fn bounded_history_and_cursor_gap() {
        let mut journal = Journal::default();
        journal.observe(vec![], true);
        for id in 0..HISTORY + 1 {
            journal.observe(vec![observation(&format!("pc-{id}"), true, None)], true);
        }
        let changes = journal.changes(Some(0));
        assert!(changes.history_gap);
        assert_eq!(changes.joins.len(), HISTORY);
        assert_eq!(changes.joins[0].id, 2);
    }

    #[test]
    fn discovery_respects_exclusions_aliases_and_local_device() {
        let cfg = serde_json::from_value(json!({
            "workers": [
                {"name":"worker", "device":"room.local"},
                {"name":"skipped", "device":"other"},
                {"name":"disabled", "device":"off", "enabled":false}
            ],
            "excluded":["skipped", "mac"]
        }))
        .unwrap();
        let devices = ["room", "other", "off", "mac", "me", "new", "offline-pc"]
            .into_iter()
            .enumerate()
            .map(|(i, name)| DeviceEntry {
                name: name.to_owned(),
                dns_name: None,
                address: Some(format!("100.64.0.{}", i + 1)),
                os: None,
                online: name != "offline-pc",
                path: if name == "offline-pc" {
                    "offline".into()
                } else {
                    "direct".into()
                },
            })
            .collect::<Vec<_>>();
        let peers = peers(&cfg, &devices, "ME");
        assert_eq!(peers.len(), 2);
        assert!(peers["room"].configured);
        assert_eq!(peers["room"].host, "100.64.0.1");
        assert!(!peers["new"].configured);
    }

    #[tokio::test]
    async fn guard_must_confirm_participation() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let mut snapshot = guard::local_snapshot();
            for enabled in [None, Some(false), Some(true), Some(true)] {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = [0; 512];
                let size = stream.read(&mut request).await.unwrap();
                assert!(request[..size].starts_with(b"GET /guard "));
                snapshot.pool_enabled = enabled;
                let body = serde_json::to_string(&snapshot).unwrap();
                stream
                    .write_all(format!("HTTP/1.1 200 OK\r\n\r\n{body}").as_bytes())
                    .await
                    .unwrap();
            }
        });
        let mut journal = Journal::default();
        for expected in [0, 0, 1, 1] {
            let peers = BTreeMap::from([(
                "room".into(),
                Peer {
                    host: "127.0.0.1".into(),
                    configured: false,
                },
            )]);
            journal.observe(survey(peers, port).await, true);
            assert_eq!(journal.cursor(), expected);
        }
        assert!(!journal.joins[0].configured);
        server.await.unwrap();
    }
}
