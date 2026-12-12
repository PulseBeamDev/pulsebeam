//! PRODUCTION WIRE CONTRACT — EDIT WITH EXTREME CARE. Changes can break deployed clients, mixed-version nodes, and production traffic. Require compatibility review and wire-vector tests.
//!
//! Fabric WAN RTP timing revision 1, based on [RFC #275 §9.1][rfc].
//! The authenticated route
//! selects the profile, SSRC, aligned 32,768-position window and allowed RTP
//! extensions. The header has V=2, P=0, CC=0, optional X, M, fixed profile PT,
//! low sequence bits, timestamp and SSRC. Fields are big-endian. An RFC 8285 block
//! uses ascending IDs 2–9 and minimum zero padding. An explicitly selected
//! VP9 forward projection or protected H264 base leg may append a hop-only
//! omission run at ID 10. It
//! does not become part of the Fabric image. The full RTP plaintext is
//! limited to 1,216 bytes before the 16-byte SRTP tag. No format sniffing.
//!
//! Association authorization, SRTP, DATA record projection and DD context are
//! caller-owned. The literal vectors in `wan/tests.rs` pin this layout.
//!
//! [rfc]: https://github.com/PulseBeamDev/pulsebeam/issues/275

use std::num::{NonZeroU8, NonZeroU16, NonZeroU32};

use super::{
    BorrowedPacket, ExtensionKind, FabricPacket, Form, Header, MAX_WAN_RTP_BYTES, Profile,
    WireError, wan_size,
};

mod window_bits;

pub use window_bits::WINDOW_SPAN;
use window_bits::low32;

pub const TIMING_REVISION: u8 = 1;
pub const WINDOW_TUPLE_BYTES: usize = 17;
pub const WINDOW_REVISION: u8 = 2;
const RTX_PT_OFFSET: u8 = 8;
const GCM_TAG_BYTES: usize = 16;
const OMISSION_ID: u8 = 10;

fn primary_budget(profile: Profile) -> usize {
    // DATA has one managed envelope across lanes, including the RTX OSN.
    match profile {
        Profile::Data => const { MAX_WAN_RTP_BYTES - size_of::<u16>() },
        _ => MAX_WAN_RTP_BYTES,
    }
}

fn check_size(
    profile: Profile,
    optional_len: usize,
    payload_len: usize,
) -> Result<usize, WireError> {
    let len = wan_size(optional_len, payload_len);
    (len <= primary_budget(profile))
        .then_some(len)
        .ok_or(WireError::Oversize)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OmissionRun(NonZeroU8);

impl OmissionRun {
    pub const MAX: u8 = 16;

    pub fn new(count: u8) -> Option<Self> {
        NonZeroU8::new(count)
            .filter(|count| count.get() <= Self::MAX)
            .map(Self)
    }

    pub fn positions(self, carrier: u64) -> Option<std::ops::Range<u64>> {
        Some(carrier.checked_sub(u64::from(self.0.get()))?..carrier)
    }

    fn fits(self, window: Window, carrier: u64) -> bool {
        matches!(window.profile, Profile::Vp9 | Profile::H264)
            && window.emission & ExtensionKind::DependencyDescriptor.bit() != 0
            && window.contains(carrier)
            && self
                .positions(carrier)
                .is_some_and(|range| window.contains(range.start))
    }

    fn element(self, form: Form) -> ([u8; 3], usize) {
        let count = self.0.get();
        match form {
            Form::One => ([OMISSION_ID << 4, count, 0], 2),
            Form::Two => ([OMISSION_ID, 1, count], 3),
        }
    }
}

/// Immutable wire facts for one installed forward or repair window. The owner
/// also binds its association, direction, purpose and key lifetime.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Window {
    start: u64,
    ssrc: NonZeroU32,
    profile: Profile,
    forms: u8,
    emission: u16,
}

impl Window {
    pub fn from_tuple(tuple: [u8; WINDOW_TUPLE_BYTES], emission: u16) -> Result<Self, WireError> {
        let [
            3,
            WINDOW_REVISION,
            TIMING_REVISION,
            profile,
            a,
            b,
            c,
            d,
            e,
            f,
            g,
            h,
            forms,
            i,
            j,
            k,
            l,
        ] = tuple
        else {
            return Err(WireError::Window);
        };
        let profile = match profile {
            1 => Profile::Opus,
            2 => Profile::H264,
            3 => Profile::Av1,
            4 => Profile::Data,
            5 => Profile::Vp8,
            6 => Profile::Vp9,
            7 => Profile::ByteRecord,
            _ => return Err(WireError::PayloadType),
        };
        let start = u64::from_be_bytes([a, b, c, d, e, f, g, h]);
        let ssrc = u32::from_be_bytes([i, j, k, l]);
        Self::new(
            profile,
            start,
            forms,
            NonZeroU32::new(ssrc).ok_or(WireError::RouteKey)?,
            emission,
        )
    }

