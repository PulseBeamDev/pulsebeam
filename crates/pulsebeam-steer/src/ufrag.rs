//! Allocation-free encoding of a node-scoped socket binding in an ICE username.
use crate::{SocketBinding, SocketId};

pub const VERSION: u8 = 0;
pub const RAW_LEN: usize = 20;
pub const ENCODED_LEN: usize = 32;

const CROCKFORD_ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IceUfrag {
    cluster_id: u16,
    node_id: u16,
    binding: SocketBinding,
    nonce: [u8; 5],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UfragError {
    InvalidCluster,
    BadEncoding,
    BadVersion,
}

impl IceUfrag {
    /// Constructs trusted fields. Use `try_new` for untrusted cluster ids.
    ///
    /// # Panics
    /// Panics if the cluster id exceeds 12 bits.
    pub const fn new(
        cluster_id: u16,
        node_id: u16,
        binding: SocketBinding,
        nonce: [u8; 5],
    ) -> Self {
        assert!(cluster_id <= 0xfff, "cluster_id must fit in 12 bits");
        Self {
            cluster_id,
            node_id,
            binding,
            nonce,
        }
    }
    pub const fn try_new(
        cluster_id: u16,
        node_id: u16,
        binding: SocketBinding,
        nonce: [u8; 5],
    ) -> Result<Self, UfragError> {
        if cluster_id > 0xfff {
            return Err(UfragError::InvalidCluster);
        }
        Ok(Self::new(cluster_id, node_id, binding, nonce))
    }

    pub const fn cluster_id(self) -> u16 {
        self.cluster_id
    }
    pub const fn node_id(self) -> u16 {
        self.node_id
    }
    pub const fn binding(self) -> SocketBinding {
        self.binding
    }

    pub fn encode_raw(&self) -> [u8; RAW_LEN] {
        let [c0, c1] = self.cluster_id.to_be_bytes();
        let [n0, n1] = self.node_id.to_be_bytes();
        let [s0, s1] = self.binding.socket.get().to_be_bytes();
        let [a, b, c, d, e, f, g, h] = self.binding.serial.to_be_bytes();
        let [i, j, k, l, m] = self.nonce;
        [
            VERSION, c0, c1, n0, n1, s0, s1, a, b, c, d, e, f, g, h, i, j, k, l, m,
        ]
    }

    pub fn encode_ascii(&self) -> [u8; ENCODED_LEN] {
        encode_ascii_raw_bytes(&self.encode_raw())
    }

    pub fn decode_raw(raw: &[u8]) -> Option<Self> {
        let arr: [u8; RAW_LEN] = raw.try_into().ok()?;
        decode_raw_detailed(&arr).ok()
    }

    pub fn decode_ascii(s: &[u8]) -> Option<Self> {
        decode_ascii_detailed(s).ok()
    }
}

pub(crate) fn decode_ascii_detailed(s: &[u8]) -> Result<IceUfrag, UfragError> {
    let ascii: &[u8; ENCODED_LEN] = s.try_into().map_err(|_| UfragError::BadEncoding)?;
    let mut raw = [0; RAW_LEN];
    for (src, dst) in ascii
        .as_chunks::<8>()
        .0
        .iter()
        .zip(raw.as_chunks_mut::<5>().0)
    {
        let mut values = [0; 8];
        for (value, &byte) in values.iter_mut().zip(src) {
            *value = crockford_value(byte).ok_or(UfragError::BadEncoding)?;
        }
        *dst = decode_chunk(values);
    }
    decode_raw_detailed(&raw)
}

pub(crate) fn encode_ascii_raw_bytes(raw: &[u8; RAW_LEN]) -> [u8; ENCODED_LEN] {
    let mut ascii = [0; ENCODED_LEN];
    for (&[a, b, c, d, e], dst) in raw
        .as_chunks::<5>()
        .0
        .iter()
        .zip(ascii.as_chunks_mut::<8>().0)
    {
        *dst = encode_chunk(a, b, c, d, e);
    }
    ascii
}

fn decode_raw_detailed(raw: &[u8; RAW_LEN]) -> Result<IceUfrag, UfragError> {
    let [
        version,
        c0,
        c1,
        n0,
        n1,
        s0,
        s1,
        a,
        b,
        c,
        d,
        e,
        f,
        g,
        h,
        i,
        j,
        k,
        l,
        m,
    ] = *raw;
    if version != VERSION {
        return Err(UfragError::BadVersion);
    }
    IceUfrag::try_new(
        u16::from_be_bytes([c0, c1]),
        u16::from_be_bytes([n0, n1]),
        SocketBinding::new(
            SocketId(u16::from_be_bytes([s0, s1])),
            u64::from_be_bytes([a, b, c, d, e, f, g, h]),
        ),
        [i, j, k, l, m],
    )
}

#[allow(
    clippy::indexing_slicing,
    reason = "value is masked to 5 bits (0..=31); CROCKFORD_ALPHABET has exactly 32 entries"
)]
const fn crockford_char(value: u8) -> u8 {
    CROCKFORD_ALPHABET[(value & 0x1F) as usize]
}

