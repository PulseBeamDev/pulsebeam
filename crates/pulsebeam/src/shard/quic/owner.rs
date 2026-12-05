use std::{
    future::Future,
    io,
    num::NonZeroUsize,
    pin::{Pin, pin},
    task::{Context, Poll},
};

use pulsebeam_agent_quic::{quiche_driver::OutputId, quiche_edge::ServerCid, records::Denial};
use pulsebeam_queue as mailbox;
use pulsebeam_runtime::{
    net::UdpTxSlot,
    rt::{RunnableIo, RunnableService},
    sync::oneshot,
    time::Instant,
};

use crate::{control::api::creation::Delivery, quic_routes::AssociationBinding};

use super::{
    Association, Control, InstallIdentity, Installed, Session,
    ingress::{ConnectionHandle, Packet},
};

type Reply = oneshot::Receiver<Result<Delivery, Denial>>;

/// Affine loan to the home shard for a fabric and UDP turn. The association is
/// never accessed from two workers, and a sealed datagram (including a blocked
/// one) goes back to its owner with the same driver receipt and source tuple.
pub(super) struct Turn {
    pub handle: ConnectionHandle,
    pub port: Box<Association>,
    pub session: Session,
    pub response: Option<Result<Delivery, Denial>>,
    pub received: bool,
}

pub(super) struct Credit {
    pub port: Box<Association>,
    pub session: Session,
    pub again: bool,
    pub app_deadline: Option<Instant>,
    pub reply: Option<Reply>,
}

pub(super) struct Link {
    ingress: mailbox::Sender<Packet>,
    ready: mailbox::Sender<()>,
    credit: mailbox::Sender<Credit>,
    pub aliases: Vec<ServerCid>,
    pub binding: AssociationBinding,
    pub tx: UdpTxSlot<OutputId>,
    pub pre_admission: bool,
    pub redeeming: bool,
    pub identity: Option<InstallIdentity>,
    pub controls: std::collections::VecDeque<Control>,
    pub retiring: bool,
}

impl Link {
    fn new(
        ingress: mailbox::Sender<Packet>,
        ready: mailbox::Sender<()>,
        credit: mailbox::Sender<Credit>,
        aliases: Vec<ServerCid>,
        binding: AssociationBinding,
    ) -> Self {
        Self {
            ingress,
            ready,
            credit,
            aliases,
            binding,
            tx: Default::default(),
            pre_admission: true,
            redeeming: false,
            identity: None,
            controls: Default::default(),
            retiring: false,
        }
    }

    #[cfg(test)]
    pub(super) fn attached_for_test(identity: InstallIdentity) -> Self {
        let mut link = Self::new(
            mailbox::bounded(NonZeroUsize::MIN).0,
            mailbox::bounded(NonZeroUsize::MIN).0,
            mailbox::bounded(NonZeroUsize::MIN).0,
            Vec::new(),
            AssociationBinding::new(
                crate::id::ShardId::new(0),
                std::num::NonZeroU64::MIN,
                crate::quic_routes::BootstrapId::new(std::num::NonZeroU64::MIN),
            )
            .unwrap(),
        );
        link.identity = Some(identity);
        link.pre_admission = false;
        link
    }

    pub fn receive(&self, packet: Packet) {
        // QUIC recovers traffic dropped at the bounded ingress queue. Control
        // wakes and the unique port credit have dedicated capacity.
        let _ = self.ingress.try_send(packet);
    }

    pub fn wake(&self) {
        let _ = self.ready.try_send(());
    }

    pub fn recycle(&self, credit: Credit) -> Result<(), Option<Box<Installed>>> {
        self.credit.try_send(credit).map_err(|error| match error {
            mailbox::TrySendError::Closed(credit) | mailbox::TrySendError::Full(credit) => {
                credit.session.installed
            }
        })
    }
}

