use std::{
    collections::{BTreeMap, VecDeque},
    future::Future,
    num::NonZeroU64,
    pin::Pin,
    task::{Context, Poll},
};

use pulsebeam_agent_quic::{
    data_bindings::FabricOffer,
    frame::Kind,
    records::{Denial, Lease, Renew, RenewResult, encode_admit_result},
    transport::{
        control::{Read, Write},
        server::ServerAssociation,
    },
};
use pulsebeam_runtime::{sync::oneshot, time::Instant};

use super::{
    core::ShardCore,
    worker::{RenewalToken, ShardEvent},
};
use crate::{
    control::{
        api::creation::Delivery,
        controller::{AdmissionCommand, ControllerCommand, quic_redeem},
        native::{
            ExecutionAction, ExecutionCompletion, ExecutionDeferral,
            handoff::{EndpointHandoff, Fact, Opened},
        },
    },
    entity::{ConnectionId, ParticipantId},
    id::ShardId,
    media::ChannelId,
    participant::signaling::{SignalingOutput, SignalingProgress},
    route::NodeTransportAddress,
};
use pulsebeam_queue as mailbox;

mod data;
pub(crate) mod ingress;
use ingress::{ConnectionHandle, Ingress, Phase};
mod receivers;

#[cfg(test)]
mod tests;

type Association = ServerAssociation<SendScope>;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum SendScope {
    Session,
    Subscriber {
        branch: super::router::FabricLocalBranch,
        ingress: Option<NonZeroU64>,
    },
    SubscriberControl(crate::participant::data_fabric::SubscriberLease),
    Publisher(super::router::FabricSourceHandle),
}

const CONTROL_CHANNEL: ChannelId = ChannelId::from_value(0);
const MAX_PENDING_ADMISSIONS: usize = 64;

pub(super) struct QuicShard {
    ingress: Ingress,
    controller: mailbox::Sender<ControllerCommand>,
    sessions: BTreeMap<ConnectionHandle, Session>,
}

struct Session {
    serial: NonZeroU64,
    reply: Option<oneshot::Receiver<Result<Delivery, Denial>>>,
    response: Option<Result<Delivery, Denial>>,
    installed: Option<Installed>,
    admitted: bool,
    denying: bool,
    data_runnable: bool,
}

pub(super) struct Installed {
    pub connection: ConnectionId,
    pub participant: ParticipantId,
    pub transport: NodeTransportAddress,
    pub handoff: Box<EndpointHandoff>,
    scope: crate::entity::ConnectionScope,
    publishers: data::Publishers,
    subscribers: receivers::Subscribers,
    peer_fabric: Option<FabricOffer>,
    output: Option<SignalingOutput>,
    admissions: VecDeque<(u64, u64)>,
    data_control_staged: bool,
    renewal: Option<Renewal>,
    last_renewal: u64,
    failed: bool,
}

struct Renewal {
    request: NonZeroU64,
    result: Option<RenewResult>,
    staged: bool,
}

impl Installed {
    pub fn new(
        connection: ConnectionId,
        participant: ParticipantId,
        transport: NodeTransportAddress,
        scope: crate::entity::ConnectionScope,
        handoff: Box<EndpointHandoff>,
    ) -> Self {
        Self {
            connection,
            participant,
            transport,
            handoff,
            scope,
            publishers: data::Publishers::default(),
            subscribers: receivers::Subscribers::default(),
            peer_fabric: None,
            output: None,
            admissions: VecDeque::new(),
            data_control_staged: false,
            renewal: None,
            last_renewal: 0,
            failed: false,
        }
    }
    fn next_data_control(
        &mut self,
        association: NonZeroU64,
        core: &mut super::core::ShardCore,
    ) -> Option<(SendScope, Vec<u8>)> {
        if self.handoff.execution_stopped()
            || core
                .current_quic_grant(self.connection, self.transport, association)
                .is_none()
        {
            self.admissions.clear();
            return None;
        }
        while let Some((reference, unit_seq)) = self.admissions.pop_front() {
            if let Some((source, frame)) = self.publisher_admission(reference, unit_seq) {
                return Some((SendScope::Publisher(source), frame));
            }
        }
        let owner = core.quic_owner_handle(self.transport)?;
        if let Some((lease, frame)) = core.take_quic_subscriber_control(owner) {
            return Some((SendScope::SubscriberControl(lease), frame));
        }
        while let Some((source, record)) = core.pop_quic_publisher_control(owner) {
            if let Some(frame) = self.publisher_control(source, record) {
                return Some((SendScope::Publisher(source), frame));
            }
        }
        None
    }
}

