//! Rust Server Host: schema 2 launcher plugin for standalone Echo-RS game servers
//! (`https://github.com/echo-vrce/Echo-RS`).
//!
//! Tabs:
//! - Servers: start / drain / stop, Echo-RS download & updates, server count (1–128),
//!   120 Hz / 180 Hz radio buttons, and live match list with copyable Lobby IDs.
//! - Games: mode & map filters, EchoCombat, faster player updates, 8v8, debug logging,
//!   and Cheat checks (strictly Log or Enforce). No balance settings are exposed.
//! - Console: live redacted Echo-RS console with filter, follow, copy, and log folder access.
//! - Settings: EchoVRCE account (the launcher's, a sign-in code, or a password) / pasted config.json / Standalone LAN,
//!   guilds, regions, UPnP vs playit.gg, `.butter` replays & Replay Bot, autostart, and alerts.
//! - Doctor: checks Echo-RS binary, backend connection, UDP ports, network/IP, and Windows
//!   Firewall with one-click fixes.

use echovr_plugin::*;

const TIMER_POLL: u32 = 1;
const POLL_MS: u32 = 1500;

const MODES: &[(&str, &str)] = &[
    ("echo_arena", "Arena (public)"),
    ("echo_arena_private", "Arena (private)"),
    ("echo_arena_public_ai", "Arena vs AI"),
    ("echo_arena_practice", "Arena practice"),
    ("echo_combat", "Combat (public)"),
    ("echo_combat_private", "Combat (private)"),
    ("social_2.0", "Social lobby"),
    ("social_2.0_private", "Social lobby (private)"),
];

const MAPS: &[(&str, &str)] = &[
    ("mpl_arena_a", "Arena"),
    ("mpl_lobby_b2", "Lobby"),
    ("mpl_combat_dyson", "Dyson"),
    ("mpl_combat_combustion", "Combustion"),
    ("mpl_combat_fission", "Fission"),
    ("mpl_combat_gauss", "Gauss"),
];

const TAB_SERVERS: u32 = 0;
const TAB_GAMES: u32 = 1;
const TAB_CONSOLE: u32 = 2;
const TAB_SETTINGS: u32 = 3;
const TAB_DOCTOR: u32 = 4;

#[derive(Clone, Copy, PartialEq, Eq)]
enum AsyncOp {
    DownloadServer,
    CheckUpdate,
    LinkLauncherAccount,
    DiscordSignIn,
    RefreshGuilds,
    Doctor,
    FixFirewall,
    ReplayLink,
    TestWebhook,
}

#[derive(Default)]
struct S {
    info: Value,
    state: Value,
    tab: u32,
    log_handle: Option<u32>,
    console_filter: String,
    console_follow: bool,
    doctor_checks: Vec<Value>,
    doctor_ran: bool,
    show_password: bool,
    show_playit_guide: bool,
    error: String,
    notice: String,
    pending: Vec<(u32, AsyncOp)>,
}

impl S {
    fn is_busy(&self, op: AsyncOp) -> bool {
        self.pending.iter().any(|(_, o)| *o == op)
    }

    fn refresh(&mut self) {
        match call("state", &json!({})) {
            Ok(v) => {
                self.state = v;
            }
            Err(e) => {
                self.error = e;
            }
        }
    }

    fn ensure_console(&mut self) {
        if self.log_handle.is_none() {
            if let Ok(h) = server_host::console("echo-rs") {
                self.log_handle = Some(h);
            }
        }
    }

    fn patch(&mut self, patch: Value) {
        self.error.clear();
        match call("set_config", &patch) {
            Ok(v) => self.state = v,
            Err(e) => self.error = e,
        }
    }

    fn start_op(&mut self, op: AsyncOp, name: &str, args: Value) {
        if self.is_busy(op) {
            return;
        }
        self.error.clear();
        match start(name, &args) {
            Ok(ticket) => self.pending.push((ticket, op)),
            Err(e) => self.error = e,
        }
    }

    fn cfg_str(&self, key: &str, default: &str) -> String {
        let s = text_at(&self.state, &format!("cfg.{key}"));
        if s.is_empty() {
            default.to_string()
        } else {
            s
        }
    }

    fn cfg_bool(&self, key: &str, default: bool) -> bool {
        at(&self.state, &format!("cfg.{key}"))
            .and_then(Value::as_bool)
            .unwrap_or(default)
    }

    fn cfg_u64(&self, key: &str, default: u64) -> u64 {
        at(&self.state, &format!("cfg.{key}"))
            .and_then(Value::as_u64)
            .unwrap_or(default)
    }

    fn cfg_str_list(&self, key: &str) -> Vec<String> {
        at(&self.state, &format!("cfg.{key}"))
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
    }

    fn sup_state(&self) -> String {
        let s = text_at(&self.state, "supervisor.state");
        if s.is_empty() {
            "stopped".into()
        } else {
            s
        }
    }

    fn is_live(&self) -> bool {
        let alive = at(&self.state, "supervisor_alive")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        alive
            && matches!(
                self.sup_state().as_str(),
                "starting" | "running" | "draining"
            )
    }
}

static STATE: State<S> = State::new();

struct RustServerHost;

impl Plugin for RustServerHost {
    fn init(info: &Value) -> Result<(), String> {
        STATE.with(|s| {
            s.info = info.clone();
            s.console_follow = true;
            s.refresh();
            s.ensure_console();
        });
        host::set_timer(TIMER_POLL, POLL_MS, true);
        Ok(())
    }

    fn render(ui: &mut Ui) {
        STATE.with(|s| render(ui, s));
    }

    fn on_event(e: Event) {
        STATE.with(|s| on_event(s, e));
        host::invalidate();
    }

    fn on_timer(id: u32) {
        if id == TIMER_POLL {
            STATE.with(|s| {
                s.refresh();
            });
            host::invalidate();
        }
    }
}

export_plugin!(RustServerHost);

fn on_event(s: &mut S, e: Event) {
    match e {
        Event::Shown => {
            s.refresh();
            s.ensure_console();
            host::set_timer(TIMER_POLL, POLL_MS, true);
        }
        Event::Hidden => {
            host::clear_timer(TIMER_POLL);
        }
        Event::LauncherChanged => {
            s.info = parse(&host::launcher_info());
            s.refresh();
        }
        Event::Tab((id, idx)) if id == "main_tabs" => {
            s.tab = idx;
            s.notice.clear();
            if idx == TAB_CONSOLE {
                s.ensure_console();
            } else if idx == TAB_DOCTOR && !s.doctor_ran && !s.is_busy(AsyncOp::Doctor) {
                s.doctor_ran = true;
                s.start_op(AsyncOp::Doctor, "doctor", json!({}));
            }
        }
        Event::Clicked(id) => handle_click(s, &id),
        Event::Changed((id, val)) => handle_change(s, &id, &val),
        Event::Toggled((id, on)) => handle_toggle(s, &id, on),
        Event::ServiceDone((ticket, result)) => handle_service_done(s, ticket, result),
        _ => {}
    }
}

