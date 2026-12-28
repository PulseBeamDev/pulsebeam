use std::num::NonZeroUsize;
use std::sync::atomic::Ordering::Relaxed;

use pulsebeam_queue::{Receiver, Sender, bounded};

#[allow(
    clippy::disallowed_types,
    reason = "per-endpoint credits include the receiver's partially consumed datagram batch"
)]
use std::sync::{Arc, atomic::AtomicUsize};

#[derive(Debug, PartialEq)]
pub enum EndpointInput<U, T> {
    Udp(U),
    Tcp(T),
}

struct Credits {
    udp: AtomicUsize,
    tcp: AtomicUsize,
    tcp_space: crate::sync::Notify,
}

impl Credits {
    fn lane<U, T>(&self, input: &EndpointInput<U, T>) -> &AtomicUsize {
        match input {
            EndpointInput::Udp(_) => &self.udp,
            EndpointInput::Tcp(_) => &self.tcp,
        }
    }
}

/// Socket admission for one physical lifetime, never redirected on replacement.
pub struct EndpointPort<U, T> {
    queue: Sender<EndpointInput<U, T>>,
    wake: std::task::Waker,
    credits: Arc<Credits>,
}

impl<U, T> Clone for EndpointPort<U, T> {
    fn clone(&self) -> Self {
        Self {
            queue: self.queue.clone(),
            wake: self.wake.clone(),
            credits: self.credits.clone(),
        }
    }
}

impl<U, T> EndpointPort<U, T> {
    pub fn is_closed(&self) -> bool {
        self.queue.is_closed()
    }

    /// Wait before reading another frame, without reserving a slot for an
    /// idle socket. Other flows can race the read, so offer remains fallible.
    pub async fn wait_tcp_capacity(&self) -> bool {
        loop {
            let changed = self.credits.tcp_space.notified();
            if self.is_closed() {
                return false;
            }
            if self.credits.tcp.load(Relaxed) != 0 {
                return true;
            }
            changed.await;
        }
    }

    pub fn offer(&self, input: EndpointInput<U, T>) -> bool {
        let available = self.credits.lane(&input);
        if available
            .try_update(Relaxed, Relaxed, |n| n.checked_sub(1))
            .is_err()
        {
            return false;
        }
        if self.queue.try_send(input).is_err() {
            available.fetch_add(1, Relaxed);
            return false;
        }
        self.wake.wake_by_ref();
        true
    }
}

/// One FIFO with independent carrier reservations. The sole consumer moves
/// with its current batch, including its exact datagram cursor.
pub struct EndpointInbox<U, T> {
    queue: Option<Receiver<EndpointInput<U, T>>>,
    credits: Arc<Credits>,
    head: Option<EndpointInput<U, T>>,
}

impl<U, T> EndpointInbox<U, T> {
    pub fn pair<const UDP: usize, const TCP: usize>(
        wake: std::task::Waker,
    ) -> (EndpointPort<U, T>, Self) {
        let size = const {
            assert!(UDP > 0 && TCP > 0 && UDP + TCP <= usize::MAX / 2 + 1);
            NonZeroUsize::new(UDP + TCP).unwrap()
        };
        let (send, receive) = bounded(size);
        let credits = Arc::new(Credits {
            udp: AtomicUsize::new(UDP),
            tcp: AtomicUsize::new(TCP),
            tcp_space: crate::sync::Notify::new(),
        });
        (
            EndpointPort {
                queue: send,
                wake,
                credits: credits.clone(),
            },
            Self {
                queue: Some(receive),
                credits,
                head: None,
            },
        )
    }

    fn fill(&mut self) -> Option<&mut EndpointInput<U, T>> {
        if self.head.is_none() {
            self.head = self.queue.as_mut()?.try_recv().ok();
        }
        self.head.as_mut()
    }

    pub fn front_mut(&mut self) -> Option<EndpointInput<&mut U, &mut T>> {
        Some(match self.fill()? {
            EndpointInput::Udp(batch) => EndpointInput::Udp(batch),
            EndpointInput::Tcp(frame) => EndpointInput::Tcp(frame),
        })
    }

    pub fn pop(&mut self) -> Option<EndpointInput<U, T>> {
        self.fill()?;
        let input = self.head.take()?;
        let previous = self.credits.lane(&input).fetch_add(1, Relaxed);
        if previous == 0 && matches!(input, EndpointInput::Tcp(_)) {
            self.credits.tcp_space.notify_waiters();
        }
        Some(input)
    }

    pub fn close(&mut self) {
        self.head = None;
        if let Some(mut queue) = self.queue.take() {
            // A stale port may outlive the receiver. Release TCP permits now.
            queue.close();
            self.credits.tcp_space.notify_waiters();
            while queue.try_recv().is_ok() {}
        }
    }
}

impl<U, T> Drop for EndpointInbox<U, T> {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::{EndpointInbox, EndpointInput::*};

    #[test]
    fn tcp_readers_wake_on_credit_or_close_not_udp_progress() {
        use std::task::{Context, Poll, Waker};
        let (port, mut inbox) = EndpointInbox::pair::<1, 1>(Waker::noop().clone());
        let (mut signal, waker) = crate::rt::EndpointWake::pair();
        let mut cx = Context::from_waker(&waker);
        assert!(port.offer(Udp(1)));
        assert!(port.offer(Tcp(2)));
        let mut wait = std::pin::pin!(port.wait_tcp_capacity());
        assert!(wait.as_mut().poll(&mut cx).is_pending());
        assert_eq!(inbox.pop(), Some(Udp(1)));
        assert!(!signal.take());
        assert_eq!(inbox.pop(), Some(Tcp(2)));
        assert!(signal.take());
        assert_eq!(wait.as_mut().poll(&mut cx), Poll::Ready(true));

        assert!(port.offer(Tcp(3)));
        let mut wait = std::pin::pin!(port.wait_tcp_capacity());
        assert!(wait.as_mut().poll(&mut cx).is_pending());
        inbox.close();
        assert!(signal.take());
        assert_eq!(wait.as_mut().poll(&mut cx), Poll::Ready(false));
    }

    #[test]
    fn held_batch_counts_against_its_lane_and_moves_with_the_receiver() {
        let (socket, mut inbox) = EndpointInbox::pair::<1, 1>(std::task::Waker::noop().clone());
        assert!(socket.offer(Udp(1)));
        let Some(Udp(cursor)) = inbox.front_mut() else {
            panic!()
        };
        *cursor += 1;
        assert!(!socket.offer(Udp(3)));
        assert!(socket.offer(Tcp(4)));
        assert!(!socket.offer(Tcp(5)));
        let mut adopted = inbox;
        assert_eq!(adopted.pop(), Some(Udp(2)));
        assert!(socket.offer(Udp(6)));
        assert_eq!(adopted.pop(), Some(Tcp(4)));
        assert_eq!(adopted.pop(), Some(Udp(6)));
        assert!(socket.offer(Tcp(7)));
        adopted.close();
        assert_eq!(adopted.pop(), None);
        assert!(!socket.offer(Udp(8)));
    }
}
