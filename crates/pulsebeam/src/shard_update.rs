#![deny(clippy::arithmetic_side_effects)]
#![deny(clippy::manual_find, clippy::manual_flatten)]

use std::collections::{HashSet, VecDeque};

use crate::entity::{ConnectionId, PublicationKey};
use crate::id::ShardId;
use crate::route::fabric::{
    LiveNetworkChild, LiveRelayChange, NetworkDataExpectation, OrderedReceiverPermit,
    ShardDataReady, network_repair::RepairChild,
};
use crate::route::{NodeRouteAddress, NodeTransportAddress};
use crate::shard::worker::RtcPredecessor;
use pulsebeam_queue as mailbox;
use pulsebeam_runtime::sync::oneshot;

pub(crate) type RtcInstallReceipt = (ConnectionId, NodeTransportAddress);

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

#[derive(Debug, Clone)]
pub(crate) enum NetworkReverseChange {
    Install(CompiledRoute),
    Withdraw(CompiledRoute),
}

#[derive(Debug, Clone)]
pub(crate) struct NetworkReverseUpdate {
    pub publication: PublicationKey,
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
    pub publication_id: PublicationKey,
    pub receiver_changes: Vec<ReceiverChange>,
    // Commit both changes before notifying the publisher so a receiver handoff
    // cannot temporarily deactivate native RTP.
    pub remote_demand_change: Option<bool>,
}

