//! Mods: the plugins EchoLoader 2 loads in a live PC version's `bin/win10`.
//!
//! EchoLoader 2 (`BugSplat64.dll`) reads `echoloader.json` (`plugins_dir: "plugins-active"`),
//! which the launcher syncs from `plugins/` before every start ([`prepare`]). The update
//! owns its plugins and `asset_patches/manifest.json` (Update puts them back, Verify
//! reports a change), so the launcher never edits them. It writes:
//! - `_local/launcher-mods.json`, its choices: mods on or off, local plugins on or off, a
//!   plugin on or off, a plugin's arguments, and the plugins it added (each with its
//!   checksum, checked before the plugin is mirrored into `plugins-active/`);
//! - `asset_patches/manifest.local.json`: asset patches on or off;
//! - `echoloader.local.json`: per-plugin arguments for EchoLoader 2;
//! - the plugin files it installed itself (from the mods catalogue, or from disk).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::catalog;
use super::mod_release::{self, ReleaseSpec};
use super::packs::{self, PackRecord, PackSpec};
use super::plugin_settings;
use super::store::{InstalledVersion, LauncherState, PackServer, RelayAccount};
use super::versions::Step;
use crate::core::{download, paths};

pub const CATALOG_URL: &str = "https://release.echovr.de/launcher/mods.json";
/// The loader's slot: the crash reporter the game imports (EchoLoader 2).
pub const SLOT: &str = "BugSplat64.dll";
/// Retired nEVR runtime file name, reserved and actively purged.
pub const NEVR_RUNTIME: &str = "nevr-runtime.dll";
/// The game's own crash reporter (the live build's, from its file manifest).
pub(crate) const STOCK_SLOT_SHA256: &str =
    "618e34d3bfde69846c0202d42951366bff5e03cd2885b6825f55e09fb2cf160b";
/// Primary CDN for the stock Echo VR `BugSplat64.dll`.
pub const STOCK_BUGSPLAT_PRIMARY_URL: &str = "https://cdn.readyatdusk.com/pc/base/BugSplat64.dll";
/// Fallback CDN for the stock Echo VR `BugSplat64.dll` when the primary CDN is unreachable.
pub const STOCK_BUGSPLAT_FALLBACK_URL: &str = "https://cdn2.readyatdusk.com/pc/base/BugSplat64.dll";
/// Marker file in `_local/` recording that the one-time nEVR cleanup pass finished for this install.
const NEVR_PURGED_MARKER: &str = ".nevr-purged";
/// The launcher's choices, in the game's `_local`.
pub const CHOICES: &str = "launcher-mods.json";
/// The plugins the last update placed, by their checksums (in `_local`, [`note_shipped`]).
pub const SHIPPED_NOTE: &str = "launcher-shipped.json";
const PLUGINS: &str = "plugins";
/// Where plugins log (beside the exe), each in a folder of its own.
const PLUGIN_LOGS: &str = "plugin_logs";
/// In `plugins/`, but not a launcher-managed plugin.
const NOT_PLUGINS: [&str; 2] = ["dbgcore.dll", NEVR_RUNTIME];
const ASSETS: &str = "asset_patches/manifest.json";
const ASSETS_OVERLAY: &str = "asset_patches/manifest.local.json";
/// The plugin whose patches `asset_patches` lists.
pub const ASSET_PLUGIN: &str = "NvrAssetPatches.dll";

/// Pure: whether `haystack` contains `needle`.
pub fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}

/// Pure: whether `bytes` carries nEVR runtime markers. Used to purge existing nEVR files
/// and refuse any update, rollback, or local DLL that attempts to introduce nEVR.
pub fn is_nevr_binary(bytes: &[u8]) -> bool {
    contains(bytes, b"[NEVR.BOOT]")
        || contains(bytes, b"NEVR-BUILD ")
        || contains(bytes, b"nevr_root_override")
}

/// One active plugin to mirror into `plugins-active/` for EchoLoader 2.
#[derive(Debug, Clone, PartialEq)]
pub struct PluginLine {
    pub file: String,
    pub enabled: bool,
    pub args: Map<String, Value>,
}

/// A custom Nakama server endpoint written into `_local/config.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Backend {
    pub socket_uri: String,
    pub http_uri: String,
    pub server_key: String,
    pub discord_id: String,
    pub password: String,
}

/// Pure: turns a server address (`host`, `host:port`, or `ws://...`/`wss://...`) and
/// optional Nakama server key into the WebSocket URI.
pub fn socket_uri(address: &str, key: &str) -> Option<String> {
    let raw = address.trim();
    if raw.is_empty() || raw.chars().any(char::is_whitespace) {
        return None;
    }
    if raw.starts_with("ws://") || raw.starts_with("wss://") {
        let mut uri = raw.to_string();
        if !key.is_empty() && !uri.contains("token=") {
            let sep = if uri.contains('?') { '&' } else { '?' };
            uri.push(sep);
            uri.push_str("token=");
            uri.push_str(&url::form_urlencoded::byte_serialize(key.as_bytes()).collect::<String>());
        }
        return Some(uri);
    }
    let host_port = if raw.contains(':') {
        raw.to_string()
    } else {
        format!("{raw}:7350")
    };
    let mut uri = format!("ws://{host_port}/ws?format=evr");
    if !key.is_empty() {
        uri.push_str("&token=");
        uri.push_str(&url::form_urlencoded::byte_serialize(key.as_bytes()).collect::<String>());
    }
    Some(uri)
}

/// Pure: derives the HTTP base URI (`http://host:port` or `https://host:port`) from a
/// WebSocket URI.
pub fn http_uri(ws: &str) -> Option<String> {
    let parsed = url::Url::parse(ws).ok()?;
    let scheme = match parsed.scheme() {
        "ws" => "http",
        "wss" => "https",
        _ => return None,
    };
    let host = parsed.host_str()?;
    Some(match parsed.port() {
        Some(port) => format!("{scheme}://{host}:{port}"),
        None => format!("{scheme}://{host}"),
    })
}

/// What sits in the loader's slot (`BugSplat64.dll`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Loader {
    /// The game's own crash reporter (or nothing): EchoLoader 2 will be installed on start.
    #[default]
    None,
    /// EchoLoader 2 (`BugSplat64.dll`), loading active plugins from `plugins-active/`.
    EchoLoader2,
    /// A DLL the launcher doesn't know (or an untrusted loader).
    Unknown,
}

impl Loader {
    /// Whether the launcher can manage mods for this version.
    pub fn editable(&self) -> bool {
        matches!(self, Loader::EchoLoader2 | Loader::None)
    }
}

/// Pure: what the slot's file (`slot`, its checksum `slot_sha`) is.
pub fn classify(slot: Option<&[u8]>, slot_sha: Option<&str>) -> Loader {
    let Some(bytes) = slot else {
        return Loader::None;
    };
    if is_nevr_binary(bytes) {
        return Loader::Unknown;
    }
    if slot_sha.is_some_and(|s| s.eq_ignore_ascii_case(super::relay::LOADER_SHA256)) {
        return Loader::EchoLoader2;
    }
    if slot_sha.is_some_and(|s| s.eq_ignore_ascii_case(STOCK_SLOT_SHA256)) {
        Loader::None
    } else {
        Loader::Unknown
    }
}

/// Whether the game in `bin` can load what's in its slot (`BugSplat64.dll`, which the game
/// itself loads at its start: without it, it doesn't start at all).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlotState {
    Ok,
    /// Not there (antivirus took it away, as a rule).
    Missing,
    /// There, but it can't be read: blocked (antivirus scanning or holding it), with why.
    Blocked(String),
}

/// What the slot of the game in `bin` is like now.
pub fn slot_state(bin: &Path) -> SlotState {
    file_state(&bin.join(SLOT))
}

/// Whether `BugSplat64.dll` in `bin` is missing or blocked from being read.
pub fn loader_problem(bin: &Path) -> Option<(&'static str, SlotState)> {
    match slot_state(bin) {
        SlotState::Ok => None,
        s => Some((SLOT, s)),
    }
}

fn file_state(path: &Path) -> SlotState {
    use std::io::Read;
    match std::fs::File::open(path).and_then(|mut f| f.read(&mut [0u8; 1])) {
        Ok(_) => SlotState::Ok,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => SlotState::Missing,
        Err(e) => SlotState::Blocked(e.to_string()),
    }
}

// ---- plugin entries ----

/// An entry of a `plugins` list: a file name, or an object.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Entry {
    pub file: String,
    pub name: String,
    pub enabled: bool,
    pub args: Map<String, Value>,
    pub sha256: Option<String>,
    /// What the launcher noted on an entry it added.
    pub launcher: Option<Added>,
    /// The game needs it (the catalogue says so): always on.
    pub required: bool,
}

/// Where an entry the launcher added came from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Added {
    /// The mods catalogue's id, when installed from it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub catalog_id: Option<String>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub version: String,
    /// Added from disk.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub local: bool,
    /// Where it was installed from: `catalogue`, `unlisted`, or a dev code's
    /// [`super::dev_code::source_tag`] (installs before 0.13: none).
    #[serde(skip_serializing_if = "String::is_empty")]
    pub from: String,
    /// What its version needs, as the catalogue said at install (checked before a start).
    #[serde(skip_serializing_if = "super::catalogue::Requires::is_empty")]
    pub requires: super::catalogue::Requires,
    /// Mods that can't be on beside it (ids).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub conflicts: Vec<String>,
    /// Installed from its release in release-signer's shape ([`super::mod_release`]), not
    /// as a loose DLL: what the release says about signing is about this copy.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub release: bool,
}

impl Added {
    /// What the launcher notes about catalogue entry `e` it installs.
    pub fn from_entry(e: &ModEntry) -> Added {
        Added {
            catalog_id: Some(e.id.clone()),
            version: e.version.clone(),
            local: false,
            from: if e.unlisted && !e.dev {
                "unlisted".into()
            } else {
                source_of(e)
            },
            requires: e.requires.clone(),
            conflicts: e.conflicts.clone(),
            release: false,
        }
    }
}

impl Entry {
    fn parse(v: &Value) -> Option<Entry> {
        match v {
            Value::String(f) => Some(Entry {
                file: f.clone(),
                enabled: true,
                ..Default::default()
            }),
            Value::Object(o) => {
                let file = o.get("file")?.as_str()?.to_string();
                Some(Entry {
                    name: str_of(o, "name"),
                    enabled: o.get("enabled").and_then(Value::as_bool).unwrap_or(true),
                    args: o
                        .get("args")
                        .and_then(Value::as_object)
                        .cloned()
                        .unwrap_or_default(),
                    sha256: o.get("sha256").and_then(Value::as_str).map(str::to_string),
                    launcher: o
                        .get("launcher")
                        .and_then(|l| serde_json::from_value(l.clone()).ok()),
                    required: false,
                    file,
                })
            }
            _ => None,
        }
    }
}

fn entries(v: Option<&Value>) -> Option<Vec<Entry>> {
    Some(v?.as_array()?.iter().filter_map(Entry::parse).collect())
}

fn str_of(o: &Map<String, Value>, key: &str) -> String {
    o.get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

// ---- launcher-mods.json (the launcher's choices) ----

/// The launcher's overlay, kept as JSON so keys this version doesn't know survive.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Overlay(Map<String, Value>);

impl Overlay {
    pub fn parse(text: &str) -> Overlay {
        match serde_json::from_str::<Value>(text) {
            Ok(Value::Object(o)) => Overlay(o),
            _ => Overlay::default(),
        }
    }

    pub fn read(path: &Path) -> Overlay {
        std::fs::read_to_string(path)
            .map(|t| Overlay::parse(&t))
            .unwrap_or_default()
    }

    /// Replaces the file at `path` (atomically).
    pub fn write(&self, path: &Path) -> Result<()> {
        let mut o = self.0.clone();
        o.insert("version".into(), 1.into());
        write_json(path, &Value::Object(o))
    }

    /// Mods are on (not "start without mods").
    pub fn enabled(&self) -> bool {
        self.0
            .get("enabled")
            .and_then(Value::as_bool)
            .unwrap_or(true)
    }

    pub fn set_enabled(&mut self, on: bool) {
        self.0.insert("enabled".into(), on.into());
    }

    /// Unverified local plugins (added from disk or dropped into `plugins/`) may load.
    pub fn local_plugins(&self) -> bool {
        self.0
            .get("local_plugins")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    }

    pub fn set_local_plugins(&mut self, on: bool) {
        if on {
            self.0.insert("local_plugins".into(), true.into());
        } else {
            self.0.remove("local_plugins");
        }
    }

    /// Whether `file` was loaded: mods on and this one not switched off, and, for one not
    /// from the catalogue, local plugins on.
    pub fn local_plugin_on(&self, file: &str) -> bool {
        let added = self
            .added()
            .into_iter()
            .find(|e| e.file.eq_ignore_ascii_case(file));
        let listed = added
            .as_ref()
            .and_then(|e| e.launcher.as_ref())
            .is_some_and(|l| l.catalog_id.is_some());
        let on = match added {
            Some(e) => e.enabled,
            None => self
                .overrides(file)
                .and_then(|o| o.get("enabled"))
                .and_then(Value::as_bool)
                .unwrap_or(true),
        };
        self.enabled() && on && (listed || self.local_plugins())
    }

    /// The overrides of `file` (matched as the loader matches, ignoring case).
    fn overrides(&self, file: &str) -> Option<&Map<String, Value>> {
        self.0
            .get("overrides")?
            .as_object()?
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(file))
            .and_then(|(_, v)| v.as_object())
    }

    fn overrides_mut(&mut self, file: &str) -> &mut Map<String, Value> {
        let all = self
            .0
            .entry("overrides")
            .or_insert_with(|| Value::Object(Map::new()));
        if !all.is_object() {
            *all = Value::Object(Map::new());
        }
        let all = all.as_object_mut().expect("an object");
        let key = all
            .keys()
            .find(|k| k.eq_ignore_ascii_case(file))
            .cloned()
            .unwrap_or_else(|| file.to_string());
        let o = all.entry(key).or_insert_with(|| Value::Object(Map::new()));
        if !o.is_object() {
            *o = Value::Object(Map::new());
        }
        o.as_object_mut().expect("an object")
    }

    /// How the last starts went since a mod changed ([`record_run`]).
    pub fn runs(&self) -> Runs {
        self.0
            .get(RUNS)
            .and_then(|r| serde_json::from_value(r.clone()).ok())
            .unwrap_or_default()
    }

    fn set_runs(&mut self, r: &Runs) {
        if *r == Runs::default() {
            self.0.remove(RUNS);
        } else {
            self.0
                .insert(RUNS.into(), serde_json::to_value(r).unwrap_or_default());
        }
    }

    /// The files set aside because they were blocked ([`apply_blocks`]): file → what.
    pub fn quarantined(&self) -> BTreeMap<String, Quarantined> {
        self.0
            .get(QUARANTINE)
            .and_then(|q| serde_json::from_value(q.clone()).ok())
            .unwrap_or_default()
    }

    /// Notes `file` as set aside (`Some`), or as back (`None`).
    pub fn set_quarantined(&mut self, file: &str, q: Option<&Quarantined>) {
        let mut all = self.quarantined();
        match q {
            Some(q) => {
                all.insert(file.to_string(), q.clone());
            }
            None => {
                all.retain(|f, _| !f.eq_ignore_ascii_case(file));
            }
        }
        if all.is_empty() {
            self.0.remove(QUARANTINE);
        } else {
            self.0.insert(
                QUARANTINE.into(),
                serde_json::to_value(all).unwrap_or_default(),
            );
        }
    }

    /// The plugins the launcher added, in order.
    pub fn added(&self) -> Vec<Entry> {
        entries(self.0.get("add")).unwrap_or_default()
    }

    fn added_mut(&mut self, file: &str) -> Option<&mut Map<String, Value>> {
        self.0
            .get_mut("add")?
            .as_array_mut()?
            .iter_mut()
            .filter_map(Value::as_object_mut)
            .find(|o| {
                o.get("file")
                    .and_then(Value::as_str)
                    .is_some_and(|f| f.eq_ignore_ascii_case(file))
            })
    }

    /// Adds `e` (or replaces the entry of its file): a mod changed, for [`record_run`].
    pub fn add(&mut self, e: &Entry) {
        let mut runs = self.runs();
        if !runs.changed.iter().any(|f| f.eq_ignore_ascii_case(&e.file)) {
            runs.changed.push(e.file.clone());
        }
        self.set_runs(&runs);
        let mut o = Map::new();
        o.insert("file".into(), e.file.clone().into());
        if !e.name.is_empty() {
            o.insert("name".into(), e.name.clone().into());
        }
        o.insert("enabled".into(), e.enabled.into());
        if !e.args.is_empty() {
            o.insert("args".into(), Value::Object(e.args.clone()));
        }
        if let Some(sha) = &e.sha256 {
            o.insert("sha256".into(), sha.clone().into());
        }
        if let Some(l) = &e.launcher {
            o.insert(
                "launcher".into(),
                serde_json::to_value(l).unwrap_or_default(),
            );
        }
        match self.added_mut(&e.file) {
            Some(existing) => *existing = o,
            None => {
                let list = self
                    .0
                    .entry("add")
                    .or_insert_with(|| Value::Array(Vec::new()));
                if !list.is_array() {
                    *list = Value::Array(Vec::new());
                }
                list.as_array_mut()
                    .expect("an array")
                    .push(Value::Object(o));
            }
        }
    }

    /// Takes `file` out of the added plugins; whether it was there.
    pub fn remove_added(&mut self, file: &str) -> bool {
        let Some(list) = self.0.get_mut("add").and_then(Value::as_array_mut) else {
            return false;
        };
        let before = list.len();
        list.retain(|v| {
            !v.get("file")
                .and_then(Value::as_str)
                .is_some_and(|f| f.eq_ignore_ascii_case(file))
        });
        before != list.len()
    }

    /// The packs the launcher installed ([`super::packs`]).
    pub fn packs(&self) -> Vec<PackRecord> {
        self.0
            .get("packs")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|v| serde_json::from_value(v.clone()).ok())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Notes pack `rec` (in place of the one with its id).
    pub fn set_pack(&mut self, rec: &PackRecord) {
        let mut list = self.packs();
        match list.iter_mut().find(|p| p.id == rec.id) {
            Some(p) => *p = rec.clone(),
            None => list.push(rec.clone()),
        }
        self.0.insert(
            "packs".into(),
            serde_json::to_value(list).unwrap_or_default(),
        );
    }

    /// Takes pack `id` out of the notes: it, when it was there.
    pub fn remove_pack(&mut self, id: &str) -> Option<PackRecord> {
        let mut list = self.packs();
        let rec = list.remove(list.iter().position(|p| p.id == id)?);
        if list.is_empty() {
            self.0.remove("packs");
        } else {
            self.0.insert(
                "packs".into(),
                serde_json::to_value(list).unwrap_or_default(),
            );
        }
        Some(rec)
    }

    /// The pack `file` is a plugin of.
    pub fn pack_of(&self, file: &str) -> Option<PackRecord> {
        self.packs().into_iter().find(|p| p.has_plugin(file))
    }

    /// Drops what only repeats `shipped` (the update's plugins, on) or a default:
    /// an override equal to the shipped entry, mods on. What is left are real choices,
    /// so a later change to the shipped config isn't masked by a stale copy of it.
    pub fn prune(&mut self, shipped: &[Entry]) {
        if self.0.get("enabled").and_then(Value::as_bool) == Some(true) {
            self.0.remove("enabled");
        }
        if self.0.get("local_plugins").and_then(Value::as_bool) == Some(false) {
            self.0.remove("local_plugins");
        }
        let Some(all) = self.0.get_mut("overrides").and_then(Value::as_object_mut) else {
            return;
        };
        all.retain(|file, o| {
            let Some(o) = o.as_object_mut() else {
                return false;
            };
            if let Some(e) = shipped.iter().find(|e| e.file.eq_ignore_ascii_case(file)) {
                let off = o.get("enabled").and_then(Value::as_bool);
                if off == Some(e.enabled) || e.required {
                    o.remove("enabled");
                }
                if o.get("args").is_some_and(|a| same_args(a, &e.args)) {
                    o.remove("args");
                }
            }
            !o.is_empty()
        });
        if all.is_empty() {
            self.0.remove("overrides");
        }
    }

    /// Nothing but the version is left.
    pub fn is_empty(&self) -> bool {
        self.0.keys().all(|k| k == "version")
    }

    /// Turns `file` on or off: on its entry when the launcher added it, else as an
    /// override.
    pub fn set_plugin_enabled(&mut self, file: &str, on: bool) {
        // A mod the launcher added turned on again: a change, for [`record_run`] (one the
        // safety net looks at anew).
        if on && self.added_mut(file).is_some() {
            let mut runs = self.runs();
            if !runs.changed.iter().any(|f| f.eq_ignore_ascii_case(file)) {
                runs.changed.push(file.to_string());
                self.set_runs(&runs);
            }
        }
        match self.added_mut(file) {
            Some(o) => {
                o.insert("enabled".into(), on.into());
            }
            None => {
                self.overrides_mut(file).insert("enabled".into(), on.into());
            }
        }
    }

    /// Sets `file`'s arguments (each value a string, as the loader hands them on).
    pub fn set_args(&mut self, file: &str, args: &BTreeMap<String, String>) {
        let args: Map<String, Value> = args
            .iter()
            .map(|(k, v)| (k.clone(), Value::String(v.clone())))
            .collect();
        match self.added_mut(file) {
            Some(o) => {
                o.insert("args".into(), Value::Object(args));
            }
            None => {
                self.overrides_mut(file)
                    .insert("args".into(), Value::Object(args));
            }
        }
    }

    /// Puts `file`'s arguments back to its defaults: an added plugin gets `defaults` (the
    /// catalogue's), a shipped one loses its override (its defaults come from the
    /// catalogue again).
    pub fn reset_args(&mut self, file: &str, defaults: &Map<String, Value>) {
        match self.added_mut(file) {
            Some(o) if defaults.is_empty() => {
                o.remove("args");
            }
            Some(o) => {
                o.insert("args".into(), Value::Object(defaults.clone()));
            }
            None => {
                self.overrides_mut(file).remove("args");
            }
        }
    }

    /// `list` as the loader applies the overlay to it: overrides, then the added
    /// plugins appended (one already listed acts as an override).
    pub fn apply(&self, list: Vec<Entry>) -> Vec<Entry> {
        let mut out: Vec<Entry> = list
            .into_iter()
            .map(|mut e| {
                if let Some(o) = self.overrides(&e.file) {
                    override_entry(&mut e, o);
                }
                e
            })
            .collect();
        for a in self.added() {
            match out
                .iter_mut()
                .find(|e| e.file.eq_ignore_ascii_case(&a.file))
            {
                Some(e) => {
                    e.enabled = a.enabled;
                    if !a.args.is_empty() {
                        e.args = a.args;
                    }
                    if a.sha256.is_some() {
                        e.sha256 = a.sha256;
                    }
                    e.launcher = a.launcher;
                }
                None => out.push(a),
            }
        }
        out
    }
}

fn override_entry(e: &mut Entry, o: &Map<String, Value>) {
    if let Some(on) = o.get("enabled").and_then(Value::as_bool) {
        e.enabled = on;
    }
    if let Some(args) = o.get("args").and_then(Value::as_object) {
        e.args = args.clone();
    }
    if let Some(sha) = o.get("sha256").and_then(Value::as_str) {
        e.sha256 = Some(sha.to_string());
    }
    if let Some(n) = o.get("name").and_then(Value::as_str) {
        e.name = n.to_string();
    }
}

fn write_json(path: &Path, v: &Value) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(v)?)
        .with_context(|| format!("Couldn't write {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| {
        let _ = std::fs::remove_file(&tmp);
        format!("Couldn't replace {}", path.display())
    })
}

/// What the loader (or a plugin's own log, such as NvrContentOverlay) reported about a plugin.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PluginStatus {
    pub file: String,
    pub name: String,
    pub version: String,
    pub error: String,
}

impl PluginStatus {
    pub fn loaded(&self) -> bool {
        self.error.is_empty()
    }
}

/// Per-plugin status snapshot for a version.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Status {
    pub plugins: Vec<PluginStatus>,
}

impl Status {
    pub fn of(&self, file: &str) -> Option<&PluginStatus> {
        self.plugins
            .iter()
            .find(|p| p.file.eq_ignore_ascii_case(file))
    }
}

// ---- asset patches ----

/// An asset patch the update ships, and whether it is on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssetPatch {
    pub label: String,
    pub enabled: bool,
    /// The game needs it (`"required": true` in the update's manifest): always on, and
    /// NvrAssetPatches loads it whatever the local choices say.
    pub required: bool,
}

/// Pure: the patches of `manifest` (the update's) with `overlay`'s choices, and whether
/// asset patches are on at all.
pub fn asset_patches(manifest: &str, overlay: &str) -> (bool, Vec<AssetPatch>) {
    let m: Value = serde_json::from_str(manifest).unwrap_or_default();
    let o: Value = serde_json::from_str(overlay).unwrap_or_default();
    let all_on = o.get("enabled").and_then(Value::as_bool).unwrap_or(true);
    let patches = m
        .get("patches")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|p| {
            let label = p.get("label")?.as_str()?.to_string();
            let shipped = p.get("enabled").and_then(Value::as_bool).unwrap_or(true);
            let required = p.get("required").and_then(Value::as_bool).unwrap_or(false);
            let chosen = o
                .get("patches")
                .and_then(|ps| ps.get(&label))
                .and_then(|c| c.get("enabled"))
                .and_then(Value::as_bool);
            Some(AssetPatch {
                enabled: required || chosen.unwrap_or(shipped),
                required,
                label,
            })
        })
        .collect();
    (all_on, patches)
}

