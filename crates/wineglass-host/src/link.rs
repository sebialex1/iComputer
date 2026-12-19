//! Real host network-link detection for the shell status bar.
//!
//! Reports the primary connected interface kind (Wi-Fi, Ethernet, …) from
//! the host OS — never a hardcoded icon. Linux reads sysfs
//! (`/sys/class/net/*`); Windows parses `ipconfig` output (adapter headers
//! carry their kind). Other platforms report no links (unknown).

use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkKind {
    Wifi,
    Ethernet,
    Loopback,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkInfo {
    pub kind: LinkKind,
    pub interface: String,
    pub is_up: bool,
    pub is_connected: bool,
}

impl LinkInfo {
    pub fn label(&self) -> &'static str {
        match self.kind {
            LinkKind::Wifi => "Wi-Fi",
            LinkKind::Ethernet => "Ethernet",
            LinkKind::Loopback => "Loopback",
            LinkKind::Other => "Network",
        }
    }
    /// Short human-readable state, e.g. `Ethernet (enp2s0, connected)`.
    pub fn describe(&self) -> String {
        let state = if self.is_connected {
            "connected"
        } else if self.is_up {
            "up"
        } else {
            "down"
        };
        format!("{} ({}, {state})", self.label(), self.interface)
    }
    fn priority(&self) -> (u8, u8) {
        let kind_rank = match self.kind {
            LinkKind::Wifi => 0,
            LinkKind::Ethernet => 1,
            LinkKind::Other => 2,
            LinkKind::Loopback => 3,
        };
        let state_rank = if self.is_connected {
            0
        } else if self.is_up {
            1
        } else {
            2
        };
        (state_rank, kind_rank)
    }
}

/// Enumerate host network interfaces (best effort; empty if unknown).
pub fn list_links() -> Vec<LinkInfo> {
    read_links_os()
}

/// The interface iOS would surface in the status bar: connected Wi-Fi or
/// Ethernet first, then anything up, loopback only as a last resort.
pub fn primary_link() -> Option<LinkInfo> {
    let mut links = list_links();
    links.sort_by_key(|l| l.priority());
    links.into_iter().next()
}

#[cfg(target_os = "linux")]
fn read_links_os() -> Vec<LinkInfo> {
    let wireless = std::fs::read_to_string("/proc/net/wireless")
        .map(|t| parse_proc_wireless(&t))
        .unwrap_or_default();
    read_linux_links(Path::new("/sys/class/net"), &wireless)
}

#[cfg(any(target_os = "linux", test))]
pub fn read_linux_links(root: &Path, wireless_names: &[String]) -> Vec<LinkInfo> {
    let Ok(entries) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut links = Vec::new();
    for entry in entries.flatten() {
        let dir = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        let ty = std::fs::read_to_string(dir.join("type")).unwrap_or_default();
        let ty = ty.trim();
        let oper = std::fs::read_to_string(dir.join("operstate")).unwrap_or_default();
        let oper = oper.trim();
        let carrier = std::fs::read_to_string(dir.join("carrier"))
            .ok()
            .map(|s| s.trim().to_string());
        let is_wifi = dir.join("wireless").exists() || wireless_names.iter().any(|w| w == &name);
        let kind = if ty == "772" {
            LinkKind::Loopback
        } else if is_wifi {
            LinkKind::Wifi
        } else if ty == "1" {
            LinkKind::Ethernet
        } else {
            LinkKind::Other
        };
        let is_up = oper == "up";
        let is_connected = is_up && carrier.as_deref() != Some("0");
        links.push(LinkInfo {
            kind,
            interface: name,
            is_up,
            is_connected,
        });
    }
    links.sort_by(|a, b| a.interface.cmp(&b.interface));
    links
}

/// Parse interface names from `/proc/net/wireless` contents.
pub fn parse_proc_wireless(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("Inter-") || trimmed.starts_with("face") {
            continue;
        }
        let name = trimmed
            .split_whitespace()
            .next()
            .unwrap_or("")
            .trim_end_matches(':');
        if !name.is_empty() && name != "face" {
            out.push(name.to_string());
        }
    }
    out
}

#[cfg(windows)]
fn read_links_os() -> Vec<LinkInfo> {
    use std::os::windows::process::CommandExt;

    // This private status-bar probe is a console program, even when launched
    // by the GUI subsystem. Capture its output without opening a console.
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    match std::process::Command::new("ipconfig")
        .creation_flags(CREATE_NO_WINDOW)
        .output()
    {
        Ok(out) if out.status.success() => {
            parse_windows_ipconfig(&String::from_utf8_lossy(&out.stdout))
        }
        _ => Vec::new(),
    }
}

