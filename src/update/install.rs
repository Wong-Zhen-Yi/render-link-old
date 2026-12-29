use std::{
    fs::{self, File},
    io::Write,
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context, Result, ensure};
use tempfile::TempDir;

use super::{PROGRAMS, digest, filename};
use crate::pool::participation::idle_gate;

const MARKER: &str = ".render-link-version";

pub struct Staged {
    pub(super) dir: TempDir,
    pub(super) hashes: Vec<String>,
    exe: PathBuf,
    version: String,
}

fn resolve_exe(exe: PathBuf) -> PathBuf {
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
        let bin = exe.parent().context("Missing install directory")?;
        ensure!(
            PROGRAMS.iter().any(|p| exe == bin.join(filename(p))),
            "Unknown Render Link executable name"
        );
        for program in PROGRAMS {
            let file = bin.join(filename(program));
            ensure!(
                file.symlink_metadata().is_ok_and(|m| m.is_file()),
                "Install rl and render-link together in a writable directory"
            );
        }
        let dir = tempfile::Builder::new()
            .prefix(".render-link-update-")
            .tempdir_in(bin)
            .context("Render Link needs a writable install directory")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700))?;
        }
        Ok(Self {
            dir,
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

    pub fn commit(self, _gate: File) -> Result<PathBuf> {
        let bin = self.exe.parent().unwrap();
        // Both the desktop and the CLI can stage an update. Under the
        // admission lock, reject a second install or a stale downgrade.
        if let Ok(installed) = fs::read_to_string(bin.join(MARKER)) {
            ensure!(
                semver::Version::parse(&installed)? < semver::Version::parse(&self.version)?,
                "Another updater already installed version {installed}"
            );
        }
        let mut backups = Vec::new();
        let mut swap = || -> Result<()> {
            for program in PROGRAMS {
                let path = bin.join(filename(program));
                ensure!(path.symlink_metadata()?.is_file(), "Installation changed");
                let backup = self.dir.path().join(format!("{program}.old"));
                #[cfg(unix)]
                fs::hard_link(&path, &backup)?;
                // Windows permits a running image to be renamed, but won't
                // replace it in place. Keep the old image until both succeed.
                #[cfg(windows)]
                fs::rename(&path, &backup)?;
                backups.push((path.clone(), backup));
                fs::rename(self.dir.path().join(filename(program)), path)?;
            }
            crate::util::atomic_write(&bin.join(MARKER), |file| {
                file.write_all(self.version.as_bytes())?;
                file.sync_all()?;
                Ok(())
            })
        };
        if let Err(error) = swap() {
            let mut failed = false;
            for (path, backup) in backups.into_iter().rev() {
                #[cfg(windows)]
                if path.exists()
                    && fs::rename(&path, self.dir.path().join(path.file_name().unwrap())).is_err()
                {
                    failed = true;
                    continue;
                }
                failed |= fs::rename(backup, path).is_err();
            }
            if failed {
                return Err(error).with_context(|| {
                    format!("Restore the .old backups in {}", self.dir.keep().display())
                });
            }
            return Err(error).context("Could not install update. Previous version restored");
        }
        Ok(self.exe)
    }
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

// Watch the completion marker next to this process. A CLI update can
// replace a running desktop or guard without touching other installations.
pub struct InstalledUpdate {
    pub exe: PathBuf,
    initial: Option<String>,
}

impl InstalledUpdate {
    pub fn new() -> Result<Self> {
        let exe = resolve_exe(std::env::current_exe()?);
        let initial = fs::read_to_string(exe.with_file_name(MARKER)).ok();
        Ok(Self { exe, initial })
    }

    pub fn ready(&self) -> Result<Option<File>> {
        if let Ok(value) = fs::read_to_string(self.exe.with_file_name(MARKER))
            && Some(&value) != self.initial.as_ref()
            && semver::Version::parse(&value)? > semver::Version::parse(super::VERSION)?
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
}
