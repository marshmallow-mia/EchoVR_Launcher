//! EVR-Runtime (github.com/echo-vrce/EVR-Runtime): in-game features and updates for the live
//! PC build. It replaces nEVR, which [`super::mods::purge_nevr`] takes out.
//!
//! The launcher only lays down the BASE runtime: the loader `hid.dll` beside `echovr.exe`
//! and one release under `plugins/versions/<ver>/` with `plugins/state.json` naming it.
//! Every later update is the runtime's own (the UPDATES card in the game: signed feed,
//! staging, rollback), so once a runtime is in place the launcher never replaces it.
//!
//! The base comes from the runtime's latest GitHub release as `evr-runtime-pc.zip`
//! (`hid.dll`, `plugins/state.json`, `plugins/versions/<ver>/...`), checked against the
//! `evr-runtime-pc.zip.sha256` published beside it.
//!
//! Local plugins: the runtime's loader loads every `plugins/local/*.dll` after the runtime,
//! but only in dev mode (`"dev": true` in `plugins/config.json`), so a DLL dropped there never
//! runs inside a player's game unasked. The Mods page lists them; one turned off is kept in
//! `plugins/local/disabled/`.

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use anyhow::{bail, Context, Result};
use serde_json::{Map, Value};

use super::mods;
use super::versions::Step;
use crate::core::{download, paths};

/// Where the base runtime is published (the latest stable release).
pub const RELEASES: &str = "https://github.com/echo-vrce/EVR-Runtime/releases/latest/download";
/// GitHub releases API for EVR-Runtime (newest first).
pub const RELEASES_API: &str =
    "https://api.github.com/repos/echo-vrce/EVR-Runtime/releases?per_page=30";
/// Base URL for a specific EVR-Runtime release tag (`{RELEASE_TAG}/{tag}/{ZIP}`).
pub const RELEASE_TAG: &str = "https://github.com/echo-vrce/EVR-Runtime/releases/download";
/// Where the beta is published (the `devtest` release, the beta feed's home).
pub const BETA: &str = "https://github.com/echo-vrce/EVR-Runtime/releases/download/devtest";
/// The base runtime's package.
pub const ZIP: &str = "evr-runtime-pc.zip";
/// The runtime's loader, beside `echovr.exe` (a proxy of the system `hid.dll`).
pub const LOADER: &str = "hid.dll";
/// What every EVR-Runtime loader exports (the in-game UPDATES card drives it).
const LOADER_MARK: &[u8] = b"EvrUpdate";
const STATE: &str = "state.json";
const CONFIG: &str = "config.json";
const VERSIONS: &str = "versions";
const RUNTIME_DLL: &str = "evr-runtime.dll";
const LOCAL: &str = "local";
const DISABLED: &str = "disabled";
const ECHOMAPS: &str = "echomaps";
const GPU_GUARD: &str = "gpu-guard.json";

/// What sits in the loader's place.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoaderKind {
    None,
    Evr,
    /// A `hid.dll` that isn't EVR-Runtime's: never overwritten.
    Other,
}

/// EVR-Runtime in one game folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    pub loader: LoaderKind,
    /// The release `plugins/state.json` names, when its `evr-runtime.dll` is there.
    pub installed: Option<String>,
    /// `"dev": true` in `plugins/config.json`: local plugins load.
    pub dev: bool,
    /// The game updates it from the beta feed (`"channel": "beta"` in `plugins/config.json`).
    pub beta: bool,
}

impl Status {
    pub fn ready(&self) -> bool {
        self.loader == LoaderKind::Evr && self.installed.is_some()
    }
}

/// A DLL in `plugins/local/` (on) or `plugins/local/disabled/` (off).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalPlugin {
    pub file: String,
    pub enabled: bool,
}

/// A published EVR-Runtime release on GitHub that carries [`ZIP`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    pub tag: String,
    pub name: String,
    pub prerelease: bool,
    /// Optional SHA-256 digest from GitHub's asset metadata (`sha256:<hex>`).
    pub sha256: Option<String>,
}

/// Pure: whether `tag` is a safe GitHub release tag to put in a download URL.
pub fn is_valid_tag(tag: &str) -> bool {
    !tag.is_empty()
        && tag.len() <= 64
        && !tag.starts_with('.')
        && !tag.contains("..")
        && tag
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
}

#[derive(serde::Deserialize)]
struct GhRelease {
    tag_name: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    assets: Vec<GhAsset>,
}

#[derive(serde::Deserialize)]
struct GhAsset {
    name: String,
    #[serde(default)]
    digest: Option<String>,
}

/// Pure: parses GitHub's releases JSON into the releases that ship [`ZIP`].
pub fn parse_releases(text: &str) -> Result<Vec<Release>> {
    let raw: Vec<GhRelease> =
        serde_json::from_str(text).context("Couldn't read EVR-Runtime releases from GitHub")?;
    let mut out = Vec::new();
    for r in raw {
        if r.draft || !is_valid_tag(&r.tag_name) {
            continue;
        }
        let Some(asset) = r.assets.iter().find(|a| a.name.eq_ignore_ascii_case(ZIP)) else {
            continue;
        };
        let sha256 = asset
            .digest
            .as_deref()
            .and_then(|d| d.strip_prefix("sha256:"))
            .and_then(parse_sha256);
        let name = r
            .name
            .map(|n| n.trim().to_string())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| r.tag_name.clone());
        out.push(Release {
            tag: r.tag_name,
            name,
            prerelease: r.prerelease,
            sha256,
        });
    }
    Ok(out)
}

