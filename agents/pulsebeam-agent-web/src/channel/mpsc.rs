use core::future::Future;
use core::pin::Pin;
use core::task::{Context, Poll, Waker};
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;

pub struct Sender<T> {
    shared: Rc<RefCell<Shared<T>>>,
}

pub struct Receiver<T> {
    shared: Rc<RefCell<Shared<T>>>,
}

#[derive(Debug, PartialEq)]
pub enum SendError<T> {
    Closed(T),
}

#[derive(Debug, PartialEq)]
pub enum TrySendError<T> {
    Full(T),
    Closed(T),
}

struct Shared<T> {
    capacity: usize,
    queue: VecDeque<T>,
    sender_count: usize,
    closed: bool,
    waiting_senders: VecDeque<Waiter>,
    receiver_waker: Option<Waker>,
}

// A notification does not release the waiter's place. Only admission or
// cancellation transfers the next available slot to another sender.
type Waiter = Rc<Cell<Option<Waker>>>;

impl<T> Shared<T> {
    fn next_sender(&self) -> Option<Waker> {
        if self.queue.len() < self.capacity {
            self.waiting_senders.front()?.take()
        } else {
            None
        }
    }
}

pub struct Send<T> {
    shared: Rc<RefCell<Shared<T>>>,
    waiter: Option<Waiter>,
    value: Option<T>,
}

// Send never exposes a pinned reference to its queued value.
impl<T> Unpin for Send<T> {}

pub struct Recv<T> {
    shared: Rc<RefCell<Shared<T>>>,
}

pub fn channel<T>(capacity: usize) -> (Sender<T>, Receiver<T>) {
    debug_assert!(capacity > 0, "channel capacity must be positive");
    let shared = Rc::new(RefCell::new(Shared {
        capacity,
        queue: VecDeque::new(),
        sender_count: 1,
        closed: false,
        waiting_senders: VecDeque::new(),
        receiver_waker: None,
    }));
    (
        Sender {
            shared: Rc::clone(&shared),
        },
        Receiver { shared },
    )
}

impl<T> Sender<T> {
    pub fn try_send(&self, value: T) -> Result<(), TrySendError<T>> {
        let wake_receiver = {
            let mut shared = self.shared.borrow_mut();
            shared_invariants(&shared);
            if shared.closed {
                return Err(TrySendError::Closed(value));
            }
            if !shared.waiting_senders.is_empty() || shared.queue.len() >= shared.capacity {
                return Err(TrySendError::Full(value));
            }
            shared.queue.push_back(value);
            shared.receiver_waker.take()
        };
        if let Some(waker) = wake_receiver {
            waker.wake();
        }
        Ok(())
    }

    pub fn send(&self, value: T) -> Send<T> {
        Send {
            shared: Rc::clone(&self.shared),
            waiter: None,
            value: Some(value),
        }
    }

    pub fn is_closed(&self) -> bool {
        self.shared.borrow().closed
    }

    /// Close ingress immediately, returning work that will not be delivered.
    pub fn abort(&self) -> VecDeque<T> {
        let queue = std::mem::take(&mut self.shared.borrow_mut().queue);
        close(&self.shared);
        queue
    }

    #[cfg(test)]
    pub fn sender_count(&self) -> usize {
        self.shared.borrow().sender_count
    }
}

// A wake can synchronously poll or close the same local channel.
fn close<T>(shared: &RefCell<Shared<T>>) {
    let mut state = shared.borrow_mut();
    state.closed = true;
    let senders = std::mem::take(&mut state.waiting_senders);
    let receiver = state.receiver_waker.take();
    drop(state);

    for waiter in senders {
        if let Some(waker) = waiter.take() {
            waker.wake();
        }
    }
    if let Some(waker) = receiver {
        waker.wake();
    }
}

impl<T> Clone for Sender<T> {
    fn clone(&self) -> Self {
        {
            let mut shared = self.shared.borrow_mut();
            shared.sender_count = shared.sender_count.saturating_add(1);
            shared_invariants(&shared);
        }
        Self {
            shared: Rc::clone(&self.shared),
        }
    }
}

impl<T> Drop for Sender<T> {
    fn drop(&mut self) {
        let mut shared = self.shared.borrow_mut();
        debug_assert!(shared.sender_count > 0, "sender count underflow");
        shared.sender_count = shared.sender_count.saturating_sub(1);
        if shared.sender_count == 0 {
            drop(shared);
            close(&self.shared);
        }
    }
}

impl<T> Receiver<T> {
    pub fn try_recv(&self) -> Option<T> {
        match receive(&self.shared, None) {
            Poll::Ready(value) => value,
            Poll::Pending => None,
        }
    }

    pub fn recv(&self) -> Recv<T> {
        Recv {
            shared: Rc::clone(&self.shared),
        }
    }
}

impl<T> Drop for Receiver<T> {
    fn drop(&mut self) {
        close(&self.shared);
    }
}

