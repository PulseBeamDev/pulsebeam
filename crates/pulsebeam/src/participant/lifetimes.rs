use std::{
    future::poll_fn,
    io,
    num::NonZeroUsize,
    task::{Context, Poll},
};

use pulsebeam_queue as mailbox;
use pulsebeam_runtime::{
    rt::{RunnableJoin, RunnableJoins, UdpDrainObserver},
    sync::{CancellationToken, oneshot},
    task::JoinSet,
};

use crate::{
    control::controller::SignalingProtocol,
    entity::ConnectionId,
    ice_tcp::{WriterRetirement, WriterRetirementWake},
    shard::events::ParticipantBinding,
};

use super::{
    owner::{RtcActivation, RtcMessage, RtcOwnerEvent, RtcStart},
    rtc_install,
};

const EVENT_CAPACITY: NonZeroUsize = NonZeroUsize::new(256).unwrap();
const LIFETIME_CAPACITY: NonZeroUsize = NonZeroUsize::new(rtc_install::PENDING_LIMIT).unwrap();

pub(crate) struct Ready {
    pub(crate) profile: SignalingProtocol,
    pub(crate) installed: oneshot::Sender<rtc_install::Receipt>,
    pub(crate) activation: io::Result<RtcActivation>,
}

struct PendingStart {
    who: ParticipantBinding,
    start: RtcStart,
    profile: SignalingProtocol,
    installed: oneshot::Sender<rtc_install::Receipt>,
}

#[derive(Clone, Copy)]
pub(crate) enum DrainTarget {
    Owner(ParticipantBinding),
    Output,
}

struct Drain {
    target: DrainTarget,
    udp: Vec<(ConnectionId, UdpDrainObserver)>,
    tcp: Vec<WriterRetirement>,
    wake: WriterRetirementWake,
}

impl Drain {
    fn poll(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), ConnectionId>> {
        let mut waiting = false;
        for (connection, udp) in &self.udp {
            match udp.poll_disposition(cx) {
                Poll::Ready(()) if udp.is_lost() => return Poll::Ready(Err(*connection)),
                Poll::Ready(()) => {}
                Poll::Pending => waiting = true,
            }
        }
        while let Some(writer) = self.tcp.last() {
            if self.wake.poll(cx, Some(writer)).is_pending() {
                return Poll::Pending;
            }
            self.tcp.pop();
        }
        if waiting {
            Poll::Pending
        } else {
            Poll::Ready(Ok(()))
        }
    }
}

pub(crate) struct Residence {
    starts: mailbox::Sender<PendingStart>,
    drains: mailbox::Sender<Drain>,
    notices: mailbox::Sender<RtcMessage>,
    events: mailbox::Receiver<RtcMessage>,
}

impl Residence {
    pub(crate) fn notice_sender(&self) -> mailbox::Sender<RtcMessage> {
        self.notices.clone()
    }

    pub(crate) fn start(
        &self,
        who: ParticipantBinding,
        start: RtcStart,
        profile: SignalingProtocol,
        installed: oneshot::Sender<rtc_install::Receipt>,
    ) -> bool {
        self.starts
            .try_send(PendingStart {
                who,
                start,
                profile,
                installed,
            })
            .is_ok()
    }

    pub(crate) fn watch_drain(
        &self,
        target: DrainTarget,
        udp: Vec<(ConnectionId, UdpDrainObserver)>,
        tcp: Vec<WriterRetirement>,
    ) -> bool {
        self.drains
            .try_send(Drain {
                target,
                udp,
                tcp,
                wake: Default::default(),
            })
            .is_ok()
    }

    pub(crate) async fn readable(&mut self) -> bool {
        self.events.readable().await
    }

    pub(crate) fn take(&mut self) -> Option<RtcMessage> {
        self.events.try_recv().ok()
    }
}

pub(crate) struct Monitor {
    requests: mailbox::Receiver<PendingStart>,
    drains: mailbox::Receiver<Drain>,
    notices: mailbox::Sender<RtcMessage>,
}

pub(crate) fn channel() -> (Residence, Monitor) {
    let (starts, requests) = mailbox::bounded(LIFETIME_CAPACITY);
    let (drains, drain_requests) = mailbox::bounded(LIFETIME_CAPACITY);
    let (notices, events) = mailbox::bounded(EVENT_CAPACITY);
    (
        Residence {
            starts,
            drains,
            notices: notices.clone(),
            events,
        },
        Monitor {
            requests,
            drains: drain_requests,
            notices,
        },
    )
}

impl Monitor {
    pub(crate) async fn run(mut self, stop: CancellationToken) -> io::Result<()> {
        let mut starts = JoinSet::<(ParticipantBinding, Ready, RunnableJoin)>::new();
        let mut joins = RunnableJoins::default();
        // Poll all observed UDP receipts with this task's waker, including a
        // receipt shared by an output cutoff and owner retirement.
        let mut drains = Vec::<Drain>::with_capacity(2);
        loop {
            let notice = pulsebeam_runtime::select! {
                _ = stop.cancelled() => return Ok(()),
                request = self.requests.recv() => {
                    let Some(PendingStart { who, start, profile, installed }) = request else {
                        return Ok(());
                    };
                    starts.spawn(async move {
                        let (join, activation) = start.wait_ready().await;
                        (who, Ready { profile, installed, activation }, join)
                    });
                    continue;
                },
                request = self.drains.recv() => {
                    let Some(drain) = request else { return Ok(()); };
                    drains.push(drain);
                    continue;
                },
                (index, result) = poll_fn(|cx| {
                    for (index, drain) in drains.iter_mut().enumerate() {
                        if let Poll::Ready(result) = drain.poll(cx) {
                            return Poll::Ready((index, result));
                        }
                    }
                    Poll::Pending
                }), if !drains.is_empty() => {
                    RtcMessage::Drained(drains.swap_remove(index).target, result)
                },
                Some(started) = starts.join_next(), if !starts.is_empty() => {
                    let (who, ready, join) = started.map_err(io::Error::other)?;
                    joins.track(who, join);
                    RtcMessage::Owner(who, RtcOwnerEvent::Started(ready))
                },
                () = joins.readable() => {
                    let Some((who, result)) = joins.try_recv() else { continue; };
                    RtcMessage::Owner(who, RtcOwnerEvent::Joined(result))
                },
            };
            // Use the same FIFO as owner notices so the exit cannot pass the
            // last notice from a runnable that has already joined.
            pulsebeam_runtime::select! {
                _ = stop.cancelled() => return Ok(()),
                delivered = self.notices.send(notice) => {
                    if delivered.is_err() { return Ok(()); }
                },
            }
        }
    }
}
