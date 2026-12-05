use std::sync::atomic::Ordering;

use pulsebeam_queue as mailbox;

use crate::{
    native_quic::{
        output::OutputFrontier,
        owner::{Channels, FabricCompletion, Redemption},
    },
    quic_routes::AssociationBinding,
};

use super::{InstallIdentity, Installed};

pub(super) struct Link {
    #[cfg(feature = "sim")]
    pub resident: Option<usize>,
    ready: mailbox::Sender<()>,
    completion: mailbox::Sender<FabricCompletion>,
    pub binding: AssociationBinding,
    pub output: OutputFrontier,
    pub pre_admission: bool,
    redeeming: Redemption,
    pub identity: Option<InstallIdentity>,
    activation: mailbox::Sender<()>,
    pub installed: Option<Box<Installed>>,
    pub retiring: bool,
}

impl Link {
    pub(super) fn from_channels(channels: Channels) -> Self {
        let Channels {
            ready,
            completion,
            binding,
            frontier,
            redeeming,
            activation,
        } = channels;
        Self::new(ready, completion, binding, frontier, redeeming, activation)
    }

    fn new(
        ready: mailbox::Sender<()>,
        completion: mailbox::Sender<FabricCompletion>,
        binding: AssociationBinding,
        output: OutputFrontier,
        redeeming: Redemption,
        activation: mailbox::Sender<()>,
    ) -> Self {
        Self {
            #[cfg(feature = "sim")]
            resident: None,
            ready,
            completion,
            binding,
            output,
            pre_admission: true,
            redeeming,
            identity: None,
            activation,
            installed: None,
            retiring: false,
        }
    }

    #[cfg(test)]
    pub(super) fn attached_for_test(identity: InstallIdentity) -> Self {
        use std::num::NonZeroUsize;

        let mut link = Self::new(
            mailbox::bounded(NonZeroUsize::MIN).0,
            mailbox::bounded(NonZeroUsize::MIN).0,
            AssociationBinding::new(
                std::num::NonZeroU64::MIN,
                crate::quic_routes::BootstrapId::new(std::num::NonZeroU64::MIN),
            )
            .unwrap(),
            OutputFrontier::default(),
            Redemption::default(),
            mailbox::bounded(NonZeroUsize::MIN).0,
        );
        link.identity = Some(identity);
        link.pre_admission = false;
        link
    }

    pub fn wake(&self) {
        let _ = self.ready.try_send(());
    }

    pub fn fence(&self) {
        let _ = self.output.fence();
        self.wake();
    }

    pub fn is_redeeming(&self) -> bool {
        self.redeeming.load(Ordering::Acquire)
    }

    pub fn install(&mut self, installed: Installed) -> bool {
        if self.installed.is_some() || self.activation.try_send(()).is_err() {
            return false;
        }
        self.installed = Some(Box::new(installed));
        true
    }

    pub fn deliver_fabric(&self, completion: FabricCompletion) -> bool {
        self.completion.try_send(completion).is_ok()
    }
}
