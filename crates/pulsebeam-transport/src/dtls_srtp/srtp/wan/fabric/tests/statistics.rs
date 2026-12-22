use super::*;
use pulsebeam_core::{packet::RtcpCompound, rtcp::ReportBlock};
use std::time::Duration;

fn pair(binding: Binding) -> (Association, Association) {
    let mut tx = association(Role::Client, Budget::MAX);
    let mut rx = association(Role::Server, Budget::MAX);
    tx.install(Instant::now(), Direction::Send, binding)
        .unwrap();
    rx.install(Instant::now(), Direction::Receive, binding)
        .unwrap();
    tx.send.seed(NonZeroU32::new(binding.primary).unwrap(), 100);
    (tx, rx)
}

#[test]
fn startup_loss_and_ongoing_displacement_use_separate_authenticated_limits() {
    let now = Instant::now();
    let id = BINDING.primary;
    let report = |tx: &mut Association, rx: &mut Association, packets| {
        let clear = pulsebeam_core::rtcp::SenderInfo {
            seconds: 1,
            fraction: 0,
            timestamp: 0,
            packets,
            octets: 0,
        }
        .compound(id, &[], &tx.cname)
        .unwrap();
        let wire = tx.seal_rtcp(&clear).unwrap();
        rx.open_rtcp(now, rx.peer(), &wire.bytes)
            .unwrap()
            .stalled_source
    };
    let send = |tx: &mut Association, rx: &mut Association, index| {
        tx.send.seed(NonZeroU32::new(id).unwrap(), index);
        let packet = tx.seal_primary(now, id, original(b"payload")).unwrap();
        rx.open_rtp(now, rx.peer(), &packet.bytes)
    };
    let (mut tx, mut rx) = pair(BINDING);
    assert_eq!(report(&mut tx, &mut rx, 32767), None);
    assert_eq!(send(&mut tx, &mut rx, 32767 + 32767).unwrap().index, 65534);
    assert_eq!(report(&mut tx, &mut rx, 32768), None);
    assert_eq!(send(&mut tx, &mut rx, 65534 + 32767).unwrap().index, 98301);
    assert_eq!(report(&mut tx, &mut rx, 65535), None);
    assert_eq!(report(&mut tx, &mut rx, 65535 + 32767), None);
    assert_eq!(report(&mut tx, &mut rx, 65535 + 32767), None);
    assert!(send(&mut tx, &mut rx, 98301 + 32769).is_err());
    assert_eq!(report(&mut tx, &mut rx, 65535 + 32769), Some(id));

    let (mut tx, mut rx) = pair(BINDING);
    assert_eq!(report(&mut tx, &mut rx, 32768), None);
    assert!(send(&mut tx, &mut rx, 65536).is_err());
    assert_eq!(report(&mut tx, &mut rx, 65536), None);
    assert_eq!(report(&mut tx, &mut rx, 65537), Some(id));
}

fn block(bytes: &[u8]) -> ReportBlock {
    RtcpCompound::parse(bytes)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .receiver_report()
        .unwrap()
        .unwrap()
        .reports()
        .next()
        .unwrap()
}

