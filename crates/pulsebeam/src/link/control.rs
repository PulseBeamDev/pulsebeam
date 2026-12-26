use crate::cluster::fabric::provision::Operator;
use crate::control::controller::{ControllerCommand, ControllerSender};
use pulsebeam_link::LinkError;
use pulsebeam_runtime::sync::oneshot;

/// A trusted embedding capability for regional media, not tenant signaling.
/// It cannot create participants, authorize sources, or discover peer identities.
#[derive(Clone)]
pub struct Control {
    sender: ControllerSender,
    fabric: Option<Operator>,
}

impl Control {
    pub(crate) fn new(sender: ControllerSender, fabric: Option<Operator>) -> Self {
        Self { sender, fabric }
    }

    /// Boot-scoped administrative access, separate from tenant signaling.
    pub fn fabric(&self) -> Option<&Operator> {
        self.fabric.as_ref()
    }

    fn submit(&self, command: ControllerCommand) -> Result<(), LinkError> {
        self.sender.try_send(command).map_err(|error| match error {
            pulsebeam_queue::TrySendError::Full(_) => LinkError::Capacity,
            pulsebeam_queue::TrySendError::Closed(_) => LinkError::Closed,
        })
    }

    /// Whether every pinned ownership peer has a current, unblocked claim
    /// view. This is a readiness observation, not permission to admit a client.
    pub async fn ownership_ready(&self) -> Result<bool, LinkError> {
        let (reply, result) = oneshot::channel();
        self.submit(ControllerCommand::InspectOwnership { reply })?;
        result.await.map_err(|_| LinkError::Closed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trusted_capability_reports_mailbox_backpressure_and_closure() {
        let (sender, mut receiver) = pulsebeam_queue::bounded(std::num::NonZeroUsize::MIN);
        let control = Control::new(sender, None);
        assert!(control.fabric().is_none());
        let inspect = || {
            control.submit(ControllerCommand::InspectOwnership {
                reply: oneshot::channel().0,
            })
        };
        assert_eq!(inspect(), Ok(()));
        assert_eq!(inspect(), Err(LinkError::Capacity));
        assert!(matches!(
            receiver.try_recv(),
            Ok(ControllerCommand::InspectOwnership { .. })
        ));
        drop(receiver);
        assert_eq!(inspect(), Err(LinkError::Closed));
    }
}
