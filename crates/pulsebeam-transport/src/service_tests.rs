use super::*;
use crate::tests::Pair;

#[test]
fn dtls_feedback_commits_the_receiver_report_only_on_socket_acceptance() {
    let mut pair = Pair::new(false);
    pair.connect();
    let arrival = Duration::from_nanos(pair.now.0);
    let first = feedback::PacketId(0);
    pair.b
        .receiver
        .observe(
            EPOCH,
            feedback::Receipt {
                space: SPACE,
                packet: first,
                arrived_at: arrival,
                ecn: None,
                tag: 0,
            },
        )
        .unwrap();
    let due = arrival + pair.b.health.feedback_interval;
    let original = pair.b.receiver.report(due).unwrap();
    assert!(pair.b.prepare_feedback(due).unwrap());
    assert_eq!(pair.b.receiver.report(due), Some(original));

    pair.b
        .poll(
            Time(u64::try_from(due.as_nanos()).unwrap()),
            256,
            |_| SendOutcome::Rejected,
            |_| {},
        )
        .unwrap();
    assert!(pair.b.receiver.report(due).is_none());
    let retry = due + pair.b.health.feedback_interval;
    let pending = pair.b.receiver.report(retry).unwrap();
    assert_eq!(pending.base, first);
    assert_eq!(pending.count, 1);

    pair.b
        .poll(
            Time(u64::try_from(retry.as_nanos()).unwrap()),
            256,
            |datagram| SendOutcome::Accepted {
                bytes: datagram.payload.len(),
            },
            |_| {},
        )
        .unwrap();
    assert!(pair.b.receiver.report(retry).is_none());
}
