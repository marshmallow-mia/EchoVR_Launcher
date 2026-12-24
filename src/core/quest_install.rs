//! Inspecting Echo VR on a connected Quest over adb: device readiness, installed package
//! state, and headset user profiles.
//!
//! A Quest can have several profiles (Android users, one per Meta account). adb's shell
//! reaches only the main profile's storage (`/sdcard`; Android 14 refuses
//! `/storage/emulated/<other>` even with that profile started), so Echo VR status and
//! launch checks focus on the main profile.

use super::adb::{self, devices::Status, PACKAGE};
use super::error::{quest_not_found, quest_unauthorized, UiError};

/// The main profile (Android's user 0): the one whose storage adb reaches.
pub const MAIN_USER: u32 = 0;

/// Message for "several usable devices", listing what adb saw.
pub fn multi_device_message() -> String {
    let mut s = String::from(
        "More than one device is plugged in, so the installer can't tell\nwhich one is your Quest:\n\n",
    );
    for d in adb::last_selection().pickable() {
        s.push_str(&format!("  \u{2022} {}\n", d.label()));
    }
    s.push_str("\nUnplug the others (phone, second headset, emulator) and try again.");
    s
}

/// Maps a non-ready probe to the dialog the user should see.
pub fn status_error(status: Status) -> Option<UiError> {
    match status {
        Status::Ready => None,
        Status::Unauthorized => Some(quest_unauthorized()),
        Status::Ambiguous => Some(UiError::new(
            "Several devices connected",
            multi_device_message(),
        )),
        Status::None => Some(quest_not_found()),
    }
}

/// Echo VR as the headset has it installed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Installed {
    /// The installed APK's path on the headset.
    pub path: String,
    pub version_code: Option<u64>,
    /// The profiles that have it. The APK is one for the headset, so Echo VR in any profile
    /// keeps an older version from going on in place.
    pub users: Vec<u32>,
}

impl Installed {
    /// Whether the main profile has it (the one the launcher installs into and plays).
    pub fn in_main(&self) -> bool {
        self.users.contains(&MAIN_USER)
    }
}

/// What is installed, in any profile, read from `dumpsys package`; `None` when no profile
/// has it. (`pm path` answers for the profile in use only: Echo VR in another profile looked
/// missing, so the install skipped its uninstall and was refused as a downgrade.)
pub fn installed() -> Option<Installed> {
    let dump = adb::shell(&format!("dumpsys package {PACKAGE}"));
    if let Some(i) = parse_dumpsys(&dump.output) {
        return Some(i);
    }
    // A build whose dumpsys doesn't list profiles: the main profile's, as before.
    let out = adb::exec(&["shell", "pm", "path", PACKAGE]);
    let path = parse_pm_path(&out.output)?;
    Some(Installed {
        path,
        version_code: parse_version_code(&dump.output),
        users: vec![MAIN_USER],
    })
}

/// Pure: Echo VR from `dumpsys package <pkg>`: its APK (`codePath` + `base.apk`), its
/// versionCode and the profiles with `installed=true`; `None` when no profile has it, or
/// when the output doesn't say per profile.
pub fn parse_dumpsys(output: &str) -> Option<Installed> {
    let code_path = output
        .lines()
        .find_map(|l| l.trim().strip_prefix("codePath="))?
        .trim();
    let users: Vec<u32> = output
        .lines()
        .map(str::trim)
        .filter(|l| l.contains("installed=true"))
        .filter_map(|l| l.strip_prefix("User ")?.split(':').next()?.parse().ok())
        .collect();
    if users.is_empty() {
        return None;
    }
    Some(Installed {
        path: format!("{code_path}/base.apk"),
        version_code: parse_version_code(output),
        users,
    })
}

/// A profile on the headset (an Android user, one per Meta account).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuestUser {
    pub id: u32,
    pub name: String,
}

/// The headset's profiles, from `pm list users`.
pub fn users() -> Vec<QuestUser> {
    parse_users(&adb::exec(&["shell", "pm", "list", "users"]).output)
}

