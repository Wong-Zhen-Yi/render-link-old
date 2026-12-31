//! Cross-platform process inspection and active-job registry reading
//! (Linux `/proc`, Windows `NtQuerySystemInformation`, macOS `libproc`).

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Deserialize;

const NAME_LIMIT: usize = 48;

/// Lightweight per-process telemetry used by the pool load guard to measure
/// pool job trees and group heavy non-pool processes without spawning tools.
#[derive(Debug, Clone)]
pub struct ProcessInfo {
    pub pid: u32,
    pub ppid: u32,
    pub pgid: u32,
    pub name: String,
    pub rss_bytes: u64,
    pub cmdline: String,
}

/// A live registered job read from `~/.local/share/Alterra/active-jobs/*.json`.
#[derive(Debug, Clone)]
pub struct RegisteredJob {
    pub pid: u32,
    pub name: String,
    pub kind: String,
    pub lane: String,
    #[allow(dead_code)]
    pub elapsed_secs: u64,
}

/// Returns a best-effort snapshot of live processes with PID, parent PID,
/// process group ID (on Unix), name, resident memory, and command line hint.
pub fn process_snapshot() -> Vec<ProcessInfo> {
    #[cfg(target_os = "linux")]
    {
        linux::process_snapshot()
    }
    #[cfg(windows)]
    {
        windows::process_snapshot()
    }
    #[cfg(target_os = "macos")]
    {
        macos::process_snapshot()
    }
    #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
    {
        Vec::new()
    }
}

#[derive(Deserialize)]
struct ActiveJobFile {
    pid: u32,
    #[serde(default)]
    worker_pid: Option<u32>,
    #[serde(default)]
    job: String,
    #[serde(default)]
    kind: String,
    #[serde(default)]
    lane: String,
    #[serde(default)]
    started_ms: Option<u64>,
}

fn active_jobs_dir() -> Option<PathBuf> {
    Some(
        crate::pool::home_dir()?
            .join(".local")
            .join("share")
            .join("Alterra")
            .join("active-jobs"),
    )
}

fn clip(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.chars().count() <= NAME_LIMIT {
        trimmed.to_owned()
    } else {
        trimmed.chars().take(NAME_LIMIT).collect()
    }
}

/// Reads live registered jobs from `~/.local/share/Alterra/active-jobs/*.json`.
/// Verifies each job's PID is currently alive so stale files from crashed runs
/// are never reported.
pub fn registered_jobs() -> Vec<RegisteredJob> {
    let Some(dir) = active_jobs_dir() else {
        return Vec::new();
    };
    let live: HashSet<u32> = process_snapshot().into_iter().map(|p| p.pid).collect();
    registered_jobs_in(&dir, &live)
}

fn registered_jobs_in(dir: &Path, live: &HashSet<u32>) -> Vec<RegisteredJob> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let Ok(record) = serde_json::from_slice::<ActiveJobFile>(&bytes) else {
            continue;
        };
        if record.pid <= 1 {
            continue;
        }
        let alive =
            live.contains(&record.pid) || record.worker_pid.is_some_and(|wp| live.contains(&wp));
        if !alive {
            continue;
        }
        let name = clip(&record.job);
        if name.is_empty() {
            continue;
        }
        let kind = match record.kind.trim().to_ascii_lowercase().as_str() {
            "render" => "render",
            "encode" => "encode",
            "build" => "build",
            _ => "compute",
        };
        let elapsed_secs = record
            .started_ms
            .map(|started| now_ms.saturating_sub(started) / 1000)
            .unwrap_or(0);
        out.push(RegisteredJob {
            pid: record.pid,
            name,
            kind: kind.to_owned(),
            lane: clip(&record.lane),
            elapsed_secs,
        });
    }
    out.sort_by(|a, b| a.pid.cmp(&b.pid).then_with(|| a.name.cmp(&b.name)));
    out
}

#[cfg(target_os = "linux")]
mod linux {
    use std::fmt::Write as _;
    use std::fs::File;
    use std::io::Read;
    use std::sync::OnceLock;

    const PF_KTHREAD: u64 = 0x0020_0000;
    const HEAVY_MIN_RSS_BYTES: u64 = 24 << 20;

