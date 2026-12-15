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

pub(crate) enum Command {
    #[cfg(all(test, target_os = "linux", not(feature = "sim")))]
    CheckLease(oneshot::Sender<bool>),
    Receive(Box<ReceiveCommand>),
    Send(Box<super::egress::Install>),
    NackUpstream(Box<UpstreamMiss>),
    Pli(Box<Pli>),
}

impl From<ReceiveCommand> for Command {
    fn from(command: ReceiveCommand) -> Self {
        Self::Receive(Box::new(command))
    }
}

pub(crate) struct ReceiveCommand {
    pub publication: BoundImport,
    pub deadline: wan::LiveDeadline,
    pub timing: Option<pulsebeam_clock::deadline::PacketTiming>,
    pub activity: Option<ReceiveActivity>,
    pub rtx: Option<NonZeroU32>,
    pub input: LiveInput,
    pub cutoff: pulsebeam_link::BindingCutoff,
    pub report: Report,
}

impl WanHost {
    pub(crate) fn install(&mut self, now: Instant, command: ReceiveCommand) {
        self.fence_stale(now);
        if self
            .receives
            .values()
            .any(|route| route.path.cutoff.id() == command.cutoff.id())
        {
            let _ = command.report.send(Err(Error::Binding));
            return;
        }
        let ticket = self.stage_live_receive(now, &command);
        let ReceiveCommand {
            publication,
            deadline,
            timing,
            activity,
            rtx,
            input,
            cutoff,
            report,
        } = command;
        let ticket = match ticket {
            Ok(ticket) => ticket,
            Err(error) => {
                cutoff.fence();
                let _ = report.send(Err(error));
                return;
            }
        };

        let window = ticket.descriptor();
        // DD projection loses its reference chain at settlement. Leave time for RTX.
        let reorder = if input.emission.selects_dd_encoding() {
            super::Timing::REORDER
        } else {
            crate::fabric::REORDER_WAIT
        };
        let repair = rtx.map(|alias| super::ReceiveRepair::new(alias, reorder));
        let pair = repair.as_ref().map(|r| (r.alias, window.payload_types()));
        if let Err(error) =
            self.driver
                .activate(now.into_std(), ticket, window, ticket.spec(), pair)
        {
            self.driver.retire(ticket);
            cutoff.fence();
            let _ = report.send(Err(error.into()));
            return;
        }

        if !cutoff.is_live() || report.send(Ok(window)).is_err() {
            cutoff.fence();
            self.driver.retire(ticket);
            return;
        }
        publication.activate(input, &cutoff, &deadline, false);
        let path = ReturnPath::new(ReceiveGate {
            cutoff,
            sender: rtx.map(|_| publication.sender.clone()),
        });
        let domain = if activity.as_ref().is_some_and(|activity| activity.protected) {
            InputDomain::Protected
        } else {
            InputDomain::Full
        };
        self.receives.insert(
            window.ssrc(),
            LiveReceive {
                publication,
                window: ticket,
                last_pli: None,
                domain,
                deadline,
                activity,
                timing: timing.filter(|point| point.position() == input.sequence_anchor),
                input,
                path,
                repair,
            },
        );
    }

    fn stage_live_receive(
        &mut self,
        now: Instant,
        command: &ReceiveCommand,
    ) -> Result<Staged<Window>, Error> {
        let input = command.input;
        let window = input.window;
        let source = command.publication.owner.publisher().source();
        let protected = command
            .activity
            .as_ref()
            .is_some_and(|activity| activity.protected);
        if self.lease.is_none()
            || command.report.is_closed()
            || self.receives.contains_key(&window.ssrc())
            || (protected
                && (window.profile() != pulsebeam_core::fabric::Profile::H264
                    || !input.emission.carries_video_dd()))
            || !input.valid_window()
            || input.ingress.association != self.id
            || source.publication() != input.publication
            || source.emission() != input.emission
            || source.incarnation() != input.incarnation
            || !command.cutoff.is_live()
        {
            return Err(Error::Binding);
        }
        let spec = WindowSpec {
            authority: input.incarnation,
            direction: Direction::Receive,
            start: window.start(),
            ssrc: window.ssrc(),
            purpose: Purpose::Live,
            expires: command.deadline.expires(),
        };
        self.driver
            .stage_with_deadline(
                now.into_std(),
                self.binding(),
                spec,
                window,
                Some(command.deadline.clone()),
            )
            .map_err(Error::from)
    }
}
