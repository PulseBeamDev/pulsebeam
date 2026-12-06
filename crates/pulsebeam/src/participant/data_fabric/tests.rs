#![allow(
    clippy::unwrap_used,
    reason = "literal fixture and setup failure is a test failure"
)]

use super::*;
use data_record::{Capture, FRAGMENT_BYTES, MAX_RECORD_BYTES};
use pulsebeam_core::fabric::{Extension, Header};

pub(crate) fn data_image(record: &[u8], descriptor: Option<&[u8]>) -> Result<Vec<u8>, Error> {
    let identity = data_record::wire_identity(record).map_err(Error::Record)?;
    let extension = descriptor.map(|value| Extension {
        kind: ExtensionKind::DependencyDescriptor,
        value,
    });
    let packet = FabricPacket::new(
        Header {
            profile: Profile::Data,
            marker: identity.final_fragment(),
            sequence: 0,
            timestamp: 0,
        },
        extension.as_slice(),
        record,
    )
    .map_err(Error::Fabric)?;
    let mut image = vec![0; MAX_PACKET_BYTES];
    let size = Agreement::native_data(descriptor.is_some())
        .write(&packet, &mut image)
        .map_err(Error::Fabric)?;
    image.truncate(size);
    Ok(image)
}

impl Source {
    fn admit_record<'a>(
        &mut self,
        fanout: &'a mut SourceFanout,
        record: &[u8],
        now: Instant,
        time: DataTime,
    ) -> Result<Admission<'a>, Error> {
        let image = data_image(record, None)?;
        let packet = Agreement::native_data(false)
            .decode(&image)
            .map_err(Error::Fabric)?;
        self.admit_packet(fanout, &packet, now, time)
    }
}

struct Fixture {
    ledger: Source,
    fanout: SourceFanout,
}

impl Fixture {
    fn new(clock: Option<Clock<'_>>) -> Self {
        Self {
            ledger: Source::new(clock),
            fanout: SourceFanout::new(
                crate::route::fabric::local::Emission::new(
                    Profile::Data,
                    &[
                        ExtensionKind::DependencyDescriptor,
                        ExtensionKind::AbsoluteCaptureTime,
                    ],
                )
                .unwrap(),
            ),
        }
    }

    fn admit(&mut self, bytes: &[u8], now: Instant, stamp: u32) -> Result<Admission<'_>, Error> {
        self.ledger.admit_record(
            &mut self.fanout,
            bytes,
            now,
            DataTime {
                fallback: stamp ^ 0x0070_0000,
                reference: None,
            },
        )
    }

    fn admit_record_with_timestamp(
        &mut self,
        bytes: &[u8],
        now: Instant,
        timestamp: u32,
    ) -> Result<Admission<'_>, Error> {
        self.ledger.admit_record(
            &mut self.fanout,
            bytes,
            now,
            DataTime {
                fallback: timestamp,
                reference: None,
            },
        )
    }

    fn admit_image(
        &mut self,
        image: &[u8],
        now: Instant,
        stamp: u32,
    ) -> Result<Admission<'_>, Error> {
        let packet = Agreement::native_data(true)
            .decode(image)
            .map_err(Error::Fabric)?;
        self.ledger.admit_packet(
            &mut self.fanout,
            &packet,
            now,
            DataTime {
                fallback: stamp ^ 0x0070_0000,
                reference: None,
            },
        )
    }

    fn original(&self, unit_seq: u64, index: u16, now: Instant) -> Original<'_> {
        self.ledger.original(&self.fanout, unit_seq, index, now)
    }

    fn request_original(
        &mut self,
        binding: PublisherBinding,
        unit_seq: u64,
        index: u16,
        now: Instant,
    ) -> OriginalResolution {
        self.ledger
            .request_original(&self.fanout, binding, unit_seq, index, now)
    }

    fn original_unavailable(&mut self, demand: OriginalDemand, now: Instant) -> bool {
        self.ledger.original_unavailable(&self.fanout, demand, now)
    }
}

const CLOCK: Clock<'static> = Clock {
    id: "mic",
    epoch: 1,
};
pub(crate) const R4: [u8; 23] = [
    0x50, 0x44, 1, 0, 0, 0, 0, 0, 0, 0, 0, 3, 0, 1, 0, 2, 0, 1, 0, 0, 4, 1, b'b',
];
const R3_HEADER: [u8; 22] = [
    0x50, 0x44, 1, 0, 0, 0, 0, 0, 0, 0, 0, 3, 0, 0, 0, 2, 4, 0, 0, 0, 4, 1,
];
pub(crate) fn r3_record() -> Vec<u8> {
    [R3_HEADER.as_slice(), &[b'a'; 1_024]].concat()
}

