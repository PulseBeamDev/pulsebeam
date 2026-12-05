#![deny(clippy::arithmetic_side_effects)]
#![deny(clippy::manual_find, clippy::manual_flatten)]

use std::collections::{HashSet, VecDeque};

use crate::entity::{ConnectionId, PublicationKey};
use crate::id::ShardId;
use crate::route::fabric::{
    LiveRelayChange, NetworkDataExpectation, OrderedReceiverPermit, ShardDataReady,
};
use crate::route::{NodeRouteAddress, NodeTransportAddress};
use crate::shard::worker::RtcPredecessor;
use pulsebeam_queue as mailbox;
use pulsebeam_runtime::sync::oneshot;

pub(crate) type RtcInstallReceipt = (ConnectionId, NodeTransportAddress, Option<usize>);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CompiledRoute {
    pub address: NodeRouteAddress,
    pub tx: pulsebeam_link::LinkTx<crate::shard::worker::ShardFrame>,
    pub clock_origin: pulsebeam_runtime::time::Instant,
}

impl CompiledRoute {
    pub(crate) fn targets_local_route(&self) -> bool {
        self.tx.local_delivery_tag() == Some(crate::link::delivery_tag(self.address))
    }
}

#[derive(Debug)]
pub(crate) struct LocalFeedbackUpdate {
    pub source: PublicationSource,
    pub origin: LinkRouteAttempt,
    pub route: Option<CompiledRoute>,
}

#[derive(Debug, Clone)]
pub(crate) enum NetworkReverseChange {
    Install(CompiledRoute),
    Withdraw(CompiledRoute),
}

