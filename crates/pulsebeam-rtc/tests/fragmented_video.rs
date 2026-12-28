#![allow(
    clippy::arithmetic_side_effects,
    clippy::disallowed_types,
    clippy::expect_used,
    clippy::indexing_slicing,
    reason = "native wire fixtures stop at violated RTP invariants"
)]

mod support;

use pulsebeam_core::{
    fabric::{canonical::Budget, media_source::Limits},
    media::independent::{
        Anchor, Codec, Rejection,
        assembly::Assembly,
        ingress::{Ingress, Received, Refused, Report, Transmission},
    },
    rtp_window::Usage,
};
use pulsebeam_rtc::{BoundedRtp, IndependentVideoPolicy, MediaScope, WriteError};
use std::time::Duration;
use support::{AuthenticatedVideoSample, PeerFixture, assert_decoded_stock_keyframe, rtp_write};

const PROTECTED_UDP_CEILING: usize = 1_216;

#[test]
fn stock_native_media_negotiates_aes256_even_when_the_client_offers_legacy_first() {
    use pulsebeam_rtc_simulation::SrtpPreference;
    for (crypto, offered, selected) in [
        (
            SrtpPreference::LegacyFirst,
            &[0x0001, 0x0008, 0x0007][..],
            0x0008,
        ),
        (SrtpPreference::LegacyOnly, &[0x0001][..], 0x0001),
    ] {
        assert_eq!(crypto.profiles(), offered);
        let mut fixture = PeerFixture::connected_with_media_crypto(crypto);
        assert_eq!(
            fixture.native_media_dtls_parameters(&fixture.sender_mid.clone()),
            (Some(0xfefc), Some(selected)),
        );
    }
}

fn assert_gcm(fixture: &mut PeerFixture) {
    assert!(matches!(
        fixture.native_media_srtp_profile(&fixture.sender_mid.clone()),
        Some(0x0007 | 0x0008)
    ));
}

fn authenticated_stock_keyframe_and_repair(
    fixture: &mut PeerFixture,
    layered: bool,
) -> Vec<AuthenticatedVideoSample> {
    assert_gcm(fixture);
    let packets = fixture.send_stock_h264_keyframe_with_repair(layered);
    let (_, lost_sequence) = fixture.lost_source_packet();
    assert!(packets.len() >= 3);
    assert!(
        packets
            .iter()
            .any(|packet| packet.is_repair && packet.sequence == lost_sequence)
    );
    assert!(
        packets
            .iter()
            .all(|packet| packet.timestamp == packets[0].timestamp)
    );
    for packet in &packets {
        let expected_pt = if packet.is_repair {
            packet.repair_payload_type.expect("negotiated source RTX")
        } else {
            packet.primary_payload_type
        };
        assert_eq!(packet.payload_type, expected_pt);
        assert!(packet.protected_udp_bytes <= PROTECTED_UDP_CEILING);
    }
    packets
}

#[test]
fn stock_native_whole_source_h264_and_rtx_fit_without_dd() {
    let mut fixture = PeerFixture::connected_video_with_rfc8888();
    let packets = authenticated_stock_keyframe_and_repair(&mut fixture, false);
    assert!(packets.iter().all(|packet| packet.descriptor.is_none()));
    let peak = |is_repair| {
        packets
            .iter()
            .filter(|packet| packet.is_repair == is_repair)
            .map(|packet| packet.protected_udp_bytes)
            .max()
            .expect("observed protected datagrams")
    };
    let primary = peak(false);
    let repair = peak(true);
    assert!(
        (1_100..=PROTECTED_UDP_CEILING - 2).contains(&primary),
        "measured primary must leave room for the standard RTX OSN: {primary}"
    );
    assert!(
        (1_100..=PROTECTED_UDP_CEILING).contains(&repair),
        "measured stock RTX: {repair}"
    );
}

#[test]
#[allow(
    clippy::print_stderr,
    reason = "retain measured packet sizes in the qualification test log"
)]
fn stock_native_keyframe_and_rtx_report_fabric_size_with_negotiated_dd() {
    use pulsebeam_core::fabric::{
        Extension, ExtensionKind, FabricPacket, Header, MAX_GCM_RTP_BYTES, Profile, WireError,
    };

    let mut fixture = PeerFixture::connected_bounded_video_dd(PROTECTED_UDP_CEILING);
    fixture.take_udp_srtcp_peaks();
    let packets = authenticated_stock_keyframe_and_repair(&mut fixture, true);
    let [_, edge_srtcp] = fixture.take_udp_srtcp_peaks();
    assert!(
        (1..=PROTECTED_UDP_CEILING).contains(&edge_srtcp),
        "publisher repair must include protected feedback from its edge"
    );
    assert!(
        packets
            .iter()
            .any(|packet| !packet.is_repair && packet.descriptor.is_some())
    );
    let mut primary = 0;
    let mut repair = 0;
    let mut protected_primary = 0;
    let mut protected_repair = 0;
    let mut oversize = 0;
    for packet in &packets {
        eprintln!(
            "RTP seq={} PT={} RTX={} M={} profile={:04x?} mixed={} protected_udp_bytes={} codec_bytes={} ext(id,bytes)={:?}",
            packet.sequence,
            packet.payload_type,
            packet.is_repair,
            packet.marker,
            packet.extension_profile,
            packet.allow_mixed_extensions,
            packet.protected_udp_bytes,
            packet.payload.len(),
            packet.extension_lengths,
        );
        let extensions = packet.descriptor.as_deref().map(|value| Extension {
            kind: ExtensionKind::DependencyDescriptor,
            value,
        });
        let length = packet.descriptor.as_ref().map_or(0, Vec::len);
        let element_header = if length > 16 { 2 } else { 1 };
        let expected = 12
            + extensions.map_or(0, |_| 4 + (element_header + length).next_multiple_of(4))
            + packet.payload.len();
        let payload = packet.payload.clone();
        let fabric_len = FabricPacket::new(
            Header {
                profile: Profile::H264,
                marker: packet.marker,
                position: u32::from(packet.sequence).into(),
                timestamp: packet.timestamp,
            },
            extensions.as_slice(),
            payload,
        )
        .map(|packet| packet.rtp_plaintext_len());
        if expected > MAX_GCM_RTP_BYTES {
            assert_eq!(fabric_len, Err(WireError::Oversize));
            oversize += 1;
        } else {
            assert_eq!(fabric_len, Ok(expected));
        }
        if packet.is_repair {
            repair = repair.max(expected);
            protected_repair = protected_repair.max(packet.protected_udp_bytes);
        } else {
            primary = primary.max(expected);
            protected_primary = protected_primary.max(packet.protected_udp_bytes);
        }
    }
    eprintln!(
        "native stock H264 L1T3, 1280x720, 1000 kbps, Fabric DD-only: {primary} B primary, {repair} B RTX after OSN stripping, {oversize}/{} oversize",
        packets.len()
    );
    assert!(
        protected_primary >= 1_100 && protected_repair >= 1_100,
        "fixture must exercise large authenticated fragments: primary {protected_primary}, RTX {protected_repair}"
    );
}

