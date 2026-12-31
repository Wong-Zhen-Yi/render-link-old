//! Standalone Tailscale peer discovery and OpenSSH command/file transport for Render Link.
//!
//! Replaces any external transport app dependency: discovers peers via `tailscale status --json`,
//! executes remote commands via OpenSSH (`ssh`), and transfers files/directories by streaming
//! POSIX ustar/PAX tar archives over `ssh` (compatible with Linux, macOS, and Windows `tar.exe`).

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::net::IpAddr;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use tokio::process::Command;

use crate::pool::WorkerConfig;
use crate::util::{Route, find_in_path};

/// Availability of the local CLI tools used by Render Link's built-in transport.
#[derive(Debug, Clone, Serialize)]
pub struct TransportHealth {
    pub ssh: Option<PathBuf>,
    pub tailscale: Option<PathBuf>,
}

/// Peer discovered from `tailscale status --json`.
#[derive(Debug, Clone, Deserialize)]
pub struct PeerDevice {
    pub name: String,
    #[serde(default)]
    pub dns_name: Option<String>,
    #[serde(default)]
    pub address: Option<String>,
    #[serde(default)]
    pub os: Option<String>,
    #[serde(default)]
    pub online: bool,
    #[serde(default)]
    pub path: String,
}

/// Checks local availability of `ssh` and `tailscale`.
pub fn health() -> TransportHealth {
    TransportHealth {
        ssh: find_ssh_exe(),
        tailscale: tailscale_exe(),
    }
}

/// Locates the `tailscale` CLI binary.
pub fn tailscale_exe() -> Option<PathBuf> {
    if let Some(override_bin) =
        std::env::var_os("RENDER_LINK_TAILSCALE_BIN").filter(|v| !v.is_empty())
    {
        let p = PathBuf::from(override_bin);
        return p.is_file().then_some(p);
    }
    #[cfg(windows)]
    if let Some(found) = find_in_path(&["tailscale.exe", "tailscale.cmd"]) {
        return Some(found);
    }
    #[cfg(not(windows))]
    if let Some(found) = find_in_path(&["tailscale"]) {
        return Some(found);
    }
    #[cfg(windows)]
    let fallbacks = [
        r"C:\Program Files\Tailscale\tailscale.exe",
        r"C:\Program Files (x86)\Tailscale\tailscale.exe",
    ];
    #[cfg(target_os = "macos")]
    let fallbacks = [
        "/Applications/Tailscale.app/Contents/MacOS/Tailscale",
        "/opt/homebrew/bin/tailscale",
        "/usr/local/bin/tailscale",
    ];
    #[cfg(all(unix, not(target_os = "macos")))]
    let fallbacks = ["/usr/bin/tailscale", "/usr/local/bin/tailscale"];
    fallbacks.iter().map(PathBuf::from).find(|p| p.is_file())
}

/// Locates the OpenSSH `ssh` client binary if installed.
pub fn find_ssh_exe() -> Option<PathBuf> {
    if let Some(override_bin) = std::env::var_os("RENDER_LINK_SSH_BIN").filter(|v| !v.is_empty()) {
        let p = PathBuf::from(override_bin);
        return p.is_file().then_some(p);
    }
    #[cfg(windows)]
    {
        if let Some(found) = find_in_path(&["ssh.exe"]) {
            return Some(found);
        }
        let sys = PathBuf::from(r"C:\Windows\System32\OpenSSH\ssh.exe");
        if sys.is_file() {
            return Some(sys);
        }
        None
    }
    #[cfg(not(windows))]
    {
        if let Some(found) = find_in_path(&["ssh"]) {
            return Some(found);
        }
        let sys = PathBuf::from("/usr/bin/ssh");
        sys.is_file().then_some(sys)
    }
}

/// Returns the OpenSSH client binary path (falling back to `"ssh"` on PATH).
pub fn ssh_exe() -> PathBuf {
    if let Some(override_bin) = std::env::var_os("RENDER_LINK_SSH_BIN").filter(|v| !v.is_empty()) {
        return PathBuf::from(override_bin);
    }
    find_ssh_exe().unwrap_or_else(|| PathBuf::from("ssh"))
}

fn hide_window(cmd: &mut Command) {
    #[cfg(windows)]
    cmd.creation_flags(crate::CREATE_NO_WINDOW);
    #[cfg(not(windows))]
    let _ = cmd;
}

/// Normalizes a device name to its lowercase short hostname key.
pub(crate) fn hint_key(name: &str) -> String {
    name.trim()
        .trim_end_matches('.')
        .split('.')
        .next()
        .unwrap_or(name)
        .to_ascii_lowercase()
}

type AddrCache = (Instant, HashMap<String, String>);

fn addr_cache() -> &'static Mutex<Option<AddrCache>> {
    static CACHE: OnceLock<Mutex<Option<AddrCache>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(None))
}

fn cache_device_addresses(devices: &[PeerDevice]) {
    let mut map = HashMap::new();
    for d in devices {
        if let Some(addr) = d
            .address
            .as_deref()
            .map(str::trim)
            .filter(|a| !a.is_empty())
        {
            map.insert(hint_key(&d.name), addr.to_owned());
            if let Some(dns) = d
                .dns_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                map.insert(dns.to_ascii_lowercase(), addr.to_owned());
                map.insert(hint_key(dns), addr.to_owned());
            }
        }
    }
    if !map.is_empty()
        && let Ok(mut guard) = addr_cache().lock()
    {
        *guard = Some((Instant::now(), map));
    }
}