    pub fn new(
        profile: Profile,
        start: u64,
        forms: u8,
        ssrc: NonZeroU32,
        emission: u16,
    ) -> Result<Self, WireError> {
        if Self::start_for(start) != start || !window_bits::valid_policy(forms, emission) {
            return Err(WireError::Window);
        }
        for id in 2..=9 {
            let kind = ExtensionKind::from_id(id)?;
            if emission & extension_bit(id) != 0 && !kind.is_permitted_on(profile) {
                return Err(WireError::ExtensionProfile);
            }
        }
        Ok(Self {
            start,
            ssrc,
            profile,
            forms,
            emission,
        })
    }

    pub const fn to_tuple(self) -> [u8; WINDOW_TUPLE_BYTES] {
        let profile = match self.profile {
            Profile::Opus => 1,
            Profile::H264 => 2,
            Profile::Av1 => 3,
            Profile::Data => 4,
            Profile::Vp8 => 5,
            Profile::Vp9 => 6,
            Profile::ByteRecord => 7,
        };
        let [a, b, c, d, e, f, g, h] = self.start.to_be_bytes();
        let [i, j, k, l] = self.ssrc.get().to_be_bytes();
        [
            3,
            WINDOW_REVISION,
            TIMING_REVISION,
            profile,
            a,
            b,
            c,
            d,
            e,
            f,
            g,
            h,
            self.forms,
            i,
            j,
            k,
            l,
        ]
    }

    /// Reuse the exact profile and extension policy for a distinct repair SSRC.
    pub fn repair_window(self, position: u64, ssrc: NonZeroU32) -> Result<Self, WireError> {
        if ssrc == self.ssrc {
            return Err(WireError::RouteKey);
        }
        Self::new(
            self.profile,
            Self::start_for(position),
            self.forms,
            ssrc,
            self.emission,
        )
    }

    pub const fn ssrc(self) -> NonZeroU32 {
        self.ssrc
    }

    pub const fn start_for(position: u64) -> u64 {
        window_bits::start_for(position)
    }

    pub const fn forms(self) -> u8 {
        self.forms
    }

    pub const fn start(self) -> u64 {
        self.start
    }

    pub const fn profile(self) -> Profile {
        self.profile
    }

    /// The immutable primary PT and its RFC 4588 RTX mapping.
    pub const fn payload_types(self) -> [u8; 2] {
        let primary = self.profile as u8;
        [primary, primary.strict_add(RTX_PT_OFFSET)]
    }

    pub const fn emission(self) -> u16 {
        self.emission
    }

    /// Resolve a sequence against the installed window, without ROC inference.
    pub fn position(self, sequence: u16) -> Result<u64, WireError> {
        window_bits::position(self.start, sequence).ok_or(WireError::Window)
    }

    pub const fn contains(self, position: u64) -> bool {
        Self::start_for(position) == self.start
    }

    /// Decode one authenticated RTP plaintext under the exact window binding.
    pub fn decode(self, bytes: &[u8]) -> Result<(u64, BorrowedPacket<'_>), WireError> {
        self.decode_inner(bytes, false)
            .map(|(position, packet, _)| (position, packet))
    }

    /// Only for a forward window whose receiver explicitly selected projection.
    pub fn decode_projected(
        self,
        bytes: &[u8],
    ) -> Result<(u64, BorrowedPacket<'_>, Option<OmissionRun>), WireError> {
        self.decode_inner(bytes, true)
    }