fn fixture(unit_seq: u64, index: u16, count: u16, len: u32, bytes: &[u8]) -> Vec<u8> {
    let record = Record::new(
        data_record::Header {
            unit_seq,
            index,
            count,
            unit_len: len,
            capture: None,
        },
        bytes,
        None,
    )
    .unwrap();
    let mut out = vec![0; record.encoded_len()];
    record.write(&mut out).unwrap();
    out
}

#[test]
fn canonical_data_checks_marker_before_admission_and_retimes_without_losing_metadata() {
    use pulsebeam_core::fabric::packet::{Agreement, MAX_PACKET_BYTES, Offer};
    let fragment = [0xa5; 1024];
    let record = Record::new(
        data_record::Header {
            unit_seq: 0x1234_5678,
            index: 0,
            count: 1,
            unit_len: 1024,
            capture: Some(Capture {
                clock: CLOCK,
                nanos: -42,
                uncertainty_ns: Some(200),
            }),
        },
        &fragment,
        Some(CLOCK),
    )
    .unwrap();
    let mut payload = [0; MAX_RECORD_BYTES];
    assert_eq!(record.write(&mut payload).unwrap(), 1058);
    let metadata = [
        Extension {
            kind: ExtensionKind::DependencyDescriptor,
            value: &[0x63; 96],
        },
        Extension {
            kind: ExtensionKind::AbsoluteCaptureTime,
            value: &[0x39; 16],
        },
    ];
    let offer = Offer::current(Profile::Data, 0x000c);
    let agreement = Agreement::negotiate(Profile::Data, offer, offer).unwrap();
    let mut fixture = Fixture::new(Some(CLOCK));
    let now = Instant::now();
    for marker in [false, true] {
        let source_assertions = Header {
            profile: Profile::Data,
            marker,
            sequence: u32::MAX,
            timestamp: 77,
        };
        let packet = FabricPacket::new(source_assertions, &metadata, &payload).unwrap();
        let mut bytes = [0; MAX_PACKET_BYTES];
        let len = agreement.write(&packet, &mut bytes).unwrap();
        let packet = agreement.decode(bytes.get(..len).unwrap()).unwrap();
        let result = fixture.ledger.admit_packet(
            &mut fixture.fanout,
            &packet,
            now,
            DataTime {
                fallback: 999,
                reference: None,
            },
        );
        if !marker {
            assert!(matches!(result, Err(Error::Projection)));
            assert_eq!(fixture.fanout.endpoint_data_count(), 0);
            continue;
        }
        let sequence = result.unwrap().sequence;
        let normalized = fixture.fanout.endpoint_data(sequence).unwrap();
        assert_eq!(
            normalized.header(),
            Header {
                sequence: 0,
                timestamp: 999,
                ..source_assertions
            }
        );
        assert!(normalized.extensions().eq(metadata));
        assert_eq!(
            Record::decode(normalized.payload(), Some(CLOCK)).unwrap(),
            record
        );
    }
}

