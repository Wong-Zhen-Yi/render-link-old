//! One desktop per account, shared by both executable names. The OS releases
//! the lock on exit, even after a crash. An empty marker requests a window.
use std::{
    fs::{self, File, TryLockError},
    io,
    path::{Path, PathBuf},
};

pub(in crate::gui) struct Instance {
    _lock: File,
    request: PathBuf,
}

impl Instance {
    pub(super) fn claim(dir: &Path, open: bool) -> io::Result<Option<Self>> {
        fs::create_dir_all(dir)?;
        let lock = File::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(dir.join("desktop.lock"))?;
        let request = dir.join("desktop.open");
        match lock.try_lock() {
            Ok(()) => Ok(Some(Self {
                _lock: lock,
                request,
            })),
            Err(TryLockError::Error(e)) => Err(e),
            Err(TryLockError::WouldBlock) => {
                if open {
                    match File::create_new(request) {
                        Ok(_) => {}
                        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                        Err(e) => return Err(e),
                    }
                }
                Ok(None)
            }
        }
    }

    pub(super) fn take_request(&self) -> bool {
        self.request.exists() && fs::remove_file(&self.request).is_ok()
    }

    pub(super) fn request_path(&self) -> PathBuf {
        self.request.clone()
    }

    /// Non-consuming check used by the background watcher to wake the UI only
    /// when another launch requested a window or a restart lock is held.
    pub(in crate::gui) fn has_signal(request: &Path) -> bool {
        request.exists() || locked(&request.with_file_name("desktop.restart")).unwrap_or(false)
    }
}

fn desktop_dir() -> anyhow::Result<PathBuf> {
    crate::pool::home_dir()
        .map(|home| home.join(".cache/render-link"))
        .ok_or_else(|| anyhow::anyhow!("Cannot locate the desktop lock directory"))
}

fn locked(path: &Path) -> io::Result<bool> {
    let file = match File::options().read(true).write(true).open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    match file.try_lock() {
        Ok(()) => Ok(false),
        Err(TryLockError::WouldBlock) => Ok(true),
        Err(TryLockError::Error(e)) => Err(e),
    }
}

impl Instance {
    pub(super) fn closing(&self) -> bool {
        locked(&self.request.with_file_name("desktop.restart")).unwrap_or(false)
    }
}

// A live lock is the shutdown request. If the CLI exits before the desktop
// responds, no stale marker can close it later.
pub(crate) fn close_for_restart() -> anyhow::Result<()> {
    use anyhow::Context;
    let dir = desktop_dir()?;
    if !locked(&dir.join("desktop.lock"))? {
        return Ok(());
    }
    let request = File::options()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(dir.join("desktop.restart"))?;
    request
        .try_lock()
        .context("Another desktop restart is in progress")?;
    wait_until(|| Ok(!locked(&dir.join("desktop.lock"))?))
        .context("The desktop did not close. Quit Render Link from its tray menu and try again")
}

pub(crate) fn wait_for_desktop(child: &mut std::process::Child) -> anyhow::Result<()> {
    let path = desktop_dir()?.join("desktop.lock");
    wait_until(|| {
        if locked(&path)? {
            return Ok(true);
        }
        if let Some(status) = child.try_wait()? {
            anyhow::bail!("Desktop exited with {status}. Run rl gui --foreground for details");
        }
        Ok(false)
    })
}

fn wait_until(mut ready: impl FnMut() -> anyhow::Result<bool>) -> anyhow::Result<()> {
    use std::time::{Duration, Instant};
    let start = Instant::now();
    while !ready()? {
        anyhow::ensure!(
            start.elapsed() < Duration::from_secs(10),
            "Timed out waiting for the Render Link desktop"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restart_requires_a_live_request_lock() {
        let dir = tempfile::tempdir().unwrap();
        let desktop = Instance::claim(dir.path(), false).unwrap().unwrap();
        let request = File::create(dir.path().join("desktop.restart")).unwrap();
        assert!(!desktop.closing());
        request.lock().unwrap();
        assert!(desktop.closing());
        drop(request);
        assert!(!desktop.closing());
    }

    #[test]
    fn only_gui_launches_raise_the_running_instance() {
        let dir = tempfile::tempdir().unwrap();
        let claim = |open| Instance::claim(dir.path(), open).unwrap();
        let tray = claim(false).unwrap();
        assert!(claim(false).is_none());
        assert!(!tray.take_request());
        assert!(claim(true).is_none());
        assert!(claim(true).is_none());
        assert!(tray.take_request());
        assert!(!tray.take_request());
        drop(tray);
        assert!(claim(true).is_some());
    }
}
