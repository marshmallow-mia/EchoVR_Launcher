//! EchoLoader 2 and `_local/config.json` management for both event builds (classic lobbies
//! on EchoRelay) and the live PC build.
//!
//! EchoLoader 2 sits in the game's crash reporter slot (`BugSplat64.dll`, verified against
//! its pinned SHA-256) and loads plugins before game code runs:
//! - Event builds: `echoloader.json` points at `plugins/` (containing EchoRelay's patch,
//!   `NvrGpuRating.dll`, and `NvrMissingTextures.dll` for Halloween 2017).
//! - Live PC build: `echoloader.json` points at `plugins-active/`, which the launcher syncs
//!   from `plugins/` before every start so mods can be enabled, disabled, quarantined, or
//!   run with arguments in `echoloader.local.json` without touching the game's files.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use anyhow::{bail, Context, Result};

use super::mods::{Backend, PluginLine};
use super::store::{InstalledVersion, RelayAccount};
use super::versions::Step;
use crate::core::{download, echoxr, http, paths};

/// The classic lobbies server EchoClassicLobbies uses.
pub const DEFAULT_SERVER: &str = "168.119.2.92:6800";
/// EchoRelay's game files (release v0.8.8): the patch every lobby build loads.
const GAME_FILES_URL: &str =
    "https://github.com/heisthecat31/EchoRelay/releases/download/v0.8.8/EchoRelay-0.8.8-GameFiles.zip";
const GAME_FILES_SHA256: &str = "03e9e585e1dd5b6369fb85cb9b19a98f298d5813a5917eff3bfaf097086cd2ee";
const GAME_FILES: &str = "EchoRelay-0.8.8-GameFiles.zip";
/// The patch itself: one file for every build (the zip has it under each build's name).
pub(crate) const PATCH_SHA256: &str =
    "8a62047d26f25185a5aeafd767544e846169518da8e13f907a372cb56e2e5ccf";
/// EchoLoader 2 (marshmallow-mia's EchoVR_Mod_Loader), on release.echovr.de: the plugin
/// loader, in the crash reporter's place.
const LOADER_URL: &str = "https://release.echovr.de/launcher/event-builds/EchoLoader-2.0.0.dll";
const LOADER_FILE: &str = "EchoLoader-2.0.0.dll";
pub(crate) const LOADER_SHA256: &str =
    "c04b0bbb33d363fb80fa93f8980695b25a9fa4c9e848987c6468cf55c0134ba6";
/// The loader's slot: the crash reporter every build imports.
const SLOT: &str = super::mods::SLOT;
/// NvrMissingTextures (marshmallow-mia's), on release.echovr.de: Halloween 2017's package
/// lacks about 160 textures its first global level loads, and the game crashes on them;
/// the plugin opens a texture the package has in their place.
const TEXTURES_URL: &str =
    "https://release.echovr.de/launcher/event-builds/NvrMissingTextures-1.0.0.dll";
const TEXTURES_FILE: &str = "NvrMissingTextures-1.0.0.dll";
const TEXTURES_SHA256: &str = "362f0406841489dbb50607522d4d0846c1325e9276ac2bf8e0ac09567be69909";
const TEXTURES_DLL: &str = "NvrMissingTextures.dll";
/// NvrGpuRating (marshmallow-mia's), on release.echovr.de: tells the game the GPU's cores
/// and base clock (or AMD's TFLOPS) where Proton can't, so its first start picks the right
/// graphics preset. Every event build rates the GPU that way.
const RATING_URL: &str = "https://release.echovr.de/launcher/mods/NvrGpuRating-1.0.0.dll";
const RATING_FILE: &str = "NvrGpuRating-1.0.0.dll";
const RATING_SHA256: &str = "78c047ea68c363550d8c2c7b802fcd4e025fc9b092e086bf37a733e3d91f1d71";
/// Halloween 2017's lock: the build NvrMissingTextures is for.
const TEXTURES_LOCK: &str = "release4_5";
/// EchoRelay's patch, as a plugin.
pub const PATCH_PLUGIN: &str = "EchoRelay.Patch.dll";
/// The loader's settings, beside it: its log and plugins folders (every DLL there loads).
pub const LOADER_CONFIG: &str = "echoloader.json";
const LOADER_CONFIG_JSON: &str =
    "{\n    \"log_path\": \"plugin_logs\",\n    \"plugins_dir\": \"plugins\"\n}\n";
/// The 2017 builds' own `dbghelp.dll`, as EchoRelay's installer keeps it beside its patch.
const DBGHELP_ORIG: &str = "dbghelp_orig.dll";

/// The relay's limits for an account.
pub const NAME_MAX: usize = 20;
pub const PASSWORD_MAX: usize = 64;

/// The 2017 builds (rad14, `EchoArena.exe`): the patch loads as `dbghelp.dll` there, and
/// they read the older config keys.
pub fn rad14(v: &InstalledVersion) -> bool {
    v.exe_name().eq_ignore_ascii_case("EchoArena.exe")
}

