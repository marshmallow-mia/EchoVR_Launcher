//! Manifest-based update engine for the PC install (port of `UpdateService`).
//!
//! Processes all `del` entries first, then downloads and SHA-256-verifies each `add`
//! entry into the `bin/win10` folder. Files whose on-disk hash already matches are skipped.
//! Any manifest or rollback entry that attempts to install nEVR is refused before anything
//! on disk changes.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{anyhow, Context, Result};

use super::download::{redact, sha256_matches};
use super::http::{self, Cancelled};
use super::launcher::mods;
use super::launcher::update_check::Channel;
use super::manifest::Manifest;

/// The launcher's live PC update: the community update for a game with EVR-Runtime. Mods
/// are loaded separately through EchoLoader 2 (`BugSplat64.dll`), so it takes out the old
/// EchoLoader (`dbgcore.dll`) that `updates/` brings: with both, every mod loads twice.
pub const PC_MANIFEST_URL: &str = "https://release.echovr.de/updates-evr/update.manifest";
/// The live PC update of launchers before nEVR, which the catalogue still names.
const OLD_MANIFEST_URL: &str = "https://release.echovr.de/updates/update.manifest";
/// The launcher channels' overlays on the live PC update. A channel replaces main's files
/// only where it has a replacement: its folder holds just those files and a manifest of
/// just their lines; a channel without a folder (404) is exactly main. Alpha takes beta's
/// replacements too, its own on top.
pub const BETA_OVERLAY: &str = "https://release.echovr.de/updates-beta/update.manifest";
pub const ALPHA_OVERLAY: &str = "https://release.echovr.de/updates-alpha/update.manifest";

/// A dev code's test channel `name` (its `channel.json`'s `overlay`,
/// [`crate::core::launcher::dev_code::overlay`]) on the live PC update, on top of the
/// followed channel's overlays.
pub fn dev_overlay(name: &str) -> String {
    format!("https://release.echovr.de/updates-{name}/update.manifest")
}

/// Pure: a channel's overlays, then a dev code's test channel (last: it wins).
fn with_dev(channel: &[&str], dev: Option<String>) -> Vec<String> {
    channel.iter().map(|o| o.to_string()).chain(dev).collect()
}

/// Where the update channels were read before; installs may still note such a URL.
const FILES_UPDATES: &str = "https://files.echovr.de/updates/";
const RELEASE_UPDATES: &str = "https://release.echovr.de/updates/";
const RETIRED_NEVR_PREFIXES: [&str; 4] = [
    "https://release.echovr.de/updates-nevr/",
    "https://release.echovr.de/updates-nevr-",
    "https://files.echovr.de/updates-nevr/",
    "https://files.echovr.de/updates-nevr-",
];

/// Where to try a PC update before it goes live: another manifest on release.echovr.de or
/// files.echovr.de (e.g. `https://release.echovr.de/updates-staging/update.manifest`) in place
/// of the live one. nEVR update channels are never accepted.
pub const MANIFEST_OVERRIDE: &str = "ECHOVR_UPDATE_MANIFEST";

/// The channel launcher.json's `update_manifest` names, as the launcher's settings were
/// last loaded or saved ([`set_channel`]).
static CHANNEL: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// The launcher channel launcher.json follows ([`set_launcher_channel`]): which overlays
/// the live PC update gets.
static LAUNCHER_CHANNEL: std::sync::Mutex<Channel> = std::sync::Mutex::new(Channel::Main);

/// Takes launcher.json's launcher channel; called whenever the settings are loaded or saved.
pub fn set_launcher_channel(channel: Channel) {
    *LAUNCHER_CHANNEL.lock().unwrap_or_else(|p| p.into_inner()) = channel;
}

/// The overlays on the live PC update for `channel`, in the order they apply (the last
/// wins).
pub fn overlays(channel: Channel) -> &'static [&'static str] {
    match channel {
        Channel::Main => &[],
        Channel::Beta => &[BETA_OVERLAY],
        Channel::Alpha => &[BETA_OVERLAY, ALPHA_OVERLAY],
    }
}

/// The update manifest at `url`, parsed and as text. For the live PC update (no test
/// channel chosen, [`manifest_for`] left it as is) that's main's with the followed
/// channel's overlays on top. The text is what an update check hashes, so an overlay that
/// changes, or a channel switch, shows up as an update.
pub fn fetch_manifest(url: &str) -> Result<(Manifest, String)> {
    let text = http::get_text(url)
        .with_context(|| format!("Could not download the update manifest ({url})"))?;
    if url == PC_MANIFEST_URL {
        crate::core::launcher::dev_code::refresh_channels();
    }
    let urls = overlays_of(url);
    let mut over = Vec::new();
    for o in &urls {
        let t = http::get_text_opt(o)
            .with_context(|| format!("Could not download the channel's update ({o})"))?;
        if let Some(t) = t {
            over.push((o.as_str(), t));
        }
    }
    with_overlays(url, &text, &over)
}

