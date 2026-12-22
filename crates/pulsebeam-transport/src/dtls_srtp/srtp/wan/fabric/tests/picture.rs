use super::*;
use pulsebeam_core::{packet::RtcpCompound, rtcp};
use std::time::Duration;

const FIR: Picture = Picture {
    primary: BINDING.primary,
    need: Need::Refresh,
};
const PLI: Picture = Picture {
    need: Need::Loss,
    ..FIR
};

fn pair() -> (Association, Association) {
    let mut tx = association(Role::Client, Budget::MAX);
    let mut rx = association(Role::Server, Budget::MAX);
    let now = Instant::now();
    tx.install(now, Direction::Send, BINDING).unwrap();
    rx.install(now, Direction::Receive, BINDING).unwrap();
    (tx, rx)
}

fn receive(tx: &mut Association, rx: &mut Association, now: Instant) -> (Instant, Control) {
    let mut now = now;
    for _ in 0..12 {
        now = now.max(rx.control_deadline(now).unwrap());
        if let Some(wire) = rx.poll_control(now, 0).unwrap().packet {
            let report = tx.open_rtcp(now, tx.peer(), &wire.bytes).unwrap();
            if !report.pictures.is_empty() {
                return (now, report);
            }
        }
    }
    panic!("no picture feedback");
}

#[test]
fn one_shot_commands_wrap_and_suppress_from_send_not_enqueue() {
    let (mut tx, mut rx) = pair();
    let start = Instant::now();
    assert!(!tx.request_picture(start, FIR));
    for (attempt, expected) in [255, 0].into_iter().enumerate() {
        let at = start + Duration::from_secs(4 * attempt as u64);
        assert!(rx.request_picture(at, FIR));
        assert!(rx.request_picture(at, FIR));
        let (sent, report) = receive(&mut tx, &mut rx, at + Duration::from_millis(25));
        assert_eq!(report.pictures, [FIR]);
        let packet = RtcpCompound::parse(&report.bytes)
            .unwrap()
            .last()
            .unwrap()
            .unwrap();
        let entry = packet.fir().unwrap().unwrap().entries().next().unwrap();
        assert_eq!(
            (entry.ssrc(), entry.sequence_number()),
            (FIR.primary, expected)
        );
        assert!(!rx.picture_pending(FIR));
        assert!(!rx.request_picture(sent + Duration::from_millis(999), FIR));
        assert!(rx.request_picture(sent + Duration::from_millis(999), PLI));
        let (_, report) = receive(&mut tx, &mut rx, sent + Duration::from_millis(999));
        assert_eq!(report.pictures, [PLI]);
        assert!(!rx.picture_pending(FIR));
    }
}

#[test]
fn reordered_picture_commands_do_not_supersede_snapshots_or_each_other() {
    let (mut tx, mut rx) = pair();
    let now = Instant::now();
    let id = rx.reporter();
    let mut seal = |sequence| {
        let mut bytes = rx.receiver_compound(id, &[]).unwrap();
        match sequence {
            None => bytes.extend(rtcp::pli(id, FIR.primary)),
            Some(n) => bytes.extend(rtcp::fir(id, FIR.primary, n)),
        }
        rx.seal_rtcp(&bytes).unwrap().bytes
    };
    let oldest = seal(Some(254));
    let loss = seal(None);
    let refresh = seal(Some(255));
    let mut open = |wire: &[u8]| tx.open_rtcp(now, tx.peer(), wire).map(|c| c.pictures);
    assert_eq!(open(&refresh).unwrap(), [FIR]);
    assert_eq!(open(&loss).unwrap(), [PLI]);
    assert!(open(&oldest).unwrap().is_empty());
    assert!(matches!(
        open(&loss),
        Err(Error::Protection(SrtpError::Replay))
    ));
    assert!(open(&seal(Some(255))).unwrap().is_empty());
    assert_eq!(open(&seal(Some(0))).unwrap(), [FIR]);
    assert_eq!(tx.last_snapshot, None);
}

#[test]
fn duplicate_commands_retired_targets_and_non_video_do_not_propagate() {
    let (mut tx, mut rx) = pair();
    let now = Instant::now();
    for (sequence, count) in [(8, 1), (8, 0), (9, 1)] {
        let id = rx.reporter();
        let mut bytes = rx.receiver_compound(id, &[]).unwrap();
        bytes.extend(rtcp::fir(id, FIR.primary, sequence));
        bytes.extend(rtcp::fir(id, BINDING.repair.unwrap(), 4));
        let wire = rx.seal_rtcp(&bytes).unwrap();
        let control = tx.open_rtcp(now, tx.peer(), &wire.bytes).unwrap();
        assert_eq!(control.pictures.len(), count);
    }
    assert!(rx.request_picture(now, FIR));
    rx.cancel_picture(FIR);
    assert!(!rx.picture_pending(FIR));
    assert!(rx.request_picture(now, FIR));
    rx.retire(now, FIR.primary);
    assert!(!rx.picture_pending(FIR));
    let audio = rx.allocate(now, Profile::Opus, false).unwrap();
    assert!(!rx.request_picture(
        now,
        Picture {
            primary: audio.primary,
            ..PLI
        }
    ));
}

#[test]
fn suppression_uses_report_round_trip_without_remote_processing_time() {
    let (mut tx, mut rx) = pair();
    let start = Instant::now();
    let id = FIR.primary;
    let media = tx.seal_primary(start, id, original(b"sample")).unwrap();
    let sr = tx
        .seal_sender_report(start, 0x1234_5678_9abc_def0, id, &[])
        .unwrap();
    let arrived = start + Duration::from_millis(10);
    rx.open_rtp(arrived, rx.peer(), &media.bytes).unwrap();
    rx.open_rtcp(arrived, rx.peer(), &sr.bytes).unwrap();
    let rr = rx
        .seal_regular(
            arrived + Duration::from_millis(250),
            0,
            rx.reporter(),
            false,
            &[id],
        )
        .unwrap();
    let now = start + Duration::from_millis(280);
    tx.open_rtcp(now, tx.peer(), &rr.bytes).unwrap();
    let upstream = tx.allocate(now, Profile::Av1, false).unwrap();
    let request = Picture {
        primary: upstream.primary,
        ..FIR
    };
    assert!(tx.request_picture(now, request));
    tx.seal_picture(now, request).unwrap();
    assert!(!tx.request_picture(now + Duration::from_millis(29), request));
    assert!(tx.request_picture(now + Duration::from_millis(30), request));
}