    fn decode_inner(
        self,
        bytes: &[u8],
        allow_omission: bool,
    ) -> Result<(u64, BorrowedPacket<'_>, Option<OmissionRun>), WireError> {
        if bytes.len() > primary_budget(self.profile) {
            return Err(WireError::Oversize);
        }
        let [
            first @ (0x80 | 0x90),
            pt,
            a,
            b,
            c,
            d,
            e,
            f,
            i,
            j,
            k,
            l,
            body @ ..,
        ] = bytes
        else {
            return Err(WireError::Header);
        };
        if u32::from_be_bytes([*i, *j, *k, *l]) != self.ssrc.get() {
            return Err(WireError::RouteKey);
        }
        let position = self.position(u16::from_be_bytes([*a, *b]))?;
        if pt & 0x7f != self.payload_types()[0] {
            return Err(WireError::PayloadType);
        }
        let (form, optional, omission, payload) = if *first == 0x90 {
            let [a, b, c, d, rest @ ..] = body else {
                return Err(WireError::ExtensionLayout);
            };
            let form = Form::from_profile([*a, *b])?;
            let block_len = usize::from(u16::from_be_bytes([*c, *d])).saturating_mul(4);
            let (block, payload) = rest
                .split_at_checked(block_len)
                .ok_or(WireError::ExtensionLayout)?;
            let (optional, omission) = self.optional_bytes(form, block, allow_omission)?;
            if omission.is_some_and(|run| !run.fits(self, position)) {
                return Err(WireError::Window);
            }
            (form, optional, omission, payload)
        } else {
            (Form::One, &[][..], None, body)
        };
        Profile::validate_payload(payload.len())?;
        let protected = bytes.len().saturating_add(GCM_TAG_BYTES);
        let wan_received_bytes = u16::try_from(protected).ok().and_then(NonZeroU16::new);
        Ok((
            position,
            FabricPacket {
                header: Header {
                    profile: self.profile,
                    marker: pt & 0x80 != 0,
                    sequence: low32(position),
                    timestamp: u32::from_be_bytes([*c, *d, *e, *f]),
                },
                form,
                optional,
                payload,
                source_protected_bytes: None,
                wan_received_bytes,
            },
            omission,
        ))
    }

    /// Serialize a primary RTP image. SRTP index ownership is separate.
    pub fn write<P: AsRef<[u8]>, E: AsRef<[u8]>>(
        self,
        position: u64,
        packet: &FabricPacket<P, E>,
        output: &mut [u8],
    ) -> Result<usize, WireError> {
        self.write_inner(position, packet, None, output)
    }

    /// Complete UDP payload size after the fixed SRTP authentication tag.
    /// This does not replace the encoder's window and packet validation.
    pub fn protected_len<P: AsRef<[u8]>, E: AsRef<[u8]>>(
        packet: &FabricPacket<P, E>,
        run: Option<OmissionRun>,
    ) -> Result<usize, WireError> {
        let optional_len = packet
            .optional
            .as_ref()
            .len()
            .saturating_add(run.map_or(0, |run| run.element(packet.form).1));
        Ok(check_size(
            packet.header().profile,
            optional_len,
            packet.payload().len(),
        )?
        .saturating_add(GCM_TAG_BYTES))
    }

    pub fn accommodates_omission<P: AsRef<[u8]>, E: AsRef<[u8]>>(
        self,
        position: u64,
        packet: &FabricPacket<P, E>,
        run: OmissionRun,
    ) -> bool {
        let optional = packet.optional.as_ref();
        run.fits(self, position)
            && !optional.is_empty()
            && self.allows_form(packet.form)
            && check_size(
                self.profile,
                optional.len().saturating_add(run.element(packet.form).1),
                packet.payload().len(),
            )
            .is_ok()
    }

    /// Only for a forward window whose receiver explicitly selected projection.
    pub fn write_projected<P: AsRef<[u8]>, E: AsRef<[u8]>>(
        self,
        position: u64,
        packet: &FabricPacket<P, E>,
        run: OmissionRun,
        output: &mut [u8],
    ) -> Result<usize, WireError> {
        self.write_inner(position, packet, Some(run), output)
    }

