//! Host implementation of the `server-host` plugin service (`wit/launcher.wit`), backed by
//! [`crate::core::server_host`] (Echo-RS).
//!
//! Secrets (`config_json`, Discord `webhook`, and `ERS_REPLAY_KEY`) stay on the host side
//! and are never returned to the plugin sandbox.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::core::echovrce::{self as vrce, Poll};
use crate::core::server_host::{
    self as sh, autostart, doctor, notify, replays, status, supervisor, updater, BackendState,
    CheatChecks, Config, ModeChoice, SignIn,
};
use crate::core::{elevation, platform};

const CONSOLE_MAX_LINES: usize = 3000;
const CONSOLE_TAIL_BACK: u64 = 512 * 1024;

// ---- Shared console buffer (read by both `console_copy` and `plugin_ui::draw_log`) ----

#[derive(Default)]
struct ConsoleBuffer {
    tail: Option<status::Tail>,
    lines: VecDeque<String>,
}

fn console_buf() -> &'static Mutex<ConsoleBuffer> {
    static BUF: OnceLock<Mutex<ConsoleBuffer>> = OnceLock::new();
    BUF.get_or_init(Default::default)
}

fn poll_console_locked(buf: &mut ConsoleBuffer) {
    let tail = buf
        .tail
        .get_or_insert_with(|| status::Tail::new(&sh::dir(), CONSOLE_TAIL_BACK));
    for line in tail.read() {
        if buf.lines.len() >= CONSOLE_MAX_LINES {
            buf.lines.pop_front();
        }
        buf.lines.push_back(line);
    }
}

/// Opens (or ensures) the Echo-RS console stream handle (`1`).
pub fn open_console() -> u32 {
    if let Ok(mut b) = console_buf().lock() {
        poll_console_locked(&mut b);
    }
    1
}

/// Polls new console lines and returns the filtered lines (case-insensitive substring match).
pub fn console_lines(filter: &str) -> Vec<String> {
    let Ok(mut b) = console_buf().lock() else {
        return Vec::new();
    };
    poll_console_locked(&mut b);
    let q = filter.trim().to_ascii_lowercase();
    if q.is_empty() {
        b.lines.iter().cloned().collect()
    } else {
        b.lines
            .iter()
            .filter(|l| l.to_ascii_lowercase().contains(&q))
            .cloned()
            .collect()
    }
}

/// Clears the in-memory console view (leaves log files on disk intact).
pub fn clear_console() {
    if let Ok(mut b) = console_buf().lock() {
        b.lines.clear();
    }
}

// ---- Async sign-in & replay-bot link flow trackers ----

#[derive(Default)]
struct Flows {
    sign_in_state: Value,
    sign_in_cancel: Option<Arc<AtomicBool>>,
    replay_state: Value,
    replay_cancel: Option<Arc<AtomicBool>>,
}

fn flows() -> &'static Mutex<Flows> {
    static F: OnceLock<Mutex<Flows>> = OnceLock::new();
    F.get_or_init(|| {
        Mutex::new(Flows {
            sign_in_state: json!({ "kind": "idle" }),
            sign_in_cancel: None,
            replay_state: json!({ "kind": "idle" }),
            replay_cancel: None,
        })
    })
}

fn cancel_sign_in() {
    if let Ok(mut f) = flows().lock() {
        if let Some(c) = f.sign_in_cancel.take() {
            c.store(true, Ordering::Relaxed);
        }
        f.sign_in_state = json!({ "kind": "idle" });
    }
}

fn cancel_replay_link() {
    if let Ok(mut f) = flows().lock() {
        if let Some(c) = f.replay_cancel.take() {
            c.store(true, Ordering::Relaxed);
        }
        f.replay_state = json!({ "kind": "idle" });
    }
}

// ---- Snapshot ----

