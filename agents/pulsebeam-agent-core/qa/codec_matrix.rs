//! Captured RTP replay at the portable ordering and encoded-unit seams.

#[cfg(test)]
use std::{
    collections::{BTreeMap, BTreeSet},
    num::NonZeroUsize,
    time::{Duration, Instant},
};

use pulsebeam_agent_core::media::units::Codec;
#[cfg(test)]
use pulsebeam_agent_core::media::{
    H264, Packet as MediaPacket, PacketBudget, av1,
    descriptor::{Publisher, Reader},
    jitter::{Buffer, GapReason, Input, Limits, Output, Push},
    units::{Depacketizer, Dependency, Event, Framing, OrderedPacket, Unit},
    vp8, vp9,
};
use serde_json::Value;
use sha2::{Digest as _, Sha256};
#[cfg(test)]
use wire_capture::{Cursor, Packet, PacketKind};

#[path = "codec_matrix/filtered.rs"]
mod filtered;

#[cfg(not(test))]
#[path = "codec_matrix/export.rs"]
mod export;

#[cfg(not(test))]
fn main() {
    export::run();
}

#[cfg(test)]
const SUMS: &str = include_str!(concat!(env!("CODEC_FIXTURES"), "/vp9-pilot/SHA256SUMS"));

fn sha256_hex(hash: Sha256) -> String {
    use std::fmt::Write;
    let mut result = String::with_capacity(64);
    for byte in hash.finalize() {
        write!(result, "{byte:02x}").unwrap();
    }
    result
}

struct Case<'a> {
    codec: &'a str,
    mode: &'a str,
    wire: &'a [u8],
    index: &'a str,
    observations: &'a str,
    faults: &'a str,
    encoded: &'a [u8],
    encoded_index: &'a str,
}

impl Case<'_> {
    fn codec(&self) -> Codec {
        match self.codec {
            "AV1" => Codec::Av1,
            "H264" => Codec::H264,
            "VP8" => Codec::Vp8,
            "VP9" => Codec::Vp9,
            unknown => panic!("unexpected codec {unknown}"),
        }
    }

    fn assert_bytes(&self, observed: &Value, index: usize, encoded_row: &str, data: &[u8]) {
        let witness = &observed["wire_units"][index];
        let label = format!("{} {} unit {index}", self.codec, self.mode);
        match self.codec() {
            Codec::Vp8 | Codec::H264 => assert_eq!(
                sha256_hex(Sha256::new_with_prefix(data)),
                witness["unit_sha256"].as_str().unwrap(),
                "{label}"
            ),
            Codec::Vp9 if !self.encoded.is_empty() => {
                let fields: Vec<_> = encoded_row.split('\t').collect();
                let offset = fields[10].parse::<usize>().unwrap();
                let size = fields[11].parse::<usize>().unwrap();
                assert!(data == &self.encoded[offset..offset + size], "{label}");
            }
            Codec::Vp9 => assert_eq!(
                sha256_hex(Sha256::new_with_prefix(data)),
                observed["pre_packetization_sha256"][index]
                    .as_str()
                    .unwrap(),
                "{label}"
            ),
            Codec::Av1 => assert_eq!(
                serde_json::to_value(av1_wire_obu_hashes(data)).unwrap(),
                witness["obus_sha256"],
                "{label}"
            ),
            Codec::Opus => unreachable!(),
        }
    }
}

