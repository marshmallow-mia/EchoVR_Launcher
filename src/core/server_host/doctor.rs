//! Server Host Doctor: checks what Echo-RS needs on this PC and offers one-click fixes
//! (downloading Echo-RS, opening account/connection setup, or opening UDP ports in Windows
//! Firewall).

use std::net::UdpSocket;

use serde::Serialize;

use super::{
    account_on_file, guilds_on_file, parse_tunnels, server_binary, updater, BackendState, Config,
    SignIn,
};

/// The Windows Firewall rule name used by `core::elevation::allow_server_ports`.
pub const FIREWALL_RULE: &str = "Echo VR servers (Echo VR Launcher)";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    Good,
    Warn,
    Bad,
}

/// One-click fix action for a Doctor check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", content = "ports", rename_all = "snake_case")]
pub enum Fix {
    None,
    /// Download and install `echo-rust-server` from GitHub releases.
    DownloadServer,
    /// Jump to Connection / Account setup.
    SignIn,
    /// Windows: open these UDP ports in Windows Firewall via the admin helper.
    #[cfg_attr(not(windows), allow(dead_code))]
    Firewall(Vec<u16>),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Check {
    pub name: &'static str,
    pub level: Level,
    pub text: String,
    pub fix: Fix,
}

fn check(name: &'static str, level: Level, text: impl Into<String>, fix: Fix) -> Check {
    Check {
        name,
        level,
        text: text.into(),
        fix,
    }
}

/// Runs every Doctor check (may contact an IP lookup service; run on a background thread).
pub fn run(cfg: &Config, running: bool) -> Vec<Check> {
    #[cfg_attr(not(windows), allow(unused_mut))]
    let mut out = vec![
        binary_check(),
        connection_check(cfg),
        ports_check(cfg, running),
        network_check(cfg),
    ];
    #[cfg(windows)]
    if !cfg.use_playit {
        out.push(firewall_check(cfg));
    }
    out
}

fn binary_check() -> Check {
    match server_binary() {
        Some(path) => {
            let tag = updater::installed_tag()
                .map(|t| format!(" ({t})"))
                .unwrap_or_default();
            check(
                "Echo-RS",
                Level::Good,
                format!("echo-rust-server{tag} is installed at {}.", path.display()),
                Fix::None,
            )
        }
        None => check(
            "Echo-RS",
            Level::Bad,
            "echo-rust-server isn't downloaded yet.",
            Fix::DownloadServer,
        ),
    }
}

fn connection_check(cfg: &Config) -> Check {
    match cfg.sign_in {
        SignIn::Discord => match account_on_file() {
            Some(acc) => {
                let who = if acc.username.is_empty() {
                    acc.discord_id.clone()
                } else {
                    acc.username.clone()
                };
                let host_count = guilds_on_file()
                    .map(|g| g.iter().filter(|x| x.host).count())
                    .unwrap_or(0);
                let extra = if host_count > 0 {
                    format!(" Host role in {host_count} guild(s).")
                } else {
                    String::new()
                };
                check(
                    "Connection",
                    Level::Good,
                    format!("Signed in to EchoVRCE as {who}.{extra}"),
                    Fix::None,
                )
            }
            None => check(
                "Connection",
                Level::Bad,
                "Not signed in to EchoVRCE. Sign in with Discord or use your launcher account.",
                Fix::SignIn,
            ),
        },
        SignIn::Config => match cfg.parse_backend(false) {
            BackendState::Ok(url) => check(
                "Connection",
                Level::Good,
                format!("Custom backend configured ({}).", super::redact(&url)),
                Fix::None,
            ),
            BackendState::Empty => check(
                "Connection",
                Level::Bad,
                "No backend config pasted yet.",
                Fix::SignIn,
            ),
            BackendState::Bad(e) => check("Connection", Level::Bad, e, Fix::SignIn),
        },
        SignIn::Builtin => check(
            "Connection",
            Level::Good,
            format!(
                "Standalone LAN server (bind {}, no external account required).",
                cfg.builtin_bind.trim()
            ),
            Fix::None,
        ),
    }
}

fn ports_check(cfg: &Config, running: bool) -> Check {
    if cfg.udp_last() > 65535 {
        return check(
            "UDP Ports",
            Level::Bad,
            format!(
                "UDP port range {}–{} runs past 65535.",
                cfg.udp_port,
                cfg.udp_last()
            ),
            Fix::None,
        );
    }
    let ports = cfg.udp_ports();
    if running {
        return check(
            "UDP Ports",
            Level::Good,
            format!(
                "Using UDP {}–{} ({} game server{}).",
                cfg.udp_port,
                cfg.udp_last(),
                ports.len(),
                if ports.len() == 1 { "" } else { "s" }
            ),
            Fix::None,
        );
    }
    let taken: Vec<String> = ports
        .iter()
        .copied()
        .filter(|&p| UdpSocket::bind(("0.0.0.0", p)).is_err())
        .map(|p| p.to_string())
        .collect();
    if taken.is_empty() {
        check(
            "UDP Ports",
            Level::Good,
            format!(
                "UDP {}–{} are free on this PC.",
                cfg.udp_port,
                cfg.udp_last()
            ),
            Fix::None,
        )
    } else {
        check(
            "UDP Ports",
            Level::Bad,
            format!(
                "UDP port(s) already in use by another program: {}.",
                taken.join(", ")
            ),
            Fix::None,
        )
    }
}

fn network_check(cfg: &Config) -> Check {
    if cfg.use_playit {
        return match parse_tunnels(&cfg.playit_tunnels) {
            Ok(t) if t.is_empty() => check(
                "Network",
                Level::Bad,
                "playit.gg is enabled, but no tunnel addresses are entered.",
                Fix::None,
            ),
            Ok(t) => check(
                "Network",
                Level::Good,
                format!(
                    "playit.gg configured with {} tunnel address(es). Keep the playit agent running while hosting.",
                    t.len()
                ),
                Fix::None,
            ),
            Err(e) => check("Network", Level::Bad, format!("playit.gg: {e}"), Fix::None),
        };
    }
    if cfg.sign_in == SignIn::Builtin {
        return check(
            "Network",
            Level::Good,
            "Standalone LAN mode: players on your network connect directly to your LAN IP.",
            Fix::None,
        );
    }
    let ip = ["https://api.ipify.org", "https://ifconfig.me/ip"]
        .iter()
        .find_map(|u| crate::core::http::get_text(u).ok())
        .map(|t| t.trim().to_string())
        .filter(|t| t.parse::<std::net::IpAddr>().is_ok());
    let upnp = if cfg.upnp {
        "UPnP is enabled to open ports automatically; if your router ignores UPnP, forward"
    } else {
        "UPnP is off: forward"
    };
    match ip {
        Some(ip) => check(
            "Network",
            Level::Good,
            format!(
                "Public IP is {ip}. {upnp} UDP {}–{} to this PC.",
                cfg.udp_port,
                cfg.udp_last()
            ),
            Fix::None,
        ),
        None => check(
            "Network",
            Level::Warn,
            "Couldn't detect this PC's public IP address.",
            Fix::None,
        ),
    }
}

/// Pure: parses `LocalPort:` entries from `netsh advfirewall firewall show rule`.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn rule_ports(text: &str) -> Vec<u16> {
    text.lines()
        .filter_map(|l| l.trim().strip_prefix("LocalPort:"))
        .flat_map(|p| p.split(','))
        .filter_map(|p| p.trim().parse().ok())
        .collect()
}