fn state_json() -> Value {
    let cfg = Config::load();
    let binary_present = sh::server_binary().is_some();
    let installed_tag = updater::installed_tag();
    let supervisor_alive = supervisor::alive();
    let sup = status::read_supervisor();
    let live = status::read_live();
    let guilds = sh::guilds_on_file().unwrap_or_default();
    let replay_linked = replays::load_key().map(|l| l.user);
    let autostart_on = autostart::on();
    let problems = cfg.problems(binary_present);

    let backend_state = match cfg.parse_backend() {
        BackendState::Empty => json!({ "kind": "empty", "detail": "" }),
        BackendState::Ok(u) => json!({ "kind": "ok", "detail": sh::redact(&u) }),
        BackendState::Bad(e) => json!({ "kind": "bad", "detail": e }),
    };

    let live_json = live.map(|l| {
        let servers: Vec<Value> = l
            .servers
            .iter()
            .map(|inst| {
                let session = inst.session.as_ref().map(|s| {
                    let score_summary = s.score.as_ref().and_then(|sc| sc.summary());
                    json!({
                        "mode": s.mode,
                        "map": s.map,
                        "lobby": s.lobby,
                        "score_summary": score_summary,
                        "players": s.players,
                    })
                });
                json!({
                    "instance": inst.instance,
                    "port": inst.port,
                    "session": session,
                })
            })
            .collect();
        json!({
            "updated": l.updated,
            "servers": servers,
        })
    });

    let (sign_in_flow, replay_link_flow) = flows()
        .lock()
        .map(|f| (f.sign_in_state.clone(), f.replay_state.clone()))
        .unwrap_or_else(|_| (json!({ "kind": "idle" }), json!({ "kind": "idle" })));

    json!({
        "cfg": cfg,
        "effective_server_count": cfg.effective_server_count(),
        "udp_last": cfg.udp_last(),
        "has_config_json": !cfg.config_json.trim().is_empty(),
        "config_backend": backend_state,
        "has_webhook": !cfg.alerts.webhook.trim().is_empty(),
        "webhook_valid": notify::is_webhook(&cfg.alerts.webhook),
        "binary_present": binary_present,
        "installed_tag": installed_tag,
        "supervisor": sup,
        "supervisor_alive": supervisor_alive,
        "live": live_json,
        "account": cfg.account(),
        "linked": cfg.linked.is_some(),
        "has_password": !cfg.password.is_empty(),
        "launcher_discord_id": sh::launcher_discord_id(),
        "guilds": guilds,
        "autostart": autostart_on,
        "replay_linked": replay_linked,
        "replays_dir": replays::dir().display().to_string(),
        "logs_dir": sh::logs_dir().display().to_string(),
        "problems": problems,
        "platform": std::env::consts::OS,
        "sign_in_flow": sign_in_flow,
        "replay_link_flow": replay_link_flow,
    })
}

