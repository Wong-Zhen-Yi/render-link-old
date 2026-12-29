//! Signed updates for the two desktop/CLI executables in one installation.
mod github;
mod install;

use std::{
    env::consts::{ARCH, EXE_SUFFIX, OS},
    fs,
    path::Path,
    process::Command,
};

use anyhow::{Context, Result, ensure};
use ed25519_dalek::{Signature, VerifyingKey};
use semver::Version;
use serde::Deserialize;
use sha2::{Digest, Sha256};

pub use install::{InstalledUpdate, Staged, restart};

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
