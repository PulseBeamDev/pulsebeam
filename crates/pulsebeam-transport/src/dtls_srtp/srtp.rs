use std::collections::{BTreeMap, BTreeSet};

use str0m::crypto::CryptoProvider;
use str0m::crypto::dtls::{KeyingMaterial, SrtpProfile};
use str0m::rtp::RtpHeader;
use str0m::rtp_::SrtpContext;

use self::replay_window::ReplayWindow;
use pulsebeam_core::packet::{RtpHeader as RtpHeaderFacts, RtpPacket};

mod replay_window;
mod srtcp_tx;
pub mod wan;

const SRTCP_INDEX_MASK: u64 = 0x7fff_ffff;
const MAX_SRTP_INDEX: u64 = 1 << 48;

#[derive(Debug, PartialEq, Eq)]
pub enum SrtpError {
    UnsupportedProfile,
    InvalidPacket,
    Replay,
    Crypto,
    OutputFull,
    OutputTooLarge,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct ProtectionLayout {
    pub(super) wire_bytes: usize,
    pub(super) capacity_bytes: usize,
}

#[derive(Debug, Clone, Copy)]
enum Protection {
    AesCm,
    Gcm,
}

impl Protection {
    fn layout(self, plaintext: usize, index_bytes: usize) -> Result<ProtectionLayout, SrtpError> {
        let tag = match self {
            Self::AesCm => 10,
            Self::Gcm => 16,
        };
        let wire_bytes = plaintext
            .checked_add(index_bytes)
            .and_then(|bytes| bytes.checked_add(tag))
            .ok_or(SrtpError::OutputTooLarge)?;
        // AES-CTR needs a partial block of scratch beyond the plaintext.
        let capacity_bytes = match self {
            Self::AesCm => plaintext.checked_add(15).ok_or(SrtpError::OutputTooLarge)?,
            Self::Gcm => wire_bytes,
        };
        Ok(ProtectionLayout {
            wire_bytes,
            capacity_bytes,
        })
    }
}

impl ProtectionLayout {
    fn take(self, buffer: &mut Vec<u8>) -> Option<Vec<u8>> {
        (buffer.capacity() >= self.capacity_bytes).then(|| std::mem::take(buffer))
    }

    fn checked(self, sealed: Vec<u8>) -> Result<Vec<u8>, SrtpError> {
        if sealed.len() != self.wire_bytes {
            return Err(SrtpError::Crypto);
        }
        Ok(sealed)
    }

    pub(super) fn check_limit(self, limit: Option<usize>) -> Result<Self, SrtpError> {
        if limit.is_some_and(|limit| self.wire_bytes > limit) {
            return Err(SrtpError::OutputTooLarge);
        }
        Ok(self)
    }
}

#[derive(Debug, Eq, PartialEq)]
pub(super) struct AuthenticatedRtp {
    pub bytes: Vec<u8>,
    pub index: u64,
    pub payload_type: u8,
}

pub(super) fn outbound_twcc_sequence(
    parsed: &RtpPacket<'_>,
    twcc_extension_id: Option<u8>,
) -> Result<Option<u16>, SrtpError> {
    let Some(id) = twcc_extension_id else {
        return Ok(None);
    };
    Ok(parsed
        .extensions()
        .map_err(|_| SrtpError::InvalidPacket)?
        .find(|extension| extension.id() == id && extension.value().len() == 2)
        .and_then(|extension| extension.value().try_into().ok())
        .map(u16::from_be_bytes))
}

#[derive(Debug)]
struct RtpReplayState {
    window: ReplayWindow,
    reserved: bool,
}

pub(crate) const RTP_REPLAY_STATE_BYTES: usize = std::mem::size_of::<(u32, RtpReplayState)>();
pub(crate) const RTCP_REPLAY_STATE_BYTES: usize = std::mem::size_of::<(u32, ReplayWindow)>();

#[derive(Clone, Copy, Debug)]
pub struct ReplayLimits {
    pub rtp_bytes: usize,
    pub rtcp_bytes: usize,
}

impl Default for ReplayLimits {
    fn default() -> Self {
        Self {
            rtp_bytes: super::DEFAULT_MAX_RTP_REPLAY_STATE_BYTES,
            rtcp_bytes: super::DEFAULT_MAX_RTCP_REPLAY_STATE_BYTES,
        }
    }
}

impl ReplayLimits {
    pub(crate) fn fits_rtp(self, states: usize) -> bool {
        states
            .checked_mul(RTP_REPLAY_STATE_BYTES)
            .is_some_and(|bytes| bytes <= self.rtp_bytes)
    }

