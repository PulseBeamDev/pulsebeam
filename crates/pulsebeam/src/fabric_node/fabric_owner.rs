use std::{future::Future, num::NonZeroUsize, pin::Pin};

use pulsebeam_link::BindingCutoff;
use pulsebeam_queue as mailbox;
use pulsebeam_runtime::{sync::oneshot, time::Instant};

use crate::{
    fabric_node::fabric_owner::worker_media::{WorkerMediaInstall, WorkerMediaWithdrawal},
    link::routing::{
        LiveNetworkChild, LiveRelayChange, PublisherInterest, PublisherObservation,
        PublisherSendChange,
        relay::{LocatedRepair, MediaRepairLookup, PeerRepairHandoff, PeerRepairLookup},
        repair::{MediaRepairChild, RepairChild},
    },
    route::RoutePartition,
    route::publication::{PublisherAnchor, PublisherPosition},
};
use pulsebeam_fabric::media::target_demand::Observation;

use super::{
    core::RoutingState,
    feedback::{FeedbackSender, FeedbackTarget},
};

pub(crate) mod membership;
pub(crate) mod revision;
pub(crate) mod worker_media;

pub(crate) struct ResidentPort {
    pub(crate) topology: revision::TopologyWriter,
    pub(crate) requests: FabricOwnerSender,
}

pub(crate) struct ResidentInbox {
    pub(crate) revisions: revision::RevisionInbox,
    pub(crate) requests: FabricOwnerReceiver,
}

pub(crate) fn attach(shard: RoutePartition) -> (ResidentPort, ResidentInbox) {
    let (topology, revisions) = revision::revision_channel(shard);
    let (send, recv) = channel();
    (
        ResidentPort {
            topology,
            requests: send,
        },
        ResidentInbox {
            revisions,
            requests: recv,
        },
    )
}

const CAPACITY: NonZeroUsize = const { NonZeroUsize::new(256).unwrap() };
const BUDGET: usize = 32;

pub(crate) struct FabricOwnerSender {
    mailbox: mailbox::Sender<Request>,
    withdrawals: mailbox::Sender<WithdrawalBatch>,
    resident: oneshot::Sender<()>,
}

pub(crate) struct FabricOwnerReceiver {
    mailbox: mailbox::Receiver<Request>,
    waiting: Option<Request>,
    withdrawals: mailbox::Receiver<WithdrawalBatch>,
    withdrawal_waiting: Option<WithdrawalBatch>,
    withdrawal_needs_turn: bool,
    settling: Vec<WorkerMediaWithdrawal>,
    _resident: oneshot::Receiver<()>,
}

// One batch at a product frontier; its commands use the holder credits already
// reserved before either install escaped. Ordinary Fabric traffic cannot fill this lane.
pub(crate) struct WithdrawalBatch {
    pub(crate) after: u64,
    pub(crate) requests: Vec<WorkerMediaWithdrawal>,
}

pub(crate) enum LocalFeedback {
    Install {
        target: FeedbackTarget,
        applied: oneshot::Sender<FeedbackSender>,
    },
    Await(FeedbackTarget),
    Bind(FeedbackSender),
}

pub(crate) type FeedbackAdmission = Pin<Box<dyn Future<Output = bool> + Send>>;

struct Request {
    after: u64,
    operation: Operation,
}

struct Prepare<T> {
    child: T,
    lifetime: BindingCutoff,
    result: oneshot::Sender<Option<T>>,
}

impl<T> Prepare<T> {
    fn apply(self, install: impl FnOnce(T, BindingCutoff) -> Option<T>) {
        if !self.result.is_closed() {
            let _ = self.result.send(install(self.child, self.lifetime));
        }
    }
}