/// Applies a partial JSON patch onto `cfg` (strictly disallowing balance or `cheat_checks: off`).
fn apply_config_patch(cfg: &mut Config, patch: &Value) {
    let Some(m) = patch.as_object() else {
        return;
    };
    if let Some(s) = m.get("sign_in").and_then(Value::as_str) {
        cfg.sign_in = match s {
            "config" => SignIn::Config,
            "builtin" => SignIn::Builtin,
            _ => SignIn::Discord,
        };
    }
    if let Some(s) = m.get("discord_id").and_then(Value::as_str) {
        cfg.discord_id = s.trim().to_string();
    }
    if let Some(s) = m.get("builtin_bind").and_then(Value::as_str) {
        cfg.builtin_bind = s.trim().to_string();
    }
    if let Some(n) = m.get("server_count").and_then(Value::as_u64) {
        cfg.server_count = (n as u16).clamp(1, sh::MAX_SERVERS);
    }
    if let Some(n) = m.get("udp_port").and_then(Value::as_u64) {
        if (1024..=65535).contains(&n) {
            cfg.udp_port = n as u16;
        }
    }
    if let Some(n) = m.get("frame_hz").and_then(Value::as_u64) {
        cfg.frame_hz = sh::normalize_frame_hz(n as u16);
    }
    if let Some(s) = m.get("mode_choice").and_then(Value::as_str) {
        cfg.mode_choice = match s {
            "only_one" => ModeChoice::OnlyOne,
            "exclude" => ModeChoice::Exclude,
            _ => ModeChoice::All,
        };
    }
    if let Some(s) = m.get("only_mode").and_then(Value::as_str) {
        if sh::MODES.iter().any(|(id, _)| *id == s) {
            cfg.only_mode = s.to_string();
        }
    }
    if let Some(arr) = m.get("excluded_modes").and_then(Value::as_array) {
        cfg.excluded_modes = arr
            .iter()
            .filter_map(Value::as_str)
            .filter(|id| sh::MODES.iter().any(|(m, _)| m == id))
            .map(str::to_string)
            .collect();
    }
    if let Some(arr) = m.get("excluded_maps").and_then(Value::as_array) {
        cfg.excluded_maps = arr
            .iter()
            .filter_map(Value::as_str)
            .filter(|id| sh::MAPS.iter().any(|(mp, _)| mp == id))
            .map(str::to_string)
            .collect();
    }
    if let Some(s) = m.get("region").and_then(Value::as_str) {
        cfg.region = s.trim().to_string();
    }
    if let Some(s) = m.get("guilds").and_then(Value::as_str) {
        cfg.guilds = s.trim().to_string();
    }
    if let Some(b) = m.get("public_matchmaking").and_then(Value::as_bool) {
        cfg.public_matchmaking = b;
    }
    if let Some(b) = m.get("use_playit").and_then(Value::as_bool) {
        cfg.use_playit = b;
    }
    if let Some(s) = m.get("playit_tunnels").and_then(Value::as_str) {
        cfg.playit_tunnels = s.trim().to_string();
    }
    if let Some(s) = m.get("public_ip").and_then(Value::as_str) {
        cfg.public_ip = s.trim().to_string();
    }
    if let Some(b) = m.get("upnp").and_then(Value::as_bool) {
        cfg.upnp = b;
    }
    if let Some(b) = m.get("echo_combat").and_then(Value::as_bool) {
        cfg.echo_combat = b;
    }
    if let Some(b) = m.get("faster_player_updates").and_then(Value::as_bool) {
        cfg.faster_player_updates = b;
    }
    if let Some(b) = m.get("allow_8v8").and_then(Value::as_bool) {
        cfg.allow_8v8 = b;
    }
    if let Some(b) = m.get("debug_logging").and_then(Value::as_bool) {
        cfg.debug_logging = b;
    }
    // Strictly Log or Enforce only (never Off).
    if let Some(s) = m.get("cheat_checks").and_then(Value::as_str) {
        cfg.cheat_checks = match s {
            "enforce" => CheatChecks::Enforce,
            _ => CheatChecks::Log,
        };
    }
    if let Some(b) = m.get("auto_update").and_then(Value::as_bool) {
        cfg.auto_update = b;
    }
    if let Some(b) = m.get("alerts_desktop").and_then(Value::as_bool) {
        cfg.alerts.desktop = b;
    }
    if let Some(r) = m.get("replays").and_then(Value::as_object) {
        if let Some(b) = r.get("on").and_then(Value::as_bool) {
            cfg.replays.on = b;
        }
        if let Some(n) = r.get("hz").and_then(Value::as_u64) {
            cfg.replays.hz = (n as u32).clamp(1, 240);
        }
        if let Some(s) = r.get("which").and_then(Value::as_str) {
            cfg.replays.which = match s {
                "public" => replays::Which::Public,
                "private" => replays::Which::Private,
                _ => replays::Which::All,
            };
        }
        if let Some(n) = r.get("min_secs").and_then(Value::as_u64) {
            cfg.replays.min_secs = (n as u32).min(3600);
        }
        if let Some(n) = r.get("keep_days").and_then(Value::as_u64) {
            cfg.replays.keep_days = (n as u32).min(3650);
        }
        if let Some(b) = r.get("upload").and_then(Value::as_bool) {
            cfg.replays.upload = b;
        }
    }
}

