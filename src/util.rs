//! Cross-platform utilities shared by Render Link's pool engine and desktop GUI.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};

/// Network route preference used by Render Link's built-in SSH/Tailscale transport.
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

/// Spawns a detached, hidden child process without leaking the parent's
/// inherited stdout/stderr pipe handles into the detached child on Windows.
///
/// Without this, a caller capturing `rl submit`'s stdout via a pipe (e.g.
/// Python `subprocess.run(..., capture_output=True)` or MCP) would wait for
/// the detached worker to finish before seeing EOF on stdout/stderr.
pub fn spawn_detached_hidden(command: &mut Command) -> std::io::Result<std::process::Child> {
    detach_hidden(command);
    #[cfg(windows)]
    {
        use std::sync::Mutex;
        use windows_sys::Win32::Foundation::{
            GetHandleInformation, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, SetHandleInformation,
        };
        use windows_sys::Win32::System::Console::{
            GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
        };

        static STDIO_GUARD: Mutex<()> = Mutex::new(());
        let _lock = STDIO_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let mut restore = Vec::new();
        for std_id in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
            // SAFETY: GetStdHandle / GetHandleInformation / SetHandleInformation
            // are standard Win32 calls operating on the current process's stdio handles.
            unsafe {
                let h = GetStdHandle(std_id);
                if !h.is_null() && h != INVALID_HANDLE_VALUE {
                    let mut flags: u32 = 0;
                    if GetHandleInformation(h, &mut flags) != 0
                        && (flags & HANDLE_FLAG_INHERIT) != 0
                    {
                        let _ = SetHandleInformation(h, HANDLE_FLAG_INHERIT, 0);
                        restore.push(h);
                    }
                }
            }
        }
        let result = command.spawn();
        for h in restore {
            // SAFETY: `h` was returned by GetStdHandle above and had HANDLE_FLAG_INHERIT set.
            unsafe {
                let _ = SetHandleInformation(h, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT);
            }
        }
        result
    }
    #[cfg(not(windows))]
    {
        command.spawn()
    }
}

/// Searches `PATH` in order for the first matching filename from `names`.
pub(crate) fn find_in_path(names: &[&str]) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    find_in_path_var(&path_var, names)
}

