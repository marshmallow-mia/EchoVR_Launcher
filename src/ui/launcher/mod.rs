//! The launcher (root window): the design's icon rail, the status bar and pages over the
//! purple backdrop. See `ui/design.rs` and `ui/style.rs` for the widgets. Installing,
//! patching, SteamVR setup and the Quest all run inline (`setup.rs`).

mod alerts;
mod echovrce;
mod friends;
mod goback;
mod hero;
mod install;
mod install_panel;
mod keeper;
mod mods;
mod notices;
mod now;
mod panel;
mod play;
mod plugin_form;
mod plugin_ui;
mod plugins;
mod servers;
mod settings;
mod setup;
mod versions;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use super::design::{self, dz, Dr, RailIcon, RAIL_SMALL_SQ};
use super::dialogs::DialogHost;
use super::kit::Kit;
use super::parts::{QuestConn, Worker};
use super::style::{self, Icon};
use super::widgets::Tone;
use crate::core::adb::devices::Status;
use crate::core::error::UiError;

use crate::core::launcher::catalog::{Catalog, Platform, VersionEntry};
use crate::core::launcher::feed;
use crate::core::launcher::game::{self, GameState, Local, Monitor};
use crate::core::launcher::quest::{self, QuestInfo};
use crate::core::launcher::store::{InstalledVersion, LauncherState, Runtime, SteamVrVia, Target};
use crate::core::launcher::update_check;
use crate::core::launcher::versions::Step;
use crate::core::links;

/// Settings → Credits: who made what the launcher is and brings along.
pub struct Credit {
    pub name: &'static str,
    pub by: &'static str,
    pub what: &'static str,
    pub licence: &'static str,
    pub url: &'static str,
    /// Its own credits file, everyone and everything it builds on (or "").
    pub credits: &'static str,
}

pub const CREDITS: &[Credit] = &[
    Credit {
        name: "Echo VR Launcher",
        by: "marshmallow-mia (development), sickmave (design) and Crafter (contributions)",
        what: "Installs, updates and starts Echo VR, its mods and VR on Windows and Linux.",
        licence: "GPL-3.0",
        url: env!("CARGO_PKG_REPOSITORY"),
        credits: "",
    },
    Credit {
        name: "EchoXR",
        by: crate::core::echoxr::AUTHORS,
        what: "Echo VR on OpenXR: SteamVR without Revive, and VR on Linux.",
        licence: "MIT (Revive), Apache-2.0 (OpenXR SDK)",
        url: "https://github.com/marshmallow-mia/EchoXR",
        credits: "https://github.com/marshmallow-mia/EchoXR/blob/main/CREDITS.md",
    },
    Credit {
        name: "EchoXR Hands",
        by: crate::core::echoxr_hands::AUTHORS,
        what: "Your own fingers on Echo VR's hands, from OpenXR hand tracking.",
        licence: "",
        url: "https://github.com/EchoTools/EchoXR-Hands",
        credits: "",
    },
    Credit {
        name: "EchoLoader 2",
        by: "the Echo VR community",
        what: "Loads Echo VR plugins cleanly before the game starts.",
        licence: "",
        url: "https://github.com/EchoTools/EchoLoader",
        credits: "",
    },
    Credit {
        name: "EVR-Runtime",
        by: "heisthecat31 and contributors",
        what:
            "Echo VR's community features and fixes inside the game, updated from its UPDATES menu.",
        licence: "Apache-2.0 with the EVR-Runtime Credit Condition",
        url: "https://github.com/echo-vrce/EVR-Runtime",
        credits: "",
    },
    Credit {
        name: "Echo-RS",
        by: "he_is_the_cat",
        what: "The game server the Server host runs.",
        licence: "MIT, parts Apache-2.0",
        url: "https://github.com/echo-vrce/Echo-RS",
        credits: "",
    },
    Credit {
        name: "EchoVRCE",
        by: "the EchoVRCE team",
        what: "The community servers, accounts and matchmaking Echo VR plays on.",
        licence: "",
        url: "https://echovrce.com",
        credits: "",
    },
    Credit {
        name: "Revive",
        by: "CrossVR (Jules Blok) and contributors",
        what: "Runs Oculus games on SteamVR; EchoXR's OpenXR side is built on it.",
        licence: "MIT",
        url: "https://github.com/LibreVR/Revive",
        credits: "",
    },
];

/// Under the credits.
pub const CREDITS_NOTE: &str = "Echo VR is by Ready at Dawn and Meta, who have nothing to do with this launcher. Problems? Ask on Discord: marshmallow_mia.";

pub const W: f32 = 1280.0;
pub const H: f32 = 720.0;
/// The question before an added folder that is the live build is checked and repaired.
const EXISTING_KEY: &str = "existing-check";
/// EVR-Runtime's gpu-guard.json disabled one or more maps: re-enable them?
const GPU_GUARD_KEY: &str = "evr-gpu-guard";
/// Width of the left navigation rail.
const RAIL: f32 = dz(RAIL_W);
/// The rail's width, and how much wider it gets unfolded (design pixels).
const RAIL_W: f32 = 91.0;
const RAIL_EXTRA: f32 = 150.0;
/// The rail's dividers between its groups.
const RAIL_DIVIDER: egui::Color32 = egui::Color32::from_rgb(142, 144, 143);
/// The small tabs' names in the unfolded rail: darker than the game's pages'.
const RAIL_SMALL_TEXT: egui::Color32 = egui::Color32::from_gray(150);
/// A plugin tab's menu (right click).
const RAIL_TAB_MENU: &str = "rail-tab";
/// How long the rail takes to unfold or fold (seconds).
const RAIL_SLIDE: f32 = 0.22;
/// Left edge and width of page content.
const X0: f32 = dz(138.0);
const CW: f32 = W - X0 - dz(48.0);
/// The page's header strip under the status bar (design pixels).
pub(super) const HEADER: Dr = Dr::new(138.0, 80.0, 1734.0, 46.0);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Page {
    #[default]
    Play,
    /// Installing and managing versions (the rail's download icon).
    Install,
    Mods,
    Servers,
    EchoVrce,
    Friends,
    /// Launcher plugins: getting, updating and removing them (the rail's +).
    Plugins,
    /// An installed launcher plugin's tab (its index in the installed list).
    Plugin(u8),
    Settings,
}

impl Page {
    pub const ALL: [Page; 8] = [
        Page::Play,
        Page::Install,
        Page::Settings,
        Page::Servers,
        Page::Mods,
        Page::EchoVrce,
        Page::Friends,
        Page::Plugins,
    ];

    fn title(self) -> &'static str {
        match self {
            Page::Play => "Play",
            Page::Install => "Install",
            Page::Mods => "Mods",
            Page::Servers => "Servers",
            Page::EchoVrce => "EchoVRCE",
            Page::Friends => "Friends",
            Page::Plugins => "Plugins",
            Page::Plugin(_) => "Plugin",
            Page::Settings => "Settings",
        }
    }
}

enum JobResult {
    /// Installed; with why its update failed when it did (installed, not up to date).
    Installed(InstalledVersion, Option<String>),
    /// Reinstalled: checked, the broken files fetched again.
    Reinstalled(crate::core::launcher::versions::Reinstalled),
    Updated,
    Verified(crate::core::launcher::versions::Verified),
    /// `None` = cancelled.
    Failed(Option<UiError>),
    /// Revive (SteamVR) is installed; with what of the rest (artwork, library entry)
    /// couldn't be done.
    ReviveReady(Vec<String>),
    /// The game artwork for SteamVR's library is in place.
    ArtworkInstalled,
    /// Echo VR was put into SteamVR's library (`true`) or taken out.
    LibraryEntry(bool),
    /// Linux: set up, with the Steam shortcut's appid, and whether the Flatpak Steam was
    /// let start programs outside its sandbox for it now.
    LinuxReady {
        appid: u32,
        flatpak_override: bool,
    },
    /// SteamVR through EchoXR is set up (Windows).
    EchoXrReady,
    /// Windows: Echo VR is in Steam's library (its appid) or out of it.
    WindowsSteam(Option<u32>),
    /// An event build is set up for the classic lobbies (EchoLoader, EchoRelay's patch).
    EventBuildReady,
    /// The live build is set up for the EchoRelay server a plugin chose.
    LiveRelayReady,
    /// Mods were installed, added or removed: what to say.
    ModsChanged(String),
    /// EchoXR Hands is installed: it's on now (and EchoXR, which it needs, on Windows).
    HandsInstalled,
    /// Echo VR is on the Quest.
    QuestReady(quest::Done),
    /// Parts of the launcher's things were uninstalled.
    Uninstalled(crate::core::uninstall::Outcome),
    /// Version (its id)'s folder is deleted: it leaves the library.
    Removed(String),
    /// The launcher's new version is in place: start it (the executable) and end this one.
    LauncherUpdated(PathBuf),
    /// Went back to the version before an update: the part's hold key, the version it
    /// went back from, and what to say.
    WentBack {
        key: String,
        from: String,
        text: String,
    },
}

enum Msg {
    Catalog(Catalog),
    JobStep(String, Step),
    JobDone(String, JobResult),
    QuestInfo(Result<QuestInfo, UiError>),
    QuestAction(Result<(), UiError>),
    CacheDeleted(Vec<PathBuf>),
    /// A job needs administrator rights: ask, then answer on the channel.
    Consent(std::sync::mpsc::SyncSender<bool>),
    /// A version's mod loader went or is blocked right after a job put it in place (its
    /// id, what happened).
    SlotGone(String, String),
    /// A copy elsewhere (its id) is the live build: it gets what an install gets.
    ExistingIsLive(String),
    /// A version's content pack (its id, the pack's name) stays off: an older installer
    /// changed the game data it needs.
    PackDataChanged(String, String),
    FeedStatus(Option<feed::Servers>),
    FeedNews(Option<feed::News>),
    /// A feed image by file name (`None`: it couldn't be loaded).
    FeedImage(String, Option<image::RgbaImage>),
    /// Free bytes in a library folder.
    FreeSpace(String, Option<u64>),
    /// Where Revive is installed.
    Revive(Option<String>),
    /// What the dev code's folder holds (Advanced settings).
    /// An unlisted mod's id checked (More mods → Add by id): whether it's there, or why it
    /// couldn't be checked.
    UnlistedChecked(
        String,
        Result<crate::core::launcher::catalogue::LookUp, String>,
    ),
    /// A dev code's folder as read for Advanced settings: the code, what it holds.
    DevCode(String, crate::core::launcher::dev_code::Status),
    /// EchoXR (and what it needs) is fetched.
    EchoXr(bool),
    /// Echo VR copies on this PC the library doesn't have yet (for the library and the
    /// number of versions it had).
    Found((String, usize), Vec<String>),
    /// Bytes "Delete cache" would free.
    CacheSize(u64),
    /// How far a scan for the Quest on the network is (0 to 1).
    QuestScanProgress(f32),
    /// What it found, what adb found by mDNS, and whether it was a quiet scan.
    QuestScanDone(
        Vec<crate::core::launcher::quest_net::Found>,
        Vec<crate::core::launcher::quest_net::Mdns>,
        bool,
    ),
    /// adb connected to a listed headset (its serial), or why not.
    QuestConnected(Result<String, UiError>),
    /// ADB over the network was turned on, or why not.
    QuestNetwork(Result<(), UiError>),
    /// The launcher's latest release, if newer (`Err`: couldn't look).
    /// A launcher update check's answer, for that channel.
    LauncherUpdate(
        update_check::Channel,
        Result<Option<update_check::Release>, String>,
    ),
    /// An update check is done.
    Updates(crate::core::updates::Check),
    /// Who opens spark:// links now (`Err`: registering failed, and why).
    LinkHandler(links::Handler, Option<String>),
    /// The headset's logs were saved into this folder, or why not.
    QuestLogs(Result<PathBuf, UiError>),
    /// The Quest's logs saved for "Upload logs" (or why not).
    QuestLogsForUpload(Result<PathBuf, UiError>),
    /// The logs were uploaded: the service's reference, or why not.
    /// The upload's reference (or why it failed), and the reported mod's name for a report.
    /// The reference, and how many of the logs found went; for a report, the mod's name.
    LogsUploaded(Result<(String, usize, usize), String>, Option<String>),
    /// Linux: what PLAY's start through Steam waits for.
    LaunchNote(String),
    /// Linux: Steam has the link (true), the start was cancelled (false), or it failed.
    LinuxStarted {
        result: Result<bool, String>,
        version: String,
        bin: PathBuf,
        root: String,
    },
    /// A version's mods, read (for the Mods page's read number `gen`).
    ModView(u64, String, crate::core::launcher::mods::ModView),
    ModCatalog(crate::core::launcher::mods::ModCatalog),
    /// Published EVR-Runtime GitHub releases for the version selector dropdown.
    EvrReleases(Result<Vec<crate::core::launcher::evr_runtime::Release>, String>),
    /// Every way back to the version before an update, read again.
    WaysBack(Vec<crate::core::launcher::goback::WayBack>),
}

/// Whether a newer launcher is out (Settings shows it, the rail marks it).
/// What the update checks found (`core::updates`).
#[derive(Default)]
struct UpdatesFound {
    findings: Vec<crate::core::updates::Finding>,
    /// When the last check was done.
    checked: Option<std::time::Instant>,
    checking: bool,
    /// When the catalogues were last read (by a full check too).
    catalogs_checked: Option<std::time::Instant>,
    catalogs_checking: bool,
    /// What the status bar has said this run (each finding once).
    shown: std::collections::BTreeSet<String>,
}

impl UpdatesFound {
    /// Look again right away (something was installed or updated).
    fn check_soon(&mut self) {
        self.checked = None;
        self.catalogs_checked = None;
    }

    /// An update of installed version `id` is ready.
    fn game(&self, id: &str) -> bool {
        self.findings
            .iter()
            .any(|f| matches!(f, crate::core::updates::Finding::Game { id: g, .. } if g == id))
    }

    /// How many plugin updates there are.
    fn plugins(&self) -> usize {
        self.findings
            .iter()
            .filter(|f| matches!(f, crate::core::updates::Finding::Plugin { .. }))
            .count()
    }

    /// How many plugin updates installed version `id` has.
    fn plugins_for(&self, id: &str) -> usize {
        self.findings
            .iter()
            .filter(|f| {
                matches!(f, crate::core::updates::Finding::Plugin { version_id, .. } if version_id == id)
            })
            .count()
    }
}

/// What Play's update button (or an update notice's) does after the game's update, one
/// job after the other.
#[derive(Debug, Clone, PartialEq, Eq)]
enum QueuedUpdate {
    /// Installed version `id`'s game update.
    Game(String),
    /// Launcher plugin `id`'s catalogue version.
    LauncherPlugin(String),
    /// The catalogue plugins of installed version `id` that have a newer version.
    Plugins(String),
    /// The launcher (last: it restarts).
    Launcher,
    /// The launcher, also back to an older channel's release (the player picked it).
    LauncherAny,
}

#[derive(Default)]
enum LauncherUpdate {
    #[default]
    Checking,
    Latest,
    Available(update_check::Release),
    Failed,
}

/// A value measured on a worker thread because measuring can block (disks, the
/// registry): the pages read the last result, and ask again once it is old.
struct Probe<K, V> {
    /// What was measured for which key, and when.
    last: Option<(K, V, std::time::Instant)>,
    /// The key a page asked about since the last `due`.
    wanted: Option<K>,
    pending: bool,
}

impl<K, V> Default for Probe<K, V> {
    fn default() -> Self {
        Probe {
            last: None,
            wanted: None,
            pending: false,
        }
    }
}

impl<K: PartialEq + Clone, V: Clone> Probe<K, V> {
    /// The last result for `key` (`None`: not measured yet).
    fn get(&mut self, key: K) -> Option<V> {
        let v = self
            .last
            .as_ref()
            .filter(|(k, ..)| *k == key)
            .map(|(_, v, _)| v.clone());
        self.wanted = Some(key);
        v
    }

    /// The key to measure now: asked about, not measuring, and not measured within `every`.
    fn due(&mut self, every: std::time::Duration) -> Option<K> {
        let key = self.wanted.take()?;
        let fresh = self
            .last
            .as_ref()
            .is_some_and(|(k, _, at)| *k == key && at.elapsed() < every);
        if self.pending || fresh {
            return None;
        }
        self.pending = true;
        Some(key)
    }

    fn done(&mut self, key: K, v: V) {
        self.pending = false;
        self.last = Some((key, v, std::time::Instant::now()));
    }
}

/// The Play page's feed (RIGHT NOW's numbers and Community News) and its images.
#[derive(Default)]
struct Feed {
    status: Option<feed::Servers>,
    news: Option<feed::News>,
    /// A fetch failed and there is nothing to show.
    status_failed: bool,
    news_failed: bool,
    status_at: Option<std::time::Instant>,
    news_at: Option<std::time::Instant>,
    status_loading: bool,
    news_loading: bool,
    textures: HashMap<String, egui::TextureHandle>,
    /// Images being downloaded, or that failed (retried when the data changes).
    images_pending: std::collections::HashSet<String>,
}

impl Feed {
    const STATUS_EVERY: std::time::Duration = std::time::Duration::from_secs(60);
    const NEWS_EVERY: std::time::Duration = std::time::Duration::from_secs(600);

    /// The images the news refers to (a dev folder's keyed apart from the feed's).
    fn wanted(&self) -> Vec<feed::ImageRef> {
        self.news
            .iter()
            .flat_map(|n| [&n.slots.main, &n.slots.community])
            .flatten()
            .flat_map(|i| [i.image_ref(), i.lettering_ref()])
            .flatten()
            .collect()
    }

    /// Status and news have arrived, with every image they refer to.
    #[cfg(test)]
    fn ready(&self) -> bool {
        self.status.is_some()
            && self.news.is_some()
            && self
                .wanted()
                .iter()
                .all(|i| self.textures.contains_key(&i.key))
    }

    /// The texture of a news item's image, once downloaded.
    fn texture(&self, item: &feed::NewsItem) -> Option<&egui::TextureHandle> {
        self.textures.get(&item.image_ref()?.key)
    }

    /// The texture of a news item's lettering, once downloaded.
    fn lettering(&self, item: &feed::NewsItem) -> Option<&egui::TextureHandle> {
        self.textures.get(&item.lettering_ref()?.key)
    }
}

/// What a job does: its progress wording, whether it can be cancelled, and which
/// failures count as a failed update.
/// The launcher's own update, as a job.
pub(super) const LAUNCHER_JOB: &str = "launcher-update";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JobKind {
    Install,
    /// Checking an installed version's files and fetching the broken ones again.
    Reinstall,
    /// Putting Echo VR onto the Quest, or over the one there.
    QuestInstall,
    Update,
    Verify,
    Revive,
    /// Installing, adding or removing a plugin.
    Mods,
    /// Taking what the launcher put on this PC off it again.
    Uninstall,
    /// Deleting an installed version's folder.
    Remove,
    /// Updating the launcher itself.
    LauncherUpdate,
    /// Going back to the version before an update (a game update, a mod, a plugin).
    GoBack,
}

/// What a job changes: an action waits only for the jobs on the same thing, so a game
/// download doesn't hold up playing or modding another version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Res {
    /// An installed version's folder (its id).
    Version(String),
    /// The VR setup: Revive, EchoXR, SteamVR's library, Linux's Steam and GE-Proton.
    Vr,
    /// EchoRelay's files for event builds (EchoLoader and its patch, downloaded once).
    Relay,
    /// The headset.
    Quest,
    /// The mods' shared download folder.
    Mods,
    /// Everything: the launcher's own update (it restarts at the end) and the uninstall.
    All,
}

/// Whether jobs on `a` and on `b` would get in each other's way.
fn clash(a: &[Res], b: &[Res]) -> bool {
    a.contains(&Res::All) || b.contains(&Res::All) || a.iter().any(|r| b.contains(r))
}

/// Why something waits for `job`, as a disabled control's tip.
fn busy_tip(job: &Job) -> String {
    format!("Busy: {}. Wait until it's done.", job.title)
}

struct Job {
    kind: JobKind,
    /// What it changes.
    res: Vec<Res>,
    /// CANCEL can stop it (an administrator step or a deletion can't be).
    cancellable: bool,
    /// What runs, for the status bar ("Installing Echo VR (PC, latest)").
    title: String,
    /// The latest progress line.
    label: String,
    fraction: Option<f32>,
    cancel: Arc<AtomicBool>,
}

/// Snapshot mode: extra states to capture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnapVariant {
    /// Nothing installed yet.
    Fresh,
    /// ...and the recommended version is being installed (downloading).
    Installing,
    /// ...and extracted (no percentage).
    Extracting,
    /// A success message in the status bar.
    Notice,
    /// An error with a help link.
    DialogError,
    /// An install error with a path.
    DialogInstallError,
    /// Removing a version (a red button).
    DialogConfirm,
    /// A version's Manage menu, open.
    MenuOpen,
    /// The Install card's questions (prefilled).
    InstallAsk,
    /// ...with Echo VR found in the Meta library.
    InstallAskFound,
    /// ...not installed, nothing found (choose echovr.exe).
    InstallAskChoose,
    /// An event build installed and selected, an account on the relay.
    EventSelected,
    /// The Install card of an event build.
    InstallAskEvent,
    /// The classic lobbies account card, before an event build's first PLAY.
    RelayAccount,
    /// Settings: "Delete cache" asks.
    DeleteCache,
    /// Settings: "Upload logs" says what the logs contain.
    UploadLogs,
    /// ...and they were sent: the reference.
    LogsSent,
    /// Settings: the credits.
    Credits,
    /// Settings: going back, with a pulled game update, a plugin and a version skipped.
    GoBack,
    /// Settings: Advanced settings, on beta, with a beta out.
    AdvancedSettings,
    /// Play while the launcher follows beta: the chip in the status bar.
    BetaChannel,
    /// The rail unfolded.
    RailOpen,
    /// Updates found: the rail's dots, Play's "Update now".
    UpdatesFound,
    /// Settings: what to uninstall.
    Uninstall,
    /// Mods: local plugins off (an unverified plugin left out, Add DLL locked).
    ModsLocked,
    /// The Quest side, with Echo VR installed on the headset.
    QuestSide,
    /// The Quest side, a headset without Echo VR.
    QuestFresh,
    /// The Quest side, an older Echo VR on the headset, without EVR-Runtime.
    QuestOld,
    /// The card before Echo VR goes onto the Quest, over an older one.
    QuestAsk,
    /// The Quest side, Echo VR being put on the headset.
    QuestInstalling,
    /// The Quest side's Headsets list: USB, network, unauthorized and ADB-only finds.
    QuestHeadsets,
    /// The Quest side, Echo VR running on the headset (seen through its API).
    QuestRunning,
    /// PLAY was clicked; the game isn't up yet.
    Launching,
    /// Echo VR runs, started elsewhere (RUNNING).
    Running,
    /// Echo VR runs, started by the launcher (STOP).
    RunningOurs,
    /// A dedicated server runs on this PC; no game.
    ServerHere,
    /// The Play page's version picker, open.
    VersionMenu,
    /// A placeholder version chosen on the Install page.
    Placeholder,
    /// The "Join a lobby" card with a pasted link.
    JoinLobby,
    /// Settings with SteamVR chosen (its artwork and library options).
    SettingsSteamVr,
    /// ...through EchoXR.
    SettingsEchoXr,
    /// Settings with Virtual Desktop chosen, through SteamVR (EchoXR): its routes.
    SettingsVirtualDesktop,
    /// Play: Virtual Desktop's Oculus mode couldn't start VR, EchoXR instead?
    DialogVdSwitch,
    /// A notice with a button (an update just made, "Undo"), one more waiting.
    NoticeAction,
    /// A notice about something that went wrong (red, with a close).
    NoticeError,
    /// Advanced settings: "Switch to Beta?" asked.
    DialogChannel,
    /// Play: Windows blocked the mod loader, allow it?
    DialogLoaderBlocked,
    /// Servers: signed in, the live list (and you in a party queueing).
    ServersLive,
    /// Servers: your match history.
    ServersHistory,
    /// Servers: starting a server.
    ServersStart,
    /// Servers: you in a match, an invite to you, a friend invited.
    ServersInvites,
    /// Play signed in: RIGHT NOW with friends and an invite.
    PlayFriends,
    /// Friends signed in: a search, requests, friends and the players of your matches.
    FriendsPage,
    /// EchoVRCE asks to confirm this location: the code card.
    LoginCode,
    /// EchoVRCE turned the login down with a message.
    LoginMessage,
    /// Servers: the card of a match you just started.
    ServersShare,
    /// Settings with Spark opening spark:// links.
    SettingsLinks,
    /// EchoVRCE: signed in.
    VrceSignedIn,
    /// EchoVRCE: waiting for the sign-in code to be approved.
    VrceSigning,
    /// EchoVRCE: the card for a Discord ID and password.
    VrcePassword,
    /// EchoVRCE: the site's login in the window.
    VrceSigningHere,
    /// Mods: the version has no mod loader yet.
    ModsNoLoader,
    /// Mods: a plugin's options open.
    ModsOptions,
    /// Mods: the loader's longest text (a plugin skipped).
    ModsLongText,
    /// The uwu easter egg on.
    Uwu,
    /// EchoVRCE isn't answering (502): signed in, the session kept.
    VrceDown,
    /// ...not signed in, after a sign-in that failed on it.
    VrceSignInFailed,
    /// Mods: EchoXR Hands installed, its settings on its row.
    ModsHands,
    /// Mods: EchoXR Hands' settings open.
    ModsSettings,
    /// Mods: a made-up plugin's settings with every kind of control, advanced shown.
    ModsSettingsAll,
    /// Another build downloads while the installed one stays chosen (its menu open: the
    /// `…Menu` one).
    InstallingAnother,
    InstallingAnotherMenu,
    /// Mods while the chosen build is still downloading.
    ModsInstalling,
    /// Another installed build runs (started outside the launcher) while the live one is
    /// chosen.
    OtherBuildRunning,
    /// Settings with EchoCombat installed and on its own server (and that server's card).
    SettingsPackServer,
    PackServerCard,
    /// The Game server plugin installed (its tab second): filled in, asking to play there,
    /// and playing there.
    PluginGameServer,
    PluginGameServerAsk,
    PluginGameServerSet,
    /// The Controllers plugin installed (its tab second), settings changed and a preset of
    /// the player's own.
    PluginControllers,
    /// Seven plugins, one of them unpinned: the rail tighter and ⋯ for the rest; folded,
    /// unfolded, and with ⋯'s menu open.
    ManyPlugins,
    ManyPluginsOpen,
    ManyPluginsMenu,
    /// Host-only mode: Plugins and Settings.
    HostOnly,
    HostOnlySettings,
}

