//! Standalone Echo VR game server hosting powered by Echo-RS (`echo-rust-server`).
//!
//! Replaces client-based server hosting (`echovr.exe -server -headless` / nEVR) with
//! Echo-RS's all-Rust server binary, managed as a supervised background process
//! (`EchoVR_Launcher --server-host`) with graceful `drain` auto-updates, live match
//! inspection (`--status-file`), live stdin controls (`frame-hz`, `servers`, `drain`),
//! `.butter` replay recording & replay-bot uploads, Doctor checks, and desktop/Discord
//! webhook alerts.

pub mod autostart;
pub mod doctor;
pub mod notify;
pub mod proc;
pub mod replays;
pub mod status;
pub mod supervisor;
pub mod updater;

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::core::echovrce::{self, Tokens};
use crate::core::paths;

/// Background supervisor flag.
pub const FLAG: &str = "--server-host";
/// Where EchoVRCE's game servers register with the session of [`account_path`]'s account.
pub const UPSTREAM_ECHOVRCE: &str = "ws://g.echovrce.com:80/nevr";
/// Where they register with their host's Discord ID and password.
pub const UPSTREAM_PASSWORD: &str = "ws://g.echovrce.com:80/serverdb";
/// Supported Echo-RS simulation frame rates (strictly 120 Hz or 180 Hz).
#[allow(dead_code)]
pub const FRAME_RATES: [u16; 2] = [120, 180];
/// First UDP port by default; instance `i` uses `udp_port + i`.
pub const FIRST_PORT: u16 = 6792;
/// Maximum simultaneous game servers supported by Echo-RS.
pub const MAX_SERVERS: u16 = 128;

pub const MODES: &[(&str, &str)] = &[
    ("echo_arena", "Arena (public)"),
    ("echo_arena_private", "Arena (private)"),
    ("echo_arena_public_ai", "Arena vs AI"),
    ("echo_arena_practice", "Arena practice"),
    ("echo_combat", "Combat (public)"),
    ("echo_combat_private", "Combat (private)"),
    ("social_2.0", "Social lobby"),
    ("social_2.0_private", "Social lobby (private)"),
];

pub const MAPS: &[(&str, &str)] = &[
    ("mpl_arena_a", "Arena"),
    ("mpl_lobby_b2", "Lobby"),
    ("mpl_combat_dyson", "Dyson"),
    ("mpl_combat_combustion", "Combustion"),
    ("mpl_combat_fission", "Fission"),
    ("mpl_combat_gauss", "Gauss"),
];

/// Root folder for Server Host data: `<data>/server-host`.
pub fn dir() -> PathBuf {
    paths::data_dir().join("server-host")
}

pub fn config_path() -> PathBuf {
    dir().join("config.json")
}

/// The account the servers are signed in to (`--account-file`): Echo-RS renews its session
/// and writes the file again.
pub fn account_path() -> PathBuf {
    dir().join("echovrce-account.json")
}

pub fn guilds_path() -> PathBuf {
    dir().join("echovrce-account-guilds.json")
}

pub fn live_status_path() -> PathBuf {
    dir().join("server-status.json")
}

pub fn data_dir() -> PathBuf {
    dir().join("server-data")
}

pub fn logs_dir() -> PathBuf {
    dir().join("logs")
}

pub fn bin_dir() -> PathBuf {
    dir().join("bin")
}

pub fn server_exe_name() -> &'static str {
    if cfg!(windows) {
        "echo-rust-server.exe"
    } else {
        "echo-rust-server"
    }
}

/// Locates the managed `echo-rust-server` executable (or debug override `ECHORS_BINARY`).
pub fn server_binary() -> Option<PathBuf> {
    #[cfg(debug_assertions)]
    if let Ok(p) = std::env::var("ECHORS_BINARY") {
        let path = PathBuf::from(p);
        if path.is_file() {
            return Some(path);
        }
    }
    let managed = bin_dir().join(server_exe_name());
    managed.is_file().then_some(managed)
}

/// Atomically writes sensitive files with owner-only permissions (`0600` on Unix).
pub fn write_private(path: &Path, data: &[u8]) -> Result<()> {
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d).with_context(|| format!("create {}", d.display()))?;
    }
    let part = path.with_extension("part");
    std::fs::write(&part, data).with_context(|| format!("write {}", part.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&part, std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(&part, path).with_context(|| format!("replace {}", path.display()))
}

// ---- Secrets (EchoVRCE password, pasted config JSON & Discord webhook) ----

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Secrets {
    pub config_json: String,
    pub webhook: String,
    /// The EchoVRCE password of [`Config::discord_id`]'s account.
    pub password: String,
}

impl std::fmt::Debug for Secrets {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Secrets")
            .field(
                "config_json",
                &(!self.config_json.is_empty()).then_some("…"),
            )
            .field("webhook", &(!self.webhook.is_empty()).then_some("…"))
            .field("password", &(!self.password.is_empty()).then_some("…"))
            .finish()
    }
}

pub mod secrets {
    //! Stores sensitive Server Host fields (EchoVRCE password, pasted config JSON and Discord webhook URL) in
    //! Windows Credential Manager, or an owner-only file on Unix/fallback.
    use super::Secrets;
    use anyhow::Result;

    #[cfg(windows)]
    const SERVICE: &str = "EchoVR Launcher";
    #[cfg(windows)]
    const ACCOUNT: &str = "server-host-v2";

