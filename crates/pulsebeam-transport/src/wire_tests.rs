#![allow(
    clippy::unwrap_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    reason = "bounded wire-format fixtures"
)]

use super::wire::*;
use pulsebeam_feedback::{PacketId, ReceiverTime};

#[test]
fn transport_fields_keep_their_wire_order_and_widths() {
    bolero::check!()
        .with_iterations(256)
        .with_type::<([u8; 4], u32, u64, i64, i64, bool)>()
        .for_each(|&(context, attempt, base, generation, micros, received)| {
            data_fields(context, attempt);
            feedback_fields(
                PacketId(base),
                generation & i64::MAX,
                received.then_some(micros & i64::MAX),
            );
        });
}

fn data_fields(context: [u8; 4], attempt: u32) {
    let payload = [0x89, 0xab];
    let mut legacy = [0; DATA_HEADER + 2];
    data_header(&mut legacy, context, attempt).unwrap();
    legacy[DATA_HEADER..].copy_from_slice(&payload);
    assert_eq!(legacy[2..6], context);
    assert_eq!(legacy[6..10], attempt.to_be_bytes());
    assert!(matches!(
        decode(&legacy),
        Ok(Frame::Data { context: Some(c), attempt: a, payload: p })
            if (c, a, p) == (context, attempt, payload.as_slice())
    ));

    let mut fabric = [0; FABRIC_HEADER + 2];
    fabric_header(&mut fabric, attempt, false).unwrap();
    fabric[FABRIC_HEADER..].copy_from_slice(&payload);
    assert_eq!(fabric[2..6], attempt.to_be_bytes());
    assert!(matches!(
        decode_for(&fabric, true),
        Ok(Frame::Data { context: None, attempt: a, payload: p })
            if (a, p) == (attempt, payload.as_slice())
    ));
}

fn feedback_fields(base: PacketId, generation: i64, arrival: Option<i64>) {
    let mut wire = [0; 29];
    let length = feedback_header(&mut wire, base, generation, 1).unwrap();
    assert_eq!(length, 20);
    let status_len = encode_status(&mut wire[length..], arrival).unwrap();
    assert_eq!(status_len, 9);
    assert_eq!(wire[2..10], base.0.to_be_bytes());
    assert_eq!(wire[10..18], generation.to_be_bytes());
    assert_eq!(wire[18..21], [0, 1, u8::from(arrival.is_some())]);
    assert_eq!(wire[21..29], arrival.unwrap_or(0).to_be_bytes());
    let Ok(Frame::Feedback {
        base: decoded_base,
        generation: decoded_generation,
        statuses,
    }) = decode(&wire)
    else {
        panic!("expected feedback fields");
    };
    assert_eq!((decoded_base, decoded_generation), (base, generation));
    let mut output = Vec::new();
    decode_statuses(statuses, &mut output).unwrap();
    assert_eq!(output.len(), 1);
    assert_eq!(output[0].received, arrival.is_some());
    assert_eq!(output[0].arrival, arrival.map(ReceiverTime::Micros));
}

#[test]
fn data_framing_preserves_opaque_payload_and_rejects_truncated_headers() {
    let mut bytes = [0u8; DATA_HEADER + 3];
    data_header(&mut bytes, [1, 2, 3, 4], u32::MAX).unwrap();
    bytes[DATA_HEADER..].copy_from_slice(&[9, 8, 7]);
    assert_eq!(bytes, [1, 0, 1, 2, 3, 4, 255, 255, 255, 255, 9, 8, 7]);
    for length in 0..DATA_HEADER {
        assert!(decode(&bytes[..length]).is_err());
    }
    assert!(matches!(
        decode(&bytes),
        Ok(Frame::Data {
            context: Some([1, 2, 3, 4]),
            attempt: u32::MAX,
            payload: [9, 8, 7]
        })
    ));
    bytes[0] = 2;
    assert!(decode(&bytes).is_err());
    bytes[0] = 1;
    bytes[1] = 255;
    assert!(decode(&bytes).is_err());
    let mut oversize = vec![0u8; DATA_HEADER + PAYLOAD_BUDGET + 1];
    data_header(&mut oversize, [0, 0, 0, 1], 1).unwrap();
    assert!(decode(&oversize).is_err());
}

