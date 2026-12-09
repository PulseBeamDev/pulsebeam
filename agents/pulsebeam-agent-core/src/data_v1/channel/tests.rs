#![allow(
    clippy::unwrap_used,
    reason = "test channels and fixtures use valid prepared facts"
)]

use super::*;
use crate::id::IdGenerator;
use core::num::{NonZeroU16, NonZeroU64};
use pulsebeam_core::fabric::packet::MAX_PACKET_BYTES;
use pulsebeam_proto::{
    data_control::{PublisherBinding, SubscriberBinding},
    data_endpoint::{self, Delivery, Endpoint, Format},
    state::{DataV1Delivery, QuicDataV1Parameters, SctpDataV1Parameters, track_binding::Transport},
};

fn accepted(parameters: SctpDataV1Parameters) -> TrackBinding {
    TrackBinding {
        transport: Some(Transport::SctpDataV1(parameters)),
    }
}

fn pair(ids: &mut IdGenerator) -> (Channel, Channel) {
    pair_with_delivery(ids, DataV1Delivery::Unreliable)
}

fn pair_with_delivery(ids: &mut IdGenerator, delivery: DataV1Delivery) -> (Channel, Channel) {
    let generation = ids.generation();
    let source = NonZeroU64::MIN;
    let stream = NonZeroU16::MIN;
    let physical = data_endpoint::Channel {
        association: generation,
        stream,
        incarnation: source,
    };
    let prepared = PreparedDataChannel {
        stream_id: stream.get(),
        negotiated: true,
        ordered: false,
        reliability: DataChannelReliability::MaxRetransmits(0),
        association_max_channels: Some(16),
    };
    let parameters = SctpDataV1Parameters {
        stream_id: Some(u32::from(stream.get())),
        packet_format: data_endpoint::FABRIC_PACKET,
        channel_incarnation: source.get(),
        rtp_ssrc: 3,
        delivery: delivery as i32,
    };
    let format = parameters.format().unwrap();
    let pub_binding = Binding {
        channel: physical,
        format,
        endpoint: Endpoint::Publisher(PublisherBinding { source }),
    };
    let sub_binding = Binding {
        endpoint: Endpoint::Subscriber(SubscriberBinding {
            source,
            branch: source,
        }),
        ..pub_binding
    };
    let different_delivery = if delivery == DataV1Delivery::Latest {
        DataV1Delivery::Unreliable
    } else {
        DataV1Delivery::Latest
    };
    let tx = Channel::from_accepted(ids.channel(), pub_binding, &prepared, &accepted(parameters))
        .unwrap();
    let rx = Channel::from_accepted(ids.channel(), sub_binding, &prepared, &accepted(parameters))
        .unwrap();
    for rejected in [
        TrackBinding { transport: None },
        accepted(SctpDataV1Parameters {
            stream_id: Some(2),
            ..parameters
        }),
        accepted(SctpDataV1Parameters {
            packet_format: 2,
            ..parameters
        }),
        accepted(SctpDataV1Parameters {
            channel_incarnation: 2,
            ..parameters
        }),
        accepted(SctpDataV1Parameters {
            rtp_ssrc: 4,
            ..parameters
        }),
        accepted(SctpDataV1Parameters {
            delivery: different_delivery as i32,
            ..parameters
        }),
    ] {
        assert_eq!(
            Channel::from_accepted(tx.id, pub_binding, &prepared, &rejected),
            Err(Error::Binding)
        );
    }
    assert_eq!(
        Channel::from_accepted(
            tx.id,
            pub_binding,
            &PreparedDataChannel {
                ordered: true,
                ..prepared
            },
            &accepted(parameters),
        ),
        Err(Error::Binding)
    );
    (tx, rx)
}

