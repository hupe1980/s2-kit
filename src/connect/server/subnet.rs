//! The same-subnet check the LAN-only operations require.
//!
//! `S2C §LAN-LAN only interactions`: "the pairing server **must** check if the request
//! originated from the same subnet. This functionality **must** be implemented in such a
//! way that it works with both IPv4 and IPv6. When a request does not originate from the
//! same subnet the server **must** respond with status code 401."
//!
//! It is the only protection those operations have: they carry no credentials.
//!
//! A peer is local when it falls into the prefix one of this host's addresses is configured
//! with. One that arrives as an IPv4-mapped IPv6 address, as a dual-stack listener reports
//! it, counts as IPv4.

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::net::IpAddr;
use core::time::Duration;
use std::sync::{Mutex, PoisonError};
use std::time::Instant;

use axum::extract::{ConnectInfo, Request};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};

type Net = (IpAddr, u8);

/// What the interfaces said, and when.
type Detected = (Vec<Net>, Instant);

/// How long interfaces that were read are taken to be current.
const FRESH: Duration = Duration::from_secs(5);

/// The subnets this host is on.
#[derive(Debug, Clone)]
pub struct LocalSubnets {
    fixed: Vec<Net>,
    /// Read again when old: a device gets its address after it starts, and gets another.
    detected: Option<Arc<Mutex<Detected>>>,
}

impl LocalSubnets {
    /// Read this host's interfaces, now and as they change.
    ///
    /// Loopback is left out: behind a reverse proxy on the same machine every request
    /// comes from there. See [`allowing_loopback`](Self::allowing_loopback).
    ///
    /// # Errors
    ///
    /// When the interfaces cannot be read, and so the check cannot be made.
    pub fn detect() -> std::io::Result<Self> {
        let nets = (interfaces()?, Instant::now());
        Ok(Self {
            fixed: Vec::new(),
            detected: Some(Arc::new(Mutex::new(nets))),
        })
    }

    /// A fixed set of subnets, for a host that knows its own topology better than we do.
    #[must_use]
    pub fn from_prefixes(nets: impl IntoIterator<Item = (IpAddr, u8)>) -> Self {
        Self {
            fixed: nets.into_iter().collect(),
            detected: None,
        }
    }

    /// Also admit peers on loopback — a test, or a host whose clients really are local
    /// processes. Not for a host behind a reverse proxy on the same machine.
    #[must_use]
    pub fn allowing_loopback(mut self) -> Self {
        self.fixed
            .push((IpAddr::V4(core::net::Ipv4Addr::LOCALHOST), 8));
        self.fixed
            .push((IpAddr::V6(core::net::Ipv6Addr::LOCALHOST), 128));
        self
    }

    /// Whether a peer is on one of them.
    #[must_use]
    pub fn contains(&self, peer: IpAddr) -> bool {
        let peer = peer.to_canonical();
        let any = |nets: &[Net]| {
            nets.iter()
                .any(|(local, prefix)| same_prefix(local.to_canonical(), peer, *prefix))
        };
        any(&self.fixed)
            || self.detected.as_ref().is_some_and(|detected| {
                let mut detected = detected.lock().unwrap_or_else(PoisonError::into_inner);
                if detected.1.elapsed() > FRESH
                    && let Ok(nets) = interfaces()
                {
                    *detected = (nets, Instant::now());
                }
                any(&detected.0)
            })
    }
}

fn interfaces() -> std::io::Result<Vec<Net>> {
    Ok(if_addrs::get_if_addrs()?
        .into_iter()
        .filter(|iface| !iface.is_loopback())
        .map(|iface| match iface.addr {
            if_addrs::IfAddr::V4(v4) => (IpAddr::V4(v4.ip), v4.prefixlen),
            if_addrs::IfAddr::V6(v6) => (IpAddr::V6(v6.ip), v6.prefixlen),
        })
        .collect())
}

/// Whether two addresses of the same family share the first `prefix` bits.
fn same_prefix(a: IpAddr, b: IpAddr, prefix: u8) -> bool {
    match (a, b) {
        (IpAddr::V4(a), IpAddr::V4(b)) => matches_prefix(&a.octets(), &b.octets(), prefix.min(32)),
        (IpAddr::V6(a), IpAddr::V6(b)) => matches_prefix(&a.octets(), &b.octets(), prefix.min(128)),
        // Different families are never the same subnet.
        _ => false,
    }
}

fn matches_prefix(a: &[u8], b: &[u8], prefix: u8) -> bool {
    let whole = usize::from(prefix / 8);
    let bits = prefix % 8;
    if a.get(..whole) != b.get(..whole) {
        return false;
    }
    if bits == 0 {
        return true;
    }
    // A prefix that does not land on a byte boundary: compare the leading bits of the
    // next byte. `1u8 << (8 - bits)` cannot overflow because `bits` is 1..=7 here.
    let mask = !0u8 << (8 - bits);
    match (a.get(whole), b.get(whole)) {
        (Some(a), Some(b)) => a & mask == b & mask,
        _ => false,
    }
}