/// Pure: whether two args objects say the same, compared as the loader hands them on
/// (every value as a string).
fn same_args(a: &Value, b: &Map<String, Value>) -> bool {
    let text = |v: &Value| match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    a.as_object().is_some_and(|a| {
        a.len() == b.len()
            && a.iter()
                .all(|(k, v)| b.get(k).is_some_and(|w| text(v) == text(w)))
    })
}

/// Pure: `overlay` (the asset patches' overlay) with `label` turned on or off (`None`:
/// every patch), keeping only what differs from `manifest` (the shipped patches).
fn set_asset(manifest: &str, overlay: &str, label: Option<&str>, on: bool) -> Value {
    let mut o = match serde_json::from_str::<Value>(overlay) {
        Ok(Value::Object(o)) => o,
        _ => Map::new(),
    };
    o.insert("version".into(), 1.into());
    match label {
        None => {
            o.insert("enabled".into(), on.into());
        }
        Some(label) => {
            let patches = o
                .entry("patches")
                .or_insert_with(|| Value::Object(Map::new()));
            if !patches.is_object() {
                *patches = Value::Object(Map::new());
            }
            let mut choice = Map::new();
            choice.insert("enabled".into(), on.into());
            patches
                .as_object_mut()
                .expect("an object")
                .insert(label.to_string(), Value::Object(choice));
        }
    }
    // Only real choices stay: all on is the default, a patch set as it ships, and none
    // for a required patch (always on).
    let (_, shipped) = asset_patches(manifest, "");
    if o.get("enabled").and_then(Value::as_bool) == Some(true) {
        o.remove("enabled");
    }
    if let Some(ps) = o.get_mut("patches").and_then(Value::as_object_mut) {
        ps.retain(|label, c| {
            let chosen = c.get("enabled").and_then(Value::as_bool);
            let ships = shipped.iter().find(|a| &a.label == label);
            let required = ships.is_some_and(|a| a.required);
            !required && chosen.is_some() && chosen != ships.map(|a| a.enabled).or(Some(true))
        });
        if ps.is_empty() {
            o.remove("patches");
        }
    }
    Value::Object(o)
}

// ---- the view ----

/// Where a plugin comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// The community update ships it.
    Shipped,
    /// The launcher installed it from the mods catalogue.
    Catalog { id: String, version: String },
    /// Added from disk (or put into the folder by hand).
    Local,
}

/// A plugin as the Mods page shows it.
#[derive(Debug, Clone, PartialEq)]
pub struct Plugin {
    pub file: String,
    /// Its own name (what it reported at the last start), else the configured one, else
    /// the file's.
    pub name: String,
    /// Its own version, from the last start.
    pub version: String,
    pub source: Source,
    /// EchoLoader loads it (turned on).
    pub enabled: bool,
    /// The launcher added it (from the catalogue or from disk).
    pub added: bool,
    /// It comes from the community update or the mods catalogue (a file they name), or it
    /// is EchoXR Hands' (pinned by checksum). Anything else (added from disk, or put into
    /// the folder by hand) loads only with local plugins on ([`LOCAL_PLUGINS_KEY`]).
    pub verified: bool,
    pub args: Map<String, Value>,
    /// Its default arguments (the catalogue's; none for a DLL from disk).
    pub defaults: Map<String, Value>,
    /// The game needs it: always on, also with "Start without mods".
    pub required: bool,
    /// The file is there.
    pub present: bool,
    /// What the loader did with it at the last start.
    pub status: Option<PluginStatus>,
    /// Its settings, from a description, with their values (none: just its arguments).
    pub settings: Option<plugin_settings::PluginSettings>,
    /// The name of the pack it is part of ([`super::packs`]): it is on, off and removed
    /// with the pack.
    pub pack: Option<String>,
    /// The launcher installed it from its release ([`Added::release`]).
    pub release: bool,
}

impl Plugin {
    /// The launcher put its file there (and may take it away).
    pub fn removable(&self) -> bool {
        self.added
    }

    /// Its arguments differ from its defaults.
    pub fn changed(&self) -> bool {
        !same_args(&Value::Object(self.args.clone()), &self.defaults)
    }

    /// Its arguments as text fields: strings as they are, anything else as JSON.
    pub fn arg_strings(&self) -> BTreeMap<String, String> {
        strings(&self.args)
    }

    /// Its default arguments as text fields.
    pub fn default_strings(&self) -> BTreeMap<String, String> {
        strings(&self.defaults)
    }
}

/// Arguments as text: strings as they are, anything else as JSON.
fn strings(args: &Map<String, Value>) -> BTreeMap<String, String> {
    args.iter()
        .map(|(k, v)| {
            let text = match v {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            (k.clone(), text)
        })
        .collect()
}

/// A version's mods, as the Mods page shows them.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ModView {
    pub loader: Loader,
    /// Mods on (the overlay's "start without mods" is off).
    pub enabled: bool,
    pub plugins: Vec<Plugin>,
    /// Asset patches on at all, and each.
    pub assets_enabled: bool,
    pub asset_patches: Vec<AssetPatch>,
    /// Unverified plugins load (`local_plugins` in `launcher-mods.json`).
    pub local_plugins: bool,
    /// The packs the launcher installed ([`super::packs`]).
    pub packs: Vec<PackView>,
    /// EchoLoader 2 always loads plugins early so content packs work.
    pub loads_early: bool,
    /// The game data the pack that is on needs as it shipped isn't (an older installer
    /// repacked it): the pack stays off until the game files are repaired.
    pub repacked: bool,
    /// Why the last start left plugins out: file (lowercase) → why.
    pub left_out: BTreeMap<String, String>,
    /// Files set aside because they were blocked: file → what.
    pub quarantined: BTreeMap<String, Quarantined>,
    /// EVR-Runtime in this version (`None`: not the live PC build).
    pub runtime: Option<super::evr_runtime::Status>,
    /// EVR-Runtime's local plugins (`plugins/local/`), loaded in its dev mode.
    pub runtime_local: Vec<super::evr_runtime::LocalPlugin>,
}

/// An installed pack, as the Mods page shows it.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PackView {
    pub record: PackRecord,
    /// Its plugins and its content pack are all there.
    pub present: bool,
}

/// Where the launcher stores its notes for `v` (`_local/` inside the game folder).
pub fn notes_dir(v: &InstalledVersion) -> PathBuf {
    Path::new(&v.root).join(paths::ARENA_DIR).join("_local")
}

/// Where the launcher stores its notes for the game whose bin folder is `bin`.
pub fn notes_for_bin(bin: &Path) -> PathBuf {
    bin.parent()
        .and_then(Path::parent)
        .map(|g| g.join("_local"))
        .unwrap_or_else(|| bin.to_path_buf())
}

/// The folder its plugins are in (`bin/win10/plugins`).
pub fn plugins_dir(v: &InstalledVersion) -> PathBuf {
    plugins_in(&v.bin_dir())
}

/// The plugins folder of the game whose `bin/win10` is `bin`.
/// Every place that reads or writes it goes through here.
pub fn plugins_in(bin: &Path) -> PathBuf {
    bin.join(PLUGINS)
}

/// The folder its plugins log to (each in a folder of its own).
pub fn log_dir(bin: &Path) -> PathBuf {
    bin.join(PLUGIN_LOGS)
}

/// Where `v`'s Mods page choices are (`_local/launcher-mods.json`).
pub fn choices_path(v: &InstalledVersion) -> PathBuf {
    notes_dir(v).join(CHOICES)
}

/// Notes the plugins in update `adds` (manifest paths `plugins/<file>`, relative to `bin`)
/// with their checksums, in `_local/launcher-shipped.json`.
pub fn note_shipped<'a>(bin: &Path, adds: impl Iterator<Item = &'a crate::core::manifest::Entry>) {
    let shipped: std::collections::BTreeMap<String, String> = adds
        .filter_map(|e| {
            let file = e.path.strip_prefix("plugins/")?;
            (!file.contains('/') && file.to_ascii_lowercase().ends_with(".dll")).then(|| {
                Some((
                    file.to_ascii_lowercase(),
                    e.sha256.clone()?.to_ascii_lowercase(),
                ))
            })?
        })
        .collect();
    let dir = notes_for_bin(bin);
    let _ = std::fs::create_dir_all(&dir);
    match serde_json::to_string_pretty(&shipped) {
        Ok(t) => {
            if let Err(e) = std::fs::write(dir.join(SHIPPED_NOTE), t) {
                tracing::warn!("couldn't note the update's plugins: {e:#}");
            }
        }
        Err(e) => tracing::warn!("couldn't note the update's plugins: {e:#}"),
    }
}

/// Forgets what [`note_shipped`] noted for `bin`.
pub fn forget_shipped(bin: &Path) {
    let _ = std::fs::remove_file(notes_for_bin(bin).join(SHIPPED_NOTE));
}

/// The plugins the last update placed in `v` (lower-case file → sha256), if it noted them.
fn shipped_note(v: &InstalledVersion) -> Option<std::collections::BTreeMap<String, String>> {
    let t = std::fs::read_to_string(notes_dir(v).join(SHIPPED_NOTE)).ok()?;
    serde_json::from_str(&t).ok()
}

/// Pure: whether plugin `file` that nobody added (with checksum `have`) is still what
/// verified it: the checksum the update noted for it, else the catalogue's. EchoXR Hands'
/// is the launcher's own copy (put in and taken out before every start).
fn shipped_still_verified(
    file: &str,
    have: &str,
    noted: Option<&std::collections::BTreeMap<String, String>>,
    catalog: &ModCatalog,
) -> bool {
    if file.eq_ignore_ascii_case(crate::core::echoxr_hands::PLUGIN) {
        return true;
    }
    let Some(noted) = noted else {
        return true;
    };
    noted
        .get(&file.to_ascii_lowercase())
        .into_iter()
        .chain(catalog.entry_for(file).and_then(|m| m.sha256.as_ref()))
        .any(|want| want.eq_ignore_ascii_case(have))
}

/// What the launcher put into `v` for mods, to take out when it lets go of `v`.
pub fn launcher_files(v: &InstalledVersion) -> Vec<PathBuf> {
    let overlay = Overlay::read(&choices_path(v));
    let mut out: Vec<PathBuf> = overlay
        .added()
        .iter()
        .filter(|a| a.launcher.is_some())
        .map(|a| plugins_dir(v).join(&a.file))
        .collect();
    for pack in overlay.packs() {
        out.extend(pack.settings.iter().map(|s| plugins_dir(v).join(s)));
    }
    out.push(notes_dir(v).join(SHIPPED_NOTE));
    out.push(choices_path(v));
    out
}

/// The folders the launcher put into `v` for mods: its packs' content packs.
pub fn launcher_dirs(v: &InstalledVersion) -> Vec<PathBuf> {
    Overlay::read(&choices_path(v))
        .packs()
        .iter()
        .map(|p| content_dir(v, &p.content))
        .collect()
}

/// The plugin files in `v`'s plugins folder.
fn plugin_files(v: &InstalledVersion) -> Vec<String> {
    dlls_in(&plugins_dir(v))
        .into_iter()
        .filter(|f| !NOT_PLUGINS.iter().any(|n| n.eq_ignore_ascii_case(f)))
        .collect()
}

/// What the DLL in `bin`'s slot is. Cached by file size and mtime.
pub fn slot_loader(bin: &Path) -> Loader {
    type Stamp = Option<(u64, std::time::SystemTime)>;
    static SEEN: std::sync::Mutex<BTreeMap<PathBuf, (Stamp, Loader)>> =
        std::sync::Mutex::new(BTreeMap::new());
    let path = bin.join(SLOT);
    let stamp = std::fs::metadata(&path)
        .ok()
        .and_then(|m| Some((m.len(), m.modified().ok()?)));
    if stamp.is_some() {
        let seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((s, loader)) = seen.get(&path) {
            if *s == stamp {
                return loader.clone();
            }
        }
    }
    let slot = std::fs::read(&path).ok();
    let sha = slot
        .as_ref()
        .and_then(|b| download::sha256_reader(&mut b.as_slice()).ok());
    let loader = classify(slot.as_deref(), sha.as_deref());
    if stamp.is_some() {
        SEEN.lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(path, (stamp, loader.clone()));
    }
    loader
}

/// Sets nEVR's `config.yaml` aside as `config.nevr.yaml` in its folder: nothing reads it any
/// more, but what the player wrote in it is theirs.
fn keep_nevr_config(yaml: &Path) {
    if !yaml.is_file() {
        return;
    }
    let free = (1..)
        .map(|n| match n {
            1 => yaml.with_file_name("config.nevr.yaml"),
            n => yaml.with_file_name(format!("config.nevr.{n}.yaml")),
        })
        .find(|p| !p.exists())
        .expect("a free name");
    match std::fs::rename(yaml, &free) {
        Ok(()) => tracing::info!("nEVR's config kept as {}", free.display()),
        Err(e) => tracing::warn!("nEVR's {} not set aside: {e}", yaml.display()),
    }
}