    fn page_size() -> u64 {
        static PAGE: OnceLock<u64> = OnceLock::new();
        *PAGE.get_or_init(|| {
            // SAFETY: sysconf(_SC_PAGESIZE) takes no pointers.
            let raw = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
            u64::try_from(raw).unwrap_or(4096).max(1)
        })
    }

    fn read_small_proc_file<'a>(path: &str, buf: &'a mut [u8]) -> Option<&'a [u8]> {
        let mut file = File::open(path).ok()?;
        let n = file.read(buf).ok()?;
        (n > 0).then_some(&buf[..n])
    }

    fn needs_cmdline(comm: &str, rss_bytes: u64) -> bool {
        if rss_bytes < HEAVY_MIN_RSS_BYTES {
            return false;
        }
        let lower = comm.to_ascii_lowercase();
        lower.starts_with("blender")
            || lower.starts_with("unrealeditor")
            || lower.contains("unrealbuildtool")
            || lower == "python"
            || lower == "python3"
            || lower.starts_with("python3.")
            || lower == "py"
            || lower == "cargo"
            || lower == "rustc"
            || matches!(
                lower.as_str(),
                "ollama"
                    | "llama-server"
                    | "llama-cli"
                    | "ollama_llama_server"
                    | "piper"
                    | "ffmpeg"
                    | "bob"
            )
    }

    pub(super) fn process_snapshot() -> Vec<super::ProcessInfo> {
        let page = page_size();
        let Ok(entries) = std::fs::read_dir("/proc") else {
            return Vec::new();
        };
        let mut out = Vec::with_capacity(256);
        let mut path_buf = String::with_capacity(32);
        let mut stat_buf = [0u8; 1024];
        let mut cmd_buf = [0u8; 512];
        for entry in entries.flatten() {
            let name_os = entry.file_name();
            let Some(name_str) = name_os.to_str() else {
                continue;
            };
            let Ok(pid) = name_str.parse::<u32>() else {
                continue;
            };
            if pid <= 1 {
                continue;
            }
            path_buf.clear();
            let _ = write!(path_buf, "/proc/{pid}/stat");
            let Some(stat_bytes) = read_small_proc_file(&path_buf, &mut stat_buf) else {
                continue;
            };
            let stat_text = String::from_utf8_lossy(stat_bytes);
            let Some((comm, ppid, pgid, flags, rss_pages)) = parse_stat_full(&stat_text) else {
                continue;
            };
            if flags & PF_KTHREAD != 0 {
                continue;
            }
            let rss_bytes = rss_pages.saturating_mul(page);
            let cmdline = if needs_cmdline(&comm, rss_bytes) {
                path_buf.clear();
                let _ = write!(path_buf, "/proc/{pid}/cmdline");
                read_small_proc_file(&path_buf, &mut cmd_buf)
                    .map(|raw| {
                        raw.split(|b| *b == 0)
                            .filter(|s| !s.is_empty())
                            .map(|s| String::from_utf8_lossy(s).into_owned())
                            .collect::<Vec<_>>()
                            .join(" ")
                    })
                    .unwrap_or_default()
            } else {
                String::new()
            };
            out.push(super::ProcessInfo {
                pid,
                ppid,
                pgid,
                name: comm,
                rss_bytes,
                cmdline,
            });
        }
        out
    }

    fn parse_stat_full(text: &str) -> Option<(String, u32, u32, u64, u64)> {
        let open = text.find('(')?;
        let close = text.rfind(')')?;
        if close <= open {
            return None;
        }
        let comm = text[open + 1..close].to_owned();
        let rest = text.get(close + 2..)?;
        let mut fields = rest.split_ascii_whitespace();
        let _state = fields.next()?; // 0: state
        let ppid = fields.next()?.parse::<u32>().ok()?; // 1: ppid
        let pgid = fields.next()?.parse::<u32>().ok()?; // 2: pgrp
        let flags = fields.nth(3)?.parse::<u64>().ok()?; // 6: flags
        let rss_pages = fields.nth(14)?.parse::<i64>().ok()?.max(0) as u64; // 21: rss
        Some((comm, ppid, pgid, flags, rss_pages))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn cmdline_filter_skips_irrelevant_and_small_processes() {
            assert!(!needs_cmdline("chrome", 512 << 20));
            assert!(!needs_cmdline("gnome-shell", 256 << 20));
            assert!(!needs_cmdline("python3", 10 << 20));
            assert!(needs_cmdline("python3", 32 << 20));
            assert!(needs_cmdline("blender", 64 << 20));
            assert!(needs_cmdline("rustc", 128 << 20));
            assert!(needs_cmdline("ffmpeg", 40 << 20));
            assert!(needs_cmdline("ollama", 256 << 20));
        }
    }
}

