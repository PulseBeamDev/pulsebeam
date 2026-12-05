use std::{
    future::Future,
    pin::Pin,
    task::{Context, Poll},
};

use pulsebeam_runtime::sync::oneshot;

use super::*;

type Report = oneshot::Sender<Result<Window, Error>>;

pub struct Commands<D: Delivery> {
    peer: NetworkId,
    sender: pulsebeam_queue::Sender<Command<D>>,
    pub(super) media: egress::MediaSenders,
    budget: egress::BudgetReader,
}

impl<D: Delivery> Commands<D> {
    pub(super) fn new(
        peer: NetworkId,
        sender: pulsebeam_queue::Sender<Command<D>>,
        media: egress::MediaSenders,
        budget: egress::BudgetReader,
    ) -> Self {
        Self {
            peer,
            sender,
            media,
            budget,
        }
    }

    pub fn video_share(&self, now: Instant) -> Option<(u32, Instant)> {
        (*self.budget.borrow())
            .filter(|budget| now < budget.expires)
            .map(|budget| (budget.share_bps, budget.expires))
    }

    pub fn try_send(&self, command: ReceiveCommand<D>) -> Result<(), pulsebeam_link::BindError> {
        self.enqueue(Command::Receive(command))
    }

    pub fn peer(&self) -> NetworkId {
        self.peer
    }

    pub fn select_projection(
        &self,
        window: Window,
        incarnation: std::num::NonZeroU64,
    ) -> Result<oneshot::Receiver<bool>, pulsebeam_link::BindError> {
        let (receipt, confirmation) = oneshot::channel();
        self.enqueue(Command::SelectProjection {
            window,
            incarnation,
            receipt,
        })?;
        Ok(confirmation)
    }

    pub(super) fn enqueue(&self, command: Command<D>) -> Result<(), pulsebeam_link::BindError> {
        self.sender.try_send(command).map_err(|error| match error {
            pulsebeam_queue::TrySendError::Full(_) => pulsebeam_link::BindError::Capacity,
            pulsebeam_queue::TrySendError::Closed(_) => pulsebeam_link::BindError::Closed,
        })
    }
}

pub struct ChildInstall<D: Delivery, T> {
    pub child: T,
    pub tx: LinkTx<D::Frame>,
    pub receipt: oneshot::Receiver<Option<T>>,
}

pub(super) enum Command<D: Delivery> {
    Receive(ReceiveCommand<D>),
    Send(Box<egress::Install>),
    Warm(warm::Install),
    ForwardWarm(Box<warm::Forward>),
    LookupWarm(warm::Lookup),
    SelectProjection {
        window: Window,
        incarnation: std::num::NonZeroU64,
        receipt: oneshot::Sender<bool>,
    },
}

pub enum ReceiveCommand<D: Delivery> {
    Live {
        expires: Instant,
        deadline: Option<wan::LiveDeadline>,
        timing: Option<WindowTiming>,
        activity: Option<ReceiveActivity>,
        children: Vec<ChildInstall<D, LiveNetworkChild<D::Address>>>,
        report: Report,
    },
    Repair {
        parent: LiveNetworkChild<D::Address>,
        install: Box<ChildInstall<D, RepairChild<D::Address>>>,
        report: Report,
    },
    MediaRepair {
        install: Box<ChildInstall<D, MediaRepairChild<D::Address>>>,
        report: Report,
    },
}

impl<D: Delivery> ReceiveCommand<D> {
    fn cutoffs(&self, host: &WanHost<D>) -> Vec<pulsebeam_link::BindingCutoff> {
        let cutoff = |tx: &LinkTx<D::Frame>| {
            if host.receive_tx_in_use(tx) {
                None
            } else {
                tx.local_cutoff()
            }
        };
        match self {
            Self::Live { children, .. } => children
                .iter()
                .filter_map(|child| cutoff(&child.tx))
                .collect(),
            Self::Repair { install, .. } => cutoff(&install.tx).into_iter().collect(),
            Self::MediaRepair { install, .. } => cutoff(&install.tx).into_iter().collect(),
        }
    }

    fn report(self) -> Report {
        match self {
            Self::Live { report, .. }
            | Self::Repair { report, .. }
            | Self::MediaRepair { report, .. } => report,
        }
    }

    fn window(&self) -> Option<Window> {
        match self {
            Self::Live { children, .. } => children.first()?.child.window,
            Self::Repair { install, .. } => install.child.window,
            Self::MediaRepair { install, .. } => Some(install.child.window),
        }
    }
}

