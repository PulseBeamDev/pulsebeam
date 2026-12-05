use std::{
    cell::RefCell,
    collections::{HashMap, VecDeque},
    future::{Future, poll_fn},
    io,
    num::{NonZeroU64, NonZeroUsize},
    pin::pin,
    rc::{Rc, Weak},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    task::{Poll, Waker},
};

use pulsebeam_queue::{Receiver, Sender, TrySendError};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::sync::RwLock;

use super::{WorkerSlot, WorkerStartup, current_worker};

/// The identity of a receive lifetime, independent of its current residence.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Recipient(NonZeroU64);

impl Recipient {
    fn allocate() -> io::Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let id = NEXT
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .map_err(|_| io::Error::other("ingress recipient identities exhausted"))?;
        NonZeroU64::new(id)
            .map(Self)
            .ok_or_else(|| io::Error::other("invalid ingress identity"))
    }
}

/// A send capability shared by immutable wire aliases for one recipient.
/// Neither the recipient ID alone nor an old projection can deliver input.
pub struct IngressAddress<T>(Arc<Address<T>>);

impl<T> Clone for IngressAddress<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<T> PartialEq for IngressAddress<T> {
    fn eq(&self, other: &Self) -> bool {
        self.0.key == other.0.key
    }
}

impl<T> Eq for IngressAddress<T> {}

struct Address<T> {
    key: Recipient,
    credits: Arc<Semaphore>,
    projection: RwLock<Projection<T>>,
}

enum Projection<T> {
    Prepared,
    Installed(Residence<T>),
    Retired,
}

struct Residence<T> {
    worker: Option<usize>,
    group: Recipient,
    remote: Sender<Envelope<T>>,
}

#[derive(Debug)]
pub enum OfferError<T> {
    Full(T),
    Closed(T),
}

#[derive(Debug, PartialEq, Eq)]
pub enum IngressRead<T> {
    Ready(Recipient, T),
    Revoked,
    Empty,
}

struct Envelope<T> {
    input: T,
    origin: Origin<T>,
}

impl<T: Send + 'static> Envelope<T> {
    fn read(self, group: Recipient) -> IngressRead<T> {
        match self.origin {
            Origin::Input { address, _credit } => {
                let state = address.0.projection.read();
                match &*state {
                    Projection::Installed(active) if active.group == group => {
                        IngressRead::Ready(address.key(), self.input)
                    }
                    _ => IngressRead::Revoked,
                }
            }
            Origin::Terminal {
                recipient,
                group: active,
            } if active == group => IngressRead::Ready(recipient, self.input),
            Origin::Terminal { .. } => IngressRead::Revoked,
        }
    }
}

enum Origin<T> {
    Input {
        address: IngressAddress<T>,
        _credit: OwnedSemaphorePermit,
    },
    Terminal {
        recipient: Recipient,
        group: Recipient,
    },
}

/// A single terminal notice for an accepted external producer. It can settle
/// that producer's work after its data capability has been withdrawn.
pub struct IngressTerminal<T> {
    recipient: Recipient,
    group: Recipient,
    remote: Sender<Envelope<T>>,
}

impl<T> IngressTerminal<T> {
    /// Report progress for work accepted by this producer, without waiting.
    pub fn try_progress(&self, input: T) -> Result<(), OfferError<T>> {
        self.remote
            .try_send(Envelope {
                input,
                origin: Origin::Terminal {
                    recipient: self.recipient,
                    group: self.group,
                },
            })
            .map_err(|error| match error {
                TrySendError::Full(entry) => OfferError::Full(entry.input),
                TrySendError::Closed(entry) => OfferError::Closed(entry.input),
            })
    }

    pub async fn send(self, input: T) -> bool {
        self.remote
            .send(Envelope {
                input,
                origin: Origin::Terminal {
                    recipient: self.recipient,
                    group: self.group,
                },
            })
            .await
            .is_ok()
    }
}

impl<T> std::fmt::Debug for IngressAddress<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("IngressAddress").field(&self.0.key).finish()
    }
}

