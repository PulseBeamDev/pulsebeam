use std::{
    collections::{BTreeMap, BTreeSet, HashMap, VecDeque},
    num::{NonZeroU16, NonZeroU64},
    task::Poll,
};

use pulsebeam_agent_quic::{
    data_bindings::FabricOffer,
    records::{Lease, PictureLossIndication, RenewResult, RtcpSenderReport},
    transport::DatagramAdmission,
};
use pulsebeam_runtime::{
    rt::{RunnableJoins, RunnableRetirement},
    sync::oneshot,
    time::Instant,
};

use super::{
    core::ShardCore,
    participants::QuicGrant,
    worker::{RenewalToken, ShardEvent},
};
use crate::{
    control::{
        api::creation::Delivery,
        native::{
            ExecutionAction, ExecutionCompletion, ExecutionDeferral,
            handoff::{EndpointHandoff, Fact, Opened, TransportResult},
        },
    },
    entity::{ConnectionId, ParticipantId},
    media::ChannelId,
    native_quic::{
        authority::{OutputGrants, ResourceGeneration, WireAuthority},
        bootstrap::{self, ConnectionHandle, NativeStart},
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

pub(crate) struct QuicShard {
    starts: mailbox::Receiver<NativeStart>,
    work: mailbox::Receiver<owner::FabricRequest>,
    joins: RunnableJoins<ConnectionHandle>,
    links: HashMap<ConnectionHandle, Link>,
    connections: HashMap<ConnectionId, ConnectionHandle>,
    protected: BTreeMap<ConnectionHandle, OutputGrants>,
    draining: BTreeSet<ConnectionHandle>,
    cutoff: Option<(HashMap<ConnectionHandle, u64>, oneshot::Sender<()>)>,
}

#[derive(Clone, Copy)]
struct InstallIdentity {
    connection: ConnectionId,
    participant: ParticipantId,
    transport: NodeTransportAddress,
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
        starts: mailbox::Receiver<NativeStart>,
        work: mailbox::Receiver<owner::FabricRequest>,
    ) -> Self {
        Self {
            starts,
            work,
            joins: RunnableJoins::default(),
            links: HashMap::new(),
            connections: HashMap::new(),
            protected: BTreeMap::new(),
            draining: BTreeSet::new(),
            cutoff: None,
        }
    }

    fn install(&mut self, core: &mut super::core::ShardCore, request: owner::Install) {
        let owner::Install {
            association,
            bootstrap,
            connection,
            participant,
            transport,
            handoff,
            grant,
            scope,
            ack,
        } = request;
        let accepted = !ack.is_closed()
            && self.links.get_mut(&association).is_some_and(|link| {
                if transport.shard() != core.shard_id()
                    || link.binding.bootstrap() != bootstrap
                    || link.identity.is_some()
                    || !link.is_redeeming()
                    || link.retiring
                    || !core.register_quic_owner(connection, transport, association, grant)
                {
                    return false;
                }
                let installed = Installed::new(connection, participant, transport, scope, handoff);
                if !link.install(installed) {
                    core.retire_quic_owner(connection, transport, association);
                    return false;
                }
                link.identity = Some(InstallIdentity {
                    connection,
                    participant,
                    transport,
                });
                #[cfg(feature = "sim")]
                if let Some(resident) = link.resident {
                    crate::sim_metrics::residence::admitted(connection, resident);
                }
                self.connections.insert(connection, association);
                true
            });
        tracing::trace!(target: crate::log::ADMISSION_REFINEMENT,
            event = "shard_install", candidate = %connection,
            shard = core.shard_id().index(), %transport, carrier = "quic",
            association = association.get(), accepted);
        let _ = ack.send(accepted);
    }

    pub fn retire(
        &mut self,
        connection: ConnectionId,
        transport: NodeTransportAddress,
    ) -> Option<oneshot::Receiver<()>> {
        let handle = self.connections.get(&connection).copied()?;
        let link = self.links.get_mut(&handle)?;
        if link
            .identity
            .is_none_or(|identity| identity.transport != transport)
        {
            return None;
        }
        if link.retirement.is_some() {
            return None;
        }
        let (retired, receipt) = oneshot::channel();
        link.retirement = Some(retired);
        let _ = link.stop();
        Some(receipt)
    }

    /// Wait only for offers that could still hold revoked application bytes.
    pub fn fence_output(
        &mut self,
        execution: &mut super::core::ShardExecution,
    ) -> Option<oneshot::Receiver<()>> {
        debug_assert!(self.cutoff.is_none());
        let now = Instant::now();
        let wall = execution.fabric_unix_time();
        let mut pending = HashMap::new();
        for (&handle, grants) in &self.protected {
            let Some(link) = self.links.get(&handle) else {
                continue;
            };
            if grants.entries().iter().any(|(tag, original)| {
                !wall.is_some_and(|wall| original.is_live_at(wall))
                    || link.installed.as_ref().is_none_or(|owner| {
                        owner.bind_output(handle, *tag, now, execution).is_none()
                    })
            }) {
                link.fence();
                pending.insert(handle, link.output.last_offer());
            }
        }
        if pending.is_empty() {
            return None;
        }
        let (done, receipt) = oneshot::channel();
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

    fn wake(&self, handle: ConnectionHandle) {
        if let Some(link) = self.links.get(&handle) {
            link.wake();
        }
    }

    pub async fn ready(&mut self) {
        let draining = &self.draining;
        let links = &self.links;
        pulsebeam_runtime::select! {
            true = self.starts.readable() => {},
            true = self.work.readable() => {},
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

    pub fn collect_starts(&mut self) {
        // The listener is pinned to this worker and cannot enqueue another
        // start until we yield. Adopt queued starts before servicing resident work.
        for _ in 0..bootstrap::MAX_PRE_ADMISSION {
            let Ok(NativeStart {
                handle,
                channels,
                registered,
                admission,
            }) = self.starts.try_recv()
            else {
                break;
            };
            let link = Link::from_channels(channels, admission);
            #[cfg(feature = "sim")]
            let link = {
                let mut link = link;
                link.resident = Some(registered.id());
                link
            };
            self.joins.track(handle, registered.into_join());
            self.links.insert(handle, link);
        }
    }

    pub fn poll(
        &mut self,
        now: Instant,
        events: &mut VecDeque<ShardEvent>,
        core: &mut super::core::ShardCore,
    ) -> std::io::Result<()> {
        while let Some(handle) = core.pop_ready_quic() {
            self.wake(handle);
        }
        for _ in 0..POLL_BUDGET {
            let Some((handle, retirement)) = self.joins.try_recv() else {
                break;
            };
            if let Some(link) = self.links.get_mut(&handle) {
                match retirement {
                    RunnableRetirement::Joined(Ok(())) => {}
                    RunnableRetirement::Joined(Err(error)) => {
                        tracing::warn!(%error, "QUIC owner execution ended");
                    }
                    RunnableRetirement::Lost => {
                        return Err(std::io::Error::other(
                            "QUIC owner lost its retirement receipt",
                        ));
                    }
                }
                if link.stop().is_some() {
                    self.draining.insert(handle);
                } else {
                    self.closed(handle, events, core);
                    self.unlink(handle)?;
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
            self.unlink(handle)?;
        }
        for _ in 0..POLL_BUDGET {
            let Ok(work) = self.work.try_recv() else {
                break;
            };
            match work {
                owner::FabricRequest::Install(install) => self.install(core, *install),
                owner::FabricRequest::Application(work) => {
                    self.service_fabric(now, events, core, work)?;
                }
            }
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
        if link.retiring {
            return Ok(());
        }
        if status.closed {
            let _ = link.stop();
            return Ok(());
        }
        if status.admitted {
            link.admission.admit();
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
            installed.apply_transport_results(handle, core);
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
        let grants = OutputGrants::new(grants);
        if !grants.is_empty() {
            self.protected.insert(handle, grants.clone());
        } else {
            self.protected.remove(&handle);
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
            let _ = link.stop();
        }
        Ok(())
    }

    fn unlink(&mut self, handle: ConnectionHandle) -> std::io::Result<()> {
        // Only the join path unlinks the owner. Outstanding writes can
        // outlive the owner and drain via `self.draining`.
        if self
            .links
            .get(&handle)
            .and_then(|link| link.output.observer())
            .is_some_and(|out| !out.is_settled())
        {
            return Err(std::io::Error::other(
                "QUIC unlinked before UDP disposition",
            ));
        }
        let retirement = self.links.remove(&handle).and_then(|link| {
            link.binding.withdraw();
            link.retirement
        });
        self.protected.remove(&handle);
        self.draining.remove(&handle);
        self.fenced(handle, None);
        if let Some(retired) = retirement {
            let _ = retired.send(());
        }
        Ok(())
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
        if link.retirement.is_none() {
            events.push_back(ShardEvent::ParticipantClosed {
                participant: identity.participant,
                connection_id: identity.connection,
            });
        }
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
    fn apply_transport_results(&mut self, association: ConnectionHandle, core: &mut ShardCore) {
        for _ in 0..POLL_BUDGET {
            match self.handoff.result() {
                Some(TransportResult::Authorization {
                    request,
                    revision,
                    expiry,
                }) => {
                    let renewal = self.renewal.as_mut().filter(|renewal| {
                        request == Some(renewal.request)
                            && !renewal.staged
                            && renewal.result.is_none()
                    });
                    if request.is_some() && renewal.is_none() {
                        continue;
                    }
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
                    // Install Fabric authority before making the wire ACK eligible.
                    if let Some(lease) = accepted.as_ref()
                        && !core.update_quic_grant(
                            self.connection,
                            self.transport,
                            association,
                            QuicGrant {
                                revision: lease.revision.get(),
                                expiry:
                                    pulsebeam_core::auth::AuthorizationExpiry::from_unix_seconds(
                                        lease.expires_unix_seconds.get(),
                                    ),
                            },
                        )
                    {
                        self.failed = true;
                        return;
                    }
                    if let Some(renewal) = renewal {
                        renewal.result = Some(RenewResult {
                            request: renewal.request,
                            accepted,
                        });
                    }
                }
                Some(TransportResult::PublicationCutoff { reference, success }) => {
                    self.publication_cutoff_result(reference, success);
                    if self.failed {
                        return;
                    }
                }
                None => break,
            }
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
                    request: revision,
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
