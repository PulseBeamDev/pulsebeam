use std::{
    collections::VecDeque,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use indexmap::IndexMap;
use pulsebeam_fabric::media::target_demand::Advertisement;
use pulsebeam_runtime::sync::oneshot;
use vstd::prelude::*;

use crate::{
    control::controller::peer_ownership::relay::fabric::WanLiveRouteAck,
    id::ShardId,
    log,
    route::fabric::PublicationSource,
    route::fabric::{
        NetworkDataExpectation, PublisherInterest, PublisherObservation, WorkerMediaBindingId,
        WorkerMediaInstall, WorkerMediaRetirement,
    },
    shard::fabric_owner::FabricOwnerSender,
    shard_update::ShardUpdateWriter,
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
pub(crate) struct UpdateSequence(Arc<AtomicU64>);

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

pub(crate) struct PeerIo {
    pub(super) sequence: UpdateSequence,
    pub(super) links: Option<super::link::Links>,
    pub(super) fabric_owners: Vec<FabricOwnerSender>,
    pub(super) updates: Vec<ShardUpdateWriter>,
    pub(super) update_touched: Vec<bool>,
    pending_updates: VecDeque<ShardId>,
    pub(super) update_queued: Vec<bool>,
    // One pending offer per reserved lifetime per owner. Further demand changes
    // coalesce here; withdrawal removes the offer before the credit is released.
    worker_media: Vec<IndexMap<WorkerMediaBindingId, (u64, WorkerMediaInstall)>>,
    worker_media_owner_lost: Vec<bool>,
    pub(super) worker_media_ready: bool,
}

impl PeerIo {
    pub(crate) fn new(updates: Vec<ShardUpdateWriter>) -> Self {
        let shards = updates.len();
        Self {
            sequence: UpdateSequence::default(),
            links: None,
            fabric_owners: Vec::new(),
            updates,
            update_touched: vec![false; shards],
            pending_updates: VecDeque::new(),
            update_queued: vec![false; shards],
            worker_media: (0..shards).map(|_| IndexMap::new()).collect(),
            worker_media_owner_lost: vec![false; shards],
            worker_media_ready: false,
        }
    }

    pub(crate) fn set_links(
        &mut self,
        links: pulsebeam_link::LinkControl<crate::link::WanDelivery>,
        ports: Vec<pulsebeam_link::PortId>,
        origin: pulsebeam_runtime::time::Instant,
    ) {
        self.links = Some(super::link::Links::new(links, ports, origin));
    }

    pub(crate) fn set_link_node(&mut self, node: log::RelayNode) {
        if let Some(links) = &mut self.links {
            links.set_node(node);
        }
    }

    pub(crate) fn set_fabric_owners(&mut self, owners: Vec<FabricOwnerSender>) {
        self.fabric_owners = owners;
    }

    pub(super) fn stage_worker_media(&mut self, install: WorkerMediaInstall) {
        let index = install.shard().index();
        let Some(writer) = self.updates.get(index) else {
            pulsebeam_runtime::fatal!("worker-media install must target its exact owner");
        };
        self.worker_media[index].insert(install.cutoff().id(), (writer.staged_through(), install));
    }

    pub(super) fn cancel_worker_media(&mut self, retirement: &WorkerMediaRetirement) {
        let id = retirement.cutoff.id();
        for shard in [retirement.binding.origin, retirement.binding.destination] {
            self.worker_media[shard.index()].swap_remove(&id);
        }
    }

    pub(super) fn worker_media_owner_losses(&mut self) -> Vec<ShardId> {
        let mut lost = Vec::new();
        for (index, observed) in self.worker_media_owner_lost.iter_mut().enumerate() {
            if !*observed
                && (self.updates[index].is_closed()
                    || self
                        .fabric_owners
                        .get(index)
                        .is_none_or(FabricOwnerSender::is_closed))
            {
                *observed = true;
                lost.push(ShardId::new(index));
            }
        }
        lost
    }

    pub(super) fn flush_worker_media(&mut self, budget: usize) {
        self.worker_media_ready = false;
        for (index, pending) in self.worker_media.iter_mut().enumerate() {
            let Some(owner) = self.fabric_owners.get(index) else {
                continue;
            };
            if self.worker_media_owner_lost[index] {
                continue;
            }
            let mut consumed = 0;
            for (after, install) in pending.values().take(budget) {
                if install.cutoff().is_live()
                    && owner.try_install_worker_media(*after, install).is_err()
                {
                    // Only this owner is backpressured. A closed lane is
                    // observed separately; it never stands in for a receipt.
                    break;
                }
                consumed += 1;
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
        interest: crate::route::fabric::network_repair::Interest,
    ) {
        if let Some(links) = &mut self.links {
            links.cancel_wan_repair(interest);
        }
    }

    pub(super) fn try_handoff_peer_repair(
        &mut self,
        handoff: Box<crate::route::fabric::relay::PeerRepairHandoff>,
    ) -> Result<
        (),
        pulsebeam_queue::TrySendError<Box<crate::route::fabric::relay::PeerRepairHandoff>>,
    > {
        self.publish_staged();
        let Some((owner, after)) = self.fabric_owner_at(handoff.located.lookup.shard()) else {
            return Err(pulsebeam_queue::TrySendError::Closed(handoff));
        };
        owner.try_handoff_repair(after, handoff)
    }

    pub(super) fn locate_peer_repair(
        &mut self,
        lookup: crate::route::fabric::relay::PeerRepairLookup,
    ) -> Option<oneshot::Receiver<Option<crate::route::fabric::relay::LocatedRepair>>> {
        self.publish_staged();
        let (owner, after) = self.fabric_owner_at(lookup.shard())?;
        owner.locate_repair(after, lookup)
    }

    pub(super) fn refresh_peer_media(
        &mut self,
        lookups: impl IntoIterator<Item = crate::route::fabric::relay::MediaRepairLookup>,
    ) {
        let mut lookups = lookups.into_iter().peekable();
        if lookups.peek().is_none() {
            return;
        }
        self.publish_staged();
        for lookup in lookups {
            if let Some((owner, after)) = self.fabric_owner_at(lookup.parent.shard()) {
                owner.refresh_media(after, lookup);
            }
        }
    }

    pub(super) fn fabric_owner_at(
        &self,
        shard: ShardId,
    ) -> Option<(&crate::shard::fabric_owner::FabricOwnerSender, u64)> {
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
                        let index = child.destination.shard().index();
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
        interest: crate::route::fabric::network_repair::Interest,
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
            .fabric_owner_at(interest.parent.destination.shard())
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
                let (_, after) = self.fabric_owner_at(notice.parent.destination.shard())?;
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
            .fabric_owner_at(notice.parent.destination.shard())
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
            let Some(touched) = self.update_touched.get_mut(index) else {
                debug_assert!(false, "every update writer must have a touched flag");
                continue;
            };
            if !std::mem::take(touched) {
                continue;
            }
            let Some(update) = self.updates.get_mut(index) else {
                debug_assert!(false, "every touched update writer must exist");
                continue;
            };
            let _ = update.publish();
            if update.has_backlog() {
                self.schedule_update(ShardId::new(index));
            }
        }
    }

    pub(super) fn mark_update_touched(&mut self, shard: ShardId) {
        let Some(touched) = self.update_touched.get_mut(shard.index()) else {
            debug_assert!(false, "an update must target a configured shard");
            return;
        };
        *touched = true;
    }

    fn schedule_update(&mut self, shard: ShardId) {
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
            let Some(update) = self.updates.get_mut(shard.index()) else {
                debug_assert!(false, "scheduled update must target a configured shard");
                continue;
            };
            let flushed = update.flush_one();
            sent |= flushed;
            if update.has_backlog() {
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
        route::fabric::PublicationSource,
        shard::core::ShardCore,
        shard_update::new_shard_update,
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
        let shard = ShardId::new(0);
        let (writer, updates) = new_shard_update(shard);
        let mut io = PeerIo::new(vec![writer]);
        let now = Instant::now();
        let mut core = ShardCore::new(
            shard,
            4,
            1,
            crate::clock::WallAnchor::new(UNIX_EPOCH, now),
            updates,
        );
        let mut link =
            pulsebeam_link::LinkControl::new(|| pulsebeam_link::LinkTime::from_nanos(0)).unwrap();
        let peer = link.reserve_network_id().unwrap();
        let (port, _frames) = link.create_port().unwrap();
        io.set_links(link, vec![port], now);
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