/// The overlays the update at `url` gets: the followed channel's for the live PC update,
/// then a dev code's test channel ([`dev_overlay`]), none for any other.
pub fn overlays_of(url: &str) -> Vec<String> {
    if url != PC_MANIFEST_URL {
        return Vec::new();
    }
    let channel = *LAUNCHER_CHANNEL.lock().unwrap_or_else(|p| p.into_inner());
    let dev = crate::core::launcher::dev_code::overlay()
        .filter(|o| !o.to_ascii_lowercase().contains("nevr"))
        .map(|o| dev_overlay(&o));
    with_dev(overlays(channel), dev)
}

/// Pure: `text` (the manifest at `url`) with the overlays `(url, text)` on top, in order.
/// The text is what [`fetch_manifest`] gives (and an update check hashes).
pub(crate) fn with_overlays(
    url: &str,
    text: &str,
    overlays: &[(&str, String)],
) -> Result<(Manifest, String)> {
    let mut m = Manifest::parse(text, url)?;
    let mut all = text.to_string();
    for (o, t) in overlays {
        m.overlay(
            Manifest::parse(t, o)
                .with_context(|| format!("The channel's update manifest is broken ({o})"))?,
        );
        all.push_str(&format!("\n# overlay: {o}\n{t}"));
    }
    Ok((m, all))
}

/// Takes launcher.json's `update_manifest` (the live PC update from another channel, e.g. a
/// test one); called whenever the settings are loaded or saved. Said once per change.
pub fn set_channel(url: Option<&str>) {
    let url = url
        .map(str::trim)
        .filter(|u| !u.is_empty())
        .map(str::to_string);
    let mut c = CHANNEL.lock().unwrap_or_else(|p| p.into_inner());
    if *c == url {
        return;
    }
    match &url {
        Some(u) if override_ok(u) => {
            tracing::warn!(
                "PC update from {u} (launcher.json update_manifest) instead of the live one"
            )
        }
        Some(u) => tracing::warn!(
            "launcher.json update_manifest {u} ignored: not a trusted non-nEVR update manifest"
        ),
        None => tracing::info!("PC update from the live channel again"),
    }
    *c = url;
}

/// Where the live PC update comes from instead of the live channel, and who says so
/// (`None`: the live one): `ECHOVR_UPDATE_MANIFEST` first, then launcher.json's
/// `update_manifest`; only one on release.echovr.de or files.echovr.de (and never an nEVR
/// channel) counts.
pub fn channel_override() -> Option<(String, &'static str)> {
    if let Ok(o) = std::env::var(MANIFEST_OVERRIDE) {
        // Asked for every frame: said once.
        static SAID: std::sync::Once = std::sync::Once::new();
        let ok = override_ok(&o);
        SAID.call_once(|| {
            if ok {
                tracing::warn!("PC update from {o} ({MANIFEST_OVERRIDE}) instead of the live one");
            } else {
                tracing::warn!(
                    "{MANIFEST_OVERRIDE} ignored: not a trusted non-nEVR update manifest"
                );
            }
        });
        if ok {
            return Some((o, MANIFEST_OVERRIDE));
        }
    }
    let c = CHANNEL.lock().unwrap_or_else(|p| p.into_inner()).clone();
    pick_channel(None, c.as_deref())
}

/// Pure: the channel from the environment variable's value (`env`), else from
/// launcher.json's (`config`), each only when it is a staging manifest we take.
fn pick_channel(env: Option<&str>, config: Option<&str>) -> Option<(String, &'static str)> {
    env.filter(|u| override_ok(u))
        .map(|u| (u.to_string(), MANIFEST_OVERRIDE))
        .or_else(|| {
            config
                .filter(|u| override_ok(u))
                .map(|u| (u.to_string(), "launcher.json"))
        })
}