/// Fetches published EVR-Runtime releases from GitHub (newest first).
pub fn fetch_releases() -> Result<Vec<Release>> {
    let text = crate::core::http::get_text(RELEASES_API)
        .context("Couldn't reach GitHub for EVR-Runtime releases")?;
    parse_releases(&text)
}

/// Pure: whether installed runtime version `installed` matches pinned GitHub release `tag`.
pub fn matches_tag(installed: &str, tag: &str) -> bool {
    fn norm(s: &str) -> &str {
        s.trim().trim_start_matches(['v', 'V'])
    }
    norm(installed).eq_ignore_ascii_case(norm(tag))
}

fn plugins(bin: &Path) -> PathBuf {
    mods::plugins_in(bin)
}

fn local_dir(bin: &Path) -> PathBuf {
    plugins(bin).join(LOCAL)
}

/// Pure: what kind of loader `bytes` (the file at `hid.dll`) is.
pub fn loader_kind(bytes: Option<&[u8]>) -> LoaderKind {
    match bytes {
        None => LoaderKind::None,
        Some(b) if mods::contains(b, LOADER_MARK) && !mods::is_nevr_binary(b) => LoaderKind::Evr,
        Some(_) => LoaderKind::Other,
    }
}

/// Pure: the release a `state.json` names as installed.
pub fn installed_in(state: &str) -> Option<String> {
    let v: Value = serde_json::from_str(state).ok()?;
    let ver = v.get("installed")?.as_str()?.trim();
    is_version(ver).then(|| ver.to_string())
}

/// Pure: a release name the launcher takes (`1.2.3`, `1.2.3-beta`): digits, letters, '.', '-'.
fn is_version(v: &str) -> bool {
    !v.is_empty()
        && v.len() <= 40
        && v.starts_with(|c: char| c.is_ascii_digit())
        && v.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
}

/// Pure: the checksum in a `.sha256` file (`<hex>` or `<hex>  <name>`).
pub fn parse_sha256(text: &str) -> Option<String> {
    let first = text.split_whitespace().next()?;
    (first.len() == 64 && first.chars().all(|c| c.is_ascii_hexdigit()))
        .then(|| first.to_ascii_lowercase())
}

fn read_json(path: &Path) -> Option<Map<String, Value>> {
    let text = std::fs::read_to_string(path).ok()?;
    match serde_json::from_str(&text).ok()? {
        Value::Object(m) => Some(m),
        _ => None,
    }
}

/// EVR-Runtime in the game whose `bin/win10` is `bin`.
pub fn status(bin: &Path) -> Status {
    let loader = loader_kind(std::fs::read(bin.join(LOADER)).ok().as_deref());
    let root = plugins(bin);
    let installed = std::fs::read_to_string(root.join(STATE))
        .ok()
        .and_then(|s| installed_in(&s))
        .filter(|v| root.join(VERSIONS).join(v).join(RUNTIME_DLL).is_file());
    let config = read_json(&root.join(CONFIG)).unwrap_or_default();
    let dev = config.get("dev").and_then(Value::as_bool).unwrap_or(false);
    let beta = config.get("channel").and_then(Value::as_str) == Some("beta");
    Status {
        loader,
        installed,
        dev,
        beta,
    }
}

/// Puts the base runtime into `bin` when it has none (or when `pinned` names a different
/// release than what is installed). Returns the release put in, or `None` when the desired
/// runtime is already in place.
pub fn ensure(
    bin: &Path,
    beta: bool,
    pinned: Option<&str>,
    cancel: &AtomicBool,
    on: &mut dyn FnMut(Step),
) -> Result<Option<String>> {
    if pinned.is_none() {
        if let Err(e) = set_beta(bin, beta) {
            tracing::warn!("EVR-Runtime: update channel not set: {e:#}");
        }
    }
    let now = status(bin);
    match pinned {
        None if now.ready() => return Ok(None),
        Some(tag)
            if now.ready()
                && now
                    .installed
                    .as_deref()
                    .is_some_and(|v| matches_tag(v, tag)) =>
        {
            return Ok(None);
        }
        _ => {}
    }
    download_and_install(bin, pinned, beta, pinned.is_some(), cancel, on).map(Some)
}

/// Downloads and installs a specific EVR-Runtime GitHub release `tag` (or Latest when `None`),
/// replacing whatever runtime version is currently selected in `state.json`.
pub fn install_version(
    bin: &Path,
    tag: Option<&str>,
    beta: bool,
    cancel: &AtomicBool,
    on: &mut dyn FnMut(Step),
) -> Result<String> {
    if tag.is_none() {
        if let Err(e) = set_beta(bin, beta) {
            tracing::warn!("EVR-Runtime: update channel not set: {e:#}");
        }
    }
    download_and_install(bin, tag, beta, true, cancel, on)
}

