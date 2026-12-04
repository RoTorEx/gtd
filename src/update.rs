use anyhow::{Context, Result, bail};
use flate2::read::GzDecoder;
use sha2::{Digest, Sha256};
use std::env;
use std::fs;
use std::io::Cursor;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};
use tar::Archive;

const APP_NAME: &str = "gtd";
const RELEASE_BASE_URL: &str = "https://github.com/RoTorEx/gtd/releases/download";
const LATEST_URL: &str = "https://api.github.com/repos/RoTorEx/gtd/releases/latest";
const MACOS_AARCH64_ASSET: &str = "gtd-macos-aarch64.tar.gz";

pub async fn run() -> Result<()> {
    let asset = release_asset_for(env::consts::OS, env::consts::ARCH)
        .ok_or_else(|| anyhow::anyhow!("gtd update currently supports Apple Silicon macOS only"))?;
    let destination = if let Some(home) = env::var_os("GTD_HOME").filter(|home| !home.is_empty()) {
        PathBuf::from(home).join("bin/gtd")
    } else {
        env::current_exe()
            .and_then(|path| path.canonicalize())
            .context("cannot locate the current gtd executable")?
    };
    let temp_dir = UpdateTempDir::create()?;
    let probe_path = temp_dir.path().join("config.toml");
    let current_version = read_version(&destination, &probe_path)
        .with_context(|| format!("inspect the installed command at {}", destination.display()))?;
    let client = reqwest::Client::builder()
        .user_agent(APP_NAME)
        .timeout(std::time::Duration::from_secs(60))
        .build()?;

    #[derive(serde::Deserialize)]
    struct Release {
        tag_name: String,
        prerelease: bool,
    }
    let release: Release = serde_json::from_slice(&download_bytes(&client, LATEST_URL).await?)
        .context("invalid GitHub release metadata")?;
    let version = release
        .tag_name
        .strip_prefix('v')
        .context("invalid release tag")?;
    let mut parts = version.split('.');
    if release.prerelease
        || parts.clone().count() != 3
        || !parts.all(|part| {
            !part.is_empty()
                && (part.len() == 1 || !part.starts_with('0'))
                && part.bytes().all(|digit| digit.is_ascii_digit())
        })
    {
        bail!("GitHub did not return a stable release");
    }
    let expected_version = format!("{APP_NAME} {version}");
    if current_version == expected_version {
        println!("Already up to date: {current_version}");
        return Ok(());
    }
    let archive_url = format!("{RELEASE_BASE_URL}/{}/{asset}", release.tag_name);
    let checksum_url = format!("{archive_url}.sha256");
    eprintln!("Downloading {archive_url}");

    let archive_bytes = download_bytes(&client, &archive_url).await?;
    let checksum_bytes = download_bytes(&client, &checksum_url).await?;
    let checksum_text =
        std::str::from_utf8(&checksum_bytes).context("release checksum is not valid UTF-8")?;
    verify_checksum(&archive_bytes, checksum_text)?;

    let updated = temp_dir.path().join(APP_NAME);
    extract_binary(&archive_bytes, &updated)?;
    set_executable(&updated)?;

    let updated_version = read_version(&updated, &probe_path)?;
    if updated_version != expected_version {
        bail!("candidate version does not match the stable release");
    }
    if let Some(config) = crate::theme::config_path().filter(|path| path.exists()) {
        fs::copy(config, &probe_path).context("could not stage the active theme configuration")?;
        let output = Command::new(&updated)
            .arg("themes")
            .env("GTD_CONFIG", &probe_path)
            .stdin(Stdio::null())
            .output()
            .context("could not verify the candidate configuration")?;
        if !output.status.success() {
            bail!("candidate could not read the active theme configuration");
        }
    }

    install_binary(&updated, &destination)?;
    println!("Updated {current_version} -> {updated_version}");
    Ok(())
}

fn release_asset_for(os: &str, arch: &str) -> Option<&'static str> {
    match (os, arch) {
        ("macos", "aarch64") => Some(MACOS_AARCH64_ASSET),
        _ => None,
    }
}

async fn download_bytes(client: &reqwest::Client, url: &str) -> Result<Vec<u8>> {
    let response = client
        .get(url)
        .send()
        .await
        .with_context(|| format!("failed to download {url}"))?
        .error_for_status()
        .with_context(|| format!("release download failed for {url}"))?;

    Ok(response
        .bytes()
        .await
        .with_context(|| format!("failed to read {url}"))?
        .to_vec())
}