/// `url`, or for the live PC update the channel [`channel_override`] names.
/// A retired `updates-nevr` URL and the old live update are redirected to it.
pub fn manifest_for(url: &str) -> String {
    let lower = url.to_ascii_lowercase();
    let moved = if RETIRED_NEVR_PREFIXES.iter().any(|p| lower.starts_with(p)) {
        Some(PC_MANIFEST_URL.to_string())
    } else {
        url.strip_prefix(FILES_UPDATES)
            .map(|rest| format!("{RELEASE_UPDATES}{rest}"))
    };
    let url = match moved.as_deref().unwrap_or(url) {
        OLD_MANIFEST_URL => PC_MANIFEST_URL,
        other => other,
    };
    if url == PC_MANIFEST_URL {
        if let Some((o, _)) = channel_override() {
            return o;
        }
    }
    url.to_string()
}

/// A staging manifest: `https://{release,files}.echovr.de/updates-*/update.manifest`,
/// never an `updates-nevr` channel.
fn override_ok(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    (url.starts_with("https://release.echovr.de/updates-")
        || url.starts_with("https://files.echovr.de/updates-"))
        && url.ends_with("/update.manifest")
        && !lower.contains("/updates-nevr")
}

/// Pure: whether a manifest path names an nEVR file that this launcher refuses to install.
pub fn is_nevr_manifest_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    let name = file_name(&lower);
    name == "nevr-runtime.dll"
        || name == "bugsplat64.nevr.dll"
        || lower.starts_with("nevr-root/")
        || lower.contains("/nevr-root/")
}

/// A failure worth its own dialog title.
#[derive(Debug, thiserror::Error)]
pub enum UpdateError {
    #[error(
        "The downloaded file {0} does not match the expected SHA-256 checksum.\nUpdate aborted."
    )]
    HashMismatch(String),
    #[error("Couldn't replace {path}. Please close Echo VR before updating.\n\n{source}")]
    FileInUse {
        path: String,
        source: std::io::Error,
    },
}

impl UpdateError {
    pub fn title(&self) -> String {
        match self {
            UpdateError::HashMismatch(p) => format!("A download came out damaged: {p}"),
            UpdateError::FileInUse { .. } => "Please close Echo VR first".into(),
        }
    }
}

/// Dialog title for any error returned by [`apply`].
pub fn error_title(e: &anyhow::Error) -> String {
    match e.downcast_ref::<UpdateError>() {
        Some(u) => u.title(),
        None => "Couldn't update".into(),
    }
}

/// Windows reports a locked file as a sharing violation (32) or lock violation (33);
/// everything else is a genuine I/O problem.
pub(crate) fn is_locked(e: &std::io::Error) -> bool {
    matches!(e.raw_os_error(), Some(32) | Some(33))
        || e.kind() == std::io::ErrorKind::PermissionDenied
}

/// Applies the update at `manifest_url` to `bin_path`.
pub fn apply(
    manifest_url: &str,
    bin_path: &Path,
    cancel: &AtomicBool,
    status: &mut dyn FnMut(String),
) -> Result<()> {
    apply_keeping(manifest_url, bin_path, None, cancel, status)
}

/// What an update put aside in its `previous` folder ([`apply_keeping`]), to go back.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Previous {
    /// The sha256 of the update manifest (with the channel's overlays) it brought: going
    /// back holds that one ([`crate::core::updates`] doesn't offer it again).
    pub manifest_sha256: String,
    /// When (RFC 3339).
    pub at: Option<String>,
    /// Files it replaced or deleted: kept under `files/`.
    pub replaced: Vec<String>,
    /// Files it added that weren't there: deleted again.
    pub added: Vec<String>,
}

pub const PREVIOUS_RECORD: &str = "previous.json";
const PREVIOUS_FILES: &str = "files";

impl Previous {
    pub fn read(dir: &Path) -> Option<Previous> {
        let t = std::fs::read_to_string(dir.join(PREVIOUS_RECORD)).ok()?;
        serde_json::from_str(&t).ok()
    }
}

/// [`apply`], keeping what it replaces or deletes in `previous` (one update back,
/// written only when the update changes a file) so that [`go_back`] can put it back.
pub fn apply_keeping(
    manifest_url: &str,
    bin_path: &Path,
    previous: Option<&Path>,
    cancel: &AtomicBool,
    status: &mut dyn FnMut(String),
) -> Result<()> {
    tracing::info!("UpdateService: downloading manifest {manifest_url}");
    let (manifest, text) = fetch_manifest(manifest_url)?;
    apply_manifest(&manifest, &text, bin_path, previous, cancel, status)
}

