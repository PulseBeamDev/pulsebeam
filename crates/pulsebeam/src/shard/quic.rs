use std::{
    collections::{BTreeSet, HashMap, VecDeque},
    num::{NonZeroU64, NonZeroUsize},
    task::{Context, Poll},
};

use pulsebeam_agent_quic::{
    data_bindings::FabricOffer,
    frame::Kind,
    quiche_driver::{Output, Submission},
    records::{Denial, Lease, Renew, RenewResult, encode_admit_result},
    transport::{
        control::{Read, Write},
        server::ServerAssociation,
    },
};
use pulsebeam_runtime::{
    net::DatagramSubmission,
    rt::{RunnableJoins, RunnableRegistrar, RunnableRetirement, UdpPort},
    sync::oneshot,
    time::Instant,
};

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
mod owner;
mod receivers;

use ingress::{ConnectionHandle, Ingress};

#[cfg(test)]
mod tests;

const CONTROL_CHANNEL: ChannelId = ChannelId::from_value(0);
const MAX_PENDING_ADMISSIONS: usize = 64;
const MAX_PENDING_CONTROLS: usize = 32;
const POLL_BUDGET: usize = 32;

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
    ingress: Ingress,
    socket: Option<UdpPort>,
    controller: mailbox::Sender<ControllerCommand>,
    registration: Option<(RunnableRegistrar, usize)>,
    to_shard: mailbox::Sender<owner::Turn>,
    turns: mailbox::Receiver<owner::Turn>,
    joins: RunnableJoins<ConnectionHandle>,
    links: HashMap<ConnectionHandle, owner::Link>,
    connections: HashMap<ConnectionId, ConnectionHandle>,
    protected: BTreeSet<ConnectionHandle>,
    blocked: BTreeSet<ConnectionHandle>,
    cutoff: Option<(BTreeSet<ConnectionHandle>, oneshot::Sender<()>)>,
    pre_admission: usize,
}

#[derive(Clone, Copy)]
struct InstallIdentity {
    connection: ConnectionId,
    participant: ParticipantId,
    transport: NodeTransportAddress,
}

enum Control {
    Install(Box<Installed>),
    Authorization(Option<Lease>),
    PublicationCutoff { reference: u64, success: bool },
    NativeReady,
}