/// Parse `ipconfig` output into links. Adapter headers look like
/// `Wireless LAN adapter Wi-Fi:` / `Ethernet adapter Ethernet:` and a
/// disconnected adapter carries a `Media disconnected` line.
pub fn parse_windows_ipconfig(text: &str) -> Vec<LinkInfo> {
    #[derive(Default)]
    struct Section {
        header: String,
        disconnected: bool,
    }
    let mut sections: Vec<Section> = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.ends_with(':') && trimmed.to_ascii_lowercase().contains("adapter") {
            sections.push(Section {
                header: trimmed.to_string(),
                ..Default::default()
            });
        } else if let Some(last) = sections.last_mut() {
            if trimmed.to_ascii_lowercase().contains("media disconnected") {
                last.disconnected = true;
            }
        }
    }
    sections
        .iter()
        .map(|s| {
            let lower = s.header.to_ascii_lowercase();
            let kind = if lower.contains("wireless")
                || lower.contains("wi-fi")
                || lower.contains("wlan")
            {
                LinkKind::Wifi
            } else if lower.contains("ethernet") {
                LinkKind::Ethernet
            } else {
                LinkKind::Other
            };
            let interface = s
                .header
                .rfind("adapter")
                .map(|i| {
                    s.header[i + "adapter".len()..]
                        .trim()
                        .trim_end_matches(':')
                        .trim()
                        .to_string()
                })
                .unwrap_or_else(|| s.header.trim_end_matches(':').to_string());
            LinkInfo {
                kind,
                interface,
                is_up: !s.disconnected,
                is_connected: !s.disconnected,
            }
        })
        .collect()
}

#[cfg(not(any(target_os = "linux", windows)))]
fn read_links_os() -> Vec<LinkInfo> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn write_iface(root: &Path, name: &str, ty: &str, oper: &str, carrier: &str, wireless: bool) {
        let d = root.join(name);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("type"), format!("{ty}\n")).unwrap();
        std::fs::write(d.join("operstate"), format!("{oper}\n")).unwrap();
        std::fs::write(d.join("carrier"), format!("{carrier}\n")).unwrap();
        if wireless {
            std::fs::create_dir_all(d.join("wireless")).unwrap();
        }
    }

    #[test]
    fn linux_links_ethernet_wifi_and_primary_choice() {
        let base: PathBuf =
            std::env::temp_dir().join(format!("wg_link_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        write_iface(&base, "lo", "772", "unknown", "1", false);
        write_iface(&base, "enp2s0", "1", "up", "1", false);
        write_iface(&base, "wlp3s0", "1", "down", "0", true);
        write_iface(&base, "zt0", "1", "unknown", "1", false);

        let links = read_linux_links(&base, &[]);
        assert_eq!(links.len(), 4);
        let eth = links.iter().find(|l| l.interface == "enp2s0").unwrap();
        assert_eq!(eth.kind, LinkKind::Ethernet);
        assert!(eth.is_connected);
        let wifi = links.iter().find(|l| l.interface == "wlp3s0").unwrap();
        assert_eq!(wifi.kind, LinkKind::Wifi);
        assert!(!wifi.is_connected);

        let mut sorted = links.clone();
        sorted.sort_by_key(|l| l.priority());
        assert_eq!(
            sorted[0].interface, "enp2s0",
            "connected ethernet beats down wifi"
        );

        // Now wifi connects -> wifi becomes primary.
        write_iface(&base, "wlp3s0", "1", "up", "1", true);
        let links = read_linux_links(&base, &[]);
        let mut sorted = links;
        sorted.sort_by_key(|l| l.priority());
        assert_eq!(sorted[0].interface, "wlp3s0");
        assert_eq!(sorted[0].describe(), "Wi-Fi (wlp3s0, connected)");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn proc_wireless_parsing() {
        let text = "Inter-| sta-tus | link level noise |  nwid  crypt   frag  retry   misc | beacon | 22\n wlp3s0: 0000   70.  -40.   0      0      0      0        0        0        0\n";
        assert_eq!(parse_proc_wireless(text), vec!["wlp3s0".to_string()]);
    }

    #[test]
    fn windows_ipconfig_parsing() {
        let text = "\
Windows IP Configuration\r\n\
\r\n\
Ethernet adapter Ethernet 2:\r\n\
   Media disconnected\r\n\
\r\n\
Wireless LAN adapter Wi-Fi:\r\n\
   IPv4 Address. . . . . . . . . . . : 192.168.1.5\r\n";
        let links = parse_windows_ipconfig(text);
        assert_eq!(links.len(), 2);
        assert_eq!(links[0].kind, LinkKind::Ethernet);
        assert!(!links[0].is_connected);
        assert_eq!(links[1].kind, LinkKind::Wifi);
        assert_eq!(links[1].interface, "Wi-Fi");
        assert!(links[1].is_connected);
    }
}
