use std::{
    collections::HashMap,
    io,
    num::NonZeroUsize,
    sync::Arc,
    task::{Context, Poll, Waker},
};

use crate::sync::Mutex;

use super::migration_ownership::{MoveStamp, matches_move};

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
    ack: Option<u64>,
}

impl RunnablePorts {
    pub(super) fn new(capacity: NonZeroUsize) -> Self {
        Self(Arc::new(Mutex::new(Ports {
            capacity: capacity.get(),
            next: 1,
            producers: HashMap::new(),
            phase: Phase::Open,
        })))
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
                        ack: (producer.outstanding == 0).then_some(producer.accepted),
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
        for producer in ports.producers.values_mut() {
            producer.frontier = None;
        }
        ports.phase = Phase::Open;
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

impl Ports {
    fn is_drained(&self) -> bool {
        self.producers.values().all(|producer| {
            producer
                .frontier
                .as_ref()
                .is_some_and(|frontier| frontier.ack == Some(frontier.last_accepted))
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
        producer.accepted = sequence;
        producer.outstanding += 1;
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
        let wake = {
            let mut ports = self.ports.0.lock();
            let closed = matches!(ports.phase, Phase::Closed);
            let Some(producer) = ports.producers.get_mut(&self.id) else {
                crate::fatal!("admitted port ticket has no producer");
            };
            producer.outstanding -= 1;
            if producer.outstanding != 0 {
                return;
            }
            // The closed admission set and affine tickets prove every sequence
            // through this frontier has settled, even with out-of-order receipts.
            if let Some(frontier) = &mut producer.frontier {
                frontier.ack = Some(frontier.last_accepted);
            }
            if producer.withdrawn || closed {
                ports.producers.remove(&self.id);
            }
            match &mut ports.phase {
                Phase::Frozen { wake, .. } => wake.take(),
                _ => None,
            }
        };
        if let Some(wake) = wake {
            wake.wake();
        }
    }
}