fn handle_click(s: &mut S, id: &str) {
    s.error.clear();
    s.notice.clear();

    // Table row buttons: "matches/<lobby>/copy" or "doctor/<idx>/<fix>"
    if let Some(rest) = id.strip_prefix("matches/") {
        if let Some((lobby, "copy")) = rest.rsplit_once('/') {
            if let Err(e) = host::copy(lobby) {
                s.error = e;
            }
        }
        return;
    }
    if let Some(rest) = id.strip_prefix("doctor/") {
        if let Some((idx_str, action)) = rest.rsplit_once('/') {
            match action {
                "download" => s.start_op(AsyncOp::DownloadServer, "download_server", json!({})),
                "settings" => s.tab = TAB_SETTINGS,
                "firewall" => {
                    let ports = idx_str
                        .parse::<usize>()
                        .ok()
                        .and_then(|i| s.doctor_checks.get(i))
                        .and_then(|c| at(c, "fix.ports"))
                        .cloned()
                        .unwrap_or_else(|| json!([]));
                    s.start_op(
                        AsyncOp::FixFirewall,
                        "fix_firewall",
                        json!({ "ports": ports }),
                    );
                }
                _ => {}
            }
        }
        return;
    }

    match id {
        "download_server" => s.start_op(AsyncOp::DownloadServer, "download_server", json!({})),
        "check_update" => s.start_op(
            AsyncOp::CheckUpdate,
            "check_update",
            json!({ "force": true }),
        ),
        "start_server" => match call("start_server", &json!({})) {
            Ok(v) => {
                s.state = v;
                host::notify("Starting Echo-RS servers", Tone::Good);
            }
            Err(e) => s.error = e,
        },
        "drain_server" => match call("drain_server", &json!({})) {
            Ok(v) => {
                s.state = v;
                host::notify("Draining matches before stopping", Tone::Normal);
            }
            Err(e) => s.error = e,
        },
        "stop_server" => match call("stop_server", &json!({})) {
            Ok(v) => {
                s.state = v;
                host::notify("Stopping Echo-RS servers", Tone::Normal);
            }
            Err(e) => s.error = e,
        },
        "update_when_empty" => match call("update_when_empty", &json!({})) {
            Ok(v) => {
                s.state = v;
                host::notify("Update will install once matches finish", Tone::Normal);
            }
            Err(e) => s.error = e,
        },
        "update_now" => match call("update_now", &json!({})) {
            Ok(v) => {
                s.state = v;
                host::notify("Updating Echo-RS now", Tone::Normal);
            }
            Err(e) => s.error = e,
        },
        "servers_dec" => {
            let cur = s.cfg_u64("server_count", 4).saturating_sub(1).max(1);
            s.patch(json!({ "server_count": cur }));
        }
        "servers_inc" => {
            let cur = (s.cfg_u64("server_count", 4) + 1).min(128);
            s.patch(json!({ "server_count": cur }));
        }
        "console_copy" => {
            s.ensure_console();
            if let Some(h) = s.log_handle {
                if let Err(e) = server_host::console_copy(h, &s.console_filter) {
                    s.error = e;
                }
            }
        }
        "console_clear" => {
            let _ = call("clear_console", &json!({}));
        }
        "open_logs" => {
            if let Err(e) = call("open_folder", &json!({ "which": "logs" })) {
                s.error = e;
            }
        }
        "open_replays" => {
            if let Err(e) = call("open_folder", &json!({ "which": "replays" })) {
                s.error = e;
            }
        }
        "open_data" => {
            if let Err(e) = call("open_folder", &json!({ "which": "data" })) {
                s.error = e;
            }
        }
        "open_playit" => {
            if let Err(e) = call("open_playit", &json!({})) {
                s.error = e;
            }
        }
        "toggle_playit_guide" => {
            s.show_playit_guide = !s.show_playit_guide;
        }
        "link_launcher_account" => {
            s.start_op(
                AsyncOp::LinkLauncherAccount,
                "link_launcher_account",
                json!({}),
            );
        }
        "discord_sign_in" => {
            s.start_op(AsyncOp::DiscordSignIn, "start_discord_sign_in", json!({}));
        }
        "cancel_sign_in" => {
            if let Ok(v) = call("cancel_sign_in", &json!({})) {
                s.state = v;
            }
        }
        "toggle_password" => {
            s.show_password = !s.show_password;
        }
        "save_password" => match call("save_secret", &json!({ "field": "password" })) {
            Ok(v) => {
                s.state = v;
                host::notify("Saved your EchoVRCE account for the servers", Tone::Good);
            }
            Err(e) => s.error = e,
        },
        "sign_out_account" => match call("sign_out_account", &json!({})) {
            Ok(v) => {
                s.state = v;
                host::notify("The servers' EchoVRCE account is forgotten", Tone::Normal);
            }
            Err(e) => s.error = e,
        },
        "refresh_guilds" => {
            s.start_op(AsyncOp::RefreshGuilds, "refresh_guilds", json!({}));
        }
        "save_config_json" => match call("save_secret", &json!({ "field": "config_json" })) {
            Ok(v) => {
                s.state = v;
                host::notify("Saved backend config", Tone::Good);
            }
            Err(e) => s.error = e,
        },
        "clear_config_json" => match call("clear_secret", &json!({ "field": "config_json" })) {
            Ok(v) => {
                s.state = v;
                host::notify("Cleared backend config", Tone::Normal);
            }
            Err(e) => s.error = e,
        },
        "save_webhook" => match call("save_secret", &json!({ "field": "webhook" })) {
            Ok(v) => {
                s.state = v;
                host::notify("Saved Discord webhook", Tone::Good);
            }
            Err(e) => s.error = e,
        },
        "clear_webhook" => match call("clear_secret", &json!({ "field": "webhook" })) {
            Ok(v) => {
                s.state = v;
                host::notify("Cleared Discord webhook", Tone::Normal);
            }
            Err(e) => s.error = e,
        },
        "test_webhook" => {
            s.start_op(AsyncOp::TestWebhook, "test_webhook", json!({}));
        }
        "start_replay_link" => {
            s.start_op(AsyncOp::ReplayLink, "start_replay_link", json!({}));
        }
        "cancel_replay_link" => {
            if let Ok(v) = call("cancel_replay_link", &json!({})) {
                s.state = v;
            }
        }
        "forget_replay_key" => match call("forget_replay_key", &json!({})) {
            Ok(v) => {
                s.state = v;
                host::notify("Unlinked Replay Bot", Tone::Normal);
            }
            Err(e) => s.error = e,
        },
        "run_doctor" => {
            s.doctor_ran = true;
            s.start_op(AsyncOp::Doctor, "doctor", json!({}));
        }
        _ => {}
    }
}

