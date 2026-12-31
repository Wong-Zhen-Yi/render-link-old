//! Cross-machine Render Link version checks and remote update synchronization.

use std::{cmp::Ordering, process::Stdio, time::Duration};

use anyhow::{Context, Result, bail};
use semver::Version;
use serde::{Deserialize, Serialize};

use crate::{
    pool::{PoolConfig, WorkerConfig, guard},
    transport,
    util::{Route, local_hostname},
};

/// Environment variable set on remote `rl update` invocations so a peer does
/// not recursively SSH back to update its peers. Backwards-compatible with
/// older `rl` binaries that do not accept `--no-peers`.
pub const NO_PEER_UPDATE_ENV: &str = "RENDER_LINK_NO_PEER_UPDATE";

const VERSION_PROBE_TIMEOUT: Duration = Duration::from_secs(15);
const REMOTE_UPDATE_TIMEOUT: Duration = Duration::from_secs(180);

pub fn peer_updates_disabled() -> bool {
    std::env::var_os(NO_PEER_UPDATE_ENV).is_some_and(|v| v == "1")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PeerState {
    /// Peer is running the same version as this computer.
    Current,
    /// Peer is running an older (or different) version than this computer.
    Outdated,
    /// Peer was updated to a newer signed release.
    Updated,
    /// Peer is running a newer version than this computer.
    NewerThanLocal,
    /// Peer differs from local, but no newer signed release is available.
    NoRelease,
    /// Peer has active local jobs and cannot update until idle.
    Busy,
    /// Peer could not be reached or failed to update.
    Error,
}

#[derive(Debug, Clone, Serialize)]
pub struct PeerUpdateResult {
    pub name: String,
    pub device: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_to: Option<String>,
    pub state: PeerState,
    pub message: String,
}

#[derive(Deserialize)]
struct RemoteUpdateJson {
    #[serde(default)]
    version: Option<String>,
    #[serde(default)]
    update: Option<String>,
    #[serde(default)]
    installed: bool,
    #[serde(default)]
    message: Option<String>,
}

fn remote_version_cmd(os: &str) -> &'static str {
    if os.eq_ignore_ascii_case("windows") {
        r#"if exist "%USERPROFILE%\.local\bin\rl.exe" ("%USERPROFILE%\.local\bin\rl.exe" --version) else (rl --version)"#
    } else {
        r#"if [ -x "$HOME/.local/bin/rl" ]; then "$HOME/.local/bin/rl" --version; elif [ -x "$HOME/.local/share/render-link/bin/rl" ]; then "$HOME/.local/share/render-link/bin/rl" --version; else rl --version; fi"#
    }
}

fn remote_update_cmd(os: &str) -> String {
    if os.eq_ignore_ascii_case("windows") {
        format!(
            r#"set "{NO_PEER_UPDATE_ENV}=1" && if exist "%USERPROFILE%\.local\bin\rl.exe" ("%USERPROFILE%\.local\bin\rl.exe" update --json) else (rl update --json)"#
        )
    } else {
        format!(
            r#"if [ -x "$HOME/.local/bin/rl" ]; then {NO_PEER_UPDATE_ENV}=1 "$HOME/.local/bin/rl" update --json; elif [ -x "$HOME/.local/share/render-link/bin/rl" ]; then {NO_PEER_UPDATE_ENV}=1 "$HOME/.local/share/render-link/bin/rl" update --json; else {NO_PEER_UPDATE_ENV}=1 rl update --json; fi"#
        )
    }
}

fn parse_rl_version(stdout: &str) -> Option<String> {
    let line = stdout.lines().map(str::trim).find(|l| !l.is_empty())?;
    let token = line.split_whitespace().last()?.trim_start_matches('v');
    Version::parse(token).ok()?;
    Some(token.to_owned())
}

fn compare_versions(peer: &str, local: &str) -> Ordering {
    let peer_clean = peer.trim().trim_start_matches('v');
    let local_clean = local.trim().trim_start_matches('v');
    match (Version::parse(peer_clean), Version::parse(local_clean)) {
        (Ok(p), Ok(l)) => p.cmp_precedence(&l),
        _ if peer_clean == local_clean => Ordering::Equal,
        _ => Ordering::Less,
    }
}