/// The files in `v`'s bin folder that aren't the build's once it is set up (a reinstall
/// leaves them be): the loader in the crash reporter's place and, on the 2017 builds,
/// `dbghelp.dll`.
pub fn not_the_builds(v: &InstalledVersion) -> Vec<&'static str> {
    if rad14(v) {
        vec![SLOT, "dbghelp.dll", DBGHELP_ORIG]
    } else {
        vec![SLOT]
    }
}

/// Whether `v` needs NvrMissingTextures.
fn lacks_textures(v: &InstalledVersion) -> bool {
    v.publisher_lock.as_deref() == Some(TEXTURES_LOCK)
}

/// The plugins an event build `v` gets, by file name.
fn plugin_names(v: &InstalledVersion) -> Vec<(&'static str, &'static str)> {
    let mut p = vec![
        (PATCH_PLUGIN, PATCH_SHA256),
        (super::graphics::PLUGIN, RATING_SHA256),
    ];
    if lacks_textures(v) {
        p.push((TEXTURES_DLL, TEXTURES_SHA256));
    }
    p
}

/// Whether event build `v` is set up: EchoLoader in the slot, its plugins and settings,
/// and none of EchoRelay's own installer's patch left beside the exe.
pub fn in_place(v: &InstalledVersion) -> bool {
    let bin = v.bin_dir();
    download::sha256_matches(&bin.join(SLOT), LOADER_SHA256)
        && plugin_names(v).iter().all(|(name, sha)| {
            download::sha256_matches(&super::mods::plugins_in(&bin).join(name), sha)
        })
        && bin.join(LOADER_CONFIG).is_file()
        && !old_patch_in(&bin, rad14(v))
}

/// Whether EchoRelay's installer's patch is beside the exe in `bin`: as `dbghelp.dll` with
/// the game's kept as `dbghelp_orig.dll` (2017), or as `dbgcore.dll`, a file the 2018 and
/// 2019 builds don't have. (The 2017 builds ship Microsoft's own `dbgcore.dll`: it stays.)
fn old_patch_in(bin: &Path, rad14: bool) -> bool {
    if rad14 {
        bin.join(DBGHELP_ORIG).is_file()
    } else {
        bin.join("dbgcore.dll").is_file()
    }
}

/// Sets event build `v` up for the classic lobbies: EchoLoader 2 in the crash reporter's
/// place, and EchoRelay's patch (and NvrMissingTextures for Halloween 2017) in `plugins/`,
/// each fetched once and checked against its pinned checksum.
pub fn set_up(v: &InstalledVersion, cancel: &AtomicBool, on: &mut dyn FnMut(Step)) -> Result<()> {
    if in_place(v) {
        return Ok(());
    }
    let zip = game_files(cancel)?;
    let patch = read_member(&zip, "bin/win7/dbgcore.dll")?;
    if !download::sha256_reader(&mut patch.as_slice())?.eq_ignore_ascii_case(PATCH_SHA256) {
        bail!("EchoRelay's patch doesn't match its checksum. Please try again.");
    }
    on(Step::Status("Downloading EchoLoader...".into()));
    let loader = std::fs::read(echoxr::fetch_pinned(
        LOADER_URL,
        LOADER_FILE,
        LOADER_SHA256,
        cancel,
        on,
    )?)?;
    on(Step::Status("Downloading NvrGpuRating...".into()));
    let rating = echoxr::fetch_pinned(RATING_URL, RATING_FILE, RATING_SHA256, cancel, on)?;
    let mut plugins = vec![
        (PATCH_PLUGIN, patch),
        (super::graphics::PLUGIN, std::fs::read(rating)?),
    ];
    if lacks_textures(v) {
        on(Step::Status("Downloading NvrMissingTextures...".into()));
        let dll = echoxr::fetch_pinned(TEXTURES_URL, TEXTURES_FILE, TEXTURES_SHA256, cancel, on)?;
        plugins.push((TEXTURES_DLL, std::fs::read(dll)?));
    }
    let bin = v.bin_dir();
    install(&bin, rad14(v), &loader, &plugins)?;
    tracing::info!("EchoLoader and EchoRelay's patch are in {}", bin.display());
    Ok(())
}

/// Writes the loader, its settings and `plugins` into `bin`, taking EchoRelay's
/// installer's patch out first.
fn install(bin: &Path, rad14: bool, loader: &[u8], plugins: &[(&str, Vec<u8>)]) -> Result<()> {
    if !bin.is_dir() {
        bail!("Couldn't find the game's folder {}.", bin.display());
    }
    if old_patch_in(bin, rad14) {
        let result = if rad14 {
            std::fs::rename(bin.join(DBGHELP_ORIG), bin.join("dbghelp.dll"))
        } else {
            std::fs::remove_file(bin.join("dbgcore.dll"))
        };
        result.context(
            "Couldn't take EchoRelay's old patch out. Please close Echo VR and try again.",
        )?;
    }
    let dir = super::mods::plugins_in(bin);
    std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    for (name, dll) in plugins {
        write_atomic(&dir.join(name), dll)?;
    }
    write_atomic(&bin.join(LOADER_CONFIG), LOADER_CONFIG_JSON.as_bytes())?;
    write_atomic(&bin.join(SLOT), loader)
}