impl<T> Future for Send<T> {
    type Output = Result<(), SendError<T>>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        let Some(value) = this.value.take() else {
            return Poll::Pending;
        };
        let mut shared = this.shared.borrow_mut();
        if shared.closed {
            return Poll::Ready(Err(SendError::Closed(value)));
        }
        let turn = match shared.waiting_senders.front() {
            None => true,
            Some(front) => this.waiter.as_ref().is_some_and(|w| Rc::ptr_eq(w, front)),
        };
        if !turn || shared.queue.len() >= shared.capacity {
            let waiter = this.waiter.get_or_insert_with(|| {
                let waiter = Rc::new(Cell::new(None));
                shared.waiting_senders.push_back(Rc::clone(&waiter));
                waiter
            });
            this.value = Some(value);
            let old = waiter.replace(Some(cx.waker().clone()));
            drop(shared);
            drop(old);
            return Poll::Pending;
        }

        let admitted = this.waiter.take();
        if admitted.is_some() {
            shared.waiting_senders.pop_front();
        }
        shared.queue.push_back(value);
        let receiver = shared.receiver_waker.take();
        let next = shared.next_sender();
        drop(shared);
        if let Some(waker) = receiver {
            waker.wake();
        }
        if let Some(waker) = next {
            waker.wake();
        }
        Poll::Ready(Ok(()))
    }
}

impl<T> Drop for Send<T> {
    fn drop(&mut self) {
        let Some(waiter) = self.waiter.take() else {
            return;
        };
        let mut shared = self.shared.borrow_mut();
        if let Some(index) = shared
            .waiting_senders
            .iter()
            .position(|w| Rc::ptr_eq(w, &waiter))
        {
            shared.waiting_senders.remove(index);
            if index == 0 {
                let next = shared.next_sender();
                drop(shared);
                if let Some(waker) = next {
                    waker.wake();
                }
            }
        }
    }
}

impl<T> Future for Recv<T> {
    type Output = Option<T>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        receive(&self.shared, Some(cx.waker()))
    }
}

fn receive<T>(shared: &RefCell<Shared<T>>, waker: Option<&Waker>) -> Poll<Option<T>> {
    let mut state = shared.borrow_mut();
    shared_invariants(&state);
    if let Some(value) = state.queue.pop_front() {
        let sender = state.next_sender();
        drop(state);
        if let Some(waker) = sender {
            waker.wake();
        }
        return Poll::Ready(Some(value));
    }
    if state.closed {
        return Poll::Ready(None);
    }
    if let Some(waker) = waker {
        let old = state.receiver_waker.replace(waker.clone());
        drop(state);
        drop(old);
    }
    Poll::Pending
}

fn shared_invariants<T>(shared: &Shared<T>) {
    debug_assert!(shared.capacity > 0);
    debug_assert!(shared.queue.len() <= shared.capacity);
    debug_assert!(shared.sender_count > 0 || shared.closed);
}

#[cfg(test)]
mod tests {
    use core::pin::Pin;
    use core::task::{Context, Poll, Waker};

    use super::{SendError, TrySendError, channel};

    fn poll<T: core::future::Future + Unpin>(future: &mut T) -> Poll<T::Output> {
        Pin::new(future).poll(&mut Context::from_waker(Waker::noop()))
    }

    #[test]
    fn fifo_order_and_backpressure_with_try_send() {
        let (sender, receiver) = channel(2);
        let mut receiver_values = [0u8; 2];
        assert!(sender.try_send(1u8).is_ok());
        assert!(sender.try_send(2u8).is_ok());
        assert!(matches!(sender.try_send(3), Err(TrySendError::Full(3))));

        receiver_values[0] = receiver.try_recv().expect("first");
        receiver_values[1] = receiver.try_recv().expect("second");
        assert_eq!(receiver_values, [1, 2]);
        assert_eq!(receiver.try_recv(), None);
    }

    #[test]
    fn async_send_waits_when_full_and_can_be_canceled() {
        let (sender, receiver) = channel(1);
        assert!(sender.try_send(1).is_ok());

        let mut pending = Box::new(sender.send(2));
        assert!(poll(pending.as_mut()).is_pending());
        drop(pending);

        assert!(matches!(sender.try_send(2), Err(TrySendError::Full(2))));
        assert_eq!(receiver.try_recv(), Some(1));
        assert!(sender.try_send(2).is_ok());
        assert_eq!(receiver.try_recv(), Some(2));
    }

    #[test]
    fn final_sender_close_preserves_order_then_drains_then_closes() {
        let (sender, receiver) = channel(2);
        let sender_a = sender.clone();
        let sender_b = sender.clone();

        assert!(sender_a.try_send(1).is_ok());
        assert!(sender_b.try_send(2).is_ok());

        drop(sender_a);
        drop(sender_b);
        drop(sender);

        assert_eq!(receiver.try_recv(), Some(1));
        assert_eq!(receiver.try_recv(), Some(2));
        assert_eq!(receiver.try_recv(), None);
    }

