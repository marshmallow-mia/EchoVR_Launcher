//! The steps that put Echo VR onto a Quest over adb: what is installed, the key it is signed
//! with, the APK (in place, or after an uninstall the player agreed to), the player's
//! settings, the game data and the permissions. [`super::launcher::quest`] puts them in order.
//!
//! A Quest can have several profiles (Android users, one per Meta account). The APK is one
//! for the whole headset, but each profile has the app or not, and its own storage. adb's
//! shell reaches only the main profile's storage (`/sdcard`; Android 14 refuses
//! `/storage/emulated/<other>` even with that profile started), so Echo VR goes into the
//! main profile only.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Result;

use super::adb::{self, devices::Status, PACKAGE};
use super::apk::key::SigningKey;
use super::error::{quest_not_found, quest_unauthorized, UiError};
use super::launcher::quest_net;

/// Echo VR's own folder in the headset's storage. It needs no storage permission. Android
/// deletes it when the app is uninstalled.
const MEDIA_DIR: &str = "/sdcard/Android/media/com.readyatdawn.r15";
/// The game's files in it: the game data, its settings, and EVR-Runtime's folder.
pub const DATA_DIR: &str = "/sdcard/Android/media/com.readyatdawn.r15/files";
/// EVR-Runtime's folder.
pub const EVR_DIR: &str = "/sdcard/Android/media/com.readyatdawn.r15/files/EVR";
/// The key this headset's Echo VR is signed with, outside every app's own folder: it
/// outlives an uninstall, another PC can use it, and so does the EchoVR Installer app, which
/// keeps its key there. Either one can install over what the other put on.
const KEY_FILE: &str = "/sdcard/EchoVRInstaller/echo-vr-signing-key.pem";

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

/// Runs `action`; if it fails because the device dropped, restarts the adb server and
/// retries once. A failure with the device still connected is not retried.
pub fn with_reconnect(
    desc: &str,
    status: &mut dyn FnMut(String),
    mut action: impl FnMut() -> bool,
) -> bool {
    if action() {
        return true;
    }
    if adb::probe().status == Status::Ready {
        tracing::warn!("{desc} failed but the device is connected -- not retrying");
        return false;
    }
    tracing::warn!("device disconnected during {desc}, retrying...");
    status("Device disconnected - retrying...".into());
    if !reconnect() {
        tracing::error!("device still disconnected after reconnecting during {desc}");
        return false;
    }
    status("Device reconnected, continuing...".into());
    action()
}

/// Restarts adb's server, and connects again to a headset it reached over the network.
fn reconnect() -> bool {
    let network = adb::last_selection()
        .serial
        .filter(|s| quest_net::is_network_serial(s));
    adb::exec(&["kill-server"]);
    adb::exec(&["start-server"]);
    if let Some(s) = network {
        adb::exec(&["connect", &s]);
    }
    std::thread::sleep(Duration::from_secs(2));
    adb::probe().status == Status::Ready
}

fn shell_ok(script: &str) -> bool {
    adb::shell(script).success()
}

/// Last non-empty line of adb output, for error messages.
fn last_line(output: &str) -> &str {
    output
        .lines()
        .rev()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("(no output)")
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

/// How `adb install` ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApkInstall {
    Done,
    /// The installed Echo VR is signed with another key (another build): Android only
    /// replaces it after an uninstall.
    OtherSigner,
    /// The installed Echo VR is newer than this APK: Android doesn't go back in place.
    Newer,
    /// Refused for another reason (the last line says which).
    Failed(String),
}

/// Pure: what `adb install` answered. Modern adb exits non-zero on failure, older ones
/// only print `Failure [...]`.
pub fn install_result(code: Option<i32>, output: &str) -> ApkInstall {
    if code == Some(0) && output.contains("Success") && !output.contains("Failure") {
        ApkInstall::Done
    } else if output.contains("INSTALL_FAILED_UPDATE_INCOMPATIBLE")
        || output.contains("INSTALL_FAILED_SHARED_USER_INCOMPATIBLE")
    {
        ApkInstall::OtherSigner
    } else if output.contains("INSTALL_FAILED_VERSION_DOWNGRADE") {
        ApkInstall::Newer
    } else {
        ApkInstall::Failed(last_line(output).to_string())
    }
}