#[cfg(test)]
const CASES: &[Case<'static>] = include!(env!("CODEC_CASES"));

#[cfg(test)]
fn pilots() -> impl Iterator<Item = &'static Case<'static>> {
    CASES.iter().filter(|case| !case.encoded.is_empty())
}

#[test]
fn exact_video_scope() {
    let temporal = ["L1T1", "L1T2", "L1T3"];
    let multi = [
        "L2T1",
        "L2T1h",
        "L2T2",
        "L2T2h",
        "L2T3",
        "L2T3h",
        "L3T1",
        "L3T1h",
        "L3T2",
        "L3T2h",
        "L3T3",
        "L3T3h",
        "S2T1",
        "S2T1h",
        "S2T2",
        "S2T2h",
        "S2T3",
        "S2T3h",
        "L2T2_KEY",
        "L2T2_KEY_SHIFT",
        "L2T3_KEY",
        "L3T1_KEY",
        "L3T2_KEY",
        "L3T3_KEY",
    ];
    let independent_three = ["S3T1", "S3T1h", "S3T2", "S3T2h", "S3T3", "S3T3h"];
    let mut expected = BTreeSet::new();
    for codec in ["H264", "VP8", "VP9", "AV1"] {
        expected.extend(temporal.map(|mode| (codec, mode)));
        if matches!(codec, "VP9" | "AV1") {
            expected.extend(multi.map(|mode| (codec, mode)));
        }
        if codec == "VP9" {
            expected.extend(independent_three.map(|mode| (codec, mode)));
        }
    }
    let actual: BTreeSet<_> = CASES.iter().map(|case| (case.codec, case.mode)).collect();
    assert_eq!(CASES.len(), 66);
    assert_eq!(actual, expected);
    assert_eq!(
        pilots().map(|case| case.mode).collect::<Vec<_>>(),
        ["L2T1", "S2T1"]
    );
}

fn captured_payload(bytes: &[u8]) -> (&[u8], &[u8]) {
    let packet = wire_capture::descriptor_rtp(bytes).expect("captured RTP with DD");
    (packet.payload, packet.descriptor)
}

fn av1_wire_obu_hashes(mut data: &[u8]) -> Vec<String> {
    let mut hashes = Vec::new();
    while let Some((&header, bytes)) = data.split_first() {
        assert_ne!(header & 2, 0, "canonical OBU is sized");
        let (extension, sized) = bytes.split_at(usize::from(header & 4 != 0));
        let (last, len) = sized
            .iter()
            .copied()
            .take(5)
            .enumerate()
            .scan(0_usize, |len, (i, byte)| {
                *len |= usize::from(byte & 0x7f) << (i * 7);
                Some((byte & 0x80 == 0, i + 1, *len))
            })
            .find_map(|(done, width, len)| done.then_some((width, len)))
            .unwrap();
        let (body, rest) = sized[last..].split_at(len);
        let mut hash = Sha256::new();
        hash.update([header & !2]);
        hash.update(extension);
        hash.update(body);
        hashes.push(sha256_hex(hash));
        data = rest;
    }
    hashes
}

#[cfg(test)]
fn repacketize(unit: &Unit<u8>, sequence: u32, timestamp: u32) -> Vec<MediaPacket<Vec<u8>>> {
    let budget = PacketBudget::new(560).unwrap();
    match &unit.framing {
        Framing::Whole if unit.codec == Codec::H264 => H264::new(budget)
            .unwrap()
            .packetize(sequence, timestamp, unit.data.clone())
            .unwrap()
            .collect(),
        Framing::Vp8 { partitions, .. } => {
            let payloads: Vec<_> = partitions
                .iter()
                .map(|range| &unit.data[range.clone()])
                .collect();
            vp8::packetize(budget, sequence, timestamp, &payloads)
                .unwrap()
                .collect()
        }
        Framing::Vp9 {
            descriptor,
            end_of_picture,
        } => vp9::packetize(
            budget,
            sequence,
            timestamp,
            *end_of_picture,
            descriptor,
            &unit.data,
        )
        .unwrap()
        .collect(),
        Framing::Av1 {
            new_sequence,
            end_of_picture,
            ..
        } => av1::packetize(
            budget,
            sequence,
            timestamp,
            *new_sequence,
            *end_of_picture,
            &unit.data,
        )
        .unwrap()
        .collect(),
        framing => panic!("not a video frame: {framing:?}"),
    }
}

#[cfg(test)]
fn transitive_ancestors(
    prior: &[BTreeSet<usize>],
    direct: impl IntoIterator<Item = usize>,
) -> BTreeSet<usize> {
    let mut ancestors = BTreeSet::new();
    for index in direct {
        ancestors.insert(index);
        ancestors.extend(prior[index].iter().copied());
    }
    ancestors
}

#[test]
fn independent_video_preserves_captured_frames_across_leg_sizes() {
    let mut seen = BTreeSet::new();
    for case in CASES.iter().filter(|case| {
        (case.mode.starts_with("L1T") && matches!(case.codec, "H264" | "VP8" | "VP9"))
            || (case.codec == "AV1" && case.mode == "L1T1")
    }) {
        seen.insert(case.codec);
        for slots in 1..=3 {
            replay_independent(case, slots);
        }
    }
    assert_eq!(seen, BTreeSet::from(["AV1", "H264", "VP8", "VP9"]));
}

#[cfg(test)]
fn replay_independent(case: &Case<'_>, slots: u8) {
    use pulsebeam_core::{
        fabric::{
            OwnedPacket,
            canonical::{self, Budget},
        },
        media::independent::{
            Codec as Binding,
            assembly::{Assembly, DropReason},
            av1 as main_av1, h264,
            ingress::{Ingress, Received, Transmission},
            output::{Candidate, Output},
        },
    };

    let observed: Value = serde_json::from_str(case.observations).unwrap();
    let mut rows = case.encoded_index.lines().skip(1);
    let mut capture = Cursor::new(case.wire, case.index).unwrap();
    let main = main_av1::Limits {
        level: 5,
        width: 1152,
        height: 720,
        high_tier: false,
        ten_bit: false,
        monochrome: false,
    };
    let limits = h264::Limits {
        level_idc: 31,
        width: 1152,
        height: 720,
    };
    let start = Instant::now();
    let timeout = Duration::from_millis(400);
    let lifetime = Duration::from_millis(120);
    let codec = match case.codec() {
        Codec::Av1 => Binding::Av1(main),
        Codec::H264 => Binding::H264(limits),
        Codec::Vp8 => Binding::Vp8 {
            width: 1152,
            height: 720,
        },
        Codec::Vp9 => Binding::Vp9 {
            width: 1152,
            height: 720,
        },
        _ => unreachable!(),
    };
    let budget = Budget::new(512).unwrap();
    let binding = canonical::Binding {
        profile: codec.profile(),
        primary: 71,
        repair: Some(72),
    };
    let capacity = pulsebeam_core::rtp_window::Usage {
        packets: 4096,
        bytes: 2_000_000,
    };
    let mut assembly = Assembly::new(codec, [capacity; 3]);
    let mut output = Output::new(codec, 8, capacity, timeout, Some(u16::MAX)).unwrap();
    let mut receiver = Depacketizer::new(1, case.codec());
    let mut outgoing = u64::from(u16::MAX);
    let desired = slots - 1;
    let mut stalled = Output::new(codec, 2, capacity, timeout, Some(0)).unwrap();
    let mut stalled_dd = Reader::new();
    let mut stalled_frames = 0;
    let mut refused = 0;
    let mut full = 0;
    let mut recovery = None;
    let mut timed_out = false;
    for sender in [&mut output, &mut stalled] {
        sender
            .request(start, Some(desired), false, start + timeout)
            .unwrap();
    }
    assert_eq!(output.demand(), 1 << desired);
    let mut next_position = 0;
    let primary = |slot: u8, sequence: u64| sequence + u64::from(slot) * 32767;
    let mut publisher = None;
    let mut next = None;
    let mut input = Vec::new();
    let mut index = 0;
    while let Some(packet) = capture.next_due(Duration::MAX) {
        if packet.kind != PacketKind::Rtp {
            continue;
        }
        let now = start + packet.send_after;
        let expires = now + lifetime;
        let marker = packet.bytes[1] & 128 != 0;
        let packet = wire_capture::descriptor_rtp(packet.bytes).unwrap();
        let sequence = next.unwrap_or(u64::from(packet.sequence));
        assert_eq!(sequence as u16, packet.sequence);
        next = Some(sequence + 1);
        let edge = publisher.get_or_insert_with(|| {
            Ingress::new(
                codec,
                budget,
                &(0..slots)
                    .map(|slot| Some(primary(slot, sequence)))
                    .collect::<Vec<_>>(),
                pulsebeam_core::fabric::media_source::Limits {
                    positions: 4096.try_into().unwrap(),
                    max_age: lifetime,
                    max_idle: Duration::from_secs(2),
                },
                capacity,
                Duration::from_millis(100),
            )
            .unwrap()
        });
        input.push((sequence, packet.timestamp, marker, packet.payload));
        if !marker {
            continue;
        }
        let client = PacketBudget::new(1100).unwrap();
        // Replay the same capture on separate primaries with staggered
        // samples. The highest rank starts before any lower rank aligns.
        let mut selected = None;
        for slot in (0..slots).rev() {
            if index == 0 && slot != desired {
                edge.common_origin(slot).unwrap();
            }
            let mut ready = None;
            for &(sequence, timestamp, marker, payload) in input.iter().rev() {
                edge.admit(
                    slot,
                    now,
                    Received {
                        transmission: Transmission::Primary(primary(slot, sequence)),
                        arrival: now,
                        expires,
                        timestamp: timestamp.wrapping_add(u32::from(desired - slot) * 90),
                        marker,
                        payload,
                    },
                )
                .unwrap();
                assert!(ready.is_none());
                ready = edge.poll(slot, now).unwrap();
            }
            let unit = ready.unwrap();
            assert_eq!(unit.picture().slot, slot);
            assert_eq!(unit.first().get(), next_position);
            for packet in unit.packets() {
                let original = packet.original().unwrap();
                assert_eq!(original.position.get(), next_position);
                next_position += 1;
                assert_eq!(
                    original.dd.select(output.demand()).unwrap().priority,
                    if slot == desired {
                        canonical::Priority::Protect
                    } else {
                        canonical::Priority::Prune
                    }
                );
            }
            if slot == desired {
                selected = Some(unit);
            }
        }
        input.clear();
        let unit = selected.unwrap();
        let mut complete = None;
        for (i, packet) in unit.packets().iter().enumerate().rev() {
            let original = packet.original().unwrap();
            assert_eq!(
                original.profile as u8,
                match case.codec() {
                    Codec::H264 => 104,
                    Codec::Vp8 => 106,
                    Codec::Vp9 => 108,
                    Codec::Av1 => 110,
                    _ => unreachable!(),
                }
            );
            assert!(original.profile.payload_types().is_err());
            assert!(pulsebeam_core::fabric::Profile::from_pt(original.profile as u8).is_err());
            assert_eq!(original.dd.count(), 3);
            assert_eq!(original.timestamp, unit.sample() as u32);
            let mut wire = [0; 512];
            let sequence = (original.position.get() as u16).wrapping_add(65000);
            for osn in [None, Some(sequence)] {
                let tx = canonical::Transmission {
                    sequence: if osn.is_some() {
                        sequence.wrapping_add(1024)
                    } else {
                        sequence
                    },
                    osn,
                };
                let len = binding.write(budget, original, tx, &mut wire).unwrap();
                assert!(len + pulsebeam_core::fabric::SRTP_GCM_TAG_BYTES <= budget.bytes());
                assert_eq!(
                    wire[1] & 127,
                    original.profile as u8 + u8::from(osn.is_some())
                );
                let (decoded, hop) = binding.decode(budget, &wire[..len]).unwrap();
                assert_eq!((decoded, hop), (original, tx));
                // Deliver only one copy, alternating primary and repair.
                if osn.is_some() == (original.position.get() % 2 == 0) {
                    let received = OwnedPacket::try_from(decoded).unwrap();
                    assert!(received.same_content(packet));
                    complete = assembly.push(now, &received, expires).unwrap();
                }
            }
            assert_eq!(complete.is_some(), i == 0);
        }
        let complete = complete.unwrap();
        let meta = complete.metadata();
        assert_eq!(output.expire(now), None);
        output.push(now, complete.clone()).unwrap();
        let mut out = Vec::new();
        let reservation = output
            .prepare(now, capacity.packets, |_| Some(client))
            .unwrap();
        assert_eq!(
            reservation
                .commit(now, |_, packets| {
                    out = packets;
                    !out.is_empty()
                })
                .map(Candidate::wire),
            Some(meta)
        );
        // Refuse the second AU until its original deadline. Neither queue
        // pressure nor later continuations may renew the acquisition.
        if let Some(slot) = stalled.expire(now) {
            assert_eq!(slot, desired);
            assert!(!timed_out);
            assert!(now >= recovery.unwrap());
            timed_out = true;
            assert_eq!(stalled.demand(), 0);
            assert_eq!(stalled.deadline(), None);
            assert_eq!(output.demand(), 1 << desired);
            stalled
                .request(now, Some(desired), false, now + timeout)
                .unwrap();
        }
        assert_eq!(stalled.demand(), output.demand());
        match stalled.push(now, complete) {
            Ok(()) => (),
            Err(DropReason::Capacity) => full += 1,
            Err(reason) => panic!("unexpected sibling rejection: {reason:?}"),
        }
        if let Some(batch) = stalled.prepare(now, capacity.packets, |_| Some(client)) {
            let committed = batch.commit(now, |candidate, packets| {
                if stalled_frames == 1 && !timed_out {
                    assert!(candidate.picture.distance.is_some());
                    let deadline = candidate.expires + timeout;
                    assert_eq!(*recovery.get_or_insert(deadline), deadline);
                    refused += 1;
                    return false;
                }
                assert_eq!(candidate.wire(), meta);
                if stalled_frames == 1 {
                    assert!(candidate.picture.distance.is_none());
                }
                assert_eq!(packets.len(), out.len());
                for (packet, healthy) in packets.iter().zip(&out) {
                    assert_eq!(packet.payload, healthy.payload);
                    assert_eq!(packet.marker, healthy.marker);
                    let dd = stalled_dd
                        .read(packet.descriptor.as_deref().unwrap())
                        .unwrap();
                    assert_eq!(dd.frame_number, stalled_frames);
                }
                stalled_frames += 1;
                true
            });
            assert_eq!(committed.is_some(), index == 0 || timed_out);
        }
        let first = outgoing;
        let mut decoded = None;
        for (i, packet) in out.iter().enumerate() {
            assert_eq!(packet.marker, i + 1 == out.len());
            decoded = receiver
                .push(
                    1,
                    OrderedPacket {
                        sequence: outgoing,
                        timestamp: meta.sample,
                        rtp_time: None,
                        arrived_at: now,
                        marker: packet.marker,
                        payload: &packet.payload,
                        descriptor: packet.descriptor.as_deref(),
                    },
                )
                .unwrap();
            assert_eq!(decoded.is_some(), packet.marker);
            outgoing += 1;
        }
        let Some(Event::Unit(unit)) = decoded else {
            panic!("missing adapted {} unit {index}", case.codec)
        };
        assert_eq!(
            (unit.first_sequence, unit.last_sequence),
            (first, outgoing - 1)
        );
        let Dependency::Parsed(dd) = &unit.dependency else {
            panic!("missing client dependency descriptor")
        };
        let entry = meta.picture.distance.is_none();
        assert_eq!(dd.frame_number, u16::MAX.wrapping_add(index as u16));
        assert_eq!(dd.attached_structure.is_some(), entry);
        assert_eq!(dd.frame_dependencies.dtis.len(), 1);
        assert_eq!(
            dd.frame_dependencies.frame_diffs.as_slice(),
            if entry { &[][..] } else { &[1][..] }
        );
        case.assert_bytes(&observed, index, rows.next().unwrap(), &unit.data);
        index += 1;
    }
    assert!(input.is_empty());
    assert!(refused > 1 && full > 0 && timed_out);
    // First entry, then the second entry at frame 24 and its entire chain.
    assert_eq!(usize::from(stalled_frames), 1 + index - 24);
    assert_eq!(stalled.deadline(), None);
    assert_eq!(index, observed["wire_units"].as_array().unwrap().len());
}

#[test]
fn raw_and_republished_units_match_independent_observations() {
    let at = Instant::now();
    for case in CASES {
        let codec = case.codec();
        let label = format!("{} {}", case.codec, case.mode);
        let observed: Value = serde_json::from_str(case.observations).unwrap();
        let expected = observed["wire_units"].as_array().unwrap();
        let mut cursor = Cursor::new(case.wire, case.index).unwrap();
        let mut decoder = Depacketizer::new(0, codec);
        let mut republished = Depacketizer::new(1, codec);
        let mut publisher = Publisher::new(u16::MAX - 2);
        let mut outgoing = u64::from(u32::MAX) - 1;
        let mut encoded_rows = case.encoded_index.lines().skip(1);
        let mut by_frame = BTreeMap::new();
        let mut ancestors = Vec::new();
        let mut position = None::<u64>;
        let mut units = 0;
        while let Some(packet) = cursor.next_due(Duration::from_secs(2)) {
            if packet.kind != PacketKind::Rtp {
                continue;
            }
            let bytes = packet.bytes;
            let packet_time = packet.send_after;
            let raw = u16::from_be_bytes([bytes[2], bytes[3]]);
            let sequence = position.map_or(u64::from(raw), |old| {
                old + u64::from(raw.wrapping_sub(old as u16))
            });
            position = Some(sequence);
            let timestamp = u32::from_be_bytes(bytes[4..8].try_into().unwrap());
            let (payload, dd) = captured_payload(bytes);
            let next = decoder
                .push(
                    0,
                    OrderedPacket {
                        sequence,
                        timestamp,
                        rtp_time: None,
                        arrived_at: at + packet_time,
                        marker: bytes[1] & 128 != 0,
                        payload,
                        descriptor: Some(dd),
                    },
                )
                .unwrap_or_else(|err| panic!("{label} packet {}: {err:?}", packet.index));
            let Some(event) = next else { continue };
            let Event::Unit(unit) = event else {
                panic!("{label} unit {units}: {event:?}")
            };
            let witness = &expected[units];
            let row = encoded_rows.next().unwrap();
            let fields: Vec<_> = row.split('\t').collect();
            assert_eq!(
                witness["rtp_timestamp"].as_u64(),
                Some(u64::from(timestamp)),
                "{label} unit {units}"
            );
            let packets = witness["packets"].as_array().unwrap();
            assert_eq!(
                packets.last().unwrap().as_u64(),
                Some(packet.index as u64),
                "{label} unit {units}"
            );
            assert_eq!(
                unit.last_sequence - unit.first_sequence + 1,
                packets.len() as u64,
                "{label} unit {units}"
            );
            let Dependency::Parsed(facts) = &unit.dependency else {
                panic!("{label} unit {units}: {:?}", unit.dependency)
            };
            assert_eq!(
                witness["dd"].as_u64(),
                Some(u64::from(facts.frame_number)),
                "{label} unit {units}"
            );
            assert_eq!(
                facts.spatial_id(),
                fields[2].parse::<u8>().unwrap(),
                "{label} unit {units}"
            );
            assert_eq!(
                facts.temporal_id(),
                fields[3].parse::<u8>().unwrap(),
                "{label} unit {units}"
            );
            // A sender can omit an already implied reference from the DD.
            let encoded_ancestors = transitive_ancestors(
                &ancestors,
                observed["encoder_dependencies"][units]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|prior| prior.as_u64().unwrap() as usize),
            );
            let wire_ancestors = transitive_ancestors(
                &ancestors,
                facts
                    .frame_dependencies
                    .frame_diffs
                    .iter()
                    .map(|diff| by_frame[&facts.frame_number.wrapping_sub(*diff)]),
            );
            assert_eq!(wire_ancestors, encoded_ancestors, "{label} unit {units}");
            ancestors.push(encoded_ancestors);
            assert!(by_frame.insert(facts.frame_number, units).is_none());
            case.assert_bytes(&observed, units, row, &unit.data);
            let mut authored = facts.as_ref().clone();
            authored.frame_number = publisher.next_frame();
            for packet in repacketize(&unit, outgoing as u32, timestamp) {
                assert_eq!(packet.sequence, outgoing as u32, "{label} unit {units}");
                let accepted =
                    publisher.write_if(&packet, packet.first.then_some(&authored), |ext| {
                        let result = republished
                            .push(
                                1,
                                OrderedPacket {
                                    sequence: outgoing,
                                    timestamp,
                                    rtp_time: Some(u64::from(timestamp)),
                                    arrived_at: at + packet_time,
                                    marker: packet.marker,
                                    payload: &packet.payload,
                                    descriptor: Some(ext),
                                },
                            )
                            .unwrap_or_else(|err| panic!("{label} republish {units}: {err:?}"));
                        if packet.last {
                            let Some(Event::Unit(output)) = result else {
                                panic!("{label} republish {units}: {result:?}");
                            };
                            assert!(
                                output.data == unit.data,
                                "{label} republish unit {units}: bytes differ"
                            );
                            assert_eq!(
                                output.rtp_time,
                                Some(u64::from(timestamp)),
                                "{label} republish {units}"
                            );
                            let Dependency::Parsed(dd) = output.dependency else {
                                panic!("{label} republish {units}: {:?}", output.dependency);
                            };
                            assert_eq!(
                                dd.frame_number, authored.frame_number,
                                "{label} republish {units}"
                            );
                            assert_eq!(
                                dd.frame_dependencies, facts.frame_dependencies,
                                "{label} republish {units}"
                            );
                        } else {
                            assert!(
                                result.is_none(),
                                "{label} republish {units}: unfinished unit"
                            );
                        }
                        true
                    });
                assert_eq!(accepted, Ok(true), "{label} republish unit {units}");
                outgoing += 1;
            }
            units += 1;
        }
        assert_eq!(units, expected.len(), "{label}");
    }
}