#[test]
fn latest_only_suppresses_an_older_unit_after_a_newer_delivery() {
    for mode in [DataV1Delivery::Unreliable, DataV1Delivery::Latest] {
        let (tx, rx) = pair_with_delivery(&mut IdGenerator::new(), mode);
        let mut publisher = Publisher::new(tx.binding, None, 10).unwrap();
        let mut receive = ReceiveChannel::new(rx, None).unwrap();
        let mut make = |byte| {
            publisher
                .admit(
                    tx.binding,
                    vec![byte; 1_025],
                    DataSendOptions::default(),
                    Duration::ZERO,
                )
                .unwrap()
        };
        let (oldest, middle, newest) = (make(0x10), make(0x11), make(0x12));
        let offer = |receive: &mut ReceiveChannel, unit: &OutgoingUnit, index, now| {
            let mut payload = vec![0; MAX_PACKET_BYTES];
            let size = unit.write(index, &mut payload).unwrap();
            payload.truncate(size);
            receive
                .handle(
                    &DataChannelEvent::Message {
                        generation: rx.binding.channel.association,
                        channel: rx.id,
                        binary: true,
                        payload,
                    },
                    now,
                )
                .unwrap()
        };
        let assert_no_control = |receive: &mut ReceiveChannel, now| {
            assert_eq!(receive.receipt_deadline(), None, "{mode:?}");
            assert_eq!(receive.repair_deadline(), None, "{mode:?}");
            assert_eq!(receive.next_receipt_control(now), Ok(None), "{mode:?}");
            assert_eq!(receive.next_repair_control(now), Ok(None), "{mode:?}");
        };

        for unit in [&oldest, &middle, &newest] {
            assert_eq!(offer(&mut receive, unit, 0, Duration::ZERO), None);
        }
        assert_eq!(receive.deadline(), Some(LIFETIME));
        let now = crate::data_v1::CONTROL_RETRY;
        assert_no_control(&mut receive, now);

        let mut delivered = Vec::new();
        for unit in [&middle, &newest, &oldest] {
            if let Some(assembled) = offer(&mut receive, unit, 1, now) {
                delivered.push(assembled);
            }
            assert_no_control(&mut receive, now);
        }
        let mut expected = vec![(11, 0x11), (12, 0x12)];
        if mode == DataV1Delivery::Unreliable {
            expected.push((10, 0x10));
        }
        let expected: Vec<_> = expected
            .into_iter()
            .map(|(unit_seq, byte)| AssembledUnit {
                unit_seq,
                captured_at: None,
                bytes: vec![byte; 1_025],
                fragment_descriptors: vec![],
            })
            .collect();
        assert_eq!(delivered, expected, "{mode:?}");
        // The assembly wake can remain armed until serviced, even with no partials left.
        receive.expire(LIFETIME);
        assert_eq!(receive.deadline(), None, "{mode:?}");
        assert_no_control(&mut receive, LIFETIME);
    }
}

#[test]
fn quic_confirmation_matches_exact_binding_without_sctp_preparation() {
    let mut ids = IdGenerator::new();
    let (tx, rx) = pair(&mut ids);
    let parameters = QuicDataV1Parameters {
        binding_id: u32::from(tx.binding.channel.stream.get()),
        packet_format: data_endpoint::FABRIC_PACKET,
        incarnation: tx.binding.channel.incarnation.get(),
        delivery: DataV1Delivery::Unreliable as i32,
        record_dd: false,
    };
    let quic = |parameters| TrackBinding {
        transport: Some(Transport::QuicDataV1(parameters)),
    };
    for mut channel in [tx, rx] {
        channel.binding.format = parameters.format().unwrap();
        assert_eq!(
            Channel::from_confirmed(channel.id, channel.binding, None, &quic(parameters)),
            Ok(channel)
        );
        for wrong in [
            QuicDataV1Parameters {
                binding_id: 2,
                ..parameters
            },
            QuicDataV1Parameters {
                packet_format: 2,
                ..parameters
            },
            QuicDataV1Parameters {
                incarnation: 2,
                ..parameters
            },
            QuicDataV1Parameters {
                delivery: DataV1Delivery::Latest as i32,
                ..parameters
            },
        ] {
            assert_eq!(
                Channel::from_confirmed(channel.id, channel.binding, None, &quic(wrong)),
                Err(Error::Binding)
            );
        }
        let prepared = PreparedDataChannel {
            stream_id: channel.binding.channel.stream.get(),
            negotiated: true,
            ordered: false,
            reliability: DataChannelReliability::MaxRetransmits(0),
            association_max_channels: Some(16),
        };
        assert_eq!(
            Channel::from_accepted(channel.id, channel.binding, &prepared, &quic(parameters)),
            Err(Error::Binding)
        );
    }
}