/// Installs the APK at `apk` for the main profile, in place of what is installed (`-r`: its
/// data stays).
pub fn install_apk(apk: &Path) -> ApkInstall {
    let user = MAIN_USER.to_string();
    let r = adb::exec(&[
        "install",
        "--user",
        &user,
        "-r",
        "-g",
        &apk.to_string_lossy(),
    ]);
    install_result(r.code, &r.output)
}

/// Uninstalls Echo VR from every profile (the player agreed: Android removes its app data
/// with it).
pub fn uninstall() -> Result<()> {
    let r = adb::exec(&["uninstall", PACKAGE]);
    if !r.success() && installed().is_some() {
        return Err(UiError::new(
            "Uninstall failed",
            format!(
                "Your Quest didn't uninstall Echo VR:\n{}",
                last_line(&r.output)
            ),
        )
        .into());
    }
    Ok(())
}

/// Whether the installed Echo VR has EVR-Runtime in it (its loader is one of its libraries).
/// `None` when the headset didn't say.
pub fn has_evr_runtime(have: &Installed) -> Option<bool> {
    let dir = have.path.strip_suffix("/base.apk")?;
    let lib = "libevr_loader.so";
    let out = adb::shell(&format!(
        "if [ -e '{dir}/lib/arm64/{lib}' ]; then echo yes; elif unzip -l '{dir}/base.apk' | grep -q {lib}; then echo yes; else echo no; fi"
    ));
    match last_line(&out.output) {
        "yes" => Some(true),
        "no" => Some(false),
        _ => None,
    }
}

/// The EVR-Runtime release the game updated itself to; `None` when it hasn't yet.
pub fn evr_version() -> Option<String> {
    let out = adb::shell(&format!("cat {EVR_DIR}/state.json 2>/dev/null"));
    super::launcher::evr_runtime::installed_in(&out.output)
}

// ---- the key ----

fn key_error(why: &str) -> anyhow::Error {
    tracing::warn!("Quest: the signing key: {why}");
    UiError::new(
        "Key not readable",
        "The launcher couldn't read or save the key your Quest's Echo VR is signed with, so nothing was changed. Check the connection and try again.",
    )
    .into()
}

/// The key this headset's Echo VR is signed with ([`KEY_FILE`]), made and stored there only
/// when there certainly is none: with a second key, Echo VR couldn't be installed over itself
/// any more. The second value says whether the key is new. The PC keeps no copy.
pub fn signing_key() -> Result<(SigningKey, bool)> {
    // /sdcard/Android: the storage is there (it isn't until the headset is unlocked once).
    let there = adb::shell(&format!(
        "if [ -d /sdcard/Android ]; then if [ -e {KEY_FILE} ]; then echo key; else echo none; fi; fi"
    ));
    match key_there(there.success(), &there.output) {
        Some(true) => {
            let text =
                adb::read_private(KEY_FILE).ok_or_else(|| key_error("it couldn't be read"))?;
            let key = SigningKey::from_pem(&text).ok_or_else(|| {
                tracing::warn!("Quest: {KEY_FILE} isn't a whole key");
                UiError::new(
                    "Key damaged",
                    "The key your Quest's Echo VR is signed with can't be used, so nothing was changed. Try again. If it stays, rename the folder EchoVRInstaller in the headset's files: the next install makes a new key.",
                )
            })?;
            Ok((key, false))
        }
        Some(false) => {
            let key = SigningKey::generate()?;
            store_key(&key).map_err(|e| key_error(&format!("not saved: {e:#}")))?;
            Ok((key, true))
        }
        None => Err(key_error("the headset didn't say whether there is one")),
    }
}

/// Pure: whether the headset has a key file, from what it answered; `None` for any other
/// answer than the two it can give.
fn key_there(success: bool, output: &str) -> Option<bool> {
    match (success, output.trim()) {
        (true, "key") => Some(true),
        (true, "none") => Some(false),
        _ => None,
    }
}