#[cfg(windows)]
fn firewall_check(cfg: &Config) -> Check {
    let ports = cfg.udp_ports();
    if ports.is_empty() || cfg.udp_last() > 65535 {
        return check(
            "Firewall",
            Level::Warn,
            "Fix the UDP port range before checking Windows Firewall.",
            Fix::None,
        );
    }
    let out = crate::core::process::command("netsh")
        .args(["advfirewall", "firewall", "show", "rule"])
        .arg(format!("name={FIREWALL_RULE}"))
        .output();
    let have = out
        .map(|o| rule_ports(&String::from_utf8_lossy(&o.stdout)))
        .unwrap_or_default();
    let missing: Vec<u16> = ports
        .iter()
        .copied()
        .filter(|p| !have.contains(p))
        .collect();
    if missing.is_empty() {
        check(
            "Firewall",
            Level::Good,
            format!(
                "Windows Firewall allows UDP {}–{}.",
                cfg.udp_port,
                cfg.udp_last()
            ),
            Fix::None,
        )
    } else {
        let preview = if missing.len() > 6 {
            format!(
                "{} port(s) ({}–{})",
                missing.len(),
                cfg.udp_port,
                cfg.udp_last()
            )
        } else {
            missing
                .iter()
                .map(u16::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        };
        check(
            "Firewall",
            Level::Warn,
            format!("Windows Firewall may block port(s): {preview}."),
            Fix::Firewall(ports),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_firewall_rule_ports() {
        let text = "Rule Name:   Echo VR servers (Echo VR Launcher)\n----\nProtocol:  UDP\nLocalPort:   6792,6793\n";
        assert_eq!(rule_ports(text), vec![6792, 6793]);
        assert!(rule_ports("No rules match the specified criteria.").is_empty());
    }
}
