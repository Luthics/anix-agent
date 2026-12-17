//! Zero-dependency local IP interface discovery, kernel route outbound-IP detection, and
//! high-entropy invite token generation for `anix-agent hive invite` / `hive join`.

use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr, ToSocketAddrs, UdpSocket};

use uuid::Uuid;

/// Classification of a local IPv4 address used to sort invite candidates by usefulness.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum InterfaceKind {
    /// Tailscale / CGNAT overlay (`100.64.0.0/10`) — highest priority for cross-network P2P.
    Tailscale,
    /// Primary physical LAN (`192.168.0.0/16`, `10.0.0.0/8`, `172.16.0.0/12`).
    Lan,
    /// Publicly routable IPv4 (e.g. VPS or direct public interface).
    Public,
    /// Container / virtual bridge LAN (`docker0`, `br-*`, `veth*`, `bridge*`, `vmnet*`).
    VirtualLan,
}

impl InterfaceKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Tailscale => "tailscale",
            Self::Lan => "lan",
            Self::Public => "public",
            Self::VirtualLan => "virtual",
        }
    }
}

/// Discovered local IPv4 address with interface name and classification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalInterface {
    pub name: String,
    pub ip: Ipv4Addr,
    pub kind: InterfaceKind,
}

/// Generate a high-entropy, copy-friendly cluster invite token (`anix_<16 hex>`).
pub fn generate_invite_token() -> String {
    let raw = Uuid::new_v4().simple().to_string();
    format!("anix_{}", &raw[..16])
}

/// Classify an IPv4 address and interface name; returns `None` for loopback, unspecified,
/// link-local (`169.254.0.0/16`), multicast, or broadcast addresses.
pub fn classify_ipv4(ip: Ipv4Addr, iface_name: &str) -> Option<InterfaceKind> {
    if ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_link_local()
        || ip.is_multicast()
        || ip.is_broadcast()
        || ip.is_documentation()
    {
        return None;
    }
    let oct = ip.octets();
    // 198.18.0.0/15 (RFC 2544 benchmarking / local Clash/Surge/sing-box fake-IP TUN) is never peer-reachable.
    if oct[0] == 198 && (oct[1] == 18 || oct[1] == 19) {
        return None;
    }
    // 100.64.0.0/10 (RFC 6598 CGNAT — Tailscale standard IPv4 range)
    if oct[0] == 100 && (64..=127).contains(&oct[1]) {
        return Some(InterfaceKind::Tailscale);
    }
    let lower = iface_name.to_ascii_lowercase();
    let is_virtual = lower.starts_with("docker")
        || lower.starts_with("br-")
        || lower.starts_with("veth")
        || lower.starts_with("virbr")
        || lower.starts_with("vmnet")
        || lower.starts_with("vboxnet")
        || lower.starts_with("bridge")
        || lower.starts_with("podman")
        || lower.starts_with("cni")
        || lower.starts_with("anpi")
        || lower.starts_with("awdl")
        || lower.starts_with("llw");
    if ip.is_private() {
        return Some(if is_virtual {
            InterfaceKind::VirtualLan
        } else {
            InterfaceKind::Lan
        });
    }
    Some(InterfaceKind::Public)
}

/// Return `true` if `endpoint_or_host_port` (`anixh://host:port`, `http://host:port`, or bare
/// `host:port`) targets a publicly routable IP address or non-local domain name.
///
/// Private RFC1918 LAN (`10/8`, `172.16/12`, `192.168/16`), Tailscale/CGNAT (`100.64/10`),
/// loopback (`127/8`, `::1`, `localhost`), link-local (`169.254/16`, `fe80::/10`), ULA (`fc00::/7`),
/// and `*.local` hostnames return `false`.
pub fn is_public_endpoint(endpoint_or_host_port: &str) -> bool {
    let trimmed = endpoint_or_host_port.trim();
    if trimmed.is_empty()
        || trimmed.starts_with("local://")
        || trimmed.starts_with("anixr://")
        || trimmed.starts_with("anixr-reply://")
    {
        return false;
    }
    let after_scheme = trimmed
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(trimmed);
    let authority = after_scheme.split('/').next().unwrap_or("").trim();
    if authority.is_empty() {
        return false;
    }
    let host = if let Some(rest) = authority.strip_prefix('[') {
        rest.split(']').next().unwrap_or("")
    } else {
        authority.split(':').next().unwrap_or("")
    };
    let host = host.trim();
    if host.is_empty() {
        return false;
    }
    if let Ok(ip) = host.parse::<IpAddr>() {
        return match ip {
            IpAddr::V4(v4) => classify_ipv4(v4, "") == Some(InterfaceKind::Public),
            IpAddr::V6(v6) => {
                let seg0 = v6.segments()[0];
                let is_ula = (seg0 & 0xfe00) == 0xfc00;
                let is_link_local = (seg0 & 0xffc0) == 0xfe80;
                !v6.is_loopback()
                    && !v6.is_unspecified()
                    && !v6.is_multicast()
                    && !is_ula
                    && !is_link_local
            }
        };
    }
    let lower = host.to_ascii_lowercase();
    lower != "localhost" && !lower.ends_with(".local") && !lower.ends_with(".internal")
}

