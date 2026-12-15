use super::endpoint::{Host, Port};
#[cfg(test)]
use pulsebeam_runtime::rt::EndpointSchedule;
use std::collections::HashMap;

use pulsebeam_runtime::{rt::EndpointWakes, sync::oneshot};

use super::{events::PipelineSinkRef, worker::ShardEvent};
use crate::route::fabric::subscriber::Subscriber;
use slotmap::SlotMap;

use crate::{
    entity::{ConnectionId, EndpointKey},
    id::ShardId,
    participant::{Connection, ConnectionConfig},
    route::NodeTransportAddress,
};

pub(crate) use crate::keys::ParticipantHandle;

pub(super) enum EndpointChange {
    Effect(
        crate::participant::ParticipantEffect,
        Option<crate::keys::TrackHandle>,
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
    connection_id: ConnectionId,
    endpoint: Option<Box<EndpointKey>>,
    ingress: NodeTransportAddress,
    owner: Owner,
}

enum Owner {
    Launched(Port),
    #[cfg(test)]
    Captured(Box<Connection>),
}

/// Carrier-independent identities for live shard owners.
#[derive(Default)]
struct ParticipantIndex {
    by_endpoint: HashMap<EndpointKey, ParticipantHandle>,
    by_connection: HashMap<ConnectionId, ParticipantHandle>,
}

impl ParticipantIndex {
    fn install(
        &mut self,
        connection: ConnectionId,
        endpoint: Option<EndpointKey>,
        handle: ParticipantHandle,
    ) {
        if let Some(endpoint) = endpoint {
            self.by_endpoint.insert(endpoint, handle);
        }
        let prior = self.by_connection.insert(connection, handle);
        debug_assert!(prior.is_none(), "a connection must be materialized once");
    }

    fn remove(
        &mut self,
        connection: ConnectionId,
        endpoint: Option<EndpointKey>,
        handle: ParticipantHandle,
    ) {
        if let Some(endpoint) = endpoint
            && self.resolve_endpoint(endpoint) == Some(handle)
        {
            self.by_endpoint.remove(&endpoint);
        }
        if self.resolve_connection(connection) == Some(handle) {
            self.by_connection.remove(&connection);
        }
    }

    fn resolve_endpoint(&self, endpoint: EndpointKey) -> Option<ParticipantHandle> {
        self.by_endpoint.get(&endpoint).copied()
    }

