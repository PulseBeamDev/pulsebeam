use super::*;
use std::{
    num::NonZeroU64,
    time::{Duration, Instant},
};

use handoff::{Dropped, PrepareError, SocketOutcome, Submission};
use path::{Binding, Path};
use pulsebeam_dtls::Role;

const PROFILE: SrtpProfile = SrtpProfile::AEAD_AES_256_GCM;
const SSRC: NonZeroU32 = NonZeroU32::new(0x0506_0708).unwrap();
const REPORTER: NonZeroU32 = NonZeroU32::new(0x0a0b_0c0d).unwrap();
const LIMITS: Limits = Limits {
    packet_budget: pulsebeam_core::fabric::canonical::Budget::MAX,
    active_bindings: 1,
    epoch_bindings: 2,
};

#[test]
fn receive_admission_retired_ssrc_keeps_terminal_fence() {
    let stream = NonZeroU32::new(7).unwrap();
    let next = NonZeroU32::new(11).unwrap();
    let third = NonZeroU32::new(13).unwrap();
    let mut receive = Windows::default();
    assert_eq!(receive.install(stream, Direction::Receive, LIMITS), Ok(()));
    assert_eq!(
        receive.admit_receive(stream.get(), 10, |_| Err::<(), _>(SrtpError::Crypto)),
        Err(Error::Protection(SrtpError::Crypto))
    );
    assert_eq!(
        receive.admit_receive(stream.get(), 10, |_| Ok(())),
        Ok((10, ()))
    );
    assert_eq!(
        receive.admit_receive::<()>(stream.get(), 10, |_| panic!("already committed")),
        Err(Error::Protection(SrtpError::Replay))
    );
    assert_eq!(
        receive.install(next, Direction::Receive, LIMITS),
        Err(Error::Exhausted)
    );

    receive.retire(stream);
    receive.retire(stream);
    assert!(matches!(receive.entries.get(&stream.get()), Some(None)));
    assert_eq!(
        receive.install(stream, Direction::Receive, LIMITS),
        Err(Error::Binding)
    );
    assert_eq!(receive.install(next, Direction::Receive, LIMITS), Ok(()));
    // A delayed, previously unseen counter is fenced, not just a duplicate.
    for sequence in [9, 10] {
        assert_eq!(
            receive.admit_receive::<()>(stream.get(), sequence, |_| panic!("retired stream")),
            Err(Error::Binding)
        );
        assert_eq!(
            receive.admit_receive(next.get(), sequence, |_| Ok(())),
            Ok((u64::from(sequence), ()))
        );
    }
    receive.retire(next);
    assert_eq!(
        receive.install(third, Direction::Receive, LIMITS),
        Err(Error::Exhausted)
    );
}

fn peers() -> (Protector, Protector) {
    let provider = str0m::crypto::from_feature_flags();
    let mut exporter = vec![0x17; PROFILE.keying_material_len()];
    exporter[0] = 0x90;
    let tx = Protector::new(&exporter, PROFILE, true, &provider, LIMITS).unwrap();
    let rx = Protector::new(&exporter, PROFILE, false, &provider, LIMITS).unwrap();
    (tx, rx)
}

fn rtp(sequence: u16, ssrc: NonZeroU32, bytes: usize) -> Vec<u8> {
    let [hi, lo] = sequence.to_be_bytes();
    let [a, b, c, d] = ssrc.get().to_be_bytes();
    let mut plaintext = vec![0x80, 0xe6, hi, lo, 1, 2, 3, 4, a, b, c, d];
    plaintext.resize(bytes, 0x61);
    plaintext
}

fn hex(text: &str) -> Vec<u8> {
    let (pairs, tail) = text.as_bytes().as_chunks::<2>();
    assert!(tail.is_empty());
    pairs
        .iter()
        .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
        .collect()
}

