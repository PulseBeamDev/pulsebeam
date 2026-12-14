use std::{
    future::Future,
    pin::Pin,
    task::{Context, Poll},
};

use pulsebeam_runtime::sync::oneshot;

use super::*;

type Report = oneshot::Sender<Result<Window, Error>>;

pub(crate) struct Commands {
    peer: NetworkId,
    pub(super) sender: pulsebeam_queue::Sender<Command>,
    pub(super) media: super::egress::MediaSenders,
    budget: super::egress::BudgetReader,
}

impl Commands {
    pub(super) fn new(
        peer: NetworkId,
        sender: pulsebeam_queue::Sender<Command>,
        media: super::egress::MediaSenders,
        budget: super::egress::BudgetReader,
    ) -> Self {
        Self {
            peer,
            sender,
            media,
            budget,
        }
    }

    pub(crate) fn video_share(&self, now: Instant) -> Option<(u32, Instant)> {
        (*self.budget.borrow())
            .filter(|budget| now < budget.expires)
            .map(|budget| (budget.share_bps, budget.expires))
    }

    pub(crate) fn peer(&self) -> NetworkId {
        self.peer
    }

    pub(crate) fn import(&self, owner: crate::fabric::Import) -> BoundImport {
        BoundImport {
            sender: owner.refresh().map(|_| self.sender.clone()),
            owner,
        }
    }

    pub(crate) fn live_binding(
        &self,
        window: Window,
        cutoff: pulsebeam_link::BindingCutoff,
        source: Option<crate::fabric::Source>,
    ) -> LiveBinding {
        LiveBinding {
            source,
            cutoff,
            feedback: crate::route::fabric::network_repair::supports_media_refresh(
                window.profile(),
            )
            .then(|| self.sender.clone()),
        }
    }

    pub(crate) fn repair_upstream(
        &self,
        input: LiveNetworkChild,
        cutoff: pulsebeam_link::BindingCutoff,
    ) -> RepairUpstream {
        RepairUpstream {
            sender: self.sender.clone(),
            input,
            cutoff,
        }
    }

    pub(crate) fn select_projection(
        &self,
        window: Window,
        incarnation: std::num::NonZeroU64,
    ) -> Result<oneshot::Receiver<bool>, pulsebeam_link::BindError> {
        let (receipt, confirmation) = oneshot::channel();
        self.try_send(Command::SelectProjection {
            window,
            incarnation,
            receipt,
        })?;
        Ok(confirmation)
    }

    pub(crate) fn try_send(
        &self,
        command: impl Into<Command>,
    ) -> Result<(), pulsebeam_link::BindError> {
        self.sender
            .try_send(command.into())
            .map_err(|error| match error {
                pulsebeam_queue::TrySendError::Full(_) => pulsebeam_link::BindError::Capacity,
                pulsebeam_queue::TrySendError::Closed(_) => pulsebeam_link::BindError::Closed,
            })
    }
}

impl Drop for Commands {
    fn drop(&mut self) {
        self.sender.close();
    }
}

#[derive(Clone)]
pub(crate) struct RepairUpstream {
    sender: pulsebeam_queue::Sender<Command>,
    input: LiveNetworkChild,
    cutoff: pulsebeam_link::BindingCutoff,
}

impl RepairUpstream {
    pub(super) fn request(
        &self,
        position: u64,
        expires: Instant,
        downstream: &pulsebeam_link::BindingCutoff,
    ) {
        if self.cutoff.is_live() {
            let _ = self
                .sender
                .try_send(Command::NackUpstream(Box::new(UpstreamMiss {
                    input: self.input,
                    binding: self.cutoff.id(),
                    downstream: downstream.clone(),
                    position,
                    expires,
                })));
        }
    }
}

pub(crate) struct BoundImport {
    pub(super) owner: crate::fabric::Import,
    sender: Option<pulsebeam_queue::Sender<Command>>,
}

impl BoundImport {
    #[allow(
        clippy::disallowed_types,
        reason = "publish an immutable feedback capability only on window changes"
    )]
    pub(super) fn activate(
        &self,
        input: LiveNetworkChild,
        cutoff: &pulsebeam_link::BindingCutoff,
        observed: bool,
    ) {
        let (Some(port), Some(sender)) = (self.owner.refresh(), &self.sender) else {
            return;
        };
        // A prearmed window must carry a primary before taking over from a live parent.
        let replaces = |current: &RepairUpstream| {
            !current.cutoff.is_live()
                || (observed
                    && current
                        .input
                        .window
                        .zip(input.window)
                        .is_some_and(|(a, b)| a.start() < b.start()))
        };
        if port.0.load().as_deref().is_none_or(replaces) {
            port.0.rcu(|current| {
                if cutoff.is_live() && current.as_deref().is_none_or(replaces) {
                    Some(std::sync::Arc::new(RepairUpstream {
                        sender: sender.clone(),
                        input,
                        cutoff: cutoff.clone(),
                    }))
                } else {
                    current.clone()
                }
            });
        }
    }
}