/// Puts a new key onto the headset and reads it back: an Echo VR signed with a key that isn't
/// there could never be installed over again.
fn store_key(key: &SigningKey) -> Result<()> {
    let text = key.to_pem()?;
    let dir = super::paths::downloads_dir().join(format!("key-{:x}", rand::random::<u64>()));
    std::fs::create_dir_all(&dir)?;
    let local = dir.join("key.pem");
    let pushed = write_private(&local, &text).map(|()| {
        let folder = KEY_FILE.rsplit_once('/').map_or("", |(d, _)| d);
        shell_ok(&format!("mkdir -p {folder}"))
            && adb::push_file(&local, &format!("{KEY_FILE}.new"))
    });
    // Off this PC again, whatever happened.
    let removed = std::fs::remove_dir_all(&dir);
    anyhow::ensure!(pushed?, "adb push failed");
    removed?;
    let back = adb::read_private(&format!("{KEY_FILE}.new"));
    let back = back.and_then(|t| SigningKey::from_pem(&t));
    anyhow::ensure!(
        back.is_some_and(|b| b.certificate() == key.certificate()),
        "it reads back differently"
    );
    // Never over a key that got there meanwhile.
    anyhow::ensure!(
        shell_ok(&format!(
            "[ ! -e {KEY_FILE} ] && mv {KEY_FILE}.new {KEY_FILE}"
        )),
        "it couldn't be put in place"
    );
    Ok(())
}

/// Writes `text` to a new file only this user can read.
fn write_private(path: &Path, text: &str) -> Result<()> {
    use std::io::Write;
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    o.open(path)?.write_all(text.as_bytes())?;
    Ok(())
}

// ---- room and data ----

/// The free space for apps and their files, in bytes, when the headset says.
pub fn free_bytes() -> Option<u64> {
    parse_df(&adb::shell("df -k /data").output)
}

/// Pure: the bytes available, from `df -k <one path>`.
pub fn parse_df(output: &str) -> Option<u64> {
    let mut lines = output.lines().filter(|l| !l.trim().is_empty());
    let column = lines
        .next()?
        .split_whitespace()
        .position(|w| w.starts_with("Avail"))?;
    let kb: u64 = lines.next()?.split_whitespace().nth(column)?.parse().ok()?;
    Some(kb * 1024)
}

/// Whether the game data is on the headset: every one of `files` (path in [`DATA_DIR`],
/// size). Their hash was checked when they were downloaded; 930 MB aren't hashed again.
pub fn data_present(files: &[(&str, u64)]) -> bool {
    let paths: Vec<&str> = files.iter().map(|(p, _)| *p).collect();
    let out = adb::shell(&format!(
        "cd {DATA_DIR} 2>/dev/null && stat -c '%s %n' {} 2>/dev/null",
        paths.join(" ")
    ));
    let sizes = parse_stat(&out.output);
    files.iter().all(|(p, size)| sizes.get(p) == Some(size))
}

/// Pure: `stat -c '%s %n'` output as path -> size.
pub fn parse_stat(output: &str) -> HashMap<&str, u64> {
    output
        .lines()
        .filter_map(|l| {
            let (size, path) = l.trim().split_once(' ')?;
            Some((path.trim(), size.parse().ok()?))
        })
        .collect()
}

// ---- the player's settings ----

/// The folders the player's things are in, each with the folder its copy goes into and what
/// in it isn't the player's: what is downloaded again (game data, content packs, EVR-Runtime's
/// own versions), what belongs to an older build, and the folders that have a line of their own.
const SETTINGS: [(&str, &str, &[&str]); 3] = [
    (MEDIA_DIR, "media", &["files", "asset_patches"]),
    (
        DATA_DIR,
        "files",
        &["_data", "_temp", "nevr-crashes", "EVR"],
    ),
    (
        EVR_DIR,
        "evr",
        &["cdn", "versions", "staging", "state.json", "profiler"],
    ),
];

/// Pure: the entries of `ls -1A` that [`save_settings`] keeps: not the ones in `skip`.
pub fn settings_entries<'a>(listing: &'a str, skip: &[&str]) -> Vec<&'a str> {
    listing
        .lines()
        .map(str::trim)
        .filter(|n| !matches!(*n, "" | "." | "..") && !n.contains('/') && !skip.contains(n))
        .collect()
}

