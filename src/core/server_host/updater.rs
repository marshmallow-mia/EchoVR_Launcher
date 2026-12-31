//! Downloads and updates the standalone `echo-rust-server` binary from
//! `echovrce/Echo-RS` GitHub releases.
//!
//! Only `echo-rust-server` (or `echo-rust-server.exe` on Windows) is extracted from the
//! release zip into `<data>/server-host/bin/`. The standalone `echo-server-launcher` binary
//! is intentionally ignored because this launcher embeds its functionality directly.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

const LATEST_URL: &str = "https://api.github.com/repos/echovrce/Echo-RS/releases/latest";
const DOWNLOAD_PREFIX: &str = "https://github.com/echovrce/Echo-RS/releases/download/";
const MAX_ZIP: u64 = 300 * 1024 * 1024;

/// Whether `url` is a download of an Echo-RS release. GitHub writes the organisation as
/// `EchoVRCE` in its answers whatever the request said, so capitals don't matter.
fn is_release_download(url: &str) -> bool {
    url.get(..DOWNLOAD_PREFIX.len())
        .is_some_and(|p| p.eq_ignore_ascii_case(DOWNLOAD_PREFIX))
}

/// A release available on GitHub (or a local test zip in debug builds).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    pub tag: String,
    pub asset_updated_at: String,
    pub url: String,
    /// The zip's SHA-256 as GitHub lists it; empty only for a debug build's local zip.
    pub sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(default)]
pub struct InstalledState {
    pub tag: String,
    pub asset_updated_at: String,
}

fn state_path(dir: &Path) -> PathBuf {
    dir.join("update-state.json")
}

/// The platform-specific release zip asset name on `echovrce/Echo-RS`.
pub fn asset_name() -> Result<&'static str> {
    if cfg!(windows) {
        Ok("echo-rust-server-windows.zip")
    } else if cfg!(target_os = "linux") {
        if cfg!(target_arch = "aarch64") {
            Ok("echo-rust-server-linux-arm64.zip")
        } else {
            Ok("echo-rust-server-linux.zip")
        }
    } else {
        bail!("Echo-RS game servers are supported on Windows and Linux.")
    }
}

/// Only the Echo-RS server executable itself is extracted from a release archive.
fn is_server_binary(name: &str) -> bool {
    name == super::server_exe_name()
}

/// Currently recorded Echo-RS release state.
pub fn installed_state() -> InstalledState {
    std::fs::read_to_string(state_path(&super::dir()))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

/// Currently installed Echo-RS release tag, if known and the binary is present.
pub fn installed_tag() -> Option<String> {
    super::server_binary()?;
    let st = installed_state();
    (!st.tag.is_empty()).then_some(st.tag)
}

/// Removes `.old` server binaries left behind after an in-place replacement on Windows.
pub fn clean_old() {
    clean_old_in(&super::bin_dir());
}

fn clean_old_in(dir: &Path) {
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().is_some_and(|x| x == "old")
                && p.file_stem()
                    .and_then(|s| s.to_str())
                    .is_some_and(is_server_binary)
            {
                let _ = std::fs::remove_file(p);
            }
        }
    }
}

/// Checks GitHub for the newest Echo-RS release.
pub fn latest() -> Result<Release> {
    #[cfg(debug_assertions)]
    if let Ok(p) = std::env::var("ERS_UPDATE_FROM_ZIP") {
        return Ok(Release {
            tag: "local-test".into(),
            asset_updated_at: String::new(),
            url: p,
            sha256: String::new(),
        });
    }
    let want = asset_name()?;
    let text = crate::core::http::get_text(LATEST_URL)
        .context("Couldn't reach GitHub to check for Echo-RS releases")?;
    parse_latest_json(&text, want)
}