#[test]
fn data_admission_uses_only_current_qualified_capture_calibration() {
    use pulsebeam_clock::{
        domain::{ActiveExchange, Config, LocalOrigin, ReferenceQuality, ReferenceSample},
        time::{Binding, DomainId, Generation, GlobalInstant},
    };
    let origin = Instant::now();
    let mut source = Fixture::new(Some(CLOCK));
    let binding = Binding {
        domain: DomainId(1),
        generation: Generation(1),
    };
    let mut domain = ClockDomain::new(
        Config {
            track_capacity: 1,
            nominal_delay_ns: 0,
            max_past_ns: 10_000_000_000,
            max_future_ns: 1_000_000_000,
            observation_max_age_ns: 2_000_000_000,
            max_drift_ppm: 2_000,
            max_exchange_rtt_ns: 100_000_000,
            min_fit_span_ns: 100_000_000,
            lock_uncertainty_ns: 5_000_000,
            reorder_ns: 100_000_000,
            history_capacity: 4,
            slew_ppm: 1_000,
            max_phase_error_ns: 1_000_000_000,
        },
        binding,
        LocalOrigin {
            at: MonotonicTime::from_nanos(0),
            global: GlobalInstant::from_nanos(100_000_000_000),
        },
    )
    .unwrap();
    for tick in [1_000_000_000, 2_000_000_000] {
        let source = SourceTime::from_nanos(i64::try_from(tick).unwrap());
        let at = MonotonicTime::from_nanos(tick + 10_000_000);
        domain
            .observe_exchange(
                ActiveExchange {
                    binding,
                    source,
                    sent_at: MonotonicTime::from_nanos(tick - 10_000_000),
                    reference: ReferenceSample {
                        at,
                        global: GlobalInstant::from_nanos(
                            100_010_000_000 + i64::try_from(tick).unwrap(),
                        ),
                        quality: ReferenceQuality::Qualified {
                            uncertainty_ns: 100,
                        },
                    },
                    asymmetry_bound_ns: Some(0),
                },
                source,
                at,
            )
            .unwrap();
    }
    assert!(
        source
            .ledger
            .install_capture_reference(CLOCK, domain, origin, 3)
    );
    let now = origin + Duration::from_millis(2_200);
    let mut estimate = crate::clock::reference::Estimate {
        global: GlobalInstant::from_nanos(102_200_000_000),
        uncertainty_ns: Some(100),
        discipline: crate::clock::reference::Discipline::Locked,
        evidence_generation: 3,
        policy_generation: 0,
    };
    for (unit_seq, nanos, expected) in [
        (1, 2_100_000_000, 9_189_000),
        (2, 2_300_000_000, 9_198_000),
        (3, 2_100_000_000, 9_198_000),
    ] {
        if unit_seq == 3 {
            estimate.evidence_generation = 4;
        }
        let record = Record::new(
            data_record::Header {
                unit_seq,
                index: 0,
                count: 1,
                unit_len: 1,
                capture: Some(Capture {
                    clock: CLOCK,
                    nanos,
                    uncertainty_ns: Some(50),
                }),
            },
            b"x",
            Some(CLOCK),
        )
        .unwrap();
        let mut bytes = vec![0; record.encoded_len()];
        record.write(&mut bytes).unwrap();
        let admitted = source
            .ledger
            .admit_record(
                &mut source.fanout,
                &bytes,
                now,
                DataTime::from_reference(Some(estimate)),
            )
            .unwrap();
        assert_eq!(admitted.packet.header().timestamp, expected);
        assert_eq!(admitted.packet.payload(), bytes);
    }
}

#[test]
fn optional_descriptor_round_trips_through_bound_wan_live_and_repair() {
    use crate::route::fabric::local::RepairFragment;
    use pulsebeam_core::fabric::wan::Window;

    const BARE: [u8; 22] = [
        0x50, 0x44, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0,
    ];
    const CLIENT: [u8; 38] = [
        99, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 4, 0x22, 0xc0, 0, 0, 0x50, 0x44, 1, 0, 0, 0, 0, 0, 0, 0,
        0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0,
    ];
    const RTP: [u8; 42] = [
        0x90, 0xe6, 0, 0, 0, 0x70, 0, 42, 5, 6, 7, 10, 0xbe, 0xde, 0, 1, 0x22, 0xc0, 0, 0, 0x50,
        0x44, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0,
    ];
    let now = Instant::now();
    assert!(Agreement::native_data(false).decode(&BARE).is_err());
    assert_eq!(
        Agreement::native_data(false).decode(&CLIENT),
        Err(WireError::UnnegotiatedExtension)
    );
    let mut source = Fixture::new(None);
    let first = source.admit_image(&CLIENT, now, 42).unwrap();
    assert_eq!(first.sequence, 0);
    assert_eq!(first.packet.payload(), BARE);
    assert_eq!(project(first.packet, None), Err(Error::Projection));
    let mut tuple = [3, 1, 1, 4, 0, 0, 0, 0, 0, 0, 0, 0, 1, 5, 6, 7, 10];
    for (ssrc_end, repair) in [
        (10, None),
        (
            11,
            Some(RepairFragment {
                unit_seq: 0,
                index: 0,
            }),
        ),
    ] {
        tuple[16] = ssrc_end;
        let window = Window::from_tuple(tuple, 1 << 2).unwrap();
        let mut expected = RTP;
        expected[11] = ssrc_end;
        let mut wire = [0; 42];
        assert_eq!(window.write(0, first.packet, &mut wire), Ok(wire.len()));
        assert_eq!(wire, expected);
        let (position, received) = window.decode(&wire).unwrap();
        assert_eq!(position, 0);
        assert!(received.same_content(&first.packet.arrival_view(6).unwrap()));
        assert_eq!(
            project_sctp_record(&received, None, repair),
            Err(Error::Projection)
        );
        assert_eq!(
            project_record(&received, None, repair).unwrap().bytes(),
            b""
        );
        assert_eq!(packet_descriptor(&received), CLIENT.get(13..16));
    }
    let mut incorrectly_embedded = BARE;
    incorrectly_embedded[3] = 4;
    let incorrectly_embedded =
        FabricPacket::new(first.packet.header(), &[], incorrectly_embedded).unwrap();
    assert_eq!(
        project_record(&incorrectly_embedded, None, None),
        Err(Error::Record(data_record::Error::Flags))
    );
    assert!(!source.admit_image(&CLIENT, now, 0).unwrap().new_fragment);
    let mut conflict = CLIENT;
    conflict[15] = 1;
    assert_eq!(
        source.admit_image(&conflict, now, 0),
        Err(Error::SourceConflict)
    );
    assert_eq!(source.admit_image(&CLIENT, now, 0), Err(Error::Fenced));
}

