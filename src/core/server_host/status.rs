//! Shared files between the `--server-host` background supervisor and the launcher UI:
//! - `supervisor-status.json`: current state of the supervisor, Echo-RS process, and updater.
//! - `server-status.json`: live match/player/port status written by `echo-rust-server` (`--status-file`).
//! - `control`: newline-delimited JSON [`Command`]s sent by the UI to the supervisor.
//! - `console.log` (and rotating `logs/server-<ts>.log`): redacted Echo-RS output.

use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

pub const SUPERVISOR_STATUS: &str = "supervisor-status.json";
pub const CONTROL: &str = "control";
pub const CONSOLE: &str = "console.log";
/// `console.log` rotates to `console.log.1` at this size.
const CONSOLE_MAX: u64 = 8 * 1024 * 1024;
/// Per-run server logs kept under `<data>/server-host/logs/`.
const LOG_FILES_KEPT: usize = 20;
/// How often the supervisor rewrites `supervisor-status.json` even when idle.
pub const HEARTBEAT_S: i64 = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SupervisorState {
    #[default]
    Stopped,
    Starting,
    Running,
    /// Waiting for active matches to finish before stopping or applying an update.
    Draining,
    /// Swapping the Echo-RS binary on disk while stopped.
    Updating,
    /// Waiting to restart after an unexpected exit.
    Backoff,
    /// Stopped after an error that retrying won't fix without user action.
    Failed,
}

impl SupervisorState {
    #[allow(dead_code)]
    pub fn words(self) -> &'static str {
        match self {
            SupervisorState::Stopped => "Stopped",
            SupervisorState::Starting => "Starting",
            SupervisorState::Running => "Running",
            SupervisorState::Draining => "Draining matches",
            SupervisorState::Updating => "Updating Echo-RS",
            SupervisorState::Backoff => "Waiting to restart",
            SupervisorState::Failed => "Stopped on an error",
        }
    }

    pub fn is_live(self) -> bool {
        matches!(
            self,
            SupervisorState::Starting | SupervisorState::Running | SupervisorState::Draining
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(tag = "kind", content = "detail", rename_all = "snake_case")]
pub enum UpdateBanner {
    #[default]
    Idle,
    Checking,
    UpToDate(String),
    Downloading(String),
    /// Downloaded and staged; waiting for server to drain/stop.
    Ready(String),
    /// Draining active matches for this release tag.
    DrainingFor(String),
    Installed(String),
    Failed(String),
}

/// Snapshot of the supervisor and Echo-RS process, written to `supervisor-status.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct SupervisorStatus {
    pub state: SupervisorState,
    /// When the current state began (Unix seconds).
    pub since: i64,
    /// Last heartbeat timestamp (Unix seconds).
    pub updated: i64,
    /// PID of `echo-rust-server` when live (0 when stopped).
    pub pid: u32,
    /// Installed Echo-RS release tag, if known.
    pub version: String,
    pub restarts: u32,
    pub last_exit: Option<i32>,
    pub last_error: String,
    /// Next automatic restart timestamp (Unix seconds) during `Backoff`.
    pub next_start: i64,
    pub update: UpdateBanner,
}

impl SupervisorStatus {
    pub fn fresh(&self, now: i64) -> bool {
        (now - self.updated).abs() <= 4 * HEARTBEAT_S
    }
}

pub fn supervisor_status_path(dir: &Path) -> PathBuf {
    dir.join(SUPERVISOR_STATUS)
}

pub fn read_supervisor() -> SupervisorStatus {
    read_supervisor_in(&super::dir())
}

pub fn read_supervisor_in(dir: &Path) -> SupervisorStatus {
    std::fs::read_to_string(supervisor_status_path(dir))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

pub fn write_supervisor_in(dir: &Path, s: &SupervisorStatus) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    let path = supervisor_status_path(dir);
    let part = path.with_extension("json.part");
    std::fs::write(&part, serde_json::to_string_pretty(s)?)?;
    std::fs::rename(&part, &path).with_context(|| format!("replace {}", path.display()))
}

