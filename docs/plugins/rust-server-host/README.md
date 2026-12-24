# Rust Server Host

Host standalone Echo VR game servers powered by [Echo-RS](https://github.com/echo-vrce/Echo-RS) directly inside the Echo VR Launcher.

## Features

- **Automatic Echo-RS downloads & updates:** Fetches the latest `echo-rust-server` release for your platform from `https://github.com/echo-vrce/Echo-RS` and supports graceful drain updates while matches finish.
- **Servers tab:** Start, gracefully drain, or stop servers; inspect live matches, scores, players, pings, and copyable Lobby IDs; adjust server count (1–128) and switch between **120 Hz** and **180 Hz** via radio buttons live.
- **Games tab:** Filter hosted modes and maps, configure EchoCombat (VeilNet), event-driven player updates, 8v8 support, verbose logging, and **Log** or **Enforce** cheat checks (balance settings are intentionally not exposed to hosts).
- **Console tab:** Live redacted Echo-RS console with search filter, follow toggle, copy, and log folder access.
- **Settings tab:** EchoVRCE sign-in (the launcher's account, a code to approve on echovrce.com, or your Discord ID and EchoVRCE password), pasted `config.json`, or Standalone LAN (`builtin`) mode; guild & region selection; UPnP or playit.gg tunnels; `.butter` match replays & Replay Bot linking; autostart at login; and desktop / Discord webhook alerts.
- **Doctor tab:** Checks the Echo-RS binary, backend connection, UDP port availability, public IP / network / playit.gg configuration, and Windows Firewall rules with one-click fixes.