// Cover the three path ceilings and all ranked group sizes without a
// Cartesian product of expensive stock encoder/decoder sessions.
const ADAPTER_CASES: [(u16, u8); 3] = [(512, 1), (1200, 3), (1232, 2)];

#[test]
fn adapted_h264_reserves_the_complete_picture_and_repairs_at_the_client_limit() {
    for (limit, ranks) in ADAPTER_CASES {
        adapted_picture(
            (0..ranks).map(PeerFixture::stock_h264_source).collect(),
            limit,
            "H264",
        );
    }
}

#[test]
fn stock_simulcast_vp8() {
    for ranks in [3, 2] {
        stock_live("VP8", ranks);
    }
}
#[test]
fn stock_simulcast_h264() {
    for ranks in [3, 2] {
        stock_live("H264", ranks);
    }
}
#[test]
fn stock_simulcast_vp9() {
    for ranks in [3, 2] {
        stock_live("VP9", ranks);
    }
}
#[test]
fn stock_simulcast_av1() {
    for ranks in [3, 2] {
        stock_live("AV1", ranks);
    }
}

#[test]
fn adapted_vp8_repairs_and_decodes() {
    for (limit, ranks) in ADAPTER_CASES {
        adapted_picture(
            (0..ranks).map(PeerFixture::stock_vp8_source).collect(),
            limit,
            "VP8",
        );
    }
}

#[test]
fn adapted_vp9_repairs_and_decodes() {
    for (limit, ranks) in ADAPTER_CASES {
        adapted_picture(
            (0..ranks).map(PeerFixture::stock_vp9_source).collect(),
            limit,
            "VP9",
        );
    }
}

#[test]
fn adapted_av1_repairs_and_decodes() {
    for (limit, ranks) in ADAPTER_CASES {
        adapted_picture(
            (0..ranks).map(PeerFixture::stock_av1_source).collect(),
            limit,
            "AV1",
        );
    }
}

const CAPACITY: Usage = Usage {
    packets: 4096,
    bytes: 2_000_000,
};

fn ingress(codec: Codec, limit: u16, starts: &[Option<u64>]) -> Ingress {
    Ingress::new(
        codec,
        Budget::new(limit).expect("valid fabric MTU"),
        starts,
        Limits {
            positions: 4096.try_into().expect("bounded position window"),
            max_age: RECOVERY,
            max_idle: Duration::from_secs(2),
        },
        CAPACITY,
        RECOVERY,
    )
    .expect("valid native ingress")
}

fn receiver_assembly(fixture: &PeerFixture, codec: Codec) -> Assembly {
    let receiver = fixture
        .connection
        .rtp_egress_profile(&fixture.sender_mid, None)
        .and_then(|profile| profile.independent_video(1280, 720))
        .expect("compatible receiver");
    assert_eq!(receiver.profile(), codec.profile());

    Assembly::new(receiver, [CAPACITY; 3])
}

fn report_anchor(sr: pulsebeam_rtc::SenderReport) -> Report {
    Report {
        anchor: Anchor {
            rtp: i64::from(sr.rtp_timestamp),
            nanos: i64::from(sr.ntp_seconds) * 1_000_000_000
                + ((i64::from(sr.ntp_fraction) * 1_000_000_000) >> 32),
        },
        expires: sr.arrival + Duration::from_secs(5),
    }
}

fn stock_live(name: &'static str, ranks: usize) {
    let (mut peer, codec, primaries) = PeerFixture::stock_simulcast(name, ranks);
    assert_gcm(&mut peer);
    let mut warm = peer.take_simulcast();
    let mut starts = Vec::new();
    let age = RECOVERY;
    for &primary in &primaries {
        let index = warm
            .iter()
            .find_map(|p| match p.transmission {
                Transmission::Primary(index) if p.primary_ssrc == primary => Some(index),
                _ => None,
            })
            .expect("first packet on negotiated source");
        starts.push(Some(index));
    }
    let mut input = ingress(codec, 1200, &starts);
    let (mut client, policy) = client_stream(&peer, 1200);
    let mut assembly = receiver_assembly(&peer, codec);
    let mut output = bind(&peer);
    let mut frames = Vec::new();
    let mut expected = Vec::new();
    let mut previous = None;
    let mut withheld = false;
    let mut ordinal = 0u16;
    let mut last_ordinal = [None; 3];
    for desired in (0..ranks).rev() {
        let target = u8::try_from(desired).expect("slot");
        let now = peer.at();
        output
            .request(&mut peer.connection, now, Some(target), false, now + age)
            .expect("select one rank");
        assert_eq!(output.demand(), 1 << target);
        let mut decoded = 0;
        for frame in 0..4u8 {
            let stamp = 48 + frame * 32;
            let packets = if warm.is_empty() {
                peer.simulcast_frame(stamp, frame == 0);
                peer.take_simulcast()
            } else {
                std::mem::take(&mut warm)
            };
            let now = peer.at();
            // Delayed RTX of the previous picture can precede this primary.
            let first = packets
                .iter()
                .find(|p| !p.is_repair)
                .expect("primary sample");
            let timestamp = first.timestamp;
            let expires = first.arrival + age;
            for packet in packets {
                let rank = primaries
                    .iter()
                    .position(|p| *p == packet.primary_ssrc)
                    .expect("known RID");
                let slot = u8::try_from(rank).expect("slot");
                let result = input.admit(slot, now, packet.received(packet.arrival + age));
                assert!(
                    result.is_ok() || packet.is_repair && result == Err(Refused::Stale),
                    "{name} slot {rank}: {result:?}"
                );
            }
            let mut selected = None;
            for rank in (0..ranks).rev() {
                let slot = u8::try_from(rank).expect("slot");
                if desired == ranks - 1
                    && frame == 0
                    && let Some(origin) = input.origin_slot()
                {
                    // The first slot committed without any SR. All encoders here
                    // belong to one native sender on the controlled source clock.
                    let reference = peer.source_report(primaries[usize::from(origin)], expires);
                    let candidate = peer.source_report(primaries[rank], expires);
                    input
                        .align(
                            peer.at(),
                            (origin, report_anchor(reference)),
                            (slot, report_anchor(candidate)),
                            0,
                        )
                        .expect("SR alignment");
                }
                let Some(picture) = input.poll(slot, peer.at()).expect("valid AU") else {
                    // A stock encoder may skip a capture on only one rank.
                    assert_eq!(input.usage(slot), Some(Usage::default()));
                    continue;
                };
                assert_eq!(picture.picture().number, ordinal);
                if let Some(distance) = picture.picture().distance {
                    assert_eq!(last_ordinal[rank], Some(ordinal - distance));
                }
                last_ordinal[rank] = Some(ordinal);
                ordinal += 1;
                assert_eq!(picture.picture().slot, slot);
                assert_eq!(picture.sample(), i64::from(timestamp));
                if slot == target {
                    selected = Some(picture);
                }
            }
            let now = peer.at();
            let Some(picture) = selected else {
                continue;
            };
            let mut unit = None;
            for packet in picture.packets() {
                unit = assembly
                    .push(now, packet, expires)
                    .expect("canonical packet");
            }
            output
                .push(now, unit.expect("complete"))
                .expect("receiver accepts");
            let batch = peer
                .connection
                .admit_independent_video(now, &mut output, policy, now + age)
                .expect("batch");
            if decoded == 0 && picture.picture().distance.is_some() {
                assert!(batch.is_none());
                assert_eq!(output.demand(), 1 << target);
                withheld = true;
                continue;
            }
            let batch = batch.expect("legal splice");
            assert_eq!(picture.picture().distance.is_none(), decoded == 0);
            assert_eq!(batch.unit.picture, picture.picture());
            assert!(previous.is_none_or(|t| t < batch.unit.sample));
            previous = Some(batch.unit.sample);
            frames.push(client.receive(
                &mut peer,
                batch,
                timestamp.wrapping_add(OFFSET),
                policy,
                EntryLoss::None,
            ));
            expected.push((1usize << (ranks - 1 - desired), stamp));
            decoded += 1;
            if decoded == 2 {
                break;
            }
        }
        assert_eq!(decoded, 2, "{name} rank {desired}");
    }
    assert!(withheld, "a delta arrived before a requested fresh entry");
    assert_eq!(frames.len(), 2 * ranks);
    support::decode_stock_sequence(
        &frames.iter().collect::<Vec<_>>(),
        name,
        |index, width, height, luma| {
            let (scale, stamp) = expected[index];
            assert_eq!((width, height), (1280 / scale, 720 / scale));
            let actual = luma[(32 / scale) * width + 32 / scale];
            assert!(
                actual.abs_diff(stamp) < 16,
                "{name} frame {index} luma {actual} expected {stamp}"
            );
        },
    );
}