/// Query the OS kernel routing table (zero packets sent on the wire) to discover which local
/// IPv4 address this machine uses to reach `target_host_port` (e.g. `100.64.0.1:19001`).
pub fn detect_outbound_ipv4_for(target_host_port: &str) -> Option<Ipv4Addr> {
    let target_addr = target_host_port
        .to_socket_addrs()
        .ok()?
        .find(|a| a.is_ipv4())?;
    let sock = UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect(target_addr).ok()?;
    match sock.local_addr().ok()?.ip() {
        IpAddr::V4(ip) if !ip.is_unspecified() && !ip.is_link_local() => Some(ip),
        _ => None,
    }
}

/// Enumerate all active, non-loopback, non-link-local local IPv4 interfaces sorted by priority:
/// `Tailscale -> Lan -> Public -> VirtualLan`.
pub fn enumerate_local_ipv4() -> Vec<LocalInterface> {
    let mut found = platform_enumerate_ipv4();

    // Fallback/supplement via kernel route probes if platform enumeration missed primary IP.
    let mut seen_ips: BTreeSet<Ipv4Addr> = found.iter().map(|i| i.ip).collect();
    for (probe_target, fallback_name) in [
        ("100.100.100.100:53", "tailscale"),
        ("1.1.1.1:53", "default"),
    ] {
        if let Some(ip) = detect_outbound_ipv4_for(probe_target)
            && !ip.is_loopback()
            && !seen_ips.contains(&ip)
            && let Some(kind) = classify_ipv4(ip, fallback_name)
        {
            seen_ips.insert(ip);
            found.push(LocalInterface {
                name: fallback_name.to_string(),
                ip,
                kind,
            });
        }
    }

    found.sort_by(|a, b| {
        a.kind
            .cmp(&b.kind)
            .then_with(|| iface_name_rank(&a.name).cmp(&iface_name_rank(&b.name)))
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.ip.cmp(&b.ip))
    });
    found
}

fn iface_name_rank(name: &str) -> u8 {
    let n = name.to_ascii_lowercase();
    if n == "tailscale0" || n.starts_with("utun") {
        0
    } else if n == "en0" || n == "eth0" || n == "wlan0" {
        1
    } else if n.starts_with("en") || n.starts_with("eth") || n.starts_with("wl") {
        2
    } else {
        3
    }
}

#[cfg(unix)]
fn platform_enumerate_ipv4() -> Vec<LocalInterface> {
    use std::ffi::CStr;
    use std::ptr;

    let mut out = Vec::new();
    let mut seen_ips = BTreeSet::new();
    let mut ifap: *mut libc::ifaddrs = ptr::null_mut();
    // SAFETY: `getifaddrs` writes a valid linked list pointer into `ifap` on success (0).
    let rc = unsafe { libc::getifaddrs(&mut ifap) };
    if rc != 0 || ifap.is_null() {
        return out;
    }

    let mut cur = ifap;
    while !cur.is_null() {
        // SAFETY: `cur` is a non-null node in the list returned by `getifaddrs`.
        let ifa = unsafe { &*cur };
        let is_up = (ifa.ifa_flags as i32 & libc::IFF_UP) != 0;
        let is_loopback = (ifa.ifa_flags as i32 & libc::IFF_LOOPBACK) != 0;
        if is_up && !is_loopback && !ifa.ifa_addr.is_null() && !ifa.ifa_name.is_null() {
            // SAFETY: `ifa_addr` is non-null; `sa_family` is always readable.
            let family = unsafe { (*ifa.ifa_addr).sa_family as i32 };
            if family == libc::AF_INET {
                // SAFETY: `sa_family == AF_INET` guarantees `ifa_addr` points to `sockaddr_in`.
                let sin = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_in) };
                let ip = Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
                // SAFETY: `ifa_name` is a NUL-terminated C string from `getifaddrs`.
                let name = unsafe { CStr::from_ptr(ifa.ifa_name) }
                    .to_string_lossy()
                    .into_owned();
                if let Some(kind) = classify_ipv4(ip, &name)
                    && seen_ips.insert(ip)
                {
                    out.push(LocalInterface { name, ip, kind });
                }
            }
        }
        cur = ifa.ifa_next;
    }

    // SAFETY: `ifap` was returned by `getifaddrs` and must be freed exactly once.
    unsafe { libc::freeifaddrs(ifap) };
    out
}

