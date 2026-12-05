use super::*;

mod timers;
use crate::fabric_node::{
    fabric_owner::{FabricOwnerReceiver, revision::RevisionInbox},
    updates::QuicUpdate,
};
pub(super) use timers::FixtureTimers;

pub(crate) struct RoutingFixture {
    pub(super) execution: RoutingState,
    updates: RevisionApplication,
}

impl std::ops::Deref for RoutingFixture {
    type Target = RoutingState;

    fn deref(&self) -> &Self::Target {
        &self.execution
    }
}

impl std::ops::DerefMut for RoutingFixture {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.execution
    }
}

impl RoutingFixture {
    pub(crate) fn new(
        shard_id: impl Into<crate::route::RoutePartition>,
        max_gso_segments: usize,
        shard_count: usize,
        wall: WallAnchor,
        update_rx: RevisionInbox,
    ) -> Self {
        debug_assert!(shard_count > 0);
        Self::fixture_with_media(
            shard_id.into(),
            max_gso_segments,
            wall,
            update_rx,
            Default::default(),
        )
    }

    pub(in crate::fabric_node) fn fixture_with_media(
        shard_id: crate::route::RoutePartition,
        max_gso_segments: usize,
        wall: WallAnchor,
        update_rx: RevisionInbox,
        media: pulsebeam_fabric::media::worker::WorkerMedia,
    ) -> Self {
        let mut execution = RoutingState::with_media(shard_id, wall, media);
        execution.registry.fixture_gso_segments = max_gso_segments;
        Self {
            execution,
            updates: RevisionApplication::new(shard_id, update_rx),
        }
    }

    pub(crate) fn apply_fixture_receiver_update(
        &mut self,
        update: &crate::fabric_node::fabric_owner::membership::ReceiverUpdate,
    ) -> usize {
        self.execution.apply_receiver_update(update)
    }

    pub(crate) fn quic_execution(&mut self) -> &mut RoutingState {
        &mut self.execution
    }

    pub(crate) fn apply_updates_with_retirement(
        &mut self,
        budget: usize,
        owner: Option<&mut FabricOwnerReceiver>,
        quic_update: impl FnMut(
            QuicUpdate,
            &mut RoutingState,
        ) -> Option<pulsebeam_runtime::sync::oneshot::Receiver<()>>,
    ) -> usize {
        self.updates
            .apply_with_retirement(&mut self.execution, budget, owner, quic_update)
    }

    pub(in crate::fabric_node) fn applied_update_generation(&self) -> u64 {
        self.updates.generation()
    }

    pub(crate) fn apply_updates(&mut self, budget: usize) -> usize {
        self.updates.apply(&mut self.execution, budget)
    }

    pub(crate) async fn update_readable(&mut self) -> bool {
        self.execution.topology_readable(&mut self.updates).await
    }
}
