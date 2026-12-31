use std::{
    fs::{self, File, TryLockError},
    io::Write,
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, SystemTime},
};

use anyhow::{Context, Result, ensure};
use tempfile::TempDir;

use super::{PROGRAMS, digest, filename};
use crate::pool::participation::idle_gate;

const MARKER: &str = ".render-link-version";
const LOCAL_MARKER: &str = ".render-link-local-build";
const STAGING_PREFIX: &str = ".render-link-update-";
const STAGING_LOCK: &str = ".lock";
const LEGACY_STALE_AGE: Duration = Duration::from_secs(10 * 60);

pub struct Staged {
    pub(super) dir: TempDir,
    _lock: File,
    pub(super) hashes: Vec<String>,
    exe: PathBuf,
    version: String,
}

pub(super) fn resolve_exe(exe: PathBuf) -> PathBuf {
    if exe
        .symlink_metadata()
        .is_ok_and(|m| m.file_type().is_symlink())
    {
        fs::canonicalize(&exe)
            .map(crate::util::simplify)
            .unwrap_or(exe)
    } else {
        exe
    }
}

impl Staged {
    pub(super) fn new(exe: PathBuf, version: &str) -> Result<Self> {
        let exe = resolve_exe(exe);
        let bin = exe
            .parent()
            .context("Missing install directory")?
            .to_path_buf();
        ensure!(
            PROGRAMS.iter().any(|p| exe == bin.join(filename(p))),
            "Unknown Render Link executable name"
        );
        Self::new_in_dir(&bin, exe, version, false)
    }

    pub(super) fn new_local(bin: &Path, version: &str) -> Result<Self> {
        fs::create_dir_all(bin)
            .with_context(|| format!("Could not create install directory {}", bin.display()))?;
        let exe = bin.join(filename(crate::COMMAND));
        Self::new_in_dir(bin, exe, version, true)
    }

    fn new_in_dir(bin: &Path, exe: PathBuf, version: &str, allow_missing: bool) -> Result<Self> {
        if !allow_missing {
            for program in PROGRAMS {
                let file = bin.join(filename(program));
                ensure!(
                    file.symlink_metadata().is_ok_and(|m| m.is_file()),
                    "Install rl and render-link together in a writable directory"
                );
            }
        }
        prune_stale_staging_dirs(bin);
        let dir = tempfile::Builder::new()
            .prefix(STAGING_PREFIX)
            .tempdir_in(bin)
            .context("Render Link needs a writable install directory")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700))?;
        }
        let lock = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.path().join(STAGING_LOCK))?;
        lock.lock()?;
        Ok(Self {
            dir,
            _lock: lock,
            hashes: Vec::new(),
            exe,
            version: version.into(),
        })
    }

    // Hash again after any wait, outside the admission lock. Only the brief
    // commit runs on the main thread so quitting cannot interrupt a swap.
    pub fn prepare(&self) -> Result<bool> {
        if crate::pool::participation::status()?.finishing
            || crate::pool::jobs::has_live_local_jobs()
        {
            return Ok(false);
        }
        ensure!(self.hashes.len() == PROGRAMS.len(), "Incomplete download");
        for (p, hash) in PROGRAMS.into_iter().zip(&self.hashes) {
            let path = self.dir.path().join(filename(p));
            ensure!(
                path.symlink_metadata()?.is_file() && digest(&path)? == *hash,
                "Staged {p} changed"
            );
        }
        Ok(true)
    }

    pub fn commit(self, gate: File) -> Result<PathBuf> {
        let bin = self.exe.parent().unwrap();
        // Both the desktop and the CLI can stage an update. Under the
        // admission lock, reject a second install or a stale downgrade.
        if let Ok(installed) = fs::read_to_string(bin.join(MARKER)) {
            ensure!(
                semver::Version::parse(&installed)? < semver::Version::parse(&self.version)?,
                "Another updater already installed version {installed}"
            );
        }
        let version = self.version.clone();
        self.swap_and_mark(gate, false, MARKER, &version)
    }

    /// Installs a locally built binary pair (including same-version rebuilds)
    /// and updates the local-build restart marker without altering the signed
    /// release version marker.
    pub fn commit_local(self, gate: File, token: &str) -> Result<PathBuf> {
        self.swap_and_mark(gate, true, LOCAL_MARKER, token)
    }

    fn swap_and_mark(
        self,
        _gate: File,
        allow_missing: bool,
        marker_name: &str,
        marker_value: &str,
    ) -> Result<PathBuf> {
        let bin = self.exe.parent().unwrap();
        let mut backups: Vec<(PathBuf, Option<PathBuf>)> = Vec::new();
        let mut swap = || -> Result<()> {
            for program in PROGRAMS {
                let path = bin.join(filename(program));
                let exists = path.symlink_metadata().is_ok_and(|m| m.is_file());
                if !allow_missing {
                    ensure!(exists, "Installation changed");
                }
                let backup = if exists {
                    let backup = self.dir.path().join(format!("{program}.old"));
                    #[cfg(unix)]
                    fs::hard_link(&path, &backup)?;
                    // Windows permits a running image to be renamed, but won't
                    // replace it in place. Keep the old image until both succeed.
                    #[cfg(windows)]
                    fs::rename(&path, &backup)?;
                    Some(backup)
                } else {
                    None
                };
                backups.push((path.clone(), backup));
                fs::rename(self.dir.path().join(filename(program)), path)?;
            }
            crate::util::atomic_write(&bin.join(marker_name), |file| {
                file.write_all(marker_value.as_bytes())?;
                file.sync_all()?;
                Ok(())
            })
        };
        if let Err(error) = swap() {
            let mut failed = false;
            for (path, backup) in backups.into_iter().rev() {
                if let Some(backup) = backup {
                    #[cfg(windows)]
                    if path.exists()
                        && fs::rename(&path, self.dir.path().join(path.file_name().unwrap()))
                            .is_err()
                    {
                        failed = true;
                        continue;
                    }
                    failed |= fs::rename(backup, path).is_err();
                } else if path.exists() {
                    let _ = fs::remove_file(&path);
                }
            }
            if failed {
                return Err(error).with_context(|| {
                    format!("Restore the .old backups in {}", self.dir.keep().display())
                });
            }
            return Err(error).context("Could not install update. Previous version restored");
        }
        // Release the staging lock before TempDir::drop attempts removal.
        // On Windows the old executable renamed to *.old may stay locked until
        // this process exits; the restarted process prunes the leftover folder.
        drop(self._lock);
        Ok(self.exe)
    }
}