impl<T: Send + 'static> IngressAddress<T> {
    pub fn prepare(capacity: NonZeroUsize) -> io::Result<Self> {
        Ok(Self(Arc::new(Address {
            key: Recipient::allocate()?,
            credits: Arc::new(Semaphore::new(capacity.get())),
            projection: RwLock::new(Projection::Prepared),
        })))
    }

    pub fn key(&self) -> Recipient {
        self.0.key
    }

    pub fn is_installed(&self) -> bool {
        matches!(*self.0.projection.read(), Projection::Installed(_))
    }

    pub fn is_retired(&self) -> bool {
        matches!(*self.0.projection.read(), Projection::Retired)
    }

    pub fn withdraw(&self) {
        *self.0.projection.write() = Projection::Retired;
    }

    /// Attach a mailbox that travels with a runnable. These are unprocessed
    /// socket inputs, not admitted application work or physical TX tickets.
    pub fn install_inbox(&self) -> io::Result<IngressInbox<T>> {
        let mut projection = self.0.projection.write();
        if !matches!(&*projection, Projection::Prepared) {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "ingress recipient already used",
            ));
        }
        let capacity = NonZeroUsize::new(self.0.credits.available_permits())
            .ok_or_else(|| io::Error::other("missing prepared ingress credit"))?;
        let (remote, inbox) = pulsebeam_queue::bounded(capacity);
        *projection = Projection::Installed(Residence {
            worker: None,
            group: self.key(),
            remote,
        });
        Ok(IngressInbox {
            address: self.clone(),
            inbox,
        })
    }

    pub fn terminal(&self) -> Option<IngressTerminal<T>> {
        let state = self.0.projection.read();
        let Projection::Installed(target) = &*state else {
            return None;
        };
        Some(IngressTerminal {
            recipient: self.key(),
            group: target.group,
            remote: target.remote.clone(),
        })
    }

    pub fn offer(&self, input: T) -> Result<(), OfferError<T>> {
        let state = self.0.projection.read();
        let Projection::Installed(target) = &*state else {
            return Err(OfferError::Closed(input));
        };
        let Ok(credit) = self.0.credits.clone().try_acquire_owned() else {
            return Err(OfferError::Full(input));
        };
        let envelope = Envelope {
            input,
            origin: Origin::Input {
                address: self.clone(),
                _credit: credit,
            },
        };
        if target
            .worker
            .is_some_and(|worker| current_worker() == Some(worker))
        {
            let local = WorkerSlot::<LocalGroups<T>>::INGRESS
                .with(|groups| groups.get(&target.group).and_then(Weak::upgrade));
            let Ok(Some(local)) = local else {
                return Err(OfferError::Closed(envelope.input));
            };
            let mut stage = local.borrow_mut();
            if stage.queue.len() == stage.capacity {
                return Err(OfferError::Full(envelope.input));
            }
            stage.queue.push_back(envelope);
            let waiter = stage.waiter.take();
            drop(stage);
            drop(state);
            if let Some(waiter) = waiter {
                waiter.wake();
            }
            Ok(())
        } else {
            target
                .remote
                .try_send(envelope)
                .map_err(|error| match error {
                    TrySendError::Full(envelope) => OfferError::Full(envelope.input),
                    TrySendError::Closed(envelope) => OfferError::Closed(envelope.input),
                })
        }
    }
}

pub struct IngressInbox<T: Send + 'static> {
    address: IngressAddress<T>,
    inbox: Receiver<Envelope<T>>,
}

impl<T: Send + 'static> IngressInbox<T> {
    pub async fn readable(&mut self) -> bool {
        self.inbox.readable().await
    }

    /// Consume one envelope, applying the same projection fence as `recv`.
    pub fn try_take(&mut self) -> IngressRead<T> {
        self.inbox
            .try_recv()
            .map_or(IngressRead::Empty, |entry| entry.read(self.address.key()))
    }

    pub async fn recv(&mut self) -> Option<IngressRead<T>> {
        self.inbox
            .recv()
            .await
            .map(|entry| entry.read(self.address.key()))
    }
}

impl<T: Send + 'static> Drop for IngressInbox<T> {
    fn drop(&mut self) {
        self.address.withdraw();
    }
}