enum Operation {
    Anchor {
        publisher: PublisherAnchor,
        result: oneshot::Sender<Option<PublisherPosition>>,
    },
    Viewer {
        child: LiveNetworkChild,
        expires: Instant,
        result: oneshot::Sender<Observation>,
    },
    Live(Box<Prepare<LiveNetworkChild>>),
    Relay(Box<LiveRelayChange>, oneshot::Sender<bool>),
    PublisherSend(Box<PublisherSendChange>, oneshot::Sender<bool>),
    PublisherInterest(PublisherInterest),
    PublisherObservation(Box<PublisherObservation>),
    Repair(Box<Prepare<RepairChild>>),
    MediaRepair(Box<Prepare<MediaRepairChild>>),
    LocateRepair {
        lookup: Box<PeerRepairLookup>,
        result: oneshot::Sender<Option<LocatedRepair>>,
    },
    Refresh(Box<MediaRepairLookup>),
    Handoff(Box<PeerRepairHandoff>),
    DataExpectation(
        crate::link::routing::NetworkDataExpectation,
        oneshot::Sender<bool>,
    ),
    RepairUnavailable(crate::link::routing::repair::Interest),
    Feedback(RoutePartition, LocalFeedback),
    WorkerMedia(Box<WorkerMediaInstall>),
}

pub(crate) fn channel() -> (FabricOwnerSender, FabricOwnerReceiver) {
    let (sender, mailbox) = mailbox::bounded(CAPACITY);
    let (withdrawals, withdrawal_rx) = mailbox::bounded(CAPACITY);
    let (resident, lifetime) = oneshot::channel();
    (
        FabricOwnerSender {
            mailbox: sender,
            withdrawals,
            resident,
        },
        FabricOwnerReceiver {
            mailbox,
            waiting: None,
            withdrawals: withdrawal_rx,
            withdrawal_waiting: None,
            withdrawal_needs_turn: false,
            settling: Vec::new(),
            _resident: lifetime,
        },
    )
}

impl FabricOwnerSender {
    pub(crate) fn is_closed(&self) -> bool {
        self.resident.is_closed()
    }

    pub(crate) fn try_install_worker_media(
        &self,
        after: u64,
        install: &WorkerMediaInstall,
    ) -> Result<(), mailbox::TrySendError<()>> {
        self.try_enqueue(after, Operation::WorkerMedia(Box::new(install.clone())))
    }

    pub(crate) fn try_withdraw_worker_media(
        &self,
        batch: WithdrawalBatch,
    ) -> Result<(), mailbox::TrySendError<WithdrawalBatch>> {
        self.withdrawals.try_send(batch)
    }

    pub(crate) fn send_feedback(
        &self,
        resident: RoutePartition,
        after: u64,
        feedback: LocalFeedback,
    ) -> FeedbackAdmission {
        let mailbox = self.mailbox.clone();
        Box::pin(async move {
            mailbox
                .send(Request {
                    after,
                    operation: Operation::Feedback(resident, feedback),
                })
                .await
                .is_ok()
        })
    }

    // The input child already has a Fabric install receipt. The owner checks
    // its exact live binding, so no product update frontier is needed here.
    pub(crate) fn change_live_relay(
        owners: &[Self],
        change: LiveRelayChange,
    ) -> Result<oneshot::Receiver<bool>, mailbox::TrySendError<()>> {
        let index = change.route().input.destination.partition().index();
        Self::branch_change(owners, index, |result| {
            Operation::Relay(Box::new(change), result)
        })
    }

    // The send permit names an already observed publisher incarnation.
    // Installation still checks that exact publisher's current authority.
    pub(crate) fn change_publisher_send(
        owners: &[Self],
        change: PublisherSendChange,
    ) -> Result<oneshot::Receiver<bool>, mailbox::TrySendError<()>> {
        let index = change.route().shard.index();
        Self::branch_change(owners, index, |result| {
            Operation::PublisherSend(Box::new(change), result)
        })
    }