    fn fits_rtcp(self, states: usize) -> bool {
        states
            .checked_mul(RTCP_REPLAY_STATE_BYTES)
            .is_some_and(|bytes| bytes <= self.rtcp_bytes)
    }
}

// Owned by one SRTP receive context; the two protocols do not share windows.
#[derive(Debug)]
struct ReceiveAdmission {
    rx_last: BTreeMap<u32, RtpReplayState>,
    unreserved_rx: usize,
    reserved_rx: usize,
    limits: ReplayLimits,
    rtcp_rx_last: BTreeMap<u32, ReplayWindow>,
}

fn admit_replay<T>(
    window: &mut ReplayWindow,
    index: u64,
    authenticate: impl FnOnce() -> Result<T, SrtpError>,
) -> Result<T, SrtpError> {
    let mut candidate = ReplayWindow { ..*window };
    if !candidate.accept(index) {
        return Err(SrtpError::Replay);
    }
    let result = authenticate()?;
    *window = candidate;
    Ok(result)
}

impl ReceiveAdmission {
    fn new(limits: ReplayLimits, reserved_rx: usize) -> Result<Self, SrtpError> {
        if !limits.fits_rtp(reserved_rx) {
            return Err(SrtpError::OutputFull);
        }
        Ok(Self {
            rx_last: BTreeMap::new(),
            unreserved_rx: 0,
            reserved_rx,
            limits,
            rtcp_rx_last: BTreeMap::new(),
        })
    }

    fn can_admit_ssrcs(
        &self,
        reserved: usize,
        new: &BTreeSet<u32>,
        retiring: &BTreeSet<u32>,
    ) -> bool {
        let overlap = new
            .union(retiring)
            .filter(|ssrc| self.rx_last.get(ssrc).is_some_and(|state| !state.reserved))
            .count();
        self.limits
            .fits_rtp(reserved.saturating_add(self.unreserved_rx.saturating_sub(overlap)))
    }

    fn reserve_ssrcs(&mut self, reserved: usize, identities: &BTreeSet<u32>) {
        self.reserved_rx = reserved;
        for ssrc in identities {
            if let Some(state) = self.rx_last.get_mut(ssrc).filter(|state| !state.reserved) {
                state.reserved = true;
                self.unreserved_rx = self.unreserved_rx.saturating_sub(1);
            }
        }
    }

    // The transport must install its permanent SSRC fence before releasing a window.
    fn retire_ssrc(&mut self, ssrc: u32) {
        if self
            .rx_last
            .remove(&ssrc)
            .is_some_and(|state| !state.reserved)
        {
            self.unreserved_rx = self.unreserved_rx.saturating_sub(1);
        }
    }

    fn admit_rtp<T>(
        &mut self,
        ssrc: u32,
        sequence: u16,
        reserved: bool,
        authenticate: impl FnOnce(u64) -> Result<T, SrtpError>,
    ) -> Result<T, SrtpError> {
        let Some(state) = self.rx_last.get_mut(&ssrc) else {
            let index = u64::from(sequence);
            let states = self
                .reserved_rx
                .saturating_add(self.unreserved_rx)
                .saturating_add(usize::from(!reserved))
                .max(self.rx_last.len().saturating_add(1));
            if !self.limits.fits_rtp(states) {
                return Err(SrtpError::OutputFull);
            }
            let result = authenticate(index)?;
            self.rx_last.insert(
                ssrc,
                RtpReplayState {
                    window: ReplayWindow {
                        highest: index,
                        bitmap: 1,
                    },
                    reserved,
                },
            );
            if !reserved {
                self.unreserved_rx = self.unreserved_rx.saturating_add(1);
            }
            return Ok(result);
        };
        let index = pulsebeam_core::rtp_serial::extend_u16(sequence, state.window.highest)
            .map_err(|_| SrtpError::InvalidPacket)?;
        if index >= MAX_SRTP_INDEX {
            return Err(SrtpError::InvalidPacket);
        }
        let result = admit_replay(&mut state.window, index, || authenticate(index))?;
        if reserved && !state.reserved {
            state.reserved = true;
            self.unreserved_rx = self.unreserved_rx.saturating_sub(1);
        }
        Ok(result)
    }

