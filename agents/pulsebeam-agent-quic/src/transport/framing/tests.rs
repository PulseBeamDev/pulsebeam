use super::*;

const BINDING: NonZeroU16 = NonZeroU16::MIN;

fn framing() -> PacketFraming {
    PacketFraming::negotiate(1).unwrap()
}

fn encode(binding: NonZeroU16, frame: PacketFrame<'_>) -> Vec<u8> {
    let mut wire = vec![0; MAX_PACKET_BYTES + PacketFrame::SLICE_HEADER_BYTES];
    let len = frame.write(framing(), binding, &mut wire).unwrap();
    wire.truncate(len);
    wire
}

#[test]
fn reorder_and_duplicates_cannot_complete_missing_or_terminal_transfers() {
    let mut receiver = Receiver::new(framing(), BINDING);
    let now = Instant::now();
    let slice = |id, offset, bytes| PacketFrame::Slice {
        transfer: NonZeroU32::new(id).unwrap(),
        total: 6,
        offset,
        bytes,
    };
    let tail = encode(BINDING, slice(1, 3, b"def"));
    let head = encode(BINDING, slice(1, 0, b"abc"));
    assert_eq!(tail, [5, 0, 1, 0, 0, 0, 1, 0, 6, 0, 3, b'd', b'e', b'f']);
    assert_eq!(receiver.receive(now, &tail), Ok(None));
    assert_eq!(receiver.receive(now, &tail), Ok(None));
    assert_eq!(
        receiver.receive(now, &head).unwrap().unwrap().as_ref(),
        b"abcdef"
    );
    assert_eq!(receiver.receive(now, &tail), Ok(None));
    assert_eq!(receiver.receive(now, &head), Ok(None));

    let head = encode(BINDING, slice(2, 0, b"abc"));
    let conflict = encode(BINDING, slice(2, 2, b"X"));
    assert_eq!(receiver.receive(now, &head), Ok(None));
    assert_eq!(
        receiver.receive(now, &conflict),
        Err(ReceiveError::Conflict)
    );
    assert_eq!(
        receiver.receive(now, &encode(BINDING, slice(2, 3, b"def"))),
        Ok(None)
    );
    assert_eq!(receiver.next_deadline(), None);

    let unbound = encode(NonZeroU16::new(2).unwrap(), slice(3, 0, b"abc"));
    assert_eq!(receiver.receive(now, &unbound), Err(ReceiveError::Binding));
    assert!(receiver.active.is_empty());
    assert_eq!(receiver.high, 2);
    assert_eq!(
        receiver.receive(now, &encode(BINDING, slice(3, 0, b"abc"))),
        Ok(None)
    );
    let deadline = receiver.next_deadline().unwrap();
    receiver.expire(deadline);
    assert!(receiver.active.is_empty());
    assert_eq!(
        receiver.receive(deadline, &encode(BINDING, slice(3, 3, b"def"))),
        Ok(None)
    );
    assert_eq!(
        receiver.receive(now, &encode(BINDING, slice(100, 3, b"def"))),
        Ok(None)
    );
    assert_eq!(receiver.receive(now, &head), Ok(None));
}

#[test]
fn disabling_a_binding_abandons_its_incomplete_transfers_without_reopening_ids() {
    let mut receiver = Receiver::new(framing(), BINDING);
    let now = Instant::now();
    let frame = |id, offset, bytes| {
        encode(
            BINDING,
            PacketFrame::Slice {
                transfer: NonZeroU32::new(id).unwrap(),
                total: 6,
                offset,
                bytes,
            },
        )
    };
    let head = frame(1, 0, b"abc");
    let tail = frame(1, 3, b"def");
    assert_eq!(receiver.receive(now, &head), Ok(None));
    receiver.discard_active();
    assert_eq!(receiver.next_deadline(), None);
    assert_eq!(receiver.receive(now, &tail), Ok(None));
    assert_eq!(receiver.receive(now, &head), Ok(None));
    assert_eq!(receiver.receive(now, &frame(2, 0, b"abc")), Ok(None));
    assert_eq!(
        receiver
            .receive(now, &frame(2, 3, b"def"))
            .unwrap()
            .unwrap()
            .as_ref(),
        b"abcdef"
    );
}