fn handle_change(s: &mut S, id: &str, val: &str) {
    s.error.clear();
    match id {
        "radio:frame_hz" => {
            let hz: u64 = if val == "180" { 180 } else { 120 };
            s.patch(json!({ "frame_hz": hz }));
        }
        "radio:cheat_checks" => {
            let mode = if val == "enforce" { "enforce" } else { "log" };
            s.patch(json!({ "cheat_checks": mode }));
        }
        "server_count" => {
            if let Ok(n) = val.trim().parse::<u64>() {
                s.patch(json!({ "server_count": n.clamp(1, 128) }));
            } else {
                s.error = "Game server count must be a number between 1 and 128.".into();
            }
        }
        "udp_port" => {
            if let Ok(p) = val.trim().parse::<u64>() {
                if (1024..=65535).contains(&p) {
                    s.patch(json!({ "udp_port": p }));
                } else {
                    s.error = "First UDP port must be between 1024 and 65535.".into();
                }
            } else {
                s.error = "First UDP port must be a valid port number.".into();
            }
        }
        "mode_choice" => s.patch(json!({ "mode_choice": val })),
        "only_mode" => s.patch(json!({ "only_mode": val })),
        "console_filter" => s.console_filter = val.to_string(),
        "sign_in" => s.patch(json!({ "sign_in": val })),
        "builtin_bind" => s.patch(json!({ "builtin_bind": val })),
        "discord_id" => s.patch(json!({ "discord_id": val.trim() })),
        "region" => s.patch(json!({ "region": val })),
        "guilds" => s.patch(json!({ "guilds": val })),
        "playit_tunnels" => s.patch(json!({ "playit_tunnels": val })),
        "public_ip" => s.patch(json!({ "public_ip": val })),
        "replays_which" => s.patch(json!({ "replays": { "which": val } })),
        "replays_hz" => {
            if let Ok(n) = val.trim().parse::<u64>() {
                s.patch(json!({ "replays": { "hz": n.clamp(1, 240) } }));
            }
        }
        "replays_min_secs" => {
            if let Ok(n) = val.trim().parse::<u64>() {
                s.patch(json!({ "replays": { "min_secs": n.min(3600) } }));
            }
        }
        "replays_keep_days" => {
            if let Ok(n) = val.trim().parse::<u64>() {
                s.patch(json!({ "replays": { "keep_days": n.min(3650) } }));
            }
        }
        _ => {}
    }
}

fn handle_toggle(s: &mut S, id: &str, on: bool) {
    s.error.clear();
    if let Some(mode_id) = id.strip_prefix("allow_mode:") {
        let mut excluded = s.cfg_str_list("excluded_modes");
        if on {
            excluded.retain(|m| m != mode_id);
        } else if !excluded.iter().any(|m| m == mode_id) {
            excluded.push(mode_id.to_string());
        }
        s.patch(json!({ "excluded_modes": excluded }));
        return;
    }
    if let Some(map_id) = id.strip_prefix("allow_map:") {
        let mut excluded = s.cfg_str_list("excluded_maps");
        if on {
            excluded.retain(|m| m != map_id);
        } else if !excluded.iter().any(|m| m == map_id) {
            excluded.push(map_id.to_string());
        }
        s.patch(json!({ "excluded_maps": excluded }));
        return;
    }
    if let Some(gid) = id.strip_prefix("guild:") {
        let current = s.cfg_str("guilds", "");
        let mut list: Vec<String> = current
            .split([',', ' ', '\n'])
            .map(str::trim)
            .filter(|x| !x.is_empty() && x.bytes().all(|b| b.is_ascii_digit()))
            .map(str::to_string)
            .collect();
        if on {
            if !list.iter().any(|x| x == gid) {
                list.push(gid.to_string());
            }
        } else {
            list.retain(|x| x != gid);
        }
        s.patch(json!({ "guilds": list.join(", ") }));
        return;
    }

    match id {
        "echo_combat" => s.patch(json!({ "echo_combat": on })),
        "faster_player_updates" => s.patch(json!({ "faster_player_updates": on })),
        "allow_8v8" => s.patch(json!({ "allow_8v8": on })),
        "debug_logging" => s.patch(json!({ "debug_logging": on })),
        "console_follow" => s.console_follow = on,
        "public_matchmaking" => s.patch(json!({ "public_matchmaking": on })),
        "use_playit" => s.patch(json!({ "use_playit": on })),
        "upnp" => s.patch(json!({ "upnp": on })),
        "replays_on" => s.patch(json!({ "replays": { "on": on } })),
        "replays_upload" => s.patch(json!({ "replays": { "upload": on } })),
        "auto_update" => s.patch(json!({ "auto_update": on })),
        "alerts_desktop" => s.patch(json!({ "alerts_desktop": on })),
        "autostart" => match call("set_autostart", &json!({ "on": on })) {
            Ok(v) => s.state = v,
            Err(e) => s.error = e,
        },
        _ => {}
    }
}

