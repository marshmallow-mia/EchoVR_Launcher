//! Mods page: the selected PC version's mod loader (EchoLoader 2, the game's
//! `BugSplat64.dll`), its plugins (on or off, their arguments, the asset patches of
//! NvrAssetPatches) and, in the right-hand card, the additional plugins that can still
//! be installed. Everything is read on a worker (`core::launcher::mods`); changes go into
//! the launcher's own files, never into the community update's.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use egui::Color32;

use super::{
    hero, panel, plugin_form, setup, versions, Dashboard, JobKind, JobResult, Msg, Page, Res,
    SnapVariant,
};
use crate::core::launcher::catalog::Platform;
use crate::core::launcher::catalogue;
use crate::core::launcher::evr_runtime;
use crate::core::launcher::mod_release::{ReleaseSpec, Signer, SignerStatus};
use crate::core::launcher::mods::{
    self, AssetPatch, Loader, ModCatalog, ModEntry, ModView, Plugin, PluginStatus, Source,
};
use crate::core::launcher::plugin_settings;
use crate::core::launcher::store::{InstalledVersion, Target};
use crate::core::platform;
use crate::ui::design::{self, dz, Dr};
use crate::ui::dialogs::Icon as DlgIcon;
use crate::ui::kit::Kit;
use crate::ui::style::Icon;
use crate::ui::widgets::{MenuItem, Tone, BTN_H};

// Geometry in design pixels: under the header strip, as the EchoVRCE page's cards.
const LOADER: Dr = Dr::new(137.0, 156.0, 1146.0, 262.0);
const PLUGINS: Dr = Dr::new(137.0, 448.0, 1146.0, 598.0);
const CATALOGUE: Dr = Dr::new(1318.0, 156.0, 555.0, 890.0);
/// A plugin's row, an asset patch's, an argument's.
const ROW_H: f32 = 68.0;
/// Inside a plugin's tile, and between two tiles.
const TILE_PAD: f32 = 12.0;
const TILE_GAP: f32 = 12.0;
const SUB_H: f32 = 40.0;
const ARG_H: f32 = 46.0;
/// Where a row's text starts: right of its checkbox.
const INDENT: f32 = 39.0;
/// A plugin row's checkbox (its name line), and the line under the name.
const NAME_Y: f32 = 12.0;
const DETAIL_Y: f32 = 48.0;
/// The buttons on a row's name line, and the gap between its buttons and chips.
const ROW_BTN_H: f32 = 33.0;
const ACTION_GAP: f32 = 12.0;
/// A catalogue entry's gap to the next.
const ENTRY_GAP: f32 = 26.0;
/// How often the selected version's mods are read again while the page is open.
const READ_EVERY: Duration = Duration::from_secs(3);
/// How often the published catalogue is looked for again while the built-in one shows.
const CATALOG_RETRY: Duration = Duration::from_secs(5 * 60);

const REMOVE_KEY: &str = "mods-remove";
const NEEDS_KEY: &str = "mods-needs";
/// The first Get of a community mod: what that is, once.
const COMMUNITY_KEY: &str = "mods-community";
const CRASH_KEY: &str = "mods-crash";

/// The page's own state.
#[derive(Default)]
pub(super) struct Mods {
    /// The selected version's mods: whose, what, and when read (`None`: stale).
    view: Option<(String, ModView, Option<Instant>)>,
    reading: bool,
    /// Bumped by every change, so a read that started before it is dropped.
    gen: u64,
    catalog: Option<ModCatalog>,
    catalog_loading: bool,
    /// When the catalogue was read (the built-in one is replaced when it can be).
    catalog_at: Option<Instant>,
    list_scroll: f32,
    catalog_scroll: f32,
    /// The plugin whose options are open, with its arguments as typed.
    editing: Option<Editing>,
    /// The plugin "Remove" asks about.
    removing: Option<String>,
    /// A mod to install with the mods it needs, which "Install them too?" asks about.
    needs: Option<(ModEntry, Vec<ModEntry>)>,
    /// The community mod the first Get of one asks about.
    community: Option<ModEntry>,
    /// The version and mods "The game closed right after starting" asks about.
    crash: Option<(InstalledVersion, Vec<String>)>,
    /// Published EVR-Runtime GitHub releases for the version dropdown.
    runtime_releases: Option<Vec<evr_runtime::Release>>,
    runtime_releases_loading: bool,
    runtime_releases_failed: bool,
}

struct Editing {
    /// The version whose plugin it is: another one chosen closes it.
    version: String,
    file: String,
    rows: Vec<(String, String)>,
    /// The plugin's default arguments: a row that differs gets a reset.
    defaults: BTreeMap<String, String>,
}

impl Editing {
    /// `p`'s arguments (version `v`'s) as they are, to edit.
    fn of(v: &InstalledVersion, p: &Plugin) -> Editing {
        Editing {
            version: v.id.clone(),
            file: p.file.clone(),
            rows: p.arg_strings().into_iter().collect(),
            defaults: p.default_strings(),
        }
    }
}

impl Mods {
    /// A read finished: kept unless something changed since it started.
    pub(super) fn read_done(&mut self, gen: u64, id: String, view: ModView) {
        self.reading = false;
        if gen == self.gen {
            self.view = Some((id, view, Some(Instant::now())));
        }
    }

    /// The catalogue is read again (a dev code came or went).
    pub(super) fn reload_catalog(&mut self) {
        self.catalog = None;
    }

    pub(super) fn catalog_done(&mut self, c: ModCatalog) {
        self.catalog_loading = false;
        self.catalog = Some(c);
        self.catalog_at = Some(Instant::now());
    }

    pub(super) fn evr_releases_done(&mut self, result: Result<Vec<evr_runtime::Release>, String>) {
        self.runtime_releases_loading = false;
        match result {
            Ok(list) => {
                self.runtime_releases = Some(list);
                self.runtime_releases_failed = false;
            }
            Err(e) => {
                tracing::warn!("EVR-Runtime releases not loaded: {e}");
                self.runtime_releases_failed = true;
            }
        }
    }

    /// How many times the files changed (a check of them is due again after).
    pub(super) fn generation(&self) -> u64 {
        self.gen
    }

    /// Something changed the files: read them again.
    pub(super) fn changed(&mut self) {
        self.gen += 1;
        if let Some(v) = &mut self.view {
            v.2 = None;
        }
    }

    /// Changes the shown view right away (the files are read again after).
    fn edit(&mut self, f: impl FnOnce(&mut ModView)) {
        if let Some((_, v, _)) = &mut self.view {
            f(v);
        }
        self.changed();
    }
}

pub(super) fn show(d: &mut Dashboard, kit: &mut Kit, ctx: &egui::Context) {
    if d.demo && d.mods.view.is_none() {
        d.mods = demo(d.snap_variant);
        let open = match d.snap_variant {
            Some(SnapVariant::ModsSettings) => Some((crate::core::echoxr_hands::PLUGIN, false)),
            Some(SnapVariant::ModsSettingsAll) => Some(("CombatStats.dll", true)),
            _ => None,
        };
        if let Some((file, advanced)) = open {
            open_sheet(d, file);
            if let Some(setup::Overlay::PluginSettings(sheet)) = &mut d.overlay {
                sheet.form.advanced = advanced;
            }
        }
    }
    if !kit.ghost {
        answers(d, ctx);
    }
    let Some(v) = version(d) else {
        return not_available(d, kit, None);
    };
    if v.publisher_lock.is_some() || !v.bin_dir().ends_with("win10") {
        return not_available(d, kit, Some(&v));
    }
    if !kit.ghost && !d.demo {
        refresh(d, ctx, &v);
    }
    // Options typed for another version's plugin (the choice changed): they'd be saved
    // into this one's.
    if d.mods.editing.as_ref().is_some_and(|e| e.version != v.id) {
        d.mods.editing = None;
    }
    let view = d
        .mods
        .view
        .as_ref()
        .filter(|(id, ..)| *id == v.id)
        .map(|(_, view, _)| view.clone());
    let (half, dy) = (kit.dx(), kit.dy());
    loader_card(d, kit, &v, view.as_ref(), LOADER.wider(half));
    plugins_card(
        d,
        kit,
        ctx,
        &v,
        view.as_ref(),
        PLUGINS.wider(half).taller(dy),
    );
    panel::at_right(kit, |k| {
        catalogue_card(d, k, ctx, &v, view.as_ref(), CATALOGUE.taller(dy))
    });
}

/// The version mods are shown for: the one PLAY starts, when installed.
fn version(d: &Dashboard) -> Option<InstalledVersion> {
    match d.target() {
        Target::Installed(v) => Some(v),
        _ => None,
    }
}

/// Reads the version's mods again when due, and the catalogue once.
fn refresh(d: &mut Dashboard, ctx: &egui::Context, v: &InstalledVersion) {
    let m = &mut d.mods;
    let due = match &m.view {
        Some((id, _, Some(at))) => *id != v.id || at.elapsed() >= READ_EVERY,
        _ => true,
    };
    if due && !m.reading {
        m.reading = true;
        let (gen, v) = (m.gen, v.clone());
        d.worker.spawn(ctx, move |tx| {
            tx.send(Msg::ModView(gen, v.id.clone(), mods::read(&v)));
        });
        ctx.request_repaint_after(READ_EVERY);
    }
    // The built-in list (offline at the start): the published one is looked for again.
    let retry = d.mods.catalog.as_ref().is_some_and(|c| c.builtin)
        && d.mods
            .catalog_at
            .is_some_and(|t| t.elapsed() >= CATALOG_RETRY);
    if (d.mods.catalog.is_none() || retry) && !d.mods.catalog_loading {
        d.mods.catalog_loading = true;
        d.worker
            .spawn(ctx, |tx| tx.send(Msg::ModCatalog(ModCatalog::load())));
    }
    if d.mods.runtime_releases.is_none()
        && !d.mods.runtime_releases_loading
        && !d.mods.runtime_releases_failed
    {
        fetch_evr_releases(d, ctx);
    }
}

fn fetch_evr_releases(d: &mut Dashboard, ctx: &egui::Context) {
    if d.mods.runtime_releases_loading {
        return;
    }
    d.mods.runtime_releases_loading = true;
    d.mods.runtime_releases_failed = false;
    d.worker.spawn(ctx, |tx| {
        tx.send(Msg::EvrReleases(
            evr_runtime::fetch_releases().map_err(|e| format!("{e:#}")),
        ));
    });
}

/// Refresh: the installed mods and the catalogue (with the dev folder's) read again now.
fn refresh_catalog(d: &mut Dashboard, ctx: &egui::Context) {
    if d.mods.catalog_loading {
        return;
    }
    d.mods.catalog_loading = true;
    d.mods.changed();
    d.worker
        .spawn(ctx, |tx| tx.send(Msg::ModCatalog(ModCatalog::load())));
    fetch_evr_releases(d, ctx);
}

/// The answers to this page's dialogs.
/// Echo VR of version `v` ended after `ran`: noted, and when it ended early twice since mods
/// changed, the player is asked about those mods. Nothing is turned off without a click.
pub(super) fn game_ended(d: &mut Dashboard, v: &InstalledVersion, ran: std::time::Duration) {
    if d.demo {
        return;
    }
    if let Err(e) = mods::record_run(v, ran) {
        tracing::warn!("mods: the start not noted: {e:#}");
        return;
    }
    let required: Vec<String> = mods::read(v)
        .plugins
        .iter()
        .filter(|p| p.required)
        .map(|p| p.file.to_ascii_lowercase())
        .collect();
    let suspects: Vec<String> = mods::crash_suspects(v)
        .into_iter()
        .filter(|f| !required.contains(&f.to_ascii_lowercase()))
        .collect();
    if suspects.is_empty() || d.dialogs.is_open() {
        return;
    }
    // By their names, as the Mods page shows them.
    let view = mods::read(v);
    let catalogued = names(d.mods.catalog.as_ref());
    let names = suspects
        .iter()
        .map(|f| {
            view.plugins
                .iter()
                .find(|p| p.file.eq_ignore_ascii_case(f))
                .map(|p| display_name(p, &catalogued))
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| f.clone())
        })
        .collect::<Vec<_>>()
        .join(", ");
    let one = suspects.len() == 1;
    d.mods.crash = Some((v.clone(), suspects.clone()));
    d.dialogs.options(
        CRASH_KEY,
        "Echo VR closed right after starting",
        &format!(
            "{} closed within a minute and a half twice since {names} changed. Turn {} off for now? (The Mods page turns {} back on; Go back there puts the version before back.)",
            v.name,
            if one { "it" } else { "them" },
            if one { "it" } else { "them" },
        ),
        DlgIcon::Warning,
        &[if one { "Turn it off" } else { "Turn them off" }, if one { "Keep it" } else { "Keep them" }],
    );
}

fn answers(d: &mut Dashboard, ctx: &egui::Context) {
    if let Some(a) = d.dialogs.take(CRASH_KEY) {
        if let Some((v, files)) = d.mods.crash.take() {
            let off = a.is_yes();
            run(d, ctx, &v, "Mods after early ends", move |v, _, _| {
                if off {
                    for f in &files {
                        mods::set_plugin_enabled(v, f, false)?;
                    }
                }
                mods::forget_runs(v)?;
                Ok(if off {
                    format!(
                        "{} {} off for the next start",
                        files.join(", "),
                        if files.len() == 1 { "is" } else { "are" }
                    )
                } else {
                    "The mods stay on".to_string()
                })
            });
        }
    }
    if let Some(a) = d.dialogs.take(COMMUNITY_KEY) {
        let m = d.mods.community.take();
        if let (Some(m), true, Some(v)) = (m, a.is_yes(), version(d)) {
            d.state.community_mods_ok = true;
            d.save();
            get(d, ctx, &v, &m);
        }
    }
    if let Some(a) = d.dialogs.take(NEEDS_KEY) {
        let needs = d.mods.needs.take();
        if let (Some((entry, first)), true, Some(v)) = (needs, a.is_yes(), version(d)) {
            install_with(d, ctx, &v, entry, first);
        }
    }
    if let Some(a) = d.dialogs.take(REMOVE_KEY) {
        let file = d.mods.removing.take();
        if let (Some(file), true, Some(v)) = (file, a.is_yes(), version(d)) {
            // A pack's plugin takes the pack out: it's named instead.
            let what = d
                .mods
                .view
                .as_ref()
                .and_then(|(_, view, _)| view.plugins.iter().find(|p| p.file == file))
                .and_then(|p| p.pack.clone())
                .unwrap_or_else(|| file.clone());
            let title = format!("Removing {what}");
            run(d, ctx, &v, &title, move |v, _, _| {
                mods::remove(v, &file).map(|()| format!("{what} is removed"))
            });
        }
    }
}

/// Runs `f` on `v` as a job; its text goes into the status bar when it's done.
fn run(
    d: &mut Dashboard,
    ctx: &egui::Context,
    v: &InstalledVersion,
    title: &str,
    f: impl FnOnce(
            &InstalledVersion,
            &std::sync::atomic::AtomicBool,
            &mut dyn FnMut(crate::core::launcher::versions::Step),
        ) -> anyhow::Result<String>
        + Send
        + 'static,
) {
    let v = v.clone();
    d.start_job(
        ctx,
        JobKind::Mods,
        &job_id(&v),
        vec![Res::Version(v.id.clone()), Res::Mods],
        title,
        "Starting...",
        move |cancel, on| match f(&v, cancel, on) {
            Ok(notice) => JobResult::ModsChanged(notice),
            Err(e) => versions::job_err(e, "Couldn't change the mods"),
        },
    );
}

fn job_id(v: &InstalledVersion) -> String {
    format!("mods:{}", v.id)
}

/// Why `v`'s plugin files can't be changed now (`None`: they can).
fn busy(d: &Dashboard, v: &InstalledVersion) -> Option<&'static str> {
    job_busy(d, v).or_else(|| d.files_in_use(v))
}

/// Whether a job on `v`, or on the mods' shared downloads, runs.
fn job_busy(d: &Dashboard, v: &InstalledVersion) -> Option<&'static str> {
    d.busy_with(&[Res::Version(v.id.clone()), Res::Mods])
        .map(|_| "Wait for the running job to finish")
}

/// Why `p`'s settings can't be changed now: settings that all apply while you play
/// (EchoXR Hands') only wait for a job, not for the game to close.
fn settings_busy(d: &Dashboard, v: &InstalledVersion, p: &Plugin) -> Option<&'static str> {
    match &p.settings {
        Some(sp) if sp.settings.all_live() => job_busy(d, v),
        _ => busy(d, v),
    }
}

/// A version where mods don't apply: none installed (or still installing), or an event
/// build. An installed live build is offered instead, whatever is chosen.
fn not_available(d: &mut Dashboard, kit: &mut Kit, v: Option<&InstalledVersion>) {
    let r = LOADER.wider(kit.dx());
    let quest = v.is_none() && d.platform == Platform::Quest;
    let live = d
        .state
        .versions
        .iter()
        .find(|x| {
            x.publisher_lock.is_none() && x.bin_dir().ends_with("win10") && (d.demo || x.present())
        })
        .filter(|_| !quest)
        .cloned();
    // The version chosen is being installed: how far it is.
    let installing = match d.target() {
        Target::Available(e) => Some((e.id, e.name)),
        Target::Missing(m) => Some((m.id, m.name)),
        _ => None,
    }
    .and_then(|(id, name)| {
        let j = hero::job_view(d, &id).filter(hero::JobView::installs)?;
        let how_far = j
            .fraction
            .map_or_else(|| j.step(), |f| format!("{:.0}%", f * 100.0));
        Some((name, how_far))
    });
    let title = match (&installing, &live) {
        (Some(_), _) => "Installing",
        (None, Some(_)) => "Live build",
        (None, None) => "No PC version yet",
    };
    let (x, y, w, bottom) = hero::card_frame(kit, r, title);
    let text = match (&installing, &live) {
        (Some((name, how_far)), Some(live)) => format!(
            "{name} is installing ({how_far}): its mods show here once it's in place. Meanwhile, choose {} to play it and see its mods.",
            live.name
        ),
        (Some((name, how_far)), None) => format!(
            "{name} is installing ({how_far}): its mods show here once it's in place."
        ),
        (None, Some(live)) if v.is_some() => format!(
            "Mods are for the live build: choose {} to see its mods here.",
            live.name
        ),
        (None, Some(live)) => format!(
            "Mods are for an installed version: choose {} to see its mods here.",
            live.name
        ),
        (None, None) if quest => "Mods are for Echo VR on this PC, and PLAY starts the Quest's now. Switch to PCVR (next to PLAY) to see the PC version's mods.".into(),
        (None, None) => "Mods are for Echo VR on this PC: install the live build first, then choose its mods here.".into(),
    };
    kit.caps_text(x, y, w, &text, 16.0, design::BODY, dz(14.0));
    if let Some(live) = live {
        let label = "Choose it";
        let bw = kit.button_width(label, None, BTN_H).max(dz(200.0));
        if kit
            .button(
                "mods-choose-live",
                x,
                bottom - BTN_H,
                bw,
                BTN_H,
                Tone::Go,
                None,
                label,
                true,
                &format!("PLAY starts {} then, and its mods show here", live.name),
            )
            .clicked
        {
            d.state.selected = Some(live.id.clone());
            d.save();
        }
    } else if installing.is_none() {
        let bw = kit
            .button_width("Install", Some(Icon::Download), BTN_H)
            .max(dz(200.0));
        if kit
            .button(
                "mods-go-install",
                x,
                bottom - BTN_H,
                bw,
                BTN_H,
                Tone::Go,
                Some(Icon::Download),
                "Install",
                true,
                "Open the Install page",
            )
            .clicked
        {
            d.page = Page::Install;
        }
    }
}