    fn admit_rtcp<T>(
        &mut self,
        ssrc: u32,
        index: u64,
        authenticate: impl FnOnce() -> Result<T, SrtpError>,
    ) -> Result<T, SrtpError> {
        let Some(window) = self.rtcp_rx_last.get_mut(&ssrc) else {
            if !self
                .limits
                .fits_rtcp(self.rtcp_rx_last.len().saturating_add(1))
            {
                return Err(SrtpError::OutputFull);
            }
            let result = authenticate()?;
            self.rtcp_rx_last.insert(
                ssrc,
                ReplayWindow {
                    highest: index,
                    bitmap: 1,
                },
            );
            return Ok(result);
        };
        admit_replay(window, index, authenticate)
    }
}

#[derive(Debug)]
pub(crate) struct SrtpLayer {
    tx: SrtpContext,
    output: Vec<u8>,
    rx: SrtpContext,
    receive: ReceiveAdmission,
    protection: Protection,
    tx_rtcp_packets: u32,
}

impl SrtpLayer {
    pub(crate) fn new(
        material: KeyingMaterial,
        profile: SrtpProfile,
        active: bool,
        provider: &CryptoProvider,
        limits: ReplayLimits,
        reserved_rx: usize,
    ) -> Result<Self, SrtpError> {
        let protection = match profile {
            SrtpProfile::AES128_CM_SHA1_80 => Protection::AesCm,
            SrtpProfile::AEAD_AES_128_GCM | SrtpProfile::AEAD_AES_256_GCM => Protection::Gcm,
            _ => return Err(SrtpError::UnsupportedProfile),
        };
        let receive = ReceiveAdmission::new(limits, reserved_rx)?;
        Ok(Self {
            tx: SrtpContext::new(provider, profile, &material, active),
            output: Vec::new(),
            rx: SrtpContext::new(provider, profile, &material, !active),
            receive,
            protection,
            tx_rtcp_packets: 0,
        })
    }

    pub(crate) fn can_admit_ssrcs(
        &self,
        reserved: usize,
        new: &BTreeSet<u32>,
        retiring: &BTreeSet<u32>,
    ) -> bool {
        self.receive.can_admit_ssrcs(reserved, new, retiring)
    }

    pub(crate) fn reserve_ssrcs(&mut self, reserved: usize, identities: &BTreeSet<u32>) {
        self.receive.reserve_ssrcs(reserved, identities);
    }

    pub(crate) fn retire_ssrc(&mut self, ssrc: u32) {
        self.receive.retire_ssrc(ssrc);
    }

    pub(super) fn rtp_layout(&self, plaintext: usize) -> Result<ProtectionLayout, SrtpError> {
        self.protection.layout(plaintext, 0)
    }

    pub(super) fn rtcp_layout(&self, plaintext: usize) -> Result<ProtectionLayout, SrtpError> {
        self.protection.layout(plaintext, size_of::<u32>())
    }

    pub(super) fn reserve_output(&mut self, layout: ProtectionLayout) -> Result<(), SrtpError> {
        self.output.clear();
        self.output
            .try_reserve_exact(layout.capacity_bytes)
            .map_err(|_| SrtpError::OutputFull)
    }

    pub(super) fn reclaim(&mut self, mut sealed: Vec<u8>) {
        if self.output.capacity() < sealed.capacity() {
            sealed.clear();
            self.output = sealed;
        }
    }

    pub(super) fn seal_rtp(&mut self, packet: &[u8], index: u64) -> Result<Vec<u8>, SrtpError> {
        let parsed = RtpHeaderFacts::parse(packet).map_err(|_| SrtpError::InvalidPacket)?;
        if index >= MAX_SRTP_INDEX || u16::try_from(index & 0xffff).ok() != Some(parsed.sequence) {
            return Err(SrtpError::InvalidPacket);
        }
        let layout = self.rtp_layout(packet.len())?;
        let header = to_str0m_header_facts(&parsed);
        let output = layout.take(&mut self.output).ok_or(SrtpError::OutputFull)?;
        layout.checked(self.tx.protect_rtp(packet, &header, index, output))
    }

    #[cfg(test)]
    pub(super) const fn test_rtcp_packets(&self) -> u32 {
        self.tx_rtcp_packets
    }

    pub(super) fn seal_rtcp(&mut self, packet: &[u8]) -> Result<Vec<u8>, SrtpError> {
        if packet.len() < 8 {
            return Err(SrtpError::InvalidPacket);
        }
        let layout = self.rtcp_layout(packet.len())?;
        // Commit the index when releasing storage to the cipher, before
        // str0m can advance its wrapping counter.
        let output = srtcp_tx::reserve(&mut self.tx_rtcp_packets, || layout.take(&mut self.output))
            .ok_or(SrtpError::OutputFull)?;
        layout.checked(self.tx.protect_rtcp(packet, output))
    }