impl QuicShard {
    pub fn new(ingress: Ingress, controller: mailbox::Sender<ControllerCommand>) -> Self {
        Self {
            ingress,
            controller,
            sessions: BTreeMap::new(),
        }
    }

    pub fn install(&mut self, serial: NonZeroU64, installed: Installed) -> bool {
        let handle = serial.get();
        let Some(session) = self.sessions.get_mut(&handle) else {
            return false;
        };
        if session.installed.is_some()
            || session.reply.is_none()
            || self.ingress.get(handle).is_none_or(|peer| peer.is_closed())
        {
            return false;
        }
        session.installed = Some(installed);
        true
    }

    pub fn retire(
        &mut self,
        connection: ConnectionId,
        transport: NodeTransportAddress,
        now: Instant,
        socket: Option<&mut pulsebeam_udp::UdpSocket>,
    ) -> Option<ConnectionHandle> {
        let handle = self.sessions.iter().find_map(|(&handle, session)| {
            session
                .installed
                .as_ref()
                .filter(|installed| {
                    installed.connection == connection && installed.transport == transport
                })
                .map(|_| handle)
        })?;
        self.sessions.remove(&handle);
        self.ingress.retire(handle, now.into_std(), socket);
        Some(handle)
    }

    pub fn authorization_result(
        &mut self,
        connection: ConnectionId,
        revision: u64,
        expiry: Option<i64>,
        core: &mut ShardCore,
    ) -> bool {
        let Some((handle, installed)) = self
            .sessions
            .iter_mut()
            .filter_map(|(&handle, session)| Some((handle, session.installed.as_mut()?)))
            .find(|(_, installed)| installed.connection == connection)
        else {
            return false;
        };
        if let Some(renewal) = &mut installed.renewal
            && !renewal.staged
        {
            let accepted = NonZeroU64::new(revision)
                .zip(
                    expiry
                        .and_then(|expiry| u64::try_from(expiry).ok())
                        .and_then(NonZeroU64::new),
                )
                .map(|(revision, expires_unix_seconds)| Lease {
                    revision,
                    expires_unix_seconds,
                });
            renewal.result = Some(RenewResult {
                request: renewal.request,
                accepted,
            });
            core.wake_quic(handle);
        }
        true
    }

    pub fn publication_cutoff_result(
        &mut self,
        connection: ConnectionId,
        reference: u64,
        success: bool,
        core: &mut ShardCore,
    ) -> bool {
        let Some((handle, installed)) = self
            .sessions
            .iter_mut()
            .filter_map(|(&handle, session)| Some((handle, session.installed.as_mut()?)))
            .find(|(_, installed)| installed.connection == connection)
        else {
            return false;
        };
        installed.publication_cutoff_result(reference, success);
        core.wake_quic(handle);
        true
    }

    pub fn native_ready(&mut self, connection: ConnectionId, core: &mut ShardCore) -> bool {
        let Some((handle, installed)) = self
            .sessions
            .iter()
            .filter_map(|(&handle, session)| Some((handle, session.installed.as_ref()?)))
            .find(|(_, installed)| installed.connection == connection)
        else {
            return false;
        };
        installed.handoff.acknowledge_wakeup();
        core.wake_quic(handle);
        true
    }

    pub fn wants_write(&self) -> bool {
        self.ingress.wants_write()
    }

    pub fn has_replies(&self) -> bool {
        self.ingress.has_replies()
    }

