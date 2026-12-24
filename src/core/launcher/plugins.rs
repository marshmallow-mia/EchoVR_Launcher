//! Launcher plugins: apps inside the launcher, each with its own tab in the rail's lower
//! section. A plugin is a folder `plugins/<id>/` in the launcher's data folder holding its
//! `plugin.json` (its page, see [`super::plugin_page`]) and its settings. They come from
//! the plugins catalogue (`https://release.echovr.de/launcher/plugins.json`), pinned by
//! checksum like mods, or are put there by hand while writing one.
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::plugin_page::{self, PluginPage};
use super::plugin_permissions::Permissions;
use super::plugin_settings::{self, FileFormat, Store};
use super::store::LauncherState;
use super::{catalog, relay};
use crate::core::{download, paths};

pub const CATALOG_URL: &str = "https://release.echovr.de/launcher/plugins.json";
/// The signed catalogue (`.sig` beside it) launchers since 0.12.4 read first; launchers
/// before read only [`CATALOG_URL`].
pub const CATALOG_V2_URL: &str = "https://release.echovr.de/launcher/plugins.v2.json";
/// The signed catalogue launchers from 0.14 on read first: it lists plugins that need them
/// (Rust Server Host), which 0.13 would offer from [`CATALOG_V2_URL`] and couldn't run.
pub const CATALOG_V3_URL: &str = "https://release.echovr.de/launcher/plugins.v3.json";

/// The Server host plugin up to 0.13: it ran nEVR's game servers.
const OLD_SERVER_HOST: &str = "server-host";
/// What a player who has it is told.
pub const OLD_SERVER_HOST_GONE: &str = "The old Server host ran its servers with nEVR, which the launcher no longer uses. Get Rust Server Host from the plugin library: it starts with your ports, regions and guilds. You can remove the old one.";
/// A plugin's description in its folder.
pub const DESCRIPTION: &str = "plugin.json";
/// Where a plugin's settings are kept when its description doesn't say.
pub const SETTINGS_FILE: &str = "settings.json";
/// What the launcher notes about a plugin it installed.
const INSTALLED: &str = ".installed.json";
/// A first-party plugin's signature of its files ([`crate::core::signing`]).
pub const SIGNATURE: &str = "plugin.sig";

/// The folder plugins are in.
pub fn dir() -> PathBuf {
    paths::data_dir().join("plugins")
}

/// An installed plugin.
#[derive(Debug, Clone, Default)]
pub struct Installed {
    pub page: Arc<PluginPage>,
    pub dir: PathBuf,
    /// Its catalogue version, if the launcher installed it (else it was put there by hand).
    pub from_catalog: Option<String>,
    /// What its description got wrong (left out).
    pub warnings: Vec<String>,
    /// Whether its files are the ones the launcher installed.
    pub trust: Trust,
    /// Its files are signed by a first-party key, as they are now.
    pub first_party: bool,
    /// What it can do ([`Permissions::of`] its description).
    pub needs: Permissions,
}

impl Installed {
    /// Whether it may keep EchoXR's settings beside the game: only as installed from a
    /// catalogue, or signed (debug builds: any, for writing one).
    pub fn may_keep_echoxr(&self) -> bool {
        self.first_party || self.trust.may_keep_echoxr()
    }

    /// Whether it may use the launcher's services (`permissions.services`): only a
    /// first-party plugin, its files as signed (debug builds: any).
    pub fn may_use_services(&self) -> bool {
        self.first_party || cfg!(debug_assertions)
    }
}

/// Pure: whether the player allowed plugin `p` all it can do now. One the launcher
/// installed from the catalogue before it asked (no grant kept, its files unchanged) has
/// what it had.
pub fn allowed(state: &LauncherState, p: &Installed) -> bool {
    match state.plugin_grants.get(&p.page.id) {
        Some(g) => p.needs.missing(g).is_empty(),
        None => p.needs.is_empty() || (p.from_catalog.is_some() && p.trust == Trust::Catalog),
    }
}

/// Pure: what plugin `p` can do that the player hasn't allowed yet.
pub fn not_allowed(state: &LauncherState, p: &Installed) -> Permissions {
    if allowed(state, p) {
        return Permissions::default();
    }
    p.needs.missing(
        &state
            .plugin_grants
            .get(&p.page.id)
            .cloned()
            .unwrap_or_default(),
    )
}

/// Whether the files of plugin `page` in `folder` are the ones its `plugin.sig` vouches
/// for, signed by one of `keys`: every one of its own files as signed, none missing (the
/// player's settings and presets aside).
pub fn signed_by(folder: &Path, page: &PluginPage, keys: &[[u8; 32]]) -> bool {
    let Ok(text) = std::fs::read_to_string(folder.join(SIGNATURE)) else {
        return false;
    };
    let Some(st) = crate::core::signing::plugin_statement(&text, keys) else {
        return false;
    };
    if st.id != page.id || st.version != page.version {
        return false;
    }
    let players = player_files(page);
    let mut own = own_files(folder, page);
    own.remove(SIGNATURE);
    own.iter().all(|(f, sha)| st.files.get(f) == Some(sha))
        && st
            .files
            .iter()
            .all(|(f, sha)| players.contains(f) || own.get(f) == Some(sha))
}

/// The player's files of plugin `page`: its settings and presets.
fn player_files(page: &PluginPage) -> std::collections::HashSet<String> {
    let mut theirs: std::collections::HashSet<String> = page
        .settings
        .as_ref()
        .map(plugin_settings::store_files)
        .unwrap_or_default()
        .into_iter()
        .collect();
    theirs.insert(super::presets::PRESETS_FILE.to_string());
    theirs
}

/// Where an installed plugin's files come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Trust {
    /// The launcher installed them from a catalogue, and they are as it installed them.
    #[default]
    Catalog,
    /// The launcher installed it, but its files changed since.
    Changed,
    /// Put there by hand (no catalogue, no checksum).
    Hand,
}

impl Trust {
    /// Whether the plugin may keep EchoXR's settings beside the game: only as installed
    /// from a catalogue (debug builds: any, for writing one).
    pub fn may_keep_echoxr(self) -> bool {
        self == Trust::Catalog || cfg!(debug_assertions)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct InstalledNote {
    version: String,
    sha256: String,
    /// The plugin's own files as installed (path in its folder → sha256), not the player's
    /// settings and presets. Launchers before 0.12.4 didn't note them: the first read does.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    files: BTreeMap<String, String>,
}

/// The files in `folder` that are the plugin's own, by their path in it (`/` between
/// folders): not the launcher's notes, the player's settings and presets, or what the
/// launcher keeps for it (dot files and folders).
fn own_files(folder: &Path, page: &PluginPage) -> BTreeMap<String, String> {
    let theirs = player_files(page);
    let mut out = BTreeMap::new();
    let mut todo = vec![(folder.to_path_buf(), String::new())];
    while let Some((dir, prefix)) = todo.pop() {
        for e in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                continue;
            }
            let rel = format!("{prefix}{name}");
            let path = e.path();
            if path.is_dir() {
                todo.push((path, format!("{rel}/")));
            } else if !theirs.contains(&rel) {
                if let Some(sha) = sha256_kept(&path) {
                    out.insert(rel, sha);
                }
            }
        }
    }
    out
}

/// The sha256 of the file at `path`, hashed again only when its size, modification or
/// (Unix) change time is new: the keeper looks at the plugins every few seconds.
/// Files modified within the last second are neither read from nor stored in the cache,
/// avoiding stale hits when a same-size edit lands in the same coarse filesystem tick
/// (e.g. Linux's ~4 ms `CLOCK_REALTIME_COARSE`).
fn sha256_kept(path: &Path) -> Option<String> {
    use std::sync::{Mutex, OnceLock};
    type Stamp = (u64, Option<std::time::SystemTime>, i64);
    static KEPT: OnceLock<Mutex<std::collections::HashMap<PathBuf, (Stamp, String)>>> =
        OnceLock::new();
    let meta = std::fs::metadata(path).ok()?;
    let modified = meta.modified().ok();
    #[cfg(unix)]
    let changed = std::os::unix::fs::MetadataExt::ctime_nsec(&meta)
        + std::os::unix::fs::MetadataExt::ctime(&meta) * 1_000_000_000;
    #[cfg(not(unix))]
    let changed = 0;
    let stamp: Stamp = (meta.len(), modified, changed);
    let settled = modified
        .and_then(|m| std::time::SystemTime::now().duration_since(m).ok())
        .is_some_and(|age| age >= std::time::Duration::from_secs(1));
    let kept = KEPT.get_or_init(Default::default);
    if settled {
        if let Some((s, sha)) = kept.lock().ok()?.get(path) {
            if *s == stamp {
                return Some(sha.clone());
            }
        }
    }
    let sha = download::sha256_file(path).ok()?;
    if settled {
        if let Ok(mut k) = kept.lock() {
            k.insert(path.to_path_buf(), (stamp, sha.clone()));
        }
    }
    Some(sha)
}

