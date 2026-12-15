use std::{
    future::Future,
    pin::Pin,
    task::{Context, Poll},
};

use crate::sync::oneshot;

/// A single endpoint's TCP submissions and registered socket incarnations.
/// Socket tasks retain the actual byte streams and partial frame cursors.
pub struct EndpointWrites<T, F> {
    frame: Option<Frame<T, F>>,
    sockets: Vec<Socket<F>>,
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

/// After removal the former endpoint retains no media engine. Only the
/// dispositions and release of its exact sockets can delay replacement.
#[must_use]
pub struct Retirement<T, F, V> {
    writes: EndpointWrites<T, F>,
    outcome: V,
    cutoffs: Vec<oneshot::Sender<()>>,
}

impl<T, F: Eq, V> Retirement<T, F, V> {
    pub fn outcome(&self) -> &V {
        &self.outcome
    }

    pub fn writes(&mut self) -> &mut EndpointWrites<T, F> {
        &mut self.writes
    }

    pub fn fence(&mut self, cutoff: oneshot::Sender<()>) {
        self.cutoffs.push(cutoff);
    }

    pub fn poll(&mut self, cx: &mut Context<'_>, settle: impl FnOnce(T, bool)) -> bool {
        self.writes.poll(cx, |_| false, settle);
        self.writes
            .sockets
            .retain_mut(|socket| Pin::new(&mut socket.drained).poll(cx).is_pending());
        !self.writes.frame_pending() && self.writes.sockets.is_empty()
    }