    pub fn poll_replies(&mut self, cx: &mut Context<'_>, mut wake: impl FnMut(ConnectionHandle)) {
        for (&handle, session) in &mut self.sessions {
            if let Some(reply) = session.reply.as_mut()
                && let Poll::Ready(result) = Pin::new(reply).poll(cx)
            {
                session.reply = None;
                session.response = Some(result.unwrap_or(Err(Denial::AttemptUnavailable)));
                wake(handle);
            }
        }
    }

    pub fn receive(
        &mut self,
        datagram: pulsebeam_udp::ReceivedDatagram<'_>,
        now: Instant,
        core: &mut ShardCore,
    ) {
        if let Some(handle) = self.ingress.receive(datagram, now.into_std()) {
            core.wake_quic(handle);
        }
    }

    pub fn flush_replies(
        &mut self,
        socket: &mut pulsebeam_udp::UdpSocket,
        core: &mut ShardCore,
        cx: &mut Context<'_>,
    ) -> std::io::Result<()> {
        if self.wants_write() {
            match socket.poll_writable(cx) {
                Poll::Ready(Ok(())) => {
                    for handle in self.ingress.resume_writes() {
                        core.wake_quic(handle);
                    }
                }
                Poll::Ready(Err(error)) => return Err(error),
                Poll::Pending => {}
            }
        }
        self.ingress.flush_replies(socket)
    }

    pub fn step(
        &mut self,
        handle: ConnectionHandle,
        shard: ShardId,
        socket: &mut pulsebeam_udp::UdpSocket,
        now: Instant,
        events: &mut VecDeque<ShardEvent>,
        core: &mut ShardCore,
    ) -> std::io::Result<()> {
        let now_std = now.into_std();
        let sessions = &mut self.sessions;
        let controller = &self.controller;
        let mut closing = false;
        let again = self.ingress.step(handle, now_std, |peer, phase| {
            if let Phase::Datagram = phase {
                if let Some(session) = sessions.get_mut(&handle)
                    && session.admitted
                    && let Some(installed) = &mut session.installed
                    && !installed.failed
                    && !installed.handoff.failed()
                {
                    installed.receive_datagram(session.serial, peer, now, core);
                }
                return false;
            }
            if peer.is_closed() {
                Self::closed(sessions, handle, events, core);
                return false;
            }
            if let Some(session) = sessions.get_mut(&handle) {
                if session
                    .installed
                    .as_ref()
                    .is_some_and(|installed| installed.handoff.execution_stopped())
                    || !session.poll(peer, now, events, core)
                {
                    closing = true;
                    Self::closed(sessions, handle, events, core);
                    return false;
                }
                return session.admitted
                    && session.installed.as_mut().is_some_and(|installed| {
                        session.data_runnable || installed.handoff.commands_pending()
                    });
            }
            let body = match peer.take_admit(now_std) {
                Ok(Some(body)) => body,
                Ok(None) => return false,
                Err(_) => {
                    peer.close();
                    return false;
                }
            };
            let Some(serial) = NonZeroU64::new(handle) else {
                peer.close();
                return false;
            };
            let (reply, receive) = oneshot::channel();
            let command = AdmissionCommand::redeem_quic(quic_redeem::Command {
                shard,
                association: serial,
                body,
                reply,
            });
            if controller.try_send(command.into()).is_err() {
                peer.close();
                return false;
            }
            sessions.insert(
                handle,
                Session {
                    serial,
                    reply: Some(receive),
                    response: None,
                    installed: None,
                    admitted: false,
                    denying: false,
                    data_runnable: false,
                },
            );
            false
        });
        if closing {
            self.ingress.retire(handle, now_std, Some(socket));
            return Ok(());
        }
        core.observe_execution_time(pulsebeam_runtime::net::ReceiveTime::now());
        let turn = self
            .ingress
            .write(handle, socket, now_std, again, |scope| {
                sessions.get(&handle).is_some_and(|session| {
                    session.installed.as_ref().is_some_and(|installed| {
                        !installed.handoff.execution_stopped()
                            && match scope {
                                SendScope::Publisher(source) => {
                                    installed.publishers.can_send(source)
                                }
                                _ => true,
                            }
                            && core.quic_send_authorized(
                                installed.connection,
                                installed.transport,
                                session.serial,
                                scope,
                            )
                    })
                })
            })?;
        if let Some(deadline) = turn.deadline {
            core.arm_quic(handle, Instant::from_std(deadline));
        }
        if turn.again {
            core.wake_quic(handle);
        }
        Ok(())
    }

