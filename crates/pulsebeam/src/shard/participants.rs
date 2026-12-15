use super::endpoint::{Host, Port};
use std::collections::HashMap;

use pulsebeam_runtime::{rt::EndpointWake, sync::oneshot};

use super::{events::PipelineSinkRef, worker::ShardEvent};
use crate::route::fabric::subscriber::Subscriber;

use crate::{
    entity::{ConnectionId, EndpointKey},
    id::ShardId,
    participant::{Connection, ConnectionConfig},
    route::NodeTransportAddress,
};

pub(super) enum EndpointChange {
    Effect(
        crate::participant::ParticipantEffect,
        crate::keys::PublicationLifetime,
    ),
    Install {
        source: crate::fabric::Source,
        input: crate::participant::DirectInput,
        grant: Subscriber,
    },
    Fence(WriterFence),
}

pub(super) enum WriterFence {
    Revoke(Subscriber, Option<oneshot::Sender<()>>),
    Receiver(u64, oneshot::Sender<()>),
}

impl WriterFence {
    pub(super) fn finish(self) {
        if let Self::Revoke(_, Some(tx)) | Self::Receiver(_, tx) = self {
            let _ = tx.send(());
        }
    }

    pub(super) fn apply(self, writes: &mut crate::participant::transport::Writes) {
        match self {
            Self::Revoke(grant, drained) => {
                let exact = |frame: &crate::participant::batcher::TcpFrame| {
                    frame
                        .grant
                        .as_ref()
                        .is_some_and(|current| current.same_grant(&grant))
                };
                if let Some(tx) = drained {
                    writes.fence_frame(|_, frame| exact(frame), tx);
                } else {
                    writes.withdraw_frame(|frame| exact(frame));
                }
            }
            Self::Receiver(reference, drained) => {
                writes.fence_frame(
                    |_, frame| {
                        frame.grant.as_ref().is_some_and(|grant| {
                            !grant.is_live() && grant.target().receiver == Some(reference)
                        })
                    },
                    drained,
                );
            }
        }
    }
}

impl EndpointChange {
    pub(super) fn apply(
        self,
        owner: &mut Connection,
        events: &mut std::collections::VecDeque<ShardEvent>,
    ) {
        match self {
            Self::Effect(effect, track) => {
                let mut sink = PipelineSinkRef::new(events, owner);
                owner.apply(&mut sink, effect, track);
            }
            Self::Install {
                source,
                input,
                grant,
            } => {
                let publication = grant.publication();
                if !owner.install_direct_rtp(&source, input, grant) {
                    tracing::debug!(connection = %owner.connection_id, %publication, "direct RTP binding not ready");
                }
            }
            Self::Fence(fence) => {
                if let WriterFence::Revoke(grant, _) = &fence {
                    owner.retire_closed_direct_rtp(grant);
                }
                fence.apply(owner.writes());
            }
        }
    }
}

type Drain = pulsebeam_runtime::rt::Retirement<
    crate::participant::batcher::TcpFrame,
    crate::ice_tcp::TcpFlowId,
    Option<EndpointKey>,
>;

pub(super) enum Closing {
    Stopping {
        endpoint: Option<Box<EndpointKey>>,
        returned: oneshot::Receiver<crate::participant::transport::Writes>,
        writers: Vec<WriterFence>,
        waiters: Vec<oneshot::Sender<()>>,
    },
    Draining(Box<Drain>),
}

impl Closing {
    pub(super) fn endpoint(&self) -> Option<EndpointKey> {
        match self {
            Self::Stopping { endpoint, .. } => endpoint.as_deref().copied(),
            Self::Draining(drain) => *drain.outcome(),
        }
    }

    pub(super) fn fence_writer(&mut self, fence: WriterFence) {
        match self {
            Self::Stopping { writers, .. } => writers.push(fence),
            Self::Draining(drain) => fence.apply(drain.writes()),
        }
    }