// ---- the loader ----

/// MOD LOADER: EVR-Runtime, Echo VR's mod loader (its version, stable or beta), the
/// switches for mods and local plugins, and the mods/logs folders.
fn loader_card(
    d: &mut Dashboard,
    kit: &mut Kit,
    v: &InstalledVersion,
    view: Option<&ModView>,
    r: Dr,
) {
    let (x, y, w, bottom) = hero::card_frame(kit, r, "Mod loader");
    kit.caption(x, y, &format!("For {}", v.name));
    let Some(view) = view else {
        kit.caps_text(x, y + dz(34.0), w, "Reading…", 16.0, design::BODY, 0.0);
        return;
    };
    let rt = view.runtime.as_ref();
    let ready = rt.is_some_and(|r| r.ready());
    let other = rt.is_some_and(|r| r.loader == evr_runtime::LoaderKind::Other);
    let on_beta = rt.is_some_and(|r| r.beta);
    let title = match rt.and_then(|r| r.installed.as_deref()).filter(|_| ready) {
        Some(ver) => format!("EVR-Runtime v{ver}"),
        None => "EVR-Runtime".into(),
    };
    let (tag, color) = if ready && on_beta {
        ("Active  ·  Beta", design::QUEST_ON)
    } else if ready {
        ("Active", design::QUEST_ON)
    } else if other {
        ("Replaces another hid.dll", design::QUEST_WARN)
    } else {
        ("Not installed", design::GREY)
    };
    let ty = y + dz(30.0);
    let g = kit.label_galley(&title, design::din(26.0), design::TEXT, w * 0.6);
    let tr = kit.put(x, ty, g);
    let tag_x = tr.max.x - kit.origin.x + dz(18.0);
    kit.dot_tag(tag_x, tr.center().y - kit.origin.y, tag, 14.0, color);
    let top_y = dz(r.y + 16.0);
    let mut top_right = x + w;
    let busy = busy(d, v);
    // The beta: the game's UPDATES menu offers EVR-Runtime's DevTest builds instead of stable.
    if ready {
        let beta = d.state.evr_beta;
        let label = if beta { "Leave beta" } else { "Join beta" };
        let bw = kit
            .button_width(label, Some(Icon::Refresh), BTN_H)
            .max(dz(150.0));
        top_right -= bw;
        if kit
            .button(
                "mods-runtime-beta",
                top_right,
                top_y,
                bw,
                BTN_H,
                if beta { Tone::Blue } else { Tone::Dark },
                Some(Icon::Refresh),
                label,
                busy.is_none(),
                busy.unwrap_or(if beta {
                    "Back to stable: the game's UPDATES menu offers the stable release again"
                } else {
                    "Get EVR-Runtime's beta builds: the game's UPDATES menu offers them as they come out"
                }),
            )
            .clicked
        {
            d.state.evr_beta = !beta;
            d.save();
            if let Err(e) = evr_runtime::set_beta(&v.bin_dir(), !beta) {
                tracing::warn!("EVR-Runtime: update channel not set: {e:#}");
            }
            if let Some(m) = d.mods.view.as_mut().and_then(|(_, m, _)| m.runtime.as_mut()) {
                m.beta = !beta;
            }
        }
        top_right -= dz(12.0);
    }
    // EVR-Runtime version selector (GitHub releases, Default: Latest).
    let version_label = match d.state.evr_version.as_deref() {
        Some(tag) => format!("Version: {tag}"),
        None => "Version: Latest".into(),
    };
    let vw = (kit.button_width(&version_label, None, BTN_H) + dz(22.0)).max(dz(190.0));
    top_right -= vw;
    if let Some(why) = busy {
        kit.button(
            "mods-runtime-version",
            top_right,
            top_y,
            vw,
            BTN_H,
            Tone::Dark,
            None,
            &version_label,
            false,
            why,
        );
    } else {
        enum VersionPick {
            Latest,
            Tag(String),
            Retry,
            None,
        }
        let mut items = vec![MenuItem::Pick {
            label: "Latest".into(),
            detail: "Default · updates in game".into(),
            detail_color: design::GREY,
            checked: d.state.evr_version.is_none(),
            tip: "Use the latest EVR-Runtime release from GitHub".into(),
        }];
        let mut picks = vec![VersionPick::Latest];
        if let Some(releases) = &d.mods.runtime_releases {
            if !releases.is_empty() {
                items.push(MenuItem::Divider);
                picks.push(VersionPick::None);
                for rel in releases {
                    let detail = if rel.prerelease {
                        "Pre-release".to_string()
                    } else if !rel.name.eq_ignore_ascii_case(&rel.tag) {
                        rel.name.clone()
                    } else {
                        String::new()
                    };
                    items.push(MenuItem::Pick {
                        label: rel.tag.clone(),
                        detail,
                        detail_color: if rel.prerelease {
                            design::QUEST_WARN
                        } else {
                            design::GREY
                        },
                        checked: d.state.evr_version.as_deref() == Some(rel.tag.as_str()),
                        tip: format!("Switch EVR-Runtime to GitHub release {}", rel.tag),
                    });
                    picks.push(VersionPick::Tag(rel.tag.clone()));
                }
            }
        } else if d.mods.runtime_releases_loading {
            items.push(MenuItem::Divider);
            picks.push(VersionPick::None);
            items.push(MenuItem::Row {
                label: "Loading releases…".into(),
                tip: String::new(),
                enabled: false,
            });
            picks.push(VersionPick::None);
        } else if d.mods.runtime_releases_failed {
            items.push(MenuItem::Divider);
            picks.push(VersionPick::None);
            items.push(MenuItem::row(
                "Retry loading releases",
                "Fetch EVR-Runtime releases from GitHub again",
            ));
            picks.push(VersionPick::Retry);
        }
        let tip = "Choose which EVR-Runtime release from GitHub to use (default: Latest)";
        if let Some(i) = kit.menu_button(
            "mods-runtime-version",
            &version_label,
            &items,
            top_right,
            top_y,
            vw,
            BTN_H,
            tip,
        ) {
            match picks.into_iter().nth(i) {
                Some(VersionPick::Retry) => {
                    let ctx = kit.ctx();
                    fetch_evr_releases(d, &ctx);
                }
                Some(VersionPick::Latest) => {
                    let changed = d.state.evr_version.is_some();
                    d.state.evr_version = None;
                    d.save();
                    if ready && changed {
                        let ctx = kit.ctx();
                        let beta = d.state.evr_beta;
                        run(d, &ctx, v, "Updating EVR-Runtime", move |v, cancel, on| {
                            let ver =
                                evr_runtime::install_version(&v.bin_dir(), None, beta, cancel, on)?;
                            Ok(format!("EVR-Runtime {ver} (Latest) is installed"))
                        });
                    }
                }
                Some(VersionPick::Tag(tag)) => {
                    let changed = d.state.evr_version.as_deref() != Some(tag.as_str());
                    d.state.evr_version = Some(tag.clone());
                    d.save();
                    if ready || changed {
                        let ctx = kit.ctx();
                        let beta = d.state.evr_beta;
                        let title = format!("Installing EVR-Runtime {tag}");
                        run(d, &ctx, v, &title, move |v, cancel, on| {
                            let ver = evr_runtime::install_version(
                                &v.bin_dir(),
                                Some(&tag),
                                beta,
                                cancel,
                                on,
                            )?;
                            Ok(format!("EVR-Runtime {ver} ({tag}) is installed"))
                        });
                    }
                }
                _ => {}
            }
        }
    }
    // Left: the main switches (or Install button); right: the folders.
    let by = bottom - BTN_H;
    let text = loader_text(view, ready);
    let (text_y, room) = (ty + dz(46.0), by - ty - dz(46.0) - dz(6.0));
    let height = |size: f32| -> f32 {
        let g = kit.caps_block(&text, size, design::BODY, w);
        g.iter().map(|g| g.size().y).sum::<f32>() + dz(8.0) * g.len().saturating_sub(1) as f32
    };
    let size = [15.5, 14.5, 13.5, 12.5]
        .into_iter()
        .find(|&s| height(s) <= room)
        .unwrap_or(12.5);
    kit.caps_text(x, text_y, w, &text, size, design::BODY, dz(8.0));
    match &view.loader {
        _ if !ready => {
            let label = "Install EVR-Runtime";
            let bw = kit
                .button_width(label, Some(Icon::Download), BTN_H)
                .max(dz(200.0));
            if kit
                .button(
                    "mods-runtime-install",
                    x,
                    by,
                    bw,
                    BTN_H,
                    Tone::Blue,
                    Some(Icon::Download),
                    label,
                    busy.is_none(),
                    busy.unwrap_or(if other {
                        "Install EVR-Runtime, Echo VR's mod loader, in place of the other hid.dll (kept as hid.dll.replaced); plugins move to its local plugins"
                    } else {
                        "Install EVR-Runtime into this version now (PLAY also installs it)"
                    }),
                )
                .clicked
            {
                let ctx = kit.ctx();
                let beta = d.state.evr_beta;
                let pinned = d.state.evr_version.clone();
                run(d, &ctx, v, "Installing EVR-Runtime", move |v, cancel, on| {
                    Ok(
                        match evr_runtime::ensure(
                            &v.bin_dir(),
                            beta,
                            pinned.as_deref(),
                            cancel,
                            on,
                        )? {
                            Some(ver) => format!("EVR-Runtime {ver} is installed"),
                            None => "EVR-Runtime is already installed".into(),
                        },
                    )
                });
            }
        }
        // EVR-Runtime in place: its switches, whatever is in the crash reporter's slot.
        _ => {
            let mut on = view.enabled;
            if kit.check(
                "mods-off",
                &mut on,
                "Mods on",
                x,
                by + dz(5.0),
                true,
                "Untick to start Echo VR with only the mods it needs (the required ones, with their required patches). Tick again to have your mods back.",
            ) {
                write(d, v, |v| mods::set_enabled(v, on), |m| m.enabled = on);
            }
            let mut local = view.local_plugins;
            let lx = x + dz(165.0);
            if kit.check(
                "mods-local",
                &mut local,
                "Local plugins",
                lx,
                by + dz(5.0),
                true,
                "Allow unverified DLLs added from your computer to load (EchoLoader 2's, and EVR-Runtime's plugins\\local in its dev mode).",
            ) {
                let runtime = view.runtime.as_ref().is_some_and(|r| r.ready());
                write(
                    d,
                    v,
                    |v| {
                        mods::set_local_plugins(v, local)?;
                        // EVR-Runtime loads plugins/local only in its dev mode.
                        if runtime {
                            evr_runtime::set_dev(&v.bin_dir(), local)?;
                        }
                        Ok(())
                    },
                    |m| {
                        m.local_plugins = local;
                        if let Some(r) = m.runtime.as_mut().filter(|r| r.ready()) {
                            r.dev = local;
                        }
                    },
                );
            }
        }
    }
    let bin = v.bin_dir();
    let mut right = x + w;
    let plugin_logs = mods::log_dir(&bin);
    let logs_label = "Mod logs";
    let logs_w = kit
        .button_width(logs_label, Some(Icon::Folder), BTN_H)
        .max(dz(140.0));
    right -= logs_w;
    if kit
        .button(
            "mods-logs",
            right,
            by,
            logs_w,
            BTN_H,
            Tone::Dark,
            Some(Icon::Folder),
            logs_label,
            true,
            &format!(
                "{}: where each mod keeps its own log",
                plugin_logs.display()
            ),
        )
        .clicked
    {
        open_dir(d, &plugin_logs);
    }
    right -= dz(14.0);

    let (label, dir, tip) = (
        "Mods folder",
        mods::plugins_dir(v),
        "Open the folder the mods are in",
    );
    let bw = kit
        .button_width(label, Some(Icon::Folder), BTN_H)
        .max(dz(150.0));
    right -= bw;
    if kit
        .button(
            "mods-folder",
            right,
            by,
            bw,
            BTN_H,
            Tone::Dark,
            Some(Icon::Folder),
            label,
            true,
            tip,
        )
        .clicked
    {
        open_dir(d, &dir);
    }
    right -= dz(14.0);

    // A content pack kept off for changed game files: the repair.
    let pack_repair = view.packs.iter().any(|p| p.record.enabled)
        && view.enabled
        && matches!(view.loader, Loader::EchoLoader2)
        && view.repacked;
    if pack_repair {
        let label = "Repair game files";
        let bw = kit.button_width(label, None, BTN_H).max(dz(150.0));
        right -= bw;
        let busy = job_busy(d, v).or(d.files_in_use(v));
        if kit
            .button(
                "mods-repair",
                right,
                by,
                bw,
                BTN_H,
                Tone::Blue,
                None,
                label,
                busy.is_none(),
                busy.unwrap_or("Check every game file against the build's and download the changed ones again (settings and mods stay)"),
            )
            .clicked
        {
            let id = v.id.clone();
            let ctx = kit.ctx();
            super::versions::repair_game(d, &ctx, &id);
        }
    }
}

/// What the loader card says under its title.
fn loader_text(view: &ModView, ready: bool) -> String {
    let pack = view
        .packs
        .iter()
        .find(|p| p.record.enabled)
        .map(|p| p.record.name.as_str());
    let channel = if view.runtime.as_ref().is_some_and(|r| r.beta) {
        "the beta"
    } else {
        "stable"
    };
    match &view.loader {
        _ if !ready => {
            "EVR-Runtime, Echo VR's mod loader, isn't in this version's folder yet. Press PLAY (or Install EVR-Runtime) to put it in place: another hid.dll there is set aside, and its plugins move to EVR-Runtime's local plugins.".into()
        }
        Loader::EchoLoader2 if pack.is_some() && view.repacked => format!(
            "An older installer changed this version's game files (EchoCombat's install.bat, as a rule). {} needs them as they shipped, so it stays off: Repair game files checks them and downloads the changed ones again.",
            pack.unwrap_or_default()
        ),
        _ if !view.enabled => {
            "Mods are off: Echo VR starts with only the required mods.".into()
        }
        Loader::EchoLoader2 | Loader::None => format!(
            "EVR-Runtime loads the enabled mods below before Echo VR starts and updates itself from the game's UPDATES menu ({channel})."
        ),
        Loader::Unknown => {
            "BugSplat64.dll here is neither the game's original file nor the launcher's. Press PLAY or Repair game files to replace it.".into()
        }
    }
}

// ---- the plugins ----

/// PLUGINS: each plugin with its switch, where it's from, what happened at the last start,
/// its options, and NvrAssetPatches' asset patches under it.
fn plugins_card(
    d: &mut Dashboard,
    kit: &mut Kit,
    ctx: &egui::Context,
    v: &InstalledVersion,
    view: Option<&ModView>,
    r: Dr,
) {
    let (x, y, w, bottom) = hero::card_frame(kit, r, "Installed mods");
    let editable = view.is_some_and(|m| m.loader.editable());
    let busy = busy(d, v);
    let Some(view) = view else {
        return;
    };
    let rows = rows(view, d.mods.editing.as_ref(), vr_installed(d));
    if rows.is_empty() {
        let text =
            "No mods here. The community update brings the asset patches, and More mods has more.";
        kit.caps_text(x, y, w, text, 15.5, design::BODY, 0.0);
        return;
    }
    let locked = !editable || !view.enabled;
    // Why the switches are off, for their tips.
    let locked_why = if !editable {
        Some("Install EchoLoader 2 first")
    } else if !view.enabled {
        Some("Mods are off: tick Mods on first")
    } else {
        None
    };
    let current = matches!(view.loader, Loader::EchoLoader2);
    let names = names(d.mods.catalog.as_ref());
    // Each plugin (with its options and asset patches) in a tile of its own.
    let pad = dz(TILE_PAD);
    let (ix, iw) = (x + pad, w - 2.0 * pad);
    let heights: Vec<f32> = rows
        .iter()
        .map(|r| r.height() + extra_height(d, kit, r, iw))
        .collect();
    let (tops, tiles, content) = tile_layout(&rows, &heights);
    let list_h = bottom - y;
    kit.scroll_area(
        "mods-list",
        x,
        y,
        w + dz(16.0),
        list_h,
        content,
        &mut d.mods.list_scroll,
    );
    let scroll = d.mods.list_scroll;
    let top = y - scroll;
    kit.clipped(x - dz(12.0), y, w + dz(24.0), list_h, |k| {
        for &(ty, th) in &tiles {
            if top + ty + th >= y && top + ty <= y + list_h {
                group_tile(k, x, top + ty, w, th);
            }
        }
        let (x, w) = (ix, iw);
        for ((row, &h), &ry) in rows.iter().zip(&heights).zip(&tops) {
            let ry = top + ry;
            if ry + h >= y && ry <= y + list_h {
                match row {
                    Row::Plugin(p) => {
                        let look = Look {
                            name: display_name(p, &names),
                            author: d
                                .mods
                                .catalog
                                .as_ref()
                                .and_then(|c| c.entry_for(&p.file))
                                .map(|m| m.author.clone())
                                .filter(|a| !a.is_empty()),
                            update: unheld_update(d, &v.id, p),
                            signer: signer_of(p, d.mods.catalog.as_ref()),
                            editable,
                            locked,
                            current,
                            busy,
                            held: !p.verified && !view.local_plugins,
                            pack_off: (p.pack.is_some() && p.enabled && view.repacked)
                                .then_some("Off: game files changed"),
                            left_out: view.left_out.get(&p.file.to_ascii_lowercase()).cloned(),
                            quarantined: view
                                .quarantined
                                .iter()
                                .find(|(f, _)| f.eq_ignore_ascii_case(&p.file))
                                .map(|(f, q)| (q.note.clone(), mods::quarantine_lifted(v, f, q))),
                            not_listed: match &p.source {
                                Source::Catalog { id, .. } => {
                                    d.mods.catalog.as_ref().is_some_and(|c| {
                                        !c.builtin && !c.mods.iter().any(|m| m.id == *id)
                                    })
                                }
                                _ => false,
                            },
                        };
                        plugin_row(d, k, v, p, &look, x, ry, w)
                    }
                    Row::Vr(VrPart::EchoXr, _) => echoxr_row(d, k, v, x, ry, w),
                    Row::Vr(VrPart::Hands, p) => hands_row(d, k, v, *p, x, ry, w),
                    Row::Assets(on) => assets_row(d, k, v, *on, x, ry, locked_why),
                    Row::Asset(a, all_on) => {
                        let why = locked_why
                            .or((!*all_on).then_some("Turn on All optional asset patches first"));
                        asset_row(d, k, v, a, x, ry, why)
                    }
                    Row::Options(n) => options_rows(d, k, ctx, v, x, ry, w, *n),
                    Row::Local(p) => local_row(d, k, v, p, view.local_plugins, x, ry, w),
                }
            }
        }
    });
}