fn adapted_picture(mut entries: Vec<support::StockSource>, limit: u16, name: &str) {
    let codec = entries[0].source.codec();
    let profile = entries[0].source.binding().primary_codec.profile;
    for publisher in &mut entries {
        assert_gcm(&mut publisher.peer);
        let binding = publisher.source.binding();
        assert_eq!(
            binding.primary_codec.payload_type,
            publisher.entry[0].payload_type
        );
        assert_eq!(binding.primary_codec.clock_rate, 90_000);
        assert_eq!(binding.primary_codec.profile, profile);
    }
    let mut input = ingress(
        codec,
        limit,
        &entries
            .iter()
            .rev()
            .map(|publisher| match publisher.entry[0].transmission {
                Transmission::Primary(index) => Some(index),
                Transmission::Padding(_) | Transmission::Repair(_) => None,
            })
            .collect::<Vec<_>>(),
    );
    let ranks = entries.len();
    let (first, others) = entries.split_first_mut().expect("origin");
    let fixture = &mut first.peer;
    let origin = u8::try_from(ranks - 1).expect("bounded rank");
    let initial = &first.entry[0];
    let (mut client, policy) = client_stream(fixture, limit);
    assert_eq!(client.dd.is_some(), name == "AV1");
    let mut assembly = receiver_assembly(fixture, codec);
    let mut output = bind(fixture);
    let mut frames = Vec::new();
    let mut expected_luma = Vec::new();
    let mut active = 0;
    // All publishers share the controlled source clock, not RTP epochs.
    // Neither the first entry nor its decoder waits for a sender report.
    let mut origin_report = None;
    let inputs = std::iter::once((first.captured, &first.entry, &first.successor, None)).chain(
        others.iter_mut().map(|publisher| {
            (
                publisher.captured,
                &publisher.entry,
                &publisher.successor,
                Some(&mut publisher.peer),
            )
        }),
    );
    let mut next_position = 0;
    for (index, (captured, source, successor, mut peer)) in inputs.enumerate() {
        let now = fixture.at();
        let slot = origin - u8::try_from(index).expect("bounded rank");
        let expires = source[0].arrival + Duration::from_secs(1);
        output
            .request(&mut fixture.connection, now, Some(slot), true, expires)
            .expect("desired rank");
        assert_eq!(output.demand(), active | (1 << slot));
        // Replay both authenticated repairs after the marker, later OSN first.
        assert!(source.last().expect("marked end").marker);
        let repairs = &source[1..3];
        assert!(repairs.iter().all(|packet| packet.is_repair));
        let mut retained = Usage::default();
        // A complete successor cannot escape ahead of the damaged reference.
        for packet in source
            .iter()
            .filter(|p| !p.is_repair)
            .chain(successor)
            .chain([&repairs[1]])
        {
            input
                .admit(slot, now, packet.received(expires))
                .expect("authenticated fragment");
            retained.packets += 1;
            retained.bytes += packet.payload.len();
            if peer.is_some() {
                assert!(matches!(
                    input.poll(slot, now),
                    Err(Refused::Publication(Rejection::AwaitAlignment))
                ));
            } else {
                assert!(input.poll(slot, now).expect("incomplete picture").is_none());
            }
        }
        assert_eq!(input.usage(slot), Some(retained));
        let deadline = input.deadline();
        assert_eq!(
            input.admit(slot, now, repairs[1].received(expires)),
            Err(Refused::Stale)
        );
        assert_eq!(input.usage(slot), Some(retained));
        assert_eq!(input.deadline(), deadline);
        input
            .admit(slot, now, repairs[0].received(expires))
            .expect("authenticated OSN closes the hole");
        if let Some(peer) = peer.as_deref_mut() {
            assert!(matches!(
                input.poll(slot, now),
                Err(Refused::Publication(Rejection::AwaitAlignment))
            ));
            let reference = *origin_report.get_or_insert_with(|| {
                report_anchor(fixture.source_report(initial.wire_ssrc, expires))
            });
            let report = report_anchor(peer.source_report(source[0].wire_ssrc, expires));
            input
                .align(fixture.at(), (origin, reference), (slot, report), 0)
                .expect("paired source reports");
        }
        let mut stalled = None;
        let mut entry_timestamp = None;
        for entry in [true, false] {
            let now = fixture.at();
            let picture = input
                .poll(slot, now)
                .expect("complete picture")
                .expect("stock entry and dependent picture");
            let ordinal =
                2 * u16::try_from(index).expect("bounded source index") + u16::from(!entry);
            assert_eq!(picture.picture().slot, slot);
            assert_eq!(picture.picture().number, ordinal);
            assert_eq!(picture.picture().distance, (!entry).then_some(1));
            assert_eq!(picture.first().get(), next_position);
            next_position += picture.packets().len() as u64;
            let timestamp = picture.packets()[0].header().timestamp;
            if entry {
                entry_timestamp = Some(timestamp);
                let ticks = timestamp.wrapping_sub(initial.timestamp);
                let expected =
                    u32::try_from(captured.duration_since(first.captured).as_micros() * 90 / 1000)
                        .expect("short scenario");
                // Allow one millisecond of capture-clock rounding at each endpoint.
                assert!(
                    ticks.abs_diff(expected) <= 180,
                    "{name} slot {slot}: expected {expected}, got {ticks}"
                );
            } else {
                let elapsed = successor[0].timestamp.wrapping_sub(source[0].timestamp);
                assert!((1..1 << 31).contains(&elapsed));
                assert_eq!(
                    timestamp.wrapping_sub(entry_timestamp.expect("entry first")),
                    elapsed
                );
            }
            // Filtering this AU leaves adjacent client entries across a gap
            // in both publication positions and Fabric frame numbers.
            if ranks == 2 && index == 0 && !entry {
                continue;
            }
            let mut complete = None;
            for packet in picture.packets().iter().rev() {
                assert!(complete.is_none());
                complete = assembly
                    .push(now, packet, expires)
                    .expect("valid normalized packet");
            }
            let unit = complete.expect("complete normalized picture");
            let expected_unit = unit.metadata();
            let admit = |fixture: &mut PeerFixture,
                         output: &mut pulsebeam_rtc::IndependentVideoSender,
                         policy| {
                fixture
                    .connection
                    .admit_independent_video(now, output, policy, expires)
            };
            // Reuse the other negotiated leg for a second receiver. Leave its
            // entire AU queued while the first receiver sends and repairs it.
            if let Some(peer) = peer.take() {
                let mut sender = bind(peer);
                sender
                    .request(&mut peer.connection, now, Some(slot), false, expires)
                    .expect("sibling demand");
                sender
                    .push(now, unit.clone())
                    .expect("sibling accepts entry");
                let batch = admit(peer, &mut sender, policy)
                    .expect("sibling batch fits")
                    .expect("sibling entry queued");
                assert_eq!(
                    admit(peer, &mut sender, policy),
                    Err(WriteError::WouldBlock)
                );
                assert_eq!(batch.unit.wire(), expected_unit);
                stalled = Some((peer, sender, batch));
            } else if let Some((peer, sender, queued)) = &mut stalled {
                sender
                    .push(now, unit.clone())
                    .expect("sibling retains successor");
                assert_eq!(admit(peer, sender, policy), Err(WriteError::WouldBlock));
                assert_eq!(sender.deadline(), Some(queued.unit.expires));
            }
            output.push(now, unit).expect("accepted complete unit");
            assert_eq!(
                admit(
                    fixture,
                    &mut output,
                    IndependentVideoPolicy {
                        max_primary_wire_bytes: Some(1),
                        ..policy
                    }
                ),
                Err(WriteError::RtpTooLarge)
            );
            assert_eq!(fixture.connection.stats().connection.queued_media_bytes, 0);
            assert_eq!(output.demand(), active | (1 << slot));
            let batch = admit(fixture, &mut output, policy)
                .expect("batch fits")
                .expect("ready picture");
            assert_eq!(
                batch.unit.sample,
                i64::from(initial.timestamp) + i64::from(timestamp.wrapping_sub(initial.timestamp))
            );
            assert_eq!(batch.unit.wire(), expected_unit);
            assert_eq!(
                admit(fixture, &mut output, policy),
                Err(WriteError::WouldBlock)
            );
            active = 1 << slot;
            assert_eq!(output.demand(), active);
            expected_luma.push(48 + 32 * u8::try_from(ordinal).expect("bounded picture index"));
            frames.push(client.receive(
                fixture,
                batch,
                timestamp.wrapping_add(OFFSET),
                policy,
                if ranks == 3 && index == 0 {
                    EntryLoss::Burst
                } else {
                    EntryLoss::Single
                },
            ));
        }
        if let Some((peer, mut sender, queued)) = stalled {
            let rtc = &mut peer.connection;
            assert!(rtc.stats().connection.queued_media_bytes > 0);
            assert_eq!(sender.deadline(), Some(queued.unit.expires));
            let wake = queued.unit.expires + RECOVERY;
            assert_eq!(sender.expire(rtc, wake, wake + RECOVERY), Ok(Some(slot)));
            assert_eq!(sender.demand(), 0);
            assert_eq!(sender.deadline(), None);
            assert_eq!(sender.expire(rtc, wake, wake + RECOVERY), Ok(None));
            assert_eq!(rtc.stats().connection.queued_media_bytes, 0);
            assert_eq!(
                peer.connection
                    .rtp_egress_progress(&peer.sender_mid, None)
                    .expect("sibling progress")
                    .issued,
                None
            );
        }
        assert_eq!(input.usage(slot), Some(Usage::default()));
        for repair in repairs {
            assert_eq!(
                input.admit(slot, fixture.at(), repair.received(expires)),
                Err(Refused::Stale)
            );
        }
        assert!(
            input
                .poll(slot, fixture.at())
                .expect("no duplicate picture")
                .is_none()
        );
    }
    support::decode_stock_sequence(
        &frames.iter().collect::<Vec<_>>(),
        name,
        |index, width, height, luma| {
            assert_eq!((width, height), (1280, 720));
            let expected = expected_luma[index];
            let actual = luma[32 * 1280 + 32];
            assert!(
                actual.abs_diff(expected) < 16,
                "{name} splice {index}: expected luma {expected}, got {actual}"
            );
        },
    );
}