/// Snapshots: the game as the monitor would see it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SnapGame {
    Launching,
    Ours,
    Elsewhere,
    /// Another build's, started outside the launcher.
    OtherBuild,
    /// A dedicated server, from another folder.
    Server,
    /// Echo VR runs on the Quest (its API answers over the network).
    QuestRunning,
}

/// PLAY was clicked: the game is starting until the monitor finds it (it knows the game
/// for the launcher's own from then on) or it never shows up.
#[derive(Clone, Copy)]
struct Launched {
    at: std::time::Instant,
    /// The game has been seen running since.
    seen: bool,
}

impl Launched {
    fn now() -> Launched {
        Launched {
            at: std::time::Instant::now(),
            seen: false,
        }
    }
}

#[derive(Default)]
pub struct Dashboard {
    pub page: Page,
    state: LauncherState,
    catalog: Option<Catalog>,
    catalog_loading: bool,
    jobs: HashMap<String, Job>,
    pub dialogs: DialogHost,
    worker: Worker<Msg>,
    monitor: Option<Monitor>,
    child: Option<std::process::Child>,
    /// That is EchoXR.exe, whose exit codes say why the game didn't start.
    child_echoxr: bool,
    /// The game PLAY started, until it has ended (or never showed up).
    launched: Option<Launched>,
    /// Linux: PLAY's start through Steam, until Steam has the link (STOP sets it).
    launch_cancel: Option<Arc<AtomicBool>>,
    /// What that start waits for ("Starting Steam"...), for the info line.
    launch_note: Option<String>,
    /// The game's log of the start PLAY made, for what EchoVRCE says to a login.
    login_watch: Option<play::LoginWatching>,
    /// The lobby to join once "Launch anyway" is answered.
    pending_lobby: Option<play::Join>,
    /// The version SteamVR's library entry was last offered for (Windows): another one
    /// picked offers to update it.
    library_for: Option<Option<String>>,
    /// The page a sign-in with EchoVRCE was started from: back there once it went through.
    back_after_sign_in: Option<Page>,
    /// "Upload logs" waits for the EchoVRCE sign-in (or its renewal): since when.
    upload_after_sign_in: Option<std::time::Instant>,
    /// "Upload logs" with a Quest connected: its logs are saved first.
    upload_quest: settings::QuestLogsFirst,
    /// A start waits for the game that is closing (Virtual Desktop's answer): since when.
    play_when_closed: Option<std::time::Instant>,
    /// The version whose mod loader the "Windows blocked" question is about.
    loader_blocked: Option<String>,
    /// Copies elsewhere looked at this run, whether they are the live build.
    existing_checked: std::collections::HashSet<String>,
    /// The added folder [`EXISTING_KEY`] asks about.
    existing_asking: Option<String>,
    /// Versions whose content pack's game data was looked at, at that Mods generation.
    pack_checked: HashMap<String, u64>,
    /// Versions whose changed game data the player was told about this run.
    pack_asked: std::collections::HashSet<String>,
    /// Versions the player plays without their content pack this run (asked at PLAY).
    pack_play_without: std::collections::HashSet<String>,
    /// The version the game-files question is about.
    pack_repair: Option<String>,
    /// When `gpu-guard.json` was last checked for disabled maps.
    gpu_guard_checked: Option<std::time::Instant>,
    /// Game `bin/win10` folders whose `gpu-guard.json` should be cleared if the player picks Re-enable.
    gpu_guard_pending: Vec<PathBuf>,
    /// Last `gpu-guard.json` contents prompted per `bin/win10` folder so Close doesn't re-prompt.
    gpu_guard_seen: HashMap<PathBuf, String>,
    /// PC or Quest, on the Play and the Install page alike.
    platform: Platform,
    quest_conn: QuestConn,
    quest_info: Option<QuestInfo>,
    quest_busy: bool,
    /// The Install page's list of installed versions.
    library_scroll: f32,
    /// The version the Install page's hero shows (a row of its version list).
    install_pick: Option<String>,
    /// The Install page's version list.
    versions_scroll: f32,
    /// Snapshots: the game's state instead of the monitor's.
    snap_game: Option<SnapGame>,
    library_field: String,
    /// The Quest's address as typed on the YOUR QUEST card.
    quest_ip_field: String,
    /// Settings' classic lobbies server, as typed.
    relay_server_field: String,
    /// The alerts for this launcher not dismissed ([`crate::core::launcher::alerts`]).
    alerts: Vec<crate::core::launcher::alerts::Alert>,
    /// Critical alerts acknowledged in this run (they come back at the next start).
    alerts_read: std::collections::BTreeSet<String>,
    /// The alert whose More dialog is open.
    alert_open: Option<crate::core::launcher::alerts::Alert>,
    /// Advanced settings' new dev code, as typed.
    dev_code_field: String,
    /// What each dev code's folder held when last read (by code; Advanced settings).
    dev_statuses: std::collections::BTreeMap<String, crate::core::launcher::dev_code::Status>,
    /// The EchoVRCE session (its page).
    vrce: echovrce::Vrce,
    /// Keeps the versions' folders ready to play, however Echo VR is started.
    ready: keeper::Keeper,
    /// Linux: GE-Proton and EchoXR are in place (checked at start).
    linux_set_up: bool,
    /// PLAY started a preparation (Revive, EchoXR, Linux): it starts the game when that's done.
    play_after_prep: bool,
    /// Linux: when `--play`'s word on a failed start was last looked for.
    linux_outcome_at: Option<std::time::Instant>,
    /// SteamVR's library entry being added (`true`) or taken out: Settings' box goes back
    /// if that fails.
    library_wanted: Option<bool>,
    /// A spark:// link that came while another card was open: it opens once that closes.
    held_link: Option<String>,
    /// The content packs installed in each live version (its id, the pack), and when
    /// that was read: Settings shows their servers, Play where a start goes.
    packs_seen: Option<(
        std::time::Instant,
        Vec<(String, crate::core::launcher::packs::PackRecord)>,
    )>,
    /// Versions being installed for the first time (they were selected when it started),
    /// with what was selected before: back to it if the install fails or is cancelled.
    select_back: HashMap<String, Option<String>>,
    /// echovrce.com inside the window, on the EchoVRCE page.
    web: crate::ui::web::WebPane,
    /// The game service's servers, party, friends and history (the Servers page).
    servers: servers::Servers,
    /// The selected version's mods and the mods catalogue (the Mods page).
    mods: mods::Mods,
    /// The launcher plugins: their tabs and the Plugins page.
    plugins: plugins::PluginsUi,
    /// Who opens spark:// links (Windows, Linux), once read.
    link_handler: Option<links::Handler>,
    /// When a link handed over by another launcher was last looked for.
    link_checked: Option<std::time::Instant>,
    /// A scan for the Quest on the network is running: how far.
    quest_scan: Option<f32>,
    /// ADB over the network was set up over USB in this session (or tried).
    quest_net_tried: bool,
    /// What the last scan found on the network, and adb by mDNS: the Headsets list.
    quest_found: Vec<crate::core::launcher::quest_net::Found>,
    quest_mdns: Vec<crate::core::launcher::quest_net::Mdns>,
    /// The network was looked at quietly once (no headset on USB).
    quest_scanned: bool,
    /// Snapshots: adb's device table, the one in use first.
    snap_devices: Option<Vec<crate::core::adb::devices::Device>>,
    pending_remove: Option<String>,
    /// The version VERIFY found broken, and whether the build's own files are (REINSTALL's
    /// repair) or only the update's (an update).
    pending_repair: Option<(String, bool)>,
    /// Last update result per version, shown on the Play page's Updates card.
    update_note: HashMap<String, String>,
    /// Snapshot mode: made-up state, never saved.
    pub demo: bool,
    /// Snapshots: fetch the real feed instead of the made-up one.
    pub feed_live: bool,
    pub snap_variant: Option<SnapVariant>,
    /// The variant applied last (`Some(None)`: the plain page).
    applied_variant: Option<Option<SnapVariant>>,
    /// When the game was first seen running.
    game_since: Option<std::time::Instant>,
    /// The version that run is of (for the crash safety net: [`mods::game_ended`]).
    game_version: Option<String>,
    /// That run was ended with STOP: no crash, whenever it ends.
    pub(super) game_stopped: bool,
    /// The Quest was checked quietly once already.
    quest_auto_checked: bool,
    /// A full-window card on top (the install questions, joining…).
    overlay: Option<setup::Overlay>,
    /// A job waiting for the administrator-rights answer.
    consent: Option<std::sync::mpsc::SyncSender<bool>>,
    /// Where Revive is installed.
    revive: Probe<(), Option<String>>,
    /// EchoXR and Meta's loader are fetched (SteamVR through EchoXR).
    echoxr: Probe<(), bool>,
    /// Free space in the library.
    free: Probe<String, Option<u64>>,
    /// What "Delete cache" would free.
    cache: Probe<(), u64>,
    /// Echo VR copies on this PC the library doesn't have yet.
    found: Probe<(String, usize), Vec<String>>,
    /// Snapshots: the copies found.
    snap_found: Vec<String>,
    launcher_update: LauncherUpdate,
    /// Going back to the version before an update ([`goback`]).
    goback: goback::GoBack,
    /// The updates Play's update button started that wait for the job before them.
    update_queue: Vec<QueuedUpdate>,
    /// The launcher's update check asked for runs: install what it finds (the player
    /// asked for the newest, or picked another channel).
    launcher_when_found: bool,
    /// The channel the player was asked to switch to, until the answer.
    channel_asked: Option<update_check::Channel>,
    /// Another channel was picked: the game updates the next full check finds install
    /// (the live build's files follow the channel), before the launcher restarts.
    games_when_found: bool,
    /// What the uninstall card asked to remove, until its confirmation is answered.
    uninstall_parts: Vec<crate::core::uninstall::Part>,
    /// What can be updated, as the last check found it.
    updates: UpdatesFound,
    started: bool,
    deleting_cache: bool,
    /// The logs are on their way to the upload service.
    uploading_logs: bool,
    /// "Report this mod" (Mods page): the mod (`id@version`, its name), and what the player
    /// writes happened; the next log upload is that report.
    report: Option<(String, String)>,
    report_note: String,
    /// The logs "Upload logs" asked about, and those it only names (their age, a dump).
    upload_sources: Vec<crate::core::logs::Source>,
    upload_skipped: Vec<crate::core::logs::Skipped>,
    feed: Feed,
    /// What just happened, in the status bar, with a button when there is something to
    /// do about it ([`notices`]).
    notices: notices::Notices,
    /// Pages drawn at least once, seen or not (`prewarm`).
    warmed: std::collections::HashSet<Page>,
    video: super::video::BackgroundVideo,
    /// When the player last moved the mouse, typed, scrolled or clicked
    /// (`egui::InputState::time`): the video holds after [`IDLE_HOLD`] without.
    last_input: f64,
    /// The thread that looks for handed-over links and the tray's "open" runs.
    handover_watched: bool,
    /// The window is drawn without a graphics card (llvmpipe, WARP): the background stays
    /// still, whatever "Animated background" says (the video alone took cores there).
    pub software_render: bool,
}

/// How long the background video plays on without input before it holds its frame (and
/// the launcher stops drawing).
const IDLE_HOLD: f64 = 30.0;

impl Dashboard {
    fn save(&self) {
        if self.demo || crate::core::uninstall::finished() {
            return;
        }
        if let Err(e) = self.state.save() {
            tracing::error!("saving launcher state failed: {e:#}");
        }
    }

    /// First frame: load state, import existing installs, start the monitor and catalogue.
    fn start(&mut self, ctx: &egui::Context) {
        self.started = true;
        self.state = if self.demo {
            demo_state()
        } else {
            LauncherState::load()
        };
        if !self.state.imported {
            let n = self.state.import_existing();
            tracing::info!("imported {n} existing install(s)");
            self.save();
        }
        // Debug builds: ECHOVR_PAGE=<title> opens on that page (for trying a page out).
        #[cfg(debug_assertions)]
        if let Ok(name) = std::env::var("ECHOVR_PAGE") {
            if let Some(p) = Page::ALL
                .into_iter()
                .find(|p| p.title().eq_ignore_ascii_case(&name))
            {
                self.page = p;
            } else {
                // A plugin's id: its tab, once the plugins are read.
                self.plugins.open_when_read = Some(name.to_lowercase());
            }
        }
        self.library_field = self.state.library.clone();
        self.quest_ip_field = self.state.quest_ip.clone().unwrap_or_default();
        self.relay_server_field = self.state.relay_server.clone();
        self.dev_code_field.clear();
        self.linux_set_up = cfg!(target_os = "linux") && crate::core::linux::echoxr::is_set_up();
        setup::shortcuts_through_launcher(self);
        setup::windows_steam_current(self);
        setup::wivrn_list(self);
        // A Steam shortcut that doesn't start this launcher any more (it moved, another
        // Steam, or the Flatpak Steam's that couldn't reach it): PLAY adds it again.
        if self.linux_set_up
            && !self.demo
            && self.state.linux_appid.is_some()
            && setup::linux_needs_shortcut()
        {
            tracing::info!("Linux: Echo VR's Steam shortcut isn't current: PLAY adds it again");
            self.state.linux_appid = None;
        }
        if cfg!(target_os = "linux")
            && !self.demo
            && setup::linux_runtime(&mut self.state.profile.runtime)
        {
            self.save();
        }
        self.check_launcher_update(ctx);
        goback::refresh(self, ctx);
        // What the tray did meanwhile (a blocked mod gone back), once.
        if !self.demo {
            for n in crate::core::launcher::mods::take_kept_notices() {
                self.notify(&n);
            }
        }
        // The tray looks for updates while the window is closed (and starts at login if
        // its autostart entry is still there).
        if !self.demo {
            self.state.tray_at_login = crate::core::tray::autostart_on();
        }
        if !self.demo && self.state.tray {
            std::thread::spawn(crate::core::tray::start);
        }
        // The custom background is gone; so is what an older launcher converted for it.
        let old_background = crate::core::paths::data_dir().join("background");
        if !self.demo && old_background.is_dir() {
            let _ = std::fs::remove_dir_all(&old_background);
        }
        if self.demo {
            self.catalog = Some(demo_catalog());
            return;
        }
        if cfg!(any(windows, target_os = "linux")) {
            let off = self.state.spark_links_off;
            self.worker.spawn(ctx, move |tx| {
                // Only when no other app (Spark) has them, and not turned off.
                let h = links::handler();
                let r = (h == links::Handler::None && !off).then(links::register);
                let err = r.and_then(Result::err).map(|e| format!("{e:#}"));
                tx.send(Msg::LinkHandler(links::handler(), err));
            });
        }
        self.watch_games(ctx);
        self.refresh_catalog(ctx);
    }

    /// Whether `page` is there: all of them, or in host-only mode only the plugins' tabs,
    /// Plugins and Settings.
    fn page_there(&self, page: Page) -> bool {
        !self.state.host_only || matches!(page, Page::Plugins | Page::Plugin(_) | Page::Settings)
    }

    /// Host-only mode: a page that isn't there gives way to the first pinned plugin or Plugins.
    fn keep_to_host_pages(&mut self) {
        if !self.page_there(self.page) {
            self.page = plugins::pinned(self)
                .first()
                .map(|&i| Page::Plugin(i))
                .unwrap_or(Page::Plugins);
        }
    }

    /// The game and Quest monitors run, except in host-only mode: started when it is
    /// off (at the start, or once it is turned off), ended when it is turned on.
    fn watch_games(&mut self, ctx: &egui::Context) {
        if self.demo {
            return;
        }
        match (&self.monitor, self.state.host_only) {
            (None, false) => {
                let c = ctx.clone();
                let monitor = Monitor::start(move || c.request_repaint());
                monitor.set_quest_ip(self.quest_ip());
                self.monitor = Some(monitor);
            }
            (Some(m), true) => {
                m.stop();
                self.monitor = None;
            }
            _ => {}
        }
    }