/// Pure: where each row goes (its top, from the list's), the tiles around each plugin
/// with what belongs to it (top, height), and the list's height. A plugin or a VR part
/// starts a tile; its options and asset patches go in the same one.
fn tile_layout(rows: &[Row], heights: &[f32]) -> (Vec<f32>, Vec<(f32, f32)>, f32) {
    let (pad, gap) = (dz(TILE_PAD), dz(TILE_GAP));
    let mut tops = Vec::with_capacity(rows.len());
    let mut tiles: Vec<(f32, f32)> = Vec::new();
    let mut y = 0.0;
    for (row, &h) in rows.iter().zip(heights) {
        if matches!(row, Row::Plugin(_) | Row::Vr(..)) || tiles.is_empty() {
            if let Some(last) = tiles.last_mut() {
                last.1 = y + pad - last.0;
                y += pad + gap;
            }
            tiles.push((y, 0.0));
            y += pad;
        }
        tops.push(y);
        y += h;
    }
    if let Some(last) = tiles.last_mut() {
        last.1 = y + pad - last.0;
        y += pad;
    }
    (tops, tiles, y)
}

/// A plugin's tile: the cards' faint tile with a thin rim, so plugins read apart.
fn group_tile(k: &Kit, x: f32, y: f32, w: f32, h: f32) {
    hero::tile(k, x, y, w, h, false);
    k.ui.painter().rect_stroke(
        k.rect(x, y, w, h),
        dz(6.0),
        egui::Stroke::new(1.0, Color32::from_white_alpha(22)),
        egui::StrokeKind::Inside,
    );
}

/// The catalogue's names of the plugin files it lists (lowercase file name to name).
fn names(c: Option<&ModCatalog>) -> std::collections::HashMap<String, String> {
    c.into_iter()
        .flat_map(|c| &c.mods)
        .map(|m| (m.file.to_ascii_lowercase(), m.name.clone()))
        .collect()
}

/// A plugin's name as the page shows it: the catalogue's, else its own (words, not
/// `snake_case`).
fn display_name(p: &Plugin, names: &std::collections::HashMap<String, String>) -> String {
    names
        .get(&p.file.to_ascii_lowercase())
        .cloned()
        .unwrap_or_else(|| p.name.replace('_', " "))
}

/// The catalogue's version of a plugin it installed to offer, and how: newer (an update), or
/// the stable one under an installed prerelease the player doesn't take any more (`None`:
/// none, or not from it; [`catalogue::offer`]).
fn update_for(p: &Plugin, c: Option<&ModCatalog>) -> Option<(ModEntry, catalogue::Offer)> {
    let Source::Catalog { version, .. } = &p.source else {
        return None;
    };
    let m = c?.entry_for(&p.file).filter(|m| m.downloadable())?;
    Some((m.clone(), catalogue::offer(version, &m.version)?))
}

/// Where the release a catalogue plugin was installed from is in signing: only for a copy
/// installed from the release (not a loose DLL of the same version), of the catalogue's own
/// version (an older one installed says nothing about this one's signature).
fn signer_of(p: &Plugin, c: Option<&ModCatalog>) -> Option<SignerStatus> {
    let Source::Catalog { version, .. } = &p.source else {
        return None;
    };
    if !p.release {
        return None;
    }
    let m = c?.entry_for(&p.file).filter(|m| m.version == *version)?;
    m.release.as_ref().map(|r| r.signer.status)
}

/// The chip of a signer status: green for signed, amber for revoked. The ones on the way
/// get none (More mods' info line says where signing is).
fn signer_tag(status: SignerStatus) -> Option<(&'static str, Color32)> {
    match status {
        SignerStatus::Signed => Some(("Signed", design::QUEST_ON)),
        SignerStatus::Revoked => Some(("Revoked", design::QUEST_WARN)),
        _ => None,
    }
}

/// [`update_for`], unless it's the version the player went back from in version `vid`.
fn unheld_update(d: &Dashboard, vid: &str, p: &Plugin) -> Option<(ModEntry, catalogue::Offer)> {
    let part = crate::core::launcher::goback::Part::Mod {
        version: vid.to_string(),
        file: p.file.clone(),
    };
    update_for(p, d.mods.catalog.as_ref())
        .filter(|(m, _)| !crate::core::launcher::goback::held(&d.state.holds, &part, &m.version))
}

/// More mods → Add by id: the card for an unlisted (or private) mod's id. Add checks it's
/// there and has something to offer ([`catalogue::look_up`]), then lists it with the others.
pub(super) fn unlisted_card(d: &mut Dashboard, k: &mut Kit, ctx: &egui::Context) {
    let Some(setup::Overlay::AddUnlisted { input, note }) = &mut d.overlay else {
        return;
    };
    let (w, h) = (dz(820.0), dz(300.0));
    let (x, y, cw, bottom) = setup::card(k, w, h, "Add an unlisted mod");
    let th = k.caps_text(
        x,
        y,
        cw,
        "Some mods aren't listed: their makers share them by their id. Type the id you got.",
        17.0,
        design::BODY,
        0.0,
    );
    let fy = y + th + dz(20.0);
    k.field(
        "unlisted-id",
        input,
        x,
        fy,
        cw,
        BTN_H,
        "my-cool-mod",
        false,
        "The mod's id",
    );
    let id = input.trim().to_ascii_lowercase();
    let valid = crate::core::launcher::catalog::is_safe_id(&id);
    let have = d.state.unlisted_mods.contains(&id);
    // Already added: said on the card, not only in the disabled button's tip.
    let shown = note.clone().or_else(|| {
        have.then(|| "It's added already: it's in More mods, or installed above".to_string())
    });
    if let Some(n) = shown {
        k.caps_text(
            x,
            fy + BTN_H + dz(12.0),
            cw,
            &n,
            16.0,
            design::QUEST_WARN,
            0.0,
        );
    }
    let by = bottom - BTN_H;
    let cw2 = k.button_width("Cancel", None, BTN_H).max(110.0);
    let aw = k.button_width("Add", None, BTN_H).max(120.0);
    if k.button(
        "unlisted-cancel",
        x + cw - cw2,
        by,
        cw2,
        BTN_H,
        Tone::Dark,
        None,
        "Cancel",
        true,
        "",
    )
    .clicked
        || k.key(egui::Key::Escape)
    {
        d.overlay = None;
        return;
    }
    let why = if !valid {
        Some("Type the mod's id first: lowercase letters, digits, '.', '-', '_'")
    } else if have {
        Some("It's added already")
    } else {
        None
    };
    if k.button(
        "unlisted-add",
        x + cw - cw2 - dz(8.0) - aw,
        by,
        aw,
        BTN_H,
        Tone::Go,
        None,
        "Add",
        why.is_none(),
        why.unwrap_or("Look it up and list it in More mods"),
    )
    .clicked
    {
        *note = Some("Looking it up…".into());
        d.worker.spawn(ctx, move |tx| {
            let found = crate::core::launcher::catalogue::look_up(&id);
            tx.send(Msg::UnlistedChecked(id, found))
        });
    }
}

/// What the lookup of an unlisted mod's id found: there, it's added and listed; not, the
/// card says so.
pub(super) fn unlisted_checked(
    d: &mut Dashboard,
    id: &str,
    found: Result<crate::core::launcher::catalogue::LookUp, String>,
) {
    use crate::core::launcher::catalogue::LookUp;
    let note = match found {
        Ok(LookUp::Found {
            name,
            prerelease_only,
        }) => {
            if !d.state.unlisted_mods.iter().any(|u| u == id) {
                d.state.unlisted_mods.push(id.to_string());
            }
            // Only prereleases so far: whoever adds it by its id asks for them.
            if prerelease_only {
                d.state.mod_prereleases.insert(id.to_string());
            }
            d.save();
            d.mods.reload_catalog();
            d.updates.check_soon();
            if matches!(d.overlay, Some(setup::Overlay::AddUnlisted { .. })) {
                d.overlay = None;
            }
            d.notify(&format!("{name} is listed in More mods now"));
            return;
        }
        Ok(LookUp::None) => "No unlisted or private mod has this id.".to_string(),
        Ok(LookUp::SignIn) => {
            "This mod is private: sign in with EchoVRCE (its page in the rail), then add it again."
                .to_string()
        }
        Ok(LookUp::NotAllowed) => {
            "This mod is private, and your EchoVRCE account isn't one its maker allowed."
                .to_string()
        }
        Err(e) => format!("Couldn't look it up: {e}"),
    };
    if let Some(setup::Overlay::AddUnlisted { note: n, .. }) = &mut d.overlay {
        *n = Some(note);
    }
}

/// A choice in a mod's ⋯ menu.
enum ModChoice {
    /// Offer its prereleases (or stop).
    Prereleases(bool),
    /// Take it from this source (`catalogue` or a dev code's tag).
    Source(String),
    Homepage(String),
    /// An unlisted mod leaves More mods (what's installed stays).
    Forget,
    /// Report it to the moderators, with the logs: `id@version`, its name.
    Report(String, String),
}

/// A mod's ⋯ menu (catalogue id `id`): its prereleases, where it comes from when several
/// places have it, its homepage; each row with what picking it does. Empty when there's
/// nothing to choose.
fn mod_menu(
    d: &Dashboard,
    id: &str,
    installed: Option<(&str, &str)>,
) -> (Vec<MenuItem>, Vec<ModChoice>) {
    let mut rows = mod_menu_rows(d, id);
    // Installed: it can be reported, with this launcher's logs.
    if let Some((version, name)) = installed {
        if !rows.is_empty() {
            rows.push((MenuItem::Divider, ModChoice::Homepage(String::new())));
        }
        rows.push((
            MenuItem::row("Report this mod", "Tell the moderators about a problem with it, with your logs (needs the EchoVRCE sign-in)"),
            ModChoice::Report(format!("{id}@{version}"), name.to_string()),
        ));
    }
    rows.into_iter().unzip()
}

fn mod_menu_rows(d: &Dashboard, id: &str) -> Vec<(MenuItem, ModChoice)> {
    use crate::core::launcher::dev_code;
    let mut out = Vec::new();
    let Some(c) = d.mods.catalog.as_ref() else {
        return out;
    };
    if c.with_prereleases.contains(id) {
        let on = d.state.mod_prereleases.contains(id);
        out.push((
            MenuItem::Pick {
                label: "Prereleases".into(),
                detail: if on { "Offered".into() } else { "Off".into() },
                detail_color: design::GREY,
                checked: on,
                tip: if on {
                    "Only stable versions again (a prerelease installed offers Switch to stable)"
                        .into()
                } else {
                    "Offer this mod's prereleases too: test versions, which may break".into()
                },
            },
            ModChoice::Prereleases(!on),
        ));
    }
    if let Some(sources) = c.choices.get(id) {
        if !out.is_empty() {
            out.push((MenuItem::Divider, ModChoice::Homepage(String::new())));
        }
        let chosen = c.mods.iter().find(|m| m.id == id).map(mods::source_of);
        for (i, tag) in sources.iter().enumerate() {
            let label = if tag == "catalogue" {
                "Published version".to_string()
            } else {
                let code = d
                    .state
                    .dev_codes
                    .iter()
                    .find(|c| dev_code::source_tag(c) == *tag);
                let n = d
                    .state
                    .dev_codes
                    .iter()
                    .position(|c| Some(c) == code)
                    .map_or(0, |n| n + 1);
                code.and_then(|c| dev_code::channel_name(c))
                    .map(|name| format!("Dev: {name}"))
                    .unwrap_or_else(|| format!("Dev channel {n}"))
            };
            let detail = c
                .mods
                .iter()
                .find(|m| m.id == id && mods::source_of(m) == *tag)
                .map(|m| format!("v{}", m.version))
                .unwrap_or_default();
            out.push((
                MenuItem::Pick {
                    label,
                    detail,
                    detail_color: design::GREY,
                    checked: chosen.as_deref() == Some(tag.as_str()),
                    tip: if i == 0 {
                        "Where this mod comes from".into()
                    } else {
                        "Take this mod from here instead".into()
                    },
                },
                ModChoice::Source(tag.clone()),
            ));
        }
    }
    if d.state.unlisted_mods.iter().any(|u| u == id) {
        if !out.is_empty() {
            out.push((MenuItem::Divider, ModChoice::Homepage(String::new())));
        }
        out.push((
            MenuItem::row("Take off the list", "An unlisted mod you added: More mods doesn't list it any more (installed, it stays)"),
            ModChoice::Forget,
        ));
    }
    let homepage = c
        .mods
        .iter()
        .find(|m| m.id == id)
        .map(|m| m.homepage.clone())
        .unwrap_or_default();
    if !homepage.is_empty() {
        if !out.is_empty() {
            out.push((MenuItem::Divider, ModChoice::Homepage(String::new())));
        }
        out.push((
            MenuItem::row("Homepage", "Its page in your browser"),
            ModChoice::Homepage(homepage),
        ));
    }
    out
}

/// Does what the player picked in mod `id`'s ⋯ menu.
fn apply_mod_choice(d: &mut Dashboard, id: &str, choice: Option<ModChoice>) {
    match choice {
        Some(ModChoice::Prereleases(on)) => {
            if on {
                d.state.mod_prereleases.insert(id.to_string());
            } else {
                d.state.mod_prereleases.remove(id);
            }
        }
        Some(ModChoice::Source(tag)) => {
            d.state.mod_sources.insert(id.to_string(), tag);
        }
        Some(ModChoice::Homepage(url)) if !url.is_empty() => return platform::open_url(&url),
        Some(ModChoice::Forget) => d.state.unlisted_mods.retain(|u| u != id),
        Some(ModChoice::Report(what, name)) => {
            d.report = Some((what, name));
            d.report_note.clear();
            return super::settings::ask_upload(d);
        }
        _ => return,
    }
    d.save();
    d.mods.reload_catalog();
    d.updates.check_soon();
}

