use std::{io, num::NonZeroUsize};

use pulsebeam_queue as mailbox;
use pulsebeam_runtime::{
    rt::{RunnableJoin, RunnableJoins},
    sync::{CancellationToken, oneshot},
    task::JoinSet,
};

use crate::{control::controller::SignalingProtocol, shard::events::ParticipantBinding};

use super::{
    owner::{RtcActivation, RtcMessage, RtcStart},
    rtc_install,
};

const EVENT_CAPACITY: NonZeroUsize = NonZeroUsize::new(256).unwrap();
const LIFETIME_CAPACITY: NonZeroUsize = NonZeroUsize::new(rtc_install::PENDING_LIMIT).unwrap();

pub(crate) struct Ready {
    pub(crate) who: ParticipantBinding,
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

pub(crate) struct Residence {
    starts: mailbox::Sender<PendingStart>,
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

    pub(crate) async fn readable(&mut self) -> bool {
        self.events.readable().await
    }

    pub(crate) fn take(&mut self) -> Option<RtcMessage> {
        self.events.try_recv().ok()
    }
}

pub(crate) struct Monitor {
    requests: mailbox::Receiver<PendingStart>,
    notices: mailbox::Sender<RtcMessage>,
}

pub(crate) fn channel() -> (Residence, Monitor) {
    let (starts, requests) = mailbox::bounded(LIFETIME_CAPACITY);
    let (notices, events) = mailbox::bounded(EVENT_CAPACITY);
    (
        Residence {
            starts,
            notices: notices.clone(),
            events,
        },
        Monitor { requests, notices },
    )
}

impl Monitor {
    pub(crate) async fn run(mut self, stop: CancellationToken) -> io::Result<()> {
        let mut starts = JoinSet::<(Ready, RunnableJoin)>::new();
        let mut joins = RunnableJoins::default();
        loop {
            let notice = pulsebeam_runtime::select! {
                _ = stop.cancelled() => return Ok(()),
                request = self.requests.recv() => {
                    let Some(PendingStart { who, start, profile, installed }) = request else {
                        return Ok(());
                    };
                    starts.spawn(async move {
                        let (join, activation) = start.wait_ready().await;
                        (Ready { who, profile, installed, activation }, join)
                    });
                    continue;
                },
                Some(started) = starts.join_next(), if !starts.is_empty() => {
                    let (ready, join) = started.map_err(io::Error::other)?;
                    joins.track(ready.who, join);
                    RtcMessage::Started(ready)
                },
                () = joins.readable() => {
                    let Some((who, result)) = joins.try_recv() else { continue; };
                    RtcMessage::Joined(who, result)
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