    /// Once a second: a spark:// link this launcher was started with, or that one started
    /// by a click handed over, opens the "Join a lobby" card (the window coming to the
    /// front). A thread looks for them meanwhile and brings a frame only when one waits.
    fn take_link(&mut self, ctx: &egui::Context) {
        if self.demo {
            return;
        }
        let second = std::time::Duration::from_secs(1);
        if cfg!(any(windows, target_os = "linux")) && !self.handover_watched {
            self.handover_watched = true;
            let ctx = ctx.clone();
            let _ = std::thread::Builder::new()
                .name("handover-watch".into())
                .spawn(move || loop {
                    std::thread::sleep(second);
                    if links::incoming_waiting() || crate::core::tray::window_forward_waiting() {
                        ctx.request_repaint();
                    }
                });
        }
        if self.link_checked.is_some_and(|t| t.elapsed() < second) {
            return;
        }
        self.link_checked = Some(std::time::Instant::now());
        // The tray's "Open Echo VR Launcher" while this one is open.
        if crate::core::tray::take_window_forward() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        }
        if let Some(link) = links::take_incoming().filter(|l| links::parse(l).is_some()) {
            self.held_link = Some(link);
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        }
        // Another card is open, maybe half filled in: the link waits until it's closed.
        let other_card = self
            .overlay
            .as_ref()
            .is_some_and(|o| !matches!(o, setup::Overlay::JoinLobby { .. }));
        if other_card {
            return;
        }
        let Some(link) = self.held_link.take() else {
            return;
        };
        tracing::info!("opening a spark:// link");
        self.page = Page::Play;
        self.overlay = Some(setup::Overlay::JoinLobby { input: link });
    }

    /// Settings: open spark:// links with the launcher (taking them over from Spark), or
    /// stop.
    fn set_spark_links(&mut self, ctx: &egui::Context, on: bool) {
        self.state.spark_links_off = !on;
        self.save();
        self.worker.spawn(ctx, move |tx| {
            let err = if on {
                links::register().err().map(|e| format!("{e:#}"))
            } else {
                links::unregister();
                None
            };
            tx.send(Msg::LinkHandler(links::handler(), err));
        });
    }

    /// After the frame: the embedded site where its page placed it (hidden under dialogs
    /// and cards, which it would cover).
    pub fn sync_web(&mut self, ctx: &egui::Context, frame: &eframe::Frame) {
        let blocked = self.dialogs.is_open() || self.overlay.is_some();
        self.web.sync(ctx, frame, blocked);
    }

    /// Where the Quest is on the network, when known.
    fn quest_ip(&self) -> Option<std::net::Ipv4Addr> {
        self.state
            .quest_ip
            .as_deref()
            .and_then(crate::core::launcher::quest_net::parse_ip)
    }

    /// Remembers where the Quest is on the network (and watches its game there).
    fn set_quest_ip(&mut self, ip: Option<std::net::Ipv4Addr>) {
        self.state.quest_ip = ip.map(|i| i.to_string());
        self.quest_ip_field = self.state.quest_ip.clone().unwrap_or_default();
        self.save();
        if let Some(m) = &self.monitor {
            m.set_quest_ip(ip);
        }
    }

    /// Echo VR on the Quest, from its API over the network.
    fn quest_game(&self) -> GameState {
        match self.snap_game {
            Some(SnapGame::QuestRunning) => GameState::Running,
            _ => self
                .monitor
                .as_ref()
                .map(Monitor::quest)
                .unwrap_or_default(),
        }
    }

    /// Looks for Quests on this PC's local network (their game's API, or ADB) and asks adb
    /// what it finds by mDNS (`quiet`: nothing is said when there is nothing).
    fn scan_quest(&mut self, ctx: &egui::Context, quiet: bool) {
        use crate::core::launcher::quest_net;
        self.quest_scanned = true;
        let Some(own) = quest_net::local_ipv4() else {
            if !quiet {
                self.dialogs.error(
                    "No network",
                    "This PC doesn't seem to be on a local network.",
                    Default::default(),
                );
            }
            return;
        };
        self.quest_scan = Some(0.0);
        self.worker.spawn(ctx, move |tx| {
            let cancel = AtomicBool::new(false);
            let hosts = quest_net::subnet_hosts(own);
            let found =
                quest_net::scan(&hosts, &cancel, &mut |p| tx.send(Msg::QuestScanProgress(p)));
            let mdns = if crate::core::adb::bundle::binary().is_ok() {
                quest_net::mdns()
            } else {
                Vec::new()
            };
            tx.send(Msg::QuestScanDone(found, mdns, quiet));
        });
    }

    /// Every headset found, once each (adb's table, the last scan, mDNS), and the adb
    /// serial in use when one is connected.
    fn quest_list(
        &self,
    ) -> (
        Vec<crate::core::launcher::quest_net::FoundQuest>,
        Option<String>,
    ) {
        let (devices, serial) = match &self.snap_devices {
            Some(d) => (d.clone(), d.first().map(|d| d.serial.clone())),
            None => {
                let s = crate::core::adb::last_selection();
                (s.all, s.serial)
            }
        };
        let usb_ip = self
            .quest_info
            .as_ref()
            .filter(|i| !i.over_network)
            .and_then(|i| i.wifi_ip);
        let list = crate::core::launcher::quest_net::merge(
            &devices,
            &self.quest_found,
            &self.quest_mdns,
            serial.as_deref().zip(usb_ip),
        );
        let ready = self.quest_conn.status == Some(Status::Ready);
        (list, serial.filter(|_| ready))
    }

    /// Uses listed headset `f`: adb's own, or connected to over the network first.
    fn use_quest(&mut self, ctx: &egui::Context, f: &crate::core::launcher::quest_net::FoundQuest) {
        if let Some(serial) = &f.serial {
            crate::core::adb::set_preferred(serial);
            if f.network {
                self.set_quest_ip(f.ip);
            }
            self.check_quest(ctx, true);
        } else if let Some(addr) = f.connect.clone() {
            self.quest_busy = true;
            self.worker.spawn(ctx, move |tx| {
                let r = crate::core::launcher::quest_net::connect_to(&addr)
                    .map_err(|e| UiError::from_anyhow(&e, "Couldn't connect"));
                tx.send(Msg::QuestConnected(r));
            });
        }
    }

    /// Turns on ADB over the network while the Quest is on USB.
    fn enable_quest_network(&mut self, ctx: &egui::Context, ip: std::net::Ipv4Addr) {
        self.quest_net_tried = true;
        self.worker.spawn(ctx, move |tx| {
            let r = crate::core::launcher::quest_net::enable_adb_network(ip)
                .map_err(|e| UiError::from_anyhow(&e, "ADB over the network"));
            tx.send(Msg::QuestNetwork(r));
        });
    }

    /// Free bytes where new versions are installed (measured on a worker, at most every
    /// 10 s: it can take seconds on Windows with a sleeping drive).
    fn free_bytes(&mut self) -> Option<u64> {
        if self.demo {
            return Some(120_000_000_000);
        }
        self.free.get(self.state.library.clone()).flatten()
    }

    /// Windows: 3 s after a job put version `id`'s files in place, whether its mod loader
    /// (`BugSplat64.dll`) is still there and readable: antivirus takes it away right after,
    /// as a rule.
    fn check_slot_soon(&mut self, ctx: &egui::Context, id: &str) {
        use crate::core::launcher::mods::{loader_problem, SlotState};
        if !cfg!(windows) || self.demo {
            return;
        }
        let Some(v) = self
            .state
            .version(id)
            .filter(|v| v.publisher_lock.is_none())
        else {
            return;
        };
        let (id, bin) = (id.to_string(), v.bin_dir());
        self.worker.spawn(ctx, move |tx| {
            std::thread::sleep(std::time::Duration::from_secs(3));
            let lead = match loader_problem(&bin) {
                None | Some((_, SlotState::Ok)) => return,
                Some((file, SlotState::Missing)) => format!("{file}, Echo VR's mod loader (EchoLoader 2), was removed right after it was put in place."),
                Some((file, SlotState::Blocked(e))) => format!("{file}, Echo VR's mod loader (EchoLoader 2), was blocked right after it was put in place ({e})."),
            };
            tx.send(Msg::SlotGone(id, lead));
        });
    }

    /// The selected version's content pack: whether the game data it needs is as it
    /// shipped, on a worker, again whenever the mods changed (a pack installed, a repair).
    /// When not, the player is asked once a run whether to repair the game files.
    fn check_pack_data_soon(&mut self, ctx: &egui::Context) {
        let Target::Installed(v) = self.target() else {
            return;
        };
        let gen = self.mods.generation();
        if self.demo || v.publisher_lock.is_some() || self.pack_checked.get(&v.id) == Some(&gen) {
            return;
        }
        self.pack_checked.insert(v.id.clone(), gen);
        self.worker.spawn(ctx, move |tx| {
            if let Some((pack, manifest)) = crate::core::launcher::mods::pack_data_changed(&v) {
                tracing::warn!(
                    "{}: {pack} stays off: the game's manifest {manifest} isn't as it shipped",
                    v.id
                );
                tx.send(Msg::PackDataChanged(v.id.clone(), pack));
            }
        });
    }

    /// The catalogue entry `v` was installed from, or for a copy elsewhere that isn't
    /// one yet, the live build's.
    pub(super) fn entry_for(&self, v: &InstalledVersion) -> Option<VersionEntry> {
        let from = v.catalog_id.as_deref().and_then(|id| {
            self.catalog
                .as_ref()?
                .versions
                .iter()
                .find(|e| e.id == id)
                .cloned()
        });
        from.or_else(|| {
            (v.external && v.catalog_id.is_none() && v.publisher_lock.is_none())
                .then(|| self.live_entry())
                .flatten()
        })
    }

    /// The live PC build's catalogue entry, once the catalogue is read.
    fn live_entry(&self) -> Option<VersionEntry> {
        use crate::core::launcher::catalog::Hosted;
        self.catalog
            .as_ref()?
            .versions
            .iter()
            .find(|e| {
                e.platform == Platform::Pc
                    && e.hosted == Some(Hosted::Live)
                    && e.files_manifest.is_some()
            })
            .cloned()
    }

    /// Copies elsewhere the launcher knows only by their folder (imported from the Meta
    /// app, added by hand): once a run, on a worker, whether each is the live build. One
    /// that is gets what a new install gets (`ExistingIsLive`): its files checked and
    /// repaired, its update, and it counts as that build from then on.
    fn check_existing_soon(&mut self, ctx: &egui::Context) {
        if self.demo {
            return;
        }
        let Some(entry) = self.live_entry() else {
            return;
        };
        let due: Vec<InstalledVersion> = self
            .state
            .versions
            .iter()
            .filter(|v| v.external && v.catalog_id.is_none() && v.publisher_lock.is_none())
            .filter(|v| !self.existing_checked.contains(&v.id) && v.present())
            .cloned()
            .collect();
        for v in due {
            self.existing_checked.insert(v.id.clone());
            let entry = entry.clone();
            self.worker.spawn(
                ctx,
                move |tx| match crate::core::launcher::versions::is_build(&entry, &v.root) {
                    Ok(true) => {
                        tracing::info!(
                            "{}: {} is the live build: checking it as an install",
                            v.id,
                            v.root
                        );
                        tx.send(Msg::ExistingIsLive(v.id.clone()));
                    }
                    Ok(false) => {
                        tracing::info!("{}: {} isn't the live build: left as it is", v.id, v.root)
                    }
                    Err(e) => tracing::warn!("{}: couldn't tell its build: {e:#}", v.id),
                },
            );
        }
    }

    /// Revive (for SteamVR) is known not to be installed.
    fn revive_missing(&mut self) -> bool {
        self.demo || self.revive.get(()).is_some_and(|dir| dir.is_none())
    }

    /// EchoXR (for SteamVR) is known not to be fetched.
    fn echoxr_missing(&mut self) -> bool {
        self.demo || self.echoxr.get(()).is_some_and(|ready| !ready)
    }

    /// On Windows, what the choice runs through isn't set up yet: EchoXR (SteamVR or Virtual
    /// Desktop through it) or Revive's injector (SteamVR).
    fn steamvr_missing(&mut self) -> bool {
        if !(cfg!(windows) || self.demo) {
            return false;
        }
        if self.state.profile.through_echoxr() {
            return self.echoxr_missing();
        }
        self.state.profile.runtime == Runtime::Revive && self.revive_missing()
    }

    /// Echo VR copies on this PC the library doesn't have yet (looked for on a worker,
    /// again when the library changes), most likely first.
    fn found_installs(&mut self) -> Vec<String> {
        if self.demo {
            return self.snap_found.clone();
        }
        let key = (self.state.library.clone(), self.state.versions.len());
        let found = self.found.get(key).unwrap_or_default();
        found
            .into_iter()
            .filter(|r| !self.state.has_root(r))
            .collect()
    }

    /// What "Delete cache" would free (`None`: not measured yet).
    fn cache_bytes(&mut self) -> Option<u64> {
        if self.demo {
            return Some(1_240_000_000);
        }
        self.cache.get(())
    }

    /// The version folders a cancelled install may have left its zip in.
    fn cache_roots(&self) -> Vec<String> {
        let lib = &self.state.library;
        let mut roots: Vec<String> = self
            .state
            .versions
            .iter()
            .filter(|v| !v.external)
            .map(|v| v.root.clone())
            .collect();
        if let Some(c) = &self.catalog {
            roots.extend(
                c.pc()
                    .map(|e| crate::core::launcher::versions::root_for(lib, &e.id)),
            );
        }
        roots
    }

    /// Updates the launcher to the newer release that is out (see `self_update`): a job,
    /// then it starts again.
    pub(super) fn update_launcher(&mut self, ctx: &egui::Context) {
        let LauncherUpdate::Available(r) = &self.launcher_update else {
            return;
        };
        let v = r.version.clone();
        self.goback.launcher_back = false;
        self.install_launcher(ctx, v, "Updating the launcher to");
    }

    /// Installs launcher `v` (newer, or the one to go back to) and restarts into it.
    fn install_launcher(&mut self, ctx: &egui::Context, v: String, title: &str) {
        let tray = self.state.tray && !self.demo;
        self.start_job(
            ctx,
            JobKind::LauncherUpdate,
            LAUNCHER_JOB,
            vec![Res::All],
            &format!("{title} {v}"),
            "Downloading...",
            move |cancel, on| match crate::core::launcher::self_update::install(&v, cancel, on) {
                Ok(exe) => JobResult::LauncherUpdated(exe),
                Err(e) => {
                    // The update ended the tray before it replaced the files: it's back.
                    if tray {
                        crate::core::tray::start();
                    }
                    versions::job_err(
                        e.context("You can also download it yourself: github.com/marshmallow-mia/EchoVR_Launcher/releases"),
                        "Couldn't update the launcher",
                    )
                }
            },
        );
    }

    /// A newer launcher is out on the channel followed, and this one can update itself to
    /// it (not the way back from a beta: that is Advanced settings' to start).
    fn launcher_ready(&self) -> bool {
        matches!(&self.launcher_update, LauncherUpdate::Available(r) if !r.back)
            && crate::core::launcher::self_update::supported()
    }

    /// What the check [`Dashboard::launcher_when_found`] waited for found: installed once
    /// no job runs (it restarts), else why not.
    fn install_found_launcher(&mut self, ctx: &egui::Context) {
        match &self.launcher_update {
            LauncherUpdate::Available(_) if crate::core::launcher::self_update::supported() => {
                // `back` too: the player picked that channel.
                if !self.update_queue.contains(&QueuedUpdate::LauncherAny) {
                    self.update_queue.push(QueuedUpdate::LauncherAny);
                }
                self.run_update_queue(ctx);
            }
            LauncherUpdate::Available(r) => {
                let url = r.url.clone();
                self.notify_with(
                    "This launcher can't update itself: download the new one",
                    "Download",
                    notices::Action::OpenUrl(url),
                );
            }
            LauncherUpdate::Failed => self.notify_error(
                "Couldn't look for the launcher's update: check your connection and try again",
            ),
            _ => self.notify("The launcher is up to date"),
        }
    }

    /// Play's update button: `queue` runs after the job it started (if any), one update
    /// after the other (after what is queued already).
    fn queue_updates(&mut self, ctx: &egui::Context, queue: Vec<QueuedUpdate>) {
        for q in queue {
            if !self.update_queue.contains(&q) {
                self.update_queue.push(q);
            }
        }
        // The launcher last: it restarts.
        self.update_queue
            .sort_by_key(|q| matches!(q, QueuedUpdate::Launcher | QueuedUpdate::LauncherAny));
        self.run_update_queue(ctx);
    }

    /// An update notice's button: what was found, one after the other.
    fn update_findings(&mut self, ctx: &egui::Context, found: Vec<crate::core::updates::Finding>) {
        use crate::core::updates::Finding;
        let queue = found
            .into_iter()
            .filter_map(|f| match f {
                Finding::Launcher { .. } => Some(QueuedUpdate::Launcher),
                Finding::Game { id, .. } => Some(QueuedUpdate::Game(id)),
                Finding::Plugin { version_id, .. } => Some(QueuedUpdate::Plugins(version_id)),
                Finding::LauncherPlugin { id, .. } => Some(QueuedUpdate::LauncherPlugin(id)),
                Finding::NewPlugin { .. } => None,
            })
            .collect();
        self.queue_updates(ctx, queue);
    }

    /// Starts the next queued update once no job runs (a step with nothing to do is
    /// skipped).
    fn run_update_queue(&mut self, ctx: &egui::Context) {
        while let Some(next) = self.update_queue.first().cloned() {
            // A version's mods wait for the jobs on it; the launcher (it restarts) for all.
            let waits = match &next {
                QueuedUpdate::Game(id) => self.blocker(&[Res::Version(id.clone())]).is_some(),
                QueuedUpdate::Plugins(id) => self
                    .blocker(&[Res::Version(id.clone()), Res::Mods])
                    .is_some(),
                QueuedUpdate::LauncherPlugin(_) => self.plugins.busy.is_some(),
                // And for the game updates a channel switch waits to find.
                QueuedUpdate::Launcher | QueuedUpdate::LauncherAny => {
                    self.any_job() || self.plugins.busy.is_some() || self.games_when_found
                }
            };
            if waits {
                break;
            }
            self.update_queue.remove(0);
            match next {
                QueuedUpdate::Game(id) => {
                    let v = self.state.versions.iter().find(|v| v.id == id).cloned();
                    if let Some(v) = v.filter(crate::core::launcher::versions::has_updates) {
                        if self.files_in_use(&v).is_none() {
                            versions::update(self, ctx, v);
                        }
                    }
                }
                QueuedUpdate::LauncherPlugin(id) => {
                    plugins::update_newest(self, ctx, &id);
                }
                QueuedUpdate::Plugins(id) => mods::update_all(self, ctx, &id),
                QueuedUpdate::Launcher if self.launcher_ready() => self.update_launcher(ctx),
                QueuedUpdate::Launcher => {}
                QueuedUpdate::LauncherAny => {
                    if let LauncherUpdate::Available(r) = &self.launcher_update {
                        let v = r.version.clone();
                        self.goback.launcher_back = false;
                        self.install_launcher(ctx, v, "Updating the launcher to");
                    }
                }
            }
        }
    }

    /// Looks for a newer launcher release in the background.
    fn check_launcher_update(&mut self, ctx: &egui::Context) {
        if self.demo {
            self.launcher_update = LauncherUpdate::Latest;
            return;
        }
        self.launcher_update = LauncherUpdate::Checking;
        let channel = self.state.launcher_channel;
        self.worker.spawn(ctx, move |tx| {
            let r = update_check::newer(channel).map_err(|e| format!("{e:#}"));
            tx.send(Msg::LauncherUpdate(channel, r));
        });
    }

    /// At the start and every 15 minutes: looks for updates of the launcher, the installed
    /// Echo VRs and their catalogue plugins in the background, announcing new ones on the
    /// desktop (once each; the tray waits while the window is open).
    fn check_updates(&mut self, ctx: &egui::Context) {
        if self.demo || self.updates.checking {
            return;
        }
        if self
            .updates
            .checked
            .is_some_and(|t| t.elapsed() < crate::core::updates::INTERVAL)
        {
            return;
        }
        self.updates.checking = true;
        let state = self.state.clone();
        self.worker.spawn(ctx, move |tx| {
            let check = crate::core::updates::check(&state);
            let fresh = crate::core::updates::not_yet_announced(&check);
            if state.desktop_notifications {
                crate::core::updates::notify_desktop(&fresh);
            }
            tx.send(Msg::Updates(check));
        });
    }

    /// In between, every 30 seconds while the window is open: the mods and plugins
    /// catalogues (a dev folder's too), so what they add or update shows soon.
    fn check_catalogs(&mut self, ctx: &egui::Context) {
        use crate::core::updates::CATALOG_INTERVAL;
        if self.demo || self.updates.checking || self.updates.catalogs_checking {
            return;
        }
        if let Some(t) = self.updates.catalogs_checked {
            if t.elapsed() < CATALOG_INTERVAL {
                ctx.request_repaint_after(CATALOG_INTERVAL - t.elapsed());
                return;
            }
        }
        self.updates.catalogs_checking = true;
        let state = self.state.clone();
        self.worker.spawn(ctx, move |tx| {
            let check = crate::core::updates::check_catalogs(&state);
            let fresh = crate::core::updates::not_yet_announced(&check);
            if state.desktop_notifications {
                crate::core::updates::notify_desktop(&fresh);
            }
            tx.send(Msg::Updates(check));
        });
    }

    /// An update check is done: what it learned is kept, what it found shown.
    fn updates_done(&mut self, ctx: &egui::Context, check: crate::core::updates::Check) {
        use crate::core::updates::Finding;
        let now = std::time::Instant::now();
        if check.catalogs_only {
            self.updates.catalogs_checking = false;
        } else {
            self.updates.checking = false;
            self.updates.checked = Some(now);
        }
        self.updates.catalogs_checked = Some(now);
        if crate::core::updates::apply_baselines(&mut self.state, &check) {
            self.save();
        }
        if let Some(c) = check.catalog.clone() {
            self.mods.catalog_done(c);
        }
        if let Some(c) = check.plugins.clone() {
            plugins::catalog_done(self, c);
        }
        for f in &check.findings {
            // From the channel followed when the check began: another one is picked since.
            if check.launcher_channel != self.state.launcher_channel {
                break;
            }
            if let Finding::Launcher { version, url } = f {
                self.launcher_update = LauncherUpdate::Available(update_check::Release {
                    version: version.clone(),
                    url: url.clone(),
                    back: false,
                });
            }
        }
        // What wasn't there before in this run: in the status bar.
        let new: Vec<&Finding> = check
            .findings
            .iter()
            .filter(|f| self.updates.shown.insert(f.key()))
            .collect();
        let all: Vec<Finding> = new.iter().map(|f| (*f).clone()).collect();
        match new.as_slice() {
            [] => {}
            [one @ Finding::NewPlugin { .. }] => {
                self.notify_with(&one.text(), "See it", notices::Action::Page(Page::Plugins))
            }
            [one] => self.notify_with(&one.text(), "Update", notices::Action::Update(all)),
            more => self.notify_with(
                &format!("{} updates available", more.len()),
                "Update all",
                notices::Action::Update(all),
            ),
        }
        if !check.catalogs_only {
            self.goback.pulled = check.pulled.clone();
        }
        if let Some(alerts) = check.alerts.clone() {
            self.alerts_found(alerts);
        }
        // A channel switch: its game updates install now (the launcher waits for them).
        if !check.catalogs_only
            && check.launcher_channel == self.state.launcher_channel
            && std::mem::take(&mut self.games_when_found)
        {
            let games = check
                .findings
                .iter()
                .filter(|f| matches!(f, Finding::Game { .. }))
                .cloned()
                .collect();
            self.update_findings(ctx, games);
            // Nothing to wait for any more: the launcher's turn.
            self.run_update_queue(ctx);
        }
        if check.catalogs_only {
            // The launcher's and the games' stay as the last full check found them.
            self.updates.findings.retain(|f| !f.is_catalogs());
            self.updates.findings.extend(check.findings);
        } else {
            self.updates.findings = check.findings;
        }
    }

    /// The alerts a check found for this launcher: the ones not dismissed are kept for the
    /// top bar, warnings and critical ones go on the desktop once, and a critical one not
    /// acknowledged in this run opens its card.
    fn alerts_found(&mut self, alerts: Vec<crate::core::launcher::alerts::Alert>) {
        use crate::core::launcher::alerts::{self, Severity};
        let open: Vec<_> = alerts
            .into_iter()
            .filter(|a| !(a.can_dismiss() && self.state.alerts_seen.contains(&a.id)))
            .collect();
        let fresh = alerts::not_yet_notified(&open);
        if self.state.desktop_notifications {
            alerts::notify_desktop(&fresh);
        }
        if self.overlay.is_none() {
            if let Some(a) = open
                .iter()
                .find(|a| a.severity() == Severity::Critical && !self.alerts_read.contains(&a.id))
            {
                self.overlay = Some(setup::Overlay::Alert(Box::new(a.clone())));
            }
        }
        self.alerts = open;
    }

    /// Starts the measurements the pages asked for that are due.
    fn probe(&mut self, ctx: &egui::Context) {
        if self.demo {
            return;
        }
        if let Some(lib) = self.free.due(std::time::Duration::from_secs(10)) {
            self.worker.spawn(ctx, move |tx| {
                let b = crate::core::platform::free_space(std::path::Path::new(&lib));
                tx.send(Msg::FreeSpace(lib, b));
            });
        }
        if self.cache.due(std::time::Duration::from_secs(30)).is_some() {
            let roots = self.cache_roots();
            self.worker.spawn(ctx, move |tx| {
                tx.send(Msg::CacheSize(crate::core::cache::size(&roots)));
            });
        }
        if self.revive.due(std::time::Duration::from_secs(5)).is_some() {
            self.worker.spawn(ctx, |tx| {
                tx.send(Msg::Revive(crate::core::revive::find_revive_dir()));
            });
        }
        if self.echoxr.due(std::time::Duration::from_secs(5)).is_some() {
            self.worker.spawn(ctx, |tx| {
                tx.send(Msg::EchoXr(crate::core::echoxr::is_fetched()));
            });
        }
        if let Some(key) = self.found.due(std::time::Duration::from_secs(30)) {
            let state = self.state.clone();
            self.worker.spawn(ctx, move |tx| {
                let found = crate::core::launcher::discover::find_installs(&state);
                tx.send(Msg::Found(key, found));
            });
        }
    }

    /// What PLAY acts on.
    fn target(&self) -> Target {
        let demo = self.demo;
        self.state
            .target(self.catalog.as_ref(), |v| demo || v.present())
    }

    /// Snapshot mode: puts the dashboard into `snap_variant`'s state.
    fn apply_snap_variant(&mut self, ctx: &egui::Context) {
        if self.applied_variant == Some(self.snap_variant) {
            return;
        }
        self.applied_variant = Some(self.snap_variant);
        // The uwu easter egg is on for its shots only (it's one switch for the process).
        crate::ui::uwu::set(self.snap_variant == Some(SnapVariant::Uwu));
        self.jobs.clear();
        self.overlay = None;
        self.notices.clear();
        self.dialogs = DialogHost::default();
        self.state.selected = Some("pc-latest".into());
        self.platform = Platform::Pc;
        // A connected headset with Echo VR on it, as in the design concept.
        self.quest_conn.status = Some(Status::Ready);
        self.quest_info = Some(QuestInfo {
            device: Some("Meta Quest 3 (2G0YC5ZF8R0123)".into()),
            installed: true,
            version_code: Some(4987566),
            evr: true,
            evr_version: Some("1.0.1".into()),
            wifi_ip: Some(std::net::Ipv4Addr::new(192, 168, 178, 45)),
            over_network: false,
            profiles: vec![
                quest::Profile {
                    id: 0,
                    name: "Player".into(),
                    echo: true,
                },
                quest::Profile {
                    id: 10,
                    name: "Second account".into(),
                    echo: false,
                },
            ],
            current_profile: Some(0),
        });
        self.update_note.clear();
        self.vrce = echovrce::Vrce::default();
        self.servers = servers::Servers::default();
        self.mods = mods::Mods::default();
        self.state.profile = demo_state().profile;
        self.state.launcher_channel = update_check::Channel::Main;
        self.snap_game = None;
        self.install_pick = None;
        self.snap_found.clear();
        self.snap_devices = None;
        self.quest_found.clear();
        self.quest_mdns.clear();
        self.state.versions = demo_state().versions;
        self.state.game_server = None;
        plugins::snap_game_server(
            self,
            match self.snap_variant {
                Some(SnapVariant::PluginGameServer) => Some(plugins::SnapServer::Filled),
                Some(SnapVariant::PluginGameServerAsk) => Some(plugins::SnapServer::Asking),
                Some(SnapVariant::PluginGameServerSet) => Some(plugins::SnapServer::Set),
                _ => None,
            },
        );
        plugins::snap_controllers(
            self,
            self.snap_variant == Some(SnapVariant::PluginControllers),
        );
        self.state.host_only = matches!(
            self.snap_variant,
            Some(SnapVariant::HostOnly | SnapVariant::HostOnlySettings)
        );
        self.state.rail_open = demo_state().rail_open;
        self.state.rail_order.clear();
        self.state.rail_unpinned.clear();
        let many = matches!(
            self.snap_variant,
            Some(
                SnapVariant::ManyPlugins
                    | SnapVariant::ManyPluginsOpen
                    | SnapVariant::ManyPluginsMenu
            )
        );
        plugins::snap_many(self, many);
        if matches!(
            self.snap_variant,
            Some(SnapVariant::ManyPluginsOpen | SnapVariant::ManyPluginsMenu)
        ) {
            self.state.rail_open = true;
        }
        if self.snap_variant == Some(SnapVariant::ManyPluginsMenu) {
            // Scrolled down a little, a tab's right-click menu up.
            self.plugins.rail_scroll = 60.0;
            if let Some(&i) = plugins::pinned(self).get(3) {
                self.plugins.rail_menu = Some(self.plugins.list[i as usize].page.id.clone());
                let id = crate::ui::widgets::menu_id(RAIL_TAB_MENU);
                ctx.data_mut(|d| d.insert_temp(id, true));
            }
        }
        if matches!(
            self.snap_variant,
            Some(SnapVariant::Fresh | SnapVariant::Installing | SnapVariant::Extracting)
        ) {
            self.state.versions.clear();
        }
        match self.snap_variant {
            Some(SnapVariant::Fresh) => self.state.selected = None,
            Some(v @ (SnapVariant::Installing | SnapVariant::Extracting)) => {
                self.state.selected = None;
                let (label, fraction) = if v == SnapVariant::Installing {
                    ("Downloading... 42.0%", Some(0.42))
                } else {
                    ("Extracting...", None)
                };
                self.jobs.insert(
                    "pc-latest".into(),
                    Job {
                        kind: JobKind::Install,
                        res: vec![Res::Version("pc-latest".into())],
                        cancellable: true,
                        title: "Installing Echo VR (PC, latest)".into(),
                        label: label.into(),
                        fraction,
                        cancel: Arc::new(AtomicBool::new(false)),
                    },
                );
            }
            Some(SnapVariant::Notice) => {
                self.notify("Echo VR 34.4 (PC) is installed. Have fun!");
            }
            Some(SnapVariant::DialogError) => self.dialogs.error(
                "Allow your PC on the Quest",
                crate::core::error::QUEST_UNAUTHORIZED,
                crate::core::error::HelpLink::UsbDebugging,
            ),
            Some(SnapVariant::DialogInstallError) => self.dialogs.error(
                "Couldn't install",
                "Couldn't create the folder C:/EchoVR/versions/pc-34.4: Access is denied. (os error 5)\n\nPick another library in Settings, or check the folder's permissions.",
                Default::default(),
            ),
            Some(SnapVariant::DialogConfirm) => self.dialogs.confirm_danger(
                "snap",
                "Remove",
                "Delete Echo VR (PC, latest)?\n\nThis removes C:/EchoVR/versions/pc-latest from disk.",
                "Delete",
            ),
            Some(SnapVariant::MenuOpen) => {
                let id = crate::ui::widgets::menu_id("menu-pc-latest");
                ctx.data_mut(|d| d.insert_temp(id, true));
            }
            Some(SnapVariant::DeleteCache) => settings::ask_delete_cache(self),
            Some(SnapVariant::UploadLogs) => settings::ask_upload(self),
            Some(SnapVariant::RailOpen) => self.state.rail_open = true,
            Some(SnapVariant::UpdatesFound) => {
                use crate::core::updates::Finding;
                self.updates.findings = vec![
                    Finding::Game {
                        id: "pc-latest".into(),
                        name: "Echo VR (PC, latest)".into(),
                        hash: "ab".into(),
                    },
                    Finding::Plugin {
                        version_id: "pc-latest".into(),
                        version_name: "Echo VR (PC, latest)".into(),
                        file: "CombatStats.dll".into(),
                        name: "Combat Stats".into(),
                        to: "0.3.1".into(),
                    },
                ];
                self.launcher_update = LauncherUpdate::Available(update_check::Release {
                    version: "0.11.0".into(),
                    url: concat!(env!("CARGO_PKG_REPOSITORY"), "/releases").into(),
                    back: false,
                });
                self.state.rail_open = true;
            }
            Some(SnapVariant::Uninstall) => settings::ask_uninstall(self),
            Some(SnapVariant::ModsLocked) => {}
            Some(SnapVariant::Credits) => {
                self.overlay = Some(setup::Overlay::Credits { scroll: 0.0 })
            }
            Some(SnapVariant::GoBack) => {
                use crate::core::launcher::goback::{Affected, Part, WayBack};
                let game = WayBack {
                    part: Part::Game {
                        version: "pc-latest".into(),
                    },
                    name: "Game update (Echo VR)".into(),
                    now: "2026-10-19".into(),
                    before: "2026-10-12".into(),
                    at: Some("2026-10-19T08:00:00Z".into()),
                    server: false,
                    size: None,
                };
                self.goback.ways = vec![
                    WayBack {
                        part: Part::Launcher,
                        name: "Echo VR Launcher".into(),
                        now: "0.11.18".into(),
                        before: "0.11.17".into(),
                        at: None,
                        server: true,
                        size: None,
                    },
                    game.clone(),
                    WayBack {
                        part: Part::Plugin {
                            id: "game-server".into(),
                        },
                        name: "Game server".into(),
                        now: "0.3.0".into(),
                        before: "0.2.0".into(),
                        at: None,
                        server: true,
                        size: Some(2202),
                    },
                ];
                self.goback.pulled = vec![Affected {
                    way: game,
                    note: "Echo VR closes at the loading screen on some PCs.".into(),
                    auto: false,
                }];
                self.goback.told = self
                    .goback
                    .pulled
                    .iter()
                    .map(|a| format!("{}={}", a.way.part.key(), a.way.now))
                    .collect();
                self.state
                    .holds
                    .insert("mod:pc-latest:nvrgpurating.dll".into(), "1.1.0".into());
                self.overlay = Some(setup::Overlay::GoBack { scroll: 0.0 })
            }
            Some(SnapVariant::AdvancedSettings) => {
                self.state.launcher_channel = update_check::Channel::Beta;
                self.launcher_update = LauncherUpdate::Available(update_check::Release {
                    version: "0.11.10-beta.1".into(),
                    url: concat!(env!("CARGO_PKG_REPOSITORY"), "/releases").into(),
                    back: false,
                });
                self.overlay = Some(setup::Overlay::Advanced);
            }
            Some(SnapVariant::BetaChannel) => {
                self.state.launcher_channel = update_check::Channel::Beta;
                self.launcher_update = LauncherUpdate::Latest;
            }
            Some(SnapVariant::LogsSent) => settings::logs_sent(self, ctx, "K7Q4MZ2A", (8, 8), None),
            Some(
                v @ (SnapVariant::InstallAsk
                | SnapVariant::InstallAskFound
                | SnapVariant::InstallAskChoose),
            ) => {
                let entry = self
                    .catalog
                    .as_ref()
                    .and_then(|c| c.versions.iter().find(|e| e.id == "pc-latest").cloned());
                // Nothing installed by the launcher yet; (found) the Meta app's copy.
                if matches!(v, SnapVariant::InstallAskFound | SnapVariant::InstallAskChoose) {
                    self.state.versions.clear();
                }
                if v == SnapVariant::InstallAskFound {
                    self.snap_found = vec!["C:/Program Files/Oculus/Software/Software".into()];
                }
                if let Some(e) = entry {
                    setup::ask_install(self, e);
                }
            }
            Some(SnapVariant::QuestSide) => self.platform = Platform::Quest,
            Some(SnapVariant::QuestRunning) => {
                self.platform = Platform::Quest;
                self.snap_game = Some(SnapGame::QuestRunning);
            }
            Some(SnapVariant::Launching) => self.snap_game = Some(SnapGame::Launching),
            Some(SnapVariant::Running) => self.snap_game = Some(SnapGame::Elsewhere),
            Some(SnapVariant::OtherBuildRunning) => self.snap_game = Some(SnapGame::OtherBuild),
            Some(SnapVariant::RunningOurs) => self.snap_game = Some(SnapGame::Ours),
            Some(SnapVariant::ServerHere) => self.snap_game = Some(SnapGame::Server),
            Some(SnapVariant::VersionMenu) => {
                let id = crate::ui::widgets::menu_id(play::VERSION_MENU);
                ctx.data_mut(|d| d.insert_temp(id, true));
            }
            Some(v @ (SnapVariant::SettingsPackServer | SnapVariant::PackServerCard)) => {
                let server = crate::core::launcher::store::PackServer {
                    address: "192.168.178.126:7350".into(),
                    server_key: "defaultkey".into(),
                    discord_id: "900000000000000001".into(),
                    password: "test".into(),
                };
                self.state
                    .pack_servers
                    .insert("echocombat".into(), server.clone());
                if v == SnapVariant::PackServerCard {
                    self.overlay = Some(setup::Overlay::PackServer {
                        pack: "echocombat".into(),
                        name: "EchoCombat".into(),
                        server,
                    });
                }
            }
            Some(
                v @ (SnapVariant::InstallingAnother
                | SnapVariant::InstallingAnotherMenu
                | SnapVariant::ModsInstalling),
            ) => {
                self.jobs.insert(
                    "pc-34.4".into(),
                    Job {
                        kind: JobKind::Install,
                        res: vec![Res::Version("pc-34.4".into())],
                        cancellable: true,
                        title: "Installing Echo VR 34.4 (PC)".into(),
                        label: "Downloading... 42.0%".into(),
                        fraction: Some(0.42),
                        cancel: Arc::new(AtomicBool::new(false)),
                    },
                );
                match v {
                    SnapVariant::InstallingAnotherMenu => {
                        let id = crate::ui::widgets::menu_id(play::VERSION_MENU);
                        ctx.data_mut(|d| d.insert_temp(id, true));
                    }
                    SnapVariant::ModsInstalling => self.state.selected = Some("pc-34.4".into()),
                    _ => {}
                }
            }
            Some(SnapVariant::SettingsSteamVr) => self.state.profile.runtime = Runtime::Revive,
            Some(SnapVariant::SettingsVirtualDesktop) => {
                self.state.profile.runtime = Runtime::VirtualDesktop;
                self.state.profile.vd_via = crate::core::launcher::store::VdVia::SteamVr;
            }
            Some(SnapVariant::DialogVdSwitch) => play::ask_vd_switch(self),
            Some(SnapVariant::NoticeAction) => {
                self.notify_with(
                    "NvrGpuRating is updated to 1.1.0",
                    "Undo",
                    notices::Action::UndoCard,
                );
                self.notify("Invited Mia");
            }
            Some(SnapVariant::NoticeError) => {
                self.notify_error("Couldn't invite Mia: EchoVRCE didn't answer. Try again in a moment")
            }
            Some(SnapVariant::DialogChannel) => {
                self.overlay = Some(setup::Overlay::Advanced);
                settings::ask_channel(self, update_check::Channel::Beta);
            }
            Some(SnapVariant::DialogLoaderBlocked) => {
                let id = self.state.versions.first().map(|v| v.id.clone()).unwrap_or_default();
                play::ask_loader_blocked(
                    self,
                    &id,
                    "BugSplat64.dll, Echo VR's mod loader (EchoLoader 2), was removed right after it was put in place.",
                );
            }
            Some(SnapVariant::SettingsEchoXr) => {
                self.state.profile.runtime = Runtime::Revive;
                self.state.profile.steamvr_via = SteamVrVia::EchoXr;
            }
            Some(SnapVariant::SettingsLinks) => {
                self.link_handler = Some(links::Handler::Other("Spark".into()))
            }
            Some(SnapVariant::VrceSignedIn) => self.vrce.demo(),
            Some(SnapVariant::VrceDown) => self.vrce.demo_down(true),
            Some(SnapVariant::VrceSignInFailed) => self.vrce.demo_down(false),
            Some(SnapVariant::LoginCode) => {
                self.overlay = Some(setup::Overlay::LoginNotice(
                    crate::core::launcher::login_watch::LoginNotice {
                        code: Some("58".into()),
                        message: "Please authorize this new location.\nCheck your Discord DMs from @EchoVRCE.\nSelect code >>> 58 <<<".into(),
                    },
                ))
            }
            Some(SnapVariant::LoginMessage) => {
                self.overlay = Some(setup::Overlay::LoginNotice(
                    crate::core::launcher::login_watch::LoginNotice {
                        code: None,
                        message: "Your account is suspended until 2026-10-11.\nReason: unsportsmanlike conduct.".into(),
                    },
                ))
            }
            Some(
                v @ (SnapVariant::ServersLive
                | SnapVariant::ServersHistory
                | SnapVariant::ServersStart
                | SnapVariant::ServersInvites
                | SnapVariant::PlayFriends
                | SnapVariant::FriendsPage
                | SnapVariant::ServersShare),
            ) => {
                self.vrce.demo();
                let tab = if v == SnapVariant::ServersHistory {
                    servers::Tab::History
                } else {
                    servers::Tab::Live
                };
                self.servers.demo(tab);
                if v == SnapVariant::ServersStart {
                    self.overlay = Some(setup::Overlay::StartServer {
                        mode: 2,
                        region: Some("eu-west".into()),
                        guild: None,
                        level: 1,
                    });
                }
                if matches!(
                    v,
                    SnapVariant::ServersInvites | SnapVariant::PlayFriends | SnapVariant::FriendsPage
                ) {
                    self.servers.demo_social(true);
                }
                if v == SnapVariant::FriendsPage {
                    self.servers.demo_search();
                }
                if v == SnapVariant::ServersShare {
                    let id = self.servers.demo_social(false);
                    self.overlay = Some(setup::Overlay::ShareMatch {
                        match_id: id,
                        started: true,
                    });
                }
            }
            Some(SnapVariant::VrceSigning) => self.vrce.demo_code(),
            Some(SnapVariant::VrcePassword) => {
                self.overlay = Some(setup::Overlay::VrcePassword {
                    id: "100000000000000001".into(),
                    password: "made-up".into(),
                })
            }
            Some(SnapVariant::VrceSigningHere) => self.vrce.demo_here(),
            Some(SnapVariant::EventSelected) => {
                self.state.versions.push(InstalledVersion {
                    id: "pc-halloween-2018".into(),
                    name: "Halloween 2018".into(),
                    root: "C:/EchoVR/versions/pc-halloween-2018".into(),
                    catalog_id: Some("pc-halloween-2018".into()),
                    publisher_lock: Some("rad15_halloween".into()),
                    ..Default::default()
                });
                self.state.selected = Some("pc-halloween-2018".into());
                self.state.relay_account = Some(crate::core::launcher::store::RelayAccount {
                    name: "Pebbles".into(),
                    password: "secret".into(),
                });
            }
            Some(SnapVariant::InstallAskEvent) => {
                let entry = self.catalog.as_ref().and_then(|c| {
                    c.versions
                        .iter()
                        .find(|e| e.id == "pc-summer-2019")
                        .cloned()
                });
                if let Some(e) = entry {
                    self.install_pick = Some(e.id.clone());
                    setup::ask_install(self, e);
                }
            }
            Some(SnapVariant::RelayAccount) => {
                self.state.relay_account = None;
                self.overlay = Some(setup::Overlay::RelayAccount {
                    name: "Pebbles".into(),
                    password: "hunter22".into(),
                    play: true,
                });
            }
            Some(SnapVariant::JoinLobby) => {
                self.overlay = Some(setup::Overlay::JoinLobby {
                    input: "spark://c/0F5C1A2B-3C4D-5E6F-7A8B-9C0D1E2F3A4B".into(),
                })
            }
            Some(SnapVariant::Placeholder) => {
                self.install_pick = Some("pc-halloween-2017".into())
            }
            // The Mods page makes its own made-up state (`mods::show`).
            Some(
                SnapVariant::ModsNoLoader | SnapVariant::ModsOptions | SnapVariant::ModsLongText,
            ) => {}
            // Set above, for every page.
            Some(SnapVariant::Uwu) => {}
            Some(SnapVariant::ModsHands | SnapVariant::ModsSettings | SnapVariant::ModsSettingsAll) => {
                self.state.echoxr_hands = true;
            }
            Some(SnapVariant::QuestHeadsets) => {
                use crate::core::launcher::quest_net::{Found, Mdns};
                self.platform = Platform::Quest;
                self.snap_devices = Some(crate::core::adb::devices::parse(
                    "List of devices attached\n\
                     2G0YC5ZF8R0123 device usb:1-1 product:eureka model:Quest_3 device:eureka transport_id:1\n\
                     1WMHH8123A0456 unauthorized usb:1-2 transport_id:2\n",
                ));
                let ip = |n| std::net::Ipv4Addr::new(192, 168, 178, n);
                self.quest_found = vec![
                    Found {
                        ip: ip(45),
                        api: false,
                        adb: true,
                    },
                    Found {
                        ip: ip(61),
                        api: true,
                        adb: true,
                    },
                    Found {
                        ip: ip(77),
                        api: false,
                        adb: true,
                    },
                ];
                self.quest_mdns = vec![Mdns {
                    name: "adb-340YC10G9X0789-AbCdEf".into(),
                    addr: std::net::SocketAddrV4::new(ip(90), 37199),
                }];
            }
            Some(v @ (SnapVariant::QuestOld | SnapVariant::QuestAsk)) => {
                self.platform = Platform::Quest;
                if let Some(i) = &mut self.quest_info {
                    (i.evr, i.evr_version) = (false, None);
                }
                if v == SnapVariant::QuestAsk {
                    self.overlay = Some(setup::Overlay::QuestInstall);
                }
            }
            Some(SnapVariant::QuestInstalling) => {
                self.platform = Platform::Quest;
                self.jobs.insert(
                    setup::QUEST_JOB.into(),
                    Job {
                        kind: JobKind::QuestInstall,
                        res: vec![Res::Quest],
                        cancellable: true,
                        title: "Installing Echo VR on your Quest".into(),
                        label: "Signing Echo VR for your Quest...".into(),
                        fraction: None,
                        cancel: Arc::new(AtomicBool::new(false)),
                    },
                );
            }
            Some(SnapVariant::QuestFresh) => {
                self.platform = Platform::Quest;
                if let Some(i) = &mut self.quest_info {
                    (i.installed, i.version_code) = (false, None);
                    // Another build in the second profile only.
                    i.profiles.iter_mut().for_each(|p| p.echo = !p.is_main());
                }
            }
            // Set up with the plugin list demo above.
            Some(
                SnapVariant::PluginGameServer
                | SnapVariant::PluginGameServerAsk
                | SnapVariant::PluginGameServerSet
                | SnapVariant::PluginControllers
                | SnapVariant::HostOnly
                | SnapVariant::HostOnlySettings
                | SnapVariant::ManyPlugins
                | SnapVariant::ManyPluginsOpen
                | SnapVariant::ManyPluginsMenu,
            ) => {}
            // The concept's orange "!" on CHECK FOR UPDATES.
            None => {
                self.update_note
                    .insert("pc-latest".into(), "Last update failed".into());
            }
        }
    }

    fn refresh_catalog(&mut self, ctx: &egui::Context) {
        self.catalog_loading = true;
        self.worker
            .spawn(ctx, |tx| tx.send(Msg::Catalog(Catalog::load())));
    }

    /// Fetches RIGHT NOW's numbers every minute and the news every ten, plus any image they
    /// refer to that isn't loaded yet. Snapshots use made-up data.
    fn poll_feed(&mut self, ctx: &egui::Context) {
        if self.demo && !self.feed_live {
            if self.feed.status.is_none() {
                self.feed.status = Some(feed::mock_servers());
                self.feed.news = Some(feed::mock_news());
            }
            return;
        }
        let due = |at: Option<std::time::Instant>, every| at.is_none_or(|t| t.elapsed() >= every);
        if !self.feed.status_loading && due(self.feed.status_at, Feed::STATUS_EVERY) {
            self.feed.status_loading = true;
            self.feed.status_at = Some(std::time::Instant::now());
            self.worker.spawn(ctx, |tx| {
                let s = feed::fetch_servers()
                    .inspect_err(|e| tracing::warn!("status feed unavailable: {e:#}"))
                    .ok();
                tx.send(Msg::FeedStatus(s));
            });
        }
        if !self.feed.news_loading && due(self.feed.news_at, Feed::NEWS_EVERY) {
            self.feed.news_loading = true;
            self.feed.news_at = Some(std::time::Instant::now());
            self.worker.spawn(ctx, |tx| {
                let n = feed::fetch_news()
                    .inspect_err(|e| tracing::warn!("community news unavailable: {e:#}"))
                    .ok();
                tx.send(Msg::FeedNews(n));
            });
        }
        let wanted = self.feed.wanted();
        self.feed
            .textures
            .retain(|key, _| wanted.iter().any(|i| i.key == *key));
        for image in wanted {
            let key = image.key.clone();
            if self.feed.textures.contains_key(&key) || self.feed.images_pending.contains(&key) {
                continue;
            }
            self.feed.images_pending.insert(key.clone());
            self.worker.spawn(ctx, move |tx| {
                // The key never names a dev code.
                let img = feed::fetch_image(&image)
                    .inspect_err(|e| tracing::warn!("feed image {key}: {e:#}"))
                    .ok();
                tx.send(Msg::FeedImage(key, img));
            });
        }
        ctx.request_repaint_after(std::time::Duration::from_secs(10));
    }

    /// Snapshots: the live feed has fully arrived (or failed for good).
    #[cfg(test)]
    pub fn feed_settled(&self) -> bool {
        self.feed.ready() || self.feed.status_failed || self.feed.news_failed
    }

    /// Snapshots: every plugin's code that runs drew its first page (or stopped).
    #[cfg(test)]
    pub fn plugins_settled(&self) -> bool {
        self.plugins.code.values().all(plugin_ui::CodeView::settled)
    }

    /// Echo VR's clients on this PC (servers don't count).
    fn game(&self) -> GameState {
        self.local().state
    }

    /// Echo on this PC: the clients' state, the launcher's own game, servers.
    fn local(&self) -> Local {
        let ours = || self.state.selected.clone();
        match self.snap_game {
            Some(SnapGame::Ours) => Local {
                state: GameState::Running,
                ours: ours(),
                ..Local::default()
            },
            Some(SnapGame::Elsewhere) => Local {
                state: GameState::Running,
                others: 1,
                clients: vec![None],
                ..Local::default()
            },
            Some(SnapGame::OtherBuild) => Local {
                state: GameState::Running,
                others: 1,
                clients: vec![Some(
                    "C:/Program Files/Oculus/Software/Software/ready-at-dawn-echo-arena/bin/win10/echovr.exe"
                        .into(),
                )],
                ..Local::default()
            },
            Some(SnapGame::Server) => Local {
                servers: vec![Some(
                    "D:/EchoServer/ready-at-dawn-echo-arena/bin/win10/echovr.exe".into(),
                )],
                ..Local::default()
            },
            Some(SnapGame::Launching | SnapGame::QuestRunning) => Local::default(),
            None => self
                .monitor
                .as_ref()
                .map(Monitor::local)
                .unwrap_or_default(),
        }
    }

    /// The launcher started the game that runs (or is starting).
    /// Has the keeper make a version's folder ready when its choices changed: not while
    /// its game (or a server from it) runs, a job has its folder or the mods, or a start is
    /// on its way.
    fn keep_ready(&mut self, ctx: &egui::Context) {
        if self.demo {
            return;
        }
        let local = self.local();
        let starting = self.launched.is_some();
        let skip: Vec<String> = self
            .state
            .versions
            .iter()
            .filter(|v| {
                starting
                    || local.runs(&v.id, &v.root)
                    || local.server_in(&v.root)
                    || self
                        .busy_with(&[Res::Version(v.id.clone()), Res::Mods])
                        .is_some()
            })
            .map(|v| v.id.clone())
            .collect();
        self.ready.tick(ctx, &self.state, |v| skip.contains(&v.id));
    }

    fn ours(&self) -> bool {
        self.child.is_some()
            || self.launched.is_some()
            || self.local().ours.is_some()
            || matches!(self.snap_game, Some(SnapGame::Launching))
    }

    /// The content packs installed in each live version (version id, pack), read again
    /// every few seconds (small files, while a page shows them).
    fn packs(&mut self) -> Vec<(String, crate::core::launcher::packs::PackRecord)> {
        if self.demo {
            let shown = matches!(
                self.snap_variant,
                Some(SnapVariant::SettingsPackServer | SnapVariant::PackServerCard)
            );
            if !shown {
                return Vec::new();
            }
            let pack = crate::core::launcher::packs::PackRecord {
                id: "echocombat".into(),
                name: "EchoCombat".into(),
                enabled: true,
                ..Default::default()
            };
            return vec![("pc-latest".to_string(), pack)];
        }
        let fresh = self
            .packs_seen
            .as_ref()
            .is_some_and(|(at, _)| at.elapsed() < std::time::Duration::from_secs(5));
        if !fresh {
            let seen = self
                .state
                .versions
                .iter()
                .filter(|v| v.publisher_lock.is_none() && (self.demo || v.present()))
                .flat_map(|v| {
                    crate::core::launcher::mods::installed_packs(v)
                        .into_iter()
                        .map(|p| (v.id.clone(), p))
                })
                .collect();
            self.packs_seen = Some((std::time::Instant::now(), seen));
        }
        self.packs_seen
            .as_ref()
            .map(|(_, p)| p.clone())
            .unwrap_or_default()
    }

    /// Where a start of the live version `id` plays when that isn't EchoVRCE: a pack that
    /// is on there with a server of its own ("EchoCombat on 192.168.1.5:7350"), else the
    /// server a launcher plugin set ("Server: EchoCombat test").
    fn server_for(&mut self, id: &str) -> Option<String> {
        let packs = self.packs();
        let pack = packs
            .iter()
            .filter(|(v, p)| v == id && p.enabled)
            .find_map(|(_, p)| {
                let s = self.state.pack_servers.get(&p.id)?;
                let address = s.address.trim();
                (!address.is_empty()).then(|| format!("{} on {address}", p.name))
            });
        pack.or_else(|| {
            let g = self.state.game_server.as_ref()?;
            let address = g.server.address.trim();
            let name = g.name.trim();
            let label = if name.is_empty() { address } else { name };
            let relay = g.kind == crate::core::launcher::store::ServerKind::EchoRelay;
            (!address.is_empty()).then(|| {
                if relay {
                    format!("Server: {label} (EchoRelay)")
                } else {
                    format!("Server: {label}")
                }
            })
        })
    }

    /// The installed version that runs, when the launcher can tell: the one it started,
    /// else one a client started elsewhere runs from.
    fn running_version(&self) -> Option<&InstalledVersion> {
        let local = self.local();
        if let Some(id) = &local.ours {
            return self.state.version(id);
        }
        let exes: Vec<&std::path::Path> = local
            .clients
            .iter()
            .flatten()
            .map(|p| p.as_path())
            .collect();
        self.state.versions.iter().find(|v| {
            exes.iter()
                .any(|e| crate::core::launcher::game::in_folder(e, &v.root))
        })
    }

    /// Why version `v`'s files can't be changed now (`None`: they can): Echo VR runs from
    /// it (another build running doesn't hold them), or a server runs from its folder.
    fn files_in_use(&self, v: &InstalledVersion) -> Option<&'static str> {
        let local = self.local();
        if local.runs(&v.id, &v.root) {
            Some("Close Echo VR first: it holds the game's files")
        } else if local.server_in(&v.root) {
            Some("An Echo VR server runs from this folder and holds its files: stop it first")
        } else {
            None
        }
    }

    fn check_quest(&mut self, ctx: &egui::Context, interactive: bool) {
        self.quest_info = None;
        self.quest_conn.network = self.quest_ip().filter(|_| self.state.quest_adb_network);
        self.quest_conn.check(ctx, interactive);
    }

    fn poll(&mut self, ctx: &egui::Context) {
        // Linux: Steam's start (`--play`) failed: what it found, once.
        let due = self
            .linux_outcome_at
            .is_none_or(|t| t.elapsed() >= std::time::Duration::from_secs(2));
        if cfg!(target_os = "linux") && !self.demo && due {
            self.linux_outcome_at = Some(std::time::Instant::now());
            if let Some(o) = crate::core::linux::take_outcome() {
                self.dialogs.error(&o.title, &o.message, Default::default());
            }
        }
        // Forget our child once it exited, and the game we started once it has ended
        // (or never showed up).
        if let Some(c) = self.child.as_mut() {
            match c.try_wait() {
                Ok(None) => {}
                Ok(Some(status)) => {
                    let code = status.code();
                    if let Some(c) = code {
                        tracing::info!("the start PLAY made ended with code {:#x}", c as u32);
                    }
                    // Windows' loader turned the game down (EchoXR passes the game's code
                    // on). Not for Virtual Desktop's streamer, which only hands the game on.
                    let vd_streamer = self.state.profile.runtime == Runtime::VirtualDesktop
                        && !self.state.profile.through_echoxr();
                    let loader = code
                        .and_then(crate::core::launcher::game::loader_failure)
                        .filter(|_| !vd_streamer);
                    // EchoXR.exe ended before the game showed up: it says why (later on,
                    // its exit code is Echo's own).
                    let starting = self.launched.is_some_and(|l| !l.seen);
                    let why = code
                        .and_then(|c| crate::core::echoxr::exit_message_for(c, &self.state.profile))
                        .filter(|_| self.child_echoxr && starting);
                    self.child = None;
                    if let (Some(l), Target::Installed(v)) = (loader, self.target()) {
                        self.launched = None;
                        let c = code.unwrap_or_default() as u32;
                        play::ask_loader_blocked(
                            self,
                            &v.id,
                            &format!("Echo VR didn't start: {l} (code {c:#x}), as a rule BugSplat64.dll, its mod loader (EchoLoader 2)."),
                        );
                    } else if let Some(why) = why {
                        self.launched = None;
                        self.dialogs.error(
                            "Echo VR didn't start through EchoXR",
                            why,
                            Default::default(),
                        );
                    }
                }
                Err(_) => self.child = None,
            }
        }
        let ours = self.local().ours.is_some();
        if let Some(l) = self.launched.as_mut() {
            if ours {
                l.seen = true;
            } else if self.launch_cancel.is_some() {
                // Still handing the start to Steam: the wait begins once Steam has it.
            } else if l.seen || l.at.elapsed() > game::LAUNCH_WAIT {
                self.launched = None;
            }
        }
        self.check_existing_soon(ctx);
        self.check_pack_data_soon(ctx);
        // A start's preparation kept the player's own config as .old: said once.
        for n in crate::core::launcher::mods::take_notices() {
            self.notify(&n);
        }
        for m in self.worker.drain() {
            match m {
                Msg::Catalog(c) => {
                    self.catalog = Some(c);
                    self.catalog_loading = false;
                }
                Msg::JobStep(id, step) => {
                    if let Some(j) = self.jobs.get_mut(&id) {
                        match step {
                            Step::Status(s) => {
                                // The downloader reports progress as "12.34%" status lines too.
                                j.fraction = s
                                    .strip_suffix('%')
                                    .and_then(|p| p.parse::<f32>().ok())
                                    .map(|p| p / 100.0);
                                j.label = s;
                            }
                            Step::Percent(p) => {
                                j.fraction = Some(p as f32 / 100.0);
                                let verb = match j.kind {
                                    JobKind::Verify => "Checking files",
                                    _ => "Downloading",
                                };
                                j.label = format!("{verb}... {p:.1}%");
                            }
                            Step::Checking(p) => {
                                j.fraction = Some(p as f32 / 100.0);
                                j.label = format!("Checking game files... {p:.0}%");
                            }
                        }
                    }
                }
                Msg::JobDone(id, r) => {
                    let job = self.jobs.remove(&id);
                    let kind = job.as_ref().map(|j| j.kind);
                    self.job_done(ctx, &id, kind, job.map(|j| j.title), r);
                }
                Msg::QuestInfo(r) => {
                    self.quest_busy = false;
                    match r {
                        Ok(i) => {
                            // Over USB: learn where it is on the network, and set up ADB
                            // there when asked to.
                            if let (Some(ip), false) = (i.wifi_ip, i.over_network) {
                                if self.quest_ip() != Some(ip) {
                                    self.set_quest_ip(Some(ip));
                                }
                                if self.state.quest_adb_network && !self.quest_net_tried {
                                    self.enable_quest_network(ctx, ip);
                                }
                            }
                            self.quest_info = Some(i)
                        }
                        Err(e) => {
                            self.quest_info = None;
                            self.dialogs.error_ui(&e);
                        }
                    }
                }
                Msg::QuestConnected(r) => {
                    self.quest_busy = false;
                    match r {
                        Ok(serial) => {
                            crate::core::adb::set_preferred(&serial);
                            if let Ok(a) = serial.parse::<std::net::SocketAddrV4>() {
                                self.set_quest_ip(Some(*a.ip()));
                            }
                            self.check_quest(ctx, true);
                        }
                        Err(e) => self.dialogs.error_ui(&e),
                    }
                }
                Msg::QuestAction(r) => {
                    self.quest_busy = false;
                    if let Err(e) = r {
                        self.dialogs.error_ui(&e);
                    }
                }
                Msg::Consent(tx) => {
                    self.consent = Some(tx);
                    self.dialogs.confirm(
                        setup::CONSENT_KEY,
                        "Administrator rights required",
                        "This step needs administrator rights.\n\nStart the privileged helper now? Windows will ask you to confirm.",
                        crate::ui::dialogs::Icon::Question,
                    );
                }
                Msg::LinkHandler(h, err) => {
                    self.link_handler = Some(h);
                    if let Some(e) = err {
                        self.notify(&format!("Couldn't take over spark:// links: {e}"));
                    }
                }
                Msg::CacheDeleted(failed) => {
                    self.deleting_cache = false;
                    self.cache = Probe::default();
                    if failed.is_empty() {
                        self.notify("The cached files are deleted");
                    } else {
                        let mut msg = String::from(
                            "The other cached files are deleted. These could not be deleted (in use or no permission):\n",
                        );
                        for f in failed.iter().take(6) {
                            msg.push_str(&format!("\n{}", f.display()));
                        }
                        self.dialogs
                            .error("Some files are still there", &msg, Default::default());
                    }
                }
                Msg::FeedStatus(s) => {
                    self.feed.status_loading = false;
                    self.feed.status_failed = s.is_none() && self.feed.status.is_none();
                    if s.is_some() {
                        self.feed.status = s;
                        self.feed.images_pending.clear();
                    }
                }
                Msg::FeedNews(n) => {
                    self.feed.news_loading = false;
                    self.feed.news_failed = n.is_none() && self.feed.news.is_none();
                    if n.is_some() {
                        self.feed.news = n;
                        self.feed.images_pending.clear();
                    }
                }
                Msg::FreeSpace(lib, b) => self.free.done(lib, b),
                Msg::CacheSize(b) => self.cache.done((), b),
                Msg::QuestScanProgress(p) => {
                    if self.quest_scan.is_some() {
                        self.quest_scan = Some(p);
                    }
                }
                Msg::QuestScanDone(found, mdns, quiet) => {
                    self.quest_scan = None;
                    (self.quest_found, self.quest_mdns) = (found, mdns);
                    // Only the network's finds: adb's own are listed anyway.
                    let net: Vec<_> = self
                        .quest_list()
                        .0
                        .into_iter()
                        .filter(|f| f.serial.is_none())
                        .collect();
                    match &net[..] {
                        [] if quiet => {}
                        [f] => {
                            if let Some(ip) =
                                f.ip.filter(|_| f.quest_like || self.quest_ip().is_none())
                            {
                                self.set_quest_ip(Some(ip));
                            }
                            let what = if f.api { "Echo VR's API" } else { "ADB" };
                            if !quiet {
                                self.notify(&format!("Found a headset at {} ({what})", f.label));
                            }
                        }
                        [_, ..] => {
                            if !quiet {
                                self.notify(&format!(
                                    "Found {} devices on your network: pick yours under Headsets",
                                    net.len()
                                ));
                            }
                        }
                        [] => self.dialogs.info(
                            "No Quest found",
                            "Nothing on your network answered as a Quest.\n\n\
                             The scan finds it while Echo VR runs with API access on, or \
                             once ADB over the network is on. You can also type its address, \
                             or plug it in by USB once so the launcher can read it.",
                        ),
                    }
                }
                Msg::QuestLogsForUpload(r) => {
                    self.quest_busy = false;
                    if let Err(e) = r {
                        // The upload goes on with the logs saved before, if any.
                        tracing::warn!("logs: the Quest's logs weren't saved: {}", e.message);
                    }
                    self.upload_quest = settings::QuestLogsFirst::Saved;
                    settings::ask_upload(self);
                }
                Msg::QuestLogs(r) => {
                    self.quest_busy = false;
                    match r {
                        Ok(dir) => {
                            self.notify("Saved your Quest's logs");
                            if let Err(e) = crate::core::platform::open_folder(&dir) {
                                tracing::warn!("opening {}: {e:#}", dir.display());
                            }
                        }
                        Err(e) => self.dialogs.error_ui(&e),
                    }
                }
                Msg::LaunchNote(n) => self.launch_note = Some(n),
                Msg::LinuxStarted {
                    result,
                    version,
                    bin,
                    root,
                } => {
                    self.launch_cancel = None;
                    self.launch_note = None;
                    match result {
                        Ok(true) => {
                            if let Some(m) = &self.monitor {
                                m.launched(None, &version, &bin);
                            }
                            // The wait for the game starts now that Steam has the link.
                            self.launched = Some(Launched::now());
                            self.login_watch =
                                Some(play::LoginWatching::new(&root, &self.state.profile));
                        }
                        Ok(false) => self.launched = None,
                        Err(e) => {
                            self.launched = None;
                            self.dialogs
                                .error("Couldn't start Echo VR", &e, Default::default());
                        }
                    }
                }
                Msg::SlotGone(id, lead) => play::ask_loader_blocked(self, &id, &lead),
                Msg::PackDataChanged(id, pack) => {
                    if self.pack_asked.insert(id.clone()) {
                        play::ask_pack_repair(self, &id, &pack, false);
                    }
                }
                // Never repaired unasked: a folder added as it is may hold the player's own
                // changes to game files (mods that patch scripts or data), which a repair
                // puts back to stock.
                Msg::ExistingIsLive(id) => {
                    // Linked to the live build without a question, and never repaired on
                    // its own: a found copy is often modded on purpose (REPAIR is there).
                    if let Some(e) = self.live_entry() {
                        versions::check_existing(self, ctx, e, &id);
                    }
                    if false {
                        let root = self
                            .state
                            .versions
                            .iter()
                            .find(|v| v.id == id)
                            .map(|v| v.root.clone())
                            .unwrap_or_default();
                        self.existing_asking = Some(id);
                        self.dialogs.options(
                            EXISTING_KEY,
                            "Check this install's game files?",
                            &format!(
                                "{root} is the live build. The launcher can check its game files and put back any that differ from the build, then give it the community update.\n\nFiles you changed on purpose (mods that patch scripts or game data) go back to stock. Leave it as it is to keep them."
                            ),
                            crate::ui::dialogs::Icon::Warning,
                            &["Check and repair", "Leave it as it is"],
                        );
                    }
                }
                Msg::LogsUploaded(r, reported) => {
                    self.uploading_logs = false;
                    match r {
                        Ok((code, sent, found)) => {
                            tracing::info!("logs: uploaded {sent} of {found}");
                            settings::logs_sent(
                                self,
                                ctx,
                                &code,
                                (sent, found),
                                reported.as_deref(),
                            )
                        }
                        Err(why) => {
                            tracing::warn!("logs: upload failed: {why}");
                            self.dialogs.error(
                                "Couldn't upload your logs",
                                &why,
                                Default::default(),
                            )
                        }
                    }
                }
                Msg::QuestNetwork(r) => match r {
                    Ok(()) => self.notify("ADB over the network is on: you can unplug your Quest"),
                    Err(e) => self.dialogs.error_ui(&e),
                },
                // A channel picked since then gets its own answer.
                Msg::LauncherUpdate(channel, _) if channel != self.state.launcher_channel => {}
                Msg::LauncherUpdate(_, r) => {
                    let held = |v: &str| {
                        crate::core::launcher::goback::held(
                            &self.state.holds,
                            &crate::core::launcher::goback::Part::Launcher,
                            v,
                        )
                    };
                    self.launcher_update = match r {
                        // The one gone back from: not offered.
                        Ok(Some(release)) if !release.back && held(&release.version) => {
                            LauncherUpdate::Latest
                        }
                        Ok(Some(release)) => LauncherUpdate::Available(release),
                        Ok(None) => LauncherUpdate::Latest,
                        Err(e) => {
                            tracing::info!("launcher update check failed: {e}");
                            LauncherUpdate::Failed
                        }
                    };
                    if std::mem::take(&mut self.launcher_when_found) {
                        self.install_found_launcher(ctx);
                    }
                }
                Msg::Updates(check) => self.updates_done(ctx, check),
                Msg::ModView(gen, id, view) => self.mods.read_done(gen, id, view),
                Msg::ModCatalog(c) => self.mods.catalog_done(c),
                Msg::EvrReleases(r) => self.mods.evr_releases_done(r),
                Msg::WaysBack(ways) => goback::read(self, ways),
                Msg::Revive(dir) => self.revive.done((), dir),
                Msg::UnlistedChecked(id, found) => mods::unlisted_checked(self, &id, found),
                Msg::DevCode(code, status) => {
                    self.dev_statuses.insert(code, status);
                }
                Msg::EchoXr(ready) => self.echoxr.done((), ready),
                Msg::Found(key, found) => self.found.done(key, found),
                Msg::FeedImage(name, img) => {
                    if let Some(img) = img {
                        let size = [img.width() as usize, img.height() as usize];
                        let color = egui::ColorImage::from_rgba_unmultiplied(size, img.as_raw());
                        let options = egui::TextureOptions::LINEAR
                            .with_mipmap_mode(Some(egui::TextureFilter::Linear));
                        let tex = ctx.load_texture(format!("feed:{name}"), color, options);
                        self.feed.images_pending.remove(&name);
                        self.feed.textures.insert(name, tex);
                    }
                }
            }
        }
        if let Some(a) = self.dialogs.take(EXISTING_KEY) {
            if let (Some(id), true) = (self.existing_asking.take(), a.is_yes()) {
                if let Some(e) = self.live_entry() {
                    versions::check_existing(self, ctx, e, &id);
                }
            }
        }
        if let Some(a) = self.dialogs.take(setup::CONSENT_KEY) {
            if let Some(tx) = self.consent.take() {
                let _ = tx.send(a.is_yes());
            }
        }
        self.quest_conn.poll(&mut self.dialogs);
        if let Some(n) = self.vrce.tick(ctx, self.demo) {
            self.notices.push(n);
        }
        self.after_sign_in();
        let session = self.vrce.session();
        // Host-only mode: nothing here plays, so no game's sign-in is kept, no version
        // kept ready, and EchoVRCE isn't asked for lobbies, friends and invites.
        let playing = !self.state.host_only;
        if !playing {
            self.ready.pause();
        }
        if playing {
            self.keep_ready(ctx);
            let shown = match self.page {
                Page::Servers => servers::Shown::Servers,
                Page::Play => servers::Shown::Play,
                Page::Friends => servers::Shown::Friends,
                _ => servers::Shown::Neither,
            };
            for n in self.servers.tick(ctx, session, shown) {
                // An invite reaches the desktop too, as updates do.
                if self.state.desktop_notifications
                    && matches!(n.action, Some((_, notices::Action::JoinInvite(_))))
                {
                    crate::core::desktop_notify::show("Echo VR", &n.text);
                }
                self.notices.push(n);
            }
            servers::follow_up(self, ctx);
        }
        self.library_follows(ctx);
        // Queued updates waiting for a plugin's install (its end isn't a job's).
        if !self.update_queue.is_empty() {
            self.run_update_queue(ctx);
        }
        plugins::tick(self, ctx);
        if playing {
            play::watch_login(self, ctx);
        }
        self.take_link(ctx);
        self.check_updates(ctx);
        self.check_catalogs(ctx);
        // Read the headset's version once it is connected.
        let ready = self.quest_conn.status == Some(Status::Ready);
        // An install has the headset to itself.
        let installing = self.jobs.contains_key(setup::QUEST_JOB);
        if self.upload_quest == settings::QuestLogsFirst::Wanted {
            if self.quest_busy || installing {
                // Not now: the upload goes on without them.
                self.upload_quest = settings::QuestLogsFirst::Saved;
                settings::ask_upload(self);
            } else {
                self.upload_quest = settings::QuestLogsFirst::Saving;
                self.quest_busy = true;
                self.worker.spawn(ctx, |tx| {
                    let r = crate::core::launcher::quest::pull_logs()
                        .map_err(|e| UiError::from_anyhow(&e, "Couldn't save the logs"));
                    tx.send(Msg::QuestLogsForUpload(r));
                });
            }
        }
        if ready && self.quest_info.is_none() && !self.quest_busy && !installing {
            self.quest_busy = true;
            self.worker.spawn(ctx, |tx| {
                let r = crate::core::launcher::quest::info()
                    .map_err(|e| UiError::from_anyhow(&e, "Quest"));
                tx.send(Msg::QuestInfo(r));
            });
        }
    }

    /// Shows `text` in the status bar for a few seconds.
    fn notify(&mut self, text: &str) {
        self.notices.push(notices::Notice::info(text));
    }

    /// What changed loads at the game's next start: with "Restart Echo VR" while the one
    /// PLAY started runs.
    fn notify_next_start(&mut self, text: &str) {
        if self.local().ours.is_some() {
            self.notify_with(text, "Restart Echo VR", notices::Action::RestartGame);
        } else {
            self.notify(text);
        }
    }

    /// A notice with a button that does something about it.
    fn notify_with(&mut self, text: &str, label: &str, action: notices::Action) {
        self.notices
            .push(notices::Notice::info(text).with(label, action));
    }

    /// Something that went wrong: red, until it is closed.
    fn notify_error(&mut self, text: &str) {
        self.notices.push(notices::Notice::error(text));
    }

    fn job_done(
        &mut self,
        ctx: &egui::Context,
        id: &str,
        kind: Option<JobKind>,
        title: Option<String>,
        r: JobResult,
    ) {
        let cancelled = matches!(r, JobResult::Failed(None));
        match &r {
            JobResult::Failed(None) => tracing::info!("job {id}: cancelled"),
            JobResult::Failed(Some(e)) => {
                tracing::error!(
                    "job {id} failed: {}: {}",
                    e.title,
                    e.message.replace('\n', " ")
                )
            }
            _ => tracing::info!("job {id}: done"),
        }
        let install_failed = matches!(kind, Some(JobKind::Install | JobKind::Reinstall))
            && matches!(r, JobResult::Failed(_));
        // A first install that didn't make it: the selection goes back to what it was, not
        // to a version that isn't there.
        if let Some(before) = self.select_back.remove(id) {
            let gone = self.state.version(id).is_none();
            if install_failed && gone && self.state.selected.as_deref() == Some(id) {
                self.state.selected = before
                    .filter(|b| self.state.version(b).is_some())
                    .or_else(|| self.state.versions.first().map(|v| v.id.clone()));
                self.save();
            }
        }
        if id == setup::LIBRARY_JOB {
            if let (Some(want), JobResult::Failed(_)) = (self.library_wanted.take(), &r) {
                self.state.revive_library = !want;
                self.save();
            }
        }
        // PLAY prepared VR first: the game starts once that's done (not after a failure).
        let play_after = [
            setup::REVIVE_JOB,
            setup::ECHOXR_JOB,
            setup::LINUX_JOB,
            setup::EVENT_JOB,
        ]
        .contains(&id)
            && std::mem::take(&mut self.play_after_prep);
        let start_now = play_after
            && matches!(
                r,
                JobResult::ReviveReady(_)
                    | JobResult::EchoXrReady
                    | JobResult::LinuxReady { .. }
                    | JobResult::EventBuildReady
                    | JobResult::LiveRelayReady
            );
        // Whatever became of it: read what is on the headset now.
        if id == setup::QUEST_JOB {
            self.check_quest(ctx, false);
        }
        match r {
            JobResult::QuestReady(done) => {
                self.notify(&format!(
                    "Echo VR is on your Quest, with EVR-Runtime {}. Have fun!",
                    done.version
                ));
                if !done.settings_back {
                    self.notify_error(
                        "Your settings didn't go back onto your Quest. They are kept: Repair tries again",
                    );
                }
            }
            JobResult::Installed(mut v, update_failed) => {
                crate::core::updates::after_update(&mut v, update_failed.is_none());
                self.updates.check_soon();
                let name = v.name.clone();
                if self.state.selected.is_none() {
                    self.state.selected = Some(v.id.clone());
                }
                // Another version was chosen meanwhile (played while this one downloaded).
                let elsewhere = self.state.selected.as_deref() != Some(v.id.as_str());
                let installed = v.id.clone();
                self.state.upsert(v);
                self.save();
                // What its update replaced (or the history) can be gone back to now.
                goback::refresh(self, ctx);
                self.check_slot_soon(ctx, &installed);
                if update_failed.is_none() {
                    self.update_note.remove(id);
                }
                match update_failed {
                    None if elsewhere => self.notify_with(
                        &format!("{name} is installed"),
                        "Play it",
                        notices::Action::Play(installed.clone()),
                    ),
                    None => self.notify_with(
                        &format!("{name} is installed. Have fun!"),
                        "Play",
                        notices::Action::Play(installed.clone()),
                    ),
                    Some(why) => {
                        self.update_note
                            .insert(id.to_string(), "Last update failed".into());
                        self.dialogs.error(
                            "Installed, but not updated",
                            &format!(
                                "{name} is installed, but its update failed:\n\n{why}\n\n\
                                 \"Try again\" at the top of the window updates it again."
                            ),
                            Default::default(),
                        );
                        self.notify_with(
                            &format!("{name}'s update failed"),
                            "Try again",
                            notices::Action::UpdateVersion(installed.clone()),
                        );
                    }
                }
            }
            JobResult::Reinstalled(mut r) => {
                self.gpu_guard_seen.remove(&r.version.bin_dir());
                self.gpu_guard_checked = None;
                let name = r.version.name.clone();
                // A content pack waiting for the game's files is looked at again.
                self.mods.changed();
                crate::core::updates::after_update(&mut r.version, r.update_failed.is_none());
                self.updates.check_soon();
                self.state.upsert(r.version);
                self.save();
                goback::refresh(self, ctx);
                self.check_slot_soon(ctx, id);
                if r.update_failed.is_none() {
                    self.update_note.remove(id);
                }
                match (r.update_failed, r.repaired.len()) {
                    (Some(why), _) => {
                        self.update_note
                            .insert(id.to_string(), "Last update failed".into());
                        self.dialogs.error(
                            "Reinstalled, but not updated",
                            &format!(
                                "{name}'s files are all right again, but its update failed:\n\n{why}\n\n\
                                 \"Try again\" at the top of the window updates it again."
                            ),
                            Default::default(),
                        );
                        self.notify_with(
                            &format!("{name}'s update failed"),
                            "Try again",
                            notices::Action::UpdateVersion(id.to_string()),
                        );
                    }
                    (None, 0) => self.notify(&format!("{name}: every game file was intact")),
                    (None, 1) => {
                        self.notify(&format!("{name}: 1 broken game file was fetched again"))
                    }
                    (None, n) => {
                        self.notify(&format!("{name}: {n} broken game files were fetched again"))
                    }
                }
            }
            JobResult::Updated => {
                if let Some(v) = self.state.versions.iter_mut().find(|v| v.id == id) {
                    crate::core::updates::after_update(v, true);
                    self.save();
                }
                self.check_slot_soon(ctx, id);
                self.updates.check_soon();
                self.mods.changed();
                goback::refresh_after_update(self, ctx);
                self.update_note.insert(id.to_string(), "Up to date".into());
                self.notify("Echo VR is up to date");
            }
            JobResult::Verified(v) if v.game.is_empty() && v.update.is_empty() => {
                self.update_note
                    .insert(id.to_string(), "All files intact".into());
                self.notify("All game files are intact");
            }
            JobResult::Verified(v) => {
                let bad: Vec<_> = v.game.iter().chain(&v.update).collect();
                let mut msg = format!("{} file(s) are missing or modified:\n", bad.len());
                for b in bad.iter().take(8) {
                    msg.push_str(&format!("\n  {b}"));
                }
                if bad.len() > 8 {
                    msg.push_str("\n  ...");
                }
                msg.push_str("\n\nRepair them now?");
                versions::ask_repair(self, id, !v.game.is_empty(), &msg);
            }
            JobResult::Uninstalled(o) => settings::uninstalled(self, o),
            JobResult::Removed(id) => {
                if let Some(v) = self.state.version(&id).cloned() {
                    versions::forget(self, ctx, &v);
                    self.notify(&format!("{} is removed", v.name));
                }
            }
            JobResult::WentBack { key, from, text } => {
                goback::went_back(self, ctx, key, from, &text);
            }
            JobResult::ModsChanged(notice) => {
                goback::refresh_after_update(self, ctx);
                self.mods.changed();
                self.notify_next_start(&notice);
                self.updates.check_soon();
            }
            JobResult::HandsInstalled => {
                self.state.echoxr_hands = true;
                let echoxr = crate::core::launcher::store::SteamVrVia::EchoXr;
                if !cfg!(target_os = "linux") && self.state.profile.steamvr_via != echoxr {
                    self.state.profile.steamvr_via = echoxr;
                    self.notify(
                        "EchoXR Hands is installed, and EchoXR is on: hand tracking needs it",
                    );
                } else {
                    self.notify("EchoXR Hands is installed: it plays along through EchoXR");
                }
                self.save();
                self.mods.changed();
            }
            JobResult::ReviveReady(notes) => {
                self.revive = Probe::default();
                if !play_after {
                    self.notify("SteamVR is ready: PLAY starts Echo VR through it");
                }
                if !notes.is_empty() {
                    self.dialogs.info(
                        "SteamVR is ready",
                        &format!(
                            "Echo VR plays through SteamVR now, but not everything worked:\n\n{}",
                            notes.join("\n\n")
                        ),
                    );
                }
            }
            JobResult::LauncherUpdated(exe) => {
                // This version is the one to go back to (not after going back itself).
                if !self.goback.launcher_back {
                    self.state.launcher_previous = Some(env!("CARGO_PKG_VERSION").into());
                }
                // The new one starts (it waits for this one to end), the old tray goes.
                self.save();
                crate::core::tray::quit();
                match crate::core::launcher::self_update::restart(&exe) {
                    Ok(()) => {
                        tracing::info!("launcher updated: restarting");
                        crate::core::elevation::shutdown();
                        std::process::exit(0);
                    }
                    Err(e) => self.dialogs.error(
                        "Launcher updated",
                        &format!("The new launcher is in place, but it couldn't be started ({e:#}). Close this one and start it again."),
                        Default::default(),
                    ),
                }
            }
            JobResult::EventBuildReady => {
                if !play_after {
                    self.notify("The event build is set up: PLAY starts it");
                }
            }
            JobResult::LiveRelayReady => {
                if !play_after {
                    self.notify("Set up for EchoRelay: PLAY starts Echo VR there");
                }
            }
            JobResult::EchoXrReady => {
                self.echoxr = Probe::default();
                if !play_after {
                    self.notify(if self.state.profile.runtime == Runtime::VirtualDesktop {
                        "EchoXR is ready: PLAY starts Echo VR through it on Virtual Desktop"
                    } else {
                        "SteamVR through EchoXR is ready: PLAY starts Echo VR through it"
                    });
                }
            }
            JobResult::LinuxReady {
                appid,
                flatpak_override,
            } => {
                self.state.linux_appid = Some(appid);
                self.state.steam_flatpak_override |= flatpak_override;
                self.linux_set_up = true;
                self.save();
                if !play_after {
                    self.notify("Echo VR is ready on Linux: PLAY starts it through Steam");
                }
            }
            JobResult::WindowsSteam(appid) => {
                self.state.windows_appid = appid;
                self.save();
                self.notify(if appid.is_some() {
                    "Echo VR is in Steam's library: it starts through the launcher from there"
                } else {
                    "Echo VR is out of Steam's library"
                });
            }
            JobResult::ArtworkInstalled => {
                self.notify("Echo VR's artwork is installed (restart SteamVR to see it)")
            }
            JobResult::LibraryEntry(true) => {
                self.notify("Echo VR is in SteamVR's library (restart SteamVR to see it)")
            }
            JobResult::LibraryEntry(false) => {
                self.notify("Echo VR is out of SteamVR's library (restart SteamVR to see it)")
            }
            JobResult::Failed(None) => {
                if let Some(t) = title {
                    self.notify(&format!("Cancelled: {t}"));
                }
            }
            JobResult::Failed(Some(e)) => {
                if kind == Some(JobKind::Update) {
                    self.update_note
                        .insert(id.to_string(), "Last update failed".into());
                    self.notify_with(
                        "The update failed",
                        "Try again",
                        notices::Action::UpdateVersion(id.to_string()),
                    );
                }
                self.dialogs.error_ui(&e);
            }
        }
        // The match a JOIN was for, when that waited for the preparation.
        let lobby = if play_after {
            self.pending_lobby.take()
        } else {
            None
        };
        if start_now {
            play::try_start(self, ctx, lobby);
        }
        // Cancelled: the updates queued after it don't go on either.
        if cancelled {
            self.update_queue.clear();
        }
        self.run_update_queue(ctx);
    }

    /// Starts job `id` on a worker, changing `res` (see [`Res`]).
    #[allow(clippy::too_many_arguments)]
    fn start_job(
        &mut self,
        ctx: &egui::Context,
        kind: JobKind,
        id: &str,
        res: Vec<Res>,
        title: &str,
        label: &str,
        f: impl FnOnce(&AtomicBool, &mut dyn FnMut(Step)) -> JobResult + Send + 'static,
    ) {
        tracing::info!("job {id}: {title}");
        let cancel = Arc::new(AtomicBool::new(false));
        self.jobs.insert(
            id.to_string(),
            Job {
                kind,
                res,
                cancellable: !matches!(kind, JobKind::Uninstall | JobKind::Remove)
                    && id != setup::LIBRARY_JOB,
                title: title.to_string(),
                label: label.to_string(),
                fraction: None,
                cancel: cancel.clone(),
            },
        );
        let id = id.to_string();
        self.worker.spawn(ctx, move |tx| {
            let mut on = |s: Step| tx.send(Msg::JobStep(id.clone(), s));
            let r = f(&cancel, &mut on);
            tx.send(Msg::JobDone(id, r));
        });
    }

    fn cancel_job(&mut self, id: &str) {
        if let Some(j) = self.jobs.get(id) {
            tracing::info!("job {id}: cancel requested");
            j.cancel.store(true, Ordering::Relaxed);
        }
    }

    fn any_job(&self) -> bool {
        !self.jobs.is_empty()
    }

    /// The running jobs, by title (the map's order changes).
    fn jobs_in_order(&self) -> Vec<&Job> {
        let mut jobs: Vec<&Job> = self.jobs.values().collect();
        jobs.sort_by(|a, b| a.title.cmp(&b.title));
        jobs
    }

    /// The running job an action on `res` has to wait for (`None`: it can go ahead).
    fn blocker(&self, res: &[Res]) -> Option<&Job> {
        self.jobs_in_order()
            .into_iter()
            .find(|j| clash(&j.res, res))
    }

    /// Checks installed live PC versions for EVR-Runtime's `gpu-guard.json` disabling maps,
    /// prompting once per distinct file contents to re-enable them.
    fn check_gpu_guard(&mut self) {
        if self.demo || self.state.host_only {
            return;
        }
        let due = self
            .gpu_guard_checked
            .is_none_or(|at| at.elapsed() >= std::time::Duration::from_secs(3));
        if !due {
            return;
        }
        self.gpu_guard_checked = Some(std::time::Instant::now());
        let mut active: Vec<(PathBuf, String)> = Vec::new();
        for v in &self.state.versions {
            if v.publisher_lock.is_some() || !v.bin_dir().ends_with("win10") {
                continue;
            }
            let bin = v.bin_dir();
            if let Some(text) = crate::core::launcher::evr_runtime::disabled_maps_text(&bin) {
                active.push((bin, text));
            } else {
                self.gpu_guard_seen.remove(&bin);
            }
        }
        if active.is_empty() || self.dialogs.is_open() {
            return;
        }
        let has_unseen = active
            .iter()
            .any(|(bin, text)| self.gpu_guard_seen.get(bin) != Some(text));
        if !has_unseen {
            return;
        }
        self.gpu_guard_pending.clear();
        for (bin, text) in active {
            self.gpu_guard_seen.insert(bin.clone(), text);
            self.gpu_guard_pending.push(bin);
        }
        self.dialogs.options(
            GPU_GUARD_KEY,
            "Disabled maps",
            "One or more maps were disabled to prevent crashing. Do you want to re-enable them now?\nYou can also re-enable maps by clicking Repair in the install tab.",
            crate::ui::dialogs::Icon::Warning,
            &["Re-enable", "Close"],
        );
    }

    fn gpu_guard_answers(&mut self) {
        let Some(answer) = self.dialogs.take(GPU_GUARD_KEY) else {
            return;
        };
        let bins = std::mem::take(&mut self.gpu_guard_pending);
        if !answer.is_yes() {
            return;
        }
        let mut err = None;
        for bin in bins {
            match crate::core::launcher::evr_runtime::clear_gpu_guard(&bin) {
                Ok(()) => {
                    self.gpu_guard_seen.remove(&bin);
                }
                Err(e) => err = Some(e),
            }
        }
        match err {
            Some(e) => self.dialogs.error(
                "Couldn't re-enable maps",
                &format!("{e:#}"),
                Default::default(),
            ),
            None => self.notify("Disabled maps have been re-enabled"),
        }
    }

    /// Why an action on `res` can't be done now: the job it waits for.
    pub(super) fn busy_with(&self, res: &[Res]) -> Option<String> {
        self.blocker(res).map(busy_tip)
    }

    /// "Busy: …" for whatever runs (an action that waits for every job).
    fn busy_any(&self) -> Option<String> {
        self.busy_with(&[Res::All])
    }

    /// Draws the launcher.
    pub fn show(&mut self, kit: &mut Kit) {
        let ctx = kit.ctx();
        let page = self.page;
        if !self.started {
            self.start(&ctx);
        }
        if kit.assets.track_window(&ctx) {
            self.warmed.clear();
        }
        self.poll(&ctx);
        if !self.state.host_only {
            self.poll_feed(&ctx);
        }
        if self.demo {
            self.apply_snap_variant(&ctx);
        }
        self.watch_games(&ctx);
        self.keep_to_host_pages();
        // Track how long the game has been running.
        match (self.game().is_running(), self.game_since) {
            (true, None) => {
                self.game_since = Some(std::time::Instant::now());
                self.game_version = self.running_version().map(|v| v.id.clone());
                self.game_stopped = false;
            }
            (false, Some(since)) => {
                self.game_since = None;
                self.gpu_guard_checked = None;
                let stopped = std::mem::take(&mut self.game_stopped);
                if let Some(v) = counted_run(self.game_version.take(), stopped)
                    .and_then(|id| self.state.version(&id).cloned())
                {
                    mods::game_ended(self, &v, since.elapsed());
                }
            }
            _ => {}
        }
        self.check_gpu_guard();

        self.background(kit, &ctx);

        // The dashboard stays visible but inert under an overlay card.
        let blocked = kit.blocked;
        if self.overlay.is_some() {
            kit.blocked = true;
        }
        versions::handle_answers(self, &ctx);
        settings::uninstall_answers(self, &ctx);
        settings::channel_answers(self, &ctx);
        goback::answers(self, &ctx);
        alerts::answers(self);
        play::answers(self, &ctx);
        self.gpu_guard_answers();
        // The page right of the unfolded rail: laid out that much narrower (as for a
        // narrower window), at the same height.
        let shift = self.rail_extra(&ctx);
        kit.origin.x += shift;
        kit.ex -= shift;
        self.page_body(kit, &ctx, self.page);
        self.warmed.insert(self.page);
        if !(self.page == Page::EchoVrce && echovrce::fills_page(self)) {
            self.top_bar(kit, &ctx);
        }
        kit.origin.x -= shift;
        kit.ex += shift;
        self.rail(kit, &ctx, shift);
        kit.blocked = blocked;
        setup::draw_overlay(self, kit, &ctx);
        self.prewarm(kit, &ctx, shift);
        self.probe(&ctx);
        if self.any_job() || self.quest_busy {
            ctx.request_repaint_after(std::time::Duration::from_millis(250));
        }
        // A click switched pages after the old one was drawn: draw the new one now, not
        // on the next mouse move.
        if self.page != page {
            ctx.request_repaint();
        }
    }

    /// The designer's video, or its first frame (snapshots, Settings' "Animated
    /// background" off, a software renderer, and until the first frame is decoded),
    /// covering the window. It
    /// holds while the window isn't focused, while Echo VR runs, and after [`IDLE_HOLD`]
    /// without input: then nothing asks for frames, and the launcher draws none.
    fn background(&mut self, kit: &mut Kit, ctx: &egui::Context) {
        let window = kit.window();
        let (now, input) = ctx.input(|i| {
            (
                i.time,
                !i.events.is_empty() || i.pointer.is_moving() || i.pointer.any_down(),
            )
        });
        if input {
            self.last_input = now;
        }
        if !self.state.animated_background || self.software_render || self.state.host_only {
            // Its thread ends and its texture goes.
            self.video = Default::default();
        } else if !self.demo {
            let focused = ctx.input(|i| i.viewport().focused) != Some(false);
            let idle = now - self.last_input > IDLE_HOLD;
            let play = focused && !idle && !self.game().is_running();
            if let Some(tex) = self.video.frame(ctx, play) {
                // Part of the UI: the uwu easter egg tints it.
                crate::ui::uwu::mark_tint(tex.id());
                kit.texture_cover(tex, window, 0.0);
                return;
            }
        }
        let s = (window.width() / W).max(window.height() / H);
        let (w, h) = ((W * s).round() as u32, (H * s).round() as u32);
        let tex = kit.assets.tex(ctx, "main_background.jpg", w, h);
        kit.texture_cover(&tex, window, 0.0);
    }

    /// A page under the status bar.
    fn page_body(&mut self, kit: &mut Kit, ctx: &egui::Context, page: Page) {
        // The other pages start with their header strip.
        // (The EchoVRCE site draws its own where the status bar is elsewhere.)
        if !matches!(
            page,
            Page::Play | Page::Install | Page::Settings | Page::Servers
        ) && !(page == Page::EchoVrce && echovrce::fills_page(self))
        {
            let h = HEADER.wider(kit.dx());
            let title = match page {
                Page::Plugin(i) => plugins::title(self, i),
                _ => page.title().to_string(),
            };
            kit.header_strip(dz(h.x), dz(h.y), dz(h.w), dz(h.h), &title);
        }
        match page {
            Page::Play => play::show(self, kit, ctx),
            Page::Install => install::show(self, kit, ctx),
            Page::Settings => settings::show(self, kit, ctx),
            Page::Mods => mods::show(self, kit, ctx),
            Page::Servers => servers::show(self, kit, ctx),
            Page::EchoVrce => echovrce::show(self, kit, ctx),
            Page::Friends => friends::show(self, kit, ctx),
            Page::Plugins => plugins::show_manage(self, kit, ctx),
            Page::Plugin(i) => plugins::show_page(self, kit, ctx, i),
        }
    }

    /// From the second frame on, draws one page that hasn't been shown yet per frame,
    /// unseen and inert, so its images are scaled in the background before it is first
    /// opened.
    fn prewarm(&mut self, kit: &mut Kit, ctx: &egui::Context, shift: f32) {
        if kit.assets.sync.get() || ctx.cumulative_frame_nr() == 0 {
            return;
        }
        let Some(page) = Page::ALL
            .into_iter()
            .find(|p| !self.warmed.contains(p) && self.page_there(*p))
        else {
            return;
        };
        self.warmed.insert(page);
        let rect = kit.ui.max_rect();
        let mut ui = kit
            .ui
            .new_child(egui::UiBuilder::new().max_rect(rect).invisible());
        let mut ghost = Kit::new(&mut ui, kit.assets, true);
        ghost.ghost = true;
        ghost.origin.x += shift;
        ghost.ex = (ghost.ex - shift).max(0.0);
        kit.assets.ghost.set(true);
        self.page_body(&mut ghost, ctx, page);
        kit.assets.ghost.set(false);
        ctx.request_repaint();
    }

    /// The design's rail: pages, a divider, EchoVRCE, Friends and the plugins' +, and
    /// Settings at the bottom. Positions are the icons' centres in design pixels.
    /// Why a page's rail icon has a dot, if it has one (its colour too).
    fn rail_badges(&self) -> Vec<(Page, String, egui::Color32)> {
        use crate::core::echovrce::game::FriendState;
        let mut out = Vec::new();
        if self.vrce.ended {
            out.push((
                Page::EchoVrce,
                "Signed out: sign in again".to_string(),
                design::QUEST_WARN,
            ));
        }
        let requests = self
            .servers
            .requests
            .iter()
            .filter(|f| f.state == FriendState::Received)
            .count();
        if requests > 0 {
            let s = if requests == 1 { "" } else { "s" };
            out.push((
                Page::Friends,
                format!("{requests} friend request{s}"),
                design::QUEST_ON,
            ));
        }
        let invites = self.servers.open_invites().len();
        if invites > 0 {
            let s = if invites == 1 { "" } else { "s" };
            out.push((
                Page::Servers,
                format!("{invites} match invite{s}"),
                design::QUEST_ON,
            ));
        }
        let games: Vec<(&str, &str)> = self
            .updates
            .findings
            .iter()
            .filter_map(|f| match f {
                crate::core::updates::Finding::Game { id, name, .. } => {
                    Some((id.as_str(), name.as_str()))
                }
                _ => None,
            })
            .collect();
        // Short: the reason fits under the name in the unfolded rail. Play shows the
        // chosen version's: another one's is named (the version menu marks it too).
        match games.as_slice() {
            [] => {}
            [(id, _)] if self.state.selected.as_deref() == Some(*id) => {
                out.push((Page::Play, "Update available".into(), design::QUEST_ON))
            }
            [(_, name)] => out.push((Page::Play, format!("Update for {name}"), design::QUEST_ON)),
            more => out.push((
                Page::Play,
                format!("{} updates available", more.len()),
                design::QUEST_ON,
            )),
        }
        match self.updates.plugins() {
            0 => {}
            1 => out.push((Page::Mods, "1 mod update".into(), design::QUEST_ON)),
            n => out.push((Page::Mods, format!("{n} mod updates"), design::QUEST_ON)),
        }
        if matches!(self.launcher_update, LauncherUpdate::Available(_)) {
            out.push((
                Page::Settings,
                "Launcher update".to_string(),
                design::QUEST_WARN,
            ));
        }
        out
    }

    /// The one version with an update, when it isn't the one picked on Play (the rail's
    /// "Update for X").
    fn other_version_update(&self) -> Option<String> {
        let mut games = self.updates.findings.iter().filter_map(|f| match f {
            crate::core::updates::Finding::Game { id, .. } => Some(id),
            _ => None,
        });
        match (games.next(), games.next()) {
            (Some(id), None) if self.state.selected.as_deref() != Some(id.as_str()) => {
                Some(id.clone())
            }
            _ => None,
        }
    }

    /// How much wider than its icons the rail is right now (logical pixels): the unfolded
    /// rail's room, sliding in and out.
    fn rail_extra(&self, ctx: &egui::Context) -> f32 {
        let open = self.state.rail_open;
        let t = if self.demo {
            f32::from(u8::from(open))
        } else {
            ctx.animate_bool_with_time(egui::Id::new("rail-open"), open, RAIL_SLIDE)
        };
        // Eased: quick out, gentle landing.
        let t = 1.0 - (1.0 - t).powi(3);
        t * dz(RAIL_EXTRA)
    }

    /// The rail: the pages' icons, and the ≡ button that unfolds it (`shift` wider than its
    /// icons) to show each page's name, and why its icon has a dot, beside it. Three groups:
    /// the game's pages; the community's and the plugins' tabs, smaller; the Plugins page
    /// under them, Settings at the bottom. More plugin tabs than fit scroll.
    fn rail(&mut self, kit: &mut Kit, ctx: &egui::Context, shift: f32) {
        let pinned = plugins::pinned(self);
        let host_only = self.state.host_only;
        let lay = rail_layout(pinned.len(), kit.dy(), host_only);
        let shown_h = lay.area.1 - lay.area.0;
        // The open plugin's tab scrolled into view when the page changes.
        let scroll = &mut self.plugins.rail_scroll;
        if self.plugins.rail_seen != Some(self.page) {
            self.plugins.rail_seen = Some(self.page);
            if let Some(k) = pinned.iter().position(|&i| self.page == Page::Plugin(i)) {
                let top = k as f32 * RAIL_PITCH;
                if top < *scroll {
                    *scroll = top;
                } else if top + RAIL_PITCH > *scroll + shown_h {
                    *scroll = top + RAIL_PITCH - shown_h;
                }
            }
        }
        *scroll = scroll.clamp(0.0, lay.scroll_max);
        // How far it is unfolded, 0..1.
        let t = (shift / dz(RAIL_EXTRA)).clamp(0.0, 1.0);
        let width = RAIL + shift;
        self.rail_background(kit, ctx, width);
        // The plugin tabs' wheel and scrollbar, at the rail's right edge.
        let mut offset = dz(self.plugins.rail_scroll);
        kit.scroll_area(
            "rail-plugins",
            0.0,
            dz(lay.area.0),
            width,
            dz(shown_h),
            dz(lay.scroll_max + shown_h),
            &mut offset,
        );
        self.plugins.rail_scroll = offset / dz(1.0);
        let scroll = self.plugins.rail_scroll;
        let tab_y = |k: usize| lay.first + k as f32 * RAIL_PITCH - scroll;
        // A tab shows when its middle is in the area.
        let in_view = |cy: f32| {
            cy >= lay.area.0 + RAIL_PITCH / 2.0 - 0.5 && cy <= lay.area.1 - RAIL_PITCH / 2.0 + 0.5
        };
        let row = |p: Page, icon: RailIcon, cy: f32, small: bool| RailRow {
            page: p,
            icon,
            cy,
            small,
            scrolls: false,
        };
        let mut items = vec![
            row(
                Page::Play,
                RailIcon::Image("icon_play.png", 24.0),
                lay.game[0],
                false,
            ),
            row(
                Page::Install,
                RailIcon::Vector(Icon::Download, 30.0),
                lay.game[1],
                false,
            ),
            row(
                Page::Mods,
                RailIcon::Vector(Icon::Mods, 30.0),
                lay.game[2],
                false,
            ),
            row(
                Page::Servers,
                RailIcon::Vector(Icon::Globe, 33.0),
                lay.game[3],
                false,
            ),
            row(
                Page::EchoVrce,
                RailIcon::Image("icon_echovrce.png", 30.0),
                lay.community[0],
                true,
            ),
            row(
                Page::Friends,
                RailIcon::Image("icon_community.png", 30.0),
                lay.community[1],
                true,
            ),
        ];
        // Host-only mode: the plugins' tabs, Plugins and Settings alone.
        items.retain(|r| self.page_there(r.page));
        for (k, &i) in pinned.iter().enumerate() {
            let cy = tab_y(k);
            // Only what can show (part of a tab at the area's edges).
            if cy < lay.area.0 - RAIL_PITCH || cy > lay.area.1 + RAIL_PITCH {
                continue;
            }
            let icon = plugins::rail_icon(&self.plugins.list[i as usize].page);
            items.push(RailRow {
                scrolls: true,
                ..row(Page::Plugin(i), RailIcon::Vector(icon, 26.0), cy, true)
            });
        }
        items.push(row(
            Page::Plugins,
            RailIcon::Vector(Icon::Puzzle, 28.0),
            lay.hub,
            true,
        ));
        items.push(row(
            Page::Settings,
            RailIcon::Vector(Icon::Gear, 34.0),
            lay.settings,
            false,
        ));
        // Where a page shows in the rail: an unpinned or scrolled-away tab's under the
        // Plugins page.
        let shows = |p: Page| {
            items
                .iter()
                .any(|r| r.page == p && (!r.scrolls || in_view(r.cy)))
        };
        let slot_of = |p: Page| match p {
            Page::Plugin(_) if !shows(p) => Page::Plugins,
            p => p,
        };
        let current = slot_of(self.page);
        // Each slot's dot: its reasons (an unpinned tab's on the Plugins page), the first
        // one's colour.
        let mut badges: Vec<(Page, String, egui::Color32)> = Vec::new();
        for (p, why, color) in self.rail_badges() {
            let s = slot_of(p);
            match badges.iter_mut().find(|(b, ..)| *b == s) {
                Some((_, all, _)) => *all = format!("{all} · {why}"),
                None => badges.push((s, why, color)),
            }
        }
        let badge = |p: Page| badges.iter().find(|(b, ..)| *b == p);
        let open = self.state.rail_open;
        let tip = if open {
            "Fold the tabs' names away"
        } else {
            "Show the tabs' names"
        };
        if kit
            .rail_item("rail-fold", RailIcon::Menu(22.0, t), 42.0, false, true, tip)
            .clicked
        {
            self.state.rail_open = !open;
            self.save();
        }
        // The names, fading in as the rail opens, cut off at its edge.
        let names =
            (t > 0.01).then(|| (kit.window().min.x + width, (t * 1.6 - 0.6).clamp(0.0, 1.0)));
        let titles: Vec<String> = items
            .iter()
            .map(|r| match r.page {
                Page::Plugin(i) => plugins::title(self, i),
                p => p.title().to_string(),
            })
            .collect();
        // The menu first: the click that opens it isn't taken as a click away from it.
        self.rail_menu(kit, &items, width);
        let area = kit.drect(Dr::new(0.0, lay.area.0, 0.0, shown_h));
        let area = egui::Rect::from_x_y_ranges(kit.window().x_range(), area.y_range());
        let clip = kit.ui.clip_rect();
        let mut menu_for: Option<String> = None;
        for (r, title) in items.iter().zip(titles) {
            let tip = match (badge(r.page), r.page) {
                (Some((_, why, _)), _) => format!("{title}: {why}"),
                (None, Page::Plugin(_)) => format!("{title} (right click: unpin, move)"),
                (None, _) => title.clone(),
            };
            if r.scrolls {
                kit.ui.set_clip_rect(clip.intersect(area));
            }
            let selected = current == r.page;
            let half = if r.small {
                RAIL_PITCH / 2.0 - 1.0
            } else {
                26.5
            };
            // Unfolded, the whole row answers, the name as the icon.
            let mut name_hit = crate::ui::style::Resp::default();
            if let Some((edge, _)) = names {
                let from = if r.small { 66.0 } else { 73.0 };
                let hit = egui::Rect::from_min_max(
                    kit.drect(Dr::new(from, r.cy - half, 0.0, 0.0)).min,
                    egui::pos2(
                        edge - dz(14.0),
                        kit.drect(Dr::new(0.0, r.cy + half, 0.0, 0.0)).min.y,
                    ),
                );
                if hit.width() > 0.0 {
                    name_hit = kit.hot(&format!("rail-name-{title}"), hit, true, &tip).0;
                }
            }
            let mut resp = kit.rail_item(
                &format!("rail-{title}"),
                r.icon,
                r.cy,
                selected,
                r.small,
                &tip,
            );
            resp.clicked |= name_hit.clicked;
            resp.secondary |= name_hit.secondary;
            let hovered = resp.hovered || name_hit.hovered;
            if let Some((edge, alpha)) = names {
                let fade = |c: egui::Color32| c.gamma_multiply(alpha);
                let saved = kit.ui.clip_rect();
                let mut cut = saved;
                cut.max.x = cut.max.x.min(edge);
                kit.ui.set_clip_rect(cut);
                if r.small {
                    // Smaller and darker than the game's pages: one line, its reason in
                    // the tip.
                    let x = 78.0;
                    let room = dz(RAIL_EXTRA + RAIL_W - x - 16.0);
                    let color = if selected {
                        design::TEXT
                    } else if hovered {
                        egui::Color32::from_gray(215)
                    } else {
                        RAIL_SMALL_TEXT
                    };
                    let lines = rail_name(kit, &title, fade(color), room, &[15.0, 13.0]);
                    let h: f32 = lines.iter().map(|g| g.size().y).sum();
                    let mut ly = dz(r.cy) - h / 2.0;
                    for g in lines {
                        let gh = g.size().y;
                        kit.put(dz(x), ly, g);
                        ly += gh;
                    }
                } else {
                    let x = 98.0;
                    let room = dz(RAIL_EXTRA + RAIL_W - x - 14.0);
                    let color = if selected {
                        design::TEXT
                    } else {
                        egui::Color32::from_gray(200)
                    };
                    let lines = rail_name(kit, &title, fade(color), room, &[19.0, 17.0, 15.0]);
                    let why = badge(r.page).map(|(_, why, color)| {
                        kit.label_galley(why, design::din(13.0), fade(*color), room)
                    });
                    let name_h: f32 = lines.iter().map(|g| g.size().y).sum();
                    let why_h = why.as_ref().map_or(0.0, |g| g.size().y + dz(2.0));
                    let top = dz(r.cy) - (name_h + why_h) / 2.0;
                    let mut ly = top;
                    for g in lines {
                        let h = g.size().y;
                        kit.put(dz(x), ly, g);
                        ly += h;
                    }
                    if let Some(g) = why {
                        kit.put(dz(x), top + name_h + dz(2.0), g);
                    }
                }
                kit.ui.set_clip_rect(saved);
            }
            // (Its clicks too were only inside the area.)
            if r.scrolls {
                kit.ui.set_clip_rect(clip);
            }
            match r.page {
                // "Update for X": Play opens on X, its update button ready.
                Page::Play if resp.clicked => match self.other_version_update() {
                    Some(id) => install::play_version(self, &id),
                    None => self.page = Page::Play,
                },
                p if resp.clicked => self.page = p,
                Page::Plugin(i) if resp.secondary => {
                    menu_for = Some(self.plugins.list[i as usize].page.id.clone());
                }
                _ => {}
            }
        }
        if let Some(id) = menu_for {
            self.plugins.rail_menu = Some(id);
            let key = crate::ui::widgets::menu_id(RAIL_TAB_MENU);
            ctx.data_mut(|d| d.insert_temp(key, true));
        }
        // The dividers, as wide as the rail; unfolded, the group's name in the middle.
        // Host-only mode has no groups above the plugins' tabs.
        let dividers = if host_only {
            &[][..]
        } else {
            &lay.dividers[..]
        };
        let names_of = if host_only {
            &[][..]
        } else {
            &["Community", "Plugins"][..]
        };
        for (cy, name) in dividers.iter().zip(names_of.iter().copied()) {
            let line = |kit: &Kit, x0: f32, x1: f32| {
                let r = kit.drect(Dr::new(0.0, cy - 1.0, 0.0, 2.0));
                let r = egui::Rect::from_x_y_ranges(x0..=x1, r.y_range());
                if r.width() > 0.0 {
                    kit.ui.painter().rect_filled(r, dz(1.0), RAIL_DIVIDER);
                }
            };
            let o = kit.window().min.x;
            let (start, end) = (o + dz(17.0), o + width - dz(17.0));
            match names {
                Some((_, alpha)) if alpha > 0.01 => {
                    let label = kit.spaced_galley(
                        &name.to_uppercase(),
                        design::din(13.0),
                        RAIL_DIVIDER.gamma_multiply(alpha),
                        dz(1.0),
                        false,
                    );
                    let lw = label.size().x;
                    let lx = (start + end - lw) / 2.0;
                    line(kit, start, lx - dz(12.0));
                    kit.ui.painter().galley(
                        egui::pos2(
                            lx,
                            kit.drect(Dr::new(0.0, *cy, 0.0, 0.0)).min.y - label.size().y / 2.0,
                        ),
                        label,
                        RAIL_DIVIDER,
                    );
                    line(kit, lx + lw + dz(12.0), end);
                }
                _ => line(kit, start, end),
            }
        }
        // A bright "!" on an icon whose page has news (its reason in the tip and under its
        // name), with a soft shadow so it still reads on a hovered or selected icon.
        for (slot, _, color) in &badges {
            let Some(r) = items.iter().find(|r| r.page == *slot) else {
                continue;
            };
            // Conthrax's "!", as on CHECK FOR UPDATES, centred on the icon's corner.
            let (c, size) = if r.small {
                let h = RAIL_SMALL_SQ / 2.0;
                (Dr::new(47.0 + h - 1.0, r.cy - h + 4.0, 0.0, 0.0), 28.0)
            } else {
                (Dr::new(64.0, r.cy - 21.0, 0.0, 0.0), 34.0)
            };
            let c = kit.drect(c).min;
            let font = design::conthrax(size);
            if r.scrolls {
                kit.ui.set_clip_rect(clip.intersect(area));
            }
            let painter = kit.ui.painter();
            let mark = |off: egui::Vec2, color: egui::Color32| {
                painter.text(
                    c + off,
                    egui::Align2::CENTER_CENTER,
                    "!",
                    font.clone(),
                    color,
                );
            };
            let k = size / 34.0;
            for (dx, dy, a) in [(2.5, 3.0, 60), (1.5, 2.0, 100), (1.0, 1.0, 140)] {
                mark(
                    egui::vec2(dz(dx * k), dz(dy * k)),
                    egui::Color32::from_black_alpha(a),
                );
            }
            mark(
                egui::Vec2::ZERO,
                color.lerp_to_gamma(egui::Color32::WHITE, 0.3),
            );
            kit.ui.set_clip_rect(clip);
        }
    }

    /// A plugin tab's menu (right click: unpin, move, details), beside the rail at its icon.
    fn rail_menu(&mut self, kit: &mut Kit, items: &[RailRow], width: f32) {
        use crate::ui::widgets::MenuItem;
        let Some(id) = self.plugins.rail_menu.clone() else {
            return;
        };
        let at = self.plugins.list.iter().position(|p| p.page.id == id);
        let cy = at.and_then(|i| {
            items
                .iter()
                .find(|r| r.page == Page::Plugin(i as u8))
                .map(|r| r.cy)
        });
        let Some(cy) = cy else {
            self.plugins.rail_menu = None;
            return;
        };
        let order = plugins::pinned(self);
        let pos = at.and_then(|i| order.iter().position(|&o| o as usize == i));
        let first = pos == Some(0);
        let last = pos.is_some_and(|p| p + 1 == order.len());
        let rows = [
            MenuItem::row(
                "Unpin from the rail",
                "Its tab leaves the rail: open it from the Plugins page",
            ),
            MenuItem::row("Move up", "").unless(first.then_some("It's at the top")),
            MenuItem::row("Move down", "").unless(last.then_some("It's at the bottom")),
            MenuItem::Divider,
            MenuItem::row("Plugin details", "Its card on the Plugins page"),
        ];
        let x = kit.window().min.x + width + dz(8.0);
        let y = kit
            .drect(Dr::new(0.0, cy - RAIL_PITCH / 2.0, 0.0, 0.0))
            .min
            .y;
        let anchor = egui::Rect::from_min_size(egui::pos2(x, y - 6.0), egui::vec2(280.0, 0.0));
        match kit.menu_at(RAIL_TAB_MENU, anchor, &rows) {
            Some(0) => plugins::set_pinned(self, &id, false),
            Some(1) => plugins::move_tab(self, &id, -1),
            Some(2) => plugins::move_tab(self, &id, 1),
            Some(4) => {
                self.plugins.focus = Some(id);
                self.page = Page::Plugins;
            }
            _ => {}
        }
        if !kit.menu_open(RAIL_TAB_MENU) {
            self.plugins.rail_menu = None;
        }
    }

    /// The rail's backdrop, `width` wide: the design's sidebar image, uncovered as it
    /// unfolds; a shadow on the page side while it is unfolded.
    fn rail_background(&self, kit: &mut Kit, ctx: &egui::Context, width: f32) {
        let h = H + kit.ey;
        // The image is as wide as the rail ever unfolds (450×1080): only its left part
        // shows, `width` of it.
        let tw = (h * 450.0 / 1080.0).max(width);
        let tex = kit
            .assets
            .tex(ctx, "left_sidebar.jpg", tw.round() as u32, h.round() as u32);
        let o = kit.window().min;
        let rect = egui::Rect::from_min_size(o, egui::vec2(width, h));
        let uv = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(width / tw, 1.0));
        kit.ui
            .painter()
            .image(tex.id(), rect, uv, egui::Color32::WHITE);
        if width > RAIL + 0.5 {
            // A soft shadow on the page side, and a thin light edge.
            let edge = o.x + width;
            let a = ((width - RAIL) / dz(RAIL_EXTRA)).clamp(0.0, 1.0);
            let shadow = egui::Rect::from_min_max(
                egui::pos2(edge, o.y),
                egui::pos2(edge + dz(24.0), o.y + h),
            );
            let mut mesh = egui::Mesh::default();
            let dark = egui::Color32::from_black_alpha((90.0 * a) as u8);
            mesh.colored_vertex(shadow.left_top(), dark);
            mesh.colored_vertex(shadow.right_top(), egui::Color32::TRANSPARENT);
            mesh.colored_vertex(shadow.right_bottom(), egui::Color32::TRANSPARENT);
            mesh.colored_vertex(shadow.left_bottom(), dark);
            mesh.add_triangle(0, 1, 2);
            mesh.add_triangle(0, 2, 3);
            kit.ui.painter().add(mesh);
            kit.ui.painter().vline(
                edge,
                o.y..=o.y + h,
                egui::Stroke::new(
                    1.0,
                    egui::Color32::from_rgba_unmultiplied(150, 110, 230, (70.0 * a) as u8),
                ),
            );
        }
    }

    /// The Quest chip's text and colour.
    fn quest_chip(&self) -> (&'static str, egui::Color32) {
        match (self.quest_conn.checking, self.quest_conn.status) {
            (true, _) => ("Quest: checking...", design::QUEST_OFF),
            (_, Some(Status::Ready)) => ("Quest: connected", design::QUEST_ON),
            (_, Some(Status::Unauthorized)) => ("Quest: allow this PC", design::QUEST_WARN),
            (_, Some(Status::Ambiguous)) => ("Quest: pick a device", design::QUEST_WARN),
            (_, Some(Status::None)) => ("Quest: not connected", design::QUEST_OFF),
            (_, None) => ("Quest: not checked", design::QUEST_OFF),
        }
    }

    /// The PCVR side's state, for the status bar's chip.
    fn pc_chip(&mut self) -> (&'static str, egui::Color32) {
        // The version PLAY starts being installed (another one's download is the status
        // line's to say).
        let target = match self.target() {
            Target::Installed(v) | Target::Missing(v) => Some(v.id),
            Target::Available(e) => Some(e.id),
            Target::None => None,
        };
        if target
            .and_then(|id| self.jobs.get(&id))
            .is_some_and(|j| matches!(j.kind, JobKind::Install | JobKind::Reinstall))
        {
            return ("PCVR: installing", design::BLUE);
        }
        match self.target() {
            Target::Installed(_) => {
                let needs_steamvr = self.steamvr_missing();
                if needs_steamvr && self.state.profile.runtime == Runtime::VirtualDesktop {
                    ("PCVR: set up EchoXR", design::QUEST_WARN)
                } else if needs_steamvr {
                    ("PCVR: set up SteamVR", design::QUEST_WARN)
                } else if cfg!(target_os = "macos") && !self.demo {
                    ("PCVR: not on macOS", design::QUEST_OFF)
                } else {
                    ("PCVR: ready", design::QUEST_ON)
                }
            }
            Target::Missing(_) => ("PCVR: files missing", design::RED),
            Target::Available(_) | Target::None => ("PCVR: not installed", design::QUEST_OFF),
        }
    }

    /// The status bar: a chip for the side in use (PCVR: the install, click to install;
    /// Quest: the connection, click to check it) and what the game or the running job is
    /// doing. On Play and Install it spans the main column only.
    /// The status bar's chip while the launcher isn't on main: the channel followed, else
    /// (main picked again, not switched back yet) the running build's own. Its text, colour
    /// and tip.
    /// Adds dev code `code` after the others: saved, both catalogues read again, and its
    /// folder checked for Advanced settings' line.
    pub(super) fn add_dev_code(&mut self, ctx: &egui::Context, code: &str) {
        if self.state.add_dev_code(code) {
            self.save();
            self.dev_codes_changed(ctx);
        }
        self.dev_code_field.clear();
    }

    /// Removes dev code `code`: its folder's mods and plugins aren't listed any more (what
    /// was installed from it stays, as "from a removed dev channel").
    pub(super) fn remove_dev_code(&mut self, ctx: &egui::Context, code: &str) {
        self.state.remove_dev_code(code);
        self.save();
        self.dev_statuses.remove(code);
        self.dev_codes_changed(ctx);
    }

    fn dev_codes_changed(&mut self, ctx: &egui::Context) {
        self.mods.reload_catalog();
        self.plugins.reload();
        self.updates.check_soon();
        // A code's test channel can change what the Quest is offered: read it again.
        self.quest_info = None;
        self.check_dev_codes(ctx);
    }

    /// Reads each dev code's folder (for Advanced settings' lines), once per code.
    pub(super) fn check_dev_codes(&mut self, ctx: &egui::Context) {
        use crate::core::launcher::dev_code::{self, Status};
        if self.demo {
            return;
        }
        let codes = self.state.dev_codes.clone();
        self.dev_statuses.retain(|c, _| codes.contains(c));
        for code in codes {
            let status = self.dev_statuses.entry(code.clone()).or_default();
            if *status != Status::Off {
                continue;
            }
            *status = Status::Checking;
            self.worker.spawn(ctx, move |tx| {
                let status = dev_code::check(&code);
                tx.send(Msg::DevCode(code, status))
            });
        }
    }

    fn channel_chip(&self) -> Option<(String, egui::Color32, String)> {
        use update_check::Channel;
        let version = env!("CARGO_PKG_VERSION");
        let followed = self.state.launcher_channel;
        // Screenshots show the channel picked, not the build they were made with.
        let built = if self.demo {
            Channel::Main
        } else {
            update_check::running_channel()
        };
        let (text, channel, tip) = if followed != Channel::Main {
            (
                format!("{} channel", followed.name()),
                followed,
                format!(
                    "Launcher {version} on the {} channel. Click to change it.",
                    followed.name()
                ),
            )
        } else if built != Channel::Main {
            (
                format!("{} build", built.name()),
                built,
                format!(
                    "Launcher {version} is a {} build. Click to switch back to main's.",
                    built.name()
                ),
            )
        } else {
            return None;
        };
        let color = match channel {
            Channel::Alpha => design::RED,
            _ => design::QUEST_WARN,
        };
        Some((text, color, tip))
    }

    fn top_bar(&mut self, kit: &mut Kit, ctx: &egui::Context) {
        let bar = if matches!(self.page, Page::Play | Page::Install | Page::Settings) {
            Dr::new(138.0, 15.0, 1144.0, 43.0)
        } else {
            Dr::new(138.0, 15.0, 1734.0, 43.0)
        }
        .wider(kit.dx());
        kit.ui
            .painter()
            .rect_filled(kit.drect(bar), dz(6.0), design::BAR);

        let host_only = self.state.host_only;
        let (qtext, qcolor) = match self.platform {
            _ if host_only => ("Host-only mode", design::RIM_TOP),
            Platform::Pc => self.pc_chip(),
            Platform::Quest => self.quest_chip(),
        };
        let g = kit.spaced_galley(
            &qtext.to_uppercase(),
            design::din(12.0),
            design::TEXT,
            dz(0.5),
            false,
        );
        let chip = Dr::new(149.0, 23.0, g.size().x / dz(1.0) + 20.0, 27.0);
        let r = kit.drect(chip);
        kit.ui.painter().rect_filled(r, dz(4.0), qcolor);
        kit.ui
            .painter()
            .galley(r.center() - g.size() / 2.0, g, design::TEXT);
        match self.platform {
            _ if host_only => {
                let tip = "This PC only runs game servers, so the pages for playing are hidden. Click to turn it off in Settings.";
                if kit.hot("host-only-chip", r, true, tip).0.clicked {
                    self.page = Page::Settings;
                }
            }
            Platform::Pc => {
                let to_install = !matches!(self.target(), Target::Installed(_));
                let tip = if to_install {
                    "Open the Install page"
                } else {
                    "Echo VR on this PC"
                };
                if kit.hot("pc-chip", r, to_install, tip).0.clicked {
                    self.page = Page::Install;
                }
            }
            Platform::Quest => {
                if kit
                    .hot(
                        "quest-chip",
                        r,
                        !self.quest_conn.checking,
                        "Check the USB connection to your Quest",
                    )
                    .0
                    .clicked
                {
                    self.check_quest(ctx, true);
                }
            }
        }

        // The uwu easter egg's way back, at the bar's right end.
        let mut status_end = bar.right() - 12.0;
        if crate::ui::uwu::on() {
            status_end = unuwufy_button(kit, status_end + 1.0, bar.y + bar.h / 2.0) - 12.0;
        }
        // Not on main: the launcher's channel.
        if let Some((text, color, tip)) = self.channel_chip() {
            let g = kit.spaced_galley(
                &text.to_uppercase(),
                design::din(12.0),
                design::TEXT,
                dz(0.5),
                false,
            );
            let w = g.size().x / dz(1.0) + 20.0;
            let chip = Dr::new(status_end + 1.0 - w, 23.0, w, 27.0);
            let r = kit.drect(chip);
            kit.ui.painter().rect_filled(r, dz(4.0), color);
            kit.ui
                .painter()
                .galley(r.center() - g.size() / 2.0, g, design::TEXT);
            if kit.hot("channel-chip", r, true, &tip).0.clicked {
                self.overlay = Some(setup::Overlay::Advanced);
            }
            status_end = chip.x - 12.0;
        }
        // Dev codes: unpublished mods and plugins are listed too.
        if !self.state.dev_codes.is_empty() {
            let label = match self.state.dev_codes.len() {
                1 => "DEV CODE".to_string(),
                n => format!("DEV CODES ({n})"),
            };
            let g = kit.spaced_galley(&label, design::din(12.0), design::TEXT, dz(0.5), false);
            let w = g.size().x / dz(1.0) + 20.0;
            let chip = Dr::new(status_end + 1.0 - w, 23.0, w, 27.0);
            let r = kit.drect(chip);
            kit.ui.painter().rect_filled(r, dz(4.0), design::RIM_TOP);
            kit.ui
                .painter()
                .galley(r.center() - g.size() / 2.0, g, design::TEXT);
            let tip = "Dev codes are set: their dev folders' unpublished mods and plugins are listed too. Click to change them.";
            if kit.hot("dev-code-chip", r, true, tip).0.clicked {
                self.overlay = Some(setup::Overlay::Advanced);
            }
            status_end = chip.x - 12.0;
        }

        let game = self.game();
        // On the Quest side: the headset's game, as its API says over the network.
        let quest_game = (self.platform == Platform::Quest)
            .then(|| self.quest_game())
            .filter(GameState::is_running);
        let busy = self.any_job() || self.quest_busy || self.quest_conn.checking;
        // A notice first: its button (and a close for an error or one with a button) at
        // the line's end.
        let notice = self.notice_now(ctx);
        if let Some((n, _)) = &notice {
            status_end = self.notice_buttons(kit, ctx, n, status_end, bar.y + bar.h / 2.0);
        }
        let status = if let Some((n, more)) = &notice {
            notice_text(n, *more)
        } else if let Some((j, more)) = self
            .jobs_in_order()
            .split_first()
            .map(|(j, rest)| (*j, rest.len()))
        {
            // The install before the patch it waits for; the others as a count.
            let line = match j.fraction {
                Some(f) => format!("{}   ·   {:.0}%", j.title, f * 100.0),
                None => format!("{}   ·   {}", j.title, j.label.replace("...", "…")),
            };
            match more {
                0 => line,
                n => format!("{line}   ·   +{n} more"),
            }
        } else if let Some(q) = &quest_game {
            match q {
                GameState::InMatch { .. } => "In a match on your Quest".to_string(),
                _ => "Echo VR is running on your Quest".to_string(),
            }
        } else if let (false, Some(queue)) = (game.is_running(), self.servers.queue_line()) {
            queue
        } else if let (true, Some(since)) = (game.is_running(), self.game_since) {
            let mins = since.elapsed().as_secs() / 60;
            ctx.request_repaint_after(std::time::Duration::from_secs(20));
            // Which build: "Halloween 2018 is running", when the launcher can tell.
            let label = match self.running_version() {
                Some(v) => game.label().replacen("Echo VR", &v.name, 1),
                None => game.label(),
            };
            if mins == 0 {
                label
            } else {
                format!("{label}   ·   {mins} min")
            }
        } else if self.ours() && !game.is_running() {
            // PLAY was clicked: as Play's line says, not "not running".
            match &self.launch_note {
                Some(n) => format!("{n}…"),
                None => "Starting Echo VR…".into(),
            }
        } else if host_only {
            "This PC only runs game servers".to_string()
        } else {
            game.label()
        };
        let color = if notice
            .as_ref()
            .is_some_and(|(n, _)| n.kind == notices::Kind::Error)
        {
            design::DANGER
        } else if notice.is_some() || game.is_running() || quest_game.is_some() {
            design::QUEST_ON
        } else if busy {
            ctx.request_repaint_after(std::time::Duration::from_millis(50));
            style::mix(design::GREY, design::TEXT, style::pulse(ctx))
        } else {
            design::GREY
        };
        let x = dz(chip.right() + 12.0);
        // An alert while nothing more urgent is said here: a notice, a job.
        let quiet = notice.is_none() && self.jobs_in_order().is_empty();
        if quiet && alerts::strip(self, kit, x, dz(status_end), dz(bar.y + bar.h / 2.0)) {
            return;
        }
        let g = kit.spaced_fit(
            &status.to_uppercase(),
            design::din(13.8),
            color,
            dz(0.5),
            false,
            dz(status_end) - x,
        );
        let y = dz(bar.y + bar.h / 2.0) - g.size().y / 2.0;
        let max_w = dz(status_end) - x;
        // A notice cut short: all of it on hover.
        if let Some((n, _)) = &notice {
            let r = kit.rect(x, dz(bar.y), max_w, dz(bar.h));
            kit.hot("notice-text", r, false, &n.text);
        }
        kit.clipped(x, 0.0, max_w, dz(bar.bottom()), |kit| {
            kit.put(x, y, g);
        });
    }

    /// Opens the EchoVRCE page to sign in, coming back to `from` once that went through.
    pub(super) fn sign_in_from(&mut self, from: Page) {
        if from != Page::EchoVrce {
            self.back_after_sign_in = Some(from);
        }
        self.page = Page::EchoVrce;
    }

    /// Signed in: back to the page the sign-in was started from, and the upload that
    /// waited for it goes on.
    fn after_sign_in(&mut self) {
        if std::mem::take(&mut self.vrce.just_signed_in) {
            if let Some(p) = self.back_after_sign_in.take() {
                if self.page == Page::EchoVrce {
                    self.page = p;
                }
            }
        }
        if let Some(at) = self.upload_after_sign_in {
            if at.elapsed() > std::time::Duration::from_secs(15 * 60) {
                self.upload_after_sign_in = None;
            } else if settings::can_upload(self) && self.overlay.is_none() {
                self.upload_after_sign_in = None;
                settings::ask_upload(self);
            }
        }
    }

    /// Windows: another version picked while Echo VR is in SteamVR's library: the entry
    /// still starts the one before, so a notice offers to update it.
    fn library_follows(&mut self, _ctx: &egui::Context) {
        if !cfg!(windows) || self.demo || !self.state.revive_library {
            return;
        }
        let now = self.state.selected.clone();
        match &self.library_for {
            None => self.library_for = Some(now),
            Some(before) if *before != now => {
                self.library_for = Some(now);
                if !self.revive_missing() {
                    self.notify_with(
                        "SteamVR's library still starts the version picked before",
                        "Update it",
                        notices::Action::SteamVrLibrary,
                    );
                }
            }
            Some(_) => {}
        }
    }

    /// The notice shown now and how many wait (its time counted while the window is in
    /// front).
    fn notice_now(&mut self, ctx: &egui::Context) -> Option<(notices::Notice, usize)> {
        let focused = ctx.input(|i| i.viewport().focused) != Some(false);
        if let Some(wait) = self.notices.tick(std::time::Instant::now(), focused) {
            ctx.request_repaint_after(wait);
        }
        self.notices.current().map(|(n, more)| (n.clone(), more))
    }

    /// The EchoVRCE page's strip, where the status bar isn't: the notice shown, right-aligned
    /// between `start` and `end` around `cy` (design pixels). False when there is none.
    pub(super) fn header_notice(
        &mut self,
        kit: &mut Kit,
        ctx: &egui::Context,
        start: f32,
        end: f32,
        cy: f32,
    ) -> bool {
        let Some((n, more)) = self.notice_now(ctx) else {
            return false;
        };
        let end = self.notice_buttons(kit, ctx, &n, end, cy);
        let color = match n.kind {
            notices::Kind::Error => design::DANGER,
            notices::Kind::Info => design::QUEST_ON,
        };
        let g = kit.spaced_fit(
            &notice_text(&n, more).to_uppercase(),
            design::din(13.8),
            color,
            dz(0.5),
            false,
            dz(end - start),
        );
        let (x, y) = (dz(end) - g.size().x, dz(cy) - g.size().y / 2.0);
        let r = kit.rect(x, y, g.size().x, g.size().y);
        kit.hot("notice-text", r, false, &n.text);
        kit.put(x, y, g);
        true
    }

    /// A notice's button and close, right-aligned before `end` around `cy` (design
    /// pixels); returns where the text has to end.
    fn notice_buttons(
        &mut self,
        kit: &mut Kit,
        ctx: &egui::Context,
        n: &notices::Notice,
        end: f32,
        cy: f32,
    ) -> f32 {
        const H: f32 = 29.0;
        let y = dz(cy - H / 2.0);
        let mut end = end;
        if n.kind == notices::Kind::Error || n.action.is_some() {
            let x = end - H;
            if kit
                .button(
                    "notice-close",
                    dz(x),
                    y,
                    dz(H),
                    dz(H),
                    Tone::Dark,
                    Some(Icon::Close),
                    "",
                    true,
                    "Close",
                )
                .clicked
            {
                self.notices.next();
            }
            end = x - 8.0;
        }
        if let Some((label, action)) = &n.action {
            let w = kit.button_width(label, None, dz(H)) / dz(1.0) + 8.0;
            let x = end - w;
            let tone = match n.kind {
                notices::Kind::Error => Tone::Danger,
                notices::Kind::Info => Tone::Blue,
            };
            if kit
                .button(
                    "notice-action",
                    dz(x),
                    y,
                    dz(w),
                    dz(H),
                    tone,
                    None,
                    label,
                    true,
                    "",
                )
                .clicked
            {
                self.notices.next();
                self.notice_action(ctx, action.clone());
            }
            end = x - 12.0;
        }
        end
    }

    /// What a notice's button does.
    fn notice_action(&mut self, ctx: &egui::Context, action: notices::Action) {
        use notices::Action;
        match action {
            Action::Undo(w) => goback::ask(self, w),
            Action::UndoCard => goback::open(self, ctx),
            Action::UseNewest(key) => goback::use_newest(self, ctx, &key),
            Action::Update(found) => self.update_findings(ctx, found),
            Action::UpdateVersion(id) => self.queue_updates(ctx, vec![QueuedUpdate::Game(id)]),
            Action::Page(Page::EchoVrce) => self.sign_in_from(self.page),
            Action::Page(p) => self.page = p,
            Action::Play(id) => play::play_version(self, ctx, &id),
            Action::RestartGame => play::restart(self),
            Action::FixSteamEntry => setup::windows_steam(self, ctx, true),
            Action::SteamVrLibrary => setup::steamvr_library(self, ctx, true),
            Action::OpenUrl(url) => crate::core::platform::open_url(&url),
            Action::JoinInvite(id) => servers::join_invite(self, ctx, &id),
        }
    }
}

