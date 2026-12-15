use std::{
    collections::HashMap,
    future::Future,
    hash::Hash,
    pin::Pin,
    task::{Context, Poll},
};

use crate::sync::oneshot;

/// Worker-owned writer state, keyed by endpoint incarnation. Synchronous
/// writers settle in the submitting turn and need no outstanding receipt.
pub struct EndpointWrites<K, T, V, F> {
    entries: HashMap<K, Writers<T, V, F>>,
}

struct Writers<T, V, F> {
    frame: Option<Frame<T, F>>,
    sockets: Vec<Socket<F>>,
    retirement: Option<Retirement<V>>,
}

struct Frame<T, F> {
    ticket: T,
    socket: Socket<F>,
    receipt: Option<FrameReceipt>,
    cutoffs: Vec<oneshot::Sender<()>>,
}

/// Withdrawal wakes the writer without closing its return path. Only the
/// socket knows whether a byte was already committed.
pub struct FrameReceipt {
    cancel: Option<oneshot::Receiver<()>>,
    result: oneshot::Receiver<bool>,
}

#[derive(Debug)]
pub struct FrameCompletion {
    cancel: oneshot::Sender<()>,
    result: oneshot::Sender<bool>,
}

impl FrameReceipt {
    pub fn channel() -> (FrameCompletion, Self) {
        let (withdrawn, cancel) = oneshot::channel();
        let (result, receipt) = oneshot::channel();
        (
            FrameCompletion {
                cancel: withdrawn,
                result,
            },
            Self {
                cancel: Some(cancel),
                result: receipt,
            },
        )
    }

    pub fn try_recv(&mut self) -> Result<bool, oneshot::error::TryRecvError> {
        self.result.try_recv()
    }
}

impl FrameCompletion {
    pub fn poll_cancelled(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        self.cancel.poll_closed(cx)
    }

    /// Report a complete frame (true) or a skip before byte zero (false).
    /// Drop without reporting if the stream cannot be reused.
    pub fn finish(self, accepted: bool) {
        let _ = self.result.send(accepted);
    }
}

struct Socket<F> {
    flow: F,
    drained: oneshot::Receiver<()>,
    cancel: Option<Box<dyn FnOnce() + Send>>,
}

/// Socket drain is complete. The endpoint owner still owes its retirement
/// action (such as installing a successor) before the cutoff can be observed.
#[must_use]
pub struct Retirement<V> {
    outcome: V,
    cutoffs: Vec<oneshot::Sender<()>>,
}

impl<V> Retirement<V> {
    pub fn finish(self, apply: impl FnOnce(V)) {
        apply(self.outcome);
        for cutoff in self.cutoffs {
            let _ = cutoff.send(());
        }
    }
}

impl<K, T, V, F> Default for EndpointWrites<K, T, V, F> {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
        }
    }
}

impl<T, V, F> Default for Writers<T, V, F> {
    fn default() -> Self {
        Self {
            frame: None,
            sockets: Vec::new(),
            retirement: None,
        }
    }
}

impl<T, V, F: Eq> Writers<T, V, F> {
    fn track_socket(&mut self, socket: Socket<F>) {
        use oneshot::error::TryRecvError;
        assert!(self.retirement.is_none());
        self.sockets
            .retain_mut(|old| matches!(old.drained.try_recv(), Err(TryRecvError::Empty)));
        assert!(
            self.frame
                .as_ref()
                .is_none_or(|frame| frame.socket.flow != socket.flow)
        );
        assert!(!self.sockets.iter().any(|old| old.flow == socket.flow));
        self.sockets.push(socket);
    }
}

impl<T, F> Frame<T, F> {
    fn withdraw(&mut self) {
        if let Some(receipt) = &mut self.receipt {
            receipt.cancel = None;
        }
    }

