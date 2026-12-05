use std::{
    collections::HashMap,
    io,
    num::NonZeroUsize,
    sync::Arc,
    task::{Context, Poll, Waker},
};

use pulsebeam_queue::{Receiver, Sender, TryRecvError, TrySendError};

use crate::sync::Mutex;

use super::migration_ownership::{MoveStamp, in_frozen_frontier, matches_move};

/// Registration for producer lifetimes that may retain work outside a runnable.
/// Data queues keep their own capacity and receipts. This fence accounts only
/// for work whose admission must be settled before a change of residence.
#[derive(Clone)]
pub struct RunnablePorts(Arc<Mutex<Ports>>);

struct Ports {
    capacity: usize,
    next: u64,
    producers: HashMap<u64, Producer>,
    phase: Phase,
}

enum Phase {
    Open,
    Frozen {
        stamp: MoveStamp,
        wake: Option<Waker>,
    },
    Closed,
}

struct Producer {
    capacity: usize,
    accepted: u64,
    outstanding: usize,
    withdrawn: bool,
    frontier: Option<Frontier>,
}

struct Frontier {
    last_accepted: u64,
    unsettled: usize,
}

impl RunnablePorts {
    pub fn new(capacity: NonZeroUsize) -> Self {
        Self(Arc::new(Mutex::new(Ports {
            capacity: capacity.get(),
            next: 1,
            producers: HashMap::new(),
            phase: Phase::Open,
        })))
    }

    /// A resident-owned queue with an independently reserved capacity. During
    /// a freeze the same mailbox stages arrivals, but the receiver only drains
    /// the old frontier. The queue and staged suffix travel with the owner.
    pub fn mailbox<T>(
        &self,
        capacity: NonZeroUsize,
    ) -> io::Result<(ResidentSender<T>, ResidentReceiver<T>)> {
        let producer = self.register(capacity)?;
        let (send, recv) = pulsebeam_queue::bounded(capacity);
        let receiver = ResidentReceiver {
            producer_id: producer.id,
            ports: self.clone(),
            recv,
            last_read: 0,
        };
        Ok((ResidentSender { producer, send }, receiver))
    }

    /// Register before first admission. During a freeze no new producer can
    /// join the old residence's drain set.
    pub fn register(&self, capacity: NonZeroUsize) -> io::Result<PortProducer> {
        let mut ports = self.0.lock();
        ports.check_open()?;
        if ports.producers.len() == ports.capacity {
            return Err(blocked("runnable port registry is full"));
        }
        let id = ports.next;
        ports.next = id
            .checked_add(1)
            .ok_or_else(|| io::Error::other("port lifetimes exhausted"))?;
        ports.producers.insert(
            id,
            Producer {
                capacity: capacity.get(),
                accepted: 0,
                outstanding: 0,
                withdrawn: false,
                frontier: None,
            },
        );
        Ok(PortProducer {
            ports: self.clone(),
            id,
        })
    }

    pub(super) fn poll_freeze(&self, stamp: MoveStamp, cx: &Context<'_>) -> Poll<io::Result<()>> {
        let mut ports = self.0.lock();
        match &ports.phase {
            Phase::Open => {
                for producer in ports.producers.values_mut() {
                    producer.frontier = Some(Frontier {
                        last_accepted: producer.accepted,
                        unsettled: producer.outstanding,
                    });
                }
                ports.phase = Phase::Frozen { stamp, wake: None };
            }
            Phase::Frozen { stamp: current, .. } if matches_move(*current, stamp) => {}
            _ => {
                return Poll::Ready(Err(io::Error::other(
                    "port drain belongs to a different move",
                )));
            }
        }
        if ports.is_drained() {
            return Poll::Ready(Ok(()));
        }
        if let Phase::Frozen { wake, .. } = &mut ports.phase {
            if let Some(previous) = wake {
                previous.clone_from(cx.waker());
            } else {
                *wake = Some(cx.waker().clone());
            }
        }
        Poll::Pending
    }

    pub(super) fn resume(&self, stamp: MoveStamp) -> io::Result<()> {
        let mut ports = self.0.lock();
        if !matches!(&ports.phase, Phase::Frozen { stamp: current, .. } if matches_move(*current, stamp))
            || !ports.is_drained()
        {
            return Err(io::Error::other("move has no acknowledged port frontier"));
        }
        ports.reopen();
        Ok(())
    }

    pub(super) fn abort(&self, stamp: MoveStamp) -> io::Result<()> {
        let mut ports = self.0.lock();
        match &ports.phase {
            Phase::Open => return Ok(()),
            Phase::Frozen { stamp: current, .. } if matches_move(*current, stamp) => {}
            _ => return Err(io::Error::other("port abort belongs to a different move")),
        }
        ports.reopen();
        Ok(())
    }