async fn probe_peer_version(worker: &WorkerConfig, via: Route, guard_port: u16) -> Result<String> {
    if let Ok(Ok(snap)) = tokio::time::timeout(
        guard::PROBE_TIMEOUT,
        guard::fetch_remote_snapshot(&worker.device, guard_port),
    )
    .await
        && let Some(ver) = snap
            .version
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
    {
        return Ok(ver.trim_start_matches('v').to_owned());
    }

    let mut cmd = transport::ssh_command(worker, via, remote_version_cmd(&worker.os)).await;
    cmd.stdin(Stdio::null());
    let output = crate::pool::run_command_output(&mut cmd, Some(VERSION_PROBE_TIMEOUT))
        .await
        .with_context(|| format!("Could not check version on {}", worker.name))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        if stderr.is_empty() {
            bail!("SSH version check failed ({})", output.status);
        }
        bail!("{stderr}");
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    parse_rl_version(&stdout)
        .with_context(|| format!("Unexpected `rl --version` output: {}", stdout.trim()))
}

fn classify_remote_update_output(
    worker: &WorkerConfig,
    peer_version: &str,
    local_version: &str,
    success: bool,
    stdout: &[u8],
    stderr: &[u8],
) -> PeerUpdateResult {
    let stdout_str = String::from_utf8_lossy(stdout);
    let stderr_str = String::from_utf8_lossy(stderr);

    if success {
        if let Ok(resp) = serde_json::from_str::<RemoteUpdateJson>(stdout_str.trim()) {
            let reported_ver = resp
                .version
                .as_deref()
                .map(|v| v.trim().trim_start_matches('v').to_owned())
                .unwrap_or_else(|| peer_version.to_owned());
            if resp.installed {
                let target = resp.update.clone().unwrap_or_else(|| local_version.into());
                return PeerUpdateResult {
                    name: worker.name.clone(),
                    device: worker.device.clone(),
                    version: Some(reported_ver),
                    updated_to: Some(target.clone()),
                    state: PeerState::Updated,
                    message: format!("Updated v{peer_version} → v{target}."),
                };
            }
            let detail = resp
                .message
                .filter(|m| !m.trim().is_empty())
                .unwrap_or_else(|| "No newer signed release available.".to_owned());
            return PeerUpdateResult {
                name: worker.name.clone(),
                device: worker.device.clone(),
                version: Some(reported_ver),
                updated_to: None,
                state: PeerState::NoRelease,
                message: format!("v{peer_version} differs from local v{local_version}: {detail}"),
            };
        }
        return PeerUpdateResult {
            name: worker.name.clone(),
            device: worker.device.clone(),
            version: Some(peer_version.to_owned()),
            updated_to: None,
            state: PeerState::Error,
            message: format!("Unexpected remote update output: {}", stdout_str.trim()),
        };
    }

    let combined = format!("{stderr_str}\n{stdout_str}");
    if combined.contains("Local jobs are active") || combined.contains("The pool is busy") {
        return PeerUpdateResult {
            name: worker.name.clone(),
            device: worker.device.clone(),
            version: Some(peer_version.to_owned()),
            updated_to: None,
            state: PeerState::Busy,
            message: format!("v{peer_version} is busy with active jobs; try again when idle."),
        };
    }

    let err_msg = stderr_str
        .trim()
        .lines()
        .last()
        .or_else(|| stdout_str.trim().lines().last())
        .unwrap_or("remote update failed")
        .to_owned();
    PeerUpdateResult {
        name: worker.name.clone(),
        device: worker.device.clone(),
        version: Some(peer_version.to_owned()),
        updated_to: None,
        state: PeerState::Error,
        message: err_msg,
    }
}

async fn update_remote_peer(
    worker: &WorkerConfig,
    via: Route,
    peer_version: &str,
    local_version: &str,
) -> PeerUpdateResult {
    let remote_cmd = remote_update_cmd(&worker.os);
    let mut cmd = transport::ssh_command(worker, via, &remote_cmd).await;
    cmd.stdin(Stdio::null());
    match crate::pool::run_command_output(&mut cmd, Some(REMOTE_UPDATE_TIMEOUT)).await {
        Ok(output) => classify_remote_update_output(
            worker,
            peer_version,
            local_version,
            output.status.success(),
            &output.stdout,
            &output.stderr,
        ),
        Err(e) => PeerUpdateResult {
            name: worker.name.clone(),
            device: worker.device.clone(),
            version: Some(peer_version.to_owned()),
            updated_to: None,
            state: PeerState::Error,
            message: format!("Could not update peer: {e:#}"),
        },
    }
}