    fn poll(&mut self, cx: &mut Context<'_>, live: impl FnOnce(&T) -> bool) -> Option<bool> {
        if let Some(receipt) = &mut self.receipt {
            match Pin::new(&mut receipt.result).poll(cx) {
                Poll::Ready(Ok(accepted)) => return Some(accepted),
                Poll::Ready(Err(_)) => {
                    self.receipt = None;
                    if let Some(cancel) = self.socket.cancel.take() {
                        cancel();
                    }
                }
                Poll::Pending => {
                    if receipt.cancel.is_some() && !live(&self.ticket) {
                        self.withdraw();
                    }
                    return None;
                }
            }
        }
        Pin::new(&mut self.socket.drained)
            .poll(cx)
            .is_ready()
            .then_some(false)
    }
}

impl<K: Copy + Eq + Hash, T, V, F: Eq> EndpointWrites<K, T, V, F> {
    /// Register a socket incarnation before tracking its first submission.
    /// `flow` must distinguish successive sockets even if they reuse an address.
    /// `drained` must become terminal only after the socket is released.
    /// `cancel` stops that exact socket out of band, without using its packet queue.
    pub fn track_flow_socket(
        &mut self,
        key: K,
        flow: F,
        drained: oneshot::Receiver<()>,
        cancel: impl FnOnce() + Send + 'static,
    ) {
        self.entries.entry(key).or_default().track_socket(Socket {
            flow,
            drained,
            cancel: Some(Box::new(cancel)),
        });
    }

    /// Track the exact submitted ticket for a registered socket. The ticket
    /// must not be reused on that socket. There can be only one outstanding
    /// frame per endpoint, including while it is stopping.
    #[must_use]
    pub fn track_flow_frame(
        &mut self,
        key: K,
        flow: F,
        ticket: T,
        completed: FrameReceipt,
    ) -> bool {
        let Some(writers) = self.entries.get_mut(&key) else {
            return false;
        };
        if writers.retirement.is_some() || writers.frame.is_some() {
            return false;
        }
        let Some(index) = writers
            .sockets
            .iter()
            .position(|socket| socket.flow == flow)
        else {
            return false;
        };
        writers.frame = Some(Frame {
            ticket,
            socket: writers.sockets.swap_remove(index),
            receipt: Some(completed),
            cutoffs: Vec::new(),
        });
        true
    }

    pub fn withdraw_frame(&mut self, key: K, matches: impl FnOnce(&mut T) -> bool) {
        if let Some(frame) = self
            .entries
            .get_mut(&key)
            .and_then(|entry| entry.frame.as_mut())
            && matches(&mut frame.ticket)
        {
            frame.withdraw();
        }
    }

    /// Repeated fences join the same disposition. A fence for a missing
    /// or different ticket is already satisfied.
    pub fn fence_frame(
        &mut self,
        key: K,
        matches: impl FnOnce(&F, &T) -> bool,
        cutoff: oneshot::Sender<()>,
    ) {
        if let Some(frame) = self
            .entries
            .get_mut(&key)
            .and_then(|entry| entry.frame.as_mut())
            && matches(&frame.socket.flow, &frame.ticket)
        {
            frame.cutoffs.push(cutoff);
            frame.withdraw();
        } else {
            let _ = cutoff.send(());
        }
    }

    pub fn frame_pending(&self, key: K) -> bool {
        self.entries
            .get(&key)
            .is_some_and(|writers| writers.frame.is_some())
    }

    pub fn retire(&mut self, key: K, outcome: V) {
        let writers = self.entries.entry(key).or_default();
        assert!(writers.retirement.is_none());
        if let Some(frame) = writers.frame.as_mut() {
            frame.withdraw();
        }
        writers.retirement = Some(Retirement {
            outcome,
            cutoffs: Vec::new(),
        });
    }

    pub fn any_retiring(&self, mut matches: impl FnMut(&V) -> bool) -> bool {
        self.entries
            .values()
            .filter_map(|writers| writers.retirement.as_ref())
            .any(|entry| matches(&entry.outcome))
    }