/// Copies the player's settings ([`SETTINGS`]) off the headset into `dir`, replacing an older
/// copy only once the new one is complete. `Ok(None)`: there is nothing to keep. An `Err`
/// means there was something and it couldn't be copied: nothing may be uninstalled then.
pub fn save_settings(dir: &Path) -> Result<Option<PathBuf>> {
    let refuse = |why: &str| -> anyhow::Error {
        tracing::warn!("Quest: settings not saved: {why}");
        UiError::new(
            "Settings not saved",
            "The launcher couldn't copy your Echo VR settings off the Quest, so nothing was uninstalled. Check the connection and try again.",
        )
        .into()
    };
    let new = dir.with_extension("new");
    let _ = std::fs::remove_dir_all(&new);
    let mut any = false;
    for (remote, local, skip) in SETTINGS {
        // "end": the list came over whole.
        let ls = adb::shell(&format!(
            "if [ -d {remote} ]; then ls -1A {remote} || exit 1; fi; echo /end"
        ));
        let listing = ls.output.trim_end().strip_suffix("/end");
        let Some(listing) = listing.filter(|_| ls.success()) else {
            return Err(refuse(last_line(&ls.output)));
        };
        let names = settings_entries(listing, skip);
        if names.is_empty() {
            continue;
        }
        any = true;
        let to = new.join(local);
        std::fs::create_dir_all(&to).map_err(|e| refuse(&e.to_string()))?;
        let remotes: Vec<String> = names.iter().map(|n| format!("{remote}/{n}")).collect();
        let remotes: Vec<&str> = remotes.iter().map(String::as_str).collect();
        if !adb::pull_many(&remotes, &to) || names.iter().any(|n| !to.join(n).exists()) {
            let _ = std::fs::remove_dir_all(&new);
            return Err(refuse("adb pull failed"));
        }
    }
    if !any {
        return Ok(None);
    }
    let _ = std::fs::remove_dir_all(dir);
    std::fs::rename(&new, dir).map_err(|e| refuse(&e.to_string()))?;
    Ok(Some(dir.to_path_buf()))
}

/// Puts settings [`save_settings`] kept back where they were on the headset.
pub fn restore_settings(saved: &Path) -> bool {
    let mut ok = true;
    for (remote, local, _) in SETTINGS {
        let Ok(entries) = std::fs::read_dir(saved.join(local)) else {
            continue; // nothing was in that one
        };
        ok &= shell_ok(&format!("mkdir -p {remote}"));
        for e in entries.flatten() {
            let from = e.path();
            ok &= adb::exec(&["push", &from.to_string_lossy(), &format!("{remote}/")]).success();
        }
    }
    shell_ok(&format!("chmod -R 777 {MEDIA_DIR}"));
    ok
}

/// The headset's own number, the same over USB and Wi-Fi: letters and digits.
pub fn serial() -> Option<String> {
    let out = adb::shell("getprop ro.serialno");
    let s = out.output.trim();
    (out.success() && !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric()))
        .then(|| s.to_string())
}

/// Copies the game data zip at `zip` onto the headset and unpacks it into [`DATA_DIR`].
pub fn push_data(zip: &Path, status: &mut dyn FnMut(String)) -> Result<()> {
    let name = zip
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    shell_ok(&format!("mkdir -p {DATA_DIR}/_local"));
    shell_ok(&format!("chmod -R 777 {DATA_DIR}"));

    status("Copying the game data to your Quest...".into());
    let remote_zip = format!("/data/local/tmp/{name}");
    if !adb::push_file(zip, &remote_zip) {
        return Err(UiError::new(
            "Transfer Failed",
            "Copying the game data to your Quest failed.",
        )
        .into());
    }

    status("Verifying transfer...".into());
    if adb::probe().status != Status::Ready {
        tracing::warn!("device disconnected after the data push");
        status("Device disconnected - retrying...".into());
        if !reconnect() {
            return Err(UiError::new(
                "Device Disconnected",
                "Device disconnected during data transfer and could not be reconnected.",
            )
            .into());
        }
        status("Device reconnected, continuing...".into());
    }

    status("Unpacking the game data...".into());
    let steps: [(&str, String); 4] = [
        ("mv", format!("mv {remote_zip} {DATA_DIR}/")),
        // -o: never stop at an overwrite prompt when leftovers exist.
        ("unzip", format!("cd {DATA_DIR}/ && unzip -o {name}")),
        ("rm", format!("cd {DATA_DIR}/ && rm {name}")),
        ("chmod", format!("chmod -R 777 {DATA_DIR}")),
    ];
    for (desc, script) in &steps {
        if !with_reconnect(desc, status, || shell_ok(script)) {
            return Err(UiError::new(
                "Installation did not finish",
                format!("Setting up the game data failed at step '{desc}'.\nPlease try again."),
            )
            .into());
        }
    }
    Ok(())
}