impl ReceiverUpdate {
    #[cfg(test)]
    pub(crate) fn install(
        publication_id: PublicationKey,
        receivers: impl IntoIterator<Item = ConnectionId>,
    ) -> Self {
        Self {
            publication_id,
            receiver_changes: receivers.into_iter().map(ReceiverChange::Install).collect(),
            remote_demand_change: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn withdraw(
        publication_id: PublicationKey,
        receivers: impl IntoIterator<Item = ConnectionId>,
    ) -> Self {
        Self {
            publication_id,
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
pub(crate) enum ShardUpdateOp {
    ExpectLocalFeedback {
        publication: PublicationKey,
        origin: LinkRouteAttempt,
    },
    InstallLocalFeedback {
        publication: PublicationKey,
        origin: LinkRouteAttempt,
        route: CompiledRoute,
    },
    UpdateNetworkReverse(NetworkReverseUpdate),
    InstallOrderedWorkerReceiver(OrderedReceiverPermit),
    RemoveOrderedWorkerReceiver(ShardDataReady),
    InstallWorkerMediaReceiver {
        binding: crate::route::fabric::WorkerMediaRelation,
        encoding: Option<crate::route::fabric::RtpSourceEncoding>,
        emission: crate::route::fabric::local::Emission,
        replica: Option<pulsebeam_fabric::media::worker::Replica>,
        control: crate::route::fabric::WorkerMediaControl,
    },
    InstallWorkerMediaSender {
        binding: crate::route::fabric::WorkerMediaRelation,
        group: Option<pulsebeam_fabric::media::worker::PreparedMediaGroup>,
        control: crate::route::fabric::WorkerMediaControl,
    },
    RetireWorkerMediaSender(crate::route::fabric::WorkerMediaRetirement),
    RetireWorkerMediaReceiver(crate::route::fabric::WorkerMediaRetirement),
    RetireTransport {
        address: NodeTransportAddress,
    },
    RemoveParticipant {
        connection: ConnectionId,
        address: NodeTransportAddress,
    },
}

#[derive(Debug)]
pub(crate) struct InstallNetworkChild<T> {
    pub child: T,
    pub lifetime: pulsebeam_link::BindingCutoff,
    pub result: oneshot::Sender<Option<T>>,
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

#[derive(Debug)]
pub(crate) struct SamplePublisherAnchor {
    pub publisher: PublisherAnchor,
    pub result: oneshot::Sender<Option<PublisherPosition>>,
}

#[derive(Debug)]
pub(crate) struct SampleViewerProjection {
    pub child: LiveNetworkChild,
    pub expires: pulsebeam_runtime::time::Instant,
    pub result: oneshot::Sender<crate::route::fabric::target_demand::Observation>,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct PublisherInterest {
    pub publisher: PublisherAnchor,
    pub expires: pulsebeam_runtime::time::Instant,
}

#[derive(Debug)]
pub(crate) struct LocateRelayRepair {
    pub lookup: crate::route::fabric::relay::PeerRepairLookup,
    pub result: oneshot::Sender<Option<crate::route::fabric::relay::LocatedRepair>>,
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PublicationSource {
    pub publication: PublicationKey,
    pub publisher: ConnectionId,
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
    pub lifecycle: Vec<ShardUpdateOp>,
    pub receiver_updates: Vec<ReceiverUpdate>,
    pub wan_transit: Vec<WanTransitDemand>,
    pub fabric_children: Vec<InstallNetworkChild<LiveNetworkChild>>,
    pub repair_children: Vec<InstallNetworkChild<RepairChild>>,
    pub media_repair_children:
        Vec<InstallNetworkChild<crate::route::fabric::network_repair::MediaRepairChild>>,
    pub data_expectations: Vec<ObserveNetworkDataExpectation>,
    pub publisher_observations: Vec<crate::route::fabric::PublisherObservation>,
    pub source_anchors: Vec<SamplePublisherAnchor>,
    pub viewer_projections: Vec<SampleViewerProjection>,
    pub publisher_interests: Vec<PublisherInterest>,
    pub repair_lookups: Vec<LocateRelayRepair>,
    pub repair_handoffs: Vec<crate::route::fabric::relay::PeerRepairHandoff>,
    pub repair_unavailable: Vec<crate::route::fabric::network_repair::Interest>,
    pub fabric_relays: Vec<UpdateLiveRelay>,
    pub publisher_sends: Vec<UpdatePublisherSend>,
    pub cutoff_bindings: Vec<pulsebeam_link::BindingCutoff>,
    pub cutoff_acks: Vec<pulsebeam_runtime::sync::oneshot::Sender<()>>,
    pub transport_cutoffs: Vec<TransportCutoff>,
    pub link_route_installs: Vec<InstallLinkRoute>,
    pub link_route_cutoffs: Vec<LinkRouteCutoff>,
    pub local_publication_ends: Vec<PublicationSource>,
    pub mirror_ends: Vec<PublicationSource>,
    pub publication_cutoffs: Vec<PublicationResidence>,
    pub ordered_receiver_cutoffs: Vec<OrderedReceiverCutoff>,
}

impl ShardUpdate {
    fn new(shard: ShardId, generation: u64) -> Self {
        Self {
            shard,
            generation,
            participant_effects: Vec::new(),
            lifecycle: Vec::new(),
            receiver_updates: Vec::new(),
            wan_transit: Vec::new(),
            fabric_children: Vec::new(),
            repair_children: Vec::new(),
            media_repair_children: Vec::new(),
            data_expectations: Vec::new(),
            publisher_observations: Vec::new(),
            source_anchors: Vec::new(),
            viewer_projections: Vec::new(),
            publisher_interests: Vec::new(),
            repair_lookups: Vec::new(),
            repair_handoffs: Vec::new(),
            repair_unavailable: Vec::new(),
            fabric_relays: Vec::new(),
            publisher_sends: Vec::new(),
            cutoff_bindings: Vec::new(),
            cutoff_acks: Vec::new(),
            transport_cutoffs: Vec::new(),
            link_route_installs: Vec::new(),
            link_route_cutoffs: Vec::new(),
            local_publication_ends: Vec::new(),
            mirror_ends: Vec::new(),
            publication_cutoffs: Vec::new(),
            ordered_receiver_cutoffs: Vec::new(),
        }
    }

    fn is_empty(&self) -> bool {
        self.participant_effects.is_empty()
            && self.lifecycle.is_empty()
            && self.receiver_updates.is_empty()
            && self.wan_transit.is_empty()
            && self.fabric_children.is_empty()
            && self.repair_children.is_empty()
            && self.media_repair_children.is_empty()
            && self.data_expectations.is_empty()
            && self.publisher_observations.is_empty()
            && self.source_anchors.is_empty()
            && self.viewer_projections.is_empty()
            && self.publisher_interests.is_empty()
            && self.repair_lookups.is_empty()
            && self.repair_handoffs.is_empty()
            && self.repair_unavailable.is_empty()
            && self.fabric_relays.is_empty()
            && self.publisher_sends.is_empty()
            && self.cutoff_bindings.is_empty()
            && self.cutoff_acks.is_empty()
            && self.transport_cutoffs.is_empty()
            && self.link_route_installs.is_empty()
            && self.link_route_cutoffs.is_empty()
            && self.local_publication_ends.is_empty()
            && self.mirror_ends.is_empty()
            && self.publication_cutoffs.is_empty()
            && self.ordered_receiver_cutoffs.is_empty()
    }

    pub(crate) fn validate_for(&self, shard: ShardId, current_revision: u64) -> bool {
        self.shard == shard
            && self.generation > current_revision
            && self.lifecycle.iter().all(|op| op.is_owned_by(shard))
            && self
                .transport_cutoffs
                .iter()
                .all(|cutoff| cutoff.target.transport.shard() == shard)
            && self
                .link_route_installs
                .iter()
                .all(|install| install.target.attempt.shard == shard)
            && self
                .link_route_cutoffs
                .iter()
                .all(|cutoff| cutoff.target.shard == shard)
            && self.publication_cutoffs.iter().all(|residence| {
                residence.holder.shard == shard && residence.issued_at <= self.generation
            })
            && self
                .ordered_receiver_cutoffs
                .iter()
                .all(|cutoff| cutoff.target.binding.origin == shard)
            && self
                .fabric_children
                .iter()
                .all(|install| install.child.destination.shard() == shard)
            && self
                .repair_children
                .iter()
                .all(|install| install.child.destination.shard() == shard)
            && self
                .media_repair_children
                .iter()
                .all(|install| install.child.parent.destination.shard() == shard)
            && self
                .data_expectations
                .iter()
                .all(|record| record.notice.parent.destination.shard() == shard)
            && self
                .publisher_observations
                .iter()
                .all(|observation| observation.route.shard == shard)
            && self
                .repair_lookups
                .iter()
                .all(|record| record.lookup.shard() == shard)
            && self
                .repair_handoffs
                .iter()
                .all(|handoff| handoff.located.lookup.shard() == shard)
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
    backlog: VecDeque<Box<ShardUpdate>>,
    closed: bool,
}

impl ShardUpdateWriter {
    pub(crate) fn is_closed(&self) -> bool {
        self.closed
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

    pub(crate) fn stage_live_network_child(
        &mut self,
        generation: u64,
        child: LiveNetworkChild,
        lifetime: pulsebeam_link::BindingCutoff,
    ) -> oneshot::Receiver<Option<LiveNetworkChild>> {
        let commit = self
            .staged
            .get_or_insert_with(|| Box::new(ShardUpdate::new(self.shard, generation)));
        if commit.generation != generation || child.destination.shard() != self.shard {
            pulsebeam_runtime::fatal!("a Fabric child must be installed at its shard generation");
        }
        let (result, receipt) = oneshot::channel();
        commit.fabric_children.push(InstallNetworkChild {
            child,
            lifetime,
            result,
        });
        receipt
    }

    pub(crate) fn stage_repair_network_child(
        &mut self,
        generation: u64,
        child: RepairChild,
        lifetime: pulsebeam_link::BindingCutoff,
    ) -> oneshot::Receiver<Option<RepairChild>> {
        let commit = self
            .staged
            .get_or_insert_with(|| Box::new(ShardUpdate::new(self.shard, generation)));
        if commit.generation != generation || child.destination.shard() != self.shard {
            pulsebeam_runtime::fatal!(
                "a Fabric repair child must be installed at its shard generation"
            );
        }
        let (result, receipt) = oneshot::channel();
        commit.repair_children.push(InstallNetworkChild {
            child,
            lifetime,
            result,
        });
        receipt
    }

    pub(crate) fn stage_media_repair_child(
        &mut self,
        generation: u64,
        child: crate::route::fabric::network_repair::MediaRepairChild,
        lifetime: pulsebeam_link::BindingCutoff,
    ) -> oneshot::Receiver<Option<crate::route::fabric::network_repair::MediaRepairChild>> {
        let commit = self
            .staged
            .get_or_insert_with(|| Box::new(ShardUpdate::new(self.shard, generation)));
        if commit.generation != generation || child.parent.destination.shard() != self.shard {
            pulsebeam_runtime::fatal!("a WAN media repair child must target its shard generation");
        }
        let (result, receipt) = oneshot::channel();
        commit.media_repair_children.push(InstallNetworkChild {
            child,
            lifetime,
            result,
        });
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

    pub(crate) fn stage_viewer_projection(
        &mut self,
        generation: u64,
        child: LiveNetworkChild,
        expires: pulsebeam_runtime::time::Instant,
    ) -> crate::route::fabric::target_demand::Receipt {
        let commit = self
            .staged
            .get_or_insert_with(|| Box::new(ShardUpdate::new(self.shard, generation)));
        if commit.generation != generation {
            pulsebeam_runtime::fatal!("viewer demand must be sampled at its shard generation");
        }
        let (result, receipt) = oneshot::channel();
        commit.viewer_projections.push(SampleViewerProjection {
            child,
            expires,
            result,
        });
        receipt
    }

    pub(crate) fn stage_publisher_anchor(
        &mut self,
        generation: u64,
        publisher: PublisherAnchor,
    ) -> oneshot::Receiver<Option<PublisherPosition>> {
        let commit = self
            .staged
            .get_or_insert_with(|| Box::new(ShardUpdate::new(self.shard, generation)));
        if commit.generation != generation {
            pulsebeam_runtime::fatal!("a publisher anchor must be sampled at its shard generation");
        }
        let (result, receipt) = oneshot::channel();
        commit
            .source_anchors
            .push(SamplePublisherAnchor { publisher, result });
        receipt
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

    pub(crate) fn stage_relay_repair_handoff(
        &mut self,
        generation: u64,
        handoff: crate::route::fabric::relay::PeerRepairHandoff,
    ) {
        let commit = self
            .staged
            .get_or_insert_with(|| Box::new(ShardUpdate::new(self.shard, generation)));
        if commit.generation != generation || handoff.located.lookup.shard() != self.shard {
            pulsebeam_runtime::fatal!("a relay repair handoff must target its shard generation");
        }
        commit.repair_handoffs.push(handoff);
    }

    pub(crate) fn stage_relay_repair_lookup(
        &mut self,
        generation: u64,
        lookup: crate::route::fabric::relay::PeerRepairLookup,
    ) -> oneshot::Receiver<Option<crate::route::fabric::relay::LocatedRepair>> {
        let commit = self
            .staged
            .get_or_insert_with(|| Box::new(ShardUpdate::new(self.shard, generation)));
        if commit.generation != generation || lookup.shard() != self.shard {
            pulsebeam_runtime::fatal!("a relay repair lookup must target its shard generation");
        }
        let (result, receipt) = oneshot::channel();
        commit
            .repair_lookups
            .push(LocateRelayRepair { lookup, result });
        receipt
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
        self.stage(
            generation,
            ShardUpdateOp::RemoveOrderedWorkerReceiver(target),
        );
        let Some(commit) = self.staged.as_mut() else {
            pulsebeam_runtime::fatal!("ordered receiver cutoff must include its withdrawal");
        };
        let (applied, receipt) = if require_receipt {
            let (applied, receipt) = oneshot::channel();
            (Some(applied), Some(receipt))
        } else {
            (None, None)
        };
        if tracked.is_some() || applied.is_some() {
            commit.ordered_receiver_cutoffs.push(OrderedReceiverCutoff {
                target,
                tracked,
                applied,
            });
        }
        receipt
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

    pub(crate) fn stage_mirror_end(&mut self, generation: u64, source: PublicationSource) {
        let commit = self
            .staged
            .get_or_insert_with(|| Box::new(ShardUpdate::new(self.shard, generation)));
        if commit.generation != generation {
            pulsebeam_runtime::fatal!("mirror withdrawal must use the current shard generation");
        }
        commit.mirror_ends.push(source);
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

    pub fn stage(&mut self, generation: u64, op: ShardUpdateOp) {
        let commit = self
            .staged
            .get_or_insert_with(|| Box::new(ShardUpdate::new(self.shard, generation)));
        if commit.generation != generation {
            pulsebeam_runtime::fatal!("a shard generation cannot mix lifecycle generations");
        }
        commit.lifecycle.push(op);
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
            backlog: VecDeque::new(),
            closed: false,
        },
        rx,
    )
}

impl ShardUpdateOp {
    pub(crate) fn is_owned_by(&self, shard: ShardId) -> bool {
        match self {
            Self::InstallWorkerMediaReceiver { binding, .. } => binding.destination == shard,
            Self::InstallWorkerMediaSender { binding, .. } => binding.origin == shard,
            Self::RetireWorkerMediaSender(retirement) => retirement.binding.origin == shard,
            Self::RetireWorkerMediaReceiver(retirement) => retirement.binding.destination == shard,
            Self::InstallOrderedWorkerReceiver(permit) => permit.target().binding.origin == shard,
            Self::RemoveOrderedWorkerReceiver(ready) => ready.binding.origin == shard,
            Self::RetireTransport { address } | Self::RemoveParticipant { address, .. } => {
                address.shard() == shard
            }
            Self::ExpectLocalFeedback { .. }
            | Self::InstallLocalFeedback { .. }
            | Self::UpdateNetworkReverse(_) => true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn receiver_update() -> (PublicationKey, Vec<ReceiverUpdate>) {
        let publication_id = crate::entity::ConnectionId::new()
            .fixture_publication(crate::entity::TrackKind::Audio, "audio");
        let update = ReceiverUpdate::install(publication_id, [ConnectionId::new()]);
        (publication_id, vec![update])
    }

    #[test]
    fn one_track_has_at_most_one_entry_per_local_connection() {
        let receiver = crate::entity::ConnectionId::new();
        let (publication_id, _) = receiver_update();
        let mut plan = ReceiverUpdate {
            publication_id,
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
        let (publication_id, receiver_updates) = receiver_update();
        writer.stage_wan_transit(
            7,
            PublicationSource {
                publication: publication_id,
                publisher: crate::entity::ConnectionId::new(),
            },
            true,
        );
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
        let (publication_id, _) = receiver_update();
        let source = PublicationSource {
            publication: publication_id,
            publisher: crate::entity::ConnectionId::new(),
        };
        for generation in 1..=(crate::shard::worker::SHARD_UPDATE_CAPACITY + 1) as u64 {
            writer.stage_mirror_end(generation, source);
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
        let (publication_id, _) = receiver_update();
        let source = PublicationSource {
            publication: publication_id,
            publisher: crate::entity::ConnectionId::new(),
        };
        writer.stage_wan_transit(1, source, true);
        assert_eq!(writer.enqueue(), Some(1));
        writer.stage_mirror_end(2, source);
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
