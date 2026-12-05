use std::sync::atomic::Ordering;

use pulsebeam_queue as mailbox;
use pulsebeam_runtime::sync::oneshot;

use crate::{
    native_quic::{
        bootstrap::Admission,
        output::OutputFrontier,
        owner::{AdmissionStep, Channels, FabricCompletion, Redemption},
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
    pub admission: Admission,
    redeeming: Redemption,
    pub identity: Option<InstallIdentity>,
    activation: mailbox::Sender<AdmissionStep>,
    pub installed: Option<Box<Installed>>,
    pub retiring: bool,
    pub retirement: Option<oneshot::Sender<()>>,
}

impl Link {
    pub(super) fn from_channels(channels: Channels, admission: Admission) -> Self {
        let Channels {
            ready,
            completion,
            binding,
            frontier,
            redeeming,
            activation,
        } = channels;
        Self {
            #[cfg(feature = "sim")]
            resident: None,
            ready,
            completion,
            binding,
            output: frontier,
            admission,
            redeeming,
            identity: None,
            activation,
            installed: None,
            retiring: false,
            retirement: None,
        }
    }

    #[cfg(test)]
    pub(super) fn attached_for_test(identity: InstallIdentity) -> Self {
        use std::num::NonZeroUsize;

        let mut link = Self::from_channels(
            Channels {
                ready: mailbox::bounded(NonZeroUsize::MIN).0,
                completion: mailbox::bounded(NonZeroUsize::MIN).0,
                binding: AssociationBinding::new(
                    std::num::NonZeroU64::MIN,
                    crate::quic_routes::BootstrapId::new(std::num::NonZeroU64::MIN),
                )
                .unwrap(),
                frontier: OutputFrontier::default(),
                redeeming: Redemption::default(),
                activation: mailbox::bounded(NonZeroUsize::MIN).0,
            },
            Admission::fixture(),
        );
        link.identity = Some(identity);
        link
    }

    pub fn wake(&self) {
        let _ = self.ready.try_send(());
    }

    pub fn fence(&self) {
        let _ = self.output.fence();
        self.wake();
    }

    pub fn stop(&mut self) -> Option<pulsebeam_runtime::rt::UdpDrainObserver> {
        self.retiring = true;
        self.binding.withdraw();
        self.ready.close();
        self.completion.close();
        self.output.fence()
    }

    pub fn is_redeeming(&self) -> bool {
        self.redeeming.load(Ordering::Acquire)
    }

    pub fn install(&mut self, mut installed: Installed) -> bool {
        if self.installed.is_some()
            || !installed.handoff.take_wakeup().is_some_and(|wake| {
                self.activation
                    .try_send(AdmissionStep::Activate(wake))
                    .is_ok()
            })
        {
            return false;
        }
        self.installed = Some(Box::new(installed));
        true
    }

    pub fn deliver_fabric(&self, completion: FabricCompletion) -> bool {
        self.completion.try_send(completion).is_ok()
    }
}