    pub fn fence(&mut self, key: K, cutoff: oneshot::Sender<()>) {
        if let Some(entry) = self
            .entries
            .get_mut(&key)
            .and_then(|writers| writers.retirement.as_mut())
        {
            entry.cutoffs.push(cutoff);
        } else {
            let _ = cutoff.send(());
        }
    }

    /// Withdraw on authority loss. An abandoned frame waits for socket release;
    /// an explicit skip is safe without closing the stream.
    pub fn poll(
        &mut self,
        cx: &mut Context<'_>,
        mut live: impl FnMut(&T) -> bool,
        mut frame: impl FnMut(T, bool),
        mut retired: impl FnMut(K, Retirement<V>),
    ) -> bool {
        let mut progressed = false;
        let mut finished_frame = false;
        for (key, writers) in self.entries.extract_if(|_, writers| {
            if let Some(accepted) = writers
                .frame
                .as_mut()
                .and_then(|frame| frame.poll(cx, &mut live))
                && let Some(settled) = writers.frame.take()
            {
                if settled.receipt.is_some() {
                    writers.sockets.push(settled.socket);
                }
                frame(settled.ticket, accepted);
                for cutoff in settled.cutoffs {
                    let _ = cutoff.send(());
                }
                finished_frame = true;
            }
            // Socket closure is terminal even if the task dropped its sender.
            writers
                .sockets
                .retain_mut(|socket| Pin::new(&mut socket.drained).poll(cx).is_pending());
            writers.frame.is_none() && writers.sockets.is_empty()
        }) {
            if let Some(entry) = writers.retirement {
                retired(key, entry);
                progressed = true;
            }
        }
        progressed || finished_frame
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use oneshot::error::TryRecvError;
    use std::task::Waker;

    #[derive(Clone, Copy, Eq, PartialEq)]
    struct Flow(u8);

    fn socket(
        writes: &mut EndpointWrites<u8, u8, &'static str, Flow>,
        endpoint: u8,
        flow: Flow,
    ) -> (oneshot::Sender<()>, oneshot::Receiver<()>) {
        let (release, drained) = oneshot::channel();
        let (cancel, cancelled) = oneshot::channel();
        writes.track_flow_socket(endpoint, flow, drained, move || cancel.send(()).unwrap());
        (release, cancelled)
    }

    #[test]
    fn scoped_revocation_joins_only_the_exact_socket_and_ticket() {
        let mut writes = EndpointWrites::default();
        let mut cx = Context::from_waker(Waker::noop());
        let (release, mut cancelled) = socket(&mut writes, 1, Flow(1));
        let (unrelated_release, mut unrelated_cancelled) = socket(&mut writes, 1, Flow(2));
        let (_sibling_release, mut sibling_cancelled) = socket(&mut writes, 2, Flow(3));
        let (stale, receipt) = FrameReceipt::channel();
        assert!(!writes.track_flow_frame(1, Flow(3), 7, receipt));
        assert!(stale.cancel.is_closed());
        let (late, receipt) = FrameReceipt::channel();
        assert!(writes.track_flow_frame(1, Flow(1), 7, receipt));
        let (complete, receipt) = FrameReceipt::channel();
        assert!(writes.track_flow_frame(2, Flow(3), 8, receipt));
        complete.finish(true);

        // The sibling settles while the affected writer is still held.
        let mut settled = Vec::new();
        assert!(writes.poll(
            &mut cx,
            |_| false,
            |t, ok| settled.push((t, ok)),
            |_, _| unreachable!()
        ));
        assert_eq!(settled, [(8, true)]);
        assert!(late.cancel.is_closed());
        assert_eq!(cancelled.try_recv(), Err(TryRecvError::Empty));
        drop(late);
        assert_eq!(unrelated_cancelled.try_recv(), Err(TryRecvError::Empty));
        assert_eq!(sibling_cancelled.try_recv(), Err(TryRecvError::Empty));
        assert!(writes.frame_pending(1));

        let (ack, mut first) = oneshot::channel();
        writes.fence_frame(1, |flow, ticket| *flow == Flow(1) && *ticket == 7, ack);
        let (ack, mut second) = oneshot::channel();
        writes.fence_frame(1, |flow, ticket| *flow == Flow(1) && *ticket == 7, ack);
        let (ack, mut wrong_flow) = oneshot::channel();
        writes.fence_frame(1, |flow, ticket| *flow == Flow(2) && *ticket == 7, ack);
        assert_eq!(wrong_flow.try_recv(), Ok(()));
        assert!(!writes.poll(
            &mut cx,
            |_| true,
            |_, _| unreachable!(),
            |_, _| unreachable!()
        ));
        assert_eq!(cancelled.try_recv(), Ok(()));
        assert_eq!(first.try_recv(), Err(TryRecvError::Empty));
        assert_eq!(second.try_recv(), Err(TryRecvError::Empty));

        release.send(()).unwrap();
        assert!(writes.poll(
            &mut cx,
            |_| unreachable!(),
            |t, ok| {
                assert_eq!(first.try_recv(), Err(TryRecvError::Empty));
                assert_eq!(second.try_recv(), Err(TryRecvError::Empty));
                settled.push((t, ok));
            },
            |_, _| unreachable!(),
        ));
        assert_eq!(settled, [(8, true), (7, false)]);
        assert_eq!(first.try_recv(), Ok(()));
        assert_eq!(second.try_recv(), Ok(()));
        assert!(!writes.frame_pending(1));

        let (_replacement_release, mut replacement_cancelled) = socket(&mut writes, 1, Flow(4));
        let (complete, receipt) = FrameReceipt::channel();
        assert!(writes.track_flow_frame(1, Flow(4), 7, receipt));
        let (ack, mut stale) = oneshot::channel();
        writes.fence_frame(1, |flow, ticket| *flow == Flow(1) && *ticket == 7, ack);
        assert_eq!(stale.try_recv(), Ok(()));
        unrelated_release.send(()).unwrap();
        assert!(!writes.poll(
            &mut cx,
            |_| true,
            |_, _| unreachable!(),
            |_, _| unreachable!()
        ));
        assert!(writes.frame_pending(1));
        assert_eq!(replacement_cancelled.try_recv(), Err(TryRecvError::Empty));
        complete.finish(true);
        assert!(writes.poll(
            &mut cx,
            |_| false,
            |t, ok| assert_eq!((t, ok), (7, true)),
            |_, _| unreachable!()
        ));
    }

    #[test]
    fn fence_preserves_recorded_acceptance_but_can_cancel_the_next_ticket() {
        let mut writes = EndpointWrites::default();
        let mut cx = Context::from_waker(Waker::noop());
        let (release, mut cancelled) = socket(&mut writes, 1, Flow(1));
        let (complete, receipt) = FrameReceipt::channel();
        assert!(writes.track_flow_frame(1, Flow(1), 7, receipt));
        complete.finish(true);
        let (ack, mut accepted) = oneshot::channel();
        writes.fence_frame(1, |flow, ticket| *flow == Flow(1) && *ticket == 7, ack);
        assert!(writes.poll(
            &mut cx,
            |_| unreachable!(),
            |t, ok| assert_eq!((t, ok), (7, true)),
            |_, _| unreachable!()
        ));
        assert_eq!(accepted.try_recv(), Ok(()));
        assert_eq!(cancelled.try_recv(), Err(TryRecvError::Empty));

        let (complete, receipt) = FrameReceipt::channel();
        assert!(writes.track_flow_frame(1, Flow(1), 8, receipt));
        let (ack, mut stale) = oneshot::channel();
        writes.fence_frame(1, |flow, ticket| *flow == Flow(1) && *ticket == 7, ack);
        assert_eq!(stale.try_recv(), Ok(()));
        assert_eq!(cancelled.try_recv(), Err(TryRecvError::Empty));
        let (ack, mut rejected) = oneshot::channel();
        writes.fence_frame(1, |flow, ticket| *flow == Flow(1) && *ticket == 8, ack);
        assert!(complete.cancel.is_closed());
        assert_eq!(cancelled.try_recv(), Err(TryRecvError::Empty));
        assert!(!writes.poll(
            &mut cx,
            |_| unreachable!(),
            |_, _| unreachable!(),
            |_, _| unreachable!()
        ));
        assert_eq!(rejected.try_recv(), Err(TryRecvError::Empty));
        complete.finish(false);
        assert!(writes.poll(
            &mut cx,
            |_| unreachable!(),
            |t, ok| assert_eq!((t, ok), (8, false)),
            |_, _| unreachable!()
        ));
        assert_eq!(rejected.try_recv(), Ok(()));
        assert_eq!(cancelled.try_recv(), Err(TryRecvError::Empty));
        let (next, receipt) = FrameReceipt::channel();
        assert!(writes.track_flow_frame(1, Flow(1), 9, receipt));
        next.finish(true);
        assert!(writes.poll(
            &mut cx,
            |_| true,
            |t, ok| assert_eq!((t, ok), (9, true)),
            |_, _| unreachable!()
        ));
        drop(release);
    }

    #[test]
    fn abandoned_completion_waits_for_and_is_woken_by_socket_release() {
        let mut writes = EndpointWrites::default();
        let (waker, wakes) = futures_test::task::new_count_waker();
        let mut cx = Context::from_waker(&waker);
        let (release, mut cancelled) = socket(&mut writes, 1, Flow(1));
        let (complete, receipt) = FrameReceipt::channel();
        assert!(writes.track_flow_frame(1, Flow(1), 7, receipt));
        drop(complete);

        assert!(!writes.poll(
            &mut cx,
            |_| true,
            |_, _| unreachable!(),
            |_, _| unreachable!()
        ));
        assert_eq!(cancelled.try_recv(), Ok(()));
        let before = wakes.get();
        release.send(()).unwrap();
        assert!(wakes.get() > before);
        assert!(writes.poll(
            &mut cx,
            |_| true,
            |t, ok| assert_eq!((t, ok), (7, false)),
            |_, _| unreachable!()
        ));
    }

    #[test]
    fn endpoint_retirement_keeps_a_scoped_frame_until_its_socket_releases() {
        let mut writes = EndpointWrites::default();
        let mut cx = Context::from_waker(Waker::noop());
        let (release, mut cancelled) = socket(&mut writes, 1, Flow(1));
        let (unrelated_release, mut unrelated_cancelled) = socket(&mut writes, 1, Flow(2));
        let (complete, receipt) = FrameReceipt::channel();
        assert!(writes.track_flow_frame(1, Flow(1), 7, receipt));
        writes.retire(1, "old");
        let (ack, mut endpoint) = oneshot::channel();
        writes.fence(1, ack);
        assert!(complete.cancel.is_closed());
        drop(complete);
        assert!(!writes.poll(
            &mut cx,
            |_| unreachable!(),
            |_, _| unreachable!(),
            |_, _| unreachable!()
        ));
        assert_eq!(cancelled.try_recv(), Ok(()));
        assert_eq!(unrelated_cancelled.try_recv(), Err(TryRecvError::Empty));
        assert_eq!(endpoint.try_recv(), Err(TryRecvError::Empty));

        release.send(()).unwrap();
        assert!(writes.poll(
            &mut cx,
            |_| unreachable!(),
            |t, ok| assert_eq!((t, ok), (7, false)),
            |_, _| unreachable!()
        ));
        assert_eq!(endpoint.try_recv(), Err(TryRecvError::Empty));
        unrelated_release.send(()).unwrap();
        assert!(writes.poll(
            &mut cx,
            |_| unreachable!(),
            |_, _| unreachable!(),
            |key, entry| entry.finish(|outcome| {
                assert_eq!((key, outcome), (1, "old"));
                assert_eq!(endpoint.try_recv(), Err(TryRecvError::Empty));
            })
        ));
        assert_eq!(endpoint.try_recv(), Ok(()));
    }
}
