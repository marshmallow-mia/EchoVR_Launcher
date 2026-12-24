//! Background Echo-RS supervisor (`EchoVR_Launcher --server-host`).
//!
//! Runs in its own process so `echo-rust-server` keeps hosting matches even when the
//! launcher window is closed, and starts automatically at login when autostart is enabled.
//! Reads commands from `<data>/server-host/control`, forwards live stdin commands
//! (`frame-hz 120|180`, `servers N N`, `drain`), captures redacted output to `console.log`
//! and rotating `logs/server-<ts>.log`, checks for Echo-RS updates on GitHub (draining
//! running matches before swapping the binary), and sends desktop / Discord webhook alerts.

use std::io::{BufRead, BufReader, Read};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

use super::proc::ServerProc;
use super::status::{
    self, Command, Console, SupervisorState, SupervisorStatus, UpdateBanner, HEARTBEAT_S,
};
use super::updater::{self, Release};
use super::{notify, replays, Config};

const ALIVE: &str = "alive";
const ALIVE_FOR: i64 = 20;
const IDLE_EXIT: Duration = Duration::from_secs(12);
const UPDATE_CHECK_EVERY: Duration = Duration::from_secs(10 * 60);
const BACKOFF_FIRST: Duration = Duration::from_secs(5);
const BACKOFF_MAX: Duration = Duration::from_secs(300);

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Whether the `--server-host` supervisor is currently running.
pub fn alive() -> bool {
    let t = now();
    std::fs::read_to_string(super::dir().join(ALIVE))
        .ok()
        .and_then(|text| text.trim().parse::<i64>().ok())
        .is_some_and(|at| (t - at).abs() <= ALIVE_FOR)
}

/// Whether `echo-rust-server` is currently running under a fresh supervisor.
pub fn is_server_running() -> bool {
    let t = now();
    let st = status::read_supervisor();
    st.fresh(t) && st.state.is_live()
}

/// Ensures the background `--server-host` supervisor process is running, spawning it if not.
pub fn ensure_running() -> Result<()> {
    if alive() || crate::core::tray::server_host_running() {
        return Ok(());
    }
    let exe = crate::core::tray::exe_path().context("couldn't locate launcher executable")?;
    crate::core::process::command(&exe)
        .arg(super::FLAG)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .with_context(|| format!("couldn't start {} {}", exe.display(), super::FLAG))?;
    Ok(())
}

/// Background update check/download result.
enum UpdateEvent {
    UpToDate(String),
    Downloading(String),
    Staged { rel: Release, zip: PathBuf },
    Failed(String),
}

struct PendingUpdate {
    rel: Release,
    zip: PathBuf,
}