const fn crockford_value(c: u8) -> Option<u8> {
    match c {
        b'0' | b'O' | b'o' => Some(0),
        b'1' | b'I' | b'i' | b'L' | b'l' => Some(1),
        b'2' => Some(2),
        b'3' => Some(3),
        b'4' => Some(4),
        b'5' => Some(5),
        b'6' => Some(6),
        b'7' => Some(7),
        b'8' => Some(8),
        b'9' => Some(9),
        b'A' | b'a' => Some(10),
        b'B' | b'b' => Some(11),
        b'C' | b'c' => Some(12),
        b'D' | b'd' => Some(13),
        b'E' | b'e' => Some(14),
        b'F' | b'f' => Some(15),
        b'G' | b'g' => Some(16),
        b'H' | b'h' => Some(17),
        b'J' | b'j' => Some(18),
        b'K' | b'k' => Some(19),
        b'M' | b'm' => Some(20),
        b'N' | b'n' => Some(21),
        b'P' | b'p' => Some(22),
        b'Q' | b'q' => Some(23),
        b'R' | b'r' => Some(24),
        b'S' | b's' => Some(25),
        b'T' | b't' => Some(26),
        b'V' | b'v' => Some(27),
        b'W' | b'w' => Some(28),
        b'X' | b'x' => Some(29),
        b'Y' | b'y' => Some(30),
        b'Z' | b'z' => Some(31),
        _ => None,
    }
}

fn encode_chunk(b0: u8, b1: u8, b2: u8, b3: u8, b4: u8) -> [u8; 8] {
    [
        crockford_char(b0 >> 3),
        crockford_char(((b0 & 0x07) << 2) | (b1 >> 6)),
        crockford_char((b1 >> 1) & 0x1F),
        crockford_char(((b1 & 0x01) << 4) | (b2 >> 4)),
        crockford_char(((b2 & 0x0F) << 1) | (b3 >> 7)),
        crockford_char((b3 >> 2) & 0x1F),
        crockford_char(((b3 & 0x03) << 3) | (b4 >> 5)),
        crockford_char(b4 & 0x1F),
    ]
}

