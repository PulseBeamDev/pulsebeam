use std::num::NonZeroUsize;

use pulsebeam_queue as mailbox;
use pulsebeam_runtime::sync::oneshot;

use crate::{
    entity::ConnectionId, participant::ConnectionConfig, route::NodeTransportAddress,
    socket_ingress::SocketAddress,
};

// Every offer owns one of the controller's pending materialization slots. Even
// if every slot selects the same residence, the offers fit without a backlog.
pub(crate) const PENDING_LIMIT: usize = 16;

pub(crate) type Receipt = (ConnectionId, NodeTransportAddress, Option<usize>);

#[derive(Debug)]
pub(crate) struct Request {
    pub(crate) transport: NodeTransportAddress,
    pub(crate) ingress: Option<SocketAddress>,
    pub(crate) config: Box<ConnectionConfig>,
    pub(crate) ack: oneshot::Sender<bool>,
}

pub(crate) struct Offer {
    pub(crate) request: Request,
    pub(crate) installed: oneshot::Sender<Receipt>,
    pub(crate) activation: Option<oneshot::Receiver<()>>,
}

pub(crate) struct Activation {
    release: oneshot::Sender<()>,
    wake: mailbox::Sender<()>,
}

impl Activation {
    pub(crate) fn release(self) {
        if self.release.send(()).is_ok() {
            // A pending notification covers all releases. It carries no install authority.
            let _ = self.wake.try_send(());
        }
    }
}

pub(crate) struct Port {
    offers: mailbox::Sender<Offer>,
    wake: mailbox::Sender<()>,
}

pub(crate) struct Resident {
    offers: mailbox::Receiver<Offer>,
    wake: mailbox::Receiver<()>,
}

pub(crate) fn rendezvous() -> (Port, Resident) {
    let (send, receive) = mailbox::bounded(const { NonZeroUsize::new(PENDING_LIMIT).unwrap() });
    let (wake, ready) = mailbox::bounded(NonZeroUsize::MIN);
    (
        Port { offers: send, wake },
        Resident {
            offers: receive,
            wake: ready,
        },
    )
}

impl Port {
    pub(crate) fn offer(
        &self,
        request: Request,
        installed: oneshot::Sender<Receipt>,
        deferred: bool,
    ) -> Option<Activation> {
        let (activation, release) = if deferred {
            let (release, activation) = oneshot::channel();
            (Some(activation), Some(release))
        } else {
            (None, None)
        };
        // Dropping an unaccepted offer closes both receipts, including the
        // preparation acknowledgement, and releases its resident reservation.
        self.offers
            .try_send(Offer {
                request,
                installed,
                activation,
            })
            .ok()?;
        release.map(|release| Activation {
            release,
            wake: self.wake.clone(),
        })
    }
}

impl Resident {
    pub(crate) async fn readable(&mut self) -> bool {
        pulsebeam_runtime::select! {
            true = self.offers.readable() => true,
            // The mailbox retains readiness across a canceled wait.
            true = self.wake.readable() => true,
            else => false,
        }
    }

    pub(crate) fn activated(&mut self) -> bool {
        self.wake.try_recv().is_ok()
    }

    pub(crate) fn take(&mut self) -> Option<Offer> {
        self.offers.try_recv().ok()
    }
}
