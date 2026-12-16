use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use tokio::net::UdpSocket;

/// Drop candidates whose address is not an IP. mDNS `.local` names are the usual case.
pub(super) fn usable_offer(sdp: &str) -> String {
    let mut out = String::with_capacity(sdp.len());
    for line in sdp.split('\n') {
        let line = line.trim_end_matches('\r');
        if !keep_line(line) {
            continue;
        }
        out.push_str(line);
        out.push_str("\r\n");
    }
    out
}

fn keep_line(line: &str) -> bool {
    let Some(rest) = line.trim().strip_prefix("a=candidate:") else {
        return true;
    };
    let mut parts = rest.split_whitespace();
    let _foundation = parts.next();
    let _component = parts.next();
    let _transport = parts.next();
    let _priority = parts.next();
    parts
        .next()
        .and_then(|addr| addr.parse::<IpAddr>().ok())
        .is_some()
}

fn candidate_ip(host: Option<&str>, advertise: Option<IpAddr>) -> IpAddr {
    if let Some(ip) = advertise {
        return ip;
    }
    if let Some(ip) = ip_from_host(host) {
        return ip;
    }
    IpAddr::V4(Ipv4Addr::LOCALHOST)
}

/// Addresses to put in the answer. A public `STREAMBOT_WHIP_IP`, or a
/// non-loopback Host, is used alone. A loopback page (127.0.0.1 or localhost)
/// also advertises the machine's other interfaces: real Chrome does not gather
/// 127.0.0.1, so a loopback-only answer never forms a candidate pair.
fn host_candidates(host: Option<&str>, advertise: Option<IpAddr>) -> Vec<IpAddr> {
    if let Some(ip) = advertise {
        return vec![ip];
    }
    if ip_from_host(host).is_some_and(|ip| !ip.is_loopback()) {
        return vec![candidate_ip(host, None)];
    }
    let mut ips = interface_ips();
    if let Some(ip) = ip_from_host(host) {
        if !ips.contains(&ip) {
            ips.push(ip);
        }
    }
    if ips.is_empty() {
        ips.push(IpAddr::V4(Ipv4Addr::LOCALHOST));
    }
    ips.sort_by_key(|ip| match ip {
        IpAddr::V4(addr) if !addr.is_loopback() => 0,
        IpAddr::V4(_) => 1,
        IpAddr::V6(addr) if addr.is_loopback() => 2,
        IpAddr::V6(_) => 3,
    });
    ips.dedup();
    ips.truncate(8);
    ips
}

pub(super) fn non_ip_candidates(sdp: &str) -> usize {
    sdp.lines()
        .map(str::trim)
        .filter(|line| line.starts_with("a=candidate:") && !keep_line(line))
        .count()
}

fn interface_ips() -> Vec<IpAddr> {
    let mut ips = Vec::new();
    unsafe {
        let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
        if libc::getifaddrs(&mut head) != 0 {
            return Vec::new();
        }
        let mut cur = head;
        while !cur.is_null() {
            let ifa = &*cur;
            if !ifa.ifa_addr.is_null() && ifa.ifa_flags & (libc::IFF_UP as libc::c_uint) != 0 {
                push_ifa(ifa.ifa_addr, &mut ips);
            }
            cur = ifa.ifa_next;
        }
        libc::freeifaddrs(head);
    }
    ips
}

fn push_ifa(addr: *const libc::sockaddr, ips: &mut Vec<IpAddr>) {
    let family = unsafe { (*addr).sa_family as i32 };
    if family == libc::AF_INET {
        let sin = unsafe { &*(addr.cast::<libc::sockaddr_in>()) };
        let ip = Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
        if !ip.is_unspecified() && !ip.is_broadcast() && !ip.is_multicast() && !ip.is_link_local() {
            ips.push(IpAddr::V4(ip));
        }
    } else if family == libc::AF_INET6 {
        let sin6 = unsafe { &*(addr.cast::<libc::sockaddr_in6>()) };
        let ip = Ipv6Addr::from(sin6.sin6_addr.s6_addr);
        let oct = ip.octets();
        let link_local = oct[0] == 0xfe && oct[1] & 0xc0 == 0x80;
        if !ip.is_unspecified() && !ip.is_multicast() && !link_local {
            ips.push(IpAddr::V6(ip));
        }
    }
}

pub(super) struct Endpoint {
    pub(super) sock: Arc<UdpSocket>,
    pub(super) candidate: SocketAddr,
}