#[test]
fn fabric_attempt_frame_carries_one_unchanged_image_without_legacy_context() {
    let image = [0x90, 0xe0, 0x01, 0x02, 0x03];
    let mut bytes = [0; FABRIC_HEADER + 5];
    fabric_header(&mut bytes, 0x0123_4567, false).unwrap();
    bytes[FABRIC_HEADER..].copy_from_slice(&image);
    assert_eq!(&bytes[..FABRIC_HEADER], &[2, 0, 1, 0x23, 0x45, 0x67]);
    assert!(
        matches!(decode_for(&bytes, true), Ok(Frame::Data { context: None, attempt: 0x0123_4567, payload }) if payload == image)
    );
    assert!(decode(&bytes).is_err());
    for length in 0..=FABRIC_HEADER {
        assert!(decode_for(&bytes[..length], true).is_err());
    }
    let mut legacy = [0; DATA_HEADER + 1];
    data_header(&mut legacy, [0; 4], 1).unwrap();
    assert!(decode_for(&legacy, true).is_err());
}

#[test]
fn fabric_control_is_a_distinct_bounded_frame_on_the_negotiated_profile() {
    let mut bytes = [0; FABRIC_HEADER + CONTROL_FRAME_BYTES + 1];
    fabric_header(&mut bytes, 7, true).unwrap();
    assert_eq!(&bytes[..FABRIC_HEADER], &[2, 2, 0, 0, 0, 7]);
    let bounded = &bytes[..FABRIC_HEADER + CONTROL_FRAME_BYTES];
    assert!(
        matches!(decode_for(bounded, true), Ok(Frame::Data { context: Some(CONTROL_CONTEXT), attempt: 7, payload }) if payload.len() == CONTROL_FRAME_BYTES)
    );
    assert!(decode_for(&bytes, true).is_err());
    assert!(decode(bounded).is_err());
}

#[test]
fn feedback_preserves_received_and_missing_statuses_with_exact_bounded_lengths() {
    let mut bytes = [0u8; UDP_BUDGET];
    let header = feedback_header(&mut bytes, PacketId(u64::from(u32::MAX)), 13, 2).unwrap();
    let first = encode_status(&mut bytes[header..], Some(42)).unwrap();
    let second = encode_status(&mut bytes[header + first..], None).unwrap();
    let length = header + first + second;
    assert_eq!(
        &bytes[..length],
        &[
            1, 1, 0, 0, 0, 0, 255, 255, 255, 255, 0, 0, 0, 0, 0, 0, 0, 13, 0, 2, 1, 0, 0, 0, 0, 0,
            0, 0, 42, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        ]
    );
    let Ok(Frame::Feedback {
        base,
        generation,
        statuses,
    }) = decode(&bytes[..length])
    else {
        panic!("expected feedback frame");
    };
    assert_eq!(base, PacketId(u64::from(u32::MAX)));
    assert_eq!(generation, 13);
    let mut output = Vec::with_capacity(MAX_STATUSES);
    decode_statuses(statuses, &mut output).unwrap();
    assert!(output[0].received);
    assert_eq!(output[0].arrival, Some(ReceiverTime::Micros(42)));
    assert!(!output[1].received);
    assert_eq!(output[1].arrival, None);
    for size in 0..length {
        assert!(decode(&bytes[..size]).is_err());
    }
    assert!(decode(&bytes[..length + 1]).is_err());
    assert!(feedback_header(&mut bytes, PacketId(0), 0, MAX_STATUSES + 1).is_err());
    let mut malformed = [0u8; 9];
    malformed[0] = 2;
    assert!(decode_statuses(&malformed, &mut output).is_err());
}