    fn file() -> std::path::PathBuf {
        super::dir().join("secrets.json")
    }

    #[cfg(windows)]
    fn entry() -> Option<keyring::Entry> {
        if cfg!(test) {
            return None;
        }
        keyring::Entry::new(SERVICE, ACCOUNT).ok()
    }

    pub fn load() -> Secrets {
        #[cfg(windows)]
        if let Some(json) = entry().and_then(|e| e.get_password().ok()) {
            return serde_json::from_str(&json).unwrap_or_default();
        }
        std::fs::read_to_string(file())
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default()
    }

    pub fn save(s: &Secrets) -> Result<()> {
        let json = serde_json::to_string(s)?;
        #[cfg(windows)]
        if let Some(e) = entry() {
            if e.set_password(&json).is_ok() {
                let _ = std::fs::remove_file(file());
                return Ok(());
            }
        }
        super::write_private(&file(), json.as_bytes())
    }
}

// ---- Config types ----

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SignIn {
    /// EchoVRCE, with a linked account ([`Config::linked`]) or a Discord ID and password.
    #[default]
    Discord,
    /// Pasted Nakama or EchoRelay `config.json` (or bare `ws://` / `wss://` ServerDB URL).
    Config,
    /// Standalone LAN server (`--backend builtin`).
    Builtin,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ModeChoice {
    #[default]
    All,
    OnlyOne,
    Exclude,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum CheatChecks {
    Enforce,
    #[default]
    #[serde(other)]
    Log,
}

impl CheatChecks {
    pub fn arg(self) -> &'static str {
        match self {
            CheatChecks::Log => "log",
            CheatChecks::Enforce => "enforce",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Alerts {
    pub desktop: bool,
    /// Stored in [`secrets`], never written in plaintext `config.json`.
    #[serde(skip)]
    pub webhook: String,
}

impl Default for Alerts {
    fn default() -> Self {
        Alerts {
            desktop: true,
            webhook: String::new(),
        }
    }
}

/// Complete Echo-RS server hosting configuration (`<data>/server-host/config.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub sign_in: SignIn,
    /// The account the servers are signed in to with a code ([`account_path`]).
    #[serde(skip)]
    pub linked: Option<AccountOnFile>,
    /// Without one: the Discord ID of the EchoVRCE account the servers register as.
    pub discord_id: String,
    /// That account's EchoVRCE password (stored in [`secrets`]).
    #[serde(skip)]
    pub password: String,
    /// Pasted `config.json` or bare `ws://` URL (stored in [`secrets`]).
    #[serde(skip)]
    pub config_json: String,
    /// Bind address for standalone LAN mode (`--backend builtin`).
    pub builtin_bind: String,
    /// Simultaneous game servers (1–128).
    pub server_count: u16,
    /// First UDP port; instance `N` uses `udp_port + N`.
    pub udp_port: u16,
    /// Simulation tick rate: strictly `120` or `180` Hz.
    pub frame_hz: u16,
    pub mode_choice: ModeChoice,
    pub only_mode: String,
    pub excluded_modes: Vec<String>,
    pub excluded_maps: Vec<String>,
    /// Region(s) to register under, comma-separated (`default` = public pool).
    pub region: String,
    /// Discord guild IDs to host for, comma-separated (empty = all guilds with host role).
    pub guilds: String,
    /// Public matchmaking enabled; when false, passes `--allocate-only`.
    pub public_matchmaking: bool,
    /// Use playit.gg tunnels (`--public-addr` + `--no-upnp`).
    pub use_playit: bool,
    /// Tunnel addresses (`host:port` or `host:first-last`), comma or newline separated.
    pub playit_tunnels: String,
    /// Optional explicit public IP override (empty = auto-detect).
    pub public_ip: String,
    /// Request automatic UPnP port forwarding when not using playit.gg.
    pub upnp: bool,
    /// Answer EchoCombat VeilNet packets (false passes `--no-veilnet`).
    pub echo_combat: bool,
    /// Event-driven player updates (`--drive event`).
    pub faster_player_updates: bool,
    /// Allow up to 8v8 matches (`--allow-8v8`).
    pub allow_8v8: bool,
    /// Enable verbose `echo_rust_server=debug` logging via `ERS_LOG`.
    pub debug_logging: bool,
    pub cheat_checks: CheatChecks,
    pub replays: replays::Replays,
    /// Automatically check GitHub and drain-update Echo-RS.
    pub auto_update: bool,
    pub alerts: Alerts,
    /// Persisted desired run state (used by `--server-host` autostart at login).
    pub want_running: bool,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            sign_in: SignIn::Discord,
            linked: None,
            discord_id: String::new(),
            password: String::new(),
            config_json: String::new(),
            builtin_bind: "0.0.0.0:7777".into(),
            server_count: 4,
            udp_port: FIRST_PORT,
            frame_hz: 120,
            mode_choice: ModeChoice::All,
            only_mode: "echo_arena".into(),
            excluded_modes: Vec::new(),
            excluded_maps: Vec::new(),
            region: "default".into(),
            guilds: String::new(),
            public_matchmaking: true,
            use_playit: false,
            playit_tunnels: String::new(),
            public_ip: String::new(),
            upnp: true,
            echo_combat: true,
            faster_player_updates: true,
            allow_8v8: false,
            debug_logging: false,
            cheat_checks: CheatChecks::Log,
            replays: replays::Replays::default(),
            auto_update: true,
            alerts: Alerts::default(),
            want_running: false,
        }
    }
}

/// The Server host's settings up to 0.13 (`servers.json`), when its servers ran nEVR.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct OldConfig {
    servers: Vec<OldServer>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct OldServer {
    port: u16,
    regions: String,
    guilds: String,
    tick_rate: u32,
}

/// Pure: the settings for Echo-RS that host what the old servers in `text` (`servers.json`)
/// did: as many, from their lowest port on, for all their regions and guilds. `None` when
/// there were none.
fn from_old(text: &str) -> Option<Config> {
    let old: OldConfig = serde_json::from_str(text).ok()?;
    let port = old.servers.iter().map(|s| s.port).min()?;
    let all = |of: fn(&OldServer) -> &str| {
        let mut out: Vec<String> = Vec::new();
        for v in old.servers.iter().flat_map(|s| of(s).split(',')) {
            let v = v.trim().to_string();
            if !v.is_empty() && !out.contains(&v) {
                out.push(v);
            }
        }
        out.join(",")
    };
    // One that names no guild hosted for every guild: so does the whole host.
    let guilds = if old.servers.iter().any(|s| s.guilds.trim().is_empty()) {
        String::new()
    } else {
        all(|s| &s.guilds)
    };
    let regions = all(|s| &s.regions);
    let new = Config {
        server_count: old.servers.len().min(MAX_SERVERS as usize) as u16,
        udp_port: port,
        frame_hz: if old.servers.iter().any(|s| s.tick_rate >= 180) {
            180
        } else {
            120
        },
        region: if regions.is_empty() {
            Config::default().region
        } else {
            regions
        },
        guilds,
        ..Config::default()
    };
    Some(new.normalized())
}

/// The old Server host's servers (up to 0.13) end, and what they hosted becomes Rust Server
/// Host's settings, unless it has its own already. They aren't started: the host signs in
/// and starts them there. `servers.json` stays, with every server stopped, which is also
/// how a supervisor of the old launcher that still runs is told to end them.
pub fn take_over_old() {
    let old = dir().join("servers.json");
    let Ok(text) = std::fs::read_to_string(&old) else {
        return;
    };
    if !config_path().is_file() {
        if let Some(c) = from_old(&text) {
            match c.save_to(&config_path()) {
                Ok(()) => tracing::info!("server host: took over the old servers' settings"),
                Err(e) => tracing::warn!("server host: old settings not taken over: {e:#}"),
            }
        }
    }
    if let Some(stopped) = all_stopped(&text) {
        if let Err(e) = std::fs::write(&old, stopped) {
            tracing::warn!("server host: old servers not stopped: {e}");
        }
    }
}

/// Pure: `servers.json` with every server's `run` off; `None` when none was on.
fn all_stopped(text: &str) -> Option<String> {
    let mut v: Value = serde_json::from_str(text).ok()?;
    let mut any = false;
    for s in v.get_mut("servers")?.as_array_mut()? {
        if s.get("run").and_then(Value::as_bool) == Some(true) {
            s["run"] = false.into();
            any = true;
        }
    }
    any.then(|| serde_json::to_string_pretty(&v).ok())?
}

/// Pure: enforces the two allowed frame rates (`120` Hz or `180` Hz).
pub fn normalize_frame_hz(hz: u16) -> u16 {
    if hz == 180 {
        180
    } else {
        120
    }
}

/// Parsed backend connection state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackendState {
    Empty,
    Bad(String),
    Ok(String),
}