/// Removes leftover nEVR files from `v` (and rescues any non-nEVR plugins/choices from an
/// older `<data>/nevr/<id>/` folder back into `v`), restoring any `_local/config.json`
/// that nEVR previously renamed aside.
pub fn purge_nevr(v: &InstalledVersion) {
    let bin = v.bin_dir();
    let local = notes_dir(v);
    // Rescue non-nEVR plugins and launcher notes from old `<data>/nevr/<id>` layout before deleting it.
    if !cfg!(test) {
        let old_home = paths::data_dir().join("nevr").join(&v.id);
        if old_home.is_dir() {
            let old_plugins = plugins_in(&old_home);
            let dst_plugins = plugins_dir(v);
            if old_plugins.is_dir() {
                let _ = std::fs::create_dir_all(&dst_plugins);
                if let Ok(entries) = std::fs::read_dir(&old_plugins) {
                    for e in entries.flatten() {
                        let p = e.path();
                        if !p.is_file() {
                            continue;
                        }
                        let name = e.file_name().to_string_lossy().into_owned();
                        if name.eq_ignore_ascii_case(NEVR_RUNTIME) {
                            continue;
                        }
                        if name.to_ascii_lowercase().ends_with(".dll")
                            && std::fs::read(&p).is_ok_and(|b| is_nevr_binary(&b))
                        {
                            continue;
                        }
                        let dst = dst_plugins.join(&name);
                        if !dst.exists() {
                            let _ = std::fs::rename(&p, &dst)
                                .or_else(|_| std::fs::copy(&p, &dst).map(|_| ()));
                        }
                    }
                }
            }
            let _ = std::fs::create_dir_all(&local);
            for note in [CHOICES, SHIPPED_NOTE, "launcher-left-out.json"] {
                let src = old_home.join(note);
                let dst = local.join(note);
                if src.is_file() && !dst.exists() {
                    let _ = std::fs::rename(&src, &dst)
                        .or_else(|_| std::fs::copy(&src, &dst).map(|_| ()));
                }
            }
            let yaml = local.join("config.yaml");
            if !yaml.exists() {
                let _ = std::fs::rename(old_home.join("config.yaml"), &yaml);
            }
            for sub in ["previous-mods", QUARANTINE] {
                let src = old_home.join(sub);
                let dst = local.join(sub);
                if src.is_dir() && !dst.exists() {
                    let _ = std::fs::rename(&src, &dst);
                }
            }
            let _ = std::fs::remove_dir_all(&old_home);
        }
    }

    // Remove nEVR binaries from bin/win10.
    let slot = bin.join(SLOT);
    if std::fs::read(&slot).is_ok_and(|b| is_nevr_binary(&b)) && std::fs::remove_file(&slot).is_ok()
    {
        tracing::info!("{}: removed nEVR {}", v.id, slot.display());
    }
    for name in [NEVR_RUNTIME, "BugSplat64.nevr.dll"] {
        let p = bin.join(name);
        if p.is_file() {
            let _ = std::fs::remove_file(&p);
        }
    }
    if let Ok(entries) = std::fs::read_dir(&bin) {
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().to_ascii_lowercase();
            if name.starts_with("nevr-runtime.dll.legacy-") {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
    let nevr_root = bin.join("nevr-root");
    if nevr_root.is_dir() {
        let _ = std::fs::remove_dir_all(&nevr_root);
    }

    // Clean nEVR config/credentials in _local and restore player's config.json if set aside for nEVR.
    if local.is_dir() {
        for cred in [".credentials.json", ".credentials.json.aside"] {
            let p = local.join(cred);
            if p.is_file() {
                let _ = std::fs::remove_file(&p);
            }
        }
        keep_nevr_config(&local.join("config.yaml"));
        let config = local.join("config.json");
        if !config.exists() {
            for aside in ["config.json.old", "config.json.pre-nevr"] {
                let old = local.join(aside);
                if old.is_file() {
                    if std::fs::rename(&old, &config).is_ok() {
                        tracing::info!("{}: restored _local/config.json from {aside}", v.id);
                    }
                    break;
                }
            }
        }
        // Drop any previous-update backup that would restore nEVR.
        let prev = local.join("previous-update");
        let prev_files = prev.join("files");
        let has_nevr_backup = prev_files.join(NEVR_RUNTIME).is_file()
            || prev_files.join("nevr-root").is_dir()
            || std::fs::read(prev_files.join(SLOT)).is_ok_and(|b| is_nevr_binary(&b));
        if has_nevr_backup {
            let _ = std::fs::remove_dir_all(&prev);
        }
    }
}

/// Runs [`purge_nevr`] once for `v` if it has not already run, recording a marker in `_local/`
/// so the cleanup stays a single pass rather than an active removal loop. Returns `true` if
/// the pass ran.
pub fn purge_nevr_once(v: &InstalledVersion) -> bool {
    let marker = notes_dir(v).join(NEVR_PURGED_MARKER);
    if marker.is_file() {
        return false;
    }
    purge_nevr(v);
    let local = notes_dir(v);
    if std::fs::create_dir_all(&local).is_ok() {
        let _ = std::fs::write(&marker, "done\n");
    }
    true
}

/// One-time startup cleanup across every installed version, launcher nEVR caches, and
/// launcher-owned files in the OS nEVR root folder. Does nothing once `state.nevr_purged`
/// is set.
pub fn purge_nevr_all_once(state: &mut LauncherState) {
    if state.nevr_purged {
        return;
    }
    purge_nevr_all(state);
    state.nevr_purged = true;
    if !cfg!(test) {
        if let Err(e) = state.save() {
            tracing::warn!("nevr cleanup state not saved: {e:#}");
        }
    }
}

/// Startup cleanup across every installed version, launcher nEVR caches, and launcher-owned
/// files in the OS nEVR root folder.
pub fn purge_nevr_all(state: &LauncherState) {
    for v in &state.versions {
        purge_nevr_once(v);
    }
    if cfg!(test) {
        return;
    }
    let data = paths::data_dir();
    for dir in ["nevr-releases", "nevr"] {
        let p = data.join(dir);
        if p.is_dir() {
            let _ = std::fs::remove_dir_all(&p);
        }
    }
    // Remove launcher-placed runtime/config from the OS nEVR root folder.
    let os_nevr_root = dirs::data_local_dir().map(|d| d.join("nevr").join("echovr"));
    if let Some(root) = os_nevr_root.filter(|p| p.is_dir()) {
        keep_nevr_config(&root.join("config.yaml"));
        for f in [NEVR_RUNTIME, "nevr-root.json", ".credentials.json"] {
            let p = root.join(f);
            if p.is_file() {
                let _ = std::fs::remove_file(&p);
            }
        }
        let install_rec = root.join("nevr-install.json");
        if std::fs::read_to_string(&install_rec)
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .is_some_and(|v| v.get("owner").and_then(Value::as_str) == Some("launcher"))
        {
            let _ = std::fs::remove_file(&install_rec);
        }
        let _ = std::fs::remove_dir(&root);
    }
}

/// Reads `v`'s mods (file I/O: on a worker).
pub fn read(v: &InstalledVersion) -> ModView {
    let bin = v.bin_dir();
    let loader = slot_loader(&bin);
    let overlay = Overlay::read(&choices_path(v));
    let catalog = ModCatalog::cached();
    let files = plugin_files(v);
    let read_file = |p: &str| std::fs::read_to_string(bin.join(p)).unwrap_or_default();
    let (assets_enabled, asset_patches) =
        asset_patches(&read_file(ASSETS), &read_file(ASSETS_OVERLAY));
    let dir = plugins_dir(v);
    let runtime_local = super::evr_runtime::local_plugins(&bin);
    let mut plugins = plugins(&overlay, &files, None, &catalog);
    // One moved into EVR-Runtime's local plugins shows there, not as a missing one here.
    plugins.retain(|p| {
        p.present
            || !runtime_local
                .iter()
                .any(|l| l.file.eq_ignore_ascii_case(&p.file))
    });
    for p in plugins.iter_mut().filter(|p| p.present) {
        p.settings = plugin_settings::read(&dir, p, catalog.entry_for(&p.file));
    }
    if let Some(why) = packs::overlay_refusal(&bin) {
        if let Some(p) = plugins
            .iter_mut()
            .find(|p| p.file.eq_ignore_ascii_case(packs::OVERLAY_PLUGIN))
        {
            p.status = Some(PluginStatus {
                file: p.file.clone(),
                name: p.name.clone(),
                version: p.version.clone(),
                error: why,
            });
        }
    }
    ModView {
        enabled: overlay.enabled(),
        plugins,
        loader,
        assets_enabled,
        asset_patches,
        local_plugins: overlay.local_plugins(),
        packs: overlay
            .packs()
            .into_iter()
            .map(|record| PackView {
                present: pack_present(v, &record),
                record,
            })
            .collect(),
        loads_early: true,
        repacked: overlay
            .packs()
            .iter()
            .find(|p| p.enabled)
            .is_some_and(|p| packs::changed_data(&bin, &p.content).is_some()),
        left_out: left_out(v),
        quarantined: overlay.quarantined(),
        runtime: (v.publisher_lock.is_none() && bin.ends_with("win10"))
            .then(|| super::evr_runtime::status(&bin)),
        runtime_local,
    }
}

/// The pack that is on in `v` whose game data isn't as it shipped (an older installer
/// repacked it, so it stays off): its name, and the manifest that changed. `None`: none,
/// or mods are off.
pub fn pack_data_changed(v: &InstalledVersion) -> Option<(String, String)> {
    let overlay = Overlay::read(&choices_path(v));
    if !overlay.enabled() {
        return None;
    }
    let pack = overlay.packs().into_iter().find(|p| p.enabled)?;
    if !pack_present(v, &pack) {
        return None;
    }
    packs::changed_data(&v.bin_dir(), &pack.content).map(|m| (pack.name, m))
}

/// Whether pack `rec`'s plugins and content pack are all in `v`.
fn pack_present(v: &InstalledVersion, rec: &PackRecord) -> bool {
    let dir = plugins_dir(v);
    rec.plugins.iter().all(|p| dir.join(p).is_file())
        && content_dir(v, &rec.content).join("content.json").is_file()
}

/// Where content pack `content` goes in `v`.
fn content_dir(v: &InstalledVersion, content: &str) -> PathBuf {
    v.bin_dir().join(packs::CONTENT).join(content)
}

/// The DLL file names in `dir`, sorted.
fn dlls_in(dir: &Path) -> Vec<String> {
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

/// Pure: the update's plugins: the DLLs in the folder the launcher didn't add, on, with
/// the catalogue's default arguments and whether the game needs them.
fn shipped(overlay: &Overlay, files: &[String], catalog: &ModCatalog) -> Vec<Entry> {
    let added = overlay.added();
    files
        .iter()
        .filter(|f| !added.iter().any(|a| a.file.eq_ignore_ascii_case(f)))
        .map(|f| {
            let known = catalog.entry_for(f);
            Entry {
                file: f.clone(),
                enabled: true,
                args: known.map(|m| m.args.clone()).unwrap_or_default(),
                required: known.is_some_and(|m| m.required),
                ..Default::default()
            }
        })
        .collect()
}

/// Pure: the plugins the page lists, and `config.yaml` names: the update's, then those
/// the launcher added, with its choices applied (a required one stays on).
pub fn plugins(
    overlay: &Overlay,
    files: &[String],
    status: Option<&Status>,
    catalog: &ModCatalog,
) -> Vec<Plugin> {
    let has = |f: &str| files.iter().any(|x| x.eq_ignore_ascii_case(f));
    let packs = overlay.packs();
    overlay
        .apply(shipped(overlay, files, catalog))
        .into_iter()
        .map(|e| {
            let source = match &e.launcher {
                Some(Added {
                    catalog_id: Some(id),
                    version,
                    ..
                }) => Source::Catalog {
                    id: id.clone(),
                    version: version.clone(),
                },
                Some(_) => Source::Local,
                None => Source::Shipped,
            };
            let known = catalog.entry_for(&e.file);
            let defaults = match &source {
                Source::Local => Map::new(),
                _ => known.map(|m| m.args.clone()).unwrap_or_default(),
            };
            let verified = match &source {
                Source::Catalog { .. } => true,
                Source::Shipped => {
                    known.is_some()
                        || e.file
                            .eq_ignore_ascii_case(crate::core::echoxr_hands::PLUGIN)
                }
                Source::Local => false,
            };
            // Required by its name, however it got there (the update, or added by hand).
            let mut e = e;
            e.required |= known.is_some_and(|m| m.required);
            let release = e.launcher.as_ref().is_some_and(|a| a.release);
            let mut p = plugin(e, source, defaults, has, status);
            p.verified = verified;
            p.release = release;
            p.pack = packs
                .iter()
                .find(|r| r.has_plugin(&p.file))
                .map(|r| r.name.clone());
            p
        })
        .collect()
}

fn plugin(
    e: Entry,
    source: Source,
    defaults: Map<String, Value>,
    has: impl Fn(&str) -> bool,
    status: Option<&Status>,
) -> Plugin {
    let st = status.and_then(|s| s.of(&e.file)).cloned();
    let stem = e
        .file
        .rsplit_once('.')
        .map_or(e.file.as_str(), |(s, _)| s)
        .to_string();
    let name = st
        .as_ref()
        .map(|s| s.name.clone())
        .filter(|n| !n.is_empty())
        .or_else(|| Some(e.name.clone()).filter(|n| !n.is_empty()))
        .unwrap_or(stem);
    Plugin {
        present: has(&e.file),
        name,
        version: st.as_ref().map(|s| s.version.clone()).unwrap_or_default(),
        added: e.launcher.is_some(),
        verified: false,
        source,
        enabled: e.enabled || e.required,
        required: e.required,
        args: e.args,
        defaults,
        status: st,
        settings: None,
        pack: None,
        release: false,
        file: e.file,
    }
}

/// What a start's preparation moved out of the player's way, for the window to say once.
static NOTICES: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// The notices since the last call.
pub fn take_notices() -> Vec<String> {
    std::mem::take(&mut *NOTICES.lock().unwrap_or_else(|e| e.into_inner()))
}

/// Downloads the stock `BugSplat64.dll` into `bin` from [`STOCK_BUGSPLAT_PRIMARY_URL`],
/// falling back to [`STOCK_BUGSPLAT_FALLBACK_URL`] when the primary CDN is unreachable.
/// Skips downloading if `bin/BugSplat64.dll` already matches the stock checksum.
pub fn ensure_stock_bugsplat(
    bin: &Path,
    cancel: &AtomicBool,
    on: &mut dyn FnMut(Step),
) -> Result<()> {
    if download::sha256_matches(&bin.join(SLOT), STOCK_SLOT_SHA256) {
        return Ok(());
    }
    on(Step::Status("Downloading stock BugSplat64.dll...".into()));
    download_stock_bugsplat_from(
        &[STOCK_BUGSPLAT_PRIMARY_URL, STOCK_BUGSPLAT_FALLBACK_URL],
        bin,
        cancel,
    )
}

/// Downloads stock `BugSplat64.dll` from the first reachable URL in `urls` and writes it
/// into `bin/BugSplat64.dll`.
pub(crate) fn download_stock_bugsplat_from(
    urls: &[&str],
    bin: &Path,
    cancel: &AtomicBool,
) -> Result<()> {
    use std::sync::atomic::Ordering;

    if !bin.is_dir() {
        bail!("Couldn't find the game's folder {}.", bin.display());
    }
    let dest = bin.join(SLOT);
    let tmp = bin.join(format!(".{SLOT}.{}.download", std::process::id()));
    let mut last_err = None;
    for &url in urls {
        if cancel.load(Ordering::Relaxed) {
            let _ = std::fs::remove_file(&tmp);
            return Err(crate::core::http::Cancelled.into());
        }
        let _ = std::fs::remove_file(&tmp);
        match crate::core::http::download_to(url, &tmp, Some(cancel)) {
            Ok(()) => {
                let bytes = match std::fs::read(&tmp) {
                    Ok(b) => b,
                    Err(e) => {
                        let _ = std::fs::remove_file(&tmp);
                        last_err = Some(anyhow::Error::new(e).context(format!("read {url}")));
                        continue;
                    }
                };
                if !bytes.starts_with(b"MZ") || is_nevr_binary(&bytes) {
                    let _ = std::fs::remove_file(&tmp);
                    tracing::warn!("stock {SLOT} from {url} is invalid; trying fallback");
                    last_err = Some(anyhow::anyhow!(
                        "Downloaded {SLOT} from {url} is not a valid stock DLL"
                    ));
                    continue;
                }
                if let Err(e) =
                    std::fs::rename(&tmp, &dest).or_else(|_| std::fs::write(&dest, &bytes))
                {
                    let _ = std::fs::remove_file(&tmp);
                    return Err(anyhow::Error::new(e).context(format!(
                        "Couldn't write {}. Please close Echo VR and try again.",
                        dest.display()
                    )));
                }
                let _ = std::fs::remove_file(&tmp);
                tracing::info!("stock {SLOT} downloaded from {url} into {}", bin.display());
                return Ok(());
            }
            Err(e) if crate::core::http::is_cancelled(&e) => {
                let _ = std::fs::remove_file(&tmp);
                return Err(e);
            }
            Err(e) => {
                let _ = std::fs::remove_file(&tmp);
                tracing::warn!("stock {SLOT} download from {url} failed: {e:#}");
                last_err = Some(e);
            }
        }
    }
    Err(last_err
        .unwrap_or_else(|| anyhow::anyhow!("No CDN URL configured for stock {SLOT}"))
        .context(format!("Couldn't download stock {SLOT}")))
}

/// Before starting `v`: puts EchoXR Hands' plugin into `plugins/` (or removes it), ensures
/// required catalogue mods are installed, applies any rollback blocks, and syncs active
/// plugins into `plugins-active/` for EchoLoader 2.
pub fn before_start(
    v: &InstalledVersion,
    hands: bool,
    servers: &Servers,
    holds: &BTreeMap<String, String>,
) -> Result<()> {
    let bin = v.bin_dir();
    // EchoXR Hands' plugin in plugins/ for this start, or out of it; EchoLoader's list follows.
    if let Err(e) = crate::core::echoxr_hands::apply(&bin, hands) {
        tracing::warn!("hand tracking: {e:#}");
    }
    // What the game needs from the catalogue (it doesn't come with the update): in place.
    if let Err(e) = ensure_required(v, &ModCatalog::cached(), holds) {
        tracing::warn!("required mods: {e:#}");
    }
    // Blocks as release.echovr.de has them now (else as kept last): one takes effect at the
    // next start, not only after the next update check.
    let rollback = if cfg!(test) {
        super::goback::Rollback::cached()
    } else {
        super::goback::Rollback::load()
    };
    apply_blocks(v, &rollback);
    prepare(v, servers)
}

/// What the tray said while the window was closed ([`say`]), for the window to say too.
const TRAY_NOTICES: &str = "tray-notices.json";

/// Keeps `text` in the notices at `path` (the newest 20), for [`take_kept_notices`].
fn keep_notice(path: &Path, text: &str) {
    let mut list = read_kept(path);
    if !list.iter().any(|t| t == text) {
        list.push(text.to_string());
    }
    let start = list.len().saturating_sub(20);
    if let Ok(t) = serde_json::to_string(&list[start..]) {
        let _ = std::fs::write(path, t);
    }
}

fn read_kept(path: &Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

/// The notices kept at `path`, which are gone from it then.
fn take_kept(path: &Path) -> Vec<String> {
    let list = read_kept(path);
    let _ = std::fs::remove_file(path);
    list
}

/// What the tray said while the window was closed (a mod blocked and gone back, say): the
/// window says it once when it opens, also when desktop notifications are off.
pub fn take_kept_notices() -> Vec<String> {
    take_kept(&crate::core::paths::data_dir().join(TRAY_NOTICES))
}

/// Says `text` once per launcher run in the status bar ([`take_notices`]); in the tray (its
/// keeper prepares a start too), as a desktop notification, unless they're off, and kept
/// for the window ([`take_kept_notices`]).
fn say(text: String) {
    static SAID: std::sync::Mutex<BTreeSet<String>> = std::sync::Mutex::new(BTreeSet::new());
    if !SAID
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(text.clone())
    {
        return;
    }
    let tray = std::env::args().nth(1).as_deref() == Some(crate::core::tray::FLAG);
    if tray && !cfg!(test) {
        if super::store::LauncherState::load().desktop_notifications {
            crate::core::desktop_notify::show("Echo VR mods", &text);
        }
        keep_notice(&crate::core::paths::data_dir().join(TRAY_NOTICES), &text);
        return;
    }
    NOTICES.lock().unwrap_or_else(|e| e.into_inner()).push(text);
}

/// Before a start: every mod of `v` whose version is blocked ([`super::goback::Block`]) goes
/// back to the newest version that isn't (a kept copy, else from the history). Where there
/// is none it stays out of the start ([`config_lines`] leaves it out); a block that removes
/// sets its file aside too ([`QUARANTINE`]). A pack's plugins only stay out.
pub fn apply_blocks(v: &InstalledVersion, rollback: &super::goback::Rollback) {
    apply_blocks_with(v, rollback, &super::history::History::load, &say)
}

/// [`apply_blocks`] with the history from `history` (read only when a block needs it),
/// telling the player through `say`.
fn apply_blocks_with(
    v: &InstalledVersion,
    rollback: &super::goback::Rollback,
    history: &dyn Fn() -> Option<super::history::History>,
    say: &dyn Fn(String),
) {
    if rollback.blocked.is_empty() {
        return;
    }
    let overlay = Overlay::read(&choices_path(v));
    let in_pack = |file: &str| overlay.packs().iter().any(|r| r.has_plugin(file));
    for a in overlay.added() {
        let (Some(l), false) = (a.launcher.clone(), in_pack(&a.file)) else {
            continue;
        };
        let Some(id) = l.catalog_id.clone() else {
            continue;
        };
        let Some(block) = rollback.block_for(Some(&id), &a.file, &l.version, a.sha256.as_deref())
        else {
            continue;
        };
        if !plugins_dir(v).join(&a.file).is_file() {
            continue;
        }
        let name = if a.name.is_empty() {
            id.clone()
        } else {
            a.name.clone()
        };
        let note = if block.note.is_empty() {
            "a serious problem".to_string()
        } else {
            block.note.clone()
        };
        let blocked = |ver: &str| rollback.block_for(Some(&id), &a.file, ver, None).is_some();
        // A kept copy only when it is older (going back never means a newer prerelease).
        let older = |ver: &str| match (
            crate::core::semver::Version::parse(ver),
            crate::core::semver::Version::parse(&l.version),
        ) {
            (Some(k), Some(now)) => k < now,
            _ => true,
        };
        let kept = previous(v).into_iter().find(|p| {
            p.file.eq_ignore_ascii_case(&a.file) && !blocked(&p.before) && older(&p.before)
        });
        let went = match kept {
            Some(_) => go_back(v, &a.file)
                .map_err(|e| tracing::warn!("{name}: going back: {e:#}"))
                .ok(),
            None => history()
                .and_then(|h| {
                    h.mod_newest_below(&id, &l.version, |e| {
                        !blocked(&e.version) && super::goback::may_go_back_to(&id, &e.version)
                    })
                })
                .and_then(|e| {
                    go_back_to(v, &a.file, &e, &AtomicBool::new(false), &mut |_| {})
                        .map_err(|err| {
                            tracing::warn!("{name}: going back to {}: {err:#}", e.version)
                        })
                        .ok()
                        .map(|_| e.version)
                }),
        };
        match went {
            Some(_) => {
                let now = Overlay::read(&choices_path(v))
                    .added()
                    .into_iter()
                    .find(|x| x.file.eq_ignore_ascii_case(&a.file))
                    .and_then(|x| x.launcher.map(|l| l.version))
                    .unwrap_or_default();
                tracing::info!("{name} {} is blocked ({note}): back to {now}", l.version);
                say(format!(
                    "{name} {} is blocked ({note}): back to {now}",
                    l.version
                ));
            }
            None if block.removes() => match quarantine(v, &a.file, &id, &l.version, &note) {
                Ok(()) => say(format!(
                    "{name} {} is blocked ({note}): its file is set aside",
                    l.version
                )),
                Err(e) => tracing::warn!("{name}: setting it aside: {e:#}"),
            },
            None => say(format!(
                "{name} {} is blocked ({note}): it stays off",
                l.version
            )),
        }
    }
}

/// Whether catalogue entry `m` can go into `v` without asking the player (`plugins`: what
/// `v` has): no block covers it, every mod it needs is there and on in a version it takes,
/// and it conflicts with no mod that's on. `Some(why)` otherwise: the Mods page asks
/// (Get, Update), and the update check and Play's update leave it to that.
pub fn needs_ok(
    _v: &InstalledVersion,
    plugins: &[Plugin],
    m: &ModEntry,
    rollback: &super::goback::Rollback,
) -> Option<String> {
    needs_ok_with(plugins, m, rollback)
}

/// Pure: [`needs_ok`] without filesystem access.
fn needs_ok_with(
    plugins: &[Plugin],
    m: &ModEntry,
    rollback: &super::goback::Rollback,
) -> Option<String> {
    if rollback.blocks_entry(m).is_some() {
        return Some(format!("{} {} is blocked", m.name, m.version));
    }
    let on = |id: &str| {
        plugins.iter().find_map(|p| match &p.source {
            Source::Catalog { id: i, version } if i == id && p.enabled && p.present => {
                Some(version)
            }
            _ => None,
        })
    };
    for dep in &m.requires.mods {
        let range = if dep.version.is_empty() {
            "*"
        } else {
            &dep.version
        };
        match on(&dep.id) {
            Some(have) if crate::core::semver::in_range(have, range, true) => {}
            _ => return Some(format!("{} {} needs {} {range}", m.name, m.version, dep.id)),
        }
    }
    if let Some(c) = m.conflicts.iter().find(|c| on(c).is_some()) {
        return Some(format!("{} {} can't run beside {c}", m.name, m.version));
    }
    None
}

/// The names of `v`'s installed mods that need mod `id` (as their install noted).
pub fn dependents(v: &InstalledVersion, id: &str) -> Vec<String> {
    Overlay::read(&choices_path(v))
        .added()
        .into_iter()
        .filter(|a| {
            a.launcher
                .as_ref()
                .is_some_and(|l| l.requires.mods.iter().any(|d| d.id == id))
        })
        .map(|a| if a.name.is_empty() { a.file } else { a.name })
        .collect()
}

/// The overlay's key for [`Runs`].
const RUNS: &str = "runs";

/// A start that ends sooner than this after Echo VR came up counts as ending early.
pub const EARLY_EXIT: std::time::Duration = std::time::Duration::from_secs(90);

/// The mods changed since `v` last ran longer than [`EARLY_EXIT`], and how many starts
/// since ended early: twice, and the Mods page asks about those mods.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Runs {
    pub changed: Vec<String>,
    pub early: u32,
}

/// Notes how long a start of `v` ran: an early end after a mod changed counts, a longer
/// run means the changes are fine.
pub fn record_run(v: &InstalledVersion, ran: std::time::Duration) -> Result<()> {
    edit_overlay(v, |o| {
        let mut r = o.runs();
        if ran >= EARLY_EXIT {
            r = Runs::default();
        } else if !r.changed.is_empty() {
            r.early += 1;
        }
        o.set_runs(&r);
    })
}

/// The mods `v`'s starts kept ending early since (files): twice or more, after they changed.
pub fn crash_suspects(v: &InstalledVersion) -> Vec<String> {
    let r = Overlay::read(&choices_path(v)).runs();
    if r.early >= 2 {
        r.changed
    } else {
        Vec::new()
    }
}

/// The player looked at the suspects and keeps them: counted afresh from the next change.
pub fn forget_runs(v: &InstalledVersion) -> Result<()> {
    edit_overlay(v, |o| o.set_runs(&Runs::default()))
}

/// Where a blocked mod's file is set aside: `_local/quarantine/<file>`.
pub const QUARANTINE: &str = "quarantine";

/// A file set aside: what it was, and why.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Quarantined {
    pub id: String,
    pub version: String,
    pub note: String,
}

fn quarantine_dir(v: &InstalledVersion) -> PathBuf {
    choices_path(v)
        .parent()
        .map(|p| p.join(QUARANTINE))
        .unwrap_or_default()
}

/// Moves `file` out of `v`'s plugins into the quarantine, noted in the overlay.
fn quarantine(v: &InstalledVersion, file: &str, id: &str, version: &str, note: &str) -> Result<()> {
    let dir = quarantine_dir(v);
    std::fs::create_dir_all(&dir)?;
    std::fs::rename(plugins_dir(v).join(file), dir.join(file))
        .with_context(|| format!("move {file} aside"))?;
    edit_overlay(v, |o| {
        o.set_quarantined(
            file,
            Some(&Quarantined {
                id: id.into(),
                version: version.into(),
                note: note.into(),
            }),
        )
    })
}

/// Whether the block that set `file` (as `q` noted it) aside is lifted now: no block covers
/// that version and that very file (by its checksum).
pub fn quarantine_lifted(v: &InstalledVersion, file: &str, q: &Quarantined) -> bool {
    let sha = download::sha256_file(&quarantine_dir(v).join(file)).ok();
    super::goback::Rollback::cached()
        .block_for(Some(&q.id), file, &q.version, sha.as_deref())
        .is_none()
}

/// Puts a quarantined `file` back (Mods page → Restore, once its block is lifted). Never
/// over a file that's there (another version installed since).
pub fn restore_quarantined(v: &InstalledVersion, file: &str) -> Result<()> {
    let from = quarantine_dir(v).join(file);
    let to = plugins_dir(v).join(file);
    if to.exists() {
        let _ = std::fs::remove_file(&from);
        edit_overlay(v, |o| o.set_quarantined(file, None))?;
        bail!("Another version of {file} is installed now: that one stays.");
    }
    std::fs::rename(&from, &to).with_context(|| format!("put {file} back"))?;
    edit_overlay(v, |o| o.set_quarantined(file, None))
}

/// Why a plugin stayed out of the last start (Mods page).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct LeftOut {
    pub file: String,
    pub reason: String,
}

/// What the last start left out of `v`, and why: `_local/launcher-left-out.json`.
fn left_out_path(v: &InstalledVersion) -> PathBuf {
    choices_path(v).with_file_name("launcher-left-out.json")
}

/// What the last start left out of `v`: file (lowercase) → why.
pub fn left_out(v: &InstalledVersion) -> BTreeMap<String, String> {
    std::fs::read_to_string(left_out_path(v))
        .ok()
        .and_then(|t| serde_json::from_str::<Vec<LeftOut>>(&t).ok())
        .unwrap_or_default()
        .into_iter()
        .map(|l| (l.file.to_ascii_lowercase(), l.reason))
        .collect()
}

/// The catalogue version the launcher installed plugin `file` of `v` as, if it did, and
/// the file still is what it placed.
fn installed_version(v: &InstalledVersion, file: &str) -> Option<String> {
    let added = Overlay::read(&choices_path(v))
        .added()
        .into_iter()
        .find(|a| a.file.eq_ignore_ascii_case(file))?;
    let sha = added.sha256.as_deref()?;
    let launcher = added.launcher?;
    (!launcher.local && download::sha256_matches(&plugins_dir(v).join(file), sha))
        .then_some(launcher.version)
}

/// Installs the catalogue's required mods that don't come with the community update (a
/// file `v` lacks, or one that isn't the catalogue's version), as the Mods page would. One
/// the player went back from (`holds`, [`super::goback`]) stays at the version gone back
/// to while its file is there.
pub fn ensure_required(
    v: &InstalledVersion,
    catalog: &ModCatalog,
    holds: &BTreeMap<String, String>,
) -> Result<()> {
    let plugins = plugins_dir(v);
    for e in catalog
        .mods
        .iter()
        .filter(|e| e.required && e.downloadable())
    {
        let current = match (&e.release, e.sha256.as_deref()) {
            // A release has no one checksum (signing changes the DLL): it is the file the
            // launcher placed for this version.
            (Some(_), _) => installed_version(v, &e.file).is_some_and(|have| have == e.version),
            (None, Some(sha)) => download::sha256_matches(&plugins.join(&e.file), sha),
            (None, None) => continue,
        };
        if current && plugins.join(&e.file).is_file() {
            continue;
        }
        let part = super::goback::Part::Mod {
            version: v.id.clone(),
            file: e.file.clone(),
        };
        if plugins.join(&e.file).is_file() && super::goback::held(holds, &part, &e.version) {
            tracing::info!(
                "{} {} is held (gone back from): left as it is",
                e.name,
                e.version
            );
            continue;
        }
        tracing::info!("{} is required: installing {}", e.name, e.version);
        install(v, e, &AtomicBool::new(false), &mut |_| {})?;
    }
    Ok(())
}

/// Before a start: mirrors active plugins from `plugins/` into `plugins-active/` and
/// writes `echoloader.local.json` for EchoLoader 2, plus `_local/config.json` when a
/// pack or launcher plugin points at a custom Nakama server. With mods off only the
/// required plugins are mirrored (NvrAssetPatches then loads only its required patches).
/// A plugin the launcher added whose file no longer matches the checksum it noted is
/// left out. EchoRelay's patch stays when it is there: `ready` puts it in for Flat, and
/// takes it out again.
pub fn prepare(v: &InstalledVersion, servers: &Servers) -> Result<()> {
    let overlay = Overlay::read(&choices_path(v));
    let catalog = ModCatalog::cached();
    let local = overlay.local_plugins();
    let rollback = super::goback::Rollback::cached();
    let served = if overlay.enabled() {
        served_pack(v, &overlay, &rollback)
    } else {
        None
    };
    // A pack that plays on a server of its own: that server, with its account, for this
    // start; else the server a launcher plugin set.
    let backend = served
        .as_ref()
        .and_then(|p| servers.packs.get(&p.id))
        .and_then(backend_of)
        .or_else(|| servers.game.as_ref().and_then(backend_of));
    if let Some(backend) = &backend {
        super::relay::write_nakama_config(v, backend)?;
    } else {
        super::relay::leave_custom_config(v)?;
    }
    let (lines, left) = config_lines(v, &overlay, &catalog, local, served.as_ref(), &rollback);
    if let Err(e) = write_json(
        &left_out_path(v),
        &serde_json::to_value(&left).unwrap_or_default(),
    ) {
        tracing::warn!("why plugins were left out not kept: {e:#}");
    }
    super::relay::sync_live_mods(v, &lines, true)
}

/// Before starting the live build `v` on an EchoRelay server: applies EchoXR Hands,
/// installs required mods, applies rollback blocks, and syncs active mods into
/// `plugins-active/` alongside EchoRelay's patch.
pub fn before_echorelay_start(
    v: &InstalledVersion,
    hands: bool,
    holds: &BTreeMap<String, String>,
) -> Result<()> {
    if let Err(e) = crate::core::echoxr_hands::apply(&v.bin_dir(), hands) {
        tracing::warn!("hand tracking: {e:#}");
    }
    if let Err(e) = ensure_required(v, &ModCatalog::cached(), holds) {
        tracing::warn!("required mods: {e:#}");
    }
    let rollback = if cfg!(test) {
        super::goback::Rollback::cached()
    } else {
        super::goback::Rollback::load()
    };
    apply_blocks(v, &rollback);
    let (lines, left) = echorelay_plugins(v, &rollback);
    if let Err(e) = write_json(
        &left_out_path(v),
        &serde_json::to_value(&left).unwrap_or_default(),
    ) {
        tracing::warn!("why plugins were left out not kept: {e:#}");
    }
    super::relay::sync_live_mods(v, &lines, true)
}

/// The plugins the live build `v` loads on an EchoRelay server.
fn echorelay_plugins(
    v: &InstalledVersion,
    rollback: &super::goback::Rollback,
) -> (Vec<PluginLine>, Vec<LeftOut>) {
    let overlay = Overlay::read(&choices_path(v));
    let served = if overlay.enabled() {
        served_pack(v, &overlay, rollback)
    } else {
        None
    };
    let catalog = ModCatalog::cached();
    config_lines(
        v,
        &overlay,
        &catalog,
        overlay.local_plugins(),
        served.as_ref(),
        rollback,
    )
}

/// The content packs installed in `v` (on or off), as the Mods page lists them.
pub fn installed_packs(v: &InstalledVersion) -> Vec<PackRecord> {
    Overlay::read(&choices_path(v)).packs()
}

/// The servers a start may play on instead of EchoVRCE: the content packs' own (Settings,
/// by the pack's id), and the one a launcher plugin set. A pack that is on plays on its
/// own first.
#[derive(Debug, Clone, Default)]
pub struct Servers {
    pub packs: BTreeMap<String, PackServer>,
    pub game: Option<PackServer>,
}

impl Servers {
    pub fn of(state: &LauncherState) -> Servers {
        Servers {
            packs: state.pack_servers.clone(),
            // An EchoRelay server uses its own patch and config format.
            game: state
                .game_server
                .as_ref()
                .filter(|g| g.echorelay().is_none())
                .map(|g| g.server.clone()),
        }
    }
}

/// The EchoRelay server (its `host:port`, and the account there) the live build `v` plays
/// on, when a plugin chose one. A content pack that is on with a Nakama server of its own
/// takes priority.
pub fn echorelay_for(
    state: &LauncherState,
    v: &InstalledVersion,
) -> Option<(String, RelayAccount)> {
    if v.publisher_lock.is_some() {
        return None;
    }
    let relay = state.game_server.as_ref()?.echorelay()?;
    let overlay = Overlay::read(&choices_path(v));
    let pack_server = overlay.enabled()
        && overlay
            .packs()
            .iter()
            .any(|p| p.enabled && state.pack_servers.get(&p.id).and_then(backend_of).is_some());
    (!pack_server).then_some(relay)
}

/// Pure: the server `s` stands for, when it names one (an empty address: default config).
pub fn backend_of(s: &PackServer) -> Option<Backend> {
    let key = s.server_key.trim();
    let ws = socket_uri(&s.address, key)?;
    Some(Backend {
        http_uri: http_uri(&ws).unwrap_or_default(),
        socket_uri: ws,
        server_key: key.to_string(),
        discord_id: s.discord_id.trim().to_string(),
        password: s.password.clone(),
    })
}

fn config_lines(
    v: &InstalledVersion,
    overlay: &Overlay,
    catalog: &ModCatalog,
    local: bool,
    served: Option<&PackRecord>,
    rollback: &super::goback::Rollback,
) -> (Vec<PluginLine>, Vec<LeftOut>) {
    let mods_on = overlay.enabled();
    let added = overlay.added();
    let all_packs = overlay.packs();
    let all = plugins(overlay, &plugin_files(v), None, catalog);
    // What the community update noted for the plugins it brought ([`shipped_still_verified`]).
    let shipped = shipped_note(v);
    let noted = |file: &str| {
        added
            .iter()
            .find(|a| a.file.eq_ignore_ascii_case(file))
            .and_then(|a| a.launcher.clone())
            .unwrap_or_default()
    };
    let name_of = |id: &str| {
        all.iter()
            .find(|q| matches!(&q.source, Source::Catalog { id: i, .. } if i == id))
            .map(|q| q.name.clone())
            .filter(|n| !n.is_empty())
            .or_else(|| {
                catalog
                    .mods
                    .iter()
                    .find(|m| m.id == id)
                    .map(|m| m.name.clone())
            })
            .unwrap_or_else(|| id.to_string())
    };
    // Why each plugin stays out (by file), and which are silently not listed.
    let mut out: BTreeMap<String, String> = BTreeMap::new();
    let mut unlisted: BTreeSet<String> = BTreeSet::new();
    let key = |file: &str| file.to_ascii_lowercase();
    // The catalogue mods that would load (on, and nothing but what they need against them):
    // (file, id, version), in load order.
    let mut loading: Vec<(String, String, String)> = Vec::new();
    for p in &all {
        if !p.present || !(mods_on || p.required) {
            unlisted.insert(key(&p.file));
            continue;
        }
        // The overlay is listed for the pack it serves, and the pack's plugins with it;
        // without a pack served neither (a pack's plugins without its game data would
        // run on stock data).
        let overlay_plugin = p.file.eq_ignore_ascii_case(packs::OVERLAY_PLUGIN);
        if (overlay_plugin && served.is_none())
            || all_packs
                .iter()
                .find(|r| r.has_plugin(&p.file))
                .is_some_and(|r| served.is_none_or(|s| s.id != r.id))
        {
            unlisted.insert(key(&p.file));
            continue;
        }
        if !p.verified && !local {
            out.insert(
                key(&p.file),
                "Not verified, and local plugins are off".into(),
            );
            continue;
        }
        if p.source == Source::Shipped && !local {
            let have = download::sha256_file(&plugins_dir(v).join(&p.file)).unwrap_or_default();
            if !shipped_still_verified(&p.file, &have, shipped.as_ref(), catalog) {
                tracing::warn!(
                    "{}: not the file the update or the catalogue has (changed by hand?), and local plugins are off: left out",
                    p.file
                );
                out.insert(
                    key(&p.file),
                    "Not the file the update brought (changed by hand?), and local plugins are off"
                        .into(),
                );
                continue;
            }
        }
        let pinned = added
            .iter()
            .find(|a| a.file.eq_ignore_ascii_case(&p.file))
            .and_then(|a| a.sha256.clone());
        if let Some(want) = &pinned {
            let have = download::sha256_file(&plugins_dir(v).join(&p.file)).unwrap_or_default();
            if !have.eq_ignore_ascii_case(want) {
                out.insert(
                    key(&p.file),
                    "Its file changed since it was installed: Reinstall puts it right".into(),
                );
                continue;
            }
        }
        if let Source::Catalog { id, version } = &p.source {
            if let Some(b) = rollback.block_for(Some(id), &p.file, version, pinned.as_deref()) {
                let note = if b.note.is_empty() {
                    "a serious problem"
                } else {
                    &b.note
                };
                out.insert(key(&p.file), format!("Blocked: {note}"));
                continue;
            }
            if p.enabled {
                loading.push((p.file.clone(), id.clone(), version.clone()));
            }
        }
    }
    // A conflict leaves out the mod that declares it (its own metadata; of two that declare
    // each other, the later one).
    if mods_on {
        let mut gone: Vec<(String, String)> = Vec::new();
        for (i, (file, id, _)) in loading.iter().enumerate() {
            let mine = noted(file).conflicts;
            let clash = loading.iter().enumerate().find(|(j, (_, other, _))| {
                *j != i
                    && other != id
                    && mine.contains(other)
                    && !gone.iter().any(|(_, g)| g == other)
                    && (*j < i || !noted(&loading[*j].0).conflicts.contains(id))
            });
            if let Some((_, (_, other, _))) = clash {
                gone.push((file.clone(), id.clone()));
                out.insert(
                    key(file),
                    format!("Can't run beside {}: turn one of them off", name_of(other)),
                );
            }
        }
        loading.retain(|(f, ..)| !gone.iter().any(|(g, _)| g == f));
    }
    // What each needs on beside it, until nothing more drops out (one left out can leave
    // out what needs it).
    if mods_on {
        loop {
            let on: BTreeMap<&str, &str> = loading
                .iter()
                .map(|(_, id, version)| (id.as_str(), version.as_str()))
                .collect();
            let blocked_ids: BTreeSet<String> = all
                .iter()
                .filter_map(|q| match &q.source {
                    Source::Catalog { id, version }
                        if rollback
                            .block_for(Some(id), &q.file, version, None)
                            .is_some() =>
                    {
                        Some(id.clone())
                    }
                    _ => None,
                })
                .collect();
            let dropped: Vec<(String, String)> = loading
                .iter()
                .filter_map(|(file, _, _)| {
                    noted(file).requires.mods.iter().find_map(|dep| {
                        let name = name_of(&dep.id);
                        let range = if dep.version.is_empty() {
                            "*"
                        } else {
                            &dep.version
                        };
                        match on.get(dep.id.as_str()) {
                            None if blocked_ids.contains(&dep.id) => Some((
                                file.clone(),
                                format!("Waiting for {name}, which is blocked"),
                            )),
                            None => Some((
                                file.clone(),
                                format!("Waiting for {name}: install it and turn it on"),
                            )),
                            // A prerelease of it counts too (whoever tries it asked for it).
                            Some(have) if !crate::core::semver::in_range(have, range, true) => {
                                Some((
                                    file.clone(),
                                    format!("Needs {name} {range} (it has {have}): update {name}"),
                                ))
                            }
                            Some(_) => None,
                        }
                    })
                })
                .collect();
            if dropped.is_empty() {
                break;
            }
            for (file, why) in dropped {
                out.insert(key(&file), why);
                loading.retain(|(f, ..)| *f != file);
            }
        }
    }
    let mut lines: Vec<PluginLine> = Vec::new();
    let mut left = Vec::new();
    for p in all {
        if unlisted.contains(&key(&p.file)) {
            continue;
        }
        if let Some(reason) = out.get(&key(&p.file)) {
            tracing::info!("{}: left out: {reason}", p.file);
            left.push(LeftOut {
                file: p.file.clone(),
                reason: reason.clone(),
            });
            continue;
        }
        let overlay_plugin = p.file.eq_ignore_ascii_case(packs::OVERLAY_PLUGIN);
        let mut args = p.args;
        if !mods_on && p.file.eq_ignore_ascii_case(ASSET_PLUGIN) {
            // An older build loads every patch whatever it's told: none of it, then.
            if !knows_required_only(&plugins_dir(v).join(&p.file)) {
                continue;
            }
            args.insert("required_only".into(), Value::String("true".into()));
        }
        let mut enabled = p.enabled;
        if let Some(pack) = served.filter(|_| overlay_plugin) {
            args.insert("active".into(), Value::String(pack.content.clone()));
            enabled = true;
        }
        lines.push(PluginLine {
            file: p.file,
            enabled,
            args,
        });
    }
    (lines, left)
}

/// The pack served at this start: the first one on, when its files are all there, the
/// overlay plugin is there, and the game data it replaces is as it shipped. EchoLoader 2
/// loads every plugin before game code runs, so the overlay always loads early.
fn served_pack(
    v: &InstalledVersion,
    overlay: &Overlay,
    rollback: &super::goback::Rollback,
) -> Option<PackRecord> {
    let pack = overlay.packs().into_iter().find(|p| p.enabled)?;
    let bin = v.bin_dir();
    // A blocked pack serves nothing: neither its game data nor its plugins.
    if let Some(b) = rollback.block_for(Some(&pack.id), "", &pack.version, None) {
        tracing::warn!(
            "{} {} is blocked ({}): left out",
            pack.name,
            pack.version,
            b.note
        );
        return None;
    }
    if !pack_present(v, &pack) {
        tracing::warn!("{}: its files aren't all there: left out", pack.name);
        return None;
    }
    if !plugins_dir(v).join(packs::OVERLAY_PLUGIN).is_file() {
        tracing::warn!(
            "{}: {} isn't there to serve it: left out",
            pack.name,
            packs::OVERLAY_PLUGIN
        );
        return None;
    }
    // The overlay would refuse it, and the pack's plugins would run on stock data.
    if let Some(manifest) = packs::changed_data(&bin, &pack.content) {
        tracing::warn!(
            "{}: the game's data isn't as it shipped (manifest {manifest}): left out; repairing the game files puts it back",
            pack.name
        );
        return None;
    }
    Some(pack)
}

/// Whether the NvrAssetPatches build at `path` takes `required_only` (1.2.0 on).
fn knows_required_only(path: &Path) -> bool {
    std::fs::read(path).is_ok_and(|b| contains(&b, b"required_only"))
}

/// Mods on or off for `v` (the overlay's "start without mods").
pub fn set_enabled(v: &InstalledVersion, on: bool) -> Result<()> {
    edit_overlay(v, |o| o.set_enabled(on))
}

/// Unverified local plugins on or off for `v`.
pub fn set_local_plugins(v: &InstalledVersion, on: bool) -> Result<()> {
    edit_overlay(v, |o| o.set_local_plugins(on))
}

/// `file` on or off (a required plugin can't go off). A pack's plugin turns its whole
/// pack on or off.
pub fn set_plugin_enabled(v: &InstalledVersion, file: &str, on: bool) -> Result<()> {
    if let Some(pack) = Overlay::read(&choices_path(v)).pack_of(file) {
        return set_pack_enabled(v, &pack.id, on);
    }
    if !on
        && ModCatalog::cached()
            .entry_for(file)
            .is_some_and(|m| m.required)
    {
        bail!("{file} is needed by the game: it can't be turned off.");
    }
    edit_overlay(v, |o| o.set_plugin_enabled(file, on))
}

/// Pack `id` on or off: its plugins and its content pack together.
pub fn set_pack_enabled(v: &InstalledVersion, id: &str, on: bool) -> Result<()> {
    edit_overlay(v, |o| {
        if let Some(mut pack) = o.packs().into_iter().find(|p| p.id == id) {
            for p in &pack.plugins {
                o.set_plugin_enabled(p, on);
            }
            pack.enabled = on;
            o.set_pack(&pack);
        }
    })
}

/// Puts `file`'s arguments back to its defaults: the catalogue's, none for a DLL added
/// from disk (as [`plugins`] shows them).
pub fn reset_args(v: &InstalledVersion, file: &str) -> Result<()> {
    let local = Overlay::read(&choices_path(v))
        .added()
        .iter()
        .any(|a| a.file.eq_ignore_ascii_case(file) && a.launcher.as_ref().is_some_and(|l| l.local));
    let defaults = if local {
        Map::new()
    } else {
        ModCatalog::cached()
            .entry_for(file)
            .map(|m| m.args.clone())
            .unwrap_or_default()
    };
    edit_overlay(v, |o| o.reset_args(file, &defaults))
}

/// `file`'s arguments.
pub fn set_args(v: &InstalledVersion, file: &str, args: &BTreeMap<String, String>) -> Result<()> {
    edit_overlay(v, |o| o.set_args(file, args))
}

/// Some of `file`'s arguments (key, value), the others as they are.
pub fn set_some_args(v: &InstalledVersion, file: &str, some: &[(String, String)]) -> Result<()> {
    let o = Overlay::read(&choices_path(v));
    let mut args = o
        .apply(shipped(&o, &plugin_files(v), &ModCatalog::cached()))
        .into_iter()
        .find(|e| e.file.eq_ignore_ascii_case(file))
        .map(|e| strings(&e.args))
        .unwrap_or_default();
    for (k, val) in some {
        args.insert(k.clone(), val.clone());
    }
    set_args(v, file, &args)
}

fn edit_overlay(v: &InstalledVersion, f: impl FnOnce(&mut Overlay)) -> Result<()> {
    let path = choices_path(v);
    let mut o = Overlay::read(&path);
    f(&mut o);
    o.prune(&shipped(&o, &plugin_files(v), &ModCatalog::cached()));
    if !o.is_empty() {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
        }
    }
    write_or_remove(&path, o.is_empty(), || o.write(&path))
}

