#![cfg_attr(not(test), windows_subsystem = "windows")]

mod core;
mod ui;
mod version;

fn main() {
    // Before any thread starts (see feed::init_local_offset).
    core::launcher::feed::init_local_offset();
    let desktop_fix = core::linux::prepare_desktop_env();
    core::paths::move_from_installer();
    let mut args: Vec<String> = std::env::args().collect();
    // Started by the launcher it updated: once that one has ended, a normal start.
    if args.get(1).map(String::as_str) == Some(core::launcher::self_update::AFTER_FLAG) {
        core::launcher::self_update::wait_for(args.get(2).map(String::as_str).unwrap_or(""));
        args.truncate(1);
    }
    // Elevated helper mode: the app relaunches itself with this flag (as admin) to perform
    // privileged operations for the normal process. Never starts the GUI.
    if args.get(1).map(String::as_str) == Some(core::elevation::HELPER_FLAG) {
        core::log::init("admin-helper.log");
        std::process::exit(core::elevation::helper_main(&args));
    }

    // The tray: an icon, looking for updates while the launcher is closed (no window).
    if args.get(1).map(String::as_str) == Some(core::tray::FLAG) {
        core::log::init("tray.log");
        std::process::exit(ui::tray::main());
    }

    // The Echo-RS game server supervisor (started from the Rust Server Host plugin): no window.
    if args.get(1).map(String::as_str) == Some(core::server_host::FLAG) {
        core::log::init("server-host.log");
        std::process::exit(core::server_host::supervisor::main());
    }

    // A spark:// link clicked elsewhere: for the launcher already running (this one then
    // exits), or for this one once it is up.
    if let Some(link) = args.get(1).filter(|a| core::links::parse(a).is_some()) {
        if core::links::hand_over(link) {
            return;
        }
    }

    // Echo VR started from elsewhere (Steam's library, WiVRn's list, a desktop shortcut):
    // the launcher starts it without its window (see core::launcher::headless), with
    // --play, or without it once Steam has dropped the shortcut's launch options.
    if args.get(1).map(String::as_str) == Some(core::launcher::headless::FLAG)
        || (args.len() == 1 && core::linux::started_for_shortcut())
    {
        core::log::init("play.log");
        std::process::exit(core::launcher::headless::play(&args));
    }

    core::log::init("EchoVR_Launcher.log");
    core::linux::log_desktop_env(desktop_fix.as_deref());
    // One-time cleanup of leftover nEVR files from existing installs and launcher storage.
    let mut state = core::launcher::store::LauncherState::load();
    core::launcher::mods::purge_nevr_all_once(&mut state);
    core::server_host::take_over_old();
    core::launcher::versions::restore_pnsovr(&state);
    core::launcher::self_update::clean_up();
    let result = ui::run();
    core::elevation::shutdown();
    core::uninstall::after_exit();
    if let Err(e) = result {
        tracing::error!("fatal: {e}");
        eprintln!("{e}");
        std::process::exit(1);
    }
}
