#[cfg(all(test, target_os = "linux", not(feature = "sim")))]
use pulsebeam_link::BindingId;
use pulsebeam_link::{BindError, BindingCutoff};

#[cfg(all(test, target_os = "linux", not(feature = "sim")))]
use pulsebeam_fabric::wan::egress::Funding;
pub(super) use pulsebeam_fabric::wan::egress::{
    BudgetReader, Egress, Install, MediaInbox, MediaSenders,
};
#[cfg(all(test, target_os = "linux", not(feature = "sim")))]
pub(super) use pulsebeam_fabric::wan::schedule::PACKETS_PER_FLOW;

use super::*;

pub(super) fn media_channels() -> (MediaSenders, MediaInbox, BudgetReader) {
    pulsebeam_fabric::wan::egress::media_channels(
        #[cfg(feature = "sim")]
        Some(crate::sim_metrics::record_routing_counter),
        #[cfg(not(feature = "sim"))]
        None,
    )
}

impl Commands {
    pub(crate) fn install_send(
        &self,
        cutoff: BindingCutoff,
        window: Window,
        acknowledged: Window,
        spec: WindowSpec,
        policy: SendPolicy,
        parent: Option<SendParent>,
    ) -> Result<PendingTx, BindError> {
        let (install, pending) =
            self.media
                .request(cutoff, window, acknowledged, spec, policy, parent);
        self.try_send(Command::Send(Box::new(install)))?;
        Ok(pending)
    }
}

impl WanHost {
    pub(super) fn install_send(&mut self, now: Instant, install: Install) {
        self.egress
            .install_send(now, self.origin, &mut self.driver, install);
    }

    #[cfg(all(test, target_os = "linux", not(feature = "sim")))]
    pub(crate) fn protection_funding(
        &self,
        now: Instant,
        binding: BindingId,
        window: Window,
        deadline: Instant,
        protected_udp_bytes: usize,
    ) -> Option<Funding> {
        self.egress.protection_funding(
            now,
            self.origin,
            binding,
            window,
            deadline,
            protected_udp_bytes,
        )
    }

    pub(super) fn drain_media(&mut self, now: Instant) {
        self.egress
            .drain_media(now, self.origin, &mut self.driver, &mut self.socket);
        self.sync_lease(now);
    }
}

#[cfg(test)]
use pulsebeam_fabric::wan::egress::Media;

#[cfg(test)]
pub(crate) struct SendFixture {
    links: pulsebeam_link::LinkControl<ShardFrame>,
    window: Window,
    sender: pulsebeam_queue::Sender<Media>,
    receiver: pulsebeam_queue::Receiver<Media>,
}

#[cfg(test)]
impl SendFixture {
    pub(crate) fn new(window: Window, expires: Instant) -> (Self, NetworkId, WanTx) {
        Self::with_capacity(window, expires, NonZeroUsize::MIN)
    }

    pub(crate) fn with_capacity(
        window: Window,
        expires: Instant,
        capacity: NonZeroUsize,
    ) -> (Self, NetworkId, WanTx) {
        let mut links = pulsebeam_link::LinkControl::new(|| LinkTime::from_nanos(0)).unwrap();
        let peer = links.reserve_network_id().unwrap();
        let (sender, receiver) = pulsebeam_queue::bounded(capacity);
        let tx = WanTx::fixed_live(
            links.reserve_wan_send(peer).unwrap(),
            window,
            expires,
            sender.clone(),
        );
        (
            Self {
                links,
                window,
                sender,
                receiver,
            },
            peer,
            tx,
        )
    }

    pub(crate) fn replacement(&mut self, peer: NetworkId, previous: &WanTx) -> WanTx {
        WanTx::fixed_live(
            self.links.reserve_wan_send(peer).unwrap(),
            self.window,
            previous.expires(),
            self.sender.clone(),
        )
    }

    pub(crate) fn take(&mut self) -> Option<(u64, Option<OmissionRun>)> {
        let media = self.receiver.try_recv().ok()?;
        Some(media.identity())
    }
}