/// Pure: extracts the platform release from GitHub's `/releases/latest` JSON.
fn parse_latest_json(text: &str, want_asset: &str) -> Result<Release> {
    let v: serde_json::Value = serde_json::from_str(text).context("GitHub release JSON")?;
    let tag = v["tag_name"].as_str().unwrap_or("").trim().to_string();
    if tag.is_empty() {
        bail!("GitHub release has no tag name");
    }
    let asset = v["assets"]
        .as_array()
        .and_then(|a| a.iter().find(|x| x["name"].as_str() == Some(want_asset)))
        .with_context(|| format!("The newest Echo-RS release ({tag}) has no {want_asset}"))?;
    let url = asset["browser_download_url"]
        .as_str()
        .unwrap_or("")
        .to_string();
    if !is_release_download(&url) {
        bail!("Refusing unexpected download address for Echo-RS release");
    }
    let asset_updated_at = asset["updated_at"].as_str().unwrap_or("").to_string();
    // Without its checksum it isn't offered: it is a program that then runs here.
    let sha256 = asset["digest"]
        .as_str()
        .and_then(|d| d.strip_prefix("sha256:"))
        .filter(|h| h.len() == 64 && h.chars().all(|c| c.is_ascii_hexdigit()))
        .with_context(|| format!("GitHub lists no checksum for Echo-RS {tag}"))?
        .to_ascii_lowercase();
    Ok(Release {
        tag,
        asset_updated_at,
        url,
        sha256,
    })
}

/// Checks whether a newer release is available (`Ok(Some(rel))`) or we are already up to
/// date (`Ok(None)`). Always returns `Some(rel)` if the binary is missing or `force` is true.
pub fn check(force: bool) -> Result<Option<Release>> {
    let rel = latest()?;
    if super::server_binary().is_none() || force {
        return Ok(Some(rel));
    }
    let have = installed_state();
    if have.tag == rel.tag && have.asset_updated_at == rel.asset_updated_at {
        return Ok(None);
    }
    Ok(Some(rel))
}

/// Downloads `rel`'s zip into a staged file under `<data>/server-host/staging/`.
pub fn download(rel: &Release, cancel: &AtomicBool) -> Result<PathBuf> {
    let staging = super::dir().join("staging");
    std::fs::create_dir_all(&staging).context("create staging folder")?;
    let safe_tag: String = rel
        .tag
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let dest = staging.join(format!("echo-rust-server-{safe_tag}.zip"));
    #[cfg(debug_assertions)]
    if !rel.url.starts_with("https://") && Path::new(&rel.url).is_file() {
        std::fs::copy(&rel.url, &dest).context("copy local test zip")?;
        return Ok(dest);
    }
    if !is_release_download(&rel.url) {
        bail!("Refusing unexpected download address");
    }
    crate::core::http::download_to(&rel.url, &dest, Some(cancel))
        .context("Couldn't download Echo-RS from GitHub")?;
    let len = std::fs::metadata(&dest).map(|m| m.len()).unwrap_or(0);
    if len == 0 || len > MAX_ZIP {
        let _ = std::fs::remove_file(&dest);
        bail!("Echo-RS release download size ({len} bytes) is invalid.");
    }
    if !crate::core::download::sha256_matches(&dest, &rel.sha256) {
        let _ = std::fs::remove_file(&dest);
        bail!("Echo-RS didn't download correctly (checksum mismatch). Please try again.");
    }
    Ok(dest)
}

/// Extracts ONLY `echo-rust-server(.exe)` from `zip_path` into `<data>/server-host/bin/`
/// and updates `update-state.json`. Call only while `echo-rust-server` is stopped.
pub fn install_staged(zip_path: &Path, rel: &Release) -> Result<()> {
    let bytes = std::fs::read(zip_path).with_context(|| format!("read {}", zip_path.display()))?;
    install_zip_into(&super::bin_dir(), &bytes)?;
    let state = InstalledState {
        tag: rel.tag.clone(),
        asset_updated_at: rel.asset_updated_at.clone(),
    };
    let _ = std::fs::create_dir_all(super::dir());
    let _ = std::fs::write(
        state_path(&super::dir()),
        serde_json::to_string_pretty(&state).unwrap_or_default(),
    );
    let _ = std::fs::remove_file(zip_path);
    tracing::info!("server host: installed Echo-RS {}", rel.tag);
    Ok(())
}

/// Downloads and installs the latest Echo-RS release immediately (call only while stopped).
pub fn download_and_install(cancel: &AtomicBool) -> Result<String> {
    let rel = latest()?;
    let staged = download(&rel, cancel)?;
    let res = install_staged(&staged, &rel);
    let _ = std::fs::remove_file(&staged);
    res?;
    Ok(rel.tag)
}