fn handle_service_done(s: &mut S, ticket: u32, result: Result<String, String>) {
    let Some(pos) = s.pending.iter().position(|(t, _)| *t == ticket) else {
        return;
    };
    let (_, op) = s.pending.remove(pos);
    match (op, result) {
        (AsyncOp::DownloadServer, Ok(body)) => {
            let v = parse(&body);
            let tag = text_at(&v, "tag");
            host::notify(&format!("Echo-RS {tag} installed"), Tone::Good);
            s.refresh();
            if s.tab == TAB_DOCTOR {
                s.start_op(AsyncOp::Doctor, "doctor", json!({}));
            }
        }
        (AsyncOp::CheckUpdate, Ok(body)) => {
            let v = parse(&body);
            if !text_at(&v, "updated").is_empty() {
                host::notify(
                    &format!("Updated Echo-RS to {}", text_at(&v, "updated")),
                    Tone::Good,
                );
            } else if truthy(at(&v, "up_to_date")) {
                host::notify("Echo-RS is up to date", Tone::Good);
            } else {
                host::notify("Checking GitHub for Echo-RS updates…", Tone::Normal);
            }
            s.refresh();
        }
        (AsyncOp::LinkLauncherAccount | AsyncOp::DiscordSignIn, Ok(body)) => {
            let v = parse(&body);
            let who = text_at(&v, "username");
            let label = if who.is_empty() {
                text_at(&v, "discord_id")
            } else {
                who
            };
            host::notify(&format!("Signed in to EchoVRCE as {label}"), Tone::Good);
            s.refresh();
            if s.tab == TAB_DOCTOR {
                s.start_op(AsyncOp::Doctor, "doctor", json!({}));
            }
        }
        (AsyncOp::RefreshGuilds, Ok(_)) => {
            host::notify("Guild list refreshed", Tone::Good);
            s.refresh();
        }
        (AsyncOp::Doctor, Ok(body)) => {
            let v = parse(&body);
            s.doctor_checks = v.as_array().cloned().unwrap_or_default();
        }
        (AsyncOp::FixFirewall, Ok(_)) => {
            host::notify("Windows Firewall updated for your server ports", Tone::Good);
            s.start_op(AsyncOp::Doctor, "doctor", json!({}));
        }
        (AsyncOp::ReplayLink, Ok(body)) => {
            let v = parse(&body);
            let user = text_at(&v, "user");
            host::notify(&format!("Linked Replay Bot as {user}"), Tone::Good);
            s.refresh();
        }
        (AsyncOp::TestWebhook, Ok(_)) => {
            host::notify("Test alert sent to Discord webhook", Tone::Good);
        }
        (_, Err(e)) => {
            s.error = e;
            s.refresh();
        }
    }
}

// ---- Rendering ----

fn render(ui: &mut Ui, s: &S) {
    // Left column: main tabbed card (NO Balance tab).
    ui.card(0, "", "", |c| {
        c.tabs(
            "main_tabs",
            &["Servers", "Games", "Console", "Settings", "Doctor"],
            s.tab,
            |t| {
                if !s.error.is_empty() {
                    t.text(&s.error, Tone::Bad);
                }
                if !s.notice.is_empty() {
                    t.text(&s.notice, Tone::Good);
                }
                match s.tab {
                    TAB_SERVERS => render_servers_tab(t, s),
                    TAB_GAMES => render_games_tab(t, s),
                    TAB_CONSOLE => render_console_tab(t, s),
                    TAB_SETTINGS => render_settings_tab(t, s),
                    TAB_DOCTOR => render_doctor_tab(t, s),
                    _ => render_servers_tab(t, s),
                }
            },
        );
    });

    // Right column: status & quick actions sidebar.
    render_sidebar(ui, s);
}