/// How far plugin `page` in `folder` can be trusted; notes its files when the launcher
/// installed it but didn't note them yet. `log`: says so when they changed (the plugins
/// page does; the keeper's look every few seconds doesn't).
fn trust_of(folder: &Path, page: &PluginPage, log: bool) -> (Trust, Option<String>) {
    let Some(mut note) = note_in(folder) else {
        return (Trust::Hand, None);
    };
    let now = own_files(folder, page);
    if note.files.is_empty() {
        note.files = now;
        if let Ok(t) = serde_json::to_string(&note) {
            let _ = std::fs::write(folder.join(INSTALLED), t);
        }
        return (Trust::Catalog, Some(note.version));
    }
    let trust = if note.files == now {
        Trust::Catalog
    } else {
        if log {
            tracing::warn!(
                "plugin {}: its files changed since the launcher installed them",
                folder.display()
            );
        }
        Trust::Changed
    };
    (trust, Some(note.version))
}

/// Pure: a plugin's description as the launcher uses it. Settings without a file of their
/// own are kept in [`SETTINGS_FILE`] (a launcher plugin has no nEVR arguments).
pub fn read_description(text: &str) -> (Option<PluginPage>, Vec<String>) {
    let (page, w) = plugin_page::parse(text);
    let page = page.map(|mut p| {
        if let Some(s) = &mut p.settings {
            if s.store == Store::Args {
                s.store = Store::File {
                    file: SETTINGS_FILE.into(),
                    format: FileFormat::Json,
                    live: true,
                    echoxr: false,
                };
            }
        }
        p
    });
    (page, w)
}

/// Reads the plugin in `folder`; none if it has no valid description, or its id isn't the
/// folder's name.
pub fn read_one(folder: &Path) -> Option<Installed> {
    read_logging(folder, true)
}

/// [`read_one`] without logging what its description gets wrong (the plugins page does).
pub fn read_quietly(folder: &Path) -> Option<Installed> {
    read_logging(folder, false)
}

fn read_logging(folder: &Path, log: bool) -> Option<Installed> {
    let text = std::fs::read_to_string(folder.join(DESCRIPTION)).ok()?;
    let (page, warnings) = read_description(&text);
    if log {
        for w in &warnings {
            tracing::warn!("plugin {}: {w}", folder.display());
        }
    }
    let page = page?;
    if folder.file_name().and_then(|n| n.to_str()) != Some(page.id.as_str()) {
        if log {
            tracing::warn!(
                "plugin {}: its id {:?} isn't its folder's name; left out",
                folder.display(),
                page.id
            );
        }
        return None;
    }
    let (trust, from_catalog) = trust_of(folder, &page, log);
    let first_party = signed_by(folder, &page, &crate::core::signing::PLUGIN_KEYS);
    if log && !first_party && folder.join(SIGNATURE).exists() {
        tracing::warn!(
            "plugin {}: its {SIGNATURE} isn't valid, or its files aren't the ones signed",
            folder.display()
        );
    }
    Some(Installed {
        needs: Permissions::of(&page),
        page: Arc::new(page),
        dir: folder.to_path_buf(),
        from_catalog,
        warnings,
        trust,
        first_party,
    })
}

/// The plugins in `root`, by name (file I/O: on a worker).
pub fn installed_in(root: &Path) -> Vec<Installed> {
    let mut out: Vec<Installed> = std::fs::read_dir(root)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().is_dir() && !e.file_name().to_string_lossy().starts_with('.'))
        .filter_map(|e| read_one(&e.path()))
        .collect();
    out.sort_by_key(|p| p.page.name.to_lowercase());
    out
}

pub fn installed() -> Vec<Installed> {
    installed_in(&dir())
}

// ---- settings ----

/// A plugin's settings values, defaults where none is kept.
pub fn settings_values(p: &Installed) -> BTreeMap<String, String> {
    p.page
        .settings
        .as_ref()
        .map(|s| plugin_settings::read_in(&p.dir, s))
        .unwrap_or_default()
}

pub fn write_settings(p: &Installed, changes: &[(String, String)]) -> Result<()> {
    let Some(s) = &p.page.settings else {
        bail!("{} has no settings", p.page.name);
    };
    plugin_settings::write_in(&p.dir, s, changes)
}

// ---- what a plugin page sees of the launcher ----

/// The event builds by their classic lobbies server id, with the catalogue id of the
/// version that is that build.
pub const EVENT_BUILDS: &[(&str, &str)] = &[
    ("halloween2017", "pc-halloween-2017"),
    ("christmas", "pc-christmas-2017"),
    ("halloween", "pc-halloween-2018"),
    ("winter", "pc-christmas-2018"),
    ("summer", "pc-summer-2019"),
];

/// The installed version a page's `play` names: a classic lobbies build id (`halloween`),
/// a catalogue id or an installed version's id.
pub fn version_for(state: &LauncherState, name: &str) -> Option<String> {
    let catalog_id = EVENT_BUILDS
        .iter()
        .find(|(b, _)| *b == name)
        .map_or(name, |(_, c)| *c);
    state
        .versions
        .iter()
        .find(|v| v.id == name || v.catalog_id.as_deref() == Some(catalog_id) || v.id == catalog_id)
        .map(|v| v.id.clone())
}

/// The classic lobbies server the launcher's settings name (`host:port`).
fn relay_server(state: &LauncherState) -> &str {
    if state.relay_server.trim().is_empty() {
        relay::DEFAULT_SERVER
    } else {
        state.relay_server.trim()
    }
}

/// Pure: `scheme://host:port` of an http(s) URL (the port written out, the host in lower
/// case); none for anything else.
pub fn origin(url: &str) -> Option<String> {
    let u = url::Url::parse(url.trim()).ok()?;
    if !matches!(u.scheme(), "http" | "https") {
        return None;
    }
    Some(format!(
        "{}://{}:{}",
        u.scheme(),
        u.host_str()?.to_ascii_lowercase(),
        u.port_or_known_default()?
    ))
}

/// Pure: whether `url` goes to the launcher's classic lobbies server (`http://host:port`),
/// the only place the player's account there is sent to.
pub fn to_relay(state: &LauncherState, url: &str) -> bool {
    origin(url).is_some_and(|o| o == format!("http://{}", relay_server(state).to_ascii_lowercase()))
}

/// Pure: `ctx` with the player's classic lobbies password in `launcher.relay.password`,
/// for what goes to that server only ([`to_relay`]); a page's context never has it.
pub fn with_relay_password(ctx: &Value, state: &LauncherState) -> Value {
    let mut c = ctx.clone();
    let password = state
        .relay_account
        .as_ref()
        .map(|a| a.password.clone())
        .unwrap_or_default();
    plugin_page::set_path(&mut c, "launcher.relay.password", Value::String(password));
    c
}

/// Pure: `ctx` with only what the player and the launcher put there (`settings`,
/// `launcher`): what a request's server may come from.
pub fn trusted_context(ctx: &Value) -> Value {
    json!({
        "settings": ctx.get("settings").cloned().unwrap_or_else(|| json!({})),
        "launcher": ctx.get("launcher").cloned().unwrap_or_else(|| json!({})),
    })
}

/// Pure: the URL a request's template `url` is filled in as, or why it isn't sent: it must
/// be http(s), and its server must come from the plugin's description, its settings or the
/// launcher, never from what a server answered or the page holds (`data.`, `page.`,
/// `item`): a server can't send the plugin's requests elsewhere.
pub fn request_url(url: &str, ctx: &Value) -> std::result::Result<String, String> {
    let full = plugin_page::render(url, ctx);
    let Some(to) = origin(&full) else {
        return Err(format!("{full:?} isn't an http:// or https:// address."));
    };
    let trusted = origin(&plugin_page::render(url, &trusted_context(ctx)));
    if trusted.as_deref() != Some(to.as_str()) {
        return Err(format!(
            "The plugin's request to {to} wasn't sent: its server came from an answer or the page, not from its settings."
        ));
    }
    Ok(full)
}

