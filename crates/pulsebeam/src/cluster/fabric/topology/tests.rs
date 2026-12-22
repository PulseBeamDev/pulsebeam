use super::*;

fn links(owner: u64, neighbors: &[(u64, u16)]) -> Links {
    let (neighbor, cost) = neighbors
        .iter()
        .map(|&(peer, price)| (peer, u32::from(price)))
        .unzip();
    Links {
        owner,
        incarnation: 1,
        serial: 1,
        neighbor,
        cost,
        attachment: vec![],
    }
}

#[test]
fn validate_roster_and_attachments_before_enabling_projection() {
    let pair = Attachment {
        local: 2,
        remote: 10,
        boundary: NonZeroU64::MIN,
    };
    let roster = |pairs: &[Attachment]| Roster::new(&[1, 2, 3], &[(1, 2), (1, 3)], pairs);
    for invalid in [
        Attachment { local: 3, ..pair },
        Attachment { remote: 11, ..pair },
        Attachment { remote: 1, ..pair },
        Attachment { local: 4, ..pair },
    ] {
        assert!(roster(&[pair, invalid]).is_err());
    }
    assert!(Roster::new(&[1, 2], &[(1, 2), (2, 1)], &[]).is_err());
    assert!(Roster::new(&[1, 2], &[(1, 3)], &[]).is_err());
    assert!(Roster::new(&[1, 1], &[], &[]).is_err());
    assert!(Roster::new(&[0], &[], &[]).is_err());
    let other = Attachment {
        local: 3,
        remote: 11,
        ..pair
    };
    let local = Attachment {
        local: 1,
        remote: 12,
        boundary: NonZeroU64::new(2).unwrap(),
    };
    let mut region =
        Region::new(roster(&[pair, other, local]).unwrap(), 1, NonZeroU64::MIN).unwrap();
    assert_eq!(region.roster().representative(10), Some(2));
    assert_eq!(region.roster().representative(2), Some(2));
    assert_eq!(region.roster().representative(20), None);
    assert!(region.attachments(vec![10]).is_err());
    assert_eq!(region.local().serial, 1);
    assert!(region.attachments(vec![12]).unwrap().changed);
    assert!(region.ready(12));
    assert!(!region.attachments(vec![12]).unwrap().changed);
    let (key, _) = region.activate(2, 0).unwrap();
    let mut remote = links(2, &[(1, 0)]);
    remote.attachment = vec![11];
    assert!(matches!(
        region.receive(key, remote.clone()),
        Err(Error::Unauthorized)
    ));
    remote.attachment = vec![10];
    assert!(region.receive(key, remote).unwrap().changed);
    assert!(region.ready(10));
    assert!(region.tree(10).is_none());
    assert!(region.disconnect(key).unwrap().changed);
    assert!(region.snapshot(2).is_some());
    assert!(!region.ready(10));
    assert!(region.ready(12));
}

#[test]
fn flood_even_before_reciprocity_and_ignore_stale_events_after_reconnect() {
    let roster = Roster::new(&[1, 2, 3], &[(1, 2), (1, 3)], &[]).unwrap();
    let mut region = Region::new(roster, 1, NonZeroU64::MIN).unwrap();
    let (two, first) = region.activate(2, 0).unwrap();
    assert_eq!(first.deliveries.len(), 1);
    assert_eq!(first.deliveries[0].1.neighbor, [2]);
    assert!(region.tree(2).is_none());
    assert!(matches!(
        region.activate(2, 10),
        Err(Error::DuplicateSession)
    ));
    let mut second = links(2, &[(1, 0)]);
    second.cost.clear();
    assert!(
        region
            .receive(two, second.clone())
            .unwrap()
            .deliveries
            .is_empty()
    );
    assert_eq!(region.tree(2).unwrap().distance(1), Some(100));
    let (three, change) = region.activate(3, 10).unwrap();
    let deliveries: Vec<_> = change
        .deliveries
        .iter()
        .map(|(key, s)| (key.peer(), s.owner))
        .collect();
    assert_eq!(deliveries, [(2, 1), (3, 1), (3, 2)]);
    let third = links(3, &[(1, 0)]);
    assert_eq!(
        region.receive(three, third.clone()).unwrap().deliveries,
        [(two, &third)]
    );
    assert_eq!(region.tree(1).unwrap().distance(3), Some(10));
    assert!(!region.receive(two, third.clone()).unwrap().changed);
    let conflict = links(3, &[(1, 1)]);
    assert!(matches!(
        region.receive(two, conflict),
        Err(Error::VersionConflict)
    ));
    let mut forged = region.local().clone();
    forged.incarnation = 2;
    assert!(matches!(
        region.receive(two, forged),
        Err(Error::VersionConflict)
    ));
    assert!(matches!(
        region.receive(three, links(2, &[(3, 10)])),
        Err(Error::Unauthorized)
    ));
    assert!(matches!(
        region.receive(three, links(2, &[(1, 0), (1, 0)])),
        Err(Error::InvalidSnapshot)
    ));
    let newer = Links {
        serial: u64::MAX,
        ..third
    };
    assert!(region.receive(two, newer.clone()).unwrap().changed);
    let restarted = Links {
        incarnation: 2,
        ..links(3, &[])
    };
    assert!(region.receive(three, restarted).unwrap().changed);
    assert!(!region.receive(two, newer).unwrap().changed);
    assert!(region.tree(3).is_none());
    let loss = region.disconnect(two).unwrap();
    assert_eq!(loss.deliveries.len(), 1);
    assert_eq!(loss.deliveries[0].0, three);
    assert_eq!(loss.deliveries[0].1.neighbor, [3]);
    let (replacement, sync) = region.activate(2, 1).unwrap();
    assert_eq!(
        sync.deliveries
            .iter()
            .filter(|(key, _)| *key == replacement)
            .count(),
        3
    );
    assert_ne!(two, replacement);
    assert!(matches!(
        region.receive(two, second),
        Err(Error::RetiredSession)
    ));
    assert!(matches!(region.disconnect(two), Err(Error::RetiredSession)));
    assert_eq!(region.session(2), Some(replacement));
    assert_eq!(region.tree(2).unwrap().distance(1), Some(1));
}