const START: u16 = u16::MAX - 1;
const OFFSET: u32 = 0x8100_0000;
const RECOVERY: Duration = Duration::from_secs(1);

fn bind(peer: &PeerFixture) -> pulsebeam_rtc::IndependentVideoSender {
    let mid = &peer.sender_mid;
    let (primary, _) = peer.connection.rtp_sender(mid).expect("one sender");
    peer.connection
        .bind_independent_video(
            mid,
            primary,
            pulsebeam_rtc::IndependentVideoConfig {
                owner: std::num::NonZeroU128::MIN,
                width: 1280,
                height: 720,
                max_units: 2,
                capacity: CAPACITY,
                recovery_timeout: RECOVERY,
                initial_sequence: START,
                initial_frame: u16::MAX,
                timestamp_offset: OFFSET,
            },
        )
        .expect("installed client output")
}

fn client_stream(fixture: &PeerFixture, limit: u16) -> (ClientStream, IndependentVideoPolicy) {
    let mid = fixture.sender_mid.clone();
    let cap = usize::from(limit).min(1200);
    let dd = fixture
        .connection
        .rtp_egress_extension_id(&mid, None, pulsebeam_core::dd::URI)
        .is_some();

    let (primary, _) = fixture
        .connection
        .rtp_sender(&mid)
        .expect("installed sender");
    let client = ClientStream {
        primary,
        next_sequence: u64::from(START),
        next_frame: u16::MAX,
        last_rtx: None,
        dd: dd.then(pulsebeam_core::media::descriptor::Reader::new),
        limit: usize::from(limit),
    };

    let policy = IndependentVideoPolicy {
        max_wire_bytes: cap,
        max_primary_wire_bytes: None,
        canonical_offset: None,
        scope: MediaScope::new(std::num::NonZeroU128::MIN),
    };

    (client, policy)
}

