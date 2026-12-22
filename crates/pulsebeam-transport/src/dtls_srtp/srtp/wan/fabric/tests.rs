use super::*;
use pulsebeam_core::fabric::{
    Profile,
    canonical::{Budget, Dependencies, Position},
};

const BINDING: Binding = Binding {
    primary: 0xffff_fffe,
    repair: Some(u32::MAX),
    profile: Profile::Av1,
};
const LIMITS: Limits = Limits {
    packet_budget: Budget::MAX,
    active_bindings: 2,
    epoch_bindings: 3,
};

fn association(role: Role, budget: Budget) -> Association {
    let exporter = std::array::from_fn(|i| u8::try_from(i).unwrap());
    Association::new(
        &exporter,
        role,
        "[::1]:5000".parse().unwrap(),
        Limits {
            packet_budget: budget,
            ..LIMITS
        },
        Instant::now(),
        Reporting::new(std::num::NonZeroU64::new(100_000_000).unwrap(), 40, 120).unwrap(),
    )
    .unwrap()
}
fn original(payload: &[u8]) -> Original<'_> {
    Original {
        position: Position::new(0x1234_5678_9abc).unwrap(),
        profile: BINDING.profile,
        marker: true,
        timestamp: 400,
        dd: Dependencies::NONE,
        payload,
    }
}

#[test]
fn child_allocates_fresh_pairs_and_respects_the_association_history_limit() {
    for role in [Role::Client, Role::Server] {
        let mut child = association(role, Budget::MAX);
        let mut parent = association(role.opposite(), Budget::MAX);
        let first = child.allocate(Instant::now(), Profile::Av1, true).unwrap();
        let repair = first.repair.unwrap();
        assert!(role.owns(first.primary) && role.owns(repair));
        assert_ne!(first.primary, repair);
        parent
            .install(Instant::now(), Direction::Send, first)
            .unwrap();
        assert_eq!(
            child
                .allocate(Instant::now(), Profile::Opus, false)
                .unwrap_err(),
            Error::Exhausted
        );
        assert!(!child.exhausted());
        child.retire(Instant::now(), first.primary);
        parent.retire(Instant::now(), first.primary);
        assert_eq!(
            parent.install(Instant::now(), Direction::Send, first),
            Err(Error::Binding)
        );
        assert!(!parent.exhausted());
        let last = child
            .allocate(Instant::now(), Profile::Opus, false)
            .unwrap();
        assert!(last.repair.is_none());
        assert!(![first.primary, repair].contains(&last.primary));
        parent
            .install(Instant::now(), Direction::Send, last)
            .unwrap();
        child.retire(Instant::now(), last.primary);
        parent.retire(Instant::now(), last.primary);
        let primary = child.unused_ssrc(None).unwrap();
        let pair = Binding {
            primary,
            repair: Some(child.unused_ssrc(Some(primary)).unwrap()),
            profile: Profile::Av1,
        };
        assert_eq!(
            parent.install(Instant::now(), Direction::Send, pair),
            Err(Error::Exhausted)
        );
        assert!(parent.exhausted());
        assert_eq!(
            child
                .allocate(Instant::now(), Profile::Opus, false)
                .unwrap_err(),
            Error::Exhausted
        );
        assert!(child.exhausted());
    }
}

