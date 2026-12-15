use std::{
    collections::VecDeque,
    io,
    num::NonZeroUsize,
    pin::Pin,
    task::{Context, Poll, ready},
};

use pulsebeam_queue::{Receiver, Sender};
use pulsebeam_runtime::{
    rt::{EndpointWake, ManagedIo, Service, ServiceLauncher},
    sync::oneshot,
    time::Instant,
};

use super::{
    events::{EventPort, PipelineSinkRef},
    participants::EndpointChange,
    worker::{ShardEvent, ShardEventMessage},
};
use crate::{
    id::ShardId,
    participant::{Connection, batcher::UdpWork, transport::Writes},
};

const CHANGES: usize = 64;

pub(super) struct Host {
    pub launcher: ServiceLauncher,
    pub events: Sender<ShardEventMessage>,
    pub udp: Sender<UdpWork>,
}

pub(super) struct Port {
    changes: Sender<EndpointChange>,
    stop: Option<oneshot::Sender<()>>,
    pub returned: oneshot::Receiver<Writes>,
}

impl Port {
    pub(super) fn offer(&mut self, change: EndpointChange) {
        // Losing a lifecycle change would leave a half-installed connection.
        // Stop only this lifetime, independently of both bounded input lanes.
        if self.changes.try_send(change).is_err()
            && let Some(stop) = self.stop.take()
        {
            let _ = stop.send(());
        }
    }
}

struct Driver {
    active: Option<(Box<Connection>, oneshot::Sender<Writes>)>,
    wakes: EndpointWake,
    changes: Receiver<EndpointChange>,
    stop: oneshot::Receiver<()>,
    reports: EventPort,
    events: VecDeque<ShardEvent>,
    udp: Sender<UdpWork>,
}

impl Host {
    pub(super) fn launch(
        &self,
        origin: ShardId,
        connection: Box<Connection>,
        wakes: EndpointWake,
    ) -> Option<Port> {
        let (changes, inbox) =
            pulsebeam_queue::bounded(const { NonZeroUsize::new(CHANGES).unwrap() });
        let (stop, stopped) = oneshot::channel();
        let (result, returned) = oneshot::channel();
        self.launcher
            .try_launch(Driver {
                active: Some((connection, result)),
                wakes,
                changes: inbox,
                stop: stopped,
                reports: EventPort::new(origin, self.events.clone()),
                events: VecDeque::new(),
                udp: self.udp.clone(),
            })
            .ok()?;
        Some(Port {
            changes,
            stop: Some(stop),
            returned,
        })
    }
}

pub(super) fn turn(
    owner: &mut Connection,
    now: Instant,
    events: &mut VecDeque<ShardEvent>,
    udp: &Sender<UdpWork>,
) -> Option<Instant> {
    let mut sink = PipelineSinkRef::new(events, owner);
    let turn = owner.turn(now, &mut sink);
    events.extend(turn.installs.map(ShardEvent::DirectRtpMatchSettled));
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
            && let Poll::Ready(reason) = Pin::new(&mut self.stop).poll(cx)
            && let Some((mut owner, result)) = self.active.take()
        {
            self.changes.close();
            while let Ok(change) = self.changes.try_recv() {
                if let EndpointChange::Fence(fence) = change {
                    fence.apply(owner.writes());
                }
            }
            let writes = std::mem::take(owner.writes());
            let closed = ShardEvent::ParticipantClosed {
                participant: owner.participant_id,
                connection_id: owner.connection_id,
            };
            drop(owner);
            let _ = result.send(writes);
            if reason.is_err() {
                return Poll::Ready(Ok(()));
            }
            self.events.clear();
            self.events.push_back(closed);
        }
        ready!(self.reports.poll_flush(cx, &mut self.events)).map_err(io::Error::other)?;
        let Some((owner, _)) = &mut self.active else {
            return Poll::Ready(Ok(()));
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