    fn branch_change(
        owners: &[Self],
        index: usize,
        operation: impl FnOnce(oneshot::Sender<bool>) -> Operation,
    ) -> Result<oneshot::Receiver<bool>, mailbox::TrySendError<()>> {
        let owner = owners.get(index).ok_or(mailbox::TrySendError::Closed(()))?;
        owner.try_ask(0, operation)
    }

    fn try_ask<T>(
        &self,
        after: u64,
        operation: impl FnOnce(oneshot::Sender<T>) -> Operation,
    ) -> Result<oneshot::Receiver<T>, mailbox::TrySendError<()>> {
        let (result, receipt) = oneshot::channel();
        self.try_enqueue(after, operation(result))?;
        Ok(receipt)
    }

    fn try_enqueue(
        &self,
        after: u64,
        operation: Operation,
    ) -> Result<(), mailbox::TrySendError<()>> {
        self.mailbox
            .try_send(Request { after, operation })
            .map_err(|error| match error {
                mailbox::TrySendError::Full(_) => mailbox::TrySendError::Full(()),
                mailbox::TrySendError::Closed(_) => mailbox::TrySendError::Closed(()),
            })
    }

    fn ask<T>(
        &self,
        after: u64,
        operation: impl FnOnce(oneshot::Sender<T>) -> Operation,
    ) -> oneshot::Receiver<T> {
        let (result, receipt) = oneshot::channel();
        self.enqueue(after, operation(result));
        receipt
    }

    fn enqueue(&self, after: u64, operation: Operation) -> bool {
        self.mailbox.try_send(Request { after, operation }).is_ok()
    }

    pub(crate) fn locate_repair(
        &self,
        after: u64,
        lookup: PeerRepairLookup,
    ) -> Option<oneshot::Receiver<Option<LocatedRepair>>> {
        let (result, receipt) = oneshot::channel();
        self.enqueue(
            after,
            Operation::LocateRepair {
                lookup: Box::new(lookup),
                result,
            },
        )
        .then_some(receipt)
    }

    pub(crate) fn refresh_media(&self, after: u64, lookup: MediaRepairLookup) {
        self.enqueue(after, Operation::Refresh(Box::new(lookup)));
    }

    pub(crate) fn offer_publisher_interest(&self, after: u64, lease: PublisherInterest) {
        self.enqueue(after, Operation::PublisherInterest(lease));
    }

    pub(crate) fn try_publisher_observation(
        &self,
        after: u64,
        observation: &PublisherObservation,
    ) -> Result<(), mailbox::TrySendError<()>> {
        self.try_enqueue(
            after,
            Operation::PublisherObservation(Box::new(observation.clone())),
        )
    }

    pub(crate) fn try_data_expectation(
        &self,
        after: u64,
        notice: crate::link::routing::NetworkDataExpectation,
    ) -> Result<oneshot::Receiver<bool>, mailbox::TrySendError<()>> {
        self.try_ask(after, |result| Operation::DataExpectation(notice, result))
    }

    pub(crate) fn try_repair_unavailable(
        &self,
        after: u64,
        interest: crate::link::routing::repair::Interest,
    ) -> Result<(), mailbox::TrySendError<()>> {
        self.try_enqueue(after, Operation::RepairUnavailable(interest))
    }

    pub(crate) fn try_handoff_repair(
        &self,
        after: u64,
        handoff: Box<PeerRepairHandoff>,
    ) -> Result<(), mailbox::TrySendError<Box<PeerRepairHandoff>>> {
        let request = Request {
            after,
            operation: Operation::Handoff(handoff),
        };
        match self.mailbox.try_send(request) {
            Ok(()) => Ok(()),
            Err(mailbox::TrySendError::Full(Request {
                operation: Operation::Handoff(handoff),
                ..
            })) => Err(mailbox::TrySendError::Full(handoff)),
            Err(mailbox::TrySendError::Closed(Request {
                operation: Operation::Handoff(handoff),
                ..
            })) => Err(mailbox::TrySendError::Closed(handoff)),
            Err(_) => pulsebeam_runtime::fatal!("repair handoff returned the wrong owner request"),
        }
    }