fn render_servers_tab(c: &mut Kids, s: &S) {
    let binary_present = at(&s.state, "binary_present")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let downloading = s.is_busy(AsyncOp::DownloadServer);
    let checking = s.is_busy(AsyncOp::CheckUpdate);
    let live = s.is_live();

    if !binary_present {
        c.warn("Echo-RS server binary isn't downloaded yet. Download the latest release from github.com/echo-vrce/Echo-RS to start hosting.");
        c.button(
            button(
                "download_server",
                if downloading {
                    "Downloading Echo-RS…"
                } else {
                    "Download Echo-RS"
                },
            )
            .primary()
            .enabled(!downloading),
        );
    }

    let sup_state = s.sup_state();
    let (state_label, state_tone) = match sup_state.as_str() {
        "running" => ("Running", Tone::Good),
        "starting" => ("Starting", Tone::Warn),
        "draining" => ("Draining matches", Tone::Warn),
        "updating" => ("Updating Echo-RS", Tone::Warn),
        "backoff" => ("Waiting to restart", Tone::Warn),
        "failed" => ("Stopped on an error", Tone::Bad),
        _ => ("Stopped", Tone::Muted),
    };
    c.chip(state_label, state_tone);

    let count = at(&s.state, "effective_server_count")
        .and_then(Value::as_u64)
        .unwrap_or_else(|| s.cfg_u64("server_count", 4));
    let udp_port = s.cfg_u64("udp_port", 6792);
    let udp_last = at(&s.state, "udp_last")
        .and_then(Value::as_u64)
        .unwrap_or(udp_port + count.saturating_sub(1));
    let hz = if s.cfg_u64("frame_hz", 120) == 180 {
        180
    } else {
        120
    };
    let tag = text_at(&s.state, "installed_tag");
    let ver = if tag.is_empty() {
        String::new()
    } else {
        format!(" · Echo-RS {tag}")
    };
    let plural = if count == 1 { "" } else { "s" };
    c.muted(format!(
        "{count} game server{plural} · {hz} Hz · UDP {udp_port}–{udp_last}{ver}"
    ));

    // Supervisor update banner.
    let upd_kind = text_at(&s.state, "supervisor.update.kind");
    let upd_detail = text_at(&s.state, "supervisor.update.detail");
    match upd_kind.as_str() {
        "checking" => {
            c.muted("Checking github.com/echo-vrce/Echo-RS for updates…");
        }
        "downloading" => {
            c.text(format!("Downloading Echo-RS {upd_detail}…"), Tone::Warn);
        }
        "ready" => {
            c.text(
                format!("Echo-RS {upd_detail} is downloaded and ready to install."),
                Tone::Good,
            );
            c.buttons(vec![
                button("update_when_empty", "Update when empty").primary(),
                button("update_now", "Update now").danger(),
            ]);
        }
        "draining_for" => {
            c.text(
                format!("Draining active matches before installing Echo-RS {upd_detail}…"),
                Tone::Warn,
            );
            c.button(button("update_now", "Update now (stop matches)").danger());
        }
        "installed" => {
            c.text(format!("Updated to Echo-RS {upd_detail}."), Tone::Good);
        }
        "failed" if !upd_detail.is_empty() => {
            c.warn(format!("Update check failed: {upd_detail}"));
        }
        _ => {}
    }

    let last_err = text_at(&s.state, "supervisor.last_error");
    if !last_err.is_empty() && matches!(sup_state.as_str(), "failed" | "backoff") {
        c.text(format!("Last error: {last_err}"), Tone::Bad);
    }

    let problems: Vec<String> = at(&s.state, "problems")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    if !live {
        for p in &problems {
            c.warn(p.clone());
        }
    }

    // Start / Drain / Stop controls.
    if live {
        c.buttons(vec![
            button("drain_server", "Drain & stop")
                .enabled(sup_state != "draining")
                .hint("Stop taking new matches and exit once current matches finish"),
            button("stop_server", "Stop now").danger(),
            button(
                "check_update",
                if checking {
                    "Checking…"
                } else {
                    "Check for updates"
                },
            )
            .enabled(!checking),
        ]);
    } else {
        let mut btns = vec![button("start_server", "Start servers")
            .primary()
            .enabled(binary_present && problems.is_empty())];
        if binary_present {
            btns.push(
                button(
                    "check_update",
                    if checking {
                        "Checking…"
                    } else {
                        "Check for updates"
                    },
                )
                .enabled(!checking),
            );
        }
        c.buttons(btns);
    }

    // Live server count (1–128).
    let raw_count = s.cfg_u64("server_count", 4);
    c.field(
        "server_count",
        "Simultaneous game servers (1–128)",
        &raw_count.to_string(),
        "4",
    );
    c.buttons(vec![
        button("servers_dec", "- 1 server").enabled(raw_count > 1),
        button("servers_inc", "+ 1 server").enabled(raw_count < 128),
    ]);

    // Strictly two radio buttons for frame rate: 120 Hz or 180 Hz (no slider).
    c.radio(
        "frame_hz",
        "Server frame rate",
        vec![
            ("120".into(), "120 Hz".into()),
            ("180".into(), "180 Hz".into()),
        ],
        &hz.to_string(),
    );
    c.muted("120 Hz is standard; 180 Hz runs a higher simulation tick rate. Changes apply live to running servers.");

    // Live matches table.
    let mut rows = Vec::new();
    let mut idle_ports: Vec<String> = Vec::new();
    if let Some(servers) = at(&s.state, "live.servers").and_then(Value::as_array) {
        for inst in servers {
            let port = inst.get("port").and_then(Value::as_u64).unwrap_or(0);
            if let Some(sess) = inst.get("session").filter(|v| !v.is_null()) {
                let mode = mode_label(&text_at(sess, "mode"));
                let map = map_label(&text_at(sess, "map"));
                let lobby = text_at(sess, "lobby");
                let players = sess
                    .get("players")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let score_summary = text_at(sess, "score_summary");
                let player_names: Vec<String> = players
                    .iter()
                    .map(|p| {
                        let name = text_at(p, "name");
                        let ping = p
                            .get("ping_ms")
                            .and_then(Value::as_u64)
                            .map(|ms| format!(" ({ms}ms)"))
                            .unwrap_or_default();
                        format!("{name}{ping}")
                    })
                    .collect();
                let mut detail_parts = Vec::new();
                if !score_summary.is_empty() {
                    detail_parts.push(score_summary);
                }
                if !player_names.is_empty() {
                    detail_parts.push(player_names.join(", "));
                }
                let btns = if lobby.is_empty() {
                    Vec::new()
                } else {
                    vec![button("copy", "Copy Lobby ID").icon("copy")]
                };
                rows.push(Row {
                    key: lobby.clone(),
                    cells: vec![
                        cell(format!("{mode} · {map}")),
                        chip_cell(format!("{} players", players.len()), Tone::Good),
                        chip_cell(format!("UDP {port}"), Tone::Muted),
                    ],
                    detail: detail_parts.join("  —  "),
                    buttons: btns,
                });
            } else if port > 0 {
                idle_ports.push(port.to_string());
            }
        }
    }

    let empty_msg = if live {
        if idle_ports.is_empty() {
            "Waiting for Echo-RS to report game server instances…".to_string()
        } else {
            format!(
                "No active matches right now. {} server(s) ready on UDP {}.",
                idle_ports.len(),
                idle_ports.join(", ")
            )
        }
    } else {
        "Servers are stopped. Click Start servers to begin hosting.".to_string()
    };
    c.table("matches", rows, &empty_msg);
    if live && !idle_ports.is_empty() {
        c.muted(format!("Idle ports ready: UDP {}", idle_ports.join(", ")));
    }
}

fn render_games_tab(c: &mut Kids, s: &S) {
    c.muted("Configure which game modes, maps, and server rules your Echo-RS instances host. Balance settings are locked to stock/server defaults.");

    let mode_choice = s.cfg_str("mode_choice", "all");
    c.choice(
        "mode_choice",
        "Hosted game modes",
        vec![
            ("all".into(), "All modes".into()),
            ("only_one".into(), "Only one mode".into()),
            ("exclude".into(), "Exclude selected modes".into()),
        ],
        &mode_choice,
    );

    if mode_choice == "only_one" {
        let only_mode = s.cfg_str("only_mode", "echo_arena");
        c.choice(
            "only_mode",
            "Mode to host",
            MODES
                .iter()
                .map(|(k, v)| ((*k).into(), (*v).into()))
                .collect(),
            &only_mode,
        );
    } else if mode_choice == "exclude" {
        let excluded = s.cfg_str_list("excluded_modes");
        c.muted("Uncheck any mode you do not want this PC to host:");
        for (id, label) in MODES {
            let allowed = !excluded.iter().any(|x| x == id);
            c.toggle(
                &format!("allow_mode:{id}"),
                &format!("Host {label}"),
                allowed,
            );
        }
    }

    // Map filters.
    let excluded_maps = s.cfg_str_list("excluded_maps");
    c.muted("Hosted maps (uncheck to exclude):");
    for (id, label) in MAPS {
        let allowed = !excluded_maps.iter().any(|x| x == id);
        c.toggle(
            &format!("allow_map:{id}"),
            &format!("Allow {label}"),
            allowed,
        );
    }

    // Cheat checks: strictly Log or Enforce only (never Off).
    let cheat = match s.cfg_str("cheat_checks", "log").as_str() {
        "enforce" => "enforce",
        _ => "log",
    };
    c.radio(
        "cheat_checks",
        "Cheat checks",
        vec![
            ("log".into(), "Log".into()),
            ("enforce".into(), "Enforce".into()),
        ],
        cheat,
    );
    let cheat_help = if cheat == "enforce" {
        "Caps impossible damage, drops shots above fire rate, and ignores impossible hits."
    } else {
        "Impossible damage, fire rate, wall hits, speed, and throws are logged without blocking."
    };
    c.muted(cheat_help);

    // Server gameplay / performance toggles (no balance controls).
    c.toggle(
        "echo_combat",
        "EchoCombat (VeilNet)",
        s.cfg_bool("echo_combat", true),
    );
    c.toggle(
        "faster_player_updates",
        "Faster player updates (event-driven)",
        s.cfg_bool("faster_player_updates", true),
    );
    c.toggle(
        "allow_8v8",
        "Allow up to 8v8 matches",
        s.cfg_bool("allow_8v8", false),
    );
    c.toggle(
        "debug_logging",
        "Verbose debug logging (high log volume)",
        s.cfg_bool("debug_logging", false),
    );
}