fn verify_checksum(archive: &[u8], checksum_file: &str) -> Result<()> {
    let expected = parse_checksum(checksum_file)?;
    let actual = format!("{:x}", Sha256::digest(archive));
    if !actual.eq_ignore_ascii_case(expected) {
        bail!("release archive checksum mismatch");
    }
    Ok(())
}

fn parse_checksum(checksum_file: &str) -> Result<&str> {
    let checksum = checksum_file
        .split_whitespace()
        .next()
        .context("release checksum file is empty")?;
    if checksum.len() != 64 || !checksum.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        bail!("release checksum is not a SHA-256 digest");
    }
    Ok(checksum)
}

fn extract_binary(archive_bytes: &[u8], destination: &Path) -> Result<()> {
    let decoder = GzDecoder::new(Cursor::new(archive_bytes));
    let mut archive = Archive::new(decoder);
    let mut found = false;

    for entry in archive.entries().context("cannot read release archive")? {
        let mut entry = entry.context("cannot read release archive entry")?;
        if entry
            .path()
            .context("release archive path is invalid")?
            .as_ref()
            != Path::new(APP_NAME)
        {
            continue;
        }
        if found || !entry.header().entry_type().is_file() {
            bail!("release archive contains an invalid gtd entry");
        }
        entry
            .unpack(destination)
            .context("cannot extract updated gtd binary")?;
        found = true;
    }

    if !found {
        bail!("release archive does not contain a gtd binary");
    }
    Ok(())
}

fn read_version(binary: &Path, probe_path: &Path) -> Result<String> {
    let output = Command::new(binary)
        .arg("-V")
        .env("GTD_CONFIG", probe_path)
        .stdin(Stdio::null())
        .output()
        .context("cannot run the downloaded gtd binary")?;
    if !output.status.success() {
        bail!("downloaded gtd binary failed its version check");
    }
    let version = std::str::from_utf8(&output.stdout)
        .context("downloaded gtd version is not valid UTF-8")?
        .trim();
    if !version.starts_with("gtd ") || version.split_whitespace().count() != 2 {
        bail!("downloaded binary returned an invalid gtd version");
    }
    Ok(version.to_owned())
}

fn install_binary(source: &Path, destination: &Path) -> Result<()> {
    let parent = destination
        .parent()
        .context("current gtd executable has no parent directory")?;
    let temporary = parent.join(format!(".gtd-update-{}", std::process::id()));

    let result = (|| -> Result<()> {
        fs::copy(source, &temporary)
            .with_context(|| format!("cannot copy updated gtd to {}", temporary.display()))?;
        set_executable(&temporary)?;
        fs::rename(&temporary, destination)
            .with_context(|| format!("cannot replace {}", destination.display()))?;
        Ok(())
    })();

    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

fn set_executable(path: &Path) -> Result<()> {
    let mut permissions = fs::metadata(path)
        .with_context(|| format!("cannot inspect {}", path.display()))?
        .permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(path, permissions)
        .with_context(|| format!("cannot make {} executable", path.display()))
}

struct UpdateTempDir {
    path: PathBuf,
}

impl UpdateTempDir {
    fn create() -> Result<Self> {
        let suffix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .context("system time is before the Unix epoch")?
            .as_nanos();
        let path = env::temp_dir().join(format!("gtd-update-{suffix}"));
        fs::create_dir(&path)
            .with_context(|| format!("cannot create update directory {}", path.display()))?;
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for UpdateTempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selects_only_the_published_apple_silicon_asset() {
        assert_eq!(
            release_asset_for("macos", "aarch64"),
            Some("gtd-macos-aarch64.tar.gz")
        );
        assert_eq!(release_asset_for("macos", "x86_64"), None);
        assert_eq!(release_asset_for("linux", "aarch64"), None);
    }

    #[test]
    fn accepts_matching_sha256_checksum() {
        verify_checksum(
            b"gtd release",
            "3c084e05332ef5b9f6e8d35668d41dc63815508e856c8b0946a74da66164ecd4  gtd.tar.gz",
        )
        .unwrap();
    }

    #[test]
    fn rejects_mismatched_sha256_checksum() {
        let error = verify_checksum(
            b"tampered",
            "3c084e05332ef5b9f6e8d35668d41dc63815508e856c8b0946a74da66164ecd4  gtd.tar.gz",
        )
        .unwrap_err();

        assert_eq!(error.to_string(), "release archive checksum mismatch");
    }

    #[test]
    fn rejects_malformed_checksum() {
        let error = parse_checksum("not-a-checksum gtd.tar.gz").unwrap_err();

        assert_eq!(
            error.to_string(),
            "release checksum is not a SHA-256 digest"
        );
    }
}