impl Config {
    pub fn load() -> Config {
        let mut cfg = Self::load_from(&config_path());
        let sec = secrets::load();
        cfg.config_json = sec.config_json;
        cfg.alerts.webhook = sec.webhook;
        cfg.password = sec.password;
        cfg.linked = account_on_file();
        cfg
    }

    pub fn load_from(path: &Path) -> Config {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|t| serde_json::from_str::<Config>(&t).ok())
            .map(Config::normalized)
            .unwrap_or_default()
    }

    pub fn normalized(mut self) -> Config {
        self.frame_hz = normalize_frame_hz(self.frame_hz);
        self.server_count = self.server_count.clamp(1, MAX_SERVERS);
        if self.udp_port < 1024 {
            self.udp_port = FIRST_PORT;
        }
        if self.builtin_bind.trim().is_empty() {
            self.builtin_bind = "0.0.0.0:7777".into();
        }
        if self.only_mode.is_empty() {
            self.only_mode = "echo_arena".into();
        }
        self
    }

    pub fn save(&self) -> Result<()> {
        let clean = self.clone().normalized();
        clean.save_to(&config_path())?;
        secrets::save(&Secrets {
            config_json: clean.config_json,
            webhook: clean.alerts.webhook,
            password: clean.password,
        })
    }

    pub fn save_to(&self, path: &Path) -> Result<()> {
        let clean = self.clone().normalized();
        if let Some(d) = path.parent() {
            std::fs::create_dir_all(d).with_context(|| format!("create {}", d.display()))?;
        }
        let part = path.with_extension("json.part");
        std::fs::write(&part, serde_json::to_string_pretty(&clean)?)
            .with_context(|| format!("write {}", part.display()))?;
        std::fs::rename(&part, path).with_context(|| format!("replace {}", path.display()))
    }

    /// Parsed playit.gg tunnel addresses (`None` when playit.gg is off).
    pub fn tunnels(&self) -> Option<std::result::Result<Vec<String>, String>> {
        self.use_playit.then(|| parse_tunnels(&self.playit_tunnels))
    }

    /// Effective number of simultaneous game servers (capped by playit.gg tunnel count).
    pub fn effective_server_count(&self) -> u16 {
        let wanted = self.server_count.clamp(1, MAX_SERVERS);
        match self.tunnels() {
            Some(Ok(t)) if !t.is_empty() => wanted.min(t.len() as u16),
            _ => wanted,
        }
    }

    pub fn udp_last(&self) -> u32 {
        u32::from(self.udp_port) + u32::from(self.effective_server_count()) - 1
    }

    pub fn udp_ports(&self) -> Vec<u16> {
        let count = self.effective_server_count();
        (0..count)
            .filter_map(|i| self.udp_port.checked_add(i))
            .collect()
    }

    /// The EchoVRCE account the servers register as: the linked one, else the Discord ID
    /// once there is a password for it too.
    pub fn account(&self) -> Option<AccountOnFile> {
        self.linked.clone().or_else(|| {
            let discord_id = echovrce::discord_id(&self.discord_id)?;
            (!self.password.is_empty()).then(|| AccountOnFile {
                username: String::new(),
                discord_id,
            })
        })
    }

    /// Where Echo-RS registers its servers. It can hold a password: it is handed over as
    /// `ERS_UPSTREAM`, never as an argument (any program can read those).
    pub fn upstream(&self) -> Result<Option<String>> {
        match self.sign_in {
            SignIn::Builtin => Ok(None),
            SignIn::Discord => {
                let account = self
                    .account()
                    .context("Sign the servers in to EchoVRCE first.")?;
                if self.linked.is_some() {
                    return Ok(Some(UPSTREAM_ECHOVRCE.into()));
                }
                let id = account.discord_id;
                let password: String =
                    url::form_urlencoded::byte_serialize(self.password.as_bytes()).collect();
                Ok(Some(format!(
                    "{UPSTREAM_PASSWORD}?discordid={id}&password={password}"
                )))
            }
            SignIn::Config => match self.parse_backend() {
                BackendState::Ok(u) => Ok(Some(u)),
                BackendState::Empty => bail!("No backend config pasted."),
                BackendState::Bad(e) => bail!("{e}"),
            },
        }
    }

    /// Checks whether the selected connection mode is ready.
    pub fn parse_backend(&self) -> BackendState {
        match self.sign_in {
            SignIn::Discord => {
                if self.account().is_some() {
                    BackendState::Ok(UPSTREAM_ECHOVRCE.into())
                } else {
                    BackendState::Empty
                }
            }
            SignIn::Builtin => {
                let bind = self.builtin_bind.trim();
                if bind.parse::<std::net::SocketAddr>().is_ok() {
                    BackendState::Ok(bind.to_string())
                } else {
                    BackendState::Bad(format!(
                        "Standalone bind address {bind:?} must be IP:port (for example 0.0.0.0:7777)."
                    ))
                }
            }
            SignIn::Config => {
                let t = self.config_json.trim();
                if t.is_empty() {
                    return BackendState::Empty;
                }
                if t.starts_with("ws://") || t.starts_with("wss://") {
                    return BackendState::Ok(t.to_string());
                }
                match serde_json::from_str::<Value>(t) {
                    Err(e) => BackendState::Bad(format!("Not valid JSON: {e}")),
                    Ok(v) => match v
                        .get("serverdb_host")
                        .and_then(Value::as_str)
                        .map(str::trim)
                    {
                        Some(s) if !s.is_empty() => BackendState::Ok(s.to_string()),
                        _ => BackendState::Bad("The config has no \"serverdb_host\".".into()),
                    },
                }
            }
        }
    }

    /// Extracts optional `loginservice_host` from a pasted config.json.
    pub fn login_url(&self) -> Option<String> {
        if self.sign_in != SignIn::Config {
            return None;
        }
        let v: Value = serde_json::from_str(self.config_json.trim()).ok()?;
        let s = v.get("loginservice_host")?.as_str()?.trim();
        (!s.is_empty()).then(|| s.to_string())
    }

    /// Blocking configuration issues shown before Start.
    pub fn problems(&self, has_binary: bool) -> Vec<String> {
        let mut out = Vec::new();
        if !has_binary {
            out.push("Echo-RS server binary isn't downloaded yet.".into());
        }
        match self.parse_backend() {
            BackendState::Empty if self.sign_in == SignIn::Discord => {
                out.push(
                    "Sign the servers in to EchoVRCE, or choose another connection mode.".into(),
                );
            }
            BackendState::Empty => out.push("Paste your backend config.json.".into()),
            BackendState::Bad(e) => out.push(e),
            BackendState::Ok(_) => {}
        }
        match self.tunnels() {
            Some(Ok(t)) if t.is_empty() => {
                out.push("Paste your playit.gg tunnel address, or turn playit.gg off.".into());
            }
            Some(Err(e)) => out.push(format!("playit.gg: {e}")),
            _ => {}
        }
        if self.udp_port < 1024 {
            out.push("First UDP port must be 1024 or higher.".into());
        } else if self.udp_last() > 65535 {
            out.push("The UDP ports run past 65535.".into());
        }
        if self.mode_choice == ModeChoice::Exclude && self.excluded_modes.len() >= MODES.len() {
            out.push("Every game mode is excluded.".into());
        }
        out
    }

    /// Builds the CLI arguments for `echo-rust-server` ([`Config::upstream`] goes with them).
    /// Never passes `--balance` or `ERS_REPLAY_KEY`.
    pub fn args(
        &self,
        hub_port: u16,
        linked_replay: Option<&replays::Linked>,
    ) -> Result<Vec<String>> {
        let count = self.effective_server_count();
        let hz = normalize_frame_hz(self.frame_hz);
        let mut a = Vec::new();

        match self.sign_in {
            SignIn::Discord => {
                a.extend([
                    "--backend".into(),
                    "echorelay".into(),
                    "--bind".into(),
                    format!("127.0.0.1:{hub_port}"),
                ]);
                if self.linked.is_some() {
                    a.extend([
                        "--account-file".into(),
                        account_path().display().to_string(),
                    ]);
                }
            }
            SignIn::Config => {
                a.extend([
                    "--backend".into(),
                    "echorelay".into(),
                    "--bind".into(),
                    format!("127.0.0.1:{hub_port}"),
                ]);
                if let Some(login) = self.login_url() {
                    a.extend(["--login-url".into(), login]);
                }
            }
            SignIn::Builtin => {
                let bind = match self.parse_backend() {
                    BackendState::Ok(b) => b,
                    BackendState::Bad(e) => bail!("{e}"),
                    BackendState::Empty => "0.0.0.0:7777".into(),
                };
                a.extend([
                    "--backend".into(),
                    "builtin".into(),
                    "--bind".into(),
                    bind,
                    "--data-dir".into(),
                    data_dir().display().to_string(),
                ]);
            }
        }

        a.extend([
            "--udp-port".into(),
            self.udp_port.to_string(),
            "--max-instances".into(),
            count.to_string(),
            "--min-idle".into(),
            count.to_string(),
            "--frame-hz".into(),
            hz.to_string(),
        ]);

        if self.sign_in != SignIn::Builtin {
            let region = if self.region.trim().is_empty() {
                "default"
            } else {
                self.region.trim()
            };
            a.extend(["--region".into(), region.into()]);

            let guilds = guild_ids(&self.guilds);
            if !guilds.is_empty() {
                a.extend(["--guilds".into(), guilds.join(",")]);
            }
            if !self.public_matchmaking {
                a.push("--allocate-only".into());
            }
        }

        match self.tunnels() {
            Some(Ok(t)) if !t.is_empty() => {
                a.extend(["--public-addr".into(), t.join(","), "--no-upnp".into()]);
            }
            _ => {
                if !self.public_ip.trim().is_empty() {
                    a.extend(["--public-ip".into(), self.public_ip.trim().into()]);
                }
                if !self.upnp {
                    a.push("--no-upnp".into());
                }
            }
        }

        match self.mode_choice {
            ModeChoice::All => {}
            ModeChoice::OnlyOne => a.extend(["--only-modes".into(), self.only_mode.clone()]),
            ModeChoice::Exclude if !self.excluded_modes.is_empty() => {
                a.extend(["--exclude-modes".into(), self.excluded_modes.join(",")]);
            }
            ModeChoice::Exclude => {}
        }

        if !self.excluded_maps.is_empty() {
            a.extend(["--exclude-maps".into(), self.excluded_maps.join(",")]);
        }
        if !self.echo_combat {
            a.push("--no-veilnet".into());
        }
        a.extend(["--cheat-checks".into(), self.cheat_checks.arg().into()]);
        if self.faster_player_updates {
            a.extend(["--drive".into(), "event".into()]);
        }
        if self.allow_8v8 {
            a.push("--allow-8v8".into());
        }

        a.extend([
            "--status-file".into(),
            live_status_path().display().to_string(),
        ]);
        a.extend(replays::args(&self.replays, linked_replay));
        Ok(a)
    }
}