/// EchoRelay's game files in the download folder, fetched once and checked.
fn game_files(cancel: &AtomicBool) -> Result<PathBuf> {
    let zip = paths::downloads_dir().join(GAME_FILES);
    if download::sha256_matches(&zip, GAME_FILES_SHA256) {
        return Ok(zip);
    }
    std::fs::create_dir_all(paths::downloads_dir())?;
    http::download_to(GAME_FILES_URL, &zip, Some(cancel))
        .context("Couldn't download EchoRelay's game files from GitHub")?;
    if !download::sha256_matches(&zip, GAME_FILES_SHA256) {
        let _ = std::fs::remove_file(&zip);
        bail!("EchoRelay's game files from GitHub don't match their checksum. Please try again.");
    }
    Ok(zip)
}

fn read_member(zip: &Path, name: &str) -> Result<Vec<u8>> {
    let f = std::fs::File::open(zip).with_context(|| format!("open {}", zip.display()))?;
    let mut archive = zip::ZipArchive::new(f)?;
    let mut entry = archive
        .by_name(name)
        .with_context(|| format!("{name} isn't in EchoRelay's game files"))?;
    let mut bytes = Vec::new();
    entry.read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn write_atomic(dst: &Path, bytes: &[u8]) -> Result<()> {
    let part = dst.with_extension("part");
    std::fs::write(&part, bytes).with_context(|| format!("Couldn't write {}", part.display()))?;
    std::fs::rename(&part, dst).with_context(|| {
        let _ = std::fs::remove_file(&part);
        format!(
            "Couldn't replace {}. Please close Echo VR and try again.",
            dst.display()
        )
    })
}

/// Pure: the game's `_local/config.json` for build `lock` on `server` as `account`: the
/// keys the 2018/2019 builds read, and for the 2017 builds (`rad14`) the older ones too.
pub fn config_json(server: &str, lock: &str, rad14: bool, account: &RelayAccount) -> String {
    let enc = |s: &str| url::form_urlencoded::byte_serialize(s.as_bytes()).collect::<String>();
    let login = format!(
        "ws://{server}/login?auth={}&displayname={}",
        enc(&account.password),
        enc(account.name.trim())
    );
    let ws = |path: &str| serde_json::Value::from(format!("ws://{server}/{path}"));
    let mut c = serde_json::Map::new();
    c.insert(
        "apiservice_host".into(),
        format!("http://{server}/api").into(),
    );
    c.insert("configservice_host".into(), ws("config"));
    c.insert("loginservice_host".into(), login.clone().into());
    c.insert("matchingservice_host".into(), ws("matching"));
    c.insert("transactionservice_host".into(), ws("transaction"));
    c.insert("socialservice_host".into(), ws("social"));
    c.insert("serverdb_host".into(), ws("serverdb"));
    c.insert("publisher_lock".into(), lock.into());
    if rad14 {
        c.insert("login_host".into(), login.into());
        c.insert("matchmaker_host".into(), ws("matching"));
        c.insert("radserverdb_host".into(), ws("serverdb"));
        c.insert("port_retries".into(), 20.into());
    }
    serde_json::to_string_pretty(&serde_json::Value::Object(c)).unwrap_or_default()
}

/// Points event build `v` at `server` as `account`: writes its `_local/config.json`, the
/// archive's own kept once beside it as `config.json.orig`.
pub fn write_config(v: &InstalledVersion, server: &str, account: &RelayAccount) -> Result<()> {
    let Some(lock) = &v.publisher_lock else {
        bail!("{} isn't an event build", v.name);
    };
    let local = Path::new(&v.root).join(paths::ARENA_DIR).join("_local");
    std::fs::create_dir_all(&local).with_context(|| format!("create {}", local.display()))?;
    let config = local.join("config.json");
    let orig = local.join("config.json.orig");
    if config.is_file() && !orig.exists() {
        let _ = std::fs::copy(&config, &orig);
    }
    write_atomic(
        &config,
        config_json(server, lock, rad14(v), account).as_bytes(),
    )
}

/// Pure: whether `server` reads as `host:port` (a name or an IPv4 address, and a port).
pub fn valid_server(server: &str) -> bool {
    let Some((host, port)) = server.trim().rsplit_once(':') else {
        return false;
    };
    let host_ok = !host.is_empty()
        && host.len() <= 253
        && !host.starts_with(['.', '-'])
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-'));
    host_ok && port.parse::<u16>().is_ok_and(|p| p > 0)
}

/// Pure: whether `account` is one the relay takes.
pub fn valid_account(account: &RelayAccount) -> bool {
    let name = account.name.trim();
    !name.is_empty()
        && name.chars().count() <= NAME_MAX
        && !account.password.is_empty()
        && account.password.chars().count() <= PASSWORD_MAX
}

// ---- the live build with EchoLoader 2 ----

/// The live build's lock on an EchoRelay or custom server.
const LIVE_LOCK: &str = "rad15_live";
/// Where EchoLoader 2 loads the live build's active plugins: synced from `plugins/` before
/// every start so individual mods can be switched on/off and quarantined cleanly.
pub const LIVE_PLUGINS: &str = "plugins-active";
/// Old folder name used when EchoRelay swapped over nEVR; cleaned up on setup.
const OLD_RELAY_PLUGINS: &str = "plugins-echorelay";
const LIVE_LOADER_CONFIG_JSON: &str =
    "{\n    \"log_path\": \"plugin_logs\",\n    \"plugins_dir\": \"plugins-active\"\n}\n";
/// Marks JSON files written by the launcher (`config.json`, `echoloader.local.json`) so a
/// player's own files are never overwritten or deleted.
const MARK_KEY: &str = "x-echovr-launcher";
const MARK: &str = "managed";
const LEGACY_MARK: &str = "echorelay";
/// A player's own `_local/config.json`, kept while a custom server config is in its place.
const CONFIG_ASIDE: &str = "config.json.before-custom";
const LEGACY_CONFIG_ASIDE: &str = "config.json.before-echorelay";
/// EchoLoader's local settings, beside `echoloader.json`: the args of the active mods.
pub const LOADER_LOCAL: &str = "echoloader.local.json";

/// Whether the live build `v` has EchoLoader 2 and its `echoloader.json` in place (and
/// `EchoRelay.Patch.dll` in `plugins-active/` when `with_relay_patch` is true).
pub fn live_in_place(v: &InstalledVersion, with_relay_patch: bool) -> bool {
    let bin = v.bin_dir();
    let base = download::sha256_matches(&bin.join(SLOT), LOADER_SHA256)
        && std::fs::read_to_string(bin.join(LOADER_CONFIG))
            .is_ok_and(|t| t == LIVE_LOADER_CONFIG_JSON);
    if !base {
        return false;
    }
    let patch = bin.join(LIVE_PLUGINS).join(PATCH_PLUGIN);
    if with_relay_patch {
        download::sha256_matches(&patch, PATCH_SHA256)
    } else {
        !patch.exists()
    }
}

/// Ensures EchoLoader 2 (`BugSplat64.dll`) and `echoloader.json` (`plugins_dir: "plugins-active"`)
/// are installed for the live build `v`. When `with_relay_patch` is true, also places
/// EchoRelay's patch inside `plugins-active/`; otherwise removes any leftover copy of it.
pub fn ensure_live_loader(
    v: &InstalledVersion,
    with_relay_patch: bool,
    cancel: &AtomicBool,
    on: &mut dyn FnMut(Step),
) -> Result<()> {
    let bin = v.bin_dir();
    let _ = std::fs::remove_dir_all(bin.join(OLD_RELAY_PLUGINS));
    if live_in_place(v, with_relay_patch) {
        return Ok(());
    }
    let patch = if with_relay_patch {
        let zip = game_files(cancel)?;
        let bytes = read_member(&zip, "latest/bin/win10/dbgcore.dll")?;
        if !download::sha256_reader(&mut bytes.as_slice())?.eq_ignore_ascii_case(PATCH_SHA256) {
            bail!("EchoRelay's patch doesn't match its checksum. Please try again.");
        }
        Some(bytes)
    } else {
        None
    };
    let loader = if download::sha256_matches(&bin.join(SLOT), LOADER_SHA256) {
        None
    } else {
        on(Step::Status("Downloading EchoLoader 2...".into()));
        Some(std::fs::read(echoxr::fetch_pinned(
            LOADER_URL,
            LOADER_FILE,
            LOADER_SHA256,
            cancel,
            on,
        )?)?)
    };
    install_live(&bin, loader.as_deref(), patch.as_deref())?;
    tracing::info!(
        "{}: EchoLoader 2 ready in {} (relay_patch={with_relay_patch})",
        v.id,
        bin.display()
    );
    Ok(())
}

/// Writes EchoLoader 2 (when provided), `echoloader.json`, and optional EchoRelay patch into `bin`.
fn install_live(bin: &Path, loader: Option<&[u8]>, patch: Option<&[u8]>) -> Result<()> {
    if !bin.is_dir() {
        bail!("Couldn't find the game's folder {}.", bin.display());
    }
    let dir = bin.join(LIVE_PLUGINS);
    std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    let patch_path = dir.join(PATCH_PLUGIN);
    match patch {
        Some(bytes) => write_atomic(&patch_path, bytes)?,
        None => match std::fs::remove_file(&patch_path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(e).context(
                    "Couldn't remove EchoRelay's patch. Please close Echo VR and try again.",
                )
            }
        },
    }
    write_atomic(&bin.join(LOADER_CONFIG), LIVE_LOADER_CONFIG_JSON.as_bytes())?;
    if let Some(loader) = loader {
        keep_stock_slot(bin);
        write_atomic(&bin.join(SLOT), loader)?;
    }
    Ok(())
}