/// Extracts only the server executable from `zip_bytes` into `bin_dir`.
fn install_zip_into(bin_dir: &Path, zip_bytes: &[u8]) -> Result<()> {
    std::fs::create_dir_all(bin_dir).with_context(|| format!("create {}", bin_dir.display()))?;
    let mut archive =
        zip::ZipArchive::new(std::io::Cursor::new(zip_bytes)).context("open Echo-RS zip")?;
    let mut written = 0usize;
    for i in 0..archive.len() {
        let mut f = archive.by_index(i).context("read zip entry")?;
        let Some(name) = f
            .enclosed_name()
            .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        else {
            continue;
        };
        if !f.is_file() || !is_server_binary(&name) {
            continue;
        }
        let mut data = Vec::new();
        f.read_to_end(&mut data).context("unpack server binary")?;
        let target = bin_dir.join(&name);
        let fresh = bin_dir.join(format!("{name}.new"));
        std::fs::write(&fresh, &data).with_context(|| format!("write {}", fresh.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&fresh, std::fs::Permissions::from_mode(0o755));
        }
        if target.exists() {
            let old = bin_dir.join(format!("{name}.old"));
            let _ = std::fs::remove_file(&old);
            std::fs::rename(&target, &old).with_context(|| {
                format!("replace {} (is Echo-RS still running?)", target.display())
            })?;
        }
        std::fs::rename(&fresh, &target)
            .with_context(|| format!("install {}", target.display()))?;
        written += 1;
    }
    if written == 0 {
        bail!(
            "The Echo-RS release zip did not contain {}.",
            super::server_exe_name()
        );
    }
    clean_old_in(bin_dir);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_only_the_server_binary() {
        let mut buf = std::io::Cursor::new(Vec::new());
        {
            use std::io::Write;
            let mut z = zip::ZipWriter::new(&mut buf);
            let o = zip::write::SimpleFileOptions::default();
            for f in [
                "echo-rust-server.exe",
                "echo-server-launcher.exe",
                "echo-rust-server",
                "echo-server-launcher",
                "launcher-setup.json",
            ] {
                z.start_file(format!("echo-rust-server/{f}"), o).unwrap();
                z.write_all(f.as_bytes()).unwrap();
            }
            z.finish().unwrap();
        }
        let dir = tempfile::tempdir().unwrap();
        install_zip_into(dir.path(), buf.get_ref()).unwrap();
        let got: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(got, vec![super::super::server_exe_name().to_string()]);
    }

    /// GitHub's newest Echo-RS release is one the launcher installs, on every system.
    #[test]
    #[ignore = "network"]
    fn the_newest_release_is_accepted() {
        let text = crate::core::http::get_text(LATEST_URL).unwrap();
        for zip in [
            "echo-rust-server-windows.zip",
            "echo-rust-server-linux.zip",
            "echo-rust-server-linux-arm64.zip",
        ] {
            let r = parse_latest_json(&text, zip).unwrap();
            println!("{} {}", r.tag, r.url);
        }
    }

    #[test]
    fn parses_github_release_and_rejects_untrusted_urls() {
        let ok = r#"{
            "tag_name": "v0.6.3",
            "assets": [{
                "name": "echo-rust-server-windows.zip",
                "updated_at": "2026-11-16T02:47:01Z",
                "digest": "sha256:baedf25f0fc1c4fdc82daa8eff117dc6e7281df9ccf267a05f4f6ee27d5e471f",
                "browser_download_url": "https://github.com/echovrce/Echo-RS/releases/download/v0.6.3/echo-rust-server-windows.zip"
            }]
        }"#;
        let r = parse_latest_json(ok, "echo-rust-server-windows.zip").unwrap();
        assert_eq!(r.tag, "v0.6.3");
        assert_eq!(r.asset_updated_at, "2026-11-16T02:47:01Z");

        // GitHub's own spelling of the organisation.
        let github = ok.replace("/echovrce/Echo-RS/", "/EchoVRCE/Echo-RS/");
        assert!(parse_latest_json(&github, "echo-rust-server-windows.zip").is_ok());

        for other in [
            "https://evil.example/",
            "https://github.com/echovrce-fake/Echo-RS/",
        ] {
            let bad = ok.replace("https://github.com/echovrce/Echo-RS/", other);
            assert!(parse_latest_json(&bad, "echo-rust-server-windows.zip").is_err());
        }
        // No checksum, or not a SHA-256: not installed.
        for d in ["sha1:abc", "sha256:abc", ""] {
            let bad = ok.replace(
                "sha256:baedf25f0fc1c4fdc82daa8eff117dc6e7281df9ccf267a05f4f6ee27d5e471f",
                d,
            );
            assert!(parse_latest_json(&bad, "echo-rust-server-windows.zip").is_err());
        }
    }
}
