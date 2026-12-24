//! Alerts about the Echo-RS server host: unexpected error/stop, repeated restarts
//! (crash loop), down while expected to run, and recovery. Delivered on the desktop and
//! optionally to a Discord webhook.

use std::collections::{HashMap, VecDeque};

use serde_json::json;

use super::status::{SupervisorState, SupervisorStatus};
use super::Alerts;

/// Minimum quiet window (seconds) before repeating the same alert kind.
const QUIET_S: i64 = 600;
/// Restarts in this window (seconds) count as a crash loop.
const LOOP_WINDOW_S: i64 = 900;
const LOOP_RESTARTS: usize = 5;
/// Stopped while wanted for longer than this (seconds) triggers a Down alert.
const DOWN_S: i64 = 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    Failed,
    CrashLoop,
    Down,
    Recovered,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Alert {
    pub kind: Kind,
    pub title: String,
    pub text: String,
}

#[derive(Debug, Default)]
pub struct Watch {
    started: bool,
    state: SupervisorState,
    restarts: u32,
    restart_times: VecDeque<i64>,
    troubled: bool,
    down_since: Option<i64>,
    sent: HashMap<Kind, i64>,
}

impl Watch {
    /// Pure: evaluates `st` (expected to run: `wanted`) at Unix time `now`.
    pub fn look(&mut self, st: &SupervisorStatus, wanted: bool, now: i64) -> Vec<Alert> {
        if !self.started {
            self.started = true;
            self.state = st.state;
            self.restarts = st.restarts;
            return Vec::new();
        }
        let mut out = Vec::new();
        if st.restarts > self.restarts {
            for _ in self.restarts..st.restarts {
                self.restart_times.push_back(now);
            }
        }
        while self
            .restart_times
            .front()
            .is_some_and(|&t| now - t > LOOP_WINDOW_S)
        {
            self.restart_times.pop_front();
        }

        if st.state == SupervisorState::Failed && self.state != SupervisorState::Failed {
            self.troubled = true;
            out.push(Alert {
                kind: Kind::Failed,
                title: "Echo-RS server stopped on an error".into(),
                text: if st.last_error.is_empty() {
                    "Check the Console tab on the Server Host page.".into()
                } else {
                    short(&st.last_error)
                },
            });
        }

        if self.restart_times.len() >= LOOP_RESTARTS && !st.last_error.is_empty() {
            self.troubled = true;
            out.push(Alert {
                kind: Kind::CrashLoop,
                title: "Echo-RS server keeps restarting".into(),
                text: format!(
                    "{} restarts in {} minutes. Last error: {}",
                    self.restart_times.len(),
                    LOOP_WINDOW_S / 60,
                    short(&st.last_error)
                ),
            });
        }

        let live = st.fresh(now) && st.state.is_live();
        if wanted && !live && st.state != SupervisorState::Updating {
            let since = *self.down_since.get_or_insert(now);
            if now - since > DOWN_S && st.state != SupervisorState::Failed {
                self.troubled = true;
                out.push(Alert {
                    kind: Kind::Down,
                    title: "Echo-RS server is down".into(),
                    text: "The server is set to run, but hasn't been live for over a minute."
                        .into(),
                });
            }
        } else {
            self.down_since = None;
        }

        if st.state == SupervisorState::Running
            && self.state != SupervisorState::Running
            && self.troubled
        {
            self.troubled = false;
            self.restart_times.clear();
            out.push(Alert {
                kind: Kind::Recovered,
                title: "Echo-RS server is back".into(),
                text: "Game servers are running again.".into(),
            });
        }

        self.state = st.state;
        self.restarts = st.restarts;

        out.retain(|a| match self.sent.get(&a.kind) {
            Some(&t) if now - t < QUIET_S => false,
            _ => {
                self.sent.insert(a.kind, now);
                true
            }
        });
        out
    }
}

fn short(text: &str) -> String {
    let t: String = text.chars().take(300).collect();
    if t.len() < text.len() {
        format!("{t}…")
    } else {
        t
    }
}