/// Parses `tailscale status --json` output into peer devices.
pub fn parse_tailscale_status_json(bytes: &[u8]) -> Option<Vec<PeerDevice>> {
    let doc: serde_json::Value = serde_json::from_slice(bytes).ok()?;
    let peers = doc.get("Peer")?.as_object()?;
    let mut out = Vec::with_capacity(peers.len());
    for raw in peers.values() {
        let Some(obj) = raw.as_object() else {
            continue;
        };
        let ips: Vec<&str> = obj
            .get("TailscaleIPs")
            .and_then(|v| v.as_array())
            .map(|arr| arr.iter().filter_map(|v| v.as_str()).collect())
            .unwrap_or_default();
        let address = ips
            .iter()
            .copied()
            .find(|ip| ip.parse::<std::net::Ipv4Addr>().is_ok())
            .or_else(|| ips.first().copied())
            .map(str::to_owned);
        let dns_name = obj
            .get("DNSName")
            .and_then(|v| v.as_str())
            .map(|s| s.trim_end_matches('.').to_owned())
            .filter(|s| !s.is_empty());
        let host_name = obj
            .get("HostName")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let name = host_name
            .or_else(|| {
                dns_name
                    .as_deref()
                    .and_then(|d| d.split('.').next())
                    .map(str::to_owned)
            })
            .or_else(|| address.clone())?;
        let online = obj.get("Online").and_then(|v| v.as_bool()).unwrap_or(false);
        let os = obj.get("OS").and_then(|v| v.as_str()).map(str::to_owned);
        let path = if online {
            if obj
                .get("CurAddr")
                .and_then(|v| v.as_str())
                .is_some_and(|s| !s.trim().is_empty())
            {
                "direct".to_owned()
            } else {
                "tailscale".to_owned()
            }
        } else {
            "offline".to_owned()
        };
        out.push(PeerDevice {
            name,
            dns_name,
            address,
            os,
            online,
            path,
        });
    }
    Some(out)
}

/// Discovers peers on the local Tailscale network via `tailscale status --json`.
pub async fn discover_devices(timeout: Duration) -> Option<Vec<PeerDevice>> {
    let ts = tailscale_exe()?;
    let mut cmd = Command::new(ts);
    hide_window(&mut cmd);
    cmd.args(["status", "--json"]).stdin(Stdio::null());
    let out = crate::pool::run_command_output(&mut cmd, Some(timeout))
        .await
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let devices = parse_tailscale_status_json(&out.stdout)?;
    cache_device_addresses(&devices);
    Some(devices)
}

/// Resolves a peer device name (e.g. `room-pc`) to a reachable IP or host using
/// a 60-second cache backed by `tailscale status --json` and `~/.ssh/config` (`ssh -G`).
pub async fn resolve_device_address(device: &str) -> Option<String> {
    let trimmed = device.trim();
    if trimmed.parse::<IpAddr>().is_ok() {
        return Some(trimmed.to_owned());
    }
    let lower = trimmed.trim_end_matches('.').to_ascii_lowercase();
    let key = hint_key(trimmed);
    if let Ok(guard) = addr_cache().lock()
        && let Some((ts, map)) = guard.as_ref()
        && ts.elapsed() < Duration::from_secs(60)
        && let Some(ip) = map.get(&lower).or_else(|| map.get(&key))
    {
        return Some(ip.clone());
    }
    if let Some(devices) = discover_devices(Duration::from_secs(5)).await
        && let Some(ip) = devices
            .into_iter()
            .find(|d| {
                hint_key(&d.name) == key
                    || d.dns_name
                        .as_deref()
                        .is_some_and(|dns| dns.eq_ignore_ascii_case(&lower) || hint_key(dns) == key)
            })
            .and_then(|d| d.address)
            .map(|a| a.trim().to_owned())
            .filter(|a| !a.is_empty())
    {
        return Some(ip);
    }
    // Fall back to `~/.ssh/config` (`HostName`) so SSH aliases like `room-pc`
    // also resolve cleanly for HTTP load-guard probes on port 47825.
    if is_safe_ssh_host_token(trimmed)
        && let Some(cfg) = query_ssh_g(&ssh_exe(), trimmed).await
        && let Some(host) = cfg.hostname.map(|h| h.trim().to_owned()).filter(|h| {
            !h.is_empty() && (h.parse::<IpAddr>().is_ok() || !h.eq_ignore_ascii_case(trimmed))
        })
    {
        if let Ok(mut guard) = addr_cache().lock() {
            let map = match guard.as_mut() {
                Some((_, m)) => m,
                None => {
                    *guard = Some((Instant::now(), HashMap::new()));
                    &mut guard.as_mut().unwrap().1
                }
            };
            map.insert(lower, host.clone());
            map.insert(key, host.clone());
        }
        return Some(host);
    }
    None
}

fn is_safe_ssh_host_token(host: &str) -> bool {
    !host.is_empty()
        && !host.starts_with('-')
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-:@[]".contains(&b))
}

#[derive(Debug, Default, PartialEq, Eq)]
struct SshConfigProbe {
    hostname: Option<String>,
    user: Option<String>,
    port: Option<String>,
    identity_files: Vec<String>,
}

