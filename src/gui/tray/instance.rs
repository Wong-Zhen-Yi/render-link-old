//! One desktop per account, shared by both executable names. The OS releases
//! the lock on exit, even after a crash. An empty marker requests a window.
use std::{
    fs::{self, File, TryLockError},
    io,
    path::{Path, PathBuf},
};

pub(super) struct Instance {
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
}

#[cfg(test)]
mod tests {
    use super::*;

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