#[test]
fn receiver_partition_pair_install_is_atomic_and_retirement_terminal() {
    let mut rx = association(Role::Server, Budget::MAX);
    for primary in [0, 1, 2, 0x8000_0000, 0x8000_0001, u32::MAX] {
        assert_eq!(
            rx.install(
                Instant::now(),
                Direction::Receive,
                Binding { primary, ..BINDING }
            ),
            Err(Error::Binding)
        );
    }
    assert_eq!(
        rx.install(Instant::now(), Direction::Send, BINDING),
        Err(Error::Binding)
    );
    rx.install(Instant::now(), Direction::Receive, BINDING)
        .unwrap();
    rx.retire(Instant::now(), BINDING.primary);
    assert_eq!(
        rx.install(Instant::now(), Direction::Receive, BINDING),
        Err(Error::Binding)
    );
    let fresh = Binding {
        primary: 0x8000_0002,
        ..BINDING
    };
    assert_eq!(
        rx.install(Instant::now(), Direction::Receive, fresh),
        Err(Error::Binding)
    );
    rx.install(
        Instant::now(),
        Direction::Receive,
        Binding {
            repair: None,
            ..fresh
        },
    )
    .unwrap();
    assert_eq!(rx.receive.entries.len(), 3);
}

#[test]
fn primary_and_repair_share_a_key_but_not_a_sequence_or_replay_window() {
    for ceiling in [512, 1232] {
        let budget = Budget::new(ceiling).unwrap();
        let mut tx = association(Role::Client, budget);
        let mut rx = association(Role::Server, budget);
        tx.install(Instant::now(), Direction::Send, BINDING)
            .unwrap();
        rx.install(Instant::now(), Direction::Receive, BINDING)
            .unwrap();
        for id in [BINDING.primary, u32::MAX] {
            tx.send.seed(NonZeroU32::new(id).unwrap(), 65535);
        }
        for index in [65535, 65536] {
            for (osn, overhead) in [(None, 40), (Some(65_535), 42)] {
                let payload = vec![0xa5; budget.bytes() - overhead];
                let oversized = vec![0xa5; payload.len() + 1];
                assert!(matches!(
                    tx.seal_rtp(Instant::now(), BINDING.primary, original(&oversized), osn),
                    Err(Error::Protection(SrtpError::OutputTooLarge))
                ));
                let sealed = tx
                    .seal_rtp(Instant::now(), BINDING.primary, original(&payload), osn)
                    .unwrap();
                assert_eq!(sealed.bytes.len(), budget.bytes());
                assert_eq!(sealed.index, index);
                assert!(
                    rx.open_rtp(Instant::now(), "[::1]:5001".parse().unwrap(), &sealed.bytes)
                        .is_err()
                );
                let mut bad = sealed.bytes.clone();
                *bad.last_mut().unwrap() ^= 1;
                assert!(rx.open_rtp(Instant::now(), rx.peer(), &bad).is_err());
                let opened = rx
                    .open_rtp(Instant::now(), rx.peer(), &sealed.bytes)
                    .unwrap();
                assert_eq!(opened.index, index);
                let (packet, wire) = BINDING.decode(budget, &opened.bytes).unwrap();
                assert_eq!(packet, original(&payload));
                assert_eq!(wire.osn, osn);
                assert!(matches!(
                    rx.open_rtp(Instant::now(), rx.peer(), &sealed.bytes),
                    Err(Error::Protection(SrtpError::Replay))
                ));
            }
        }
        assert_eq!(tx.sent, 4);
        let late = tx
            .seal_rtp(Instant::now(), BINDING.primary, original(b"late"), None)
            .unwrap();
        tx.retire(Instant::now(), BINDING.primary);
        rx.retire(Instant::now(), BINDING.primary);
        assert!(rx.open_rtp(Instant::now(), rx.peer(), &late.bytes).is_err());
        assert!(
            tx.seal_rtp(Instant::now(), BINDING.primary, original(b"late"), None)
                .is_err()
        );
    }
}

