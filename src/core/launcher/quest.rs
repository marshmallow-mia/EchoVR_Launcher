//! Echo VR on the Quest over adb: device detection, launching/stopping an already-installed
//! build, and pulling non-nEVR game logs. Quest APK/data installation is currently
//! unavailable while a replacement for nEVR is prepared.

use std::path::PathBuf;

use anyhow::{bail, Result};

use crate::core::adb::{self, PACKAGE};
use crate::core::error::UiError;
use crate::core::paths;
use crate::core::quest_install::{self, MAIN_USER};

/// Shown where Quest installation or updates used to be offered.
pub const INSTALL_UNAVAILABLE: &str =
    "Quest installation is temporarily unavailable (coming soon). You can still connect your Quest to launch Echo VR if it is already installed or pull game logs.";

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
        if self.installed {
            "Echo VR (installed)".into()
        } else {
            "Echo VR is not installed on this Quest".into()
        }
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
        installed: have.as_ref().is_some_and(quest_install::Installed::in_main),
        profiles,
        current_profile: quest_install::current_user(),
        version_code,
        wifi_ip: super::quest_net::ip_over_usb(),
        over_network,
    })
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
        i.installed = true;
        assert_eq!(i.version_label(), "Echo VR (installed)");
    }
}