    pub(crate) fn publisher_anchor(
        &self,
        after: u64,
        publisher: PublisherAnchor,
    ) -> oneshot::Receiver<Option<PublisherPosition>> {
        self.ask(after, |result| Operation::Anchor { publisher, result })
    }

    pub(crate) fn viewer_projection(
        &self,
        after: u64,
        child: LiveNetworkChild,
        expires: Instant,
    ) -> oneshot::Receiver<Observation> {
        self.ask(after, |result| Operation::Viewer {
            child,
            expires,
            result,
        })
    }

    pub(crate) fn prepare_live_child(
        &self,
        after: u64,
        child: LiveNetworkChild,
        lifetime: BindingCutoff,
        result: oneshot::Sender<Option<LiveNetworkChild>>,
    ) {
        self.prepare(after, child, lifetime, result, Operation::Live);
    }

    pub(crate) fn prepare_data_repair(
        &self,
        after: u64,
        child: RepairChild,
        lifetime: BindingCutoff,
        result: oneshot::Sender<Option<RepairChild>>,
    ) {
        self.prepare(after, child, lifetime, result, Operation::Repair);
    }

    pub(crate) fn prepare_media_repair(
        &self,
        after: u64,
        child: MediaRepairChild,
        lifetime: BindingCutoff,
        result: oneshot::Sender<Option<MediaRepairChild>>,
    ) {
        self.prepare(after, child, lifetime, result, Operation::MediaRepair);
    }

    fn prepare<T>(
        &self,
        after: u64,
        child: T,
        lifetime: BindingCutoff,
        result: oneshot::Sender<Option<T>>,
        wrap: impl FnOnce(Box<Prepare<T>>) -> Operation,
    ) {
        self.enqueue(
            after,
            wrap(Box::new(Prepare {
                child,
                lifetime,
                result,
            })),
        );
    }
}

impl FabricOwnerReceiver {
    pub(super) async fn readable(&mut self) -> bool {
        if std::mem::take(&mut self.withdrawal_needs_turn) {
            return true;
        }
        if self.waiting.is_some() && self.withdrawal_waiting.is_some() {
            // Only the update frontier or a writer disposition can unblock retained work.
            return std::future::pending().await;
        }
        pulsebeam_runtime::select! {
            true = self.withdrawals.readable(), if self.withdrawal_waiting.is_none() => {
                // A later frontier or an in-flight writer may still block this
                // batch. Retain it instead of waking on it again while parked.
                self.withdrawal_waiting = self.withdrawals.try_recv().ok();
                self.withdrawal_waiting.is_some()
            },
            true = self.mailbox.readable(), if self.waiting.is_none() => true,
            else => false,
        }
    }

    fn poll_withdrawals(&mut self) -> bool {
        if self.withdrawal_waiting.is_none() {
            self.withdrawal_waiting = self.withdrawals.try_recv().ok();
            // Normal install processing can discover this work after the
            // cutoff turn has run. Wake once even though the lane is now empty.
            self.withdrawal_needs_turn = self.withdrawal_waiting.is_some();
        }
        self.withdrawal_waiting.is_some()
    }

    pub(super) fn begin_withdrawals(&mut self, execution: &mut RoutingState, through: u64) -> bool {
        debug_assert!(self.settling.is_empty());
        let waiting = self.poll_withdrawals();
        self.withdrawal_needs_turn = false;
        if !waiting
            || self
                .withdrawal_waiting
                .as_ref()
                .is_some_and(|batch| batch.after > through)
        {
            return false;
        }
        if let Some(batch) = self.withdrawal_waiting.take() {
            self.settling = batch.requests;
            self.settling.retain(|request| {
                request.partition() == execution.shard_id
                    && !request.retirement.cutoff.is_live()
                    && !request.retirement.cutoff.owner_drained(request.owner)
            });
            for request in &self.settling {
                execution.retire_worker_media(request);
            }
        }
        !self.settling.is_empty()
    }

