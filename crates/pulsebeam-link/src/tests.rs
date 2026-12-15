use super::*;

#[test]
fn only_the_owning_installation_can_retire_a_binding() {
    let mut links = LinkControl::new().unwrap();
    let mut other = LinkControl::new().unwrap();
    let foreign = other.reserve_network_id().unwrap();
    let peer = links.reserve_network_id().unwrap();
    let sibling = links.reserve_network_id().unwrap();
    assert!(matches!(
        links.reserve_wan_binding(foreign),
        Err(BindError::Closed)
    ));

    let old = links.reserve_wan_binding(peer).unwrap();
    let held = old.clone();
    links.unbind(old.id());
    let current = links.reserve_wan_binding(peer).unwrap();
    let independent = links.reserve_wan_binding(sibling).unwrap();
    assert!(!held.is_live());
    assert_ne!(current.id(), held.id());
    held.fence();
    links.unbind(held.id());
    links.close_network(foreign);
    assert!(current.is_live());
    links.close_network(peer);
    assert!(!current.is_live());
    assert!(independent.is_live());
    drop(links);
    assert!(!independent.is_live());
}
