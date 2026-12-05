use std::num::NonZeroUsize;

use pulsebeam_core::fabric::wan::{OmissionRun, Window};
use pulsebeam_fabric::wan::egress::Media;
use pulsebeam_link::{LinkTime, NetworkId};

use super::*;

pub(crate) struct SendFixture {
    links: pulsebeam_link::LinkControl<WanDelivery>,
    window: Window,
    sender: pulsebeam_queue::Sender<Media>,
    receiver: pulsebeam_queue::Receiver<Media>,
}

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
