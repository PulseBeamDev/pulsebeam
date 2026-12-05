use std::num::NonZeroU64;

use pulsebeam_core::identity::NodeId;
use pulsebeam_link::LinkError;
use pulsebeam_runtime::sync::oneshot;

use crate::control::controller::{ControllerCommand, ControllerSender};
use crate::entity::{ProjectRoomKey, PublicationKey};

/// A trusted local capability for inspecting and draining provisioned media paths.
#[derive(Clone)]
pub struct Control {
    sender: ControllerSender,
}

impl Control {
    pub(crate) fn new(sender: ControllerSender) -> Self {
        Self { sender }
    }

    fn submit(&self, command: ControllerCommand) -> Result<(), LinkError> {
        self.sender.try_send(command).map_err(|error| match error {
            pulsebeam_queue::TrySendError::Full(_) => LinkError::Capacity,
            pulsebeam_queue::TrySendError::Closed(_) => LinkError::Closed,
        })
    }

    /// Whether this exact publication currently qualifies for regional warm
    /// base protection at this node. False means not admitted for protection.
    /// This snapshot does not authorize a new subscription or switch paths.
    pub async fn media_protection(
        &self,
        room: ProjectRoomKey,
        publication: PublicationKey,
    ) -> Result<bool, LinkError> {
        let (reply, result) = oneshot::channel();
        self.submit(ControllerCommand::InspectMediaProtection {
            room,
            publication,
            reply,
        })?;
        result.await.map_err(|_| LinkError::Closed)
    }

    /// Retires this publication's primary receive through the exact relay
    /// incarnation only if an independent protected base leg is already warm.
    /// False leaves the receives unchanged. This is local to this receiver
    /// and the current source window, not clearance to stop a cluster node.
    pub async fn drain_media_relay(
        &self,
        room: ProjectRoomKey,
        publication: PublicationKey,
        relay: (NodeId, NonZeroU64),
    ) -> Result<bool, LinkError> {
        let (reply, result) = oneshot::channel();
        self.submit(ControllerCommand::DrainMediaRelay {
            room,
            publication,
            relay,
            reply,
        })?;
        result.await.map_err(|_| LinkError::Closed)
    }
}