/// Which VR parts are installed, so listed with the plugins: EchoXR while it's how VR
/// plays (always on Linux; on Windows instead of Revive, or for Virtual Desktop), EchoXR
/// Hands while it's on.
fn vr_installed(d: &Dashboard) -> VrInstalled {
    use crate::core::launcher::store::SteamVrVia;
    if !(cfg!(any(windows, target_os = "linux")) || d.demo) {
        return VrInstalled::default();
    }
    VrInstalled {
        echoxr: (cfg!(target_os = "linux") && !d.demo)
            || d.state.profile.steamvr_via == SteamVrVia::EchoXr
            || d.state.profile.through_echoxr(),
        // On, and really there (a failed download once marked it on).
        hands: d.state.echoxr_hands && (d.demo || crate::core::echoxr_hands::is_fetched()),
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct VrInstalled {
    echoxr: bool,
    hands: bool,
}

/// How a plugin's row is drawn.
struct Look {
    name: String,
    /// Who made it (the catalogue's word).
    author: Option<String>,
    /// The catalogue's version of it to offer: newer, or back to stable.
    update: Option<(ModEntry, catalogue::Offer)>,
    /// Where the release it was installed from is in signing.
    signer: Option<SignerStatus>,
    /// The launcher can change the mods (EchoLoader 2 is supported here).
    editable: bool,
    /// Mods are off, or can't be changed: the switches don't work.
    locked: bool,
    /// EchoLoader 2 is currently installed in the slot.
    current: bool,
    busy: Option<&'static str>,
    /// Not verified, and local plugins are off: it isn't loaded.
    held: bool,
    /// Its content pack stays off (why, as a chip).
    pack_off: Option<&'static str>,
    /// Why the last start left it out (blocked, waiting for a mod it needs, a conflict).
    left_out: Option<String>,
    /// Set aside because it was blocked: the note, and whether the block is lifted now
    /// (Restore puts it back then).
    quarantined: Option<(String, bool)>,
    /// From the catalogue, and the catalogue doesn't list it any more.
    not_listed: bool,
}

/// Why a plugin that isn't verified doesn't load, and how to change that.
const HELD_TIP: &str = "Not from the community update or the catalogue: tick Local plugins above to allow DLLs from your computer";

/// The VR parts above the plugins: the launcher puts them in place.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VrPart {
    /// EchoXR's OpenXR layer: Linux's VR (always), Windows' SteamVR instead of Revive.
    EchoXr,
    /// EchoXR Hands: its plugin and finger bridge.
    Hands,
}

enum Row<'a> {
    Vr(VrPart, Option<&'a Plugin>),
    Plugin(&'a Plugin),
    /// The asset patches' own switch (on or off).
    Assets(bool),
    /// An asset patch, and whether they're on at all.
    Asset(&'a AssetPatch, bool),
    /// The options of the plugin above, with this many arguments.
    Options(usize),
    /// One of EVR-Runtime's local plugins (`plugins/local/`).
    Local(&'a evr_runtime::LocalPlugin),
}

impl Row<'_> {
    fn height(&self) -> f32 {
        match self {
            Row::Plugin(_) | Row::Vr(..) | Row::Local(_) => dz(ROW_H),
            Row::Assets(_) | Row::Asset(..) => dz(SUB_H),
            Row::Options(n) => dz(ARG_H) * (*n as f32 + 1.0) + dz(12.0),
        }
    }
}

/// The list's rows, only what is installed: the VR parts in use, then each plugin, its
/// options when open, and the asset patches under NvrAssetPatches.
fn rows<'a>(view: &'a ModView, editing: Option<&Editing>, vr: VrInstalled) -> Vec<Row<'a>> {
    let mut out = Vec::new();
    // EVR-Runtime's local plugins first (EVR-Runtime itself is the Mod loader card).
    if view.runtime.is_some() {
        out.extend(view.runtime_local.iter().map(Row::Local));
    }
    let hands = |p: &&Plugin| {
        p.file
            .eq_ignore_ascii_case(crate::core::echoxr_hands::PLUGIN)
    };
    if vr.echoxr {
        out.push(Row::Vr(VrPart::EchoXr, None));
    }
    if vr.hands {
        out.push(Row::Vr(VrPart::Hands, view.plugins.iter().find(hands)));
    }
    // Hand tracking's plugin is its row above, not one of the plugins.
    for p in view.plugins.iter().filter(|p| !hands(p)) {
        out.push(Row::Plugin(p));
        if let Some(e) = editing.filter(|e| e.file.eq_ignore_ascii_case(&p.file)) {
            out.push(Row::Options(e.rows.len()));
        }
        let assets = p.file.eq_ignore_ascii_case(mods::ASSET_PLUGIN)
            && p.present
            && !view.asset_patches.is_empty();
        if assets {
            out.push(Row::Assets(view.assets_enabled));
            out.extend(
                view.asset_patches
                    .iter()
                    .map(|a| Row::Asset(a, view.assets_enabled)),
            );
        }
    }
    out
}

/// A plugin's chip: only what needs looking at (`None`: all is well, or nothing to say
/// yet). Loaded, off (its check shows that) and not started yet say nothing; the loader's
/// card sums up the last start.
fn state(p: &Plugin) -> Option<(&'static str, Color32)> {
    if !p.present {
        return Some(("Missing", design::RED));
    }
    if !p.enabled {
        return None;
    }
    if p.status.as_ref()?.loaded() {
        None
    } else {
        Some(("Failed", design::RED))
    }
}

/// The grey line under a plugin's name.
fn detail(p: &Plugin) -> String {
    let error = p
        .status
        .as_ref()
        .filter(|s| !s.loaded() && p.enabled && !s.error.is_empty())
        .map(|s: &PluginStatus| s.error.clone());
    if let Some(e) = error {
        return format!("{}  ·  {e}", p.file);
    }
    // The version installed from the catalogue (it has the prerelease part a DLL's own
    // MAJOR.MINOR.PATCH lacks), else the version reported by the plugin.
    let version = match (&p.source, p.version.is_empty()) {
        (Source::Catalog { version, .. }, _) if !version.is_empty() => Some(format!("v{version}")),
        (_, false) => Some(format!("v{}", p.version)),
        _ => None,
    }
    .map(|v| {
        let pre = crate::core::semver::Version::parse(v.trim_start_matches('v'))
            .is_some_and(|x| x.is_prerelease());
        if pre {
            format!("{v} (prerelease)")
        } else {
            v
        }
    });
    let pack = p.pack.as_ref().map(|n| format!("part of {n}"));
    [version, Some(p.file.clone()), pack]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join("  ·  ")
}

#[allow(clippy::too_many_arguments)]
fn plugin_row(
    d: &mut Dashboard,
    k: &mut Kit,
    v: &InstalledVersion,
    p: &Plugin,
    look: &Look,
    x: f32,
    y: f32,
    w: f32,
) {
    let Look {
        editable,
        locked,
        busy,
        ..
    } = *look;
    let key = |what: &str| format!("mods-{what}-{}", p.file);
    // Right to left: More, Update, Remove, Options, the state chip.
    let mut a = Actions::new(x, y, w);
    if let Source::Catalog { id, version } = &p.source {
        let (items, choices) = mod_menu(d, id, Some((version, &look.name)));
        if !items.is_empty() {
            if let Some(i) = a.menu(k, &key("more"), &items, "This mod's own choices") {
                apply_mod_choice(d, id, choices.into_iter().nth(i));
            }
        }
    }
    if let Some((m, offer)) = &look.update {
        let stable = *offer == catalogue::Offer::ToStable;
        let ready_tip = if stable {
            format!(
                "Back to {} {}, the newest stable version (it loads at the next start)",
                m.name, m.version
            )
        } else {
            "Download its new version (it loads at the next start)".to_string()
        };
        let tip = match (editable, busy) {
            (false, _) => "Install EchoLoader 2 first",
            (true, Some(why)) => why,
            (true, None) => ready_tip.as_str(),
        };
        if a.button(
            k,
            &key("update"),
            if stable { Tone::Dark } else { Tone::Go },
            Some(Icon::Download),
            if stable { "Switch to stable" } else { "Update" },
            editable && busy.is_none(),
            tip,
        ) {
            let ctx = k.ui.ctx().clone();
            get(d, &ctx, v, m);
        }
    }
    // Right after an update: the version before, kept.
    let part = crate::core::launcher::goback::Part::Mod {
        version: v.id.clone(),
        file: p.file.clone(),
    };
    if let Some(w) = super::goback::way_of(d, &part).cloned() {
        let tip = format!(
            "Undo its last update: back to {} (it loads at the next start)",
            w.before
        );
        if a.button(
            k,
            &key("back"),
            Tone::Dark,
            None,
            "Undo update",
            editable && busy.is_none(),
            busy.unwrap_or(&tip),
        ) {
            super::goback::ask(d, w);
        }
    }
    if p.removable() {
        let tip = busy.unwrap_or("Delete this mod from the game's folder");
        if a.button(
            k,
            &key("remove"),
            Tone::Dark,
            None,
            "Remove",
            editable && busy.is_none(),
            tip,
        ) {
            d.mods.removing = Some(p.file.clone());
            let (title, text) = match &p.pack {
                Some(pack) => (
                    "Remove mod",
                    format!(
                        "Delete {pack} from {}? Its mods and its game data go with it.",
                        v.name
                    ),
                ),
                None => {
                    let needed_by = match &p.source {
                        Source::Catalog { id, .. } => mods::dependents(v, id),
                        _ => Vec::new(),
                    };
                    let also = if needed_by.is_empty() {
                        String::new()
                    } else {
                        format!(
                            " {} need it: they wait for it at every start then.",
                            needed_by.join(", ")
                        )
                    };
                    (
                        "Remove mod",
                        format!("Delete {} ({}) from {}?{also}", look.name, p.file, v.name),
                    )
                }
            };
            d.dialogs.confirm_danger(REMOVE_KEY, title, &text, "Remove");
        }
    }
    if p.present && p.settings.is_some() {
        if a.button(
            k,
            &key("settings"),
            Tone::Dark,
            None,
            "Settings",
            true,
            "What can be set for this mod",
        ) {
            open_sheet(d, &p.file);
        }
        let can = editable && settings_busy(d, v, p).is_none();
        let end = name_end(k, x, &look.name);
        row_settings(d, k, v, p, &mut a, can, end);
    } else if p.present {
        let open = d
            .mods
            .editing
            .as_ref()
            .is_some_and(|e| e.file.eq_ignore_ascii_case(&p.file));
        let tone = if open { Tone::Blue } else { Tone::Dark };
        let tip = if editable {
            "The arguments passed to this mod"
        } else {
            "Install EchoLoader 2 first"
        };
        if a.button(k, &key("options"), tone, None, "Arguments", editable, tip) {
            d.mods.editing = if open { None } else { Some(Editing::of(v, p)) };
        }
    }
    // Its file changed since it was installed (left out for that): the catalogue's again.
    let reinstall = match (&p.source, &look.left_out) {
        (Source::Catalog { id, .. }, Some(why)) if why.starts_with("Its file changed") => d
            .mods
            .catalog
            .as_ref()
            .and_then(|c| c.mods.iter().find(|m| m.id == *id && m.downloadable()))
            .cloned(),
        _ => None,
    };
    if let Some(m) = reinstall {
        if a.button(
            k,
            &key("reinstall"),
            Tone::Go,
            Some(Icon::Download),
            "Reinstall",
            editable && busy.is_none(),
            busy.unwrap_or("Download it again (it loads at the next start)"),
        ) {
            let ctx = k.ui.ctx().clone();
            get(d, &ctx, v, &m);
        }
    }
    // Set aside because it was blocked: Restore once the block is lifted.
    if let Some((_, lifted)) = &look.quarantined {
        if *lifted
            && a.button(
                k,
                &key("restore"),
                Tone::Dark,
                None,
                "Restore",
                editable && busy.is_none(),
                "Its block is lifted: put its file back",
            )
        {
            let ctx = k.ui.ctx().clone();
            let file = p.file.clone();
            run(d, &ctx, v, "Restoring a mod", move |v, _, _| {
                mods::restore_quarantined(v, &file)?;
                Ok(format!("{file} is back: it loads at the next start"))
            });
        }
    }
    // What needs looking at for this plugin row.
    if let Some((note, _)) = &look.quarantined {
        let tip = format!(
            "Turned off for everyone ({note}), and its file set aside. A fixed version \
             replaces it; Restore appears if the block is lifted."
        );
        a.chip_tip(k, &key("chip"), "Set aside", design::RED, &tip);
    } else if look.held {
        a.chip_tip(k, &key("chip"), "Not loaded", design::QUEST_WARN, HELD_TIP);
    } else if let Some(why) = &look.left_out {
        let chip = if why.starts_with("Blocked") {
            ("Blocked", design::RED)
        } else if why.starts_with("Waiting") || why.starts_with("Needs") {
            ("Waiting", design::QUEST_WARN)
        } else if why.starts_with("Can't run beside") {
            ("Conflict", design::QUEST_WARN)
        } else if why.starts_with("Its file changed") {
            ("Changed", design::QUEST_WARN)
        } else {
            ("Left out", design::QUEST_WARN)
        };
        a.chip_tip(
            k,
            &key("chip"),
            chip.0,
            chip.1,
            &format!("Not loaded at the last start: {why}"),
        );
    } else if let Some(why) = look.pack_off {
        a.chip(k, why, design::QUEST_WARN);
    } else if let Some((chip, color)) = state(p).filter(|_| look.current) {
        a.chip(k, chip, color);
    }

    // Left: the switch with the name, its source tag; the details under it.
    let mut on = p.enabled;
    let can = editable && !locked && p.present && !p.required && !look.held;
    let tip = if !editable {
        "Install EchoLoader 2 first"
    } else if look.held {
        HELD_TIP
    } else if p.required {
        "The game needs it: always on, also without mods"
    } else if locked {
        "Mods are off"
    } else if p.enabled {
        "Turn it off: it isn't loaded at the next start"
    } else {
        "Turn it on: it loads at the next start"
    };
    if k.check(&key("on"), &mut on, &look.name, x, y + dz(NAME_Y), can, tip) {
        let file = p.file.clone();
        write(
            d,
            v,
            |v| mods::set_plugin_enabled(v, &file, on),
            |m| {
                if let Some(q) = m.plugins.iter_mut().find(|q| q.file == file) {
                    q.enabled = on;
                }
            },
        );
    }
    let listed = |id: &str| {
        d.mods
            .catalog
            .as_ref()
            .and_then(|c| c.mods.iter().find(|m| m.id == id))
            .map(|m| (m.dev, m.unlisted, !m.publisher.is_empty(), m.private))
    };
    let source = match &p.source {
        // Gone from the catalogue (a frozen mod, a removed dev code): that, in its place.
        Source::Catalog { .. } if look.not_listed => ("No longer available", design::GREY),
        Source::Shipped if !p.verified => ("Unverified", design::QUEST_WARN),
        Source::Shipped => ("Community update", design::SUBTLE),
        // From the dev folder of a dev code in Advanced settings, not published.
        Source::Catalog { id, .. } if listed(id).is_some_and(|(dev, ..)| dev) => {
            ("Dev", design::RIM_BOTTOM)
        }
        Source::Catalog { id, .. } if listed(id).is_some_and(|(.., private)| private) => {
            ("Private", design::BLUE)
        }
        Source::Catalog { id, .. } if listed(id).is_some_and(|(_, unlisted, ..)| unlisted) => {
            ("Unlisted", design::BLUE)
        }
        // A third party's, from catalogue.json: not EchoTools'.
        Source::Catalog { id, .. } if listed(id).is_some_and(|(_, _, community, _)| community) => {
            ("Community", design::QUEST_WARN)
        }
        Source::Catalog { .. } => ("Catalogue", design::BLUE),
        Source::Local => ("Your DLL", design::QUEST_WARN),
    };
    let prerelease = matches!(&p.source, Source::Catalog { version, .. }
        if crate::core::semver::Version::parse(version).is_some_and(|v| v.is_prerelease()));
    let tags = [
        Some(source),
        prerelease.then_some(("Prerelease", design::QUEST_WARN)),
        look.signer.and_then(signer_tag),
        p.required.then_some(("Required", design::QUEST_ON)),
        p.changed().then_some(("Changed", design::QUEST_WARN)),
    ];
    name_tags(k, x, &a, &look.name, tags.into_iter().flatten());
    let line = match (&look.quarantined, &look.left_out) {
        (Some((note, lifted)), _) => format!(
            "Set aside: blocked ({note}){}",
            if *lifted {
                "  ·  the block is lifted: Restore puts it back"
            } else {
                ""
            }
        ),
        (None, Some(why)) => format!("{}  ·  {why}", p.file),
        _ => plugin_detail(p, look.author.as_deref()),
    };
    let g = detail_lines(k, &line, w);
    k.put(x + dz(INDENT), y + dz(DETAIL_Y), g);
}

/// The middle of a row's name line (its checkbox is 24 high).
fn name_cy(y: f32) -> f32 {
    y + dz(NAME_Y) + 12.0
}

/// A row's buttons, chips and switches on its name line, right to left from its right
/// edge, each centred on the line.
struct Actions {
    /// Where the next one ends (the gap to the last one taken off).
    right: f32,
    cy: f32,
}

impl Actions {
    fn new(x: f32, y: f32, w: f32) -> Actions {
        Actions {
            right: x + w,
            cy: name_cy(y),
        }
    }

    /// A button as wide as its label (at least 110); returns the click.
    #[allow(clippy::too_many_arguments)]
    fn button(
        &mut self,
        k: &mut Kit,
        key: &str,
        tone: Tone,
        icon: Option<Icon>,
        label: &str,
        enabled: bool,
        tip: &str,
    ) -> bool {
        let bh = dz(ROW_BTN_H);
        let bw = k.button_width(label, icon, bh).max(dz(110.0));
        self.right -= bw;
        let clicked = k
            .button(
                key,
                self.right,
                self.cy - bh / 2.0,
                bw,
                bh,
                tone,
                icon,
                label,
                enabled,
                tip,
            )
            .clicked;
        self.right -= dz(ACTION_GAP);
        clicked
    }

    /// "More" with its menu (a mod's own choices, [`mod_menu`]); returns the row picked.
    fn menu(&mut self, k: &mut Kit, key: &str, items: &[MenuItem], tip: &str) -> Option<usize> {
        let bh = dz(ROW_BTN_H);
        let bw = (k.button_width("More", None, bh) + bh).max(dz(100.0));
        self.right -= bw;
        let picked = k.menu_button(
            key,
            "More",
            items,
            self.right,
            self.cy - bh / 2.0,
            bw,
            bh,
            tip,
        );
        self.right -= dz(ACTION_GAP);
        picked
    }

    fn chip(&mut self, k: &Kit, text: &str, color: Color32) {
        self.right -= k.chip_width(text);
        k.chip(self.right, self.cy - dz(13.5), text, color);
        self.right -= dz(ACTION_GAP);
    }

    /// [`Actions::chip`] that says more on hover.
    fn chip_tip(&mut self, k: &mut Kit, key: &str, text: &str, color: Color32, tip: &str) {
        let w = k.chip_width(text);
        self.right -= w;
        k.chip(self.right, self.cy - dz(13.5), text, color);
        let r = k.rect(self.right, self.cy - dz(13.5), w, dz(27.0));
        k.hot(key, r, false, tip);
        self.right -= dz(ACTION_GAP);
    }

    /// A dropdown showing the current choice; returns the one picked.
    fn select(
        &mut self,
        k: &mut Kit,
        key: &str,
        choices: &[plugin_settings::Choice],
        value: &str,
        enabled: bool,
        tip: &str,
    ) -> Option<String> {
        let bh = dz(ROW_BTN_H);
        let label = choices
            .iter()
            .find(|c| c.value == value)
            .map_or(value, |c| c.label.as_str());
        let bw = (k.button_width(label, None, bh) + bh).max(dz(140.0));
        self.right -= bw;
        let picked = if enabled {
            let items: Vec<MenuItem> = choices
                .iter()
                .map(|c| MenuItem::Pick {
                    label: c.label.clone(),
                    detail: c.help.clone(),
                    detail_color: design::GREY,
                    checked: c.value == value,
                    tip: c.tooltip.clone(),
                })
                .collect();
            k.menu_button(
                key,
                label,
                &items,
                self.right,
                self.cy - bh / 2.0,
                bw,
                bh,
                tip,
            )
            .map(|i| choices[i].value.clone())
        } else {
            k.button(
                key,
                self.right,
                self.cy - bh / 2.0,
                bw,
                bh,
                Tone::Dark,
                None,
                label,
                false,
                tip,
            );
            None
        };
        self.right -= dz(ACTION_GAP);
        picked
    }

    /// A checkbox with its label; returns true when it was flipped.
    fn check(
        &mut self,
        k: &mut Kit,
        key: &str,
        on: &mut bool,
        label: &str,
        enabled: bool,
        tip: &str,
    ) -> bool {
        self.right -= k.check_width(label);
        let flipped = k.check(key, on, label, self.right, self.cy - 12.0, enabled, tip);
        self.right -= dz(ACTION_GAP);
        flipped
    }
}

/// Where a row's name (at `x`) ends.
fn name_end(k: &Kit, x: f32, name: &str) -> f32 {
    x + dz(INDENT)
        + k.label_galley(name, design::din(18.0), design::TEXT, f32::INFINITY)
            .size()
            .x
}

/// The tags right of a row's name, as many as fit before its buttons.
fn name_tags<'a>(
    k: &Kit,
    x: f32,
    a: &Actions,
    name: &str,
    tags: impl IntoIterator<Item = (&'a str, Color32)>,
) {
    let name_w = k
        .label_galley(name, design::din(18.0), design::TEXT, f32::INFINITY)
        .size()
        .x;
    let mut tag_x = x + dz(INDENT) + name_w + dz(16.0);
    for (tag, color) in tags {
        let tw = k.dot_tag_width(tag, 12.0);
        if tag_x + tw >= a.right {
            break;
        }
        k.dot_tag(tag_x, a.cy, tag, 12.0, color);
        tag_x += tw + dz(14.0);
    }
}

/// A plugin's line under its name: its version and file, and who made it.
fn plugin_detail(p: &Plugin, author: Option<&str>) -> String {
    match author {
        Some(a) => format!("{}  ·  by {a}", detail(p)),
        None => detail(p),
    }
}

/// A VR part's row, as a plugin's: its name with tags, what it does under it. It is
/// listed while it is in use: on Linux EchoXR is how VR plays (always, required); on
/// Windows SteamVR plays through it instead of Revive (and Virtual Desktop through SteamVR
/// or its own OpenXR runtime), which Settings chooses (its Settings button goes there).
fn echoxr_row(d: &mut Dashboard, k: &mut Kit, v: &InstalledVersion, x: f32, y: f32, w: f32) {
    use crate::core::launcher::store::Runtime;
    let linux = cfg!(target_os = "linux") && !d.demo;
    let name = "EchoXR";
    let in_use = d.state.profile.runtime == Runtime::Revive || d.state.profile.through_echoxr();
    // PLAY's VR preparation holds it, and with hand tracking on, Remove takes its plugin
    // out of this version too.
    let hands_on = d.state.echoxr_hands;
    let why = d
        .busy_with(&[Res::Vr])
        .or_else(|| hands_on.then(|| busy(d, v)).flatten().map(str::to_string));
    let busy = why.is_some();
    let tip = if linux {
        "Linux plays VR through it: always on"
    } else {
        "SteamVR plays through it instead of Revive, and Virtual Desktop when it runs through SteamVR or its own OpenXR (Remove goes back to Revive and VD's Oculus mode)"
    };
    let key = |what: &str| format!("mods-vr-{what}-{name}");
    let mut a = Actions::new(x, y, w);
    if !linux {
        let tip = why.as_deref().unwrap_or(
            "Revive or EchoXR: chosen in Settings, under How you play (SteamVR's Through)",
        );
        if a.button(
            k,
            &key("settings"),
            Tone::Dark,
            Some(Icon::Gear),
            "Settings",
            !busy,
            tip,
        ) {
            d.page = Page::Settings;
        }
    }
    // No chip: PLAY prepares it whenever it isn't ready, nothing to look at.
    k.check(&key("on"), &mut true, name, x, y + dz(NAME_Y), false, tip);
    let tags = [
        Some(("VR", design::BLUE)),
        linux.then_some(("Required", design::QUEST_ON)),
        (!linux && !in_use)
            .then_some(("Used with SteamVR and Virtual Desktop", design::QUEST_WARN)),
    ];
    name_tags(k, x, &a, name, tags.into_iter().flatten());
    let g = detail_lines(k, &echoxr_detail(linux), w);
    k.put(x + dz(INDENT), y + dz(DETAIL_Y), g);
}

/// EchoXR's line under its name.
fn echoxr_detail(linux: bool) -> String {
    use crate::core::echoxr;
    if linux {
        format!(
            "v{}  ·  by {}  ·  Echo VR in your headset on SteamVR or WiVRn",
            echoxr::version(),
            echoxr::AUTHORS
        )
    } else {
        format!(
            "v{}  ·  by {}  ·  SteamVR without Revive, and Virtual Desktop",
            echoxr::version(),
            echoxr::AUTHORS
        )
    }
}

/// EchoXR Hands' line under its name.
fn hands_detail() -> String {
    use crate::core::echoxr_hands as hands;
    let what = if cfg!(target_os = "linux") {
        "SteamVR, WiVRn"
    } else {
        "SteamVR, Virtual Desktop"
    };
    format!(
        "v{}  ·  by {}  ·  your own fingers, from OpenXR hand tracking ({what})",
        hands::VERSION,
        hands::AUTHORS
    )
}

/// EchoXR Hands' row, while it is on (installed): its plugin and finger
/// sharing, its settings and Remove (it goes back to More mods); what it
/// does under it.
#[allow(clippy::too_many_arguments)]
fn hands_row(
    d: &mut Dashboard,
    k: &mut Kit,
    v: &InstalledVersion,
    plugin: Option<&Plugin>,
    x: f32,
    y: f32,
    w: f32,
) {
    use crate::core::echoxr_hands as hands;
    let linux = cfg!(target_os = "linux") && !d.demo;
    let bin = v.bin_dir();
    let name = "EchoXR Hands";
    let busy = busy(d, v);
    let tip = "Your own fingers on Echo VR's hands, from your headset's hand tracking (Remove takes it out)";
    let key = |what: &str| format!("mods-vr-{what}-hands");
    let mut a = Actions::new(x, y, w);
    let installed = d.demo || hands::installed_in(&bin);
    let tip_remove = busy.unwrap_or("Take its DLL out of the game's folder");
    if a.button(
        k,
        &key("remove"),
        Tone::Dark,
        None,
        "Remove",
        busy.is_none(),
        tip_remove,
    ) {
        d.state.echoxr_hands = false;
        d.save();
        match hands::remove_from(&bin) {
            Ok(()) => d.notify("EchoXR Hands is removed"),
            Err(e) => d.dialogs.error(
                "Couldn't remove EchoXR Hands",
                &format!("{e:#}"),
                Default::default(),
            ),
        }
        d.mods.changed();
    }
    // Its settings (from its description), finger sharing among them on the row.
    if let Some(p) = plugin.filter(|p| p.settings.is_some()) {
        if a.button(
            k,
            &key("settings"),
            Tone::Dark,
            None,
            "Settings",
            true,
            "EchoXR Hands' settings: they show in the game straight away",
        ) {
            open_sheet(d, &p.file);
        }
        let can = settings_busy(d, v, p).is_none();
        let end = name_end(k, x, name);
        row_settings(d, k, v, p, &mut a, can, end);
    }
    // What needs looking at. Not in plugins/ yet, but downloaded: PLAY puts it there.
    let chip = match plugin {
        Some(p) if d.mods.view.is_some() => state(p),
        _ if installed || d.demo || hands::is_fetched() => None,
        _ => Some(("Not downloaded", design::QUEST_WARN)),
    };
    if let Some((chip, color)) = chip {
        a.chip(k, chip, color);
    }
    k.check(&key("on"), &mut true, name, x, y + dz(NAME_Y), false, tip);
    let tags = [
        Some(("VR", design::BLUE)),
        Some(("Needs EchoXR", design::SUBTLE)),
        linux.then_some(("Experimental", design::QUEST_WARN)),
    ];
    name_tags(k, x, &a, name, tags.into_iter().flatten());
    let g = detail_lines(k, &hands_detail(), w);
    k.put(x + dz(INDENT), y + dz(DETAIL_Y), g);
}

/// A row's line under its name in DMCAPS (file names keep their case), on as many lines
/// as a row `w` wide needs.
fn detail_lines(k: &Kit, text: &str, w: f32) -> std::sync::Arc<egui::Galley> {
    let mut job = egui::text::LayoutJob::default();
    design::caps_append(&mut job, text, 14.0, design::GREY, false);
    job.wrap.max_width = w - dz(INDENT);
    k.ui.ctx().fonts_mut(|f| f.layout_job(job))
}

/// How much taller than a one-line row `row` is, its line under the name wrapping.
fn extra_height(d: &Dashboard, k: &Kit, row: &Row, w: f32) -> f32 {
    let text = match row {
        Row::Plugin(p) => {
            let author = d
                .mods
                .catalog
                .as_ref()
                .and_then(|c| c.entry_for(&p.file))
                .map(|m| m.author.clone())
                .filter(|a| !a.is_empty());
            plugin_detail(p, author.as_deref())
        }
        Row::Vr(VrPart::EchoXr, _) => echoxr_detail(cfg!(target_os = "linux") && !d.demo),
        Row::Vr(VrPart::Hands, _) => hands_detail(),
        Row::Local(p) => local_detail(p),
        _ => return 0.0,
    };
    let g = detail_lines(k, &text, w);
    let one = g.rows.first().map_or(0.0, |r| r.height());
    (g.size().y - one).max(0.0)
}

/// The asset patches' own switch, under NvrAssetPatches.
fn assets_row(
    d: &mut Dashboard,
    k: &mut Kit,
    v: &InstalledVersion,
    on: bool,
    x: f32,
    y: f32,
    why_not: Option<&'static str>,
) {
    let mut on_now = on;
    let can = why_not.is_none();
    let tip = why_not.unwrap_or("Every optional asset patch on or off (the required ones stay on)");
    if k.check(
        "mods-assets",
        &mut on_now,
        "All optional asset patches",
        x + dz(INDENT),
        y + dz(8.0),
        can,
        tip,
    ) {
        write(
            d,
            v,
            |v| mods::set_asset_patch(v, None, on_now),
            |m| m.assets_enabled = on_now,
        );
    }
}

fn asset_row(
    d: &mut Dashboard,
    k: &mut Kit,
    v: &InstalledVersion,
    a: &AssetPatch,
    x: f32,
    y: f32,
    why_not: Option<&'static str>,
) {
    let mut on = a.enabled;
    let label = a.label.replace('_', " ");
    let key = format!("mods-asset-{}", a.label);
    let can = why_not.is_none();
    let tip = if a.required {
        "The game needs it: always on"
    } else {
        why_not.unwrap_or("Takes effect at the next start")
    };
    let lx = x + dz(INDENT * 2.0);
    let switched = k.check(
        &key,
        &mut on,
        &label,
        lx,
        y + dz(8.0),
        can && !a.required,
        tip,
    );
    if a.required {
        // Right of the check's label (box 16, gap 10, then the label in DIN 18).
        let g = k.label_galley(&label, design::din(18.0), design::TEXT, f32::INFINITY);
        let tx = lx + 26.0 + g.size().x + dz(14.0);
        k.dot_tag(tx, y + dz(8.0) + 12.0, "Required", 12.0, design::QUEST_ON);
    }
    if switched {
        let l = a.label.clone();
        write(
            d,
            v,
            |v| mods::set_asset_patch(v, Some(&l), on),
            |m| {
                if let Some(p) = m.asset_patches.iter_mut().find(|p| p.label == l) {
                    p.enabled = on;
                }
            },
        );
    }
}

/// A plugin's arguments: a key and a value field each, Add, Save and Cancel.
#[allow(clippy::too_many_arguments)]
fn options_rows(
    d: &mut Dashboard,
    k: &mut Kit,
    _ctx: &egui::Context,
    v: &InstalledVersion,
    x: f32,
    y: f32,
    w: f32,
    n: usize,
) {
    let Some(e) = &mut d.mods.editing else {
        return;
    };
    let fx = x + dz(INDENT);
    let fw = w - dz(INDENT);
    let fh = dz(36.0);
    let kw = fw * 0.35;
    let close = dz(40.0);
    let vw = fw - kw - 2.0 * close - dz(30.0);
    let mut gone = None;
    let mut reset = None;
    let defaults = e.defaults.clone();
    for (i, (key, value)) in e.rows.iter_mut().enumerate() {
        let ry = y + i as f32 * dz(ARG_H);
        k.field(
            &format!("mods-arg-k-{i}"),
            key,
            fx,
            ry,
            kw,
            fh,
            "name",
            false,
            "The argument's name, e.g. logging",
        );
        k.field(
            &format!("mods-arg-v-{i}"),
            value,
            fx + kw + dz(10.0),
            ry,
            vw,
            fh,
            defaults.get(key.trim()).map_or("value", String::as_str),
            false,
            "Its value (handed on as text)",
        );
        // Differs from its default (or has none): a reset.
        let default = defaults.get(key.trim());
        if default != Some(&*value)
            && k.button(
                &format!("mods-arg-r-{i}"),
                fx + fw - 2.0 * close - dz(10.0),
                ry,
                close,
                fh,
                Tone::Dark,
                Some(Icon::Refresh),
                "",
                true,
                match default {
                    Some(_) => "Back to its default",
                    None => "Not a default argument: take it out",
                },
            )
            .clicked
        {
            reset = Some(i);
        }
        if k.button(
            &format!("mods-arg-x-{i}"),
            fx + fw - close,
            ry,
            close,
            fh,
            Tone::Dark,
            Some(Icon::Close),
            "",
            true,
            "Take this argument out",
        )
        .clicked
        {
            gone = Some(i);
        }
    }
    if let Some(i) = reset {
        match defaults.get(e.rows[i].0.trim()) {
            Some(dv) => e.rows[i].1 = dv.clone(),
            None => {
                e.rows.remove(i);
            }
        }
    } else if let Some(i) = gone {
        e.rows.remove(i);
    }
    let by = y + n as f32 * dz(ARG_H);
    let bh = dz(32.0);
    let add_w = k.button_width("Add argument", None, bh).max(dz(170.0));
    if k.button(
        "mods-arg-add",
        fx,
        by,
        add_w,
        bh,
        Tone::Dark,
        None,
        "Add argument",
        true,
        "",
    )
    .clicked
    {
        e.rows.push((String::new(), String::new()));
    }
    let labels = ["Save", "Cancel"];
    let mut right = x + w;
    for (i, label) in labels.into_iter().enumerate().rev() {
        let bw = k.button_width(label, None, bh).max(dz(110.0));
        right -= bw;
        let tone = if i == 0 { Tone::Blue } else { Tone::Dark };
        if k.button(
            &format!("mods-arg-{label}"),
            right,
            by,
            bw,
            bh,
            tone,
            None,
            label,
            true,
            "",
        )
        .clicked
        {
            if i == 0 {
                let file = e.file.clone();
                let args: BTreeMap<String, String> = e
                    .rows
                    .iter()
                    .filter(|(key, _)| !key.trim().is_empty())
                    .map(|(key, value)| (key.trim().to_string(), value.clone()))
                    .collect();
                d.mods.editing = None;
                let shown = args.clone();
                write(
                    d,
                    v,
                    |v| mods::set_args(v, &file, &args),
                    |m| {
                        if let Some(p) = m.plugins.iter_mut().find(|p| p.file == file) {
                            p.args = shown
                                .into_iter()
                                .map(|(k, v)| (k, serde_json::Value::String(v)))
                                .collect();
                        }
                    },
                );
                d.notify_next_start("Saved: the mod gets its arguments at the next start");
            } else {
                d.mods.editing = None;
            }
            return;
        }
        right -= dz(10.0);
    }
    // RESET TO DEFAULT: every argument back to the plugin's defaults, saved.
    let typed: BTreeMap<String, String> = e
        .rows
        .iter()
        .filter(|(key, _)| !key.trim().is_empty())
        .map(|(key, value)| (key.trim().to_string(), value.clone()))
        .collect();
    let label = "Reset to default";
    let bw = k
        .button_width(label, Some(Icon::Refresh), bh)
        .max(dz(190.0));
    if k.button(
        "mods-arg-reset",
        right - bw,
        by,
        bw,
        bh,
        Tone::Dark,
        Some(Icon::Refresh),
        label,
        typed != defaults,
        "Every argument back to the mod's defaults (asks first)",
    )
    .clicked
    {
        d.dialogs.confirm_danger(
            ARGS_RESET_KEY,
            "Reset the arguments?",
            "Every argument of this mod goes back to its defaults. What you typed is lost.",
            "Reset",
        );
    }
    if d.dialogs.take(ARGS_RESET_KEY).is_some_and(|a| a.is_yes()) {
        let file = e.file.clone();
        d.mods.editing = None;
        write(
            d,
            v,
            |v| mods::reset_args(v, &file),
            |m| {
                if let Some(p) = m.plugins.iter_mut().find(|p| p.file == file) {
                    p.args = p.defaults.clone();
                }
            },
        );
        d.notify_next_start("Reset: the mod gets its default arguments at the next start");
    }
}

// ---- a plugin's settings (from its description) ----

/// The settings sheet of plugin `file`.
#[derive(Clone)]
pub(super) struct SettingsSheet {
    file: String,
    form: plugin_form::FormState,
}

const ACTION_KEY: &str = "mods-settings-action";
const RESET_ALL_KEY: &str = "mods-settings-reset";
const ARGS_RESET_KEY: &str = "mods-args-reset";

fn open_sheet(d: &mut Dashboard, file: &str) {
    d.overlay = Some(setup::Overlay::PluginSettings(Box::new(SettingsSheet {
        file: file.to_string(),
        form: Default::default(),
    })));
}

/// The shown plugin `file` of `v`.
fn shown_plugin(d: &Dashboard, v: &InstalledVersion, file: &str) -> Option<Plugin> {
    d.mods
        .view
        .as_ref()
        .filter(|(id, ..)| *id == v.id)
        .and_then(|(_, view, _)| {
            view.plugins
                .iter()
                .find(|p| p.file.eq_ignore_ascii_case(file))
        })
        .cloned()
}

/// Writes `changes` to plugin `p`'s settings, and shows them right away.
fn apply_settings(
    d: &mut Dashboard,
    v: &InstalledVersion,
    p: &Plugin,
    changes: Vec<(String, String)>,
) {
    let Some(sp) = &p.settings else {
        return;
    };
    if changes.is_empty() {
        return;
    }
    let settings = sp.settings.clone();
    let file = p.file.clone();
    write(
        d,
        v,
        |v| plugin_settings::write(v, &file, &settings, &changes),
        |m| {
            let Some(q) = m.plugins.iter_mut().find(|q| q.file == file) else {
                return;
            };
            for (key, value) in &changes {
                let args = settings
                    .field(key)
                    .map_or(&settings.store, |f| f.store(&settings))
                    == &plugin_settings::Store::Args;
                if args {
                    q.args
                        .insert(key.clone(), serde_json::Value::String(value.clone()));
                }
                if let Some(sp) = &mut q.settings {
                    if sp.values.contains_key(key) {
                        sp.values.insert(key.clone(), value.clone());
                    }
                }
            }
        },
    );
}

/// The settings a plugin shows on its row (right to left): its bools as checks, its
/// choices as dropdowns.
fn row_settings(
    d: &mut Dashboard,
    k: &mut Kit,
    v: &InstalledVersion,
    p: &Plugin,
    a: &mut Actions,
    enabled: bool,
    name_end: f32,
) {
    let Some(sp) = &p.settings else {
        return;
    };
    // Only what fits beside the name (with room for a tag): the rest is in Settings.
    let room = name_end + dz(110.0);
    let mut changes = Vec::new();
    for key in sp.settings.row.iter().rev() {
        let Some(f) = sp.settings.field(key) else {
            continue;
        };
        let value = sp.values.get(key).cloned().unwrap_or_default();
        let id = format!("mods-row-{}-{key}", p.file);
        let on = enabled && plugin_settings::holds(&f.enabled_if, &sp.values);
        match &f.kind {
            plugin_settings::Kind::Bool { .. } if a.right - k.check_width(&f.label) < room => break,
            plugin_settings::Kind::Choice { .. } if a.right - dz(170.0) < room => break,
            plugin_settings::Kind::Bool { on: yes, off } => {
                let mut b = plugin_form::is_on(f, &value);
                if a.check(k, &id, &mut b, &f.label, on, f.hover()) {
                    changes.push((key.clone(), if b { yes.clone() } else { off.clone() }));
                }
            }
            plugin_settings::Kind::Choice { choices } => {
                if let Some(c) = a.select(k, &id, choices, &value, on, f.hover()) {
                    changes.push((key.clone(), c));
                }
            }
            _ => {}
        }
    }
    apply_settings(d, v, p, changes);
}

/// A plugin's settings over the page: its description's form, whether the changes apply
/// now or at the next start, Show advanced, Reset all and Done.
pub(super) fn settings_card(d: &mut Dashboard, k: &mut Kit, ctx: &egui::Context) {
    let Some(setup::Overlay::PluginSettings(sheet)) = &d.overlay else {
        return;
    };
    let file = sheet.file.clone();
    let p = version(d).and_then(|v| shown_plugin(d, &v, &file).map(|p| (v, p)));
    let Some((v, p, sp)) = p.and_then(|(v, p)| {
        let sp = p.settings.clone()?;
        Some((v, p, sp))
    }) else {
        d.overlay = None;
        return;
    };
    let s = sp.settings.clone();
    let title = if p
        .file
        .eq_ignore_ascii_case(crate::core::echoxr_hands::PLUGIN)
    {
        "EchoXR Hands".to_string()
    } else {
        display_name(&p, &names(d.mods.catalog.as_ref()))
    };
    // Arguments need the mod loader; a file of its own is the plugin's.
    let editable = d
        .mods
        .view
        .as_ref()
        .is_some_and(|(_, m, _)| m.loader.editable());
    let needs_loader = s
        .fields()
        .any(|f| f.has_value() && *f.store(&s) == plugin_settings::Store::Args);
    let why_not = settings_busy(d, &v, &p)
        .or((needs_loader && !editable).then_some("Install EchoLoader 2 first"));
    let enabled = why_not.is_none() && !d.demo;

    let (w, h) = (dz(1180.0), dz(900.0));
    let (x, y, cw, bottom) = setup::card(k, w, h, &format!("{title} settings"));
    let foot = bottom - BTN_H;
    let (top, list_bottom) = (y, foot - dz(20.0));
    let Some(setup::Overlay::PluginSettings(sheet)) = &mut d.overlay else {
        return;
    };
    let st = &mut sheet.form;
    let content = plugin_form::height(k, &s, &sp.values, st, cw);
    k.scroll_area(
        "mods-settings-scroll",
        x,
        top,
        cw + dz(18.0),
        list_bottom - top,
        content,
        &mut st.scroll,
    );
    let scroll = st.scroll;
    let out = k.clipped(x - dz(6.0), top, cw + dz(12.0), list_bottom - top, |k| {
        plugin_form::form(
            k,
            "mods-settings",
            &s,
            &sp.values,
            st,
            x,
            top - scroll,
            cw,
            (top, list_bottom),
            enabled,
        )
    });
    let mut changes = out.changes;
    if let Some((label, question)) = out.confirm {
        d.dialogs
            .confirm(ACTION_KEY, &label, &question, DlgIcon::Warning);
    }

    // The foot, under a line: Show advanced, when changes apply; Reset all and Done.
    k.ui.painter().hline(
        (k.origin.x + x)..=(k.origin.x + x + cw),
        k.origin.y + foot - dz(12.0),
        egui::Stroke::new(1.0, Color32::from_white_alpha(28)),
    );
    let Some(setup::Overlay::PluginSettings(sheet)) = &mut d.overlay else {
        return;
    };
    if s.has_advanced() {
        k.check(
            "mods-settings-advanced",
            &mut sheet.form.advanced,
            "Show advanced",
            x,
            foot + (BTN_H - 24.0) / 2.0,
            true,
            "Every setting, also the fine-tuning ones",
        );
    }
    let applies = match why_not {
        Some(why) => why.to_string(),
        None if s.all_live() => "Changes apply right away, also while you play.".into(),
        None if s.store.live() => {
            "Changes apply right away, those marked at the next start.".into()
        }
        None => "Changes apply at the next start.".into(),
    };
    let note_x = x + if s.has_advanced() {
        k.check_width("Show advanced") + dz(30.0)
    } else {
        0.0
    };
    let done_w = k.button_width("Done", None, BTN_H).max(dz(150.0));
    let reset_w = k.button_width("Reset all", None, BTN_H).max(dz(150.0));
    let right = x + cw;
    let g = k.label_galley(
        &applies,
        design::din(14.0),
        design::GREY,
        right - done_w - reset_w - dz(40.0) - note_x,
    );
    k.put(note_x, foot + (BTN_H - g.size().y) / 2.0, g);
    let typing = ctx.memory(|m| m.focused().is_some());
    if k.button(
        "mods-settings-done",
        right - done_w,
        foot,
        done_w,
        BTN_H,
        Tone::Blue,
        None,
        "Done",
        true,
        "",
    )
    .clicked
        || (!typing && k.key(egui::Key::Escape))
    {
        d.overlay = None;
    }
    let defaults = s.defaults();
    let differs = defaults
        .iter()
        .any(|(key, dv)| sp.values.get(key).is_some_and(|cur| cur != dv));
    if k.button(
        "mods-settings-reset",
        right - done_w - dz(12.0) - reset_w,
        foot,
        reset_w,
        BTN_H,
        Tone::Dark,
        None,
        "Reset all",
        enabled && differs,
        "Every setting back to its default (asks first)",
    )
    .clicked
    {
        d.dialogs.confirm_danger(
            RESET_ALL_KEY,
            "Reset every setting?",
            "Every setting of this mod goes back to its default. What you changed is lost.",
            "Reset all",
        );
    }
    if d.dialogs.take(RESET_ALL_KEY).is_some_and(|a| a.is_yes()) {
        changes.extend(
            defaults
                .into_iter()
                .filter(|(key, dv)| sp.values.get(key).is_some_and(|cur| cur != dv)),
        );
    }
    if let Some(a) = d.dialogs.take(ACTION_KEY) {
        let pending = match &mut d.overlay {
            Some(setup::Overlay::PluginSettings(sheet)) => sheet.form.pending.take(),
            _ => None,
        };
        if a.is_yes() {
            changes.extend(pending.unwrap_or_default());
        }
    }
    apply_settings(d, &v, &p, changes);
}

/// Writes a change (`f`, small files: on this thread) and shows it at once (`show`), or
/// says why it couldn't be made.
fn write(
    d: &mut Dashboard,
    v: &InstalledVersion,
    f: impl FnOnce(&InstalledVersion) -> anyhow::Result<()>,
    show: impl FnOnce(&mut ModView),
) {
    if !d.demo {
        if let Err(e) = f(v) {
            d.dialogs.error(
                "Couldn't change the mods",
                &format!("{e:#}"),
                Default::default(),
            );
            return;
        }
    }
    d.mods.edit(show);
}

fn open_dir(d: &mut Dashboard, dir: &std::path::Path) {
    if d.demo {
        return;
    }
    let _ = std::fs::create_dir_all(dir);
    if let Err(e) = platform::open_folder(dir) {
        d.dialogs.error(
            "Couldn't open the folder",
            &format!("{}\n\n{e:#}", dir.display()),
            Default::default(),
        );
    }
}

// ---- more mods (the catalogue's, and the VR parts not in use) ----

/// What MORE MODS offers: the catalogue's plugins that aren't here (and aren't
/// required: those come with the update), and the VR parts not in use.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Extra<'a> {
    Mod(&'a ModEntry),
    /// EchoXR Hands, while it's off.
    Hands,
}

impl Extra<'_> {
    /// How it is shown: as a catalogue entry.
    fn info(&self) -> ModEntry {
        match self {
            Extra::Mod(m) => (*m).clone(),
            Extra::Hands => ModEntry {
                id: "echoxr-hands".into(),
                name: "EchoXR Hands".into(),
                summary: format!("Your own fingers on Echo VR's hands, from your headset's hand tracking ({}). It needs EchoXR: getting it turns EchoXR on.", if cfg!(target_os = "linux") { "SteamVR, WiVRn" } else { "SteamVR, Virtual Desktop" }),
                author: crate::core::echoxr_hands::AUTHORS.into(),
                version: crate::core::echoxr_hands::VERSION.into(),
                homepage: "https://github.com/EchoTools/EchoXR-Hands".into(),
                capabilities: vec!["vr".into(), "network".into()],
                ..Default::default()
            },
        }
    }
}