pub(super) async fn bind_endpoints(
    primary: Arc<UdpSocket>,
    port: u16,
    host: Option<&str>,
    advertise: Option<IpAddr>,
) -> Vec<Endpoint> {
    let ips = host_candidates(host, advertise);
    let Some(first) = ips.first().copied() else {
        return Vec::new();
    };
    // One advertised address stays on the process socket. That is the published
    // UDP port (STREAMBOT_WHIP_UDP / STREAMBOT_WHIP_IP) and any non-loopback Host.
    if advertise.is_some() || (ips.len() == 1 && !first.is_loopback()) {
        return vec![Endpoint {
            sock: primary,
            candidate: SocketAddr::new(first, port),
        }];
    }
    let mut endpoints = Vec::new();
    for ip in &ips {
        if ip.is_ipv4() && ip.is_loopback() {
            continue;
        }
        match tokio::net::UdpSocket::bind(SocketAddr::new(*ip, 0)).await {
            Ok(sock) => match sock.local_addr() {
                Ok(candidate) => endpoints.push(Endpoint {
                    sock: Arc::new(sock),
                    candidate,
                }),
                Err(err) => eprintln!("streambot: whip bind {ip} skipped: {err}"),
            },
            Err(err) => eprintln!("streambot: whip bind {ip} skipped: {err}"),
        }
    }
    endpoints.push(Endpoint {
        sock: primary,
        candidate: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port),
    });
    endpoints.sort_by_key(|endpoint| endpoint.candidate.ip().is_loopback());
    endpoints
}

fn ip_from_host(host: Option<&str>) -> Option<IpAddr> {
    let host = host?.trim();
    if host.is_empty() {
        return None;
    }
    let host = if let Some(rest) = host.strip_prefix('[') {
        rest.split(']').next().unwrap_or(rest)
    } else {
        match host.rsplit_once(':') {
            Some((name, port)) if !name.is_empty() && port.chars().all(|c| c.is_ascii_digit()) => {
                name
            }
            _ => host,
        }
    };
    if host.eq_ignore_ascii_case("localhost") {
        return Some(IpAddr::V4(Ipv4Addr::LOCALHOST));
    }
    host.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn route_v4() -> Option<std::net::Ipv4Addr> {
        let sock = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
        sock.connect("8.8.8.8:80").ok()?;
        match sock.local_addr().ok()?.ip() {
            IpAddr::V4(ip) if !ip.is_loopback() && !ip.is_unspecified() => Some(ip),
            _ => None,
        }
    }

    #[test]
    fn localhost_and_loopback_also_advertise_the_interface() {
        let route = route_v4().expect("non-loopback ipv4");
        for host in ["127.0.0.1:8080", "localhost:8080", "localhost"] {
            let ips = host_candidates(Some(host), None);
            assert!(
                ips.iter().any(|ip| ip.is_loopback()),
                "{host} dropped loopback: {ips:?}"
            );
            assert!(
                ips.contains(&IpAddr::V4(route)),
                "{host} did not name {route}: {ips:?}"
            );
        }
        assert_eq!(
            host_candidates(Some("203.0.113.9:8080"), None),
            vec![IpAddr::from([203, 0, 113, 9])]
        );
        assert_eq!(
            host_candidates(
                Some("127.0.0.1:8080"),
                Some(IpAddr::from([198, 51, 100, 8]))
            ),
            vec![IpAddr::from([198, 51, 100, 8])]
        );
    }

    #[test]
    fn mdns_candidates_are_removed_and_ip_candidates_stay() {
        let sdp = "v=0\r\na=candidate:1 1 udp 1 127.0.0.1 9 typ host\r\na=candidate:2 1 udp 1 abc.local 9 typ host\r\n";
        let cleaned = usable_offer(sdp);
        assert!(cleaned.contains("127.0.0.1"));
        assert!(!cleaned.contains("abc.local"));
        assert_eq!(
            candidate_ip(Some("127.0.0.1:8080"), None),
            IpAddr::V4(Ipv4Addr::LOCALHOST)
        );
        assert_eq!(
            candidate_ip(Some("localhost:8080"), None),
            IpAddr::V4(Ipv4Addr::LOCALHOST)
        );
        assert_eq!(
            candidate_ip(Some("[::1]:8080"), None),
            "::1".parse::<IpAddr>().unwrap()
        );
    }
}