    pub(super) fn fence(&mut self, ack: oneshot::Sender<()>) {
        match self {
            Self::Stopping { waiters, .. } => waiters.push(ack),
            Self::Draining(drain) => drain.fence(ack),
        }
    }

    pub(super) fn poll(&mut self, cx: &mut std::task::Context<'_>) -> bool {
        if let Self::Stopping {
            endpoint,
            returned,
            writers,
            waiters,
        } = self
        {
            let std::task::Poll::Ready(result) = std::pin::Pin::new(returned).poll(cx) else {
                return false;
            };
            let mut drain = result
                .unwrap_or_else(|_| {
                    pulsebeam_runtime::fatal!("endpoint lost its outstanding writes")
                })
                .retire(endpoint.as_deref().copied());
            for fence in writers.drain(..) {
                fence.apply(drain.writes());
            }
            for ack in waiters.drain(..) {
                drain.fence(ack);
            }
            *self = Self::Draining(Box::new(drain));
        }
        let Self::Draining(drain) = self else {
            return false;
        };
        drain.poll(cx, |_, _| {})
    }
}

struct ParticipantMeta {
    endpoint: Option<Box<EndpointKey>>,
    ingress: NodeTransportAddress,
    owner: Owner,
}

enum Owner {
    Launched(Port),
    #[cfg(test)]
    Captured(Box<Connection>, EndpointWake),
}

pub(crate) struct ParticipantRegistry {
    shard_id: ShardId,
    participants: HashMap<ConnectionId, ParticipantMeta>,
    by_endpoint: HashMap<EndpointKey, ConnectionId>,
    pub(super) host: Option<Host>,
    pub(super) clock: Option<crate::clock::reference::ClockFeed>,
    pub(super) fabric: Option<crate::fabric::Control>,
}

impl ParticipantRegistry {
    pub fn len(&self) -> usize {
        self.participants.len()
    }

    pub fn new(shard_id: ShardId) -> Self {
        Self {
            shard_id,
            participants: HashMap::new(),
            by_endpoint: HashMap::new(),
            host: None,
            clock: None,
            fabric: None,
        }
    }

    pub fn insert(
        &mut self,
        cfg: ConnectionConfig,
        ingress: NodeTransportAddress,
    ) -> Option<crate::participant::transport::Ingress> {
        debug_assert_eq!(ingress.shard(), self.shard_id);
        let endpoint = cfg.scope.endpoint(cfg.participant_id);
        let connection_id = cfg.connection_id;
        if endpoint.is_some_and(|key| self.resolve_endpoint(key).is_some())
            || self.contains(connection_id)
        {
            return None;
        }
        let (wakes, wake) = EndpointWake::pair();
        let (mut connection, input) = Connection::new(cfg, wake);
        connection.fabric.clone_from(&self.fabric);
        connection.media_clock = self
            .clock
            .clone()
            .map(crate::clock::reference::MediaClock::new);
        let owner = match &self.host {
            Some(host) => {
                Owner::Launched(host.launch(self.shard_id, Box::new(connection), wakes)?)
            }
            #[cfg(test)]
            None => Owner::Captured(Box::new(connection), wakes),
            #[cfg(not(test))]
            None => return None,
        };
        self.participants.insert(
            connection_id,
            ParticipantMeta {
                endpoint: endpoint.map(Box::new),
                ingress,
                owner,
            },
        );
        if let Some(endpoint) = endpoint {
            self.by_endpoint.insert(endpoint, connection_id);
        }
        tracing::info!(%connection_id, "participant added to shard");
        Some(input)
    }

    pub(super) fn change(
        &mut self,
        connection: ConnectionId,
        change: EndpointChange,
        #[cfg(test)] events: &mut std::collections::VecDeque<ShardEvent>,
    ) -> bool {
        let Some(meta) = self.participants.get_mut(&connection) else {
            return false;
        };
        match &mut meta.owner {
            Owner::Launched(port) => port.offer(change),
            #[cfg(test)]
            Owner::Captured(owner, _) => change.apply(owner, events),
        }
        true
    }