fn download_and_install(
    bin: &Path,
    tag: Option<&str>,
    beta: bool,
    replace_existing: bool,
    cancel: &AtomicBool,
    on: &mut dyn FnMut(Step),
) -> Result<String> {
    let now = status(bin);
    let label = match tag {
        Some(t) => format!("Downloading EVR-Runtime {t}..."),
        None => "Downloading EVR-Runtime...".into(),
    };
    on(Step::Status(label));
    let fresh = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let dir = paths::downloads_dir().join("evr-runtime");
    let zip = if let Some(t) = tag {
        if !is_valid_tag(t) {
            bail!("Invalid EVR-Runtime release tag: {t:?}");
        }
        let from = format!("{RELEASE_TAG}/{t}");
        let query = if t.eq_ignore_ascii_case("devtest") {
            format!("?t={fresh}")
        } else {
            String::new()
        };
        // Without its checksum a release isn't installed: it is code the game loads.
        let sha = crate::core::http::get_text(&format!("{from}/{ZIP}.sha256{query}"))
            .with_context(|| format!("Couldn't read the checksum of EVR-Runtime {t}"))?;
        let Some(sha) = parse_sha256(&sha) else {
            bail!("The checksum file of EVR-Runtime {t} isn't a SHA-256.");
        };
        download::fetch_pinned(
            &format!("{from}/{ZIP}{query}"),
            &dir,
            ZIP,
            &sha,
            cancel,
            &mut |p| {
                if let download::Progress::Percent(v) = p {
                    on(Step::Percent(v));
                }
            },
        )?
    } else {
        // The beta's base when the devtest release carries one, else stable's: either way the game
        // then updates from the feed `set_beta` wrote.
        // `devtest` is a rolling release: each DevTest build replaces its files in place, and
        // GitHub's download cache can keep serving the old file (or a 404 from before the
        // upload) for minutes. A query string of its own skips that cache.
        let beta_sha = beta
            .then(|| crate::core::http::get_text(&format!("{BETA}/{ZIP}.sha256?t={fresh}")).ok())
            .flatten();
        let from = if beta_sha.is_some() { BETA } else { RELEASES };
        let query = if beta_sha.is_some() {
            format!("?t={fresh}")
        } else {
            String::new()
        };
        let sha = match beta_sha {
            Some(s) => s,
            None => crate::core::http::get_text(&format!("{RELEASES}/{ZIP}.sha256"))
                .context("Couldn't read EVR-Runtime's checksum")?,
        };
        let Some(sha) = parse_sha256(&sha) else {
            bail!("EVR-Runtime's checksum file isn't a SHA-256.");
        };
        download::fetch_pinned(
            &format!("{from}/{ZIP}{query}"),
            &dir,
            ZIP,
            &sha,
            cancel,
            &mut |p| {
                if let download::Progress::Percent(v) = p {
                    on(Step::Percent(v));
                }
            },
        )?
    };
    on(Step::Status("Installing EVR-Runtime...".into()));
    // EVR-Runtime is the game's mod loader: another hid.dll is set aside (kept, not loaded),
    // only once the download is in hand, so a failed one leaves the folder as it was.
    if now.loader == LoaderKind::Other {
        let aside = set_aside_other_loader(bin)?;
        tracing::info!(
            "EVR-Runtime: another {LOADER} set aside as {}",
            aside.display()
        );
    }
    let ver = install_zip_inner(bin, &zip, replace_existing, cancel);
    let _ = std::fs::remove_file(&zip);
    let ver = ver?;
    let moved = move_plugins_to_local(bin);
    if !moved.is_empty() {
        tracing::info!(
            "EVR-Runtime: moved {} plugin(s) into plugins/local: {}",
            moved.len(),
            moved.join(", ")
        );
    }
    Ok(ver)
}

/// Renames a loader that isn't EVR-Runtime's to `hid.dll.replaced` (`.replaced.2`, ... when
/// one is already there), so EVR-Runtime takes its place and nothing of the player's is lost.
pub fn set_aside_other_loader(bin: &Path) -> Result<PathBuf> {
    let from = bin.join(LOADER);
    let mut to = bin.join(format!("{LOADER}.replaced"));
    let mut n = 2;
    while to.exists() {
        to = bin.join(format!("{LOADER}.replaced.{n}"));
        n += 1;
    }
    std::fs::rename(&from, &to)
        .with_context(|| format!("Couldn't set the other {LOADER} aside (is the game running?)"))?;
    Ok(to)
}

/// The export EVR-Runtime starts a local plugin with.
const START: &[u8] = b"EvrPluginStart";