#[test]
fn cheapest_tree_uses_unsigned_immediate_parent_not_whole_path() {
    // 1-2-H-6 is lexicographically first, but 1-3-4-6 has the lower predecessor.
    const H: u64 = u64::MAX;
    let edges = [(1, 2), (1, 3), (2, H), (3, 4), (4, 6), (H, 6)];
    let roster = Roster::new(&[H, 6, 1, 4, 3, 2], &edges, &[]).unwrap();
    let mut region = Region::new(roster, 1, NonZeroU64::MIN).unwrap();
    let (two, _) = region.activate(2, 1).unwrap();
    let (three, _) = region.activate(3, 0).unwrap();
    for snapshot in [
        links(2, &[(1, 1), (H, 1)]),
        links(3, &[(1, 1), (4, 1)]),
        links(4, &[(3, 1), (6, 1)]),
        links(H, &[(2, 1), (6, 1)]),
        links(6, &[(4, 1), (H, 1)]),
    ] {
        assert!(region.receive(two, snapshot).unwrap().changed);
    }
    let tree = region.tree(1).unwrap();
    assert_eq!(tree.parent(1), None);
    assert_eq!(tree.parent(6), Some(4));
    assert_eq!(tree.distance(6), Some(3));
    assert_eq!(tree.branch(1, 6), Some(3));
    assert_eq!(tree.branch(2, 6), None);
    assert_eq!(tree.children(1).collect::<Vec<_>>(), [2, 3]);
    let before = region.local().clone();
    assert!(region.costs(&[(3, 2), (4, 1)]).is_err());
    assert_eq!(region.local(), &before);
    assert!(region.costs(&[(3, 2), (2, 0)]).unwrap().changed);
    assert_eq!(region.local().serial, before.serial + 1);
    assert_eq!(region.tree(1).unwrap().parent(6), Some(H));
    assert!(region.disconnect(two).unwrap().changed);
    assert_eq!(region.tree(1).unwrap().distance(6), Some(4));
    assert!(region.disconnect(three).unwrap().changed);
    assert_eq!(region.tree(1).unwrap().distance(1), Some(0));
    assert!(region.tree(6).is_none());
}

#[test]
fn cost_revisions_cover_offline_neighbors_without_advertising_them() {
    let roster = Roster::new(&[1, 2, 3], &[(1, 2), (1, 3)], &[]).unwrap();
    let mut region = Region::new(roster, 1, NonZeroU64::MIN).unwrap();
    let (two, _) = region.activate(2, 70).unwrap();
    let before = region.local().clone();
    assert!(region.costs(&[(3, 9), (3, 1)]).is_err());
    assert!(!region.costs(&[(3, 20)]).unwrap().changed);
    assert_eq!(region.local(), &before);
    assert!(region.costs(&[(2, 5), (3, 10), (4, 2)]).is_err());
    assert_eq!(region.local(), &before);
    let (_, update) = region.activate(3, 80).unwrap();
    assert_eq!(update.deliveries.len(), 2);
    assert!(
        update
            .deliveries
            .iter()
            .all(|(_, links)| links.cost == [70, 20])
    );
    assert!(region.costs(&[(2, 0), (3, 15)]).unwrap().changed);
    assert!(region.disconnect(two).unwrap().changed);
    let (fresh, _) = region.activate(2, 70).unwrap();
    assert_ne!(fresh, two);
    assert_eq!(region.local().cost, [0, 15]);
}

#[test]
fn committed_boot_generation_supersedes_exhausted_local_serial() {
    use crate::cluster::identity::Identity;
    let dir = tempfile::tempdir().unwrap();
    let boot = Identity::allocate(dir.path()).unwrap();
    let node = boot.node_id;
    let roster = || Roster::new(&[10, 20], &[(10, 20)], &[]);
    let mut original = Region::new(
        roster().unwrap(),
        10,
        NonZeroU64::new(boot.generation).unwrap(),
    )
    .unwrap();
    let (key, _) = original.activate(20, 1).unwrap();
    original.local.serial = u64::MAX;
    assert!(matches!(
        original.costs(&[(20, 2)]),
        Err(Error::RestartRequired)
    ));
    let last = original.local().clone();
    drop(original);
    drop(boot);
    let reboot = Identity::allocate_enrolled(dir.path(), node).unwrap();
    let mut region = Region::new(
        roster().unwrap(),
        10,
        NonZeroU64::new(reboot.generation).unwrap(),
    )
    .unwrap();
    assert_eq!(region.local().serial, 1);
    assert!(region.local().incarnation > last.incarnation);
    let (fresh, _) = region.activate(20, 2).unwrap();
    assert_ne!(fresh, key);
    assert!(!region.receive(fresh, last).unwrap().changed);
}
