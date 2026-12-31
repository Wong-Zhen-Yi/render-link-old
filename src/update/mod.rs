//! Signed updates for the two desktop/CLI executables in one installation.
mod github;
mod install;
pub mod peers;

use std::{
    env::consts::{ARCH, EXE_SUFFIX, OS},
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, ensure};
use ed25519_dalek::{Signature, VerifyingKey};
use semver::Version;
use serde::Deserialize;
use sha2::{Digest, Sha256};

pub use install::{InstalledUpdate, Staged, restart};
pub use peers::{PeerState, PeerUpdateResult, sync_peers_blocking};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
const PROGRAMS: [&str; 2] = [crate::COMMAND, crate::PROGRAM];

fn target() -> String {
    format!("{OS}-{ARCH}")
}

fn filename(program: &str) -> String {
    format!("{program}{EXE_SUFFIX}")
}

#[derive(Deserialize)]
struct Manifest {
    version: String,
    target: String,
    rl: String,
    #[serde(rename = "render-link")]
    desktop: String,
}

pub struct Update {
    release: github::Release,
    manifest: Manifest,
}

pub enum Check {
    NoReleases,
    Current,
    Available(Update),
}

fn verify(
    key: &VerifyingKey,
    version: &Version,
    data: &[u8],
    signature: &[u8],
) -> Result<Manifest> {
    key.verify_strict(data, &Signature::from_slice(signature)?)
        .context("Invalid Render Link release signature")?;
    let manifest: Manifest = serde_json::from_slice(data)?;
    ensure!(
        manifest.target == target() && manifest.version == version.to_string(),
        "Release target or version mismatch"
    );
    Ok(manifest)
}

fn stable(release: &github::Release) -> Option<Version> {
    let version = Version::parse(release.tag_name.strip_prefix('v')?).ok()?;
    (!release.draft && !release.prerelease && version.pre.is_empty() && version.build.is_empty())
        .then_some(version)
}

pub fn check() -> Result<Check> {
    let Some((version, release)) = github::releases()?
        .into_iter()
        .filter_map(|r| Some((stable(&r)?, r)))
        .max_by(|a, b| a.0.cmp(&b.0))
    else {
        return Ok(Check::NoReleases);
    };
    if !version.cmp_precedence(&Version::parse(VERSION)?).is_gt() {
        return Ok(Check::Current);
    }
    let name = format!("render-link-{}.json", target());
    let data = release.asset(&name, None, 4096)?;
    let signature = release.asset(&format!("{name}.sig"), None, 64)?;
    let key =
        VerifyingKey::try_from(hex::decode(include_str!("public-key.hex").trim())?.as_slice())?;
    Ok(Check::Available(Update {
        manifest: verify(&key, &version, &data, &signature)?,
        release,
    }))
}

fn digest(path: &Path) -> Result<String> {
    let mut hasher = Sha256::new();
    std::io::copy(&mut fs::File::open(path)?, &mut hasher)?;
    Ok(hex::encode(hasher.finalize()))
}

pub struct LocalInstall {
    pub source_dir: PathBuf,
    pub install_dir: PathBuf,
    pub version: String,
}

fn is_render_link_repo(dir: &Path) -> bool {
    let manifest = dir.join("Cargo.toml");
    let Ok(text) = fs::read_to_string(manifest) else {
        return false;
    };
    text.lines()
        .any(|line| line.trim() == r#"name = "render-link""#)
}

fn resolve_local_source_dir(explicit: Option<&Path>) -> Result<PathBuf> {
    if let Some(path) = explicit.filter(|p| !p.as_os_str().is_empty()) {
        let abs = fs::canonicalize(path)
            .map(crate::util::simplify)
            .with_context(|| format!("Source directory not found: {}", path.display()))?;
        ensure!(
            is_render_link_repo(&abs),
            "{} is not a Render Link source checkout (missing Cargo.toml for render-link)",
            abs.display()
        );
        return Ok(abs);
    }
    if let Ok(cwd) = std::env::current_dir() {
        for dir in cwd.ancestors() {
            if is_render_link_repo(dir) {
                return Ok(crate::util::simplify(
                    fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf()),
                ));
            }
        }
    }
    if let Some(home) = crate::pool::home_dir() {
        for candidate in [
            home.join("Documents").join("GitHub").join("render-link"),
            home.join("render-link"),
        ] {
            if is_render_link_repo(&candidate) {
                return Ok(crate::util::simplify(
                    fs::canonicalize(&candidate).unwrap_or(candidate),
                ));
            }
        }
    }
    anyhow::bail!(
        "Could not locate a Render Link source checkout. Run from inside the repo or pass `rl update --local <dir>`"
    )
}