#[derive(Debug, Clone)]
pub(crate) struct NetworkReverseUpdate {
    pub owner: NodeRouteAddress,
    pub change: NetworkReverseChange,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReceiverChange {
    Install(ConnectionId),
    Withdraw(ConnectionId),
}

impl ReceiverChange {
    fn connection(self) -> ConnectionId {
        match self {
            Self::Install(connection) | Self::Withdraw(connection) => connection,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReceiverUpdate {
    pub source: PublicationSource,
    pub receiver_changes: Vec<ReceiverChange>,
    // Commit both changes before notifying the publisher so a receiver handoff
    // cannot temporarily deactivate native RTP.
    pub remote_demand_change: Option<bool>,
}

impl ReceiverUpdate {
    #[cfg(test)]
    pub(crate) fn install(
        source: PublicationSource,
        receivers: impl IntoIterator<Item = ConnectionId>,
    ) -> Self {
        Self {
            source,
            receiver_changes: receivers.into_iter().map(ReceiverChange::Install).collect(),
            remote_demand_change: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn withdraw(
        source: PublicationSource,
        receivers: impl IntoIterator<Item = ConnectionId>,
    ) -> Self {
        Self {
            source,
            receiver_changes: receivers
                .into_iter()
                .map(ReceiverChange::Withdraw)
                .collect(),
            remote_demand_change: None,
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.receiver_changes.is_empty() && self.remote_demand_change.is_none()
    }

    pub(crate) fn is_valid(&self) -> bool {
        let mut seen = HashSet::with_capacity(self.receiver_changes.len());
        self.receiver_changes
            .iter()
            .all(|change| seen.insert(change.connection()))
    }
}

pub(crate) use crate::route::LinkRouteAttempt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LinkRouteSpec {
    pub attempt: LinkRouteAttempt,
    pub publication: PublicationKey,
    pub kind: crate::link::ReceiveKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct InstalledLinkRoute {
    pub target: LinkRouteSpec,
    pub address: NodeRouteAddress,
}

#[derive(Debug)]
pub(crate) struct InstallLinkRoute {
    pub target: LinkRouteSpec,
    pub applied: oneshot::Sender<InstalledLinkRoute>,
}

#[allow(
    clippy::large_enum_variant,
    reason = "shard updates are control-plane messages and runtime state stays inline"
)]
#[derive(Debug, Clone)]
pub(crate) enum WorkerMediaInstall {
    Receiver {
        binding: crate::route::fabric::WorkerMediaRelation,
        encoding: Option<crate::route::fabric::RtpSourceEncoding>,
        emission: crate::route::fabric::local::Emission,
        replica: Option<pulsebeam_fabric::media::worker::Replica>,
        control: crate::route::fabric::WorkerMediaControl,
    },
    Sender {
        binding: crate::route::fabric::WorkerMediaRelation,
        group: Option<pulsebeam_fabric::media::worker::PreparedMediaGroup>,
        control: crate::route::fabric::WorkerMediaControl,
    },
}

impl WorkerMediaInstall {
    pub(crate) fn shard(&self) -> ShardId {
        match self {
            Self::Receiver { binding, .. } => binding.destination,
            Self::Sender { binding, .. } => binding.origin,
        }
    }
}

#[derive(Debug)]
pub(crate) struct RetireWorkerMedia {
    pub retirement: crate::route::fabric::WorkerMediaRetirement,
    pub owner: crate::route::fabric::WorkerMediaOwner,
}

impl RetireWorkerMedia {
    pub(crate) fn shard(&self) -> ShardId {
        use crate::route::fabric::WorkerMediaOwner;
        match self.owner {
            WorkerMediaOwner::Sender => self.retirement.binding.origin,
            WorkerMediaOwner::Receiver => self.retirement.binding.destination,
        }
    }
}

#[derive(Debug)]
pub(crate) struct ObserveNetworkDataExpectation {
    pub notice: NetworkDataExpectation,
    pub result: oneshot::Sender<bool>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct PublisherAnchor {
    pub publication: PublicationKey,
    pub connection: ConnectionId,
    pub incarnation: std::num::NonZeroU64,
    pub emission: crate::route::fabric::local::Emission,
}

impl PublisherAnchor {
    pub(crate) fn data_publisher(self) -> Option<crate::route::fabric::DataPublisher> {
        (self.emission == crate::route::fabric::local::Emission::DATA).then_some(
            crate::route::fabric::DataPublisher {
                publication: self.publication,
                connection: self.connection,
                incarnation: self.incarnation,
            },
        )
    }
}

impl From<crate::route::fabric::DataPublisher> for PublisherAnchor {
    fn from(publisher: crate::route::fabric::DataPublisher) -> Self {
        Self {
            publication: publisher.publication,
            connection: publisher.connection,
            incarnation: publisher.incarnation,
            emission: crate::route::fabric::local::Emission::DATA,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct PublisherPosition {
    pub sequence: u64,
    pub timing: Option<pulsebeam_clock::domain::Projection>,
    pub ladder: Option<crate::rtp::monitor::MeasuredTargetLadder>,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct PublisherInterest {
    pub publisher: PublisherAnchor,
    pub expires: pulsebeam_runtime::time::Instant,
}

#[derive(Debug)]
pub(crate) struct UpdatePublisherSend {
    pub change: crate::route::fabric::PublisherSendChange,
    pub result: oneshot::Sender<bool>,
}

#[derive(Debug)]
pub(crate) struct UpdateLiveRelay {
    pub change: LiveRelayChange,
    pub result: oneshot::Sender<bool>,
}

#[derive(Debug)]
pub(crate) struct TransportCutoff {
    pub target: RtcPredecessor,
    pub applied: oneshot::Sender<RtcPredecessor>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct PublicationHolder {
    pub shard: ShardId,
    pub publication: PublicationKey,
    pub publisher: ConnectionId,
}

impl PublicationHolder {
    pub(crate) fn source(self) -> PublicationSource {
        PublicationSource {
            publication: self.publication,
            publisher: self.publisher,
        }
    }
}

#[derive(Clone, Debug)]
#[allow(
    clippy::disallowed_types,
    reason = "share one monotonic physical drain counter across generations of an issued publication holder"
)]
pub(crate) struct PublicationResidence {
    pub holder: PublicationHolder,
    pub issued_at: u64,
    drained_through: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

impl PublicationResidence {
    pub(crate) fn new(holder: PublicationHolder, issued_at: u64) -> Self {
        Self {
            holder,
            issued_at,
            drained_through: Default::default(),
        }
    }

    pub(crate) fn is_drained(&self) -> bool {
        self.drained_through
            .load(std::sync::atomic::Ordering::Acquire)
            >= self.issued_at
    }

    pub(super) fn confirm_drained(&self, generation: u64) {
        debug_assert!(generation >= self.issued_at);
        self.drained_through
            .fetch_max(generation, std::sync::atomic::Ordering::Release);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct PublicationSource {
    pub publication: PublicationKey,
    pub publisher: ConnectionId,
}

impl From<&crate::track::Track> for PublicationSource {
    fn from(track: &crate::track::Track) -> Self {
        Self {
            publication: track.id(),
            publisher: track.meta().connection_id,
        }
    }
}

#[derive(Debug)]
pub(crate) struct WanTransitDemand {
    pub source: PublicationSource,
    pub enabled: bool,
}

#[derive(Debug)]
pub(crate) struct LinkRouteCutoff {
    pub target: LinkRouteAttempt,
    pub applied: oneshot::Sender<LinkRouteAttempt>,
}

#[derive(Debug)]
pub(crate) enum OrderedReceiverChange {
    Install(OrderedReceiverPermit),
    Withdraw(OrderedReceiverCutoff),
}

impl OrderedReceiverChange {
    fn target(&self) -> ShardDataReady {
        match self {
            Self::Install(permit) => permit.target(),
            Self::Withdraw(cutoff) => cutoff.target,
        }
    }
}

#[derive(Debug)]
pub(crate) struct OrderedReceiverCutoff {
    pub target: ShardDataReady,
    pub tracked: Option<OrderedReceiverPermit>,
    pub applied: Option<oneshot::Sender<ShardDataReady>>,
}

#[derive(Debug)]
pub(crate) struct ShardUpdate {
    pub shard: ShardId,
    pub generation: u64,
    pub participant_effects: Vec<(ConnectionId, crate::participant::ParticipantEffect)>,
    pub ordered_receivers: Vec<OrderedReceiverChange>,
    pub transport_alias_retirements: Vec<NodeTransportAddress>,
    pub participant_retirements: Vec<RtcPredecessor>,
    pub worker_media_installs: Vec<WorkerMediaInstall>,
    pub worker_media_retirements: Vec<RetireWorkerMedia>,
    pub receiver_updates: Vec<ReceiverUpdate>,
    pub local_feedback: Vec<LocalFeedbackUpdate>,
    pub network_feedback: Vec<NetworkReverseUpdate>,
    pub wan_transit: Vec<WanTransitDemand>,
    pub data_expectations: Vec<ObserveNetworkDataExpectation>,
    pub publisher_observations: Vec<crate::route::fabric::PublisherObservation>,
    pub publisher_interests: Vec<PublisherInterest>,
    pub repair_unavailable: Vec<crate::route::fabric::network_repair::Interest>,
    pub fabric_relays: Vec<UpdateLiveRelay>,
    pub publisher_sends: Vec<UpdatePublisherSend>,
    pub cutoff_bindings: Vec<pulsebeam_link::BindingCutoff>,
    pub cutoff_acks: Vec<pulsebeam_runtime::sync::oneshot::Sender<()>>,
    pub transport_cutoffs: Vec<TransportCutoff>,
    pub link_route_installs: Vec<InstallLinkRoute>,
    pub link_route_cutoffs: Vec<LinkRouteCutoff>,
    pub local_publication_installs: Vec<PublicationSource>,
    pub local_publication_ends: Vec<PublicationSource>,
    pub publication_mirrors: Vec<PublicationHolder>,
    pub publication_cutoffs: Vec<PublicationResidence>,
}

impl ShardUpdate {
    fn new(shard: ShardId, generation: u64) -> Self {
        Self {
            shard,
            generation,
            participant_effects: Vec::new(),
            ordered_receivers: Vec::new(),
            transport_alias_retirements: Vec::new(),
            participant_retirements: Vec::new(),
            worker_media_installs: Vec::new(),
            worker_media_retirements: Vec::new(),
            receiver_updates: Vec::new(),
            local_feedback: Vec::new(),
            network_feedback: Vec::new(),
            wan_transit: Vec::new(),
            data_expectations: Vec::new(),
            publisher_observations: Vec::new(),
            publisher_interests: Vec::new(),
            repair_unavailable: Vec::new(),
            fabric_relays: Vec::new(),
            publisher_sends: Vec::new(),
            cutoff_bindings: Vec::new(),
            cutoff_acks: Vec::new(),
            transport_cutoffs: Vec::new(),
            link_route_installs: Vec::new(),
            link_route_cutoffs: Vec::new(),
            local_publication_installs: Vec::new(),
            local_publication_ends: Vec::new(),
            publication_mirrors: Vec::new(),
            publication_cutoffs: Vec::new(),
        }
    }

    fn is_empty(&self) -> bool {
        self.participant_effects.is_empty()
            && self.ordered_receivers.is_empty()
            && self.transport_alias_retirements.is_empty()
            && self.participant_retirements.is_empty()
            && self.worker_media_installs.is_empty()
            && self.worker_media_retirements.is_empty()
            && self.receiver_updates.is_empty()
            && self.local_feedback.is_empty()
            && self.network_feedback.is_empty()
            && self.wan_transit.is_empty()
            && self.data_expectations.is_empty()
            && self.publisher_observations.is_empty()
            && self.publisher_interests.is_empty()
            && self.repair_unavailable.is_empty()
            && self.fabric_relays.is_empty()
            && self.publisher_sends.is_empty()
            && self.cutoff_bindings.is_empty()
            && self.cutoff_acks.is_empty()
            && self.transport_cutoffs.is_empty()
            && self.link_route_installs.is_empty()
            && self.link_route_cutoffs.is_empty()
            && self.local_publication_installs.is_empty()
            && self.local_publication_ends.is_empty()
            && self.publication_mirrors.is_empty()
            && self.publication_cutoffs.is_empty()
    }

    pub(crate) fn validate_for(&self, shard: ShardId, current_revision: u64) -> bool {
        self.shard == shard
            && self.generation > current_revision
            && self
                .worker_media_installs
                .iter()
                .all(|install| install.shard() == shard)
            && self
                .worker_media_retirements
                .iter()
                .all(|retirement| retirement.shard() == shard)
            && self
                .ordered_receivers
                .iter()
                .all(|change| change.target().binding.origin == shard)
            && self
                .transport_alias_retirements
                .iter()
                .all(|address| address.shard() == shard)
            && self
                .participant_retirements
                .iter()
                .all(|target| target.transport.shard() == shard)
            && self
                .transport_cutoffs
                .iter()
                .all(|cutoff| cutoff.target.transport.shard() == shard)
            && self
                .network_feedback
                .iter()
                .all(|feedback| feedback.owner.shard() == shard)
            && self
                .link_route_installs
                .iter()
                .all(|install| install.target.attempt.shard == shard)
            && self
                .link_route_cutoffs
                .iter()
                .all(|cutoff| cutoff.target.shard == shard)
            && self
                .publication_mirrors
                .iter()
                .all(|holder| holder.shard == shard)
            && self.publication_cutoffs.iter().all(|residence| {
                residence.holder.shard == shard && residence.issued_at <= self.generation
            })
            && self
                .data_expectations
                .iter()
                .all(|record| record.notice.parent.destination.shard() == shard)
            && self
                .publisher_observations
                .iter()
                .all(|observation| observation.route.shard == shard)
            && self
                .repair_unavailable
                .iter()
                .all(|interest| interest.parent.destination.shard() == shard)
            && self
                .fabric_relays
                .iter()
                .all(|update| update.change.route().input.destination.shard() == shard)
            && self
                .publisher_sends
                .iter()
                .all(|update| update.change.route().shard == shard)
    }
}

pub(crate) struct ShardUpdateWriter {
    shard: ShardId,
    tx: mailbox::Sender<Box<ShardUpdate>>,
    staged: Option<Box<ShardUpdate>>,
    published_through: u64,
    backlog: VecDeque<Box<ShardUpdate>>,
    closed: bool,
}

impl ShardUpdateWriter {
    pub(crate) fn is_closed(&self) -> bool {
        self.closed
    }

    pub(crate) fn stage_local_feedback(&mut self, generation: u64, feedback: LocalFeedbackUpdate) {
        let commit = self
            .staged
            .get_or_insert_with(|| Box::new(ShardUpdate::new(self.shard, generation)));
        if commit.generation != generation {
            pulsebeam_runtime::fatal!("local feedback must target its shard generation");
        }
        commit.local_feedback.push(feedback);
    }

    pub(crate) fn stage_network_feedback(
        &mut self,
        generation: u64,
        feedback: NetworkReverseUpdate,
    ) {
        let commit = self
            .staged
            .get_or_insert_with(|| Box::new(ShardUpdate::new(self.shard, generation)));
        if commit.generation != generation || feedback.owner.shard() != self.shard {
            pulsebeam_runtime::fatal!("network feedback must target its shard generation");
        }
        commit.network_feedback.push(feedback);
    }

    pub(crate) fn stage_live_relay(
        &mut self,
        generation: u64,
        change: LiveRelayChange,
    ) -> oneshot::Receiver<bool> {
        let commit = self
            .staged
            .get_or_insert_with(|| Box::new(ShardUpdate::new(self.shard, generation)));
        if commit.generation != generation || change.route().input.destination.shard() != self.shard
        {
            pulsebeam_runtime::fatal!("a Fabric relay update must target its shard generation");
        }
        let (result, receipt) = oneshot::channel();
        commit
            .fabric_relays
            .push(UpdateLiveRelay { change, result });
        receipt
    }

    pub(crate) fn stage_publisher_send(
        &mut self,
        generation: u64,
        change: crate::route::fabric::PublisherSendChange,
    ) -> oneshot::Receiver<bool> {
        let commit = self
            .staged
            .get_or_insert_with(|| Box::new(ShardUpdate::new(self.shard, generation)));
        if commit.generation != generation || change.route().shard != self.shard {
            pulsebeam_runtime::fatal!("a DATA publisher send must target its shard generation");
        }
        let (result, receipt) = oneshot::channel();
        commit
            .publisher_sends
            .push(UpdatePublisherSend { change, result });
        receipt
    }

    pub(crate) fn stage_publisher_interest(
        &mut self,
        generation: u64,
        interest: PublisherInterest,
    ) {
        let commit = self
            .staged
            .get_or_insert_with(|| Box::new(ShardUpdate::new(self.shard, generation)));
        if commit.generation != generation {
            pulsebeam_runtime::fatal!("a publisher interest must target its shard generation");
        }
        commit.publisher_interests.push(interest);
    }

    pub(crate) fn published_through(&self) -> u64 {
        self.published_through
    }

    pub(crate) fn stage_unavailable_network_repair(
        &mut self,
        generation: u64,
        interest: crate::route::fabric::network_repair::Interest,
    ) {
        let commit = self
            .staged
            .get_or_insert_with(|| Box::new(ShardUpdate::new(self.shard, generation)));
        if commit.generation != generation || interest.parent.destination.shard() != self.shard {
            pulsebeam_runtime::fatal!(
                "a network DATA repair outcome must target its shard generation"
            );
        }
        commit.repair_unavailable.push(interest);
    }

    pub(crate) fn stage_publisher_data_observation(
        &mut self,
        generation: u64,
        observation: crate::route::fabric::PublisherObservation,
    ) {
        let commit = self
            .staged
            .get_or_insert_with(|| Box::new(ShardUpdate::new(self.shard, generation)));
        if commit.generation != generation || observation.route.shard != self.shard {
            pulsebeam_runtime::fatal!(
                "a DATA publisher observation must target its shard generation"
            );
        }
        commit.publisher_observations.push(observation);
    }

    pub(crate) fn stage_network_data_expectation(
        &mut self,
        generation: u64,
        notice: NetworkDataExpectation,
    ) -> oneshot::Receiver<bool> {
        let commit = self
            .staged
            .get_or_insert_with(|| Box::new(ShardUpdate::new(self.shard, generation)));
        if commit.generation != generation || notice.parent.destination.shard() != self.shard {
            pulsebeam_runtime::fatal!(
                "a network DATA expectation must target its shard generation"
            );
        }
        let (result, receipt) = oneshot::channel();
        commit
            .data_expectations
            .push(ObserveNetworkDataExpectation { notice, result });
        receipt
    }

    pub(crate) fn stage_cutoff(
        &mut self,
        generation: u64,
    ) -> pulsebeam_runtime::sync::oneshot::Receiver<()> {
        let commit = self
            .staged
            .get_or_insert_with(|| Box::new(ShardUpdate::new(self.shard, generation)));
        if commit.generation != generation {
            pulsebeam_runtime::fatal!("a cutoff fence must have its own shard generation");
        }
        let (tx, rx) = oneshot::channel();
        commit.cutoff_acks.push(tx);
        rx
    }

    pub(crate) fn stage_transport_cutoff(
        &mut self,
        generation: u64,
        target: RtcPredecessor,
    ) -> oneshot::Receiver<RtcPredecessor> {
        let commit = self
            .staged
            .get_or_insert_with(|| Box::new(ShardUpdate::new(self.shard, generation)));
        if commit.generation != generation || target.transport.shard() != self.shard {
            pulsebeam_runtime::fatal!(
                "transport cutoff must target the generation and transport owner"
            );
        }
        let (applied, receipt) = oneshot::channel();
        commit
            .transport_cutoffs
            .push(TransportCutoff { target, applied });
        receipt
    }

    pub(crate) fn stage_ordered_receiver_install(
        &mut self,
        generation: u64,
        permit: OrderedReceiverPermit,
    ) {
        self.stage_ordered_receiver_change(generation, OrderedReceiverChange::Install(permit));
    }

    fn stage_ordered_receiver_change(&mut self, generation: u64, change: OrderedReceiverChange) {
        let commit = self
            .staged
            .get_or_insert_with(|| Box::new(ShardUpdate::new(self.shard, generation)));
        if commit.generation != generation || change.target().binding.origin != self.shard {
            pulsebeam_runtime::fatal!("ordered receiver change must target its shard generation");
        }
        commit.ordered_receivers.push(change);
    }

    pub(crate) fn stage_ordered_receiver_cutoff(
        &mut self,
        generation: u64,
        target: ShardDataReady,
        tracked: Option<OrderedReceiverPermit>,
        require_receipt: bool,
    ) -> Option<oneshot::Receiver<ShardDataReady>> {
        if tracked
            .as_ref()
            .is_some_and(|proof| proof.target() != target)
        {
            pulsebeam_runtime::fatal!("ordered receiver cutoff must match its issued branch");
        }
        let (applied, receipt) = if require_receipt {
            let (applied, receipt) = oneshot::channel();
            (Some(applied), Some(receipt))
        } else {
            (None, None)
        };
        self.stage_ordered_receiver_change(
            generation,
            OrderedReceiverChange::Withdraw(OrderedReceiverCutoff {
                target,
                tracked,
                applied,
            }),
        );
        receipt
    }

    pub(crate) fn stage_local_publication_install(
        &mut self,
        generation: u64,
        source: PublicationSource,
    ) {
        let commit = self
            .staged
            .get_or_insert_with(|| Box::new(ShardUpdate::new(self.shard, generation)));
        if commit.generation != generation {
            pulsebeam_runtime::fatal!("publication install must use the current shard generation");
        }
        commit.local_publication_installs.push(source);
    }

    pub(crate) fn stage_publication_mirror(&mut self, generation: u64, holder: PublicationHolder) {
        let commit = self
            .staged
            .get_or_insert_with(|| Box::new(ShardUpdate::new(self.shard, generation)));
        if commit.generation != generation || holder.shard != self.shard {
            pulsebeam_runtime::fatal!(
                "publication mirror install must target its owner and generation"
            );
        }
        commit.publication_mirrors.push(holder);
    }

    pub(crate) fn stage_local_publication_end(&mut self, generation: u64, end: PublicationSource) {
        let commit = self
            .staged
            .get_or_insert_with(|| Box::new(ShardUpdate::new(self.shard, generation)));
        if commit.generation != generation {
            pulsebeam_runtime::fatal!(
                "local publication end must use the current shard generation"
            );
        }
        commit.local_publication_ends.push(end);
    }

    pub(crate) fn stage_wan_transit(
        &mut self,
        generation: u64,
        source: PublicationSource,
        enabled: bool,
    ) {
        let commit = self
            .staged
            .get_or_insert_with(|| Box::new(ShardUpdate::new(self.shard, generation)));
        if commit.generation != generation {
            pulsebeam_runtime::fatal!("WAN transit demand must use the current shard generation");
        }
        commit
            .wan_transit
            .push(WanTransitDemand { source, enabled });
    }

    pub(crate) fn stage_publication_cutoff(
        &mut self,
        generation: u64,
        residence: PublicationResidence,
    ) {
        let commit = self
            .staged
            .get_or_insert_with(|| Box::new(ShardUpdate::new(self.shard, generation)));
        if commit.generation != generation {
            pulsebeam_runtime::fatal!(
                "publication withdrawal must use the current shard generation"
            );
        }
        commit.publication_cutoffs.push(residence);
    }

    pub(crate) fn stage_link_route_install(
        &mut self,
        generation: u64,
        target: LinkRouteSpec,
    ) -> oneshot::Receiver<InstalledLinkRoute> {
        let commit = self
            .staged
            .get_or_insert_with(|| Box::new(ShardUpdate::new(self.shard, generation)));
        if commit.generation != generation {
            pulsebeam_runtime::fatal!("a Link install must use the current shard generation");
        }
        let (applied, receipt) = oneshot::channel();
        commit
            .link_route_installs
            .push(InstallLinkRoute { target, applied });
        receipt
    }

    pub(crate) fn stage_link_route_cutoff(
        &mut self,
        generation: u64,
        target: LinkRouteAttempt,
        bindings: Vec<pulsebeam_link::BindingCutoff>,
    ) -> oneshot::Receiver<LinkRouteAttempt> {
        let commit = self
            .staged
            .get_or_insert_with(|| Box::new(ShardUpdate::new(self.shard, generation)));
        if commit.generation != generation {
            pulsebeam_runtime::fatal!("a Link cutoff must use the current shard generation");
        }
        let (applied, receipt) = oneshot::channel();
        commit.cutoff_bindings.extend(bindings);
        commit
            .link_route_cutoffs
            .push(LinkRouteCutoff { target, applied });
        receipt
    }

    pub(crate) fn stage_worker_media_install(
        &mut self,
        generation: u64,
        install: WorkerMediaInstall,
    ) {
        let commit = self
            .staged
            .get_or_insert_with(|| Box::new(ShardUpdate::new(self.shard, generation)));
        if commit.generation != generation || install.shard() != self.shard {
            pulsebeam_runtime::fatal!("worker-media install must target its shard generation");
        }
        commit.worker_media_installs.push(install);
    }

    pub(crate) fn stage_worker_media_retirement(
        &mut self,
        generation: u64,
        retirement: RetireWorkerMedia,
    ) {
        let commit = self
            .staged
            .get_or_insert_with(|| Box::new(ShardUpdate::new(self.shard, generation)));
        if commit.generation != generation || retirement.shard() != self.shard {
            pulsebeam_runtime::fatal!("worker-media retirement must target its shard generation");
        }
        commit.worker_media_retirements.push(retirement);
    }

    pub(crate) fn stage_transport_alias_retirement(
        &mut self,
        generation: u64,
        address: NodeTransportAddress,
    ) {
        let commit = self
            .staged
            .get_or_insert_with(|| Box::new(ShardUpdate::new(self.shard, generation)));
        if commit.generation != generation || address.shard() != self.shard {
            pulsebeam_runtime::fatal!(
                "transport alias retirement must target its shard generation"
            );
        }
        commit.transport_alias_retirements.push(address);
    }

    pub(crate) fn stage_participant_retirement(&mut self, generation: u64, target: RtcPredecessor) {
        let commit = self
            .staged
            .get_or_insert_with(|| Box::new(ShardUpdate::new(self.shard, generation)));
        if commit.generation != generation || target.transport.shard() != self.shard {
            pulsebeam_runtime::fatal!("participant retirement must target its shard generation");
        }
        commit.participant_retirements.push(target);
    }

    pub fn stage_participant_effect(
        &mut self,
        generation: u64,
        connection: ConnectionId,
        effect: crate::participant::ParticipantEffect,
    ) {
        let commit = self
            .staged
            .get_or_insert_with(|| Box::new(ShardUpdate::new(self.shard, generation)));
        if commit.generation != generation {
            pulsebeam_runtime::fatal!("a shard generation cannot mix participant effects");
        }
        commit.participant_effects.push((connection, effect));
    }

    pub fn stage_receiver_updates(&mut self, generation: u64, updates: Vec<ReceiverUpdate>) {
        if updates.is_empty() {
            return;
        }
        let commit = self
            .staged
            .get_or_insert_with(|| Box::new(ShardUpdate::new(self.shard, generation)));
        if commit.generation != generation {
            pulsebeam_runtime::fatal!("a shard generation cannot mix receiver update generations");
        }
        commit.receiver_updates.extend(updates);
    }

    pub fn publish(&mut self) -> Option<u64> {
        let commit = self.staged.take()?;
        if commit.is_empty() {
            return None;
        }
        let generation = commit.generation;
        self.published_through = generation;
        if self.closed || !self.flush_backlog() {
            self.backlog.push_back(commit);
            return None;
        }
        match self.tx.try_send(commit) {
            Ok(()) => Some(generation),
            Err(mailbox::TrySendError::Full(commit)) => {
                self.backlog.push_back(commit);
                Some(generation)
            }
            Err(mailbox::TrySendError::Closed(commit)) => {
                self.backlog.push_back(commit);
                self.closed = true;
                None
            }
        }
    }

    #[cfg(test)]
    pub fn enqueue(&mut self) -> Option<u64> {
        let commit = self.staged.take()?;
        if commit.is_empty() {
            return None;
        }
        let generation = commit.generation;
        self.backlog.push_back(commit);
        Some(generation)
    }

    pub fn flush_one(&mut self) -> bool {
        if self.closed {
            return false;
        }
        let Some(commit) = self.backlog.pop_front() else {
            return true;
        };
        match self.tx.try_send(commit) {
            Ok(()) => true,
            Err(mailbox::TrySendError::Full(commit)) => {
                self.backlog.push_front(commit);
                false
            }
            Err(mailbox::TrySendError::Closed(commit)) => {
                self.backlog.push_front(commit);
                self.closed = true;
                false
            }
        }
    }

    fn flush_backlog(&mut self) -> bool {
        if self.closed {
            return false;
        }
        while let Some(commit) = self.backlog.pop_front() {
            match self.tx.try_send(commit) {
                Ok(()) => {}
                Err(mailbox::TrySendError::Full(commit)) => {
                    self.backlog.push_front(commit);
                    return false;
                }
                Err(mailbox::TrySendError::Closed(commit)) => {
                    self.backlog.push_front(commit);
                    self.closed = true;
                    return false;
                }
            }
        }
        true
    }

    pub fn has_backlog(&self) -> bool {
        !self.backlog.is_empty()
    }
}

pub(crate) fn new_shard_update(
    shard: ShardId,
) -> (ShardUpdateWriter, mailbox::Receiver<Box<ShardUpdate>>) {
    let (tx, rx) = mailbox::bounded(
        const { core::num::NonZeroUsize::new(crate::shard::worker::SHARD_UPDATE_CAPACITY).unwrap() },
    );
    (
        ShardUpdateWriter {
            shard,
            tx,
            staged: None,
            published_through: 0,
            backlog: VecDeque::new(),
            closed: false,
        },
        rx,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn receiver_update() -> (PublicationSource, Vec<ReceiverUpdate>) {
        let publisher = ConnectionId::new();
        let publication = publisher.fixture_publication(crate::entity::TrackKind::Audio, "audio");
        let source = PublicationSource {
            publication,
            publisher,
        };
        let update = ReceiverUpdate::install(source, [ConnectionId::new()]);
        (source, vec![update])
    }

    #[test]
    fn one_track_has_at_most_one_entry_per_local_connection() {
        let receiver = crate::entity::ConnectionId::new();
        let (source, _) = receiver_update();
        let mut plan = ReceiverUpdate {
            source,
            receiver_changes: vec![
                ReceiverChange::Install(receiver),
                ReceiverChange::Withdraw(receiver),
            ],
            remote_demand_change: None,
        };
        assert!(!plan.is_valid());
        plan.receiver_changes.pop();
        assert!(plan.is_valid());
    }

    #[test]
    fn transit_and_receiver_changes_share_one_ordered_generation() {
        let shard = ShardId::new(1);
        let (mut writer, mut rx) = new_shard_update(shard);
        let (source, receiver_updates) = receiver_update();
        writer.stage_wan_transit(7, source, true);
        writer.stage_receiver_updates(7, receiver_updates);
        assert_eq!(writer.publish(), Some(7));

        let commit = rx.try_recv().unwrap();
        assert_eq!(commit.shard, shard);
        assert_eq!(commit.generation, 7);
        assert_eq!(commit.wan_transit.len(), 1);
        assert_eq!(commit.receiver_updates.len(), 1);
    }

    #[test]
    fn queued_generations_remain_in_order() {
        let shard = ShardId::new(0);
        let (mut writer, mut rx) = new_shard_update(shard);
        let (source, _) = receiver_update();
        for generation in 1..=(crate::shard::worker::SHARD_UPDATE_CAPACITY + 1) as u64 {
            writer.stage_local_publication_end(generation, source);
            assert_eq!(writer.publish(), Some(generation));
        }
        let fence_generation = (crate::shard::worker::SHARD_UPDATE_CAPACITY + 2) as u64;
        let mut cutoff = writer.stage_cutoff(fence_generation);
        assert_eq!(writer.publish(), None);
        assert!(matches!(
            cutoff.try_recv(),
            Err(pulsebeam_runtime::sync::oneshot::error::TryRecvError::Empty)
        ));
        for expected in 1..=crate::shard::worker::SHARD_UPDATE_CAPACITY as u64 {
            assert_eq!(rx.try_recv().unwrap().generation, expected);
        }
        assert!(writer.flush_one());
        assert_eq!(
            rx.try_recv().unwrap().generation,
            (crate::shard::worker::SHARD_UPDATE_CAPACITY + 1) as u64
        );
        assert!(writer.flush_one());
        let mut fence = rx.try_recv().unwrap();
        assert_eq!(fence.generation, fence_generation);
        assert!(matches!(
            cutoff.try_recv(),
            Err(pulsebeam_runtime::sync::oneshot::error::TryRecvError::Empty)
        ));
        for ack in fence.cutoff_acks.drain(..) {
            ack.send(()).unwrap();
        }
        assert_eq!(cutoff.try_recv(), Ok(()));
    }

    #[test]
    fn one_flush_attempt_never_drains_multiple_generations() {
        let shard = ShardId::new(0);
        let (mut writer, mut rx) = new_shard_update(shard);
        let (source, _) = receiver_update();
        writer.stage_wan_transit(1, source, true);
        assert_eq!(writer.enqueue(), Some(1));
        writer.stage_wan_transit(2, source, false);
        assert_eq!(writer.enqueue(), Some(2));

        assert!(writer.flush_one());
        assert_eq!(rx.try_recv().unwrap().generation, 1);
        assert!(writer.has_backlog());
        assert!(matches!(rx.try_recv(), Err(mailbox::TryRecvError::Empty)));

        assert!(writer.flush_one());
        assert_eq!(rx.try_recv().unwrap().generation, 2);
        assert!(!writer.has_backlog());
    }

    #[test]
    fn shard_update_validation_requires_new_owned_revision() {
        let shard = ShardId::new(2);
        let valid = ShardUpdate::new(shard, 4);
        assert!(valid.validate_for(shard, 3));
        assert!(!valid.validate_for(shard, 4));
        assert!(!valid.validate_for(ShardId::new(3), 3));
    }
}
