use std::{
    net::{IpAddr, Ipv4Addr},
    time::Duration,
};

use pulsebeam_webrtc_sys::{ControlledWorld, NetworkAddress, NetworkError};

fn ip(last: u8) -> IpAddr {
    IpAddr::V4(Ipv4Addr::new(10, 42, 0, last))
}

#[test]
fn controlled_network_obeys_delivery_and_endpoint_lifetimes() {
    let world = ControlledWorld::acquire(700, Duration::from_secs(7)).unwrap();
    packets_move_only_after_explicit_ordered_delivery(&world);
    drops_conflicts_and_closed_destinations_are_explicit(&world);
    repeated_create_close_and_drop_quiesces_callbacks(&world);
}

fn packets_move_only_after_explicit_ordered_delivery(world: &ControlledWorld) {
    let network = world.create_network().unwrap();
    let alice = network.register_endpoint(ip(1)).unwrap();
    let bob = network.register_endpoint(ip(2)).unwrap();
    let alice_socket = alice.bind_udp(4000).unwrap();
    let bob_socket = bob.bind_udp(5000).unwrap();
    alice_socket
        .send_to(bob_socket.local_address(), b"first".to_vec())
        .unwrap();
    world.advance(Duration::from_millis(3)).unwrap();
    alice_socket
        .send_to(bob_socket.local_address(), b"second".to_vec())
        .unwrap();

    let first = network.next_packet().unwrap();
    let second = network.next_packet().unwrap();
    assert!(first.id < second.id);
    assert_eq!(first.deadline, Duration::from_secs(7));
    assert_eq!(second.deadline, Duration::from_millis(7003));
    assert_eq!(first.source, alice_socket.local_address());
    assert_eq!(first.destination, bob_socket.local_address());
    assert_eq!(first.payload, b"first");
    assert!(bob_socket.try_receive().is_none());

    network.deliver_copy(second.id).unwrap();
    network.deliver(second.id).unwrap();
    network.deliver(first.id).unwrap();
    assert_eq!(bob_socket.try_receive().unwrap().payload, b"second");
    assert_eq!(bob_socket.try_receive().unwrap().payload, b"second");
    assert_eq!(bob_socket.try_receive().unwrap().payload, b"first");
    assert!(bob_socket.try_receive().is_none());
}

fn drops_conflicts_and_closed_destinations_are_explicit(world: &ControlledWorld) {
    let network = world.create_network().unwrap();
    let alice = network.register_endpoint(ip(1)).unwrap();
    assert_eq!(
        network.register_endpoint(ip(1)).err(),
        Some(NetworkError::AddressInUse)
    );
    let mut bob = network.register_endpoint(ip(2)).unwrap();
    let alice_socket = alice.bind_udp(4000).unwrap();
    assert_eq!(alice.bind_udp(4000).err(), Some(NetworkError::AddressInUse));
    let bob_socket = bob.bind_udp(5000).unwrap();

    alice_socket
        .send_to(bob_socket.local_address(), vec![1])
        .unwrap();
    let dropped = network.next_packet().unwrap();
    network.drop_packet(dropped.id).unwrap();
    assert_eq!(
        network.deliver(dropped.id),
        Err(NetworkError::PacketNotFound)
    );
    assert!(bob_socket.try_receive().is_none());

    alice_socket
        .send_to(bob_socket.local_address(), vec![2])
        .unwrap();
    let queued = network.next_packet().unwrap();
    let prepared = world.runtime().unwrap().with_endpoint(&bob).unwrap();
    bob.close();
    bob.close();
    assert_eq!(bob.bind_udp(5000).err(), Some(NetworkError::EndpointClosed));
    assert!(
        pulsebeam_webrtc_sys::Session::with_runtime(prepared, Default::default())
            .build()
            .is_err()
    );
    assert_eq!(
        network.deliver(queued.id),
        Err(NetworkError::PacketNotFound)
    );
    assert!(bob_socket.try_receive().is_none());
    assert_eq!(
        alice_socket.send_to(NetworkAddress::new(ip(2), 5000).unwrap(), vec![3]),
        Ok(())
    );
    let unavailable = network.next_packet().unwrap();
    assert_eq!(
        network.deliver(unavailable.id),
        Err(NetworkError::DestinationUnavailable)
    );
}

fn repeated_create_close_and_drop_quiesces_callbacks(world: &ControlledWorld) {
    for iteration in 1..=128_u16 {
        let network = world.create_network().unwrap();
        let alice = network.register_endpoint(ip(1)).unwrap();
        let mut bob = network.register_endpoint(ip(2)).unwrap();
        let alice_socket = alice.bind_udp(iteration).unwrap();
        let mut bob_socket = bob.bind_udp(iteration).unwrap();
        alice_socket
            .send_to(bob_socket.local_address(), vec![iteration as u8])
            .unwrap();
        let packet = network.next_packet().unwrap();
        bob_socket.close();
        bob_socket.close();
        assert_eq!(
            network.deliver(packet.id),
            Err(NetworkError::DestinationUnavailable)
        );
        bob.close();
    }
}