    #[cfg(test)]
    pub(super) fn wake_for(&mut self, connection: ConnectionId) -> &mut EndpointWake {
        let Owner::Captured(_, wake) = &mut self.participants.get_mut(&connection).unwrap().owner
        else {
            panic!("expected an endpoint controlled by the fixture")
        };
        wake
    }

    pub(super) fn remove(
        &mut self,
        connection: ConnectionId,
        address: NodeTransportAddress,
    ) -> Option<Closing> {
        let entry = match self.participants.entry(connection) {
            std::collections::hash_map::Entry::Occupied(entry)
                if entry.get().ingress == address =>
            {
                entry
            }
            _ => return None,
        };
        let meta = entry.remove();
        let endpoint = meta.endpoint;
        if let Some(key) = endpoint.as_deref() {
            self.by_endpoint.remove(key);
        }
        let returned = match meta.owner {
            Owner::Launched(port) => port.returned,
            #[cfg(test)]
            Owner::Captured(mut connection, _) => {
                let (tx, rx) = oneshot::channel();
                let _ = tx.send(std::mem::take(connection.writes()));
                rx
            }
        };
        Some(Closing::Stopping {
            endpoint,
            returned,
            writers: Vec::new(),
            waiters: Vec::new(),
        })
    }

    pub fn resolve_endpoint(&self, endpoint: EndpointKey) -> Option<ConnectionId> {
        self.by_endpoint.get(&endpoint).copied()
    }
    pub fn contains(&self, connection: ConnectionId) -> bool {
        self.participants.contains_key(&connection)
    }

    #[cfg(test)]
    pub fn resolve_mut(&mut self, connection: ConnectionId) -> Option<&mut Connection> {
        match &mut self.participants.get_mut(&connection)?.owner {
            Owner::Captured(connection, _) => Some(connection),
            Owner::Launched(_) => None,
        }
    }
}

#[cfg(test)]
mod tests {
    // Convenience only: a test is not a shard, so nothing here is
    // cross-core. See crates/pulsebeam/docs/thread-per-core.md.
    use super::*;

    #[test]
    fn unjoined_transports_do_not_claim_or_replace_an_endpoint() {
        use crate::control::{NegotiatedResources, controller::SignalingProtocol};
        use crate::entity::{ConnectionScope, ProjectRoomKey, RoomId};
        use crate::route::TransportRoute;

        let shard = ShardId::new(0);
        let room = ProjectRoomKey::fixture(RoomId::new("stage").unwrap());
        let participant = crate::entity::fixture_participant_id();
        let mut registry = ParticipantRegistry::new(shard);
        let mut install = |scope, index| {
            let connection_id = ConnectionId::new();
            let transport = NodeTransportAddress::new(TransportRoute::new(shard, index), 1);
            registry
                .insert(
                    ConnectionConfig {
                        scope,
                        participant_id: participant,
                        connection_id,
                        profile: SignalingProtocol::State,
                        authorization_expiry: None,
                        rtc: crate::control::application_only_test_connection().into(),
                        resources: NegotiatedResources::empty_for_test(),
                    },
                    transport,
                )
                .unwrap();
            (connection_id, transport)
        };
        let roomless = ConnectionScope {
            project: room.project,
            room: None,
        };
        let (first, first_transport) = install(roomless, 1);
        let (joined, _) = install(room.into(), 2);
        let (second, second_transport) = install(roomless, 3);
        let endpoint = EndpointKey { room, participant };
        assert_eq!(registry.len(), 3);
        assert_eq!(registry.resolve_endpoint(endpoint), Some(joined));
        assert!(registry.remove(first, second_transport).is_none());
        assert!(registry.remove(first, first_transport).is_some());
        assert!(!registry.contains(first));
        assert!(registry.contains(second));
        assert_eq!(registry.resolve_endpoint(endpoint), Some(joined));
    }
}