fn render_console_tab(c: &mut Kids, s: &S) {
    c.field(
        "console_filter",
        "Filter console lines",
        &s.console_filter,
        "Type to filter (case-insensitive)…",
    );
    c.toggle("console_follow", "Follow newest lines", s.console_follow);
    c.buttons(vec![
        button("console_copy", "Copy shown").icon("copy"),
        button("console_clear", "Clear view"),
        button("open_logs", "Open logs folder").icon("folder"),
    ]);
    let log_id = s.log_handle.unwrap_or(1);
    c.log_view(log_id, &s.console_filter, s.console_follow, false, 24);
}

/// The EchoVRCE account the servers register as: the launcher's, one signed in with a code,
/// or a Discord ID and password.
fn account_section(c: &mut Kids, s: &S, live: bool) {
    let username = text_at(&s.state, "account.username");
    let discord_id = text_at(&s.state, "account.discord_id");
    let flag = |key: &str| at(&s.state, key).and_then(Value::as_bool).unwrap_or(false);
    let (linked, has_password) = (flag("linked"), flag("has_password"));

    if linked || !discord_id.is_empty() {
        let who = match (username.is_empty(), discord_id.is_empty()) {
            (true, _) => format!("Discord ID {discord_id}"),
            (false, true) => username,
            (false, false) => format!("{username} ({discord_id})"),
        };
        c.text(
            format!("The servers register with EchoVRCE as {who}."),
            Tone::Good,
        );
        let mut buttons = vec![button("sign_out_account", "Sign out")
            .danger()
            .enabled(!live)];
        if linked {
            let refreshing = s.is_busy(AsyncOp::RefreshGuilds);
            let label = if refreshing {
                "Refreshing guilds…"
            } else {
                "Refresh guilds"
            };
            buttons.push(button("refresh_guilds", label).enabled(!live && !refreshing));
        }
        c.buttons(buttons);
        return;
    }

    c.warn("The servers aren't signed in to EchoVRCE yet.");
    let launcher_signed_in = at(&s.info, "echovrce.signed_in")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let linking = s.is_busy(AsyncOp::LinkLauncherAccount);
    let signing_in = s.is_busy(AsyncOp::DiscordSignIn);
    let free = !linking && !signing_in;
    let mut buttons = Vec::new();
    if launcher_signed_in {
        let label = if linking {
            "Signing the servers in…"
        } else {
            "Use the launcher's account"
        };
        buttons.push(
            button("link_launcher_account", label)
                .primary()
                .enabled(free),
        );
    }
    let label = if signing_in {
        "Waiting for approval…"
    } else {
        "Sign in with a code"
    };
    buttons.push(button("discord_sign_in", label).enabled(free));
    let label = if s.show_password {
        "Hide password"
    } else {
        "Use a password…"
    };
    buttons.push(button("toggle_password", label).enabled(free));
    c.buttons(buttons);

    if text_at(&s.state, "sign_in_flow.kind") == "waiting" {
        let url = text_at(&s.state, "sign_in_flow.url");
        c.value(
            "Approve this code on echovrce.com",
            text_at(&s.state, "sign_in_flow.code"),
            true,
        );
        if !url.is_empty() {
            c.value("Approval page", url, true);
        }
        c.button(button("cancel_sign_in", "Cancel sign-in"));
    }

    if s.show_password || has_password {
        // Before one is set: the ID the launcher is signed in with.
        let typed = s.cfg_str("discord_id", "");
        let shown = if typed.is_empty() {
            text_at(&s.state, "launcher_discord_id")
        } else {
            typed
        };
        c.field(
            "discord_id",
            "Your Discord ID",
            &shown,
            "A number of 17 to 20 digits (Discord: Copy User ID)",
        );
        c.secret(
            "password",
            "EchoVRCE password (not Discord's; kept in OS secrets)",
            "The password of your EchoVRCE account",
        );
        c.button(button("save_password", "Save password").primary());
    }
}