enum EntryLoss {
    None,
    Single,
    Burst,
}

struct ClientStream {
    primary: u32,
    next_sequence: u64,
    next_frame: u16,
    last_rtx: Option<(u32, u16)>,
    dd: Option<pulsebeam_core::media::descriptor::Reader>,
    limit: usize,
}

impl ClientStream {
    fn receive(
        &mut self,
        fixture: &mut PeerFixture,
        batch: pulsebeam_rtc::VideoAdmission,
        timestamp: u32,
        policy: IndependentVideoPolicy,
        loss: EntryLoss,
    ) -> pulsebeam_rtc_simulation::EncodedReceivedVideoFrame {
        let mid = fixture.sender_mid.clone();
        let primary = self.primary;
        let cap = self.limit.min(1200);
        let start = self.next_sequence;
        let entry = batch.unit.picture.distance.is_none();
        assert_eq!(batch.first_sequence, start);
        let extensions = |descriptor: Option<_>| {
            descriptor
                .into_iter()
                .map(|value| pulsebeam_rtc::RtpExtension {
                    uri: pulsebeam_core::dd::URI.into(),
                    value,
                })
                .collect::<Vec<_>>()
        };

        let count =
            u16::try_from(batch.last_sequence - batch.first_sequence + 1).expect("bounded batch");
        // Lose both sides of rollover in the three-source run. The other
        // entries lose a full middle fragment for the exact-fit RTX check.
        let lost = if !entry || matches!(loss, EntryLoss::None) {
            0..0
        } else if matches!(loss, EntryLoss::Burst) {
            assert!(count >= 4, "entry needs two interior fragments: {count}");
            1..3
        } else {
            assert!(count >= 3);
            count / 2..count / 2 + 1
        };
        let [lo, hi, ..] = start.to_le_bytes();
        let wire = |index| u16::from_le_bytes([lo, hi]).wrapping_add(index);
        for offset in lost.clone() {
            fixture.lose_next_handoff(wire(offset));
        }
        let mut repaired = 0;
        let mut largest_repair = 0;
        let end = batch.last_sequence + 1;
        let mut first_budget = None;
        let mut tail_extensions = None;
        let mut originals = (0..count).filter(|i| !lost.contains(i)).map(wire);
        for _ in 0..count {
            let header = fixture.receive_video_wire_packet();
            assert!(header.wire_bytes <= cap);
            assert_eq!(
                header.ext_vals.dependency_descriptor.is_some(),
                self.dd.is_some()
            );
            let layout = extensions(
                header
                    .ext_vals
                    .dependency_descriptor
                    .clone()
                    .map(Into::into),
            );
            let payload_budget = fixture
                .connection
                .fabric_rtp_payload_budget(&mid, None, &layout, self.limit)
                .expect("measured negotiated packet")
                .payload_bytes();
            let first = header.ssrc == primary && header.sequence_number == wire(0);
            if first {
                first_budget = Some(payload_budget);
            }
            if header.marker {
                tail_extensions = Some(layout);
            }
            if let Some(raw) = &header.ext_vals.dependency_descriptor {
                let wire_dd = self.dd.as_mut().expect("negotiated DD");
                let descriptor = wire_dd
                    .read(raw)
                    .expect("negotiated client DD on primary or RTX");
                assert_eq!(descriptor.frame_number, self.next_frame);
                assert_eq!(descriptor.start_of_frame, first);
                assert_eq!(descriptor.end_of_frame, header.marker);
                assert_eq!(descriptor.attached_structure.is_some(), first && entry);
                assert_eq!(
                    descriptor.frame_dependencies.frame_diffs.as_slice(),
                    // Fabric counts interleaved AUs; the client only sees this rank.
                    batch.unit.picture.distance.map(|_| 1).as_slice()
                );
                use pulsebeam_core::dd::DecodeTargetIndication::{Required, Switch};
                assert_eq!(
                    descriptor.frame_dependencies.dtis.as_slice(),
                    [if entry { Switch } else { Required }]
                );
                assert_eq!(wire_dd.active_decode_targets(), 1);
            }
            assert_eq!(header.timestamp, timestamp);
            if header.ssrc == primary {
                assert_eq!(Some(header.sequence_number), originals.next());
                assert_eq!(header.marker, header.sequence_number == wire(count - 1));
            } else {
                let repair = (header.ssrc, header.sequence_number);
                if let Some((ssrc, sequence)) = self.last_rtx.replace(repair) {
                    assert_eq!(repair, (ssrc, sequence.wrapping_add(1)));
                }
                let saved = payload_budget - first_budget.expect("first packet");
                largest_repair = largest_repair.max(header.wire_bytes + saved);
                repaired += 1;
            }
        }
        assert!(originals.next().is_none());
        assert_eq!(repaired, lost.len());
        if !lost.is_empty() {
            assert_eq!(largest_repair, cap, "picture {:?}", batch.unit.picture);
        }
        assert!(fixture.handoff_losses_consumed());
        let progress = fixture
            .connection
            .rtp_egress_progress(&mid, None)
            .expect("active sender");
        assert_eq!(progress.issued, Some(batch.last_sequence));
        assert_eq!(progress.primary, progress.issued);
        // A single over-budget byte on the tail rejects the whole next batch.
        let layout = tail_extensions.expect("marker");
        let tail = fixture
            .connection
            .fabric_rtp_payload_budget(&mid, None, &layout, self.limit)
            .expect("negotiated tail budget")
            .payload_bytes();
        let write = |i, size| {
            (
                pulsebeam_rtc::RtpWrite {
                    sequence: end + i,
                    timestamp: timestamp.wrapping_add(1),
                    marker: i == 1,
                    payload: vec![0; size].into(),
                    extensions: layout.clone(),
                },
                BoundedRtp {
                    max_wire_bytes: policy.max_wire_bytes,
                    max_primary_wire_bytes: policy.max_primary_wire_bytes,
                    clock: None,
                    scope: Some(policy.scope),
                    replace_queued: false,
                },
            )
        };
        assert_eq!(
            fixture.connection.write_fabric_rtp_batch(
                fixture.at(),
                &mid,
                None,
                vec![write(0, tail), write(1, tail + 1)],
                None
            ),
            Err(WriteError::RtpTooLarge)
        );
        assert_eq!(fixture.connection.stats().connection.queued_media_bytes, 0);
        self.next_sequence = end;
        self.next_frame = self.next_frame.wrapping_add(1);
        let frame = fixture.receive_video_frame();
        assert_eq!(frame.rtp_timestamp, timestamp);
        assert_eq!(frame.key_frame, entry, "picture {:?}", batch.unit.picture);
        frame
    }
}

