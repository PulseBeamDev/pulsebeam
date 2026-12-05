use std::{collections::VecDeque, sync::atomic::Ordering};

use indexmap::IndexMap;
use pulsebeam_fabric::media::target_demand::Advertisement;
use pulsebeam_runtime::sync::oneshot;
use vstd::prelude::*;

use crate::{
    control::controller::peer_ownership::relay::fabric::WanLiveRouteAck,
    fabric_node::fabric_owner::{
        FabricOwnerSender, ResidentPort, WithdrawalBatch,
        revision::TopologyWriter,
        worker_media::{WorkerMediaInstall, WorkerMediaRetirement, WorkerMediaWithdrawal},
    },
    link::routing::{NetworkDataExpectation, PublisherInterest, PublisherObservation},
    log,
    route::RoutePartition,
    route::publication::PublicationSource,
};
use pulsebeam_fabric::media::worker::{
    MediaBindingId as WorkerMediaBindingId, MediaOwner as WorkerMediaOwner,
};

verus! {
fn succeeding_generation(current: u64) -> (next: Option<u64>)
    ensures
        next.is_none() == (current == u64::MAX),
        next.is_some() ==> next.unwrap() as int == current as int + 1,
{
    current.checked_add(1)
}
} // verus!

#[derive(Default, Clone)]
#[allow(
    clippy::disallowed_types,
    reason = "Edge projections and peer updates share one monotonic control-plane counter; no media state is shared"
)]
pub(crate) struct UpdateSequence(std::sync::Arc<std::sync::atomic::AtomicU64>);

impl UpdateSequence {
    #[allow(
        clippy::expect_used,
        reason = "shard update generations must never wrap"
    )]
    pub(super) fn next(&self) -> u64 {
        self.0
            .try_update(Ordering::Relaxed, Ordering::Relaxed, succeeding_generation)
            .map(|previous| previous.saturating_add(1))
            .expect("shard update generation exhausted")
    }

    #[cfg(test)]
    pub(super) fn current(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
}

#[derive(Clone, Copy)]
pub(super) struct SelectedIngress {
    pub source: PublicationSource,
    pub upstream: pulsebeam_link::NetworkId,
    pub data_incarnation: Option<std::num::NonZeroU64>,
    pub routed: bool,
}

struct PendingWithdrawals {
    // Updates through the previous frontier may run while this batch waits
    // for admission. The matching delta (if any) and newer deltas may not.
    previous: u64,
    batch: WithdrawalBatch,
}

#[derive(Default)]
struct WorkerMediaEgress {
    // One pending offer per reserved lifetime. Withdrawal cancels the offer
    // and retains that same credit until both sides settle.
    installs: IndexMap<WorkerMediaBindingId, (u64, WorkerMediaInstall)>,
    staged: Vec<WorkerMediaWithdrawal>,
    withdrawals: VecDeque<PendingWithdrawals>,
    lost: bool,
}

impl WorkerMediaEgress {
    fn publish(&mut self, writer: &TopologyWriter) {
        if !self.staged.is_empty() {
            self.withdrawals.push_back(PendingWithdrawals {
                previous: writer.published_through(),
                batch: WithdrawalBatch {
                    after: writer.staged_through(),
                    requests: std::mem::take(&mut self.staged),
                },
            });
        }
    }

    fn flush_withdrawals(
        &mut self,
        owner: Option<&FabricOwnerSender>,
        writer: &mut TopologyWriter,
    ) -> bool {
        let Some(PendingWithdrawals { previous, batch }) = self.withdrawals.pop_front() else {
            return false;
        };
        if let Some(owner) = owner.filter(|owner| !owner.is_closed()) {
            match owner.try_withdraw_worker_media(batch) {
                Ok(()) => return true,
                Err(pulsebeam_queue::TrySendError::Full(batch)) => {
                    self.withdrawals
                        .push_front(PendingWithdrawals { previous, batch });
                    return false;
                }
                Err(pulsebeam_queue::TrySendError::Closed(_)) => {}
            }
        }
        self.withdrawals.clear();
        writer.close();
        false
    }

    fn update_limit(&self) -> u64 {
        self.withdrawals
            .front()
            .map_or(u64::MAX, |pending| pending.previous)
    }

    fn has_output(&self, writer: &TopologyWriter) -> bool {
        !self.withdrawals.is_empty() || writer.has_backlog()
    }
}