#[test]
fn sender_keeps_fixed_offsets_on_backpressure_and_fails_without_replanning() {
    let mut sender = Sender::new(framing(), BINDING);
    let now = Instant::now();

    for (len, expected) in [
        (1147, SendProgress::Admitted),
        (1148, SendProgress::Partial),
    ] {
        let bytes: Box<[u8]> = vec![7; len].into();
        let mut receiver = Receiver::new(framing(), BINDING);
        sender.start(now, bytes.clone()).unwrap();
        assert_eq!(
            sender.offer_with(now, |wire| {
                assert_eq!(wire.len(), 1150);
                let whole = receiver.receive(now, wire).unwrap();
                assert_eq!(
                    whole.as_ref().map(AsRef::as_ref),
                    (expected == SendProgress::Admitted).then_some(bytes.as_ref())
                );
                Ok(())
            }),
            Ok(expected)
        );
        if sender.is_pending() {
            assert_eq!(
                sender.offer_with(now, |wire| {
                    assert_eq!(wire.len(), 20);
                    assert_eq!(
                        receiver.receive(now, wire).unwrap().unwrap().as_ref(),
                        bytes.as_ref()
                    );
                    Ok(())
                }),
                Ok(SendProgress::Admitted)
            );
        }
    }

    // Use a fresh binding to assert the initial transfer id below.
    let mut sender = Sender::new(framing(), BINDING);
    use crate::data_bindings::FabricOffer;
    use pulsebeam_core::fabric::{ExtensionKind, Profile};
    use pulsebeam_proto::state::QuicVideoDd;

    let offer = FabricOffer::CURRENT;
    let agreement = offer
        .bind_rtp_receiver(offer, Profile::Vp9, Some(QuicVideoDd::Require))
        .unwrap()
        .agreement;
    let mut payload = vec![7; MAX_PACKET_BYTES].into_boxed_slice();
    // Canonical VP9 packet with a three-byte mandatory DD and a full payload.
    payload[..16].copy_from_slice(&[101, 1, 0, 0, 0, 42, 0, 0, 0, 90, 0, 4, 0x22, 0xc0, 0, 0x11]);
    sender.start(now, payload.clone()).unwrap();
    let mut frames = Vec::new();
    let mut submit = |bytes: &[u8]| {
        frames.push(bytes.to_vec());
        Ok(())
    };
    assert_eq!(
        sender.offer_with(now, &mut submit),
        Ok(SendProgress::Partial)
    );
    assert_eq!(sender.offer_with(now, |bytes| {
        assert!(matches!(PacketFrame::decode(framing(), bytes).unwrap(), PacketFrame::Slice { transfer, offset: 1139, .. } if transfer.get() == 1));
        Err(DatagramAdmission::Full)
    }), Ok(SendProgress::Deferred(DatagramAdmission::Full)));
    assert_eq!(
        sender.offer_with(now, &mut submit),
        Ok(SendProgress::Admitted)
    );
    let [head, tail] = frames.as_slice() else {
        panic!("expected two sent slices")
    };
    assert_eq!(head.len(), 1150);
    assert_eq!(tail.len(), 152);
    let mut receiver = Receiver::new(framing(), BINDING);
    assert_eq!(receiver.receive(now, tail), Ok(None));
    let reassembled = receiver.receive(now, head).unwrap().unwrap();
    assert_eq!(reassembled.as_ref(), payload.as_ref());
    let packet = agreement.decode(reassembled.as_ref()).unwrap();
    assert_eq!(packet.header().profile, Profile::Vp9);
    let dd = packet.extensions().next().unwrap();
    assert_eq!(dd.kind, ExtensionKind::DependencyDescriptor);
    assert_eq!(dd.value, &[0xc0, 0, 0x11]);

    sender.start(now, payload.clone()).unwrap();
    assert_eq!(
        sender.offer_with(now, |_| Ok(())),
        Ok(SendProgress::Partial)
    );
    assert_eq!(
        sender.offer_with(now, |_| Err(DatagramAdmission::Size)),
        Err(SendError::Size)
    );
    assert_eq!(sender.offer_with(now, |_| panic!()), Ok(SendProgress::Idle));
    sender.start(now, payload.clone()).unwrap();
    assert_eq!(
        sender.offer_with(now, |_| Err(DatagramAdmission::Unsupported)),
        Err(SendError::Unsupported)
    );
    sender.start(now, payload).unwrap();
    assert_eq!(
        sender.offer_with(now.checked_add(LIFETIME).unwrap(), |_| panic!()),
        Err(SendError::Expired)
    );
}