#[test]
fn independent_exporter_vectors_pin_sparse_rtp_and_srtcp_layout() {
    // RFC 3711/7714 AES-CM KDF and AEAD vectors from an independent OpenSSL
    // implementation with exporter input 00..57, not already-derived keys.
    let exporter: Vec<u8> = (0..88).collect();
    let provider = str0m::crypto::from_feature_flags();
    let limits = Limits {
        packet_budget: pulsebeam_core::fabric::canonical::Budget::MAX,
        active_bindings: 4,
        epoch_bindings: 4,
    };
    let mut tx = Protector::new(&exporter, PROFILE, true, &provider, limits).unwrap();
    let mut rx = Protector::new(&exporter, PROFILE, false, &provider, limits).unwrap();
    for (ssrc, clear, sealed) in [
        (
            0x05060708,
            "80e6800001020304050607086588",
            "80e68000010203040506070855a76d02cd5fb8dff93ea5248d2172314a2e",
        ),
        (
            0x05060709,
            "80e6ffff01020304050607096588",
            "80e6ffff0102030405060709360f7bf195541490de699685029b380a4c76",
        ),
        (
            0x0506070a,
            "80e60000000000000506070a50440100000000000000000000000001000000000000",
            "80e60000000000000506070a1161f4d7c677408f1574636335dc5be734015f2eba6de776a72f89aace3ffb745134d527e36e",
        ),
    ] {
        let ssrc = NonZeroU32::new(ssrc).unwrap();
        tx.install(Direction::Send, ssrc).unwrap();
        rx.install(Direction::Receive, ssrc).unwrap();
        let clear = hex(clear);
        let sealed = hex(sealed);
        tx.send
            .seed(ssrc, u64::from(u16::from_be_bytes([clear[2], clear[3]])));
        assert_eq!(tx.seal_rtp(&mut clear.clone()).unwrap().0, sealed);
        assert_eq!(rx.open_rtp(&sealed), Ok(clear));
    }
    let feedback = hex("8bcd00050a0b0c0d05060708000100018000000000000000");
    for (index, sealed) in [
        (
            0,
            "8bcd00050a0b0c0d6654a1283aaa057c27650e25c0107d4b16febac27634a999d4ae05db4b1af94980000000",
        ),
        (
            1,
            "8bcd00050a0b0c0d5e3b96a5aa4cdc9bd443031fc752a90a492e26fa9088107119928e6bcc49a5b780000001",
        ),
    ] {
        let sealed = hex(sealed);
        assert_eq!(tx.crypto.test_rtcp_packets(), index);
        assert_eq!(tx.crypto.protect_rtcp(&feedback, None), Ok(sealed.clone()));
        assert_eq!(rx.crypto.unprotect_rtcp(&sealed), Ok(feedback.clone()));
    }
    {
        use sha2::{Digest, Sha256};
        let ssrc = NonZeroU32::new(0x0506070b).unwrap();
        tx.install(Direction::Send, ssrc).unwrap();
        tx.send.seed(ssrc, 0x8000);
        for (seq, len, wire, digest) in [
            (
                0x8000,
                1199,
                1215,
                "659c08eb5163ca2c602e0cbc40a80b34a7a2383fab793991fea2b5563dc47302",
            ),
            (
                0x8001,
                1200,
                1216,
                "22a75b69222e9c4ad74723cff0cb8836046115218beadd6123b2345cd5bc9ff5",
            ),
        ] {
            let mut plain = rtp(seq, ssrc, len);
            plain[1] = 0x66;
            let sealed = tx.seal_rtp(&mut plain.clone()).unwrap().0;
            assert_eq!(sealed.len(), wire);
            assert_eq!(&Sha256::digest(&sealed)[..], hex(digest));
        }
    }
}

#[test]
fn rollover_and_late_packets_share_one_authenticated_replay_context() {
    let (mut tx, mut rx) = peers();
    assert_eq!(tx.seal_rtp(&mut rtp(0, SSRC, 14)), Err(Error::Binding));
    tx.install(Direction::Send, SSRC).unwrap();
    tx.send.seed(SSRC, 65534);
    let mut seal = || tx.seal_rtp(&mut rtp(0, SSRC, 14)).unwrap().0;
    let first = seal();
    let late = seal();
    let wrapped = seal();
    assert_eq!(rx.open_rtp(&first), Err(Error::Binding));
    rx.install(Direction::Receive, SSRC).unwrap();
    let mut wrong = first.clone();
    wrong[6] ^= 1;
    assert_eq!(rx.open_rtp(&wrong), Err(SrtpError::Crypto.into()));
    assert_eq!(rx.open_rtp(&first), Ok(rtp(65534, SSRC, 14)));
    assert_eq!(rx.open_rtp(&wrapped), Ok(rtp(0, SSRC, 14)));
    assert_eq!(rx.open_rtp(&late), Ok(rtp(65535, SSRC, 14)));
    assert_eq!(rx.open_rtp(&late), Err(SrtpError::Replay.into()));
    assert_eq!(tx.send.sent_index(SSRC.get(), 0xffff), Some(65535));
    assert_eq!(tx.send.sent_index(SSRC.get(), 0), Some(65536));
    // Half-cycle displacement cannot be authenticated by guessing an ROC.
    tx.send.seed(SSRC, 65536 + 32768);
    let (ambiguous, _) = tx.seal_rtp(&mut rtp(0, SSRC, 14)).unwrap();
    assert_eq!(rx.open_rtp(&ambiguous), Err(Error::Binding));
    assert_eq!(rx.receive.received_index(SSRC.get(), 0), Some(65536));
}

