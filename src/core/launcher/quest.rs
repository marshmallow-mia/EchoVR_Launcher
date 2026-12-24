//! Echo VR on the Quest over adb: installing it with EVR-Runtime, starting and stopping it,
//! and saving its logs.
//!
//! The app is made on this PC: the original Echo VR from the CDN with the changes
//! EVR-Runtime publishes for it, signed with the headset's own key ([`crate::core::apk`]).
//! Once it is on the headset, EVR-Runtime updates itself from the game's UPDATES menu, so
//! the launcher installs it once and afterwards only repairs it.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{bail, Context, Result};

use super::evr_runtime;
use super::versions::Step;
use crate::core::adb::{self, PACKAGE};
use crate::core::apk::{kit::Kit, sign};
use crate::core::error::UiError;
use crate::core::quest_install::{self, ApkInstall, MAIN_USER};
use crate::core::{download, http, paths};

/// Where the original app and its game data are, in the order they are asked.
const CDNS: [&str; 2] = [
    "https://cdn.readyatdusk.com/",
    "https://cdn2.readyatdusk.com/",
];
/// The original Echo VR (com.readyatdawn.r15, version 4987566), the one EVR-Runtime's kit
/// is made for.
const ORIGINAL: &str = "quest/base/echostore.apk";
pub const ORIGINAL_SHA256: &str =
    "21c7dc914dba2fa44f8daf019aedffa4a17e14186283ef05805217fc80d30eaf";
/// Its game data, and the files in it with their sizes.
const DATA: &str = "quest/base/_data.zip";
const DATA_SHA256: &str = "fc2eedeacc50d9ddf751e21914bb4188660cf5e79ce48aab24b84e757f4b543c";
const DATA_FILES: [(&str, u64); 4] = [
    (
        "_data/5932408047/rad15/android/manifests/2b47aab238f60515",
        1_461,
    ),
    (
        "_data/5932408047/rad15/android/manifests/48037dc70b0ecab2",
        828_213,
    ),
    (
        "_data/5932408047/rad15/android/packages/2b47aab238f60515_0",
        14_995_192,
    ),
    (
        "_data/5932408047/rad15/android/packages/48037dc70b0ecab2_0",
        929_620_177,
    ),
];
/// EVR-Runtime's changes for the Quest, in each of its releases.
const KIT: &str = "evr-runtime-quest.zip";
/// The room the app needs while it is installed (the copy sent over, the installed one and
/// its libraries), and the game data (its zip and what is unpacked from it).
const ROOM_APP: u64 = 700 << 20;
const ROOM_DATA: u64 = 2_000 << 20;

/// A profile on the headset, and whether Echo VR is installed in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Profile {
    pub id: u32,
    pub name: String,
    pub echo: bool,
}

