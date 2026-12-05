use std::{
    collections::{BTreeSet, HashMap, VecDeque},
    num::{NonZeroU16, NonZeroU64, NonZeroUsize},
    task::Poll,
};

use pulsebeam_agent_quic::{
    data_bindings::FabricOffer,
    records::{Lease, PictureLossIndication, RenewResult, RtcpSenderReport},
    transport::DatagramAdmission,
};
use pulsebeam_runtime::{
    rt::{RunnableJoins, RunnableRegistrar, RunnableRetirement, UdpPort, UdpWritePort},
    sync::oneshot,
    time::Instant,
};

use super::worker::{RenewalToken, ShardEvent};
use crate::{
    control::{
        api::creation::Delivery,
        controller::ControllerCommand,
        native::{
            ExecutionAction, ExecutionCompletion, ExecutionDeferral,
            handoff::{EndpointHandoff, Fact, Opened},
        },
    },
    entity::{ConnectionId, ParticipantId},
    id::ShardId,
    media::ChannelId,
    native_quic::{
        authority::{ResourceGeneration, WireAuthority},
        bootstrap::{self, Bootstrap, ConnectionHandle},
        owner, stream,
    },
    participant::signaling::{SignalingOutput, SignalingProgress},
    route::NodeTransportAddress,
};
use pulsebeam_queue as mailbox;

pub(crate) mod data;
mod link;
pub(crate) mod receivers;

use link::Link;

#[cfg(test)]
mod tests;

const CONTROL_CHANNEL: ChannelId = ChannelId::from_value(0);
const MAX_PENDING_ADMISSIONS: usize = 64;
const POLL_BUDGET: usize = 32;

#[derive(Clone, Copy)]
pub(crate) enum Feedback {
    Refresh(PictureLossIndication),
    SenderReport(RtcpSenderReport),
}

pub(crate) struct FeedbackOffer {
    pub(crate) binding: NonZeroU16,
    pub(crate) authority: OutputAuthority,
    pub(crate) body: Feedback,
    pub(crate) deadline: Instant,
}

pub(crate) struct FeedbackResult {
    pub(crate) offer: FeedbackOffer,
    pub(crate) result: Result<(), DatagramAdmission>,
}

#[derive(Default)]
pub(crate) struct ApplicationOutput {
    pub(crate) stream: Option<(stream::Record, OutputAuthority)>,
    pub(crate) receiver: Option<receivers::ReceiverWrite>,
    pub(crate) feedback: Option<FeedbackOffer>,
}

#[derive(Default)]
pub(crate) struct ApplicationProgress {
    pub(crate) stream: Option<(stream::Progress, Instant)>,
    pub(crate) receiver: Option<receivers::ReceiverWrite>,
    pub(crate) feedback: Option<FeedbackResult>,
}

struct ApplicationInput<'a> {
    serial: NonZeroU64,
    at: Instant,
    status: &'a owner::TransportStatus,
    response: Option<Delivery>,
    stream: Option<stream::Input>,
}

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
        ingress: Option<NonZeroU64>,
        reliable: bool,
    },
    SubscriberControl(crate::participant::data_fabric::SubscriberLease),
}

pub(super) struct QuicShard {
    home: ShardId,
    ingress: Bootstrap,
    socket: Option<UdpPort>,
    writer: Option<UdpWritePort<crate::participant::batcher::Handoff>>,
    controller: mailbox::Sender<ControllerCommand>,
    registration: Option<(RunnableRegistrar, usize)>,
    to_shard: mailbox::Sender<owner::FabricWork>,
    work: mailbox::Receiver<owner::FabricWork>,
    joins: RunnableJoins<ConnectionHandle>,
    links: HashMap<ConnectionHandle, Link>,
    connections: HashMap<ConnectionId, ConnectionHandle>,
    protected: BTreeSet<ConnectionHandle>,
    draining: BTreeSet<ConnectionHandle>,
    cutoff: Option<(HashMap<ConnectionHandle, u64>, oneshot::Sender<()>)>,
    pre_admission: usize,
}