/// Handles synchronous `server-host.call(op, args)`.
pub fn call(
    op: &str,
    args_str: &str,
    secrets: &HashMap<String, String>,
    clicked_now: bool,
) -> Result<String, String> {
    let args: Value = serde_json::from_str(args_str).unwrap_or(Value::Null);
    match op {
        "state" => Ok(state_json().to_string()),
        "set_config" => {
            let mut cfg = Config::load();
            let before_count = cfg.effective_server_count();
            let before_hz = sh::normalize_frame_hz(cfg.frame_hz);
            apply_config_patch(&mut cfg, &args);
            cfg = cfg.normalized();
            cfg.save().map_err(|e| format!("{e:#}"))?;
            let new_count = cfg.effective_server_count();
            let new_hz = sh::normalize_frame_hz(cfg.frame_hz);
            if supervisor::is_server_running() && (new_count != before_count || new_hz != before_hz)
            {
                let _ = status::send(&status::Command::ApplyLive {
                    servers: new_count,
                    frame_hz: new_hz,
                });
            }
            Ok(state_json().to_string())
        }
        "save_secret" => {
            let field = args
                .get("field")
                .and_then(Value::as_str)
                .ok_or_else(|| "missing secret field".to_string())?;
            let value = secrets
                .get(field)
                .map(|s| match field {
                    // A password is what was typed, spaces and all.
                    "password" => s.clone(),
                    _ => s.trim().to_string(),
                })
                .unwrap_or_default();
            if value.is_empty() {
                return Err("Nothing was typed into the field yet.".into());
            }
            let mut cfg = Config::load();
            match field {
                "config_json" => cfg.config_json = value,
                "password" => {
                    if cfg.discord_id.trim().is_empty() {
                        cfg.discord_id = sh::launcher_discord_id().unwrap_or_default();
                    }
                    if crate::core::echovrce::discord_id(&cfg.discord_id).is_none() {
                        return Err(
                            "Enter your Discord ID first: a number of 17 to 20 digits.".into()
                        );
                    }
                    cfg.password = value;
                    // One account at a time: the linked one goes.
                    cancel_sign_in();
                    let _ = std::fs::remove_file(sh::account_path());
                    let _ = std::fs::remove_file(sh::guilds_path());
                }
                "webhook" => {
                    if !notify::is_webhook(&value) {
                        return Err(
                            "Paste a valid Discord webhook URL (https://discord.com/api/webhooks/…)."
                                .into(),
                        );
                    }
                    cfg.alerts.webhook = value;
                }
                other => return Err(format!("unknown secret field {other:?}")),
            }
            cfg.save().map_err(|e| format!("{e:#}"))?;
            Ok(state_json().to_string())
        }
        "clear_secret" => {
            let field = args
                .get("field")
                .and_then(Value::as_str)
                .ok_or_else(|| "missing secret field".to_string())?;
            let mut cfg = Config::load();
            match field {
                "config_json" => cfg.config_json.clear(),
                "password" => cfg.password.clear(),
                "webhook" => cfg.alerts.webhook.clear(),
                other => return Err(format!("unknown secret field {other:?}")),
            }
            cfg.save().map_err(|e| format!("{e:#}"))?;
            Ok(state_json().to_string())
        }
        "start_server" => {
            let mut cfg = Config::load();
            sh::start_server(&mut cfg).map_err(|e| format!("{e:#}"))?;
            Ok(state_json().to_string())
        }
        "stop_server" => {
            let mut cfg = Config::load();
            sh::stop_server(&mut cfg).map_err(|e| format!("{e:#}"))?;
            Ok(state_json().to_string())
        }
        "drain_server" => {
            let mut cfg = Config::load();
            sh::drain_server(&mut cfg).map_err(|e| format!("{e:#}"))?;
            Ok(state_json().to_string())
        }
        "update_when_empty" => {
            status::send(&status::Command::UpdateWhenEmpty).map_err(|e| format!("{e:#}"))?;
            Ok(state_json().to_string())
        }
        "update_now" => {
            status::send(&status::Command::UpdateNow).map_err(|e| format!("{e:#}"))?;
            Ok(state_json().to_string())
        }
        "set_autostart" => {
            let on = args.get("on").and_then(Value::as_bool).unwrap_or(false);
            autostart::set(on).map_err(|e| format!("{e:#}"))?;
            Ok(state_json().to_string())
        }
        "cancel_sign_in" => {
            cancel_sign_in();
            Ok(state_json().to_string())
        }
        "sign_out_account" => {
            cancel_sign_in();
            sh::sign_out_account().map_err(|e| format!("{e:#}"))?;
            Ok(state_json().to_string())
        }
        "forget_replay_key" => {
            cancel_replay_link();
            replays::forget_key();
            Ok(state_json().to_string())
        }
        "cancel_replay_link" => {
            cancel_replay_link();
            Ok(state_json().to_string())
        }
        "clear_console" => {
            clear_console();
            Ok(json!({ "ok": true }).to_string())
        }
        "open_folder" => {
            if !clicked_now {
                return Err("only right after a click on its page".into());
            }
            let dir = match args.get("which").and_then(Value::as_str) {
                Some("logs") => sh::logs_dir(),
                Some("replays") => replays::dir(),
                _ => sh::dir(),
            };
            let _ = std::fs::create_dir_all(&dir);
            platform::open_folder(&dir).map_err(|e| format!("{e:#}"))?;
            Ok(json!({ "ok": true }).to_string())
        }
        "open_playit" => {
            if !clicked_now {
                return Err("only right after a click on its page".into());
            }
            open::that("https://playit.gg").map_err(|e| e.to_string())?;
            Ok(json!({ "ok": true }).to_string())
        }
        other => Err(format!("unknown server-host operation {other:?}")),
    }
}

