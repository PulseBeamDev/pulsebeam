use super::super::MAX_DATAGRAM_BYTES;
use super::super::write::{self, SocketOutcome};
use super::*;

const FULL: SocketOutcome = SocketOutcome::Accepted {
    bytes: MAX_DATAGRAM_BYTES,
};
fn binding() -> Binding {
    Binding {
        epoch: NonZeroU64::MIN,
        generation: NonZeroU64::MIN,
        peer: "[::1]:12345".parse().unwrap(),
    }
}

fn probe(path: &mut Path, now: Instant, outcome: SocketOutcome) -> NonZeroU64 {
    let mut observed = None;
    path.probe(now, |id| {
        observed = Some(id);
        Ok(write::finish((), MAX_DATAGRAM_BYTES, outcome))
    })
    .unwrap();
    observed.unwrap()
}

#[test]
fn only_complete_handoff_and_an_exact_full_challenge_qualify_one_direction() {
    let mut now = Instant::now();
    let mut sender = Path::after_accept(binding(), Role::Client, now, PacketBudget::MAX);
    let mut receiver = Path::after_accept(binding(), Role::Server, now, PacketBudget::MAX);
    for outcome in [
        SocketOutcome::Accepted {
            bytes: MAX_DATAGRAM_BYTES - 1,
        },
        SocketOutcome::WouldBlock,
        SocketOutcome::Unknown,
        SocketOutcome::Failed,
        SocketOutcome::Mtu,
    ] {
        let id = probe(&mut sender, now, outcome);
        assert!(!sender.reply(now, id));
        assert!(sender.lease(now).is_none());
        sender.probe(now, |_| panic!("immediate retry")).unwrap();
        now += INTERVAL;
    }
    let id = probe(&mut sender, now, FULL);
    assert!(!receiver.challenge(now, id, MAX_DATAGRAM_BYTES - 1));
    assert!(receiver.next_probe_at().is_none());
    assert!(receiver.challenge(now, id, MAX_DATAGRAM_BYTES));
    assert!(receiver.next_probe_at().is_some());
    assert!(!sender.reply(now, NonZeroU64::MIN));
    assert!(sender.reply(now, id));
    assert!(!sender.reply(now, id));
    assert!(sender.lease(now).is_some());
    assert!(receiver.lease(now).is_none());
    assert!(!receiver.challenge(now + INTERVAL, id, MAX_DATAGRAM_BYTES));
}

#[test]
fn lost_revalidation_and_expiry_fence_queued_work_until_fresh_evidence() {
    let start = Instant::now();
    let mut path = Path::after_accept(binding(), Role::Client, start, PacketBudget::MAX);
    let id = probe(&mut path, start, FULL);
    assert!(path.reply(start, id));
    let initial = path.lease(start).unwrap();
    assert_eq!(path.qualification_expires_at(), Some(start + LIFETIME));
    assert_eq!(path.next_probe_at(), Some(start + INTERVAL));
    let lost = probe(&mut path, start + INTERVAL, FULL);
    assert_ne!(lost, id);
    assert!(!path.reply(start + 2 * INTERVAL, lost));
    assert_eq!(path.lease(start + 2 * INTERVAL), Some(initial));
    let now = start + LIFETIME;
    assert_eq!(path.lease(now), None);
    let fresh = probe(&mut path, now, FULL);
    assert!(!path.reply(now, id));
    assert!(path.reply(now, fresh));
    let lease = path.lease(now).unwrap();
    assert_ne!(lease, initial);
    let renewal = probe(&mut path, now + INTERVAL, FULL);
    assert!(path.reply(now + INTERVAL, renewal));
    assert_eq!(path.lease(now + LIFETIME), Some(lease));
    assert_eq!(path.lease(now + INTERVAL + LIFETIME), None);
}

#[test]
fn replacement_and_mtu_failure_invalidate_inflight_replies() {
    let start = Instant::now();
    let key = binding();
    let mut path = Path::after_accept(key, Role::Client, start, PacketBudget::MAX);
    let first = probe(&mut path, start, FULL);
    assert!(!path.replace(
        start,
        Binding {
            epoch: key.epoch.saturating_add(1),
            ..key
        }
    ));
    assert!(path.reply(start, first));
    let now = start + INTERVAL;
    let old = probe(&mut path, now, FULL);
    let moved = Binding {
        generation: key.generation.saturating_add(1),
        ..key
    };
    assert!(path.replace(now, moved));
    assert!(!path.replace(now, key));
    assert!(!path.reply(now, old));
    assert_eq!(path.lease(now), None);
    assert_eq!(path.next_probe_at(), Some(now + INTERVAL));
    let next = probe(&mut path, now + INTERVAL, FULL);
    assert!(next > old);
    assert!(!path.reply(now + INTERVAL, old));
    assert!(path.reply(now + INTERVAL, next));
    assert!(path.lease(now + INTERVAL).is_some());
    let now = now + 2 * INTERVAL;
    let inflight = probe(&mut path, now, FULL);
    path.invalidate(now, moved);
    assert!(!path.reply(now, inflight));
    assert_eq!(path.lease(now), None);
}