#[test]
fn producer_repacketizes_encoder_authored_spatial_references() {
    let at = Instant::now();
    for pilot in pilots() {
        assert_digest(pilot.mode, "encoded.bin", pilot.encoded);
        assert_digest(pilot.mode, "encoded.tsv", pilot.encoded_index.as_bytes());
        let observed: Value = serde_json::from_str(pilot.observations).unwrap();
        let units = observed["wire_units"].as_array().unwrap();
        let dependencies = observed["encoder_dependencies"].as_array().unwrap();
        let mut capture = Cursor::new(pilot.wire, pilot.index).unwrap();
        let mut input_dd = Reader::new();
        let mut output_dd = Reader::new();
        let mut publisher =
            Publisher::new(u16::try_from(units[0]["dd"].as_u64().unwrap()).unwrap());
        let mut receiver = Depacketizer::new(1, Codec::Vp9);
        let mut sequence = u64::from(u32::MAX) - 1;
        let mut completed = 0;
        let mut structures = 0;
        for (i, row) in pilot.encoded_index.lines().skip(1).enumerate() {
            let fields: Vec<_> = row.split('\t').collect();
            assert_eq!(fields[0].parse::<usize>().unwrap(), i);
            let offset = fields[10].parse::<usize>().unwrap();
            let size = fields[11].parse::<usize>().unwrap();
            let encoded = &pilot.encoded[offset..offset + size];
            let first = usize::try_from(units[i]["packets"][0].as_u64().unwrap()).unwrap();
            let original = loop {
                let original = capture.next_due(Duration::from_secs(2)).unwrap();
                if original.index == first {
                    break original;
                }
            };
            let (payload, dd) = captured_payload(original.bytes);
            let facts = input_dd.read(dd).unwrap();
            assert!(facts.start_of_frame);
            assert_eq!(facts.spatial_id(), fields[2].parse::<u8>().unwrap());
            assert_eq!(facts.temporal_id(), fields[3].parse::<u8>().unwrap());
            let mut expected_diffs: Vec<_> = dependencies[i]
                .as_array()
                .unwrap()
                .iter()
                .map(|prior| {
                    u16::try_from(i - usize::try_from(prior.as_u64().unwrap()).unwrap()).unwrap()
                })
                .collect();
            let mut captured_diffs = facts.frame_dependencies.frame_diffs.to_vec();
            expected_diffs.sort_unstable();
            captured_diffs.sort_unstable();
            assert_eq!(captured_diffs, expected_diffs, "{} unit {i}", pilot.mode);
            structures += usize::from(facts.attached_structure.is_some());
            let (descriptor, _) = vp9::Descriptor::parse(payload).unwrap();
            let timestamp = u32::try_from(units[i]["rtp_timestamp"].as_u64().unwrap()).unwrap();
            let budget = PacketBudget::new(468).unwrap();
            let packets = vp9::packetize(
                budget,
                sequence as u32,
                timestamp,
                fields[8] == "1",
                &descriptor,
                encoded,
            )
            .unwrap();
            for packet in packets {
                assert_eq!(packet.sequence, sequence as u32);
                assert!(
                    publisher
                        .write_if(&packet, packet.first.then_some(&facts), |ext| {
                            let parsed = output_dd.read(ext).unwrap();
                            assert_eq!(parsed.start_of_frame, packet.first);
                            assert_eq!(parsed.end_of_frame, packet.last);
                            assert_eq!(parsed.frame_number, facts.frame_number);
                            assert_eq!(parsed.frame_dependencies, facts.frame_dependencies);
                            assert_eq!(
                                parsed.attached_structure.as_deref(),
                                packet
                                    .first
                                    .then_some(facts.attached_structure.as_deref())
                                    .flatten()
                            );
                            let result = receiver
                                .push(
                                    1,
                                    OrderedPacket {
                                        sequence,
                                        timestamp,
                                        rtp_time: None,
                                        arrived_at: at,
                                        marker: packet.marker,
                                        payload: &packet.payload,
                                        descriptor: Some(ext),
                                    },
                                )
                                .unwrap();
                            if packet.last {
                                let Some(Event::Unit(unit)) = result else {
                                    panic!("{} unit {i}: {result:?}", pilot.mode)
                                };
                                assert_eq!(unit.data, encoded);
                                completed += 1;
                            } else {
                                assert!(result.is_none());
                            }
                            true
                        })
                        .unwrap()
                );
                sequence += 1;
            }
        }
        assert_eq!(completed, units.len());
        assert!(
            structures > 1,
            "{} must include a restarted structure",
            pilot.mode
        );
    }
}