type LocalGroups<T> = HashMap<Recipient, Weak<RefCell<LocalStage<T>>>>;
struct LocalStage<T> {
    capacity: usize,
    queue: VecDeque<Envelope<T>>,
    waiter: Option<Waker>,
}

/// One pinned receive scope can drain inputs for multiple exact recipients.
/// The local lane stages owned values directly in worker-local storage; a
/// different worker uses the scope's bounded crossing.
pub struct IngressScope<T> {
    worker: usize,
    group: Recipient,
    local: Rc<RefCell<LocalStage<T>>>,
    tx: Sender<Envelope<T>>,
    remote: Receiver<Envelope<T>>,
    prefer_remote: bool,
}

impl<T: Send + 'static> IngressScope<T> {
    pub fn attach(startup: &mut WorkerStartup<'_>, capacity: NonZeroUsize) -> io::Result<Self> {
        let worker = current_worker().ok_or_else(|| io::Error::other("missing ingress worker"))?;
        let group = Recipient::allocate()?;
        let (tx, remote) = pulsebeam_queue::bounded(capacity);
        let local = Rc::new(RefCell::new(LocalStage {
            capacity: capacity.get(),
            queue: VecDeque::new(),
            waiter: None,
        }));
        let key = WorkerSlot::<LocalGroups<T>>::INGRESS;
        let reference = Rc::downgrade(&local);
        match key.with(|groups| {
            groups.retain(|_, group| group.strong_count() != 0);
            groups.insert(group, reference.clone());
        }) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                startup.register(
                    key,
                    Rc::new(RefCell::new(HashMap::from([(group, reference)]))),
                )?;
            }
            Err(error) => return Err(error),
        }
        Ok(Self {
            worker,
            group,
            local,
            tx,
            remote,
            prefer_remote: false,
        })
    }

    /// Install the recipient before publishing any transport aliases for it.
    pub fn install(&self, address: &IngressAddress<T>) -> io::Result<()> {
        let mut state = address.0.projection.write();
        if !matches!(&*state, Projection::Prepared) {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "ingress recipient already used",
            ));
        }
        *state = Projection::Installed(Residence {
            worker: Some(self.worker),
            group: self.group,
            remote: self.tx.clone(),
        });
        Ok(())
    }

    pub async fn readable(&mut self) -> bool {
        poll_fn(|cx| {
            let mut stage = self.local.borrow_mut();
            if !stage.queue.is_empty() {
                return Poll::Ready(true);
            }
            // Managed services may poll and drop the readiness future each tick.
            // The receive scope, not that temporary future, owns the wakeup.
            if !stage
                .waiter
                .as_ref()
                .is_some_and(|w| w.will_wake(cx.waker()))
            {
                stage.waiter = Some(cx.waker().clone());
            }
            drop(stage);
            pin!(self.remote.readable()).poll(cx)
        })
        .await
    }

    /// Consume at most one queued entry. A revoked entry spends its regular
    /// dispatch budget but does not reach the recipient.
    pub fn try_take(&mut self) -> IngressRead<T> {
        let local = &self.local;
        let pop = || local.borrow_mut().queue.pop_front();
        let entry = if self.prefer_remote {
            self.remote.try_recv().ok().or_else(pop)
        } else {
            pop().or_else(|| self.remote.try_recv().ok())
        };
        let Some(entry) = entry else {
            return IngressRead::Empty;
        };
        self.prefer_remote = !self.prefer_remote;
        entry.read(self.group)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rt::worker_local::WorkerLocal;
    use std::{
        sync::atomic::AtomicBool,
        task::{Context, Wake},
    };

    #[test]
    fn fused_input_wakes_even_after_readiness_future_is_dropped() {
        #[derive(Default)]
        struct Observed(AtomicBool);
        impl Wake for Observed {
            fn wake(self: Arc<Self>) {
                self.0.store(true, Ordering::Relaxed);
            }
        }
        let worker = WorkerLocal::new(0);
        let mut scope = worker
            .startup(|startup| IngressScope::attach(startup, NonZeroUsize::MIN))
            .unwrap();
        let address = IngressAddress::prepare(NonZeroUsize::MIN).unwrap();
        scope.install(&address).unwrap();
        let observed = Arc::new(Observed::default());
        let waker = Waker::from(observed.clone());
        {
            let mut readable = pin!(scope.readable());
            assert!(
                readable
                    .as_mut()
                    .poll(&mut Context::from_waker(&waker))
                    .is_pending()
            );
        }
        worker.with(|| address.offer(1)).unwrap();
        assert!(observed.0.load(Ordering::Relaxed));
        assert_eq!(scope.try_take(), IngressRead::Ready(address.key(), 1));
    }

    #[test]
    fn inbox_keeps_the_address_and_queued_inputs_across_workers() {
        let first = WorkerLocal::new(0);
        let next = WorkerLocal::new(1);
        let address = IngressAddress::prepare(NonZeroUsize::MIN).unwrap();
        let mut inbox = first.with(|| address.install_inbox()).unwrap();
        let readable = |inbox: &mut IngressInbox<_>| {
            pin!(inbox.readable()).poll(&mut Context::from_waker(Waker::noop()))
        };
        assert_eq!(first.with(|| readable(&mut inbox)), Poll::Pending);

        first.with(|| address.offer(1)).unwrap();
        assert!(matches!(
            next.with(|| address.offer(2)),
            Err(OfferError::Full(2))
        ));
        assert_eq!(next.with(|| readable(&mut inbox)), Poll::Ready(true));
        assert_eq!(
            next.with(|| inbox.try_take()),
            IngressRead::Ready(address.key(), 1)
        );
        assert!(next.with(|| address.install_inbox()).is_err());
        let terminal = address.terminal().unwrap();
        next.with(|| address.offer(3)).unwrap();
        address.withdraw();
        assert_eq!(next.with(|| inbox.try_take()), IngressRead::Revoked);
        terminal.try_progress(5).unwrap();
        assert_eq!(
            next.with(|| inbox.try_take()),
            IngressRead::Ready(address.key(), 5)
        );
        assert!(matches!(
            first.with(|| address.offer(4)),
            Err(OfferError::Closed(4))
        ));
    }

    #[test]
    fn local_fusion_and_remote_delivery_share_the_recipient_bound() {
        let receiver = WorkerLocal::new(0);
        let sender = WorkerLocal::new(1);
        let mut scope = receiver
            .startup(|startup| IngressScope::attach(startup, NonZeroUsize::new(2).unwrap()))
            .unwrap();
        let retired = IngressAddress::prepare(NonZeroUsize::MIN).unwrap();
        let live = IngressAddress::prepare(NonZeroUsize::MIN).unwrap();
        assert!(matches!(retired.offer(0), Err(OfferError::Closed(0))));
        scope.install(&retired).unwrap();
        scope.install(&live).unwrap();
        receiver.with(|| retired.offer(1)).unwrap();
        assert!(scope.remote.try_recv().is_err());
        assert!(matches!(
            sender.with(|| retired.offer(2)),
            Err(OfferError::Full(2))
        ));
        sender.with(|| live.offer(3)).unwrap();
        assert!(matches!(
            receiver.with(|| live.offer(4)),
            Err(OfferError::Full(4))
        ));

        let terminal = retired.terminal().unwrap();
        retired.withdraw();
        assert!(retired.terminal().is_none());
        terminal.try_progress(8).unwrap();
        assert_eq!(scope.try_take(), IngressRead::Revoked);
        assert_eq!(scope.try_take(), IngressRead::Ready(live.key(), 3));
        assert_eq!(scope.try_take(), IngressRead::Ready(retired.key(), 8));
        assert!(scope.install(&retired).is_err());
        assert!(matches!(
            receiver.with(|| retired.offer(5)),
            Err(OfferError::Closed(5))
        ));
        receiver.with(|| live.offer(6)).unwrap();
        assert_eq!(scope.try_take(), IngressRead::Ready(live.key(), 6));
        assert_eq!(scope.try_take(), IngressRead::Empty);

        drop(scope);
        assert!(matches!(
            sender.with(|| live.offer(7)),
            Err(OfferError::Closed(7))
        ));
        assert!(matches!(
            receiver.with(|| live.offer(8)),
            Err(OfferError::Closed(8))
        ));
    }
}