/// Pure: the `UserInfo{<id>:<name>:<flags>}` lines of `pm list users`.
pub fn parse_users(output: &str) -> Vec<QuestUser> {
    output
        .lines()
        .filter_map(|l| {
            let inner = l.trim().strip_prefix("UserInfo{")?.split_once('}')?.0;
            let (id, rest) = inner.split_once(':')?;
            // A name may hold ':' itself; the flags after the last one are hex.
            let name = rest.rsplit_once(':').map_or(rest, |(n, _)| n);
            Some(QuestUser {
                id: id.parse().ok()?,
                name: name.to_string(),
            })
        })
        .collect()
}

/// The profile in use in the headset now.
pub fn current_user() -> Option<u32> {
    adb::exec(&["shell", "am", "get-current-user"])
        .output
        .trim()
        .parse()
        .ok()
}

/// Pure: the APK's path from `pm path <pkg>` (keyed off a `package:` line rather than the
/// exit code: builds disagree on what "not installed" exits with).
pub fn parse_pm_path(output: &str) -> Option<String> {
    output
        .lines()
        .filter_map(|l| l.trim().strip_prefix("package:"))
        .map(str::trim)
        .find(|p| !p.is_empty())
        .map(str::to_string)
}

/// Pure: the first `versionCode=<n>` in `dumpsys package` output.
pub fn parse_version_code(output: &str) -> Option<u64> {
    let rest = &output[output.find("versionCode=")? + "versionCode=".len()..];
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_what_is_installed() {
        assert_eq!(
            parse_pm_path("package:/data/app/~~x==/com.readyatdawn.r15-y==/base.apk\n").as_deref(),
            Some("/data/app/~~x==/com.readyatdawn.r15-y==/base.apk")
        );
        assert_eq!(parse_pm_path(""), None);
        assert_eq!(
            parse_version_code("    versionCode=60200999 minSdk=29 targetSdk=29\n"),
            Some(60200999)
        );
        assert_eq!(parse_version_code("Unable to find package"), None);
    }

    #[test]
    fn reads_every_profile_from_dumpsys() {
        // A Quest 3 on 2026-10-31: Echo VR in profile 10 only, profile 0 in use.
        let out = "Packages:\n  Package [com.readyatdawn.r15] (5a1f2e):\n    codePath=/data/app/~~AnVi==/com.readyatdawn.r15-Esbd==\n    versionCode=61400999 minSdk=29 targetSdk=29\n    User 0: ceDataInode=0 installed=false hidden=false suspended=false\n      firstInstallTime=2026-10-31 19:53:54\n    User 10: ceDataInode=1098181 installed=true hidden=false suspended=false\n    runtime permissions:\n    User 0:\n    User 10:\n";
        let i = parse_dumpsys(out).unwrap();
        assert_eq!(
            i.path,
            "/data/app/~~AnVi==/com.readyatdawn.r15-Esbd==/base.apk"
        );
        assert_eq!(i.version_code, Some(61400999));
        assert_eq!(i.users, [10]);
        assert!(!i.in_main());
        let none = out.replace("installed=true", "installed=false");
        assert_eq!(parse_dumpsys(&none), None);
        assert_eq!(
            parse_dumpsys("Unable to find package: com.readyatdawn.r15"),
            None
        );
    }

    #[test]
    fn reads_the_profiles() {
        let out = "Users:\n\tUserInfo{0:marshmallowMia:4c13} running\n\tUserInfo{10:marshmallow-mia:410}\n\tUserInfo{11:a:b:410}\n";
        let names: Vec<(u32, String)> = parse_users(out)
            .into_iter()
            .map(|u| (u.id, u.name))
            .collect();
        assert_eq!(
            names,
            [
                (0, "marshmallowMia".into()),
                (10, "marshmallow-mia".into()),
                (11, "a:b".into())
            ]
        );
        assert!(parse_users("Error: no users").is_empty());
    }
}