#[cfg(test)]
type Jitter = Buffer<u64, Packet<'static>, Instant>;

#[cfg(test)]
fn drain(buffer: &mut Jitter, now: Instant, delivered: &mut Vec<Packet<'static>>) -> usize {
    let mut lost = 0;
    while let Some(output) = buffer.poll(now).expect("monotonic receiver clock") {
        match output {
            Output::Packet { input, .. } => delivered.push(input.packet),
            Output::Gap { sequence, reason } => {
                assert_eq!(reason, GapReason::Deadline);
                lost += usize::try_from(sequence.end - sequence.start).expect("bounded gap");
            }
        }
    }
    lost
}

#[cfg(test)]
fn replay(
    cursor: &mut Cursor<'static>,
    buffer: &mut Jitter,
    start: Instant,
    excluded: &[usize],
    reorder: Option<usize>,
) -> (Vec<Packet<'static>>, usize) {
    let mut delivered = Vec::new();
    let mut held = None;
    let mut reordered = false;
    let mut observed_loss = 0;
    let mut previous = None::<u64>;
    // Step through recorded time, including idle time for gap expiration.
    for millis in 0..=1000 {
        let elapsed = Duration::from_millis(millis);
        let now = start + elapsed;
        while let Some(packet) = cursor.next_due(elapsed) {
            if packet.kind != PacketKind::Rtp || excluded.contains(&packet.index) {
                continue;
            }
            let [_, _, a, b, c, d, e, f, ..] = packet.bytes else {
                panic!("incomplete RTP fixed header");
            };
            let raw = u16::from_be_bytes([*a, *b]);
            let sequence = previous.map_or(u64::from(raw), |anchor| {
                pulsebeam_core::rtp_serial::extend_u16(raw, anchor)
                    .expect("unambiguous corpus position")
            });
            previous = Some(sequence);
            let input = || Input {
                source: packet.epoch,
                sequence,
                timestamp: u32::from_be_bytes([*c, *d, *e, *f]),
                arrived_at: now,
                retained_bytes: NonZeroUsize::new(packet.bytes.len()).expect("nonempty RTP"),
                packet,
            };
            if reorder == Some(packet.index) {
                held = Some(input());
                continue;
            }
            assert!(matches!(buffer.push(now, input()), Push::Queued));
            if let Some(earlier) = held.take() {
                assert!(matches!(
                    buffer.push(now, input()),
                    Push::Rejected {
                        reason: pulsebeam_agent_core::media::jitter::Rejected::Duplicate,
                        ..
                    }
                ));
                assert!(matches!(buffer.push(now, earlier), Push::Queued));
                reordered = true;
            }
        }
        observed_loss += drain(buffer, now, &mut delivered);
    }
    assert_eq!(reordered, reorder.is_some());
    (delivered, observed_loss)
}

