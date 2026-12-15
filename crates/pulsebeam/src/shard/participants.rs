use super::endpoint::{Host, Port};
use std::collections::HashMap;

use pulsebeam_runtime::{rt::EndpointWake, sync::oneshot};

use super::{events::PipelineSinkRef, worker::ShardEvent};
use crate::fabric::subscriber::Subscriber;

use crate::{
    SocketBinding, SocketId,
    entity::ConnectionId,
    participant::{Connection, ConnectionConfig},
};

pub(crate) enum EndpointChange {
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

pub(crate) enum WriterFence {
    Revoke(Subscriber, Option<oneshot::Sender<()>>),
    Receiver(u64, oneshot::Sender<()>),
}

impl WriterFence {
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
    pub(crate) fn install(
        grant: Subscriber,
        source: crate::fabric::Source,
        selected_encoding: Option<crate::fabric::RtpSourceEncoding>,
    ) -> Self {
        Self::Install {
            input: if source.is_imported() {
                crate::participant::DirectInput::Link
            } else {
                crate::participant::DirectInput::Local(selected_encoding)
            },
            source,
            grant,
        }
    }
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

pub(super) type Drain = pulsebeam_runtime::rt::Retirement<
    crate::participant::batcher::TcpFrame,
    crate::ice_tcp::TcpFlowId,
>;

pub(super) enum Closing {
    Waiting {
        drained: oneshot::Receiver<()>,
        waiters: Vec<oneshot::Sender<()>>,
    },
    #[cfg(test)]
    Draining(Box<Drain>),
}

impl Closing {
    pub(super) fn fence(&mut self, ack: oneshot::Sender<()>) {
        match self {
            Self::Waiting { waiters, .. } => waiters.push(ack),
            #[cfg(test)]
            Self::Draining(drain) => drain.fence(ack),
        }
    }

    pub(super) fn poll(&mut self, cx: &mut std::task::Context<'_>) -> bool {
        match self {
            Self::Waiting { drained, .. } => match std::pin::Pin::new(drained).poll(cx) {
                std::task::Poll::Ready(Ok(())) => true,
                std::task::Poll::Ready(Err(_)) => {
                    pulsebeam_runtime::fatal!("endpoint lost its outstanding writes")
                }
                std::task::Poll::Pending => false,
            },
            #[cfg(test)]
            Self::Draining(drain) => drain.poll(cx, |_, _| {}),
        }
    }
    pub(super) fn finish(self) {
        match self {
            Self::Waiting { waiters, .. } => {
                for ack in waiters {
                    let _ = ack.send(());
                }
            }
            #[cfg(test)]
            Self::Draining(drain) => drain.finish(),
        }
    }
}

struct ParticipantMeta {
    ingress: SocketBinding,
    owner: Owner,
}

enum Owner {
    Launched(Port),
    #[cfg(test)]
    Captured(Box<Connection>, EndpointWake),
}

pub(crate) struct ParticipantRegistry {
    shard_id: SocketId,
    live: metrics::Gauge,
    participants: HashMap<ConnectionId, ParticipantMeta>,
    pub(super) host: Option<Host>,
    pub(super) clock: Option<crate::clock::reference::ClockFeed>,
    pub(super) fabric: Option<crate::fabric::Control>,
}

impl ParticipantRegistry {
    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.participants.len()
    }

    pub fn new(shard_id: SocketId) -> Self {
        Self {
            shard_id,
            live: metrics::gauge!("pulsebeam_endpoints_live","socket"=>shard_id.get().to_string()),
            participants: HashMap::new(),
            host: None,
            clock: None,
            fabric: None,
        }
    }

    pub fn insert(
        &mut self,
        cfg: ConnectionConfig,
        ingress: SocketBinding,
        inbox: super::endpoint::Inbox,
    ) -> Option<crate::participant::transport::Ingress> {
        debug_assert_eq!(ingress.socket, self.shard_id);
        let connection_id = cfg.connection_id;
        if self.contains(connection_id) {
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
            Some(host) => Owner::Launched(host.launch(Box::new(connection), wakes, inbox)?),
            #[cfg(test)]
            None => Owner::Captured(Box::new(connection), wakes),
            #[cfg(not(test))]
            None => return None,
        };
        self.participants
            .insert(connection_id, ParticipantMeta { ingress, owner });
        self.live.set(self.participants.len() as f64);
        tracing::info!(%connection_id, "participant added to shard");
        Some(input)
    }

    #[cfg(test)]
    pub(super) fn change(
        &mut self,
        connection: ConnectionId,
        change: EndpointChange,
        events: &mut std::collections::VecDeque<ShardEvent>,
    ) -> bool {
        let Some(meta) = self.participants.get_mut(&connection) else {
            return false;
        };
        match &mut meta.owner {
            Owner::Launched(port) => port.control.offer(change),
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
        address: SocketBinding,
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
        self.live.set(self.participants.len() as f64);
        Some(match meta.owner {
            Owner::Launched(port) => Closing::Waiting {
                drained: port.retire(),
                waiters: Vec::new(),
            },
            #[cfg(test)]
            Owner::Captured(mut connection, _) => {
                Closing::Draining(Box::new(std::mem::take(connection.writes()).retire()))
            }
        })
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
    use super::*;

    #[test]
    fn retirement_requires_the_exact_connection_and_transport() {
        use crate::control::{NegotiatedResources, controller::SignalingProtocol};
        use crate::entity::{ConnectionScope, ProjectRoomKey, RoomId};

        let shard = SocketId::new(0);
        let room = ProjectRoomKey::fixture(RoomId::new("stage").unwrap());
        let participant = crate::entity::fixture_participant_id();
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let mut registry =
            metrics::with_local_recorder(&recorder, || ParticipantRegistry::new(shard));
        let expect_live = |count| {
            let line = format!(r#"pulsebeam_endpoints_live{{socket="0"}} {count}"#);
            assert!(
                recorder
                    .handle()
                    .render()
                    .lines()
                    .any(|sample| sample == line)
            );
        };
        let mut install = |scope, index| {
            let connection_id = ConnectionId::new();
            let transport = SocketBinding::new(shard, index);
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
                    crate::shard::endpoint::Control::pair().1,
                )
                .unwrap();
            (connection_id, transport)
        };
        let roomless = ConnectionScope {
            project: room.project,
            room: None,
        };
        let (first, first_transport) = install(roomless, 1);
        let (joined, joined_transport) = install(room.into(), 2);
        let (second, second_transport) = install(roomless, 3);
        assert_eq!(registry.len(), 3);
        assert!(registry.remove(first, second_transport).is_none());
        expect_live(3);
        assert!(registry.remove(first, first_transport).is_some());
        assert!(!registry.contains(first));
        assert!(registry.contains(second));
        assert!(registry.contains(joined));
        expect_live(2);
        assert!(registry.remove(second, second_transport).is_some());
        assert!(registry.remove(joined, joined_transport).is_some());
        expect_live(0);
    }
}