fn parse_ssh_g(stdout: &str) -> SshConfigProbe {
    let mut cfg = SshConfigProbe::default();
    for line in stdout.lines() {
        let Some((k, v)) = line.trim().split_once(char::is_whitespace) else {
            continue;
        };
        let v = v.trim();
        if v.is_empty() {
            continue;
        }
        match k {
            "hostname" => cfg.hostname = Some(v.to_owned()),
            "user" => cfg.user = Some(v.to_owned()),
            "port" => cfg.port = Some(v.to_owned()),
            "identityfile" => cfg.identity_files.push(v.to_owned()),
            _ => {}
        }
    }
    cfg
}

async fn query_ssh_g(ssh: &Path, host: &str) -> Option<SshConfigProbe> {
    let mut cmd = Command::new(ssh);
    hide_window(&mut cmd);
    cmd.args(["-G", "--", host])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let out = tokio::time::timeout(Duration::from_secs(2), cmd.output())
        .await
        .ok()?
        .ok()?;
    out.status
        .success()
        .then(|| parse_ssh_g(&String::from_utf8_lossy(&out.stdout)))
}

type SshConfigCache = HashMap<(PathBuf, String), (Instant, bool)>;

fn ssh_config_cache() -> &'static Mutex<SshConfigCache> {
    static CACHE: OnceLock<Mutex<SshConfigCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

async fn has_ssh_config_entry(ssh: &Path, name: &str) -> bool {
    if !is_safe_ssh_host_token(name) {
        return false;
    }
    let key = (ssh.to_path_buf(), name.to_ascii_lowercase());
    if let Ok(guard) = ssh_config_cache().lock()
        && let Some((ts, cached)) = guard.get(&key)
        && ts.elapsed() < Duration::from_secs(60)
    {
        return *cached;
    }
    const BASELINE: &str = "render-link-default.invalid";
    let (base, named) = tokio::join!(query_ssh_g(ssh, BASELINE), query_ssh_g(ssh, name));
    let present = match (base, named) {
        (Some(mut b), Some(mut n)) => {
            if b.hostname.as_deref() == Some(BASELINE) {
                b.hostname = None;
            }
            if n.hostname.as_deref() == Some(name) {
                n.hostname = None;
            }
            b != n
        }
        _ => false,
    };
    if let Ok(mut guard) = ssh_config_cache().lock() {
        if guard.len() >= 64 {
            guard.retain(|_, (ts, _)| ts.elapsed() < Duration::from_secs(60));
        }
        guard.insert(key, (Instant::now(), present));
    }
    present
}

/// Resolves the SSH destination host for `worker`.
///
/// Priority:
/// 1. Explicit `worker.host` override in `pool.json`
/// 2. Direct IP address in `worker.device`
/// 3. Matching host alias in `~/.ssh/config` (honoring `HostName`, `User`, `Port`, `IdentityFile`)
/// 4. Tailscale IP via `tailscale status --json` (unless `--via lan`)
/// 5. Raw `worker.device` hostname (LAN DNS / mDNS)
pub async fn resolve_ssh_destination(worker: &WorkerConfig, via: Route) -> String {
    if let Some(host) = worker
        .host
        .as_deref()
        .map(str::trim)
        .filter(|h| !h.is_empty())
    {
        return host.to_owned();
    }
    let dev = worker.device.trim();
    if dev.parse::<IpAddr>().is_ok() {
        return dev.to_owned();
    }
    let ssh = ssh_exe();
    if via != Route::Tailscale && has_ssh_config_entry(&ssh, dev).await {
        return dev.to_owned();
    }
    if via != Route::Lan
        && let Some(ip) = resolve_device_address(dev).await
    {
        return ip;
    }
    dev.to_owned()
}

/// Builds a non-interactive OpenSSH command targeting `worker`.
pub async fn ssh_command(worker: &WorkerConfig, via: Route, remote_cmd: &str) -> Command {
    let dest = resolve_ssh_destination(worker, via).await;
    ssh_command_for_dest(worker, &dest, remote_cmd)
}

/// Builds a non-interactive OpenSSH command for an already-resolved destination.
pub fn ssh_command_for_dest(worker: &WorkerConfig, dest: &str, remote_cmd: &str) -> Command {
    let mut cmd = Command::new(ssh_exe());
    hide_window(&mut cmd);
    cmd.args([
        "-T",
        "-oBatchMode=yes",
        "-oConnectTimeout=8",
        "-oServerAliveInterval=15",
        "-oServerAliveCountMax=3",
        "-oStrictHostKeyChecking=accept-new",
        "-oIgnoreUnknown=WarnWeakCrypto",
        "-oWarnWeakCrypto=no",
    ]);
    if let Some(port) = worker.ssh_port {
        cmd.arg("-p").arg(port.to_string());
    }
    if let Some(user) = worker
        .user
        .as_deref()
        .map(str::trim)
        .filter(|u| !u.is_empty())
    {
        cmd.arg("-l").arg(user);
    }
    cmd.arg("--")
        .arg(dest)
        .arg(remote_cmd)
        .env("SSH_ASKPASS_REQUIRE", "never");
    cmd
}

