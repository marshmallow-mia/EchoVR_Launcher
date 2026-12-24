//! Match replays: the Echo-RS server's `.butter` replay options and "Send to replay bot",
//! which links this launcher to the Echo-RS replay bot through Discord's Authorise page.
//!
//! Linking: the launcher asks the bot for a link and a poll secret
//! (`POST /replays/link/start`), opens the link in the browser (Discord's Authorise page,
//! identify only), and polls with the secret, which the browser never sees
//! (`POST /replays/link/poll`). Once authorised, the bot hands over the key once. It is
//! kept in `replay-key.json` under `<data>/server-host/` and reaches `echo-rust-server`
//! only as `ERS_REPLAY_KEY` in its environment, never on its command line.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// The Echo-RS replay bot service.
pub const BOT_URL: &str = "https://sparkapi-production-e6df.up.railway.app/replays";

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Debug, Default)]
#[serde(rename_all = "lowercase")]
pub enum Which {
    #[default]
    All,
    Public,
    Private,
}

impl Which {
    pub fn arg(self) -> &'static str {
        match self {
            Which::All => "all",
            Which::Public => "public",
            Which::Private => "private",
        }
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, Debug)]
#[serde(default)]
pub struct Replays {
    /// Record arena matches as `.butter` files.
    pub on: bool,
    pub hz: u32,
    pub which: Which,
    /// Matches shorter than this (seconds) are not kept.
    pub min_secs: u32,
    /// Older replays are deleted (0: kept forever).
    pub keep_days: u32,
    /// Upload kept replays to the replay bot (needs a linked key).
    pub upload: bool,
}

impl Default for Replays {
    fn default() -> Self {
        Self {
            on: false,
            hz: 60,
            which: Which::All,
            min_secs: 60,
            keep_days: 0,
            upload: false,
        }
    }
}

pub fn dir() -> PathBuf {
    super::dir().join("replays")
}

fn key_path() -> PathBuf {
    super::dir().join("replay-key.json")
}

/// The key the replay bot gave this launcher, and whose Discord account it belongs to.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Linked {
    pub key: String,
    pub user: String,
}

impl std::fmt::Debug for Linked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Linked")
            .field("user", &self.user)
            .field("key", &(!self.key.is_empty()).then_some("…"))
            .finish()
    }
}

pub fn load_key() -> Option<Linked> {
    let l: Linked = serde_json::from_str(&std::fs::read_to_string(key_path()).ok()?).ok()?;
    valid_key(&l.key).then_some(l)
}

pub fn save_key(l: &Linked) -> Result<()> {
    let text = serde_json::to_string_pretty(l)?;
    super::write_private(&key_path(), text.as_bytes())
}

pub fn forget_key() {
    let _ = std::fs::remove_file(key_path());
}

/// `erk_<id>.<secret>`, as the replay bot generates them.
pub fn valid_key(k: &str) -> bool {
    let ok = |s: &str, n: usize| {
        s.len() >= n
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    };
    k.strip_prefix("erk_")
        .and_then(|r| r.split_once('.'))
        .is_some_and(|(id, secret)| ok(id, 8) && ok(secret, 32))
}

/// Server CLI flags for replay recording (the key goes in `ERS_REPLAY_KEY`, never CLI).
pub fn args(r: &Replays, linked: Option<&Linked>) -> Vec<String> {
    if !r.on {
        return Vec::new();
    }
    let mut a = vec![
        "--replay-dir".into(),
        dir().display().to_string(),
        "--replay-hz".into(),
        r.hz.clamp(1, 240).to_string(),
        "--replay-matches".into(),
        r.which.arg().into(),
        "--replay-min-secs".into(),
        r.min_secs.to_string(),
        "--replay-keep-days".into(),
        r.keep_days.to_string(),
    ];
    if r.upload && linked.is_some() {
        a.extend(["--replay-bot-url".into(), BOT_URL.into()]);
    }
    a
}

/// Starts a Discord replay-bot link session: returns `(link_id, poll_secret, authorise_url)`.
pub fn start_link() -> Result<(String, String, String)> {
    let (status, text) = post("start", &json!({}))?;
    if status != 200 {
        bail!("{}", error_detail(status, &text));
    }
    let start: Value = serde_json::from_str(&text)
        .map_err(|_| anyhow::anyhow!("The replay bot sent something unexpected."))?;
    let field = |k: &str| start.get(k).and_then(Value::as_str).map(str::to_string);
    let (Some(id), Some(poll), Some(url)) = (field("link_id"), field("poll"), field("url")) else {
        bail!("The replay bot sent something unexpected.");
    };
    if !url.starts_with(&format!("{BOT_URL}/link/go/")) {
        bail!("The replay bot sent an unexpected link.");
    }
    Ok((id, poll, url))
}

/// Polls the replay bot until authorised, cancelled, or timed out (10 minutes).
pub fn wait_for_link(link_id: &str, poll_secret: &str, cancel: &AtomicBool) -> Result<Linked> {
    let until = Instant::now() + Duration::from_secs(600);
    while Instant::now() < until {
        for _ in 0..4 {
            std::thread::sleep(Duration::from_millis(500));
            if cancel.load(Ordering::Relaxed) {
                bail!("Cancelled.");
            }
        }
        let Ok((status, text)) = post("poll", &json!({ "link_id": link_id, "poll": poll_secret }))
        else {
            continue;
        };
        match status {
            200 => {
                let v: Value = serde_json::from_str(&text)
                    .map_err(|_| anyhow::anyhow!("The replay bot sent something unexpected."))?;
                let key = v
                    .get("key")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                if !valid_key(&key) {
                    bail!("The replay bot sent a malformed key.");
                }
                let user: String = v
                    .get("user")
                    .and_then(Value::as_str)
                    .unwrap_or("?")
                    .chars()
                    .filter(|c| !c.is_control())
                    .take(40)
                    .collect();
                let linked = Linked { key, user };
                save_key(&linked)?;
                return Ok(linked);
            }
            202 => {}
            404 => bail!("The sign-in link ran out. Try again."),
            403 => bail!("{}", error_detail(status, &text)),
            code => bail!("The replay bot answered {code}."),
        }
    }
    bail!("Nobody authorised within 10 minutes. Try again.")
}

fn post(what: &str, body: &Value) -> Result<(u16, String)> {
    crate::core::http::post_json(&format!("{BOT_URL}/link/{what}"), body)
        .map_err(|_| anyhow::anyhow!("Can't reach the replay bot."))
}

fn error_detail(code: u16, body: &str) -> String {
    serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| {
            v.get("detail").and_then(Value::as_str).map(|d| {
                d.chars()
                    .filter(|c| !c.is_control())
                    .take(160)
                    .collect::<String>()
            })
        })
        .map_or_else(
            || format!("The replay bot answered {code}."),
            |d| format!("The replay bot: {d}."),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replay_key_validation_and_args() {
        let good = format!("erk_12345678.{}", "a".repeat(32));
        assert!(valid_key(&good));
        assert!(!valid_key("erk_short.abc"));
        assert!(!valid_key("bad_12345678.aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"));

        let mut r = Replays::default();
        assert!(args(&r, None).is_empty());
        r.on = true;
        r.upload = true;
        let a = args(&r, None);
        assert!(a.contains(&"--replay-dir".to_string()));
        assert!(!a.contains(&"--replay-bot-url".to_string()));
        let linked = Linked {
            key: good,
            user: "host".into(),
        };
        let a = args(&r, Some(&linked));
        assert!(a.contains(&"--replay-bot-url".to_string()));
        assert!(!a.iter().any(|x| x.contains("erk_")));
    }
}