/// The game's own crash reporter, kept before EchoLoader 2 takes its slot.
const STOCK_COPY: &str = "BugSplat64.dll.stock";

/// Keeps the slot's file as [`STOCK_COPY`] when it is the game's own crash reporter.
fn keep_stock_slot(bin: &Path) {
    let slot = bin.join(SLOT);
    if download::sha256_matches(&slot, super::mods::STOCK_SLOT_SHA256)
        && !download::sha256_matches(&bin.join(STOCK_COPY), super::mods::STOCK_SLOT_SHA256)
    {
        if let Err(e) = std::fs::copy(&slot, bin.join(STOCK_COPY)) {
            tracing::warn!("the game's crash reporter not kept: {e}");
        }
    }
}

/// EVR-Runtime is the game's only mod loader: EchoLoader 2 loads nothing any more. Its
/// `plugins-active/` loses its DLLs (settings files stay), and the game's own crash
/// reporter goes back in the slot when a stock copy was kept (else EchoLoader 2 stays
/// there, with nothing to load).
pub fn retire_live_loader(bin: &Path) -> Result<()> {
    let dir = bin.join(LIVE_PLUGINS);
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for e in entries.flatten() {
            let p = e.path();
            let dll = p.extension().is_some_and(|x| x.eq_ignore_ascii_case("dll"));
            if dll && p.is_file() {
                std::fs::remove_file(&p).with_context(|| {
                    format!("Couldn't take {} out of EchoLoader 2's list. Please close Echo VR and try again.", p.display())
                })?;
            }
        }
    }
    let slot = bin.join(SLOT);
    let stock = bin.join(STOCK_COPY);
    if !download::sha256_matches(&slot, super::mods::STOCK_SLOT_SHA256)
        && download::sha256_matches(&stock, super::mods::STOCK_SLOT_SHA256)
    {
        let bytes = std::fs::read(&stock).context("read the game's crash reporter")?;
        write_atomic(&slot, &bytes).context(
            "Couldn't put the game's crash reporter back. Please close Echo VR and try again.",
        )?;
        tracing::info!(
            "EchoLoader 2 retired: the game's crash reporter is back in {}",
            bin.display()
        );
    }
    Ok(())
}