/// The additional plugins for `view`: the VR parts not installed first, then the
/// catalogue's optional plugins that aren't in the game's folder.
fn extras<'a>(
    view: Option<&ModView>,
    catalog: &'a ModCatalog,
    vr: Option<VrInstalled>,
) -> Vec<Extra<'a>> {
    let mut out = Vec::new();
    if let Some(vr) = vr {
        if !vr.hands {
            out.push(Extra::Hands);
        }
    }
    let here = |m: &ModEntry| {
        view.is_some_and(|view| {
            view.packs.iter().any(|p| p.record.id == m.id)
                || (!m.file.is_empty()
                    && view
                        .plugins
                        .iter()
                        .any(|p| p.present && p.file.eq_ignore_ascii_case(&m.file)))
        })
    };
    out.extend(
        catalog
            .mods
            .iter()
            .filter(|m| !m.required && !m.shipped && !here(m))
            .map(Extra::Mod),
    );
    out
}

/// MORE MODS: what can still be installed, each with what it does and GET.
fn catalogue_card(
    d: &mut Dashboard,
    kit: &mut Kit,
    ctx: &egui::Context,
    v: &InstalledVersion,
    view: Option<&ModView>,
    r: Dr,
) {
    let (x, y, w, bottom) = hero::card_frame(kit, r, "More mods");
    // Refresh, in the title's row: the catalogue is also read every 30 seconds.
    let ly = dz(r.y + 28.0);
    let link_w = kit
        .spaced_galley("REFRESH", design::din(14.0), design::TEXT, dz(0.5), true)
        .size()
        .x;
    let lx = dz(r.right() - 22.0) - link_w;
    // Add by id, left of it: an unlisted mod, which the list doesn't show.
    let add_w = kit
        .spaced_galley("ADD BY ID", design::din(14.0), design::TEXT, dz(0.5), true)
        .size()
        .x;
    if kit
        .link(
            "mods-add-unlisted",
            lx - add_w - dz(22.0),
            ly,
            "Add by id",
            14.0,
            "Add an unlisted mod: one its maker shares by its id instead of listing it",
        )
        .clicked
    {
        d.overlay = Some(setup::Overlay::AddUnlisted {
            input: String::new(),
            note: None,
        });
    }
    if d.mods.catalog_loading {
        let g = kit.spaced_galley("REFRESH", design::din(14.0), design::GREY, dz(0.5), false);
        kit.put(lx, ly, g);
    } else if kit
        .link(
            "mods-refresh",
            lx,
            ly,
            "Refresh",
            14.0,
            "Look for new mods and updates now (the launcher also looks every 30 seconds)",
        )
        .clicked
    {
        refresh_catalog(d, ctx);
    }
    let Some(catalog) = d.mods.catalog.clone() else {
        kit.caps_text(
            x,
            y,
            w,
            "Loading the mods catalogue…",
            15.5,
            design::BODY,
            0.0,
        );
        return;
    };
    let note = if catalog.builtin {
        "The built-in list: release.echovr.de couldn't be reached."
    } else if catalog.mods.iter().any(|m| m.dev) {
        "From release.echovr.de; Dev ones from your dev folder (Advanced settings). Community mods are made by others: built from their public source and checked, not made by EchoTools."
    } else {
        "From release.echovr.de. Community mods are made by others: built from their public source and checked, not made by EchoTools."
    };
    // Offline at the start: Retry beside the note.
    let retry_w = if catalog.builtin {
        kit.link_width("Retry", 13.5) + dz(12.0)
    } else {
        0.0
    };
    let note_w = w - retry_w;
    let note_h = {
        let gs = kit.caps_block(note, 13.5, design::GREY, note_w);
        gs.iter().map(|g| g.size().y).sum::<f32>()
    };
    let list_h = bottom - y - note_h - dz(16.0);
    kit.caps_text(x, bottom - note_h, note_w, note, 13.5, design::GREY, 0.0);
    if catalog.builtin
        && kit
            .link(
                "mods-catalog-retry",
                x + w - retry_w + dz(12.0),
                bottom - note_h,
                "Retry",
                13.5,
                "Look for the published list again",
            )
            .clicked
    {
        d.mods.catalog_at = None;
        d.mods.catalog = None;
    }
    let vr = (cfg!(any(windows, target_os = "linux")) || d.demo).then(|| vr_installed(d));
    let extras = extras(view, &catalog, vr);
    if extras.is_empty() {
        kit.caps_text(
            x,
            y,
            w,
            "Everything available is installed: it's under Installed mods.",
            15.5,
            design::BODY,
            0.0,
        );
        return;
    }
    let editable = view.is_some_and(|m| m.loader.editable());
    let busy = busy(d, v);
    let infos: Vec<ModEntry> = extras.iter().map(Extra::info).collect();
    let heights: Vec<f32> = infos
        .iter()
        .map(|m| entry_height(kit, m, w) + dz(ENTRY_GAP))
        .collect();
    let content: f32 = heights.iter().sum();
    kit.scroll_area(
        "mods-catalogue",
        x,
        y,
        w + dz(16.0),
        list_h,
        content,
        &mut d.mods.catalog_scroll,
    );
    let mut ey = y - d.mods.catalog_scroll;
    kit.clipped(x - dz(4.0), y, w + dz(8.0), list_h, |k| {
        for ((e, m), h) in extras.iter().zip(&infos).zip(&heights) {
            if ey + h >= y && ey <= y + list_h {
                entry(d, k, ctx, v, *e, m, x, ey, w, editable, busy);
            }
            ey += h;
        }
    });
}

