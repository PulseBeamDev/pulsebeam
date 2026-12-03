use std::{
    collections::{HashMap, VecDeque},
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

use super::worker::{RenewalToken, ShardEvent};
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
mod receivers;

use ingress::{ConnectionHandle, Ingress};

#[cfg(test)]
mod tests;

const CONTROL_CHANNEL: ChannelId = ChannelId::from_value(0);
const MAX_PENDING_ADMISSIONS: usize = 64;

type Association = ServerAssociation<OutputAuthority>;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct OutputAuthority {
    revision: u64,
    resource: OutputResource,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum OutputResource {
    Connection,
    Publisher {
        source: super::router::FabricSourceHandle,
        sequence: u64,
    },
    Subscriber {
        reference: u64,
        sequence: u64,
        branch: super::router::FabricLocalBranch,
        reliable: bool,
    },
    SubscriberControl(crate::participant::data_fabric::SubscriberLease),
}

pub(super) struct QuicShard {
    ingress: Ingress<OutputAuthority>,
    controller: mailbox::Sender<ControllerCommand>,
    sessions: HashMap<ConnectionHandle, Session>,
    next: u64,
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
    admissions: VecDeque<(u64, u64, OutputAuthority)>,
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
    ) -> Option<(Vec<u8>, OutputAuthority)> {
        let Some(revision) = self.output_revision(association, core) else {
            self.admissions.clear();
            return None;
        };
        while let Some((reference, unit_seq, authority)) = self.admissions.pop_front() {
            if authority.revision == revision
                && let Some((frame, resource)) = self.publisher_admission(reference, unit_seq)
                && authority.resource == resource
            {
                return Some((frame, authority));
            }
        }
        let owner = core.quic_owner_handle(self.transport)?;
        if let Some((lease, frame)) = core.take_quic_subscriber_control(owner) {
            return Some((
                frame,
                OutputAuthority {
                    revision,
                    resource: OutputResource::SubscriberControl(lease),
                },
            ));
        }
        while let Some((source, record)) = core.pop_quic_publisher_control(owner) {
            if let Some((frame, resource)) = self.publisher_control(source, record) {
                return Some((frame, OutputAuthority { revision, resource }));
            }
        }
        None
    }

    fn output_revision(&self, serial: NonZeroU64, core: &super::core::ShardCore) -> Option<u64> {
        if self.failed || self.handoff.execution_stopped() {
            return None;
        }
        core.current_quic_grant(self.connection, self.transport, serial)
            .map(|(grant, _)| grant.revision)
    }

    fn authorizes_output(
        &self,
        serial: NonZeroU64,
        authority: OutputAuthority,
        now: Instant,
        execution: &mut super::core::ShardExecution,
    ) -> bool {
        if self.failed
            || self.handoff.execution_stopped()
            || execution
                .current_quic_grant(self.connection, self.transport, serial)
                .is_none_or(|(grant, _)| grant.revision != authority.revision)
            || self
                .output
                .as_ref()
                .is_some_and(|output| now >= output.deadline)
        {
            return false;
        }
        let Some(owner) = execution.quic_output_owner(self.transport) else {
            return false;
        };
        match authority.resource {
            OutputResource::Connection => true,
            OutputResource::Publisher { source, sequence } => {
                self.publisher_output_live(source, sequence)
                    && execution.fabric_publisher_authorized(owner, source)
            }
            OutputResource::Subscriber {
                reference,
                sequence,
                branch,
                reliable,
            } => {
                self.subscriber_output_live(reference, sequence, branch)
                    && execution.quic_rtp_branch_live(branch, owner)
                    && (!reliable || execution.quic_receiver_output_live(owner, branch, None))
            }
            OutputResource::SubscriberControl(lease) => {
                execution.quic_rtp_branch_live(lease.branch, owner)
                    && execution.quic_receiver_output_live(owner, lease.branch, Some(lease))
            }
        }
    }
}

impl QuicShard {
    pub fn new(
        ingress: Ingress<OutputAuthority>,
        controller: mailbox::Sender<ControllerCommand>,
    ) -> Self {
        Self {
            ingress,
            controller,
            sessions: HashMap::new(),
            next: 0,
        }
    }

    pub fn install(&mut self, serial: NonZeroU64, installed: Installed) -> bool {
        let Some((&handle, session)) = self
            .sessions
            .iter_mut()
            .find(|(_, session)| session.serial == serial)
        else {
            return false;
        };
        if session.installed.is_some()
            || session.reply.is_none()
            || self
                .ingress
                .get(handle)
                .is_none_or(|peer| peer.is_closing())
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
    ) {
        let handle = self.sessions.iter().find_map(|(&handle, session)| {
            session
                .installed
                .as_ref()
                .filter(|installed| {
                    installed.connection == connection && installed.transport == transport
                })
                .map(|_| handle)
        });
        if let Some(handle) = handle {
            self.sessions.remove(&handle);
            self.ingress.retire_output(handle, now);
        }
    }

    pub fn fence_output(&mut self, now: Instant, execution: &mut super::core::ShardExecution) {
        let sessions = &self.sessions;
        self.ingress.fence_output(now, |handle, authority| {
            Self::authorizes(sessions, handle, authority, now, execution)
        });
    }

    fn authorizes(
        sessions: &HashMap<ConnectionHandle, Session>,
        handle: ConnectionHandle,
        authority: OutputAuthority,
        now: Instant,
        execution: &mut super::core::ShardExecution,
    ) -> bool {
        sessions.get(&handle).is_some_and(|session| {
            session.installed.as_ref().is_some_and(|installed| {
                installed.authorizes_output(session.serial, authority, now, execution)
            })
        })
    }

    pub fn authorization_result(
        &mut self,
        connection: ConnectionId,
        revision: u64,
        expiry: Option<i64>,
    ) -> bool {
        let Some(installed) = self
            .sessions
            .values_mut()
            .filter_map(|s| s.installed.as_mut())
            .find(|i| i.connection == connection)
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
            self.ingress.schedule();
        }
        true
    }

    pub fn publication_cutoff_result(
        &mut self,
        connection: ConnectionId,
        reference: u64,
        success: bool,
    ) -> bool {
        let Some(installed) = self
            .sessions
            .values_mut()
            .filter_map(|session| session.installed.as_mut())
            .find(|installed| installed.connection == connection)
        else {
            return false;
        };
        installed.publication_cutoff_result(reference, success);
        self.ingress.schedule();
        true
    }

    pub fn native_ready(&mut self, connection: ConnectionId) -> bool {
        let Some(installed) = self
            .sessions
            .values()
            .filter_map(|session| session.installed.as_ref())
            .find(|installed| installed.connection == connection)
        else {
            return false;
        };
        installed.handoff.acknowledge_wakeup();
        self.ingress.schedule();
        true
    }

    pub fn deadline(&self) -> Option<Instant> {
        self.ingress.deadline()
    }

    pub fn wants_write(&self) -> bool {
        self.ingress.wants_write()
    }

    pub async fn ready(&mut self) {
        std::future::poll_fn(|cx| {
            if Self::poll_replies(&mut self.sessions, cx).is_ready() {
                self.ingress.schedule();
            }
            if self.ingress.runnable() {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        })
        .await;
    }

    fn poll_replies(
        sessions: &mut HashMap<ConnectionHandle, Session>,
        cx: &mut Context<'_>,
    ) -> Poll<()> {
        let mut ready = false;
        for session in sessions.values_mut() {
            if let Some(reply) = session.reply.as_mut()
                && let Poll::Ready(result) = Pin::new(reply).poll(cx)
            {
                session.reply = None;
                session.response = Some(result.unwrap_or(Err(Denial::AttemptUnavailable)));
                ready = true;
            }
        }
        if ready {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    }

    pub fn receive(
        &mut self,
        target: crate::quic_routes::Target,
        datagram: pulsebeam_udp::ReceivedDatagram<'_>,
        now: Instant,
        core: &mut super::core::ShardCore,
    ) {
        let sessions = &mut self.sessions;
        self.ingress.receive(target, datagram, now, |handle, peer| {
            if let Some(session) = sessions.get_mut(&handle)
                && session.admitted
                && let Some(installed) = &mut session.installed
                && !installed.failed
                && !installed.handoff.failed()
            {
                installed.receive_datagram(session.serial, peer, now, core);
            }
        });
    }

    pub fn poll(
        &mut self,
        shard: ShardId,
        socket: &mut pulsebeam_udp::UdpSocket,
        now: Instant,
        events: &mut VecDeque<ShardEvent>,
        core: &mut super::core::ShardCore,
    ) -> std::io::Result<()> {
        if core.take_quic_data_ready() {
            self.ingress.schedule();
        }
        let now_std = now.into_std();
        let mut commands_pending = false;
        let context = &mut (&mut self.sessions, core, events, &mut commands_pending);
        self.ingress.poll_authorized(
            socket,
            now,
            context,
            |(sessions, core, events, commands_pending), handle, peer| {
                if peer.is_closing() {
                    Self::closed(sessions, handle, events, core);
                    return;
                }
                if let Some(session) = sessions.get_mut(&handle) {
                    if !session.poll(peer, now, events, core) {
                        peer.close();
                        Self::closed(sessions, handle, events, core);
                    } else if let Some(installed) = session.installed.as_mut() {
                        **commands_pending |= session.admitted
                            && peer.application_ready()
                            && (session.data_runnable || installed.handoff.commands_pending());
                    }
                    return;
                }
                let body = match peer.take_admit(now_std) {
                    Ok(Some(body)) => body,
                    Ok(None) => return,
                    Err(_) => {
                        peer.close();
                        return;
                    }
                };
                let Some(serial) = self.next.checked_add(1).and_then(NonZeroU64::new) else {
                    peer.close();
                    return;
                };
                self.next = serial.get();
                let (reply, receive) = oneshot::channel();
                let command = AdmissionCommand::redeem_quic(quic_redeem::Command {
                    shard,
                    association: serial,
                    body,
                    reply,
                });
                if self.controller.try_send(command.into()).is_err() {
                    peer.close();
                    return;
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
            },
            |(sessions, core, _, _), handle, authority| {
                Self::authorizes(sessions, handle, authority, now, core.quic_execution())
            },
        )?;
        if context.1.take_quic_data_ready() || *context.3 {
            self.ingress.schedule();
        }
        Ok(())
    }

    fn closed(
        sessions: &mut HashMap<ConnectionHandle, Session>,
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
        if let Ok(Some((reference, unit_seq))) = received
            && let Some(revision) = self.output_revision(serial, core)
            && let Some(resource) = self.publisher_authority(reference)
        {
            let admission = (reference, unit_seq, OutputAuthority { revision, resource });
            if !self.admissions.contains(&admission) {
                self.admissions.push_back(admission);
            }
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
        if self.installed.as_ref().is_some_and(|installed| {
            installed.failed
                || installed.handoff.failed()
                || installed
                    .output
                    .as_ref()
                    .is_some_and(|output| now >= output.deadline)
        }) {
            return false;
        }
        if !peer.application_ready() {
            self.data_runnable = false;
            return true;
        }
        if let Some(result) = self.response.take() {
            match result {
                Ok(reply) if self.installed.is_some() => {
                    let Some(revision) = self
                        .installed
                        .as_ref()
                        .and_then(|installed| installed.output_revision(self.serial, core))
                    else {
                        return false;
                    };
                    if peer
                        .offer_control_authorized(
                            Kind::AdmitResult,
                            reply.as_ref(),
                            Some(OutputAuthority {
                                revision,
                                resource: OutputResource::Connection,
                            }),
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
            if let Some(command) = installed.handoff.command()
                && !installed.execute(self.serial, command.into_action(), peer, now, core, events)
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
            let Some(revision) = installed.output_revision(self.serial, core) else {
                return false;
            };
            let authority = Some(OutputAuthority {
                revision,
                resource: OutputResource::Connection,
            });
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
                    .offer_control_authorized(Kind::RenewResult, &result.encode(), authority)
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
                    .offer_control_authorized(Kind::ServerState, &output.bytes, authority)
                    .is_err()
                {
                    return false;
                }
                installed.output = Some(output);
            }
            if !renewal_staged
                && !installed.data_control_staged
                && installed.output.is_none()
                && let Some((frame, authority)) = installed.next_data_control(self.serial, core)
            {
                if peer
                    .offer_control_authorized(Kind::DataControl, &frame, Some(authority))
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
            // Let the transport serialize a denial before the admission timeout.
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
