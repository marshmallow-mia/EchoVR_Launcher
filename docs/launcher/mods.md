# Mods in the launcher

Two loaders work side by side in the live PC build's `bin/win10`:

- **EVR-Runtime** ([echo-vrce/EVR-Runtime](https://github.com/echo-vrce/EVR-Runtime)), as
  `hid.dll`: the in-game features. The launcher puts it in once, then it updates itself.
- **EchoLoader 2**, as the game's crash reporter `BugSplat64.dll`: loads the mods of the Mods
  page.

Until 0.13 nEVR runtime did both. This page covers what the launcher does
(`src/core/launcher/evr_runtime.rs`, `src/core/launcher/mods.rs`, `src/core/launcher/relay.rs`,
the Mods page `src/ui/launcher/mods.rs`).

## EVR-Runtime

Before a start (`core::launcher::ready`) the launcher puts the base runtime into a version that
has none: `evr-runtime-pc.zip` from EVR-Runtime's latest GitHub release, checked against the
`evr-runtime-pc.zip.sha256` published beside it. In `bin/win10` that is:

| File | What it is |
|---|---|
| `hid.dll` | the runtime's loader. Another program's `hid.dll` is never overwritten: the Mods page offers to replace it, which keeps it as `hid.dll.replaced` |
| `plugins/versions/<version>/` | the runtime itself |
| `plugins/state.json` | which version is used |
| `plugins/config.json` | `channel` and `feed` (Beta), `dev` (local plugins); the rest of the file stays |

Once a runtime is in place the launcher never replaces it: it updates itself from the game's
UPDATES menu. Only a version picked on the Mods page is installed over it. When the download
fails, the game starts without it.

**Its own plugins.** EVR-Runtime loads DLLs written for it (they export `EvrPluginStart`) from
`plugins/local/`, and only in its dev mode. **Local plugins** on the Mods page turns that on and
off; a plugin switched off waits in `plugins/local/disabled/`. Such DLLs found in `plugins/` are
moved there, the ones that were off as switched off.

## Echo VR on the Quest

The app is made on the player's PC, for their headset (`src/core/launcher/quest.rs`,
`src/core/apk/`). Nothing is installed that doesn't match its checksum:

- the original Echo VR, `quest/base/echostore.apk`, and its game data, `quest/base/_data.zip`,
  from `cdn.readyatdusk.com`, else `cdn2.readyatdusk.com`. Both SHA-256s are in the launcher;
- `evr-runtime-quest.zip` from EVR-Runtime's latest stable release on GitHub, with the
  SHA-256 published beside it. Its `patch.json` (format 1) lists the files to add or replace,
  the bytes to change (with the SHA-256 of each file before and after) and the permissions
  and features for the app's manifest. A kit in another format, for another package or that
  doesn't fit the original is refused.

The result is signed (APK Signature Scheme v2 and v3) with the headset's own key,
`/sdcard/EchoVRInstaller/echo-vr-signing-key.pem`: the file the EchoVR Installer app keeps its
key in, so either can install over what the other put on. The key is read over adb for the
signing and never logged; the PC keeps no copy. When the headset has none, one is made and
stored there; when the headset doesn't say, or the file can't be read, the install stops.

An Echo VR signed with that key is replaced in place (`adb install -r -g`): the settings, the
sign-in and the game data stay. Only when Android can't do that (another signer,
`INSTALL_FAILED_UPDATE_INCOMPATIBLE`; a newer build, `INSTALL_FAILED_VERSION_DOWNGRADE`; a key
made just now), or when Echo VR is only in another profile, is the old one uninstalled. By
then everything is downloaded, and the player's settings are copied off, because Android
deletes `Android/media/com.readyatdawn.r15` with the app: what is in that folder, in `files/`
and in EVR-Runtime's `files/EVR/`, without what is downloaded again (`_data`, content packs,
runtime versions) and crashes. When that copy fails, nothing is uninstalled. It goes back
after the install and is deleted only once it is back, so a failed install keeps it for the
next one. Any other refusal is shown and changes nothing.