/// Writes an overlay, or deletes it when it holds no choice any more.
fn write_or_remove(path: &Path, empty: bool, write: impl FnOnce() -> Result<()>) -> Result<()> {
    if !empty {
        return write();
    }
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(e).with_context(|| format!("Couldn't remove {}", path.display()))
        }
        _ => Ok(()),
    }
}

/// Asset patch `label` on or off (`None`: all of them).
pub fn set_asset_patch(v: &InstalledVersion, label: Option<&str>, on: bool) -> Result<()> {
    let bin = v.bin_dir();
    let path = bin.join(ASSETS_OVERLAY);
    let text = std::fs::read_to_string(&path).unwrap_or_default();
    let manifest = std::fs::read_to_string(bin.join(ASSETS)).unwrap_or_default();
    let o = set_asset(&manifest, &text, label, on);
    let empty = o
        .as_object()
        .is_none_or(|m| m.keys().all(|k| k == "version"));
    write_or_remove(&path, empty, || write_json(&path, &o))
}

/// Pure: whether `name` is a plugin file name the launcher takes (no folders).
pub fn is_plugin_file(name: &str) -> bool {
    name.len() <= 64
        && !name.starts_with('.')
        && name.to_ascii_lowercase().ends_with(".dll")
        && name.len() > 4
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
}

/// Puts `src` into `v`'s plugins folder as `file` (staged beside it, then renamed).
fn place(v: &InstalledVersion, src: &Path, file: &str) -> Result<()> {
    let dir = plugins_dir(v);
    std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    let target = dir.join(file);
    let staged = dir.join(format!(".{file}.download"));
    std::fs::copy(src, &staged).with_context(|| format!("Couldn't copy into {}", dir.display()))?;
    std::fs::rename(&staged, &target).map_err(|e| {
        let _ = std::fs::remove_file(&staged);
        if crate::core::pc_update::is_locked(&e) {
            anyhow::anyhow!(
                "Couldn't replace {file}: Echo VR uses it. Close Echo VR and try again."
            )
        } else {
            anyhow::Error::from(e).context(format!("replace {}", target.display()))
        }
    })
}

/// A file the update ships (or one in the folder the launcher didn't put there) can't be
/// replaced by one it installs.
fn check_free(v: &InstalledVersion, file: &str) -> Result<()> {
    let view = read(v);
    if let Some(p) = view
        .plugins
        .iter()
        .find(|p| p.file.eq_ignore_ascii_case(file) && p.present && !p.removable())
    {
        bail!(
            "{} already has a plugin named {file} ({}). Remove it first, or rename the file.",
            v.name,
            p.name
        );
    }
    Ok(())
}

/// Installs mod `e` into `v`: downloaded, checked against its checksum, put into the
/// plugins folder and added (on) with that checksum, which [`prepare`] checks again.
pub fn install(
    v: &InstalledVersion,
    e: &ModEntry,
    cancel: &AtomicBool,
    on: &mut dyn FnMut(Step),
) -> Result<()> {
    if let Some(spec) = &e.pack {
        return install_pack(v, e, spec, cancel, on);
    }
    if let Some(spec) = &e.release {
        return install_release(v, e, spec, cancel, on);
    }
    let Some(sha) = e.sha256.as_deref().filter(|_| e.downloadable()) else {
        bail!(
            "{} can't be downloaded: it comes with the community update.",
            e.name
        );
    };
    check_free(v, &e.file)?;
    on(Step::Status(format!("Downloading {}...", e.name)));
    let file = download::fetch_pinned(
        &e.url,
        &paths::downloads_dir().join("mods"),
        &e.file,
        sha,
        cancel,
        &mut |p| {
            if let download::Progress::Percent(p) = p {
                on(Step::Percent(p));
            }
        },
    )?;
    on(Step::Status(format!("Installing {}...", e.name)));
    keep_previous(v, &e.file, &e.version);
    place(v, &file, &e.file)?;
    let _ = std::fs::remove_file(&file);
    // A blocked copy set aside before is done with: this one replaces it.
    let _ = std::fs::remove_file(quarantine_dir(v).join(&e.file));
    edit_overlay(v, |o| {
        o.add(&Entry {
            file: e.file.clone(),
            name: e.name.clone(),
            enabled: true,
            args: e.args.clone(),
            sha256: Some(sha.to_ascii_lowercase()),
            launcher: Some(Added::from_entry(e)),
            required: false,
        });
        o.set_quarantined(&e.file, None);
    })
}

/// Installs mod `e` from its release in release-signer's shape ([`mod_release`]): the
/// three files downloaded, then [`install_fetched`]. A release whose signature was
/// revoked isn't installed.
fn install_release(
    v: &InstalledVersion,
    e: &ModEntry,
    spec: &ReleaseSpec,
    cancel: &AtomicBool,
    on: &mut dyn FnMut(Step),
) -> Result<()> {
    spec.installable()
        .map_err(|why| anyhow::anyhow!("{} {} can't be installed: {why}.", e.name, e.version))?;
    let pins = spec.pins()?;
    let dir = paths::downloads_dir()
        .join("mods")
        .join(format!(".{}-release", e.id));
    let _ = std::fs::remove_dir_all(&dir);
    on(Step::Status(format!("Downloading {}...", e.name)));
    let result = (|| -> Result<()> {
        let get = |name: &str, sha: &str, on: &mut dyn FnMut(download::Progress)| {
            download::fetch_pinned(&spec.url_of(name), &dir, name, sha, cancel, on)
        };
        get(mod_release::SUMS, &pins.sums, &mut |_| {})?;
        get(mod_release::MANIFEST, &pins.manifest, &mut |_| {})?;
        get(&spec.assets.package.name, &pins.package, &mut |p| {
            if let download::Progress::Percent(p) = p {
                on(Step::Percent(p));
            }
        })?;
        on(Step::Status(format!("Installing {}...", e.name)));
        install_fetched(v, e, spec, &dir)
    })();
    let _ = std::fs::remove_dir_all(&dir);
    if let Err(err) = &result {
        tracing::warn!(
            "mods: {} {} from its release failed: {err:#}",
            e.id,
            e.version
        );
    }
    result
}

/// Puts the release in `dir` (its zip, `echo-mod.json` and `SHA256SUMS`, as downloaded)
/// into `v`. Each file must be the catalogue's pin and listed in `SHA256SUMS`, the
/// manifest must be `e`'s and the zip must check against its own sums; only then the DLL
/// goes into the plugins folder (with its settings file) and is added, on, with the
/// checksum of the file as placed, which [`prepare`] checks again. Until then nothing in
/// `v` has changed.
fn install_fetched(
    v: &InstalledVersion,
    e: &ModEntry,
    spec: &ReleaseSpec,
    dir: &Path,
) -> Result<()> {
    let pins = spec.pins()?;
    let package = &spec.assets.package.name;
    let (sums, manifest, zip) = (
        dir.join(mod_release::SUMS),
        dir.join(mod_release::MANIFEST),
        dir.join(package),
    );
    for (name, path, pin) in [
        (mod_release::SUMS, &sums, &pins.sums),
        (mod_release::MANIFEST, &manifest, &pins.manifest),
        (package.as_str(), &zip, &pins.package),
    ] {
        if !download::sha256_matches(path, pin) {
            bail!(
                "{name} isn't the file the catalogue names for {} {}.",
                e.name,
                e.version
            );
        }
    }
    let text = std::fs::read_to_string(&sums).context("read SHA256SUMS")?;
    mod_release::verify_files(
        &mod_release::Sums::parse(&text)?,
        &[(package, &zip), (mod_release::MANIFEST, &manifest)],
    )?;
    mod_release::check_manifest(
        &std::fs::read(&manifest)?,
        &e.id,
        &e.version,
        &e.file,
        package,
    )?;
    check_free(v, &e.file)?;
    let unpacked = mod_release::unpack(
        std::io::BufReader::new(std::fs::File::open(&zip).context("open the release's zip")?),
        &e.file,
        &dir.join("unpacked"),
    )?;
    keep_previous(v, &e.file, &e.version);
    place(v, &unpacked.dll, &e.file)?;
    if let Some(settings) = &unpacked.settings {
        place(v, settings, &plugin_settings::sidecar_name(&e.file))?;
    }
    let sha = download::sha256_file(&plugins_dir(v).join(&e.file))?;
    tracing::info!(
        "mods: installed {} {} into {} from its release {} (signer: {:?}, dll sha256 {sha})",
        e.id,
        e.version,
        v.id,
        spec.tag,
        spec.signer.status
    );
    // A blocked copy set aside before is done with: this one replaces it.
    let _ = std::fs::remove_file(quarantine_dir(v).join(&e.file));
    edit_overlay(v, |o| {
        o.add(&Entry {
            file: e.file.clone(),
            name: e.name.clone(),
            enabled: true,
            args: e.args.clone(),
            sha256: Some(sha),
            launcher: Some(Added {
                release: true,
                ..Added::from_entry(e)
            }),
            required: false,
        });
        o.set_quarantined(&e.file, None);
    })
}

/// Installs pack `e` into `v` ([`super::packs`]): the overlay plugin first (from the
/// catalogue, when `v` doesn't have its version), then the zip, checked against its
/// checksum and unpacked (only what a pack may bring): its plugins and settings files
/// into the plugins folder, its content pack into `bin/win10/content/`, all on, each
/// plugin with its checksum. An older version of the pack is replaced.
fn install_pack(
    v: &InstalledVersion,
    e: &ModEntry,
    spec: &PackSpec,
    cancel: &AtomicBool,
    on: &mut dyn FnMut(Step),
) -> Result<()> {
    let Some(overlay_mod) = ModCatalog::cached()
        .entry_for(packs::OVERLAY_PLUGIN)
        .filter(|m| m.downloadable())
        .cloned()
    else {
        bail!(
            "{} needs {}, which the mods catalogue doesn't have.",
            e.name,
            packs::OVERLAY_PLUGIN
        );
    };
    let have = overlay_mod.sha256.as_deref().is_some_and(|sha| {
        download::sha256_matches(&plugins_dir(v).join(packs::OVERLAY_PLUGIN), sha)
    });
    if !have {
        install(v, &overlay_mod, cancel, on)?;
    }
    let previous = Overlay::read(&choices_path(v))
        .packs()
        .into_iter()
        .find(|p| p.id == e.id);
    for p in &spec.plugins {
        if !previous.as_ref().is_some_and(|r| r.has_plugin(p)) {
            check_free(v, p)?;
        }
    }
    on(Step::Status(format!("Downloading {}...", e.name)));
    let dir = paths::downloads_dir().join("mods");
    let zip = download::fetch_pinned(
        &spec.url,
        &dir,
        &format!("{}-{}.zip", e.id, e.version),
        &spec.sha256,
        cancel,
        &mut |p| {
            if let download::Progress::Percent(p) = p {
                on(Step::Percent(p));
            }
        },
    )?;
    on(Step::Status(format!("Installing {}...", e.name)));
    let staging = dir.join(format!(".{}-pack", e.id));
    let result = std::fs::File::open(&zip)
        .context("open the pack")
        .and_then(|f| packs::unpack(std::io::BufReader::new(f), spec, &staging))
        .and_then(|u| {
            if let Some(prev) = &previous {
                remove_pack_files(v, prev)?;
            }
            for f in u.plugins.iter().chain(&u.settings) {
                place(v, &staging.join(PLUGINS).join(f), f)?;
            }
            copy_dir(&u.content, &content_dir(v, &spec.content))?;
            let mut pins = Vec::new();
            for p in &u.plugins {
                pins.push((p.clone(), download::sha256_file(&plugins_dir(v).join(p))?));
            }
            edit_overlay(v, |o| {
                for (p, sha) in &pins {
                    o.add(&Entry {
                        file: p.clone(),
                        enabled: true,
                        sha256: Some(sha.clone()),
                        launcher: Some(Added::from_entry(e)),
                        ..Default::default()
                    });
                }
                o.set_pack(&PackRecord {
                    id: e.id.clone(),
                    name: e.name.clone(),
                    version: e.version.clone(),
                    content: spec.content.clone(),
                    plugins: u.plugins.clone(),
                    settings: u.settings.clone(),
                    enabled: true,
                });
            })
        });
    let _ = std::fs::remove_dir_all(&staging);
    let _ = std::fs::remove_file(&zip);
    result
}

/// `from`'s files into `to`, in place of what `to` held.
fn copy_dir(from: &Path, to: &Path) -> Result<()> {
    if to.exists() {
        std::fs::remove_dir_all(to).map_err(|e| locked_or(e, to))?;
    }
    std::fs::create_dir_all(to).with_context(|| format!("create {}", to.display()))?;
    for entry in std::fs::read_dir(from).with_context(|| format!("read {}", from.display()))? {
        let entry = entry?;
        let dest = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir(&entry.path(), &dest)?;
        } else {
            std::fs::copy(entry.path(), &dest)
                .with_context(|| format!("write {}", dest.display()))?;
        }
    }
    Ok(())
}

/// A file or folder that couldn't be changed: Echo VR holding it, as a rule.
fn locked_or(e: std::io::Error, path: &Path) -> anyhow::Error {
    if crate::core::pc_update::is_locked(&e) {
        anyhow::anyhow!(
            "Couldn't change {}: Echo VR uses it. Close Echo VR and try again.",
            path.display()
        )
    } else {
        anyhow::Error::from(e).context(format!("change {}", path.display()))
    }
}

/// Deletes pack `rec`'s files from `v`: its plugins, settings files and content pack.
fn remove_pack_files(v: &InstalledVersion, rec: &PackRecord) -> Result<()> {
    for f in rec.plugins.iter().chain(&rec.settings) {
        let path = plugins_dir(v).join(f);
        match std::fs::remove_file(&path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(locked_or(e, &path)),
            _ => {}
        }
    }
    let dir = content_dir(v, &rec.content);
    match std::fs::remove_dir_all(&dir) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(locked_or(e, &dir)),
        _ => {}
    }
    // The content folder goes with the last pack (only when it is empty).
    let _ = std::fs::remove_dir(v.bin_dir().join(packs::CONTENT));
    Ok(())
}