    pub(super) fn close(&self) {
        let mut ports = self.0.lock();
        ports.phase = Phase::Closed;
        ports
            .producers
            .retain(|_, producer| producer.outstanding != 0);
    }
}

pub struct ResidentSender<T> {
    producer: PortProducer,
    send: Sender<ResidentEntry<T>>,
}

pub struct ResidentReceiver<T> {
    producer_id: u64,
    ports: RunnablePorts,
    recv: Receiver<ResidentEntry<T>>,
    last_read: u64,
}

pub struct ResidentEntry<T> {
    value: T,
    ticket: PortTicket,
}

impl<T> ResidentEntry<T> {
    pub fn into_parts(self) -> (T, PortTicket) {
        (self.value, self.ticket)
    }
}

impl<T> ResidentSender<T> {
    pub fn try_send(&self, value: T) -> Result<(), TrySendError<T>> {
        let mut ports = self.producer.ports.0.lock();
        let id = self.producer.id;
        if matches!(ports.phase, Phase::Closed) {
            return Err(TrySendError::Closed(value));
        }
        let Some(producer) = ports.producers.get_mut(&id) else {
            return Err(TrySendError::Closed(value));
        };
        if producer.outstanding >= producer.capacity {
            return Err(TrySendError::Full(value));
        }
        let Some(sequence) = producer.accepted.checked_add(1) else {
            return Err(TrySendError::Closed(value));
        };
        let Some(outstanding) = producer.outstanding.checked_add(1) else {
            return Err(TrySendError::Full(value));
        };
        let ticket = PortTicket {
            ports: self.producer.ports.clone(),
            id,
            sequence,
        };
        match self.send.try_send(ResidentEntry { value, ticket }) {
            Ok(()) => {
                producer.accepted = sequence;
                producer.outstanding = outstanding;
                Ok(())
            }
            Err(TrySendError::Full(entry)) => Err(TrySendError::Full(entry.unaccepted())),
            Err(TrySendError::Closed(entry)) => Err(TrySendError::Closed(entry.unaccepted())),
        }
    }

    pub fn close(&self) {
        self.send.close();
    }
}

impl<T> ResidentEntry<T> {
    fn unaccepted(mut self) -> T {
        // A rejected queue reservation never joins the producer sequence.
        self.ticket.sequence = 0;
        self.value
    }
}

impl<T> ResidentReceiver<T> {
    fn can_read(&self) -> bool {
        let ports = self.ports.0.lock();
        !matches!(ports.phase, Phase::Frozen { .. })
            || ports
                .producers
                .get(&self.producer_id)
                .and_then(|producer| producer.frontier.as_ref())
                .is_some_and(|frontier| self.last_read < frontier.last_accepted)
    }

    pub fn try_recv(&mut self) -> Result<ResidentEntry<T>, TryRecvError> {
        if !self.can_read() {
            return Err(TryRecvError::Empty);
        }
        let entry = self.recv.try_recv()?;
        self.last_read = entry.ticket.sequence();
        Ok(entry)
    }

    pub async fn readable(&mut self) -> bool {
        if !self.can_read() {
            // The runtime will poll the restored owner after thaw or commit.
            return std::future::pending().await;
        }
        self.recv.readable().await
    }
}

impl Ports {
    fn reopen(&mut self) {
        for producer in self.producers.values_mut() {
            producer.frontier = None;
        }
        self.phase = Phase::Open;
    }

    fn is_drained(&self) -> bool {
        self.producers.values().all(|producer| {
            producer
                .frontier
                .as_ref()
                .is_some_and(|frontier| frontier.unsettled == 0)
        })
    }

    fn check_open(&self) -> io::Result<()> {
        match self.phase {
            Phase::Open => Ok(()),
            Phase::Frozen { .. } => Err(blocked("runnable ports are draining")),
            Phase::Closed => Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "runnable ports closed",
            )),
        }
    }
}

fn blocked(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::WouldBlock, message)
}

/// A non-clone producer lifetime. Reserve data capacity first, then admit and
/// transfer the ticket with that reservation. If transfer fails, settle the
/// ticket when the work is returned or discarded, not when it is queued.
pub struct PortProducer {
    ports: RunnablePorts,
    id: u64,
}

