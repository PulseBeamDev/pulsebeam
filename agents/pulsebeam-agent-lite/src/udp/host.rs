use std::{
    collections::BTreeSet,
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    num::NonZeroU16,
};

use nix::{errno::Errno, ifaddrs::getifaddrs, net::if_::InterfaceFlags};
use pulsebeam_core::fabric::MAX_UDP_PAYLOAD_BYTES;
use pulsebeam_proto::native_lite::MAX_UDP_CANDIDATES;
use pulsebeam_udp::{BindOptions, UdpSocket};

/// Sample this host's usable IP addresses once, before preparing an ICE attempt.
/// An ICE restart obtains a new socket and a new snapshot.
pub async fn bind_host() -> io::Result<(UdpSocket, Vec<SocketAddr>)> {
    let addresses = getifaddrs()?
        .filter_map(|interface| {
            if !interface.flags.contains(InterfaceFlags::IFF_UP) {
                return None;
            }
            let address = interface.address?;
            if let Some(ipv4) = address.as_sockaddr_in() {
                return Some(IpAddr::V4(ipv4.ip()));
            }
            address.as_sockaddr_in6().map(|ipv6| IpAddr::V6(ipv6.ip()))
        })
        .collect();
    bind_candidates(addresses).await
}

/// Bind one packet-info socket and derive all candidates from its actual port.
/// The caller supplies addresses for controlled hosts, not port or ICE facts.
pub async fn bind_candidates(addresses: Vec<IpAddr>) -> io::Result<(UdpSocket, Vec<SocketAddr>)> {
    let addresses = usable_addresses(addresses);
    let ipv4 = addresses.iter().any(IpAddr::is_ipv4);
    let ipv6 = addresses.iter().any(IpAddr::is_ipv6);
    if !ipv4 && !ipv6 {
        return Err(io::Error::new(
            io::ErrorKind::AddrNotAvailable,
            "no Lite UDP candidates",
        ));
    }

    let mut options = BindOptions::new(SocketAddr::new(Ipv6Addr::UNSPECIFIED.into(), 0));
    options.receive_ecn = true;
    options.nonfragmenting_max_datagram_bytes = NonZeroU16::new(MAX_UDP_PAYLOAD_BYTES);
    let bound = if ipv6 {
        match pulsebeam_udp::bind(options.clone()).await {
            Err(error) if ipv4 && ipv6_unavailable(&error) => {
                options.local_addr = SocketAddr::new(Ipv4Addr::UNSPECIFIED.into(), 0);
                pulsebeam_udp::bind(options).await?
            }
            result => result?,
        }
    } else {
        options.local_addr = SocketAddr::new(Ipv4Addr::UNSPECIFIED.into(), 0);
        pulsebeam_udp::bind(options).await?
    };
    let local = bound.local_addr();
    let candidates = candidates(addresses, local);
    Ok((bound.activate()?, candidates))
}

fn usable_addresses(addresses: Vec<IpAddr>) -> BTreeSet<IpAddr> {
    addresses
        .into_iter()
        .map(|ip| ip.to_canonical())
        .filter(usable)
        .collect()
}

fn usable(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => !ip.is_unspecified() && !ip.is_multicast() && !ip.is_broadcast(),
        // The bootstrap carries concrete IPv6 addresses, not interface zones.
        IpAddr::V6(ip) => !ip.is_unspecified() && !ip.is_multicast() && !ip.is_unicast_link_local(),
    }
}

fn ipv6_unavailable(error: &io::Error) -> bool {
    error.raw_os_error().is_some_and(|errno| {
        matches!(
            Errno::from_raw(errno),
            Errno::EAFNOSUPPORT | Errno::EPROTONOSUPPORT | Errno::EADDRNOTAVAIL
        )
    })
}

fn candidates(addresses: BTreeSet<IpAddr>, local: SocketAddr) -> Vec<SocketAddr> {
    let mut v4 = addresses.iter().copied().filter(IpAddr::is_ipv4);
    let mut v6 = addresses
        .iter()
        .copied()
        .filter(|ip| local.is_ipv6() && ip.is_ipv6());
    (0..MAX_UDP_CANDIDATES)
        .map_while(|index| {
            let ip = if index % 2 == 0 {
                v4.next().or_else(|| v6.next())
            } else {
                v6.next().or_else(|| v4.next())
            }?;
            Some(SocketAddr::new(ip, local.port()))
        })
        .collect()
}

#[cfg(test)]
mod tests;
