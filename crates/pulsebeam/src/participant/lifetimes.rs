use std::{
    future::poll_fn,
    io,
    num::NonZeroUsize,
    task::{Context, Poll},
};

use pulsebeam_queue as mailbox;
use pulsebeam_runtime::{
    rt::{RunnableJoin, RunnableJoins, RunnableRegistrar, UdpDrainObserver, UdpWritePort},
    sync::{CancellationToken, oneshot, watch},
    task::JoinSet,
};

use crate::{
    clock::reference::Snapshot,
    control::controller::SignalingProtocol,
    entity::ConnectionId,
    fabric_node::events::ParticipantBinding,
    ice_aliases::{Addressed, Target},
    ice_tcp::{WriterRetirement, WriterRetirementWake},
    route::NodeTransportAddress,
    socket_ingress::SocketAddress,
};

use super::{
    ConnectionConfig,
    batcher::Handoff,
    media_authority::MediaAuthority,
    owner::{
        RtcActivation, RtcAdmission, RtcLink, RtcMessage, RtcOwnerEvent, RtcRegistration, RtcStart,
        WhepOutput,
    },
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

pub(crate) struct Attached {
    pub(crate) link: RtcLink,
    pub(crate) authority: MediaAuthority,
    pub(crate) whep: Option<WhepOutput>,
}

pub(crate) struct Residence {
    registrar: RunnableRegistrar,
    worker: usize,
    udp: Option<UdpWritePort<Handoff>>,
    clock: watch::Receiver<Snapshot>,
    installs: rtc_install::Resident,
    starts: mailbox::Sender<PendingStart>,
    drains: mailbox::Sender<Drain>,
    notices: mailbox::Sender<RtcMessage>,
    events: mailbox::Receiver<RtcMessage>,
}

impl Residence {
    fn registration(
        &self,
        who: ParticipantBinding,
        transport: NodeTransportAddress,
        port: SocketAddress,
    ) -> RtcRegistration {
        RtcRegistration {
            who,
            ingress: Addressed {
                target: Target {
                    address: transport,
                    connection: who.connection_id,
                },
                port,
            },
            clock: self.clock.clone(),
            output: self.notices.clone(),
            udp_port: self.udp.clone(),
        }
    }

    pub(crate) fn attach(
        &self,
        who: ParticipantBinding,
        transport: NodeTransportAddress,
        ingress: SocketAddress,
        config: ConnectionConfig,
        installed: oneshot::Sender<rtc_install::Receipt>,
    ) -> io::Result<Attached> {
        let profile = config.profile;
        let RtcAdmission {
            link,
            start,
            authority,
            whep,
        } = RtcLink::register(
            &self.registrar,
            self.worker,
            self.registration(who, transport, ingress),
            config,
        )?;
        if !self.start(who, start, profile, installed) {
            link.stop();
            return Err(io::Error::other("RTC activation monitor is unavailable"));
        }
        Ok(Attached {
            link,
            authority,
            whep,
        })
    }

    #[cfg(test)]
    pub(crate) fn register_fixture(
        &self,
        who: ParticipantBinding,
        transport: NodeTransportAddress,
        ingress: SocketAddress,
        take: impl FnOnce(usize) -> Option<(super::Connection, MediaAuthority)>,
    ) -> io::Result<(RtcLink, RtcStart, MediaAuthority)> {
        RtcLink::register_with(
            &self.registrar,
            self.worker,
            &mut None,
            self.registration(who, transport, ingress),
            take,
        )
    }

    fn start(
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

    /// The caller must have observed the owner's join before retiring its writers.
    pub(crate) fn watch_joined_owner_drain(
        &self,
        who: ParticipantBinding,
        link: &RtcLink,
        mut tcp: Vec<WriterRetirement>,
    ) -> Result<bool, ConnectionId> {
        let udp = link
            .active_udp()
            .into_iter()
            .map(|write| (who.connection_id, write.drain))
            .collect::<Vec<_>>();
        link.extend_retiring_writers(&mut tcp);
        self.watch_drain(DrainTarget::Owner(who), udp, tcp)
    }

    pub(crate) fn watch_output_drain(
        &self,
        udp: Vec<(ConnectionId, UdpDrainObserver)>,
    ) -> Result<bool, ConnectionId> {
        self.watch_drain(DrainTarget::Output, udp, Vec::new())
    }

    fn watch_drain(
        &self,
        target: DrainTarget,
        udp: Vec<(ConnectionId, UdpDrainObserver)>,
        tcp: Vec<WriterRetirement>,
    ) -> Result<bool, ConnectionId> {
        let connection = match target {
            DrainTarget::Owner(who) => {
                if udp.is_empty() && tcp.iter().all(WriterRetirement::is_retired) {
                    return Ok(false);
                }
                who.connection_id
            }
            DrainTarget::Output => {
                let Some(&(connection, _)) = udp.first() else {
                    return Ok(false);
                };
                connection
            }
        };
        for (_, writer) in &udp {
            writer.request_cutoff();
        }
        self.drains
            .try_send(Drain {
                target,
                udp,
                tcp,
                wake: Default::default(),
            })
            .map(|()| true)
            .map_err(|_| connection)
    }

    pub(crate) async fn readable(&mut self) -> bool {
        pulsebeam_runtime::select! {
            true = self.events.readable() => true,
            true = self.installs.readable() => true,
            else => false,
        }
    }

    pub(crate) fn take_install(&mut self) -> Option<rtc_install::Offer> {
        self.installs.take()
    }

    pub(crate) fn activation_released(&mut self) -> bool {
        self.installs.activated()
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

pub(crate) fn channel(
    registrar: RunnableRegistrar,
    worker: usize,
    udp: Option<UdpWritePort<Handoff>>,
    clock: watch::Receiver<Snapshot>,
) -> (rtc_install::Port, Residence, Monitor) {
    let (port, installs) = rtc_install::rendezvous();
    let (starts, requests) = mailbox::bounded(LIFETIME_CAPACITY);
    let (drains, drain_requests) = mailbox::bounded(LIFETIME_CAPACITY);
    let (notices, events) = mailbox::bounded(EVENT_CAPACITY);
    (
        port,
        Residence {
            registrar,
            worker,
            udp,
            clock,
            installs,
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