fn sliced_data_fixture() -> Box<[u8]> {
    const LEN: usize = 1186;
    use pulsebeam_core::fabric::{
        Extension, ExtensionKind, FabricPacket, Header, Profile,
        packet::{Agreement, Offer},
    };
    use pulsebeam_proto::data_record::{Capture, Clock, Record};
    let desc = [0xdb; 96];
    let act = [0x24; 16];
    let extensions = [
        Extension {
            kind: ExtensionKind::DependencyDescriptor,
            value: &desc,
        },
        Extension {
            kind: ExtensionKind::AbsoluteCaptureTime,
            value: &act,
        },
    ];
    let mut payload = vec![7; LEN - 12 - 116];
    let fragment = vec![7; payload.len() - 34];
    let clock = Clock {
        id: "source",
        epoch: 1,
    };
    let capture = Capture {
        clock,
        nanos: -3,
        uncertainty_ns: Some(17),
    };
    let record = Record::new(
        pulsebeam_proto::data_record::Header {
            unit_seq: u64::MAX,
            index: 0,
            count: 1,
            unit_len: fragment.len().try_into().unwrap(),
            capture: Some(capture),
        },
        &fragment,
        Some(clock),
    )
    .unwrap();
    assert_eq!(record.write(&mut payload).unwrap(), payload.len());
    let header = Header {
        profile: Profile::Data,
        marker: true,
        sequence: u32::MAX,
        timestamp: 0xcafe_affe,
    };
    let packet = FabricPacket::new(header, &extensions, &payload).unwrap();
    let offer = Offer::current(Profile::Data, 0x000c);
    let mut bytes = vec![0; LEN];
    assert_eq!(
        Agreement::negotiate(Profile::Data, offer, offer)
            .unwrap()
            .write(&packet, &mut bytes)
            .unwrap(),
        LEN
    );
    bytes.into_boxed_slice()
}

#[test]
fn a_lost_tail_expires_at_the_original_deadline_and_the_next_transfer_completes() {
    let now = Instant::now();
    let mut sender = Sender::new(framing(), BINDING);
    let mut receiver = Receiver::new(framing(), BINDING);
    let mut frames = Vec::new();
    let mut send = |at, packet| {
        sender.start(at, packet).unwrap();
        for expected in [SendProgress::Partial, SendProgress::Admitted] {
            assert_eq!(
                sender.offer_with(at, |wire| {
                    frames.push(wire.to_vec());
                    Ok(())
                }),
                Ok(expected)
            );
        }
        std::mem::take(&mut frames).try_into().unwrap()
    };
    let packet = sliced_data_fixture();
    let [head, tail]: [Vec<u8>; 2] = send(now, packet.clone());
    assert_eq!(receiver.receive(now, &head), Ok(None));
    let deadline = now.checked_add(LIFETIME).unwrap();
    let just_before = deadline.checked_sub(Duration::from_nanos(1)).unwrap();

    // An identical valid tail is still usable one tick before the deadline.
    let mut on_time = Receiver::new(framing(), BINDING);
    assert_eq!(on_time.receive(now, &head), Ok(None));
    let complete = on_time.receive(just_before, &tail).unwrap().unwrap();
    assert_eq!(complete.as_ref(), packet.as_ref());
    assert_eq!(on_time.receive(just_before, &tail), Ok(None));

    // A normal duplicate of the head does not extend the lost tail's lifetime.
    assert_eq!(receiver.receive(just_before, &head), Ok(None));
    assert_eq!(receiver.next_deadline(), Some(deadline));
    assert_eq!(receiver.receive(deadline, &tail), Ok(None));
    assert_eq!(receiver.next_deadline(), None);
    assert_eq!(receiver.receive(deadline, &head), Ok(None));

    let [head, tail] = send(deadline, packet.clone());
    assert_eq!(receiver.receive(deadline, &tail), Ok(None));
    let complete = receiver.receive(deadline, &head).unwrap().unwrap();
    assert_eq!(complete.as_ref(), packet.as_ref());
    assert_eq!(receiver.next_deadline(), None);
}

#[test]
fn slice_count_and_live_id_budget_poison_instead_of_admitting_partial_bytes() {
    let mut receiver = Receiver::new(framing(), BINDING);
    let now = Instant::now();
    let receive = |receiver: &mut Receiver, transfer, offset| {
        receiver
            .receive(
                now,
                &encode(
                    BINDING,
                    PacketFrame::Slice {
                        transfer: NonZeroU32::new(transfer).unwrap(),
                        total: 18,
                        offset,
                        bytes: b"x",
                    },
                ),
            )
            .map(|packet| packet.is_some())
    };
    for offset in 0..16 {
        assert_eq!(receive(&mut receiver, 1, offset), Ok(false));
    }
    assert_eq!(receive(&mut receiver, 1, 16), Err(ReceiveError::Capacity));
    assert_eq!(receive(&mut receiver, 1, 17), Ok(false));
    for id in 2..=5 {
        assert_eq!(receive(&mut receiver, id, 0), Ok(false));
    }
    assert_eq!(receive(&mut receiver, 6, 0), Err(ReceiveError::Capacity));
    assert_eq!(receiver.active.len(), MAX_ACTIVE);
}