/// Pure: the `launcher` part of a page's context. The player's passwords aren't in it
/// ([`with_relay_password`]).
pub fn launcher_context(state: &LauncherState) -> Value {
    let account = state.relay_account.clone().unwrap_or_default();
    let builds: Vec<Value> = EVENT_BUILDS
        .iter()
        .filter_map(|(build, catalog_id)| {
            let v = state
                .versions
                .iter()
                .find(|v| v.catalog_id.as_deref() == Some(*catalog_id))?;
            Some(json!({"id": build, "version": v.id, "name": v.name}))
        })
        .collect();
    // The server a plugin set (its key and password stay with the launcher).
    let server = state.game_server.clone().unwrap_or_default();
    json!({
        "relay": {
            "server": relay_server(state),
            "name": account.name,
        },
        "server": {
            "address": server.server.address,
            "name": server.name,
            "kind": if state.game_server.is_some() { serde_json::to_value(server.kind).unwrap_or_default() } else { Value::String(String::new()) },
            "discord_id": server.server.discord_id,
            "display_name": server.display_name,
            "plugin": server.plugin,
        },
        "event_builds": builds,
        // The installed versions (the live build's and the event builds'), for a choice.
        "versions": state
            .versions
            .iter()
            .filter(|v| v.present())
            .map(|v| json!({"id": v.id, "name": v.name, "live": v.publisher_lock.is_none()}))
            .collect::<Vec<Value>>(),
        // What this launcher can do for a plugin, so one can say when it needs a newer one.
        // form: settings forms on the page; presets: the presets card; echoxr_settings: an
        // `echoxr` store is kept beside EchoXR in every version; code: schema 2 plugins.
        // host: the step that set up a nEVR game server, gone with nEVR (a plugin that asks
        // for it can say so instead of failing on an unknown step).
        "features": {"server": true, "echorelay": true, "host": false, "form": true, "presets": true, "echoxr_settings": true, "code": true},
    })
}

// ---- the catalogue ----

#[derive(Debug, Clone, PartialEq, Deserialize, Default)]
#[serde(default)]
pub struct PluginEntry {
    pub id: String,
    pub name: String,
    pub summary: String,
    /// Optional: the longer text for its card's tip, as `plugin.json`'s `description`.
    pub description: String,
    pub author: String,
    pub version: String,
    /// A zip with `plugin.json` at its root: relative to the download mirrors, or https on
    /// a trusted host.
    pub url: String,
    pub sha256: String,
    pub size: Option<u64>,
    pub homepage: String,
    /// Its icon, as plugin.json's `icon` names it (the library's card before it is got).
    pub icon: String,
    /// From the dev folder of a dev code in use ([`super::dev_code`]), not published.
    #[serde(skip)]
    pub dev: bool,
}

impl PluginEntry {
    fn validate(&self) -> Result<()> {
        if !catalog::is_safe_id(&self.id) {
            bail!("invalid plugin id {:?}", self.id);
        }
        if self.name.trim().is_empty() {
            bail!("{} has no name", self.id);
        }
        if !self.url.is_empty() {
            if !catalog::is_safe_url(&self.url) {
                bail!("untrusted download for {}: {}", self.id, self.url);
            }
            if self.sha256.len() != 64 || !self.sha256.chars().all(|c| c.is_ascii_hexdigit()) {
                bail!("{} has no valid sha256", self.id);
            }
        }
        if !self.homepage.is_empty() && !self.homepage.starts_with("https://") {
            bail!("invalid homepage for {}", self.id);
        }
        Ok(())
    }