    fn closed(
        sessions: &mut BTreeMap<ConnectionHandle, Session>,
        handle: ConnectionHandle,
        events: &mut VecDeque<ShardEvent>,
        core: &mut super::core::ShardCore,
    ) {
        if let Some((serial, installed)) = sessions
            .remove(&handle)
            .and_then(|session| Some((session.serial, session.installed?)))
        {
            installed.retire_publishers(core);
            installed.retire_receivers(core);
            core.retire_quic_owner(installed.connection, installed.transport, serial);
            events.push_back(ShardEvent::ParticipantClosed {
                participant: installed.participant,
                connection_id: installed.connection,
            });
        }
    }
}

impl Installed {
    fn receive_datagram(
        &mut self,
        serial: NonZeroU64,
        peer: &mut Association,
        now: Instant,
        core: &mut super::core::ShardCore,
    ) -> bool {
        if self.admissions.len() >= MAX_PENDING_ADMISSIONS {
            return false;
        }
        let Some(received) = peer.read_native_datagram(|datagram| {
            self.ingest_native_datagram(serial, datagram, core, now)
        }) else {
            return false;
        };
        if let Ok(Some(admission)) = received
            && !self.admissions.contains(&admission)
        {
            self.admissions.push_back(admission);
        }
        true
    }
}