/// The "continue in your browser" dialog while a job waits on Discord's authorization.
/// A centred card for pages that are not built yet.
fn empty_state(kit: &mut Kit, icon: Icon, title: &str, text: &str) {
    let (x, y, w, h) = empty_panel(kit, icon, title, text);
    let cw = kit.chip_width("Coming soon");
    kit.chip(
        x + (w - cw) / 2.0,
        y + h - dz(62.0),
        "Coming soon",
        design::BLUE,
    );
}

/// [`empty_state`]'s panel with its icon, title and text, without the chip: its place
/// (x, y, w, h), for what goes at its foot.
fn empty_panel(kit: &mut Kit, icon: Icon, title: &str, text: &str) -> (f32, f32, f32, f32) {
    let (w, h) = (dz(780.0), dz(336.0));
    let x = X0 + (CW + kit.ex - w) / 2.0;
    let y = dz(300.0) + kit.ey / 2.0;
    kit.panel(x, y, w, h);
    let s = dz(60.0);
    let top = kit.rect(x + (w - s) / 2.0, y + dz(40.0), s, s).min;
    style::icon_at(kit.ui.painter(), icon, top, s, design::TEXT);
    let g = kit.spaced_galley(
        &title.to_uppercase(),
        design::conthrax(27.0),
        design::TEXT,
        dz(4.0),
        false,
    );
    let tx = x + (w - g.size().x) / 2.0;
    kit.put(tx, y + dz(122.0), g);
    let pad = dz(60.0);
    let paras = kit.caps_block(text, 17.0, design::BODY, w - 2.0 * pad);
    let mut ty = y + dz(180.0);
    for g in paras {
        let gx = x + (w - g.size().x) / 2.0;
        ty += kit.put(gx, ty, g).height();
    }
    (x, y, w, h)
}