/// The DLLs in `plugins/` written for EVR-Runtime (they have its [`START`]) become its local
/// plugins (`plugins/local/`); the others stay, where EchoLoader 2 takes them from. The
/// ones the player had on load again, the others go in switched off. EVR-Runtime's dev mode,
/// which local plugins need, comes on only when one was on: in it a runtime that fails to
/// start isn't rolled back by itself. Left where they are: the ones the community update
/// ships (its Update and Verify put them back), EchoXR Hands' (the launcher manages it) and
/// files that aren't plugins. Returns the files moved.
pub fn move_plugins_to_local(bin: &Path) -> Vec<String> {
    let root = plugins(bin);
    let choices = mods::Overlay::read(&mods::notes_for_bin(bin).join(mods::CHOICES));
    let shipped: std::collections::BTreeMap<String, String> =
        std::fs::read_to_string(mods::notes_for_bin(bin).join(mods::SHIPPED_NOTE))
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default();
    let keep = |file: &str| {
        let lower = file.to_ascii_lowercase();
        shipped.contains_key(&lower)
            || !mods::is_plugin_file(file)
            || [
                mods::ASSET_PLUGIN,
                mods::NEVR_RUNTIME,
                "dbgcore.dll",
                crate::core::echoxr_hands::PLUGIN,
                RUNTIME_DLL,
                LOADER,
            ]
            .iter()
            .any(|n| n.eq_ignore_ascii_case(file))
    };
    let dir = local_dir(bin);
    let taken: Vec<String> = local_plugins(bin)
        .into_iter()
        .map(|p| p.file.to_ascii_lowercase())
        .collect();
    let mut moved = Vec::new();
    let mut any_on = false;
    for file in dlls(&root) {
        if keep(&file) || taken.contains(&file.to_ascii_lowercase()) {
            continue;
        }
        let from = root.join(&file);
        if !std::fs::read(&from).is_ok_and(|b| mods::contains(&b, START)) {
            continue;
        }
        let on = choices.local_plugin_on(&file);
        let to = if on { dir.clone() } else { dir.join(DISABLED) };
        if std::fs::create_dir_all(&to).is_err() {
            break;
        }
        match std::fs::rename(&from, to.join(&file)) {
            Ok(()) => {
                any_on |= on;
                moved.push(file);
            }
            Err(e) => tracing::warn!("EVR-Runtime: {file} not moved into plugins/local: {e}"),
        }
    }
    if any_on {
        if let Err(e) = set_dev(bin, true) {
            tracing::warn!("EVR-Runtime: dev mode not turned on for local plugins: {e:#}");
        }
    }
    moved
}

/// Lays the base runtime in `zip` out in `bin`: `hid.dll`, its release folder (when not there
/// yet) and `state.json` naming it. `plugins/config.json` and everything else in `plugins/`
/// stay as they are. Returns the release.
#[cfg(test)]
pub fn install_zip(bin: &Path, zip: &Path, cancel: &AtomicBool) -> Result<String> {
    install_zip_inner(bin, zip, false, cancel)
}

fn install_zip_inner(
    bin: &Path,
    zip: &Path,
    replace_existing: bool,
    cancel: &AtomicBool,
) -> Result<String> {
    let stage = plugins(bin)
        .join("staging")
        .join(format!("launcher-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&stage);
    let r = (|| {
        crate::core::zip::extract(zip, &stage, cancel)?;
        let loader =
            std::fs::read(stage.join(LOADER)).with_context(|| format!("{ZIP} has no {LOADER}"))?;
        if loader_kind(Some(&loader)) != LoaderKind::Evr {
            bail!("{ZIP}'s {LOADER} isn't EVR-Runtime's loader.");
        }
        let staged = plugins(&stage);
        let ver = std::fs::read_to_string(staged.join(STATE))
            .ok()
            .and_then(|s| installed_in(&s))
            .with_context(|| format!("{ZIP} names no release in plugins/{STATE}"))?;
        let from = staged.join(VERSIONS).join(&ver);
        if !from.join(RUNTIME_DLL).is_file() {
            bail!("{ZIP} has no plugins/versions/{ver}/{RUNTIME_DLL}");
        }
        let to = plugins(bin).join(VERSIONS).join(&ver);
        if replace_existing || !to.join(RUNTIME_DLL).is_file() {
            copy_dir(&from, &to)?;
        }
        write_state(&plugins(bin).join(STATE), &ver)?;
        let dest = bin.join(LOADER);
        std::fs::write(&dest, &loader).map_err(|e| locked_or(e, &dest))?;
        tracing::info!("EVR-Runtime {ver} installed in {}", bin.display());
        Ok(ver)
    })();
    let _ = std::fs::remove_dir_all(&stage);
    r
}

/// `state.json` naming `ver` as installed: a state that exists keeps its history (`ok`,
/// `bad`, ...); a staged update or a boot count from another release is dropped.
fn write_state(path: &Path, ver: &str) -> Result<()> {
    let mut m = read_json(path).unwrap_or_default();
    m.insert("installed".into(), Value::String(ver.into()));
    m.insert("pending".into(), Value::Null);
    m.insert("boot_fails".into(), Value::from(0));
    for key in ["skipped", "last_good"] {
        m.entry(key).or_insert(Value::Null);
    }
    for key in ["bad", "ok"] {
        m.entry(key).or_insert_with(|| Value::Array(Vec::new()));
    }
    write(path, &Value::Object(m))
}

fn write(path: &Path, v: &Value) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let text = serde_json::to_string_pretty(v)?;
    std::fs::write(path, text).with_context(|| format!("write {}", path.display()))
}

fn copy_dir(from: &Path, to: &Path) -> Result<()> {
    std::fs::create_dir_all(to).with_context(|| format!("create {}", to.display()))?;
    for e in std::fs::read_dir(from)? {
        let e = e?;
        let dest = to.join(e.file_name());
        if e.file_type()?.is_dir() {
            copy_dir(&e.path(), &dest)?;
        } else {
            std::fs::copy(e.path(), &dest).map_err(|err| locked_or(err, &dest))?;
        }
    }
    Ok(())
}

fn locked_or(e: std::io::Error, path: &Path) -> anyhow::Error {
    if crate::core::pc_update::is_locked(&e) {
        anyhow::anyhow!(
            "Couldn't write {}: Echo VR uses it. Close Echo VR and try again.",
            path.display()
        )
    } else {
        anyhow::Error::new(e).context(format!("write {}", path.display()))
    }
}

/// The beta (`"channel": "beta"` and the beta feed in `plugins/config.json`) or stable
/// (both taken out, so the game asks Atlas as usual). A feed of the player's own stays.
/// Written only when it changes.
pub fn set_beta(bin: &Path, on: bool) -> Result<()> {
    let path = plugins(bin).join(CONFIG);
    let had = read_json(&path);
    let mut m = had.clone().unwrap_or_default();
    let feed = format!("{BETA}/manifest.signed.json");
    if on {
        m.insert("channel".into(), Value::String("beta".into()));
        m.insert("feed".into(), Value::String(feed));
    } else {
        if m.get("channel").and_then(Value::as_str) == Some("beta") {
            m.remove("channel");
        }
        if m.get("feed").and_then(Value::as_str) == Some(feed.as_str()) {
            m.remove("feed");
        }
    }
    if had.as_ref() == Some(&m) || (had.is_none() && m.is_empty()) {
        return Ok(());
    }
    write(&path, &Value::Object(m))
}

/// `"dev"` in `plugins/config.json` (local plugins load), the rest of the file kept.
pub fn set_dev(bin: &Path, on: bool) -> Result<()> {
    let path = plugins(bin).join(CONFIG);
    let mut m = read_json(&path).unwrap_or_default();
    m.insert("dev".into(), Value::Bool(on));
    write(&path, &Value::Object(m))
}

fn dlls(dir: &Path) -> Vec<String> {
    let mut out: Vec<String> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.to_ascii_lowercase().ends_with(".dll"))
        .collect();
    out.sort_by_key(|n| n.to_ascii_lowercase());
    out
}

