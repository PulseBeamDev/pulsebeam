use std::sync::{
    Arc,
    atomic::{AtomicU8, Ordering},
};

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
    fn drained_bit(self) -> u8 {
        match self {
            Self::Sender => 1 << 2,
            Self::Receiver => 1 << 3,
        }
    }
}

/// Installation state for one exact worker binding. The receiving owner may
/// activate it only after the sending owner installs; a fence is irreversible.
#[derive(Clone, Debug)]
#[allow(
    clippy::disallowed_types,
    reason = "one shared admission state per installed worker relationship"
)]
pub struct MediaAdmission(Arc<AtomicU8>);

impl Default for MediaAdmission {
    fn default() -> Self {
        Self(Arc::new(AtomicU8::new(PREPARED)))
    }
}

impl MediaAdmission {
    pub fn sender_installed(&self) -> bool {
        self.advance(PREPARED, SENDER)
    }

    pub fn receiver_installed(&self) -> bool {
        self.advance(SENDER, ACTIVE)
    }

    fn advance(&self, from: u8, to: u8) -> bool {
        match self
            .0
            .compare_exchange(from, to, Ordering::AcqRel, Ordering::Acquire)
        {
            Ok(_) => true,
            Err(current) => (to..FENCED).contains(&current),
        }
    }

    pub fn has_sender(&self) -> bool {
        matches!(self.0.load(Ordering::Acquire), SENDER | ACTIVE)
    }

    pub fn is_active(&self) -> bool {
        self.0.load(Ordering::Acquire) == ACTIVE
    }

    pub fn is_live(&self) -> bool {
        self.0.load(Ordering::Acquire) < FENCED
    }

    pub fn fence(&self) {
        self.0.fetch_or(FENCED, Ordering::AcqRel);
    }

    pub fn fence_pending(&self) -> bool {
        self.0
            .try_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                (current != ACTIVE).then_some(current | FENCED)
            })
            .is_ok()
    }

    pub fn owner_drained(&self, owner: MediaOwner) -> bool {
        self.0.load(Ordering::Acquire) & owner.drained_bit() != 0
    }

    /// Called by the exact owner after its withdrawal and physical output fence.
    pub fn confirm_owner_drained(&self, owner: MediaOwner) {
        let _ = self
            .0
            .try_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                (current >= FENCED).then_some(current | owner.drained_bit())
            });
    }

    pub fn same_lifetime(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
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
        binding.confirm_owner_drained(MediaOwner::Sender);
        assert!(sender.owner_drained(MediaOwner::Sender));
        assert!(!sender.owner_drained(MediaOwner::Receiver));
        sender.fence();
        assert!(binding.owner_drained(MediaOwner::Sender));
        assert!(!binding.is_live());
        let replacement = MediaAdmission::default();
        assert!(!binding.same_lifetime(&replacement));
        replacement.confirm_owner_drained(MediaOwner::Receiver);
        assert!(!replacement.owner_drained(MediaOwner::Receiver));
        assert!(!replacement.owner_drained(MediaOwner::Sender));
        assert!(replacement.sender_installed());
        assert!(replacement.fence_pending());
        assert!(!replacement.receiver_installed());
    }
}