pub(crate) struct PeerIo {
    pub(super) sequence: UpdateSequence,
    pub(super) links: Option<super::link::Links>,
    pub(super) fabric_owners: Vec<FabricOwnerSender>,
    pub(super) updates: Vec<TopologyWriter>,
    pub(super) update_touched: Vec<bool>,
    pending_updates: VecDeque<RoutePartition>,
    pub(super) update_queued: Vec<bool>,
    worker_media: Vec<WorkerMediaEgress>,
    pub(super) worker_media_ready: bool,
}

impl PeerIo {
    pub(crate) fn attach(ports: Vec<ResidentPort>) -> Self {
        let (updates, owners) = ports
            .into_iter()
            .map(|port| (port.topology, port.requests))
            .unzip();
        let mut io = Self::new(updates);
        io.fabric_owners = owners;
        io
    }

    pub(super) fn new(updates: Vec<TopologyWriter>) -> Self {
        let shards = updates.len();
        Self {
            sequence: UpdateSequence::default(),
            links: None,
            fabric_owners: Vec::new(),
            updates,
            update_touched: vec![false; shards],
            pending_updates: VecDeque::new(),
            update_queued: vec![false; shards],
            worker_media: (0..shards).map(|_| WorkerMediaEgress::default()).collect(),
            worker_media_ready: false,
        }
    }

    pub(crate) fn set_links(
        &mut self,
        links: pulsebeam_link::LinkControl<crate::link::WanDelivery>,
        origin: pulsebeam_runtime::time::Instant,
    ) {
        self.links = Some(super::link::Links::new(links, origin));
    }

    pub(crate) fn set_link_node(&mut self, node: log::RelayNode) {
        if let Some(links) = &mut self.links {
            links.set_node(node);
        }
    }

    #[cfg(test)]
    pub(super) fn set_fabric_owners(&mut self, owners: Vec<FabricOwnerSender>) {
        self.fabric_owners = owners;
    }

    pub(super) fn stage_worker_media(&mut self, install: WorkerMediaInstall) {
        let index = install.partition().index();
        let Some((writer, media)) = self
            .updates
            .get(index)
            .zip(self.worker_media.get_mut(index))
        else {
            pulsebeam_runtime::fatal!("worker-media install must target its exact owner");
        };
        media
            .installs
            .insert(install.cutoff().id(), (writer.staged_through(), install));
    }

    pub(super) fn stage_worker_media_retirement(&mut self, retirement: WorkerMediaRetirement) {
        let id = retirement.cutoff.id();
        for (retirement, owner) in [
            (retirement.clone(), WorkerMediaOwner::Sender),
            (retirement, WorkerMediaOwner::Receiver),
        ] {
            let request = WorkerMediaWithdrawal { retirement, owner };
            let Some(media) = self.worker_media.get_mut(request.partition().index()) else {
                pulsebeam_runtime::fatal!("worker-media withdrawal must target its exact owner");
            };
            media.installs.swap_remove(&id);
            if !media.lost {
                media.staged.push(request);
            }
        }
    }

    pub(super) fn worker_media_owner_losses(&mut self) -> Vec<RoutePartition> {
        let mut lost = Vec::new();
        for (index, (media, writer)) in self
            .worker_media
            .iter_mut()
            .zip(&mut self.updates)
            .enumerate()
        {
            let owner = self.fabric_owners.get(index);
            if !media.lost && (writer.is_closed() || owner.is_none_or(FabricOwnerSender::is_closed))
            {
                *media = WorkerMediaEgress {
                    lost: true,
                    ..Default::default()
                };
                if owner.is_some() {
                    // The Fabric port and the update receiver are one resident.
                    // Do not release a stranded cutoff delta without its owner work.
                    writer.close();
                }
                lost.push(RoutePartition::new(index));
            }
        }
        lost
    }

    pub(super) fn flush_worker_media(&mut self, budget: usize) {
        self.worker_media_ready = false;
        for (owner, media) in self.fabric_owners.iter().zip(&mut self.worker_media) {
            if media.lost || !media.staged.is_empty() || !media.withdrawals.is_empty() {
                continue;
            }
            let pending = &mut media.installs;
            let mut consumed = 0usize;
            for (after, install) in pending.values().take(budget) {
                if install.cutoff().is_live()
                    && owner.try_install_worker_media(*after, install).is_err()
                {
                    // Only this owner is backpressured. A closed lane is
                    // observed separately; it never stands in for a receipt.
                    break;
                }
                consumed = consumed.saturating_add(1);
            }
            pending.drain(..consumed);
            self.worker_media_ready |= consumed == budget && !pending.is_empty();
        }
    }