fn find_in_path_var(path_var: &std::ffi::OsStr, names: &[&str]) -> Option<PathBuf> {
    for name in names {
        for dir in std::env::split_paths(path_var) {
            let cand = dir.join(name);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    None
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

/// Puts this computer to sleep across Windows, Linux, and macOS.
pub fn suspend_computer() -> Result<()> {
    #[cfg(target_os = "linux")]
    let (program, args): (PathBuf, &[&str]) = (
        PathBuf::from("systemctl"),
        &["--no-ask-password", "suspend"],
    );
    #[cfg(target_os = "macos")]
    let (program, args): (PathBuf, &[&str]) = (PathBuf::from("/usr/bin/pmset"), &["sleepnow"]);
    #[cfg(windows)]
    let (program, args): (PathBuf, &[&str]) = (current_exe(), &["windows-suspend"]);
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        bail!("Putting this computer to sleep is supported on Windows, Linux, and macOS");
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    {
        let mut command = Command::new(&program);
        command.args(args).stdin(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(crate::CREATE_NO_WINDOW);
        }
        let output = command
            .output()
            .with_context(|| format!("could not run {}", program.display()))?;
        anyhow::ensure!(
            output.status.success(),
            "{} failed ({}): {}",
            program.display(),
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
        Ok(())
    }
}

/// Runs in a short-lived child process on Windows so enabling
/// `SeShutdownPrivilege` does not alter the desktop process's token.
#[cfg(windows)]
pub fn suspend_windows() -> Result<()> {
    use std::io::Error;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::ptr::{null, null_mut};

    use windows_sys::Win32::Foundation::{ERROR_SUCCESS, GetLastError, LUID};
    use windows_sys::Win32::Security::{
        AdjustTokenPrivileges, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW, SE_PRIVILEGE_ENABLED,
        SE_SHUTDOWN_NAME, TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES,
    };
    use windows_sys::Win32::System::Power::SetSuspendState;
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    // SAFETY: Win32 calls receive valid pointers/buffers and OwnedHandle closes the token.
    unsafe {
        let mut token = null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_ADJUST_PRIVILEGES, &mut token) == 0 {
            return Err(Error::last_os_error()).context("could not open the power command's token");
        }
        let token = OwnedHandle::from_raw_handle(token);
        let mut luid = LUID::default();
        if LookupPrivilegeValueW(null(), SE_SHUTDOWN_NAME, &mut luid) == 0 {
            return Err(Error::last_os_error()).context("could not look up SeShutdownPrivilege");
        }
        let privileges = TOKEN_PRIVILEGES {
            PrivilegeCount: 1,
            Privileges: [LUID_AND_ATTRIBUTES {
                Luid: luid,
                Attributes: SE_PRIVILEGE_ENABLED,
            }],
        };
        let adjusted = AdjustTokenPrivileges(
            token.as_raw_handle(),
            0,
            &privileges,
            0,
            null_mut(),
            null_mut(),
        );
        // AdjustTokenPrivileges can succeed while still reporting ERROR_NOT_ALL_ASSIGNED.
        if adjusted == 0 || GetLastError() != ERROR_SUCCESS {
            return Err(Error::last_os_error()).context("could not enable SeShutdownPrivilege");
        }
        if !SetSuspendState(false, false, false) {
            return Err(Error::last_os_error()).context("Windows refused to sleep");
        }
    }
    Ok(())
}

/// Best-effort local hostname (short form).
pub fn local_hostname() -> String {
    #[cfg(target_os = "macos")]
    if let Some(name) = macos_local_hostname() {
        return name.to_owned();
    }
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

#[cfg(target_os = "macos")]
fn macos_local_hostname() -> Option<&'static str> {
    use std::sync::OnceLock;
    static NAME: OnceLock<Option<String>> = OnceLock::new();
    NAME.get_or_init(|| {
        // On macOS, DHCP/DNS reverse lookups frequently set `gethostname()` to
        // a raw IP address (e.g. `192.168.1.9` -> short name `192`). Prefer
        // the stable Bonjour LocalHostName.
        Command::new("/usr/sbin/scutil")
            .args(["--get", "LocalHostName"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
            .filter(|s| !s.is_empty())
    })
    .as_deref()
}

#[cfg(target_os = "macos")]
fn sysctl_u64(name: &std::ffi::CStr) -> Option<u64> {
    let mut val: u64 = 0;
    let mut size = std::mem::size_of::<u64>();
    // SAFETY: `name` is NUL-terminated and `val` is writable for `size` bytes.
    let rc = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            (&raw mut val).cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    (rc == 0 && size == std::mem::size_of::<u64>()).then_some(val)
}

#[cfg(target_os = "macos")]
fn sysctl_u32(name: &std::ffi::CStr) -> Option<u32> {
    let mut val: u32 = 0;
    let mut size = std::mem::size_of::<u32>();
    // SAFETY: `name` is NUL-terminated and `val` is writable for `size` bytes.
    let rc = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            (&raw mut val).cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    (rc == 0 && size == std::mem::size_of::<u32>()).then_some(val)
}

#[cfg(target_os = "macos")]
fn sysctl_string(name: &std::ffi::CStr) -> Option<String> {
    let mut size: usize = 0;
    // SAFETY: querying required size with null output pointer.
    let rc = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            std::ptr::null_mut(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 || size == 0 || size > 4096 {
        return None;
    }
    let mut buf = vec![0u8; size];
    // SAFETY: `buf` has capacity `size` bytes.
    let rc = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            buf.as_mut_ptr().cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 {
        return None;
    }
    let end = buf[..size.min(buf.len())]
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(size.min(buf.len()));
    let s = String::from_utf8_lossy(&buf[..end]).trim().to_owned();
    (!s.is_empty()).then_some(s)
}

/// Native macOS physical/available memory in MiB using Mach `host_statistics64`
/// and `sysctlbyname("hw.memsize")` (zero subprocess spawns).
///
/// Matches macOS Activity Monitor and `render-worker.py`: subtracts non-purgeable
/// anonymous (internal) memory, wired memory, and compressed memory from total RAM,
/// so reclaimable file cache counts as available while inactive anonymous pages do not.
#[cfg(target_os = "macos")]
#[allow(deprecated)] // libc exposes the native Mach host_statistics64 API.
pub fn macos_memory_mib() -> (Option<u64>, Option<u64>) {
    use std::sync::OnceLock;
    static TOTAL_BYTES: OnceLock<Option<u64>> = OnceLock::new();
    static PAGE_SIZE: OnceLock<u64> = OnceLock::new();
    static HOST: OnceLock<libc::mach_port_t> = OnceLock::new();

    let Some(total_bytes) = *TOTAL_BYTES.get_or_init(|| sysctl_u64(c"hw.memsize")) else {
        return (None, None);
    };
    let total_mib = total_bytes / (1024 * 1024);
    let page_size = *PAGE_SIZE.get_or_init(|| {
        // SAFETY: sysconf(_SC_PAGESIZE) takes no pointers.
        let raw = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        u64::try_from(raw).unwrap_or(16_384).max(1)
    });
    // SAFETY: retain one send right for the lifetime of this process.
    let host = *HOST.get_or_init(|| unsafe { libc::mach_host_self() });

    let mut stat: libc::vm_statistics64 = unsafe { std::mem::zeroed() };
    let mut count = libc::HOST_VM_INFO64_COUNT;
    // SAFETY: HOST_VM_INFO64 writes vm_statistics64 of `HOST_VM_INFO64_COUNT` natural_t words.
    let rc = unsafe {
        libc::host_statistics64(
            host,
            libc::HOST_VM_INFO64,
            (&raw mut stat).cast(),
            &mut count,
        )
    };
    if rc != libc::KERN_SUCCESS {
        return (Some(total_mib), None);
    }
    let avail_mib = macos_available_mib(
        total_bytes,
        page_size,
        u64::from(stat.internal_page_count),
        u64::from(stat.purgeable_count),
        u64::from(stat.wire_count),
        u64::from(stat.compressor_page_count),
    );
    (Some(total_mib), Some(avail_mib))
}

#[cfg(any(target_os = "macos", test))]
fn macos_available_mib(
    total_bytes: u64,
    page_size: u64,
    internal_pages: u64,
    purgeable_pages: u64,
    wired_pages: u64,
    compressor_pages: u64,
) -> u64 {
    let used_pages = internal_pages
        .saturating_sub(purgeable_pages)
        .saturating_add(wired_pages)
        .saturating_add(compressor_pages);
    let used_bytes = used_pages.saturating_mul(page_size);
    total_bytes.saturating_sub(used_bytes) / (1024 * 1024)
}

/// Native macOS VM memory pressure level via `kern.memorystatus_vm_pressure_level`:
/// 1 = normal, 2 = warning, 4 = critical. Zero subprocess spawns.
#[cfg(target_os = "macos")]
pub fn macos_memory_pressure_level() -> Option<u32> {
    sysctl_u32(c"kern.memorystatus_vm_pressure_level")
}

/// Cached macOS CPU/SoC brand string (e.g. `Apple M2`) via `sysctlbyname`.
#[cfg(target_os = "macos")]
pub fn macos_chip_brand() -> Option<&'static str> {
    use std::sync::OnceLock;
    static BRAND: OnceLock<Option<String>> = OnceLock::new();
    BRAND
        .get_or_init(|| sysctl_string(c"machdep.cpu.brand_string"))
        .as_deref()
}

/// Recommended thread budget for background pool jobs on macOS.
/// On Apple Silicon, matches the efficiency-core count (`hw.perflevel1.physicalcpu`)
/// clamped to half the total cores so fanless Macs stay cool and responsive.
#[cfg(target_os = "macos")]
pub fn macos_background_threads() -> usize {
    use std::sync::OnceLock;
    static THREADS: OnceLock<usize> = OnceLock::new();
    *THREADS.get_or_init(|| {
        let total = std::thread::available_parallelism()
            .map(usize::from)
            .unwrap_or(2);
        let half = (total / 2).max(1);
        let eff = sysctl_u32(c"hw.perflevel1.physicalcpu")
            .map(|n| n as usize)
            .filter(|&n| n > 0);
        eff.map_or(half, |e| e.min(half).max(1))
    })
}

/// Extra standard binary directories on macOS that non-interactive shells,
/// `launchd`, and desktop launches often omit from `PATH`.
#[cfg(target_os = "macos")]
pub const MACOS_EXTRA_PATH_DIRS: &[&str] = &[
    "/opt/homebrew/bin",
    "/usr/local/bin",
    "/Applications/Blender.app/Contents/MacOS",
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn find_in_path_prefers_names_in_priority_order() -> Result<()> {
        let d1 = tempfile::tempdir()?;
        let d2 = tempfile::tempdir()?;
        std::fs::write(d1.path().join("tool.cmd"), b"@echo off\n")?;
        std::fs::write(d2.path().join("tool.exe"), b"exe")?;
        let joined = std::env::join_paths([d1.path(), d2.path()])?;
        let found = find_in_path_var(&joined, &["tool.exe", "tool.cmd"]);
        assert_eq!(found, Some(d2.path().join("tool.exe")));
        Ok(())
    }

    #[test]
    fn macos_available_mib_matches_activity_monitor_formula() {
        // 16 GiB RAM, 16 KiB pages: (470736 - 5212) + 143672 + 125567 = 734763 used pages.
        let total = 16 * 1024 * 1024 * 1024;
        let avail = macos_available_mib(total, 16_384, 470_736, 5_212, 143_672, 125_567);
        assert_eq!(avail, 4903);
    }
}
