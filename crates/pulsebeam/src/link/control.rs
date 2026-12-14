use std::num::NonZeroU64;

use pulsebeam_core::identity::NodeId;

use crate::control::controller::{ControllerCommand, ControllerSender};
use crate::entity::{ProjectRoomKey, PublicationKey};
use crate::id::ShardId;
use crate::route::NodeRouteAddress;
use pulsebeam_link::{BindError, BindingId, LinkError, NetworkId, NodeRouteKey, PeerConfig};
use pulsebeam_runtime::sync::oneshot;

use super::{BindReceive, BindReverse, OpenPeer, ReceiveRoute, UnbindSend};

/// A trusted embedding capability for Link provisioning, not tenant signaling.
/// It cannot create participants, authorize sources, or discover peer identities.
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

    fn submit_binding(&self, command: ControllerCommand) -> Result<(), BindError> {
        self.submit(command).map_err(|error| match error {
            LinkError::Capacity => BindError::Capacity,
            _ => BindError::Closed,
        })
    }

    /// Reads the socket owner's active and bounded recently closed observations.
    pub async fn health(&self) -> Result<super::HostHealth, LinkError> {
        let (reply, result) = oneshot::channel();
        self.submit(ControllerCommand::InspectLinks(reply))?;
        result.await.map_err(|_| LinkError::Closed)?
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

    /// Admits a pinned datagram peer. Security readiness is asynchronous.
    pub async fn open_peer(&self, peer: impl Into<PeerConfig>) -> Result<NetworkId, LinkError> {
        let peer = peer.into();
        let (reply, result) = oneshot::channel();
        self.submit(ControllerCommand::OpenLink(OpenPeer { peer, reply }))?;
        result.await.map_err(|_| LinkError::Closed)?
    }

    /// Lists acknowledged existing forward/reverse routes for a current publication.
    /// This neither creates a runtime nor guarantees the snapshot remains current.
    pub async fn destinations(
        &self,
        room: ProjectRoomKey,
        track: PublicationKey,
    ) -> Result<Vec<super::ReceiveDestination>, BindError> {
        let (reply, result) = oneshot::channel();
        self.submit_binding(ControllerCommand::LinkDestinations(super::Destinations {
            room,
            track,
            reply,
        }))?;
        result.await.map_err(|_| BindError::Closed)?
    }

    /// Binds acknowledged reverse routes on a reverse-control peer.
    pub async fn bind_receive(
        &self,
        peer: NetworkId,
        destinations: Vec<NodeRouteAddress>,
    ) -> Result<ReceiveRoute, BindError> {
        let (reply, result) = oneshot::channel();
        self.submit_binding(ControllerCommand::BindLinkReceive(BindReceive {
            peer,
            destinations,
            reply,
        }))?;
        result.await.map_err(|_| BindError::Closed)?
    }

    pub async fn bind_reverse(
        &self,
        room: ProjectRoomKey,
        track: PublicationKey,
        shard: ShardId,
        peer: NetworkId,
        address: NodeRouteKey,
    ) -> Result<BindingId, BindError> {
        let (reply, result) = oneshot::channel();
        self.submit_binding(ControllerCommand::BindLinkReverse(BindReverse {
            room,
            track,
            shard,
            peer,
            address,
            reply,
        }))?;
        result.await.map_err(|_| BindError::Closed)?
    }

    /// Queues peer closure. Success means mailbox admission, not completed retirement.
    pub fn request_close_peer(&self, peer: NetworkId) -> Result<(), LinkError> {
        self.submit(ControllerCommand::CloseLink(peer))
    }

    /// Queues receive-binding cancellation, without waiting for controller execution.
    pub fn request_unbind_receive(&self, binding: BindingId) -> Result<(), BindError> {
        self.submit_binding(ControllerCommand::UnbindLinkReceive(binding))
    }

    /// Queues plan removal. The binding remains live until the shard cutoff acknowledgment.
    pub fn request_unbind_send(&self, binding: BindingId) -> Result<(), BindError> {
        self.submit_binding(ControllerCommand::UnbindLinkSend(UnbindSend(binding)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trusted_capability_reports_mailbox_backpressure_and_closure() {
        let (sender, mut receiver) = pulsebeam_queue::bounded(std::num::NonZeroUsize::MIN);
        let control = Control::new(sender);
        let room = ProjectRoomKey {
            project: crate::entity::ProjectId::from_bytes([1; 16]),
            room: crate::entity::RoomId::new("control").unwrap(),
        };
        let publication = crate::entity::ConnectionId::from_bytes([5; 16])
            .fixture_publication(crate::entity::TrackKind::Video, "video");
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