fn render_settings_tab(c: &mut Kids, s: &S) {
    let live = s.is_live();

    // 1. Connection & backend mode
    let sign_in = s.cfg_str("sign_in", "discord");
    c.choice(
        "sign_in",
        "Connection mode",
        vec![
            ("discord".into(), "EchoVRCE".into()),
            ("config".into(), "Custom config.json / ServerDB URL".into()),
            (
                "builtin".into(),
                "Standalone LAN (no external backend)".into(),
            ),
        ],
        &sign_in,
    );

    match sign_in.as_str() {
        "discord" => {
            account_section(c, s, live);

            // Guild selection
            if let Some(guilds) = at(&s.state, "guilds").and_then(Value::as_array) {
                let host_guilds: Vec<&Value> = guilds
                    .iter()
                    .filter(|g| g.get("host").and_then(Value::as_bool).unwrap_or(false))
                    .collect();
                if !host_guilds.is_empty() {
                    let current = s.cfg_str("guilds", "");
                    let selected_ids: Vec<&str> = current
                        .split([',', ' ', '\n'])
                        .map(str::trim)
                        .filter(|x| !x.is_empty())
                        .collect();
                    c.muted("Guilds where your account has the server host role (leave all unchecked to host for all of them):");
                    for g in host_guilds {
                        let gid = text_at(g, "id");
                        let gname = text_at(g, "name");
                        let on = selected_ids.iter().any(|x| *x == gid);
                        c.toggle(&format!("guild:{gid}"), &format!("{gname} ({gid})"), on);
                    }
                }
            }

            c.field(
                "guilds",
                "Guild IDs (comma-separated, empty = all host guilds)",
                &s.cfg_str("guilds", ""),
                "Leave empty for all guilds with host role",
            );
            c.field(
                "region",
                "Region(s)",
                &s.cfg_str("region", "default"),
                "default",
            );
            c.toggle(
                "public_matchmaking",
                "Accept public matchmaking (off = /allocate only)",
                s.cfg_bool("public_matchmaking", true),
            );
        }
        "config" => {
            let bkind = text_at(&s.state, "config_backend.kind");
            let bdetail = text_at(&s.state, "config_backend.detail");
            match bkind.as_str() {
                "ok" => c.text(format!("Backend configured: {bdetail}"), Tone::Good),
                "bad" => c.text(bdetail, Tone::Bad),
                _ => c.warn("Paste your EchoRelay / Nakama config.json or ws:// ServerDB URL below and click Save config."),
            };
            c.secret(
                "config_json",
                "Backend config.json or ws:// ServerDB URL (kept in OS secrets)",
                "Paste config.json or ws://host:port/…",
            );
            c.buttons(vec![
                button("save_config_json", "Save config").primary(),
                button("clear_config_json", "Clear config")
                    .danger()
                    .enabled(
                        at(&s.state, "has_config_json")
                            .and_then(Value::as_bool)
                            .unwrap_or(false),
                    ),
            ]);
            c.field(
                "region",
                "Region(s)",
                &s.cfg_str("region", "default"),
                "default",
            );
            c.field(
                "guilds",
                "Guild IDs (optional, comma-separated)",
                &s.cfg_str("guilds", ""),
                "Leave empty for default",
            );
            c.toggle(
                "public_matchmaking",
                "Accept public matchmaking (off = /allocate only)",
                s.cfg_bool("public_matchmaking", true),
            );
        }
        "builtin" => {
            c.muted("Standalone LAN mode runs Echo-RS with its built-in matchmaking backend (no external account or internet required).");
            c.field(
                "builtin_bind",
                "LAN bind address (IP:port)",
                &s.cfg_str("builtin_bind", "0.0.0.0:7777"),
                "0.0.0.0:7777",
            );
        }
        _ => {}
    }

    // 2. Networking & Ports
    let udp_port = s.cfg_u64("udp_port", 6792);
    let udp_last = at(&s.state, "udp_last")
        .and_then(Value::as_u64)
        .unwrap_or(udp_port);
    c.field(
        "udp_port",
        &format!("First UDP port (uses UDP {udp_port}–{udp_last})"),
        &udp_port.to_string(),
        "6792",
    );

    let use_playit = s.cfg_bool("use_playit", false);
    c.toggle(
        "use_playit",
        "Use playit.gg tunnels (skip router port forwarding)",
        use_playit,
    );
    if use_playit {
        c.field(
            "playit_tunnels",
            "playit.gg tunnel addresses (host:port or host:first-last)",
            &s.cfg_str("playit_tunnels", ""),
            "name.gl.at.ply.gg:41234",
        );
        c.buttons(vec![
            button("open_playit", "Open playit.gg"),
            button(
                "toggle_playit_guide",
                if s.show_playit_guide {
                    "Hide setup guide"
                } else {
                    "Show 5-step playit.gg guide"
                },
            ),
        ]);
        if s.show_playit_guide {
            c.muted("1. Install and run the playit.gg agent on this PC.\n2. Create a Custom UDP tunnel (or port range) pointing to 127.0.0.1 and your First UDP port.\n3. Copy the public address (for example name.gl.at.ply.gg:41234) into the field above.\n4. Keep the playit.gg agent running while hosting.\n5. Start your servers.");
        }
    } else {
        c.toggle(
            "upnp",
            "Request automatic UPnP port forwarding",
            s.cfg_bool("upnp", true),
        );
        c.field(
            "public_ip",
            "Public IP override (leave empty to auto-detect)",
            &s.cfg_str("public_ip", ""),
            "Auto-detect",
        );
    }

    // 3. Replays
    let replays_on = at(&s.state, "cfg.replays.on")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    c.toggle(
        "replays_on",
        "Record Arena matches as .butter replays",
        replays_on,
    );
    if replays_on {
        let which = text_at(&s.state, "cfg.replays.which");
        c.choice(
            "replays_which",
            "Which matches to record",
            vec![
                ("all".into(), "All Arena matches".into()),
                ("public".into(), "Public matches only".into()),
                ("private".into(), "Private matches only".into()),
            ],
            if which.is_empty() { "all" } else { &which },
        );
        c.field(
            "replays_hz",
            "Replay sample rate (Hz)",
            &text_at(&s.state, "cfg.replays.hz"),
            "60",
        );
        c.field(
            "replays_min_secs",
            "Minimum match length to keep (seconds)",
            &text_at(&s.state, "cfg.replays.min_secs"),
            "60",
        );
        c.field(
            "replays_keep_days",
            "Delete replays older than N days (0 = keep forever)",
            &text_at(&s.state, "cfg.replays.keep_days"),
            "0",
        );
        c.button(button("open_replays", "Open replays folder").icon("folder"));

        let replay_user = text_at(&s.state, "replay_linked");
        let linking_replay = s.is_busy(AsyncOp::ReplayLink);
        let upload = at(&s.state, "cfg.replays.upload")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        c.toggle(
            "replays_upload",
            "Upload kept replays to Replay Bot",
            upload,
        );
        if !replay_user.is_empty() {
            c.text(format!("Replay Bot linked as {replay_user}."), Tone::Good);
            c.button(button("forget_replay_key", "Unlink Replay Bot").danger());
        } else {
            c.button(
                button(
                    "start_replay_link",
                    if linking_replay {
                        "Waiting for Replay Bot authorisation…"
                    } else {
                        "Link Replay Bot (Discord)"
                    },
                )
                .enabled(!linking_replay),
            );
            if text_at(&s.state, "replay_link_flow.kind") == "waiting" {
                let url = text_at(&s.state, "replay_link_flow.url");
                if !url.is_empty() {
                    c.value("Authorise Replay Bot in browser", url, true);
                }
                c.button(button("cancel_replay_link", "Cancel link"));
            }
        }
    }

    // 4. Autostart, auto-updates & alerts
    c.toggle(
        "autostart",
        "Start servers automatically at login",
        at(&s.state, "autostart")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    );
    c.toggle(
        "auto_update",
        "Auto-update Echo-RS server files from GitHub",
        s.cfg_bool("auto_update", true),
    );
    c.toggle(
        "alerts_desktop",
        "Desktop notifications on errors / crash loops",
        at(&s.state, "cfg.alerts.desktop")
            .and_then(Value::as_bool)
            .unwrap_or(true),
    );

    let has_webhook = at(&s.state, "has_webhook")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let webhook_valid = at(&s.state, "webhook_valid")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if has_webhook {
        c.text(
            if webhook_valid {
                "Discord webhook saved."
            } else {
                "Saved webhook URL doesn't look like a Discord webhook."
            },
            if webhook_valid {
                Tone::Good
            } else {
                Tone::Warn
            },
        );
    }
    c.secret(
        "webhook",
        "Discord alert webhook URL (kept in OS secrets)",
        "https://discord.com/api/webhooks/…",
    );
    let testing_wh = s.is_busy(AsyncOp::TestWebhook);
    c.buttons(vec![
        button("save_webhook", "Save webhook"),
        button(
            "test_webhook",
            if testing_wh {
                "Sending test…"
            } else {
                "Test webhook"
            },
        )
        .enabled(webhook_valid && !testing_wh),
        button("clear_webhook", "Clear webhook")
            .danger()
            .enabled(has_webhook),
    ]);
}