/// Takes pack `id` out of `v`: its files and its entries.
pub fn remove_pack(v: &InstalledVersion, id: &str) -> Result<()> {
    let Some(pack) = Overlay::read(&choices_path(v))
        .packs()
        .into_iter()
        .find(|p| p.id == id)
    else {
        bail!("{id} isn't installed in {}.", v.name);
    };
    remove_pack_files(v, &pack)?;
    edit_overlay(v, |o| {
        for p in &pack.plugins {
            o.remove_added(p);
        }
        o.remove_pack(id);
    })
}

/// Adds the DLL at `src` to `v` (copied into its plugins folder, on, with its checksum).
/// Returns the file name.
#[cfg(test)]
pub fn add_local(v: &InstalledVersion, src: &Path) -> Result<String> {
    let file = src
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    if !is_plugin_file(&file) {
        bail!("{file:?} isn't a plugin file name the launcher takes: letters, digits, '.', '-' and '_', ending in .dll.");
    }
    if file.eq_ignore_ascii_case(SLOT) || file.eq_ignore_ascii_case(NEVR_RUNTIME) {
        bail!("{file} is part of a mod loader, not a plugin.");
    }
    if NOT_PLUGINS.iter().any(|n| n.eq_ignore_ascii_case(&file)) {
        bail!("{file} isn't a plugin EchoLoader loads.");
    }
    if std::fs::read(src).is_ok_and(|b| is_nevr_binary(&b)) {
        bail!("{file} is an nEVR binary and cannot be added.");
    }
    check_free(v, &file)?;
    let sha = download::sha256_file(src)?;
    place(v, src, &file)?;
    edit_overlay(v, |o| {
        o.add(&Entry {
            file: file.clone(),
            enabled: true,
            sha256: Some(sha),
            launcher: Some(Added {
                local: true,
                ..Default::default()
            }),
            ..Default::default()
        })
    })?;
    Ok(file)
}

/// Takes plugin `file` out of `v`: its entry, and its file (only one the launcher put
/// there). A pack's plugin takes its whole pack out.
pub fn remove(v: &InstalledVersion, file: &str) -> Result<()> {
    if let Some(pack) = Overlay::read(&choices_path(v)).pack_of(file) {
        return remove_pack(v, &pack.id);
    }
    let view = read(v);
    let Some(p) = view
        .plugins
        .iter()
        .find(|p| p.file.eq_ignore_ascii_case(file))
    else {
        bail!("{file} isn't a plugin of {}.", v.name);
    };
    if !p.removable() {
        bail!("{file} comes with the community update: turn it off instead.");
    }
    let path = plugins_dir(v).join(&p.file);
    match std::fs::remove_file(&path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) if crate::core::pc_update::is_locked(&e) => {
            bail!("Couldn't delete {file}: Echo VR uses it. Close Echo VR and try again.")
        }
        Err(e) => return Err(anyhow::Error::from(e).context(format!("delete {}", path.display()))),
    }
    // A release's settings file goes with its DLL (a loose plugin never had one from us).
    if matches!(p.source, Source::Catalog { .. }) {
        let _ = std::fs::remove_file(plugins_dir(v).join(plugin_settings::sidecar_name(&p.file)));
    }
    let _ = std::fs::remove_dir_all(previous_dir(v).join(file));
    let _ = std::fs::remove_file(quarantine_dir(v).join(file));
    edit_overlay(v, |o| {
        o.remove_added(file);
        o.set_quarantined(file, None);
    })
}

// ---- going back to the version before an update ----

/// Where the mods replaced by an update are kept (`previous-mods/<file>/` with the launcher's
/// notes on `v`): the file and what the launcher had noted on it.
fn previous_dir(v: &InstalledVersion) -> PathBuf {
    notes_dir(v).join("previous-mods")
}

const PREVIOUS_ENTRY: &str = "entry.json";

/// Before mod `file` is replaced by version `version` from the catalogue: the version the
/// launcher installed before is kept, with its entry, for [`go_back`].
fn keep_previous(v: &InstalledVersion, file: &str, version: &str) {
    let Some(old) = Overlay::read(&choices_path(v))
        .added()
        .into_iter()
        .find(|a| a.file.eq_ignore_ascii_case(file))
        .filter(|a| {
            a.launcher
                .as_ref()
                .is_some_and(|l| !l.local && l.version != version)
        })
    else {
        return;
    };
    let path = plugins_dir(v).join(file);
    if !old
        .sha256
        .as_deref()
        .is_some_and(|s| download::sha256_matches(&path, s))
    {
        return;
    }
    let dir = previous_dir(v).join(file);
    let _ = std::fs::remove_dir_all(&dir);
    let kept = std::fs::create_dir_all(&dir)
        .and_then(|()| std::fs::copy(&path, dir.join(file)).map(|_| ()))
        .map_err(anyhow::Error::from)
        .and_then(|()| {
            let mut o = Overlay::default();
            o.add(&old);
            o.write(&dir.join(PREVIOUS_ENTRY))
        });
    if let Err(e) = kept {
        tracing::warn!("mods: couldn't keep {file} for going back: {e:#}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// A mod that can go back to the version it had before its last update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Previous {
    pub file: String,
    pub name: String,
    /// The version it has now, and the one it goes back to.
    pub now: String,
    pub before: String,
}

fn previous_entry(v: &InstalledVersion, file: &str) -> Option<Entry> {
    let dir = previous_dir(v).join(file);
    let e = Overlay::read(&dir.join(PREVIOUS_ENTRY))
        .added()
        .into_iter()
        .next()?;
    let sha = e.sha256.as_deref()?;
    download::sha256_matches(&dir.join(file), sha).then_some(e)
}

/// `v`'s mods with a version kept from before their last update.
pub fn previous(v: &InstalledVersion) -> Vec<Previous> {
    let now = Overlay::read(&choices_path(v)).added();
    std::fs::read_dir(previous_dir(v))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|d| {
            let file = d.file_name().to_string_lossy().to_string();
            let before = previous_entry(v, &file)?;
            let cur = now.iter().find(|a| a.file.eq_ignore_ascii_case(&file))?;
            let (b, n) = (before.launcher.as_ref()?, cur.launcher.as_ref()?);
            (b.version != n.version && !n.local).then(|| Previous {
                file: cur.file.clone(),
                name: cur.name.clone(),
                now: n.version.clone(),
                before: b.version.clone(),
            })
        })
        .collect()
}

/// Puts mod `file` of `v` back to the version kept from before its last update (its
/// switch and settings stay as they are now). Returns the version it went back from (the
/// one to hold).
pub fn go_back(v: &InstalledVersion, file: &str) -> Result<String> {
    let Some(before) = previous_entry(v, file) else {
        bail!("There is no earlier version of {file} to go back to.");
    };
    let now = Overlay::read(&choices_path(v))
        .added()
        .into_iter()
        .find(|a| a.file.eq_ignore_ascii_case(file))
        .ok_or_else(|| anyhow::anyhow!("{file} isn't installed in {}.", v.name))?;
    let dir = previous_dir(v).join(file);
    place(v, &dir.join(file), &now.file)?;
    let went_from = now
        .launcher
        .as_ref()
        .map(|l| l.version.clone())
        .unwrap_or_default();
    edit_overlay(v, |o| {
        o.add(&Entry {
            sha256: before.sha256.clone(),
            launcher: before.launcher.clone(),
            ..now
        })
    })?;
    let _ = std::fs::remove_dir_all(&dir);
    tracing::info!("mods: {file} back from {went_from} to the version before");
    Ok(went_from)
}

/// The catalogue mods (and packs) installed in `v` without a version kept from before:
/// (a plugin file of it, catalogue id, version, name), one per id.
pub fn from_catalog_unkept(v: &InstalledVersion) -> Vec<(String, String, String, String)> {
    let mut seen = std::collections::HashSet::new();
    Overlay::read(&choices_path(v))
        .added()
        .into_iter()
        .filter_map(|a| {
            let l = a.launcher.as_ref().filter(|l| !l.local)?;
            let id = l.catalog_id.clone()?;
            (previous_entry(v, &a.file).is_none() && seen.insert(id.clone()))
                .then(|| (a.file.clone(), id, l.version.clone(), a.name.clone()))
        })
        .collect()
}

/// Puts mod (or pack) `e` into `v` in place of the newer version that has plugin `file`:
/// `e` is the version before from release.echovr.de's history (when no copy was kept).
/// Returns the version it went back from (the one to hold).
pub fn go_back_to(
    v: &InstalledVersion,
    file: &str,
    e: &ModEntry,
    cancel: &AtomicBool,
    on: &mut dyn FnMut(Step),
) -> Result<String> {
    let went_from = Overlay::read(&choices_path(v))
        .added()
        .into_iter()
        .find(|a| a.file.eq_ignore_ascii_case(file))
        .and_then(|a| a.launcher.map(|l| l.version))
        .ok_or_else(|| anyhow::anyhow!("{file} isn't installed in {}.", v.name))?;
    install(v, e, cancel, on)?;
    // What the install kept is the newer version: not a way back.
    let _ = std::fs::remove_dir_all(previous_dir(v).join(file));
    tracing::info!(
        "mods: {} back from {went_from} to {} (from the history)",
        e.id,
        e.version
    );
    Ok(went_from)
}

// ---- the mods catalogue (mods.json on release.echovr.de) ----

/// A mod in the catalogue.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct ModEntry {
    pub id: String,
    pub name: String,
    pub summary: String,
    pub author: String,
    pub version: String,
    /// The plugin's file name in `plugins/`.
    pub file: String,
    /// Relative to the download mirrors, or https on a trusted host. Empty for a shipped
    /// one.
    pub url: String,
    pub sha256: Option<String>,
    pub size: Option<u64>,
    /// The plugin ABI version it was built for.
    pub api: Option<u32>,
    /// What it does: observes-only, cosmetic, alters-gameplay, alters-rules, network,
    /// hooks-engine.
    pub capabilities: Vec<String>,
    /// Its default arguments.
    pub args: Map<String, Value>,
    pub homepage: String,
    /// It comes with the community update: shown, never downloaded.
    pub shipped: bool,
    /// The game needs it: always on, also with "Start without mods".
    pub required: bool,
    /// What can be set, and how (see [`super::plugin_settings`]).
    pub settings: Option<Value>,
    /// A content pack (plugins and game data in one zip: [`super::packs`]); `file`,
    /// `url` and `sha256` are then empty.
    pub pack: Option<PackSpec>,
    /// A prerelease ([`super::catalogue`]): offered only to whoever tries this mod's.
    pub prerelease: bool,
    /// What it needs: other mods on beside it ([`super::catalogue`]).
    pub requires: super::catalogue::Requires,
    /// Mods that can't be on beside it (ids).
    pub conflicts: Vec<String>,
    /// Unlisted: added by its id ([`super::catalogue::UNLISTED`]).
    #[serde(skip)]
    pub unlisted: bool,
    /// Private: added by its id, for the accounts its maker allowed (with `unlisted`).
    #[serde(skip)]
    pub private: bool,
    /// A release in release-signer's shape ([`super::mod_release`]): a zip, its manifest
    /// and its sums, each checked before anything is installed. It is used in place of
    /// `url` and `sha256`, which an entry may keep for launchers that don't read it.
    pub release: Option<ReleaseSpec>,
    /// From the dev folder of a dev code in use ([`super::dev_code`]), not published.
    #[serde(skip)]
    pub dev: bool,
    /// A community mod: the GitHub account that published it through catalogue.json (empty
    /// for the launcher's own mods and dev folders').
    #[serde(skip)]
    pub publisher: String,
    /// Where it came from: empty for the published catalogue, a dev code's
    /// [`super::dev_code::source_tag`] for its dev folder.
    #[serde(skip)]
    pub source: String,
}

impl ModEntry {
    pub fn downloadable(&self) -> bool {
        !self.shipped && (!self.url.is_empty() || self.pack.is_some() || self.release.is_some())
    }