/// Entry point for `EchoVR_Launcher --server-host`.
pub fn main() -> i32 {
    if std::env::args().nth(2).as_deref() == Some("link") {
        return match link_from_terminal() {
            Ok(who) => {
                println!("Saved: the servers register with EchoVRCE as {who}.");
                0
            }
            Err(e) => {
                eprintln!("{e:#}");
                1
            }
        };
    }
    if crate::core::tray::server_host_running() {
        tracing::info!("server host: supervisor already running");
        return 0;
    }

    tracing::info!("server host: supervisor started");
    updater::clean_old();
    let dir = super::dir();
    let _ = std::fs::create_dir_all(&dir);
    let console = Arc::new(Mutex::new(Console::open(&dir)));

    let mut st = SupervisorStatus {
        state: SupervisorState::Stopped,
        since: now(),
        updated: now(),
        version: updater::installed_tag().unwrap_or_default(),
        ..Default::default()
    };
    write_status(&dir, &mut st);

    let mut proc_opt: Option<ServerProc> = None;
    let mut started_at: Option<Instant> = None;
    let mut drain_for_update = false;
    let mut pending_update: Option<PendingUpdate> = None;
    let mut update_rx: Option<Receiver<UpdateEvent>> = None;
    let cancel_dl = Arc::new(AtomicBool::new(false));

    let mut cfg = Config::load();
    let mut want_running = cfg.want_running;
    let mut backoff = BACKOFF_FIRST;
    let mut next_start: Option<Instant> = None;
    let mut next_update_check = Instant::now();
    let mut idle_since: Option<Instant> = None;
    let mut last_beat = Instant::now() - Duration::from_secs(60);
    let mut watch = notify::Watch::default();

    let mut quit = false;

    while !quit {
        cfg = Config::load();

        // 1. Poll any in-flight update download.
        if let Some(rx) = &update_rx {
            let mut finished = false;
            while let Ok(ev) = rx.try_recv() {
                match ev {
                    UpdateEvent::Downloading(tag) => {
                        st.update = UpdateBanner::Downloading(tag);
                        write_status(&dir, &mut st);
                    }
                    UpdateEvent::UpToDate(tag) => {
                        st.update = UpdateBanner::UpToDate(tag);
                        finished = true;
                        write_status(&dir, &mut st);
                    }
                    UpdateEvent::Staged { rel, zip } => {
                        let tag = rel.tag.clone();
                        pending_update = Some(PendingUpdate { rel, zip });
                        st.update = UpdateBanner::Ready(tag.clone());
                        finished = true;
                        log_host(&console, &format!("Echo-RS {tag} downloaded and ready."));
                        write_status(&dir, &mut st);
                    }
                    UpdateEvent::Failed(e) => {
                        st.update = UpdateBanner::Failed(e.clone());
                        finished = true;
                        log_host(&console, &format!("Update check failed: {e}"));
                        write_status(&dir, &mut st);
                    }
                }
            }
            if finished {
                update_rx = None;
            }
        }

        // 2. Handle commands from UI.
        for cmd in status::take_in(&dir) {
            match cmd {
                Command::Start => {
                    want_running = true;
                    next_start = None;
                    backoff = BACKOFF_FIRST;
                    st.last_error.clear();
                    if st.state == SupervisorState::Failed || st.state == SupervisorState::Backoff {
                        set_state(&dir, &mut st, SupervisorState::Stopped);
                    }
                }
                Command::Stop => {
                    want_running = false;
                    drain_for_update = false;
                    next_start = None;
                    if let Some(mut p) = proc_opt.take() {
                        log_host(&console, "Stopping Echo-RS...");
                        p.kill();
                    }
                    st.pid = 0;
                    set_state(&dir, &mut st, SupervisorState::Stopped);
                }
                Command::Drain => {
                    want_running = false;
                    drain_for_update = false;
                    if let Some(p) = proc_opt.as_mut() {
                        if p.send_line("drain") {
                            log_host(
                                &console,
                                "Draining: active matches will finish, then the server will stop.",
                            );
                            set_state(&dir, &mut st, SupervisorState::Draining);
                        }
                    }
                }
                Command::ApplyLive { servers, frame_hz } => {
                    let hz = super::normalize_frame_hz(frame_hz);
                    let n = servers.clamp(1, super::MAX_SERVERS);
                    if let Some(p) = proc_opt.as_mut() {
                        p.send_line(&format!("frame-hz {hz}"));
                        p.send_line(&format!("servers {n} {n}"));
                        log_host(
                            &console,
                            &format!("Live update applied: {n} server(s), {hz} Hz."),
                        );
                    }
                }
                Command::CheckUpdate { force } => {
                    if update_rx.is_none() {
                        st.update = UpdateBanner::Checking;
                        write_status(&dir, &mut st);
                        update_rx = Some(spawn_update_check(force, cancel_dl.clone()));
                        next_update_check = Instant::now() + UPDATE_CHECK_EVERY;
                    }
                }
                Command::UpdateWhenEmpty => {
                    if let Some(upd) = &pending_update {
                        let tag = upd.rel.tag.clone();
                        if let Some(p) = proc_opt.as_mut() {
                            if !drain_for_update && p.send_line("drain") {
                                drain_for_update = true;
                                st.update = UpdateBanner::DrainingFor(tag.clone());
                                log_host(
                                    &console,
                                    &format!(
                                        "Draining matches for Echo-RS {tag}: active matches finish first, then the server restarts updated."
                                    ),
                                );
                                set_state(&dir, &mut st, SupervisorState::Draining);
                            }
                        }
                    }
                }
                Command::UpdateNow => {
                    if pending_update.is_some() {
                        drain_for_update = true;
                        if let Some(mut p) = proc_opt.take() {
                            log_host(&console, "Stopping Echo-RS now to apply update...");
                            p.kill();
                        }
                        st.pid = 0;
                    }
                }
                Command::Quit => {
                    want_running = false;
                    drain_for_update = false;
                    cancel_dl.store(true, Ordering::Relaxed);
                    if let Some(mut p) = proc_opt.take() {
                        log_host(&console, "Supervisor exiting; stopping Echo-RS.");
                        p.kill();
                    }
                    st.pid = 0;
                    set_state(&dir, &mut st, SupervisorState::Stopped);
                    quit = true;
                }
            }
        }
        if quit {
            break;
        }

        // 3. Reap exited child process.
        if let Some(p) = proc_opt.as_mut() {
            if let Some(exit) = p.try_wait() {
                proc_opt = None;
                st.pid = 0;
                st.last_exit = exit.code();
                let ran = started_at.take().map_or(Duration::ZERO, |t| t.elapsed());
                let code_str = exit
                    .code()
                    .map_or("terminated".into(), |c| format!("exited (code {c})"));
                log_host(&console, &format!("Echo-RS {code_str}."));

                if drain_for_update || !want_running {
                    set_state(&dir, &mut st, SupervisorState::Stopped);
                } else {
                    // Unexpected exit while wanted: backoff and restart.
                    if ran >= Duration::from_secs(60) {
                        backoff = BACKOFF_FIRST;
                    }
                    st.restarts = st.restarts.saturating_add(1);
                    st.last_error = format!("Echo-RS {code_str}");
                    let wait = backoff;
                    backoff = (backoff * 2).min(BACKOFF_MAX);
                    next_start = Some(Instant::now() + wait);
                    st.next_start = now() + wait.as_secs() as i64;
                    log_host(
                        &console,
                        &format!("Restarting Echo-RS in {} s...", wait.as_secs()),
                    );
                    set_state(&dir, &mut st, SupervisorState::Backoff);
                }
            }
        }

        // 4. Periodic auto-update check (when auto_update is on and no staged update yet).
        if cfg.auto_update
            && update_rx.is_none()
            && pending_update.is_none()
            && Instant::now() >= next_update_check
        {
            next_update_check = Instant::now() + UPDATE_CHECK_EVERY;
            st.update = UpdateBanner::Checking;
            write_status(&dir, &mut st);
            update_rx = Some(spawn_update_check(false, cancel_dl.clone()));
        }

        // 5. Handle staged update: drain if running + auto_update, or install immediately while stopped.
        if let Some(upd) = &pending_update {
            if let Some(p) = proc_opt.as_mut() {
                if cfg.auto_update && !drain_for_update && p.send_line("drain") {
                    let tag = upd.rel.tag.clone();
                    drain_for_update = true;
                    st.update = UpdateBanner::DrainingFor(tag.clone());
                    log_host(
                        &console,
                        &format!("Auto-update {tag}: draining active matches before restarting."),
                    );
                    set_state(&dir, &mut st, SupervisorState::Draining);
                }
            } else {
                // Server is stopped: install staged binary now!
                let upd = pending_update.take().expect("just checked");
                let tag = upd.rel.tag.clone();
                set_state(&dir, &mut st, SupervisorState::Updating);
                match updater::install_staged(&upd.zip, &upd.rel) {
                    Ok(()) => {
                        st.version = tag.clone();
                        st.update = UpdateBanner::Installed(tag.clone());
                        log_host(&console, &format!("Installed Echo-RS {tag}."));
                    }
                    Err(e) => {
                        st.update = UpdateBanner::Failed(format!("{e:#}"));
                        log_host(&console, &format!("Failed to install Echo-RS {tag}: {e:#}"));
                    }
                }
                if drain_for_update {
                    drain_for_update = false;
                    want_running = true;
                    next_start = None;
                }
                set_state(&dir, &mut st, SupervisorState::Stopped);
            }
        }

        // 6. Start Echo-RS if desired and due.
        if proc_opt.is_none()
            && want_running
            && pending_update.is_none()
            && next_start.is_none_or(|t| Instant::now() >= t)
        {
            next_start = None;
            st.next_start = 0;
            match spawn_echo_rs(&cfg, &dir, &console) {
                Ok(proc) => {
                    st.pid = proc.pid();
                    st.version = updater::installed_tag().unwrap_or_default();
                    st.last_error.clear();
                    started_at = Some(Instant::now());
                    proc_opt = Some(proc);
                    set_state(&dir, &mut st, SupervisorState::Running);
                }
                Err(e) => {
                    st.last_error = format!("{e:#}");
                    log_host(&console, &format!("Couldn't start Echo-RS: {e:#}"));
                    want_running = false;
                    set_state(&dir, &mut st, SupervisorState::Failed);
                }
            }
        }

        // 7. Heartbeat & alerts every 5s.
        if last_beat.elapsed() >= Duration::from_secs(HEARTBEAT_S as u64) {
            last_beat = Instant::now();
            let t = now();
            let _ = std::fs::write(dir.join(ALIVE), t.to_string());
            st.updated = t;
            let _ = status::write_supervisor_in(&dir, &st);

            let alerts = watch.look(&st, want_running, t);
            if !alerts.is_empty() {
                let to = cfg.alerts.clone();
                std::thread::spawn(move || {
                    for a in &alerts {
                        notify::send(&to, a);
                    }
                });
            }
        }

        // 8. Auto-exit when idle (stopped, not wanted, no update in flight).
        if proc_opt.is_none() && !want_running && update_rx.is_none() && pending_update.is_none() {
            let since = *idle_since.get_or_insert_with(Instant::now);
            if since.elapsed() >= IDLE_EXIT {
                break;
            }
        } else {
            idle_since = None;
        }

        std::thread::sleep(Duration::from_millis(500));
    }

    let _ = std::fs::remove_file(dir.join(ALIVE));
    tracing::info!("server host: supervisor stopped");
    0
}

