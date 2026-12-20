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
    HostAddresses {
        tailscale: detect_tailscale_ipv4(),
        lan: detect_lan_ipv4(),
    }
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

/// Only used for a public invitation. LAN and overlay addresses have their own buttons.
pub fn public_v4(text: &str) -> Option<Ipv4Addr> {
    let ip = text.trim().parse::<Ipv4Addr>().ok()?;
    let [a, b, _, _] = ip.octets();
    if ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_documentation()
        || a == 0
        || a >= 224
        || (a == 100 && (64..=127).contains(&b))
        || (a == 198 && (18..=19).contains(&b))
        || (a == 192 && b == 0 && ip.octets()[2] == 0)
    {
        return None;
    }
    Some(ip)
}

/// Explicit opt-in only. This reports the egress IP, never port reachability.
pub fn lookup_public_ip() -> Option<Ipv4Addr> {
    let mut cmd = Command::new(if cfg!(windows) { "curl.exe" } else { "curl" });
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let out = cmd
        .args([
            "-q",
            "-4",
            "-fsS",
            "--max-time",
            "6",
            "--max-filesize",
            "64",
            "https://api.ipify.org",
        ])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    public_v4(std::str::from_utf8(&out.stdout).ok()?)
}

#[cfg(test)]
mod internet_tests {
    use super::*;
    #[test]
    fn public_invites_exclude_local_overlay_and_garbage() {
        for s in [
            "100.64.0.1",
            "100.127.255.255",
            "192.168.3.2",
            "10.0.0.1",
            "172.16.0.2",
            "127.0.0.1",
            "169.254.1.1",
            "0.0.0.0",
            "255.255.255.255",
            "224.0.0.1",
            "198.18.1.2",
            "203.0.113.1",
            "8.8.8.8:123",
            "8.8.8.8\nsecret",
        ] {
            assert_eq!(public_v4(s), None, "{s}");
        }
        assert_eq!(public_v4(" 8.8.8.8\n"), Some(Ipv4Addr::new(8, 8, 8, 8)));
    }
}