Afterwards EVR-Runtime updates itself from UPDATES in the game. The launcher offers "Update
now" for an Echo VR without EVR-Runtime, and Repair (the same install again) for one with it.

To try it: `ECHOVR_TEST_QUEST=<folder> cargo test makes_the_real_app -- --ignored` makes the
app from `echostore.apk` and `evr-runtime-quest.zip` in that folder, and
`ECHOVR_TEST_QUEST_ADB=<address>:5555 cargo test installs_on_a_headset -- --ignored
--nocapture` installs on a headset (with `ECHOVR_TEST_QUEST_DO=info` it only looks).

## Who writes what

The community update owns the plugins it ships and `asset_patches/manifest.json`: Update and
Verify put them back. The launcher never edits its files. It writes:

| File | What it holds |
|---|---|
| `bin/win10/BugSplat64.dll`, `echoloader.json` | EchoLoader 2, checked against its pinned SHA-256, and where it finds the plugins (`plugins-active`) |
| `bin/win10/plugins-active/` | the plugins the next start loads, with their settings files: synced from `plugins/` before every start |
| `bin/win10/echoloader.local.json` | the plugins' arguments. One without the launcher's mark is the player's and stays |
| `bin/win10/plugins/<file>.dll` | only the plugins it installed from the catalogue (or, before 0.14, added from disk) |
| `bin/win10/asset_patches/manifest.local.json` | every asset patch, or one of them, on or off |
| `_local/launcher-mods.json` | the choices: mods on (`enabled`), **Local plugins** (`local_plugins`), a plugin on or off and its arguments (`overrides`), the plugins it added (`add`, each with its `sha256`) |
| `_local/launcher-shipped.json` | the plugins the last community update placed in `plugins/`, by their checksums |
| `_local/launcher-left-out.json` | what the last start left out, and why |
| `_local/config.json` | only while a start plays on another server ([below](#a-packs-own-server)) |

Every DLL in `plugins/` is listed (on unless turned off). An entry the launcher adds carries
`{"catalog_id": "…", "version": "…"}` for a catalogue mod, `{"local": true}` for a DLL from
disk. That is what makes it removable: **Remove** deletes only such files, never one the update
ships. Before every start the launcher checks an added plugin against its `sha256` and leaves it
out when the file changed.

**Verified plugins only.** A plugin is verified when it comes from the mods catalogue, when its
file is one the catalogue names (the community update's), or when it is EchoXR Hands' (the
launcher's own copy, put in before every start). A plugin the update ships is checked by its
checksum too: a file that is neither what the update placed nor the catalogue's version is left
out like a DLL from disk. Anything else is listed as not loaded until **Local plugins** is
ticked for that version. Writing a plugin and loading it:
[docs/plugins/local-plugins.md](../plugins/local-plugins.md).

**Required plugins.** The catalogue marks plugins the game needs (`"required": true`). They are
installed before a start when they are missing, can't be turned off, and load with mods off too.
Inside NvrAssetPatches the update's `asset_patches/manifest.json` marks patches `required` (the
`netgun_*` ones): the plugin loads them whatever `manifest.local.json` says, and the page shows
them locked.

**Arguments.** A plugin's defaults are the catalogue's `args` for its file, unless you changed
them. A plugin with a description (the catalogue's `settings`, or `<Stem>.plugin.json` beside
it) shows its settings in a sheet instead, see [../plugins/settings.md](../plugins/settings.md).
The Options editor resets one argument (or takes out one that isn't a default) and has "Reset to
default" for all of them. The launcher keeps the last catalogue it fetched (`mods.json` in its
data folder) to use offline before a start.

Mods are for the live build only: event builds load EchoRelay's patch with the same EchoLoader 2.

**A test channel.** To try a community update before it goes live, point the launcher at another
manifest: `"update_manifest": "https://release.echovr.de/updates-test/update.manifest"` in
`launcher.json` (in the launcher's data folder), or the environment variable
`ECHOVR_UPDATE_MANIFEST` with the same URL, which comes first. Only
`https://release.echovr.de/updates-*/update.manifest` or the same on files.echovr.de is taken,
and never an `updates-nevr` one; anything else is ignored and logged. Update, Check for updates
and Verify then use it for the live PC version, and Settings says so, with **Back to the live
channel** for the `launcher.json` one. Back on the live channel, the next update or Verify puts
the live files back.

## Coming from nEVR

The first start of launcher 0.14 takes nEVR out of every installed version, once
(`mods::purge_nevr`):

- its files go: the host in `BugSplat64.dll`, `nevr-runtime.dll` and its copies, its sign-in, and
  what the launcher had put into `%LOCALAPPDATA%\nevr\echovr`;
- mods and choices kept in the launcher's `nevr/<id>/` folder come back into the version;
- its `config.yaml` is kept as `config.nevr.yaml`, since what is written there is the player's;
- a `_local/config.json` nEVR had set aside is put back;
- a kept update that would bring nEVR back is dropped.

An update never installs nEVR's files, whatever its manifest lists.

## Linux

Proton loads `BugSplat64.dll` and `hid.dll` from the game's folder. For Flat the launcher also
puts EchoRelay's patch into `plugins-active/`: only it knows `-windowed` (no headset, in a
window), and the game refuses `-noovr` alone. That is the same on Windows.

"Upload logs" sends each plugin's newest logs from its folder in `plugin_logs`, EchoLoader 2's
among them.

## The mods catalogue

The launcher reads `https://release.echovr.de/launcher/mods.json` (this folder has the
current draft, which is also built in for when it can't be fetched). To test a mod before
it's in there, see [dev folders](dev-folders.md).

```json
{ "schema": 1,
  "mods": [
    { "id": "combat-stats", "name": "Combat Stats", "summary": "One line on what it does.",
      "author": "…", "version": "0.3.1", "file": "CombatStats.dll",
      "url": "mods/CombatStats-0.3.1.dll", "sha256": "…", "size": 412000,
      "api": 5, "capabilities": ["observes-only"], "args": { "key": "value" },
      "settings": { "fields": [ … ] },
      "homepage": "https://github.com/…", "shipped": false } ] }
```

- `id`: lowercase letters, digits, `.`, `-`, `_` (max 64).
- `file`: the plugin's file name in `plugins/`: letters, digits, `.`, `-`, `_`, ending
  in `.dll`; never `BugSplat64.dll`.
- `url`: relative to the download mirrors (`release.echovr.de` / `evr.echo.taxi`), or an
  absolute `https://` URL on one of them or `release.echovr.de`. Required, with `sha256`, unless `shipped`.
- `sha256`: the file's checksum. The launcher checks the download against it and notes it
  in `launcher-mods.json`, so a file changed later is left out.
- `shipped`: the community update brings it; the page lists it under Installed mods when it is
  there, never downloads it, and never offers it under More mods.
- `required`: the game needs it: always on, also with mods off, and never offered under
  More mods.
- `version`: shown, and compared with the installed one: a different version puts UPDATE
  on its row under Installed mods.
- `api`, `capabilities` (`observes-only`, `cosmetic`, `alters-gameplay`, `alters-rules`,
  `network`, `hooks-engine`), `args` (its default arguments), `homepage`, `author`,
  `summary`, `size`: optional, shown on the page.
- `settings`: optional, what can be set and how: the `settings` object of a plugin
  description ([../plugins/settings.md](../plugins/settings.md)). It comes before a
  `<Stem>.plugin.json` beside the DLL. The plugin's row then has **Settings** instead of
  **Options**.

An entry that breaks a rule is left out; the rest of the list is still used.

### Third-party mods: catalogue.json

Mods from other developers (submitted at
[EchoTools/echo-mods](https://github.com/EchoTools/echo-mods), made from
[EchoTools/echo-mod-template-repo](https://github.com/EchoTools/echo-mod-template-repo)) are
published by the server's mirror into `launcher/catalogue.json`, which only launchers since
0.13 read: `mods.json` stays the launcher's own mods, so launchers before 0.13 never see a
third-party mod. `catalogue.json` has every version of each mod, newest first, with these
fields beside a `mods.json` entry's (and the mod's `publisher`, its GitHub account):

| Field | Meaning |
|---|---|
| `prerelease` | A semver prerelease (`1.3.0-beta.1`) |
| `requires` | `{"mods": [{"id": "…", "version": ">=1.0.0"}]}`. A `nevr` range from before 0.14 is ignored |
| `conflicts` | Mod ids that can't be on beside it |
| `blocked` | `{"action", "note", "alert"}`: never offered |

- They're tagged **Community** (More mods says who published them), and the first **Get** of
  one says once what that is (`community_mods_ok` in `launcher.json`).
- The launcher offers each mod's newest version no block covers (here or in
  `rollback.json`). A prerelease only for the mods the player turned **Prereleases** on for
  (the mod's **More** menu), never for all at once; a mod that has only prereleases is offered
  as one, and getting it turns its prereleases on. Under an installed prerelease with
  prereleases off, the row offers **Switch to stable**. Only newer versions (semver) count as
  updates.
- Without `catalogue.json` (nothing published that way yet, or offline with none kept) there
  are no third-party mods to get; installed ones keep loading. A catalogue entry never
  replaces the launcher's own mods (shipped or required ones, or their files) and is never
  shipped or required itself.
- **Unlisted** mods aren't in it: More mods → **Add by id** looks one up
  (`launcher/unlisted/<id>.json`, else a **private** one behind the EchoVRCE sign-in,
  `launcher/gated/private/<id>.json`, for the accounts its maker allowed), checks it has
  something to offer, and lists it (`unlisted_mods` in `launcher.json`).
- **More** on a mod: Prereleases, Source (when the catalogue and dev folders both have it),
  Report this mod (the logs go to the moderators with the mod and a note; needs the EchoVRCE
  sign-in), Homepage.
- Install notes where a mod came from and what its version needs. **Get** offers to install
  the mods it needs too, and refuses one that can't run beside a mod that's on. **Update** goes through the same checks;
  the update check and Play's update button leave a version that needs the player's OK (a
  block, a mod it needs or conflicts with) to the Mods page.
- Before a start a mod stays out when it is blocked, waits for a mod it needs (missing, off,
  out itself, or another version: a prerelease of it counts), or declares a conflict with one
  that's on (only the mod that declares it). What's left out leaves out what needs it, until
  nothing more drops. Its row says why (a chip, its reason on hover;
  `_local/launcher-left-out.json`), as it does for a file changed since it was installed
  (**Reinstall**). Nothing is uninstalled for it, and a mod is never turned off because
  metadata appeared. A blocked content pack serves nothing at all.
- Going back (a block, or **Go back**) takes only sound entries from the history: checked like
  a catalogue's, never a blocked version, never a prerelease of a mod whose prereleases are
  off.
- A mod installed from the catalogue that it doesn't list any more keeps loading, tagged **No
  longer available** (a frozen mod, or one from a removed dev code).
- When Echo VR closes within a minute and a half twice since mods changed, the launcher asks
  whether to start without them (`runs` in `launcher-mods.json`); nothing is turned off
  without that click.

### A release in release-signer's shape

Signing is optional. An entry with a loose DLL (`url`, `sha256`) stays as valid as ever. A
release in release-signer's shape is one way to ship a mod, not a requirement.

A mod whose plugin is signed ships as a release of three files
([release-signer's `docs/plugin-release.md`](https://github.com/thesprockee/release-signer/blob/teth/plugin-release-spec/docs/plugin-release.md),
section 4): `<id>-v<version>-windows.zip` (the DLL, `LICENSE`, `NOTICE` and, with settings,
`<Stem>.plugin.json`, flat, and a `SHA256SUMS` over them), `echo-mod.json` and `SHA256SUMS`
(a line for the zip, one for the manifest). Its entry has a `release` object in place of
`url` and `sha256`; it is the version object of the mod's echo-mods entry (`tag`, `assets`,
`signer`) and a `base`:

```json
{ "id": "foo", "name": "Foo", "version": "1.2.0", "file": "Foo.dll",
  "release": {
    "base": "https://github.com/EchoTools/foo/releases/download/v1.2.0", "tag": "v1.2.0",
    "assets": { "package":  { "name": "foo-v1.2.0-windows.zip", "sha256": "…", "size": 44100 },
                "manifest": { "name": "echo-mod.json", "sha256": "…", "size": 611 },
                "sums":     { "name": "SHA256SUMS", "sha256": "…", "size": 182 } },
    "signer": { "status": "signed", "record": "https://…", "signed_at": "2026-10-27T09:30:00Z",
                "package": { "sha256": "…", "size": 44100 }, "sums": { "sha256": "…", "size": 182 } } } }
```

- `base`: where the three files are: relative to the download mirrors, `https` on a trusted
  host, or the EchoTools fork's GitHub release of `tag` (`https://github.com/EchoTools/<repo>/releases/download/<tag>`).
- The names are the spec's (`<id>-v<version>-windows.zip`, `echo-mod.json`, `SHA256SUMS`) and
  `tag` is `v<version>`; an entry that differs is left out.
- What each file must hash to: `assets.*.sha256` (what the release workflow attested), except
  that with `signer.status` `signed` (or `revoked`) the zip and the sums are `signer.package`
  and `signer.sums`: signing replaces the DLL and regenerates both sums files. The manifest
  passes through signing untouched.
- Install downloads the three files and checks, before anything is put into `plugins/`: each
  against the pin above; the zip and the manifest against the release's `SHA256SUMS`;
  `echo-mod.json`'s `id`, `version`, `file` and `package` against the entry; the zip's entries
  (exactly the DLL, `LICENSE`, `NOTICE`, `<Stem>.plugin.json` and `SHA256SUMS`; flat; none over
  16 MiB) against the zip's own `SHA256SUMS`. Then the DLL (and its settings file) go into
  `plugins/` and the DLL is noted with its checksum, as for a loose DLL. A mismatch stops
  the install with nothing changed.
- `signer.status` (`unsigned`, `pending`, `approved`, `signed`, `revoked`) is the listing's
  record of the release in signing. A `revoked` release isn't installed, nor one with a
  status this launcher doesn't know. The Mods page names only `signed` and `revoked`:
  More mods' info line says Signed or Signature revoked (nothing for the others), and an
  installed mod gets a chip only for `signed` (green) or `revoked` (amber), and only when
  the launcher installed that very copy from the release (`"release": true` in its
  `launcher` note in `launcher-mods.json`), never for a loose DLL of the same version.
- Blocks (`rollback.json`): by id and version as for any mod. A block by `sha` alone
  matches a release entry by its zip, as attested (`assets.package.sha256`) or as signed
  (`signer.package.sha256`); an installed copy is checked at every start by the checksum
  of its DLL as placed. Files on GitHub can't be withdrawn by release.echovr.de, so a
  block of such a release names its versions.
- An entry with a `release` and a `url` uses the release; the loose DLL (`url`, `sha256`)
  stays for entries without one, and for launchers that predate it. A version in
  `catalogue.json` is such an entry too, so it may carry a `release` the same way.
- Where to publish one: `catalogue.json` (0.13+). Launchers before 0.13.0-alpha.4 don't read
  `release` and leave an entry without `url` out; a first-party entry in the live
  `mods.json` keeps its `url` and `sha256` beside a `release`, so older launchers still get
  the loose DLL. Community mods in `catalogue.json` come only this way: each version's three
  files at `launcher/mods/<id>/<tag>/` on the mirrors, signed or not.

### Content packs

A mod that brings game data as well as plugins (EchoCombat: new gear, scripts, larger
tables) is a **pack**: one zip, and a `pack` object in place of `file`, `url` and
`sha256`:

```json
{ "id": "echocombat", "name": "EchoCombat", "version": "1.0.0", "summary": "…",
  "author": "…", "capabilities": ["alters-gameplay", "network", "hooks-engine"],
  "pack": { "url": "packs/EchoCombat-1.0.0.zip", "sha256": "…", "size": 13784020,
            "content": "echocombat",
            "plugins": ["DroneFix.dll", "PowerBoost.dll", "VeilNet.dll"] } }
```

- The zip holds `plugins/` (the listed plugins and their settings files: `.ini`, `.cfg`,
  `.txt`, `.json`) and `content/<content>/` (its content pack: the manifests, the
  packages they add, script DLLs and `content.json`). Files at its top (a README) are left
  out; anything else refuses the pack.
- Install puts the plugins and settings files into `plugins/` and the content pack into
  `bin/win10/content/<content>/`, each plugin noted with its checksum, all on. Before that
  it installs the catalogue's `NvrContentOverlay.dll` when the version doesn't have it.
- The page treats the pack as one mod: its plugins' rows say "part of <name>", and on, off
  or Remove on any of them is the pack's. Remove takes its plugins, settings files and
  content pack out (the overlay plugin stays).
- A start loads the overlay, with the argument `active` set to `<content>`, and the pack's
  plugins only when everything is in place: the pack on, mods on, its files there. Otherwise
  none of it: a pack's plugins without its game data would run on stock data.
- The overlay serves the pack only on stock game files (it checks the manifests' sha256).
  When an older installer changed them (a `.bak` beside a manifest, `.dll.orig` scripts), the
  Mods page says so: Install, then the version, checks and repairs them.
- `pack` entries are never `shipped` or `required`. A different `version` in the
  catalogue puts UPDATE on the pack's plugins, which reinstalls the pack.
- One pack is served at a time (the first one on).

#### A pack's own server

A pack that changes gameplay works only in matches whose game server runs it too
(EchoCombat's OVERCHARGE is decided there, VeilNet relays through it), so it plays on
servers of its own. Settings → Launch options has a **<Pack> server** row for every pack
installed in a live version; **Server…** sets (`pack_servers` in `launcher.json`, by the
pack's `id`):

| | |
|---|---|
| Address | what the server's host gives out: `host[:port]` (Nakama's 7350 when left out) or a `ws://` / `wss://` address. Empty: EchoVRCE |
| Server key | the server's socket key, unless the address carries it (`token=`) |
| Discord ID, password | your account there |

While that pack is the one served, every start writes `_local/config.json` with that server for
each of the game's services, and your account there in the login address (`discordid`, `auth`).
The file carries the launcher's mark (`x-echovr-launcher`). A `config.json` of your own waits as
`config.json.before-custom` meanwhile and is back for the next start on EchoVRCE. The password is
in plain text there, as the game reads it: don't reuse a real one. Play's line says where a start
goes ("EchoCombat on host:7350"). A launcher plugin can set such a server for every start of the
live build, not only with a pack ([../plugins/pages.md](../plugins/pages.md#the-games-server)); a
pack that is on with a server of its own keeps that one.

The page's **Installed mods** card lists only what is installed. **More mods** offers
the catalogue's entries that are neither required nor shipped and aren't in `plugins/`
(GET; "Coming soon" without a `url`), plus the VR parts not in use: EchoXR Hands, and on
Windows EchoXR while SteamVR plays through Revive. Remove on a row puts it back there.
