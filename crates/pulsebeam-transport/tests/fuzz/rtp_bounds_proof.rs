#[path = "packet.rs"]
mod packet_leaf;

use packet_leaf::{ExtensionFormat, ExtensionStep, PacketError, RtpPacket};

const FIXED: usize = 12;

fn octets16(high: u8, low: u8) -> u16 {
    u16::from(high) * 256 + u16::from(low)
}

fn octets32(bytes: &[u8]) -> u32 {
    u32::from(octets16(bytes[0], bytes[1])) * 65_536 + u32::from(octets16(bytes[2], bytes[3]))
}

struct Layout {
    csrc: usize,
    header: usize,
    padding: usize,
    profile: Option<u16>,
}

fn base(bytes: &[u8]) -> Result<usize, PacketError> {
    if bytes.len() < FIXED {
        return Err(PacketError::TooShort);
    }
    if bytes[0] / 64 != 2 {
        return Err(PacketError::InvalidVersion);
    }
    if (64..96).contains(&(bytes[1] % 128)) {
        return Err(PacketError::InvalidValue);
    }
    let end = FIXED + 4 * usize::from(bytes[0] % 16);
    if end > bytes.len() {
        return Err(PacketError::InvalidLength);
    }
    Ok(end)
}

fn layout(
    bytes: &[u8],
    csrc: usize,
    header: usize,
    profile: Option<u16>,
) -> Result<Layout, PacketError> {
    let padding = if bytes[0] / 32 % 2 == 0 {
        0
    } else {
        let amount = usize::from(bytes[bytes.len() - 1]);
        if amount == 0 || header + amount > bytes.len() {
            return Err(PacketError::InvalidPadding);
        }
        amount
    };
    Ok(Layout {
        csrc,
        header,
        padding,
        profile,
    })
}

fn short_layout(bytes: &[u8]) -> Result<Layout, PacketError> {
    let csrc = base(bytes)?;
    // Within 16 bytes the only complete extension header follows zero CSRCs
    // and has zero body words. Element validation is vacuous in this domain.
    if bytes[0] / 16 % 2 == 1 {
        if csrc != FIXED || bytes.len() != 16 || bytes[14] != 0 || bytes[15] != 0 {
            return Err(PacketError::InvalidExtension);
        }
        layout(bytes, csrc, 16, Some(octets16(bytes[12], bytes[13])))
    } else {
        layout(bytes, csrc, csrc, None)
    }
}

fn check_projection(bytes: &[u8], result: &Result<RtpPacket<'_>, PacketError>, expected: Result<Layout, PacketError>) {
    assert!(result.as_ref().err() == expected.as_ref().err(), "exact acceptance and error partition");
    if let (Ok(packet), Ok(expected)) = (result, expected) {
        let end = bytes.len() - expected.padding;
        assert!(packet.payload_range() == (expected.header..end)
                && packet.payload().len() == end - expected.header
                && packet.padding_len() == expected.padding, "exact payload and padding range");
        let csrc = if expected.csrc == FIXED {
            None
        } else {
            Some(octets32(&bytes[FIXED..FIXED + 4]))
        };
        assert!(packet.sequence() == octets16(bytes[2], bytes[3])
                && packet.timestamp() == octets32(&bytes[4..8])
                && packet.ssrc() == octets32(&bytes[8..12])
                && packet.first_csrc() == csrc && packet.extension_profile() == expected.profile
                && packet.payload_type() == bytes[1] % 128 && packet.marker() == (bytes[1] / 128 == 1),
                "exact field projection in network order");
    }
}

#[kani::proof]
fn short_datagrams() {
    let storage: [u8; 16] = kani::any();
    let len = usize::from(kani::any::<u8>());
    kani::assume(len <= storage.len());
    let bytes = &storage[..len];
    let actual = RtpPacket::parse(bytes);
    kani::cover!(actual.is_ok() && len == 12, "minimal header accepted");
    kani::cover!(actual.is_err() && len == 16, "complete length rejected");
    kani::cover!(actual.as_ref().is_ok_and(|packet| packet.extension_profile().is_some()), "empty extension accepted");
    check_projection(bytes, &actual, short_layout(bytes));
    if let Ok(packet) = actual {
        assert!(packet.extensions().is_ok_and(|mut iter| iter.next().is_none()), "short extension yields no elements");
    }
}

#[kani::proof]
fn csrc_and_padding() {
    // V2, no extension. Enough space for all fifteen CSRCs and an entire
    // one-octet padding count. Every length includes the cut through its header.
    let storage: [u8; FIXED + 4 * 15 + 255] = kani::any();
    let len = usize::from(kani::any::<u16>());
    kani::assume(len >= FIXED && len <= storage.len());
    kani::assume(storage[0] / 64 == 2 && storage[0] / 16 % 2 == 0);
    let bytes = &storage[..len];
    let actual = RtpPacket::parse(bytes);
    kani::cover!(actual.as_ref().is_ok_and(|packet| packet.padding_len() == 255)
        && bytes[0] % 16 == 15, "all CSRCs and maximum padding fit");
    kani::cover!(actual.as_ref().err() == Some(&PacketError::InvalidPadding), "padding rejected independently of CSRC length");
    kani::cover!(actual.as_ref().err() == Some(&PacketError::InvalidLength), "partial CSRC list rejected");
    check_projection(bytes, &actual, base(bytes).and_then(|end| layout(bytes, end, end, None)));
}

fn extension_transition(two_byte: bool) {
    let remaining = usize::from(kani::any::<u16>());
    kani::assume(remaining <= 16 * 1024);
    let tag: u8 = kani::any();
    let octet: u8 = kani::any();
    let profile = if two_byte { 0x1000 + u16::from(kani::any::<u8>() % 16) } else { 0xBEDE };
    let format = ExtensionFormat::from_profile(profile);
    assert!(format.is_some_and(|f| matches!(f, ExtensionFormat::TwoByte) == two_byte),
        "exact recognized profile dispatch");
    let step = format.unwrap().step(tag, (remaining >= 2).then_some(octet), remaining);
    let header = if two_byte { 2 } else { 1 };
    let length = if two_byte { usize::from(octet) } else { usize::from(tag % 16) + 1 };
    let end = header + length;
    let expected = if remaining == 0 || (!two_byte && tag >= 240) {
        Ok(ExtensionStep::Stop)
    } else if tag == 0 {
        Ok(ExtensionStep::Pad)
    } else if remaining < end {
        Err(PacketError::InvalidExtension)
    } else {
        Ok(ExtensionStep::Element {
            id: if two_byte { tag } else { tag / 16 },
            value: header..end,
        })
    };
    assert!(step == expected, "exact extension transition and value span");
    kani::cover!(matches!(step, Ok(ExtensionStep::Element { .. })) && remaining == end,
        "extension element fits exactly");
    kani::cover!(step.is_err(), "incomplete extension refused");
    if let Ok(step) = step {
        let used = step.consumed();
        assert!(if matches!(step, ExtensionStep::Stop) { used == 0 }
                else { used > 0 && used <= remaining && remaining - used < remaining },
            "iterator stops or strictly consumes its bounded suffix");
    }
}

#[kani::proof]
fn extension_one_byte() {
    extension_transition(false);
}

#[kani::proof]
fn extension_two_byte() {
    extension_transition(true);
}