// ---- Account & Guild helpers ----

/// An EchoVRCE account the servers register as.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AccountOnFile {
    pub username: String,
    pub discord_id: String,
}

impl AccountOnFile {
    /// What to call it: its name, else its Discord ID.
    pub fn name(&self) -> String {
        match self.username.is_empty() {
            true => format!("Discord ID {}", self.discord_id),
            false => self.username.clone(),
        }
    }
}

/// Reads the EchoVRCE account file that `echo-rust-server --account-file` uses.
pub fn account_on_file() -> Option<AccountOnFile> {
    let v: Value = serde_json::from_str(&std::fs::read_to_string(account_path()).ok()?).ok()?;
    v.get("refresh_token")?.as_str().filter(|t| !t.is_empty())?;
    let s = |k: &str| {
        v.get(k)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    Some(AccountOnFile {
        username: s("username"),
        discord_id: s("discord_id"),
    })
}

/// Writes an EchoVRCE device-auth token pair into `echovrce-account.json` in the exact
/// format `echo-rust-server --account-file` expects (refresh token only, never session JWT).
pub fn save_account_from_tokens(tokens: &Tokens) -> Result<AccountOnFile> {
    let Some(refresh) = tokens.refresh_token.as_deref().filter(|t| !t.is_empty()) else {
        bail!("EchoVRCE's sign-in has no refresh token: the server couldn't keep it renewed.");
    };
    let claims = echovrce::jwt_claims(&tokens.token);
    let mut username = claims
        .get("usn")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let mut discord_id = claims
        .pointer("/vrs/did")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    if username.is_empty() || discord_id.is_empty() {
        if let Ok(acc) = echovrce::account(&tokens.token) {
            if username.is_empty() {
                username = acc.username;
            }
            if discord_id.is_empty() {
                discord_id = acc.discord_id;
            }
        }
    }
    let body = json!({
        "refresh_token": refresh,
        "discord_id": discord_id,
        "username": username,
    });
    write_private(&account_path(), body.to_string().as_bytes())?;
    // One account at a time: the password's goes.
    let mut cfg = Config::load();
    cfg.discord_id.clear();
    cfg.password.clear();
    cfg.sign_in = SignIn::Discord;
    cfg.save()?;
    let _ = std::fs::remove_file(guilds_path());
    Ok(AccountOnFile {
        username,
        discord_id,
    })
}

/// Mints a dedicated device session from the launcher's own EchoVRCE sign-in and saves it
/// for `echo-rust-server` (so rotating the server's refresh token never signs out the launcher).
pub fn link_from_launcher_account() -> Result<AccountOnFile> {
    let Some(mine) = echovrce::store::load() else {
        bail!("Sign in on the EchoVRCE page first.");
    };
    let mine = echovrce::ensure(&mine)?.unwrap_or(mine);
    let linked = echovrce::link_device(&mine.token)?;
    save_account_from_tokens(&linked)
}

/// The Discord ID of the launcher's own EchoVRCE sign-in, to suggest for the servers.
pub fn launcher_discord_id() -> Option<String> {
    let session = echovrce::store::load()?;
    let claims = echovrce::jwt_claims(&session.token);
    echovrce::discord_id(claims.pointer("/vrs/did")?.as_str()?)
}

/// Forgets the account the servers register as, with its guild list.
pub fn sign_out_account() -> Result<()> {
    let mut cfg = Config::load();
    cfg.discord_id.clear();
    cfg.password.clear();
    let _ = std::fs::remove_file(account_path());
    let _ = std::fs::remove_file(guilds_path());
    cfg.save()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Guild {
    pub id: String,
    pub name: String,
    pub host: bool,
}

pub fn guilds_on_file() -> Option<Vec<Guild>> {
    serde_json::from_str(&std::fs::read_to_string(guilds_path()).ok()?).ok()
}

/// Runs `echo-rust-server --account-file <path> --list-guilds` to refresh the guild list.
/// Refuses to run while `echo-rust-server` is running to prevent refresh-token rotation races.
pub fn refresh_guilds() -> Result<Vec<Guild>> {
    if supervisor::is_server_running() {
        bail!(
            "Stop the server before refreshing guilds (running servers refresh guilds on start)."
        );
    }
    let exe = server_binary().context("Download Echo-RS first before listing guilds.")?;
    if account_on_file().is_none() {
        bail!("Sign in to EchoVRCE first.");
    }
    let out = crate::core::process::command(&exe)
        .args([
            "--account-file",
            &account_path().display().to_string(),
            "--list-guilds",
        ])
        .current_dir(dir())
        .env("NO_COLOR", "1")
        .env("ERS_LOG", "warn")
        .stdin(std::process::Stdio::null())
        .output()
        .context("couldn't run echo-rust-server to list guilds")?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    if !out.status.success() || !stdout.lines().any(|l| l.starts_with("GUILDS ")) {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let text = format!("{stdout}{stderr}");
        let last = text
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("no details")
            .trim();
        // Since EchoVRCE's new servers of December 2026, where Echo-RS 0.8.4 asks.
        if text.contains("EchoVRCE answered 404") {
            bail!("EchoVRCE doesn't list guilds for servers at the moment. Your servers host for all guilds where you have the server host role; to choose some, enter their IDs below.");
        }
        bail!(
            "Couldn't list your guilds: {}",
            last.chars().take(200).collect::<String>()
        );
    }
    Ok(guilds_on_file().unwrap_or_default())
}

// ---- Pure parsers & redaction ----

/// Pure: parses comma/space/newline separated numeric Discord guild IDs, deduplicated.
pub fn guild_ids(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for g in text.split([',', ' ', '\n', '\r', '\t']).map(str::trim) {
        if !g.is_empty() && g.bytes().all(|b| b.is_ascii_digit()) && !out.iter().any(|x| x == g) {
            out.push(g.to_string());
        }
    }
    out
}

/// Pure: parses playit.gg tunnel addresses (`host:port` or `host:first-last`), up to 128 ports.
pub fn parse_tunnels(text: &str) -> std::result::Result<Vec<String>, String> {
    let mut out = Vec::new();
    for g in text
        .split([',', ' ', '\n', '\r', '\t', ';'])
        .map(str::trim)
        .filter(|g| !g.is_empty())
    {
        let g = g.trim_start_matches("udp://");
        let Some((host, ports)) = g.rsplit_once(':') else {
            return Err(format!(
                "\"{g}\" needs a port: copy the whole address, like name.gl.at.ply.gg:41234"
            ));
        };
        if host.is_empty() || host.contains(['/', '&', '?', '#', '=']) {
            return Err(format!("\"{g}\" isn't an address"));
        }
        let port = |p: &str| p.trim().parse::<u16>().ok().filter(|&p| p > 0);
        let (a, b) = match ports.split_once('-') {
            Some((a, b)) => (port(a), port(b)),
            None => (port(ports), port(ports)),
        };
        let (Some(a), Some(b)) = (a, b) else {
            return Err(format!("\"{ports}\" in \"{g}\" isn't a port"));
        };
        if b < a || b - a >= MAX_SERVERS {
            return Err(format!(
                "the port range in \"{g}\" must go upwards and hold at most {MAX_SERVERS} ports"
            ));
        }
        out.extend((a..=b).map(|p| format!("{host}:{p}")));
    }
    Ok(out)
}

/// Pure: redacts sensitive query parameters (`password`, `api_key`, `token`, `key`, `auth`)
/// in a single token/URL.
pub fn redact(url: &str) -> String {
    let Some((base, q)) = url.split_once('?') else {
        return url.to_string();
    };
    let parts: Vec<String> = q
        .split('&')
        .map(|kv| match kv.split_once('=') {
            Some((k, _))
                if ["password", "api_key", "token", "key", "auth"]
                    .contains(&k.to_ascii_lowercase().as_str()) =>
            {
                format!("{k}=•••")
            }
            _ => kv.to_string(),
        })
        .collect();
    format!("{base}?{}", parts.join("&"))
}

/// Pure: redacts sensitive query values across an entire log line.
pub fn redact_line(line: &str) -> String {
    line.split(' ').map(redact).collect::<Vec<_>>().join(" ")
}

// ---- High-level controls for UI & uninstall ----

/// Persists `want_running = true`, starts the background supervisor if needed, and sends Start.
pub fn start_server(cfg: &mut Config) -> Result<()> {
    cfg.want_running = true;
    cfg.save()?;
    supervisor::ensure_running()?;
    status::send(&status::Command::Start)
}

/// Persists `want_running = false` and asks the supervisor to stop Echo-RS.
pub fn stop_server(cfg: &mut Config) -> Result<()> {
    cfg.want_running = false;
    cfg.save()?;
    if supervisor::alive() {
        status::send(&status::Command::Stop)?;
    }
    Ok(())
}

/// Persists `want_running = false` and asks the supervisor to drain active matches then stop.
pub fn drain_server(cfg: &mut Config) -> Result<()> {
    cfg.want_running = false;
    cfg.save()?;
    if supervisor::alive() {
        status::send(&status::Command::Drain)?;
    }
    Ok(())
}

/// Stops the background supervisor completely (used during launcher uninstall).
pub fn stop_background() -> Result<()> {
    let mut cfg = Config::load();
    cfg.want_running = false;
    let _ = cfg.save();
    if supervisor::alive() {
        status::send(&status::Command::Quit)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cheat_checks_are_strictly_log_or_enforce() {
        assert_eq!(
            serde_json::from_str::<CheatChecks>("\"off\"").unwrap(),
            CheatChecks::Log
        );
        assert_eq!(
            serde_json::from_str::<CheatChecks>("\"log\"").unwrap(),
            CheatChecks::Log
        );
        assert_eq!(
            serde_json::from_str::<CheatChecks>("\"enforce\"").unwrap(),
            CheatChecks::Enforce
        );
        let cfg: Config = serde_json::from_str(r#"{"cheat_checks":"off"}"#).unwrap();
        assert_eq!(cfg.cheat_checks, CheatChecks::Log);
        assert_eq!(cfg.cheat_checks.arg(), "log");
    }

    #[test]
    fn frame_hz_is_strictly_120_or_180() {
        assert_eq!(normalize_frame_hz(120), 120);
        assert_eq!(normalize_frame_hz(180), 180);
        assert_eq!(normalize_frame_hz(90), 120);
        assert_eq!(normalize_frame_hz(240), 120);
        assert_eq!(normalize_frame_hz(0), 120);

        let cfg = Config {
            frame_hz: 144,
            ..Default::default()
        }
        .normalized();
        assert_eq!(cfg.frame_hz, 120);
    }

    #[test]
    fn guilds_playit_and_args_generation() {
        assert_eq!(guild_ids("111, 222,111 x\n333"), vec!["111", "222", "333"]);
        assert_eq!(
            parse_tunnels("a.gl.at.ply.gg:41234,\n 1.2.3.4:5000-5001").unwrap(),
            ["a.gl.at.ply.gg:41234", "1.2.3.4:5000", "1.2.3.4:5001"]
        );
        assert!(parse_tunnels("a.gl.at.ply.gg").is_err());
        assert!(parse_tunnels("a:x").is_err());

        let cfg = Config {
            sign_in: SignIn::Config,
            config_json: r#"{"serverdb_host":"ws://h/serverdb?password=pw","loginservice_host":"ws://h/login"}"#.into(),
            server_count: 4,
            frame_hz: 180,
            guilds: "111,222".into(),
            public_matchmaking: false,
            use_playit: true,
            playit_tunnels: "a:1, b:2".into(),
            echo_combat: false,
            allow_8v8: true,
            cheat_checks: CheatChecks::Enforce,
            ..Default::default()
        };
        let args = cfg.args(9999, None).unwrap();
        let at = |k: &str| {
            args.iter()
                .position(|a| a == k)
                .map(|i| args[i + 1].clone())
        };
        assert_eq!(at("--backend").as_deref(), Some("echorelay"));
        assert_eq!(at("--public-addr").as_deref(), Some("a:1,b:2"));
        assert_eq!(at("--max-instances").as_deref(), Some("2"));
        assert_eq!(at("--min-idle").as_deref(), Some("2"));
        assert_eq!(at("--frame-hz").as_deref(), Some("180"));
        assert_eq!(at("--guilds").as_deref(), Some("111,222"));
        assert_eq!(at("--cheat-checks").as_deref(), Some("enforce"));
        assert_eq!(at("--login-url").as_deref(), Some("ws://h/login"));
        assert!(args.contains(&"--allocate-only".to_string()));
        assert!(args.contains(&"--no-upnp".to_string()));
        assert!(args.contains(&"--no-veilnet".to_string()));
        assert!(args.contains(&"--allow-8v8".to_string()));
        assert!(args.contains(&"--drive".to_string()));
        assert!(!args.contains(&"--balance".to_string()));
        // The address has a password in it: not among the arguments.
        assert!(!args.iter().any(|a| a.contains("password")), "{args:?}");
        assert_eq!(
            cfg.upstream().unwrap().as_deref(),
            Some("ws://h/serverdb?password=pw")
        );
    }

    #[test]
    fn registers_with_echovrce_by_discord_id_and_password() {
        let mut cfg = Config {
            discord_id: " 100000000000000001 ".into(),
            password: "p&a ss=1".into(),
            ..Default::default()
        };
        let upstream = cfg.upstream().unwrap().unwrap();
        assert_eq!(
            upstream,
            "ws://g.echovrce.com:80/serverdb?discordid=100000000000000001&password=p%26a+ss%3D1"
        );
        assert!(!redact(&upstream).contains("ss%3D1"));
        let args = cfg.args(9999, None).unwrap().join(" ");
        assert!(!args.contains("p%26a") && !args.contains("p&a"), "{args}");
        // Never in config.json, nor printed with the secrets.
        assert!(!serde_json::to_string(&cfg).unwrap().contains("p&a"));
        let secrets = Secrets {
            password: cfg.password.clone(),
            ..Default::default()
        };
        assert!(!format!("{secrets:?}").contains("p&a"));

        // Signed in with a code: Echo-RS renews that session, and the password isn't used.
        cfg.linked = Some(AccountOnFile {
            username: "host".into(),
            discord_id: "100000000000000002".into(),
        });
        assert_eq!(cfg.upstream().unwrap().as_deref(), Some(UPSTREAM_ECHOVRCE));
        let args = cfg.args(9999, None).unwrap();
        assert!(args.contains(&"--account-file".to_string()));
        assert_eq!(cfg.account().unwrap().name(), "host");
        assert!(!serde_json::to_string(&cfg).unwrap().contains("linked"));
        cfg.linked = None;

        assert!(cfg.problems(true).is_empty());
        cfg.password.clear();
        assert!(cfg.upstream().is_err());
        assert_eq!(cfg.problems(true).len(), 1);
    }

    #[test]
    fn standalone_builtin_args_and_redaction() {
        let cfg = Config {
            sign_in: SignIn::Builtin,
            builtin_bind: "0.0.0.0:7777".into(),
            server_count: 2,
            ..Default::default()
        };
        let args = cfg.args(0, None).unwrap();
        let at = |k: &str| {
            args.iter()
                .position(|a| a == k)
                .map(|i| args[i + 1].clone())
        };
        assert_eq!(at("--backend").as_deref(), Some("builtin"));
        assert_eq!(at("--bind").as_deref(), Some("0.0.0.0:7777"));
        assert!(at("--data-dir").is_some());
        assert!(!args.contains(&"--upstream".to_string()));

        assert_eq!(
            redact("ws://h/serverdb?api_key=abc&password=xyz&foo=1"),
            "ws://h/serverdb?api_key=•••&password=•••&foo=1"
        );
    }

    /// The servers of the old Server host become Echo-RS's: count, first port, regions and
    /// guilds; nothing starts by itself.
    #[test]
    fn takes_over_the_old_servers() {
        let old = r#"{"version": "", "servers": [
            {"name": "eu-2", "port": 6801, "run": true, "regions": "euw,uwu", "guilds": "11", "tick_rate": 120},
            {"name": "eu-1", "port": 6800, "run": false, "regions": "euw", "guilds": "22,11", "tick_rate": 240}
        ], "account": {"discord_id": "5"}}"#;
        let c = from_old(old).unwrap();
        assert_eq!((c.server_count, c.udp_port, c.frame_hz), (2, 6800, 180));
        assert_eq!((c.region.as_str(), c.guilds.as_str()), ("euw,uwu", "11,22"));
        assert!(!c.want_running);
        // One without a guild hosted for all of them.
        let c =
            from_old(r#"{"servers": [{"port": 6792, "guilds": "1"}, {"port": 6793}]}"#).unwrap();
        assert_eq!((c.region.as_str(), c.guilds.as_str()), ("default", ""));
        assert!(from_old(r#"{"servers": []}"#).is_none());

        let v: Value = serde_json::from_str(&all_stopped(old).unwrap()).unwrap();
        assert_eq!(v["servers"][0]["run"], false);
        assert_eq!(v["servers"][0]["port"], 6801);
        assert_eq!(v["account"]["discord_id"], "5");
        assert!(all_stopped(&v.to_string()).is_none());
    }
}
