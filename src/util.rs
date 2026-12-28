//! Cross-platform utilities shared by Render Link's pool engine and desktop GUI.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};

/// Network route passed through to Computer Link (`cl run` / `cl send` / `cl sync`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Route {
    #[default]
    Auto,
    Lan,
    Tailscale,
}

impl Route {
    pub fn as_arg(self) -> &'static str {
        match self {
            Route::Auto => "auto",
            Route::Lan => "lan",
            Route::Tailscale => "tailscale",
        }
    }

    pub fn from_arg(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Route::Auto),
            "lan" => Ok(Route::Lan),
            "tailscale" | "ts" => Ok(Route::Tailscale),
            other => bail!("invalid route `{other}`: use auto, lan, or tailscale"),
        }
    }
}

/// Atomically writes `path` by persisting a sibling temporary file.
pub fn atomic_write(path: &Path, write: impl FnOnce(&mut fs::File) -> Result<()>) -> Result<()> {
    let dir = path.parent().context("missing parent directory")?;
    fs::create_dir_all(dir)?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    write(file.as_file_mut())?;
    file.flush()?;
    #[cfg(windows)]
    {
        for delay_ms in [50u64, 100, 200, 400, 800] {
            match file.persist(path) {
                Ok(_) => return Ok(()),
                Err(err) if err.error.kind() == std::io::ErrorKind::PermissionDenied => {
                    file = err.file;
                    std::thread::sleep(std::time::Duration::from_millis(delay_ms));
                }
                Err(err) => {
                    return Err(err).with_context(|| format!("could not write {}", path.display()));
                }
            }
        }
    }
    file.persist(path)
        .with_context(|| format!("could not write {}", path.display()))?;
    Ok(())
}

/// Strips Windows' `\\?\` extended-path prefix from canonicalized paths.
pub fn simplify(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        let raw = path.to_string_lossy();
        if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{rest}"));
        }
        if let Some(rest) = raw.strip_prefix(r"\\?\") {
            return PathBuf::from(rest);
        }
    }
    path
}

/// Detaches a child process from this terminal/session.
pub fn detach(command: &mut Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: setsid is async-signal-safe and borrows nothing.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }
}

/// Like [`detach`], but suppresses any console window on Windows.
pub fn detach_hidden(command: &mut Command) {
    #[cfg(unix)]
    {
        detach(command);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        command.creation_flags(crate::CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);
    }
}

/// Locates the Computer Link CLI (`cl` / `computer-link`) used for remote SSH
/// execution, fast LAN file transfers, folder sync, and device discovery.
pub fn cl_exe() -> PathBuf {
    if let Some(override_bin) = std::env::var_os("RENDER_LINK_CL_BIN")
        .or_else(|| std::env::var_os("CL_BIN"))
        .filter(|v| !v.is_empty())
    {
        return PathBuf::from(override_bin);
    }
    if let Some(home) = crate::pool::home_dir() {
        #[cfg(windows)]
        let candidates = [
            home.join(r"AppData\Local\computer-link\bin\computer-link.exe"),
            home.join(r".local\share\computer-link\bin\computer-link.exe"),
            home.join(r".local\bin\cl.cmd"),
        ];
        #[cfg(not(windows))]
        let candidates = [
            home.join(".local/share/computer-link/bin/computer-link"),
            home.join(".local/bin/cl"),
        ];
        for cand in candidates {
            if cand.is_file() {
                return cand;
            }
        }
    }
    PathBuf::from("cl")
}

/// Locates this `render-link` executable (used for local `pool worker-exec`).
pub fn current_exe() -> PathBuf {
    std::env::current_exe().unwrap_or_else(|_| PathBuf::from(crate::COMMAND))
}

/// Opens a local file or folder in the operating system's default file manager
/// or application (Linux, macOS, and Windows).
pub fn open_in_file_manager(path: &Path) -> Result<()> {
    #[cfg(target_os = "linux")]
    let mut command = {
        let mut c = Command::new("xdg-open");
        c.arg(path);
        c
    };
    #[cfg(target_os = "macos")]
    let mut command = {
        let mut c = Command::new("open");
        c.arg(path);
        c
    };
    #[cfg(windows)]
    let mut command = {
        let mut c = Command::new("explorer");
        c.arg(path);
        c
    };
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    detach(&mut command);
    command
        .spawn()
        .with_context(|| format!("could not open {}", path.display()))?;
    Ok(())
}

/// Best-effort local hostname (short form).
pub fn local_hostname() -> String {
    #[cfg(unix)]
    {
        let mut buf = [0u8; 256];
        // SAFETY: gethostname writes at most buf.len() bytes into buf.
        let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
        if rc == 0 {
            let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
            let name = String::from_utf8_lossy(&buf[..end]).trim().to_owned();
            if !name.is_empty() {
                return name.split('.').next().unwrap_or(&name).to_owned();
            }
        }
    }
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .ok()
        .map(|s| s.split('.').next().unwrap_or(&s).trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "local".to_owned())
}

/// macOS physical/available memory helper in MiB using `sysctl` and `vm_stat`.
#[cfg(target_os = "macos")]
pub fn macos_memory_mib() -> (Option<u64>, Option<u64>) {
    let total = Command::new("sysctl")
        .args(["-n", "hw.memsize"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| {
            String::from_utf8_lossy(&o.stdout)
                .trim()
                .parse::<u64>()
                .ok()
        })
        .map(|b| b / (1024 * 1024));

    let avail = Command::new("vm_stat")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| parse_vm_stat_avail_mib(&String::from_utf8_lossy(&o.stdout)));

    (total, avail)
}

#[cfg(target_os = "macos")]
fn parse_vm_stat_avail_mib(text: &str) -> Option<u64> {
    let mut page_size: u64 = 4096;
    let mut free_pages: u64 = 0;
    let mut inactive_pages: u64 = 0;
    let mut speculative_pages: u64 = 0;
    let mut purgeable_pages: u64 = 0;
    for line in text.lines() {
        if let Some(pos) = line.find("page size of ") {
            if let Some(num) = line[pos + "page size of ".len()..]
                .split_whitespace()
                .next()
                .and_then(|s| s.parse::<u64>().ok())
            {
                page_size = num;
            }
        } else if let Some((key, val)) = line.split_once(':') {
            let pages = val.trim().trim_end_matches('.').parse::<u64>().unwrap_or(0);
            match key.trim() {
                "Pages free" => free_pages = pages,
                "Pages inactive" => inactive_pages = pages,
                "Pages speculative" => speculative_pages = pages,
                "Pages purgeable" => purgeable_pages = pages,
                _ => {}
            }
        }
    }
    let avail_pages = free_pages
        .saturating_add(inactive_pages)
        .saturating_add(speculative_pages)
        .saturating_add(purgeable_pages);
    (avail_pages > 0).then(|| avail_pages.saturating_mul(page_size) / (1024 * 1024))
}