/// Validates a relative remote staging path (e.g. `rl-renders/job1/in`) so it
/// cannot escape the remote home directory or inject shell syntax.
fn validate_remote_rel(remote_rel: &str) -> Result<String> {
    let normalized = remote_rel.trim().replace('\\', "/");
    let trimmed = normalized.trim_matches('/');
    ensure!(!trimmed.is_empty(), "remote path must not be empty");
    ensure!(
        !trimmed.starts_with('/')
            && !trimmed.contains(':')
            && !trimmed
                .bytes()
                .any(|b| b < 0x20 || b"\"'`$;|&<>()".contains(&b)),
        "invalid remote relative path `{remote_rel}`"
    );
    for seg in trimmed.split('/') {
        ensure!(
            !seg.is_empty() && seg != "." && seg != "..",
            "invalid path segment in `{remote_rel}`"
        );
    }
    Ok(trimmed.to_owned())
}

fn remote_extract_cmd(os: &str, rel: &str, delete: bool) -> String {
    if os.eq_ignore_ascii_case("windows") {
        let win_rel = rel.replace('/', "\\");
        let dir = format!(r#"%USERPROFILE%\{win_rel}"#);
        if delete {
            format!(
                r#"(if exist "{dir}" rmdir /s /q "{dir}") & mkdir "{dir}" && tar -xf - -C "{dir}""#
            )
        } else {
            format!(r#"(if not exist "{dir}" mkdir "{dir}") && tar -xf - -C "{dir}""#)
        }
    } else if delete {
        format!(r#"rm -rf "$HOME/{rel}" && mkdir -p "$HOME/{rel}" && tar -xf - -C "$HOME/{rel}""#)
    } else {
        format!(r#"mkdir -p "$HOME/{rel}" && tar -xf - -C "$HOME/{rel}""#)
    }
}

fn remote_pack_cmd(os: &str, rel: &str) -> String {
    if os.eq_ignore_ascii_case("windows") {
        let win_rel = rel.replace('/', "\\");
        let dir = format!(r#"%USERPROFILE%\{win_rel}"#);
        format!(r#"if exist "{dir}" tar -cf - -C "{dir}" ."#)
    } else {
        format!(r#"if [ -d "$HOME/{rel}" ]; then tar -cf - -C "$HOME/{rel}" .; fi"#)
    }
}

/// Uploads one or more local files into `~/<remote_rel>/` on `worker` via tar-over-SSH.
pub async fn send_files(
    worker: &WorkerConfig,
    files: &[PathBuf],
    remote_rel: &str,
    via: Route,
) -> Result<()> {
    if files.is_empty() {
        return Ok(());
    }
    let rel = validate_remote_rel(remote_rel)?;
    let mut entries = Vec::with_capacity(files.len());
    for file in files {
        let meta = fs::metadata(file)
            .with_context(|| format!("file not found for upload: {}", file.display()))?;
        ensure!(
            meta.is_file(),
            "expected a regular file for upload: {}",
            file.display()
        );
        let name = file
            .file_name()
            .and_then(|n| n.to_str())
            .with_context(|| format!("non-UTF-8 file name: {}", file.display()))?;
        entries.push((name.to_owned(), file.clone(), meta));
    }

    let remote_cmd = remote_extract_cmd(&worker.os, &rel, false);
    let mut cmd = ssh_command(worker, via, &remote_cmd).await;
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let mut child = cmd
        .spawn()
        .with_context(|| format!("could not start SSH upload to {}", worker.name))?;
    let mut stdin = child.stdin.take().expect("piped stdin");

    let (tx, mut rx) = tokio::sync::mpsc::channel::<io::Result<Vec<u8>>>(8);
    let writer_handle = tokio::task::spawn_blocking(move || {
        let mut sink = ChannelWriter::new(tx);
        for (name, path, meta) in entries {
            let mtime = file_mtime_secs(&meta);
            let mode = file_mode(&meta);
            write_tar_file(&mut sink, &name, &path, meta.len(), mtime, mode)?;
        }
        write_tar_eof(&mut sink)?;
        sink.flush()?;
        Ok::<(), anyhow::Error>(())
    });

    let mut write_err: Option<anyhow::Error> = None;
    while let Some(chunk) = rx.recv().await {
        match chunk {
            Ok(buf) => {
                if let Err(e) = tokio::io::AsyncWriteExt::write_all(&mut stdin, &buf).await {
                    write_err = Some(e.into());
                    break;
                }
            }
            Err(e) => {
                write_err = Some(e.into());
                break;
            }
        }
    }
    drop(stdin);
    let pack_res = writer_handle.await.context("tar packer task panicked")?;
    let out = child.wait_with_output().await?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        bail!(
            "SSH file upload to {} failed ({}): {}",
            worker.name,
            out.status,
            err.trim()
        );
    }
    pack_res?;
    if let Some(e) = write_err {
        return Err(e).with_context(|| format!("SSH upload stream failed for {}", worker.name));
    }
    Ok(())
}

/// Syncs a local directory to `~/<remote_rel>` on `worker` via tar-over-SSH.
#[allow(clippy::too_many_arguments)]
pub async fn sync_push(
    worker: &WorkerConfig,
    local_dir: &Path,
    remote_rel: &str,
    via: Route,
    default_excludes: &[&str],
    extra_excludes: &[String],
    delete: bool,
    fresh_mtime: bool,
    remote_now_ms: Option<i64>,
) -> Result<()> {
    let rel = validate_remote_rel(remote_rel)?;
    ensure!(
        local_dir.is_dir(),
        "sync source directory not found: {}",
        local_dir.display()
    );
    let excludes: Vec<String> = default_excludes
        .iter()
        .map(|s| (*s).to_owned())
        .chain(
            extra_excludes
                .iter()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty()),
        )
        .collect();
    let mtime_override = if fresh_mtime {
        Some(
            remote_now_ms
                .and_then(|ms| u64::try_from(ms / 1000).ok())
                .unwrap_or_else(now_unix_secs),
        )
    } else {
        None
    };

    let remote_cmd = remote_extract_cmd(&worker.os, &rel, delete);
    let mut cmd = ssh_command(worker, via, &remote_cmd).await;
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let mut child = cmd
        .spawn()
        .with_context(|| format!("could not start SSH sync push to {}", worker.name))?;
    let mut stdin = child.stdin.take().expect("piped stdin");

    let root_dir = local_dir.to_path_buf();
    let (tx, mut rx) = tokio::sync::mpsc::channel::<io::Result<Vec<u8>>>(8);
    let writer_handle = tokio::task::spawn_blocking(move || {
        let mut sink = ChannelWriter::new(tx);
        pack_dir_to_tar(&mut sink, &root_dir, &excludes, mtime_override)?;
        write_tar_eof(&mut sink)?;
        sink.flush()?;
        Ok::<(), anyhow::Error>(())
    });

    let mut write_err: Option<anyhow::Error> = None;
    while let Some(chunk) = rx.recv().await {
        match chunk {
            Ok(buf) => {
                if let Err(e) = tokio::io::AsyncWriteExt::write_all(&mut stdin, &buf).await {
                    write_err = Some(e.into());
                    break;
                }
            }
            Err(e) => {
                write_err = Some(e.into());
                break;
            }
        }
    }
    drop(stdin);
    let pack_res = writer_handle.await.context("tar packer task panicked")?;
    let out = child.wait_with_output().await?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        bail!(
            "SSH sync push to {} failed ({}): {}",
            worker.name,
            out.status,
            err.trim()
        );
    }
    pack_res?;
    if let Some(e) = write_err {
        return Err(e).with_context(|| format!("SSH sync push stream failed for {}", worker.name));
    }
    Ok(())
}

/// Pulls `~/<remote_rel>` from `worker` into `local_dir` via tar-over-SSH.
pub async fn sync_pull(
    worker: &WorkerConfig,
    remote_rel: &str,
    local_dir: &Path,
    via: Route,
) -> Result<()> {
    let rel = validate_remote_rel(remote_rel)?;
    fs::create_dir_all(local_dir)?;
    let remote_cmd = remote_pack_cmd(&worker.os, &rel);
    let mut cmd = ssh_command(worker, via, &remote_cmd).await;
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd
        .spawn()
        .with_context(|| format!("could not start SSH sync pull from {}", worker.name))?;
    let mut stdout = child.stdout.take().expect("piped stdout");
    let mut stderr = child.stderr.take().expect("piped stderr");

    let (tx, rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(8);
    let dest = local_dir.to_path_buf();
    let unpack_handle = tokio::task::spawn_blocking(move || {
        let mut reader = ChannelReader::new(rx);
        unpack_tar_to_dir(&mut reader, &dest)
    });

    let stderr_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        let _ = tokio::io::AsyncReadExt::read_to_end(&mut stderr, &mut buf).await;
        buf
    });

    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = tokio::io::AsyncReadExt::read(&mut stdout, &mut buf).await?;
        if n == 0 {
            break;
        }
        if tx.send(buf[..n].to_vec()).is_err() {
            break;
        }
    }
    drop(tx);

    let status = child.wait().await?;
    let stderr_bytes = stderr_task.await.unwrap_or_default();
    let unpack_res = unpack_handle.await.context("tar unpacker task panicked")?;
    if !status.success() {
        let err = String::from_utf8_lossy(&stderr_bytes);
        bail!(
            "SSH sync pull from {} failed ({}): {}",
            worker.name,
            status,
            err.trim()
        );
    }
    unpack_res?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Streaming bridges between sync tar I/O and async child pipes
// ---------------------------------------------------------------------------

struct ChannelWriter {
    tx: tokio::sync::mpsc::Sender<io::Result<Vec<u8>>>,
    buf: Vec<u8>,
}

impl ChannelWriter {
    fn new(tx: tokio::sync::mpsc::Sender<io::Result<Vec<u8>>>) -> Self {
        Self {
            tx,
            buf: Vec::with_capacity(64 * 1024),
        }
    }

    fn flush_buf(&mut self) -> io::Result<()> {
        if self.buf.is_empty() {
            return Ok(());
        }
        let chunk = std::mem::replace(&mut self.buf, Vec::with_capacity(64 * 1024));
        self.tx
            .blocking_send(Ok(chunk))
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "SSH stdin closed"))
    }
}

impl Write for ChannelWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.buf.extend_from_slice(data);
        if self.buf.len() >= 64 * 1024 {
            self.flush_buf()?;
        }
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.flush_buf()
    }
}