    pub fn finish(self, apply: impl FnOnce(V)) {
        assert!(!self.writes.frame_pending() && self.writes.sockets.is_empty());
        apply(self.outcome);
        for cutoff in self.cutoffs {
            let _ = cutoff.send(());
        }
    }
}

impl<T, F> Default for EndpointWrites<T, F> {
    fn default() -> Self {
        Self {
            frame: None,
            sockets: Vec::new(),
        }
    }
}

impl<T, F: Eq> EndpointWrites<T, F> {
    fn track_socket(&mut self, socket: Socket<F>) {
        use oneshot::error::TryRecvError;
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

impl<T, F: Eq> EndpointWrites<T, F> {
    /// Register a socket incarnation before tracking its first submission.
    /// `flow` must distinguish successive sockets even if they reuse an address.
    /// `drained` must become terminal only after the socket is released.
    /// `cancel` stops that exact socket out of band, without using its packet queue.
    pub fn track_flow_socket(
        &mut self,
        flow: F,
        drained: oneshot::Receiver<()>,
        cancel: impl FnOnce() + Send + 'static,
    ) {
        self.track_socket(Socket {
            flow,
            drained,
            cancel: Some(Box::new(cancel)),
        });
    }

    /// Track the exact submitted ticket for a registered socket. The ticket
    /// must not be reused on that socket. There can be only one outstanding
    /// frame per endpoint, including while it is stopping.
    #[must_use]
    pub fn track_flow_frame(&mut self, flow: F, ticket: T, completed: FrameReceipt) -> bool {
        if self.frame.is_some() {
            return false;
        }
        let Some(index) = self.sockets.iter().position(|socket| socket.flow == flow) else {
            return false;
        };
        self.frame = Some(Frame {
            ticket,
            socket: self.sockets.swap_remove(index),
            receipt: Some(completed),
            cutoffs: Vec::new(),
        });
        true
    }

    pub fn withdraw_frame(&mut self, matches: impl FnOnce(&mut T) -> bool) {
        if let Some(frame) = &mut self.frame
            && matches(&mut frame.ticket)
        {
            frame.withdraw();
        }
    }

    /// Repeated fences join the same disposition.
    pub fn fence_frame(
        &mut self,
        matches: impl FnOnce(&F, &T) -> bool,
        cutoff: oneshot::Sender<()>,
    ) {
        if let Some(frame) = &mut self.frame
            && matches(&frame.socket.flow, &frame.ticket)
        {
            frame.cutoffs.push(cutoff);
            frame.withdraw();
        } else {
            let _ = cutoff.send(());
        }
    }

    pub fn ticket(&self) -> Option<&T> {
        self.frame.as_ref().map(|frame| &frame.ticket)
    }

    pub fn frame_pending(&self) -> bool {
        self.frame.is_some()
    }

    pub fn retire<V>(mut self, outcome: V) -> Retirement<T, F, V> {
        self.withdraw_frame(|_| true);
        Retirement {
            writes: self,
            outcome,
            cutoffs: Vec::new(),
        }
    }

    /// Withdraw on authority loss. An abandoned frame waits for socket release;
    /// an explicit skip is safe without closing the stream.
    pub fn poll(
        &mut self,
        cx: &mut Context<'_>,
        live: impl FnOnce(&T) -> bool,
        settle: impl FnOnce(T, bool),
    ) -> bool {
        let Some(accepted) = self.frame.as_mut().and_then(|frame| frame.poll(cx, live)) else {
            return false;
        };
        let Some(frame) = self.frame.take() else {
            return false;
        };
        if frame.receipt.is_some() {
            self.sockets.push(frame.socket);
        }
        settle(frame.ticket, accepted);
        for cutoff in frame.cutoffs {
            let _ = cutoff.send(());
        }
        true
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
        writes: &mut EndpointWrites<u8, Flow>,
        flow: Flow,
    ) -> (oneshot::Sender<()>, oneshot::Receiver<()>) {
        let (release, drained) = oneshot::channel();
        let (cancel, cancelled) = oneshot::channel();
        writes.track_flow_socket(flow, drained, move || cancel.send(()).unwrap());
        (release, cancelled)
    }

    #[test]
    fn scoped_revocation_joins_only_the_exact_socket_and_ticket() {
        let mut writes = EndpointWrites::default();
        let mut cx = Context::from_waker(Waker::noop());
        let (release, mut cancelled) = socket(&mut writes, Flow(1));
        let (unrelated_release, mut unrelated_cancelled) = socket(&mut writes, Flow(2));
        let mut sibling = EndpointWrites::default();
        let (_sibling_release, mut sibling_cancelled) = socket(&mut sibling, Flow(3));
        let (stale, receipt) = FrameReceipt::channel();
        assert!(!writes.track_flow_frame(Flow(3), 7, receipt));
        assert!(stale.cancel.is_closed());
        let (late, receipt) = FrameReceipt::channel();
        assert!(writes.track_flow_frame(Flow(1), 7, receipt));
        let (complete, receipt) = FrameReceipt::channel();
        assert!(sibling.track_flow_frame(Flow(3), 8, receipt));
        complete.finish(true);

        // The sibling settles while the affected writer is still held.
        let mut settled = Vec::new();
        assert!(!writes.poll(&mut cx, |_| false, |_, _| unreachable!()));
        assert!(sibling.poll(&mut cx, |_| false, |t, ok| settled.push((t, ok))));
        assert_eq!(settled, [(8, true)]);
        assert!(late.cancel.is_closed());
        assert_eq!(cancelled.try_recv(), Err(TryRecvError::Empty));
        drop(late);
        assert_eq!(unrelated_cancelled.try_recv(), Err(TryRecvError::Empty));
        assert_eq!(sibling_cancelled.try_recv(), Err(TryRecvError::Empty));
        assert!(writes.frame_pending());

        let (ack, mut first) = oneshot::channel();
        writes.fence_frame(|flow, ticket| *flow == Flow(1) && *ticket == 7, ack);
        let (ack, mut second) = oneshot::channel();
        writes.fence_frame(|flow, ticket| *flow == Flow(1) && *ticket == 7, ack);
        let (ack, mut wrong_flow) = oneshot::channel();
        writes.fence_frame(|flow, ticket| *flow == Flow(2) && *ticket == 7, ack);
        assert_eq!(wrong_flow.try_recv(), Ok(()));
        assert!(!writes.poll(&mut cx, |_| true, |_, _| unreachable!()));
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
            }
        ));
        assert_eq!(settled, [(8, true), (7, false)]);
        assert_eq!(first.try_recv(), Ok(()));
        assert_eq!(second.try_recv(), Ok(()));
        assert!(!writes.frame_pending());

        let (_replacement_release, mut replacement_cancelled) = socket(&mut writes, Flow(4));
        let (complete, receipt) = FrameReceipt::channel();
        assert!(writes.track_flow_frame(Flow(4), 7, receipt));
        let (ack, mut stale) = oneshot::channel();
        writes.fence_frame(|flow, ticket| *flow == Flow(1) && *ticket == 7, ack);
        assert_eq!(stale.try_recv(), Ok(()));
        unrelated_release.send(()).unwrap();
        assert!(!writes.poll(&mut cx, |_| true, |_, _| unreachable!()));
        assert!(writes.frame_pending());
        assert_eq!(replacement_cancelled.try_recv(), Err(TryRecvError::Empty));
        complete.finish(true);
        assert!(writes.poll(&mut cx, |_| false, |t, ok| assert_eq!((t, ok), (7, true))));
    }