#[test]
fn reliable_control_dispatch_uses_only_the_exact_active_receiver_lease() {
    use pulsebeam_proto::{
        data_control::{
            self, BranchUnit, ControlOutcome, Expectation, SourceUnit, SubscriberControl,
            SubscriberObservation, subscriber_control, subscriber_observation,
        },
        state::{NativeDataControl, OwnedDataControl, codec, native_data_control},
    };
    let mut ids = IdGenerator::new();
    let (tx, mut rx) = pair(&mut ids);
    rx.binding.format =
        Format::negotiate(data_endpoint::FABRIC_PACKET, Delivery::Reliable).unwrap();
    let Endpoint::Subscriber(endpoint) = rx.binding.endpoint else {
        panic!("subscriber")
    };
    let generation = rx.binding.channel.association;
    let signaling = ids.channel();
    let owned = NonZeroU64::MIN;
    let now = Duration::ZERO;
    let mut receiver = ReceiveChannel::new_reliable(rx, None, owned, signaling).unwrap();
    let mut sender = Publisher::new(tx.binding, None, 0).unwrap();
    let unit = sender
        .admit(
            tx.binding,
            vec![7],
            DataSendOptions::default(),
            Duration::ZERO,
        )
        .unwrap();
    let mut bytes = vec![0; MAX_PACKET_BYTES];
    let count = unit.write(0, &mut bytes).unwrap();
    bytes.truncate(count);
    assert_eq!(
        receiver.offer_binary(generation, rx.id, &bytes, now),
        Ok(None)
    );
    assert_eq!(receiver.next_receipt_control(now), Ok(None));
    let expectation = Expectation {
        unit: Some(BranchUnit {
            source: Some(SourceUnit {
                source_incarnation: endpoint.source.get(),
                unit_seq: Some(0),
            }),
            branch_incarnation: endpoint.branch.get(),
        }),
        fragment_count: 1,
    };
    let wrap = |owned, endpoint, observation| {
        let carrier = NativeDataControl {
            endpoint: Some(native_data_control::Endpoint::Subscriber(
                OwnedDataControl {
                    owned,
                    record: data_control::encode(
                        endpoint,
                        &SubscriberObservation {
                            record: Some(observation),
                        },
                    )
                    .unwrap(),
                },
            )),
        };
        let bytes = codec::encode_data_control(&carrier).unwrap();
        let codec::NativeFrame::Data(decoded) = codec::decode_server_frame(&bytes).unwrap() else {
            panic!("explicit control frame")
        };
        decoded
    };
    let offer = subscriber_observation::Record::Expectation(expectation);
    assert_eq!(
        receiver.handle_control(ids.generation(), signaling, wrap(1, endpoint, offer), now),
        Err(Error::Binding)
    );
    assert_eq!(
        receiver.handle_control(generation, rx.id, wrap(1, endpoint, offer), now),
        Err(Error::Binding)
    );
    assert_eq!(
        receiver.handle_control(generation, signaling, wrap(9, endpoint, offer), now),
        Err(Error::Binding)
    );
    let different = SubscriberBinding {
        branch: NonZeroU64::MAX,
        ..endpoint
    };
    let wrong = Expectation {
        unit: Some(BranchUnit {
            branch_incarnation: different.branch.get(),
            ..expectation.unit.unwrap()
        }),
        ..expectation
    };
    assert_eq!(
        receiver.handle_control(
            generation,
            signaling,
            wrap(
                1,
                different,
                subscriber_observation::Record::Expectation(wrong)
            ),
            now
        ),
        Err(Error::Control(data_control::Error::Binding))
    );
    assert_eq!(receiver.next_receipt_control(now), Ok(None));
    let ReceiverControl::Expected {
        response,
        assembled: Some(assembled),
    } = receiver
        .handle_control(generation, signaling, wrap(1, endpoint, offer), now)
        .unwrap()
    else {
        panic!("assembled only after matching expectation")
    };
    assert_eq!(assembled.bytes, vec![7]);
    let unwrap = |carrier: NativeDataControl| {
        let Some(native_data_control::Endpoint::Subscriber(frame)) = carrier.endpoint else {
            panic!("subscriber response")
        };
        assert_eq!(frame.owned, 1);
        data_control::decode::<SubscriberControl>(endpoint, &frame.record)
            .unwrap()
            .record
            .unwrap()
    };
    let subscriber_control::Record::ExpectationOutcome(propagation) = unwrap(response) else {
        panic!("propagation ACK")
    };
    assert_eq!(propagation.expectation, Some(expectation));
    assert_eq!(propagation.outcome, ControlOutcome::Confirmed as i32);
    let Some(ReceiverReceipt::Send(receipt)) = receiver.next_receipt_control(now).unwrap() else {
        panic!("assembly receipt")
    };
    assert_eq!(
        unwrap(receipt),
        subscriber_control::Record::AssemblyReceipt(expectation)
    );
    let ack = subscriber_observation::Record::ReceiptAck(expectation);
    assert_eq!(
        receiver.handle_control(generation, signaling, wrap(1, endpoint, ack), now),
        Ok(ReceiverControl::ReceiptAck { settled: true })
    );
    assert_eq!(receiver.next_receipt_control(LIFETIME), Ok(None));
    assert!(receiver.close(generation, rx.id));
    assert_eq!(
        receiver.handle_control(generation, signaling, wrap(1, endpoint, offer), LIFETIME),
        Err(Error::Binding)
    );

    let mut interrupted = ReceiveChannel::new_reliable(rx, None, owned, signaling).unwrap();
    assert!(matches!(
        interrupted.handle_control(generation, signaling, wrap(1, endpoint, offer), now),
        Ok(ReceiverControl::Expected {
            assembled: None,
            ..
        })
    ));
    assert!(interrupted.close(generation, rx.id));
    assert_eq!(
        interrupted.offer_binary(generation, rx.id, &bytes, now),
        Err(Error::Binding)
    );
    assert_eq!(interrupted.next_receipt_control(now), Ok(None));

    let mut replacement = rx;
    replacement.id = ids.channel();
    replacement.binding.channel.incarnation = NonZeroU64::MAX;
    let mut fresh = ReceiveChannel::new_reliable(replacement, None, owned, signaling).unwrap();
    assert_eq!(
        fresh.offer_binary(generation, rx.id, &bytes, now),
        Err(Error::Binding)
    );
    assert_eq!(
        fresh.offer_binary(generation, replacement.id, &bytes, now),
        Ok(None)
    );
    assert_eq!(fresh.next_receipt_control(now), Ok(None));
    assert!(matches!(
        fresh.handle_control(generation, signaling, wrap(1, endpoint, offer), now),
        Ok(ReceiverControl::Expected {
            assembled: Some(_),
            ..
        })
    ));
    assert!(matches!(
        fresh.next_receipt_control(now),
        Ok(Some(ReceiverReceipt::Send(_)))
    ));
}