/// Downloads the catalogue's `m` into `v` as a job (new, or its new version).
fn get(d: &mut Dashboard, ctx: &egui::Context, v: &InstalledVersion, m: &ModEntry) {
    // The first community mod: what that means, once.
    if !m.publisher.is_empty() && !d.state.community_mods_ok {
        d.mods.community = Some(m.clone());
        d.dialogs.options(
            COMMUNITY_KEY,
            "A community mod",
            &format!(
                "{} is made by {}, not by EchoTools. Every version is built from its public source on \
                 GitHub and checked automatically before it's offered, and it can be turned off for \
                 everyone if something is wrong with it. Like every mod, it runs inside Echo VR. \
                 Report it from its More menu if it misbehaves.",
                m.name, m.publisher
            ),
            DlgIcon::Question,
            &["Get it", "Cancel"],
        );
        return;
    }
    // A mod that's on and can't run beside it (either way round): one of them goes off first.
    let on: Vec<(String, String, Vec<String>)> = d
        .mods
        .view
        .as_ref()
        .filter(|(id, ..)| *id == v.id)
        .map(|(_, view, _)| {
            view.plugins
                .iter()
                .filter(|p| p.enabled && p.present)
                .filter_map(|p| match &p.source {
                    Source::Catalog { id, .. } if *id != m.id => {
                        let declared = d
                            .mods
                            .catalog
                            .as_ref()
                            .and_then(|c| c.mods.iter().find(|e| e.id == *id))
                            .map(|e| e.conflicts.clone())
                            .unwrap_or_default();
                        Some((id.clone(), p.name.clone(), declared))
                    }
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default();
    if let Some((_, name, _)) = on
        .iter()
        .find(|(id, _, theirs)| m.conflicts.contains(id) || theirs.contains(&m.id))
    {
        d.dialogs.info(
            "Can't run beside another mod",
            &format!(
                "{} can't run beside {name}, which is on. Turn {name} off first, then get {}.",
                m.name, m.name
            ),
        );
        return;
    }
    // The mods it needs that aren't here: install them too?
    let installed: Vec<String> = d
        .mods
        .view
        .as_ref()
        .filter(|(id, ..)| *id == v.id)
        .map(|(_, view, _)| {
            view.plugins
                .iter()
                .filter_map(|p| match &p.source {
                    Source::Catalog { id, .. } => Some(id.clone()),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default();
    let catalog = d.mods.catalog.clone().unwrap_or_default();
    let missing: Vec<&crate::core::launcher::catalogue::Dependency> = m
        .requires
        .mods
        .iter()
        .filter(|dep| !installed.contains(&dep.id))
        .collect();
    if !missing.is_empty() {
        let found: Vec<ModEntry> = missing
            .iter()
            .filter_map(|dep| {
                catalog
                    .mods
                    .iter()
                    .find(|e| e.id == dep.id && e.downloadable())
                    .cloned()
            })
            .collect();
        let names = |list: &[ModEntry]| {
            list.iter()
                .map(|e| e.name.clone())
                .collect::<Vec<_>>()
                .join(", ")
        };
        let absent: Vec<String> = missing
            .iter()
            .filter(|dep| !found.iter().any(|e| e.id == dep.id))
            .map(|dep| dep.id.clone())
            .collect();
        let mut text = format!("{} needs ", m.name);
        if !found.is_empty() {
            text.push_str(&format!("{}: install it too?", names(&found)));
        }
        if !absent.is_empty() {
            text.push_str(&format!(
                "{}{}, which the catalogue doesn't have: {} waits for it at every start.",
                if found.is_empty() {
                    ""
                } else {
                    " It also needs "
                },
                absent.join(", "),
                m.name
            ));
        }
        d.mods.needs = Some((m.clone(), found));
        d.dialogs.options(
            NEEDS_KEY,
            "It needs other mods",
            &text,
            DlgIcon::Question,
            &["Install", "Cancel"],
        );
        return;
    }
    install_with(d, ctx, v, m.clone(), Vec::new());
}

/// Installs `entry` into `v`, the mods it needs (`first`) before it.
fn install_with(
    d: &mut Dashboard,
    ctx: &egui::Context,
    v: &InstalledVersion,
    entry: ModEntry,
    first: Vec<ModEntry>,
) {
    // Getting a prerelease (one with no release yet) is asking for that mod's prereleases.
    for e in first.iter().chain(std::iter::once(&entry)) {
        if e.prerelease && d.state.mod_prereleases.insert(e.id.clone()) {
            d.save();
        }
    }
    let title = format!("Installing {}", entry.name);
    run(d, ctx, v, &title, move |v, cancel, on| {
        for dep in &first {
            mods::install(v, dep, cancel, on)?;
        }
        mods::install(v, &entry, cancel, on)?;
        Ok(match first.len() {
            0 => format!("{} is installed: it loads at the next start", entry.name),
            n => format!(
                "{} and {n} {} it needs are installed: they load at the next start",
                entry.name,
                if n == 1 { "mod" } else { "mods" }
            ),
        })
    });
}

/// "Update now" on an undone update: the catalogue's version of mod `file` in installed
/// version `id`. False when there's none to get (or its files are in use).
pub(super) fn update_newest(d: &mut Dashboard, ctx: &egui::Context, id: &str, file: &str) -> bool {
    let Some(v) = d.state.versions.iter().find(|v| v.id == id).cloned() else {
        return false;
    };
    let Some(m) = d.mods.catalog.as_ref().and_then(|c| {
        c.entry_for(file)
            .or_else(|| c.pack_for(file))
            .filter(|m| m.downloadable())
            .cloned()
    }) else {
        return false;
    };
    if busy(d, &v).is_some() {
        return false;
    }
    get(d, ctx, &v, &m);
    true
}

/// Play's update button: every catalogue plugin of installed version `id` the update
/// check found a newer version of, in one job. Nothing when there's none (or its files
/// are in use).
pub(super) fn update_all(d: &mut Dashboard, ctx: &egui::Context, id: &str) {
    use crate::core::updates::Finding;
    let Some(v) = d.state.versions.iter().find(|v| v.id == id).cloned() else {
        return;
    };
    let Some(catalog) = d.mods.catalog.as_ref() else {
        return;
    };
    // The same checks as the update check's (it may be older than the catalogue now): one
    // that needs the player's OK waits for the Mods page.
    let plugins = mods::read(&v).plugins;
    let rollback = crate::core::launcher::goback::Rollback::cached();
    let entries: Vec<ModEntry> = d
        .updates
        .findings
        .iter()
        .filter_map(|f| match f {
            Finding::Plugin {
                version_id,
                file,
                to,
                ..
            } if version_id == id => catalog
                .entry_for(file)
                .or_else(|| catalog.pack_for(file))
                .filter(|m| m.downloadable() && m.version == *to)
                .filter(|m| mods::needs_ok(&v, &plugins, m, &rollback).is_none())
                .cloned(),
            _ => None,
        })
        .collect();
    if entries.is_empty() || busy(d, &v).is_some() {
        return;
    }
    let title = match entries.as_slice() {
        [one] => format!("Updating {}", one.name),
        more => format!("Updating {} mods", more.len()),
    };
    run(d, ctx, &v, &title, move |v, cancel, on| {
        for e in &entries {
            mods::install(v, e, cancel, on)?;
        }
        Ok(match entries.as_slice() {
            [one] => format!(
                "{} {} is installed: it loads at the next start",
                one.name, one.version
            ),
            more => format!(
                "{} mods are updated: they load at the next start",
                more.len()
            ),
        })
    });
}

/// SteamVR (and Virtual Desktop) through Revive and Oculus mode again, not EchoXR: with
/// hand tracking on, its DLL leaves `v`, the version PLAY starts (it needs EchoXR).
pub(super) fn through_revive(d: &mut Dashboard, v: Option<&InstalledVersion>) {
    use crate::core::launcher::store::{SteamVrVia, VdVia};
    d.state.profile.steamvr_via = SteamVrVia::Revive;
    d.state.profile.vd_via = VdVia::Meta;
    let hands_off = d.state.echoxr_hands;
    let mut failed = None;
    if hands_off {
        d.state.echoxr_hands = false;
        if let Some(v) = v {
            if let Err(e) = crate::core::echoxr_hands::remove_from(&v.bin_dir()) {
                tracing::warn!("hand tracking: {e:#}");
                failed = Some(format!("{e:#}"));
            }
        }
        d.mods.changed();
    }
    d.save();
    match failed {
        Some(e) => d.dialogs.error(
            "SteamVR plays through Revive now",
            &format!("Hand tracking is off, but its DLL couldn't be taken out of the game's folder:\n\n{e}"),
            Default::default(),
        ),
        None => d.notify(if hands_off {
            "SteamVR plays through Revive now, without hand tracking (it needs EchoXR)"
        } else {
            "SteamVR plays through Revive now"
        }),
    }
}

/// GET on an additional plugin.
fn get_extra(d: &mut Dashboard, ctx: &egui::Context, v: &InstalledVersion, e: Extra) {
    use crate::core::echoxr_hands as hands;
    match e {
        Extra::Mod(m) => get(d, ctx, v, m),
        Extra::Hands => {
            // On (and EchoXR with it) only once it is installed: a failed download leaves
            // it in More mods.
            let v = v.clone();
            d.start_job(
                ctx,
                JobKind::Mods,
                &job_id(&v),
                vec![Res::Version(v.id.clone()), Res::Mods],
                "Installing EchoXR Hands",
                "Starting...",
                move |cancel, on| match hands::fetch(cancel, on)
                    .and_then(|()| hands::install_into(&v.bin_dir()))
                {
                    Ok(()) => JobResult::HandsInstalled,
                    Err(e) => versions::job_err(e, "Couldn't change the mods"),
                },
            );
        }
    }
}

/// The meta line of a catalogue entry: author, size, what it does.
fn meta(m: &ModEntry) -> String {
    // A community mod: who published it (their GitHub account), beside who wrote it.
    let author = match (m.author.is_empty(), m.publisher.is_empty()) {
        (false, false) if !m.author.eq_ignore_ascii_case(&m.publisher) => {
            Some(format!("by {} (published by {})", m.author, m.publisher))
        }
        (false, _) => Some(format!("by {}", m.author)),
        (true, false) => Some(format!("published by {}", m.publisher)),
        (true, true) => None,
    };
    let size = m.size.map(|b| {
        if b >= 1_000_000 {
            format!("{:.1} MB", b as f64 / 1e6)
        } else {
            format!("{} KB", b.div_ceil(1000))
        }
    });
    let caps = (!m.capabilities.is_empty()).then(|| m.capabilities.join(", ").replace('-', " "));
    // What kind of version it is, first: the tag beside the name may not fit.
    let kind = if m.prerelease {
        Some("prerelease".to_string())
    } else if m.private {
        Some("private".to_string())
    } else if m.unlisted {
        Some("unlisted".to_string())
    } else {
        None
    };
    let signer = m
        .release
        .as_ref()
        .and_then(|r| r.signer.status.label())
        .map(str::to_string);
    [kind, author, size, caps, signer]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join("  ·  ")
}

fn entry_height(k: &Kit, m: &ModEntry, w: f32) -> f32 {
    let block = |text: &str, size: f32, w: f32| -> f32 {
        k.caps_block(text, size, design::BODY, w)
            .iter()
            .map(|g| g.size().y)
            .sum()
    };
    dz(40.0)
        + block(&m.summary, 14.5, w)
        + dz(8.0)
        + block(&meta(m), 13.0, meta_room(k, m, w))
        + dz(8.0)
}

/// How wide the line with who made it may be: beside Source, when it has one.
fn meta_room(k: &Kit, m: &ModEntry, w: f32) -> f32 {
    if m.homepage.is_empty() {
        w
    } else {
        w - k.link_width("Source", 13.5) - dz(16.0)
    }
}

#[allow(clippy::too_many_arguments)]
fn entry(
    d: &mut Dashboard,
    k: &mut Kit,
    ctx: &egui::Context,
    v: &InstalledVersion,
    e: Extra,
    m: &ModEntry,
    x: f32,
    y: f32,
    w: f32,
    editable: bool,
    busy: Option<&'static str>,
) {
    // Right: GET, or that it isn't out yet.
    let bh = dz(ROW_BTN_H);
    let mut right = x + w;
    let gettable = match e {
        Extra::Mod(m) => m.downloadable(),
        Extra::Hands => true,
    };
    if gettable {
        let label = "Get";
        let bw = k
            .button_width(label, Some(Icon::Download), bh)
            .max(dz(110.0));
        right -= bw;
        let why = match e {
            _ if !editable => Some("Install EchoLoader 2 first"),
            _ => busy,
        };
        let tip = why.unwrap_or(match e {
            Extra::Hands => "Download it into this version (it turns EchoXR on too)",
            Extra::Mod(_) => "Download it into this version (it loads at the next start)",
        });
        if k.button(
            &format!("mods-get-{}", m.id),
            right,
            y,
            bw,
            bh,
            Tone::Go,
            Some(Icon::Download),
            label,
            why.is_none(),
            tip,
        )
        .clicked
        {
            get_extra(d, ctx, v, e);
        }
    } else {
        let chip = "Coming soon";
        let cw = k.chip_width(chip);
        right -= cw;
        k.chip(right, y + (bh - dz(27.0)) / 2.0, chip, design::QUEST_OFF);
    }
    if let Extra::Mod(_) = e {
        let (items, choices) = mod_menu(d, &m.id, None);
        if !items.is_empty() {
            let mw = (k.button_width("More", None, bh) + bh).max(dz(100.0));
            right -= mw + dz(ACTION_GAP);
            let key = format!("mods-entry-more-{}", m.id);
            if let Some(i) = k.menu_button(
                &key,
                "More",
                &items,
                right,
                y,
                mw,
                bh,
                "This mod's own choices",
            ) {
                apply_mod_choice(d, &m.id, choices.into_iter().nth(i));
            }
        }
    }
    // Left: name and version; the summary; who made it and what it does.
    let name = k.label_galley(
        &m.name,
        design::din(19.0),
        design::TEXT,
        right - dz(14.0) - x,
    );
    let nr = k.put(x, y + dz(2.0), name);
    if !m.version.is_empty() {
        let vx = nr.max.x - k.origin.x + dz(10.0);
        let g = k.label_galley(
            &format!("v{}", m.version),
            design::din(14.0),
            design::GREY,
            f32::INFINITY,
        );
        let gw = g.size().x;
        if vx + gw < right - dz(14.0) {
            k.put(vx, nr.center().y - k.origin.y - g.size().y / 2.0, g);
            let tag = if m.dev {
                Some(("Dev", design::RIM_BOTTOM))
            } else if m.prerelease {
                Some(("Prerelease", design::QUEST_WARN))
            } else if m.private {
                Some(("Private", design::BLUE))
            } else if m.unlisted {
                Some(("Unlisted", design::BLUE))
            } else if !m.publisher.is_empty() {
                Some(("Community", design::QUEST_WARN))
            } else {
                None
            };
            if let Some((tag, color)) = tag {
                if vx + gw + dz(14.0) + k.dot_tag_width(tag, 12.0) < right - dz(14.0) {
                    k.dot_tag(
                        vx + gw + dz(14.0),
                        nr.center().y - k.origin.y,
                        tag,
                        12.0,
                        color,
                    );
                }
            }
        }
    }
    let mut ty = y + dz(40.0);
    ty += k.caps_text(x, ty, w, &m.summary, 14.5, design::BODY, 0.0) + dz(8.0);
    // Who made it and what it does: on as many lines as it takes (a narrow card).
    k.caps_text(x, ty, meta_room(k, m, w), &meta(m), 13.0, design::GREY, 0.0);
    if !m.homepage.is_empty() {
        let lx = x + w - k.link_width("Source", 13.5);
        if k.link(
            &format!("mods-src-{}", m.id),
            lx,
            ty - dz(1.0),
            "Source",
            13.5,
            &m.homepage,
        )
        .clicked
            && !d.demo
        {
            platform::open_url(&m.homepage);
        }
    }
}

// ---- snapshots ----

/// A made-up description with every kind of control, for snapshots.
fn showcase() -> serde_json::Value {
    serde_json::json!({
        "store": { "kind": "args" },
        "row": ["panel"],
        "sections": [
            { "title": "Panel", "help": "What the wrist panel shows after a round.", "fields": [
                { "key": "panel", "type": "bool", "label": "Wrist panel", "default": true, "style": "switch",
                  "help": "Shows your round on your left wrist." },
                { "key": "compact", "type": "bool", "label": "Compact", "default": false },
                { "key": "show", "type": "multi", "label": "Show", "style": "chips",
                  "choices": ["damage", "eliminations", "accuracy"], "default": ["damage"] },
                { "key": "corner", "type": "choice", "label": "Corner", "style": "segmented", "default": "left",
                  "choices": [ { "value": "left", "label": "Left" }, { "value": "right", "label": "Right" } ] },
                { "key": "theme", "type": "choice", "label": "Theme", "default": "team",
                  "choices": [ { "value": "team", "label": "Team colours", "help": "Orange or blue" }, { "value": "mono", "label": "White" } ] },
                { "key": "tint", "type": "color", "label": "Accent", "default": "#ff8800" },
                { "key": "opacity", "type": "number", "label": "Opacity", "min": 0, "max": 100, "step": 5, "default": 80, "unit": "%", "style": "slider" },
                { "key": "rounds", "type": "number", "label": "Rounds kept", "integer": true, "min": 1, "max": 50, "default": 10, "style": "stepper" },
                { "key": "delay", "type": "number", "label": "Delay", "min": 0, "max": 10, "default": 2, "unit": "s",
                  "help": "Seconds after the round ends." }
            ]},
            { "title": "Upload", "fields": [
                { "key": "upload", "type": "choice", "label": "Upload rounds", "style": "radio", "default": "never",
                  "choices": [ { "value": "never", "label": "Never" }, { "value": "ranked", "label": "Ranked matches" }, { "value": "all", "label": "Every match" } ] },
                { "key": "server", "type": "text", "label": "Server", "format": "url", "placeholder": "https://stats.example",
                  "enabled_if": { "upload": "all" } },
                { "key": "token", "type": "secret", "label": "Token", "advanced": true },
                { "key": "hotkey", "type": "key", "label": "Show the panel", "default": "Ctrl+Shift+S" },
                { "type": "action", "label": "Clear saved rounds", "tone": "danger", "sets": { "clear": "1" },
                  "confirm": "Delete every round kept on this PC?" },
                { "type": "note", "text": "Rounds are kept in plugin_logs/combat_stats.", "advanced": true },
                { "type": "link", "label": "How it counts", "url": "https://example.com/combat-stats" }
            ]}
        ]
    })
}

/// A made-up catalogue mod and a DLL that fails to load, for the layout tests only.
fn made_up_plugins() -> Vec<Plugin> {
    let status = |file: &str, name: &str, version: &str, error: &str| PluginStatus {
        file: file.into(),
        name: name.into(),
        version: version.into(),
        error: error.into(),
    };
    let plugin = |file: &str, name: &str, source: Source, st: PluginStatus| Plugin {
        file: file.into(),
        name: name.into(),
        version: st.version.clone(),
        added: true,
        required: false,
        verified: source != Source::Local,
        source,
        enabled: true,
        args: Default::default(),
        defaults: Default::default(),
        present: true,
        status: Some(st),
        settings: None,
        pack: None,
        release: false,
    };
    vec![
        plugin(
            "CombatStats.dll",
            "combat_stats",
            Source::Catalog {
                id: "combat-stats".into(),
                version: "0.3.0".into(),
            },
            status("CombatStats.dll", "combat_stats", "0.3.0", ""),
        ),
        plugin(
            "MyTweak.dll",
            "MyTweak",
            Source::Local,
            status("MyTweak.dll", "MyTweak", "", "missing EchoLoader export"),
        ),
        Plugin {
            release: true,
            ..plugin(
                "MatchTimer.dll",
                "match_timer",
                Source::Catalog {
                    id: "match-timer".into(),
                    version: "1.1.0".into(),
                },
                status("MatchTimer.dll", "match_timer", "1.1.0", ""),
            )
        },
    ]
}

/// The catalogue entries of [`made_up_plugins`] (an update for one, one installed from its
/// signed release, one not installed).
fn made_up_catalog() -> Vec<ModEntry> {
    vec![
        ModEntry {
            id: "match-timer".into(),
            name: "Match Timer".into(),
            summary: "The round's time left on your wrist.".into(),
            author: "community".into(),
            version: "1.1.0".into(),
            file: "MatchTimer.dll".into(),
            size: Some(96_000),
            release: Some(ReleaseSpec {
                signer: Signer {
                    status: SignerStatus::Signed,
                    ..Default::default()
                },
                ..Default::default()
            }),
            ..Default::default()
        },
        ModEntry {
            id: "combat-stats".into(),
            name: "Combat Stats".into(),
            summary: "Your damage, eliminations and accuracy after every combat round, in a panel on your wrist.".into(),
            author: "community".into(),
            version: "0.3.1".into(),
            file: "CombatStats.dll".into(),
            url: "mods/CombatStats-0.3.1.dll".into(),
            sha256: Some("00".repeat(32)),
            size: Some(412_000),
            capabilities: vec!["observes-only".into()],
            ..Default::default()
        },
        ModEntry {
            id: "replay-recorder".into(),
            name: "Replay Recorder".into(),
            summary: "Records your matches for the replay viewer.".into(),
            author: "community".into(),
            version: "1.0.0".into(),
            file: "ReplayRecorder.dll".into(),
            size: Some(1_830_000),
            capabilities: vec!["observes-only".into(), "network".into()],
            release: Some(ReleaseSpec {
                signer: Signer {
                    status: SignerStatus::Signed,
                    ..Default::default()
                },
                ..Default::default()
            }),
            ..Default::default()
        },
    ]
}

/// The Mods page for snapshots, as a player has it (`variant`: no loader yet, a plugin's options open...).
fn demo(variant: Option<SnapVariant>) -> Mods {
    let status = |file: &str, name: &str, version: &str, error: &str| PluginStatus {
        file: file.into(),
        name: name.into(),
        version: version.into(),
        error: error.into(),
    };
    let plugin = |file: &str, name: &str, source: Source, st: Option<PluginStatus>| Plugin {
        file: file.into(),
        name: name.into(),
        version: st.as_ref().map(|s| s.version.clone()).unwrap_or_default(),
        added: source != Source::Shipped,
        required: source == Source::Shipped,
        verified: source != Source::Local,
        source,
        enabled: true,
        args: Default::default(),
        defaults: Default::default(),
        present: true,
        status: st,
        settings: None,
        pack: None,
        release: false,
    };
    let bare = variant == Some(SnapVariant::ModsNoLoader);
    let long = variant == Some(SnapVariant::ModsLongText);
    // What a player really has: Asset Patches. The layout tests (long text, every control)
    // get a made-up catalogue mod and a broken DLL of their own; they aren't published.
    let mut plugins = vec![plugin(
        "NvrAssetPatches.dll",
        "NvrAssetPatches",
        Source::Shipped,
        Some(status(
            "NvrAssetPatches.dll",
            "NvrAssetPatches",
            "1.2.0",
            "",
        )),
    )];
    let made_up = matches!(
        variant,
        Some(SnapVariant::ModsLongText | SnapVariant::ModsSettingsAll)
    );
    if made_up {
        plugins.extend(made_up_plugins());
    }
    let hands = matches!(
        variant,
        Some(SnapVariant::ModsHands | SnapVariant::ModsSettings | SnapVariant::ModsSettingsAll)
    );
    if hands {
        let file = crate::core::echoxr_hands::PLUGIN;
        let mut p = plugin(
            file,
            "EchoXRHands",
            Source::Shipped,
            Some(status(file, "EchoXRHands", "0.4.0", "")),
        );
        p.required = false;
        let (settings, origin) = plugin_settings::describe(file, None, None).expect("built in");
        let text = include_str!("../../core/launcher/testdata/EchoXRHands.txt");
        let files = BTreeMap::from([(
            "EchoXRHands.txt".to_string(),
            text.replace("Network = 0", "Network = 1"),
        )]);
        let values = plugin_settings::values_from(&settings, &Default::default(), &files);
        p.settings = Some(plugin_settings::PluginSettings {
            settings,
            origin,
            values,
        });
        plugins.push(p);
    }
    if variant == Some(SnapVariant::ModsSettingsAll) {
        let (settings, _) = plugin_settings::parse_settings(&showcase());
        let settings = std::sync::Arc::new(settings.expect("showcase"));
        let mut values = settings.defaults();
        values.insert("rounds".into(), "12".into());
        values.insert("tint".into(), "#3a7bff".into());
        values.insert("show".into(), "damage,accuracy".into());
        plugins[1].settings = Some(plugin_settings::PluginSettings {
            settings,
            origin: plugin_settings::Origin::Catalogue,
            values,
        });
    }
    plugins[0].args = serde_json::json!({ "logging": "normal" })
        .as_object()
        .cloned()
        .unwrap_or_default();
    plugins[0].defaults = plugins[0].args.clone();
    if long {
        plugins[1].status = Some(status(
            "CombatStats.dll",
            "combat_stats",
            "0.3.0",
            "failed to initialize",
        ));
    }
    if bare {
        plugins.truncate(1);
        for p in &mut plugins {
            p.status = None;
            p.version.clear();
        }
    }
    let asset = |label: &str, enabled| AssetPatch {
        required: label.starts_with("netgun"),
        label: label.into(),
        enabled,
    };
    let view = ModView {
        local_plugins: variant != Some(SnapVariant::ModsLocked),
        loader: if bare {
            Loader::None
        } else {
            Loader::EchoLoader2
        },
        enabled: true,
        plugins,
        packs: Vec::new(),
        loads_early: true,
        repacked: false,
        left_out: Default::default(),
        quarantined: Default::default(),
        runtime: Some(crate::core::launcher::evr_runtime::Status {
            loader: crate::core::launcher::evr_runtime::LoaderKind::Evr,
            installed: Some("0.10.6".into()),
            dev: variant != Some(SnapVariant::ModsLocked),
            beta: false,
        }),
        runtime_local: vec![crate::core::launcher::evr_runtime::LocalPlugin {
            file: "MyTestPlugin.dll".into(),
            enabled: true,
        }],
        assets_enabled: true,
        asset_patches: [
            "netgun_combustion",
            "netgun_dyson",
            "netgun_fission",
            "netgun_gauss",
            "netgun_base",
            "poster_a_tex",
            "poster_c_tex",
            "poster_d_tex",
            "poster_b_desc",
            "poster_b_tex",
        ]
        .into_iter()
        .map(|l| asset(l, true))
        .collect(),
    };
    let mut catalog = ModCatalog::builtin();
    catalog.builtin = false;
    if made_up {
        catalog.mods.extend(made_up_catalog());
    }
    let editing = (variant == Some(SnapVariant::ModsOptions)).then(|| Editing {
        version: "pc-latest".into(),
        defaults: BTreeMap::from([("logging".into(), "normal".into())]),
        file: "NvrAssetPatches.dll".into(),
        rows: vec![
            ("logging".into(), "verbose".into()),
            ("log_dir".into(), "plugin_logs/assets".into()),
        ],
    });
    Mods {
        view: Some(("pc-latest".into(), view, Some(Instant::now()))),
        catalog: Some(catalog),
        editing,
        runtime_releases: Some(vec![
            evr_runtime::Release {
                tag: "v0.10.6".into(),
                name: "v0.10.6".into(),
                prerelease: false,
                sha256: None,
            },
            evr_runtime::Release {
                tag: "v0.10.5".into(),
                name: "v0.10.5".into(),
                prerelease: false,
                sha256: None,
            },
            evr_runtime::Release {
                tag: "devtest".into(),
                name: "DevTest".into(),
                prerelease: true,
                sha256: None,
            },
        ]),
        ..Default::default()
    }
}

/// One of EVR-Runtime's local plugins: on or off, and Remove.
#[allow(clippy::too_many_arguments)]
fn local_row(
    d: &mut Dashboard,
    k: &mut Kit,
    v: &InstalledVersion,
    p: &evr_runtime::LocalPlugin,
    local_on: bool,
    x: f32,
    y: f32,
    w: f32,
) {
    let busy = busy(d, v);
    let key = |what: &str| format!("mods-local-{what}-{}", p.file);
    let mut a = Actions::new(x, y, w);
    if a.button(
        k,
        &key("remove"),
        Tone::Dark,
        None,
        "Remove",
        busy.is_none(),
        busy.unwrap_or("Delete this DLL from EVR-Runtime's plugins\\local"),
    ) {
        let file = p.file.clone();
        match evr_runtime::remove_local(&v.bin_dir(), &file) {
            Ok(()) => d.notify(&format!("{file} is removed")),
            Err(e) => d.dialogs.error(
                "Couldn't remove the plugin",
                &format!("{e:#}"),
                Default::default(),
            ),
        }
        d.mods.changed();
    }
    let mut on = p.enabled;
    if k.check(
        &key("on"),
        &mut on,
        &p.file,
        x,
        y + dz(NAME_Y),
        busy.is_none(),
        busy.unwrap_or("Load this DLL at the next start (off: kept in plugins\\local\\disabled)"),
    ) {
        let file = p.file.clone();
        if let Err(e) = evr_runtime::set_local_enabled(&v.bin_dir(), &file, on) {
            d.dialogs.error(
                "Couldn't change the plugin",
                &format!("{e:#}"),
                Default::default(),
            );
        }
        d.mods.changed();
    }
    let tags = [
        Some(("Local", design::SUBTLE)),
        (!local_on && p.enabled).then_some(("Waits for Local plugins", design::QUEST_WARN)),
    ];
    name_tags(k, x, &a, &p.file, tags.into_iter().flatten());
    let g = detail_lines(k, &local_detail(p), w);
    k.put(x + dz(INDENT), y + dz(DETAIL_Y), g);
}

fn local_detail(p: &evr_runtime::LocalPlugin) -> String {
    if p.enabled {
        format!("EVR-Runtime plugin  ·  plugins\\local\\{}", p.file)
    } else {
        format!(
            "EVR-Runtime plugin, off  ·  plugins\\local\\disabled\\{}",
            p.file
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A plugin's asset patches and options share its tile; the next plugin starts one.
    #[test]
    fn plugins_get_a_tile_each() {
        let patch = AssetPatch {
            label: "a".into(),
            enabled: true,
            required: false,
        };
        let p = Plugin {
            file: "a.dll".into(),
            name: "a".into(),
            version: String::new(),
            source: Source::Shipped,
            enabled: true,
            added: false,
            required: false,
            verified: true,
            args: Default::default(),
            defaults: Default::default(),
            present: true,
            status: None,
            settings: None,
            pack: None,
            release: false,
        };
        let rows = [
            Row::Vr(VrPart::EchoXr, None),
            Row::Plugin(&p),
            Row::Assets(true),
            Row::Asset(&patch, true),
            Row::Plugin(&p),
        ];
        let heights = [50.0, 50.0, 20.0, 20.0, 50.0];
        let (tops, tiles, content) = tile_layout(&rows, &heights);
        let (pad, gap) = (dz(TILE_PAD), dz(TILE_GAP));
        assert_eq!(tiles.len(), 3);
        // EchoXR alone, then a plugin with its two asset patch rows, then the last plugin.
        assert_eq!(tiles[0], (0.0, 50.0 + 2.0 * pad));
        assert_eq!(tiles[1], (tiles[0].1 + gap, 90.0 + 2.0 * pad));
        assert_eq!(tops[1], tiles[1].0 + pad);
        assert_eq!(tops[3], tops[2] + 20.0);
        assert_eq!(tops[4], tiles[2].0 + pad);
        assert_eq!(content, tiles[2].0 + tiles[2].1);
    }

    #[test]
    fn plugin_states() {
        let mut p = Plugin {
            file: "a.dll".into(),
            name: "a".into(),
            version: String::new(),
            source: Source::Shipped,
            enabled: true,
            added: false,
            required: false,
            verified: true,
            args: Default::default(),
            defaults: Default::default(),
            present: true,
            status: None,
            settings: None,
            pack: None,
            release: false,
        };
        // Not started yet: nothing to say.
        assert_eq!(state(&p), None);
        p.status = Some(PluginStatus {
            error: "missing EchoLoader export".into(),
            ..Default::default()
        });
        assert_eq!(state(&p).map(|s| s.0), Some("Failed"));
        assert_eq!(detail(&p), "a.dll  ·  missing EchoLoader export");
        p.enabled = false;
        assert_eq!(state(&p), None);
        p.present = false;
        assert_eq!(state(&p).map(|s| s.0), Some("Missing"));
        p.present = true;
        p.enabled = true;
        p.status.as_mut().unwrap().error.clear();
        assert_eq!(state(&p), None);
    }

    #[test]
    fn plugins_lists_only_whats_installed() {
        let m = demo(None);
        let (_, view, _) = m.view.as_ref().unwrap();
        let vr = |list: &[Row]| {
            list.iter()
                .filter_map(|r| match r {
                    Row::Vr(part, _) => Some(*part),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let none = rows(view, None, VrInstalled::default());
        assert!(vr(&none).is_empty());
        assert_eq!(
            none.iter().filter(|r| matches!(r, Row::Plugin(_))).count(),
            view.plugins.len()
        );
        let both = VrInstalled {
            echoxr: true,
            hands: true,
        };
        assert_eq!(vr(&rows(view, None, both)), [VrPart::EchoXr, VrPart::Hands]);
    }

    #[test]
    fn additional_plugins_are_the_ones_not_here() {
        let m = demo(None);
        let (_, mut view, _) = m.view.clone().unwrap();
        view.plugins.extend(made_up_plugins());
        let mut catalog = m.catalog.clone().unwrap();
        catalog.mods.extend(made_up_catalog());
        let ids = |vr| {
            extras(Some(&view), &catalog, vr)
                .iter()
                .map(|e| e.info().id)
                .collect::<Vec<_>>()
        };
        // Combat Stats is here, the required, shipped ones come with the update.
        assert_eq!(ids(None), ["replay-recorder"]);
        // EchoXR itself is chosen in Settings (SteamVR's "Through").
        assert_eq!(
            ids(Some(VrInstalled::default())),
            ["echoxr-hands", "replay-recorder"]
        );
        let echoxr = VrInstalled {
            echoxr: true,
            hands: false,
        };
        assert_eq!(ids(Some(echoxr)), ["echoxr-hands", "replay-recorder"]);
        // An update is offered on the plugin's row instead.
        let combat = view.plugins.iter().find(|p| p.file == "CombatStats.dll");
        assert_eq!(
            update_for(combat.unwrap(), Some(&catalog)).map(|(m, _)| m.version),
            Some("0.3.1".to_string())
        );
    }

    fn catalog_plugin(version: &str) -> Plugin {
        Plugin {
            file: "Foo.dll".into(),
            name: "foo".into(),
            version: version.into(),
            source: Source::Catalog {
                id: "foo".into(),
                version: version.into(),
            },
            enabled: true,
            added: true,
            required: false,
            verified: true,
            args: Default::default(),
            defaults: Default::default(),
            present: true,
            status: None,
            settings: None,
            pack: None,
            release: true,
        }
    }

    fn release_entry(version: &str, status: SignerStatus) -> ModEntry {
        ModEntry {
            id: "foo".into(),
            name: "Foo".into(),
            version: version.into(),
            file: "Foo.dll".into(),
            release: Some(ReleaseSpec {
                signer: Signer {
                    status,
                    ..Default::default()
                },
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn an_installed_release_shows_its_signer_status() {
        let c = |status| ModCatalog {
            mods: vec![release_entry("1.2.0", status)],
            ..Default::default()
        };
        let p = catalog_plugin("1.2.0");
        // Only signed and revoked get a chip.
        for (status, chip) in [
            (SignerStatus::Signed, Some(("Signed", design::QUEST_ON))),
            (SignerStatus::Revoked, Some(("Revoked", design::QUEST_WARN))),
            (SignerStatus::Unsigned, None),
            (SignerStatus::Pending, None),
            (SignerStatus::Approved, None),
            (SignerStatus::Unknown, None),
        ] {
            assert_eq!(signer_of(&p, Some(&c(status))), Some(status));
            assert_eq!(signer_tag(status), chip, "{status:?}");
        }
        // The same version installed as a loose DLL: what the release says isn't about it.
        let loose_copy = Plugin {
            release: false,
            ..p.clone()
        };
        assert_eq!(signer_of(&loose_copy, Some(&c(SignerStatus::Signed))), None);

        // An older version installed says nothing about the catalogue's newer one; a mod
        // without a release, one that isn't the catalogue's, or no catalogue: no chip.
        assert_eq!(
            signer_of(&catalog_plugin("1.1.0"), Some(&c(SignerStatus::Signed))),
            None
        );
        let loose = ModCatalog {
            mods: vec![ModEntry {
                release: None,
                ..release_entry("1.2.0", SignerStatus::Signed)
            }],
            ..Default::default()
        };
        assert_eq!(signer_of(&p, Some(&loose)), None);
        let local = Plugin {
            source: Source::Local,
            ..p.clone()
        };
        assert_eq!(signer_of(&local, Some(&c(SignerStatus::Signed))), None);
        assert_eq!(signer_of(&p, None), None);
    }

    #[test]
    fn the_catalogue_line_names_only_signed_and_revoked() {
        let signed = release_entry("1.2.0", SignerStatus::Signed);
        assert!(meta(&signed).ends_with("Signed"), "{}", meta(&signed));
        let loose = ModEntry {
            release: None,
            ..signed
        };
        assert!(!meta(&loose).contains("igned"));
        let revoked = release_entry("1.2.0", SignerStatus::Revoked);
        assert!(
            meta(&revoked).ends_with("Signature revoked"),
            "{}",
            meta(&revoked)
        );
        // Signing is optional: a release on its way, or never signed, says nothing.
        for quiet in [
            SignerStatus::Unsigned,
            SignerStatus::Pending,
            SignerStatus::Approved,
            SignerStatus::Unknown,
        ] {
            let m = release_entry("1.2.0", quiet);
            assert!(!meta(&m).contains("ign"), "{quiet:?}: {}", meta(&m));
        }
    }
}
