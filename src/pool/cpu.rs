//! Whole-machine utilization between two samples of cumulative OS counters.
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[derive(Clone, Copy)]
struct Ticks {
    total: u64,
    idle: u64,
}

impl Ticks {
    fn percent_since(self, previous: Self) -> Option<u8> {
        let elapsed = self.total.checked_sub(previous.total)?;
        let idle = self.idle.checked_sub(previous.idle)?;
        let busy = elapsed.checked_sub(idle)?;
        (elapsed > 0).then(|| (100.0 * busy as f64 / elapsed as f64).round() as u8)
    }
}

// The HTTP endpoint and monitor may read the same counters in quick succession.
// Keep a meaningful sample interval without sleeping in either request path.
pub(super) fn usage_percent() -> Option<u8> {
    static LAST: Mutex<Option<(Instant, Ticks, Option<u8>)>> = Mutex::new(None);
    let mut last = LAST.lock().ok()?;
    if let Some((at, _, percent)) = *last
        && at.elapsed() < Duration::from_millis(500)
    {
        return percent;
    }
    let current = read_ticks()?;
    let percent = last.and_then(|(_, previous, _)| current.percent_since(previous));
    *last = Some((Instant::now(), current, percent));
    percent
}

#[cfg(target_os = "linux")]
fn read_ticks() -> Option<Ticks> {
    let stat = std::fs::read_to_string("/proc/stat").ok()?;
    let mut fields = stat.lines().next()?.split_whitespace();
    if fields.next()? != "cpu" {
        return None;
    }
    // Guest times are already included in user and nice. I/O wait is idle time.
    let mut ticks = [0u64; 8];
    for value in &mut ticks {
        *value = fields.next()?.parse().ok()?;
    }
    Some(Ticks {
        total: ticks.iter().sum(),
        idle: ticks[3] + ticks[4],
    })
}

#[cfg(windows)]
fn read_ticks() -> Option<Ticks> {
    use windows_sys::Win32::{Foundation::FILETIME, System::Threading::GetSystemTimes};
    let mut idle = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    // SAFETY: all three pointers refer to separate, writable FILETIME values.
    if unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) } == 0 {
        return None;
    }
    let ticks = |t: FILETIME| (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime);
    // Windows includes idle time in kernel time.
    Some(Ticks {
        total: ticks(kernel) + ticks(user),
        idle: ticks(idle),
    })
}

#[cfg(target_os = "macos")]
#[allow(deprecated)] // libc exposes the native Mach host statistics API.
fn read_ticks() -> Option<Ticks> {
    use std::sync::OnceLock;
    static HOST: OnceLock<libc::mach_port_t> = OnceLock::new();
    // SAFETY: retain one send right for the lifetime of this process.
    let host = *HOST.get_or_init(|| unsafe { libc::mach_host_self() });
    let mut ticks = [0u32; libc::CPU_STATE_MAX as usize];
    let mut count = libc::HOST_CPU_LOAD_INFO_COUNT;
    // SAFETY: HOST_CPU_LOAD_INFO writes one natural_t per CPU state.
    let result = unsafe {
        libc::host_statistics(
            host,
            libc::HOST_CPU_LOAD_INFO,
            ticks.as_mut_ptr().cast(),
            &mut count,
        )
    };
    if result != libc::KERN_SUCCESS || count != libc::HOST_CPU_LOAD_INFO_COUNT {
        return None;
    }
    Some(Ticks {
        total: ticks.into_iter().map(u64::from).sum(),
        idle: u64::from(ticks[libc::CPU_STATE_IDLE as usize]),
    })
}

#[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
fn read_ticks() -> Option<Ticks> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_uses_deltas_and_rejects_invalid_samples() {
        let previous = Ticks {
            total: 800,
            idle: 400,
        };
        let sample = |total, idle| Ticks { total, idle }.percent_since(previous);
        assert_eq!(sample(1000, 550), Some(25));
        assert_eq!(sample(1000, 600), Some(0));
        assert_eq!(sample(1000, 400), Some(100));
        assert_eq!(sample(800, 400), None);
        assert_eq!(sample(100, 50), None);
        assert_eq!(sample(900, 501), None);
    }
}