fn resolve_cargo_target_dir(source_dir: &Path) -> PathBuf {
    let output = Command::new("cargo")
        .args(["metadata", "--no-deps", "--format-version", "1"])
        .current_dir(source_dir)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    if let Ok(out) = output
        && out.status.success()
        && let Ok(doc) = serde_json::from_slice::<serde_json::Value>(&out.stdout)
        && let Some(dir) = doc.get("target_directory").and_then(|v| v.as_str())
    {
        return PathBuf::from(dir);
    }
    source_dir.join("target")
}

fn resolve_local_install_dir(explicit: Option<&Path>, target_dir: &Path) -> Result<PathBuf> {
    if let Some(dir) = explicit {
        return Ok(dir.to_path_buf());
    }
    let canon_target = fs::canonicalize(target_dir)
        .map(crate::util::simplify)
        .unwrap_or_else(|_| target_dir.to_path_buf());
    let outside_target = |p: &Path| {
        let resolved = install::resolve_exe(p.to_path_buf());
        let canon = fs::canonicalize(&resolved)
            .map(crate::util::simplify)
            .unwrap_or(resolved);
        (!canon.starts_with(&canon_target)).then_some(canon)
    };
    if let Ok(exe) = std::env::current_exe()
        && let Some(resolved) = outside_target(&exe)
        && let Some(parent) = resolved.parent()
    {
        return Ok(parent.to_path_buf());
    }
    if let Some(found) = crate::util::find_in_path(&[&filename(crate::COMMAND)])
        && let Some(resolved) = outside_target(&found)
        && let Some(parent) = resolved.parent()
    {
        return Ok(parent.to_path_buf());
    }
    let home = crate::pool::home_dir().context("Missing home directory")?;
    let share_bin = home
        .join(".local")
        .join("share")
        .join("render-link")
        .join("bin");
    if share_bin.join(filename(crate::PROGRAM)).is_file() {
        return Ok(share_bin);
    }
    Ok(home.join(".local").join("bin"))
}

fn binary_version(path: &Path) -> Result<String> {
    let mut cmd = Command::new(path);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(crate::CREATE_NO_WINDOW);
    }
    let out = cmd
        .arg("--version")
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("Cannot run {}", path.display()))?;
    ensure!(
        out.status.success(),
        "{} --version failed ({})",
        path.display(),
        out.status
    );
    let version = String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .last()
        .unwrap_or(VERSION)
        .to_owned();
    Ok(version)
}

/// Builds `rl` and `render-link` from a local checkout and atomically installs
/// them when local jobs are idle, signalling any running guard and desktop
/// monitor from that installation to restart automatically.
pub fn install_local(
    source: Option<&Path>,
    install_dir: Option<&Path>,
    quiet: bool,
) -> Result<LocalInstall> {
    let source_dir = resolve_local_source_dir(source)?;
    let target_dir = resolve_cargo_target_dir(&source_dir);
    let release_dir = target_dir.join("release");
    let canon_release = fs::canonicalize(&release_dir)
        .map(crate::util::simplify)
        .unwrap_or_else(|_| release_dir.clone());
    // On Windows, cargo cannot relink `target/release/rl.exe` while that exact
    // binary is executing; skip rebuilding when invoked directly from `target/release`.
    let running_from_release = cfg!(windows)
        && std::env::current_exe()
            .ok()
            .map(install::resolve_exe)
            .and_then(|p| fs::canonicalize(p).ok().map(crate::util::simplify))
            .is_some_and(|p| p.starts_with(&canon_release));
    if !running_from_release {
        let mut build = Command::new("cargo");
        build
            .args(["build", "--release"])
            .current_dir(&source_dir)
            .stdin(Stdio::null());
        if quiet {
            build.stdout(Stdio::null()).stderr(Stdio::piped());
            let out = build
                .output()
                .with_context(|| format!("Could not run cargo in {}", source_dir.display()))?;
            ensure!(
                out.status.success(),
                "cargo build --release failed ({}): {}",
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            );
        } else {
            let status = build
                .status()
                .with_context(|| format!("Could not run cargo in {}", source_dir.display()))?;
            ensure!(status.success(), "cargo build --release failed ({status})");
        }
    }

    let install_dir = resolve_local_install_dir(install_dir, &target_dir)?;

    let mut version = VERSION.to_owned();
    let mut staged = Staged::new_local(&install_dir, &version)?;
    let mut combined = Sha256::new();
    for program in PROGRAMS {
        let built = release_dir.join(filename(program));
        ensure!(
            built.is_file(),
            "Missing built executable {}",
            built.display()
        );
        let dst = staged.dir.path().join(filename(program));
        fs::copy(&built, &dst).with_context(|| format!("Could not stage {}", built.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&dst, fs::Permissions::from_mode(0o755))?;
        }
        let ver = binary_version(&dst)?;
        if program == crate::COMMAND {
            version = ver;
        }
        let hash = digest(&dst)?;
        combined.update(hash.as_bytes());
        staged.hashes.push(hash);
    }

    ensure!(
        staged.prepare()?,
        "Local jobs are active. Run `rl update --local` again when idle."
    );
    let gate = crate::pool::participation::idle_gate()?
        .ok_or_else(|| anyhow::anyhow!("The pool is busy. Try again when idle."))?;
    let stamp_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    let short_hash: String = hex::encode(combined.finalize()).chars().take(12).collect();
    let token = format!("{version}+{short_hash}+{stamp_ms}");
    staged.commit_local(gate, &token)?;
    Ok(LocalInstall {
        source_dir,
        install_dir,
        version,
    })
}