    #[cfg(test)]
    pub(super) fn protect_rtp(
        &mut self,
        packet: &[u8],
        index: u64,
        wire_limit: Option<usize>,
    ) -> Result<Vec<u8>, SrtpError> {
        let layout = self.rtp_layout(packet.len())?.check_limit(wire_limit)?;
        self.reserve_output(layout)?;
        self.seal_rtp(packet, index)
    }

    #[cfg(test)]
    pub(super) fn protect_rtcp(
        &mut self,
        packet: &[u8],
        wire_limit: Option<usize>,
    ) -> Result<Vec<u8>, SrtpError> {
        let layout = self.rtcp_layout(packet.len())?.check_limit(wire_limit)?;
        self.reserve_output(layout)?;
        self.seal_rtcp(packet)
    }

    pub(crate) fn unprotect_rtp(
        &mut self,
        packet: &[u8],
        reserved: bool,
    ) -> Result<AuthenticatedRtp, SrtpError> {
        let parsed = RtpHeaderFacts::parse(packet).map_err(|_| SrtpError::InvalidPacket)?;
        self.receive
            .admit_rtp(parsed.ssrc, parsed.sequence, reserved, |index| {
                Ok(AuthenticatedRtp {
                    bytes: decrypt_rtp(&mut self.rx, packet, &parsed, index)?,
                    index,
                    payload_type: parsed.payload_type,
                })
            })
    }

