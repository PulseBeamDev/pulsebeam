use std::{env, fs};

use packet_leaf::{PacketError, RtpPacket};

mod sequence_predicate;
use sequence_predicate::{
    ExpectedOrder, SequenceOctets, sequence_matches, truncated_header_rejected,
};

const WIDTH: usize = 7;

fn main() {
    let expected = fs::read(env::var_os("PB_FUZZ_INPUT").expect("mandatory input path"))
        .expect("mandatory input");
    assert_eq!(expected.len(), WIDTH);
    let witness = env::var_os("PB_FUZZ_WITNESS").expect("witness output path");
    let mut novel = env::var_os("PB_FUZZ_NOVEL");
    let order = if env::var_os("PB_FUZZ_REVERSE_ORDER").is_some() {
        ExpectedOrder::Reversed
    } else {
        ExpectedOrder::Network
    };

    let location = bolero::TargetLocation {
        package_name: "pulsebeam-transport",
        manifest_dir: ".",
        module_path: module_path!(),
        file: "qualification-root",
        line: line!(),
        item_path: bolero::__item_path__!(),
        test_name: None,
    };
    #[cfg(not(fuzzing_libfuzzer))]
    let target = bolero::test(location).with_iterations(0);
    #[cfg(fuzzing_libfuzzer)]
    let target = bolero::TestTarget::new(bolero_libfuzzer::LibFuzzerEngine::new(location));

    target.for_each(|bytes: &[u8]| {
        let Ok(fields) = <[u8; WIDTH]>::try_from(bytes) else {
            return;
        };
        let Some(decoded) = check_header(fields, order) else {
            return;
        };
        if bytes == expected.as_slice() {
            fs::write(&witness, decoded).expect("write the reached field witness");
        } else if let Some(path) = novel.take() {
            fs::write(path, bytes).expect("retain a generated concrete input");
        }
    });
}

fn check_header(fields: [u8; WIDTH], order: ExpectedOrder) -> Option<[u8; WIDTH]> {
    let octets = SequenceOctets(fields[0], fields[1]);
    let mut header = octets.header();
    header[1] = fields[6];
    header[4..8].copy_from_slice(&fields[2..6]);

    let packet = RtpPacket::parse(&header);
    if (64..=95).contains(&(fields[6] & 0x7f)) {
        assert_eq!(packet, Err(PacketError::InvalidValue));
        return None;
    }
    let packet = packet.expect("well-formed multiplexed RTP header");
    assert!(
        truncated_header_rejected(&header),
        "truncated RTP header is rejected"
    );
    assert!(
        sequence_matches(&packet, octets, order),
        "RTP sequence octets match network order"
    );
    assert_eq!(
        packet.timestamp(),
        u32::from_be_bytes([fields[2], fields[3], fields[4], fields[5]])
    );
    assert_eq!(packet.payload_type(), fields[6] & 0x7f);
    assert_eq!(packet.marker(), fields[6] & 0x80 != 0);
    assert!(packet.payload().is_empty());

    let mut decoded = [0; WIDTH];
    decoded[..2].copy_from_slice(&packet.sequence().to_be_bytes());
    decoded[2..6].copy_from_slice(&packet.timestamp().to_be_bytes());
    decoded[6] = packet.payload_type() | (u8::from(packet.marker()) << 7);
    Some(decoded)
}