#[test]
fn rtp_protected_envelope_and_epoch_limits_do_not_reuse_ssrcs() {
    let (mut tx, mut rx) = peers();
    tx.install(Direction::Send, SSRC).unwrap();
    tx.send.seed(SSRC, 65534);
    rx.install(Direction::Receive, SSRC).unwrap();
    assert_eq!(
        tx.seal_rtp(&mut rtp(0xffff, SSRC, 1217)),
        Err(SrtpError::OutputTooLarge.into())
    );
    for (sequence, plaintext_bytes, wire_bytes) in [(0xfffe, 1215, 1231), (0xffff, 1216, 1232)] {
        let mut plaintext = rtp(sequence, SSRC, plaintext_bytes);
        // A one-word RFC 8285 extension is authenticated as part of the
        // header, but the envelope still counts every header byte.
        plaintext[0] |= 0x10;
        plaintext[12..20].copy_from_slice(&[0xbe, 0xde, 0, 1, 0x22, 0xc0, 0, 0]);
        let sealed = tx.seal_rtp(&mut plaintext.clone()).unwrap().0;
        assert_eq!(sealed.len(), wire_bytes);
        assert!(40 + 8 + sealed.len() <= 1280);
        assert_eq!(sealed[..20], plaintext[..20]);
        let mut oversize = sealed.clone();
        oversize.resize(1233, 0);
        assert_eq!(
            rx.open_rtp(&oversize),
            Err(SrtpError::OutputTooLarge.into())
        );
        assert_eq!(rx.open_rtp(&sealed), Ok(plaintext));
    }
    let next = SSRC.saturating_add(1);
    assert_eq!(tx.install(Direction::Send, next), Err(Error::Exhausted));
    tx.retire(Direction::Send, SSRC);
    assert_eq!(tx.install(Direction::Send, SSRC), Err(Error::Binding));
    tx.install(Direction::Send, next).unwrap();
    rx.install(Direction::Send, next).unwrap(); // Other key direction.
    assert_eq!(tx.seal_rtp(&mut rtp(0xffff, SSRC, 14)), Err(Error::Binding));
    rx.retire(Direction::Receive, SSRC);
    rx.install(Direction::Receive, next).unwrap();
    tx.send.seed(next, 0);
    let first = rtp(0, next, 14);
    assert_eq!(
        rx.open_rtp(&tx.seal_rtp(&mut first.clone()).unwrap().0),
        Ok(first)
    );
    tx.retire(Direction::Send, next);
    assert_eq!(
        tx.install(Direction::Send, next.saturating_add(1)),
        Err(Error::Exhausted)
    );
}