// ---- Live Echo-RS `--status-file` (`server-status.json`) ----

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct LiveStatus {
    pub updated: u64,
    pub servers: Vec<LiveInstance>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct LiveInstance {
    pub instance: u64,
    pub port: u16,
    pub session: Option<LiveSession>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct LiveSession {
    pub mode: String,
    pub map: String,
    pub lobby: String,
    pub score: Option<LiveScore>,
    pub players: Vec<LivePlayer>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct LiveScore {
    pub blue: Option<u64>,
    pub orange: Option<u64>,
    pub rounds: Option<Vec<u64>>,
    pub round: Option<u64>,
    pub clock_s: Option<f64>,
    pub phase: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct LivePlayer {
    pub name: String,
    pub team: String,
    pub ping_ms: Option<u64>,
}

impl LiveScore {
    /// Formats score, rounds, remaining clock, and phase as a single summary line.
    pub fn summary(&self) -> Option<String> {
        let mut parts = Vec::new();
        if let (Some(b), Some(o)) = (self.blue, self.orange) {
            parts.push(format!("Blue {b} – {o} Orange"));
        }
        if let Some(r) = &self.rounds {
            let b = r.first().copied().unwrap_or(0);
            let o = r.get(1).copied().unwrap_or(0);
            parts.push(format!("Rounds: Blue {b} – {o} Orange"));
            if let Some(round) = self.round {
                parts.push(format!("round {round}"));
            }
        }
        if let Some(secs) = self.clock_s {
            let s = secs.max(0.0) as u64;
            parts.push(format!("{}:{:02} left", s / 60, s % 60));
        }
        if let Some(p) = &self.phase {
            if !p.is_empty() {
                parts.push(p.to_lowercase());
            }
        }
        (!parts.is_empty()).then(|| parts.join("  ·  "))
    }
}

/// Reads the live server status written by `echo-rust-server --status-file`.
pub fn read_live() -> Option<LiveStatus> {
    read_live_at(&super::live_status_path())
}

pub fn read_live_at(path: &Path) -> Option<LiveStatus> {
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

// ---- UI -> Supervisor commands ----

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum Command {
    Start,
    Stop,
    Drain,
    ApplyLive { servers: u16, frame_hz: u16 },
    CheckUpdate { force: bool },
    UpdateWhenEmpty,
    UpdateNow,
    Quit,
}

/// Appends one command for the supervisor to pick up.
pub fn send(cmd: &Command) -> Result<()> {
    send_in(&super::dir(), cmd)
}

pub fn send_in(dir: &Path, cmd: &Command) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join(CONTROL))?;
    writeln!(f, "{}", serde_json::to_string(cmd)?)?;
    Ok(())
}

/// Atomically takes all queued commands for the supervisor.
pub fn take_in(dir: &Path) -> Vec<Command> {
    let path = dir.join(CONTROL);
    let taken = path.with_extension("taken");
    if std::fs::rename(&path, &taken).is_err() {
        return Vec::new();
    }
    let text = std::fs::read_to_string(&taken).unwrap_or_default();
    let _ = std::fs::remove_file(&taken);
    text.lines()
        .filter_map(|l| serde_json::from_str::<Command>(l.trim()).ok())
        .collect()
}

// ---- Console log & tail ----

/// Writes redacted Echo-RS output to both `console.log` (rolling) and a per-run file under
/// `logs/server-<ts>.log` (keeping the newest 20 runs).
pub struct Console {
    path: PathBuf,
    file: Option<std::fs::File>,
    run_file: Option<std::fs::File>,
    size: u64,
}

impl Console {
    pub fn open(dir: &Path) -> Console {
        let path = dir.join(CONSOLE);
        let _ = std::fs::create_dir_all(dir);
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .ok();
        let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        Console {
            path,
            file,
            run_file: None,
            size,
        }
    }

    /// Starts a new per-run log file under `dir/logs/server-<unix>.log`, pruning old runs.
    pub fn start_run_log(&mut self, dir: &Path) -> Option<PathBuf> {
        let logs = dir.join("logs");
        std::fs::create_dir_all(&logs).ok()?;
        let mut old: Vec<PathBuf> = std::fs::read_dir(&logs)
            .ok()?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("server-") && n.ends_with(".log"))
            })
            .collect();
        old.sort();
        while old.len() >= LOG_FILES_KEPT {
            let _ = std::fs::remove_file(old.remove(0));
        }
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let path = logs.join(format!("server-{secs}.log"));
        self.run_file = std::fs::File::create(&path).ok();
        Some(path)
    }

    pub fn line(&mut self, text: &str) {
        if self.size > CONSOLE_MAX {
            self.file = None;
            let _ = std::fs::rename(&self.path, self.path.with_extension("log.1"));
            self.file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.path)
                .ok();
            self.size = 0;
        }
        let clean = super::redact_line(&strip_ansi(text.trim_end_matches(['\r', '\n'])));
        let line = format!("{clean}\n");
        if let Some(f) = &mut self.file {
            if f.write_all(line.as_bytes()).is_ok() {
                self.size += line.len() as u64;
            }
        }
        if let Some(f) = &mut self.run_file {
            let _ = f.write_all(line.as_bytes());
        }
    }

    pub fn host(&mut self, text: &str) {
        self.line(&format!("[host] {text}"));
    }
}