struct ChannelReader {
    rx: std::sync::mpsc::Receiver<Vec<u8>>,
    cur: Vec<u8>,
    pos: usize,
}

impl ChannelReader {
    fn new(rx: std::sync::mpsc::Receiver<Vec<u8>>) -> Self {
        Self {
            rx,
            cur: Vec::new(),
            pos: 0,
        }
    }
}

impl Read for ChannelReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        while self.pos >= self.cur.len() {
            match self.rx.recv() {
                Ok(chunk) => {
                    self.cur = chunk;
                    self.pos = 0;
                }
                Err(_) => return Ok(0),
            }
        }
        let avail = &self.cur[self.pos..];
        let n = avail.len().min(out.len());
        out[..n].copy_from_slice(&avail[..n]);
        self.pos += n;
        Ok(n)
    }
}

// ---------------------------------------------------------------------------
// Zero-dependency POSIX ustar + PAX tar encoder/decoder & glob exclusions
// ---------------------------------------------------------------------------

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn file_mtime_secs(meta: &fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or_else(now_unix_secs)
}

fn file_mode(meta: &fs::Metadata) -> u32 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o7777
    }
    #[cfg(not(unix))]
    {
        if meta.is_dir() { 0o755 } else { 0o644 }
    }
}

fn matches_glob(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_pi = Some(pi);
            pi += 1;
            star_ti = ti;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

pub(crate) fn is_excluded(rel_posix: &str, excludes: &[String]) -> bool {
    for raw_pat in excludes {
        let pat = raw_pat.trim().trim_matches('/');
        if pat.is_empty() {
            continue;
        }
        if pat.contains('/') {
            if matches_glob(pat, rel_posix) {
                return true;
            }
        } else if rel_posix.split('/').any(|seg| matches_glob(pat, seg)) {
            return true;
        }
    }
    false
}

fn pack_dir_to_tar(
    w: &mut impl Write,
    root: &Path,
    excludes: &[String],
    mtime_override: Option<u64>,
) -> Result<()> {
    fn walk(
        w: &mut impl Write,
        root: &Path,
        dir: &Path,
        excludes: &[String],
        mtime_override: Option<u64>,
    ) -> Result<()> {
        let mut entries: Vec<_> = fs::read_dir(dir)?
            .filter_map(std::result::Result::ok)
            .collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let path = entry.path();
            let rel = path.strip_prefix(root)?;
            let rel_posix = rel
                .components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/");
            if rel_posix.is_empty() || is_excluded(&rel_posix, excludes) {
                continue;
            }
            let meta = fs::symlink_metadata(&path)?;
            if meta.file_type().is_symlink() {
                continue;
            }
            let mtime = mtime_override.unwrap_or_else(|| file_mtime_secs(&meta));
            if meta.is_dir() {
                write_tar_dir(w, &rel_posix, mtime, file_mode(&meta))?;
                walk(w, root, &path, excludes, mtime_override)?;
            } else if meta.is_file() {
                write_tar_file(w, &rel_posix, &path, meta.len(), mtime, file_mode(&meta))?;
            }
        }
        Ok(())
    }
    walk(w, root, root, excludes, mtime_override)
}