/// The local plugins of the game whose `bin/win10` is `bin`, on ones first.
pub fn local_plugins(bin: &Path) -> Vec<LocalPlugin> {
    let dir = local_dir(bin);
    let on = dlls(&dir).into_iter().map(|file| LocalPlugin {
        file,
        enabled: true,
    });
    let off = dlls(&dir.join(DISABLED))
        .into_iter()
        .map(|file| LocalPlugin {
            file,
            enabled: false,
        });
    on.chain(off).collect()
}

fn checked_name(file: &str) -> Result<()> {
    if !mods::is_plugin_file(file)
        || file.eq_ignore_ascii_case(RUNTIME_DLL)
        || file.eq_ignore_ascii_case(LOADER)
    {
        bail!("{file:?} isn't a plugin file name the launcher takes: letters, digits, '.', '-' and '_', ending in .dll.");
    }
    Ok(())
}

/// Local plugin `file` on (in `plugins/local/`) or off (in `plugins/local/disabled/`).
pub fn set_local_enabled(bin: &Path, file: &str, on: bool) -> Result<()> {
    checked_name(file)?;
    let dir = local_dir(bin);
    let (from, to) = if on {
        (dir.join(DISABLED), dir.clone())
    } else {
        (dir.clone(), dir.join(DISABLED))
    };
    if !from.join(file).is_file() {
        return Ok(());
    }
    std::fs::create_dir_all(&to)?;
    std::fs::rename(from.join(file), to.join(file)).map_err(|e| locked_or(e, &from.join(file)))
}

/// Copies the DLL at `src` into `plugins/local/` (on). Refuses nEVR and a name already there.
#[cfg(test)]
pub fn add_local(bin: &Path, src: &Path) -> Result<String> {
    let file = src
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    checked_name(&file)?;
    let bytes = std::fs::read(src).with_context(|| format!("read {}", src.display()))?;
    if mods::is_nevr_binary(&bytes) {
        bail!("{file} is an nEVR binary and cannot be added.");
    }
    if local_plugins(bin)
        .iter()
        .any(|p| p.file.eq_ignore_ascii_case(&file))
    {
        bail!("{file} is already a local plugin. Remove it first to add another copy.");
    }
    let dir = local_dir(bin);
    std::fs::create_dir_all(&dir)?;
    let dest = dir.join(&file);
    std::fs::write(&dest, bytes).map_err(|e| locked_or(e, &dest))?;
    Ok(file)
}

/// Path to EVR-Runtime's `plugins/echomaps/gpu-guard.json` for a game whose `bin/win10` is `bin`.
pub fn gpu_guard_path(bin: &Path) -> PathBuf {
    plugins(bin).join(ECHOMAPS).join(GPU_GUARD)
}

/// Pure: whether `text` (contents of `gpu-guard.json`) indicates one or more maps were disabled.
pub fn gpu_guard_has_disabled_maps(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return false;
    }
    let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
        return false;
    };
    fn non_empty(v: &Value) -> bool {
        match v {
            Value::Null => false,
            Value::Bool(b) => *b,
            Value::Number(_) => true,
            Value::String(s) => !s.trim().is_empty(),
            Value::Array(a) => !a.is_empty(),
            Value::Object(m) => m.values().any(non_empty),
        }
    }
    match val {
        Value::Object(m) => m.values().any(non_empty),
        Value::Array(a) => !a.is_empty(),
        _ => false,
    }
}