#[test]
fn reliable_sender_retries_original_bytes_until_exact_publisher_control_ack() {
    use pulsebeam_proto::{
        data_control::{self, PublisherObservation, SourceUnit, publisher_observation},
        state::{NativeDataControl, OwnedDataControl, native_data_control::Endpoint as Role},
    };
    let mut ids = IdGenerator::new();
    let (mut tx, _) = pair(&mut ids);
    tx.binding.format =
        Format::negotiate(data_endpoint::FABRIC_PACKET, Delivery::Reliable).unwrap();
    let Endpoint::Publisher(endpoint) = tx.binding.endpoint else {
        panic!("publisher")
    };
    let generation = tx.binding.channel.association;
    let signaling = ids.channel();
    let mut sender = SendChannel::new_reliable(tx, None, 8, NonZeroU64::MIN, signaling).unwrap();
    assert_eq!(sender.reliable_source(), Some(endpoint.source));
    let now = Duration::ZERO;
    let retry = crate::data_v1::CONTROL_RETRY;
    assert_eq!(
        sender.admit(vec![1; 1025], DataSendOptions::default(), now),
        Ok(8)
    );
    let mut originals = Vec::new();
    for _ in 0..2 {
        let operation = ids.operation();
        let DataChannelEffect::Send { payload, .. } =
            sender.next_effect(operation, now).unwrap().unwrap();
        originals.push(payload);
        sender.handle(
            &DataChannelEvent::Sent {
                operation,
                generation,
                channel: tx.id,
            },
            now,
        );
    }
    assert_eq!(sender.deadline(), Some(retry));
    let retry_operation = ids.operation();
    let DataChannelEffect::Send { payload, .. } =
        sender.next_effect(retry_operation, retry).unwrap().unwrap();
    assert_eq!(Some(&payload), originals.first());
    assert_eq!(sender.next_effect(ids.operation(), retry), Ok(None));
    let ack = |owned| NativeDataControl {
        endpoint: Some(Role::Publisher(OwnedDataControl {
            owned,
            record: data_control::encode(
                endpoint,
                &PublisherObservation {
                    record: Some(publisher_observation::Record::Admission(SourceUnit {
                        source_incarnation: endpoint.source.get(),
                        unit_seq: Some(8),
                    })),
                },
            )
            .unwrap(),
        })),
    };
    assert_eq!(
        sender.handle_publisher_control(ids.generation(), signaling, ack(1), retry),
        Err(Error::Binding)
    );
    assert_eq!(
        sender.handle_publisher_control(generation, tx.id, ack(1), retry),
        Err(Error::Binding)
    );
    assert_eq!(
        sender.handle_publisher_control(generation, signaling, ack(7), retry),
        Err(Error::Binding)
    );
    assert_eq!(
        sender.handle_publisher_control(generation, signaling, ack(1), retry),
        Ok(PublisherControl::Admitted { unit_seq: 8 })
    );
    assert_eq!(
        sender.handle_publisher_control(generation, signaling, ack(1), retry),
        Ok(PublisherControl::Ignored)
    );
    assert_eq!(
        sender.handle(
            &DataChannelEvent::Sent {
                operation: retry_operation,
                generation,
                channel: tx.id
            },
            retry
        ),
        Progress::Ready
    );
    assert_eq!(
        sender.next_effect(ids.operation(), retry.saturating_mul(2)),
        Ok(None)
    );
    assert_eq!(sender.take_unconfirmed(LIFETIME, false), None);
    assert_eq!(sender.deadline(), None);

    assert_eq!(
        sender.admit(vec![2], DataSendOptions::default(), LIFETIME),
        Ok(9)
    );
    assert_eq!(
        sender.take_unconfirmed(LIFETIME.saturating_mul(2), false),
        Some(9)
    );
    assert_eq!(
        sender.take_unconfirmed(LIFETIME.saturating_mul(2), false),
        None
    );
    assert_eq!(
        sender.next_effect(ids.operation(), LIFETIME.saturating_mul(2)),
        Ok(None)
    );
}

