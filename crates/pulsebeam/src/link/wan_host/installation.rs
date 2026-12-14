use std::{
    future::Future,
    pin::Pin,
    task::{Context, Poll},
};

use pulsebeam_runtime::sync::oneshot;

use super::*;
use crate::fabric::RefreshDemand;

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

    pub(crate) fn upstream(
        &self,
        input: LiveInput,
        cutoff: pulsebeam_link::BindingCutoff,
        deadline: wan::LiveDeadline,
    ) -> Upstream {
        Upstream {
            sender: self.sender.clone(),
            input,
            cutoff,
            deadline,
        }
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

pub(crate) struct Upstream {
    sender: pulsebeam_queue::Sender<Command>,
    pub(super) input: LiveInput,
    pub(super) deadline: wan::LiveDeadline,
    pub(super) cutoff: pulsebeam_link::BindingCutoff,
}

impl Upstream {
    pub(super) fn refresh(&self, expires: Instant, downstream: RefreshDemand) -> bool {
        self.cutoff.is_live()
            && crate::route::fabric::network_repair::supports_media_refresh(
                self.input.window.profile(),
            )
            && self
                .sender
                .try_send(Command::Pli(Box::new(Pli {
                    input: self.input,
                    binding: self.cutoff.id(),
                    expires,
                    downstream,
                })))
                .is_ok()
    }

    pub(crate) fn request(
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
        input: LiveInput,
        cutoff: &pulsebeam_link::BindingCutoff,
        deadline: &wan::LiveDeadline,
        observed: bool,
    ) {
        let (Some(port), Some(sender)) = (self.owner.refresh(), &self.sender) else {
            return;
        };
        // A prearmed window must carry a primary before taking over from a live parent.
        let replaces = |current: &Upstream| {
            !current.cutoff.is_live()
                || (observed && current.input.window.start() < input.window.start())
        };
        if port.0.load().as_deref().is_none_or(replaces) {
            port.0.rcu(|current| {
                if cutoff.is_live() && current.as_deref().is_none_or(replaces) {
                    Some(std::sync::Arc::new(Upstream {
                        sender: sender.clone(),
                        input,
                        cutoff: cutoff.clone(),
                        deadline: deadline.clone(),
                    }))
                } else {
                    current.clone()
                }
            });
        }
    }
}

#[derive(Default)]
pub(crate) struct RefreshPort(arc_swap::ArcSwapOption<Upstream>);

impl RefreshPort {
    pub(crate) fn owns(&self, cutoff: &pulsebeam_link::BindingCutoff) -> bool {
        self.0
            .load()
            .as_deref()
            .is_some_and(|active| active.cutoff.id() == cutoff.id() && active.cutoff.is_live())
    }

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
        viewer.is_live() && target.refresh(expires, RefreshDemand::Viewer(viewer.clone()))
    }
}

pub(crate) struct LiveBinding {
    pub source: crate::fabric::Source,
    pub cutoff: pulsebeam_link::BindingCutoff,
}

impl std::fmt::Debug for LiveBinding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LiveBinding")
            .field("cutoff", &self.cutoff)
            .finish()
    }
}

pub(crate) struct Pli {
    pub(super) input: LiveInput,
    pub(super) binding: pulsebeam_link::BindingId,
    pub(super) expires: Instant,
    pub(super) downstream: RefreshDemand,
}

pub(crate) struct UpstreamMiss {
    pub input: LiveInput,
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
    NackUpstream(Box<UpstreamMiss>),
    Pli(Box<Pli>),
}

impl From<ReceiveCommand> for Command {
    fn from(command: ReceiveCommand) -> Self {
        Self::Receive(command)
    }
}

pub(crate) enum LiveTarget {
    Local(Vec<ChildInstall<LiveNetworkChild>>),
    Transit(Box<LiveInput>, pulsebeam_link::BindingCutoff),
}

impl LiveTarget {
    fn prepare(self) -> Result<(Vec<Destination>, Receipts<LiveNetworkChild>), Error> {
        match self {
            Self::Transit(input, cutoff) => Ok((
                vec![Destination {
                    input: *input,
                    cutoff,
                    observer: None,
                }],
                Vec::new(),
            )),
            Self::Local(children) => children
                .into_iter()
                .map(|ChildInstall { child, tx, receipt }| {
                    if tx.delivery_tag() != delivery_tag(child.destination) {
                        return Err(Error::Binding);
                    }
                    let cutoff = tx.cutoff().ok_or(Error::Binding)?;
                    Ok((
                        Destination {
                            input: child.input,
                            cutoff,
                            observer: Some(tx),
                        },
                        (child, receipt),
                    ))
                })
                .collect(),
        }
    }
}

pub(crate) enum ReceiveCommand {
    Live {
        publication: BoundImport,
        deadline: wan::LiveDeadline,
        timing: Option<crate::route::fabric::WindowTiming>,
        activity: Option<ReceiveActivity>,
        rtx: Option<NonZeroU32>,
        target: LiveTarget,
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
            Self::Live {
                target: LiveTarget::Transit(_, cutoff),
                ..
            } => vec![cutoff.clone()],
            Self::Live {
                target: LiveTarget::Local(children),
                ..
            } => children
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
            Self::Live {
                target: LiveTarget::Transit(input, _),
                ..
            } => Some(input.window),
            Self::Live {
                target: LiveTarget::Local(children),
                ..
            } => Some(children.first()?.child.input.window),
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
                .any(|destination| destination.observer.as_ref() == Some(tx)),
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
                deadline,
                timing,
                activity,
                rtx,
                target,
                report,
            } => {
                let result = target.prepare().and_then(|(destinations, receipts)| {
                    let mut route = self.stage_live_receive(
                        now,
                        deadline,
                        timing,
                        destinations,
                        publication,
                        activity,
                    )?;
                    route.repair = rtx.map(super::ReceiveRepair::new);
                    Ok(Route::Live(Box::new(route), receipts))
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
                .any(|destination| destination.observer.as_ref() == Some(tx))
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
                .all(|destination| destination.cutoff.is_live()),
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
            && let Some(destination) = route.destinations.first()
        {
            route.publication.activate(
                destination.input,
                &destination.cutoff,
                &route.deadline,
                false,
            );
        }
    }
}