#[test]
fn feedback_codec_matches_the_wan_vector_and_rejects_invalid_blocks() {
    use feedback::Report;
    use pulsebeam_core::rtcp::ccfb::{self, ArrivalOffset, Status};

    let plaintext = hex("8bcd00060a0b0c0d0506070880000003c0020000e000000012345678");
    let metrics = [
        Status::Received {
            ecn: 2,
            arrival_offset: ArrivalOffset::Ticks(2),
        },
        Status::NotReceived,
        Status::Received {
            ecn: 3,
            arrival_offset: ArrivalOffset::Ticks(0),
        },
    ];
    assert_eq!(
        ccfb::encode(
            REPORTER.get(),
            SSRC.get(),
            0x8000,
            0x12345678,
            metrics.len(),
            metrics.into_iter().enumerate()
        ),
        Ok(plaintext.clone())
    );
    let report =
        Report::parse(pulsebeam_core::packet::RtcpPacket::parse(&plaintext).unwrap()).unwrap();
    assert_eq!(
        (report.ssrc, report.begin, report.timestamp),
        (SSRC, 0x8000, 0x12345678)
    );
    assert!(report.metrics().eq(metrics));
    for (ecn, arrival_offset) in [
        (4, ArrivalOffset::Ticks(1)),
        (0, ArrivalOffset::Ticks(0x1ffe)),
    ] {
        assert!(
            ccfb::encode(
                REPORTER.get(),
                SSRC.get(),
                0,
                1,
                1,
                std::iter::once((
                    0,
                    Status::Received {
                        ecn,
                        arrival_offset
                    }
                ))
            )
            .is_err()
        );
    }
    for (offset, byte) in [(15, 0), (19, 1), (23, 1)] {
        let mut malformed = plaintext.clone();
        malformed[offset] = byte;
        assert!(matches!(
            Report::parse(pulsebeam_core::packet::RtcpPacket::parse(&malformed).unwrap()),
            Err(SrtpError::InvalidPacket)
        ));
    }
    for begin in [0x7fffu16, 0xffff] {
        let mut crossing = plaintext.clone();
        crossing[12..14].copy_from_slice(&begin.to_be_bytes());
        assert!(
            Report::parse(pulsebeam_core::packet::RtcpPacket::parse(&crossing).unwrap()).is_ok()
        );
    }
}

#[test]
fn control_and_reports_share_indexes_but_not_replay_windows() {
    use app::App;
    let (mut tx, mut rx) = peers();
    let mut out = [0; 24];
    let reply = App::Reply(NonZeroU64::MIN);
    for wrong in [SSRC, tx.remote.control, tx.local.reporter] {
        let plaintext = reply.encode(wrong, &mut out, PacketBudget::MAX).unwrap();
        assert_eq!(tx.seal_rtcp(plaintext), Err(Error::Binding));
        let sealed = tx.crypto.protect_rtcp(plaintext, None).unwrap();
        assert_eq!(rx.open_rtcp(&sealed), Err(Error::Binding));
    }
    let plaintext = reply
        .encode(tx.local.control, &mut out, PacketBudget::MAX)
        .unwrap();
    let index = tx.crypto.test_rtcp_packets();
    let control = tx.seal_rtcp(plaintext).unwrap();
    let feedback = pulsebeam_core::rtcp::ccfb::encode(
        tx.local.reporter.get(),
        SSRC.get(),
        0,
        1,
        1,
        std::iter::empty(),
    )
    .unwrap();
    let mut mixed = feedback.clone();
    mixed.extend(plaintext);
    assert_eq!(tx.seal_rtcp(&mixed), Err(Error::Binding));
    let late = tx.seal_rtcp(&feedback).unwrap();
    for _ in 0..130 {
        let sealed = tx.seal_rtcp(plaintext).unwrap();
        rx.open_rtcp(&sealed).unwrap();
    }
    assert_eq!(rx.open_rtcp(&late), Ok((feedback.clone(), index + 1)));
    assert_eq!(rx.open_rtcp(&late), Err(SrtpError::Replay.into()));
    assert_eq!(rx.open_rtcp(&control), Err(SrtpError::Replay.into()));
    tx.crypto.tx_rtcp_packets = super::super::srtcp_tx::MAX_SRTCP_PACKETS;
    assert_eq!(tx.seal_rtcp(plaintext), Err(SrtpError::OutputFull.into()));
    assert_eq!(tx.seal_rtcp(&feedback), Err(SrtpError::OutputFull.into()));
}