    #[test]
    fn fence_preserves_recorded_acceptance_but_can_cancel_the_next_ticket() {
        let mut writes = EndpointWrites::default();
        let mut cx = Context::from_waker(Waker::noop());
        let (release, mut cancelled) = socket(&mut writes, Flow(1));
        let (complete, receipt) = FrameReceipt::channel();
        assert!(writes.track_flow_frame(Flow(1), 7, receipt));
        complete.finish(true);
        let (ack, mut accepted) = oneshot::channel();
        writes.fence_frame(|flow, ticket| *flow == Flow(1) && *ticket == 7, ack);
        assert!(writes.poll(
            &mut cx,
            |_| unreachable!(),
            |t, ok| assert_eq!((t, ok), (7, true))
        ));
        assert_eq!(accepted.try_recv(), Ok(()));
        assert_eq!(cancelled.try_recv(), Err(TryRecvError::Empty));

        let (complete, receipt) = FrameReceipt::channel();
        assert!(writes.track_flow_frame(Flow(1), 8, receipt));
        let (ack, mut stale) = oneshot::channel();
        writes.fence_frame(|flow, ticket| *flow == Flow(1) && *ticket == 7, ack);
        assert_eq!(stale.try_recv(), Ok(()));
        assert_eq!(cancelled.try_recv(), Err(TryRecvError::Empty));
        let (ack, mut rejected) = oneshot::channel();
        writes.fence_frame(|flow, ticket| *flow == Flow(1) && *ticket == 8, ack);
        assert!(complete.cancel.is_closed());
        assert_eq!(cancelled.try_recv(), Err(TryRecvError::Empty));
        assert!(!writes.poll(&mut cx, |_| unreachable!(), |_, _| unreachable!()));
        assert_eq!(rejected.try_recv(), Err(TryRecvError::Empty));
        complete.finish(false);
        assert!(writes.poll(
            &mut cx,
            |_| unreachable!(),
            |t, ok| assert_eq!((t, ok), (8, false))
        ));
        assert_eq!(rejected.try_recv(), Ok(()));
        assert_eq!(cancelled.try_recv(), Err(TryRecvError::Empty));
        let (next, receipt) = FrameReceipt::channel();
        assert!(writes.track_flow_frame(Flow(1), 9, receipt));
        next.finish(true);
        assert!(writes.poll(&mut cx, |_| true, |t, ok| assert_eq!((t, ok), (9, true))));
        drop(release);
    }

    #[test]
    fn abandoned_completion_waits_for_and_is_woken_by_socket_release() {
        let mut writes = EndpointWrites::default();
        let (waker, wakes) = futures_test::task::new_count_waker();
        let mut cx = Context::from_waker(&waker);
        let (release, mut cancelled) = socket(&mut writes, Flow(1));
        let (complete, receipt) = FrameReceipt::channel();
        assert!(writes.track_flow_frame(Flow(1), 7, receipt));
        drop(complete);

        assert!(!writes.poll(&mut cx, |_| true, |_, _| unreachable!()));
        assert_eq!(cancelled.try_recv(), Ok(()));
        let before = wakes.get();
        release.send(()).unwrap();
        assert!(wakes.get() > before);
        assert!(writes.poll(&mut cx, |_| true, |t, ok| assert_eq!((t, ok), (7, false))));
    }

    #[test]
    fn endpoint_retirement_keeps_a_scoped_frame_until_its_socket_releases() {
        let mut writes = EndpointWrites::default();
        let mut cx = Context::from_waker(Waker::noop());
        let (release, mut cancelled) = socket(&mut writes, Flow(1));
        let (unrelated_release, mut unrelated_cancelled) = socket(&mut writes, Flow(2));
        let (complete, receipt) = FrameReceipt::channel();
        assert!(writes.track_flow_frame(Flow(1), 7, receipt));
        let mut retiring = writes.retire("old");
        let (ack, mut endpoint) = oneshot::channel();
        retiring.fence(ack);
        assert!(complete.cancel.is_closed());
        drop(complete);
        assert!(!retiring.poll(&mut cx, |_, _| unreachable!()));
        assert_eq!(cancelled.try_recv(), Ok(()));
        assert_eq!(unrelated_cancelled.try_recv(), Err(TryRecvError::Empty));
        assert_eq!(endpoint.try_recv(), Err(TryRecvError::Empty));
        release.send(()).unwrap();
        let mut outcome = None;
        assert!(!retiring.poll(&mut cx, |t, ok| outcome = Some((t, ok))));
        assert_eq!(outcome, Some((7, false)));
        assert_eq!(endpoint.try_recv(), Err(TryRecvError::Empty));
        unrelated_release.send(()).unwrap();
        assert!(retiring.poll(&mut cx, |_, _| unreachable!()));
        retiring.finish(|outcome| {
            assert_eq!(outcome, "old");
            assert_eq!(endpoint.try_recv(), Err(TryRecvError::Empty));
        });
        assert_eq!(endpoint.try_recv(), Ok(()));
    }
}