/// Middleware that answers `401` to a peer outside this host's subnets.
///
/// [`lan_router`](super::lan_router) applies it; it is public for routes of your own. A
/// request without [`ConnectInfo`] is refused, because nothing says where it came from.
pub async fn same_subnet(
    axum::extract::State(subnets): axum::extract::State<LocalSubnets>,
    request: Request,
    next: axum::middleware::Next,
) -> Response {
    let peer = request
        .extensions()
        .get::<ConnectInfo<std::net::SocketAddr>>()
        .map(|ConnectInfo(addr)| addr.ip());
    match peer {
        Some(peer) if subnets.contains(peer) => next.run(request).await,
        _ => StatusCode::UNAUTHORIZED.into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v4(s: &str) -> IpAddr {
        IpAddr::V4(s.parse::<core::net::Ipv4Addr>().expect("an IPv4 address"))
    }

    fn v6(s: &str) -> IpAddr {
        IpAddr::V6(s.parse::<core::net::Ipv6Addr>().expect("an IPv6 address"))
    }

    #[test]
    fn a_peer_on_the_same_ipv4_subnet_is_local() {
        let nets = LocalSubnets::from_prefixes([(v4("192.168.1.10"), 24)]);
        assert!(nets.contains(v4("192.168.1.1")));
        assert!(nets.contains(v4("192.168.1.254")));
        // One subnet over is not the same subnet, however private it looks.
        assert!(!nets.contains(v4("192.168.2.1")));
        assert!(!nets.contains(v4("10.0.0.1")));
    }

    #[test]
    fn a_prefix_that_does_not_land_on_a_byte_boundary_still_works() {
        // /20: the first sixteen bits plus the top four of the third byte.
        let nets = LocalSubnets::from_prefixes([(v4("10.1.16.5"), 20)]);
        assert!(nets.contains(v4("10.1.16.1")));
        assert!(nets.contains(v4("10.1.31.255")));
        assert!(!nets.contains(v4("10.1.32.1")));
        // /25 splits the last byte in half.
        let nets = LocalSubnets::from_prefixes([(v4("10.0.0.5"), 25)]);
        assert!(nets.contains(v4("10.0.0.127")));
        assert!(!nets.contains(v4("10.0.0.128")));
    }

    #[test]
    fn ipv6_is_checked_the_same_way() {
        let nets = LocalSubnets::from_prefixes([(v6("fd00:1234::1"), 64)]);
        assert!(nets.contains(v6("fd00:1234::abcd")));
        assert!(!nets.contains(v6("fd00:5678::1")));
        // Link-local is its own /64 and is not implicitly local.
        assert!(!nets.contains(v6("fe80::1")));
    }

    #[test]
    fn a_dual_stack_listener_does_not_reject_every_ipv4_client() {
        // A dual-stack socket reports IPv4 peers as `::ffff:a.b.c.d`. Comparing that
        // against an IPv4 interface without unmapping refuses everyone, which is the
        // usual way this check is got wrong.
        let nets = LocalSubnets::from_prefixes([(v4("192.168.1.10"), 24)]);
        assert!(nets.contains(v6("::ffff:192.168.1.50")));
        assert!(!nets.contains(v6("::ffff:8.8.8.8")));
    }

    #[test]
    fn loopback_is_local_only_when_the_host_says_so() {
        // Behind a reverse proxy on the same machine every request arrives from
        // 127.0.0.1, so "loopback is always local" opened the unauthenticated LAN routes
        // to whatever the proxy forwards — the internet, typically.
        let nets = LocalSubnets::from_prefixes([]);
        assert!(!nets.contains(v4("127.0.0.1")));
        assert!(!nets.contains(v6("::1")));

        let nets = nets.allowing_loopback();
        assert!(nets.contains(v4("127.0.0.1")));
        assert!(nets.contains(v6("::1")));
        assert!(nets.contains(v6("::ffff:127.0.0.1")));
        // And nothing else comes with it.
        assert!(!nets.contains(v4("192.168.1.1")));
    }

    #[test]
    fn the_families_do_not_cross() {
        let nets = LocalSubnets::from_prefixes([(v4("192.168.1.10"), 24)]);
        assert!(!nets.contains(v6("fd00::1")));
        let nets = LocalSubnets::from_prefixes([(v6("fd00::1"), 64)]);
        assert!(!nets.contains(v4("192.168.1.1")));
    }

    #[test]
    fn interfaces_that_were_read_long_ago_are_read_again() {
        let Some(long_ago) = Instant::now().checked_sub(2 * FRESH) else {
            return;
        };
        let stale = |at| LocalSubnets {
            fixed: Vec::new(),
            detected: Some(Arc::new(Mutex::new((
                alloc::vec![(v4("203.0.113.1"), 24)],
                at,
            )))),
        };
        assert!(stale(Instant::now()).contains(v4("203.0.113.9")));
        assert!(!stale(long_ago).contains(v4("203.0.113.9")));
        // Loopback is never among what is detected.
        assert!(!stale(long_ago).contains(v4("127.0.0.1")));
    }
}