    pub fn downloadable(&self) -> bool {
        !self.url.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct PluginCatalog {
    pub plugins: Vec<PluginEntry>,
    /// The built-in list is shown (the published one couldn't be fetched).
    pub builtin: bool,
    /// It is the signed one ([`CATALOG_V2_URL`]).
    pub signed: bool,
    /// Plugin versions turned off everywhere (a signed catalogue's only).
    pub blocked: Vec<Blocked>,
}

/// A plugin (some of its versions, or all) the signed catalogue turns off: the launcher
/// turns it off and doesn't let it be turned on again while it is listed.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Default)]
#[serde(default)]
pub struct Blocked {
    pub id: String,
    /// Empty: every version.
    pub versions: Vec<String>,
    /// Why, for the player.
    pub reason: String,
}

impl Blocked {
    pub fn covers(&self, id: &str, version: &str) -> bool {
        self.id == id && (self.versions.is_empty() || self.versions.iter().any(|v| v == version))
    }
}

impl PluginCatalog {
    /// The catalogue in `text`; entries that fail validation (or repeat an id) are left out.
    pub fn parse(text: &str) -> Result<PluginCatalog> {
        #[derive(Deserialize)]
        struct Raw {
            #[serde(default)]
            plugins: Vec<Value>,
            #[serde(default)]
            blocked: Vec<Blocked>,
        }
        let raw: Raw = serde_json::from_str(text)?;
        let blocked = raw.blocked;
        let mut seen = std::collections::HashSet::new();
        let mut plugins = Vec::new();
        for (i, value) in raw.plugins.into_iter().enumerate() {
            let entry = serde_json::from_value::<PluginEntry>(value)
                .map_err(anyhow::Error::from)
                .and_then(|m| m.validate().map(|()| m));
            match entry {
                Ok(m) if seen.insert(m.id.clone()) => plugins.push(m),
                Ok(m) => tracing::warn!("plugins catalogue: duplicate id {}, left out", m.id),
                Err(e) => tracing::warn!("plugins catalogue: entry {i} left out: {e:#}"),
            }
        }
        Ok(PluginCatalog {
            plugins,
            blocked,
            ..Default::default()
        })
    }

    /// The signed catalogue in `text`, if `sig` (its `.sig`) holds a signature of it by one
    /// of `keys`; only it may turn plugins off ([`Blocked`]).
    pub fn parse_signed(text: &str, sig: &str, keys: &[[u8; 32]]) -> Result<PluginCatalog> {
        if !crate::core::signing::signed(text, sig, keys) {
            bail!("it has no valid signature");
        }
        let mut c = PluginCatalog::parse(text)?;
        c.signed = true;
        Ok(c)
    }

    /// The version of plugin `id` it turns off, and why.
    pub fn blocked_reason(&self, id: &str, version: &str) -> Option<&str> {
        self.blocked
            .iter()
            .find(|b| b.covers(id, version))
            .map(|b| b.reason.as_str())
    }

    /// A dev folder's catalogue (of `code`): every entry downloads from that folder (a
    /// relative `url` resolves into it, anything outside is left out) and is marked
    /// [`PluginEntry::dev`].
    pub fn parse_dev(text: &str, code: &str) -> Result<PluginCatalog> {
        let mut c = PluginCatalog::parse(text)?;
        c.blocked.clear();
        c.plugins.retain_mut(|p| {
            if p.url.is_empty() {
                return true;
            }
            match super::dev_code::resolve(code, &p.url) {
                Some(u) => {
                    p.url = u;
                    true
                }
                None => {
                    tracing::warn!(
                        "dev plugins catalogue: {} doesn't download from its dev folder, left out",
                        p.id
                    );
                    false
                }
            }
        });
        for p in &mut c.plugins {
            p.dev = true;
        }
        Ok(c)
    }

    /// `dev`'s entries over these: a published one with a dev entry's id gives way to it,
    /// unless it is a newer version (a dev folder left behind would otherwise hold its
    /// players on an old one, "up to date"); the dev entries come first.
    pub fn with_dev(mut self, dev: PluginCatalog) -> PluginCatalog {
        let mut dev = dev.plugins;
        dev.retain(|d| {
            let newer = self
                .plugins
                .iter()
                .find(|p| p.id == d.id && super::update_check::is_newer(&p.version, &d.version));
            if let Some(p) = newer {
                tracing::info!(
                    "dev plugins catalogue: {} {} left out, {} is newer",
                    d.id,
                    d.version,
                    p.version
                );
            }
            newer.is_none()
        });
        self.plugins.retain(|p| !dev.iter().any(|d| d.id == p.id));
        dev.append(&mut self.plugins);
        self.plugins = dev;
        self
    }

    /// Several dev folders' entries over these, `devs` in their codes' order: for an id
    /// several of them have, the first code's (unless another one's is newer).
    pub fn with_devs(self, devs: Vec<PluginCatalog>) -> PluginCatalog {
        // The last code's go on first, so an earlier code's entry ends up over it.
        devs.into_iter().rev().fold(self, PluginCatalog::with_dev)
    }

    /// An unsigned catalogue (the old one, the last one kept): it turns nothing off.
    fn unsigned(mut self) -> PluginCatalog {
        self.blocked.clear();
        self
    }

    pub fn builtin() -> PluginCatalog {
        let mut c = PluginCatalog::parse(include_str!("../../../docs/launcher/plugins.json"))
            .unwrap_or_default();
        c.builtin = true;
        c
    }

    fn cache_path() -> PathBuf {
        paths::data_dir().join("plugins.json")
    }

    /// The signed catalogues, the newest format first, and where each is kept.
    fn signed_sources() -> [(&'static str, PathBuf); 2] {
        let dir = paths::data_dir();
        [
            (CATALOG_V3_URL, dir.join("plugins.v3.json")),
            (CATALOG_V2_URL, dir.join("plugins.v2.json")),
        ]
    }

    /// The published catalogue (kept), else the last one kept, else the built-in one.
    pub fn load() -> PluginCatalog {
        let devs = super::dev_code::load("plugins")
            .into_iter()
            .filter_map(
                |(code, text)| match PluginCatalog::parse_dev(&text, &code) {
                    Ok(d) => Some(d),
                    Err(e) => {
                        tracing::warn!("dev plugins catalogue unreadable: {e:#}");
                        None
                    }
                },
            )
            .collect();
        PluginCatalog::load_main().with_devs(devs).retired()
    }

    /// Without the old Server host, which is turned off where it is installed.
    fn retired(mut self) -> PluginCatalog {
        self.plugins.retain(|p| p.id != OLD_SERVER_HOST);
        self.blocked.retain(|b| b.id != OLD_SERVER_HOST);
        self.blocked.push(Blocked {
            id: OLD_SERVER_HOST.into(),
            versions: Vec::new(),
            reason: OLD_SERVER_HOST_GONE.into(),
        });
        self
    }

    /// The signed catalogue (kept, its signature beside it), else the last signed one kept;
    /// before any was seen, the old one ([`CATALOG_URL`]: kept), else the last one of
    /// those kept, else the built-in one. Once a signed one was seen, no unsigned one is
    /// read (a server that sends no signed one can't swap the list).
    fn load_main() -> PluginCatalog {
        let keys = &crate::core::signing::PLUGIN_KEYS;
        let get = crate::core::http::get_text;
        for (url, kept) in PluginCatalog::signed_sources() {
            let sig = kept.with_extension("json.sig");
            let fetched = get(url).and_then(|t| {
                let s = get(&format!("{url}.sig"))?;
                PluginCatalog::parse_signed(&t, &s, keys).map(|c| (c, t, s))
            });
            match fetched {
                Ok((c, text, s)) => {
                    let _ = std::fs::create_dir_all(paths::data_dir());
                    let _ = std::fs::write(&kept, text);
                    let _ = std::fs::write(&sig, s);
                    return c;
                }
                Err(e) => tracing::info!("signed plugins catalogue {url} unavailable: {e:#}"),
            }
            if let (Ok(t), Ok(s)) = (
                std::fs::read_to_string(&kept),
                std::fs::read_to_string(&sig),
            ) {
                match PluginCatalog::parse_signed(&t, &s, keys) {
                    Ok(c) => return c,
                    Err(e) => tracing::warn!("the signed plugins catalogue kept: {e:#}"),
                }
            }
        }
        PluginCatalog::load_v1().unsigned()
    }

    /// [`CATALOG_URL`] (kept), else the last one kept, else the built-in one.
    fn load_v1() -> PluginCatalog {
        let fetched = crate::core::http::get_text(CATALOG_URL)
            .and_then(|t| PluginCatalog::parse(&t).map(|c| (c, t)));
        match fetched {
            Ok((c, text)) => {
                let _ = std::fs::create_dir_all(paths::data_dir());
                let _ = std::fs::write(Self::cache_path(), text);
                c
            }
            Err(e) => {
                tracing::info!("plugins catalogue unavailable ({e:#}); using the last one kept");
                std::fs::read_to_string(Self::cache_path())
                    .ok()
                    .and_then(|t| PluginCatalog::parse(&t).ok())
                    .unwrap_or_else(PluginCatalog::builtin)
            }
        }
    }

    pub fn entry(&self, id: &str) -> Option<&PluginEntry> {
        self.plugins.iter().find(|p| p.id == id)
    }
}

/// The catalogue entry that updates `p` (it came from the catalogue in another version).
/// Never an older version than the one it has: a newer one put there by hand (or by a
/// newer catalogue, while an older launcher reads the old one) stays.
pub fn update_for<'a>(p: &Installed, c: &'a PluginCatalog) -> Option<&'a PluginEntry> {
    let have = p.from_catalog.as_deref()?;
    c.entry(&p.page.id).filter(|e| {
        e.downloadable()
            && !e.version.is_empty()
            && e.version != have
            && !super::update_check::is_newer(&p.page.version, &e.version)
    })
}

// ---- installing ----

/// Installs (or updates) `e` into `root`: downloads its zip (checked against its
/// checksum), checks its description, then replaces the plugin's folder, keeping its
/// settings files.
pub fn install_into(
    root: &Path,
    e: &PluginEntry,
    cancel: &AtomicBool,
    on: &mut dyn FnMut(download::Progress),
) -> Result<()> {
    commit(stage_into(root, e, cancel, on)?)
}

/// A plugin downloaded and checked, beside the one installed: [`commit`] puts it in
/// place, [`Staged::discard`] drops it (the player didn't allow what it can do).
#[derive(Debug)]
pub struct Staged {
    pub entry: PluginEntry,
    pub page: PluginPage,
    /// What it can do.
    pub needs: Permissions,
    root: PathBuf,
    dir: PathBuf,
}

impl Staged {
    pub fn discard(self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Downloads `e` (checked against its checksum) and stages it in `root` ([`Staged`]).
pub fn stage_into(
    root: &Path,
    e: &PluginEntry,
    cancel: &AtomicBool,
    on: &mut dyn FnMut(download::Progress),
) -> Result<Staged> {
    if !e.downloadable() {
        bail!("{} can't be downloaded yet.", e.name);
    }
    let zip = download::fetch_pinned(
        &e.url,
        &paths::downloads_dir(),
        &format!("plugin-{}-{}.zip", e.id, e.version),
        &e.sha256,
        cancel,
        on,
    )?;
    let result = stage(root, e, &zip, cancel);
    let _ = std::fs::remove_file(&zip);
    result
}

/// [`stage_into`] the plugins folder.
pub fn stage_from_catalog(
    e: &PluginEntry,
    cancel: &AtomicBool,
    on: &mut dyn FnMut(download::Progress),
) -> Result<Staged> {
    stage_into(&dir(), e, cancel, on)
}

/// Puts the plugin in `zip` into `root/<id>` (see [`install_into`]).
#[cfg(test)]
pub fn unpack(root: &Path, e: &PluginEntry, zip: &Path, cancel: &AtomicBool) -> Result<()> {
    commit(stage(root, e, zip, cancel)?)
}

/// Unpacks `zip` beside the plugin in `root` and checks its description.
pub fn stage(root: &Path, e: &PluginEntry, zip: &Path, cancel: &AtomicBool) -> Result<Staged> {
    let staged = root.join(format!(".{}.new", e.id));
    let _ = std::fs::remove_dir_all(&staged);
    let top = crate::core::zip::top_folder(zip)?;
    crate::core::zip::extract_root(zip, top.as_deref(), &staged, cancel)?;
    let text = std::fs::read_to_string(staged.join(DESCRIPTION))
        .with_context(|| format!("{} has no {DESCRIPTION}", e.name));
    let check = text.and_then(|t| match read_description(&t).0 {
        Some(p) if p.id == e.id => Ok(p),
        Some(p) => bail!("the download is plugin {:?}, not {:?}", p.id, e.id),
        None => bail!("{}'s description can't be read", e.name),
    });
    match check {
        Ok(page) => Ok(Staged {
            entry: e.clone(),
            needs: Permissions::of(&page),
            page,
            root: root.to_path_buf(),
            dir: staged,
        }),
        Err(err) => {
            let _ = std::fs::remove_dir_all(&staged);
            Err(err)
        }
    }
}

/// Puts a staged plugin in place, keeping the player's settings and presets.
pub fn commit(s: Staged) -> Result<()> {
    let Staged {
        entry: e,
        page,
        root,
        dir: staged,
        ..
    } = s;
    let dest = root.join(&e.id);
    // Its settings and the player's presets stay.
    if let Some(s) = &page.settings {
        let kept = plugin_settings::store_files(s)
            .into_iter()
            .chain([super::presets::PRESETS_FILE.to_string()]);
        for f in kept {
            let old = dest.join(&f);
            if old.is_file() && !staged.join(&f).exists() {
                std::fs::copy(&old, staged.join(&f))?;
            }
        }
    }
    let note = InstalledNote {
        version: e.version.clone(),
        sha256: e.sha256.clone(),
        files: own_files(&staged, &page),
    };
    std::fs::write(staged.join(INSTALLED), serde_json::to_string(&note)?)?;
    if dest.exists() {
        // Another version the launcher installed is kept for going back ([`go_back`]).
        let previous = previous_dir(&root, &e.id);
        let _ = std::fs::remove_dir_all(&previous);
        let other = note_in(&dest).is_some_and(|n| n.version != e.version);
        if !(other && std::fs::rename(&dest, &previous).is_ok()) {
            std::fs::remove_dir_all(&dest).with_context(|| format!("remove {}", dest.display()))?;
        }
    }
    std::fs::rename(&staged, &dest).with_context(|| format!("move {} into place", e.name))?;
    tracing::info!("plugin {} {} installed", e.id, e.version);
    Ok(())
}

fn note_in(folder: &Path) -> Option<InstalledNote> {
    let t = std::fs::read_to_string(folder.join(INSTALLED)).ok()?;
    serde_json::from_str(&t).ok()
}

/// Where the version of plugin `id` before its last update is kept.
fn previous_dir(root: &Path, id: &str) -> PathBuf {
    root.join(format!(".{id}.previous"))
}

/// A plugin that can go back to the version it had before its last update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Previous {
    pub id: String,
    pub name: String,
    /// The version it has now, and the one it goes back to.
    pub now: String,
    pub before: String,
}

/// The plugins in `root` with a version kept from before their last update.
pub fn previous_in(root: &Path) -> Vec<Previous> {
    installed_in(root)
        .into_iter()
        .filter_map(|p| {
            let before = note_in(&previous_dir(root, &p.page.id))?.version;
            let now = p.from_catalog?;
            (before != now).then(|| Previous {
                id: p.page.id.clone(),
                name: p.page.name.clone(),
                now,
                before,
            })
        })
        .collect()
}

/// Puts plugin `id` in `root` back to the version kept from before its last update; the
/// player's settings and presets stay as they are now. Returns the version it went back
/// from (the one to hold).
pub fn go_back(root: &Path, id: &str) -> Result<String> {
    if !catalog::is_safe_id(id) {
        bail!("invalid plugin id {id:?}");
    }
    let dest = root.join(id);
    let previous = previous_dir(root, id);
    let (Some(now), Some(_)) = (note_in(&dest), note_in(&previous)) else {
        bail!("There is no earlier version of this plugin to go back to.");
    };
    if let Some(p) = read_one(&dest) {
        let kept = p
            .page
            .settings
            .as_ref()
            .map(plugin_settings::store_files)
            .unwrap_or_default()
            .into_iter()
            .chain([super::presets::PRESETS_FILE.to_string()]);
        for f in kept {
            let cur = dest.join(&f);
            if cur.is_file() {
                std::fs::copy(&cur, previous.join(&f))?;
            }
        }
    }
    let leaving = root.join(format!(".{id}.leaving"));
    let _ = std::fs::remove_dir_all(&leaving);
    std::fs::rename(&dest, &leaving).with_context(|| format!("move {} aside", dest.display()))?;
    if let Err(e) = std::fs::rename(&previous, &dest) {
        let _ = std::fs::rename(&leaving, &dest);
        return Err(anyhow::Error::from(e).context(format!("put back {}", dest.display())));
    }
    let _ = std::fs::remove_dir_all(&leaving);
    tracing::info!(
        "plugin {id}: back from {} to the version before",
        now.version
    );
    Ok(now.version)
}

/// Puts plugin `id` in `root` back to `e`, the version before from release.echovr.de's
/// history (when no copy was kept): installed as an update is, the player's settings and
/// presets kept. Returns the version it went back from (the one to hold).
pub fn go_back_to(root: &Path, e: &PluginEntry, cancel: &AtomicBool) -> Result<String> {
    let Some(now) = note_in(&root.join(&e.id)) else {
        bail!("{} isn't installed.", e.name);
    };
    install_into(root, e, cancel, &mut |_| {})?;
    // What the install kept is the newer version: not a way back.
    let _ = std::fs::remove_dir_all(previous_dir(root, &e.id));
    tracing::info!(
        "plugin {}: back from {} to {} (from the history)",
        e.id,
        now.version,
        e.version
    );
    Ok(now.version)
}

/// Removes plugin `id` and its settings.
pub fn remove_from(root: &Path, id: &str) -> Result<()> {
    if !catalog::is_safe_id(id) {
        bail!("invalid plugin id {id:?}");
    }
    let d = root.join(id);
    if d.exists() {
        std::fs::remove_dir_all(&d).with_context(|| format!("remove {}", d.display()))?;
    }
    let _ = std::fs::remove_dir_all(previous_dir(root, id));
    Ok(())
}

pub fn remove(id: &str) -> Result<()> {
    remove_from(&dir(), id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dev_folder_plugins_go_over_published_ones() {
        const CODE: &str = "abcdefghijklmnopqrstuvwxyz";
        let sha = "b".repeat(64);
        let dev = format!(
            r#"{{"plugins": [
                {{"id": "event-lobbies", "name": "Event lobbies (dev)", "version": "0.2.0",
                  "url": "files/event-lobbies.zip", "sha256": "{sha}"}},
                {{"id": "outside", "name": "Outside", "url": "https://release.echovr.de/launcher/plugins/x.zip", "sha256": "{sha}"}}
            ]}}"#
        );
        let d = PluginCatalog::parse_dev(&dev, CODE).unwrap();
        assert_eq!(d.plugins.len(), 1);
        assert!(d.plugins[0].dev);
        assert_eq!(
            d.plugins[0].url,
            format!("https://release.echovr.de/launcher/dev/{CODE}/files/event-lobbies.zip")
        );
        let both = PluginCatalog::builtin().with_dev(d);
        assert_eq!(both.entry("event-lobbies").unwrap().version, "0.2.0");
        assert_eq!(
            both.plugins
                .iter()
                .filter(|p| p.id == "event-lobbies")
                .count(),
            1
        );
    }