fn set_state(dir: &std::path::Path, st: &mut SupervisorStatus, state: SupervisorState) {
    if st.state != state {
        st.state = state;
        st.since = now();
    }
    write_status(dir, st);
}

fn write_status(dir: &std::path::Path, st: &mut SupervisorStatus) {
    st.updated = now();
    let _ = status::write_supervisor_in(dir, st);
}

fn log_host(console: &Arc<Mutex<Console>>, msg: &str) {
    if let Ok(mut c) = console.lock() {
        c.host(msg);
    }
}

fn spawn_echo_rs(
    cfg: &Config,
    dir: &std::path::Path,
    console: &Arc<Mutex<Console>>,
) -> Result<ServerProc> {
    let exe = super::server_binary().context(
        "echo-rust-server isn't installed yet. Click Download Echo-RS on the Server Host page.",
    )?;
    let problems = cfg.problems(true);
    if !problems.is_empty() {
        anyhow::bail!("{}", problems.join(" "));
    }
    let hub = std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|l| l.local_addr())
        .map_or(7777, |a| a.port());
    let linked = replays::load_key();
    let args = cfg.args(hub, linked.as_ref())?;
    let _ = std::fs::remove_file(super::live_status_path());

    let log_filter = if cfg.debug_logging {
        "info,echo_rust_server=debug".to_string()
    } else {
        "info".to_string()
    };
    let mut env = vec![("ERS_LOG", log_filter)];
    // Not an argument: it can hold a password.
    if let Some(upstream) = cfg.upstream()? {
        env.push(("ERS_UPSTREAM", upstream));
    }
    if cfg.replays.on && cfg.replays.upload {
        if let Some(l) = &linked {
            env.push(("ERS_REPLAY_KEY", l.key.clone()));
        }
    }

    if let Ok(mut c) = console.lock() {
        if let Some(p) = c.start_run_log(dir) {
            c.host(&format!("Saving log to {}", p.display()));
        }
        let shown: Vec<String> = args.iter().map(|a| super::redact(a)).collect();
        c.host(&format!("> {} {}", exe.display(), shown.join(" ")));
    }

    let mut proc = ServerProc::spawn(&exe, &args, dir, &env)?;
    if let Some((out, err)) = proc.take_output() {
        pump_stream(out, console.clone());
        pump_stream(err, console.clone());
    }
    Ok(proc)
}

