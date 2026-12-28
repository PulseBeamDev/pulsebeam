use super::*;

#[test]
fn bound_port_and_families_limit_candidate_advertisement() {
    let mut addresses = vec![
        "::1".parse().unwrap(),
        "fe80::1".parse().unwrap(),
        "ff02::1".parse().unwrap(),
        "::".parse().unwrap(),
        "0.0.0.0".parse().unwrap(),
        "255.255.255.255".parse().unwrap(),
        "::ffff:192.0.2.1".parse().unwrap(),
    ];
    addresses.extend((1..=32).map(|n| IpAddr::V4(Ipv4Addr::new(192, 0, 2, n))));
    let addresses = usable_addresses(addresses);
    assert_eq!(addresses.len(), 33);
    let dual = candidates(addresses.clone(), "[::]:37000".parse().unwrap());
    assert_eq!(dual.len(), MAX_UDP_CANDIDATES);
    assert!(dual.contains(&"[::1]:37000".parse().unwrap()));
    assert!(dual.iter().all(|address| address.port() == 37_000));
    let ipv4 = candidates(addresses, "0.0.0.0:37001".parse().unwrap());
    assert_eq!(ipv4.len(), MAX_UDP_CANDIDATES);
    assert!(
        ipv4.iter()
            .all(|address| address.is_ipv4() && address.port() == 37_001)
    );
}