/// Two made-up versions for UI snapshots.
fn demo_state() -> LauncherState {
    let mut s = LauncherState {
        imported: true,
        // Snapshots: ECHOVR_SNAPSHOTS_RAIL=1 takes every page with the rail unfolded.
        rail_open: std::env::var_os("ECHOVR_SNAPSHOTS_RAIL").is_some(),
        ..Default::default()
    };
    s.versions.push(InstalledVersion {
        id: "pc-latest".into(),
        name: "Echo VR (PC, latest)".into(),
        root: "C:/EchoVR/versions/pc-latest".into(),
        catalog_id: Some("pc-latest".into()),
        ..Default::default()
    });
    s.versions.push(InstalledVersion {
        id: "existing".into(),
        name: "Existing install".into(),
        root: "C:/Program Files/Oculus/Software/Software".into(),
        external: true,
        ..Default::default()
    });
    s.selected = Some("pc-latest".into());
    s.profile.windowed = false;
    s.quest_ip = Some("192.168.178.45".into());
    s
}

/// A notice's line: its text, and how many wait behind it.
fn notice_text(n: &notices::Notice, more: usize) -> String {
    match more {
        0 => n.text.clone(),
        m => format!("{}   ·   +{m} more", n.text),
    }
}

/// The Unuwufy button (while uwu mode is on): a real button, its right edge at design x
/// `right`, centred on design y `cy`, its own label and tip left as they are. Turns uwu
/// mode off. Returns its left edge (design pixels).
fn unuwufy_button(kit: &mut Kit, right: f32, cy: f32) -> f32 {
    const H: f32 = 31.0;
    let label = "Unuwufy";
    crate::ui::uwu::raw(|| {
        let w = kit.button_width(label, None, dz(H)) / dz(1.0) + 8.0;
        let x = right - w;
        if kit
            .button(
                "unuwufy",
                dz(x),
                dz(cy - H / 2.0),
                dz(w),
                dz(H),
                crate::ui::widgets::Tone::Blue,
                None,
                label,
                true,
                "Back to the launcher as it was",
            )
            .clicked
        {
            crate::ui::uwu::set(false);
            kit.ui.ctx().request_repaint();
        }
        x
    })
}

