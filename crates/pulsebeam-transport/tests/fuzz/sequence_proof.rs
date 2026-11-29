#[path = "packet.rs"]
mod packet_leaf;
mod sequence_predicate;

use packet_leaf::{PacketError, RtpPacket};
use sequence_predicate::{
    ExpectedOrder, SequenceOctets, sequence_matches, truncated_header_rejected,
};

#[kani::proof]
fn rtp_sequence_byte_order() {
    let (high, low): (u8, u8) = kani::any();
    kani::cover!(high != low, "distinct sequence octets reached");
    let octets = SequenceOctets(high, low);
    let header = octets.header();
    let packet = RtpPacket::parse(&header).unwrap();
    let order = if cfg!(packet_reverse_order) {
        ExpectedOrder::Reversed
    } else {
        ExpectedOrder::Network
    };
    assert!(
        truncated_header_rejected(&header),
        "truncated RTP header is rejected"
    );
    assert!(
        sequence_matches(&packet, octets, order),
        "RTP sequence octets match network order"
    );
}