fn pax_record(key: &str, value: &str) -> Vec<u8> {
    let body = format!(" {key}={value}\n");
    let mut len = body.len() + 1;
    loop {
        let total = len.to_string().len() + body.len();
        if total == len {
            return format!("{total}{body}").into_bytes();
        }
        len = total;
    }
}

fn write_ustar_header(
    w: &mut impl Write,
    name: &str,
    size: u64,
    mtime: u64,
    mode: u32,
    typeflag: u8,
) -> io::Result<()> {
    let mut hdr = [0u8; 512];
    let name_bytes = name.as_bytes();
    let nlen = name_bytes.len().min(100);
    hdr[..nlen].copy_from_slice(&name_bytes[..nlen]);
    write_octal(&mut hdr[100..108], u64::from(mode & 0o7777));
    write_octal(&mut hdr[108..116], 0);
    write_octal(&mut hdr[116..124], 0);
    write_octal(&mut hdr[124..136], size.min(0o77_777_777_777));
    write_octal(&mut hdr[136..148], mtime.min(0o77_777_777_777));
    hdr[148..156].fill(b' ');
    hdr[156] = typeflag;
    hdr[257..263].copy_from_slice(b"ustar\0");
    hdr[263..265].copy_from_slice(b"00");
    let csum: u32 = hdr.iter().map(|&b| u32::from(b)).sum();
    let csum_str = format!("{csum:06o}\0 ");
    hdr[148..156].copy_from_slice(csum_str.as_bytes());
    w.write_all(&hdr)
}

fn write_octal(field: &mut [u8], value: u64) {
    let width = field.len().saturating_sub(1);
    let s = format!("{value:0width$o}");
    let bytes = s.as_bytes();
    let start = bytes.len().saturating_sub(width);
    let slice = &bytes[start..];
    let pad = width - slice.len();
    for b in &mut field[..pad] {
        *b = b'0';
    }
    field[pad..width].copy_from_slice(slice);
    field[width] = 0;
}

fn write_pax_if_needed(w: &mut impl Write, name: &str, size: u64, mtime: u64) -> io::Result<()> {
    let mut pax = Vec::new();
    if name.len() > 100 || !name.is_ascii() {
        pax.extend_from_slice(&pax_record("path", name));
    }
    if size > 0o77_777_777_777 {
        pax.extend_from_slice(&pax_record("size", &size.to_string()));
    }
    if pax.is_empty() {
        return Ok(());
    }
    write_ustar_header(w, "PaxHeaders/entry", pax.len() as u64, mtime, 0o644, b'x')?;
    w.write_all(&pax)?;
    let rem = pax.len() % 512;
    if rem != 0 {
        w.write_all(&vec![0u8; 512 - rem])?;
    }
    Ok(())
}