#[test]
fn reliable_sender_backpressure_ack_and_host_cancel_do_not_extend_retention() {
    use pulsebeam_proto::{
        data_control::{
            self, OriginalDemand, PublisherObservation, SourceUnit, publisher_observation,
        },
        state::{NativeDataControl, OwnedDataControl, native_data_control::Endpoint as Role},
    };

    let mut ids = IdGenerator::new();
    let (tx, _) = pair_with_delivery(&mut ids, DataV1Delivery::Reliable);
    let Endpoint::Publisher(endpoint) = tx.binding.endpoint else {
        panic!("publisher")
    };
    let generation = tx.binding.channel.association;
    let signaling = ids.channel();
    let mut sender = SendChannel::new_reliable(tx, None, 8, NonZeroU64::MIN, signaling).unwrap();
    let now = Duration::ZERO;
    let before_expiry = LIFETIME.saturating_sub(Duration::from_millis(1));
    assert_eq!(
        sender.admit(vec![1; 1_025], DataSendOptions::default(), now),
        Ok(8)
    );
    let operation = ids.operation();
    assert!(sender.next_effect(operation, now).unwrap().is_some());
    assert_eq!(sender.next_effect(ids.operation(), before_expiry), Ok(None));
    assert_eq!(
        sender.admit(vec![], DataSendOptions::default(), before_expiry),
        Err(Error::Capacity)
    );
    assert_eq!(sender.deadline(), Some(LIFETIME));

    let unit = SourceUnit {
        source_incarnation: endpoint.source.get(),
        unit_seq: Some(8),
    };
    let frame = |endpoint, record| NativeDataControl {
        endpoint: Some(Role::Publisher(OwnedDataControl {
            owned: 1,
            record: data_control::encode(
                endpoint,
                &PublisherObservation {
                    record: Some(record),
                },
            )
            .unwrap(),
        })),
    };
    let ack = frame(endpoint, publisher_observation::Record::Admission(unit));
    let stale_source = PublisherBinding {
        source: NonZeroU64::MAX,
    };
    let stale_ack = frame(
        stale_source,
        publisher_observation::Record::Admission(SourceUnit {
            source_incarnation: stale_source.source.get(),
            ..unit
        }),
    );
    assert_eq!(
        sender.handle_publisher_control(ids.generation(), signaling, ack.clone(), before_expiry),
        Err(Error::Binding)
    );
    assert_eq!(
        sender.handle_publisher_control(generation, signaling, stale_ack, before_expiry),
        Err(Error::Control(data_control::Error::Binding))
    );
    assert_eq!(
        sender.handle_publisher_control(generation, signaling, ack, before_expiry),
        Ok(PublisherControl::Admitted { unit_seq: 8 })
    );
    assert_eq!(sender.deadline(), Some(LIFETIME));

    // Queue an original behind the host's unsettled send, then cancel that send.
    let request = frame(
        endpoint,
        publisher_observation::Record::RequestOriginal(OriginalDemand {
            unit: Some(unit),
            fragment_index: Some(1),
            request_id: 1,
        }),
    );
    assert_eq!(
        sender.handle_publisher_control(generation, signaling, request.clone(), before_expiry),
        Ok(PublisherControl::Ignored)
    );
    assert_eq!(
        sender.handle(
            &DataChannelEvent::SendFailed {
                operation,
                generation,
                channel: tx.id,
                message: "host canceled send".into(),
            },
            before_expiry,
        ),
        Progress::Rejected
    );
    assert_eq!(sender.deadline(), Some(LIFETIME));
    assert_eq!(sender.next_effect(ids.operation(), LIFETIME), Ok(None));
    assert!(matches!(
        sender.handle_publisher_control(generation, signaling, request, LIFETIME),
        Ok(PublisherControl::Reply(_))
    ));
}

