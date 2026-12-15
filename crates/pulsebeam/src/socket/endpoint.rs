use std::{
    collections::VecDeque,
    io,
    num::NonZeroUsize,
    task::{Context, Poll, ready},
};

use pulsebeam_queue::{Receiver, Sender};
use pulsebeam_runtime::{
    rt::{EndpointWake, ManagedIo, Service, ServiceLauncher},
    sync::oneshot,
    time::Instant,
};

use super::{
    events::{EndpointEvent, EndpointReport, EventPort, PipelineSinkRef},
    participants::{Drain, EndpointChange},
};
use crate::participant::{Connection, batcher::UdpWork};

const CHANGES: usize = 64;

pub(crate) struct Host {
    pub launcher: ServiceLauncher,
    pub events: Sender<EndpointReport>,
    pub fabric: crate::fabric::Control,
    pub clock: crate::clock::reference::ClockFeed,
}

#[derive(Clone)]
pub(crate) struct Control {
    changes: Sender<EndpointChange>,
    stop: Sender<()>,
}

pub(crate) struct Inbox {
    control: Control,
    changes: Receiver<EndpointChange>,
    stop: Receiver<()>,
}

impl std::fmt::Debug for Inbox {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Inbox").finish_non_exhaustive()
    }
}

impl Control {
    pub(crate) fn pair() -> (Self, Inbox) {
        let (changes, rx) = pulsebeam_queue::bounded(const { NonZeroUsize::new(CHANGES).unwrap() });
        let (stop, stopped) = pulsebeam_queue::bounded(NonZeroUsize::MIN);
        let control = Self { changes, stop };
        (
            control.clone(),
            Inbox {
                control,
                changes: rx,
                stop: stopped,
            },
        )
    }
    pub(crate) fn offer(&self, change: EndpointChange) {
        // Losing a lifecycle change would leave a half-installed connection.
        // Stop this lifetime independently of both bounded input lanes.
        if self.changes.try_send(change).is_err() {
            let _ = self.stop.try_send(());
        }
    }
}

#[cfg(test)]
impl Inbox {
    pub(crate) fn changes(&mut self) -> impl Iterator<Item = EndpointChange> + '_ {
        std::iter::from_fn(|| self.changes.try_recv().ok())
    }
    pub(crate) fn effects(
        &mut self,
    ) -> impl Iterator<
        Item = (
            crate::participant::ParticipantEffect,
            crate::keys::PublicationLifetime,
        ),
    > + '_ {
        self.changes().filter_map(|change| match change {
            EndpointChange::Effect(effect, lifetime) => Some((effect, lifetime)),
            _ => None,
        })
    }
}

pub(super) struct Port {
    pub(super) control: Control,
    drained: oneshot::Receiver<()>,
}
impl Port {
    pub(super) fn retire(self) -> oneshot::Receiver<()> {
        self.control.stop.close();
        self.drained
    }
}

struct Driver {
    active: Option<(Box<Connection>, oneshot::Sender<()>)>,
    retiring: Option<Box<Drain>>,
    wakes: EndpointWake,
    changes: Receiver<EndpointChange>,
    stop: Receiver<()>,
    reports: EventPort,
    events: VecDeque<EndpointEvent>,
    udp: Sender<UdpWork>,
}

impl Host {
    pub(super) fn launch(
        &self,
        mut connection: Box<Connection>,
        wakes: EndpointWake,
        inbox: Inbox,
        udp: &Sender<UdpWork>,
    ) -> Option<Port> {
        connection.fabric = Some(self.fabric.clone());
        connection.media_clock = Some(crate::clock::reference::MediaClock::new(self.clock.clone()));
        let Inbox {
            control,
            changes,
            stop,
        } = inbox;
        let (result, drained) = oneshot::channel();
        let origin = connection.connection_id;
        #[cfg(feature = "sim")]
        let reservation = if crate::sim_metrics::take_worker_pressure() {
            self.launcher.reserve_idle_slots()
        } else {
            None
        };
        let launched = self.launcher.try_launch(Driver {
            active: Some((connection, result)),
            retiring: None,
            wakes,
            changes,
            stop,
            reports: EventPort::new(origin, self.events.clone()),
            events: VecDeque::new(),
            udp: udp.clone(),
        });
        #[cfg(feature = "sim")]
        if reservation.is_some()
            && launched
                .as_ref()
                .is_err_and(|err| err.kind() == std::io::ErrorKind::WouldBlock)
        {
            crate::sim_metrics::record_routing_counter("endpoint_worker_full");
        }
        launched.ok()?;
        Some(Port { control, drained })
    }
}

pub(super) fn turn(
    owner: &mut Connection,
    now: Instant,
    events: &mut VecDeque<EndpointEvent>,
    udp: &Sender<UdpWork>,
) -> Option<Instant> {
    let mut sink = PipelineSinkRef::new(events, owner);
    let turn = owner.turn(now, &mut sink);
    turn.udp.offer(udp);
    turn.deadline
}

impl Service for Driver {
    const KIND: pulsebeam_runtime::rt::ServiceKind = pulsebeam_runtime::rt::ServiceKind::Endpoint;

    fn placed(&mut self, id: usize, worker: usize) {
        if let Some((owner, _)) = &mut self.active
            && let Some(fabric) = &mut owner.fabric
        {
            fabric.placed(id, worker);
        }
    }

    fn poll_service(&mut self, io: &mut ManagedIo, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.active.is_some()
            && let Poll::Ready(reason) = std::pin::pin!(self.stop.recv()).poll(cx)
            && let Some((mut owner, result)) = self.active.take()
        {
            self.changes.close();
            while let Ok(change) = self.changes.try_recv() {
                if let EndpointChange::Fence(fence) = change {
                    fence.apply(owner.writes());
                }
            }
            let writes = std::mem::take(owner.writes());
            let closed = EndpointEvent::ParticipantClosed {
                participant: owner.participant_id,
            };
            drop(owner);
            let mut drain = writes.retire();
            drain.fence(result);
            self.retiring = Some(Box::new(drain));
            self.events.clear();
            if reason.is_some() {
                self.events.push_back(closed);
            } else {
                self.reports.cancel_pending();
            }
        }
        if let Some(mut drain) = self.retiring.take() {
            if drain.poll(cx, |_, _| {}) {
                drain.finish();
            } else {
                self.retiring = Some(drain);
            }
        }
        ready!(self.reports.poll_flush(cx, &mut self.events))?;
        let Some((owner, _)) = &mut self.active else {
            return if self.retiring.is_some() {
                Poll::Pending
            } else {
                Poll::Ready(Ok(()))
            };
        };
        for _ in 0..CHANGES {
            let Ok(change) = self.changes.try_recv() else {
                break;
            };
            change.apply(owner, &mut self.events);
        }
        self.wakes.take();
        let deadline = turn(owner, Instant::now(), &mut self.events, &self.udp);
        if !self.events.is_empty()
            || std::pin::pin!(self.changes.readable()).poll(cx).is_ready()
            || self.wakes.poll(cx).is_ready()
            || io.poll_deadline(cx, deadline).is_ready()
        {
            io.yield_after_tick(cx);
        }
        Poll::Pending
    }
}