/// Removes stale `.render-link-update-*` staging directories left behind after a
/// Windows self-swap (where the old running `.exe` stays locked until exit) or
/// an interrupted update. Skips any directory actively locked by a live updater.
/// Returns `true` when any matching directory could not yet be removed (for
/// example while the previous Windows process is still exiting).
fn prune_stale_staging_dirs(bin: &Path) -> bool {
    let Ok(entries) = fs::read_dir(bin) else {
        return false;
    };
    let mut remaining = false;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.starts_with(STAGING_PREFIX) {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = path.symlink_metadata() else {
            continue;
        };
        if !meta.is_dir() {
            continue;
        }
        let lock_path = path.join(STAGING_LOCK);
        let lock_guard = if lock_path.exists() {
            let Ok(file) = File::options().read(true).write(true).open(&lock_path) else {
                remaining = true;
                continue;
            };
            match file.try_lock() {
                Ok(()) => Some(file),
                Err(TryLockError::WouldBlock) => {
                    // An active updater owns this directory.
                    continue;
                }
                Err(TryLockError::Error(_)) => {
                    remaining = true;
                    continue;
                }
            }
        } else {
            // Legacy staging directory created before `.lock` existed: prune
            // immediately if it holds a `.old` post-swap backup, or once old
            // enough that no legacy download could still be active.
            let has_backup = PROGRAMS
                .iter()
                .any(|p| path.join(format!("{p}.old")).exists());
            let is_old = meta
                .modified()
                .ok()
                .and_then(|t| SystemTime::now().duration_since(t).ok())
                .is_some_and(|age| age >= LEGACY_STALE_AGE);
            if !has_backup && !is_old {
                continue;
            }
            None
        };
        // Drop the handle before removal so Windows permits deleting `.lock`.
        drop(lock_guard);
        if fs::remove_dir_all(&path).is_err() {
            remaining = true;
        }
    }
    remaining
}

pub fn restart(exe: &Path, args: &[&str]) -> Result<()> {
    let mut command = Command::new(exe);
    command.args(args);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        Err(command.exec()).context("Could not restart Render Link")
    }
    #[cfg(windows)]
    {
        crate::util::spawn_detached_hidden(&mut command)?;
        Ok(())
    }
}