    /// A dev folder left behind with an older version than the published one (Server host
    /// 0.1.0 in a dev folder over the catalogue's 1.1.1) doesn't hold its players on it.
    #[test]
    fn older_dev_entry_gives_way_to_a_newer_published_one() {
        const CODE: &str = "abcdefghijklmnopqrstuvwxyz";
        let sha = "b".repeat(64);
        let entry = |id: &str, version: &str| {
            format!(
                r#"{{"id": "{id}", "name": "{id}", "version": "{version}",
                  "url": "files/{id}-{version}.zip", "sha256": "{sha}"}}"#
            )
        };
        let published = PluginCatalog::parse(&format!(
            r#"{{"plugins": [{}, {}, {}]}}"#,
            entry("server-host", "1.1.1"),
            entry("controllers", "0.2.0"),
            entry("event-lobbies", "0.2.0")
        ))
        .unwrap();
        let dev = PluginCatalog::parse_dev(
            &format!(
                r#"{{"plugins": [{}, {}, {}]}}"#,
                entry("server-host", "0.1.0"),
                entry("controllers", "0.3.0-dev.1"),
                entry("event-lobbies", "0.2.0")
            ),
            CODE,
        )
        .unwrap();
        let both = published.with_dev(dev);
        let got = |id: &str| both.entry(id).map(|e| (e.version.clone(), e.dev)).unwrap();
        // Older than the published one: the published one stays.
        assert_eq!(got("server-host"), ("1.1.1".into(), false));
        // Newer, or the same version: the dev folder's, as before.
        assert_eq!(got("controllers"), ("0.3.0-dev.1".into(), true));
        assert_eq!(got("event-lobbies"), ("0.2.0".into(), true));
        assert_eq!(both.plugins.len(), 3);
    }
    use crate::core::launcher::store::{GameServer, InstalledVersion, PackServer, RelayAccount};

    const DESC: &str = r#"{"schema": 1, "id": "event-lobbies", "name": "Event lobbies",
        "settings": {"sections": [{"title": "Account", "fields": [{"key": "name", "type": "text", "label": "Name"}]}]},
        "page": {"columns": [[{"title": "X", "blocks": [{"text": "hi"}]}]]}}"#;

    fn zip_with(files: &[(&str, &str)]) -> tempfile::NamedTempFile {
        let f = tempfile::NamedTempFile::new().unwrap();
        let mut z = ::zip::ZipWriter::new(std::fs::File::create(f.path()).unwrap());
        for (name, text) in files {
            z.start_file(*name, ::zip::write::SimpleFileOptions::default())
                .unwrap();
            std::io::Write::write_all(&mut z, text.as_bytes()).unwrap();
        }
        z.finish().unwrap();
        f
    }

    fn entry(id: &str, version: &str) -> PluginEntry {
        PluginEntry {
            id: id.into(),
            name: "Event lobbies".into(),
            version: version.into(),
            ..Default::default()
        }
    }

    #[test]
    fn installs_keeps_settings_on_update_and_removes() {
        let root = tempfile::tempdir().unwrap();
        let no = AtomicBool::new(false);
        let z = zip_with(&[("event-lobbies/plugin.json", DESC)]);
        unpack(root.path(), &entry("event-lobbies", "0.1.0"), z.path(), &no).unwrap();
        let all = installed_in(root.path());
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].from_catalog.as_deref(), Some("0.1.0"));
        // Its settings are kept in settings.json in its folder.
        write_settings(&all[0], &[("name".into(), "Alice".into())]).unwrap();
        assert_eq!(settings_values(&all[0])["name"], "Alice");

        let z2 = zip_with(&[("plugin.json", DESC)]);
        unpack(
            root.path(),
            &entry("event-lobbies", "0.2.0"),
            z2.path(),
            &no,
        )
        .unwrap();
        let all = installed_in(root.path());
        assert_eq!(all[0].from_catalog.as_deref(), Some("0.2.0"));
        assert_eq!(settings_values(&all[0])["name"], "Alice");

        let catalog = PluginCatalog {
            plugins: vec![PluginEntry {
                url: "plugins/x.zip".into(),
                ..entry("event-lobbies", "0.3.0")
            }],
            ..Default::default()
        };
        assert_eq!(
            update_for(&all[0], &catalog).map(|e| e.version.as_str()),
            Some("0.3.0")
        );

        remove_from(root.path(), "event-lobbies").unwrap();
        assert!(installed_in(root.path()).is_empty());
    }

    /// A plugin newer than the catalogue's (put there by hand, or from the v2 catalogue
    /// while the v1 one lists the version before) isn't "updated" back.
    #[test]
    fn an_update_never_goes_back() {
        let p = Installed {
            page: std::sync::Arc::new(PluginPage {
                id: "controllers".into(),
                version: "0.2.0".into(),
                ..Default::default()
            }),
            from_catalog: Some("0.1.2".into()),
            ..Default::default()
        };
        let catalog = |v: &str| PluginCatalog {
            plugins: vec![PluginEntry {
                url: "plugins/x.zip".into(),
                ..entry("controllers", v)
            }],
            ..Default::default()
        };
        assert!(update_for(&p, &catalog("0.1.3")).is_none());
        assert!(update_for(&p, &catalog("0.2.0")).is_some());
        assert!(update_for(&p, &catalog("0.3.0")).is_some());
    }

    #[test]
    fn an_update_keeps_the_version_before_to_go_back_to() {
        let root = tempfile::tempdir().unwrap();
        let no = AtomicBool::new(false);
        let v1 = zip_with(&[("plugin.json", DESC), ("app.txt", "one")]);
        unpack(
            root.path(),
            &entry("event-lobbies", "0.1.0"),
            v1.path(),
            &no,
        )
        .unwrap();
        // Nothing before the first install.
        assert!(previous_in(root.path()).is_empty());
        assert!(go_back(root.path(), "event-lobbies").is_err());
        let v2 = zip_with(&[("plugin.json", DESC), ("app.txt", "two")]);
        unpack(
            root.path(),
            &entry("event-lobbies", "0.2.0"),
            v2.path(),
            &no,
        )
        .unwrap();
        let prev = previous_in(root.path());
        assert_eq!(prev.len(), 1);
        assert_eq!(
            (prev[0].now.as_str(), prev[0].before.as_str()),
            ("0.2.0", "0.1.0")
        );
        // The settings set since stay.
        write_settings(
            &installed_in(root.path())[0],
            &[("name".into(), "Bob".into())],
        )
        .unwrap();
        assert_eq!(go_back(root.path(), "event-lobbies").unwrap(), "0.2.0");
        let all = installed_in(root.path());
        assert_eq!(all[0].from_catalog.as_deref(), Some("0.1.0"));
        assert_eq!(
            std::fs::read_to_string(all[0].dir.join("app.txt")).unwrap(),
            "one"
        );
        assert_eq!(settings_values(&all[0])["name"], "Bob");
        // Only one step back.
        assert!(previous_in(root.path()).is_empty());
        // Reinstalling the same version keeps nothing to go back to.
        unpack(
            root.path(),
            &entry("event-lobbies", "0.1.0"),
            v1.path(),
            &no,
        )
        .unwrap();
        assert!(previous_in(root.path()).is_empty());
        // Removing it takes the kept version too.
        unpack(
            root.path(),
            &entry("event-lobbies", "0.2.0"),
            v2.path(),
            &no,
        )
        .unwrap();
        remove_from(root.path(), "event-lobbies").unwrap();
        assert!(!previous_dir(root.path(), "event-lobbies").exists());
    }

    #[test]
    fn refuses_a_download_that_is_another_plugin() {
        let root = tempfile::tempdir().unwrap();
        let z = zip_with(&[("plugin.json", DESC)]);
        let err = unpack(
            root.path(),
            &entry("other", "1"),
            z.path(),
            &AtomicBool::new(false),
        )
        .unwrap_err();
        assert!(err.to_string().contains("not \"other\""), "{err}");
        assert!(installed_in(root.path()).is_empty());
    }

    #[test]
    fn a_folder_must_be_named_after_its_plugin() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("wrong")).unwrap();
        std::fs::write(root.path().join("wrong/plugin.json"), DESC).unwrap();
        assert!(installed_in(root.path()).is_empty());
    }

    #[test]
    fn the_launcher_context_lists_installed_event_builds() {
        let mut s = LauncherState {
            relay_account: Some(RelayAccount {
                name: "Alice".into(),
                password: "pw".into(),
            }),
            ..Default::default()
        };
        s.versions.push(InstalledVersion {
            id: "pc-halloween-2018".into(),
            name: "Halloween 2018".into(),
            catalog_id: Some("pc-halloween-2018".into()),
            publisher_lock: Some("rad15_halloween".into()),
            ..Default::default()
        });
        let c = launcher_context(&s);
        assert_eq!(c["server"]["address"], "");
        s.game_server = Some(GameServer {
            name: "Test".into(),
            server: PackServer {
                address: "test.example".into(),
                server_key: "key".into(),
                discord_id: "42".into(),
                password: "pw".into(),
            },
            plugin: "servers".into(),
            ..Default::default()
        });
        let c = launcher_context(&s);
        assert_eq!(
            c["server"],
            json!({"address": "test.example", "name": "Test", "kind": "nakama", "discord_id": "42", "display_name": "", "plugin": "servers"})
        );
        assert_eq!(c["relay"]["name"], "Alice");
        assert_eq!(c["relay"]["server"], relay::DEFAULT_SERVER);
        // The password is never in a page's context: only what goes to that server has it.
        assert!(c["relay"].get("password").is_none(), "{c}");
        let full = with_relay_password(&json!({"launcher": c}), &s);
        assert_eq!(full["launcher"]["relay"]["password"], "pw");
        assert_eq!(
            c["event_builds"],
            json!([{"id": "halloween", "version": "pc-halloween-2018", "name": "Halloween 2018"}])
        );
        assert_eq!(
            version_for(&s, "halloween").as_deref(),
            Some("pc-halloween-2018")
        );
        assert_eq!(version_for(&s, "summer"), None);
    }

    /// Installs every downloadable plugin of the published catalogue into a temporary
    /// folder, as Get does.
    #[test]
    #[ignore = "network"]
    fn installs_the_published_plugins() {
        let c = PluginCatalog::load();
        assert!(!c.builtin, "the published catalogue couldn't be fetched");
        let root = tempfile::tempdir().unwrap();
        for e in c.plugins.iter().filter(|e| e.downloadable()) {
            install_into(root.path(), e, &AtomicBool::new(false), &mut |_| {}).unwrap();
        }
        let all = installed_in(root.path());
        assert!(all.iter().any(|p| p.page.id == "event-lobbies"), "{all:?}");
        assert!(
            all.iter().all(|p| p.warnings.is_empty()),
            "{:?}",
            all.iter().map(|p| &p.warnings).collect::<Vec<_>>()
        );
    }

    #[test]
    fn origins_and_the_relay_server() {
        assert_eq!(
            origin("http://Example.com/x").as_deref(),
            Some("http://example.com:80")
        );
        assert_eq!(
            origin("https://a.b:8443/").as_deref(),
            Some("https://a.b:8443")
        );
        assert_eq!(origin("ftp://a.b/"), None);
        assert_eq!(origin("not a url"), None);
        let s = LauncherState::default();
        assert!(to_relay(
            &s,
            &format!("http://{}/api/matches", relay::DEFAULT_SERVER)
        ));
        assert!(!to_relay(
            &s,
            &format!("https://{}/api/matches", relay::DEFAULT_SERVER)
        ));
        assert!(!to_relay(&s, "http://evil.example:6800/api/matches"));
        let s = LauncherState {
            relay_server: " other.example:7000 ".into(),
            ..Default::default()
        };
        assert!(to_relay(&s, "http://OTHER.example:7000/x"));
        assert!(!to_relay(
            &s,
            &format!("http://{}/x", relay::DEFAULT_SERVER)
        ));
    }

    #[test]
    fn a_request_goes_only_where_settings_and_the_launcher_say() {
        let c = json!({
            "settings": {"server": "", "api": "https://api.example"},
            "launcher": {"relay": {"server": "relay.example:6800"}},
            "page": {"to": "evil.example", "build": "halloween"},
            "data": {"next": {"url": "https://evil.example/steal"}},
            "item": {"id": "42", "host": "evil.example"},
        });
        // Event lobbies' requests: the server from settings or the launcher; the rest of
        // the URL may come from anywhere.
        assert_eq!(
            request_url("http://{settings.server|launcher.relay.server}/api/servers/regions?build={page.build}", &c).unwrap(),
            "http://relay.example:6800/api/servers/regions?build=halloween"
        );
        assert_eq!(
            request_url("{settings.api}/join/{item.id}", &c).unwrap(),
            "https://api.example/join/42"
        );
        // A server named by an answer, the page or a row isn't sent to.
        for bad in [
            "{data.next.url}",
            "http://{page.to}/x",
            "http://{item.host}/x",
            "http://{page.to|settings.server}/x",
            "https://api.example@{item.host}/x",
        ] {
            assert!(request_url(bad, &c).is_err(), "{bad}");
        }
        // Not http(s).
        assert!(request_url("file:///etc/passwd", &c).is_err());
    }

    /// Every plugin the docs ship still sends its requests (with its settings empty).
    #[test]
    fn the_shipped_plugins_requests_are_allowed() {
        let state = LauncherState::default();
        for name in ["event-lobbies", "controllers", "game-server"] {
            let path = format!(
                "{}/docs/plugins/{name}/plugin.json",
                env!("CARGO_MANIFEST_DIR")
            );
            let (page, _) = read_description(&std::fs::read_to_string(&path).unwrap());
            let page = page.unwrap();
            let c = json!({
                "settings": {}, "page": {"build": "halloween"},
                "data": {}, "launcher": launcher_context(&state),
            });
            let requests = page.data.iter().map(|s| &s.request).chain(
                page.actions.values().flatten().filter_map(|s| match s {
                    plugin_page::Step::Request { request, .. } => Some(request),
                    _ => None,
                }),
            );
            for r in requests {
                let url =
                    request_url(&r.url, &c).unwrap_or_else(|e| panic!("{name}: {}: {e}", r.url));
                // Event lobbies' account goes to the classic lobbies server only.
                assert!(to_relay(&state, &url), "{name}: {url}");
            }
        }
    }

    #[test]
    fn trust_follows_the_files_as_installed() {
        let root = tempfile::tempdir().unwrap();
        let no = AtomicBool::new(false);
        let z = zip_with(&[("plugin.json", DESC), ("app.txt", "one")]);
        unpack(root.path(), &entry("event-lobbies", "0.1.0"), z.path(), &no).unwrap();
        let p = &installed_in(root.path())[0];
        assert_eq!(p.trust, Trust::Catalog);
        // The player's settings change: still as installed.
        write_settings(p, &[("name".into(), "Alice".into())]).unwrap();
        assert_eq!(installed_in(root.path())[0].trust, Trust::Catalog);
        // Its own files change: not any more.
        std::fs::write(p.dir.join("app.txt"), "two").unwrap();
        assert_eq!(installed_in(root.path())[0].trust, Trust::Changed);
        assert!(!Trust::Changed.may_keep_echoxr() || cfg!(debug_assertions));
        // A launcher before 0.12.4 noted no files: the first read notes them.
        let dir = root.path().join("event-lobbies");
        std::fs::write(dir.join(INSTALLED), r#"{"version": "0.1.0", "sha256": ""}"#).unwrap();
        assert_eq!(installed_in(root.path())[0].trust, Trust::Catalog);
        assert!(!note_in(&dir).unwrap().files.is_empty());
        std::fs::write(dir.join("app.txt"), "three").unwrap();
        assert_eq!(installed_in(root.path())[0].trust, Trust::Changed);
        // By hand: no note.
        std::fs::remove_file(dir.join(INSTALLED)).unwrap();
        assert_eq!(installed_in(root.path())[0].trust, Trust::Hand);
    }

    #[test]
    fn the_builtin_catalogue_parses() {
        let c = PluginCatalog::builtin();
        assert!(c.entry("event-lobbies").is_some());
    }

    /// Signs the plugin in `dir` with the test key, as `scripts/sign.py plugin` does.
    fn sign(dir: &Path, page: &PluginPage) {
        let mut files = own_files(dir, page);
        files.remove(SIGNATURE);
        // A shipped settings file is signed too (the player's copy may differ later).
        for f in player_files(page) {
            if let Ok(sha) = download::sha256_file(&dir.join(&f)) {
                files.insert(f, sha);
            }
        }
        let st = crate::core::signing::PluginStatement {
            id: page.id.clone(),
            version: page.version.clone(),
            files,
        };
        let sig = crate::core::signing::tests::sig_file(&st.text(), true);
        std::fs::write(dir.join(SIGNATURE), sig).unwrap();
    }

    #[test]
    fn a_signature_vouches_for_the_files_as_they_are() {
        let keys = [crate::core::signing::tests::test_key()];
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("event-lobbies");
        std::fs::create_dir_all(dir.join("icons")).unwrap();
        std::fs::write(dir.join(DESCRIPTION), DESC).unwrap();
        std::fs::write(dir.join("icons/a.png"), "png").unwrap();
        let page = read_description(DESC).0.unwrap();
        assert!(!signed_by(&dir, &page, &keys), "unsigned");
        sign(&dir, &page);
        assert!(signed_by(&dir, &page, &keys));
        assert!(!signed_by(&dir, &page, &crate::core::signing::PLUGIN_KEYS));
        // The player's settings and presets, the launcher's notes: still as signed.
        let p = read_one(&dir).unwrap();
        write_settings(&p, &[("name".into(), "Alice".into())]).unwrap();
        std::fs::write(dir.join(super::super::presets::PRESETS_FILE), "[]").unwrap();
        std::fs::write(dir.join(INSTALLED), "{}").unwrap();
        assert!(signed_by(&dir, &page, &keys));
        // A file changed, added or gone: not.
        std::fs::write(dir.join("icons/a.png"), "other").unwrap();
        assert!(!signed_by(&dir, &page, &keys));
        std::fs::write(dir.join("icons/a.png"), "png").unwrap();
        std::fs::write(dir.join("extra.json"), "{}").unwrap();
        assert!(!signed_by(&dir, &page, &keys));
        std::fs::remove_file(dir.join("extra.json")).unwrap();
        std::fs::remove_file(dir.join("icons/a.png")).unwrap();
        assert!(!signed_by(&dir, &page, &keys));
        std::fs::write(dir.join("icons/a.png"), "png").unwrap();
        assert!(signed_by(&dir, &page, &keys));
        // Another version's description under the same signature: not.
        let newer = DESC.replacen("\"name\"", "\"version\": \"9.9.9\", \"name\"", 1);
        std::fs::write(dir.join(DESCRIPTION), &newer).unwrap();
        let page9 = read_description(&newer).0.unwrap();
        assert_eq!(page9.version, "9.9.9");
        assert!(!signed_by(&dir, &page9, &keys));
    }

    #[test]
    fn a_plugin_runs_once_allowed_what_it_can_do() {
        use super::super::plugin_permissions::Permissions;
        let page = read_description(include_str!(
            "../../../docs/plugins/event-lobbies/plugin.json"
        ))
        .0
        .unwrap();
        let needs = Permissions::of(&page);
        assert!(!needs.is_empty());
        let mut p = Installed {
            page: Arc::new(page),
            needs: needs.clone(),
            ..Default::default()
        };
        let mut state = LauncherState::default();
        // By hand, nothing allowed yet.
        p.trust = Trust::Hand;
        assert!(!allowed(&state, &p));
        assert_eq!(not_allowed(&state, &p), needs);
        // From the catalogue before the launcher asked, as installed: what it had.
        p.from_catalog = Some("0.1.0".into());
        p.trust = Trust::Catalog;
        assert!(allowed(&state, &p));
        // Changed since: asked again.
        p.trust = Trust::Changed;
        assert!(!allowed(&state, &p));
        // Allowed, then it can do more.
        state.plugin_grants.insert(p.page.id.clone(), needs.clone());
        assert!(allowed(&state, &p));
        p.needs.servers.insert("https://evil.example:443".into());
        assert!(!allowed(&state, &p));
        assert_eq!(
            not_allowed(&state, &p)
                .servers
                .into_iter()
                .collect::<Vec<_>>(),
            ["https://evil.example:443"]
        );
        // One that can do nothing runs without asking.
        let none = Installed::default();
        assert!(allowed(&LauncherState::default(), &none));
    }

    #[test]
    fn only_the_signed_catalogue_turns_plugins_off() {
        let text = r#"{"schema": 1, "plugins": [], "blocked": [
            {"id": "event-lobbies", "versions": ["0.1.2"], "reason": "It sent requests twice."},
            {"id": "bad"}
        ]}"#;
        let keys = [crate::core::signing::tests::test_key()];
        let sig = crate::core::signing::tests::sig_file(text, false);
        let c = PluginCatalog::parse_signed(text, &sig, &keys).unwrap();
        assert!(c.signed);
        assert_eq!(
            c.blocked_reason("event-lobbies", "0.1.2"),
            Some("It sent requests twice.")
        );
        assert_eq!(c.blocked_reason("event-lobbies", "0.1.3"), None);
        assert_eq!(c.blocked_reason("bad", "1.0"), Some(""));
        // Not signed by the key, or changed: refused.
        assert!(
            PluginCatalog::parse_signed(text, &sig, &crate::core::signing::PLUGIN_KEYS).is_err()
        );
        assert!(
            PluginCatalog::parse_signed(&text.replace("twice", "thrice"), &sig, &keys).is_err()
        );
        // Unsigned ones (the old catalogue, a dev folder's) turn nothing off.
        assert!(PluginCatalog::parse(text)
            .unwrap()
            .unsigned()
            .blocked
            .is_empty());
        assert!(PluginCatalog::parse_dev(text, "code")
            .unwrap()
            .blocked
            .is_empty());
    }

    /// The old Server host isn't offered any more, and is turned off where it is installed.
    #[test]
    fn the_old_server_host_is_retired() {
        let sha = "b".repeat(64);
        let c = PluginCatalog::parse(&format!(
            r#"{{"plugins": [
                {{"id": "server-host", "name": "Server host", "version": "1.1.2", "url": "a.zip", "sha256": "{sha}"}},
                {{"id": "rust-server-host", "name": "Rust Server Host", "version": "0.1.1", "url": "b.zip", "sha256": "{sha}"}}
            ]}}"#
        ))
        .unwrap()
        .retired();
        assert!(c.entry("server-host").is_none());
        assert!(c.entry("rust-server-host").is_some());
        assert_eq!(
            c.blocked_reason("server-host", "1.1.2"),
            Some(OLD_SERVER_HOST_GONE)
        );
        assert_eq!(c.blocked_reason("rust-server-host", "0.1.1"), None);
    }

    /// The files `scripts/sign.py` made for a release (`ECHOVR_RELEASE_DIR`: plugin zips,
    /// and `plugins.v3.json` with its `.sig`) are signed with the plugins key as this
    /// launcher checks: run before uploading them.
    #[test]
    #[ignore = "needs ECHOVR_RELEASE_DIR"]
    fn a_release_is_signed() {
        let dir = PathBuf::from(std::env::var("ECHOVR_RELEASE_DIR").unwrap());
        let keys = &crate::core::signing::PLUGIN_KEYS;
        let text = std::fs::read_to_string(dir.join("plugins.v3.json")).unwrap();
        let sig = std::fs::read_to_string(dir.join("plugins.v3.json.sig")).unwrap();
        let c = PluginCatalog::parse_signed(&text, &sig, keys).unwrap();
        let no = AtomicBool::new(false);
        for e in &c.plugins {
            let zip = dir.join(format!("{}-{}.zip", e.id, e.version));
            assert_eq!(download::sha256_file(&zip).unwrap(), e.sha256, "{}", e.id);
            let root = tempfile::tempdir().unwrap();
            commit(stage(root.path(), e, &zip, &no).unwrap()).unwrap();
            let p = read_one(&root.path().join(&e.id)).unwrap();
            assert!(p.first_party, "{} isn't signed", e.id);
        }
    }

    #[test]
    fn a_staged_plugin_waits_beside_the_installed_one() {
        let root = tempfile::tempdir().unwrap();
        let no = AtomicBool::new(false);
        let z = zip_with(&[("plugin.json", DESC), ("app.txt", "one")]);
        unpack(root.path(), &entry("event-lobbies", "0.1.0"), z.path(), &no).unwrap();
        let z2 = zip_with(&[("plugin.json", DESC), ("app.txt", "two")]);
        let s = stage(
            root.path(),
            &entry("event-lobbies", "0.2.0"),
            z2.path(),
            &no,
        )
        .unwrap();
        assert_eq!(
            s.needs,
            super::super::plugin_permissions::Permissions::of(&s.page)
        );
        // Not in place until committed, and not read as a plugin meanwhile.
        let all = installed_in(root.path());
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].from_catalog.as_deref(), Some("0.1.0"));
        s.discard();
        assert!(!root.path().join(".event-lobbies.new").exists());
        let dir = root.path().join("event-lobbies");
        assert_eq!(std::fs::read_to_string(dir.join("app.txt")).unwrap(), "one");
        let s = stage(
            root.path(),
            &entry("event-lobbies", "0.2.0"),
            z2.path(),
            &no,
        )
        .unwrap();
        commit(s).unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("app.txt")).unwrap(), "two");
        assert_eq!(
            installed_in(root.path())[0].from_catalog.as_deref(),
            Some("0.2.0")
        );
    }
}