#[cfg(windows)]
mod windows {
    use std::mem::size_of;

    const SYSTEM_PROCESS_INFORMATION_CLASS: u32 = 5;
    const STATUS_INFO_LENGTH_MISMATCH: i32 = 0xC000_0004_u32 as i32;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct UnicodeString {
        length: u16,
        maximum_length: u16,
        buffer: *const u16,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct SystemProcessInformation {
        next_entry_offset: u32,
        number_of_threads: u32,
        working_set_private_size: i64,
        hard_fault_count: u32,
        number_of_threads_high_watermark: u32,
        cycle_time: u64,
        create_time: i64,
        user_time: i64,
        kernel_time: i64,
        image_name: UnicodeString,
        base_priority: i32,
        unique_process_id: isize,
        inherited_from_unique_process_id: isize,
        handle_count: u32,
        session_id: u32,
        unique_process_key: usize,
        peak_virtual_size: usize,
        virtual_size: usize,
        page_fault_count: u32,
        peak_working_set_size: usize,
        working_set_size: usize,
    }

    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn NtQuerySystemInformation(
            system_information_class: u32,
            system_information: *mut core::ffi::c_void,
            system_information_length: u32,
            return_length: *mut u32,
        ) -> i32;
    }

    fn format_image_name(raw: &str) -> Option<String> {
        let base = raw.rsplit(['\\', '/']).next().unwrap_or(raw).trim();
        let stripped = base
            .strip_suffix(".exe")
            .or_else(|| base.strip_suffix(".EXE"))
            .unwrap_or(base);
        let name = super::clip(stripped);
        (!name.is_empty()).then_some(name)
    }

    pub(super) fn process_snapshot() -> Vec<super::ProcessInfo> {
        let mut buf = vec![0u64; 32 * 1024];
        let mut filled = 0usize;
        for _ in 0..8 {
            let Some(byte_len) = u32::try_from(buf.len() * size_of::<u64>()).ok() else {
                return Vec::new();
            };
            let mut needed = 0u32;
            // SAFETY: `buf` is writable for `byte_len` bytes and `needed` lives through the call.
            let status = unsafe {
                NtQuerySystemInformation(
                    SYSTEM_PROCESS_INFORMATION_CLASS,
                    buf.as_mut_ptr().cast(),
                    byte_len,
                    &mut needed,
                )
            };
            if status == STATUS_INFO_LENGTH_MISMATCH {
                let target = (needed as usize).max(byte_len as usize * 2) + 64 * 1024;
                buf.resize(target.div_ceil(size_of::<u64>()), 0);
                continue;
            }
            if status < 0 {
                return Vec::new();
            }
            filled = (needed as usize).min(buf.len() * size_of::<u64>());
            if filled == 0 {
                filled = buf.len() * size_of::<u64>();
            }
            break;
        }
        if filled < size_of::<SystemProcessInformation>() {
            return Vec::new();
        }
        let base = buf.as_ptr().cast::<u8>();
        let base_addr = base as usize;
        let Some(end_addr) = base_addr.checked_add(buf.len() * size_of::<u64>()) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        let mut offset = 0usize;
        while offset + size_of::<SystemProcessInformation>() <= filled {
            // SAFETY: `offset` is bounded by `filled` and `read_unaligned` handles any alignment.
            let entry = unsafe {
                base.add(offset)
                    .cast::<SystemProcessInformation>()
                    .read_unaligned()
            };
            let pid = u32::try_from(entry.unique_process_id as usize).unwrap_or(0);
            let ppid = u32::try_from(entry.inherited_from_unique_process_id as usize).unwrap_or(0);
            if pid > 4 && !entry.image_name.buffer.is_null() && entry.image_name.length >= 2 {
                let ptr = entry.image_name.buffer as usize;
                let str_bytes = (entry.image_name.length as usize) & !1;
                if ptr >= base_addr
                    && ptr.checked_add(str_bytes).is_some_and(|e| e <= end_addr)
                    && (ptr & 1) == 0
                {
                    // SAFETY: `ptr..ptr+str_bytes` lies inside `buf` and is 2-byte aligned.
                    let slice = unsafe {
                        core::slice::from_raw_parts(entry.image_name.buffer, str_bytes / 2)
                    };
                    let raw = String::from_utf16_lossy(slice);
                    if let Some(name) = format_image_name(&raw) {
                        out.push(super::ProcessInfo {
                            pid,
                            ppid,
                            pgid: 0,
                            cmdline: String::new(),
                            name,
                            rss_bytes: entry.working_set_size as u64,
                        });
                    }
                }
            }
            if entry.next_entry_offset == 0 {
                break;
            }
            let Some(next) = offset.checked_add(entry.next_entry_offset as usize) else {
                break;
            };
            if next <= offset {
                break;
            }
            offset = next;
        }
        out
    }
}