fn render_doctor_tab(c: &mut Kids, s: &S) {
    let busy = s.is_busy(AsyncOp::Doctor);
    let downloading = s.is_busy(AsyncOp::DownloadServer);
    let fw_busy = s.is_busy(AsyncOp::FixFirewall);

    c.muted("Checks Echo-RS installation, backend sign-in, UDP port availability, network/IP reachability, and Windows Firewall rules.");
    c.button(
        button("run_doctor", if busy { "Checking…" } else { "Check again" })
            .primary()
            .enabled(!busy),
    );

    let mut rows = Vec::new();
    for (idx, chk) in s.doctor_checks.iter().enumerate() {
        let name = text_at(chk, "name");
        let level = text_at(chk, "level");
        let detail = text_at(chk, "text");
        let fix_kind = text_at(chk, "fix.kind");
        let (chip_text, tone) = match level.as_str() {
            "good" => ("OK", Tone::Good),
            "warn" => ("WARN", Tone::Warn),
            _ => ("FAIL", Tone::Bad),
        };
        let mut btns = Vec::new();
        match fix_kind.as_str() {
            "download_server" => {
                btns.push(
                    button(
                        "download",
                        if downloading {
                            "Downloading…"
                        } else {
                            "Download Echo-RS"
                        },
                    )
                    .primary()
                    .enabled(!downloading),
                );
            }
            "sign_in" => {
                btns.push(button("settings", "Open Settings"));
            }
            "firewall" => {
                btns.push(
                    button(
                        "firewall",
                        if fw_busy {
                            "Updating Firewall…"
                        } else {
                            "Allow in Firewall"
                        },
                    )
                    .primary()
                    .enabled(!fw_busy),
                );
            }
            _ => {}
        }
        rows.push(Row {
            key: idx.to_string(),
            cells: vec![cell(name), chip_cell(chip_text, tone)],
            detail,
            buttons: btns,
        });
    }

    let empty = if busy {
        "Checking Echo-RS, connection, UDP ports, network, and firewall…"
    } else {
        "Click Check again to inspect this PC's hosting setup."
    };
    c.table("doctor", rows, empty);
}

fn render_sidebar(ui: &mut Ui, s: &S) {
    let binary_present = at(&s.state, "binary_present")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let tag = text_at(&s.state, "installed_tag");
    let downloading = s.is_busy(AsyncOp::DownloadServer);
    let checking = s.is_busy(AsyncOp::CheckUpdate);

    ui.card(
        1,
        "Echo-RS Server",
        "Downloads and runs standalone echo-rust-server builds from github.com/echo-vrce/Echo-RS.",
        |c| {
            if binary_present {
                let label = if tag.is_empty() {
                    "Installed".to_string()
                } else {
                    format!("Installed ({tag})")
                };
                c.chip(label, Tone::Good);
            } else {
                c.chip("Not downloaded", Tone::Bad);
            }

            let hz = if s.cfg_u64("frame_hz", 120) == 180 {
                "180 Hz"
            } else {
                "120 Hz"
            };
            let cheat = if s.cfg_str("cheat_checks", "log") == "enforce" {
                "Enforce"
            } else {
                "Log"
            };
            let udp_port = s.cfg_u64("udp_port", 6792);
            let udp_last = at(&s.state, "udp_last")
                .and_then(Value::as_u64)
                .unwrap_or(udp_port);
            c.value("Frame rate", hz, false);
            c.value("Cheat checks", cheat, false);
            c.value("UDP ports", format!("{udp_port}–{udp_last}"), false);

            if !binary_present {
                c.button(
                    button(
                        "download_server",
                        if downloading {
                            "Downloading…"
                        } else {
                            "Download Echo-RS"
                        },
                    )
                    .primary()
                    .enabled(!downloading),
                );
            } else {
                c.button(
                    button(
                        "check_update",
                        if checking {
                            "Checking…"
                        } else {
                            "Check for updates"
                        },
                    )
                    .enabled(!checking),
                );
            }
        },
    );

    ui.card(1, "Account & Background", "", |c| {
        let sign_in = s.cfg_str("sign_in", "discord");
        let conn = match sign_in.as_str() {
            "discord" => {
                let u = text_at(&s.state, "account.username");
                let d = text_at(&s.state, "account.discord_id");
                if !u.is_empty() {
                    format!("EchoVRCE: {u}")
                } else if !d.is_empty() {
                    format!("EchoVRCE: {d}")
                } else {
                    "EchoVRCE: Not signed in".into()
                }
            }
            "config" => {
                if text_at(&s.state, "config_backend.kind") == "ok" {
                    "Custom config.json".into()
                } else {
                    "Custom config: Not configured".into()
                }
            }
            "builtin" => format!(
                "Standalone LAN ({})",
                s.cfg_str("builtin_bind", "0.0.0.0:7777")
            ),
            _ => "Not configured".into(),
        };
        c.value("Backend", conn, false);

        let sup_alive = at(&s.state, "supervisor_alive")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        c.value(
            "Background supervisor",
            if sup_alive {
                "Active (keeps hosting when launcher closes)"
            } else {
                "Idle"
            },
            false,
        );
        c.toggle(
            "autostart",
            "Start servers at login",
            at(&s.state, "autostart")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        );
        c.buttons(vec![
            button("open_data", "Data folder").icon("folder"),
            button("open_logs", "Logs folder").icon("folder"),
        ]);
    });
}

fn mode_label(id: &str) -> String {
    MODES
        .iter()
        .find(|(k, _)| *k == id)
        .map_or_else(|| id.to_string(), |(_, v)| (*v).to_string())
}

fn map_label(id: &str) -> String {
    MAPS.iter()
        .find(|(k, _)| *k == id)
        .map_or_else(|| id.to_string(), |(_, v)| (*v).to_string())
}