    fn resolve_connection(&self, connection_id: ConnectionId) -> Option<ParticipantHandle> {
        self.by_connection.get(&connection_id).copied()
    }
}

pub(crate) struct ParticipantRegistry {
    shard_id: ShardId,
    participants: SlotMap<ParticipantHandle, ParticipantMeta>,
    index: ParticipantIndex,
    pub(super) host: Option<Host>,
    #[cfg(test)]
    pub(super) schedule: EndpointSchedule<ParticipantHandle>,
    #[cfg(test)]
    wakes: EndpointWakes<ParticipantHandle>,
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
            participants: SlotMap::with_key(),
            index: ParticipantIndex::default(),
            host: None,
            #[cfg(test)]
            schedule: EndpointSchedule::default(),
            clock: None,
            fabric: None,
            #[cfg(test)]
            wakes: EndpointWakes::new(
                const { std::num::NonZeroUsize::new(super::worker::SHARD_EVENT_CAPACITY).unwrap() },
            ),
        }
    }

    pub fn insert(
        &mut self,
        cfg: ConnectionConfig,
        ingress: NodeTransportAddress,
    ) -> Option<(ParticipantHandle, crate::participant::transport::Ingress)> {
        debug_assert_eq!(ingress.shard(), self.shard_id);
        let endpoint = cfg.scope.endpoint(cfg.participant_id);
        let connection_id = cfg.connection_id;
        debug_assert!(
            endpoint
                .and_then(|endpoint| self.resolve_endpoint(endpoint))
                .is_none()
        );
        let mut input = None;
        let handle = self
            .participants
            .try_insert_with_key(|_key| {
                let wakes = EndpointWakes::new(std::num::NonZeroUsize::MIN);
                let wake = match &self.host {
                    Some(_) => wakes.register(()),
                    #[cfg(test)]
                    None => self.wakes.register(_key),
                    #[cfg(not(test))]
                    None => None,
                }
                .ok_or(())?;
                let (mut connection, port) = Connection::new(cfg, wake);
                connection.fabric.clone_from(&self.fabric);
                connection.media_clock = self
                    .clock
                    .clone()
                    .map(crate::clock::reference::MediaClock::new);
                input = Some(port);
                let owner = match &self.host {
                    Some(host) => Owner::Launched(
                        host.launch(self.shard_id, Box::new(connection), wakes)
                            .ok_or(())?,
                    ),
                    #[cfg(test)]
                    None => Owner::Captured(Box::new(connection)),
                    #[cfg(not(test))]
                    None => return Err(()),
                };
                Ok::<_, ()>(ParticipantMeta {
                    connection_id,
                    endpoint: endpoint.map(Box::new),
                    ingress,
                    owner,
                })
            })
            .ok()?;
        self.index.install(connection_id, endpoint, handle);
        tracing::info!(%connection_id, "participant added to shard");
        Some((handle, input?))
    }

    pub(super) fn change(
        &mut self,
        handle: ParticipantHandle,
        change: EndpointChange,
        #[cfg(test)] events: &mut std::collections::VecDeque<ShardEvent>,
    ) {
        let Some(meta) = self.participants.get_mut(handle) else {
            return;
        };
        match &mut meta.owner {
            Owner::Launched(port) => port.offer(change),
            #[cfg(test)]
            Owner::Captured(owner) => {
                change.apply(owner, events);
                self.wake_rtc(handle);
            }
        }
    }

    #[cfg(test)]
    pub(super) fn wake_rtc(&mut self, handle: ParticipantHandle) {
        if self.participants.contains_key(handle) {
            self.schedule.wake(handle);
        }
    }

    #[cfg(test)]
    pub(super) async fn wait_ready(&mut self) {
        if let Some(key) = self.wakes.next().await {
            self.wake_rtc(key);
        }
    }

    #[cfg(test)]
    pub(super) fn begin(&mut self, now: pulsebeam_runtime::time::Instant, budget: usize) -> usize {
        for _ in 0..budget {
            let Some(key) = self.wakes.try_next() else {
                break;
            };
            self.wake_rtc(key);
        }
        self.schedule.begin(now, budget)
    }

    pub(super) fn remove(
        &mut self,
        connection: ConnectionId,
        address: NodeTransportAddress,
    ) -> Option<Closing> {
        let handle = self.resolve_connection(connection)?;
        let owner = self.participants.get(handle)?;
        if owner.ingress != address {
            return None;
        }
        self.remove_handle(handle)
    }

    fn remove_handle(&mut self, handle: ParticipantHandle) -> Option<Closing> {
        let meta = self.participants.remove(handle)?;
        #[cfg(test)]
        self.schedule.retire(handle);
        let endpoint = meta.endpoint;
        self.index
            .remove(meta.connection_id, endpoint.as_deref().copied(), handle);
        let returned = match meta.owner {
            Owner::Launched(port) => port.returned,
            #[cfg(test)]
            Owner::Captured(mut connection) => {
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

    pub fn resolve_endpoint(&self, endpoint: EndpointKey) -> Option<ParticipantHandle> {
        self.index.resolve_endpoint(endpoint)
    }

    pub fn resolve_connection(&self, connection_id: ConnectionId) -> Option<ParticipantHandle> {
        self.index.resolve_connection(connection_id)
    }

    #[cfg(test)]
    pub fn resolve_mut(&mut self, key: ParticipantHandle) -> Option<&mut Connection> {
        match &mut self.participants.get_mut(key)?.owner {
            Owner::Captured(connection) => Some(connection),
            Owner::Launched(_) => None,
        }
    }

    pub fn ingress_for(&self, handle: ParticipantHandle) -> Option<NodeTransportAddress> {
        Some(self.participants.get(handle)?.ingress)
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
            let (handle, _) = registry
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
            (connection_id, transport, handle)
        };
        let roomless = ConnectionScope {
            project: room.project,
            room: None,
        };
        let (first, first_transport, first_handle) = install(roomless, 1);
        let (_, _, joined_handle) = install(room.into(), 2);
        let (second, second_transport, second_handle) = install(roomless, 3);
        let endpoint = EndpointKey { room, participant };
        assert_eq!(registry.len(), 3);
        assert_eq!(registry.resolve_endpoint(endpoint), Some(joined_handle));
        assert_eq!(registry.resolve_connection(first), Some(first_handle));
        assert_eq!(registry.resolve_connection(second), Some(second_handle));
        assert!(registry.remove(first, first_transport).is_some());
        assert!(registry.resolve_connection(first).is_none());
        assert_eq!(registry.ingress_for(second_handle), Some(second_transport));
        assert_eq!(registry.resolve_endpoint(endpoint), Some(joined_handle));
    }
}