    pub(super) fn finish_withdrawals(&mut self, execution: &mut RoutingState) {
        for request in self.settling.drain(..) {
            execution.confirm_worker_media_drain(request.retirement, request.owner);
        }
    }

    #[cfg(test)]
    pub(crate) fn take_withdrawals(&mut self) -> Option<WithdrawalBatch> {
        self.withdrawal_waiting
            .take()
            .or_else(|| self.withdrawals.try_recv().ok())
    }

    #[cfg(test)]
    pub(crate) fn take_worker_media(&mut self) -> Option<(u64, Box<WorkerMediaInstall>)> {
        let request = self.mailbox.try_recv().ok()?;
        let Operation::WorkerMedia(install) = request.operation else {
            panic!("expected worker-media install");
        };
        Some((request.after, install))
    }

    #[cfg(test)]
    pub(crate) fn take_feedback(&mut self) -> Option<(RoutePartition, u64, LocalFeedback)> {
        let request = self.mailbox.try_recv().ok()?;
        let Operation::Feedback(resident, feedback) = request.operation else {
            panic!("expected feedback request");
        };
        Some((resident, request.after, feedback))
    }

    #[cfg(test)]
    pub(super) fn drain(&mut self, core: &mut super::core::RoutingFixture) -> bool {
        let generation = core.applied_update_generation();
        self.drain_through(core, generation)
    }