impl Profile {
    /// The main profile: the one Echo VR runs in.
    pub fn is_main(&self) -> bool {
        self.id == MAIN_USER
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct QuestInfo {
    pub device: Option<String>,
    /// Echo VR is in the main profile.
    pub installed: bool,
    /// The headset's profiles (one per Meta account), the main one first.
    pub profiles: Vec<Profile>,
    /// The profile in use in the headset now.
    pub current_profile: Option<u32>,
    /// The installed APK's versionCode.
    pub version_code: Option<u64>,
    /// EVR-Runtime is in it. Without it, it is an older build.
    pub evr: bool,
    /// The EVR-Runtime release it updated itself to, when it has.
    pub evr_version: Option<String>,
    /// Its Wi-Fi address, when it was read over USB.
    pub wifi_ip: Option<std::net::Ipv4Addr>,
    /// ADB reaches it over the network rather than USB.
    pub over_network: bool,
}

impl QuestInfo {
    pub fn version_label(&self) -> String {
        if let (false, Some(p)) = (self.installed, self.elsewhere()) {
            return format!("Echo VR is only in the profile \"{}\"", p.name);
        }
        match (self.installed, self.evr, &self.evr_version) {
            (false, _, _) => "Echo VR is not installed on this Quest".into(),
            (true, true, Some(v)) => format!("EVR-Runtime {v}"),
            (true, true, None) => "EVR-Runtime".into(),
            (true, false, _) => "Older build".into(),
        }
    }

    /// Echo VR is there, but a build without EVR-Runtime: installing replaces it.
    pub fn outdated(&self) -> bool {
        self.installed && !self.evr
    }

    /// The main profile's name, when the headset said.
    pub fn main_profile(&self) -> Option<&str> {
        self.profiles
            .iter()
            .find(|p| p.is_main())
            .map(|p| p.name.as_str())
    }

    /// A profile other than the main one with Echo VR in it.
    pub fn elsewhere(&self) -> Option<&Profile> {
        self.profiles.iter().find(|p| p.echo && !p.is_main())
    }
}

fn ready() -> Result<()> {
    adb::bundle::binary()?;
    match quest_install::status_error(adb::probe().status) {
        None => Ok(()),
        Some(e) => Err(e.into()),
    }
}

pub fn info() -> Result<QuestInfo> {
    ready()?;
    let target = adb::target_device();
    let device = target.as_ref().map(|d| d.label());
    let over_network = target
        .as_ref()
        .is_some_and(|d| super::quest_net::is_network_serial(&d.serial));
    let have = quest_install::installed();
    let version_code = have.as_ref().and_then(|i| i.version_code);
    let installed = have.as_ref().is_some_and(quest_install::Installed::in_main);
    // Not told: taken as it is rather than called an older build.
    let evr = installed
        && have
            .as_ref()
            .is_some_and(|i| quest_install::has_evr_runtime(i) != Some(false));
    let mut profiles: Vec<Profile> = quest_install::users()
        .into_iter()
        .map(|u| Profile {
            echo: have.as_ref().is_some_and(|i| i.users.contains(&u.id)),
            id: u.id,
            name: u.name,
        })
        .collect();
    profiles.sort_by_key(|p| !p.is_main());
    Ok(QuestInfo {
        device,
        installed,
        profiles,
        current_profile: quest_install::current_user(),
        version_code,
        evr,
        evr_version: evr.then(quest_install::evr_version).flatten(),
        wifi_ip: super::quest_net::ip_over_usb(),
        over_network,
    })
}

fn staging() -> PathBuf {
    paths::downloads_dir().join("quest")
}

fn stop_if(cancel: &AtomicBool) -> Result<()> {
    if cancel.load(Ordering::Relaxed) {
        return Err(http::Cancelled.into());
    }
    Ok(())
}

/// The file `path` of the CDN with `sha`, from the first of [`CDNS`] that has it whole. A
/// copy already downloaded is used.
fn from_cdn(
    path: &str,
    sha: &str,
    cancel: &AtomicBool,
    on: &mut dyn FnMut(Step),
) -> Result<PathBuf> {
    let name = path.rsplit('/').next().unwrap_or(path);
    let have = staging().join(name);
    if have.is_file() && download::sha256_matches(&have, sha) {
        return Ok(have);
    }
    let mut failed = None;
    for cdn in CDNS {
        let url = format!("{cdn}{path}");
        let r = download::fetch_pinned(&url, &staging(), name, sha, cancel, &mut |p| {
            if let download::Progress::Percent(v) = p {
                on(Step::Percent(v));
            }
        });
        match r {
            Err(e) if !http::is_cancelled(&e) => {
                tracing::warn!("Quest: {name} not from {cdn}: {e:#}");
                failed = Some(e);
            }
            done => return done,
        }
    }
    Err(failed.unwrap_or_else(|| anyhow::anyhow!("{name} couldn't be downloaded")))
}

fn fetch_data(cancel: &AtomicBool, on: &mut dyn FnMut(Step)) -> Result<PathBuf> {
    on(Step::Status("Downloading the game data...".into()));
    from_cdn(DATA, DATA_SHA256, cancel, on)
}

/// EVR-Runtime's changes for the Quest from its latest stable release, checked against the
/// checksum published beside them.
fn fetch_kit(cancel: &AtomicBool, on: &mut dyn FnMut(Step)) -> Result<Kit> {
    let url = format!("{}/{KIT}", evr_runtime::RELEASES);
    let sha = http::get_text(&format!("{url}.sha256"))
        .context("Couldn't read the checksum of EVR-Runtime for the Quest")?;
    let Some(sha) = evr_runtime::parse_sha256(&sha) else {
        bail!("EVR-Runtime's checksum file isn't a SHA-256.");
    };
    // A part of another release is never continued.
    let file = staging().join(KIT);
    if !download::sha256_matches(&file, &sha) {
        let _ = std::fs::remove_file(&file);
        download::fetch_pinned(&url, &staging(), KIT, &sha, cancel, &mut |p| {
            if let download::Progress::Percent(v) = p {
                on(Step::Percent(v));
            }
        })?;
    }
    Kit::open(&file)
}

/// How Echo VR goes onto the headset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Route {
    /// Over what the main profile has (`adb install -r`): everything of it stays.
    InPlace,
    /// Settings copied off, uninstalled, installed, settings put back.
    Clean,
    /// Nothing on the headset: installed, and a copy of settings still waiting goes back.
    Fresh,
}

/// Pure: the route for what is installed (`have`). A key made just now can't be the one the
/// installed Echo VR is signed with.
fn route(have: Option<&quest_install::Installed>, new_key: bool) -> Route {
    match have {
        None => Route::Fresh,
        Some(i) if i.in_main() && !new_key => Route::InPlace,
        Some(_) => Route::Clean,
    }
}

/// Refuses when the headset has less than `need` bytes free (`freed`: what an uninstall
/// gives back). A headset that doesn't say is taken to have enough.
fn check_room(free: Option<u64>, freed: u64, need: u64) -> Result<()> {
    match free {
        Some(free) if free + freed < need => Err(UiError::new(
            "Not enough space",
            format!(
                "Your Quest needs about {:.1} GB of free space for Echo VR and has {:.1} GB. Free up some space, then try again. Nothing was changed.",
                (need - freed.min(need)) as f64 / 1e9,
                free as f64 / 1e9
            ),
        )
        .into()),
        _ => Ok(()),
    }
}

/// A finished install.
#[derive(Debug)]
pub struct Done {
    /// The EVR-Runtime release in it.
    pub version: String,
    /// No settings are left to put back.
    pub settings_back: bool,
}

/// Puts Echo VR with the latest EVR-Runtime onto the headset's main profile, or over the one
/// that is there (a repair).
///
/// Everything is downloaded, made and checked before the headset is changed. An Echo VR
/// signed with the headset's key is replaced in place and keeps everything. One Android
/// doesn't replace (another key, or a newer build), or that is only in another profile, is
/// uninstalled once: its settings are copied off first (nothing is uninstalled when that
/// fails) and put back. Any other refusal changes nothing.
pub fn install(cancel: &AtomicBool, on: &mut dyn FnMut(Step)) -> Result<Done> {
    ready()?;
    on(Step::Status("Downloading EVR-Runtime...".into()));
    let kit = fetch_kit(cancel, on)?;
    on(Step::Status("Downloading Echo VR...".into()));
    let original = from_cdn(ORIGINAL, ORIGINAL_SHA256, cancel, on)?;

    on(Step::Status("Checking your Quest...".into()));
    let have = quest_install::installed();
    let data_there = quest_install::data_present(&DATA_FILES);
    let (key, new_key) = quest_install::signing_key()?;
    let mut way = route(have.as_ref(), new_key);
    let mut data = None;
    if way != Route::InPlace || !data_there {
        prepare_data(data_there, &mut data, cancel, on)?;
    } else {
        check_room(quest_install::free_bytes(), 0, ROOM_APP)?;
    }

    on(Step::Status("Putting Echo VR together...".into()));
    let apk = staging().join("echo-vr.apk");
    {
        let made = kit.apply(&original, cancel)?;
        on(Step::Status("Signing Echo VR for your Quest...".into()));
        let signed = sign::sign(&made, &key)?;
        if !sign::verified(&signed, &key) {
            bail!("The finished app didn't pass its signature check. Nothing was changed on your Quest.");
        }
        std::fs::write(&apk, signed).with_context(|| format!("write {}", apk.display()))?;
    }
    drop(key);
    stop_if(cancel)?;

    // One copy per headset: another one's settings never go onto this one. Not in the
    // downloads, which "Delete cache" empties: it may be the only one left.
    let serial = quest_install::serial().ok_or_else(|| {
        UiError::new(
            "Quest not answering",
            "Your Quest stopped answering, so nothing was changed. Check the connection and try again.",
        )
    })?;
    let settings = paths::data_dir().join("quest-settings").join(serial);

    if way == Route::InPlace {
        on(Step::Status("Installing Echo VR on your Quest...".into()));
        match quest_install::install_apk(&apk) {
            ApkInstall::Done => {}
            ApkInstall::Failed(why) => return Err(refused(&why)),
            why @ (ApkInstall::OtherSigner | ApkInstall::Newer) => {
                tracing::info!("Quest: not in place ({why:?}): a reinstall");
                way = Route::Clean;
                prepare_data(data_there, &mut data, cancel, on)?;
                stop_if(cancel)?;
            }
        }
    }
    if way != Route::InPlace {
        if way == Route::Clean {
            on(Step::Status("Keeping your Echo VR settings...".into()));
            // An Err stops here, before anything is uninstalled.
            quest_install::save_settings(&settings)?;
            stop_if(cancel)?;
            on(Step::Status("Taking the old Echo VR off...".into()));
            quest_install::uninstall()?;
        }
        on(Step::Status("Installing Echo VR on your Quest...".into()));
        match quest_install::install_apk(&apk) {
            ApkInstall::Done => {}
            other => {
                let mut why = match other {
                    ApkInstall::Failed(why) => why,
                    _ => "Another Echo VR is still on it and couldn't be taken off.".into(),
                };
                if settings.is_dir() {
                    why.push_str(
                        "\n\nYour settings are kept on this PC. The next install puts them back.",
                    );
                }
                return Err(refused(&why));
            }
        }
    }
    // The copy stays until it is back on the headset: an install that failed above, or
    // settings that didn't go back, leave it for the next one.
    let mut settings_back = true;
    if settings.is_dir() {
        on(Step::Status("Putting your Echo VR settings back...".into()));
        settings_back = quest_install::restore_settings(&settings);
        if settings_back {
            let _ = std::fs::remove_dir_all(&settings);
        } else {
            tracing::warn!(
                "Quest: settings not put back; a copy is in {}",
                settings.display()
            );
        }
    }
    if let Some(zip) = &data {
        quest_install::push_data(zip, &mut |s| on(Step::Status(s)))?;
        if !quest_install::data_present(&DATA_FILES) {
            bail!("The game data didn't arrive complete on your Quest. Please try again.");
        }
    }
    quest_install::grant_permissions();

    // What the headset reports now has to be this app, in the main profile.
    let now = quest_install::installed().filter(quest_install::Installed::in_main);
    if !now.is_some_and(|i| quest_install::has_evr_runtime(&i) == Some(true)) {
        bail!("Your Quest doesn't report Echo VR with EVR-Runtime after the install. Please try again.");
    }
    clean_up(&[Some(&apk), Some(&original), data.as_ref()]);
    // A headset on USB is let go of; one over the network stays connected.
    let network = adb::last_selection()
        .serial
        .is_some_and(|s| super::quest_net::is_network_serial(&s));
    if !network {
        adb::exec(&["kill-server"]);
    }
    Ok(Done {
        version: kit.version,
        settings_back,
    })
}

/// Has the game data on this PC before the headset is changed (an uninstall deletes the
/// headset's), and room for it there.
fn prepare_data(
    data_there: bool,
    data: &mut Option<PathBuf>,
    cancel: &AtomicBool,
    on: &mut dyn FnMut(Step),
) -> Result<()> {
    let freed = if data_there {
        DATA_FILES.iter().map(|(_, size)| size).sum()
    } else {
        0
    };
    check_room(quest_install::free_bytes(), freed, ROOM_APP + ROOM_DATA)?;
    if data.is_none() {
        *data = Some(fetch_data(cancel, on)?);
    }
    Ok(())
}

fn clean_up(files: &[Option<&PathBuf>]) {
    for f in files.iter().flatten() {
        let _ = std::fs::remove_file(Path::new(f));
    }
}

/// An APK the headset refused for a reason of its own.
fn refused(why: &str) -> anyhow::Error {
    UiError::new(
        "Install failed",
        format!("Your Quest refused Echo VR:\n{why}"),
    )
    .into()
}

/// Pure: the launchable component from `cmd package resolve-activity --brief <pkg>`,
/// whose last line is `pkg/.Activity` (or `No activity found`).
pub fn parse_activity(output: &str) -> Option<String> {
    output
        .lines()
        .rev()
        .map(str::trim)
        .find(|l| l.starts_with(PACKAGE) && l.contains('/'))
        .map(str::to_string)
}

pub fn launch() -> Result<()> {
    ready()?;
    // Echo VR is in the main profile: from another one, Android starts nothing there.
    if let Some(now) = quest_install::current_user().filter(|u| *u != MAIN_USER) {
        let names = quest_install::users();
        let name = |id: u32| {
            names
                .iter()
                .find(|u| u.id == id)
                .map_or_else(|| format!("profile {id}"), |u| format!("\"{}\"", u.name))
        };
        return Err(UiError::new(
            "Switch profiles in the headset",
            format!(
                "Your Quest is in the profile {} now. Echo VR is in the profile {}: switch to it in the headset, then press PLAY again.",
                name(now),
                name(MAIN_USER)
            ),
        )
        .into());
    }
    let component = [
        "android.intent.category.LAUNCHER",
        "android.intent.category.INFO",
    ]
    .iter()
    .find_map(|c| {
        let out = adb::shell(&format!(
            "cmd package resolve-activity --brief -a android.intent.action.MAIN -c {c} {PACKAGE}"
        ));
        parse_activity(&out.output)
    });
    let Some(component) = component else {
        return Err(UiError::new(
            "Echo VR not installed",
            "Echo VR is not installed on your Quest.",
        )
        .into());
    };
    let r = adb::exec(&["shell", "am", "start", "-n", &component]);
    if !r.success() || r.output.contains("Error") {
        bail!("The Quest refused to start Echo VR:\n{}", r.output.trim());
    }
    Ok(())
}

/// Closes Echo VR on the headset.
pub fn stop() -> Result<()> {
    ready()?;
    adb::exec(&["shell", "am", "force-stop", PACKAGE]);
    Ok(())
}

/// Where Echo VR keeps its logs on the headset, and the folder each one's are saved in.
fn log_roots() -> [(String, &'static str); 4] {
    [
        ("/sdcard/r14logs".into(), "r14logs"),
        (format!("/sdcard/Android/data/{PACKAGE}/files"), "data"),
        (format!("/sdcard/Android/media/{PACKAGE}"), "media"),
        ("/sdcard/readyatdawn".into(), "readyatdawn"),
    ]
}

/// Folders the search doesn't go into: game data, temp files, or retired nEVR crash dirs.
const NOT_LOGS: [&str; 4] = ["_data", "RAD", "_temp", "nevr-crashes"];

/// Pure: whether the headset's file `name` is an Echo VR log to save. Never sign-in files
/// (`device_login.txt`), player data (`user.txt`), crash dumps (`.dmp`), or retired nEVR
/// logs (`nevr-*`).
pub fn is_quest_log(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    !matches!(n.as_str(), "device_login.txt" | "user.txt")
        && !n.starts_with("nevr-")
        && !n.ends_with(".dmp")
        && crate::core::logs::is_log(&n)
}

/// Pure: the logs in `find`'s `listing` of [`log_roots`], by the folder each goes into
/// (`<label>/<its folder below the root>`), with their paths on the headset.
fn quest_logs(listing: &str) -> Vec<(PathBuf, Vec<String>)> {
    let roots = log_roots();
    let mut by_dir: Vec<(PathBuf, Vec<String>)> = Vec::new();
    for path in listing
        .lines()
        .map(str::trim)
        .filter(|l| l.starts_with('/'))
    {
        let Some((root, label)) = roots
            .iter()
            .find(|(r, _)| path.starts_with(&format!("{r}/")))
        else {
            continue;
        };
        let rel = &path[root.len() + 1..];
        let mut parts: Vec<&str> = rel.split('/').collect();
        let Some(name) = parts.pop() else { continue };
        if !is_quest_log(name)
            || parts
                .iter()
                .any(|p| p.is_empty() || *p == ".." || p.starts_with('.') || NOT_LOGS.contains(p))
        {
            continue;
        }
        let dir = parts.iter().fold(PathBuf::from(label), |d, p| d.join(p));
        match by_dir.iter_mut().find(|(d, _)| *d == dir) {
            Some((_, files)) => files.push(path.to_string()),
            None => by_dir.push((dir, vec![path.to_string()])),
        }
    }
    by_dir
}

/// Pure: the folder one save of the headset's logs goes into, named by when it was made.
pub fn logs_folder(at: time::OffsetDateTime) -> PathBuf {
    let name = format!(
        "{}-{:02}-{:02}_{:02}-{:02}-{:02}",
        at.year(),
        at.month() as u8,
        at.day(),
        at.hour(),
        at.minute(),
        at.second()
    );
    paths::log_dir().join("quest").join(name)
}

/// Saves Echo VR's logs of the last two weeks from the headset into a new folder beside the
/// launcher's logs, with their times, and returns it. Only logs leave the headset (see
/// [`is_quest_log`]).
pub fn pull_logs() -> Result<PathBuf> {
    ready()?;
    let roots: Vec<String> = log_roots().into_iter().map(|(r, _)| r).collect();
    let prune = NOT_LOGS
        .iter()
        .map(|n| format!("-name {n}"))
        .collect::<Vec<_>>()
        .join(" -o ");
    let find = format!(
        "find {} -maxdepth 4 \\( {prune} \\) -prune -o -type f -mtime -14 -print 2>/dev/null",
        roots.join(" ")
    );
    // find exits 1 for a root that isn't there: what it listed counts.
    let listing = adb::exec(&["shell", &find]).output;
    let now = time::OffsetDateTime::now_local().unwrap_or_else(|_| time::OffsetDateTime::now_utc());
    let dest = logs_folder(now);
    let mut saved = 0;
    for (dir, files) in quest_logs(&listing) {
        let local = dest.join(&dir);
        std::fs::create_dir_all(&local)?;
        let files: Vec<&str> = files.iter().map(String::as_str).collect();
        if adb::pull_many(&files, &local) {
            saved += files.len();
        } else {
            tracing::warn!("Quest logs: couldn't save all of {}", dir.display());
        }
    }
    if saved == 0 {
        let _ = std::fs::remove_dir_all(&dest);
        bail!("There are no Echo VR logs on your Quest yet: play it once, then try again.");
    }
    tracing::info!("saved {saved} of the Quest's logs to {}", dest.display());
    Ok(dest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_logs_leave_the_headset() {
        for keep in [
            "afklog.0.txt",
            "assetpatch.log",
            "[r14(client)]-[11-01-2026]_[11-42-47]_10549.log",
        ] {
            assert!(is_quest_log(keep), "{keep}");
        }
        for drop in [
            "nevr-sentinel.log",
            "nevr-sentinel.1793471728040.log",
            "device_login.txt",
            "DEVICE_LOGIN.TXT",
            "user.txt",
            "config.yaml",
            "install-id.txt",
            "nevr-data-packages.verified",
            "afklog.on",
            "ffr.off",
            "6f1c-22.dmp",
            "6f1c-22.dmp.maps",
            "2dfe2e7610506f03",
        ] {
            assert!(!is_quest_log(drop), "{drop}");
        }
    }

    #[test]
    fn quest_logs_keep_their_folders() {
        let listing = format!(
            "/sdcard/r14logs/[r14(client)]-[11-01-2026]_[11-42-47]_10549.log\n\
             /sdcard/r14logs/[r14(client)]-[10-31-2026]_[19-43-05]_14427.log\n\
             /sdcard/Android/data/{PACKAGE}/files/nevr-sentinel.log\n\
             /sdcard/Android/data/{PACKAGE}/files/device_login.txt\n\
             /sdcard/Android/data/{PACKAGE}/files/nevr-crashes/c1.dmp\n\
             /sdcard/Android/data/{PACKAGE}/files/nevr-crashes/c1.dmp.maps\n\
             /sdcard/Android/media/{PACKAGE}/files/afk/afklog.0.txt\n\
             /sdcard/Android/media/{PACKAGE}/files/afk/user.txt\n\
             /sdcard/Android/media/{PACKAGE}/files/afk/afklog.on\n\
             /sdcard/Android/media/{PACKAGE}/files/_data/5932408047/rad15/x.txt\n\
             /sdcard/Android/media/{PACKAGE}/asset_patches/assetpatch.log\n\
             /sdcard/Android/media/{PACKAGE}/asset_patches/489bb35d53ca50e9/2dfe2e7610506f03\n\
             /sdcard/Android/media/{PACKAGE}/files/nevr-sentinel.session-1.log\n\
             /sdcard/Android/media/{PACKAGE}2/files/x.log\n\
             find: /sdcard/readyatdawn: No such file or directory\n"
        );
        let got: Vec<(String, Vec<String>)> = quest_logs(&listing)
            .into_iter()
            .map(|(d, f)| {
                let names = f.iter().map(|p| p.rsplit('/').next().unwrap().to_string());
                (d.to_string_lossy().replace('\\', "/"), names.collect())
            })
            .collect();
        let want = [
            (
                "r14logs",
                vec![
                    "[r14(client)]-[11-01-2026]_[11-42-47]_10549.log",
                    "[r14(client)]-[10-31-2026]_[19-43-05]_14427.log",
                ],
            ),
            ("media/files/afk", vec!["afklog.0.txt"]),
            ("media/asset_patches", vec!["assetpatch.log"]),
        ];
        let want: Vec<(String, Vec<String>)> = want
            .into_iter()
            .map(|(d, f)| (d.to_string(), f.into_iter().map(String::from).collect()))
            .collect();
        assert_eq!(got, want);
    }

    #[test]
    fn quest_logs_go_into_a_dated_folder() {
        let at = time::OffsetDateTime::from_unix_timestamp(1790845503).unwrap(); // 2026-10-01 09:05:03 UTC
        let dir = logs_folder(at);
        assert!(dir.ends_with("quest/2026-10-01_09-05-03"));
        assert!(dir.starts_with(paths::log_dir()));
    }

    #[test]
    fn activity_parsing() {
        let out = "priority=0 preferredOrder=0 match=0x108000 specificIndex=-1 isDefault=true\ncom.readyatdawn.r15/com.unity3d.player.UnityPlayerActivity\n";
        assert_eq!(
            parse_activity(out).as_deref(),
            Some("com.readyatdawn.r15/com.unity3d.player.UnityPlayerActivity")
        );
        assert_eq!(parse_activity("No activity found"), None);
    }

    #[test]
    fn echo_in_another_profile_only_is_named() {
        let mut i = QuestInfo {
            profiles: vec![
                Profile {
                    id: 0,
                    name: "Main".into(),
                    echo: false,
                },
                Profile {
                    id: 10,
                    name: "Second".into(),
                    echo: true,
                },
            ],
            ..QuestInfo::default()
        };
        assert_eq!(
            i.version_label(),
            "Echo VR is only in the profile \"Second\""
        );
        assert_eq!(i.main_profile(), Some("Main"));
        i.installed = true;
        assert_eq!(i.version_label(), "Older build");
        assert!(i.outdated());
        i.evr = true;
        assert_eq!(i.version_label(), "EVR-Runtime");
        i.evr_version = Some("1.0.1".into());
        assert_eq!(i.version_label(), "EVR-Runtime 1.0.1");
        assert!(!i.outdated());
    }

    #[test]
    fn only_what_android_cannot_replace_is_uninstalled() {
        let mut i = quest_install::Installed {
            path: "/data/app/base.apk".into(),
            version_code: Some(4987566),
            users: vec![MAIN_USER],
        };
        assert_eq!(route(None, false), Route::Fresh);
        assert_eq!(route(None, true), Route::Fresh);
        assert_eq!(route(Some(&i), false), Route::InPlace);
        assert_eq!(route(Some(&i), true), Route::Clean);
        i.users = vec![10];
        assert_eq!(route(Some(&i), false), Route::Clean);
        i.users = vec![MAIN_USER, 10];
        assert_eq!(route(Some(&i), false), Route::InPlace);
    }

    #[test]
    fn a_full_headset_is_refused_before_anything_changes() {
        assert!(check_room(Some(5), 0, 6).is_err());
        assert!(check_room(Some(5), 1, 6).is_ok());
        assert!(check_room(None, 0, 6).is_ok());
    }

    /// Installs on the headset at `ECHOVR_TEST_QUEST_ADB` (`<address>:5555`), as the Install
    /// page does: it changes that headset. `ECHOVR_TEST_QUEST_DO=info` only looks at it.
    #[test]
    #[ignore = "ECHOVR_TEST_QUEST_ADB: installs Echo VR on the headset at that ADB address"]
    fn installs_on_a_headset() {
        let addr = std::env::var("ECHOVR_TEST_QUEST_ADB").expect("ECHOVR_TEST_QUEST_ADB");
        let addr: std::net::SocketAddrV4 = addr.parse().expect("an address like 192.168.0.5:5555");
        // On the screen, not only in a log file. The key is never in it.
        let _ = tracing_subscriber::fmt().try_init();
        super::super::quest_net::connect_to(&addr.to_string()).unwrap();
        adb::set_preferred(&addr.to_string());
        println!("before: {:#?}", info().unwrap());
        if std::env::var("ECHOVR_TEST_QUEST_DO").as_deref() == Ok("info") {
            return;
        }
        let mut last = -10.0;
        let done = install(&AtomicBool::new(false), &mut |s| match s {
            Step::Status(s) => {
                last = -10.0;
                println!("{s}");
            }
            Step::Percent(p) | Step::Checking(p) if p >= last + 10.0 => {
                last = p;
                println!("  {p:.0}%");
            }
            _ => {}
        })
        .unwrap_or_else(|e| panic!("{e:#}"));
        println!("installed: {done:?}");
        println!("after: {:#?}", info().unwrap());
    }
}