    #[allow(
        clippy::disallowed_types,
        reason = "Wake requires Arc even for a local callback"
    )]
    fn counting_waker() -> (Waker, impl Fn() -> usize) {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        use std::task::Wake;

        #[derive(Default)]
        struct WakeCount(AtomicUsize);
        impl Wake for WakeCount {
            fn wake(self: Arc<Self>) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }
        let count = Arc::new(WakeCount::default());
        (Waker::from(Arc::clone(&count)), move || {
            count.0.load(Ordering::Relaxed)
        })
    }

    #[test]
    fn abort_discards_the_queue_and_wakes_every_waiting_sender() {
        let (sender, receiver) = channel(1);
        let sibling = sender.clone();
        assert_eq!(sender.try_send(1), Ok(()));
        let mut first = sender.send(2);
        let mut second = sibling.send(3);
        let (first_waker, first_wakes) = counting_waker();
        let (second_waker, second_wakes) = counting_waker();
        assert!(
            core::future::Future::poll(
                Pin::new(&mut first),
                &mut Context::from_waker(&first_waker),
            )
            .is_pending()
        );
        assert!(
            core::future::Future::poll(
                Pin::new(&mut second),
                &mut Context::from_waker(&second_waker),
            )
            .is_pending()
        );

        assert_eq!(sender.abort(), [1]);
        assert_eq!(first_wakes(), 1);
        assert_eq!(second_wakes(), 1);
        assert_eq!(poll(&mut first), Poll::Ready(Err(SendError::Closed(2))));
        assert_eq!(poll(&mut second), Poll::Ready(Err(SendError::Closed(3))));
        assert_eq!(receiver.try_recv(), None);
        assert_eq!(poll(&mut receiver.recv()), Poll::Ready(None));
        assert_eq!(sibling.try_send(4), Err(TrySendError::Closed(4)));
    }

    #[test]
    fn receiver_drop_rejects_waiting_senders() {
        let (sender, receiver) = channel(1);
        assert!(sender.try_send(1).is_ok());

        let mut pending = Box::new(sender.send(2));
        assert!(poll(pending.as_mut()).is_pending());
        drop(receiver);

        match poll(pending.as_mut()) {
            Poll::Ready(Err(SendError::Closed(2))) => {}
            other => panic!("expected closed send result, got {other:?}"),
        }
    }

    #[test]
    #[allow(
        clippy::disallowed_types,
        reason = "Wake requires Arc even for a local callback"
    )]
    fn reentrant_wakeups_preserve_waiter_order() {
        use std::cell::Cell;
        use std::sync::Arc;
        use std::task::Wake;

        thread_local! {
            static PROBE: Cell<Option<super::Sender<u8>>> = const { Cell::new(None) };
        }
        struct Inspect;
        impl Wake for Inspect {
            fn wake(self: Arc<Self>) {
                assert!(!PROBE.take().expect("one wake").is_closed());
            }
        }

        let (sender, receiver) = channel(1);
        let waker = Waker::from(Arc::new(Inspect));
        let mut cx = Context::from_waker(&waker);
        let mut recv = receiver.recv();
        assert!(Pin::new(&mut recv).poll(&mut cx).is_pending());
        PROBE.set(Some(sender.clone()));
        assert_eq!(sender.try_send(1), Ok(()));
        assert!(PROBE.take().is_none());

        let mut first = sender.send(2);
        let mut second = sender.send(3);
        assert!(Pin::new(&mut first).poll(&mut cx).is_pending());
        assert!(poll(&mut second).is_pending());
        PROBE.set(Some(sender.clone()));
        assert_eq!(poll(&mut recv), Poll::Ready(Some(1)));
        assert_eq!(sender.try_send(4), Err(TrySendError::Full(4)));
        assert!(PROBE.take().is_none());

        assert_eq!(poll(&mut second), Poll::Pending);
        assert_eq!(poll(&mut first), Poll::Ready(Ok(())));
        assert_eq!(poll(&mut second), Poll::Pending);
        assert_eq!(receiver.try_recv(), Some(2));
        assert_eq!(poll(&mut first), Poll::Pending);
        assert_eq!(poll(&mut second), Poll::Ready(Ok(())));
        assert_eq!(receiver.try_recv(), Some(3));
    }

    #[test]
    fn sender_count_tracks_clones() {
        let (sender, _) = channel::<u8>(4);
        assert_eq!(sender.sender_count(), 1);
        let second = sender.clone();
        assert_eq!(sender.sender_count(), 2);
        let third = second.clone();
        assert_eq!(sender.sender_count(), 3);
        drop(second);
        assert_eq!(sender.sender_count(), 2);
        drop(third);
        assert_eq!(sender.sender_count(), 1);
    }

    #[test]
    fn canceling_the_notified_sender_wakes_the_next_waiter() {
        let (sender, receiver) = channel(1);
        sender.try_send(1).unwrap();
        let mut first = sender.send(2);
        let mut second = sender.send(3);
        assert!(poll(&mut first).is_pending());
        let (waker, wakes) = counting_waker();
        assert!(
            Pin::new(&mut second)
                .poll(&mut Context::from_waker(&waker))
                .is_pending()
        );

        assert_eq!(receiver.try_recv(), Some(1));
        assert_eq!(wakes(), 0);
        drop(first);
        assert_eq!(wakes(), 1);
        assert_eq!(poll(&mut second), Poll::Ready(Ok(())));
        assert_eq!(receiver.try_recv(), Some(3));
    }
}