pub(crate) fn maximum_dd_bytes(fragment: crate::route::fabric::local::RepairFragment) -> Vec<u8> {
    let count = fragment.index + 1;
    let dd = [0x80; data_record::MAX_DESCRIPTOR_BYTES];
    let record = Record::new(
        data_record::Header {
            unit_seq: fragment.unit_seq,
            index: fragment.index,
            count,
            unit_len: u32::from(count) * u32::try_from(FRAGMENT_BYTES).unwrap(),
            capture: Some(Capture {
                clock: CLOCK,
                nanos: -50,
                uncertainty_ns: Some(0),
            }),
        },
        &[0x61; FRAGMENT_BYTES],
        Some(CLOCK),
    )
    .unwrap();
    let mut raw = [0; MAX_RECORD_BYTES];
    assert_eq!(record.write(&mut raw), Ok(MAX_RECORD_BYTES));
    data_image(&raw, Some(&dd)).unwrap()
}

pub(crate) fn admit_dd_fixture(bytes: &[u8], sequence: u64, now: Instant) -> OwnedPacket {
    let mut source = Fixture::new(Some(CLOCK));
    source.ledger.next_sequence = sequence;
    let admitted = source.admit_image(bytes, now, 0).unwrap();
    assert_eq!(admitted.sequence, sequence);
    assert_eq!(admitted.packet.payload().len(), MAX_RECORD_BYTES);
    admitted.packet.clone()
}

pub(crate) fn reconstruct_dd_fixture(
    packet: &FabricPacket<impl AsRef<[u8]>, impl AsRef<[u8]>>,
    repair: Option<crate::route::fabric::local::RepairFragment>,
) -> Vec<u8> {
    project_record(packet, Some(CLOCK), repair).unwrap();
    let mut image = vec![0; MAX_PACKET_BYTES];
    let size = Agreement::native_data(true)
        .write(packet, &mut image)
        .unwrap();
    image.truncate(size);
    image
}