fn pump_stream(stream: impl Read + Send + 'static, console: Arc<Mutex<Console>>) {
    std::thread::spawn(move || {
        let mut r = BufReader::new(stream);
        let mut buf = Vec::new();
        while matches!(r.read_until(b'\n', &mut buf), Ok(n) if n > 0) {
            let line = String::from_utf8_lossy(&buf).into_owned();
            if let Ok(mut c) = console.lock() {
                c.line(&line);
            }
            buf.clear();
        }
    });
}

fn spawn_update_check(force: bool, cancel: Arc<AtomicBool>) -> Receiver<UpdateEvent> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || match updater::check(force) {
        Ok(None) => {
            let tag = updater::installed_tag().unwrap_or_else(|| "latest".into());
            let _ = tx.send(UpdateEvent::UpToDate(tag));
        }
        Ok(Some(rel)) => {
            let _ = tx.send(UpdateEvent::Downloading(rel.tag.clone()));
            match updater::download(&rel, &cancel) {
                Ok(zip) => {
                    let _ = tx.send(UpdateEvent::Staged { rel, zip });
                }
                Err(e) => {
                    let _ = tx.send(UpdateEvent::Failed(format!("{e:#}")));
                }
            }
        }
        Err(e) => {
            let _ = tx.send(UpdateEvent::Failed(format!("{e:#}")));
        }
    });
    rx
}