/// Syncs enabled plugins from `plugins/` into `plugins-active/` (along with matching-stem
/// files such as `.ini` and plugin settings store files), removes disabled/stale plugins
/// from `plugins-active/`, and writes plugin arguments to `echoloader.local.json`.
pub fn sync_live_mods(
    v: &InstalledVersion,
    lines: &[PluginLine],
    keep_relay_patch: bool,
) -> Result<()> {
    let bin = v.bin_dir();
    let from = super::mods::plugins_dir(v);
    let dir = bin.join(LIVE_PLUGINS);
    std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    let stem = |name: &str| {
        Path::new(name)
            .file_stem()
            .map(|s| s.to_string_lossy().to_lowercase())
            .unwrap_or_default()
    };
    let wanted: Vec<&PluginLine> = lines.iter().filter(|l| l.enabled).collect();
    let stems: Vec<String> = wanted.iter().map(|l| stem(&l.file)).collect();
    let files = |d: &Path| -> Vec<(String, PathBuf)> {
        std::fs::read_dir(d)
            .map(|it| {
                it.flatten()
                    .filter(|e| e.path().is_file())
                    .map(|e| (e.file_name().to_string_lossy().into_owned(), e.path()))
                    .collect()
            })
            .unwrap_or_default()
    };
    let copies: Vec<(String, PathBuf)> = files(&from)
        .into_iter()
        .filter(|(name, _)| {
            !name.eq_ignore_ascii_case(PATCH_PLUGIN)
                && (stems.contains(&stem(name)) || super::plugin_settings::is_store_file(name))
        })
        .collect();
    for (name, path) in files(&dir) {
        let keep_patch = keep_relay_patch && name.eq_ignore_ascii_case(PATCH_PLUGIN);
        if !keep_patch && !copies.iter().any(|(n, _)| *n == name) {
            std::fs::remove_file(&path).with_context(|| format!("remove {}", path.display()))?;
        }
    }
    for (name, path) in &copies {
        let bytes = std::fs::read(path).with_context(|| format!("read {}", path.display()))?;
        if name.to_ascii_lowercase().ends_with(".dll") && super::mods::is_nevr_binary(&bytes) {
            tracing::warn!("refusing to mirror nEVR binary {name} into {LIVE_PLUGINS}");
            continue;
        }
        let dst = dir.join(name);
        if std::fs::read(&dst).ok().as_deref() != Some(bytes.as_slice()) {
            write_atomic(&dst, &bytes)?;
        }
    }
    let local = bin.join(LOADER_LOCAL);
    if local.exists() && !ours(&local) {
        tracing::warn!("{} isn't the launcher's: left as it is", local.display());
        return Ok(());
    }
    let mut overrides = serde_json::Map::new();
    for l in wanted.iter().filter(|l| !l.args.is_empty()) {
        let mut o = serde_json::Map::new();
        o.insert("args".into(), serde_json::Value::Object(l.args.clone()));
        overrides.insert(l.file.clone(), serde_json::Value::Object(o));
    }
    if overrides.is_empty() {
        if local.exists() {
            std::fs::remove_file(&local).with_context(|| format!("remove {}", local.display()))?;
        }
        return Ok(());
    }
    let mut root = serde_json::Map::new();
    root.insert(MARK_KEY.into(), MARK.into());
    root.insert("overrides".into(), serde_json::Value::Object(overrides));
    let text = serde_json::to_string_pretty(&serde_json::Value::Object(root))?;
    write_atomic(&local, text.as_bytes())
}

/// Points the live build `v` at EchoRelay `server` as `account`: writes `_local/config.json`
/// (backing up any player-owned `config.json` to `config.json.before-custom`).
pub fn write_live_config(v: &InstalledVersion, server: &str, account: &RelayAccount) -> Result<()> {
    write_custom_config(v, &live_config_json(server, account))
}