#[test]
fn exact_host_completions_advance_only_one_record_at_a_time() {
    let mut ids = IdGenerator::new();
    let (tx, rx) = pair(&mut ids);
    let mut send = SendChannel::new(tx, None, 40).unwrap();
    let mut receive = ReceiveChannel::new(rx, None).unwrap();
    let now = Duration::ZERO;
    assert_eq!(
        send.admit(vec![0x37; 1_025], DataSendOptions::default(), now),
        Ok(40)
    );
    let first = ids.operation();
    let DataChannelEffect::Send {
        operation,
        generation,
        channel,
        binary,
        payload,
    } = send.next_effect(first, now).unwrap().unwrap();
    assert_eq!(operation, first);
    assert_eq!(channel, tx.id);
    assert!(binary);
    assert_eq!(send.next_effect(ids.operation(), now), Ok(None));
    assert_eq!(
        receive.offer_binary(ids.generation(), rx.id, &payload, now),
        Err(Error::Binding)
    );
    let inbound = |binary| DataChannelEvent::Message {
        generation,
        channel: rx.id,
        binary,
        payload: payload.clone(),
    };
    assert_eq!(receive.handle(&inbound(false), now), Ok(None));
    assert_eq!(receive.deadline(), None);
    assert_eq!(receive.handle(&inbound(true), now), Ok(None));
    assert_eq!(receive.deadline(), Some(LIFETIME));
    let wrong = DataChannelEvent::Sent {
        operation: ids.operation(),
        generation,
        channel,
    };
    assert_eq!(send.handle(&wrong, now), Progress::Ignored);
    assert_eq!(send.next_effect(ids.operation(), now), Ok(None));
    let complete = DataChannelEvent::Sent {
        operation,
        generation,
        channel,
    };
    assert_eq!(send.handle(&complete, now), Progress::Ready);
    let second = ids.operation();
    let DataChannelEffect::Send { payload, .. } = send.next_effect(second, now).unwrap().unwrap();
    assert_eq!(
        receive.offer_binary(generation, rx.id, &payload, now),
        Ok(Some(AssembledUnit {
            unit_seq: 40,
            captured_at: None,
            bytes: vec![0x37; 1_025],
            fragment_descriptors: vec![],
        }))
    );
    assert_eq!(send.handle(&complete, now), Progress::Ignored);
    assert_eq!(
        send.handle(
            &DataChannelEvent::Sent {
                operation: second,
                generation,
                channel
            },
            now
        ),
        Progress::Settled
    );
    assert_eq!(send.next_effect(ids.operation(), now), Ok(None));
    assert_eq!(
        receive.offer_binary(generation, rx.id, b"legacy", now),
        Err(Error::Packet(pulsebeam_core::fabric::WireError::Header))
    );
    assert!(receive.close(generation, rx.id));
    assert_eq!(
        receive.offer_binary(generation, rx.id, &payload, now),
        Err(Error::Binding)
    );
}