pub(super) struct Owner {
    handle: ConnectionHandle,
    ingress: mailbox::Receiver<Packet>,
    ready: mailbox::Receiver<()>,
    returned: mailbox::Receiver<Credit>,
    turns: mailbox::Sender<Turn>,
    state: Option<(Box<Association>, Session)>,
    again: bool,
    reply: Option<Reply>,
    app_deadline: Option<Instant>,
}

impl Owner {
    pub fn pair(
        handle: ConnectionHandle,
        port: Box<Association>,
        turns: mailbox::Sender<Turn>,
        cid: ServerCid,
        binding: AssociationBinding,
    ) -> (Link, Self) {
        let (send, ingress) = mailbox::bounded(NonZeroUsize::new(64).unwrap_or(NonZeroUsize::MIN));
        let (wake, ready) = mailbox::bounded(NonZeroUsize::MIN);
        let (credit, returned) = mailbox::bounded(NonZeroUsize::MIN);
        (
            Link::new(send, wake, credit, vec![cid], binding),
            Self {
                handle,
                ingress,
                ready,
                returned,
                turns,
                state: Some((port, Session::new(handle))),
                again: true,
                reply: None,
                app_deadline: None,
            },
        )
    }
}

impl RunnableService for Owner {
    fn poll_runnable(&mut self, io: &mut RunnableIo, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.state.is_none() {
            let Some(credit) = std::task::ready!(pin!(self.returned.recv()).poll(cx)) else {
                return Poll::Ready(Ok(()));
            };
            self.state = Some((credit.port, credit.session));
            self.again = credit.again;
            self.app_deadline = credit.app_deadline;
            if let Some(reply) = credit.reply {
                debug_assert!(self.reply.is_none());
                self.reply = Some(reply);
            }
        }
        let kicked = match pin!(self.ready.recv()).poll(cx) {
            Poll::Ready(None) => return Poll::Ready(Ok(())),
            Poll::Ready(Some(())) => true,
            Poll::Pending => false,
        };
        let packet = match pin!(self.ingress.recv()).poll(cx) {
            Poll::Ready(Some(packet)) => Some(packet),
            Poll::Pending => None,
            Poll::Ready(None) => return Poll::Ready(Ok(())),
        };
        let response = self.reply.as_mut().and_then(|reply| {
            if let Poll::Ready(result) = Pin::new(reply).poll(cx) {
                Some(result.unwrap_or(Err(Denial::AttemptUnavailable)))
            } else {
                None
            }
        });
        if response.is_some() {
            self.reply = None;
        }
        let Some((port, _)) = &self.state else {
            return Poll::Ready(Err(io::Error::other("missing QUIC turn credit")));
        };
        let transport_now = std::time::Instant::now();
        let runtime_now = Instant::now();
        // The runtime timer and the QUIC clock can disagree in simulation.
        // Arm from the remaining time so an early wake cannot spin the owner.
        let transport_deadline = port.next_deadline().and_then(|deadline| {
            runtime_now.checked_add(deadline.saturating_duration_since(transport_now))
        });
        let timer = io
            .poll_deadline(
                cx,
                transport_deadline
                    .into_iter()
                    .chain(self.app_deadline)
                    .min(),
            )
            .is_ready();
        if !(self.again || kicked || packet.is_some() || response.is_some() || timer) {
            return Poll::Pending;
        }
        let Some((mut port, session)) = self.state.take() else {
            return Poll::Ready(Err(io::Error::other("missing QUIC turn credit")));
        };
        let received = packet.is_some();
        if let Some(packet) = packet {
            packet.receive(&mut port, transport_now);
        }
        port.tick(transport_now);
        let turn = Turn {
            handle: self.handle,
            port,
            session,
            response,
            received,
        };
        match self.turns.try_send(turn) {
            Ok(()) => {
                // Register for the returned credit on the next poll, even if
                // the shard has not installed its waker yet.
                io.yield_after_tick(cx);
                Poll::Pending
            }
            Err(mailbox::TrySendError::Closed(_)) => Poll::Ready(Ok(())),
            Err(mailbox::TrySendError::Full(_)) => {
                Poll::Ready(Err(io::Error::other("QUIC turn credit overflow")))
            }
        }
    }
}