type Receipts<T> = Vec<(T, oneshot::Receiver<Option<T>>)>;

pub(super) struct Pending<D: Delivery> {
    path: Lease,
    report: Report,
    route: Route<D>,
    outcome: Poll<bool>,
}

enum Route<D: Delivery> {
    Live(Box<LiveReceive<D>>, Receipts<LiveNetworkChild<D::Address>>),
    Repair(Box<PendingRepair<D>>),
}

struct PendingRepair<D: Delivery> {
    route: RepairReceive<D>,
    receipt: RepairReceipt<D::Address>,
}

enum RepairReceipt<A> {
    Data(RepairChild<A>, oneshot::Receiver<Option<RepairChild<A>>>),
    Media(
        MediaRepairChild<A>,
        oneshot::Receiver<Option<MediaRepairChild<A>>>,
    ),
}

impl<A: Copy + Eq> RepairReceipt<A> {
    fn poll(&mut self, cx: Option<&mut Context<'_>>) -> Poll<bool> {
        match self {
            Self::Data(child, receipt) => poll_receipt(*child, receipt, cx),
            Self::Media(child, receipt) => poll_receipt(*child, receipt, cx),
        }
    }
}

impl<D: Delivery> Route<D> {
    fn ticket(&self) -> Staged<Window> {
        match self {
            Self::Live(route, _) => route.window,
            Self::Repair(repair) => repair.route.window,
        }
    }

    fn fence(&self) {
        match self {
            Self::Live(route, _) => fence_receive(route),
            Self::Repair(repair) => fence_destination(&repair.route.tx),
        }
    }

    fn uses(&self, tx: &LinkTx<D::Frame>) -> bool {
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
            Self::Repair(repair) => repair.receipt.poll(cx),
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

impl<D: Delivery> Pending<D> {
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

impl<D: Delivery> WanHost<D> {
    /// The transport route becomes usable only after all exact child install
    /// receipts arrive from their shard owners.
    pub(super) fn install(&mut self, now: Instant, command: ReceiveCommand<D>) {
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
                expires,
                deadline,
                timing,
                activity,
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
                    .map(|route| Route::Live(Box::new(route), receipts));
                (result, report)
            }
            ReceiveCommand::Repair {
                parent,
                install,
                report,
            } => {
                let ChildInstall { child, tx, receipt } = *install;
                let result = self
                    .stage_repair_receive(now, parent, child, tx)
                    .map(|route| {
                        Route::Repair(Box::new(PendingRepair {
                            route,
                            receipt: RepairReceipt::Data(child, receipt),
                        }))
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
                            receipt: RepairReceipt::Media(child, receipt),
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

    pub(super) fn receive_tx_in_use(&self, tx: &LinkTx<D::Frame>) -> bool {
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

    fn finish_install(&mut self, now: Instant, pending: Pending<D>, acknowledged: bool) {
        let Pending { route, report, .. } = pending;
        let ticket = route.ticket();
        let live = match &route {
            Route::Live(route, _) => route
                .destinations
                .iter()
                .all(|destination| destination.tx.is_live()),
            Route::Repair(repair) => {
                let route = &repair.route;
                route.tx.is_live() && Self::has_live_parent(&self.receives, route.parent, &route.tx)
            }
        };
        let result = if acknowledged && live {
            self.driver
                .activate(now.into_std(), ticket, ticket.descriptor(), ticket.spec())
                .map(|()| ticket.descriptor())
                .map_err(Error::from)
        } else {
            Err(Error::Binding)
        };
        let installed = result.is_ok();
        if report.send(result).is_ok() && installed {
            let ssrc = ticket.spec().ssrc;
            match route {
                Route::Live(route, _) => {
                    self.receives.insert(ssrc, *route);
                }
                Route::Repair(repair) => {
                    self.repairs.insert(ssrc, repair.route);
                }
            }
        } else {
            route.fence();
            self.driver.retire(ticket);
        }
    }
}

impl<D: Delivery> Commands<D> {
    pub fn install_send(
        &self,
        cutoff: pulsebeam_link::BindingCutoff,
        window: Window,
        acknowledged: Window,
        spec: WindowSpec,
        policy: SendPolicy,
        parent: Option<SendParent>,
    ) -> Result<PendingTx, pulsebeam_link::BindError> {
        let (install, pending) =
            self.media
                .request(cutoff, window, acknowledged, spec, policy, parent);
        self.enqueue(Command::Send(Box::new(install)))?;
        Ok(pending)
    }
}
