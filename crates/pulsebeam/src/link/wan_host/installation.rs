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
    pub(crate) publications: crate::fabric::Control,
    pub(super) sender: pulsebeam_queue::Sender<Command>,
    pub(super) media: super::egress::MediaSenders,
    budget: super::egress::BudgetReader,
}

impl Commands {
    pub(super) fn new(
        peer: NetworkId,
        publications: crate::fabric::Control,
        sender: pulsebeam_queue::Sender<Command>,
        media: super::egress::MediaSenders,
        budget: super::egress::BudgetReader,
    ) -> Self {
        Self {
            peer,
            publications,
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
            sender: self.sender.clone(),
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
            && self.input.emission.peer_refresh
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

    pub(super) fn request(&self, position: u64, waiter: crate::fabric::RepairTarget) {
        UpstreamMiss::send(
            &self.sender,
            self.input.window,
            &self.cutoff,
            position,
            waiter,
        );
    }
}

/// The same installation gate travels with the packet and its return path.
/// A feedback request never looks up a publication's current parent.
#[allow(
    clippy::disallowed_types,
    reason = "one immutable return path per staged receive binding"
)]
pub(crate) type ReturnPath = std::sync::Arc<ReceiveGate>;

pub(crate) struct ReceiveGate {
    pub cutoff: pulsebeam_link::BindingCutoff,
    sender: Option<pulsebeam_queue::Sender<Command>>,
}

impl std::fmt::Debug for ReceiveGate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.cutoff.fmt(f)
    }
}

impl ReceiveGate {
    #[cfg(test)]
    pub(crate) fn fixture(cutoff: pulsebeam_link::BindingCutoff) -> ReturnPath {
        Self {
            cutoff,
            sender: None,
        }
        .into()
    }

    #[cfg(test)]
    pub(crate) fn capture(
        cutoff: pulsebeam_link::BindingCutoff,
    ) -> (ReturnPath, impl FnMut() -> Option<UpstreamMiss>) {
        let (sender, mut receiver) = pulsebeam_queue::bounded(std::num::NonZeroUsize::MIN);
        (
            Self {
                cutoff,
                sender: Some(sender),
            }
            .into(),
            move || {
                let Command::NackUpstream(miss) = receiver.try_recv().ok()? else {
                    panic!("expected a repair request")
                };
                Some(*miss)
            },
        )
    }

    pub(crate) fn request(&self, window: Window, repair: crate::fabric::ViewerRepair) {
        if let Some(sender) = &self.sender
            && let Some(position) = repair.miss.scope().source_position()
        {
            UpstreamMiss::send(
                sender,
                window,
                &self.cutoff,
                position,
                crate::fabric::RepairTarget::Viewer(repair),
            );
        }
    }
}