/// The permissions Echo VR asks for, granted so it never stops to ask in the headset.
pub fn grant_permissions() {
    shell_ok(&format!("mkdir -p {DATA_DIR}/_local"));
    for script in [
        format!("appops set --user {MAIN_USER} {PACKAGE} MANAGE_EXTERNAL_STORAGE allow"),
        format!("pm grant --user {MAIN_USER} {PACKAGE} android.permission.READ_EXTERNAL_STORAGE"),
        format!("pm grant --user {MAIN_USER} {PACKAGE} android.permission.WRITE_EXTERNAL_STORAGE"),
        format!("pm grant --user {MAIN_USER} {PACKAGE} android.permission.RECORD_AUDIO"),
    ] {
        let r = adb::shell(&script);
        if !r.success() {
            // Some builds don't declare every permission; the game still runs.
            tracing::warn!("'{script}' failed: {}", last_line(&r.output));
        }
    }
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

    #[test]
    fn the_settings_are_what_is_the_players() {
        let of = |i: usize, listing| settings_entries(listing, SETTINGS[i].2);
        assert_eq!(
            of(
                0,
                "config.json\nevr-configs-added.json\nfiles\nasset_patches\n"
            ),
            ["config.json", "evr-configs-added.json"]
        );
        assert_eq!(
            of(
                1,
                "RAD\n_data\n_local\n_temp\nafk\nEVR\n\n.\n..\nx/y\n.hidden\n"
            ),
            ["RAD", "_local", "afk", ".hidden"]
        );
        assert_eq!(
            of(
                2,
                "cdn\nversions\nstate.json\nstaging\nevr-settings.json\nevr-off-combat\n"
            ),
            ["evr-settings.json", "evr-off-combat"]
        );
        assert!(of(1, "").is_empty());
        assert!(of(1, "_data\n_temp\n").is_empty());
    }

    #[test]
    fn a_key_is_only_made_when_there_certainly_is_none() {
        assert_eq!(key_there(true, "key\r\n"), Some(true));
        assert_eq!(key_there(true, "none\n"), Some(false));
        for (ok, out) in [
            (true, ""), // the storage isn't there yet
            (false, "none\n"),
            (false, "adb: device offline"),
            (true, "none\nadb: error: closed"),
        ] {
            assert_eq!(key_there(ok, out), None, "{out:?}");
        }
    }

    #[test]
    fn reads_the_free_space() {
        let out = "Filesystem     1K-blocks     Used Available Use% Mounted on\n/dev/block/dm-5 112345678 60000000  52345678  54% /data\n";
        assert_eq!(parse_df(out), Some(52345678 * 1024));
        assert_eq!(parse_df("df: /data: Permission denied\n"), None);
        assert_eq!(parse_df(""), None);
    }

    #[test]
    fn install_result_detection() {
        assert_eq!(
            install_result(Some(0), "Performing Streamed Install\nSuccess\n"),
            ApkInstall::Done
        );
        assert_eq!(
            install_result(
                Some(1),
                "adb: failed to install x.apk: Failure [INSTALL_FAILED_UPDATE_INCOMPATIBLE: Existing package com.readyatdawn.r15 signatures do not match newer version; ignoring!]"
            ),
            ApkInstall::OtherSigner
        );
        assert_eq!(
            install_result(
                Some(1),
                "adb: failed to install x.apk: Failure [INSTALL_FAILED_VERSION_DOWNGRADE: Downgrade detected]"
            ),
            ApkInstall::Newer
        );
        assert_eq!(
            install_result(Some(0), "Failure [INSTALL_FAILED_INSUFFICIENT_STORAGE]"),
            ApkInstall::Failed("Failure [INSTALL_FAILED_INSUFFICIENT_STORAGE]".into())
        );
        assert!(matches!(install_result(None, ""), ApkInstall::Failed(_)));
    }

    #[test]
    fn reads_the_data_sizes() {
        let out = "1461 _data/1/rad15/android/manifests/a\n929620177 _data/1/rad15/android/packages/a_0\nstat: x: No such file\n";
        let s = parse_stat(out);
        assert_eq!(s.get("_data/1/rad15/android/manifests/a"), Some(&1461));
        assert_eq!(
            s.get("_data/1/rad15/android/packages/a_0"),
            Some(&929620177)
        );
        assert_eq!(s.len(), 2);
    }

    #[test]
    fn last_line_skips_blank_lines() {
        assert_eq!(last_line("a\nb\n\n  \n"), "b");
        assert_eq!(last_line(""), "(no output)");
    }
}