/// Strips ANSI escape sequences from console output.
pub fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c == '\u{1b}' {
            if it.peek() == Some(&'[') {
                it.next();
                for d in it.by_ref() {
                    if d.is_ascii_alphabetic() {
                        break;
                    }
                }
            }
            continue;
        }
        out.push(c);
    }
    out
}

/// Incremental file tailer for the Console tab.
#[derive(Debug, Default)]
pub struct Tail {
    path: PathBuf,
    pos: u64,
    head: Vec<u8>,
    partial: String,
}

impl Tail {
    pub fn new(dir: &Path, back: u64) -> Tail {
        let path = dir.join(CONSOLE);
        let len = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        Tail {
            path,
            pos: len.saturating_sub(back),
            head: Vec::new(),
            partial: String::new(),
        }
    }

    pub fn read(&mut self) -> Vec<String> {
        let Ok(mut f) = std::fs::File::open(&self.path) else {
            return Vec::new();
        };
        let len = f.metadata().map(|m| m.len()).unwrap_or(0);
        let mut head = vec![0u8; 64.min(len as usize)];
        let _ = f.read_exact(&mut head);
        if len < self.pos
            || (!self.head.is_empty()
                && !head.starts_with(&self.head[..self.head.len().min(head.len())]))
        {
            self.pos = 0;
            self.partial.clear();
        }
        self.head = head;
        if f.seek(SeekFrom::Start(self.pos)).is_err() {
            return Vec::new();
        }
        let mut buf = Vec::new();
        if f.take(4 * 1024 * 1024).read_to_end(&mut buf).is_err() {
            return Vec::new();
        }
        self.pos += buf.len() as u64;
        let text = format!("{}{}", self.partial, String::from_utf8_lossy(&buf));
        let mut lines: Vec<String> = text.split('\n').map(str::to_string).collect();
        self.partial = lines.pop().unwrap_or_default();
        lines
            .into_iter()
            .map(|l| l.trim_end_matches('\r').to_string())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_round_trip_and_take_once() {
        let dir = tempfile::tempdir().unwrap();
        send_in(dir.path(), &Command::Start).unwrap();
        send_in(
            dir.path(),
            &Command::ApplyLive {
                servers: 6,
                frame_hz: 180,
            },
        )
        .unwrap();
        let got = take_in(dir.path());
        assert_eq!(
            got,
            vec![
                Command::Start,
                Command::ApplyLive {
                    servers: 6,
                    frame_hz: 180
                }
            ]
        );
        assert!(take_in(dir.path()).is_empty());
    }

    #[test]
    fn parses_echo_rs_live_status_json() {
        let json = r#"{
            "updated": 1760000000,
            "servers": [
                {
                    "instance": 0,
                    "port": 6792,
                    "session": {
                        "mode": "echo_arena",
                        "map": "mpl_arena_a",
                        "lobby": "0f5c1a2b-3c4d-5e6f-7a8b-9c0d1e2f3a4b",
                        "score": {"blue": 4, "orange": 2, "clock_s": 125.0, "phase": "Playing"},
                        "players": [{"name": "Alice", "team": "blue", "ping_ms": 32}]
                    }
                },
                { "instance": 1, "port": 6793, "session": null }
            ]
        }"#;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("server-status.json");
        std::fs::write(&path, json).unwrap();
        let live = read_live_at(&path).unwrap();
        assert_eq!(live.servers.len(), 2);
        let sess = live.servers[0].session.as_ref().unwrap();
        assert_eq!(
            sess.score.as_ref().unwrap().summary().as_deref(),
            Some("Blue 4 – 2 Orange  ·  2:05 left  ·  playing")
        );
        assert!(live.servers[1].session.is_none());
    }

    #[test]
    fn console_strips_ansi_and_redacts_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let mut c = Console::open(dir.path());
        c.line("\x1b[32mINFO\x1b[0m connecting ws://host/serverdb?password=secret&x=1");
        let mut t = Tail::new(dir.path(), 1 << 20);
        let lines = t.read();
        assert_eq!(
            lines,
            vec!["INFO connecting ws://host/serverdb?password=•••&x=1"]
        );
    }
}