    pub(crate) fn unprotect_rtcp(&mut self, packet: &[u8]) -> Result<Vec<u8>, SrtpError> {
        if packet.len() < 12 {
            return Err(SrtpError::InvalidPacket);
        }
        let index_start = match self.protection {
            Protection::AesCm => packet.len().checked_sub(self.rtcp_layout(0)?.wire_bytes),
            Protection::Gcm => packet.len().checked_sub(size_of::<u32>()),
        }
        .ok_or(SrtpError::InvalidPacket)?;
        let raw_index = u32::from_be_bytes(
            packet
                .get(index_start..index_start.checked_add(4).ok_or(SrtpError::InvalidPacket)?)
                .ok_or(SrtpError::InvalidPacket)?
                .try_into()
                .map_err(|_| SrtpError::InvalidPacket)?,
        );
        // A 31-bit index cannot be extended across a wrap under the same
        // key: that would authenticate old ciphertext as a new packet.
        let index = u64::from(raw_index) & SRTCP_INDEX_MASK;
        let ssrc = u32::from_be_bytes(
            packet
                .get(4..8)
                .ok_or(SrtpError::InvalidPacket)?
                .try_into()
                .map_err(|_| SrtpError::InvalidPacket)?,
        );
        self.receive.admit_rtcp(ssrc, index, || {
            self.rx.unprotect_rtcp(packet).ok_or(SrtpError::Crypto)
        })
    }
}

fn decrypt_rtp(
    context: &mut SrtpContext,
    packet: &[u8],
    parsed: &RtpHeaderFacts<'_>,
    index: u64,
) -> Result<Vec<u8>, SrtpError> {
    let header = to_str0m_header_facts(parsed);
    let prefix = packet
        .get(..header.header_len)
        .ok_or(SrtpError::InvalidPacket)?;
    let plaintext = context
        .unprotect_rtp(packet, &header, index)
        .ok_or(SrtpError::Crypto)?;
    // The payload borrows the receive context until its next use.
    let mut image = Vec::new();
    image
        .try_reserve_exact(
            prefix
                .len()
                .checked_add(plaintext.len())
                .ok_or(SrtpError::OutputFull)?,
        )
        .map_err(|_| SrtpError::OutputFull)?;
    image.extend_from_slice(prefix);
    image.extend_from_slice(plaintext);
    Ok(image)
}

fn to_str0m_header_facts(packet: &RtpHeaderFacts<'_>) -> RtpHeader {
    let mut csrc = [0; 15];
    let (sources, _) = packet.csrc.as_chunks::<4>();
    for (slot, bytes) in csrc.iter_mut().zip(sources) {
        *slot = u32::from_be_bytes(*bytes);
    }
    RtpHeader {
        version: 2,
        has_padding: packet.has_padding,
        has_extension: packet.extension_profile.is_some(),
        csrc_count: sources.len(),
        marker: packet.marker,
        payload_type: packet.payload_type.into(),
        sequence_number: packet.sequence,
        timestamp: packet.timestamp,
        ssrc: packet.ssrc.into(),
        csrc,
        ext_vals: Default::default(),
        header_len: packet.header_len,
    }
}

#[cfg(test)]
mod receive_admission;

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_profile_protects_media(profile: SrtpProfile) {
        let provider = str0m::crypto::from_feature_flags();
        let material = vec![7; profile.keying_material_len()];
        let mut sender = SrtpLayer::new(
            KeyingMaterial::new(&material),
            profile,
            true,
            &provider,
            ReplayLimits::default(),
            0,
        )
        .expect("sender profile");
        let mut receiver = SrtpLayer::new(
            KeyingMaterial::new(&material),
            profile,
            false,
            &provider,
            ReplayLimits {
                rtp_bytes: RTP_REPLAY_STATE_BYTES.saturating_mul(4),
                rtcp_bytes: RTCP_REPLAY_STATE_BYTES.saturating_mul(2),
            },
            0,
        )
        .expect("receiver profile");
        let (rtp_extra, rtcp_extra) = match profile {
            SrtpProfile::AES128_CM_SHA1_80 => (10, 14),
            _ => (16, 20),
        };
        let limit = usize::from(u16::MAX);
        let rtp_plaintext = limit
            .checked_sub(sender.rtp_layout(0).unwrap().wire_bytes)
            .unwrap();
        let rtcp_plaintext = limit
            .checked_sub(sender.rtcp_layout(0).unwrap().wire_bytes)
            .unwrap();
        assert_eq!(
            sender
                .rtp_layout(rtp_plaintext)
                .unwrap()
                .check_limit(Some(limit))
                .unwrap()
                .wire_bytes,
            limit
        );
        assert_eq!(
            sender
                .rtcp_layout(rtcp_plaintext)
                .unwrap()
                .check_limit(Some(limit))
                .unwrap()
                .wire_bytes,
            limit
        );
        assert_eq!(
            sender
                .rtp_layout(rtp_plaintext.checked_add(1).unwrap())
                .unwrap()
                .check_limit(Some(limit)),
            Err(SrtpError::OutputTooLarge)
        );
        assert_eq!(
            sender
                .rtcp_layout(rtcp_plaintext.checked_add(1).unwrap())
                .unwrap()
                .check_limit(Some(limit)),
            Err(SrtpError::OutputTooLarge)
        );
        assert_eq!(
            sender.rtp_layout(usize::MAX),
            Err(SrtpError::OutputTooLarge)
        );
        assert_eq!(
            sender.rtcp_layout(usize::MAX),
            Err(SrtpError::OutputTooLarge)
        );
        for ssrc in [0u32, 7] {
            let mut rtp = vec![0x80, 96, 0, 1, 0, 0, 0, 1, 0, 0, 0, 0, 1, 2, 3];
            rtp[8..12].copy_from_slice(&ssrc.to_be_bytes());
            if ssrc != 0 {
                // One CSRC, one extension word, payload and two padding bytes.
                rtp[0] = 0xb1;
                rtp.extend_from_slice(&[4, 0xbe, 0xde, 0, 1, 0x10, 5, 0, 0, 6, 0, 2]);
            }
            let layout = sender.rtp_layout(rtp.len()).unwrap();
            assert_eq!(layout.wire_bytes, rtp.len().checked_add(rtp_extra).unwrap());
            assert_eq!(
                sender.protect_rtp(&rtp, 1, Some(layout.wire_bytes.checked_sub(1).unwrap())),
                Err(SrtpError::OutputTooLarge)
            );
            sender.output = vec![0xa5; layout.capacity_bytes.checked_sub(1).unwrap()];
            assert_eq!(sender.seal_rtp(&rtp, 1), Err(SrtpError::OutputFull));
            assert!(sender.output.iter().all(|byte| *byte == 0xa5));
            sender.reserve_output(layout).unwrap();
            let pointer = sender.output.as_ptr();
            let protected = sender.seal_rtp(&rtp, 1).unwrap();
            assert_eq!(protected.as_ptr(), pointer);
            assert_eq!(protected.len(), layout.wire_bytes);
            assert!(protected.capacity() >= layout.capacity_bytes);
            if profile == SrtpProfile::AES128_CM_SHA1_80 {
                assert_eq!(
                    layout.capacity_bytes.checked_sub(layout.wire_bytes),
                    Some(5)
                );
            }
            assert_ne!(protected, rtp);
            let before = (
                receiver.receive.rx_last.len(),
                receiver.receive.unreserved_rx,
            );
            let mut corrupt = protected.clone();
            *corrupt.last_mut().unwrap() ^= 1;
            assert_eq!(
                receiver.unprotect_rtp(&corrupt, false),
                Err(SrtpError::Crypto)
            );
            assert_eq!(
                (
                    receiver.receive.rx_last.len(),
                    receiver.receive.unreserved_rx
                ),
                before
            );
            let first = receiver
                .unprotect_rtp(&protected, false)
                .expect("authenticated RTP");
            let expected = rtp.clone();
            assert_eq!(first.index, 1);
            assert_eq!(first.bytes, expected);
            assert_eq!(
                receiver.unprotect_rtp(&protected, false),
                Err(SrtpError::Replay)
            );
            rtp[2..4].copy_from_slice(&2u16.to_be_bytes());
            let payload = RtpPacket::parse(&rtp).unwrap().payload_range();
            rtp[payload].fill(0x42);
            sender.reclaim(protected);
            let second = sender.protect_rtp(&rtp, 2, None).unwrap();
            assert_eq!(second.as_ptr(), pointer);
            let mut corrupt = second.clone();
            *corrupt.last_mut().unwrap() ^= 1;
            assert_eq!(
                receiver.unprotect_rtp(&corrupt, true),
                Err(SrtpError::Crypto)
            );
            let state = &receiver.receive.rx_last[&ssrc];
            assert_eq!(
                (state.window.highest, state.window.bitmap, state.reserved),
                (1, 1, false)
            );
            assert_eq!(
                Some(receiver.receive.unreserved_rx),
                before.1.checked_add(1)
            );
            let received = receiver.unprotect_rtp(&second, false).unwrap();
            assert_eq!(received.index, 2);
            assert_eq!(received.bytes, rtp);
            assert_eq!(first.bytes, expected);
            let window = &mut receiver.receive.rx_last.get_mut(&ssrc).unwrap().window;
            window.highest = MAX_SRTP_INDEX - 1;
            window.bitmap = 1;
            rtp[2..4].copy_from_slice(&0u16.to_be_bytes());
            let ancient = sender.protect_rtp(&rtp, 0, None).unwrap();
            assert_eq!(
                receiver.unprotect_rtp(&ancient, false),
                Err(SrtpError::InvalidPacket)
            );
            assert_eq!(
                sender.protect_rtp(&rtp, MAX_SRTP_INDEX, None),
                Err(SrtpError::InvalidPacket)
            );
        }
        assert!(ReplayLimits::default().fits_rtp(8192));
        assert!(!ReplayLimits::default().fits_rtp(usize::MAX));
        let capacity = receiver.receive.limits.rtp_bytes / RTP_REPLAY_STATE_BYTES;
        assert_eq!(receiver.receive.unreserved_rx, 2);
        let both = BTreeSet::from([0, 7]);
        let zero = BTreeSet::from([0]);
        let empty = BTreeSet::new();
        assert!(receiver.can_admit_ssrcs(capacity, &both, &empty));
        assert!(!receiver.can_admit_ssrcs(capacity, &zero, &empty));
        assert!(receiver.can_admit_ssrcs(capacity.saturating_sub(1), &zero, &empty));
        assert_eq!(receiver.receive.unreserved_rx, 2);
        receiver.reserve_ssrcs(1, &BTreeSet::from([7]));
        assert_eq!(receiver.receive.unreserved_rx, 1);
        assert!(!receiver.can_admit_ssrcs(capacity, &BTreeSet::from([7]), &empty));
        assert!(receiver.can_admit_ssrcs(capacity, &zero, &empty));
        receiver.reserve_ssrcs(2, &both);
        receiver.reserve_ssrcs(2, &both);
        receiver.reserve_ssrcs(3, &BTreeSet::from([8]));
        assert_eq!(receiver.receive.unreserved_rx, 0);
        assert!(receiver.can_admit_ssrcs(capacity, &empty, &empty));
        for (ssrc, reserved) in [(8u32, true), (9, false)] {
            let mut rtp = [0x80, 96, 0, 1, 0, 0, 0, 1, 0, 0, 0, 0, 3];
            rtp[8..12].copy_from_slice(&ssrc.to_be_bytes());
            let protected = sender.protect_rtp(&rtp, 1, None).unwrap();
            assert_eq!(
                receiver.unprotect_rtp(&protected, reserved).unwrap().bytes,
                rtp
            );
            assert_eq!(receiver.receive.rx_last[&ssrc].reserved, reserved);
        }
        assert_eq!(receiver.receive.unreserved_rx, 1);
        assert!(!receiver.can_admit_ssrcs(capacity, &both, &empty));
        assert!(receiver.can_admit_ssrcs(capacity.saturating_sub(1), &empty, &empty));
        assert!(receiver.can_admit_ssrcs(capacity, &BTreeSet::from([9]), &empty));
        assert!(receiver.can_admit_ssrcs(capacity, &empty, &BTreeSet::from([9])));
        let mut extra = [0x80, 96, 0, 1, 0, 0, 0, 1, 0, 0, 0, 10, 3];
        let protected = sender.protect_rtp(&extra, 1, None).unwrap();
        assert_eq!(
            receiver.unprotect_rtp(&protected, false),
            Err(SrtpError::OutputFull)
        );
        assert_eq!(
            (
                receiver.receive.rx_last.len(),
                receiver.receive.unreserved_rx
            ),
            (4, 1)
        );
        receiver.retire_ssrc(9);
        assert!(!receiver.receive.rx_last.contains_key(&9));
        assert_eq!(receiver.receive.unreserved_rx, 0);
        receiver.reserve_ssrcs(4, &BTreeSet::from([10]));
        assert_eq!(
            receiver.unprotect_rtp(&protected, true).unwrap().bytes,
            extra
        );
        receiver.retire_ssrc(8);
        assert!(!receiver.receive.rx_last.contains_key(&8));
        receiver.reserve_ssrcs(3, &empty);
        extra[2..4].copy_from_slice(&2u16.to_be_bytes());
        let second = sender.protect_rtp(&extra, 2, None).unwrap();
        assert_eq!(receiver.unprotect_rtp(&second, true).unwrap().bytes, extra);
        let rtcp = rtcp_header(0);
        let layout = sender.rtcp_layout(rtcp.len()).unwrap();
        assert_eq!(
            layout.wire_bytes,
            rtcp.len().checked_add(rtcp_extra).unwrap()
        );
        let counter = sender.tx_rtcp_packets;
        assert_eq!(
            sender.protect_rtcp(&rtcp, Some(layout.wire_bytes.checked_sub(1).unwrap())),
            Err(SrtpError::OutputTooLarge)
        );
        assert_eq!(sender.tx_rtcp_packets, counter);
        sender.output = vec![0xa5; layout.capacity_bytes.checked_sub(1).unwrap()];
        assert_eq!(sender.seal_rtcp(&rtcp), Err(SrtpError::OutputFull));
        assert!(sender.output.iter().all(|byte| *byte == 0xa5));
        assert_eq!(sender.tx_rtcp_packets, counter);
        let first = sender.protect_rtcp(&rtcp, Some(layout.wire_bytes)).unwrap();
        assert_eq!(sender.tx_rtcp_packets, counter.checked_add(1).unwrap());
        assert_eq!(first.len(), layout.wire_bytes);
        assert!(first.capacity() >= layout.capacity_bytes);
        if profile == SrtpProfile::AES128_CM_SHA1_80 {
            assert_eq!(
                layout.capacity_bytes.checked_sub(layout.wire_bytes),
                Some(1)
            );
        }
        assert_eq!(receiver.unprotect_rtcp(&first), Ok(rtcp.to_vec()));
        assert_eq!(receiver.receive.rtcp_rx_last[&0].highest, 0);
        let before = (
            receiver.receive.rtcp_rx_last[&0].highest,
            receiver.receive.rtcp_rx_last[&0].bitmap,
        );
        let second = sender.protect_rtcp(&rtcp, None).unwrap();
        let mut corrupt = second.clone();
        corrupt[8] ^= 1;
        assert_eq!(receiver.unprotect_rtcp(&corrupt), Err(SrtpError::Crypto));
        assert_eq!(
            (
                receiver.receive.rtcp_rx_last[&0].highest,
                receiver.receive.rtcp_rx_last[&0].bitmap
            ),
            before
        );
        assert_eq!(receiver.unprotect_rtcp(&second), Ok(rtcp.to_vec()));
        let window = receiver.receive.rtcp_rx_last.get_mut(&0).unwrap();
        window.highest = SRTCP_INDEX_MASK;
        window.bitmap = 1;
        assert_eq!(receiver.unprotect_rtcp(&first), Err(SrtpError::Replay));
        let other = rtcp_header(9);
        let protected = sender.protect_rtcp(&other, None).unwrap();
        let mut corrupt = protected.clone();
        corrupt[8] ^= 1;
        assert_eq!(receiver.unprotect_rtcp(&corrupt), Err(SrtpError::Crypto));
        assert_eq!(receiver.receive.rtcp_rx_last.len(), 1);
        assert_eq!(receiver.unprotect_rtcp(&protected), Ok(other.to_vec()));
        let extra = sender.protect_rtcp(&rtcp_header(10), None).unwrap();
        assert_eq!(receiver.unprotect_rtcp(&extra), Err(SrtpError::OutputFull));
        assert_eq!(receiver.receive.rtcp_rx_last.len(), 2);
        let continuing = sender.protect_rtcp(&other, None).unwrap();
        assert_eq!(receiver.unprotect_rtcp(&continuing), Ok(other.to_vec()));
        sender.tx_rtcp_packets = srtcp_tx::MAX_SRTCP_PACKETS;
        assert_eq!(sender.protect_rtcp(&rtcp, None), Err(SrtpError::OutputFull));
        assert_eq!(sender.tx_rtcp_packets, srtcp_tx::MAX_SRTCP_PACKETS);
    }

