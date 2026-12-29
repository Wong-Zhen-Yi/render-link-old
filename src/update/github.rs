//! GitHub CLI owns authentication for the private repository. Only numeric
//! asset IDs from the release are ever appended to the fixed API endpoint.
use std::{path::Path, process::Stdio, time::Duration};

use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use tokio::{io::AsyncReadExt, process::Command};

const ROOT: &str = "repos/Wong-Zhen-Yi/render-link/releases";

#[derive(Deserialize)]
pub(super) struct Release {
    pub tag_name: String,
    pub draft: bool,
    pub prerelease: bool,
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    id: u64,
    name: String,
}

async fn fetch(endpoint: &str, dest: Option<&Path>, limit: u64) -> Result<Vec<u8>> {
    #[cfg(target_os = "macos")]
    let gh = ["/opt/homebrew/bin/gh", "/usr/local/bin/gh"]
        .into_iter()
        .find(|path| Path::new(path).is_file())
        .unwrap_or("gh");
    #[cfg(not(target_os = "macos"))]
    let gh = "gh";
    let mut cmd = Command::new(gh);
    cmd.args([
        "api",
        "--hostname",
        "github.com",
        "-H",
        if endpoint.contains("/assets/") {
            "Accept: application/octet-stream"
        } else {
            "Accept: application/vnd.github+json"
        },
        endpoint,
    ])
    .env("GH_PROMPT_DISABLED", "1")
    .env("GH_NO_UPDATE_NOTIFIER", "1")
    .env_remove("GH_DEBUG")
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::null())
    .kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(crate::CREATE_NO_WINDOW);
    let mut child = cmd
        .spawn()
        .context("Install GitHub CLI (gh) and sign in with gh auth login")?;
    let mut stream = child.stdout.take().unwrap().take(limit + 1);
    let mut bytes = Vec::new();
    let size = match dest {
        Some(path) => {
            let mut file = tokio::fs::File::create_new(path).await?;
            let size = tokio::io::copy(&mut stream, &mut file).await?;
            file.sync_all().await?;
            size
        }
        None => stream.read_to_end(&mut bytes).await? as u64,
    };
    ensure!(size <= limit, "Update download exceeds the size limit");
    ensure!(
        child.wait().await?.success(),
        "GitHub request failed. Check your connection and gh access to Wong-Zhen-Yi/render-link."
    );
    Ok(bytes)
}

fn get(endpoint: &str, dest: Option<&Path>, limit: u64) -> Result<Vec<u8>> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let timeout = Duration::from_secs(if dest.is_some() { 300 } else { 30 });
        tokio::time::timeout(timeout, fetch(endpoint, dest, limit))
            .await
            .context("GitHub request timed out")?
    })
}

pub(super) fn releases() -> Result<Vec<Release>> {
    // The list endpoint returns an empty array before the first release.
    let bytes = get(&format!("{ROOT}?per_page=30"), None, 4 << 20)?;
    Ok(serde_json::from_slice(&bytes)?)
}

impl Release {
    pub fn asset(&self, name: &str, dest: Option<&Path>, limit: u64) -> Result<Vec<u8>> {
        let asset = self
            .assets
            .iter()
            .find(|a| a.name == name)
            .with_context(|| format!("Release {} is missing {name}", self.tag_name))?;
        get(&format!("{ROOT}/assets/{}", asset.id), dest, limit)
            .with_context(|| format!("Could not download {name}"))
    }
}