/// A rail icon: its page, where (design y), small (the community's and the plugins'),
/// and whether it scrolls (a plugin tab).
#[derive(Clone, Copy)]
struct RailRow {
    page: Page,
    icon: RailIcon,
    cy: f32,
    small: bool,
    scrolls: bool,
}

/// Where the rail's icons sit: their centres' design y.
#[derive(Debug, Clone, PartialEq)]
struct RailLayout {
    /// Play, Install, Mods, Servers.
    game: [f32; 4],
    /// The dividers over the community's pages and over the plugins.
    dividers: [f32; 2],
    /// EchoVRCE, Friends (small).
    community: [f32; 2],
    /// The first plugin tab's centre, not scrolled; the others follow `RAIL_PITCH` apart.
    first: f32,
    /// The plugin tabs' area (design y, top and bottom): they scroll within it.
    area: (f32, f32),
    /// How far they scroll (design pixels): 0 while they all fit.
    scroll_max: f32,
    /// The Plugins page, under the plugin tabs.
    hub: f32,
    settings: f32,
}

/// How far apart the small tabs are (design pixels): the community's, the plugins'.
const RAIL_PITCH: f32 = 56.0;

/// The rail's icons for `tabs` plugin tabs in a window `dy` design pixels taller than the
/// design. The design's spacing while they fit; with more, Play moves up first (from
/// 190 to 150), then the gaps shrink (the game's pages from 68 apart down to 56), and
/// then the plugin tabs scroll.
fn rail_layout(tabs: usize, dy: f32, host_only: bool) -> RailLayout {
    /// Play at the highest; as designed it is `DROP` lower.
    const PLAY: f32 = 150.0;
    const DROP: f32 = 40.0;
    /// From the Plugins page to Settings, at least.
    const ABOVE_SETTINGS: f32 = 72.0;
    // The gaps that give: Play→Install→Mods→Servers, Servers→divider→EchoVRCE,
    // Friends→divider→first plugin tab. As designed, and at the tightest.
    const NATURAL: [f32; 7] = [68.0, 68.0, 68.0, 44.0, 40.0, 40.0, 40.0];
    const TIGHT: [f32; 7] = [56.0, 56.0, 56.0, 36.0, 34.0, 34.0, 34.0];
    let settings = 1035.0 + dy.max(0.0);
    let natural: f32 = NATURAL.iter().sum();
    let tight: f32 = TIGHT.iter().sum();
    // Room for the gaps: all of it but Friends' row and the plugin tabs'.
    let room = settings - ABOVE_SETTINGS - PLAY - RAIL_PITCH - tabs as f32 * RAIL_PITCH;
    let drop = (room - natural).clamp(0.0, DROP);
    let give = ((room - tight) / (natural - tight)).clamp(0.0, 1.0);
    let gap = |i: usize| TIGHT[i] + (NATURAL[i] - TIGHT[i]) * give;
    let mut y = PLAY + drop;
    let mut game = [0.0; 4];
    for (i, g) in game.iter_mut().enumerate() {
        *g = y;
        if i < 3 {
            y += gap(i);
        }
    }
    let first_divider = y + gap(3);
    let community = [first_divider + gap(4), first_divider + gap(4) + RAIL_PITCH];
    let second_divider = community[1] + gap(5);
    // Host-only mode starts straight with the plugins' tabs where Play stands.
    let first = if host_only {
        PLAY
    } else {
        second_divider + gap(6)
    };
    // All of them, or as many as fit, scrolling.
    let hub = (first + tabs as f32 * RAIL_PITCH).min(settings - ABOVE_SETTINGS);
    let half = RAIL_PITCH / 2.0;
    RailLayout {
        game,
        dividers: [first_divider, second_divider],
        community,
        first,
        area: (first - half, hub - half),
        scroll_max: (first + tabs as f32 * RAIL_PITCH - hub).max(0.0),
        hub,
        settings,
    }
}

