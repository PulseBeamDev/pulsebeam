use std::num::NonZeroU64;

use pulsebeam_core::identity::NodeId;

use crate::cluster::fabric::provision::Operator;
use crate::control::controller::{ControllerCommand, ControllerSender};
use crate::entity::{ProjectRoomKey, PublicationKey};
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trusted_capability_reports_mailbox_backpressure_and_closure() {
        let (sender, mut receiver) = pulsebeam_queue::bounded(std::num::NonZeroUsize::MIN);
        let control = Control::new(sender, None);
        assert!(control.fabric().is_none());
        let room = ProjectRoomKey {
            project: crate::entity::ProjectId::from_bytes([1; 16]),
            room: crate::entity::RoomId::new("control").unwrap(),
        };
        let publication = crate::entity::fixture_publication(
            crate::entity::ConnectionId::from_bytes([5; 16]),
            crate::entity::TrackKind::Video,
            "video",
        );
        let inspect = || {
            control.submit(ControllerCommand::InspectMediaProtection {
                room,
                publication,
                reply: oneshot::channel().0,
            })
        };
        assert_eq!(inspect(), Ok(()));
        assert_eq!(inspect(), Err(LinkError::Capacity));
        assert!(
            matches!(receiver.try_recv(),Ok(ControllerCommand::InspectMediaProtection{room:actual,publication:track,..}) if room==actual && publication==track)
        );
        drop(receiver);
        assert_eq!(inspect(), Err(LinkError::Closed));
    }
}