#[test]
fn feedback_is_encrypted_authenticated_and_separately_bounded() {
    let (mut tx, mut rx) = peers();
    let mut plaintext = pulsebeam_core::rtcp::ccfb::encode(
        tx.local.reporter.get(),
        SSRC.get(),
        0x8000,
        1,
        feedback::MAX_METRICS,
        std::iter::empty(),
    )
    .unwrap();
    // SRTCP has a 16-byte tag plus a four-byte index, not the RTP trailer.
    let cap = 1180;
    let index_offset = 1196;
    assert_eq!(plaintext.len(), cap);
    let sealed = tx.seal_rtcp(&plaintext).unwrap();
    assert_eq!(sealed.len(), plaintext.len() + 20);
    assert_eq!(sealed.len(), 1200);
    let mut oversize = sealed.clone();
    oversize.push(0);
    assert_eq!(
        rx.open_rtcp(&oversize),
        Err(SrtpError::OutputTooLarge.into())
    );
    assert_eq!(sealed[..8], plaintext[..8]);
    assert_ne!(sealed[8..cap], plaintext[8..]);
    assert_eq!(sealed[index_offset] & 0x80, 0x80);
    let mut corrupt = sealed.clone();
    corrupt[index_offset] &= 0x7f;
    assert_eq!(rx.open_rtcp(&corrupt), Err(SrtpError::InvalidPacket.into()));
    corrupt[index_offset] |= 0x80;
    corrupt[12] ^= 1;
    assert_eq!(rx.open_rtcp(&corrupt), Err(SrtpError::Crypto.into()));
    assert_eq!(rx.open_rtcp(&sealed), Ok((plaintext.clone(), 0)));
    assert_eq!(rx.open_rtcp(&sealed), Err(SrtpError::Replay.into()));
    plaintext.resize(cap + 4, 0);
    plaintext[2..4].copy_from_slice(&u16::try_from(cap / 4).unwrap().to_be_bytes());
    assert_eq!(
        tx.seal_rtcp(&plaintext),
        Err(SrtpError::OutputTooLarge.into())
    );
    for id in [
        tx.local.control,
        tx.local.reporter,
        tx.remote.control,
        tx.remote.reporter,
    ] {
        for direction in [Direction::Send, Direction::Receive] {
            assert_eq!(tx.install(direction, id), Err(Error::Binding));
        }
    }
    tx.install(Direction::Send, NonZeroU32::new(MAX_MEDIA_SSRC).unwrap())
        .unwrap();
}

fn qualify(path: &mut Path, now: Instant) {
    let mut challenge = None;
    path.probe(now, |id| {
        challenge = Some(id);
        Ok(write::finish(
            (),
            MAX_DATAGRAM_BYTES,
            SocketOutcome::Accepted {
                bytes: MAX_DATAGRAM_BYTES,
            },
        ))
    })
    .unwrap();
    assert!(path.reply(now, challenge.unwrap()));
}

fn path(now: Instant) -> Path {
    Path::after_accept(
        Binding {
            epoch: NonZeroU64::MIN,
            generation: NonZeroU64::MIN,
            peer: "127.0.0.1:12345".parse().unwrap(),
        },
        Role::Client,
        now,
        PacketBudget::MAX,
    )
}

#[test]
fn only_definite_zero_handoff_retries_the_same_seal() {
    let (mut tx, mut rx) = peers();
    let now = Instant::now();
    let expires = now + Duration::from_secs(3);
    let mut path = path(now);
    tx.install(Direction::Send, SSRC).unwrap();
    tx.send.seed(SSRC, 0x8000);
    rx.install(Direction::Receive, SSRC).unwrap();
    let plaintext = rtp(0x8000, SSRC, 1200);
    assert!(matches!(
        tx.prepare_rtp(&path, now, expires, &plaintext),
        Err(PrepareError::Stale)
    ));
    qualify(&mut path, now);
    let cancelled = tx.prepare_rtp(&path, now, expires, &plaintext).unwrap();
    let pending = tx.prepare_rtp(&path, now, expires, &plaintext).unwrap();
    drop(cancelled);
    assert_eq!(tx.send.next(SSRC.get()), Some(0x8000));
    let mut first_image = Vec::new();
    let mut original = None;
    let Submission::Retry(retry) = tx.submit(&mut path, now, pending, |_, bytes| {
        first_image.extend_from_slice(bytes);
        original = Some(bytes.as_ptr());
        SocketOutcome::WouldBlock
    }) else {
        panic!("definite zero must retain the sealed datagram")
    };
    let destination = path.binding().peer;
    assert!(matches!(
        tx.submit(&mut path, now, retry, |address, bytes| {
            assert_eq!(address, destination);
            assert_eq!(bytes, first_image);
            assert_eq!(Some(bytes.as_ptr()), original);
            assert_eq!(rx.open_rtp(bytes), Ok(plaintext.clone()));
            SocketOutcome::Accepted { bytes: bytes.len() }
        }),
        Submission::Accepted {
            bytes: 1216,
            index: Some(0x8000)
        }
    ));
    assert_eq!(
        tx.send.next(SSRC.get()),
        Some(u64::from(u16::from_be_bytes([plaintext[2], plaintext[3]])) + 1)
    );
    for (seq, outcome, expected) in [
        (0x8001, SocketOutcome::Unknown, Dropped::Uncertain),
        (
            0x8002,
            SocketOutcome::Accepted { bytes: 1215 },
            Dropped::Uncertain,
        ),
        (0x8003, SocketOutcome::Failed, Dropped::Failed),
    ] {
        let plaintext = rtp(seq, SSRC, 1200);
        let prepared = tx.prepare_rtp(&path, now, expires, &plaintext).unwrap();
        assert!(matches!(tx.submit(&mut path, now, prepared, |_, bytes| {
                assert_eq!(Some(bytes.as_ptr()), original);
                outcome
            }), Submission::Dropped(reason) if reason == expected));
        assert_eq!(
            tx.send.next(SSRC.get()),
            Some(u64::from(u16::from_be_bytes([plaintext[2], plaintext[3]])) + 1)
        );
    }
}