#[test]
fn maximum_dd_record_keeps_its_budget_across_wan_relay_and_repair() {
    use crate::route::fabric::local::RepairFragment;
    use core::num::NonZeroU32;
    use pulsebeam_core::fabric::{MAX_WAN_RTP_BYTES, wan::Window};

    let fragment = RepairFragment {
        unit_seq: 17,
        index: 0,
    };
    let sequence = 0;
    let raw = maximum_dd_bytes(fragment);
    let packet = admit_dd_fixture(&raw, sequence, Instant::now());
    let window =
        |ssrc| Window::new(Profile::Data, 0, 2, NonZeroU32::new(ssrc).unwrap(), 1 << 2).unwrap();
    let upstream = window(7);
    let downstream = window(8);
    let repair = downstream
        .repair_window(sequence, NonZeroU32::new(9).unwrap())
        .unwrap();
    let mut first_wire = [0; MAX_WAN_RTP_BYTES];
    let first_len = upstream.write(sequence, &packet, &mut first_wire).unwrap();
    assert_eq!(first_len + 16, 1190);
    let (position, first_hop) = upstream.decode(&first_wire[..first_len]).unwrap();

    let mut live_wire = [0; MAX_WAN_RTP_BYTES];
    let mut repair_wire = [0; MAX_WAN_RTP_BYTES];
    assert_eq!(
        downstream.write(position, &first_hop, &mut live_wire),
        Ok(first_len)
    );
    assert_eq!(
        repair.write(position, &first_hop, &mut repair_wire),
        Ok(first_len)
    );
    let live = downstream.decode(&live_wire[..first_len]).unwrap();
    let repaired = repair.decode(&repair_wire[..first_len]).unwrap();
    assert_eq!(live, repaired);
    let canonical = reconstruct_dd_fixture(&packet, None);
    assert_eq!(canonical.get(12..), raw.get(12..));
    for ((received, packet), demand) in [(live, None), (repaired, Some(fragment))] {
        assert_eq!(received, sequence);
        assert_eq!(reconstruct_dd_fixture(&packet, demand), canonical);
    }
}

#[test]
fn appendix_b_index_one_first_freezes_canonical_identity_and_projects_unchanged() {
    let now = Instant::now();
    let mut source = Fixture::new(None);
    assert!(matches!(
        source.admit(R4.get(..22).unwrap(), now, 0),
        Err(Error::Record(_))
    ));
    use pulsebeam_proto::data_control::{
        PublisherBinding, PublisherObservation, SourceUnit, publisher_observation,
    };
    let binding = PublisherBinding {
        source: core::num::NonZeroU64::new(12).unwrap(),
    };
    let ack = PublisherObservation {
        record: Some(publisher_observation::Record::Admission(SourceUnit {
            source_incarnation: 12,
            unit_seq: Some(3),
        })),
    };
    assert_eq!(source.original(3, 0, now), Original::Unavailable);
    let first = source.admit(&R4, now, 0x0102_0304).unwrap();
    assert!(first.new_fragment && first.new_unit);
    assert_eq!(
        first.first_unit(),
        Some(AdmittedUnit {
            unit_seq: 3,
            fragment_count: 2,
            expires: now + LIFETIME,
        })
    );
    assert_eq!(first.source_ack(binding), Some(ack));
    assert_eq!(first.sequence, 0);
    let frozen = first.packet.clone();
    assert_eq!(
        source.original(3, 0, now),
        Original::Unseen {
            expires: now + LIFETIME
        }
    );
    assert_eq!(
        source.original(3, 1, now),
        Original::Cached {
            sequence: 0,
            packet: &frozen,
            expires: now + LIFETIME
        }
    );
    assert_eq!(source.original(3, 2, now), Original::Unavailable);
    assert_eq!(source.original(3, 0, now + LIFETIME), Original::Unavailable);
    assert_eq!(source.original(3, 1, now + LIFETIME), Original::Unavailable);
    let retry = source
        .admit(&R4, now + Duration::from_secs(1), 0x1122_3344)
        .unwrap();
    assert!(!retry.new_fragment && !retry.new_unit);
    assert_eq!(retry.first_unit(), None);
    assert_eq!(retry.source_ack(binding), Some(ack));
    assert_eq!(retry.sequence, 0);
    assert_eq!(retry.packet, &frozen);
    let r3 = r3_record();
    let second = source
        .admit_record_with_timestamp(&r3, now + Duration::from_secs(1), 0xaaaa_bbbb)
        .unwrap();
    assert!(second.new_fragment && !second.new_unit);
    assert_eq!(second.first_unit(), None);
    assert_eq!(second.source_ack(binding), Some(ack));
    assert_eq!(second.sequence, 1);
    for (packet, sequence, marker, original) in [
        (&frozen, 0, true, R4.as_slice()),
        (second.packet, 1, false, r3.as_slice()),
    ] {
        assert_eq!(packet.header().profile, Profile::Data);
        assert_eq!(packet.header().sequence, sequence);
        assert_eq!(packet.header().marker, marker);
        assert_eq!(packet.header().timestamp, 0x0172_0304);
        assert_eq!(packet.payload(), original);
        assert_eq!(project(packet, None), Ok(original));
    }
    let invalid_marker = FabricPacket::new(
        Header {
            marker: false,
            ..frozen.header()
        },
        &[],
        frozen.payload(),
    )
    .unwrap();
    let unrelated_timestamp = FabricPacket::new(
        Header {
            timestamp: 4,
            ..frozen.header()
        },
        &[],
        frozen.payload(),
    )
    .unwrap();
    assert_eq!(project(&invalid_marker, None), Err(Error::Projection));
    assert_eq!(project(&unrelated_timestamp, None), Ok(R4.as_slice()));
    assert!(
        matches!(source.original(3, 0, now + Duration::from_secs(1)), Original::Cached { sequence: 1, packet, expires } if packet.payload() == r3 && expires == now + LIFETIME)
    );
    assert_eq!(source.admit(&R4, now + LIFETIME, 0), Err(Error::Expired));
    assert_eq!(source.admit(&r3, now + LIFETIME, 0), Err(Error::Expired));
}

