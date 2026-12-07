//! Non-blocking detection of the machine's Tailscale IPv4 and local LAN IPv4
//! addresses so hosts can copy `IP:port` in one click.

use std::net::{IpAddr, Ipv4Addr, UdpSocket};
use std::process::Command;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HostAddresses {
    pub tailscale: Option<String>,
    pub lan: Option<String>,
}

/// Probes Tailscale (`tailscale ip -4`) and the primary outbound LAN IPv4.
pub fn detect_addresses() -> HostAddresses {
    HostAddresses { tailscale: detect_tailscale_ipv4(), lan: detect_lan_ipv4() }
}

fn detect_tailscale_ipv4() -> Option<String> {
    let mut cmd = Command::new("tailscale");
    cmd.args(["ip", "-4"]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let out = cmd.output().ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    parse_ipv4_line(&text)
}

fn detect_lan_ipv4() -> Option<String> {
    let sock = UdpSocket::bind("0.0.0.0:0").ok()?;
    // UDP connect selects the default route interface without sending packets.
    sock.connect("8.8.8.8:80").ok()?;
    match sock.local_addr().ok()?.ip() {
        IpAddr::V4(ip) if !ip.is_loopback() && !ip.is_unspecified() => Some(ip.to_string()),
        _ => None,
    }
}

/// Extracts the first valid IPv4 address from command output.
pub fn parse_ipv4_line(text: &str) -> Option<String> {
    for line in text.lines() {
        let trimmed = line.trim();
        if let Ok(ip) = trimmed.parse::<Ipv4Addr>()
            && !ip.is_unspecified()
        {
            return Some(ip.to_string());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_first_valid_ipv4_line() {
        assert_eq!(parse_ipv4_line("100.77.12.34\n"), Some("100.77.12.34".into()));
        assert_eq!(parse_ipv4_line("\n  100.64.1.2 \r\nfd7a::1\n"), Some("100.64.1.2".into()));
        assert_eq!(parse_ipv4_line("not-an-ip\n0.0.0.0\n"), None);
    }
}