#[cfg(test)]
fn assert_digest(mode: &str, name: &str, data: &[u8]) {
    let expected_name = format!("{mode}/{name}");
    let expected = SUMS.lines().find_map(|line| {
        let (digest, name) = line.split_once("  ")?;
        (name == expected_name).then_some(digest)
    });
    assert_eq!(
        Some(sha256_hex(Sha256::new_with_prefix(data)).as_str()),
        expected
    );
}

#[cfg(test)]
fn membership(delivered: &[Packet<'_>], frames: &[Vec<usize>]) -> Vec<usize> {
    let present: BTreeSet<_> = delivered.iter().map(|packet| packet.index).collect();
    frames
        .iter()
        .enumerate()
        .filter_map(|(unit, packets)| {
            packets
                .iter()
                .all(|index| present.contains(index))
                .then_some(unit)
        })
        .collect()
}

#[test]
fn pilot_wire_order_loss_and_resume_are_observable() {
    for case in pilots() {
        assert_digest(case.mode, "wire.bin", case.wire);
        assert_digest(case.mode, "wire.tsv", case.index.as_bytes());
        assert_digest(case.mode, "observations.json", case.observations.as_bytes());
        let observed: Value =
            serde_json::from_str(case.observations).expect("authoring observations");
        let frames: Vec<Vec<usize>> = observed["wire_units"]
            .as_array()
            .expect("wire frames")
            .iter()
            .map(|row| {
                serde_json::from_value(row["packets"].clone()).expect("frame packet indexes")
            })
            .collect();
        let expected: Vec<_> = frames.iter().flatten().copied().collect();
        let mut cursor = Cursor::new(case.wire, case.index).expect("pilot cursor");
        let mut buffer = Jitter::new(0, Limits::default());
        let start = Instant::now();
        let (complete, loss) = replay(&mut cursor, &mut buffer, start, &[], Some(frames[0][1]));
        assert_eq!(loss, 0);
        assert_eq!(
            complete.iter().map(|x| x.index).collect::<Vec<_>>(),
            expected
        );
        assert!(complete.iter().all(|packet| packet.epoch == 0));

        // Drop the second lower frame after the stream has started. The
        // same-time upper sibling remains separately observable even in L2T1:
        // jitter orders packets; it does not make codec dependency decisions.
        let lost_unit = 2;
        let excluded = &frames[lost_unit];
        let epoch = cursor.rewind().expect("next capture lifetime");
        buffer.replace_source(epoch);
        let (with_loss, gaps) = replay(
            &mut cursor,
            &mut buffer,
            start + Duration::from_secs(2),
            excluded,
            None,
        );
        assert_eq!(gaps, excluded.len());
        assert!(with_loss.iter().all(|packet| packet.epoch == epoch));
        assert_eq!(
            with_loss.iter().map(|x| x.index).collect::<Vec<_>>(),
            expected
                .into_iter()
                .filter(|idx| !excluded.contains(idx))
                .collect::<Vec<_>>()
        );
        let wanted: Vec<_> = (0..frames.len()).filter(|&i| i != lost_unit).collect();
        assert_eq!(membership(&with_loss, &frames), wanted);
        assert!(wanted.contains(&(lost_unit + 1)));
        assert!(
            wanted.contains(&16),
            "later real encoder restart is observable"
        );

        let mut includes_wrong_frame = with_loss.clone();
        includes_wrong_frame.extend(
            complete
                .iter()
                .copied()
                .filter(|x| excluded.contains(&x.index)),
        );
        assert_ne!(membership(&includes_wrong_frame, &frames), wanted);
        let missing_resume: Vec<_> = with_loss
            .into_iter()
            .filter(|x| !frames[16].contains(&x.index))
            .collect();
        assert_ne!(membership(&missing_resume, &frames), wanted);
    }
}