#[derive(Clone, Copy)]
struct InstallIdentity {
    connection: ConnectionId,
    participant: ParticipantId,
    transport: NodeTransportAddress,
}

enum Control {
    Authorization(Option<Lease>),
    PublicationCutoff { reference: u64, success: bool },
    NativeReady,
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
    output: Option<PendingSignaling>,
    ingress_changed: bool,
    admissions: VecDeque<(u64, u64, OutputAuthority)>,
    data_control_staged: bool,
    renewal: Option<Renewal>,
    last_renewal: u64,
    failed: bool,
}

struct PendingSignaling {
    sequence: u64,
    cid: ChannelId,
    deadline: Instant,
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
            ingress_changed: false,
            admissions: VecDeque::new(),
            data_control_staged: false,
            renewal: None,
            last_renewal: 0,
            failed: false,
        }
    }
    fn stage_stream(
        &mut self,
        serial: NonZeroU64,
        core: &mut super::core::ShardCore,
    ) -> Result<Option<(stream::Record, OutputAuthority)>, ()> {
        let revision = self.output_revision(serial, core).ok_or(())?;
        let authority = OutputAuthority {
            revision,
            resource: OutputResource::Connection,
        };
        if self.output.is_some() || self.data_control_staged {
            return Ok(None);
        }
        if let Some(renewal) = self.renewal.as_mut() {
            if renewal.staged {
                return Ok(None);
            }
            if let Some(result) = renewal.result.take() {
                renewal.staged = true;
                return Ok(Some((stream::Record::Renew(result), authority)));
            }
        }
        if let Some(SignalingOutput {
            sequence,
            cid,
            bytes,
            deadline,
        }) = self.handoff.output()
        {
            self.output = Some(PendingSignaling {
                sequence,
                cid,
                deadline,
            });
            return Ok(Some((stream::Record::State(bytes), authority)));
        }
        let control = self
            .next_data_control(serial, core)
            .map(|(frame, authority)| {
                self.data_control_staged = true;
                (stream::Record::Data(frame), authority)
            });
        Ok(control)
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

    #[cfg(test)]
    fn authorizes_output(
        &self,
        serial: NonZeroU64,
        authority: OutputAuthority,
        now: Instant,
        execution: &mut super::core::ShardExecution,
    ) -> bool {
        let Some(now_unix) = execution.fabric_unix_time() else {
            return false;
        };
        self.bind_output(serial, authority, now, execution)
            .is_some_and(|grant| grant.is_live_at(now_unix))
    }

    fn bind_output(
        &self,
        serial: NonZeroU64,
        authority: OutputAuthority,
        now: Instant,
        execution: &mut super::core::ShardExecution,
    ) -> Option<WireAuthority> {
        if self.failed
            || self.handoff.execution_stopped()
            || self
                .output
                .as_ref()
                .is_some_and(|output| now >= output.deadline)
        {
            return None;
        }
        let connection = execution
            .quic_connection_authority(self.connection, self.transport, serial, authority.revision)?
            .clone();
        let owner = execution.quic_output_owner(self.transport)?;
        let mut grant = WireAuthority {
            connection,
            execution: self.handoff.execution_authority(),
            resource: None,
            delivery: None,
            subscriber_control: None,
        };
        match authority.resource {
            OutputResource::Connection => {}
            OutputResource::Publisher { source, sequence } => {
                if !execution.fabric_publisher_authorized(owner, source) {
                    return None;
                }
                grant.resource = Some(self.publisher_wire_authority(source, sequence)?.clone());
            }
            OutputResource::Subscriber {
                reference,
                sequence,
                branch,
                ingress,
                reliable,
            } => {
                if !execution.quic_rtp_branch_live(branch, owner)
                    || (reliable && !execution.quic_receiver_output_live(owner, branch, None))
                {
                    return None;
                }
                grant.resource = Some(
                    self.subscriber_wire_authority(branch, Some((reference, sequence)))?
                        .clone(),
                );
                grant.delivery = Some(execution.quic_delivery_authority(branch, owner, ingress)?);
            }
            OutputResource::SubscriberControl(lease) => {
                if !execution.quic_rtp_branch_live(lease.branch, owner)
                    || !execution.quic_receiver_output_live(owner, lease.branch, Some(lease))
                {
                    return None;
                }
                grant.resource = Some(self.subscriber_wire_authority(lease.branch, None)?.clone());
                grant.subscriber_control =
                    Some(execution.quic_control_delivery_authority(lease.branch, owner)?);
            }
        }
        Some(grant)
    }
}