/// [`apply_keeping`] for a manifest at hand (`text`: what it was built from, recorded as
/// the update's checksum): an earlier version from release.echovr.de's history too
/// ([`super::launcher::history`]), whose files come by their checksums.
pub fn apply_manifest(
    manifest: &Manifest,
    text: &str,
    bin_path: &Path,
    previous: Option<&Path>,
    cancel: &AtomicBool,
    status: &mut dyn FnMut(String),
) -> Result<()> {
    let dels: Vec<_> = manifest.dels().collect();
    let adds: Vec<_> = manifest.adds().collect();

    // Never allow any update manifest to install nEVR runtime files.
    if let Some(bad) = adds.iter().find(|e| is_nevr_manifest_path(&e.path)) {
        return Err(anyhow!(
            "This update includes {}, which is part of nEVR and is no longer allowed. Nothing was changed.",
            bad.path
        ));
    }

    let total = dels.len() + adds.len();
    let mut current = 0;

    // Download and verify all adds before changing anything on disk, so a failed download
    // or a refused nEVR binary leaves the game untouched.
    let mut staged: Vec<(String, std::path::PathBuf, std::path::PathBuf)> = Vec::new();
    let fetched = (|| -> Result<()> {
        for (idx, e) in adds.iter().enumerate() {
            if cancel.load(Ordering::Relaxed) {
                return Err(Cancelled.into());
            }
            current += 1;
            status(format!("Updating {current}/{total}: {}...", e.path));
            let target = bin_path.join(&e.path);
            let sha = e.sha256.as_deref().unwrap_or_default();
            if target.exists() && sha256_matches(&target, sha) {
                tracing::info!("UpdateService: skipping {} (already up to date)", e.path);
                continue;
            }
            std::fs::create_dir_all(bin_path)
                .with_context(|| format!("create {}", bin_path.display()))?;
            let file = bin_path.join(format!(".{idx}-{}.download", file_name(&e.path)));
            let url = manifest.url_for(e);
            tracing::info!("UpdateService: downloading {}", redact(&url));
            let got = http::download_checked(&url, sha, &file, Some(cancel)).and_then(|()| {
                if sha256_matches(&file, sha) {
                    Ok(())
                } else {
                    Err(UpdateError::HashMismatch(e.path.clone()).into())
                }
            });
            if got.is_err() {
                let _ = std::fs::remove_file(&file);
            }
            got?;
            // Inspect downloaded DLLs and refuse any nEVR binary.
            if e.path.to_ascii_lowercase().ends_with(".dll") {
                if let Ok(bytes) = std::fs::read(&file) {
                    if mods::is_nevr_binary(&bytes) {
                        let _ = std::fs::remove_file(&file);
                        return Err(anyhow!(
                            "This update includes nEVR ({}), which this launcher no longer allows. Nothing was changed.",
                            e.path
                        ));
                    }
                }
            }
            staged.push((e.path.clone(), target, file));
        }
        Ok(())
    })();

    if let Err(e) = fetched {
        for (_, _, file) in &staged {
            let _ = std::fs::remove_file(file);
        }
        return Err(e);
    }

    let mut kept = previous.map(|dir| Keeping {
        new: dir.with_extension("new"),
        record: Previous {
            manifest_sha256: sha256_hex(text.as_bytes()),
            at: time::OffsetDateTime::now_utc()
                .format(&time::format_description::well_known::Rfc3339)
                .ok(),
            ..Previous::default()
        },
        dir: dir.to_path_buf(),
    });
    if let Some(k) = &kept {
        let _ = std::fs::remove_dir_all(&k.new);
    }

    let result = (|| -> Result<()> {
        for e in &dels {
            if cancel.load(Ordering::Relaxed) {
                return Err(Cancelled.into());
            }
            current += 1;
            status(format!(
                "Updating {current}/{total}: deleting {}...",
                e.path
            ));
            let target = bin_path.join(&e.path);
            let gone = match &mut kept {
                Some(k) if target.exists() => k.put_aside(&e.path, &target),
                _ => std::fs::remove_file(&target),
            };
            match gone {
                Ok(()) => tracing::info!("UpdateService: deleted {}", e.path),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) if is_locked(&err) => {
                    return Err(UpdateError::FileInUse {
                        path: e.path.clone(),
                        source: err,
                    }
                    .into())
                }
                Err(err) => {
                    return Err(anyhow!(err).context(format!("delete {}", target.display())))
                }
            }
        }

        let mut left = staged.into_iter();
        while let Some((path, target, file)) = left.next() {
            let parent = target.parent().unwrap_or(bin_path);
            if let Err(err) = std::fs::create_dir_all(parent)
                .with_context(|| format!("create {}", parent.display()))
            {
                let _ = std::fs::remove_file(&file);
                for (_, _, file) in left {
                    let _ = std::fs::remove_file(file);
                }
                return Err(err);
            }
            let locked = |err: std::io::Error| -> anyhow::Error {
                if is_locked(&err) {
                    UpdateError::FileInUse {
                        path: path.clone(),
                        source: err,
                    }
                    .into()
                } else {
                    anyhow!(err).context(format!("replace {}", target.display()))
                }
            };
            let placed = match &mut kept {
                Some(k) if target.exists() => {
                    k.put_aside(&path, &target).map_err(locked).and_then(|()| {
                        std::fs::rename(&file, &target).map_err(|err| {
                            k.take_back(&path, &target);
                            locked(err)
                        })
                    })
                }
                Some(k) => std::fs::rename(&file, &target)
                    .map_err(locked)
                    .map(|()| k.record.added.push(path.clone())),
                None => std::fs::rename(&file, &target).map_err(locked),
            };
            if let Err(err) = placed {
                let _ = std::fs::remove_file(&file);
                for (_, _, file) in left {
                    let _ = std::fs::remove_file(file);
                }
                return Err(err);
            }
            tracing::info!("UpdateService: placed {path}");
        }
        Ok(())
    })();

    if let Some(k) = kept {
        if !k.record.replaced.is_empty() || !k.record.added.is_empty() {
            if let Err(e) = k.finish() {
                tracing::warn!("UpdateService: couldn't keep the previous files: {e:#}");
            }
        } else {
            let _ = std::fs::remove_dir_all(&k.new);
        }
    }
    result?;
    mods::note_shipped(bin_path, adds.iter().copied());
    tracing::info!("UpdateService: update complete");
    Ok(())
}