impl PortProducer {
    pub fn admit(&mut self) -> io::Result<PortTicket> {
        let mut ports = self.ports.0.lock();
        ports.check_open()?;
        let Some(producer) = ports.producers.get_mut(&self.id) else {
            crate::fatal!("registered port producer missing");
        };
        if producer.outstanding == producer.capacity {
            return Err(blocked("runnable producer has no ticket capacity"));
        }
        let sequence = producer
            .accepted
            .checked_add(1)
            .ok_or_else(|| io::Error::other("port sequence exhausted"))?;
        let outstanding = producer
            .outstanding
            .checked_add(1)
            .ok_or_else(|| blocked("runnable producer has no ticket capacity"))?;
        producer.accepted = sequence;
        producer.outstanding = outstanding;
        Ok(PortTicket {
            ports: self.ports.clone(),
            id: self.id,
            sequence,
        })
    }
}

impl Drop for PortProducer {
    fn drop(&mut self) {
        let mut ports = self.ports.0.lock();
        if let Some(producer) = ports.producers.get_mut(&self.id) {
            producer.withdrawn = true;
            if producer.outstanding == 0 {
                ports.producers.remove(&self.id);
            }
        }
    }
}

/// Affine drain ticket, not an application or kernel receipt. Its holder
/// drops it after disposition of the admitted work, including cancellation.
#[must_use]
pub struct PortTicket {
    ports: RunnablePorts,
    id: u64,
    sequence: u64,
}

impl PortTicket {
    pub fn sequence(&self) -> u64 {
        self.sequence
    }
}

impl Drop for PortTicket {
    fn drop(&mut self) {
        if self.sequence == 0 {
            return;
        }
        let wake = {
            let mut ports = self.ports.0.lock();
            let closed = matches!(ports.phase, Phase::Closed);
            let Some(producer) = ports.producers.get_mut(&self.id) else {
                crate::fatal!("admitted port ticket has no producer");
            };
            let Some(outstanding) = producer.outstanding.checked_sub(1) else {
                crate::fatal!("port ticket settled without outstanding work");
            };
            producer.outstanding = outstanding;
            let drained = producer.frontier.as_mut().is_some_and(|frontier| {
                if !in_frozen_frontier(self.sequence, frontier.last_accepted) {
                    return false;
                }
                let Some(unsettled) = frontier.unsettled.checked_sub(1) else {
                    crate::fatal!("frozen port ticket settled without outstanding work");
                };
                frontier.unsettled = unsettled;
                unsettled == 0
            });
            if producer.outstanding == 0 && (producer.withdrawn || closed) {
                ports.producers.remove(&self.id);
            }
            match &mut ports.phase {
                Phase::Frozen { wake, .. } if drained => wake.take(),
                _ => None,
            }
        };
        if let Some(wake) = wake {
            wake.wake();
        }
    }
}

#[cfg(test)]
#[test]
#[allow(clippy::unwrap_used)]
fn mailbox_carries_staged_suffix_across_abort_and_same_generation_retry() {
    let ports = RunnablePorts::new(NonZeroUsize::new(2).unwrap());
    let (send, mut recv) = ports.mailbox(NonZeroUsize::new(2).unwrap()).unwrap();
    let mut writer = ports.register(NonZeroUsize::MIN).unwrap();
    let write = writer.admit().unwrap();
    let first = MoveStamp {
        id: 1,
        source: 0,
        destination: 1,
        previous: 0,
        generation: 1,
        attempt: 1,
    };
    let cx = Context::from_waker(Waker::noop());
    send.try_send(10).unwrap();
    assert!(ports.poll_freeze(first, &cx).is_pending());
    send.try_send(20).unwrap();
    assert!(matches!(send.try_send(30), Err(TrySendError::Full(30))));
    let (value, ticket) = recv.try_recv().unwrap().into_parts();
    assert_eq!((value, ticket.sequence()), (10, 1));
    assert!(matches!(recv.try_recv(), Err(TryRecvError::Empty)));
    drop(ticket);
    ports.abort(first).unwrap();

    let retry = MoveStamp {
        attempt: 2,
        ..first
    };
    assert!(ports.poll_freeze(retry, &cx).is_pending());
    send.try_send(30).unwrap();
    let (value, ticket) = recv.try_recv().unwrap().into_parts();
    assert_eq!((value, ticket.sequence()), (20, 2));
    drop(ticket);
    assert!(ports.resume(first).is_err());
    assert!(ports.poll_freeze(retry, &cx).is_pending());
    drop(write);
    assert!(matches!(ports.poll_freeze(retry, &cx), Poll::Ready(Ok(()))));
    assert!(matches!(recv.try_recv(), Err(TryRecvError::Empty)));
    ports.resume(retry).unwrap();
    let (value, ticket) = recv.try_recv().unwrap().into_parts();
    assert_eq!((value, ticket.sequence()), (30, 3));
}