struct Session {
    serial: NonZeroU64,
    response: Option<Result<Delivery, Denial>>,
    installed: Option<Box<Installed>>,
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
        ingress: Ingress,
        controller: mailbox::Sender<ControllerCommand>,
        registration: Option<(RunnableRegistrar, usize)>,
    ) -> Self {
        let (to_shard, turns) = mailbox::bounded(
            NonZeroUsize::new(ingress::MAX_CONNECTIONS).unwrap_or(NonZeroUsize::MIN),
        );
        Self {
            ingress,
            socket: None,
            controller,
            registration,
            to_shard,
            turns,
            joins: RunnableJoins::default(),
            links: HashMap::new(),
            connections: HashMap::new(),
            protected: BTreeSet::new(),
            blocked: BTreeSet::new(),
            cutoff: None,
            pre_admission: 0,
        }
    }

    pub fn install(
        &mut self,
        serial: NonZeroU64,
        bootstrap: crate::quic_routes::BootstrapId,
        installed: Installed,
    ) -> bool {
        let Some(link) = self.links.get_mut(&serial) else {
            return false;
        };
        if link.binding.bootstrap() != bootstrap
            || link.identity.is_some()
            || !link.redeeming
            || link.retiring
        {
            return false;
        }
        let identity = InstallIdentity {
            connection: installed.connection,
            participant: installed.participant,
            transport: installed.transport,
        };
        link.identity = Some(identity);
        self.connections.insert(identity.connection, serial);
        link.controls
            .push_back(Control::Install(Box::new(installed)));
        link.wake();
        true
    }

    pub fn retire(&mut self, connection: ConnectionId, transport: NodeTransportAddress) {
        let Some(handle) = self.connections.get(&connection).copied() else {
            return;
        };
        let Some(link) = self.links.get_mut(&handle) else {
            return;
        };
        if link
            .identity
            .is_none_or(|identity| identity.transport != transport)
        {
            return;
        }
        self.connections.remove(&connection);
        link.identity = None;
        link.retiring = true;
        link.binding.withdraw();
        for cid in link.aliases.drain(..) {
            self.ingress.retire_alias(&link.binding, cid);
        }
        link.wake();
    }

    /// No new authorized writes or UDP submission can occur outside a shard
    /// turn. Wait only for owners with protected state, not every association.
    pub fn fence_output(&mut self) -> Option<oneshot::Receiver<()>> {
        if self.protected.is_empty() {
            return None;
        }
        debug_assert!(self.cutoff.is_none());
        let (done, receipt) = oneshot::channel();
        for handle in &self.protected {
            if let Some(link) = self.links.get(handle) {
                link.wake();
            }
        }
        self.cutoff = Some((self.protected.clone(), done));
        Some(receipt)
    }

    fn fenced(&mut self, handle: ConnectionHandle) {
        if let Some((pending, _)) = &mut self.cutoff {
            pending.remove(&handle);
            if pending.is_empty()
                && let Some((_, done)) = self.cutoff.take()
            {
                let _ = done.send(());
            }
        }
    }

    pub fn authorization_result(
        &mut self,
        connection: ConnectionId,
        revision: u64,
        expiry: Option<i64>,
    ) -> bool {
        let lease = NonZeroU64::new(revision)
            .zip(
                expiry
                    .and_then(|expiry| u64::try_from(expiry).ok())
                    .and_then(NonZeroU64::new),
            )
            .map(|(revision, expires_unix_seconds)| Lease {
                revision,
                expires_unix_seconds,
            });
        self.queue_control(connection, Control::Authorization(lease))
    }

    pub fn publication_cutoff_result(
        &mut self,
        connection: ConnectionId,
        reference: u64,
        success: bool,
    ) -> bool {
        self.queue_control(
            connection,
            Control::PublicationCutoff { reference, success },
        )
    }

    pub fn native_ready(&mut self, connection: ConnectionId) -> bool {
        self.queue_control(connection, Control::NativeReady)
    }

    fn queue_control(&mut self, connection: ConnectionId, control: Control) -> bool {
        let Some(link) = self
            .connections
            .get(&connection)
            .and_then(|handle| self.links.get_mut(handle))
        else {
            return false;
        };
        if link.controls.len() == MAX_PENDING_CONTROLS {
            link.retiring = true;
        }
        if !link.retiring {
            link.controls.push_back(control);
        }
        link.wake();
        true
    }

    fn wake(&self, handle: ConnectionHandle) {
        if let Some(link) = self.links.get(&handle) {
            link.wake();
        }
    }

    pub fn deadline(&self) -> Option<Instant> {
        self.ingress.deadline()
    }

    pub fn bind_socket(&mut self, socket: UdpPort) {
        self.socket = Some(socket);
    }

    pub fn write_interest(&self) -> Option<UdpPort> {
        self.socket
            .filter(|_| self.ingress.wants_write() || !self.blocked.is_empty())
    }

    pub async fn ready(&mut self) {
        pulsebeam_runtime::select! {
            _ = self.turns.readable() => {},
            () = self.joins.readable() => {},
        }
    }

    pub fn receive(
        &mut self,
        scope: &pulsebeam_runtime::rt::IngressScope<crate::socket_ingress::SocketInput>,
        recipient: pulsebeam_runtime::rt::Recipient,
        target: crate::quic_routes::Target,
        datagram: pulsebeam_udp::ReceivedDatagram<'_>,
        now: Instant,
    ) {
        let accept = self.registration.is_some()
            && self.links.len() < ingress::MAX_CONNECTIONS
            && self.pre_admission < ingress::MAX_PRE_ADMISSION;
        match self
            .ingress
            .receive(recipient, target, datagram, now, accept)
        {
            Some(ingress::Input::Live(handle, packet)) => {
                if let Some(link) = self.links.get(&handle) {
                    link.receive(packet);
                }
            }
            Some(ingress::Input::Started(handle, cid, binding, port)) => {
                let Some((registrar, worker)) = self.registration.as_ref() else {
                    self.ingress.retire_alias(&binding, cid);
                    return;
                };
                if scope.install(binding.ingress()).is_err() {
                    self.ingress.retire_alias(&binding, cid);
                    return;
                }
                let (link, runnable) =
                    owner::Owner::pair(handle, port, self.to_shard.clone(), cid, binding);
                let Ok(registered) = registrar.try_register_on(*worker, runnable) else {
                    self.ingress.retire_alias(&link.binding, cid);
                    return;
                };
                self.joins.track(handle, registered.into_join());
                let link = self.links.entry(handle).or_insert(link);
                self.pre_admission = self.pre_admission.saturating_add(1);
                if !self.ingress.publish(cid, &link.binding, now) {
                    self.unlink(handle);
                }
            }
            None => {}
        }
    }

    pub fn poll(
        &mut self,
        shard: ShardId,
        now: Instant,
        events: &mut VecDeque<ShardEvent>,
        core: &mut super::core::ShardCore,
        cx: &mut Context<'_>,
    ) -> std::io::Result<()> {
        let Some(socket) = self.socket else {
            return Ok(());
        };
        while let Some(handle) = core.pop_ready_quic() {
            self.wake(handle);
        }
        self.ingress.flush_reply(now, |source, peer, payload| {
            socket.submit_bootstrap(source, peer, payload)
        })?;
        for _ in 0..POLL_BUDGET {
            let Some((handle, retirement)) = self.joins.try_recv() else {
                break;
            };
            if self.links.contains_key(&handle) {
                if let RunnableRetirement::Joined(Err(error)) = retirement {
                    tracing::warn!(%error, "QUIC owner execution ended");
                }
                self.closed(handle, None, events, core);
                self.unlink(handle);
            }
        }
        if !self.blocked.is_empty()
            && let Poll::Ready(result) = socket.poll_writable(cx)
        {
            result?;
            for _ in 0..POLL_BUDGET {
                let Some(handle) = self.blocked.pop_first() else {
                    break;
                };
                self.wake(handle);
            }
        }
        for _ in 0..POLL_BUDGET {
            let Ok(turn) = self.turns.try_recv() else {
                break;
            };
            self.service(shard, socket, now, events, core, turn)?;
        }
        while let Some(handle) = core.pop_ready_quic() {
            self.wake(handle);
        }
        Ok(())
    }

    fn service(
        &mut self,
        shard: ShardId,
        socket: UdpPort,
        now: Instant,
        events: &mut VecDeque<ShardEvent>,
        core: &mut super::core::ShardCore,
        owner::Turn {
            handle,
            mut port,
            mut session,
            response,
            received,
        }: owner::Turn,
    ) -> std::io::Result<()> {
        let Some(link) = self.links.get_mut(&handle) else {
            return Ok(());
        };
        if link.retiring {
            self.closed(handle, session.installed.take(), events, core);
            self.unlink(handle);
            return Ok(());
        }
        for control in link.controls.drain(..) {
            session.control(control);
        }
        if let Some(response) = response {
            link.redeeming = false;
            session.response = Some(response);
        }
        if !port.is_closing()
            && session.admitted
            && let Some(installed) = session.installed.as_mut()
            && !installed.apply_fabric_receiver_changes(session.serial, core)
        {
            port.close();
        }
        port.fence_output(|tag| session.authorizes(tag, now, core.quic_execution()));
        let transport_now = std::time::Instant::now();
        let (mut reply, mut again, mut app_deadline) = (None, false, None);
        if !port.is_closing() {
            match port.take_admit(transport_now) {
                Ok(Some(body)) => {
                    let (respond, receive) = oneshot::channel();
                    let command = AdmissionCommand::redeem_quic(quic_redeem::Command {
                        shard,
                        association: handle,
                        bootstrap: link.binding.bootstrap(),
                        body,
                        reply: respond,
                    });
                    if self.controller.try_send(command.into()).is_ok() {
                        link.redeeming = true;
                        reply = Some(receive);
                    } else {
                        port.close();
                    }
                }
                Ok(None) => {}
                Err(_) => port.close(),
            }
            if received
                && session.admitted
                && let Some(installed) = &mut session.installed
                && !installed.failed
                && !installed.handoff.failed()
            {
                installed.receive_datagram(session.serial, &mut port, now, core);
            }
            if !port.is_closing() {
                if !session.poll(&mut port, now, transport_now, events, core) {
                    port.close();
                } else if let Some(installed) = session.installed.as_mut() {
                    app_deadline = installed.output.as_ref().map(|output| output.deadline);
                    again = session.admitted
                        && port.application_ready()
                        && (session.data_runnable || installed.handoff.commands_pending());
                }
            }
        }

        if port.is_admitted() && std::mem::take(&mut link.pre_admission) {
            self.pre_admission = self.pre_admission.saturating_sub(1);
        }
        self.ingress
            .maintain_cids(&link.binding, &mut port, &mut link.aliases, now);
        // Application actions may have revoked a resource during this turn.
        port.fence_output(|tag| session.authorizes(tag, now, core.quic_execution()));
        if let Output::Invalidated(id) = port.output() {
            port.settle_output(id, Submission::Cancelled)
                .map_err(std::io::Error::other)?;
        }
        ingress::reconcile_output(&port, &mut link.tx);
        if self.blocked.contains(&handle) && !matches!(port.output(), Output::Ready(_)) {
            self.blocked.remove(&handle);
        }
        if !port.is_closed() && !self.blocked.contains(&handle) {
            if port.prepare_output().is_err() {
                port.close();
            }
            match ingress::flush(
                &mut port,
                &mut link.tx,
                |tag| session.authorizes(tag, now, core.quic_execution()),
                |slot, datagram| socket.submit_datagram(slot, datagram),
            )? {
                Some(DatagramSubmission::Blocked) => {
                    self.blocked.insert(handle);
                }
                Some(DatagramSubmission::Submitted) => again = true,
                None | Some(DatagramSubmission::PathMtu) => {}
            }
        }
        if port.is_closing() {
            self.ingress
                .maintain_cids(&link.binding, &mut port, &mut link.aliases, now);
            self.closed(handle, session.installed.take(), events, core);
            app_deadline = None;
        }
        self.fenced(handle);
        if port.is_closed() {
            self.unlink(handle);
        } else {
            if port.has_output_authority() {
                self.protected.insert(handle);
            } else {
                self.protected.remove(&handle);
            }
            let again = again && !self.blocked.contains(&handle);
            let Some(link) = self.links.get(&handle) else {
                return Ok(());
            };
            if let Err(installed) = link.recycle(owner::Credit {
                port,
                session,
                again,
                app_deadline,
                reply,
            }) {
                self.closed(handle, installed, events, core);
                self.unlink(handle);
            }
        }
        Ok(())
    }

    fn unlink(&mut self, handle: ConnectionHandle) {
        if let Some(link) = self.links.remove(&handle) {
            self.pre_admission = self
                .pre_admission
                .saturating_sub(usize::from(link.pre_admission));
            link.binding.withdraw();
            for cid in link.aliases {
                self.ingress.retire_alias(&link.binding, cid);
            }
        }
        self.protected.remove(&handle);
        self.blocked.remove(&handle);
        self.fenced(handle);
    }

    fn closed(
        &mut self,
        handle: ConnectionHandle,
        installed: Option<Box<Installed>>,
        events: &mut VecDeque<ShardEvent>,
        core: &mut super::core::ShardCore,
    ) {
        let Some(identity) = self
            .links
            .get_mut(&handle)
            .and_then(|link| link.identity.take())
        else {
            return;
        };
        self.connections.remove(&identity.connection);
        if let Some(installed) = installed {
            installed.retire_publishers(core);
            installed.retire_receivers(core);
        } else {
            core.fence_lost_quic_owner(identity.connection, identity.transport, handle);
        }
        core.retire_quic_owner(identity.connection, identity.transport, handle);
        events.push_back(ShardEvent::ParticipantClosed {
            participant: identity.participant,
            connection_id: identity.connection,
        });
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
    fn new(serial: NonZeroU64) -> Self {
        Self {
            serial,
            response: None,
            installed: None,
            admitted: false,
            denying: false,
            data_runnable: false,
        }
    }

    fn control(&mut self, control: Control) {
        let installed = &mut self.installed;
        match control {
            Control::Install(value) => {
                debug_assert!(installed.is_none());
                *installed = Some(value);
            }
            Control::Authorization(accepted) => {
                if let Some(renewal) = installed
                    .as_mut()
                    .and_then(|installed| installed.renewal.as_mut())
                    .filter(|renewal| !renewal.staged)
                {
                    renewal.result = Some(RenewResult {
                        request: renewal.request,
                        accepted,
                    });
                }
            }
            Control::PublicationCutoff { reference, success } => {
                if let Some(installed) = installed {
                    installed.publication_cutoff_result(reference, success);
                }
            }
            Control::NativeReady => {
                if let Some(installed) = installed {
                    installed.handoff.acknowledge_wakeup();
                }
            }
        }
    }

    fn authorizes(
        &self,
        authority: OutputAuthority,
        now: Instant,
        execution: &mut super::core::ShardExecution,
    ) -> bool {
        self.installed.as_ref().is_some_and(|installed| {
            installed.authorizes_output(self.serial, authority, now, execution)
        })
    }

    fn poll(
        &mut self,
        peer: &mut Association,
        now: Instant,
        transport_now: std::time::Instant,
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
            let input = peer.read_control(transport_now);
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
        let live = match peer.write_control(transport_now) {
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