#[derive(Default)]
pub(crate) struct RefreshPort(arc_swap::ArcSwapOption<RepairUpstream>);

impl RefreshPort {
    pub(crate) fn request(&self, viewer: &crate::fabric::Match) -> bool {
        let target = self.0.load();
        let Some(target) = target.as_ref() else {
            return false;
        };
        let Some(expires) =
            Instant::now().checked_add(crate::route::fabric::network_repair::MAX_REPAIR_LIFETIME)
        else {
            return false;
        };
        viewer.is_live()
            && target.cutoff.is_live()
            && target
                .sender
                .try_send(Command::Pli(Box::new(Pli::Live {
                    input: target.input,
                    binding: target.cutoff.id(),
                    expires,
                    downstream: Some(RefreshDemand::Viewer(viewer.clone())),
                })))
                .is_ok()
    }
}

pub(crate) enum RefreshDemand {
    Peer(RefreshRequest),
    Viewer(crate::fabric::Match),
}

impl RefreshDemand {
    pub(super) fn live_at(&self, now: Instant) -> bool {
        match self {
            Self::Peer(request) => request.live_at(now),
            Self::Viewer(viewer) => viewer.is_live(),
        }
    }
}

pub(crate) struct LiveBinding {
    pub source: Option<crate::fabric::Source>,
    pub cutoff: pulsebeam_link::BindingCutoff,
    feedback: Option<pulsebeam_queue::Sender<Command>>,
}

impl std::fmt::Debug for LiveBinding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LiveBinding")
            .field("cutoff", &self.cutoff)
            .field("refresh", &self.feedback.is_some())
            .finish()
    }
}

impl LiveBinding {
    #[cfg(test)]
    pub(crate) fn without_refresh(cutoff: pulsebeam_link::BindingCutoff) -> Self {
        Self {
            source: None,
            cutoff,
            feedback: None,
        }
    }

    pub(crate) fn request_refresh(
        &self,
        input: LiveNetworkChild,
        expires: Instant,
        downstream: Option<RefreshRequest>,
    ) {
        if self.cutoff.is_live()
            && let Some(sender) = &self.feedback
        {
            let _ = sender.try_send(Command::Pli(Box::new(Pli::Live {
                input,
                binding: self.cutoff.id(),
                expires,
                downstream: downstream.map(RefreshDemand::Peer),
            })));
        }
    }
}

pub(crate) enum Pli {
    Live {
        input: LiveNetworkChild,
        binding: pulsebeam_link::BindingId,
        expires: Instant,
        downstream: Option<RefreshDemand>,
    },
    Warm {
        window: Window,
        downstream: RefreshRequest,
    },
}

pub(crate) struct UpstreamMiss {
    pub input: LiveNetworkChild,
    pub binding: pulsebeam_link::BindingId,
    pub downstream: pulsebeam_link::BindingCutoff,
    pub position: u64,
    pub expires: Instant,
}

pub(crate) struct ChildInstall<T> {
    pub child: T,
    pub tx: LinkTx<ShardFrame>,
    pub receipt: oneshot::Receiver<Option<T>>,
}

pub(crate) enum Command {
    #[cfg(all(test, target_os = "linux", not(feature = "sim")))]
    CheckLease(oneshot::Sender<bool>),
    Receive(ReceiveCommand),
    Send(Box<super::egress::Install>),
    Warm(super::warm::Install),
    ForwardWarm(Box<super::warm::Forward>),
    LookupWarm(super::warm::Lookup),
    NackUpstream(Box<UpstreamMiss>),
    Pli(Box<Pli>),
    SelectProjection {
        window: Window,
        incarnation: std::num::NonZeroU64,
        receipt: oneshot::Sender<bool>,
    },
}

impl From<ReceiveCommand> for Command {
    fn from(command: ReceiveCommand) -> Self {
        Self::Receive(command)
    }
}

pub(crate) enum ReceiveCommand {
    Live {
        publication: Option<BoundImport>,
        expires: Instant,
        deadline: Option<wan::LiveDeadline>,
        timing: Option<crate::route::fabric::WindowTiming>,
        activity: Option<ReceiveActivity>,
        rtx: Option<NonZeroU32>,
        children: Vec<ChildInstall<LiveNetworkChild>>,
        report: Report,
    },
    MediaRepair {
        install: Box<ChildInstall<MediaRepairChild>>,
        report: Report,
    },
}