fn write_tar_dir(w: &mut impl Write, rel_posix: &str, mtime: u64, mode: u32) -> io::Result<()> {
    let name = if rel_posix.ends_with('/') {
        rel_posix.to_owned()
    } else {
        format!("{rel_posix}/")
    };
    write_pax_if_needed(w, &name, 0, mtime)?;
    write_ustar_header(w, &name, 0, mtime, mode | 0o700, b'5')
}

fn write_tar_file(
    w: &mut impl Write,
    rel_posix: &str,
    path: &Path,
    size: u64,
    mtime: u64,
    mode: u32,
) -> Result<()> {
    write_pax_if_needed(w, rel_posix, size, mtime)?;
    write_ustar_header(w, rel_posix, size, mtime, mode, b'0')?;
    let mut f = File::open(path)?;
    let mut remaining = size;
    let mut buf = [0u8; 64 * 1024];
    while remaining > 0 {
        let want = (remaining as usize).min(buf.len());
        let n = f.read(&mut buf[..want])?;
        if n == 0 {
            // File shrank while reading; zero-pad remainder so tar framing stays valid.
            let pad = vec![0u8; want];
            w.write_all(&pad)?;
            remaining -= want as u64;
        } else {
            w.write_all(&buf[..n])?;
            remaining -= n as u64;
        }
    }
    let rem = (size % 512) as usize;
    if rem != 0 {
        w.write_all(&vec![0u8; 512 - rem])?;
    }
    Ok(())
}

fn write_tar_eof(w: &mut impl Write) -> io::Result<()> {
    w.write_all(&[0u8; 1024])
}

fn read_exact_or_eof(r: &mut impl Read, buf: &mut [u8]) -> io::Result<bool> {
    let mut filled = 0;
    while filled < buf.len() {
        let n = r.read(&mut buf[filled..])?;
        if n == 0 {
            if filled == 0 {
                return Ok(false);
            }
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "truncated tar archive",
            ));
        }
        filled += n;
    }
    Ok(true)
}

fn parse_tar_cstr(bytes: &[u8]) -> String {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).into_owned()
}

fn parse_tar_size(field: &[u8]) -> Result<u64> {
    if field.first().copied() == Some(0x80) {
        let mut val = 0u64;
        for &b in &field[field.len().saturating_sub(8)..] {
            val = (val << 8) | u64::from(b);
        }
        return Ok(val);
    }
    let s = parse_tar_cstr(field);
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Ok(0);
    }
    u64::from_str_radix(trimmed, 8).with_context(|| format!("invalid tar octal size `{trimmed}`"))
}

fn parse_pax_headers(data: &[u8]) -> (Option<String>, Option<u64>) {
    let mut path = None;
    let mut size = None;
    let mut idx = 0;
    while idx < data.len() {
        let Some(sp) = data[idx..].iter().position(|&b| b == b' ') else {
            break;
        };
        let Ok(len_str) = std::str::from_utf8(&data[idx..idx + sp]) else {
            break;
        };
        let Ok(rec_len) = len_str.parse::<usize>() else {
            break;
        };
        if rec_len == 0 || idx + rec_len > data.len() {
            break;
        }
        let rec = &data[idx + sp + 1..idx + rec_len];
        let rec = rec.strip_suffix(b"\n").unwrap_or(rec);
        if let Ok(kv) = std::str::from_utf8(rec)
            && let Some((k, v)) = kv.split_once('=')
        {
            match k {
                "path" => path = Some(v.to_owned()),
                "size" => size = v.parse::<u64>().ok(),
                _ => {}
            }
        }
        idx += rec_len;
    }
    (path, size)
}

fn sanitize_extract_path(dest: &Path, raw_name: &str) -> Result<Option<PathBuf>> {
    let cleaned = raw_name.replace('\\', "/");
    let mut rel = PathBuf::new();
    for comp in Path::new(&cleaned).components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(seg) => rel.push(seg),
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                bail!("refusing unsafe tar path `{raw_name}`");
            }
        }
    }
    if rel.as_os_str().is_empty() {
        return Ok(None);
    }
    Ok(Some(dest.join(rel)))
}

fn discard_bytes(r: &mut impl Read, mut count: u64) -> io::Result<()> {
    let mut buf = [0u8; 16 * 1024];
    while count > 0 {
        let want = (count as usize).min(buf.len());
        r.read_exact(&mut buf[..want])?;
        count -= want as u64;
    }
    Ok(())
}