/// Terminal helper (`--server-host link`) for headless servers without a desktop UI: asks
/// for the account the servers register as, and checks it before keeping it.
fn link_from_terminal() -> Result<String> {
    use crate::core::echovrce;
    let ask = |what: &str| -> Result<String> {
        print!("{what}: ");
        std::io::Write::flush(&mut std::io::stdout())?;
        let mut line = String::new();
        std::io::stdin().read_line(&mut line)?;
        Ok(line.trim_end_matches(['\r', '\n']).to_string())
    };
    let id = echovrce::discord_id(&ask("Your Discord ID")?)
        .context("A Discord ID is a number of 17 to 20 digits.")?;
    // What is typed isn't shown (Linux, macOS).
    let echo = |on: bool| {
        if cfg!(unix) {
            let _ = std::process::Command::new("stty")
                .arg(if on { "echo" } else { "-echo" })
                .status();
        }
    };
    echo(false);
    let password = ask("Your EchoVRCE password");
    echo(true);
    println!();
    let password = password?;
    echovrce::password_sign_in(&id, &password)?;
    let mut cfg = Config::load();
    cfg.sign_in = super::SignIn::Discord;
    cfg.discord_id = id.clone();
    cfg.password = password;
    cfg.save()?;
    Ok(format!("Discord ID {id}"))
}