/// A tab's name in the unfolded rail, `room` wide: on two lines when it doesn't fit on
/// one (a plugin's name can be long), at the first of `sizes` (the others'); smaller only
/// when a word alone is too wide even so.
fn rail_name(
    kit: &Kit,
    title: &str,
    color: egui::Color32,
    room: f32,
    sizes: &[f32],
) -> Vec<std::sync::Arc<egui::Galley>> {
    let words: Vec<&str> = title.split_whitespace().collect();
    let line =
        |text: &str, size: f32| kit.label_galley(text, design::din(size), color, f32::INFINITY);
    for &size in sizes {
        let whole = line(title, size);
        if whole.size().x <= room {
            return vec![whole];
        }
        // Two lines: as many words on the first as fit, the rest on the second.
        for n in (1..words.len()).rev() {
            let first = line(&words[..n].join(" "), size);
            if first.size().x > room {
                continue;
            }
            let second = line(&words[n..].join(" "), size);
            if second.size().x <= room {
                return vec![first, second];
            }
            break;
        }
    }
    let smallest = sizes.last().copied().unwrap_or(15.0);
    vec![kit.label_galley(title, design::din(smallest), color, room)]
}

/// The built-in catalogue plus an older build that is not installed, for snapshots.
fn demo_catalog() -> Catalog {
    let mut c = Catalog::builtin();
    c.versions.push(VersionEntry {
        id: "pc-34.4".into(),
        name: "Echo VR 34.4 (PC)".into(),
        channel: "archive".into(),
        platform: Platform::Pc,
        url: "ready-at-dawn-echo-arena.zip".into(),
        size: Some(4_270_000_000),
        notes: "The last official build.".into(),
        summary: "The last official build".into(),
        ..Default::default()
    });
    c
}