impl QuicShard {
    pub fn new(
        home: ShardId,
        ingress: Bootstrap,
        controller: mailbox::Sender<ControllerCommand>,
        registration: Option<(RunnableRegistrar, usize)>,
    ) -> Self {
        let (to_shard, work) = mailbox::bounded(
            NonZeroUsize::new(bootstrap::MAX_CONNECTIONS).unwrap_or(NonZeroUsize::MIN),
        );
        Self {
            home,
            ingress,
            socket: None,
            writer: None,
            controller,
            registration,
            to_shard,
            work,
            joins: RunnableJoins::default(),
            links: HashMap::new(),
            connections: HashMap::new(),
            protected: BTreeSet::new(),
            draining: BTreeSet::new(),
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
            || !link.is_redeeming()
            || link.retiring
        {
            return false;
        }
        let identity = InstallIdentity {
            connection: installed.connection,
            participant: installed.participant,
            transport: installed.transport,
        };
        if !link.install(installed) {
            return false;
        }
        link.identity = Some(identity);
        #[cfg(feature = "sim")]
        if let Some(resident) = link.resident {
            crate::sim_metrics::residence::admitted(identity.connection, resident);
        }
        self.connections.insert(identity.connection, serial);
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
        #[cfg(feature = "sim")]
        crate::sim_metrics::residence::retired(connection);
        link.identity = None;
        link.retiring = true;
        link.binding.withdraw();
        link.fence();
    }

    /// Revoke delegated images and wait for those physical dispositions before
    /// applying the protocol fence and acknowledging the cutoff.
    pub fn fence_output(&mut self) -> Option<oneshot::Receiver<()>> {
        if self.protected.is_empty() {
            return None;
        }
        debug_assert!(self.cutoff.is_none());
        let (done, receipt) = oneshot::channel();
        let pending = self
            .protected
            .iter()
            .filter_map(|handle| {
                let link = self.links.get(handle)?;
                link.fence();
                Some((*handle, link.output.last_offer()))
            })
            .collect();
        self.cutoff = Some((pending, done));
        Some(receipt)
    }

    fn fenced(&mut self, handle: ConnectionHandle, applied: Option<u64>) {
        if let Some((pending, _)) = &mut self.cutoff {
            if let Some(attempt) = applied
                && pending.get(&handle).is_some_and(|last| attempt <= *last)
            {
                return;
            }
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
        if link.retiring {
            return false;
        }
        let Some(installed) = link.installed.as_mut() else {
            return false;
        };
        installed.control(control);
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

    pub fn bind_socket(
        &mut self,
        socket: UdpPort,
        writer: Option<UdpWritePort<crate::participant::batcher::Handoff>>,
    ) {
        self.socket = Some(socket);
        self.writer = writer;
    }

    pub fn write_interest(&self) -> Option<UdpPort> {
        self.socket.filter(|_| self.ingress.wants_write())
    }

    pub async fn ready(&mut self) {
        let draining = &self.draining;
        let links = &self.links;
        pulsebeam_runtime::select! {
            _ = self.work.readable() => {},
            () = self.joins.readable() => {},
            () = std::future::poll_fn(|cx| {
                for handle in draining {
                    if let Some(observer) = links.get(handle).and_then(|link| link.output.observer())
                        && observer.poll_disposition(cx).is_ready()
                    {
                        return Poll::Ready(());
                    }
                }
                Poll::Pending
            }) => {},
        }
    }

    pub fn receive(
        &mut self,
        recipient: pulsebeam_runtime::rt::Recipient,
        target: crate::quic_routes::Target,
        datagram: pulsebeam_udp::ReceivedDatagram<'_>,
        now: Instant,
    ) {
        let accept = self.registration.is_some()
            && self.writer.is_some()
            && self.links.len() < bootstrap::MAX_CONNECTIONS
            && self.pre_admission < bootstrap::MAX_PRE_ADMISSION;
        let Some(started) = self
            .ingress
            .receive(recipient, target, datagram, now, accept)
        else {
            return;
        };
        let (Some((registrar, worker)), Some(writer)) = (&self.registration, &self.writer) else {
            return;
        };
        let bootstrap::Started(handle, ref aliases, _) = started;
        let Ok(inbox) = aliases.binding().ingress().install_inbox() else {
            return;
        };
        if !aliases.publish_initial(now) {
            return;
        }
        let (channels, runnable) = owner::Owner::pair(
            started,
            self.to_shard.clone(),
            inbox,
            writer.clone(),
            self.home,
            self.controller.clone(),
        );
        let Ok(registered) = registrar.try_register_on(*worker, runnable) else {
            return;
        };
        let link = Link::from_channels(channels);
        #[cfg(feature = "sim")]
        let link = {
            let mut link = link;
            link.resident = Some(registered.id());
            link
        };
        self.joins.track(handle, registered.into_join());
        self.links.insert(handle, link);
        self.pre_admission = self.pre_admission.saturating_add(1);
    }

    pub fn poll(
        &mut self,
        now: Instant,
        events: &mut VecDeque<ShardEvent>,
        core: &mut super::core::ShardCore,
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
            if let Some(link) = self.links.get_mut(&handle) {
                if let RunnableRetirement::Joined(Err(error)) = retirement {
                    tracing::warn!(%error, "QUIC owner execution ended");
                }
                link.retiring = true;
                link.binding.withdraw();
                if link.output.fence().is_some() {
                    self.draining.insert(handle);
                } else {
                    self.closed(handle, events, core);
                    self.unlink(handle);
                }
            }
        }
        let mut settled = arrayvec::ArrayVec::<_, POLL_BUDGET>::new();
        for &handle in &self.draining {
            let Some(output) = self
                .links
                .get(&handle)
                .and_then(|link| link.output.observer())
            else {
                return Err(std::io::Error::other("missing retiring QUIC writer"));
            };
            if output.is_lost() {
                return Err(std::io::Error::other(
                    "retiring QUIC writer lost its disposition",
                ));
            }
            if output.is_settled() {
                settled.push(handle);
                if settled.is_full() {
                    break;
                }
            }
        }
        for handle in settled {
            self.closed(handle, events, core);
            self.unlink(handle);
        }
        for _ in 0..POLL_BUDGET {
            let Ok(work) = self.work.try_recv() else {
                break;
            };
            self.service_fabric(now, events, core, work)?;
        }
        while let Some(handle) = core.pop_ready_quic() {
            self.wake(handle);
        }
        Ok(())
    }

    fn service_fabric(
        &mut self,
        now: Instant,
        events: &mut VecDeque<ShardEvent>,
        core: &mut super::core::ShardCore,
        owner::FabricWork {
            handle,
            response,
            datagrams,
            datagram_work,
            input,
            progress,
            status,
        }: owner::FabricWork,
    ) -> std::io::Result<()> {
        let Some(link) = self.links.get_mut(&handle) else {
            return Ok(());
        };
        if link.retiring || status.closed {
            self.closed(handle, events, core);
            self.unlink(handle);
            return Ok(());
        }
        if status.admitted && std::mem::take(&mut link.pre_admission) {
            self.pre_admission = self.pre_admission.saturating_sub(1);
        }
        if let Some(attempt) = status.applied {
            self.fenced(handle, Some(attempt));
        }
        let Some(link) = self.links.get_mut(&handle) else {
            return Ok(());
        };
        let Some(installed) = link.installed.as_mut() else {
            return Err(std::io::Error::other(
                "native Fabric request without installation",
            ));
        };
        let mut output = ApplicationOutput::default();
        let receiver_progress = progress
            .receiver
            .is_some_and(|write| installed.settle_receiver_write(write, core, now));
        let feedback_progress = progress
            .feedback
            .is_some_and(|result| installed.settle_feedback(result));
        let mut close = progress
            .stream
            .is_some_and(|(progress, at)| !installed.apply_stream_progress(progress, at));
        let mut runnable = datagram_work || receiver_progress || feedback_progress;
        if !close && !status.closing {
            if status.admitted {
                close = !installed.apply_fabric_receiver_changes(handle, core);
                if !close && !installed.failed && !installed.handoff.failed() {
                    installed.admit_datagrams(handle, datagrams, now, core);
                }
            }
            if !close {
                match installed.service_application(
                    ApplicationInput {
                        serial: handle,
                        at: now,
                        status: &status,
                        response,
                        stream: input,
                    },
                    events,
                    core,
                    &mut output,
                ) {
                    Ok(more) => runnable |= more,
                    Err(()) => close = true,
                }
            }
        }
        runnable |= !status.closing && !close && installed.handoff.commands_pending();
        let signaling_deadline = installed.output.as_ref().map(|output| output.deadline);
        let lifecycle_changed = std::mem::take(&mut installed.ingress_changed);
        let ingress = lifecycle_changed.then(|| installed.ingress_grants());
        let receiver_changes = installed.take_receiver_changes(lifecycle_changed);
        let datagram_budget = if close || installed.failed || installed.handoff.failed() {
            0
        } else {
            MAX_PENDING_ADMISSIONS.saturating_sub(installed.admissions.len())
        };
        if !status.authorities.is_empty()
            || output.stream.is_some()
            || output.receiver.is_some()
            || output.feedback.is_some()
        {
            self.protected.insert(handle);
        } else {
            self.protected.remove(&handle);
        }
        let permit = link.output.offer()?;
        let mut grants = Vec::new();
        let mut remember = |tag| {
            if !grants.iter().any(|(existing, _)| *existing == tag)
                && let Some(grant) = installed.bind_output(handle, tag, now, core.quic_execution())
            {
                grants.push((tag, grant));
            }
        };
        for tag in status.authorities {
            remember(tag);
        }
        if let Some((_, tag)) = &output.stream {
            remember(*tag);
        }
        if let Some(write) = &output.receiver {
            remember(write.authority());
        }
        if let Some(feedback) = &output.feedback {
            remember(feedback.authority);
        }
        if !link.deliver_fabric(owner::FabricCompletion {
            output,
            close,
            ingress,
            receiver_changes,
            datagram_budget,
            signaling_deadline,
            runnable,
            ack_cutoff: self
                .cutoff
                .as_ref()
                .is_some_and(|(pending, _)| pending.contains_key(&handle)),
            permit,
            grants,
        }) {
            self.closed(handle, events, core);
            self.unlink(handle);
        }
        Ok(())
    }

    fn unlink(&mut self, handle: ConnectionHandle) {
        if let Some(link) = self.links.remove(&handle) {
            self.pre_admission = self
                .pre_admission
                .saturating_sub(usize::from(link.pre_admission));
            link.binding.withdraw();
        }
        self.protected.remove(&handle);
        self.draining.remove(&handle);
        self.fenced(handle, None);
    }

    fn closed(
        &mut self,
        handle: ConnectionHandle,
        events: &mut VecDeque<ShardEvent>,
        core: &mut super::core::ShardCore,
    ) {
        let Some(link) = self.links.get_mut(&handle) else {
            return;
        };
        let Some(identity) = link.identity.take() else {
            return;
        };
        let installed = link.installed.take();
        self.connections.remove(&identity.connection);
        #[cfg(feature = "sim")]
        crate::sim_metrics::residence::retired(identity.connection);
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
    fn admit_datagrams(
        &mut self,
        serial: NonZeroU64,
        datagrams: impl IntoIterator<Item = data::FabricInput>,
        now: Instant,
        core: &mut super::core::ShardCore,
    ) {
        let Some(revision) = self.output_revision(serial, core) else {
            return;
        };
        let Some(publisher) = core.quic_owner_handle(self.transport) else {
            return;
        };
        for datagram in datagrams {
            if self.admissions.len() >= MAX_PENDING_ADMISSIONS {
                break;
            }
            if let Some((reference, unit_seq)) = datagram.admit(core, publisher, serial, now)
                && let Some(resource) = self.publisher_authority(reference)
            {
                let admission = (reference, unit_seq, OutputAuthority { revision, resource });
                if !self.admissions.contains(&admission) {
                    self.admissions.push_back(admission);
                }
            }
        }
    }
}

impl Installed {
    fn control(&mut self, control: Control) {
        match control {
            Control::Authorization(accepted) => {
                if let Some(renewal) = self.renewal.as_mut().filter(|renewal| !renewal.staged) {
                    renewal.result = Some(RenewResult {
                        request: renewal.request,
                        accepted,
                    });
                }
            }
            Control::PublicationCutoff { reference, success } => {
                self.publication_cutoff_result(reference, success)
            }
            Control::NativeReady => self.handoff.acknowledge_wakeup(),
        }
    }

    fn apply_stream_progress(&mut self, progress: stream::Progress, at: Instant) -> bool {
        match progress {
            stream::Progress::Idle => false,
            stream::Progress::Opened(fabric) => {
                if self.peer_fabric.is_some() {
                    return false;
                }
                self.peer_fabric = Some(fabric);
                self.handoff.opened(Opened {
                    channel: CONTROL_CHANNEL,
                    at,
                })
            }
            stream::Progress::State => self.output.take().is_some_and(|output| {
                self.handoff.progress(SignalingProgress {
                    sequence: output.sequence,
                    cid: output.cid,
                    at,
                })
            }),
            stream::Progress::Renew => self.renewal.take().is_some_and(|renewal| renewal.staged),
            stream::Progress::Data => std::mem::take(&mut self.data_control_staged),
        }
    }

    fn service_application(
        &mut self,
        ApplicationInput {
            serial,
            at: now,
            status,
            response,
            stream: input,
        }: ApplicationInput<'_>,
        events: &mut VecDeque<ShardEvent>,
        core: &mut super::core::ShardCore,
        output: &mut ApplicationOutput,
    ) -> Result<bool, ()> {
        if self.failed
            || self.handoff.failed()
            || self
                .output
                .as_ref()
                .is_some_and(|output| now >= output.deadline)
        {
            return Err(());
        }
        if !status.application_ready {
            return Ok(false);
        }
        if let Some(reply) = response {
            let revision = self.output_revision(serial, core).ok_or(())?;
            output.stream = Some((
                stream::Record::Admit(reply),
                OutputAuthority {
                    revision,
                    resource: OutputResource::Connection,
                },
            ));
            return Ok(false);
        }
        if !status.admitted {
            return Ok(false);
        }
        if let Some(command) = self.handoff.command() {
            self.ingress_changed = true;
            if !self.execute(serial, command.into_action(), core, events) {
                return Err(());
            }
        }
        let mut runnable = input.is_some();
        match input {
            None => {}
            Some(stream::Input::State(body)) => {
                if !self.handoff.input(body) {
                    return Err(());
                }
            }
            Some(stream::Input::Data(control)) => {
                if let Some(pulsebeam_proto::state::native_data_control::Endpoint::Publisher(
                    frame,
                )) = control.endpoint
                {
                    self.receive_publisher_control(serial, frame, core, now);
                } else {
                    core.receive_quic_data_control(
                        self.connection,
                        self.transport,
                        serial,
                        control,
                        now,
                    );
                }
            }
            Some(stream::Input::Renew { revision, token }) => {
                if self.renewal.is_some() || self.last_renewal >= revision.get() {
                    return Err(());
                }
                self.last_renewal = revision.get();
                self.renewal = Some(Renewal {
                    request: revision,
                    result: None,
                    staged: false,
                });
                events.push_back(ShardEvent::RenewAuthorization {
                    participant: self.participant,
                    connection_id: self.connection,
                    token: RenewalToken(token),
                });
            }
        }
        output.stream = self.stage_stream(serial, core)?;
        if status.datagram_writable {
            runnable |= self.stage_publisher_refresh(serial, core, now, output);
            if output.feedback.is_none() {
                runnable |= self.stage_receiver_output(serial, core, now, output);
            }
        }
        Ok(runnable)
    }
}