/// Pure: Discord webhook JSON payload for `a`.
pub fn webhook_body(a: &Alert, host: &str) -> serde_json::Value {
    let color = match a.kind {
        Kind::Recovered => 0x1bbd1b,
        Kind::Down | Kind::CrashLoop => 0xd69614,
        Kind::Failed => 0xd62c40,
    };
    json!({
        "username": "Echo VR servers",
        "embeds": [{
            "title": a.title,
            "description": a.text,
            "color": color,
            "footer": { "text": host },
            "timestamp": time::OffsetDateTime::now_utc()
                .format(&time::format_description::well_known::Rfc3339)
                .unwrap_or_default(),
        }]
    })
}

/// Pure: whether `url` is a Discord webhook URL.
pub fn is_webhook(url: &str) -> bool {
    let u = url.trim();
    [
        "https://discord.com/api/webhooks/",
        "https://discordapp.com/api/webhooks/",
        "https://ptb.discord.com/api/webhooks/",
        "https://canary.discord.com/api/webhooks/",
    ]
    .iter()
    .any(|p| u.starts_with(p))
}

/// This PC's name, for webhook footers.
pub fn host_name() -> String {
    sysinfo::System::host_name().unwrap_or_else(|| "this PC".into())
}

/// Sends `a` according to `alerts`.
pub fn send(alerts: &Alerts, a: &Alert) {
    tracing::info!("server host alert: {}: {}", a.title, a.text);
    if alerts.desktop {
        crate::core::desktop_notify::show(&a.title, &a.text);
    }
    if is_webhook(&alerts.webhook) {
        if let Err(e) = post(&alerts.webhook, &webhook_body(a, &host_name())) {
            tracing::warn!("server host: Discord webhook: {e:#}");
        }
    }
}

/// Posts a JSON body to a Discord webhook URL.
pub fn post(url: &str, body: &serde_json::Value) -> anyhow::Result<()> {
    let (status, text) = crate::core::http::post_json(url.trim(), body)?;
    if !(200..300).contains(&status) {
        anyhow::bail!("Discord answered {status}: {}", short(&text));
    }
    Ok(())
}

/// Test alert sent when verifying a webhook.
pub fn test_alert() -> Alert {
    Alert {
        kind: Kind::Recovered,
        title: "Echo VR servers: alerts work".into(),
        text: format!("Echo-RS on {} sends its alerts here.", host_name()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn st(state: SupervisorState, restarts: u32, now: i64) -> SupervisorStatus {
        SupervisorStatus {
            state,
            restarts,
            updated: now,
            last_error: "boom".into(),
            ..Default::default()
        }
    }

    #[test]
    fn alerts_on_failure_and_recovery() {
        let mut w = Watch::default();
        assert!(w
            .look(&st(SupervisorState::Running, 0, 0), true, 0)
            .is_empty());
        let a = w.look(&st(SupervisorState::Failed, 1, 10), true, 10);
        assert_eq!(a.len(), 1);
        assert_eq!(a[0].kind, Kind::Failed);
        assert!(w
            .look(&st(SupervisorState::Failed, 1, 20), true, 20)
            .is_empty());
        let a = w.look(&st(SupervisorState::Running, 2, 30), true, 30);
        assert_eq!(a[0].kind, Kind::Recovered);
    }

    #[test]
    fn alerts_on_crash_loop_once() {
        let mut w = Watch::default();
        w.look(&st(SupervisorState::Starting, 0, 0), true, 0);
        let mut kinds = Vec::new();
        for i in 1..=7 {
            kinds.extend(
                w.look(
                    &st(SupervisorState::Backoff, i, i as i64 * 10),
                    true,
                    i as i64 * 10,
                )
                .into_iter()
                .map(|a| a.kind),
            );
        }
        assert_eq!(kinds, vec![Kind::CrashLoop]);
    }

    #[test]
    fn webhooks_validate() {
        assert!(is_webhook("https://discord.com/api/webhooks/1/x"));
        assert!(!is_webhook("http://discord.com/api/webhooks/1/x"));
        assert!(!is_webhook("https://example.com/"));
        let b = webhook_body(&test_alert(), "pc");
        assert_eq!(b["username"], "Echo VR servers");
        assert_eq!(b["embeds"][0]["footer"]["text"], "pc");
    }
}