pub(crate) struct BoundImport {
    pub(super) owner: crate::fabric::Import,
    sender: pulsebeam_queue::Sender<Command>,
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
        let Some(port) = self.owner.refresh() else {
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
                        sender: self.sender.clone(),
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
        let Some(expires) = Instant::now().checked_add(crate::fabric::MAX_REPAIR_LIFETIME) else {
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
    pub window: Window,
    pub position: u64,
    pub(super) waiter: super::Waiter,
}

impl UpstreamMiss {
    #[cfg(test)]
    pub(crate) fn respond(
        self,
        now: Instant,
        packet: &crate::fabric::SharedPacket,
        before_return: impl FnOnce(),
    ) {
        let parent = packet.parent().unwrap();
        assert_eq!(parent.window, self.window);
        assert_eq!(parent.path.cutoff.id(), self.waiter.cutoff.id());
        assert_eq!(self.position, packet.position);
        let mut repair =
            super::ReceiveRepair::new(std::num::NonZeroU32::MIN, crate::fabric::REORDER_WAIT);
        repair.observe(
            packet.arrival.into_std(),
            packet.position,
            parent.expires.into_std(),
        );
        assert!(repair.request(now, self.position, parent.expires.into_std(), self.waiter));
        assert!(repair.poll(now.into_std()).is_some());
        before_return();
        assert!(repair.waiters.complete(now, packet));
    }

    fn send(
        sender: &pulsebeam_queue::Sender<Command>,
        window: Window,
        cutoff: &pulsebeam_link::BindingCutoff,
        position: u64,
        target: crate::fabric::RepairTarget,
    ) {
        if cutoff.is_live() && window.contains(position) {
            let waiter = super::Waiter {
                cutoff: cutoff.clone(),
                target,
            };
            let _ = sender.try_send(Command::NackUpstream(Box::new(Self {
                window,
                position,
                waiter,
            })));
        }
    }
}

pub(crate) struct ChildInstall {
    pub child: LiveNetworkChild,
    pub cutoff: pulsebeam_link::BindingCutoff,
    pub receipt: oneshot::Receiver<Option<LiveNetworkChild>>,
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
    Local(Vec<ChildInstall>),
    Transit(Box<LiveInput>, pulsebeam_link::BindingCutoff),
}

impl LiveTarget {
    fn prepare(
        self,
        feedback: Option<&pulsebeam_queue::Sender<Command>>,
    ) -> (Vec<Destination>, Receipts) {
        let path = |cutoff| {
            ReceiveGate {
                cutoff,
                sender: feedback.cloned(),
            }
            .into()
        };
        match self {
            Self::Transit(input, cutoff) => (
                vec![Destination {
                    input: *input,
                    path: path(cutoff),
                    address: None,
                }],
                Vec::new(),
            ),
            Self::Local(children) => children
                .into_iter()
                .map(
                    |ChildInstall {
                         child,
                         cutoff,
                         receipt,
                     }| {
                        (
                            Destination {
                                input: child.input,
                                path: path(cutoff),
                                address: Some(child.destination),
                            },
                            (child, receipt),
                        )
                    },
                )
                .unzip(),
        }
    }
}

pub(crate) struct ReceiveCommand {
    pub publication: BoundImport,
    pub deadline: wan::LiveDeadline,
    pub timing: Option<pulsebeam_clock::deadline::PacketTiming>,
    pub activity: Option<ReceiveActivity>,
    pub rtx: Option<NonZeroU32>,
    pub target: LiveTarget,
    pub report: Report,
}

type Receipts = Vec<(
    LiveNetworkChild,
    oneshot::Receiver<Option<LiveNetworkChild>>,
)>;

pub(super) struct Pending {
    path: Lease,
    report: Report,
    route: LiveReceive,
    receipts: Receipts,
    outcome: Poll<bool>,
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
        self.route.window.spec().expires
    }

    fn poll(&mut self, cx: Option<&mut Context<'_>>) -> Poll<bool> {
        if self.outcome.is_pending() {
            let mut cx = cx;
            let mut accepted = true;
            self.receipts.retain_mut(|(expected, receipt)| {
                match poll_receipt(*expected, receipt, cx.as_deref_mut()) {
                    Poll::Pending => true,
                    Poll::Ready(acknowledged) => {
                        accepted &= acknowledged;
                        false
                    }
                }
            });
            if !accepted || self.receipts.is_empty() {
                self.outcome = Poll::Ready(accepted);
            }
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
        let ReceiveCommand {
            publication,
            deadline,
            timing,
            activity,
            rtx,
            target,
            report,
        } = command;
        let (mut destinations, receipts) = target.prepare(rtx.map(|_| &publication.sender));
        let reject = |error| {
            for destination in &destinations {
                if !self.owns_cutoff(destination.path.cutoff.id()) {
                    destination.path.cutoff.fence();
                }
            }
            error
        };
        let Some(path) = self.driver.lease(now.into_std()) else {
            let _ = report.send(Err(reject(Error::Binding)));
            return;
        };
        if self.pending.len() == self.pending_capacity {
            let _ = report.send(Err(reject(Error::Capacity)));
            return;
        }
        let Some(first) = destinations.first() else {
            let _ = report.send(Err(Error::Binding));
            return;
        };
        let ssrc = first.input.window.ssrc();
        if self.pending.contains_key(&ssrc)
            || self.receives.contains_key(&ssrc)
            || destinations
                .iter()
                .any(|d| self.owns_cutoff(d.path.cutoff.id()))
        {
            let _ = report.send(Err(reject(Error::Binding)));
            return;
        }
        match self.stage_live_receive(
            now,
            deadline,
            timing,
            &mut destinations,
            publication,
            activity,
        ) {
            Ok(mut route) => {
                // Whole streams can still fill settled holes. A DD projection
                // loses its reference chain at settlement, so leave time for RTX.
                let reorder = if route
                    .publication
                    .owner
                    .publisher()
                    .emission()
                    .selects_dd_encoding()
                {
                    super::Timing::REORDER
                } else {
                    crate::fabric::REORDER_WAIT
                };
                route.repair = rtx.map(|alias| super::ReceiveRepair::new(alias, reorder));
                self.pending.insert(
                    ssrc,
                    Pending {
                        path,
                        report,
                        route,
                        receipts,
                        outcome: Poll::Pending,
                    },
                );
            }
            Err(error) => {
                for destination in destinations {
                    destination.path.cutoff.fence();
                }
                let _ = report.send(Err(error));
            }
        }
    }

    fn owns_cutoff(&self, binding: pulsebeam_link::BindingId) -> bool {
        self.receives
            .values()
            .chain(self.pending.values().map(|pending| &pending.route))
            .any(|route| {
                route
                    .destinations
                    .iter()
                    .any(|destination| destination.path.cutoff.id() == binding)
            })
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
        let ticket = route.window;
        let live = route
            .destinations
            .iter()
            .all(|destination| destination.path.cutoff.is_live());
        let rtx = route
            .repair
            .as_ref()
            .map(|repair| (repair.alias, ticket.descriptor().payload_types()));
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
        self.receives.insert(ssrc, route);
        if report.send(Ok(window)).is_err() {
            self.receives.remove(&ssrc);
            self.driver.retire(ticket);
        } else if let Some(route) = self.receives.get(&ssrc)
            && let Some(destination) = route.destinations.first()
        {
            route.publication.activate(
                destination.input,
                &destination.path.cutoff,
                &route.deadline,
                false,
            );
        }
    }
}