pub(crate) fn unpack_tar_to_dir(r: &mut impl Read, dest: &Path) -> Result<()> {
    fs::create_dir_all(dest)?;
    let mut hdr = [0u8; 512];
    let mut pax_path: Option<String> = None;
    let mut pax_size: Option<u64> = None;
    let mut gnu_long_name: Option<String> = None;

    while read_exact_or_eof(r, &mut hdr)? {
        if hdr.iter().all(|&b| b == 0) {
            break;
        }
        let typeflag = hdr[156];
        let hdr_size = parse_tar_size(&hdr[124..136])?;
        let size = pax_size.take().unwrap_or(hdr_size);
        let pad = (512 - (size % 512)) % 512;

        if typeflag == b'x' || typeflag == b'g' {
            let mut data = vec![0u8; size as usize];
            r.read_exact(&mut data)?;
            discard_bytes(r, pad)?;
            if typeflag == b'x' {
                let (p, s) = parse_pax_headers(&data);
                pax_path = p;
                pax_size = s;
            }
            continue;
        }
        if typeflag == b'L' {
            let mut data = vec![0u8; size as usize];
            r.read_exact(&mut data)?;
            discard_bytes(r, pad)?;
            let name = parse_tar_cstr(&data);
            gnu_long_name = Some(name);
            continue;
        }

        let name = pax_path
            .take()
            .or_else(|| gnu_long_name.take())
            .unwrap_or_else(|| {
                let base = parse_tar_cstr(&hdr[0..100]);
                let prefix = parse_tar_cstr(&hdr[345..500]);
                if prefix.is_empty() {
                    base
                } else {
                    format!("{prefix}/{base}")
                }
            });

        match typeflag {
            b'5' => {
                if let Some(target) = sanitize_extract_path(dest, &name)? {
                    fs::create_dir_all(&target)?;
                }
                discard_bytes(r, size + pad)?;
            }
            b'0' | 0 => {
                if let Some(target) = sanitize_extract_path(dest, &name)? {
                    if let Some(parent) = target.parent() {
                        fs::create_dir_all(parent)?;
                    }
                    let mut out = File::create(&target)?;
                    let mut remaining = size;
                    let mut buf = [0u8; 64 * 1024];
                    while remaining > 0 {
                        let want = (remaining as usize).min(buf.len());
                        r.read_exact(&mut buf[..want])?;
                        out.write_all(&buf[..want])?;
                        remaining -= want as u64;
                    }
                    discard_bytes(r, pad)?;
                } else {
                    discard_bytes(r, size + pad)?;
                }
            }
            _ => {
                discard_bytes(r, size + pad)?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_tailscale_status_extracts_peers_and_ipv4() {
        let sample = br#"{
            "Peer": {
                "nodekey:1": {
                    "HostName": "room-pc",
                    "DNSName": "room-pc.tailnet.ts.net.",
                    "TailscaleIPs": ["100.64.0.10", "fd7a:115c:a1e0::10"],
                    "OS": "windows",
                    "Online": true,
                    "CurAddr": "192.168.1.50:41641"
                },
                "nodekey:2": {
                    "HostName": "macbook",
                    "DNSName": "macbook.tailnet.ts.net.",
                    "TailscaleIPs": ["100.64.0.11"],
                    "OS": "macos",
                    "Online": false
                }
            }
        }"#;
        let peers = parse_tailscale_status_json(sample).unwrap();
        assert_eq!(peers.len(), 2);
        let room = peers.iter().find(|p| p.name == "room-pc").unwrap();
        assert_eq!(room.address.as_deref(), Some("100.64.0.10"));
        assert!(room.online);
        assert_eq!(room.path, "direct");
        let mac = peers.iter().find(|p| p.name == "macbook").unwrap();
        assert!(!mac.online);
        assert_eq!(mac.path, "offline");
    }

    #[test]
    fn glob_excludes_match_segments_and_wildcards() {
        let ex = vec![
            ".git".to_owned(),
            "*.tmp".to_owned(),
            "build/out".to_owned(),
        ];
        assert!(is_excluded(".git/config", &ex));
        assert!(is_excluded("sub/.git/HEAD", &ex));
        assert!(is_excluded("dir/file.tmp", &ex));
        assert!(is_excluded("build/out", &ex));
        assert!(!is_excluded("src/main.rs", &ex));
    }

    #[test]
    fn tar_round_trip_handles_nested_spaces_and_long_paths() -> Result<()> {
        let src = tempfile::tempdir()?;
        let dst = tempfile::tempdir()?;
        let long_dir = src
            .path()
            .join("a_very_long_directory_name_segment_one")
            .join("a_very_long_directory_name_segment_two")
            .join("segment three with spaces");
        fs::create_dir_all(&long_dir)?;
        let long_file = long_dir.join("deeply_nested_render_output_frame_0001.png");
        fs::write(&long_file, b"png-bytes-12345")?;
        fs::create_dir_all(src.path().join(".git"))?;
        fs::write(src.path().join(".git/HEAD"), b"ref: refs/heads/main\n")?;
        fs::write(src.path().join("scene.txt"), b"hello world")?;

        let mut archive = Vec::new();
        pack_dir_to_tar(&mut archive, src.path(), &[".git".to_owned()], None)?;
        write_tar_eof(&mut archive)?;

        unpack_tar_to_dir(&mut io::Cursor::new(archive), dst.path())?;
        assert_eq!(fs::read(dst.path().join("scene.txt"))?, b"hello world");
        assert!(!dst.path().join(".git").exists());
        let extracted = dst
            .path()
            .join("a_very_long_directory_name_segment_one")
            .join("a_very_long_directory_name_segment_two")
            .join("segment three with spaces")
            .join("deeply_nested_render_output_frame_0001.png");
        assert_eq!(fs::read(extracted)?, b"png-bytes-12345");
        Ok(())
    }

    #[test]
    fn sanitize_extract_path_rejects_traversal() {
        let root = Path::new("/tmp/safe");
        assert!(sanitize_extract_path(root, "../escape.txt").is_err());
        assert!(sanitize_extract_path(root, "/etc/passwd").is_err());
        assert!(sanitize_extract_path(root, "sub/ok.txt").is_ok());
    }
}
