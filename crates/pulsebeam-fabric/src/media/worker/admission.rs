#[allow(
    clippy::disallowed_types,
    reason = "one atomic state per worker binding, shared only by the route owners"
)]
use std::sync::{
    Arc,
    atomic::{AtomicU8, Ordering},
};

use crate::distribution::Id;

const PREPARED: u8 = 0;
const SENDER: u8 = 1;
const ACTIVE: u8 = 2;
const FENCED: u8 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaOwner {
    Sender,
    Receiver,
}

impl MediaOwner {
    fn other(self) -> Self {
        match self {
            Self::Sender => Self::Receiver,
            Self::Receiver => Self::Sender,
        }
    }

    fn drained_bit(self) -> u8 {
        match self {
            Self::Sender => 1 << 2,
            Self::Receiver => 1 << 3,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct MediaBindingId(Id);

/// Installation state for one exact worker binding. The receiving owner may
/// activate it only after the sending owner installs; a fence is irreversible.
#[derive(Clone, Debug)]
#[allow(
    clippy::disallowed_types,
    reason = "one shared admission state per installed worker relationship"
)]
pub struct MediaAdmission {
    id: MediaBindingId,
    state: Arc<AtomicU8>,
}

impl Default for MediaAdmission {
    #[allow(
        clippy::disallowed_types,
        reason = "allocate the single shared binding state"
    )]
    fn default() -> Self {
        Self {
            id: MediaBindingId(Id::allocate()),
            state: Arc::new(AtomicU8::new(PREPARED)),
        }
    }
}

impl MediaAdmission {
    pub fn id(&self) -> MediaBindingId {
        self.id
    }

    pub fn sender_installed(&self) -> bool {
        self.advance(PREPARED, SENDER)
    }

    pub fn receiver_installed(&self) -> bool {
        self.advance(SENDER, ACTIVE)
    }

    fn advance(&self, from: u8, to: u8) -> bool {
        match self
            .state
            .compare_exchange(from, to, Ordering::AcqRel, Ordering::Acquire)
        {
            Ok(_) => true,
            Err(current) => (to..FENCED).contains(&current),
        }
    }

    pub fn has_sender(&self) -> bool {
        matches!(self.state.load(Ordering::Acquire), SENDER | ACTIVE)
    }

    pub fn is_active(&self) -> bool {
        self.state.load(Ordering::Acquire) == ACTIVE
    }

    pub fn is_live(&self) -> bool {
        self.state.load(Ordering::Acquire) < FENCED
    }

    pub fn fence(&self) {
        self.state.fetch_or(FENCED, Ordering::AcqRel);
    }

    pub fn fence_pending(&self) -> bool {
        self.state
            .try_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                (current != ACTIVE).then_some(current | FENCED)
            })
            .is_ok()
    }

    pub fn owner_drained(&self, owner: MediaOwner) -> bool {
        self.state.load(Ordering::Acquire) & owner.drained_bit() != 0
    }

    pub fn is_drained(&self) -> bool {
        let needed = MediaOwner::Sender.drained_bit() | MediaOwner::Receiver.drained_bit();
        self.state.load(Ordering::Acquire) & needed == needed
    }

    /// Returns true only to the last owner to confirm physical drain.
    pub fn confirm_owner_drained(&self, owner: MediaOwner) -> bool {
        let bit = owner.drained_bit();
        self.state
            .try_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                (current >= FENCED && current & bit == 0).then_some(current | bit)
            })
            .is_ok_and(|previous| previous & owner.other().drained_bit() != 0)
    }

    pub fn same_lifetime(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requires_both_owners_and_a_fence_cannot_be_undone() {
        let binding = MediaAdmission::default();
        let sender = binding.clone();
        assert!(!binding.receiver_installed());
        assert!(sender.sender_installed());
        assert!(!sender.is_active());
        assert!(binding.receiver_installed());
        assert!(sender.is_active());
        assert!(sender.sender_installed());
        assert!(!sender.fence_pending());
        binding.fence();
        assert!(!sender.sender_installed());
        assert!(!binding.receiver_installed());
        assert!(!sender.is_active());
        assert!(!binding.confirm_owner_drained(MediaOwner::Sender));
        assert!(sender.owner_drained(MediaOwner::Sender));
        assert!(!binding.is_drained());
        assert!(binding.confirm_owner_drained(MediaOwner::Receiver));
        assert!(sender.is_drained());
        assert!(!sender.confirm_owner_drained(MediaOwner::Receiver));
        sender.fence();
        assert!(binding.is_drained());
        assert!(!binding.is_live());
        let replacement = MediaAdmission::default();
        assert!(!binding.same_lifetime(&replacement));
        assert!(!replacement.confirm_owner_drained(MediaOwner::Receiver));
        assert!(!replacement.owner_drained(MediaOwner::Receiver));
        assert!(!replacement.owner_drained(MediaOwner::Sender));
        assert!(replacement.sender_installed());
        assert!(replacement.fence_pending());
        assert!(!replacement.receiver_installed());
    }
}