    fn rtcp_header(ssrc: u32) -> [u8; 8] {
        let bytes = ssrc.to_be_bytes();
        [0x80, 201, 0, 1, bytes[0], bytes[1], bytes[2], bytes[3]]
    }

    #[test]
    fn fabric_srtcp_starts_at_zero_but_initial_loss_does_not_block_reception() {
        let profile = SrtpProfile::AEAD_AES_128_GCM;
        let provider = str0m::crypto::from_feature_flags();
        let material = std::array::from_fn::<_, 56, _>(|i| u8::try_from(i).unwrap());
        let endpoint = |client| {
            SrtpLayer::new(
                KeyingMaterial::new(&material),
                profile,
                client,
                &provider,
                ReplayLimits::default(),
                0,
            )
            .unwrap()
        };
        let mut client = endpoint(true);
        let mut server = endpoint(false);
        let check = |sender: &mut SrtpLayer, receiver: &mut SrtpLayer, reporter| {
            let mut compound = rtcp_header(reporter).to_vec();
            compound.extend_from_slice(&[0x81, 202, 0, 2]);
            compound.extend_from_slice(&reporter.to_be_bytes());
            compound.extend_from_slice(&[1, 1, b'x', 0]);
            // RFC 7714 puts the E bit and index after the authentication tag.
            for index in 0..=2u32 {
                let packet = sender.protect_rtcp(&compound, None).unwrap();
                assert_eq!(packet.len(), compound.len() + 20);
                assert!(packet.ends_with(&(0x8000_0000 | index).to_be_bytes()));
                if index < 2 {
                    continue;
                }
                let mut corrupt = packet.clone();
                corrupt[8] ^= 1;
                assert_eq!(receiver.unprotect_rtcp(&corrupt), Err(SrtpError::Crypto));
                assert_eq!(receiver.unprotect_rtcp(&packet), Ok(compound.clone()));
                assert_eq!(receiver.unprotect_rtcp(&packet), Err(SrtpError::Replay));
            }
        };
        check(&mut client, &mut server, 1);
        check(&mut server, &mut client, 0x8000_0001);
    }

    #[test]
    fn modern_and_legacy_profiles_authenticate_media_without_index_reuse() {
        assert_profile_protects_media(SrtpProfile::AEAD_AES_128_GCM);
        assert_profile_protects_media(SrtpProfile::AES128_CM_SHA1_80);
        assert_profile_protects_media(SrtpProfile::AEAD_AES_256_GCM);
    }

    #[test]
    fn aead_128_outranks_legacy_and_legacy_remains_a_fallback() {
        let select = |offered: &[SrtpProfile]| {
            SrtpProfile::ALL
                .iter()
                .copied()
                .find(|profile| offered.contains(profile))
        };
        assert_eq!(
            select(&[
                SrtpProfile::AES128_CM_SHA1_80,
                SrtpProfile::AEAD_AES_128_GCM,
            ]),
            Some(SrtpProfile::AEAD_AES_128_GCM)
        );
        assert_eq!(
            select(&[SrtpProfile::AES128_CM_SHA1_80]),
            Some(SrtpProfile::AES128_CM_SHA1_80)
        );
        assert_eq!(select(&[]), None);
    }
}
