use std::num::{NonZeroU64, NonZeroUsize};

use pulsebeam_link::StreamControl;

use super::*;
use crate::cluster::{
    REGIONAL_FRAME_BYTES,
    generation_floor_transition::{Decision, Floor, Observation, Source, decide},
    hierarchy::RegionTree,
    identity::Identity,
};

fn member(node: NodeId, generation: u64) -> Member {
    assert_ne!(generation, 0);
    Member {
        node,
        generation: NonZeroU64::new(generation).unwrap_or(NonZeroU64::MIN),
    }
}

fn tree(local: Member, peer: Member) -> Result<RegionTree> {
    let mut tree: RegionTree = serde_json::from_value(serde_json::json!({
        "regions": [{"name":"hub", "parent":null, "members":[
            {"node":local.node,"generation":local.generation,"role":"edge"},
            {"node":peer.node,"generation":peer.generation,"role":"router"}
        ]}], "borders": []
    }))?;
    tree.begin_boot_admission(local)?;
    Ok(tree)
}

#[test]
fn regional_boot_model_owner_table() {
    for (generation, pin) in [(1, 0), (1, 1), (1, 2), (2, 1), (2, 2)] {
        let floor = Floor {
            generation,
            source: Source::Direct {
                media_leaf: (pin != 0).then_some([pin; 32]),
            },
        };
        for new in [1, 2] {
            for next_pin in [1, 2] {
                let incoming = Observation {
                    generation: new,
                    media_leaf: Some([next_pin; 32]),
                };
                let result = match decide(Some(floor), incoming) {
                    Decision::Reject => 0,
                    Decision::Reuse => 1,
                    Decision::Write(updated) => {
                        assert_eq!(updated.generation, new);
                        assert!(
                            matches!(updated.source, Source::Direct { media_leaf: Some(p) } if p == [next_pin; 32])
                        );
                        2
                    }
                };
                println!("BOOT_FLOOR {generation} {pin} {new} {next_pin} {result}");
            }
        }
    }

    let local = member(NodeId::new(), 1);
    let peer = member(NodeId::new(), 1);
    for old in 0..=2 {
        for new in 1..=2 {
            let mut tree = tree(local, peer).unwrap();
            if old != 0 {
                assert!(tree.admit_boot(member(peer.node, old)));
            }
            let next = member(peer.node, new);
            let before = tree.current_member(peer.node);
            let result = tree.admit_boot(next);
            assert_eq!(
                tree.current_member(peer.node),
                if result { Some(next) } else { before }
            );
            println!("BOOT_APPLY {old} {new} {result}");
        }
    }
}

#[pulsebeam_runtime::test(crate = "pulsebeam_runtime::__harness")]
async fn regional_boot_delayed_delivery_survives_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let identity = Identity::allocate(dir.path()).unwrap();
    let local = member(identity.node_id, 1);
    let peer = member(NodeId::new(), 1);
    let next = member(peer.node, 2);
    let epoch = [11; 16];
    let store = Store::enroll(
        dir.path(),
        &identity,
        epoch,
        [(peer.node, peer.generation)],
        [],
    )
    .unwrap();
    let candidate = |member: Member, pin| {
        let (control, stream) =
            StreamControl::new_authenticated(NonZeroUsize::new(REGIONAL_FRAME_BYTES).unwrap());
        let boot = BootSession {
            peer: member,
            media_leaf: PeerFingerprint::from_bytes([pin; 32]),
            session: [pin; 32],
            control,
        };
        (boot, stream)
    };

    let (tx, rx) = mpsc::channel(1);
    let (admitted, mut accepted) = mpsc::channel(1);
    let broker = task::spawn(run(store, rx, admitted, None, CancellationToken::new()));
    let (first, _first_stream) = candidate(peer, 1);
    assert!(tx.send(first).await.is_ok());
    let delayed = accepted.recv().await.unwrap();
    assert_eq!(delayed.peer(), peer);
    accepted.close();
    let (later, _later_stream) = candidate(next, 2);
    assert!(tx.send(later).await.is_ok());
    broker.await.unwrap().unwrap();
    assert!(accepted.recv().await.is_none());

    let store = Store::open(dir.path(), &identity, epoch).unwrap();
    let (tx, rx) = mpsc::channel(1);
    let (admitted, mut accepted) = mpsc::channel(1);
    let broker = task::spawn(run(store, rx, admitted, None, CancellationToken::new()));
    let (stale, _stale_stream) = candidate(peer, 1);
    let (current, _current_stream) = candidate(next, 2);
    assert!(tx.send(stale).await.is_ok());
    assert!(tx.send(current).await.is_ok());
    drop(tx);
    let recovered = accepted.recv().await.unwrap();
    assert_eq!(recovered.peer(), next);
    broker.await.unwrap().unwrap();
    assert!(accepted.recv().await.is_none());

    // The earlier result was already backed before the lane closed. Its
    // delayed application is not evidence that the newer floor rolled back.
    let mut tree = tree(local, peer).unwrap();
    assert!(tree.admit_boot(delayed.peer()));
    assert_eq!(tree.current_member(peer.node), Some(peer));
    assert!(tree.admit_boot(recovered.peer()));
    tree.withdraw_boot(delayed.peer());
    assert!(!tree.admit_boot(delayed.peer()));
    assert_eq!(tree.current_member(peer.node), Some(next));
}