#[test]
fn queued_media_is_fenced_by_mtu_path_lease_and_binding_retirement() {
    let (mut tx, _) = peers();
    let start = Instant::now();
    let expires = start + Duration::from_secs(20);
    let mut path = path(start);
    qualify(&mut path, start);
    tx.install(Direction::Send, SSRC).unwrap();
    let stale = tx
        .prepare_rtp(&path, start, expires, &rtp(0x8000, SSRC, 1199))
        .unwrap();
    let mtu = tx
        .prepare_rtp(&path, start, expires, &rtp(0x8001, SSRC, 1200))
        .unwrap();
    assert!(matches!(
        tx.submit(&mut path, start, mtu, |_, _| SocketOutcome::Mtu),
        Submission::Dropped(Dropped::Mtu)
    ));
    assert!(path.lease(start).is_none());
    let now = start + Duration::from_secs(2);
    qualify(&mut path, now);
    let blocked = |_, _: &[u8]| panic!("stale ciphertext reached the socket");
    assert!(matches!(
        tx.submit(&mut path, now, stale, blocked),
        Submission::Dropped(Dropped::Stale)
    ));
    let stale = tx
        .prepare_rtp(&path, now, expires, &rtp(0x8002, SSRC, 1200))
        .unwrap();
    let changed = Binding {
        generation: NonZeroU64::MIN.saturating_add(1),
        ..path.binding()
    };
    assert!(path.replace(now, changed));
    let now = start + Duration::from_secs(4);
    qualify(&mut path, now);
    assert!(matches!(
        tx.submit(&mut path, now, stale, blocked),
        Submission::Dropped(Dropped::Stale)
    ));
    let stale = tx
        .prepare_rtp(&path, now, expires, &rtp(0x8003, SSRC, 1200))
        .unwrap();
    let expired = tx
        .prepare_rtp(
            &path,
            now,
            now + Duration::from_secs(1),
            &rtp(0x8004, SSRC, 1199),
        )
        .unwrap();
    assert!(matches!(
        tx.submit(&mut path, now + Duration::from_secs(1), expired, blocked),
        Submission::Dropped(Dropped::Stale)
    ));
    tx.retire(Direction::Send, SSRC);
    assert!(matches!(
        tx.submit(&mut path, now + Duration::from_secs(1), stale, blocked),
        Submission::Dropped(Dropped::Stale)
    ));
}

#[test]
fn only_the_negotiated_aes_256_profile_and_exporter_length_are_accepted() {
    let provider = str0m::crypto::from_feature_flags();
    assert!(matches!(
        Protector::new(&[], SrtpProfile::AEAD_AES_128_GCM, true, &provider, LIMITS),
        Err(Error::Protection(SrtpError::UnsupportedProfile))
    ));
    assert!(matches!(
        Protector::new(&[], PROFILE, true, &provider, LIMITS),
        Err(Error::Protection(SrtpError::InvalidPacket))
    ));
}