#[cfg(not(unix))]
fn platform_enumerate_ipv4() -> Vec<LocalInterface> {
    // On Windows/other non-Unix targets, parse `ipconfig` IPv4 lines as a zero-dep fallback;
    // `enumerate_local_ipv4` also supplements via UDP route probes.
    let mut out = Vec::new();
    let mut seen_ips = BTreeSet::new();
    if let Ok(output) = std::process::Command::new("ipconfig").output()
        && output.status.success()
    {
        let text = workbench_proto::decode_process_output(&output.stdout);
        let mut current_iface = "net".to_string();
        for line in text.lines() {
            let trimmed = line.trim();
            if !line.starts_with(' ') && trimmed.ends_with(':') {
                current_iface = trimmed.trim_end_matches(':').to_string();
                continue;
            }
            if trimmed.contains("IPv4")
                && let Some((_, val)) = trimmed.split_once(':')
            {
                let ip_str = val.trim().trim_end_matches("(Preferred)").trim();
                if let Ok(ip) = ip_str.parse::<Ipv4Addr>()
                    && let Some(kind) = classify_ipv4(ip, &current_iface)
                    && seen_ips.insert(ip)
                {
                    out.push(LocalInterface {
                        name: current_iface.clone(),
                        ip,
                        kind,
                    });
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_tailscale_lan_virtual_and_public_ips() {
        assert_eq!(
            classify_ipv4(Ipv4Addr::new(100, 64, 0, 1), "utun4"),
            Some(InterfaceKind::Tailscale)
        );
        assert_eq!(
            classify_ipv4(Ipv4Addr::new(192, 168, 1, 20), "en0"),
            Some(InterfaceKind::Lan)
        );
        assert_eq!(
            classify_ipv4(Ipv4Addr::new(172, 17, 0, 1), "docker0"),
            Some(InterfaceKind::VirtualLan)
        );
        assert_eq!(
            classify_ipv4(Ipv4Addr::new(203, 0, 114, 5), "eth0"),
            Some(InterfaceKind::Public)
        );
        assert_eq!(classify_ipv4(Ipv4Addr::LOCALHOST, "lo0"), None);
        assert_eq!(classify_ipv4(Ipv4Addr::new(169, 254, 1, 1), "en0"), None);
        assert_eq!(classify_ipv4(Ipv4Addr::new(198, 18, 0, 1), "utun7"), None);
    }

    #[test]
    fn generates_prefixed_random_tokens() {
        let a = generate_invite_token();
        let b = generate_invite_token();
        assert!(a.starts_with("anix_"));
        assert_eq!(a.len(), 21);
        assert_ne!(a, b);
    }

    #[test]
    fn classifies_public_vs_private_endpoints() {
        assert!(is_public_endpoint("anixh://49.234.221.216:39778"));
        assert!(is_public_endpoint("http://49.234.221.216:39777"));
        assert!(is_public_endpoint("https://relay.example.com:39777"));
        assert!(!is_public_endpoint("anixh://100.64.0.4:19001"));
        assert!(!is_public_endpoint("192.168.50.213:19001"));
        assert!(!is_public_endpoint("10.0.0.5:19001"));
        assert!(!is_public_endpoint("http://127.0.0.1:39777"));
        assert!(!is_public_endpoint("http://localhost:39777"));
        assert!(!is_public_endpoint("local://mac"));
        assert!(!is_public_endpoint("anixr://luthics-yii"));
    }
}