/// Points the live build `v` at custom Nakama `backend` via `_local/config.json`
/// (backing up any player-owned `config.json` to `config.json.before-custom`).
pub fn write_nakama_config(v: &InstalledVersion, backend: &Backend) -> Result<()> {
    write_custom_config(v, &nakama_config_json(backend))
}

fn write_custom_config(v: &InstalledVersion, content: &str) -> Result<()> {
    let local = Path::new(&v.root).join(paths::ARENA_DIR).join("_local");
    std::fs::create_dir_all(&local).with_context(|| format!("create {}", local.display()))?;
    let config = local.join("config.json");
    if config.is_file() && !ours(&config) && !local.join(CONFIG_ASIDE).exists() {
        std::fs::rename(&config, local.join(CONFIG_ASIDE))
            .with_context(|| format!("move {} aside", config.display()))?;
    }
    write_atomic(&config, content.as_bytes())
}

/// Pure: the live build's `config.json` on EchoRelay `server` as `account`, marked as ours.
fn live_config_json(server: &str, account: &RelayAccount) -> String {
    let mut c: serde_json::Value =
        serde_json::from_str(&config_json(server, LIVE_LOCK, false, account)).unwrap_or_default();
    if let Some(m) = c.as_object_mut() {
        m.insert(MARK_KEY.into(), MARK.into());
    }
    serde_json::to_string_pretty(&c).unwrap_or_default()
}

/// Pure: `_local/config.json` for a custom Nakama server `backend`, marked as ours.
pub fn nakama_config_json(backend: &Backend) -> String {
    let enc = |s: &str| url::form_urlencoded::byte_serialize(s.as_bytes()).collect::<String>();
    let base_ws = backend.socket_uri.trim_end_matches('/');
    let mut login = base_ws.to_string();
    let mut extra: Vec<String> = Vec::new();
    if !backend.password.is_empty() {
        extra.push(format!("auth={}", enc(&backend.password)));
    }
    if !backend.discord_id.is_empty() {
        extra.push(format!("discordid={}", enc(&backend.discord_id)));
    }
    if !extra.is_empty() {
        let sep = if login.contains('?') { '&' } else { '?' };
        login.push(sep);
        login.push_str(&extra.join("&"));
    }
    let mut c = serde_json::Map::new();
    if !backend.http_uri.is_empty() {
        c.insert("apiservice_host".into(), backend.http_uri.clone().into());
    }
    c.insert("configservice_host".into(), base_ws.into());
    c.insert("loginservice_host".into(), login.into());
    c.insert("matchingservice_host".into(), base_ws.into());
    c.insert("transactionservice_host".into(), base_ws.into());
    c.insert("socialservice_host".into(), base_ws.into());
    c.insert("serverdb_host".into(), base_ws.into());
    c.insert("publisher_lock".into(), LIVE_LOCK.into());
    c.insert(MARK_KEY.into(), MARK.into());
    serde_json::to_string_pretty(&serde_json::Value::Object(c)).unwrap_or_default()
}

/// Whether the JSON file at `path` (`config.json`, `echoloader.local.json`) was written by
/// the launcher.
fn ours(path: &Path) -> bool {
    is_launchers(path)
}

/// Whether the JSON file at `path` carries the launcher's management marker.
pub fn is_launchers(path: &Path) -> bool {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .is_some_and(|c| c[MARK_KEY] == MARK || c[MARK_KEY] == LEGACY_MARK)
}

/// Restores any player-owned `_local/config.json` set aside for a custom server (and removes
/// a launcher-written custom `config.json`). Returns true if anything changed.
pub fn leave_custom_config(v: &InstalledVersion) -> Result<bool> {
    let local = Path::new(&v.root).join(paths::ARENA_DIR).join("_local");
    let mut changed = false;
    let config = local.join("config.json");
    if ours(&config) {
        std::fs::remove_file(&config)?;
        changed = true;
    }
    for aside in [CONFIG_ASIDE, LEGACY_CONFIG_ASIDE] {
        let kept = local.join(aside);
        if kept.is_file() && !config.exists() {
            std::fs::rename(&kept, &config)?;
            changed = true;
        }
    }
    Ok(changed)
}