#[test]
fn cancelled_h264_entry_cannot_block_the_first_client_idr() {
    use PictureAction::*;
    check_cancelled_h264([Cancel, Filter, Decode]);
    check_cancelled_h264([Refuse, Filter, Decode]);
}

#[test]
fn cancelled_h264_delta_cannot_separate_equal_client_idrs() {
    use PictureAction::*;
    check_cancelled_h264([Decode, Cancel, Reject]);
    check_cancelled_h264([Decode, Refuse, Reject]);
}

enum PictureAction {
    Cancel,
    Refuse,
    Filter,
    Decode,
    Reject,
}

fn check_cancelled_h264(actions: [PictureAction; 3]) {
    use PictureAction::*;
    let mut publisher = PeerFixture::stock_h264_source(0);
    let fixture = &mut publisher.peer;
    let codec = publisher.source.codec();
    let mut input = ingress(codec, 1200, &[Some(1)]);
    let mut assembly = receiver_assembly(fixture, codec);
    let mut sender = bind(fixture);
    let (mut client, policy) = client_stream(fixture, 1200);
    let mut sequence = 1;
    let deadline = fixture.at() + RECOVERY;
    // The source sends IDR, P, IDR. Reuse the stock entry at a new sample
    // so both IDRs have exactly the same idr_pic_id.
    for (index, (samples, action)) in [&publisher.entry, &publisher.successor, &publisher.entry]
        .into_iter()
        .zip(actions)
        .enumerate()
    {
        let now = fixture.at();
        // Cross the publication wrap even when the first client picture
        // was cancelled or refused. Its reservation still fixed the timeline.
        let origin = u32::MAX - 1499;
        let elapsed = [0, 3000, 6000][index];
        let timestamp = origin.wrapping_add(elapsed);
        for sample in samples {
            input
                .admit(
                    0,
                    now,
                    Received {
                        transmission: Transmission::Primary(sequence),
                        timestamp,
                        arrival: now,
                        ..sample.received(deadline)
                    },
                )
                .expect("contiguous replay of stock packets");
            sequence += 1;
        }
        let picture = input
            .poll(0, now)
            .expect("legal input sequence")
            .expect("complete AU");
        assert_eq!(picture.picture().distance.is_none(), index != 1);
        if matches!(action, Filter) {
            continue;
        }
        let complete = picture
            .packets()
            .iter()
            .find_map(|packet| {
                assembly
                    .push(now, packet, deadline)
                    .expect("normalized fragment")
            })
            .expect("complete normalized AU");
        sender
            .request(&mut fixture.connection, now, None, false, deadline)
            .expect("request rank zero");
        sender.push(now, complete).expect("fresh sample");
        let batch = fixture
            .connection
            .admit_independent_video(now, &mut sender, policy, deadline)
            .expect("available client queue");
        if let Some(queued) = batch {
            assert_eq!(queued.unit.sample, i64::from(origin) + i64::from(elapsed));
            assert_eq!(queued.first_sequence, client.next_sequence);
        }
        match action {
            Filter | Reject => assert_eq!(batch, None, "no intervening client picture"),
            Refuse => {
                let queued = batch.expect("reserved AU");
                let [lo, hi, ..] = queued.first_sequence.to_le_bytes();
                fixture.refuse_original_handoffs([u16::from_le_bytes([lo, hi])]);
                fixture.drive_for(Duration::from_millis(50));
                assert!(fixture.handoff_losses_consumed());
                let progress = fixture
                    .connection
                    .rtp_egress_progress(&fixture.sender_mid, None)
                    .expect("refused sender");
                assert_eq!(progress.issued, Some(client.next_sequence));
                let previous = (index != 0).then(|| client.next_sequence - 1);
                assert_eq!(progress.primary, previous);
                client.next_sequence += 1;
            }
            Cancel => {
                assert!(batch.is_some());
                sender
                    .suspend(&mut fixture.connection)
                    .expect("cancel unsent AU");
            }
            Decode => {
                let frame = client.receive(
                    fixture,
                    batch.expect("legal client entry"),
                    timestamp.wrapping_add(OFFSET),
                    policy,
                    EntryLoss::None,
                );
                assert_decoded_stock_keyframe(&frame);
            }
        }
        assert_eq!(fixture.connection.stats().connection.queued_media_bytes, 0);
    }
}

#[test]
fn adapted_output_settles_protection_before_issuing_a_successor() {
    check_adapted_output(0);
}

#[test]
fn late_viewer_reports_use_the_client_epoch_not_publication_age() {
    // The first report lands exactly half a cycle after the publication
    // anchor, then just beyond it. The client itself has only just joined.
    for age in [1 << 31, (1 << 31) + 1] {
        check_adapted_output(age - 103_000);
    }
    // Cross the wrap between reports, then between partial AU and recovery.
    check_adapted_output(u32::MAX - 140_000);
    check_adapted_output(u32::MAX - 6_999);
}