#[test]
fn srtcp_uses_the_full_provisioned_ceiling_and_rejects_failed_authentication() {
    for ceiling in [512, 1232] {
        let budget = Budget::new(ceiling).unwrap();
        let mut tx = association(Role::Client, budget);
        let mut rx = association(Role::Server, budget);
        // Leading RR, SDES CNAME and one CCFB range. Leave one byte less
        // room than the protected compound requires on the smaller leg.
        let mut report = vec![0x81, 201, 0, 7, 0, 0, 0, 1, 0, 0, 0, 2];
        report.resize(32, 0);
        report.extend_from_slice(&[0x81, 202, 0, 2, 0, 0, 0, 1, 1, 1, b'x', 0]);
        let ccfb_bytes = ceiling - 20 - 44;
        report.extend_from_slice(&[0x8b, 205]);
        report.extend_from_slice(&(ccfb_bytes / 4 - 1).to_be_bytes());
        report.extend_from_slice(&[0, 0, 0, 1, 0, 0, 0, 2, 0, 0]);
        report.extend_from_slice(&((ccfb_bytes - 20) / 2).to_be_bytes());
        report.resize(budget.bytes() - 20, 0);
        if ceiling > 512 {
            let mut small = association(Role::Client, Budget::new(ceiling - 1).unwrap());
            assert!(matches!(
                small.seal_rtcp(&report),
                Err(Error::Protection(SrtpError::OutputTooLarge))
            ));
        }
        let first = tx.seal_rtcp(&report).unwrap();
        assert!(first.bytes.ends_with(&0x8000_0000u32.to_be_bytes()));
        assert_eq!(first.bytes.len(), budget.bytes());
        let later = tx.seal_rtcp(&report).unwrap();
        let mut corrupt = later.bytes.clone();
        corrupt[9] ^= 1;
        assert!(rx.open_rtcp(Instant::now(), rx.peer(), &corrupt).is_err());
        assert_eq!(rx.received_reports, 0);
        let opened = rx
            .open_rtcp(Instant::now(), rx.peer(), &later.bytes)
            .unwrap();
        assert_eq!(opened.bytes, report);
        assert_eq!(opened.index, 1);
        assert!(
            rx.open_rtcp(Instant::now(), rx.peer(), &later.bytes)
                .is_err()
        );
        assert_eq!(rx.received_reports, 1);
    }
}

mod congestion;
mod correlation;
mod history;
mod picture;
mod reports;
mod statistics;

#[test]
fn committed_protection_attempts_exhaust_the_whole_direction() {
    let rr = [
        0x80, 201, 0, 1, 0, 0, 0, 1, 0x81, 202, 0, 2, 0, 0, 0, 1, 1, 1, b'x', 0,
    ];
    let mut tx = association(Role::Client, Budget::MAX);
    tx.install(Instant::now(), Direction::Send, BINDING)
        .unwrap();
    tx.sent = MAX_SRTP_INDEX - 2;
    let first = tx
        .seal_rtp(Instant::now(), BINDING.primary, original(b"first"), None)
        .unwrap();
    let repair = tx
        .seal_rtp(
            Instant::now(),
            BINDING.primary,
            original(b"first"),
            Some(u16::try_from(first.index).unwrap()),
        )
        .unwrap();
    drop(repair);
    assert!(tx.exhausted());
    assert!(matches!(tx.seal_rtcp(&rr), Err(Error::Exhausted)));
    let mut tx = association(Role::Client, Budget::MAX);
    tx.install(Instant::now(), Direction::Send, BINDING)
        .unwrap();
    tx.send.seed(
        NonZeroU32::new(BINDING.primary).unwrap(),
        MAX_SRTP_INDEX - 1,
    );
    let last = tx
        .seal_rtp(Instant::now(), BINDING.primary, original(b"last"), None)
        .unwrap();
    assert_eq!(last.index, MAX_SRTP_INDEX - 1);
    assert!(tx.exhausted());
    assert!(matches!(tx.seal_rtcp(&rr), Err(Error::Exhausted)));
    let mut tx = association(Role::Client, Budget::MAX);
    tx.install(Instant::now(), Direction::Send, BINDING)
        .unwrap();
    tx.crypto.tx_rtcp_packets = MAX_SRTCP_PACKETS;
    assert!(matches!(
        tx.seal_rtp(Instant::now(), BINDING.primary, original(b"next"), None),
        Err(Error::Exhausted)
    ));
}