/// Returns the raw contents of `gpu-guard.json` in `bin` when it indicates disabled maps.
pub fn disabled_maps_text(bin: &Path) -> Option<String> {
    let text = std::fs::read_to_string(gpu_guard_path(bin)).ok()?;
    gpu_guard_has_disabled_maps(&text).then_some(text)
}

/// Erases the contents of `plugins/echomaps/gpu-guard.json` in `bin` if the file exists.
pub fn clear_gpu_guard(bin: &Path) -> Result<()> {
    let path = gpu_guard_path(bin);
    if !path.is_file() {
        return Ok(());
    }
    std::fs::write(&path, "").map_err(|e| locked_or(e, &path))?;
    tracing::info!("EVR-Runtime: cleared {}", path.display());
    Ok(())
}

/// Deletes local plugin `file` (on or off).
pub fn remove_local(bin: &Path, file: &str) -> Result<()> {
    checked_name(file)?;
    let dir = local_dir(bin);
    for p in [dir.join(file), dir.join(DISABLED).join(file)] {
        match std::fs::remove_file(&p) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(locked_or(e, &p)),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    const EVR: &[u8] = b"MZ....EvrUpdateCheck\0EvrUpdateStart\0";

    fn zip_with(path: &Path, files: &[(&str, &[u8])]) {
        let f = std::fs::File::create(path).unwrap();
        let mut z = zip::ZipWriter::new(f);
        for (name, bytes) in files {
            z.start_file(*name, zip::write::SimpleFileOptions::default())
                .unwrap();
            z.write_all(bytes).unwrap();
        }
        z.finish().unwrap();
    }

    fn base_zip(dir: &Path, ver: &str) -> PathBuf {
        let p = dir.join(ZIP);
        let state = format!(r#"{{"installed": "{ver}"}}"#);
        zip_with(
            &p,
            &[
                (LOADER, EVR),
                ("plugins/state.json", state.as_bytes()),
                (
                    &format!("plugins/versions/{ver}/evr-runtime.dll"),
                    b"MZ runtime",
                ),
                (
                    &format!("plugins/versions/{ver}/content/echocombat/content.json"),
                    b"{}",
                ),
            ],
        );
        p
    }

    #[test]
    fn tells_the_loaders_apart() {
        assert_eq!(loader_kind(None), LoaderKind::None);
        assert_eq!(loader_kind(Some(EVR)), LoaderKind::Evr);
        assert_eq!(loader_kind(Some(b"MZ system hid")), LoaderKind::Other);
        assert_eq!(
            loader_kind(Some(b"MZ EvrUpdate [NEVR.BOOT]")),
            LoaderKind::Other
        );
    }

    #[test]
    fn reads_state_and_checksums() {
        assert_eq!(
            installed_in(r#"{"installed":"0.10.6"}"#).as_deref(),
            Some("0.10.6")
        );
        assert_eq!(
            installed_in(r#"{"installed":"0.10.6-beta"}"#).as_deref(),
            Some("0.10.6-beta")
        );
        assert_eq!(installed_in(r#"{"installed":null}"#), None);
        assert_eq!(installed_in(r#"{"installed":"../../x"}"#), None);
        let hex = "a".repeat(64);
        assert_eq!(
            parse_sha256(&format!("{hex}  evr-runtime-pc.zip\n")).as_deref(),
            Some(hex.as_str())
        );
        assert_eq!(parse_sha256("nope"), None);
    }

    #[test]
    fn installs_the_base_and_keeps_the_players_files() {
        let t = tempfile::tempdir().unwrap();
        let bin = t.path().join("bin");
        std::fs::create_dir_all(plugins(&bin)).unwrap();
        std::fs::write(bin.join("plugins/config.json"), r#"{"queue_gate": true}"#).unwrap();
        std::fs::write(
            bin.join("plugins/state.json"),
            r#"{"ok": ["0.9.0"], "pending": "0.9.9"}"#,
        )
        .unwrap();
        assert!(!status(&bin).ready());

        let zip = base_zip(t.path(), "0.10.6");
        let ver = install_zip(&bin, &zip, &AtomicBool::new(false)).unwrap();
        assert_eq!(ver, "0.10.6");
        let s = status(&bin);
        assert!(s.ready());
        assert_eq!(s.installed.as_deref(), Some("0.10.6"));
        assert!(!s.dev);
        assert!(bin
            .join("plugins/versions/0.10.6/content/echocombat/content.json")
            .is_file());
        // The player's settings and the runtime's history stay; a staged update from before goes.
        assert_eq!(
            std::fs::read_to_string(bin.join("plugins/config.json")).unwrap(),
            r#"{"queue_gate": true}"#
        );
        let state: Value =
            serde_json::from_str(&std::fs::read_to_string(bin.join("plugins/state.json")).unwrap())
                .unwrap();
        assert_eq!(state["ok"][0], "0.9.0");
        assert_eq!(state["pending"], Value::Null);
        assert!(!bin
            .join("plugins/staging")
            .read_dir()
            .unwrap()
            .any(|_| true));
    }

    #[test]
    fn refuses_a_package_without_the_loader() {
        let t = tempfile::tempdir().unwrap();
        let bin = t.path().join("bin");
        let zip = t.path().join("bad.zip");
        zip_with(
            &zip,
            &[
                (LOADER, b"MZ other"),
                ("plugins/state.json", br#"{"installed":"1.0.0"}"#),
            ],
        );
        assert!(install_zip(&bin, &zip, &AtomicBool::new(false)).is_err());
        assert!(!bin.join(LOADER).exists());
    }

    #[test]
    fn local_plugins_go_on_off_and_out() {
        let t = tempfile::tempdir().unwrap();
        let bin = t.path();
        let src = t.path().join("Mine.dll");
        std::fs::write(&src, b"MZ mine").unwrap();
        assert_eq!(add_local(bin, &src).unwrap(), "Mine.dll");
        assert!(add_local(bin, &src).is_err());
        assert_eq!(
            local_plugins(bin),
            vec![LocalPlugin {
                file: "Mine.dll".into(),
                enabled: true
            }]
        );
        set_local_enabled(bin, "Mine.dll", false).unwrap();
        assert_eq!(
            local_plugins(bin),
            vec![LocalPlugin {
                file: "Mine.dll".into(),
                enabled: false
            }]
        );
        set_local_enabled(bin, "Mine.dll", true).unwrap();
        assert!(local_plugins(bin)[0].enabled);
        assert!(set_local_enabled(bin, "../x.dll", false).is_err());
        remove_local(bin, "Mine.dll").unwrap();
        assert!(local_plugins(bin).is_empty());

        let nevr = t.path().join("Bad.dll");
        std::fs::write(&nevr, b"MZ [NEVR.BOOT]").unwrap();
        assert!(add_local(bin, &nevr).is_err());
    }

    #[test]
    fn another_loader_is_set_aside_not_lost() {
        let t = tempfile::tempdir().unwrap();
        let bin = t.path();
        std::fs::write(bin.join(LOADER), b"MZ someone else's hid").unwrap();
        assert_eq!(status(bin).loader, LoaderKind::Other);
        let a = set_aside_other_loader(bin).unwrap();
        assert!(!bin.join(LOADER).exists());
        assert_eq!(std::fs::read(&a).unwrap(), b"MZ someone else's hid");
        std::fs::write(bin.join(LOADER), b"MZ another").unwrap();
        let b = set_aside_other_loader(bin).unwrap();
        assert_ne!(a, b, "an earlier one set aside is kept");
    }

    #[test]
    fn moves_the_players_plugins_into_local() {
        let t = tempfile::tempdir().unwrap();
        let bin = t
            .path()
            .join("ready-at-dawn-echo-arena")
            .join("bin")
            .join("win10");
        let root = plugins(&bin);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("Mine.dll"), b"MZ EvrPluginStart").unwrap();
        for f in [
            "Nvr.dll",
            "NvrAssetPatches.dll",
            "Shipped.dll",
            "dbgcore.dll",
        ] {
            std::fs::write(root.join(f), b"MZ").unwrap();
        }
        std::fs::write(root.join("Off.dll"), b"MZ EvrPluginStart").unwrap();
        std::fs::write(root.join("Old.dll"), b"MZ [NEVR.BOOT]").unwrap();
        std::fs::write(root.join("Mine.txt"), b"settings").unwrap();
        let notes = mods::notes_for_bin(&bin);
        std::fs::create_dir_all(&notes).unwrap();
        std::fs::write(notes.join(mods::SHIPPED_NOTE), r#"{"shipped.dll": "ab"}"#).unwrap();
        std::fs::write(
            notes.join(mods::CHOICES),
            r#"{"local_plugins": true, "overrides": {"off.dll": {"enabled": false}}}"#,
        )
        .unwrap();

        assert_eq!(
            move_plugins_to_local(&bin),
            vec!["Mine.dll".to_string(), "Off.dll".to_string()]
        );
        let plugin = |file: &str, enabled| LocalPlugin {
            file: file.into(),
            enabled,
        };
        assert_eq!(
            local_plugins(&bin),
            vec![plugin("Mine.dll", true), plugin("Off.dll", false)]
        );
        for f in [
            "Nvr.dll",
            "NvrAssetPatches.dll",
            "Shipped.dll",
            "dbgcore.dll",
            "Old.dll",
            "Mine.txt",
        ] {
            assert!(root.join(f).is_file(), "{f} stays");
        }
        assert!(status(&bin).dev);
        // Nothing left to move: dev mode is left as the player set it.
        set_dev(&bin, false).unwrap();
        assert!(move_plugins_to_local(&bin).is_empty());
        assert!(!status(&bin).dev);
    }

    /// A plugin the player never let load stays off, and EVR-Runtime keeps its rollback.
    #[test]
    fn plugins_that_were_off_dont_turn_dev_mode_on() {
        let t = tempfile::tempdir().unwrap();
        let bin = t.path().join("ready-at-dawn-echo-arena/bin/win10");
        std::fs::create_dir_all(plugins(&bin)).unwrap();
        std::fs::write(plugins(&bin).join("Mine.dll"), b"MZ EvrPluginStart").unwrap();
        assert_eq!(move_plugins_to_local(&bin), vec!["Mine.dll".to_string()]);
        assert!(!local_plugins(&bin)[0].enabled);
        assert!(!status(&bin).dev);
    }

    #[test]
    fn beta_sets_and_clears_only_its_own_keys() {
        let t = tempfile::tempdir().unwrap();
        let bin = t.path();
        set_beta(bin, false).unwrap();
        assert!(
            !plugins(bin).join(CONFIG).exists(),
            "stable writes nothing new"
        );
        std::fs::create_dir_all(plugins(bin)).unwrap();
        std::fs::write(plugins(bin).join(CONFIG), r#"{"dev": true}"#).unwrap();
        set_beta(bin, true).unwrap();
        assert!(status(bin).beta);
        set_beta(bin, false).unwrap();
        let c: Value =
            serde_json::from_str(&std::fs::read_to_string(plugins(bin).join(CONFIG)).unwrap())
                .unwrap();
        assert_eq!(c, serde_json::json!({"dev": true}));
        // A feed of the player's own stays.
        std::fs::write(
            plugins(bin).join(CONFIG),
            r#"{"feed": "http://mine/m.json"}"#,
        )
        .unwrap();
        set_beta(bin, false).unwrap();
        assert!(std::fs::read_to_string(plugins(bin).join(CONFIG))
            .unwrap()
            .contains("mine"));
    }

    #[test]
    fn dev_mode_keeps_the_rest_of_the_config() {
        let t = tempfile::tempdir().unwrap();
        let bin = t.path();
        std::fs::create_dir_all(plugins(bin)).unwrap();
        std::fs::write(bin.join("plugins/config.json"), r#"{"combat": false}"#).unwrap();
        set_dev(bin, true).unwrap();
        assert!(status(bin).dev);
        let c: Value = serde_json::from_str(
            &std::fs::read_to_string(bin.join("plugins/config.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(c["combat"], false);
    }

    #[test]
    fn parses_github_releases_with_pc_zip() {
        let sha = "a".repeat(64);
        let json = format!(
            r#"[
                {{"tag_name": "v0.10.6", "name": "EVR-Runtime 0.10.6", "draft": false, "prerelease": false, "assets": [{{"name": "evr-runtime-pc.zip", "digest": "sha256:{sha}"}}]}},
                {{"tag_name": "devtest", "name": "", "draft": false, "prerelease": true, "assets": [{{"name": "evr-runtime-pc.zip"}}]}},
                {{"tag_name": "v0.10.5", "draft": true, "prerelease": false, "assets": [{{"name": "evr-runtime-pc.zip"}}]}},
                {{"tag_name": "v0.10.4", "draft": false, "prerelease": false, "assets": [{{"name": "other.zip"}}]}},
                {{"tag_name": "../bad", "draft": false, "prerelease": false, "assets": [{{"name": "evr-runtime-pc.zip"}}]}}
            ]"#
        );
        let releases = parse_releases(&json).unwrap();
        assert_eq!(
            releases,
            vec![
                Release {
                    tag: "v0.10.6".into(),
                    name: "EVR-Runtime 0.10.6".into(),
                    prerelease: false,
                    sha256: Some(sha),
                },
                Release {
                    tag: "devtest".into(),
                    name: "devtest".into(),
                    prerelease: true,
                    sha256: None,
                },
            ]
        );
        assert!(matches_tag("0.10.6", "v0.10.6"));
        assert!(matches_tag("0.10.6", "0.10.6"));
        assert!(!matches_tag("0.10.5", "v0.10.6"));
    }

    #[test]
    fn switches_between_installed_versions() {
        let t = tempfile::tempdir().unwrap();
        let bin = t.path().join("bin");
        let zip_a = base_zip(t.path(), "0.10.6");
        assert_eq!(
            install_zip_inner(&bin, &zip_a, true, &AtomicBool::new(false)).unwrap(),
            "0.10.6"
        );
        assert_eq!(status(&bin).installed.as_deref(), Some("0.10.6"));
        let zip_b = base_zip(t.path(), "0.10.5");
        assert_eq!(
            install_zip_inner(&bin, &zip_b, true, &AtomicBool::new(false)).unwrap(),
            "0.10.5"
        );
        assert_eq!(status(&bin).installed.as_deref(), Some("0.10.5"));
    }

    #[test]
    fn detects_and_clears_gpu_guard_disabled_maps() {
        let sample = r#"{
 "christmas_off_for": "693553735 134423513684132688 fix 5",
 "reason": "DXGI_ERROR_DEVICE_HUNG"
}"#;
        assert!(gpu_guard_has_disabled_maps(sample));
        assert!(gpu_guard_has_disabled_maps(
            r#"{"halloween_off_for": "12345"}"#
        ));
        assert!(!gpu_guard_has_disabled_maps(""));
        assert!(!gpu_guard_has_disabled_maps("   "));
        assert!(!gpu_guard_has_disabled_maps("{}"));
        assert!(!gpu_guard_has_disabled_maps(
            r#"{"christmas_off_for": null, "reason": ""}"#
        ));

        let t = tempfile::tempdir().unwrap();
        let bin = t.path().join("bin");
        assert!(disabled_maps_text(&bin).is_none());
        // Clearing when the file does not exist is a no-op and does not create it.
        clear_gpu_guard(&bin).unwrap();
        assert!(!gpu_guard_path(&bin).exists());

        let path = gpu_guard_path(&bin);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, sample).unwrap();
        assert_eq!(disabled_maps_text(&bin).as_deref(), Some(sample));

        clear_gpu_guard(&bin).unwrap();
        assert!(path.is_file());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "");
        assert!(disabled_maps_text(&bin).is_none());
    }
}