// Watch the completion markers next to this process. A CLI update (signed or
// local rebuild) can replace a running desktop or guard without touching other
// installations.
pub struct InstalledUpdate {
    pub exe: PathBuf,
    initial: Option<String>,
    initial_local: Option<String>,
    retry_prune: AtomicBool,
}

impl InstalledUpdate {
    pub fn new() -> Result<Self> {
        let exe = resolve_exe(std::env::current_exe()?);
        Ok(Self::for_exe(exe))
    }

    fn for_exe(exe: PathBuf) -> Self {
        let remaining = exe.parent().is_some_and(prune_stale_staging_dirs);
        let initial = fs::read_to_string(exe.with_file_name(MARKER)).ok();
        let initial_local = fs::read_to_string(exe.with_file_name(LOCAL_MARKER)).ok();
        Self {
            exe,
            initial,
            initial_local,
            retry_prune: AtomicBool::new(remaining),
        }
    }

    pub fn ready(&self) -> Result<Option<File>> {
        if self.retry_prune.load(Ordering::Relaxed)
            && let Some(bin) = self.exe.parent()
            && !prune_stale_staging_dirs(bin)
        {
            self.retry_prune.store(false, Ordering::Relaxed);
        }
        if let Ok(value) = fs::read_to_string(self.exe.with_file_name(MARKER))
            && Some(&value) != self.initial.as_ref()
            && semver::Version::parse(&value)? > semver::Version::parse(super::VERSION)?
        {
            return idle_gate();
        }
        if let Ok(local) = fs::read_to_string(self.exe.with_file_name(LOCAL_MARKER))
            && !local.trim().is_empty()
            && Some(&local) != self.initial_local.as_ref()
        {
            return idle_gate();
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pair() -> Result<(TempDir, Staged, File)> {
        let bin = tempfile::tempdir()?;
        for p in PROGRAMS {
            fs::write(bin.path().join(filename(p)), b"old")?;
        }
        let staged = Staged::new(bin.path().join(filename("rl")), "1.2.3")?;
        for p in PROGRAMS {
            fs::write(staged.dir.path().join(filename(p)), b"new")?;
        }
        let gate = tempfile::tempfile()?;
        gate.lock()?;
        Ok((bin, staged, gate))
    }

    #[test]
    fn installs_both_before_signalling_the_guard() -> Result<()> {
        let (bin, staged, gate) = pair()?;
        assert_eq!(staged.commit(gate)?, bin.path().join(filename("rl")));
        for p in PROGRAMS {
            assert_eq!(fs::read(bin.path().join(filename(p)))?, b"new");
        }
        assert_eq!(fs::read_to_string(bin.path().join(MARKER))?, "1.2.3");
        Ok(())
    }

    #[test]
    fn stale_download_never_replaces_a_newer_cli_install() -> Result<()> {
        let (bin, staged, gate) = pair()?;
        fs::write(bin.path().join(MARKER), "1.3.0")?;
        assert!(staged.commit(gate).is_err());
        for p in PROGRAMS {
            assert_eq!(fs::read(bin.path().join(filename(p)))?, b"old");
        }
        Ok(())
    }

    #[test]
    fn failed_second_swap_rolls_back_the_pair_without_notifying_guard() -> Result<()> {
        let (bin, staged, gate) = pair()?;
        fs::remove_file(staged.dir.path().join(filename("render-link")))?;
        assert!(staged.commit(gate).is_err());
        for p in PROGRAMS {
            assert_eq!(fs::read(bin.path().join(filename(p)))?, b"old");
        }
        assert!(!bin.path().join(MARKER).exists());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_executable_updates_its_canonical_install_dir() -> Result<()> {
        use std::os::unix::fs::symlink;

        let real_bin = tempfile::tempdir()?;
        let link_bin = tempfile::tempdir()?;
        for p in PROGRAMS {
            let target = real_bin.path().join(filename(p));
            fs::write(&target, b"old")?;
            symlink(&target, link_bin.path().join(filename(p)))?;
        }
        let staged = Staged::new(link_bin.path().join(filename("rl")), "1.2.3")?;
        for p in PROGRAMS {
            fs::write(staged.dir.path().join(filename(p)), b"new")?;
        }
        let gate = tempfile::tempfile()?;
        gate.lock()?;
        assert_eq!(
            staged.commit(gate)?,
            fs::canonicalize(real_bin.path().join(filename("rl")))?
        );
        for p in PROGRAMS {
            assert_eq!(fs::read(real_bin.path().join(filename(p)))?, b"new");
            assert_eq!(fs::read(link_bin.path().join(filename(p)))?, b"new");
        }
        assert_eq!(fs::read_to_string(real_bin.path().join(MARKER))?, "1.2.3");
        Ok(())
    }

    #[test]
    fn prune_removes_stale_staging_dirs_and_preserves_active_and_unrelated_entries() -> Result<()> {
        let bin = tempfile::tempdir()?;
        for p in PROGRAMS {
            fs::write(bin.path().join(filename(p)), b"bin")?;
        }
        let unrelated = bin.path().join("other-dir");
        fs::create_dir(&unrelated)?;

        // 1. Active Staged directory holding `.lock` must be kept.
        let active = Staged::new(bin.path().join(filename("rl")), "1.2.3")?;
        let active_path = active.dir.path().to_path_buf();

        // 2. Abandoned directory with an unlocked `.lock` must be pruned.
        let abandoned = bin.path().join(".render-link-update-abandoned");
        fs::create_dir(&abandoned)?;
        fs::write(abandoned.join(STAGING_LOCK), b"")?;
        fs::write(abandoned.join("render-link.old"), b"old")?;

        // 3. Legacy post-swap directory (no `.lock`, has `render-link.old`) must be pruned.
        let legacy_done = bin.path().join(".render-link-update-legacy-done");
        fs::create_dir(&legacy_done)?;
        fs::write(legacy_done.join("render-link.old"), b"old")?;

        // 4. Fresh legacy directory (no `.lock`, no `.old`) must be kept in case
        //    an older binary is still downloading into it.
        let legacy_fresh = bin.path().join(".render-link-update-legacy-fresh");
        fs::create_dir(&legacy_fresh)?;
        fs::write(legacy_fresh.join("rl"), b"partial")?;

        assert!(!prune_stale_staging_dirs(bin.path()));
        assert!(
            active_path.is_dir(),
            "active staging dir must not be pruned"
        );
        assert!(
            !abandoned.exists(),
            "abandoned staging dir should be pruned"
        );
        assert!(
            !legacy_done.exists(),
            "legacy post-swap staging dir should be pruned"
        );
        assert!(
            legacy_fresh.is_dir(),
            "fresh legacy staging dir without .old should be kept"
        );
        assert!(unrelated.is_dir(), "unrelated dirs must stay untouched");

        // Once the active Staged drops, a second prune removes anything left behind.
        let kept_path = active.dir.keep();
        drop(active._lock);
        assert!(kept_path.is_dir());
        assert!(!prune_stale_staging_dirs(bin.path()));
        assert!(
            !kept_path.exists(),
            "unlocked staging dir should be pruned once Staged is dropped"
        );
        Ok(())
    }

    #[test]
    fn commit_local_replaces_same_version_pair_and_signals_watcher() -> Result<()> {
        let bin = tempfile::tempdir()?;
        for p in PROGRAMS {
            fs::write(bin.path().join(filename(p)), b"v1")?;
        }
        fs::write(bin.path().join(MARKER), super::super::VERSION)?;
        let watcher = InstalledUpdate::for_exe(bin.path().join(filename("render-link")));
        assert_eq!(watcher.initial_local, None);

        let staged = Staged::new_local(bin.path(), super::super::VERSION)?;
        for p in PROGRAMS {
            fs::write(staged.dir.path().join(filename(p)), b"v2")?;
        }
        let gate = tempfile::tempfile()?;
        gate.lock()?;
        staged.commit_local(gate, "0.1.1+local-abc")?;
        for p in PROGRAMS {
            assert_eq!(fs::read(bin.path().join(filename(p)))?, b"v2");
        }
        assert_eq!(
            fs::read_to_string(bin.path().join(MARKER))?,
            super::super::VERSION
        );
        assert_eq!(
            fs::read_to_string(bin.path().join(LOCAL_MARKER))?,
            "0.1.1+local-abc"
        );
        // Local marker differs from initial_local so watcher detects the update.
        assert_ne!(
            fs::read_to_string(watcher.exe.with_file_name(LOCAL_MARKER)).ok(),
            watcher.initial_local
        );
        Ok(())
    }
}