async fn sync_one_peer(
    worker: WorkerConfig,
    via: Route,
    local_version: String,
    check_only: bool,
    guard_port: u16,
) -> PeerUpdateResult {
    let peer_version = match probe_peer_version(&worker, via, guard_port).await {
        Ok(v) => v,
        Err(e) => {
            return PeerUpdateResult {
                name: worker.name,
                device: worker.device,
                version: None,
                updated_to: None,
                state: PeerState::Error,
                message: format!("{e:#}"),
            };
        }
    };

    match compare_versions(&peer_version, &local_version) {
        Ordering::Equal => PeerUpdateResult {
            name: worker.name,
            device: worker.device,
            version: Some(peer_version.clone()),
            updated_to: None,
            state: PeerState::Current,
            message: format!("Up to date (v{peer_version})."),
        },
        Ordering::Greater => PeerUpdateResult {
            name: worker.name,
            device: worker.device,
            version: Some(peer_version.clone()),
            updated_to: None,
            state: PeerState::NewerThanLocal,
            message: format!(
                "v{peer_version} is newer than local v{local_version}; update this computer to match."
            ),
        },
        Ordering::Less => {
            if check_only {
                PeerUpdateResult {
                    name: worker.name,
                    device: worker.device,
                    version: Some(peer_version.clone()),
                    updated_to: None,
                    state: PeerState::Outdated,
                    message: format!(
                        "v{peer_version} differs from local v{local_version}. Run rl update to update it."
                    ),
                }
            } else {
                update_remote_peer(&worker, via, &peer_version, &local_version).await
            }
        }
    }
}

fn eligible_peers(cfg: &PoolConfig) -> Vec<WorkerConfig> {
    let local_host = local_hostname();
    cfg.workers
        .iter()
        .filter(|w| {
            w.enabled
                && !cfg.is_excluded(&w.name)
                && !cfg.is_excluded(&w.device)
                && !w.device.eq_ignore_ascii_case(&local_host)
                && !w.name.eq_ignore_ascii_case(&local_host)
        })
        .cloned()
        .collect()
}

/// Checks configured peers' `rl` versions against `local_version` and, unless
/// `check_only` is true, runs `rl update --json` on any peer running an older
/// version.
pub async fn sync_peers(
    local_version: &str,
    check_only: bool,
    guard_port: u16,
) -> Result<Vec<PeerUpdateResult>> {
    if peer_updates_disabled() {
        return Ok(Vec::new());
    }
    let cfg = PoolConfig::load()?;
    let via = Route::from_arg(&cfg.default_via)?;
    let peers = eligible_peers(&cfg);
    if peers.is_empty() {
        return Ok(Vec::new());
    }
    let mut set = tokio::task::JoinSet::new();
    for (idx, worker) in peers.into_iter().enumerate() {
        let local_ver = local_version.to_owned();
        set.spawn(async move {
            (
                idx,
                sync_one_peer(worker, via, local_ver, check_only, guard_port).await,
            )
        });
    }
    let mut results = Vec::new();
    while let Some(res) = set.join_next().await {
        results.push(res?);
    }
    results.sort_by_key(|(idx, _)| *idx);
    Ok(results.into_iter().map(|(_, r)| r).collect())
}