impl Session {
    fn poll(
        &mut self,
        peer: &mut Association,
        now: Instant,
        events: &mut VecDeque<ShardEvent>,
        core: &mut super::core::ShardCore,
    ) -> bool {
        if let Some(result) = self.response.take() {
            match result {
                Ok(reply) if self.installed.is_some() => {
                    if peer
                        .offer_control_authorized(
                            Kind::AdmitResult,
                            reply.as_ref(),
                            Some(SendScope::Session),
                        )
                        .is_err()
                    {
                        return false;
                    }
                }
                Ok(_) => return false,
                Err(denial) => {
                    let Ok(bytes) = encode_admit_result(Err(denial)) else {
                        return false;
                    };
                    if peer
                        .offer_control_authorized(Kind::AdmitResult, &bytes, None)
                        .is_err()
                    {
                        return false;
                    }
                    self.denying = true;
                }
            }
        }
        if self.admitted {
            let Some(installed) = self.installed.as_mut() else {
                return false;
            };
            if installed.failed || installed.handoff.failed() {
                return false;
            }
            if let Some(command) = installed.handoff.command()
                && !installed.execute(self.serial, command.into_action(), core, events)
            {
                return false;
            }
            self.data_runnable = installed.receive_datagram(self.serial, peer, now, core);
            let input = peer.read_control(now.into_std());
            // A single QUIC read can leave another complete frame buffered without a UDP wake.
            self.data_runnable |= matches!(input, Ok(Read::Frame(_)));
            match input {
                Ok(Read::Pending) => {}
                Ok(Read::Frame(frame)) if frame.kind == Kind::ClientState => {
                    if !installed.handoff.input(frame.body) {
                        return false;
                    }
                }
                Ok(Read::Frame(frame)) if frame.kind == Kind::DataControl => {
                    let Some(Ok(control)) =
                        pulsebeam_proto::state::codec::decode_data_control_frame(&frame.body)
                    else {
                        return false;
                    };
                    if let Some(pulsebeam_proto::state::native_data_control::Endpoint::Publisher(
                        frame,
                    )) = control.endpoint
                    {
                        installed.receive_publisher_control(self.serial, frame, core, now);
                    } else {
                        core.receive_quic_data_control(
                            installed.connection,
                            installed.transport,
                            self.serial,
                            control,
                            now,
                        );
                    }
                }
                Ok(Read::Frame(frame)) if frame.kind == Kind::Renew => {
                    let Ok(renew) = Renew::decode(&frame.body) else {
                        return false;
                    };
                    if installed.renewal.is_some() || installed.last_renewal >= renew.revision.get()
                    {
                        return false;
                    }
                    installed.last_renewal = renew.revision.get();
                    installed.renewal = Some(Renewal {
                        request: renew.revision,
                        result: None,
                        staged: false,
                    });
                    events.push_back(ShardEvent::RenewAuthorization {
                        participant: installed.participant,
                        connection_id: installed.connection,
                        token: RenewalToken(renew.token.to_owned()),
                    });
                }
                Ok(Read::Frame(frame)) if frame.kind == Kind::Close => return false,
                _ => return false,
            }
            let mut renewal_staged = installed
                .renewal
                .as_ref()
                .is_some_and(|renewal| renewal.staged);
            if installed.output.is_none()
                && !installed.data_control_staged
                && let Some(renewal) = installed.renewal.as_mut()
                && let Some(result) = renewal.result.take()
            {
                if peer
                    .offer_control_authorized(
                        Kind::RenewResult,
                        &result.encode(),
                        Some(SendScope::Session),
                    )
                    .is_err()
                {
                    return false;
                }
                renewal.staged = true;
                renewal_staged = true;
            }
            if !renewal_staged
                && !installed.data_control_staged
                && installed.output.is_none()
                && let Some(output) = installed.handoff.output()
            {
                if peer
                    .offer_control_authorized(
                        Kind::ServerState,
                        &output.bytes,
                        Some(SendScope::Session),
                    )
                    .is_err()
                {
                    return false;
                }
                installed.output = Some(output);
            }
            if !renewal_staged
                && !installed.data_control_staged
                && installed.output.is_none()
                && let Some((scope, frame)) = installed.next_data_control(self.serial, core)
            {
                if peer
                    .offer_control_authorized(Kind::DataControl, &frame, Some(scope))
                    .is_err()
                {
                    return false;
                }
                installed.data_control_staged = true;
            }
            if installed
                .output
                .as_ref()
                .is_some_and(|output| now >= output.deadline)
            {
                return false;
            }
        }
        let live = match peer.write_control(now.into_std()) {
            Ok(Write::Admitted {
                kind: Kind::AdmitResult,
                ..
            }) if !self.denying => {
                if !peer.finish_admission() {
                    return false;
                }
                self.admitted = true;
                self.installed.as_mut().is_some_and(|installed| {
                    installed.peer_fabric = peer.peer_fabric();
                    installed.peer_fabric.is_some()
                        && installed.handoff.opened(Opened {
                            channel: CONTROL_CHANNEL,
                            at: now,
                        })
                })
            }
            Ok(Write::Admitted {
                kind: Kind::ServerState,
                ..
            }) => {
                let Some(installed) = self.installed.as_mut() else {
                    return false;
                };
                self.data_runnable = true;
                installed.output.take().is_some_and(|output| {
                    installed.handoff.progress(SignalingProgress {
                        sequence: output.sequence,
                        cid: output.cid,
                        at: now,
                    })
                })
            }
            Ok(Write::Admitted {
                kind: Kind::RenewResult,
                ..
            }) => {
                self.data_runnable = true;
                self.installed
                    .as_mut()
                    .is_some_and(|installed| installed.renewal.take().is_some())
            }
            Ok(Write::Admitted {
                kind: Kind::DataControl,
                ..
            }) => {
                let Some(installed) = self.installed.as_mut() else {
                    return false;
                };
                self.data_runnable = true;
                std::mem::take(&mut installed.data_control_staged)
            }
            // Let QUIC serialize a denial before the admission timeout.
            Ok(
                Write::Pending
                | Write::Empty
                | Write::Admitted {
                    kind: Kind::AdmitResult,
                    ..
                },
            ) => true,
            _ => false,
        };
        if live
            && self.admitted
            && let Some(installed) = self.installed.as_mut()
        {
            self.data_runnable |= installed.poll_publisher_refresh(self.serial, peer, core, now);
            self.data_runnable |= installed.poll_data_output(self.serial, peer, core, now);
        }
        live
    }
}