impl ReceiveCommand {
    fn cutoffs(&self, host: &WanHost) -> Vec<pulsebeam_link::BindingCutoff> {
        let cutoff = |tx: &LinkTx<ShardFrame>| {
            if host.receive_tx_in_use(tx) {
                None
            } else {
                tx.cutoff()
            }
        };
        match self {
            Self::Live { children, .. } => children
                .iter()
                .filter_map(|child| cutoff(&child.tx))
                .collect(),
            Self::MediaRepair { install, .. } => cutoff(&install.tx).into_iter().collect(),
        }
    }

    fn report(self) -> Report {
        match self {
            Self::Live { report, .. } | Self::MediaRepair { report, .. } => report,
        }
    }

    fn window(&self) -> Option<Window> {
        match self {
            Self::Live { children, .. } => children.first()?.child.window,
            Self::MediaRepair { install, .. } => Some(install.child.window),
        }
    }
}

type Receipts<T> = Vec<(T, oneshot::Receiver<Option<T>>)>;

pub(super) struct Pending {
    path: Lease,
    report: Report,
    route: Route,
    outcome: Poll<bool>,
}

enum Route {
    Live(Box<LiveReceive>, Receipts<LiveNetworkChild>),
    Repair(Box<PendingRepair>),
}

struct PendingRepair {
    route: RepairReceive,
    child: MediaRepairChild,
    receipt: oneshot::Receiver<Option<MediaRepairChild>>,
}

impl Route {
    fn ticket(&self) -> Staged<Window> {
        match self {
            Self::Live(route, _) => route.window,
            Self::Repair(repair) => repair.route.window,
        }
    }

    fn uses(&self, tx: &LinkTx<ShardFrame>) -> bool {
        match self {
            Self::Live(route, _) => route
                .destinations
                .iter()
                .any(|destination| destination.tx == *tx),
            Self::Repair(repair) => repair.route.tx == *tx,
        }
    }

    fn poll(&mut self, mut cx: Option<&mut Context<'_>>) -> Poll<bool> {
        match self {
            Self::Live(_, receipts) => {
                let mut accepted = true;
                receipts.retain_mut(|(expected, receipt)| {
                    match poll_receipt(*expected, receipt, cx.as_deref_mut()) {
                        Poll::Pending => true,
                        Poll::Ready(acknowledged) => {
                            accepted &= acknowledged;
                            false
                        }
                    }
                });
                if !accepted || receipts.is_empty() {
                    Poll::Ready(accepted)
                } else {
                    Poll::Pending
                }
            }
            Self::Repair(repair) => poll_receipt(repair.child, &mut repair.receipt, cx),
        }
    }
}

fn poll_receipt<T: Copy + Eq>(
    expected: T,
    receipt: &mut oneshot::Receiver<Option<T>>,
    cx: Option<&mut Context<'_>>,
) -> Poll<bool> {
    if let Some(cx) = cx {
        return Pin::new(receipt)
            .poll(cx)
            .map(|result| result.ok() == Some(Some(expected)));
    }
    match receipt.try_recv() {
        Ok(ack) => Poll::Ready(ack == Some(expected)),
        Err(oneshot::error::TryRecvError::Empty) => Poll::Pending,
        Err(oneshot::error::TryRecvError::Closed) => Poll::Ready(false),
    }
}

impl Pending {
    pub(super) fn expires(&self) -> std::time::Instant {
        self.route.ticket().spec().expires
    }

    fn poll(&mut self, cx: Option<&mut Context<'_>>) -> Poll<bool> {
        if self.outcome.is_pending() {
            self.outcome = self.route.poll(cx);
        }
        self.outcome
    }

    pub(super) fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        if self.report.poll_closed(cx).is_ready() {
            return Poll::Ready(());
        }
        self.poll(Some(cx)).map(|_| ())
    }
}