/// The files an update puts aside while it runs ([`apply_keeping`]).
struct Keeping {
    dir: std::path::PathBuf,
    new: std::path::PathBuf,
    record: Previous,
}

impl Keeping {
    fn kept(&self, path: &str) -> std::path::PathBuf {
        self.new.join(PREVIOUS_FILES).join(path)
    }

    /// Moves `target` (manifest path `path`) aside.
    fn put_aside(&mut self, path: &str, target: &Path) -> std::io::Result<()> {
        let to = self.kept(path);
        if let Some(dir) = to.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::rename(target, &to).or_else(|e| {
            // Another drive (a game folder linked elsewhere): a copy, then the delete.
            if is_locked(&e) {
                return Err(e);
            }
            std::fs::copy(target, &to)?;
            std::fs::remove_file(target)
        })?;
        self.record.replaced.push(path.to_string());
        Ok(())
    }

    fn take_back(&mut self, path: &str, target: &Path) {
        if std::fs::rename(self.kept(path), target).is_ok() {
            self.record.replaced.retain(|p| p != path);
        }
    }

    /// Replaces the last update's folder with this one's.
    fn finish(self) -> Result<()> {
        write_json(&self.new.join(PREVIOUS_RECORD), &self.record)?;
        let _ = std::fs::remove_dir_all(&self.dir);
        std::fs::rename(&self.new, &self.dir)
            .with_context(|| format!("rename to {}", self.dir.display()))
    }
}

fn write_json(path: &Path, value: &impl serde::Serialize) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, serde_json::to_vec_pretty(value)?)
        .with_context(|| format!("write {}", path.display()))
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(bytes))
}

/// Puts back what the last update kept in `previous` ([`apply_keeping`]) into `bin_path`:
/// the files it replaced or deleted, and deletes the ones it added. Refuses to restore
/// nEVR binaries. The folder is gone afterwards. Returns its record.
pub fn go_back(previous: &Path, bin_path: &Path) -> Result<Previous> {
    let record = Previous::read(previous)
        .ok_or_else(|| anyhow!("There is no earlier update to go back to."))?;
    let files = previous.join(PREVIOUS_FILES);
    for p in &record.replaced {
        if is_nevr_manifest_path(p)
            || std::fs::read(files.join(p))
                .ok()
                .is_some_and(|b| mods::is_nevr_binary(&b))
        {
            return Err(anyhow!(
                "Undo would restore nEVR ({p}), which this launcher no longer allows. Nothing was changed."
            ));
        }
    }
    // Everything first checked, so a running game stops it before anything moved.
    for p in record.replaced.iter().chain(&record.added) {
        let target = bin_path.join(p);
        if target.exists() {
            if let Err(err) = std::fs::OpenOptions::new().write(true).open(&target) {
                if is_locked(&err) {
                    return Err(UpdateError::FileInUse {
                        path: p.clone(),
                        source: err,
                    }
                    .into());
                }
            }
        }
    }
    for p in &record.added {
        let target = bin_path.join(p);
        match std::fs::remove_file(&target) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                return Err(anyhow!(e).context(format!("delete {p}")))
            }
            _ => {}
        }
        if let Some(dir) = target.parent().filter(|d| *d != bin_path) {
            let _ = std::fs::remove_dir(dir);
        }
    }
    for p in &record.replaced {
        let target = bin_path.join(p);
        if let Some(dir) = target.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let from = files.join(p);
        std::fs::rename(&from, &target)
            .or_else(|_| std::fs::copy(&from, &target).map(|_| ()))
            .with_context(|| format!("put back {p}"))?;
    }
    let _ = std::fs::remove_dir_all(previous);
    // The plugins put back aren't the ones the update noted.
    mods::forget_shipped(bin_path);
    tracing::info!(
        "UpdateService: went back ({} files put back, {} removed)",
        record.replaced.len(),
        record.added.len()
    );
    Ok(record)
}

fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A server for `files` (path, body); anything else is a 404.
    fn serve(files: Vec<(&'static str, &'static str)>) -> String {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let base = format!("http://{}", server.server_addr());
        std::thread::spawn(move || {
            for req in server.incoming_requests() {
                let resp = match files.iter().find(|(p, _)| req.url() == format!("/{p}")) {
                    Some((_, body)) => tiny_http::Response::from_string(*body),
                    None => tiny_http::Response::from_string("").with_status_code(404),
                };
                let _ = req.respond(resp);
            }
        });
        base
    }

    fn sha(body: &str) -> String {
        sha256_hex(body.as_bytes())
    }

    #[test]
    fn an_update_places_all_files_or_nothing() {
        let (a, b) = ("new a", "new b");
        let base = serve(vec![("a.dll", a), ("plugins/b.dll", b)]);
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        let previous = dir.path().join("previous-update");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("a.dll"), "old a").unwrap();
        let apply = |text: &str| {
            let m = Manifest::parse(text, &format!("{base}/update.manifest")).unwrap();
            apply_manifest(
                &m,
                text,
                &bin,
                Some(&previous),
                &AtomicBool::new(false),
                &mut |_| {},
            )
        };
        // A file that can't be had: nothing changed, nothing left staged.
        let broken = format!(
            "add a.dll {}\nadd plugins/b.dll {}\nadd Gone.dll {}\n",
            sha(a),
            sha(b),
            sha("gone")
        );
        assert!(apply(&broken).is_err());
        assert_eq!(std::fs::read_to_string(bin.join("a.dll")).unwrap(), "old a");
        assert_eq!(std::fs::read_dir(&bin).unwrap().count(), 1);
        // Both, and going back puts the old file back and deletes the added one.
        let whole = format!("add a.dll {}\nadd plugins/b.dll {}\n", sha(a), sha(b));
        apply(&whole).unwrap();
        assert_eq!(std::fs::read_to_string(bin.join("a.dll")).unwrap(), a);
        assert_eq!(
            std::fs::read_to_string(bin.join("plugins/b.dll")).unwrap(),
            b
        );
        go_back(&previous, &bin).unwrap();
        assert_eq!(std::fs::read_to_string(bin.join("a.dll")).unwrap(), "old a");
        assert!(!bin.join("plugins/b.dll").exists());
    }

    #[test]
    fn refuses_nevr_files_in_updates_and_undo() {
        let nevr_dll = "MZ [NEVR.BOOT] NEVR-BUILD 6.0.0 abcdef0";
        let base = serve(vec![
            ("BugSplat64.dll", nevr_dll),
            ("nevr-runtime.dll", "runtime"),
            ("clean.dll", "clean"),
        ]);
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        let previous = dir.path().join("previous-update");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("BugSplat64.dll"), "echoloader").unwrap();

        let apply = |text: &str| {
            let m = Manifest::parse(text, &format!("{base}/update.manifest")).unwrap();
            apply_manifest(
                &m,
                text,
                &bin,
                Some(&previous),
                &AtomicBool::new(false),
                &mut |_| {},
            )
        };
        // Refuses nevr-runtime.dll before downloading anything.
        let text = format!("add nevr-runtime.dll {}\n", sha("runtime"));
        assert!(apply(&text).is_err());
        // Refuses BugSplat64.dll carrying nEVR bytes without placing other files.
        let text = format!(
            "add clean.dll {}\nadd BugSplat64.dll {}\n",
            sha("clean"),
            sha(nevr_dll)
        );
        assert!(apply(&text).is_err());
        assert!(!bin.join("clean.dll").exists());
        assert_eq!(
            std::fs::read_to_string(bin.join("BugSplat64.dll")).unwrap(),
            "echoloader"
        );
        // Undo also refuses to restore a kept nEVR DLL.
        let kept_files = previous.join(PREVIOUS_FILES);
        std::fs::create_dir_all(&kept_files).unwrap();
        std::fs::write(kept_files.join("BugSplat64.dll"), nevr_dll).unwrap();
        write_json(
            &previous.join(PREVIOUS_RECORD),
            &Previous {
                manifest_sha256: "abc".into(),
                replaced: vec!["BugSplat64.dll".into()],
                ..Previous::default()
            },
        )
        .unwrap();
        assert!(go_back(&previous, &bin).is_err());
        assert_eq!(
            std::fs::read_to_string(bin.join("BugSplat64.dll")).unwrap(),
            "echoloader"
        );
    }

    #[test]
    fn going_back_puts_back_what_an_update_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        let previous = dir.path().join("_local/previous-update");
        std::fs::create_dir_all(mods::plugins_in(&bin)).unwrap();
        std::fs::write(bin.join("LibOVRRT64_1.dll"), "old runtime").unwrap();
        std::fs::write(bin.join("plugins/Gone.dll"), "deleted by the update").unwrap();
        let mut k = Keeping {
            dir: previous.clone(),
            new: previous.with_extension("new"),
            record: Previous {
                manifest_sha256: "abc".into(),
                ..Previous::default()
            },
        };
        k.put_aside("LibOVRRT64_1.dll", &bin.join("LibOVRRT64_1.dll"))
            .unwrap();
        std::fs::write(bin.join("LibOVRRT64_1.dll"), "new runtime").unwrap();
        k.put_aside("plugins/Gone.dll", &bin.join("plugins/Gone.dll"))
            .unwrap();
        std::fs::write(bin.join("plugins/New.dll"), "new").unwrap();
        k.record.added.push("plugins/New.dll".into());
        k.finish().unwrap();
        assert!(!previous.with_extension("new").exists());
        assert_eq!(Previous::read(&previous).unwrap().replaced.len(), 2);

        let r = go_back(&previous, &bin).unwrap();
        assert_eq!(r.manifest_sha256, "abc");
        assert_eq!(
            std::fs::read_to_string(bin.join("LibOVRRT64_1.dll")).unwrap(),
            "old runtime"
        );
        assert_eq!(
            std::fs::read_to_string(bin.join("plugins/Gone.dll")).unwrap(),
            "deleted by the update"
        );
        assert!(!bin.join("plugins/New.dll").exists());
        assert!(!previous.exists());
        assert!(go_back(&previous, &bin).is_err());
    }

    #[test]
    fn a_new_update_replaces_what_the_last_one_kept() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        let previous = dir.path().join("previous-update");
        std::fs::create_dir_all(&bin).unwrap();
        for (body, sha) in [("one", "1"), ("two", "2")] {
            std::fs::write(bin.join("a.dll"), body).unwrap();
            let mut k = Keeping {
                dir: previous.clone(),
                new: previous.with_extension("new"),
                record: Previous {
                    manifest_sha256: sha.into(),
                    ..Previous::default()
                },
            };
            k.put_aside("a.dll", &bin.join("a.dll")).unwrap();
            std::fs::write(bin.join("a.dll"), "next").unwrap();
            k.finish().unwrap();
        }
        assert_eq!(Previous::read(&previous).unwrap().manifest_sha256, "2");
        go_back(&previous, &bin).unwrap();
        assert_eq!(std::fs::read_to_string(bin.join("a.dll")).unwrap(), "two");
    }

    #[test]
    fn redirects_retired_nevr_channels_and_reads_files_echovr_from_mirror() {
        for old in [
            "https://release.echovr.de/updates-nevr/update.manifest",
            "https://files.echovr.de/updates-nevr/update.manifest",
            "https://release.echovr.de/updates-nevr-beta/update.manifest",
            "https://files.echovr.de/updates/update.manifest",
            "https://release.echovr.de/updates/update.manifest",
        ] {
            assert_eq!(manifest_for(old), PC_MANIFEST_URL);
        }
        assert!(!PC_MANIFEST_URL.contains("nevr"));
        assert_eq!(
            manifest_for("https://release.echovr.de/halloween2017.zip.manifest"),
            "https://release.echovr.de/halloween2017.zip.manifest"
        );
    }

    #[test]
    fn picks_the_update_channel_and_rejects_nevr_overrides() {
        let test = "https://release.echovr.de/updates-test/update.manifest";
        let other = "https://files.echovr.de/updates-staging/update.manifest";
        assert_eq!(pick_channel(None, None), None);
        assert_eq!(
            pick_channel(None, Some(test)),
            Some((test.into(), "launcher.json"))
        );
        assert_eq!(
            pick_channel(Some(other), Some(test)),
            Some((other.into(), MANIFEST_OVERRIDE))
        );
        assert_eq!(
            pick_channel(
                Some("https://release.echovr.de/updates-nevr/update.manifest"),
                Some(test)
            ),
            Some((test.into(), "launcher.json"))
        );
        assert_eq!(
            pick_channel(
                Some("https://evil.example/updates-x/update.manifest"),
                Some(test)
            ),
            Some((test.into(), "launcher.json"))
        );
        assert_eq!(
            pick_channel(None, Some("https://release.echovr.de/pc.zip.manifest")),
            None
        );
    }

    #[test]
    fn channel_overlays_replace_main_only_where_they_have_a_replacement() {
        let sha = |c: char| c.to_string().repeat(64);
        let main = format!(
            "add LibOVRRT64_1.dll {}\nadd plugins/NvrAssetPatches.dll {}\ndel old.dll\n",
            sha('a'),
            sha('b')
        );
        let (m, text) = with_overlays(PC_MANIFEST_URL, &main, &[]).unwrap();
        assert_eq!(text, main);
        assert!(m.entries.iter().all(|e| e.base.is_none()));
        let beta = format!(
            "add libovrrt64_1.dll {}\nadd new.dll {}\n",
            sha('c'),
            sha('d')
        );
        let (m, text) =
            with_overlays(PC_MANIFEST_URL, &main, &[(BETA_OVERLAY, beta.clone())]).unwrap();
        let by = |p: &str| m.entries.iter().find(|e| e.path == p).unwrap();
        assert_eq!(m.entries.len(), 4);
        assert!(!m.entries.iter().any(|e| e.path == "LibOVRRT64_1.dll"));
        assert_eq!(by("libovrrt64_1.dll").sha256, Some(sha('c')));
        assert_eq!(
            m.url_for(by("libovrrt64_1.dll")),
            "https://release.echovr.de/updates-beta/libovrrt64_1.dll"
        );
        assert_eq!(
            m.url_for(by("plugins/NvrAssetPatches.dll")),
            "https://release.echovr.de/updates-evr/plugins/NvrAssetPatches.dll"
        );
        assert!(text.starts_with(&main) && text.contains(BETA_OVERLAY));
        let alpha = format!("add new.dll {}\n", sha('e'));
        let (m, _) = with_overlays(
            PC_MANIFEST_URL,
            &main,
            &[(BETA_OVERLAY, beta), (ALPHA_OVERLAY, alpha)],
        )
        .unwrap();
        let new = m.entries.iter().find(|e| e.path == "new.dll").unwrap();
        assert_eq!(new.sha256, Some(sha('e')));
        assert_eq!(
            m.url_for(new),
            "https://release.echovr.de/updates-alpha/new.dll"
        );
        assert_eq!(overlays(Channel::Main), &[] as &[&str]);
        assert_eq!(overlays(Channel::Beta), &[BETA_OVERLAY]);
        assert_eq!(overlays(Channel::Alpha), &[BETA_OVERLAY, ALPHA_OVERLAY]);
        assert_eq!(
            with_dev(overlays(Channel::Main), Some(dev_overlay("test1"))),
            ["https://release.echovr.de/updates-test1/update.manifest"]
        );
        assert_eq!(with_dev(overlays(Channel::Beta), None), [BETA_OVERLAY]);
        assert!(override_ok(&dev_overlay("test1")));
    }

    #[test]
    fn staging_manifests_on_our_hosts_only_and_never_nevr() {
        assert!(override_ok(
            "https://release.echovr.de/updates-staging/update.manifest"
        ));
        assert!(override_ok(
            "https://files.echovr.de/updates-staging/update.manifest"
        ));
        for bad in [
            "https://release.echovr.de/updates/update.manifest",
            "https://release.echovr.de/updates-nevr/update.manifest",
            "https://release.echovr.de/updates-nevr-beta/update.manifest",
            "https://files.echovr.de/updates-nevr/update.manifest",
            "http://release.echovr.de/updates-staging/update.manifest",
            "https://release.echovr.de.evil.example/updates-staging/update.manifest",
            "https://evr.echo.taxi/updates-staging/update.manifest",
            "https://release.echovr.de/updates-staging/other.manifest",
        ] {
            assert!(!override_ok(bad), "{bad}");
        }
    }
}