    pub(super) fn set_transit(
        &mut self,
        ingress: super::link::TransitIngress,
        enabled: bool,
    ) -> bool {
        let Some(links) = &self.links else {
            return false;
        };
        if links.has_transit(ingress) == enabled {
            return enabled;
        }
        self.publish_staged();
        let Some((links, writer)) = self
            .links
            .as_mut()
            .zip(self.updates.get_mut(ingress.shard.index()))
        else {
            return false;
        };
        let changed = links.stage_transit(ingress, enabled, self.sequence.next(), writer);
        let admitted = links.has_transit(ingress);
        if changed {
            self.mark_update_touched(ingress.shard);
            self.publish_staged();
        }
        admitted
    }

    pub(super) fn wan_ingress(&mut self) -> Option<super::link::wan::WanIngress<'_>> {
        self.publish_staged();
        Some(super::link::wan::WanIngress::new(
            self.links.as_mut()?,
            &self.fabric_owners,
            &self.updates,
        ))
    }

    pub(super) fn cancel_peer_repair_receive(
        &mut self,
        interest: crate::link::routing::repair::Interest,
    ) {
        if let Some(links) = &mut self.links {
            links.cancel_wan_repair(interest);
        }
    }

    pub(super) fn try_handoff_peer_repair(
        &mut self,
        handoff: Box<crate::link::routing::relay::PeerRepairHandoff>,
    ) -> Result<
        (),
        pulsebeam_queue::TrySendError<Box<crate::link::routing::relay::PeerRepairHandoff>>,
    > {
        self.publish_staged();
        let Some((owner, after)) = self.fabric_owner_at(handoff.located.lookup.partition()) else {
            return Err(pulsebeam_queue::TrySendError::Closed(handoff));
        };
        owner.try_handoff_repair(after, handoff)
    }

    pub(super) fn locate_peer_repair(
        &mut self,
        lookup: crate::link::routing::relay::PeerRepairLookup,
    ) -> Option<oneshot::Receiver<Option<crate::link::routing::relay::LocatedRepair>>> {
        self.publish_staged();
        let (owner, after) = self.fabric_owner_at(lookup.partition())?;
        owner.locate_repair(after, lookup)
    }

    pub(super) fn refresh_peer_media(
        &mut self,
        lookups: impl IntoIterator<Item = crate::link::routing::relay::MediaRepairLookup>,
    ) {
        let mut lookups = lookups.into_iter().peekable();
        if lookups.peek().is_none() {
            return;
        }
        self.publish_staged();
        for lookup in lookups {
            if let Some((owner, after)) = self.fabric_owner_at(lookup.parent.partition()) {
                owner.refresh_media(after, lookup);
            }
        }
    }

    pub(super) fn fabric_owner_at(
        &self,
        shard: RoutePartition,
    ) -> Option<(&crate::fabric_node::fabric_owner::FabricOwnerSender, u64)> {
        let index = shard.index();
        let writer = self
            .updates
            .get(index)
            .filter(|writer| !writer.is_closed())?;
        Some((self.fabric_owners.get(index)?, writer.published_through()))
    }

    pub(super) fn drive_wan_target_demands(
        &mut self,
        network: pulsebeam_link::NetworkId,
        now: pulsebeam_runtime::time::Instant,
        emit: impl FnMut(WanLiveRouteAck, Advertisement) -> bool,
    ) {
        self.publish_staged();
        let Some(links) = &mut self.links else {
            return;
        };
        links.drive_wan_target_demands(
            network,
            now,
            |children, expires| {
                children
                    .iter()
                    .map(|&child| {
                        let index = child.destination.partition().index();
                        match (self.fabric_owners.get(index), self.updates.get(index)) {
                            (Some(reader), Some(writer)) if !writer.is_closed() => {
                                reader.viewer_projection(writer.published_through(), child, expires)
                            }
                            _ => oneshot::channel().1,
                        }
                    })
                    .collect()
            },
            emit,
        );
    }

    pub(super) fn try_settle_unavailable_network_repair(
        &mut self,
        interest: crate::link::routing::repair::Interest,
        now: pulsebeam_runtime::time::Instant,
    ) -> Result<(), pulsebeam_queue::TrySendError<()>> {
        if !self
            .links
            .as_ref()
            .is_some_and(|links| links.allows_wan_repair_interest(interest, now))
        {
            return Err(pulsebeam_queue::TrySendError::Closed(()));
        }
        self.publish_staged();
        let (owner, after) = self
            .fabric_owner_at(interest.parent.destination.partition())
            .ok_or(pulsebeam_queue::TrySendError::Closed(()))?;
        owner.try_repair_unavailable(after, interest)
    }

    pub(super) fn prepare_peer_data_expectation(
        &mut self,
        peer: pulsebeam_link::NetworkId,
        frame: crate::control::controller::peer_ownership::fabric_data::Frame,
        now: pulsebeam_runtime::time::Instant,
    ) -> Option<Vec<(NetworkDataExpectation, u64)>> {
        self.publish_staged();
        let notices = self
            .links
            .as_ref()?
            .wan_data_expectations(peer, frame, now)?;
        if notices.is_empty() {
            return None;
        }
        notices
            .into_iter()
            .map(|notice| {
                let (_, after) = self.fabric_owner_at(notice.parent.destination.partition())?;
                Some((notice, after))
            })
            .collect()
    }

    pub(super) fn try_peer_data_expectation(
        &self,
        notice: NetworkDataExpectation,
        after: u64,
    ) -> Result<oneshot::Receiver<bool>, pulsebeam_queue::TrySendError<()>> {
        let (owner, _) = self
            .fabric_owner_at(notice.parent.destination.partition())
            .ok_or(pulsebeam_queue::TrySendError::Closed(()))?;
        owner.try_data_expectation(after, notice)
    }

    pub(super) fn close_link(&mut self, peer: pulsebeam_link::NetworkId) {
        if let Some(links) = &mut self.links {
            links.close_peer(peer);
        }
    }

    pub(super) fn offer_publisher_interest(&self, interest: PublisherInterest) {
        if let Some((owner, after)) = self.fabric_owner_at(interest.shard) {
            owner.offer_publisher_interest(after, interest);
        }
    }

    pub(super) fn try_publisher_observation(
        &self,
        observation: &PublisherObservation,
        after: u64,
    ) -> Result<(), pulsebeam_queue::TrySendError<()>> {
        let (owner, _) = self
            .fabric_owner_at(observation.route.shard)
            .ok_or(pulsebeam_queue::TrySendError::Closed(()))?;
        owner.try_publisher_observation(after, observation)
    }

    pub(super) fn demand_feedback(&mut self, demand: super::fabric_bindings::FeedbackDemand) {
        let index = demand.consumer.index();
        if let (Some(links), Some(writer), Some(owner)) = (
            &mut self.links,
            self.updates.get(index),
            self.fabric_owners.get(index),
        ) {
            links.feedback.demand(
                demand.publisher,
                demand.consumer,
                writer.staged_through(),
                owner,
            );
        }
    }

    pub(super) fn poll_feedback(&mut self, cx: &mut std::task::Context<'_>) {
        if let Some(links) = &mut self.links {
            links.feedback.poll(&self.fabric_owners, cx);
        }
    }

    pub(super) fn reap_links(&mut self) {
        if let Some(links) = &mut self.links {
            links.reap();
        }
    }

    pub(super) fn publish_staged(&mut self) {
        for index in 0..self.updates.len() {
            let Some(((writer, media), touched)) = self
                .updates
                .get_mut(index)
                .zip(self.worker_media.get_mut(index))
                .zip(self.update_touched.get_mut(index))
            else {
                pulsebeam_runtime::fatal!("every shard must have matching egress state");
            };
            let touched = std::mem::take(touched);
            if !touched && media.staged.is_empty() {
                continue;
            }
            media.publish(writer);
            media.flush_withdrawals(self.fabric_owners.get(index), writer);
            if touched {
                let _ = writer.publish_up_to(media.update_limit());
            }
            if media.has_output(writer) {
                self.schedule_update(RoutePartition::new(index));
            }
        }
    }

    pub(super) fn mark_update_touched(&mut self, shard: RoutePartition) {
        let Some(touched) = self.update_touched.get_mut(shard.index()) else {
            debug_assert!(false, "an update must target a configured shard");
            return;
        };
        *touched = true;
    }

    fn schedule_update(&mut self, shard: RoutePartition) {
        let Some(queued) = self.update_queued.get_mut(shard.index()) else {
            debug_assert!(false, "a scheduled update must target a configured shard");
            return;
        };
        if !std::mem::replace(queued, true) {
            self.pending_updates.push_back(shard);
        }
    }

    pub(super) fn flush_update_backlogs(&mut self, budget: usize) -> (usize, bool) {
        let mut attempts: usize = 0;
        let mut sent = false;
        let mut blocked = Vec::new();
        for _ in 0..budget {
            let Some(shard) = self.pending_updates.pop_front() else {
                break;
            };
            attempts = attempts.saturating_add(1);
            let Some(queued) = self.update_queued.get_mut(shard.index()) else {
                debug_assert!(false, "scheduled update must have a queue flag");
                continue;
            };
            debug_assert!(*queued, "scheduled update must set its queue flag");
            *queued = false;
            let index = shard.index();
            let Some((writer, media)) = self
                .updates
                .get_mut(index)
                .zip(self.worker_media.get_mut(index))
            else {
                pulsebeam_runtime::fatal!("a scheduled shard must have matching egress state");
            };
            let withdrew = media.flush_withdrawals(self.fabric_owners.get(index), writer);
            let flushed =
                (writer.has_backlog() && writer.flush_one_up_to(media.update_limit())) || withdrew;
            sent |= flushed;
            if media.has_output(writer) {
                if flushed {
                    self.schedule_update(shard);
                } else {
                    blocked.push(shard);
                }
            }
        }
        for shard in blocked {
            self.schedule_update(shard);
        }
        (attempts, sent)
    }

    pub(super) fn has_update_backlog(&self) -> bool {
        !self.pending_updates.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use pulsebeam_runtime::time::Instant;
    use std::time::UNIX_EPOCH;

    use super::*;
    use crate::{
        control::link::{TransitIngress, TransitKind},
        entity::{ConnectionId, ProjectRoomKey, RoomId},
        fabric_node::{core::RoutingFixture, fabric_owner::revision::revision_channel},
        route::publication::PublicationSource,
    };

    #[test]
    #[should_panic(expected = "shard update generation exhausted")]
    fn generation_exhaustion_is_fatal() {
        let sequence = super::UpdateSequence::default();
        sequence
            .0
            .store(u64::MAX, std::sync::atomic::Ordering::Relaxed);
        let _ = sequence.next();
    }

    #[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
    async fn regional_transit_installs_and_retires_without_an_edge_holder() {
        let shard = RoutePartition::new(0);
        let (writer, updates) = revision_channel(shard);
        let mut io = PeerIo::new(vec![writer]);
        let now = Instant::now();
        let mut core = RoutingFixture::new(
            shard,
            4,
            1,
            crate::clock::WallAnchor::new(UNIX_EPOCH, now),
            updates,
        );
        let mut link =
            pulsebeam_link::LinkControl::new(|| pulsebeam_link::LinkTime::from_nanos(0)).unwrap();
        let peer = link.reserve_network_id().unwrap();
        let (_, frames) = link.create_port().unwrap();
        core.set_wan_receive(crate::link::receive::ReceiveAddress::new(shard, &frames));
        io.set_links(link, now);
        let publisher = ConnectionId::new();
        let publication = publisher.fixture_publication(crate::entity::TrackKind::Data, "transit");
        let room = ProjectRoomKey::fixture(RoomId::new("transit").unwrap());
        let ingress = TransitIngress {
            shard,
            room,
            source: PublicationSource {
                publication,
                publisher,
            },
            peer,
            reverse: false,
            kind: TransitKind::Provisioned,
        };
        assert!(io.set_transit(ingress, true));
        assert!(io.set_transit(ingress, true));
        assert_eq!(io.sequence.current(), 1);
        assert_eq!(core.apply_updates(1), 1);
        let links = io.links.as_mut().unwrap();
        links.reap();
        assert!(links.has_wan_ingress(peer, room, publication));

        assert!(!io.set_transit(ingress, false));
        assert_eq!(io.sequence.current(), 2);
        assert_eq!(core.apply_updates(1), 1);
        let links = io.links.as_mut().unwrap();
        links.reap();
        assert!(!links.has_wan_ingress(peer, room, publication));
    }
}