fn decode_chunk(v: [u8; 8]) -> [u8; 5] {
    let [v0, v1, v2, v3, v4, v5, v6, v7] = v;
    [
        (v0 << 3) | (v1 >> 2),
        (v1 << 6) | (v2 << 1) | (v3 >> 4),
        (v3 << 4) | (v4 >> 1),
        (v4 << 7) | (v5 << 2) | (v6 >> 3),
        (v6 << 5) | v7,
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::string::String;
    use std::vec::Vec;

    fn binding(socket: u16, serial: u64) -> SocketBinding {
        SocketBinding::new(SocketId(socket), serial)
    }

    fn ascii_to_string(bytes: [u8; ENCODED_LEN]) -> String {
        String::from_utf8(Vec::from(bytes)).unwrap()
    }

    #[test]
    fn checked_constructor_rejects_cluster_overflow_without_truncation() {
        let route = binding(0, 0);
        assert_eq!(
            IceUfrag::try_new(0x1000, 0, route, [0; 5]),
            Err(UfragError::InvalidCluster)
        );
        assert_eq!(
            IceUfrag::try_new(u16::MAX, 0, route, [0; 5]),
            Err(UfragError::InvalidCluster)
        );
        assert_eq!(
            IceUfrag::try_new(0xFFF, u16::MAX, route, [0; 5])
                .unwrap()
                .cluster_id(),
            0xFFF
        );
    }

    #[test]
    fn round_trips_min_and_max_values() {
        for u in [
            IceUfrag::new(0, 0, binding(0, 0), [1, 2, 3, 4, 5]),
            IceUfrag::new(
                0xFFF,
                u16::MAX,
                binding(u16::MAX, u64::MAX),
                [1, 2, 3, 4, 5],
            ),
            IceUfrag::new(0xabc, 0x1234, binding(7, 12345), [1, 2, 3, 4, 5]),
        ] {
            let ascii = u.encode_ascii();
            assert_eq!(IceUfrag::decode_ascii(&ascii), Some(u));

            let raw = u.encode_raw();
            assert_eq!(IceUfrag::decode_raw(&raw), Some(u));
        }
    }

    #[test]
    fn v0_wire_value_is_stable() {
        let u = IceUfrag::new(0xabc, 0x1234, binding(7, 12345), [1, 2, 3, 4, 5]);
        assert_eq!(
            u.encode_raw(),
            [
                0, 0x0a, 0xbc, 0x12, 0x34, 0, 7, 0, 0, 0, 0, 0, 0, 0x30, 0x39, 1, 2, 3, 4, 5
            ]
        );
        assert_eq!(&u.encode_ascii(), b"005BR4HM003G000000000C1S04106105");
    }

    #[test]
    fn decode_ascii_rejects_wrong_length() {
        assert!(IceUfrag::decode_ascii(b"TOOSHORT").is_none());
        assert!(IceUfrag::decode_ascii(b"WAYTOOLONGTOBEAVALIDUFRAGSTRING").is_none());
        assert!(IceUfrag::decode_ascii(b"").is_none());
    }

    #[test]
    fn decode_raw_rejects_wrong_length() {
        assert!(IceUfrag::decode_raw(&[0u8; RAW_LEN - 1]).is_none());
        assert!(IceUfrag::decode_raw(&[0u8; RAW_LEN + 1]).is_none());
    }

    #[test]
    fn decode_ascii_rejects_invalid_chars() {
        let u = IceUfrag::new(0, 0, binding(0, 0), [1, 2, 3, 4, 5]);
        let mut ascii = u.encode_ascii();
        ascii[0] = b'U'; // 'U' is deliberately excluded from Crockford
        assert!(IceUfrag::decode_ascii(&ascii).is_none());
        ascii[0] = b'*';
        assert!(IceUfrag::decode_ascii(&ascii).is_none());
    }

    #[test]
    fn decode_rejects_unknown_version() {
        let u = IceUfrag::new(0, 0, binding(0, 0), [1, 2, 3, 4, 5]);
        let mut raw = u.encode_raw();
        raw[0] = 1; // version = 1
        assert!(IceUfrag::decode_raw(&raw).is_none());

        let ascii = encode_ascii_raw_bytes(&raw);
        assert!(IceUfrag::decode_ascii(&ascii).is_none());
    }

    #[test]
    fn differential_matches_base32_crate_for_many_inputs() {
        let mut state: u64 = 0x243F_6A88_85A3_08D3;
        for _ in 0..2000 {
            let mut raw = [0u8; RAW_LEN];
            for byte in &mut raw {
                state = state
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                *byte = (state >> 33) as u8;
            }
            raw[0] = 0;
            raw[1] &= 0x0f;

            let ours = encode_ascii_raw_bytes(&raw);
            let theirs = base32::encode(base32::Alphabet::Crockford, &raw);
            assert_eq!(ascii_to_string(ours), theirs);

            let decoded_theirs = base32::decode(base32::Alphabet::Crockford, &theirs).unwrap();
            assert_eq!(decoded_theirs.as_slice(), &raw);
        }
    }
}