fn check_adapted_output(join_tick: u32) {
    let mut publisher = PeerFixture::stock_vp8_source(0);
    let fixture = &mut publisher.peer;
    let mid = fixture.sender_mid.clone();
    let (primary, _) = fixture
        .connection
        .rtp_sender(&mid)
        .expect("negotiated VP8 sender");
    let codec = fixture
        .connection
        .rtp_egress_profile(&mid, None)
        .expect("VP8 profile")
        .independent_video(1280, 720)
        .expect("independent VP8");
    let capacity = Usage {
        packets: 1024,
        bytes: 1_000_000,
    };
    let mut input = Ingress::new(
        codec,
        Budget::new(1200).expect("valid fabric budget"),
        &[Some(1)],
        Limits {
            positions: 1024.try_into().expect("bounded primary window"),
            max_age: Duration::from_secs(1),
            max_idle: Duration::from_secs(2),
        },
        capacity,
        Duration::from_secs(1),
    )
    .expect("VP8 ingress");
    let mut assembly = Assembly::new(codec, [capacity; 3]);
    let owner = std::num::NonZeroU128::MIN;
    let mut sender = fixture
        .connection
        .bind_independent_video(
            &mid,
            primary,
            pulsebeam_rtc::IndependentVideoConfig {
                owner,
                width: 1280,
                height: 720,
                max_units: 3,
                capacity,
                recovery_timeout: Duration::from_secs(1),
                initial_sequence: 65534,
                initial_frame: 5,
                timestamp_offset: u32::MAX - 3000,
            },
        )
        .expect("independent client output");
    let scope = MediaScope::new(owner);
    let policy = IndependentVideoPolicy {
        max_wire_bytes: 512,
        max_primary_wire_bytes: None,
        canonical_offset: Some(1000),
        scope,
    };
    let deadline = fixture.at() + Duration::from_secs(1);
    let request =
        |fixture: &mut PeerFixture, sender: &mut pulsebeam_rtc::IndependentVideoSender, slot| {
            let now = fixture.at();
            sender
                .request(&mut fixture.connection, now, slot, false, deadline)
                .expect("rank request");
        };
    request(fixture, &mut sender, None);
    let mut next = 1;
    let mut unit = |now, timestamp, key: bool| {
        let timestamp = join_tick.wrapping_add(timestamp);
        let mut receive = |payload: &[u8], marker| {
            input
                .admit(
                    0,
                    now,
                    Received {
                        transmission: Transmission::Primary(next),
                        timestamp,
                        marker,
                        payload,
                        arrival: now,
                        expires: deadline,
                    },
                )
                .expect("contiguous VP8 primary");
            next += 1;
        };
        if key {
            for packet in &publisher.entry {
                receive(&packet.payload, packet.marker);
            }
        } else {
            receive(&[0x10, 0x71, 0, 0, 0, 0, 0, 8], true);
        }
        let picture = input
            .poll(0, now)
            .expect("valid VP8 picture")
            .expect("complete entry or delta");
        assert_eq!(picture.picture().distance.is_none(), key);
        picture
            .packets()
            .iter()
            .find_map(|packet| {
                assembly
                    .push(now, packet, deadline)
                    .expect("normalized fragment")
            })
            .expect("complete AU")
    };
    let admit =
        |fixture: &mut PeerFixture, sender: &mut pulsebeam_rtc::IndependentVideoSender, policy| {
            fixture
                .connection
                .admit_independent_video(fixture.at(), sender, policy, deadline)
        };
    let progress = |fixture: &PeerFixture| {
        fixture
            .connection
            .rtp_egress_progress(&mid, None)
            .expect("active client sender")
    };
    sender
        .push(fixture.at(), unit(fixture.at(), 1000, true))
        .expect("initial entry");
    assert_eq!(
        admit(
            fixture,
            &mut sender,
            IndependentVideoPolicy {
                scope: MediaScope::new(std::num::NonZeroU128::MAX),
                ..policy
            }
        ),
        Err(WriteError::InvalidState)
    );
    let first = admit(fixture, &mut sender, policy)
        .expect("initial reservation")
        .expect("queued entry");
    sender
        .suspend(&mut fixture.connection)
        .expect("suspend unissued output");
    assert_eq!(sender.demand(), 0);
    assert_eq!(fixture.connection.stats().connection.queued_media_bytes, 0);
    assert_eq!(progress(fixture).issued, None);

    request(fixture, &mut sender, None);
    sender
        .push(fixture.at(), unit(fixture.at(), 2000, true))
        .expect("entry after suspension");
    admit(fixture, &mut sender, policy)
        .expect("resumed reservation")
        .expect("queued before retarget");
    request(fixture, &mut sender, Some(1));
    assert_eq!(sender.demand(), 2);
    assert_eq!(fixture.connection.stats().connection.queued_media_bytes, 0);
    assert_eq!(progress(fixture).issued, None);
    request(fixture, &mut sender, None);

    sender
        .push(fixture.at(), unit(fixture.at(), 4000, true))
        .expect("entry after retarget");
    let second = admit(fixture, &mut sender, policy)
        .expect("reservation after retarget")
        .expect("queued across sequence wrap");
    assert_eq!(first.first_sequence, second.first_sequence);
    assert!(second.last_sequence > 65535);
    sender
        .push(fixture.at(), unit(fixture.at(), 7000, false))
        .expect("dependent picture");
    assert_eq!(
        admit(fixture, &mut sender, policy),
        Err(WriteError::WouldBlock)
    );
    fixture.refuse_original_handoffs([65535]);
    fixture.drive_for(Duration::from_millis(50));
    assert!(fixture.handoff_losses_consumed());
    assert_eq!(progress(fixture).primary, Some(65534));
    assert_eq!(progress(fixture).issued, Some(65535));
    assert_eq!(admit(fixture, &mut sender, policy), Ok(None));
    assert_eq!(fixture.connection.stats().connection.queued_media_bytes, 0);

    sender
        .push(fixture.at(), unit(fixture.at(), 10000, true))
        .expect("entry with short authority");
    let short = scope.with_source(
        88,
        Some((
            std::num::NonZeroU64::MIN,
            fixture.at() + Duration::from_millis(1),
        )),
    );
    let expired = admit(
        fixture,
        &mut sender,
        IndependentVideoPolicy {
            scope: short,
            ..policy
        },
    )
    .expect("short reservation")
    .expect("queued before expiry");
    assert_eq!(expired.first_sequence, 65536);
    assert_eq!(sender.deadline(), short.expires());
    fixture.advance_clock_without_poll(Duration::from_millis(2));
    let now = fixture.at();
    assert_eq!(
        sender.expire(&mut fixture.connection, now, deadline),
        Ok(None)
    );
    assert_eq!(sender.deadline(), Some(deadline));
    assert_eq!(fixture.connection.stats().connection.queued_media_bytes, 0);
    sender
        .push(fixture.at(), unit(fixture.at(), 11000, true))
        .expect("entry with cutoff");
    let cutoff = scope.with_source(
        89,
        Some((
            std::num::NonZeroU64::MAX,
            fixture.at() + Duration::from_millis(1),
        )),
    );
    admit(
        fixture,
        &mut sender,
        IndependentVideoPolicy {
            scope: cutoff,
            ..policy
        },
    )
    .expect("cutoff reservation")
    .expect("queued before cutoff");
    fixture.advance_clock_without_poll(Duration::from_millis(2));
    fixture.drive_for(Duration::from_millis(25));
    assert_eq!(progress(fixture).issued, Some(65535));
    sender
        .push(fixture.at(), unit(fixture.at(), 13000, true))
        .expect("recovery entry");
    let recovery = admit(fixture, &mut sender, policy)
        .expect("recovery reservation")
        .expect("queued recovery");
    assert_eq!(recovery.first_sequence, 65536);
    fixture.drive_for(Duration::from_millis(250));
    assert_eq!(progress(fixture).primary, Some(recovery.last_sequence));
    let packets = fixture.take_video_wire_packets();
    let mut originals = packets.iter().filter(|p| p.ssrc == primary && !p.padding);
    assert_eq!(
        originals.next().expect("accepted prefix").sequence_number,
        65534
    );
    let resumed = originals.next().expect("first recovery packet");
    assert_eq!(
        (resumed.sequence_number, resumed.timestamp),
        (0, join_tick.wrapping_add(9999))
    );
    assert!(originals.all(|p| p.timestamp == resumed.timestamp));
    let frame = fixture.receive_video_frame();
    assert_eq!(frame.rtp_timestamp, resumed.timestamp);
    support::decode_stock_sequence(&[&frame], "VP8", |_, width, height, luma| {
        assert_eq!((width, height), (1280, 720));
        assert!(luma[32 * 1280 + 32].abs_diff(48) < 16);
    });

    // Both offsets survive wrap, including an output starting late in P.
    for second in 0..2 {
        fixture.advance_clock_without_poll(Duration::from_millis(if second == 0 {
            1000
        } else {
            995
        }));
        let report_at = fixture.at();
        assert!(fixture.connection.sender_report_due(report_at));
        fixture.connection.set_sender_report_time(
            report_at,
            Some(pulsebeam_rtc::SenderReportTime {
                opus_rtp: 0,
                video_rtp: join_tick.wrapping_add(103_000 + second * 90_000),
                ntp_seconds: 1234 + second,
                ntp_fraction: 0,
            }),
        );
        fixture.drive_for(Duration::from_millis(5));
        assert_eq!(
            progress(fixture).sender_report,
            Some((1 << 32) + u64::from(join_tick) + 100_999 + u64::from(second) * 90_000)
        );
    }
}

