use std::num::NonZeroU64;

pub(super) type Generation = NonZeroU64;

#[derive(Clone, Copy)]
pub(super) enum StreamUse {
    Declare,
    ActivateDeclaration,
}

pub(super) fn admits_stream(stream: u16, capacity: Option<u16>, kind: StreamUse) -> bool {
    stream != 0
        && stream != u16::MAX
        && match capacity {
            Some(count) => stream < count,
            None => matches!(kind, StreamUse::Declare),
        }
}

pub(super) fn fits_outbound(payload: usize, peer: usize, buffered: usize) -> bool {
    payload != 0 && payload <= buffered && payload <= peer
}

pub(super) fn fits_inbound(payload: usize, local: usize) -> bool {
    payload != 0 && payload <= local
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