#[test]
fn original_retrieval_coalesces_and_live_admission_wins_over_a_stale_reply() {
    let now = Instant::now();
    let retry = now + ORIGINAL_RETRY;
    let mut source = Fixture::new(None);
    let endpoint = PublisherBinding {
        source: core::num::NonZeroU64::MIN,
    };
    source.admit(&R4, now, 0).unwrap();
    let OriginalResolution::Request(demand) = source.request_original(endpoint, 3, 0, now) else {
        panic!("missing original request");
    };
    assert_eq!(demand.unit.unwrap().unit_seq, Some(3));
    assert_eq!(demand.fragment_index, Some(0));
    assert_eq!(
        source.request_original(endpoint, 3, 0, now),
        OriginalResolution::Pending
    );
    assert_eq!(
        source.request_original(endpoint, 3, 0, retry),
        OriginalResolution::Request(demand)
    );
    assert!(!source.original_unavailable(
        OriginalDemand {
            request_id: 2,
            ..demand
        },
        retry
    ));
    assert!(source.original_unavailable(demand, retry));
    assert!(!source.original_unavailable(demand, retry));
    assert_eq!(
        source.request_original(endpoint, 3, 0, retry),
        OriginalResolution::Unavailable
    );

    let packet = r3_record();
    let live = source.admit(&packet, retry, 0).unwrap();
    assert!(!live.new_unit && live.new_fragment);
    assert_eq!(live.packet.payload(), packet.as_slice());
    assert!(!source.original_unavailable(demand, retry));
    assert_eq!(
        source.request_original(endpoint, 3, 0, retry),
        OriginalResolution::Cached {
            sequence: 1,
            expires: now + LIFETIME
        }
    );
    assert_eq!(
        source.request_original(endpoint, 3, 0, now + LIFETIME),
        OriginalResolution::Unavailable
    );
}

#[test]
fn original_only_positions_survive_live_window_without_becoming_live() {
    let now = Instant::now();
    let mut source = Fixture::new(None);
    let original = source.admit(&R4, now, 7).unwrap();
    let position = original.sequence;
    let bytes = original.packet.payload().as_ptr();
    let hops = original.packet.remaining_hops();
    assert!(source.fanout.live_sequence_anchor(now).is_none());
    let retry = source.admit(&R4, now, 9).unwrap();
    assert_eq!(retry.sequence, position);
    assert_eq!(retry.packet.payload().as_ptr(), bytes);

    let fresh = fixture(4, 0, 1, 1, b"x");
    source.ledger.next_sequence = 4_097;
    let fresh = source.admit(&fresh, now, 10).unwrap().sequence;
    source.fanout.offer_retained_data(now, now, fresh).unwrap();
    assert_eq!(source.fanout.live_sequence_anchor(now), Some(fresh));
    assert!(source.fanout.transit(position, hops).is_none());
    assert_eq!(
        source
            .fanout
            .endpoint_data(position)
            .unwrap()
            .payload()
            .as_ptr(),
        bytes
    );
    assert_eq!(source.original(3, 1, now + LIFETIME), Original::Unavailable);
    source.ledger.expire(&mut source.fanout, now + LIFETIME);
    assert!(source.fanout.endpoint_data(position).is_none());
}