#[test]
fn independent_sender_counts_and_clocks_include_osn_but_not_rtp_headers() {
    let start = Instant::now();
    let at = start + Duration::from_millis(100);
    let ntp = 0x0123_4567_89ab_cdef;
    for (profile, advance) in [(Profile::Opus, 4800), (Profile::Av1, 9000)] {
        let binding = Binding { profile, ..BINDING };
        let (mut tx, mut rx) = pair(binding);
        let primary = binding.primary;
        let repair = binding.repair.unwrap();
        assert!(tx.seal_sender_report(start, ntp, primary, &[]).is_err());
        let packet = Original {
            profile,
            timestamp: u32::MAX - 800,
            ..original(b"abc")
        };
        tx.seal_rtp(start, primary, packet, None).unwrap();
        tx.seal_rtp(start, primary, packet, Some(100)).unwrap();
        tx.seal_rtp(
            at,
            primary,
            Original {
                timestamp: 123,
                ..packet
            },
            None,
        )
        .unwrap();
        for (ssrc, packets, octets) in [(primary, 2u32, 6u32), (repair, 1, 5)] {
            let wire = tx.seal_sender_report(at, ntp, ssrc, &[]).unwrap();
            let opened = rx.open_rtcp(at, rx.peer(), &wire.bytes).unwrap();
            let mut compound = RtcpCompound::parse(&opened.bytes).unwrap();
            let sr = compound
                .next()
                .unwrap()
                .unwrap()
                .sender_report()
                .unwrap()
                .unwrap();
            assert_eq!(sr.sender_ssrc(), ssrc);
            assert_eq!(
                (sr.ntp_seconds(), sr.ntp_fraction()),
                (0x0123_4567, 0x89ab_cdef)
            );
            assert_eq!(sr.rtp_timestamp(), packet.timestamp.wrapping_add(advance));
            assert_eq!(&opened.bytes[20..24], &packets.to_be_bytes());
            assert_eq!(&opened.bytes[24..28], &octets.to_be_bytes());
            let sdes = compound.next().unwrap().unwrap().sdes().unwrap().unwrap();
            let chunk = sdes.chunks().next().unwrap();
            assert_eq!(chunk.ssrc(), ssrc);
            assert_eq!(chunk.items().next().unwrap().value(), tx.cname);
        }
        tx.retire(Instant::now(), primary);
        for id in [primary, repair] {
            assert!(tx.seal_sender_report(at, ntp, id, &[]).is_err());
        }
    }
}

#[test]
fn reception_intervals_survive_replay_reordered_sr_and_delayed_nack() {
    let start = Instant::now();
    let at = start + Duration::from_millis(16);
    let later = at + Duration::from_millis(500);
    let (mut tx, mut rx) = pair(BINDING);
    let id = BINDING.primary;
    let mut send = || tx.seal_rtp(start, id, original(b"abc"), None).unwrap();
    let first = send();
    let held = send();
    let third = send();
    rx.open_rtp(start, rx.peer(), &first.bytes).unwrap();
    assert!(rx.open_rtp(at, rx.peer(), &first.bytes).is_err());
    rx.open_rtp(at, rx.peer(), &third.bytes).unwrap();
    let old = tx
        .seal_sender_report(start, 0x9999_8888_7777_6666, id, &[])
        .unwrap();
    let fresh = tx
        .seal_sender_report(at, 0x0123_4567_89ab_cdef, id, &[])
        .unwrap();
    rx.open_rtcp(at, rx.peer(), &fresh.bytes).unwrap();
    rx.open_rtcp(later, rx.peer(), &old.bytes).unwrap();
    assert!(
        rx.seal_regular(later, 0, rx.reporter(), false, &[id, id])
            .is_err()
    );
    let rr = rx
        .seal_regular(later, 0, rx.reporter(), false, &[id])
        .unwrap();
    let opened = tx.open_rtcp(later, tx.peer(), &rr.bytes).unwrap();
    let report = block(&opened.bytes);
    assert_eq!(
        report,
        ReportBlock {
            ssrc: id,
            highest_sequence: 102,
            jitter: 90,
            fraction_lost: 85,
            cumulative_lost: 1,
            last_sender_report: 0x4567_89ab,
            delay_since_last_sender_report: 32768
        }
    );
    let nack = rx.seal_nack(later, id, &[101]).unwrap().packet.unwrap();
    let opened = tx.open_rtcp(later, tx.peer(), &nack.bytes).unwrap();
    assert_eq!(
        block(&opened.bytes),
        ReportBlock {
            fraction_lost: 0,
            ..report
        }
    );
    assert_eq!(
        opened.feedback,
        [Feedback::Nack {
            ssrc: id,
            index: 101
        }]
    );
    rx.open_rtp(later, rx.peer(), &held.bytes).unwrap();
    let rr = rx
        .seal_regular(later, 0, rx.reporter(), false, &[id])
        .unwrap();
    let opened = tx.open_rtcp(later, tx.peer(), &rr.bytes).unwrap();
    let report = block(&opened.bytes);
    assert_eq!(
        (
            report.highest_sequence,
            report.fraction_lost,
            report.cumulative_lost
        ),
        (102, 0, 0)
    );
    rx.retire(Instant::now(), id);
    assert!(
        rx.seal_regular(later, 0, rx.reporter(), false, &[id])
            .is_err()
    );
}
