use std::num::NonZeroU64;

use super::DtlsRole;

pub(super) type Generation = NonZeroU64;

#[derive(Clone, Copy)]
pub(super) enum StreamUse {
    Declare,
    ActivateDeclaration,
    LocalDcep,
    PeerDcep,
}

pub(super) fn admits_stream(
    stream: u16,
    capacity: Option<u16>,
    role: DtlsRole,
    kind: StreamUse,
) -> bool {
    if stream == u16::MAX || capacity.is_some_and(|count| stream >= count) {
        return false;
    }
    let local = stream % 2 == local_parity(role);
    match kind {
        StreamUse::Declare => true,
        StreamUse::ActivateDeclaration => capacity.is_some(),
        StreamUse::LocalDcep => capacity.is_some() && local,
        StreamUse::PeerDcep => capacity.is_some() && !local,
    }
}

pub(super) fn local_parity(role: DtlsRole) -> u16 {
    u16::from(role == DtlsRole::Passive)
}

pub(super) fn fits_config(label: usize, protocol: usize, negotiated: bool, peer: usize) -> bool {
    let field_max = usize::from(u16::MAX);
    label <= field_max
        && protocol <= field_max
        && (negotiated || super::DCEP_OPEN_HEADER_BYTES + label + protocol <= peer)
}

pub(super) fn fits_outbound(payload: usize, peer: usize, buffered: usize) -> bool {
    payload <= buffered && payload.max(1) <= peer
}

pub(super) fn fits_inbound(payload: usize, local: usize) -> bool {
    payload <= local
}

pub(super) fn reset_confirmed(incoming: bool, outgoing: bool, failed: bool) -> bool {
    incoming && outgoing && !failed
}

pub(super) fn native_drained(connecting: bool, event: bool, message: bool) -> bool {
    !connecting && !event && !message
}

#[derive(Clone, Copy)]
pub(super) enum Delivery {
    OpenChannel,
    Terminal,
}

impl Delivery {
    pub(super) fn allows(
        self,
        queued: Option<Generation>,
        current: Option<Generation>,
        open: bool,
    ) -> bool {
        match self {
            Self::OpenChannel => open && current.is_some() && current == queued,
            Self::Terminal => current.is_none() || current == queued,
        }
    }
}

pub(super) fn required_event_slots(queued: usize, reserved: usize, extra: usize) -> Option<usize> {
    queued.checked_add(reserved)?.checked_add(extra)
}