#[test]
fn changed_fragment_fences_source_but_mismatched_new_index_only_closes_unit() {
    let now = Instant::now();
    let mut source = Fixture::new(None);
    source.admit(&R4, now, 0).unwrap();
    let mismatched = fixture(3, 0, 1, 1, b"c");
    assert_eq!(source.admit(&mismatched, now, 0), Err(Error::UnitConflict));
    assert_eq!(source.fanout.endpoint_data_count(), 0);
    assert_eq!(source.admit(&R4, now, 0), Err(Error::Expired));
    let newest = fixture(4, 0, 1, 1, b"c");
    assert_eq!(source.admit(&newest, now, 0).unwrap().sequence, 1);
    let changed = fixture(4, 0, 1, 1, b"x");
    assert_eq!(source.admit(&changed, now, 0), Err(Error::SourceConflict));
    assert_eq!(source.original(4, 0, now), Original::Unavailable);
    assert_eq!(source.admit(&newest, now, 0), Err(Error::Fenced));
}

#[test]
fn window_and_caps_do_not_commit_rejected_units() {
    let now = Instant::now();
    let mut source = Fixture::new(None);
    for id in 0..64 {
        assert_eq!(
            source
                .admit(&fixture(id, 0, 1, 0, b""), now, 0)
                .unwrap()
                .sequence,
            id
        );
    }
    assert_eq!(
        source.admit(&fixture(511, 0, 1, 0, b""), now, 0),
        Err(Error::Capacity)
    );
    assert_eq!(source.ledger.max_seen, Some(63));
    let advance = fixture(512, 0, 1, 0, b"");
    assert_eq!(source.admit(&advance, now, 0).unwrap().sequence, 64);
    assert_eq!(source.fanout.endpoint_data_count(), 64);
    assert!(source.fanout.endpoint_data(0).is_none());
    assert_eq!(
        source.admit(&fixture(0, 0, 1, 0, b""), now, 0),
        Err(Error::Expired)
    );
    assert_eq!(
        source
            .admit(&fixture(1, 0, 1, 0, b""), now, 0)
            .unwrap()
            .sequence,
        1
    );
    let sparse = fixture(u64::MAX, 0, 1, 0, b"");
    assert_eq!(source.admit(&sparse, now, 0).unwrap().sequence, 65);
    assert_eq!(source.fanout.endpoint_data_count(), 1);
    assert!(source.fanout.endpoint_data(65).is_some());
    assert_eq!(
        source
            .admit(&fixture(u64::MAX - 511, 0, 1, 0, b""), now, 0)
            .unwrap()
            .sequence,
        66
    );
    assert_eq!(
        source.admit(&fixture(u64::MAX - 512, 0, 1, 0, b""), now, 0),
        Err(Error::Expired)
    );
}

#[test]
fn full_records_are_byte_bounded_and_capture_never_fabricates_act() {
    let now = Instant::now();
    let mut source = Fixture::new(Some(CLOCK));
    let mut raw = [0; MAX_RECORD_BYTES];
    let mut capped = false;
    'units: for unit_seq in 0..64 {
        for index in 0..64 {
            let record = Record::new(
                data_record::Header {
                    unit_seq,
                    index,
                    count: 64,
                    unit_len: 65_536,
                    capture: Some(Capture {
                        clock: CLOCK,
                        nanos: -50,
                        uncertainty_ns: Some(0),
                    }),
                },
                &[1; FRAGMENT_BYTES],
                Some(CLOCK),
            )
            .unwrap();
            assert_eq!(record.write(&mut raw), Ok(MAX_RECORD_BYTES));
            let sequence_before = source.ledger.next_sequence;
            match source.admit(&raw, now, 0) {
                Ok(admission) => {
                    assert_eq!(project(admission.packet, Some(CLOCK)), Ok(raw.as_slice()));
                    assert_eq!(
                        project(admission.packet, None),
                        Err(Error::Record(data_record::Error::Clock))
                    );
                    assert_eq!(admission.packet.extensions().count(), 0);
                }
                Err(error) => {
                    assert_eq!(error, Error::Capacity);
                    assert_eq!(source.ledger.next_sequence, sequence_before);
                    capped = true;
                    break 'units;
                }
            }
        }
    }
    assert!(capped);
    assert!(source.ledger.charged <= BYTE_LIMIT);
    source.ledger.expire(&mut source.fanout, now + LIFETIME);
    assert_eq!(source.ledger.live, 0);
    assert_eq!(source.fanout.endpoint_data_count(), 0);
    assert_eq!(
        source.admit(&fixture(0, 0, 1, 0, b""), now + LIFETIME, 0),
        Err(Error::Expired)
    );
}