impl Update {
    pub fn version(&self) -> &str {
        &self.manifest.version
    }

    pub fn download(&self) -> Result<Staged> {
        let exe = std::env::current_exe()?;
        let mut staged = Staged::new(exe, self.version())?;
        for (program, hash) in PROGRAMS
            .into_iter()
            .zip([&self.manifest.rl, &self.manifest.desktop])
        {
            let path = staged.dir.path().join(filename(program));
            let name = format!("{program}-{}{EXE_SUFFIX}", target());
            self.release.asset(&name, Some(&path), 512 << 20)?;
            ensure!(digest(&path)? == *hash, "Invalid checksum for {program}");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&path, fs::Permissions::from_mode(0o755))?;
            }
            let mut cmd = Command::new(&path);
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                cmd.creation_flags(crate::CREATE_NO_WINDOW);
            }
            let result = cmd
                .arg("--version")
                .output()
                .with_context(|| format!("Cannot run {name}"))?;
            ensure!(
                result.status.success()
                    && String::from_utf8_lossy(&result.stdout)
                        .split_whitespace()
                        .last()
                        == Some(self.version()),
                "Could not confirm the version of {program}"
            );
            staged.hashes.push(hash.clone());
        }
        Ok(staged)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};
    use serde_json::json;

    #[test]
    fn only_stable_version_tags_are_candidates() {
        let release = |tag: &str, draft: bool, prerelease: bool| {
            serde_json::from_value(
                json!({"tag_name":tag, "draft": draft, "prerelease":prerelease, "assets":[]}),
            )
            .unwrap()
        };
        assert_eq!(
            stable(&release("v1.10.0", false, false)),
            Some(Version::new(1, 10, 0))
        );
        for r in [
            release("v1.10.0", true, false),
            release("v1.10.0", false, true),
            release("v1.10.0-rc.1", false, false),
            release("v1.10.0+test", false, false),
            release("vfoo", false, false),
        ] {
            assert!(stable(&r).is_none());
        }
    }

    #[test]
    fn signatures_bind_both_binaries_to_the_exact_release_and_platform() {
        let signer = SigningKey::from_bytes(&[9; 32]);
        let key = signer.verifying_key();
        let version = Version::new(1, 2, 3);
        let manifest = |target: &str| {
            serde_json::to_vec(&json!({
                "version":"1.2.3","target":target,"rl":"abc","render-link":"def"
            }))
            .unwrap()
        };
        let bytes = manifest(&target());
        let signature = signer.sign(&bytes).to_bytes();
        assert!(verify(&key, &version, &bytes, &signature).is_ok());
        assert!(verify(&key, &Version::new(1, 2, 4), &bytes, &signature).is_err());
        let other = manifest("other");
        assert!(verify(&key, &version, &other, &signer.sign(&other).to_bytes()).is_err());
        assert!(verify(&key, &version, &bytes, &signature[..63]).is_err());
        let tampered = String::from_utf8(bytes).unwrap().replace("abc", "bad");
        assert!(verify(&key, &version, tampered.as_bytes(), &signature).is_err());
        let real_key = VerifyingKey::try_from(
            hex::decode(include_str!("public-key.hex").trim())
                .unwrap()
                .as_slice(),
        )
        .unwrap();
        assert!(verify(&real_key, &version, &manifest(&target()), &signature).is_err());
    }
}