impl WanHost {
    /// The controller sends actual shard-update receipt receivers here. No
    /// transport route becomes usable until all exact child installs commit.
    pub(crate) fn install(&mut self, now: Instant, command: ReceiveCommand) {
        self.fence_stale(now);
        let cutoffs = command.cutoffs(self);
        let reject = |report: Report, error| {
            for cutoff in &cutoffs {
                cutoff.fence();
            }
            let _ = report.send(Err(error));
        };
        let Some(path) = self.driver.lease(now.into_std()) else {
            reject(command.report(), Error::Binding);
            return;
        };
        let Some(window) = command.window() else {
            reject(command.report(), Error::Binding);
            return;
        };
        let ssrc = window.ssrc();
        if self.pending.contains_key(&ssrc)
            || self.receives.contains_key(&ssrc)
            || self.repairs.contains_key(&ssrc)
            || self.warm.contains_key(&ssrc)
        {
            reject(command.report(), Error::Binding);
            return;
        }
        if self.pending.len() == self.pending_capacity {
            reject(command.report(), Error::Capacity);
            return;
        }
        let (result, report) = match command {
            ReceiveCommand::Live {
                publication,
                expires,
                deadline,
                timing,
                activity,
                rtx,
                children,
                report,
            } => {
                let (destinations, receipts) = children
                    .into_iter()
                    .map(|ChildInstall { child, tx, receipt }| {
                        (Destination { child, tx }, (child, receipt))
                    })
                    .unzip();
                let result = self
                    .stage_live_receive(now, expires, deadline, timing, destinations, activity)
                    .map(|mut route| {
                        route.publication = publication;
                        route.repair = rtx.map(super::ReceiveRepair::new);
                        Route::Live(Box::new(route), receipts)
                    });
                (result, report)
            }
            ReceiveCommand::MediaRepair { install, report } => {
                let ChildInstall { child, tx, receipt } = *install;
                let result = self
                    .stage_media_repair_receive(now, child, tx)
                    .map(|route| {
                        Route::Repair(Box::new(PendingRepair {
                            route,
                            child,
                            receipt,
                        }))
                    });
                (result, report)
            }
        };
        match result {
            Ok(route) => {
                self.pending.insert(
                    ssrc,
                    Pending {
                        path,
                        report,
                        route,
                        outcome: Poll::Pending,
                    },
                );
            }
            Err(error) => {
                reject(report, error);
            }
        }
    }

    pub(super) fn receive_tx_in_use(&self, tx: &LinkTx<ShardFrame>) -> bool {
        self.receives.values().any(|route| {
            route
                .destinations
                .iter()
                .any(|destination| destination.tx == *tx)
        }) || self.repairs.values().any(|route| route.tx == *tx)
            || self.pending.values().any(|pending| pending.route.uses(tx))
    }

    pub(super) fn advance_installations(&mut self, now: Instant) {
        let lease = self.driver.lease(now.into_std());
        let mut finished = Vec::new();
        for (&ssrc, pending) in &mut self.pending {
            let ready = if lease != Some(pending.path)
                || now.into_std() >= pending.expires()
                || pending.report.is_closed()
            {
                Poll::Ready(false)
            } else {
                pending.poll(None)
            };
            if let Poll::Ready(accepted) = ready {
                finished.push((ssrc, accepted));
            }
        }
        for (ssrc, acknowledged) in finished {
            let Some(pending) = self.pending.remove(&ssrc) else {
                continue;
            };
            self.finish_install(now, pending, acknowledged);
        }
    }

    fn finish_install(&mut self, now: Instant, pending: Pending, acknowledged: bool) {
        let Pending { route, report, .. } = pending;
        let ticket = route.ticket();
        let live = match &route {
            Route::Live(route, _) => route
                .destinations
                .iter()
                .all(|destination| destination.tx.is_live()),
            Route::Repair(repair) => {
                let route = &repair.route;
                route.tx.is_live() && route.parent.is_live()
            }
        };
        let rtx = match &route {
            Route::Live(route, _) => route
                .repair
                .as_ref()
                .map(|repair| (repair.alias, ticket.descriptor().payload_types())),
            Route::Repair(_) => None,
        };
        let window = ticket.descriptor();
        let activation = if acknowledged && live {
            self.driver
                .activate(now.into_std(), ticket, window, ticket.spec(), rtx)
                .map_err(Error::from)
        } else {
            Err(Error::Binding)
        };
        if let Err(error) = activation {
            drop(route);
            self.driver.retire(ticket);
            let _ = report.send(Err(error));
            return;
        }
        let ssrc = ticket.spec().ssrc;
        match route {
            Route::Live(route, _) => {
                self.receives.insert(ssrc, *route);
            }
            Route::Repair(repair) => {
                self.repairs.insert(ssrc, repair.route);
            }
        }
        if report.send(Ok(window)).is_err() {
            self.receives.remove(&ssrc);
            self.repairs.remove(&ssrc);
            self.driver.retire(ticket);
        } else if let Some(route) = self.receives.get(&ssrc)
            && let Some(publication) = &route.publication
            && let Some(destination) = route.destinations.first()
            && let Some(cutoff) = destination.tx.cutoff()
        {
            publication.activate(destination.child, &cutoff, false);
        }
    }
}