    pub(super) fn drain_through(&mut self, core: &mut RoutingState, generation: u64) -> bool {
        for _ in 0..BUDGET {
            let Some(request) = self.waiting.take().or_else(|| self.mailbox.try_recv().ok()) else {
                return false;
            };
            if matches!(&request.operation, Operation::Feedback(resident, _) if core.shard_id() != *resident)
            {
                continue;
            }
            if matches!(&request.operation, Operation::WorkerMedia(install)
                if install.partition() != core.shard_id() || !install.cutoff().is_live())
            {
                continue;
            }
            // Inspect the priority lane after receiving the install: its sender
            // may have published a withdrawal since the update turn checked it.
            if (matches!(request.operation, Operation::WorkerMedia(_))
                && (!self.settling.is_empty() || self.poll_withdrawals()))
                || generation < request.after
            {
                self.waiting = Some(request);
                return false;
            }
            match request.operation {
                Operation::Anchor { publisher, result } => {
                    let _ = result.send(core.read_publisher_anchor(publisher));
                }
                Operation::Viewer {
                    child,
                    expires,
                    result,
                } => {
                    if let Some(observation) = core.read_viewer_projection(child, expires) {
                        let _ = result.send(observation);
                    }
                }
                Operation::Live(prepare) => {
                    prepare.apply(|child, lifetime| core.prepare_live_child(child, lifetime));
                }
                Operation::Relay(change, result) => {
                    let _ = result.send(core.apply_live_relay(*change));
                }
                Operation::PublisherSend(change, result) => {
                    let _ = result.send(core.apply_publisher_send(*change));
                }
                Operation::PublisherInterest(lease) => core.renew_publisher_interest(lease),
                Operation::PublisherObservation(observation) => {
                    core.observe_publisher_data_expectation(&observation);
                }
                Operation::Repair(prepare) => {
                    prepare.apply(|child, lifetime| core.prepare_data_repair(child, lifetime));
                }
                Operation::MediaRepair(prepare) => {
                    prepare.apply(|child, lifetime| core.prepare_media_repair(child, lifetime));
                }
                Operation::LocateRepair { lookup, result } => {
                    core.locate_peer_repair(*lookup, result);
                }
                Operation::Refresh(lookup) => core.refresh_peer_media(*lookup),
                Operation::Handoff(handoff) => core.handoff_peer_repair(*handoff),
                Operation::DataExpectation(notice, result) => {
                    if !result.is_closed() {
                        let _ = result.send(core.accept_network_data_expectation(notice));
                    }
                }
                Operation::RepairUnavailable(interest) => {
                    core.settle_unavailable_network_repair(interest);
                }
                Operation::Feedback(_, feedback) => {
                    core.receive_local_feedback(feedback, request.after);
                }
                Operation::WorkerMedia(install) => core.install_worker_media(&install),
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::super::core::RoutingFixture;
    use super::*;
    use crate::{
        clock::WallAnchor,
        entity::{ConnectionId, TrackKind},
        fabric_node::{
            fabric_owner::{
                membership::{ReceiverChange, ReceiverUpdate},
                revision::revision_channel,
                worker_media::{WorkerMediaControl, WorkerMediaRelation},
            },
            routing_port::{RoutingFact, SHARD_RECEIVER_UPDATE_BUDGET},
        },
        route::RoutePartition,
        route::publication::{DataPublisher, PublicationSource},
    };
    use pulsebeam_fabric::media::worker::{
        MediaAdmission as WorkerMediaCutoff, MediaOwner as WorkerMediaOwner,
    };
    use std::{num::NonZeroU64, time::SystemTime};

    #[test]
    fn owner_reads_do_not_overtake_partially_applied_updates() {
        let shard = RoutePartition::new(0);
        let (mut writer, updates) = revision_channel(shard);
        let now = Instant::now();
        let mut core = RoutingFixture::new(
            shard,
            1,
            1,
            WallAnchor::new(SystemTime::UNIX_EPOCH, now),
            updates,
        );
        let (sender, mut reads) = channel();
        let connection = ConnectionId::new();
        let publication = connection.fixture_publication(TrackKind::Data, "anchor");
        let publisher = DataPublisher {
            publication,
            connection,
            incarnation: NonZeroU64::MIN,
        };
        writer.stage_receiver_updates(
            1,
            (0..=SHARD_RECEIVER_UPDATE_BUDGET)
                .map(|_| ReceiverUpdate {
                    source: PublicationSource {
                        publication,
                        publisher: connection,
                    },
                    receiver_changes: vec![ReceiverChange::Withdraw(connection)],
                    remote_demand_change: None,
                })
                .collect(),
        );
        writer.publish().unwrap();
        let after = writer.published_through();
        let binding = WorkerMediaRelation {
            origin: shard,
            destination: RoutePartition::new(1),
            publication,
            incarnation: publisher.incarnation,
        };
        let install = |cutoff| WorkerMediaInstall::Sender {
            binding,
            group: None,
            control: WorkerMediaControl {
                cutoff,
                prepared: pulsebeam_fabric::media::worker::PreparedMediaControl::Unsequenced,
            },
        };
        let live = WorkerMediaCutoff::default();
        sender
            .try_install_worker_media(after, &install(live.clone()))
            .unwrap();
        let mut receipt = sender.publisher_anchor(after, publisher.into());
        let withdrawn = WorkerMediaCutoff::default();
        sender
            .try_install_worker_media(after, &install(withdrawn.clone()))
            .unwrap();

        assert_eq!(core.apply_updates(1), 0);
        reads.drain(&mut core);
        assert!(receipt.try_recv().is_err());
        assert!(core.pop_shard_event().is_none());

        withdrawn.fence();
        assert_eq!(core.apply_updates(1), 1);
        reads.drain(&mut core);
        assert!(receipt.try_recv().unwrap().is_none());
        assert!(matches!(
            core.pop_shard_event(),
            Some(RoutingFact::WorkerMediaInstalled(receipt))
                if receipt.binding == binding
                    && receipt.cutoff.same_lifetime(&live)
                    && receipt.side == WorkerMediaOwner::Sender
                    && !receipt.installed // This fixture has no installed publication.
        ));
        assert!(core.pop_shard_event().is_none());
    }
}