/// Removes EchoLoader 2 files the launcher placed in `v` (used when uninstalling/cleaning
/// an external install).
pub fn clean_live(v: &InstalledVersion) -> Result<()> {
    let bin = v.bin_dir();
    if std::fs::read_to_string(bin.join(LOADER_CONFIG)).is_ok_and(|t| t == LIVE_LOADER_CONFIG_JSON)
    {
        let _ = std::fs::remove_file(bin.join(LOADER_CONFIG));
    }
    if bin.join(LIVE_PLUGINS).is_dir() {
        let _ = std::fs::remove_dir_all(bin.join(LIVE_PLUGINS));
    }
    if bin.join(OLD_RELAY_PLUGINS).is_dir() {
        let _ = std::fs::remove_dir_all(bin.join(OLD_RELAY_PLUGINS));
    }
    if ours(&bin.join(LOADER_LOCAL)) {
        let _ = std::fs::remove_file(bin.join(LOADER_LOCAL));
    }
    let _ = leave_custom_config(v)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retiring_echoloader_empties_its_list_and_keeps_settings() {
        let t = tempfile::tempdir().unwrap();
        let bin = t.path();
        let active = bin.join(LIVE_PLUGINS);
        std::fs::create_dir_all(&active).unwrap();
        std::fs::write(active.join("NvrAssetPatches.dll"), b"MZ").unwrap();
        std::fs::write(active.join("DiscTrajectory.ini"), b"[x]").unwrap();
        std::fs::write(bin.join(SLOT), b"MZ echoloader").unwrap();
        retire_live_loader(bin).unwrap();
        assert!(!active.join("NvrAssetPatches.dll").exists());
        assert!(active.join("DiscTrajectory.ini").exists());
        // No stock copy kept: EchoLoader 2 stays in the slot (with nothing to load).
        assert_eq!(std::fs::read(bin.join(SLOT)).unwrap(), b"MZ echoloader");
    }

    #[test]
    fn syncs_active_mods_and_args_under_echoloader() {
        let dir = tempfile::tempdir().unwrap();
        let v = InstalledVersion {
            id: "pc-latest".into(),
            root: dir.path().to_string_lossy().into_owned(),
            ..Default::default()
        };
        let bin = v.bin_dir();
        let plugins = super::super::mods::plugins_dir(&v);
        std::fs::create_dir_all(&plugins).unwrap();
        for f in [
            "PowerBoost.dll",
            "PowerBoost.ini",
            "NvrContentOverlay.dll",
            "Off.dll",
            "Off.pdb",
            "combat-settings.cfg",
        ] {
            std::fs::write(plugins.join(f), f).unwrap();
        }
        install_live(&bin, Some(b"loader"), Some(b"patch")).unwrap();
        let active = bin.join(LIVE_PLUGINS);
        std::fs::write(active.join("Stale.dll"), b"old").unwrap();
        let mut args = serde_json::Map::new();
        args.insert("active".into(), "echocombat".into());
        let line = |file: &str, enabled: bool, args: serde_json::Map<String, serde_json::Value>| {
            PluginLine {
                file: file.into(),
                enabled,
                args,
            }
        };
        let lines = vec![
            line("PowerBoost.dll", true, Default::default()),
            line("NvrContentOverlay.dll", true, args),
            line("Off.dll", false, Default::default()),
        ];
        sync_live_mods(&v, &lines, true).unwrap();
        for f in [
            "PowerBoost.dll",
            "PowerBoost.ini",
            "NvrContentOverlay.dll",
            "combat-settings.cfg",
            PATCH_PLUGIN,
        ] {
            assert!(active.join(f).is_file(), "{f} in {LIVE_PLUGINS}");
        }
        assert!(!active.join("Off.dll").exists() && !active.join("Off.pdb").exists());
        assert!(!active.join("Stale.dll").exists());
        let local: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(bin.join(LOADER_LOCAL)).unwrap())
                .unwrap();
        assert_eq!(
            local["overrides"]["NvrContentOverlay.dll"]["args"]["active"],
            "echocombat"
        );
        assert!(local["overrides"].get("PowerBoost.dll").is_none());
        // Next start without EchoRelay patch and only PowerBoost enabled:
        sync_live_mods(&v, &lines[..1], false).unwrap();
        assert!(
            active.join("PowerBoost.ini").is_file() && active.join("combat-settings.cfg").is_file()
        );
        assert!(!active.join("NvrContentOverlay.dll").exists());
        assert!(!active.join(PATCH_PLUGIN).exists());
        assert!(!bin.join(LOADER_LOCAL).exists());
    }

    #[test]
    fn a_players_own_loader_settings_stay() {
        let dir = tempfile::tempdir().unwrap();
        let v = InstalledVersion {
            id: "pc-latest".into(),
            root: dir.path().to_string_lossy().into_owned(),
            ..Default::default()
        };
        let bin = v.bin_dir();
        std::fs::create_dir_all(super::super::mods::plugins_dir(&v)).unwrap();
        std::fs::write(bin.join(LOADER_LOCAL), "{\"overrides\": {}}").unwrap();
        let mut args = serde_json::Map::new();
        args.insert("active".into(), "echocombat".into());
        let lines = vec![PluginLine {
            file: "NvrContentOverlay.dll".into(),
            enabled: true,
            args,
        }];
        sync_live_mods(&v, &lines, false).unwrap();
        assert_eq!(
            std::fs::read_to_string(bin.join(LOADER_LOCAL)).unwrap(),
            "{\"overrides\": {}}"
        );
        clean_live(&v).unwrap();
        assert!(bin.join(LOADER_LOCAL).exists());
    }

    #[test]
    fn custom_config_preserves_and_restores_players_config_json() {
        let dir = tempfile::tempdir().unwrap();
        let v = InstalledVersion {
            id: "pc-latest".into(),
            root: dir.path().to_string_lossy().into_owned(),
            ..Default::default()
        };
        let local = dir.path().join(paths::ARENA_DIR).join("_local");
        std::fs::create_dir_all(&local).unwrap();
        std::fs::write(local.join("config.json"), "{\"mine\": 1}").unwrap();

        write_live_config(&v, "relay.example:777", &account()).unwrap();
        let c: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(local.join("config.json")).unwrap())
                .unwrap();
        assert_eq!(c["publisher_lock"], "rad15_live");
        assert_eq!(c["matchingservice_host"], "ws://relay.example:777/matching");
        assert!(local.join(CONFIG_ASIDE).is_file());

        // Switching back restores player's original config.json.
        assert!(leave_custom_config(&v).unwrap());
        assert_eq!(
            std::fs::read_to_string(local.join("config.json")).unwrap(),
            "{\"mine\": 1}"
        );
        assert!(!leave_custom_config(&v).unwrap());
    }

    #[test]
    fn nakama_config_writes_endpoints() {
        let b = Backend {
            socket_uri: "ws://combat.example:7350/evr".into(),
            http_uri: "http://combat.example:7350".into(),
            server_key: "defaultkey".into(),
            discord_id: "12345".into(),
            password: "pw".into(),
        };
        let c: serde_json::Value = serde_json::from_str(&nakama_config_json(&b)).unwrap();
        assert_eq!(c["apiservice_host"], "http://combat.example:7350");
        assert_eq!(c["serverdb_host"], "ws://combat.example:7350/evr");
        assert_eq!(
            c["loginservice_host"],
            "ws://combat.example:7350/evr?auth=pw&discordid=12345"
        );
        assert_eq!(c[MARK_KEY], MARK);
    }

    fn account() -> RelayAccount {
        RelayAccount {
            name: " Pebbles & Co ".into(),
            password: "p@ss word".into(),
        }
    }

    #[test]
    fn configs_for_the_2019_and_2017_builds() {
        let c: serde_json::Value = serde_json::from_str(&config_json(
            DEFAULT_SERVER,
            "rad15_summer",
            false,
            &account(),
        ))
        .unwrap();
        assert_eq!(c["publisher_lock"], "rad15_summer");
        assert_eq!(
            c["loginservice_host"],
            "ws://168.119.2.92:6800/login?auth=p%40ss+word&displayname=Pebbles+%26+Co"
        );
        assert_eq!(c["apiservice_host"], "http://168.119.2.92:6800/api");
        assert_eq!(c["serverdb_host"], "ws://168.119.2.92:6800/serverdb");
        assert!(
            c.get("login_host").is_none(),
            "only the 2017 builds read those"
        );

        let old: serde_json::Value = serde_json::from_str(&config_json(
            "relay.example:777",
            "release4_5",
            true,
            &account(),
        ))
        .unwrap();
        assert_eq!(old["login_host"], old["loginservice_host"]);
        assert_eq!(old["matchmaker_host"], "ws://relay.example:777/matching");
        assert_eq!(old["radserverdb_host"], "ws://relay.example:777/serverdb");
        assert_eq!(old["port_retries"], 20);
    }

    #[test]
    fn the_loader_takes_the_old_patchs_place() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path();
        let plugins = [(PATCH_PLUGIN, b"patch".to_vec())];
        std::fs::write(bin.join("dbghelp.dll"), b"patch").unwrap();
        std::fs::write(bin.join(DBGHELP_ORIG), b"the game's").unwrap();
        std::fs::write(bin.join("dbgcore.dll"), b"Microsoft's").unwrap();
        std::fs::write(bin.join(SLOT), b"crash reporter").unwrap();
        assert!(old_patch_in(bin, true));
        install(bin, true, b"loader", &plugins).unwrap();
        assert_eq!(
            std::fs::read(bin.join("dbghelp.dll")).unwrap(),
            b"the game's"
        );
        assert!(!bin.join(DBGHELP_ORIG).exists());
        assert_eq!(
            std::fs::read(bin.join("dbgcore.dll")).unwrap(),
            b"Microsoft's"
        );
        assert_eq!(std::fs::read(bin.join(SLOT)).unwrap(), b"loader");
        assert_eq!(
            std::fs::read(super::super::mods::plugins_in(bin).join(PATCH_PLUGIN)).unwrap(),
            b"patch"
        );
        let config: serde_json::Value =
            serde_json::from_slice(&std::fs::read(bin.join(LOADER_CONFIG)).unwrap()).unwrap();
        assert_eq!(config["plugins_dir"], "plugins");

        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path();
        std::fs::write(bin.join("dbgcore.dll"), b"patch").unwrap();
        install(bin, false, b"loader", &plugins).unwrap();
        assert!(!bin.join("dbgcore.dll").exists());
        assert!(!old_patch_in(bin, false));
        assert!(install(&bin.join("missing"), false, b"x", &plugins).is_err());
    }

    #[test]
    fn servers_and_accounts() {
        assert!(valid_server(DEFAULT_SERVER));
        assert!(valid_server("relay.echo.example:777"));
        for bad in [
            "",
            "host",
            "host:",
            ":777",
            "host:0",
            "host:99999",
            "a b:1",
            "-x:1",
        ] {
            assert!(!valid_server(bad), "{bad}");
        }
        assert!(valid_account(&account()));
        let long = RelayAccount {
            name: "x".repeat(21),
            password: "p".into(),
        };
        assert!(!valid_account(&long));
    }
}
