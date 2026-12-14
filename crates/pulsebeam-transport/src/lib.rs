#![forbid(unsafe_code)]
//! Caller-driven DTLS-SRTP for RTC endpoints and managed peer paths.

mod demux;
pub mod dtls_srtp;

pub use demux::{PacketKind, classify};