/// Runs an asynchronous `server-host.start(op, args)` operation on a worker thread.
pub fn run_async(op: &str, args_str: &str) -> Result<String, String> {
    let args: Value = serde_json::from_str(args_str).unwrap_or(Value::Null);
    match op {
        "download_server" => {
            let cancel = AtomicBool::new(false);
            let tag = updater::download_and_install(&cancel).map_err(|e| format!("{e:#}"))?;
            Ok(json!({ "tag": tag }).to_string())
        }
        "check_update" => {
            let force = args.get("force").and_then(Value::as_bool).unwrap_or(true);
            if supervisor::alive() {
                status::send(&status::Command::CheckUpdate { force })
                    .map_err(|e| format!("{e:#}"))?;
                return Ok(json!({ "via": "supervisor" }).to_string());
            }
            let cancel = AtomicBool::new(false);
            match updater::check(force).map_err(|e| format!("{e:#}"))? {
                Some(rel) => {
                    let staged = updater::download(&rel, &cancel).map_err(|e| format!("{e:#}"))?;
                    let res = updater::install_staged(&staged, &rel);
                    let _ = std::fs::remove_file(&staged);
                    res.map_err(|e| format!("{e:#}"))?;
                    Ok(json!({ "updated": rel.tag }).to_string())
                }
                None => Ok(json!({ "up_to_date": true }).to_string()),
            }
        }
        "link_launcher_account" => {
            let acc = sh::link_from_launcher_account().map_err(|e| format!("{e:#}"))?;
            Ok(serde_json::to_string(&acc).unwrap_or_else(|_| "{}".into()))
        }
        "start_discord_sign_in" => {
            cancel_sign_in();
            let cancel = Arc::new(AtomicBool::new(false));
            if let Ok(mut f) = flows().lock() {
                f.sign_in_cancel = Some(cancel.clone());
                f.sign_in_state = json!({ "kind": "requesting" });
            }
            let dc = match vrce::request_code() {
                Ok(c) => c,
                Err(e) => {
                    let msg = format!("{e:#}");
                    if let Ok(mut f) = flows().lock() {
                        f.sign_in_state = json!({ "kind": "failed", "error": msg });
                    }
                    return Err(msg);
                }
            };
            let url = vrce::approve_url(&dc.code);
            let _ = open::that(&url);
            if let Ok(mut f) = flows().lock() {
                f.sign_in_state = json!({
                    "kind": "waiting",
                    "code": dc.code,
                    "url": url,
                });
            }
            let until = Instant::now() + dc.expires_in;
            let result = loop {
                if cancel.load(Ordering::Relaxed) {
                    break Err("Sign-in cancelled.".to_string());
                }
                if Instant::now() >= until {
                    break Err("The sign-in code ran out. Try again.".to_string());
                }
                std::thread::sleep(Duration::from_secs(2));
                if cancel.load(Ordering::Relaxed) {
                    break Err("Sign-in cancelled.".to_string());
                }
                match vrce::poll(&dc.code) {
                    Ok(Poll::Approved(tokens)) => {
                        break sh::save_account_from_tokens(&tokens).map_err(|e| format!("{e:#}"));
                    }
                    Ok(Poll::Pending) => {}
                    // EchoVRCE not answering isn't the code's fault: ask again.
                    Err(e) if vrce::is_unavailable(&e) => {}
                    Err(e) => break Err(format!("{e:#}")),
                }
            };
            if let Ok(mut f) = flows().lock() {
                f.sign_in_cancel = None;
                f.sign_in_state = match &result {
                    Ok(_) => json!({ "kind": "idle" }),
                    Err(e) => json!({ "kind": "failed", "error": e }),
                };
            }
            let acc = result?;
            Ok(serde_json::to_string(&acc).unwrap_or_else(|_| "{}".into()))
        }
        "refresh_guilds" => {
            let guilds = sh::refresh_guilds().map_err(|e| format!("{e:#}"))?;
            Ok(serde_json::to_string(&guilds).unwrap_or_else(|_| "[]".into()))
        }
        "doctor" => {
            let cfg = Config::load();
            let running = supervisor::is_server_running();
            let checks = doctor::run(&cfg, running);
            Ok(serde_json::to_string(&checks).unwrap_or_else(|_| "[]".into()))
        }
        "fix_firewall" => {
            let ports: Vec<u16> = args
                .get("ports")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_u64)
                        .filter_map(|p| u16::try_from(p).ok())
                        .collect()
                })
                .unwrap_or_else(|| Config::load().udp_ports());
            if ports.is_empty() {
                return Err("No UDP ports configured to open.".into());
            }
            elevation::allow_server_ports(&ports, &mut || true).map_err(|e| format!("{e:#}"))?;
            Ok(json!({ "ok": true }).to_string())
        }
        "start_replay_link" => {
            cancel_replay_link();
            let cancel = Arc::new(AtomicBool::new(false));
            if let Ok(mut f) = flows().lock() {
                f.replay_cancel = Some(cancel.clone());
                f.replay_state = json!({ "kind": "starting" });
            }
            let (id, poll, url) = match replays::start_link() {
                Ok(x) => x,
                Err(e) => {
                    let msg = format!("{e:#}");
                    if let Ok(mut f) = flows().lock() {
                        f.replay_state = json!({ "kind": "failed", "error": msg });
                    }
                    return Err(msg);
                }
            };
            let _ = open::that(&url);
            if let Ok(mut f) = flows().lock() {
                f.replay_state = json!({ "kind": "waiting", "url": url });
            }
            let result = replays::wait_for_link(&id, &poll, &cancel).map_err(|e| format!("{e:#}"));
            if let Ok(mut f) = flows().lock() {
                f.replay_cancel = None;
                f.replay_state = match &result {
                    Ok(_) => json!({ "kind": "idle" }),
                    Err(e) => json!({ "kind": "failed", "error": e }),
                };
            }
            let linked = result?;
            Ok(json!({ "user": linked.user }).to_string())
        }
        "test_webhook" => {
            let cfg = Config::load();
            if !notify::is_webhook(&cfg.alerts.webhook) {
                return Err(
                    "Save a valid Discord webhook URL first (https://discord.com/api/webhooks/…)."
                        .into(),
                );
            }
            let alert = notify::test_alert();
            notify::post(
                &cfg.alerts.webhook,
                &notify::webhook_body(&alert, &notify::host_name()),
            )
            .map_err(|e| format!("{e:#}"))?;
            Ok(json!({ "ok": true }).to_string())
        }
        other => Err(format!("unknown async server-host operation {other:?}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patch_enforces_frame_hz_and_cheat_checks_constraints() {
        let mut cfg = Config::default();
        apply_config_patch(
            &mut cfg,
            &json!({
                "frame_hz": 144,
                "cheat_checks": "off",
                "server_count": 200,
                "balance": {"mp_arena_rules": {"round_time": 999}}
            }),
        );
        assert_eq!(cfg.frame_hz, 120);
        assert_eq!(cfg.cheat_checks, CheatChecks::Log);
        assert_eq!(cfg.server_count, sh::MAX_SERVERS);

        apply_config_patch(
            &mut cfg,
            &json!({
                "frame_hz": 180,
                "cheat_checks": "enforce",
            }),
        );
        assert_eq!(cfg.frame_hz, 180);
        assert_eq!(cfg.cheat_checks, CheatChecks::Enforce);
    }
}
