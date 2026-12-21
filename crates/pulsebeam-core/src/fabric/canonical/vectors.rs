//! Independent plaintext RTP fixtures for peer and edge tests. The extension
//! blocks for N=42 are the byte examples in Fabric §§11.4 and 11.6.

pub const BARE: &[u8] = &[
    0x90, 0xe1, 3, 32, 0, 0, 0, 1, 0, 0, 0, 7, 0xbe, 0xde, 0, 2, 0x16, 0, 0, 0, 0, 0, 42, 0, 9,
];

pub const IMAGE: &[u8] = &[
    0x90, 0xe1, 3, 32, 0, 0, 0, 1, 0, 0, 0, 7, 0xbe, 0xde, 0, 4, 0x16, 0, 0, 0, 0, 0, 42, 3, 0x24,
    0xc0, 0, 42, 0x22, 0x60, 0, 0, 9,
];

// Independent RTX SSRC 8, sequence 12, OSN 800.
pub const RTX: &[u8] = &[
    0x90, 0xe4, 0, 12, 0, 0, 0, 1, 0, 0, 0, 8, 0xbe, 0xde, 0, 4, 0x16, 0, 0, 0, 0, 0, 42, 3, 0x24,
    0xc0, 0, 42, 0x22, 0x60, 0, 0, 3, 32, 9,
];

// A middle fragment with 17 DD octets forces two-byte elements. The
// descriptor suffix is deliberately opaque to packet-local selection.
pub const LONG: &[u8] = &[
    0x90, 0x61, 3, 33, 0, 0, 0, 1, 0, 0, 0, 7, 0x10, 0, 0, 7, 1, 7, 255, 255, 255, 255, 255, 255,
    3, 2, 17, 0, 0, 42, 0x22, 0x60, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 9,
];
