mod packet_leaf {
    include!("packet.rs");

    pub fn cursor(compound: &RtcpCompound<'_>) -> (usize, usize) {
        (compound.offset, compound.reports)
    }
}

use packet_leaf::{PacketError, RtcpCompound, RtcpPacket, cursor};

const HEADER: usize = 4;
const MAX_BYTES: usize = 16;

struct Body<'a> {
    bytes: &'a [u8],
    packet_type: u8,
    count: u8,
    padding: u8,
}

fn interpret(member: &[u8], final_member: bool) -> Result<Body<'_>, PacketError> {
    if member[0] / 64 != 2 {
        return Err(PacketError::InvalidVersion);
    }
    // RFC 5761 assigns muxed RTCP the second-octet prefix 110.
    if member[1] >> 5 != 0b110 {
        return Err(PacketError::InvalidValue);
    }
    let padding = if member[0] / 32 % 2 == 1 {
        let count = member[member.len() - 1];
        if !final_member || count == 0 || HEADER + usize::from(count) > member.len() {
            return Err(PacketError::InvalidPadding);
        }
        count
    } else {
        0
    };
    Ok(Body {
        bytes: &member[HEADER..member.len() - usize::from(padding)],
        packet_type: member[1],
        count: member[0] % 32,
        padding,
    })
}

fn matches_member(actual: &Option<Result<RtcpPacket<'_>, PacketError>>, expected: Result<Body<'_>, PacketError>) -> bool {
    match (actual, expected) {
        (Some(Ok(packet)), Ok(body)) => {
            std::ptr::eq(packet.body(), body.bytes)
                && packet.packet_type() == body.packet_type
                && packet.count() == body.count
                && packet.padding() == body.padding
        }
        (Some(Err(actual)), Err(expected)) => *actual == expected,
        _ => false,
    }
}

#[kani::proof]
fn compound_iteration() {
    let storage: [u8; MAX_BYTES] = kani::any();
    let len = usize::from(kani::any::<u8>());
    kani::assume(len <= storage.len());
    let bytes = &storage[..len];
    let parsed = RtcpCompound::parse(bytes);
    assert!(if len == 0 { matches!(parsed, Err(PacketError::TooShort)) } else { parsed.is_ok() },
        "only the empty input fails compound construction");
    if let Ok(mut compound) = parsed {
        let (mut offset, mut framed, mut accepted) = (0, 0, 0);
        let (mut short_header, mut truncated) = (false, false);
        let (mut nonfinal_padding, mut final_padding) = (false, false);
        let (mut rejected_member, mut continued) = (false, false);
        while offset < len {
            let start = offset;
            let tail = &bytes[start..];
            let next = compound.next();
            let expected = if tail.len() < HEADER {
                short_header = true;
                offset = len;
                Err(PacketError::TooShort)
            } else {
                let words = usize::from(tail[2]) * 256 + usize::from(tail[3]);
                let extent = HEADER * (1 + words);
                if extent > tail.len() {
                    truncated = true;
                    offset = len;
                    Err(PacketError::InvalidLength)
                } else {
                    offset = start + extent;
                    framed += 1;
                    let member = &tail[..extent];
                    let final_member = offset == len;
                    let projected = interpret(member, final_member);
                    if let Ok(body) = &projected {
                        accepted += 1;
                        final_padding |= body.padding != 0;
                        continued |= rejected_member;
                    } else {
                        rejected_member = true;
                        nonfinal_padding |= !final_member
                            && matches!(projected, Err(PacketError::InvalidPadding));
                    }
                    projected
                }
            };
            assert!(matches_member(&next, expected), "exact member error or body span and fields");
            assert!(offset > start && offset <= len && cursor(&compound) == (offset, framed),
                "cursor and report count match exact progress or terminal framing error");
        }
        assert!(compound.next().is_none() && compound.next().is_none() && cursor(&compound) == (len, framed),
            "end of iteration stays terminal");
        kani::cover!(accepted >= 2, "multiple members accepted");
        kani::cover!(short_header && framed > 0, "trailing partial header terminates");
        kani::cover!(truncated && framed > 0, "trailing partial body terminates");
        kani::cover!(nonfinal_padding, "nonfinal padding rejected");
        kani::cover!(final_padding, "final padding accepted");
        kani::cover!(continued, "accepted member follows rejected framed member");
    }
}