#[test]
fn expiry_does_not_reissue_work_while_the_host_still_owns_a_send() {
    let mut ids = IdGenerator::new();
    let (tx, _) = pair(&mut ids);
    let generation = tx.binding.channel.association;
    let channel = tx.id;
    let mut send = SendChannel::new(tx, None, 0).unwrap();
    assert_eq!(
        send.admit(vec![0; 1_025], DataSendOptions::default(), Duration::ZERO),
        Ok(0)
    );
    let operation = ids.operation();
    assert!(
        send.next_effect(operation, Duration::ZERO)
            .unwrap()
            .is_some()
    );
    assert!(send.expire(LIFETIME));
    assert_eq!(
        send.admit(vec![], DataSendOptions::default(), LIFETIME),
        Err(Error::Capacity)
    );
    assert_eq!(
        send.handle(
            &DataChannelEvent::Sent {
                operation,
                generation,
                channel
            },
            LIFETIME
        ),
        Progress::Ignored
    );
    assert_eq!(
        send.admit(vec![], DataSendOptions::default(), LIFETIME),
        Ok(1)
    );
    let operation = ids.operation();
    assert!(send.next_effect(operation, LIFETIME).unwrap().is_some());
    assert_eq!(
        send.handle(
            &DataChannelEvent::SendFailed {
                operation,
                generation,
                channel,
                message: "host rejected".into(),
            },
            LIFETIME
        ),
        Progress::Rejected
    );
    assert_eq!(send.next_effect(ids.operation(), LIFETIME), Ok(None));
    assert_eq!(
        send.handle(
            &DataChannelEvent::Closed {
                generation,
                channel,
                reset_complete: false
            },
            LIFETIME
        ),
        Progress::Closed
    );
    assert_eq!(
        send.admit(vec![], DataSendOptions::default(), LIFETIME),
        Err(Error::Binding)
    );
}