    /// Whether it is a sound entry: a safe id and file name, a download on a trusted host
    /// with a checksum (catalogues, dev folders, the history all go through this).
    pub(super) fn validate(&self) -> Result<()> {
        if !catalog::is_safe_id(&self.id) {
            bail!("invalid mod id {:?}", self.id);
        }
        if let Some(pack) = &self.pack {
            if self.shipped || self.required || !self.file.is_empty() {
                bail!("{} is a pack: no file, never shipped or required", self.id);
            }
            pack.validate(&self.id)?;
        } else if !is_plugin_file(&self.file) || self.file.eq_ignore_ascii_case(SLOT) {
            bail!("invalid plugin file for {}: {:?}", self.id, self.file);
        }
        if let Some(release) = &self.release {
            if self.shipped || self.pack.is_some() {
                bail!("{} has a release: never shipped, and not a pack", self.id);
            }
            release.validate(&self.id, &self.version)?;
        } else if !self.shipped && self.pack.is_none() {
            if self.url.is_empty() || !catalog::is_safe_url(&self.url) {
                bail!("untrusted download for {}: {}", self.id, self.url);
            }
            let sha = self.sha256.as_deref().unwrap_or_default();
            if sha.len() != 64 || !sha.chars().all(|c| c.is_ascii_hexdigit()) {
                bail!("{} has no valid sha256", self.id);
            }
        }
        if !self.homepage.is_empty() && !self.homepage.starts_with("https://") {
            bail!("invalid homepage for {}", self.id);
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct ModCatalog {
    pub mods: Vec<ModEntry>,
    /// The built-in list is shown (the published one couldn't be fetched).
    pub builtin: bool,
    /// Ids several places offer (the published catalogue, dev folders): every source that
    /// has it ([`source_of`]), for ⋯ → Source. Ids from one place only aren't listed.
    pub choices: std::collections::BTreeMap<String, Vec<String>>,
    /// Mods catalogue.json has prereleases of (ids), for ⋯ → Prereleases.
    pub with_prereleases: std::collections::BTreeSet<String>,
    /// Mods catalogue.json lists (ids; with unlisted ones the player added): what's
    /// installed from it and missing here is no longer available.
    pub listed: std::collections::BTreeSet<String>,
    /// catalogue.json was read (fresh or as kept): [`ModCatalog::listed`] means something.
    pub has_catalogue: bool,
}

/// Pure: the source tag of entry `m`: `catalogue`, or its dev code's tag.
pub fn source_of(m: &ModEntry) -> String {
    if m.dev && !m.source.is_empty() {
        m.source.clone()
    } else {
        "catalogue".into()
    }
}

impl ModCatalog {
    /// The catalogue in `text`; entries that fail validation (or repeat an id) are left
    /// out and logged.
    pub fn parse(text: &str) -> Result<ModCatalog> {
        #[derive(Deserialize)]
        struct Raw {
            #[serde(default)]
            mods: Vec<Value>,
        }
        let raw: Raw = serde_json::from_str(text)?;
        let mut seen = std::collections::HashSet::new();
        let mut mods = Vec::new();
        for (i, value) in raw.mods.into_iter().enumerate() {
            let entry = serde_json::from_value::<ModEntry>(value)
                .map_err(anyhow::Error::from)
                .and_then(|m| m.validate().map(|()| m));
            match entry {
                Ok(m) if seen.insert(m.id.clone()) => mods.push(m),
                Ok(m) => tracing::warn!("mods catalogue: duplicate id {}, left out", m.id),
                Err(e) => tracing::warn!("mods catalogue: entry {i} left out: {e:#}"),
            }
        }
        Ok(ModCatalog {
            mods,
            ..ModCatalog::default()
        })
    }

    /// A dev folder's catalogue (of `code`): like [`ModCatalog::parse`], but every entry
    /// downloads from that folder (a relative `url` resolves into it, anything outside is
    /// left out), is never "shipped", and is marked [`ModEntry::dev`].
    pub fn parse_dev(text: &str, code: &str) -> Result<ModCatalog> {
        #[derive(Deserialize)]
        struct Raw {
            #[serde(default)]
            mods: Vec<Value>,
        }
        let raw: Raw = serde_json::from_str(text)?;
        let mut seen = std::collections::HashSet::new();
        let mut mods = Vec::new();
        for (i, value) in raw.mods.into_iter().enumerate() {
            let entry = serde_json::from_value::<ModEntry>(value)
                .map_err(anyhow::Error::from)
                .and_then(|mut m| {
                    let outside =
                        || anyhow::anyhow!("{} doesn't download from its dev folder", m.id);
                    match &mut m.pack {
                        Some(pack) => {
                            pack.url =
                                super::dev_code::resolve(code, &pack.url).ok_or_else(outside)?
                        }
                        None => match &mut m.release {
                            Some(r) => {
                                r.base =
                                    super::dev_code::resolve(code, &r.base).ok_or_else(outside)?
                            }
                            None => {
                                m.url =
                                    super::dev_code::resolve(code, &m.url).ok_or_else(outside)?
                            }
                        },
                    }
                    m.shipped = false;
                    m.dev = true;
                    m.source = super::dev_code::source_tag(code);
                    m.validate().map(|()| m)
                });
            match entry {
                Ok(m) if seen.insert(m.id.clone()) => mods.push(m),
                Ok(m) => tracing::warn!("dev mods catalogue: duplicate id {}, left out", m.id),
                Err(e) => tracing::warn!("dev mods catalogue: entry {i} left out: {e:#}"),
            }
        }
        Ok(ModCatalog {
            mods,
            ..ModCatalog::default()
        })
    }

    /// `dev`'s entries over these: a published entry with a dev entry's id or file gives
    /// way to it; the dev entries come first.
    #[cfg(test)]
    pub fn with_dev(self, dev: ModCatalog) -> ModCatalog {
        self.with_devs(vec![dev], &Default::default())
    }

    /// Several dev folders' entries over these, `devs` in their codes' order. For each id
    /// one entry is kept: the source `sources` names for it when that source has it, else the
    /// first dev folder's, else the published one. A published entry also gives way to a
    /// kept dev entry with its file. Dev entries come first. [`ModCatalog::choices`] lists
    /// the ids several sources have.
    pub fn with_devs(
        mut self,
        devs: Vec<ModCatalog>,
        sources: &std::collections::BTreeMap<String, String>,
    ) -> ModCatalog {
        let dev: Vec<ModEntry> = devs.into_iter().flat_map(|d| d.mods).collect();
        let published = std::mem::take(&mut self.mods);
        let mut choices: std::collections::BTreeMap<String, Vec<String>> = Default::default();
        for m in dev.iter().chain(published.iter()) {
            let tags = choices.entry(m.id.clone()).or_default();
            let tag = source_of(m);
            if !tags.contains(&tag) {
                tags.push(tag);
            }
        }
        // The source asked for, when it has the id.
        let wanted = |id: &str| {
            sources
                .get(id)
                .filter(|s| choices.get(id).is_some_and(|c| c.contains(s)))
        };
        let mut kept: Vec<ModEntry> = Vec::new();
        for m in dev {
            let fits = wanted(&m.id).is_none_or(|w| *w == source_of(&m));
            if fits && !kept.iter().any(|k| k.id == m.id) {
                kept.push(m);
            }
        }
        for m in published {
            let taken = kept.iter().any(|k| {
                k.id == m.id || (!k.file.is_empty() && k.file.eq_ignore_ascii_case(&m.file))
            });
            if !taken {
                kept.push(m);
            }
        }
        choices.retain(|_, c| c.len() > 1);
        self.mods = kept;
        self.choices = choices;
        self
    }

    /// The dev folders' entries over `self` (`dev` from [`super::dev_code::load`] or
    /// [`super::dev_code::kept`], in the codes' order).
    fn plus_dev(self, dev: Vec<(String, String)>) -> ModCatalog {
        let devs = dev
            .into_iter()
            .filter_map(|(code, text)| match ModCatalog::parse_dev(&text, &code) {
                Ok(d) => Some(d),
                Err(e) => {
                    tracing::warn!("dev mods catalogue unreadable: {e:#}");
                    None
                }
            })
            .collect();
        self.with_devs(devs, &super::prefs::get().sources)
    }

    /// catalogue.json's offered versions (and unlisted mods') over these published entries:
    /// for each mod the version [`super::catalogue::CatalogueMod::choose`] picks (a
    /// prerelease only for mods in `prereleases`). An entry of the launcher's own (shipped
    /// or required) or with another mod's file always stays. Never shipped or required.
    pub fn with_catalogue(
        mut self,
        mods: &[super::catalogue::CatalogueMod],
        unlisted: &[String],
        prereleases: &std::collections::BTreeSet<String>,
        rollback: &super::goback::Rollback,
    ) -> ModCatalog {
        self.has_catalogue = true;
        let blocked = |e: &ModEntry| rollback.blocks_entry(e).is_some();
        for m in mods {
            self.listed.insert(m.id.clone());
            if m.has_prereleases() {
                self.with_prereleases.insert(m.id.clone());
            }
            // A mod with prereleases only is offered as one (Get then takes its prereleases).
            let Some(chosen) = m
                .choose_with(prereleases.contains(&m.id), &blocked)
                .or_else(|| {
                    m.choose_with(true, &blocked)
                        .filter(|_| m.choose_with(false, &|_| false).is_none())
                })
            else {
                // Nothing to offer (every version blocked): not from anywhere else either.
                self.mods
                    .retain(|o| o.id != m.id || o.shipped || o.required);
                continue;
            };
            let mut e = chosen.entry.clone();
            e.shipped = false;
            e.required = false;
            e.unlisted = unlisted.contains(&m.id);
            e.private = e.unlisted && m.visibility == "private";
            e.publisher = m.publisher.clone();
            if let Err(err) = e.validate() {
                tracing::warn!("catalogue: {} {} left out: {err:#}", m.id, e.version);
                continue;
            }
            let own = |o: &ModEntry| o.shipped || o.required;
            if self.mods.iter().any(|o| {
                (o.id == e.id && own(o))
                    || (o.id != e.id && !e.file.is_empty() && o.file.eq_ignore_ascii_case(&e.file))
            }) {
                tracing::warn!(
                    "catalogue: {} clashes with the launcher's own mods, left out",
                    e.id
                );
                continue;
            }
            match self.mods.iter_mut().find(|o| o.id == e.id) {
                Some(o) => *o = e,
                None => self.mods.push(e),
            }
        }
        self
    }

    /// catalogue.json and the unlisted mods the player added, fresh (kept for
    /// [`ModCatalog::cached`]) or as kept last when they can't be read now. `None` when the
    /// server has no catalogue.json (nothing published that way yet).
    fn catalogue_mods(fresh: bool) -> Option<Vec<super::catalogue::CatalogueMod>> {
        use super::catalogue::{Catalogue, UNLISTED, URL};
        if cfg!(test) {
            return None;
        }
        let read = |url: &str, file: &str| -> Option<String> {
            let path = paths::data_dir().join(file);
            if let Some(test) = super::test_feed::read(
                url.trim_start_matches("https://release.echovr.de/launcher/"),
            ) {
                return test;
            }
            if fresh {
                match crate::core::http::get_text_opt(url) {
                    Ok(Some(t)) => {
                        let _ = std::fs::create_dir_all(paths::data_dir());
                        let _ = std::fs::write(&path, &t);
                        return Some(t);
                    }
                    Ok(None) => {
                        let _ = std::fs::remove_file(&path);
                        return None;
                    }
                    Err(e) => tracing::info!("{file} unavailable ({e:#}); using the last one kept"),
                }
            }
            std::fs::read_to_string(path).ok()
        };
        let mut mods = read(URL, "catalogue.json")
            .and_then(|t| {
                Catalogue::parse(&t)
                    .map_err(|e| tracing::warn!("catalogue.json unreadable: {e:#}"))
                    .ok()
            })?
            .mods;
        for id in super::prefs::get().unlisted {
            if !super::catalog::is_safe_id(&id) {
                continue;
            }
            // Unlisted, else private (behind the sign-in: none without it).
            let found = read(
                &format!("{UNLISTED}{id}.json"),
                &format!("unlisted-{id}.json"),
            )
            .or_else(|| {
                read(
                    &format!("{}{id}.json", super::catalogue::PRIVATE),
                    &format!("private-{id}.json"),
                )
            });
            if let Some(c) = found.and_then(|t| Catalogue::parse(&t).ok()) {
                mods.extend(c.mods.into_iter().filter(|m| m.id == id));
            }
        }
        Some(mods)
    }

    /// [`ModCatalog::with_catalogue`] with what [`ModCatalog::catalogue_mods`] has, if anything.
    fn plus_catalogue(self, fresh: bool) -> ModCatalog {
        match ModCatalog::catalogue_mods(fresh) {
            Some(mods) => {
                let prefs = super::prefs::get();
                self.with_catalogue(
                    &mods,
                    &prefs.unlisted,
                    &prefs.prereleases,
                    &super::goback::Rollback::cached(),
                )
            }
            None => self,
        }
    }

    /// The draft in this repo, for when the published one can't be had.
    pub fn builtin() -> ModCatalog {
        let mut c =
            ModCatalog::parse(include_str!("../../../docs/launcher/mods.json")).unwrap_or_default();
        c.builtin = true;
        c
    }

    /// The published catalogue (kept for [`ModCatalog::cached`]), else the last one kept,
    /// else the built-in one.
    pub fn load() -> ModCatalog {
        let fetched = crate::core::http::get_text(CATALOG_URL)
            .and_then(|t| ModCatalog::parse(&t).map(|c| (c, t)));
        let main = match fetched {
            Ok((c, text)) => {
                let _ = std::fs::create_dir_all(paths::data_dir());
                let _ = std::fs::write(Self::cache_path(), text);
                c
            }
            Err(e) => {
                tracing::info!("mods catalogue unavailable ({e:#}); using the last one kept");
                ModCatalog::cached_main()
            }
        };
        main.plus_catalogue(true)
            .plus_dev(super::dev_code::load("mods"))
    }

    fn cache_path() -> PathBuf {
        paths::data_dir().join("mods.json")
    }

    /// The last catalogue fetched, else the built-in one: no network, for reading the
    /// mods and before a start. (Tests always get the built-in one.)
    pub fn cached() -> ModCatalog {
        ModCatalog::cached_main()
            .plus_catalogue(false)
            .plus_dev(super::dev_code::kept("mods"))
    }

    /// The published catalogue as kept last, else the built-in one (no dev entries).
    fn cached_main() -> ModCatalog {
        if cfg!(test) {
            return ModCatalog::builtin();
        }
        std::fs::read_to_string(Self::cache_path())
            .ok()
            .and_then(|t| ModCatalog::parse(&t).ok())
            .unwrap_or_else(ModCatalog::builtin)
    }

    /// The entry of plugin file `file`.
    pub fn entry_for(&self, file: &str) -> Option<&ModEntry> {
        self.mods
            .iter()
            .find(|m| !m.file.is_empty() && m.file.eq_ignore_ascii_case(file))
    }

    /// The pack that has plugin `file` (only for a plugin a pack installed: the same file
    /// put there by hand stays a local plugin).
    pub fn pack_for(&self, file: &str) -> Option<&ModEntry> {
        self.mods.iter().find(|m| {
            m.pack
                .as_ref()
                .is_some_and(|p| p.plugins.iter().any(|f| f.eq_ignore_ascii_case(file)))
        })
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn a_shipped_plugin_is_verified_by_its_checksum_once_noted() {
        let (a, b) = ("a".repeat(64), "b".repeat(64));
        let catalog = ModCatalog::default();
        let noted: std::collections::BTreeMap<String, String> =
            [("nvrgpurating.dll".to_string(), a.clone())].into();
        assert!(shipped_still_verified(
            "NvrGpuRating.dll",
            &a,
            Some(&noted),
            &catalog
        ));
        assert!(!shipped_still_verified(
            "NvrGpuRating.dll",
            &b,
            Some(&noted),
            &catalog
        ));
        // Not noted, not in the catalogue: no.
        assert!(!shipped_still_verified(
            "Other.dll",
            &a,
            Some(&noted),
            &catalog
        ));
        // Nothing noted (an older update): by its name, as before.
        assert!(shipped_still_verified(
            "NvrGpuRating.dll",
            &b,
            None,
            &catalog
        ));
        // EchoXR Hands' copy is the launcher's own.
        assert!(shipped_still_verified(
            crate::core::echoxr_hands::PLUGIN,
            &b,
            Some(&noted),
            &catalog
        ));
    }

    #[test]
    fn an_update_notes_its_plugins() {
        let root = tempfile::tempdir().unwrap();
        let bin = root.path().join("bin/win10");
        std::fs::create_dir_all(&bin).unwrap();
        let e = |path: &str, sha: &str| crate::core::manifest::Entry {
            action: crate::core::manifest::Action::Add,
            path: path.into(),
            sha256: Some(sha.into()),
            base: None,
        };
        let adds = [
            e("plugins/NvrGpuRating.dll", &"A".repeat(64)),
            e("echovr.exe", &"c".repeat(64)),
            e("plugins/sub/x.dll", &"d".repeat(64)),
        ];
        note_shipped(&bin, adds.iter());
        let t = std::fs::read_to_string(root.path().join("_local").join(SHIPPED_NOTE)).unwrap();
        let m: std::collections::BTreeMap<String, String> = serde_json::from_str(&t).unwrap();
        assert_eq!(m.len(), 1);
        assert_eq!(m["nvrgpurating.dll"], "a".repeat(64));
        forget_shipped(&bin);
        assert!(!root.path().join("_local").join(SHIPPED_NOTE).exists());
    }

    #[test]
    fn dev_folder_mods_go_over_published_ones() {
        const CODE: &str = "abcdefghijklmnopqrstuvwxyz";
        let sha = "a".repeat(64);
        let dev = format!(
            r#"{{"mods": [
                {{"id": "gpu-rating", "name": "GPU Rating (dev)", "version": "1.1.0-dev",
                  "file": "NvrGpuRating.dll", "url": "files/NvrGpuRating.dll", "sha256": "{sha}"}},
                {{"id": "my-mod", "name": "Mine", "file": "NvrMine.dll",
                  "url": "files/NvrMine.dll", "sha256": "{sha}", "shipped": true}},
                {{"id": "elsewhere", "name": "Elsewhere", "file": "NvrElse.dll",
                  "url": "https://release.echovr.de/launcher/mods/NvrGpuRating-1.0.0.dll", "sha256": "{sha}"}},
                {{"id": "escape", "name": "Escape", "file": "NvrEsc.dll",
                  "url": "../../mods/x.dll", "sha256": "{sha}"}}
            ]}}"#
        );
        let d = ModCatalog::parse_dev(&dev, CODE).unwrap();
        // Only what downloads from its own folder; never "shipped"; all marked.
        assert_eq!(
            d.mods.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            ["gpu-rating", "my-mod"]
        );
        assert!(d.mods.iter().all(|m| m.dev && !m.shipped));
        assert_eq!(
            d.mods[0].url,
            format!("https://release.echovr.de/launcher/dev/{CODE}/files/NvrGpuRating.dll")
        );
        let main = ModCatalog::builtin();
        let published = main.mods.len();
        assert!(main.mods.iter().any(|m| m.id == "gpu-rating"));
        let both = main.with_dev(d);
        // The dev gpu-rating replaced the published one; the new one is added; dev first.
        assert_eq!(both.mods.len(), published + 1);
        assert_eq!(both.mods[0].version, "1.1.0-dev");
        assert_eq!(
            both.entry_for("nvrgpurating.dll").unwrap().version,
            "1.1.0-dev"
        );
        assert_eq!(both.mods.iter().filter(|m| m.id == "gpu-rating").count(), 1);
        assert!(both.mods.iter().any(|m| m.id == "asset-patches" && !m.dev));
        // A pack downloads its zip from the dev folder too, and doesn't push out the
        // published mods (it has no file to match them by).
        let packs = format!(
            r#"{{"mods": [
                {{"id": "pack", "name": "Pack", "pack": {{"url": "files/Pack.zip", "sha256": "{sha}",
                  "content": "pack", "plugins": ["One.dll"]}}}},
                {{"id": "pack-out", "name": "Out", "pack": {{"url": "../Pack.zip", "sha256": "{sha}",
                  "content": "out", "plugins": []}}}}
            ]}}"#
        );
        let d = ModCatalog::parse_dev(&packs, CODE).unwrap();
        assert_eq!(d.mods.len(), 1);
        assert_eq!(
            d.mods[0].pack.as_ref().unwrap().url,
            format!("https://release.echovr.de/launcher/dev/{CODE}/files/Pack.zip")
        );
        assert_eq!(ModCatalog::builtin().with_dev(d).mods.len(), published + 1);
    }

    #[test]
    fn several_dev_folders_and_a_chosen_source() {
        use super::super::dev_code::source_tag;
        const A: &str = "abcdefghijklmnopqrstuvwxyz";
        const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbb";
        let sha = "a".repeat(64);
        let folder = |version: &str, extra: &str| {
            format!(
                r#"{{"mods": [{{"id": "gpu-rating", "name": "GPU", "version": "{version}",
                  "file": "NvrGpuRating.dll", "url": "files/g.dll", "sha256": "{sha}"}}{extra}]}}"#
            )
        };
        let a = ModCatalog::parse_dev(&folder("2.0.0-a", ""), A).unwrap();
        let b = ModCatalog::parse_dev(
            &folder(
                "2.0.0-b",
                &format!(r#",{{"id": "b-only", "name": "B", "file": "B.dll", "url": "files/b.dll", "sha256": "{sha}"}}"#),
            ),
            B,
        )
        .unwrap();
        let version_of = |c: &ModCatalog| {
            c.mods
                .iter()
                .find(|m| m.id == "gpu-rating")
                .unwrap()
                .version
                .clone()
        };
        let published = ModCatalog::builtin()
            .mods
            .iter()
            .find(|m| m.id == "gpu-rating")
            .unwrap()
            .version
            .clone();

        // No choice: the first code's.
        let both = ModCatalog::builtin().with_devs(vec![a.clone(), b.clone()], &Default::default());
        assert_eq!(version_of(&both), "2.0.0-a");
        assert_eq!(both.mods.iter().filter(|m| m.id == "gpu-rating").count(), 1);
        assert!(both
            .mods
            .iter()
            .any(|m| m.id == "b-only" && m.source == source_tag(B)));
        assert_eq!(
            both.choices["gpu-rating"],
            vec![source_tag(A), source_tag(B), "catalogue".to_string()]
        );
        assert!(!both.choices.contains_key("b-only"));

        // Chosen: the second code's, or the published one.
        let mut sources = std::collections::BTreeMap::new();
        sources.insert("gpu-rating".to_string(), source_tag(B));
        assert_eq!(
            version_of(&ModCatalog::builtin().with_devs(vec![a.clone(), b.clone()], &sources)),
            "2.0.0-b"
        );
        sources.insert("gpu-rating".to_string(), "catalogue".to_string());
        let published_kept = ModCatalog::builtin().with_devs(vec![a.clone(), b.clone()], &sources);
        assert_eq!(version_of(&published_kept), published);
        assert!(
            !published_kept
                .mods
                .iter()
                .find(|m| m.id == "gpu-rating")
                .unwrap()
                .dev
        );

        // A choice naming a source that doesn't have the id (a removed code) is ignored.
        sources.insert("gpu-rating".to_string(), "dev:000000000000".to_string());
        assert_eq!(
            version_of(&ModCatalog::builtin().with_devs(vec![a, b], &sources)),
            "2.0.0-a"
        );
    }

    #[test]
    fn catalogue_versions_over_the_published_ones() {
        use super::super::catalogue::Catalogue;
        let sha = "a".repeat(64);
        let v = |id: &str, file: &str, version: &str, pre: bool, extra: &str| {
            format!(
                r#"{{"id": "{id}", "name": "{id}", "version": "{version}", "file": "{file}", "prerelease": {pre},
                    "url": "https://release.echovr.de/launcher/mods/{file}", "sha256": "{sha}"{extra}}}"#
            )
        };
        let cat = Catalogue::parse(&format!(
            r#"{{"mods": [
                {{"id": "cool", "versions": [{}, {}]}},
                {{"id": "gpu-rating", "versions": [{}]}},
                {{"id": "thief", "versions": [{}]}},
                {{"id": "sneaky", "versions": [{}]}}
            ]}}"#,
            v("cool", "Cool.dll", "1.1.0-beta.1", true, ""),
            v("cool", "Cool.dll", "1.0.0", false, ""),
            v("gpu-rating", "NvrGpuRating.dll", "9.0.0", false, ""),
            v("thief", "NvrAssetPatches.dll", "1.0.0", false, ""),
            v(
                "sneaky",
                "Sneaky.dll",
                "1.0.0",
                false,
                r#", "required": true, "shipped": false"#
            )
        ))
        .unwrap();
        let none = std::collections::BTreeSet::new();
        let c = ModCatalog::builtin().with_catalogue(&cat.mods, &[], &none, &Default::default());
        let find = |c: &ModCatalog, id: &str| c.mods.iter().find(|m| m.id == id).cloned();
        assert_eq!(find(&c, "cool").unwrap().version, "1.0.0");
        assert!(c.with_prereleases.contains("cool"));
        assert!(c.listed.contains("cool") && c.has_catalogue);
        // The launcher's own entries stay: by id (required gpu-rating) and by file.
        assert_ne!(find(&c, "gpu-rating").unwrap().version, "9.0.0");
        assert!(find(&c, "thief").is_none());
        // Never required or shipped from there.
        let sneaky = find(&c, "sneaky").unwrap();
        assert!(!sneaky.required && !sneaky.shipped);
        // Prereleases only for the mods asked for.
        let mut pre = std::collections::BTreeSet::new();
        pre.insert("cool".to_string());
        let c = ModCatalog::builtin().with_catalogue(
            &cat.mods,
            &["cool".to_string()],
            &pre,
            &Default::default(),
        );
        let cool = find(&c, "cool").unwrap();
        assert_eq!(cool.version, "1.1.0-beta.1");
        assert!(cool.prerelease && cool.unlisted && !cool.private);
        // A private one is tagged so (it's added by id too).
        let mut private = cat.mods.clone();
        private[0].visibility = "private".into();
        let c = ModCatalog::builtin().with_catalogue(
            &private,
            &["cool".to_string()],
            &pre,
            &Default::default(),
        );
        assert!(find(&c, "cool").unwrap().private);
    }

    #[test]
    fn tells_a_missing_or_blocked_slot() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(slot_state(dir.path()), SlotState::Missing);
        std::fs::write(dir.path().join(SLOT), "MZ").unwrap();
        assert_eq!(slot_state(dir.path()), SlotState::Ok);
        // One it can't read (as antivirus holds it): blocked.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let p = dir.path().join(SLOT);
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o000)).unwrap();
            let state = slot_state(dir.path());
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
            // Root reads it anyway.
            if !matches!(state, SlotState::Ok) {
                assert!(matches!(state, SlotState::Blocked(_)), "{state:?}");
            }
        }
    }

    #[test]
    fn tells_the_loaders_apart() {
        // nEVR binaries are treated as Unknown (untrusted).
        let nevr = b"MZ....[NEVR.BOOT] up\0\x014.0.0+182.e418eaa\0rest".as_slice();
        assert_eq!(classify(Some(nevr), None), Loader::Unknown);
        assert!(!classify(Some(nevr), None).editable());
        assert_eq!(classify(Some(b"MZ"), Some(STOCK_SLOT_SHA256)), Loader::None);
        assert!(classify(Some(b"MZ"), Some(STOCK_SLOT_SHA256)).editable());
        assert_eq!(classify(None, None), Loader::None);
        // EchoLoader 2 (pinned SHA-256).
        let echoloader = classify(
            Some(b"MZ ECHOLOADER_ID:2.0.0:open"),
            Some(&super::super::relay::LOADER_SHA256.to_uppercase()),
        );
        assert_eq!(echoloader, Loader::EchoLoader2);
        assert!(echoloader.editable());
        // Another EchoLoader build, or anything else.
        assert_eq!(
            classify(Some(b"MZ ECHOLOADER_ID:2.0.0:open"), Some("00")),
            Loader::Unknown
        );
        assert!(!Loader::Unknown.editable());
    }

    #[test]
    fn purge_nevr_removes_nevr_and_restores_config_json() {
        let dir = tempfile::tempdir().unwrap();
        let v = live(dir.path());
        let bin = v.bin_dir();
        let local = notes_dir(&v);
        std::fs::create_dir_all(&local).unwrap();
        std::fs::write(bin.join(SLOT), "MZ [NEVR.BOOT] 5.10.0").unwrap();
        std::fs::write(bin.join(NEVR_RUNTIME), "MZ NEVR-BUILD 5.10.0").unwrap();
        std::fs::write(bin.join("BugSplat64.nevr.dll"), "MZ").unwrap();
        std::fs::create_dir_all(bin.join("nevr-root")).unwrap();
        std::fs::write(bin.join("nevr-root").join(NEVR_RUNTIME), "MZ").unwrap();
        std::fs::write(local.join("config.yaml"), "plugins: []\n").unwrap();
        std::fs::write(local.join(".credentials.json"), "{}").unwrap();
        std::fs::write(local.join("config.json.old"), r#"{"fov": 90}"#).unwrap();

        purge_nevr(&v);

        assert!(!bin.join(SLOT).exists());
        assert!(!bin.join(NEVR_RUNTIME).exists());
        assert!(!bin.join("BugSplat64.nevr.dll").exists());
        assert!(!bin.join("nevr-root").exists());
        assert!(!local.join("config.yaml").exists());
        assert_eq!(
            std::fs::read_to_string(local.join("config.nevr.yaml")).unwrap(),
            "plugins: []\n"
        );
        assert!(!local.join(".credentials.json").exists());
        assert!(!local.join("config.json.old").exists());
        assert_eq!(
            std::fs::read_to_string(local.join("config.json")).unwrap(),
            r#"{"fov": 90}"#
        );
    }

    #[test]
    fn purge_nevr_once_runs_only_once() {
        let dir = tempfile::tempdir().unwrap();
        let v = live(dir.path());
        let bin = v.bin_dir();
        std::fs::write(bin.join(NEVR_RUNTIME), "MZ NEVR-BUILD 5.10.0").unwrap();

        assert!(purge_nevr_once(&v));
        assert!(!bin.join(NEVR_RUNTIME).exists());
        assert!(notes_dir(&v).join(NEVR_PURGED_MARKER).is_file());

        // A second pass does not run again.
        std::fs::write(bin.join(NEVR_RUNTIME), "MZ NEVR-BUILD 5.10.0").unwrap();
        assert!(!purge_nevr_once(&v));
        assert!(bin.join(NEVR_RUNTIME).is_file());
    }

    #[test]
    fn stock_bugsplat_falls_back_when_primary_unreachable() {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let addr = server.server_addr().to_ip().unwrap();
        let handle = std::thread::spawn(move || {
            if let Ok(req) = server.recv() {
                let _ = req.respond(tiny_http::Response::from_data(
                    b"MZ stock bugsplat".to_vec(),
                ));
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let fallback = format!("http://{addr}/pc/base/BugSplat64.dll");
        download_stock_bugsplat_from(
            &["http://127.0.0.1:1/pc/base/BugSplat64.dll", &fallback],
            dir.path(),
            &AtomicBool::new(false),
        )
        .unwrap();
        let _ = handle.join();
        assert_eq!(
            std::fs::read(dir.path().join(SLOT)).unwrap(),
            b"MZ stock bugsplat"
        );
    }

    #[test]
    fn applies_the_launchers_choices() {
        let mut o = Overlay::default();
        o.set_plugin_enabled("NVRASSETPATCHES.dll", false);
        o.add(&Entry {
            file: "Mine.dll".into(),
            enabled: true,
            sha256: Some("cd".repeat(32)),
            launcher: Some(Added {
                local: true,
                ..Default::default()
            }),
            ..Default::default()
        });
        let files: Vec<String> = ["NvrAssetPatches.dll", "Mine.dll", "Stray.dll"]
            .map(String::from)
            .into();
        let ps = plugins(&o, &files, None, &ModCatalog::default());
        let find = |f: &str| ps.iter().find(|p| p.file == f).unwrap();
        assert_eq!(ps.len(), 3);
        assert!(!find("NvrAssetPatches.dll").enabled);
        assert_eq!(find("NvrAssetPatches.dll").source, Source::Shipped);
        // A DLL put into the folder by hand loads, as the update's do.
        assert!(find("Stray.dll").enabled && !find("Stray.dll").removable());
        assert_eq!(find("Mine.dll").source, Source::Local);
        assert!(find("Mine.dll").enabled && find("Mine.dll").removable());

        // Arguments replace the plugin's own; on/off on an added entry stays on it.
        o.set_args(
            "NvrAssetPatches.dll",
            &BTreeMap::from([("logging".into(), "verbose".into())]),
        );
        o.set_plugin_enabled("mine.dll", false);
        let ps = plugins(&o, &files, None, &ModCatalog::default());
        let find = |f: &str| ps.iter().find(|p| p.file == f).unwrap();
        assert_eq!(find("NvrAssetPatches.dll").args["logging"], "verbose");
        assert!(!find("Mine.dll").enabled);
        assert!(o.overrides("mine.dll").is_none());
        assert!(o.remove_added("MINE.DLL"));
        assert!(!o.remove_added("mine.dll"));
    }

    #[test]
    fn overlay_round_trips_and_keeps_unknown_keys() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(CHOICES);
        std::fs::write(
            &path,
            r#"{"version":1,"future":{"x":1},"overrides":{"A.dll":{"required":true}}}"#,
        )
        .unwrap();
        let mut o = Overlay::read(&path);
        assert!(o.enabled());
        o.set_enabled(false);
        o.set_plugin_enabled("a.dll", false);
        o.add(&Entry {
            file: "B.dll".into(),
            enabled: true,
            launcher: Some(Added {
                catalog_id: Some("b".into()),
                version: "1.0".into(),
                local: false,
                ..Default::default()
            }),
            ..Default::default()
        });
        o.write(&path).unwrap();
        let back = Overlay::read(&path);
        assert!(!back.enabled());
        let raw: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(raw["future"]["x"], 1);
        assert_eq!(raw["overrides"]["A.dll"]["required"], true);
        assert_eq!(raw["overrides"]["A.dll"]["enabled"], false);
        assert_eq!(raw["add"][0]["launcher"]["catalog_id"], "b");
        assert!(raw["add"][0]["launcher"].get("local").is_none());
        assert_eq!(back.added()[0].launcher.as_ref().unwrap().version, "1.0");
        // Garbage reads as empty.
        assert_eq!(Overlay::parse("[1,2]"), Overlay::default());
    }

    #[test]
    fn asset_patches_take_the_launchers_choices() {
        let manifest = r#"{"version":"1.0","patches":[
            {"label":"netgun_base","enabled":true},{"label":"poster_a_tex","enabled":true},
            {"label":"off_by_update","enabled":false},{"enabled":true}]}"#;
        let (on, ps) = asset_patches(manifest, "");
        assert!(on);
        assert_eq!(ps.len(), 3);
        assert!(!ps[2].enabled);
        let o = set_asset(manifest, "", Some("poster_a_tex"), false);
        let o = set_asset(manifest, &o.to_string(), None, false);
        let (on, ps) = asset_patches(manifest, &o.to_string());
        assert!(!on);
        assert!(ps[0].enabled && !ps[1].enabled);
        assert_eq!(o["version"], 1);
        // Back to how they ship: nothing is left but the version.
        let o = set_asset(manifest, &o.to_string(), Some("poster_a_tex"), true);
        let o = set_asset(manifest, &o.to_string(), None, true);
        assert_eq!(o, serde_json::json!({"version": 1}));
        // Turning on what the update ships off is a real choice and stays.
        let o = set_asset(manifest, "", Some("off_by_update"), true);
        assert_eq!(o["patches"]["off_by_update"]["enabled"], true);
    }

    #[test]
    fn overlay_keeps_only_real_choices() {
        let files: Vec<String> = ["NvrAssetPatches.dll", "Other.dll"]
            .map(String::from)
            .into();
        let mut o = Overlay::default();
        o.set_enabled(false);
        o.set_plugin_enabled("Other.dll", false);
        let mut args = BTreeMap::new();
        args.insert("logging".to_string(), "verbose".to_string());
        o.set_args("NvrAssetPatches.dll", &args);
        o.prune(&shipped(&o, &files, &ModCatalog::default()));
        assert!(!o.enabled());
        assert!(!o.is_empty());
        // Everything set back to how it ships: nothing is left.
        o.set_enabled(true);
        o.set_plugin_enabled("OTHER.DLL", true);
        let o2 = {
            let mut o2 = o.clone();
            o2.set_args("NvrAssetPatches.dll", &BTreeMap::new());
            o2.prune(&shipped(&o2, &files, &ModCatalog::default()));
            o2
        };
        assert!(o2.is_empty(), "{:?}", o2.0);
    }

    fn catalog() -> ModCatalog {
        ModCatalog::parse(
            r#"{"schema":1,"mods":[
              {"id":"asset-patches","file":"NvrAssetPatches.dll","shipped":true,"required":true,
               "args":{"logging":"normal"}},
              {"id":"extra","file":"Extra.dll","shipped":true,"args":{"mode":"a"}}]}"#,
        )
        .unwrap()
    }

    #[test]
    fn required_plugins_stay_on() {
        let files: Vec<String> = ["NvrAssetPatches.dll", "Extra.dll"]
            .map(String::from)
            .into();
        let mut o = Overlay::default();
        // An old "off" for the required plugin: ignored, and pruned as no choice.
        o.set_plugin_enabled("NvrAssetPatches.dll", false);
        o.set_plugin_enabled("Extra.dll", false);
        let ps = plugins(&o, &files, None, &catalog());
        let find = |f: &str| ps.iter().find(|p| p.file == f).unwrap();
        assert!(find("NvrAssetPatches.dll").enabled && find("NvrAssetPatches.dll").required);
        assert!(!find("Extra.dll").enabled && !find("Extra.dll").required);
        // Shipped plugins get the catalogue's arguments as their defaults.
        assert_eq!(find("Extra.dll").args["mode"], "a");
        assert!(!find("Extra.dll").changed());
        o.prune(&shipped(&o, &files, &catalog()));
        assert!(o.overrides("NvrAssetPatches.dll").is_none());
        assert!(o.overrides("Extra.dll").is_some());
    }

    #[test]
    fn arguments_reset_to_the_catalogues() {
        let files: Vec<String> = ["Extra.dll".to_string()].into();
        let mut o = Overlay::default();
        o.set_args("Extra.dll", &BTreeMap::from([("mode".into(), "b".into())]));
        let p = &plugins(&o, &files, None, &catalog())[0];
        assert!(p.changed());
        assert_eq!(p.defaults["mode"], "a");
        o.reset_args("Extra.dll", &p.defaults);
        o.prune(&shipped(&o, &files, &catalog()));
        assert!(o.is_empty(), "{:?}", o.0);
        // Saving exactly the defaults leaves nothing behind either.
        o.set_args("Extra.dll", &BTreeMap::from([("mode".into(), "a".into())]));
        o.prune(&shipped(&o, &files, &catalog()));
        assert!(o.is_empty(), "{:?}", o.0);
        // An added plugin gets its catalogue arguments back.
        o.add(&Entry {
            file: "Mine.dll".into(),
            enabled: true,
            args: serde_json::json!({"x":"1"}).as_object().cloned().unwrap(),
            launcher: Some(Added {
                catalog_id: Some("mine".into()),
                ..Default::default()
            }),
            ..Default::default()
        });
        let defaults = serde_json::json!({"x":"0"}).as_object().cloned().unwrap();
        o.reset_args("Mine.dll", &defaults);
        assert_eq!(o.added()[0].args["x"], "0");
    }

    #[test]
    fn required_asset_patches_stay_on() {
        let manifest = r#"{"patches":[{"label":"netgun_base","required":true},
            {"label":"poster_a_tex"}]}"#;
        let o = set_asset(manifest, "", Some("netgun_base"), false);
        assert_eq!(o, serde_json::json!({"version": 1}));
        let o = set_asset(manifest, &o.to_string(), Some("poster_a_tex"), false);
        // A stale "off" written by hand for a required patch: shown on anyway, dropped.
        let stale = r#"{"version":1,"patches":{"netgun_base":{"enabled":false}}}"#;
        let (_, ps) = asset_patches(manifest, stale);
        assert!(ps[0].enabled && ps[0].required);
        let o2 = set_asset(manifest, stale, Some("poster_a_tex"), false);
        assert!(o2["patches"].get("netgun_base").is_none());
        let (_, ps) = asset_patches(manifest, &o.to_string());
        assert!(ps[0].enabled && !ps[1].enabled);
    }

    /// A live version with the update's plugin and EchoRelay's old patch in `plugins/`.
    pub(crate) fn live(dir: &Path) -> InstalledVersion {
        let root = dir.join("pc");
        let bin = root.join(paths::ARENA_DIR).join("bin/win10");
        std::fs::create_dir_all(plugins_in(&bin)).unwrap();
        std::fs::write(bin.join("echovr.exe"), "MZ").unwrap();
        // 1.2.0 on: it takes required_only.
        std::fs::write(
            bin.join("plugins/NvrAssetPatches.dll"),
            "MZ shipped required_only",
        )
        .unwrap();
        std::fs::write(bin.join("plugins/dbgcore.dll"), "MZ relay").unwrap();
        InstalledVersion {
            id: "pc-latest".into(),
            name: "Echo VR".into(),
            root: paths::normalize(&root.to_string_lossy()),
            ..Default::default()
        }
    }

    /// A release the mirror published, into a real game folder: `ECHOVR_TEST_CATALOGUE` (its
    /// catalogue.json), `ECHOVR_TEST_FILES` (its `launcher/mods/`, the files at `<id>/<tag>/`)
    /// and `ECHOVR_TEST_ROOT` (the folder holding ready-at-dawn-echo-arena). A copy with one
    /// byte changed is refused first, with nothing changed: `cargo test -- --ignored
    /// a_mirrored_release_into`.
    #[test]
    #[ignore]
    fn a_mirrored_release_into_a_game_folder() {
        let text =
            std::fs::read_to_string(std::env::var("ECHOVR_TEST_CATALOGUE").unwrap()).unwrap();
        let catalogue = super::super::catalogue::Catalogue::parse(&text).unwrap();
        let m = &catalogue.mods[0];
        let e = &m.versions[0].entry;
        let spec = e.release.as_ref().expect("a release entry");
        spec.validate(&e.id, &e.version).unwrap();
        let files = PathBuf::from(std::env::var("ECHOVR_TEST_FILES").unwrap())
            .join(&e.id)
            .join(&spec.tag);
        let v = InstalledVersion {
            id: "test".into(),
            name: "Echo VR".into(),
            root: std::env::var("ECHOVR_TEST_ROOT").unwrap(),
            ..Default::default()
        };
        let before: Vec<_> = std::fs::read_dir(plugins_dir(&v))
            .unwrap()
            .map(|d| d.unwrap().file_name())
            .collect();
        let tampered = tempfile::tempdir().unwrap();
        for f in std::fs::read_dir(&files).unwrap() {
            let f = f.unwrap().path();
            std::fs::copy(&f, tampered.path().join(f.file_name().unwrap())).unwrap();
        }
        let zip = tampered.path().join(&spec.assets.package.name);
        let mut bytes = std::fs::read(&zip).unwrap();
        let n = bytes.len() / 2;
        bytes[n] ^= 1;
        std::fs::write(&zip, bytes).unwrap();
        let err = install_fetched(&v, e, spec, tampered.path()).unwrap_err();
        println!("tampered: {err:#}");
        let after: Vec<_> = std::fs::read_dir(plugins_dir(&v))
            .unwrap()
            .map(|d| d.unwrap().file_name())
            .collect();
        assert_eq!(
            before, after,
            "a refused release changed the plugins folder"
        );
        let work = tempfile::tempdir().unwrap();
        for f in std::fs::read_dir(&files).unwrap() {
            let f = f.unwrap().path();
            std::fs::copy(&f, work.path().join(f.file_name().unwrap())).unwrap();
        }
        install_fetched(&v, e, spec, work.path()).unwrap();
        // What PLAY does next: config.yaml from the mods.
        before_start(&v, false, &Servers::default(), &BTreeMap::new()).unwrap();
        let placed = download::sha256_file(&plugins_dir(&v).join(&e.file)).unwrap();
        println!(
            "installed {} {} ({:?}) as {}, sha256 {placed}",
            e.id, e.version, spec.signer.status, e.file
        );
    }

    #[test]
    fn a_mod_update_keeps_the_version_before_to_go_back_to() {
        let dir = tempfile::tempdir().unwrap();
        let v = live(dir.path());
        let file = "CombatStats.dll";
        let put = |body: &str, version: &str| {
            let src = dir.path().join("download.dll");
            std::fs::write(&src, body).unwrap();
            keep_previous(&v, file, version);
            place(&v, &src, file).unwrap();
            let sha = download::sha256_file(&src).unwrap();
            edit_overlay(&v, |o| {
                o.add(&Entry {
                    file: file.into(),
                    name: "Combat stats".into(),
                    enabled: true,
                    sha256: Some(sha),
                    launcher: Some(Added {
                        catalog_id: Some("combat-stats".into()),
                        version: version.into(),
                        local: false,
                        ..Default::default()
                    }),
                    ..Entry::default()
                })
            })
            .unwrap();
        };
        put("MZ one", "1.0.0");
        assert!(previous(&v).is_empty());
        put("MZ two", "1.1.0");
        let p = previous(&v);
        assert_eq!(p.len(), 1);
        assert_eq!(
            (p[0].now.as_str(), p[0].before.as_str()),
            ("1.1.0", "1.0.0")
        );
        // Turned off since: it stays off.
        set_plugin_enabled(&v, file, false).unwrap();
        assert_eq!(go_back(&v, file).unwrap(), "1.1.0");
        let target = plugins_dir(&v).join(file);
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "MZ one");
        let now = Overlay::read(&choices_path(&v)).added();
        let e = now.iter().find(|a| a.file == file).unwrap();
        assert_eq!(e.launcher.as_ref().unwrap().version, "1.0.0");
        assert_eq!(
            e.sha256.as_deref(),
            Some(download::sha256_file(&target).unwrap().as_str())
        );
        assert!(!e.enabled);
        assert!(previous(&v).is_empty());
        assert!(go_back(&v, file).is_err());
    }

    #[test]
    fn a_required_mod_gone_back_from_stays_where_it_went() {
        let dir = tempfile::tempdir().unwrap();
        let v = live(dir.path());
        let file = "NvrGpuRating.dll";
        std::fs::create_dir_all(plugins_dir(&v)).unwrap();
        std::fs::write(plugins_dir(&v).join(file), "MZ 1.0.0").unwrap();
        let catalog = ModCatalog {
            mods: vec![ModEntry {
                id: "gpu-rating".into(),
                name: "GPU Rating".into(),
                version: "1.0.1".into(),
                file: file.into(),
                // Never asked: nothing may be downloaded while it is held.
                url: "http://127.0.0.1:1/NvrGpuRating.dll".into(),
                sha256: Some("a".repeat(64)),
                required: true,
                ..Default::default()
            }],
            ..Default::default()
        };
        let mut holds = BTreeMap::new();
        holds.insert(
            format!("mod:{}:nvrgpurating.dll", v.id),
            "1.0.1".to_string(),
        );
        ensure_required(&v, &catalog, &holds).unwrap();
        assert_eq!(
            std::fs::read_to_string(plugins_dir(&v).join(file)).unwrap(),
            "MZ 1.0.0"
        );
        // Not held: the catalogue's version is installed (here: tried, and the server is down).
        assert!(ensure_required(&v, &catalog, &BTreeMap::new()).is_err());
        // Held but missing: the game needs it, so it is installed anyway.
        std::fs::remove_file(plugins_dir(&v).join(file)).unwrap();
        assert!(ensure_required(&v, &catalog, &holds).is_err());
    }

    #[test]
    fn syncs_active_mods_before_a_start() {
        let dir = tempfile::tempdir().unwrap();
        let v = live(dir.path());
        let bin = v.bin_dir();
        let active = bin.join(super::super::relay::LIVE_PLUGINS);
        let loader_local = bin.join(super::super::relay::LOADER_LOCAL);
        before_start(&v, false, &Servers::default(), &BTreeMap::new()).unwrap();
        assert!(active.join("NvrAssetPatches.dll").is_file());
        assert!(!active.join("dbgcore.dll").exists());
        assert!(bin.join("plugins/dbgcore.dll").exists());
        assert_eq!(read(&v).loader, Loader::None);

        // A plugin added from disk isn't verified: left out while local plugins are off,
        // and a DLL put into the folder by hand too.
        let src = dir.path().join("MyMod.dll");
        std::fs::write(&src, "MZ mine").unwrap();
        add_local(&v, &src).unwrap();
        std::fs::write(bin.join("plugins/Dropped.dll"), "MZ dropped").unwrap();
        prepare(&v, &Servers::default()).unwrap();
        assert!(!active.join("MyMod.dll").exists() && !active.join("Dropped.dll").exists());
        let view = read(&v);
        assert!(!view.local_plugins);
        assert!(view.plugins.iter().filter(|p| !p.verified).count() == 2);
        assert!(view
            .plugins
            .iter()
            .any(|p| p.file == "NvrAssetPatches.dll" && p.verified));
        // With local plugins on in launcher choices they're mirrored, while their file is
        // the one added.
        set_local_plugins(&v, true).unwrap();
        prepare(&v, &Servers::default()).unwrap();
        assert!(active.join("MyMod.dll").is_file() && active.join("Dropped.dll").is_file());
        assert!(read(&v).local_plugins);
        std::fs::remove_file(bin.join("plugins/Dropped.dll")).unwrap();
        std::fs::write(bin.join("plugins/MyMod.dll"), "MZ swapped").unwrap();
        prepare(&v, &Servers::default()).unwrap();
        assert!(!active.join("MyMod.dll").exists());

        // Mods off: only the required ones, NvrAssetPatches with its required patches.
        set_enabled(&v, false).unwrap();
        prepare(&v, &Servers::default()).unwrap();
        assert!(active.join("NvrAssetPatches.dll").is_file());
        let local_text = std::fs::read_to_string(&loader_local).unwrap();
        assert!(local_text.contains("\"required_only\": \"true\""));
        assert!(!active.join("MyMod.dll").exists());
        // An older NvrAssetPatches would load every patch: left out with mods off.
        std::fs::write(bin.join("plugins/NvrAssetPatches.dll"), "MZ 1.1.0").unwrap();
        prepare(&v, &Servers::default()).unwrap();
        assert!(!active.join("NvrAssetPatches.dll").exists());
    }

    /// Puts catalogue mod `id` `version` into `v` as an install would note it.
    fn put_catalogue_mod(v: &InstalledVersion, id: &str, file: &str, version: &str, added: Added) {
        let path = plugins_dir(v).join(file);
        std::fs::write(&path, format!("MZ {id} {version}")).unwrap();
        let sha = download::sha256_file(&path).unwrap();
        edit_overlay(v, |o| {
            o.add(&Entry {
                file: file.into(),
                name: id.into(),
                enabled: true,
                sha256: Some(sha),
                launcher: Some(Added {
                    catalog_id: Some(id.into()),
                    version: version.into(),
                    ..added
                }),
                ..Default::default()
            });
        })
        .unwrap();
    }

    fn lines_and_reasons(
        v: &InstalledVersion,
        rollback: &super::super::goback::Rollback,
    ) -> (Vec<String>, BTreeMap<String, String>) {
        let overlay = Overlay::read(&choices_path(v));
        let (lines, left) =
            config_lines(v, &overlay, &ModCatalog::builtin(), false, None, rollback);
        (
            lines.into_iter().map(|l| l.file).collect(),
            left.into_iter().map(|l| (l.file, l.reason)).collect(),
        )
    }

    #[test]
    fn blocks_needs_and_conflicts_keep_mods_out_with_a_reason() {
        use super::super::catalogue::{Dependency, Requires};
        use super::super::goback::{Block, Rollback};
        let dir = tempfile::tempdir().unwrap();
        let v = live(dir.path());
        put_catalogue_mod(&v, "base", "Base.dll", "1.0.0", Added::default());
        put_catalogue_mod(
            &v,
            "needy",
            "Needy.dll",
            "2.0.0",
            Added {
                requires: Requires {
                    mods: vec![Dependency {
                        id: "base".into(),
                        version: ">=1.2.0".into(),
                    }],
                },
                ..Default::default()
            },
        );
        put_catalogue_mod(
            &v,
            "rival",
            "Rival.dll",
            "1.0.0",
            Added {
                conflicts: vec!["base".into()],
                ..Default::default()
            },
        );
        let none = Rollback::default();
        let (lines, left) = lines_and_reasons(&v, &none);
        assert!(lines.contains(&"Base.dll".to_string()));
        assert!(
            left["Needy.dll"].starts_with("Needs base >=1.2.0"),
            "{left:?}"
        );
        assert!(
            left["Rival.dll"].starts_with("Can't run beside base"),
            "{left:?}"
        );

        // A block keeps it out, and with it the one that needs it.
        let blocked = Rollback {
            blocked: vec![Block {
                part: "mod".into(),
                id: "base".into(),
                versions: "1.0.0".into(),
                note: "crashes".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let (lines, left) = lines_and_reasons(&v, &blocked);
        assert!(!lines.contains(&"Base.dll".to_string()));
        assert_eq!(left["Base.dll"], "Blocked: crashes");
        assert!(
            left["Needy.dll"].starts_with("Waiting for base"),
            "{left:?}"
        );
        // With base out, rival has nothing to conflict with.
        assert!(lines.contains(&"Rival.dll".to_string()), "{left:?}");

        // Out goes what needs one that's out for any reason, until nothing more drops: base
        // changed on disk, so needy waits for it, and chained needs a needy that's out.
        put_catalogue_mod(
            &v,
            "chained",
            "Chained.dll",
            "1.0.0",
            Added {
                requires: Requires {
                    mods: vec![Dependency {
                        id: "needy".into(),
                        version: String::new(),
                    }],
                },
                ..Default::default()
            },
        );
        let (_, left) = lines_and_reasons(&v, &none);
        assert!(left["Chained.dll"].starts_with("Waiting for"), "{left:?}");

        // A changed file says so.
        std::fs::write(v.bin_dir().join("plugins/Rival.dll"), "MZ changed").unwrap();
        let (_, left) = lines_and_reasons(&v, &none);
        assert!(left["Rival.dll"].starts_with("Its file changed"));

        // prepare keeps the reasons for the Mods page.
        prepare(&v, &Servers::default()).unwrap();
        assert!(left_out(&v)["needy.dll"].starts_with("Needs base"));
    }

    #[test]
    fn a_blocked_mod_without_a_way_back_is_set_aside_or_left_out() {
        use super::super::goback::{Block, Rollback};
        let dir = tempfile::tempdir().unwrap();
        let v = live(dir.path());
        put_catalogue_mod(&v, "bad", "Bad.dll", "1.0.0", Added::default());
        put_catalogue_mod(&v, "meh", "Meh.dll", "1.0.0", Added::default());
        let block = |id: &str, action: &str| Block {
            part: "mod".into(),
            id: id.into(),
            versions: "all".into(),
            action: action.into(),
            note: "malware".into(),
            ..Default::default()
        };
        let rollback = Rollback {
            blocked: vec![block("bad", "remove"), block("meh", "off")],
            ..Default::default()
        };
        let said = std::cell::RefCell::new(Vec::new());
        apply_blocks_with(&v, &rollback, &|| None, &|t| said.borrow_mut().push(t));
        // Removed: out of plugins/, noted, and back with Restore.
        assert!(!v.bin_dir().join("plugins/Bad.dll").exists());
        let q = Overlay::read(&choices_path(&v)).quarantined();
        assert_eq!(q["Bad.dll"].note, "malware");
        assert!(v.bin_dir().join("plugins/Meh.dll").exists());
        assert!(said.borrow().iter().any(|n| n.contains("set aside")));
        assert!(said.borrow().iter().any(|n| n.contains("stays off")));
        restore_quarantined(&v, "Bad.dll").unwrap();
        assert!(v.bin_dir().join("plugins/Bad.dll").exists());
        assert!(Overlay::read(&choices_path(&v)).quarantined().is_empty());
    }

    #[test]
    fn two_early_ends_after_a_change_name_the_changed_mods() {
        use std::time::Duration;
        let dir = tempfile::tempdir().unwrap();
        let v = live(dir.path());
        // Nothing changed: early ends say nothing.
        record_run(&v, Duration::from_secs(5)).unwrap();
        record_run(&v, Duration::from_secs(5)).unwrap();
        assert!(crash_suspects(&v).is_empty());
        put_catalogue_mod(&v, "cool", "Cool.dll", "1.0.0", Added::default());
        record_run(&v, Duration::from_secs(5)).unwrap();
        assert!(crash_suspects(&v).is_empty());
        record_run(&v, Duration::from_secs(10)).unwrap();
        assert_eq!(crash_suspects(&v), vec!["Cool.dll".to_string()]);
        // A long run says the change is fine.
        record_run(&v, Duration::from_secs(600)).unwrap();
        assert!(crash_suspects(&v).is_empty());
        assert_eq!(Overlay::read(&choices_path(&v)).runs(), Runs::default());
    }

    #[test]
    fn a_blocked_mod_goes_back_to_its_kept_version() {
        use super::super::goback::{Block, Rollback};
        let dir = tempfile::tempdir().unwrap();
        let v = live(dir.path());
        put_catalogue_mod(&v, "cool", "Cool.dll", "1.0.0", Added::default());
        keep_previous(&v, "Cool.dll", "1.1.0");
        put_catalogue_mod(&v, "cool", "Cool.dll", "1.1.0", Added::default());
        let rollback = Rollback {
            blocked: vec![Block {
                part: "mod".into(),
                id: "cool".into(),
                versions: ">=1.1.0".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        apply_blocks_with(&v, &rollback, &|| None, &|_| {});
        let version = Overlay::read(&choices_path(&v)).added()[0]
            .launcher
            .clone()
            .unwrap()
            .version;
        assert_eq!(version, "1.0.0");
        assert!(
            std::fs::read_to_string(v.bin_dir().join("plugins/Cool.dll"))
                .unwrap()
                .contains("1.0.0")
        );
    }

    #[test]
    fn installs_adds_and_removes_plugins() {
        let dir = tempfile::tempdir().unwrap();
        let v = live(dir.path());
        let bin = v.bin_dir();
        let active = bin.join(super::super::relay::LIVE_PLUGINS);
        let src = dir.path().join("MyMod.dll");
        std::fs::write(&src, "MZ mine").unwrap();
        assert_eq!(add_local(&v, &src).unwrap(), "MyMod.dll");
        let view = read(&v);
        // EchoRelay's patch isn't a launcher-managed plugin: not listed.
        assert!(view.plugins.iter().all(|p| p.file != "dbgcore.dll"));
        let mine = view.plugins.iter().find(|p| p.file == "MyMod.dll").unwrap();
        assert!(mine.enabled && mine.present && mine.removable());
        let o = Overlay::read(&notes_dir(&v).join(CHOICES));
        assert_eq!(
            o.added()[0].sha256.as_deref(),
            Some(download::sha256_file(&src).unwrap().as_str())
        );
        // The update's plugin can't be replaced or removed.
        let shadow = dir.path().join("NvrAssetPatches.dll");
        std::fs::write(&shadow, "MZ other").unwrap();
        assert!(add_local(&v, &shadow).is_err());
        assert!(remove(&v, "NvrAssetPatches.dll").is_err());
        assert!(add_local(&v, &dir.path().join("BugSplat64.dll")).is_err());
        let relay = dir.path().join("dbgcore.dll");
        std::fs::write(&relay, "MZ").unwrap();
        assert!(add_local(&v, &relay).is_err());
        // nEVR binaries are refused even under another file name.
        let disguised_nevr = dir.path().join("TotallyFine.dll");
        std::fs::write(&disguised_nevr, "MZ [NEVR.BOOT] sneaky").unwrap();
        assert!(add_local(&v, &disguised_nevr).is_err());

        // The game needs it: it can't be turned off, and stays on with mods off.
        assert!(set_plugin_enabled(&v, "NvrAssetPatches.dll", false).is_err());
        set_enabled(&v, false).unwrap();
        let view = read(&v);
        assert!(!view.enabled);
        let shipped = view
            .plugins
            .iter()
            .find(|p| p.file == "NvrAssetPatches.dll")
            .unwrap();
        assert!(shipped.enabled && shipped.required);
        assert_eq!(shipped.defaults["logging"], "normal");

        // A required plugin added by hand (the update doesn't ship it yet) is required
        // all the same: on, also with mods off, and it can't be turned off.
        let gpu = dir.path().join("NvrGpuRating.dll");
        std::fs::write(&gpu, "MZ gpu").unwrap();
        add_local(&v, &gpu).unwrap();
        let p = read(&v)
            .plugins
            .into_iter()
            .find(|p| p.file == "NvrGpuRating.dll")
            .unwrap();
        assert!(p.required && p.enabled);
        assert!(set_plugin_enabled(&v, "NvrGpuRating.dll", false).is_err());
        // It came from disk: mirrored only with local plugins on.
        assert!(!p.verified);
        prepare(&v, &Servers::default()).unwrap();
        assert!(!active.join("NvrGpuRating.dll").exists());
        set_local_plugins(&v, true).unwrap();
        prepare(&v, &Servers::default()).unwrap();
        assert!(active.join("NvrGpuRating.dll").is_file());

        remove(&v, "MyMod.dll").unwrap();
        assert!(!bin.join("plugins/MyMod.dll").exists());
        assert!(read(&v).plugins.iter().all(|p| p.file != "MyMod.dll"));
    }

    #[test]
    fn catalogue_takes_only_safe_entries() {
        let sha = "ab".repeat(32);
        let c = ModCatalog::parse(&format!(
            r#"{{"schema":1,"mods":[
              {{"id":"good","name":"Good","file":"Good.dll","url":"mods/Good.dll","sha256":"{sha}"}},
              {{"id":"shipped","file":"NvrAssetPatches.dll","shipped":true}},
              {{"id":"nosha","file":"a.dll","url":"mods/a.dll"}},
              {{"id":"evil","file":"e.dll","url":"https://evil.example/e.dll","sha256":"{sha}"}},
              {{"id":"path","file":"../x.dll","shipped":true}},
              {{"id":"slot","file":"BugSplat64.dll","shipped":true}},
              {{"id":"exe","file":"run.exe","shipped":true}},
              {{"id":"good","file":"Again.dll","shipped":true}}]}}"#
        ))
        .unwrap();
        let ids: Vec<_> = c.mods.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, ["good", "shipped"]);
        assert!(c.mods[0].downloadable() && !c.mods[1].downloadable());
    }

    #[test]
    fn catalogue_takes_packs_with_a_valid_pack() {
        let sha = "ab".repeat(32);
        let pack = |extra: &str| {
            format!(
                r#""pack":{{"url":"packs/T-1.zip","sha256":"{sha}","content":"t","plugins":["One.dll"]}}{extra}"#
            )
        };
        let c = ModCatalog::parse(&format!(
            r#"{{"mods":[
              {{"id":"t","name":"T","version":"1.0.0",{}}},
              {{"id":"with-file","file":"One.dll",{}}},
              {{"id":"shipped",{}}},
              {{"id":"bad-url","pack":{{"url":"https://evil.example/t.zip","sha256":"{sha}","content":"t","plugins":[]}}}},
              {{"id":"bad-plugin","pack":{{"url":"packs/t.zip","sha256":"{sha}","content":"t","plugins":["BugSplat64.dll"]}}}}]}}"#,
            pack(""),
            pack(""),
            pack(r#","shipped":true"#)
        ))
        .unwrap();
        let ids: Vec<_> = c.mods.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, ["t"]);
        assert!(c.mods[0].downloadable());
        // Found by its plugin, not as a plugin file of its own.
        assert!(c.entry_for("One.dll").is_none());
        assert_eq!(c.pack_for("one.dll").map(|m| m.id.as_str()), Some("t"));
    }

    /// `v` with pack "test" (One.dll and Two.dll, One.ini, content/test) as the launcher
    /// installs it, and the overlay plugin.
    pub(crate) fn with_pack(v: &InstalledVersion) {
        let plugins = plugins_dir(v);
        for (f, body) in [
            (packs::OVERLAY_PLUGIN, "MZ overlay"),
            ("One.dll", "MZ one"),
            ("Two.dll", "MZ two"),
            ("One.ini", "[one]"),
        ] {
            std::fs::write(plugins.join(f), body).unwrap();
        }
        let content = content_dir(v, "test");
        std::fs::create_dir_all(&content).unwrap();
        std::fs::write(content.join("content.json"), "{}").unwrap();
        let entry = |file: &str, id: &str| Entry {
            file: file.into(),
            enabled: true,
            sha256: download::sha256_file(&plugins.join(file)).ok(),
            launcher: Some(Added {
                catalog_id: Some(id.into()),
                version: "1.0.0".into(),
                local: false,
                ..Default::default()
            }),
            ..Default::default()
        };
        edit_overlay(v, |o| {
            o.add(&entry(packs::OVERLAY_PLUGIN, "content-overlay"));
            o.add(&entry("One.dll", "test"));
            o.add(&entry("Two.dll", "test"));
            o.set_pack(&PackRecord {
                id: "test".into(),
                name: "Test".into(),
                version: "1.0.0".into(),
                content: "test".into(),
                plugins: vec!["One.dll".into(), "Two.dll".into()],
                settings: vec!["One.ini".into()],
                enabled: true,
            });
        })
        .unwrap();
    }

    #[test]
    fn a_blocked_pack_serves_nothing() {
        use super::super::goback::{Block, Rollback};
        let dir = tempfile::tempdir().unwrap();
        let v = live(dir.path());
        with_pack(&v);
        let overlay = Overlay::read(&choices_path(&v));
        assert!(served_pack(&v, &overlay, &Rollback::default()).is_some());
        let blocked = Rollback {
            blocked: vec![Block {
                part: "mod".into(),
                id: "test".into(),
                versions: "all".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        assert!(served_pack(&v, &overlay, &blocked).is_none());
        let (lines, _) = config_lines(&v, &overlay, &ModCatalog::builtin(), false, None, &blocked);
        assert!(!lines
            .iter()
            .any(|l| l.file == "One.dll" || l.file == packs::OVERLAY_PLUGIN));
    }

    #[test]
    fn what_needs_the_players_ok() {
        use super::super::catalogue::{Dependency, Requires};
        use super::super::goback::{Block, Rollback};
        let on = |id: &str, version: &str| Plugin {
            file: format!("{id}.dll"),
            name: id.into(),
            version: version.into(),
            source: Source::Catalog {
                id: id.into(),
                version: version.into(),
            },
            enabled: true,
            added: true,
            verified: true,
            args: Default::default(),
            defaults: Default::default(),
            required: false,
            present: true,
            status: None,
            settings: None,
            pack: None,
            release: false,
        };
        let m = ModEntry {
            id: "cool".into(),
            name: "Cool".into(),
            version: "2.0.0".into(),
            file: "Cool.dll".into(),
            requires: Requires {
                mods: vec![Dependency {
                    id: "base".into(),
                    version: ">=1.2.0".into(),
                }],
            },
            conflicts: vec!["rival".into()],
            ..Default::default()
        };
        let none = Rollback::default();
        let base = on("base", "1.2.0");
        assert_eq!(needs_ok_with(std::slice::from_ref(&base), &m, &none), None);
        assert!(needs_ok_with(&[on("base", "1.0.0")], &m, &none)
            .unwrap()
            .contains("needs base"));
        // A prerelease of what it needs counts.
        assert_eq!(
            needs_ok_with(&[on("base", "1.3.0-beta.1")], &m, &none),
            None
        );
        let mut off = base.clone();
        off.enabled = false;
        assert!(needs_ok_with(&[off], &m, &none).is_some());
        assert!(
            needs_ok_with(&[base.clone(), on("rival", "1.0.0")], &m, &none)
                .unwrap()
                .contains("rival")
        );
        let blocked = Rollback {
            blocked: vec![Block {
                part: "mod".into(),
                id: "cool".into(),
                versions: "2.0.0".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        assert!(needs_ok_with(&[base], &m, &blocked)
            .unwrap()
            .contains("blocked"));
    }

    #[test]
    fn serves_a_pack_with_echoloader() {
        let dir = tempfile::tempdir().unwrap();
        let v = live(dir.path());
        let bin = v.bin_dir();
        let active = bin.join(super::super::relay::LIVE_PLUGINS);
        let loader_local = bin.join(super::super::relay::LOADER_LOCAL);
        with_pack(&v);
        let mirrored = |name: &str| active.join(name).is_file();

        prepare(&v, &Servers::default()).unwrap();
        let view = read(&v);
        assert!(view.loads_early && view.packs[0].present && view.packs[0].record.enabled);
        assert!(
            view.plugins
                .iter()
                .filter(|p| p.pack.as_deref() == Some("Test"))
                .count()
                == 2
        );
        let text = std::fs::read_to_string(&loader_local).unwrap();
        assert!(text.contains("NvrContentOverlay.dll") && text.contains("\"active\": \"test\""));
        assert!(mirrored("NvrContentOverlay.dll") && mirrored("One.dll") && mirrored("Two.dll"));
        assert!(mirrored("One.ini"));

        // A pack plugin's switch is the pack's: both off, the overlay out too.
        set_plugin_enabled(&v, "One.dll", false).unwrap();
        prepare(&v, &Servers::default()).unwrap();
        assert!(!mirrored("NvrContentOverlay.dll") && !mirrored("One.dll") && !mirrored("Two.dll"));
        assert!(!read(&v).packs[0].record.enabled);
        set_pack_enabled(&v, "test", true).unwrap();
        prepare(&v, &Servers::default()).unwrap();
        assert!(mirrored("NvrContentOverlay.dll") && mirrored("Two.dll"));

        // Mods off: no pack. A missing content pack: no pack either.
        set_enabled(&v, false).unwrap();
        prepare(&v, &Servers::default()).unwrap();
        assert!(!mirrored("NvrContentOverlay.dll") && !mirrored("One.dll"));
        set_enabled(&v, true).unwrap();
        std::fs::remove_file(content_dir(&v, "test").join("content.json")).unwrap();
        prepare(&v, &Servers::default()).unwrap();
        assert!(!mirrored("NvrContentOverlay.dll") && !mirrored("One.dll"));
        assert!(!read(&v).packs[0].present);
    }

    /// `v`'s pack (from [`with_pack`]) built from a manifest that is stock now (`stock`) or
    /// not. The manifest's path.
    pub(crate) fn with_pack_data(v: &InstalledVersion, stock: bool) -> PathBuf {
        let game = Path::new(&v.root).join(paths::ARENA_DIR);
        let manifests = game.join("_data/5932408047/rad15/win10/manifests");
        std::fs::create_dir_all(&manifests).unwrap();
        let manifest = manifests.join("48037dc70b0ecab2");
        std::fs::write(&manifest, "stock").unwrap();
        let sha = download::sha256_file(&manifest).unwrap();
        std::fs::write(
            content_dir(v, "test").join("content.json"),
            format!(
                r#"{{"data_dir": "_data/5932408047/rad15/win10",
                    "manifests": [{{"package": "48037dc70b0ecab2", "stock_sha256": "{sha}"}}]}}"#
            ),
        )
        .unwrap();
        if !stock {
            std::fs::write(&manifest, "repacked by install.bat").unwrap();
        }
        manifest
    }

    #[test]
    fn a_repair_makes_the_folder_due_again() {
        let dir = tempfile::tempdir().unwrap();
        let v = live(dir.path());
        with_pack(&v);
        let manifest = with_pack_data(&v, false);
        let state = crate::core::launcher::store::LauncherState::default();
        let before = super::super::ready::fingerprint(&state, &v);
        assert_eq!(before, super::super::ready::fingerprint(&state, &v));
        std::fs::write(&manifest, "stock").unwrap();
        assert_ne!(before, super::super::ready::fingerprint(&state, &v));
    }

    #[test]
    fn serves_no_pack_on_game_data_an_old_installer_repacked() {
        let dir = tempfile::tempdir().unwrap();
        let v = live(dir.path());
        with_pack(&v);
        let game = Path::new(&v.root).join(paths::ARENA_DIR);
        let manifests = game.join("_data/5932408047/rad15/win10/manifests");
        std::fs::create_dir_all(&manifests).unwrap();
        let manifest = manifests.join("48037dc70b0ecab2");
        std::fs::write(&manifest, "stock").unwrap();
        let stock = download::sha256_file(&manifest).unwrap();
        std::fs::write(
            content_dir(&v, "test").join("content.json"),
            format!(
                r#"{{"data_dir": "_data/5932408047/rad15/win10",
                    "manifests": [{{"package": "48037dc70b0ecab2", "stock_sha256": "{stock}"}}]}}"#
            ),
        )
        .unwrap();
        let active = v.bin_dir().join(super::super::relay::LIVE_PLUGINS);
        let mirrored = |name: &str| active.join(name).is_file();
        prepare(&v, &Servers::default()).unwrap();
        assert!(mirrored("NvrContentOverlay.dll") && mirrored("One.dll"));
        assert!(!read(&v).repacked);

        // Repacked: neither the overlay (it would refuse) nor the pack's plugins (they
        // would run on stock data).
        std::fs::write(&manifest, "repacked by install.bat").unwrap();
        prepare(&v, &Servers::default()).unwrap();
        assert!(!mirrored("NvrContentOverlay.dll") && !mirrored("One.dll") && !mirrored("Two.dll"));
        assert!(read(&v).repacked);

        // Repaired, with the old installer's .bak still beside it: served again.
        std::fs::write(&manifest, "stock").unwrap();
        std::fs::write(manifests.join("48037dc70b0ecab2.bak"), "stock").unwrap();
        prepare(&v, &Servers::default()).unwrap();
        assert!(mirrored("NvrContentOverlay.dll") && mirrored("Two.dll"));
        assert!(!read(&v).repacked);
    }

    #[test]
    fn plays_on_a_plugins_server_unless_a_pack_that_is_on_has_its_own() {
        let dir = tempfile::tempdir().unwrap();
        let v = live(dir.path());
        with_pack(&v);
        let config = notes_dir(&v).join("config.json");
        std::fs::create_dir_all(notes_dir(&v)).unwrap();
        std::fs::write(&config, r#"{"own": true}"#).unwrap();
        let text = || std::fs::read_to_string(&config).unwrap();
        let server = |address: &str| PackServer {
            address: address.into(),
            server_key: "k".into(),
            discord_id: "42".into(),
            password: "pw".into(),
        };

        // The plugin's server, the player's own config.json waiting beside it.
        let mut servers = Servers {
            packs: BTreeMap::new(),
            game: Some(server("plugin.example")),
        };
        prepare(&v, &servers).unwrap();
        assert!(text().contains("ws://plugin.example:7350/ws?format=evr&token=k"));
        assert!(text().contains("discordid=42"));

        // The pack that is on plays on its own.
        servers.packs.insert("test".into(), server("pack.example"));
        prepare(&v, &servers).unwrap();
        assert!(text().contains("ws://pack.example:7350") && !text().contains("plugin.example"));

        // Pack off: the plugin's again. Neither: player's own config.json is back.
        set_pack_enabled(&v, "test", false).unwrap();
        prepare(&v, &servers).unwrap();
        assert!(text().contains("ws://plugin.example:7350") && !text().contains("pack.example"));
        prepare(&v, &Servers::default()).unwrap();
        assert_eq!(text(), r#"{"own": true}"#);
    }

    /// The live build plays on a plugin's EchoRelay server, unless a pack that is on has a
    /// server of its own (it needs nEVR); event builds keep the classic lobbies, and nEVR's
    /// config never gets an EchoRelay server.
    #[test]
    fn echorelay_unless_a_pack_with_its_own_server_is_on() {
        use crate::core::launcher::store::{GameServer, ServerKind};
        let dir = tempfile::tempdir().unwrap();
        let v = live(dir.path());
        with_pack(&v);
        let mut state = LauncherState::default();
        assert!(echorelay_for(&state, &v).is_none());
        state.game_server = Some(GameServer {
            kind: ServerKind::EchoRelay,
            server: PackServer {
                address: "relay.example:777".into(),
                password: "pw".into(),
                ..Default::default()
            },
            display_name: "Pebbles".into(),
            ..Default::default()
        });
        let (server, account) = echorelay_for(&state, &v).unwrap();
        assert_eq!(
            (server.as_str(), account.name.as_str()),
            ("relay.example:777", "Pebbles")
        );
        assert!(Servers::of(&state).game.is_none());
        state.pack_servers.insert(
            "test".into(),
            PackServer {
                address: "pack.example".into(),
                ..Default::default()
            },
        );
        assert!(echorelay_for(&state, &v).is_none());
        set_pack_enabled(&v, "test", false).unwrap();
        assert!(echorelay_for(&state, &v).is_some());
        let event = InstalledVersion {
            publisher_lock: Some("rad15_summer".into()),
            ..v.clone()
        };
        assert!(echorelay_for(&state, &event).is_none());
    }

    #[test]
    fn removes_a_pack_as_one() {
        let dir = tempfile::tempdir().unwrap();
        let v = live(dir.path());
        with_pack(&v);
        assert!(launcher_dirs(&v).contains(&content_dir(&v, "test")));
        assert!(launcher_files(&v).contains(&plugins_dir(&v).join("One.ini")));
        // Remove on one of its plugins takes the whole pack out; the overlay stays.
        remove(&v, "Two.dll").unwrap();
        let plugins = plugins_dir(&v);
        for f in ["One.dll", "Two.dll", "One.ini"] {
            assert!(!plugins.join(f).exists(), "{f} left behind");
        }
        assert!(!content_dir(&v, "test").exists());
        assert!(!v.bin_dir().join(packs::CONTENT).exists());
        assert!(plugins.join(packs::OVERLAY_PLUGIN).exists());
        let view = read(&v);
        assert!(view.packs.is_empty());
        assert!(!view
            .plugins
            .iter()
            .any(|p| p.file == "One.dll" || p.file == "Two.dll"));
    }

    /// The tray's notices wait for the window: each once, the newest 20, gone once taken.
    #[test]
    fn the_trays_notices_wait_for_the_window() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(TRAY_NOTICES);
        assert!(take_kept(&path).is_empty());
        keep_notice(&path, "A is blocked: back to 1.0.0");
        keep_notice(&path, "A is blocked: back to 1.0.0");
        for i in 0..25 {
            keep_notice(&path, &format!("n{i}"));
        }
        let kept = take_kept(&path);
        assert_eq!(kept.len(), 20);
        assert_eq!(kept.last().map(String::as_str), Some("n24"));
        assert!(!path.exists() && take_kept(&path).is_empty());
    }

    #[test]
    fn an_old_installers_leftovers_alone_dont_count() {
        // What counts is the manifests' hashes (serves_no_pack_on_game_data_an_old_
        // installer_repacked): a leftover from an old installer beside repaired files is
        // harmless.
        let dir = tempfile::tempdir().unwrap();
        let v = live(dir.path());
        with_pack(&v);
        let scripts = v.bin_dir().join("scripts");
        std::fs::create_dir_all(&scripts).unwrap();
        std::fs::write(scripts.join("190ed14fe6c74dd3.dll.orig"), "MZ").unwrap();
        assert!(!read(&v).repacked);
    }

    #[test]
    fn the_draft_catalogue_is_valid() {
        let draft = include_str!("../../../docs/launcher/mods.json");
        let raw: Value = serde_json::from_str(draft).unwrap();
        let c = ModCatalog::parse(draft).unwrap();
        assert_eq!(c.mods.len(), raw["mods"].as_array().unwrap().len());
        assert!(ModCatalog::builtin().builtin);
    }

    // ---- releases in release-signer's shape ----

    fn sha_of(bytes: &[u8]) -> String {
        download::sha256_reader(&mut &bytes[..]).unwrap()
    }

    /// A release of `foo` 1.2.0 written into `dir` as downloaded (zip, echo-mod.json,
    /// SHA256SUMS), and the catalogue's entry for it, signed: the entry's `assets` hold
    /// made-up attested digests, the `signer` the real ones of what is in `dir`.
    fn release_in(dir: &Path, dll: &[u8]) -> ModEntry {
        use std::io::Write;
        let inner = [
            ("Foo.dll", dll),
            ("LICENSE", b"MIT"),
            ("Foo.plugin.json", br#"{"settings":{}}"#),
        ];
        let mut sums: String = inner
            .iter()
            .map(|(n, b)| format!("{}  {n}\n", sha_of(b)))
            .collect();
        let mut w = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        for (n, b) in &inner {
            w.start_file(*n, zip::write::SimpleFileOptions::default())
                .unwrap();
            w.write_all(b).unwrap();
        }
        w.start_file("SHA256SUMS", zip::write::SimpleFileOptions::default())
            .unwrap();
        w.write_all(sums.as_bytes()).unwrap();
        let zip = w.finish().unwrap().into_inner();
        let manifest = br#"{"id":"foo","version":"1.2.0","file":"Foo.dll","package":"foo-v1.2.0-windows.zip"}"#;
        sums = format!(
            "{}  foo-v1.2.0-windows.zip\n{}  echo-mod.json\n",
            sha_of(&zip),
            sha_of(manifest)
        );
        std::fs::write(dir.join("foo-v1.2.0-windows.zip"), &zip).unwrap();
        std::fs::write(dir.join("echo-mod.json"), manifest).unwrap();
        std::fs::write(dir.join("SHA256SUMS"), &sums).unwrap();
        let text = format!(
            r#"{{"mods": [{{"id": "foo", "name": "Foo", "version": "1.2.0", "file": "Foo.dll",
              "release": {{
                "base": "https://github.com/EchoTools/foo/releases/download/v1.2.0", "tag": "v1.2.0",
                "assets": {{
                  "package": {{"name": "foo-v1.2.0-windows.zip", "sha256": "{a}", "size": 1}},
                  "manifest": {{"name": "echo-mod.json", "sha256": "{m}", "size": 1}},
                  "sums": {{"name": "SHA256SUMS", "sha256": "{a}", "size": 1}}}},
                "signer": {{"status": "signed", "record": "https://example.com/r",
                  "signed_at": "2026-10-27T09:30:00Z",
                  "package": {{"sha256": "{p}", "size": 1}}, "sums": {{"sha256": "{s}", "size": 1}}}}}}}}]}}"#,
            a = "a".repeat(64),
            m = sha_of(manifest),
            p = sha_of(&zip),
            s = sha_of(sums.as_bytes()),
        );
        ModCatalog::parse(&text).unwrap().mods.remove(0)
    }

    fn fixture(dll: &[u8]) -> (tempfile::TempDir, InstalledVersion, ModEntry, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let v = live(dir.path());
        let files = dir.path().join("release");
        std::fs::create_dir_all(&files).unwrap();
        let e = release_in(&files, dll);
        (dir, v, e, files)
    }

    #[test]
    fn a_signed_release_is_installed_with_its_settings() {
        let (_dir, v, e, files) = fixture(b"MZ signed foo");
        let spec = e.release.as_ref().unwrap();
        install_fetched(&v, &e, spec, &files).unwrap();
        assert_eq!(
            std::fs::read(plugins_dir(&v).join("Foo.dll")).unwrap(),
            b"MZ signed foo"
        );
        assert!(plugins_dir(&v).join("Foo.plugin.json").is_file());
        // Noted as the catalogue's, with the checksum of the placed file.
        let added = Overlay::read(&choices_path(&v)).added();
        let foo = added.iter().find(|a| a.file == "Foo.dll").unwrap();
        assert_eq!(
            foo.sha256.as_deref(),
            Some(sha_of(b"MZ signed foo").as_str())
        );
        assert_eq!(foo.launcher.as_ref().unwrap().version, "1.2.0");
        assert!(foo.launcher.as_ref().unwrap().release);
        assert_eq!(installed_version(&v, "Foo.dll").as_deref(), Some("1.2.0"));
        // Removing it takes the settings file along.
        remove(&v, "Foo.dll").unwrap();
        assert!(!plugins_dir(&v).join("Foo.dll").exists());
        assert!(!plugins_dir(&v).join("Foo.plugin.json").exists());
    }

    /// Each of these breaks one check; the plugins folder is as it was.
    #[test]
    fn a_release_that_fails_a_check_installs_nothing() {
        let before = |v: &InstalledVersion| {
            let mut names: Vec<_> = std::fs::read_dir(plugins_dir(v))
                .unwrap()
                .map(|f| f.unwrap().file_name())
                .collect();
            names.sort();
            names
        };
        for what in [
            "zip",
            "manifest",
            "sums",
            "sums line",
            "manifest version",
            "forged release",
        ] {
            let (_dir, v, mut e, files) = fixture(b"MZ foo");
            let had = before(&v);
            match what {
                // Changed after the catalogue pinned it.
                "zip" => std::fs::write(files.join("foo-v1.2.0-windows.zip"), b"PK other").unwrap(),
                "manifest" => std::fs::write(files.join("echo-mod.json"), b"{}").unwrap(),
                "sums" => std::fs::write(files.join("SHA256SUMS"), b"").unwrap(),
                // Pinned right, but the release's own sums disagree with the zip.
                "sums line" => {
                    let text = std::fs::read_to_string(files.join("SHA256SUMS")).unwrap();
                    let bad = text.replacen(&text[..64], &"0".repeat(64), 1);
                    std::fs::write(files.join("SHA256SUMS"), &bad).unwrap();
                    let spec = e.release.as_mut().unwrap();
                    spec.signer.sums.as_mut().unwrap().sha256 = sha_of(bad.as_bytes());
                }
                // All three replaced by files that agree with each other: not the pinned ones.
                "forged release" => {
                    release_in(&files, b"MZ evil");
                }
                // The manifest isn't this version's.
                _ => {
                    let m = std::fs::read(files.join("echo-mod.json")).unwrap();
                    let m = String::from_utf8(m).unwrap().replace("1.2.0\"", "1.2.1\"");
                    std::fs::write(files.join("echo-mod.json"), &m).unwrap();
                    e.release.as_mut().unwrap().assets.manifest.sha256 = sha_of(m.as_bytes());
                }
            }
            let spec = e.release.clone().unwrap();
            assert!(
                install_fetched(&v, &e, &spec, &files).is_err(),
                "{what} was installed"
            );
            assert_eq!(before(&v), had, "{what} left files behind");
            assert!(
                Overlay::read(&choices_path(&v)).added().is_empty(),
                "{what}"
            );
        }
    }

    #[test]
    fn a_revoked_release_is_not_installed() {
        let (_dir, v, mut e, _files) = fixture(b"MZ foo");
        e.release.as_mut().unwrap().signer.status = mod_release::SignerStatus::Revoked;
        let err = install(&v, &e, &AtomicBool::new(false), &mut |_| {})
            .unwrap_err()
            .to_string();
        assert!(err.contains("revoked"), "{err}");
        assert!(!plugins_dir(&v).join("Foo.dll").exists());
    }

    #[test]
    fn the_catalogue_reads_both_layouts_and_refuses_a_bad_release() {
        let (_dir, _v, good, _files) = fixture(b"MZ foo");
        assert!(good.downloadable() && good.url.is_empty() && good.sha256.is_none());

        // The loose DLL, as before: url and sha256, no release.
        let sha = "a".repeat(64);
        let loose = ModCatalog::parse(&format!(
            r#"{{"mods": [{{"id": "bar", "name": "Bar", "file": "Bar.dll",
                "url": "mods/Bar.dll", "sha256": "{sha}"}}]}}"#
        ))
        .unwrap();
        assert_eq!(loose.mods.len(), 1);
        assert!(loose.mods[0].release.is_none() && loose.mods[0].downloadable());

        // One field wrong each: the entry is left out, the others stay.
        let broken = |from: &str, to: &str| {
            let mut e = good.clone();
            let mut v = serde_json::to_string(&e).unwrap();
            assert!(v.contains(from), "{from}");
            v = v.replace(from, to);
            e = serde_json::from_str(&v).unwrap();
            e.validate().is_err()
        };
        assert!(broken("foo-v1.2.0-windows.zip", "other.zip"));
        assert!(broken("\"tag\":\"v1.2.0\"", "\"tag\":\"v1.2.1\""));
        assert!(broken("github.com/EchoTools/foo", "github.com/someone/foo"));
        assert!(broken("https://github.com", "http://github.com"));
        let mut unsigned_digests = good.clone();
        unsigned_digests.release.as_mut().unwrap().signer.package = None;
        assert!(unsigned_digests.validate().is_err());
        // Not signed yet: the attested digests are the pins.
        let mut pending = good.clone();
        pending.release.as_mut().unwrap().signer = Default::default();
        pending.validate().unwrap();
        assert_eq!(
            pending.release.unwrap().pins().unwrap().package,
            "a".repeat(64)
        );
    }

    #[test]
    fn a_catalogue_json_version_may_carry_a_release() {
        let (_dir, _v, e, _files) = fixture(b"MZ foo");
        let text = format!(
            r#"{{"mods": [{{"id": "foo", "name": "Foo", "publisher": "someone", "repo": "EchoTools/foo",
                "versions": [{}]}}]}}"#,
            serde_json::to_string(&e).unwrap()
        );
        let c = super::super::catalogue::Catalogue::parse(&text).unwrap();
        let offered = c.mods[0].choose_with(false, &|_| false).unwrap();
        assert!(offered.entry.release.is_some());
        assert!(offered.entry.downloadable() && offered.entry.url.is_empty());
    }

    #[test]
    fn the_plugins_folder_is_named_in_one_place() {
        let v = live(tempfile::tempdir().unwrap().path());
        assert_eq!(plugins_dir(&v), plugins_in(&v.bin_dir()));
        assert_eq!(
            plugins_in(Path::new("bin")),
            ["bin", "plugins"].iter().collect::<PathBuf>()
        );

        // Where EchoLoader looks for source plugins is `plugins_in`'s one line: no other place
        // of the launcher joins it by hand. (A pack's zip, and the launcher's own plugins folder
        // in its data folder, are not the game's.)
        fn rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
            for e in std::fs::read_dir(dir).unwrap().flatten() {
                let path = e.path();
                if path.is_dir() {
                    rs_files(&path, out);
                } else if path.extension().is_some_and(|x| x == "rs") {
                    out.push(path);
                }
            }
        }
        let mut files = Vec::new();
        rs_files(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
            &mut files,
        );
        let by_name = format!("join(\"{}\")", "plugins");
        let by_const = format!("join({})", "PLUGINS");
        let mut stray = Vec::new();
        for f in &files {
            let name = f.file_name().unwrap().to_string_lossy();
            let text = std::fs::read_to_string(f).unwrap();
            for (n, line) in text.lines().enumerate() {
                let own = matches!(&*name, "packs.rs" | "plugins.rs");
                let staged = line.contains("staging.join(");
                let def = line.contains("bin.join(PLUGINS)");
                if (line.contains(&by_name) && !own && !staged)
                    || (line.contains(&by_const) && !(staged || def))
                {
                    stray.push(format!("{}:{}: {}", name, n + 1, line.trim()));
                }
            }
        }
        assert!(
            stray.is_empty(),
            "use mods::plugins_in:\n{}",
            stray.join("\n")
        );
    }
}