/// Pure: the version whose run the crash safety net counts when the game is gone: none
/// when STOP ended it (on purpose, not a crash).
fn counted_run(version: Option<String>, stopped: bool) -> Option<String> {
    version.filter(|_| !stopped)
}

#[cfg(test)]
mod tests {
    use super::{clash, counted_run, Res};

    #[test]
    fn a_run_ended_with_stop_is_no_crash() {
        assert_eq!(
            counted_run(Some("pc-latest".into()), false).as_deref(),
            Some("pc-latest")
        );
        assert_eq!(counted_run(Some("pc-latest".into()), true), None);
        assert_eq!(counted_run(None, false), None);
    }

    /// The rail as designed while its plugin tabs fit, tighter with more, scrolling with
    /// more still, never into Settings, and a taller window gives room back.
    #[test]
    fn host_only_rail_starts_with_the_plugin_tabs() {
        let l = super::rail_layout(2, 0.0, true);
        assert_eq!(l.first, 150.0);
        assert_eq!(l.hub, 150.0 + 2.0 * super::RAIL_PITCH);
        assert_eq!(l.scroll_max, 0.0);
        assert!(l.hub < l.settings);
        // More tabs than fit scroll, as ever.
        assert!(super::rail_layout(20, 0.0, true).scroll_max > 0.0);
    }

    #[test]
    fn rail_layout_fits_the_tabs() {
        use super::{rail_layout, RAIL_PITCH};
        let base = rail_layout(0, 0.0, false);
        assert_eq!(base.game, [190.0, 258.0, 326.0, 394.0]);
        assert_eq!(base.dividers, [438.0, 574.0]);
        assert_eq!(base.community, [478.0, 534.0]);
        assert_eq!(base.first, 614.0);
        assert_eq!(
            rail_layout(5, 0.0, false).game,
            base.game,
            "five tabs fit as designed"
        );
        for dy in [0.0, 60.0, 200.0, 600.0] {
            for tabs in 0..=20 {
                let l = rail_layout(tabs, dy, false);
                for w in l.game.windows(2) {
                    assert!(w[1] - w[0] >= 56.0 - 1e-3, "{tabs} tabs, dy {dy}: {l:?}");
                }
                assert!(l.dividers[0] >= l.game[3] + 36.0 - 1e-3 && l.dividers[0] < l.community[0]);
                assert!(l.community[1] - l.community[0] >= RAIL_PITCH - 1e-3);
                assert!(l.dividers[1] > l.community[1] && l.dividers[1] < l.first);
                assert!(l.settings - l.hub >= 72.0 - 1e-3, "{tabs} tabs, dy {dy}");
                // The area holds the tabs that show; the rest is the scroll.
                let shown = l.area.1 - l.area.0;
                assert!(shown >= 0.0);
                let all = tabs as f32 * RAIL_PITCH;
                assert!(
                    (shown + l.scroll_max - all).abs() < 1e-3,
                    "{tabs}, {dy}: {l:?}"
                );
                assert!((l.hub - l.area.1 - RAIL_PITCH / 2.0).abs() < 1e-3);
            }
        }
        // With more, Play moves up first, then the gaps shrink: eight tabs at the top, then they scroll.
        assert_eq!(rail_layout(8, 0.0, false).game[0], 150.0);
        assert_eq!(rail_layout(8, 0.0, false).scroll_max, 0.0);
        assert!(rail_layout(9, 0.0, false).scroll_max > 0.0);
        assert_eq!(
            rail_layout(9, 300.0, false).scroll_max,
            0.0,
            "a taller window fits them"
        );
        assert_eq!(
            rail_layout(5, 300.0, false).game,
            base.game,
            "Play no lower when taller"
        );
    }

    fn v(id: &str) -> Res {
        Res::Version(id.into())
    }

    #[test]
    fn a_download_holds_only_its_version() {
        let install_beta = [v("pc-beta")];
        // The live build can be updated and modded meanwhile.
        assert!(!clash(&install_beta, &[v("pc-latest")]));
        assert!(!clash(&install_beta, &[v("pc-latest"), Res::Mods]));
        // ...but not the version being installed.
        assert!(clash(&install_beta, &[v("pc-beta"), Res::Mods]));
    }

    #[test]
    fn shared_things_wait_for_each_other() {
        // VR setup, the headset, the mods' downloads.
        assert!(clash(&[Res::Vr], &[Res::Vr, v("pc-latest")]));
        assert!(!clash(&[Res::Vr], &[v("pc-latest")]));
        assert!(clash(&[Res::Quest], &[Res::Quest]));
        assert!(!clash(&[Res::Quest], &[v("pc-latest"), Res::Vr]));
        assert!(clash(&[v("a"), Res::Mods], &[v("b"), Res::Mods]));
        // An event build's install sets up EchoRelay's files: another event build's setup
        // waits, the VR setup doesn't.
        assert!(clash(
            &[v("pc-event"), Res::Relay],
            &[Res::Relay, v("pc-event-2")]
        ));
        assert!(!clash(&[v("pc-event"), Res::Relay], &[Res::Vr]));
    }

    #[test]
    fn the_launcher_update_and_uninstall_wait_for_everything() {
        assert!(clash(&[Res::All], &[Res::Quest]));
        assert!(clash(&[v("pc-beta")], &[Res::All]));
    }
}