#[cfg(target_os = "macos")]
mod macos {
    const PROC_ALL_PIDS: u32 = 1;

    unsafe extern "C" {
        fn proc_listpids(
            kind: u32,
            typeinfo: u32,
            buffer: *mut std::ffi::c_void,
            buffersize: i32,
        ) -> i32;
        fn proc_name(pid: i32, buffer: *mut u8, buffersize: u32) -> i32;
    }

    pub(super) fn process_snapshot() -> Vec<super::ProcessInfo> {
        pids().into_iter().filter_map(one).collect()
    }

    fn c_chars_to_name(chars: &[libc::c_char]) -> Option<String> {
        let bytes: Vec<u8> = chars
            .iter()
            .take_while(|&&c| c != 0)
            .map(|&c| c as u8)
            .collect();
        let name = super::clip(&String::from_utf8_lossy(&bytes));
        (!name.is_empty()).then_some(name)
    }

    fn one(pid: u32) -> Option<super::ProcessInfo> {
        if pid <= 1 {
            return None;
        }
        // Single syscall retrieves ppid, pgid, process name, and resident size
        // so pool job trees, RSS sums, and SIGSTOP/SIGCONT process groups work
        // accurately on macOS.
        let mut info: libc::proc_taskallinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::proc_taskallinfo>() as i32;
        // SAFETY: `info` is writable and `size` is its exact byte length.
        let got = unsafe {
            libc::proc_pidinfo(
                pid as i32,
                libc::PROC_PIDTASKALLINFO,
                0,
                (&raw mut info).cast(),
                size,
            )
        };
        if got < size {
            return None;
        }
        let name = c_chars_to_name(&info.pbsd.pbi_name)
            .or_else(|| c_chars_to_name(&info.pbsd.pbi_comm))
            .or_else(|| process_name(pid))?;
        Some(super::ProcessInfo {
            pid,
            ppid: info.pbsd.pbi_ppid,
            pgid: info.pbsd.pbi_pgid,
            cmdline: String::new(),
            name,
            rss_bytes: info.ptinfo.pti_resident_size,
        })
    }

    fn process_name(pid: u32) -> Option<String> {
        let mut buf = [0u8; 256];
        // SAFETY: `buf` is writable for its full length.
        let n = unsafe { proc_name(pid as i32, buf.as_mut_ptr(), buf.len() as u32) };
        if n <= 0 {
            return None;
        }
        let end = buf.iter().position(|&byte| byte == 0).unwrap_or(buf.len());
        let name = super::clip(&String::from_utf8_lossy(&buf[..end]));
        (!name.is_empty()).then_some(name)
    }

    fn pids() -> Vec<u32> {
        // SAFETY: a null buffer asks for the size only.
        let bytes = unsafe { proc_listpids(PROC_ALL_PIDS, 0, std::ptr::null_mut(), 0) };
        if bytes <= 0 {
            return Vec::new();
        }
        let mut buf = vec![0i32; (bytes as usize / 4) + 64];
        let cap = (buf.len() * 4) as i32;
        // SAFETY: `buf` is writable for `cap` bytes.
        let got = unsafe { proc_listpids(PROC_ALL_PIDS, 0, buf.as_mut_ptr().cast(), cap) };
        if got <= 0 {
            return Vec::new();
        }
        let count = (got as usize / 4).min(buf.len());
        buf[..count]
            .iter()
            .filter_map(|pid| u32::try_from(*pid).ok())
            .filter(|pid| *pid > 1)
            .collect()
    }
}