#[test]
fn direct_fragmented_video_preserves_caller_timing_markers_and_opaque_dd() {
    let mut fixture = PeerFixture::connected_bounded_video_dd(PROTECTED_UDP_CEILING);
    assert_gcm(&mut fixture);
    let sources = fixture.send_stock_h264_keyframe_source();
    assert!(sources.len() >= 3);
    let timestamp = sources[0].header.timestamp;
    let mut expected_dd = Vec::new();
    let mid = fixture.sender_mid.clone();
    let policy = BoundedRtp {
        max_wire_bytes: PROTECTED_UDP_CEILING,
        max_primary_wire_bytes: None,
        clock: None,
        scope: Some(MediaScope::new(std::num::NonZeroU128::MIN)),
        replace_queued: false,
    };
    fixture.take_udp_srtcp_peaks();
    fixture.lose_next_handoff(1_001);
    for (index, source) in sources.iter().enumerate() {
        assert_eq!(source.header.timestamp, timestamp);
        expected_dd.push(
            source
                .extensions
                .iter()
                .find(|value| value.uri.as_ref() == pulsebeam_core::dd::URI)
                .map(|value| value.value.to_vec()),
        );
        let mut packet = rtp_write(source.clone(), 1_000 + u64::try_from(index).unwrap());
        let at = fixture.at();
        if index == 0 {
            for limit in [512, 1200, 1232] {
                let budget = fixture
                    .connection
                    .fabric_rtp_payload_budget(&mid, None, &packet.extensions, limit)
                    .unwrap();
                let mut exact = packet.clone();
                exact.payload = vec![0; budget.payload_bytes()].into();
                let cap = limit.min(1200);
                let check = |primary| {
                    fixture.connection.check_fabric_rtp(
                        &mid,
                        None,
                        &exact,
                        BoundedRtp {
                            max_wire_bytes: cap,
                            max_primary_wire_bytes: Some(primary),
                            ..policy
                        },
                        None,
                    )
                };
                // This negotiated pair has the same extension layout on
                // both SSRCs. The OSN consumes the last two bytes on RTX.
                assert_eq!(check(cap - 2), Ok(()));
                assert_eq!(check(cap - 3), Err(WriteError::RtpTooLarge));
            }
            let rejected = fixture
                .connection
                .write_rtp_bounded(
                    at,
                    &mid,
                    None,
                    packet,
                    BoundedRtp {
                        max_wire_bytes: 12,
                        max_primary_wire_bytes: None,
                        ..policy
                    },
                )
                .expect_err("wire cap must refuse the fragment before consuming its index");
            assert_eq!(rejected.reason, WriteError::RtpTooLarge);
            packet = rejected.packet;
        }
        fixture
            .connection
            .write_rtp_bounded(at, &mid, None, packet, policy)
            .expect("write fragment on the independently bounded subscriber leg");
    }
    assert!(
        expected_dd.iter().any(Option::is_some),
        "stock keyframe emits DD"
    );
    let mut primary_ssrc = None;
    let mut originals = expected_dd
        .iter()
        .enumerate()
        .filter(|(index, _)| *index != 1);
    let mut recovered = false;
    for _ in &sources {
        let header = fixture.receive_video_wire_packet();
        assert_eq!(header.timestamp, timestamp);
        assert!(!header.padding);
        assert!(header.wire_bytes <= policy.max_wire_bytes);
        if header.ssrc == *primary_ssrc.get_or_insert(header.ssrc) {
            let (index, dd) = originals.next().expect("one send per surviving primary");
            assert_eq!(
                header.sequence_number,
                1_000 + u16::try_from(index).unwrap()
            );
            assert_eq!(header.marker, index + 1 == sources.len());
            assert_eq!(header.ext_vals.dependency_descriptor.as_ref(), dd.as_ref());
        } else {
            assert!(!recovered, "one repair for the packet lost after handoff");
            assert_eq!(
                header.ext_vals.dependency_descriptor.as_ref(),
                expected_dd[1].as_ref()
            );
            recovered = true;
        }
    }
    assert!(originals.next().is_none());
    assert!(recovered, "native NACK must produce a separate RTX packet");
    let [native_srtcp, _] = fixture.take_udp_srtcp_peaks();
    assert!(
        (1..=PROTECTED_UDP_CEILING).contains(&native_srtcp),
        "subscriber repair must include protected native feedback"
    );
    assert!(fixture.handoff_losses_consumed());
    let frame = fixture.receive_video_frame();
    assert_decoded_stock_keyframe(&frame);
}