/// Synchronous wrapper for `sync_peers` used by CLI and desktop background threads.
pub fn sync_peers_blocking(
    local_version: &str,
    check_only: bool,
    guard_port: u16,
) -> Result<Vec<PeerUpdateResult>> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(sync_peers(local_version, check_only, guard_port))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_worker(os: &str) -> WorkerConfig {
        WorkerConfig {
            name: "room-pc".into(),
            device: "room-pc".into(),
            host: None,
            user: None,
            ssh_port: None,
            os: os.into(),
            cpu_slots: 2,
            gpu_slots: 1,
            uses_worker_script: false,
            enabled: true,
        }
    }

    #[test]
    fn parses_rl_version_output() {
        assert_eq!(parse_rl_version("rl 0.1.1\n"), Some("0.1.1".into()));
        assert_eq!(
            parse_rl_version("render-link v0.2.0\r\n"),
            Some("0.2.0".into())
        );
        assert_eq!(parse_rl_version("not a version"), None);
        assert_eq!(parse_rl_version(""), None);
    }

    #[test]
    fn compares_semver_versions_correctly() {
        assert_eq!(compare_versions("0.1.1", "0.1.1"), Ordering::Equal);
        assert_eq!(compare_versions("v0.1.1", "0.1.1"), Ordering::Equal);
        assert_eq!(compare_versions("0.1.1", "0.1.2"), Ordering::Less);
        assert_eq!(compare_versions("0.2.0", "0.1.9"), Ordering::Greater);
        assert_eq!(compare_versions("0.1.10", "0.1.2"), Ordering::Greater);
    }

    #[test]
    fn remote_commands_guard_against_recursive_peer_updates() {
        let win = remote_update_cmd("windows");
        assert!(win.contains(NO_PEER_UPDATE_ENV));
        assert!(win.contains(r#"%USERPROFILE%\.local\bin\rl.exe"#));
        assert!(win.contains("update --json"));

        let unix = remote_update_cmd("linux");
        assert!(unix.contains(NO_PEER_UPDATE_ENV));
        assert!(unix.contains("$HOME/.local/bin/rl"));
        assert!(unix.contains("update --json"));
    }

    #[test]
    fn classifies_remote_update_responses() {
        let worker = sample_worker("windows");

        let updated = classify_remote_update_output(
            &worker,
            "0.1.1",
            "0.1.2",
            true,
            br#"{"version":"0.1.1","update":"0.1.2","installed":true,"message":"Installed the signed update."}"#,
            b"",
        );
        assert_eq!(updated.state, PeerState::Updated);
        assert_eq!(updated.updated_to.as_deref(), Some("0.1.2"));

        let no_release = classify_remote_update_output(
            &worker,
            "0.1.1",
            "0.1.2",
            true,
            br#"{"version":"0.1.1","update":null,"installed":false,"message":"Render Link is up to date."}"#,
            b"",
        );
        assert_eq!(no_release.state, PeerState::NoRelease);

        let busy = classify_remote_update_output(
            &worker,
            "0.1.1",
            "0.1.2",
            false,
            b"",
            b"[rl ERROR] Local jobs are active. Run rl update again when idle.",
        );
        assert_eq!(busy.state, PeerState::Busy);

        let err = classify_remote_update_output(
            &worker,
            "0.1.1",
            "0.1.2",
            false,
            b"",
            b"[rl ERROR] GitHub request failed.",
        );
        assert_eq!(err.state, PeerState::Error);
        assert!(err.message.contains("GitHub request failed"));
    }

    async fn spawn_mock_guard(version: &str) -> u16 {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut snap = crate::pool::guard::local_snapshot();
        snap.version = Some(version.to_owned());
        let body = serde_json::to_string(&snap).unwrap();
        tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let mut req = [0u8; 512];
                let _ = stream.read(&mut req).await;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            }
        });
        port
    }

    #[tokio::test]
    async fn sync_one_peer_reads_guard_version_and_classifies_differences() {
        let mut worker = sample_worker("linux");
        worker.device = "127.0.0.1".into();

        // Matching version -> Current without invoking SSH.
        let port = spawn_mock_guard("0.1.2").await;
        let res = sync_one_peer(worker.clone(), Route::Auto, "0.1.2".into(), true, port).await;
        assert_eq!(res.state, PeerState::Current);
        assert_eq!(res.version.as_deref(), Some("0.1.2"));

        // Older peer on --check -> Outdated.
        let port = spawn_mock_guard("0.1.1").await;
        let res = sync_one_peer(worker.clone(), Route::Auto, "0.1.2".into(), true, port).await;
        assert_eq!(res.state, PeerState::Outdated);
        assert_eq!(res.version.as_deref(), Some("0.1.1"));

        // Newer peer -> NewerThanLocal (never attempts downgrade even when check_only is false).
        let port = spawn_mock_guard("0.2.0").await;
        let res = sync_one_peer(worker, Route::Auto, "0.1.2".into(), false, port).await;
        assert_eq!(res.state, PeerState::NewerThanLocal);
        assert_eq!(res.version.as_deref(), Some("0.2.0"));
    }
}