    fn write_inner<P: AsRef<[u8]>, E: AsRef<[u8]>>(
        self,
        position: u64,
        packet: &FabricPacket<P, E>,
        run: Option<OmissionRun>,
        output: &mut [u8],
    ) -> Result<usize, WireError> {
        let header = packet.header();
        if !self.contains(position)
            || header.sequence != low32(position)
            || header.profile != self.profile
        {
            return Err(WireError::Window);
        }
        let optional = packet.optional.as_ref();
        for ext in packet.extensions() {
            self.check_extension(ext.kind as u8, ext.value)?;
        }
        let (element, element_len) = match run {
            Some(run) if run.fits(self, position) && !optional.is_empty() => {
                run.element(packet.form)
            }
            Some(_) => return Err(WireError::Window),
            None => ([0; 3], 0),
        };
        let optional_len = optional.len().saturating_add(element_len);
        if optional_len > 0 && !self.allows_form(packet.form) {
            return Err(WireError::ExtensionLayout);
        }
        let payload = packet.payload();
        let len = check_size(self.profile, optional_len, payload.len())?;
        let header_len = wan_size(optional_len, 0);
        let (rtp, payload_out) = output
            .get_mut(..len)
            .and_then(|out| out.split_at_mut_checked(header_len))
            .ok_or(WireError::OutputTooSmall)?;
        let [_, _, a, b] = header.sequence.to_be_bytes();
        let [c, d, e, f] = header.timestamp.to_be_bytes();
        let [i, j, k, l] = self.ssrc.get().to_be_bytes();
        let pt = self.payload_types()[0] | (u8::from(header.marker) << 7);
        let (base, block) = rtp
            .split_at_mut_checked(12)
            .ok_or(WireError::OutputTooSmall)?;
        base.copy_from_slice(&[
            if optional.is_empty() { 0x80 } else { 0x90 },
            pt,
            a,
            b,
            c,
            d,
            e,
            f,
            i,
            j,
            k,
            l,
        ]);
        if let [a, b, c, d, body @ ..] = block {
            [*a, *b] = packet.form.profile();
            [*c, *d] = u16::try_from(body.len() / 4)
                .map_err(|_| WireError::Oversize)?
                .to_be_bytes();
            let (dst, pad) = body
                .split_at_mut_checked(optional_len)
                .ok_or(WireError::OutputTooSmall)?;
            let (canonical, hop) = dst.split_at_mut(optional.len());
            canonical.copy_from_slice(optional);
            hop.copy_from_slice(
                element
                    .get(..element_len)
                    .ok_or(WireError::ExtensionLayout)?,
            );
            pad.fill(0);
        }
        payload_out.copy_from_slice(payload);
        Ok(len)
    }

    const fn allows_form(self, form: Form) -> bool {
        self.forms
            & (match form {
                Form::One => 1,
                Form::Two => 2,
            })
            != 0
    }

    fn optional_bytes(
        self,
        form: Form,
        block: &[u8],
        allow_omission: bool,
    ) -> Result<(&[u8], Option<OmissionRun>), WireError> {
        if !self.allows_form(form) {
            return Err(WireError::ExtensionLayout);
        }
        let mut rest = block;
        let mut last = 1;
        let mut needs_two = false;
        let mut omission = None;
        let mut canonical_len = 0;
        // Accepted canonical IDs strictly raise `last` in 2..=9, so there
        // are at most eight canonical steps. A ninth step can only be ID 10,
        // after which no element can follow. `rest` shrinks by a complete
        // element each step; its only legal tail is minimal zero padding.
        while rest.first().is_some_and(|byte| *byte != 0) {
            let (id, value, next) = form.read_element(rest)?;
            if id <= last || omission.is_some() {
                return Err(WireError::ExtensionLayout);
            }
            if allow_omission && id == OMISSION_ID && last != 1 {
                let [count] = value else {
                    return Err(WireError::ExtensionLayout);
                };
                omission = Some(OmissionRun::new(*count).ok_or(WireError::ExtensionLayout)?);
                rest = next;
                continue;
            }
            self.check_extension(id, value)?;
            canonical_len = block.len().saturating_sub(next.len());
            needs_two |= value.len() > 16;
            last = id;
            rest = next;
        }
        if last == 1
            || rest.len() > 3
            || rest.iter().any(|byte| *byte != 0)
            || (self.profile == Profile::Data && form == Form::Two && !needs_two)
        {
            return Err(WireError::ExtensionLayout);
        }
        let canonical = block
            .get(..canonical_len)
            .ok_or(WireError::ExtensionLayout)?;
        Ok((canonical, omission))
    }

    fn check_extension(self, id: u8, value: &[u8]) -> Result<(), WireError> {
        let kind = ExtensionKind::from_id(id)?;
        if self.emission & extension_bit(id) == 0 {
            return Err(WireError::ExtensionProfile);
        }
        kind.validate(self.profile, value)
    }
}

fn extension_bit(id: u8) -> u16 {
    1_u16.checked_shl(u32::from(id)).unwrap_or(0)
}

#[cfg(test)]
mod tests;
