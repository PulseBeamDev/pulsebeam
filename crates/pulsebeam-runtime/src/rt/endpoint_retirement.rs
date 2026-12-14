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
pub struct EndpointWrites<K, T, V, F = ()> {
    entries: HashMap<K, Writers<T, V, F>>,
}

struct Writers<T, V, F> {
    frame: Option<Frame<T, F>>,
    sockets: Vec<Socket<F>>,
    retirement: Option<Retirement<V>>,
}

struct Frame<T, F> {
    ticket: T,
    socket: Option<Socket<F>>,
    state: FrameState,
    cutoffs: Vec<oneshot::Sender<()>>,
}

enum FrameState {
    Pending(oneshot::Receiver<()>),
    Accepted,
    Stopping,
}

struct Socket<F> {
    flow: Option<F>,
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
        if let Some(flow) = socket.flow.as_ref() {
            assert!(self.frame.as_ref().and_then(Frame::flow) != Some(flow));
            assert!(
                !self
                    .sockets
                    .iter()
                    .any(|old| old.flow.as_ref() == Some(flow))
            );
        }
        self.sockets.push(socket);
    }

    fn track_frame(&mut self, ticket: T, flow: Option<F>, completed: oneshot::Receiver<()>) {
        assert!(self.retirement.is_none() && self.frame.is_none());
        let socket = flow.and_then(|flow| {
            let index = self
                .sockets
                .iter()
                .position(|socket| socket.flow.as_ref() == Some(&flow));
            assert!(
                index.is_some(),
                "frame requires its registered socket incarnation"
            );
            index.map(|index| self.sockets.swap_remove(index))
        });
        self.frame = Some(Frame {
            ticket,
            socket,
            state: FrameState::Pending(completed),
            cutoffs: Vec::new(),
        });
    }
}

impl<T, F> Frame<T, F> {
    fn flow(&self) -> Option<&F> {
        self.socket.as_ref()?.flow.as_ref()
    }

    fn stop(&mut self) {
        if let FrameState::Pending(receipt) = &mut self.state {
            // Close before inspecting so already recorded completion wins,
            // but a producer cannot record acceptance after cancellation.
            receipt.close();
            self.state = if receipt.try_recv().is_ok() {
                FrameState::Accepted
            } else {
                FrameState::Stopping
            };
        }
        if matches!(self.state, FrameState::Stopping)
            && let Some(cancel) = self.socket.as_mut().and_then(|socket| socket.cancel.take())
        {
            cancel();
        }
    }

    fn poll(&mut self, cx: &mut Context<'_>, live: impl FnOnce(&T) -> bool) -> Option<bool> {
        if let FrameState::Pending(receipt) = &mut self.state {
            match Pin::new(receipt).poll(cx) {
                Poll::Ready(Ok(())) => self.state = FrameState::Accepted,
                Poll::Ready(Err(_)) => {
                    self.state = FrameState::Stopping;
                    self.stop();
                }
                Poll::Pending if !live(&self.ticket) => self.stop(),
                Poll::Pending => {}
            }
        }
        match self.state {
            FrameState::Pending(_) => None,
            FrameState::Accepted => Some(true),
            FrameState::Stopping => self
                .socket
                .as_mut()
                .is_none_or(|socket| Pin::new(&mut socket.drained).poll(cx).is_ready())
                .then_some(false),
        }
    }
}

impl<K: Copy + Eq + Hash, T, V> EndpointWrites<K, T, V> {
    pub fn track_socket(&mut self, key: K, drained: oneshot::Receiver<()>) {
        self.entries.entry(key).or_default().track_socket(Socket {
            flow: None,
            drained,
            cancel: None,
        });
    }

    /// The engine offers at most one frame until it receives its disposition.
    pub fn track_frame(&mut self, key: K, ticket: T, completed: oneshot::Receiver<()>) {
        self.entries
            .entry(key)
            .or_default()
            .track_frame(ticket, None, completed);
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
            flow: Some(flow),
            drained,
            cancel: Some(Box::new(cancel)),
        });
    }

    /// Track the exact submitted ticket for a registered socket. The ticket
    /// must not be reused on that socket. There can be only one outstanding
    /// frame per endpoint, including while it is stopping.
    pub fn track_flow_frame(
        &mut self,
        key: K,
        flow: F,
        ticket: T,
        completed: oneshot::Receiver<()>,
    ) {
        self.entries
            .entry(key)
            .or_default()
            .track_frame(ticket, Some(flow), completed);
    }

    /// Withdraw the exact ticket's authority and acknowledge after its disposition
    /// is reported by `poll`. Repeated fences join the same disposition. A fence
    /// for a missing or different ticket is already satisfied.
    pub fn fence_frame(&mut self, key: K, flow: &F, ticket: &T, cutoff: oneshot::Sender<()>)
    where
        T: Eq,
    {
        if let Some(writers) = self.entries.get_mut(&key)
            && let Some(frame) = writers.frame.as_mut()
            && frame.flow() == Some(flow)
            && &frame.ticket == ticket
        {
            frame.cutoffs.push(cutoff);
            frame.stop();
        } else {
            let _ = cutoff.send(());
        }
    }

    pub fn frame_ticket_mut(&mut self, key: K) -> Option<&mut T> {
        Some(&mut self.entries.get_mut(&key)?.frame.as_mut()?.ticket)
    }

    pub fn flow_frames(&self) -> impl Iterator<Item = (K, &F, &T)> {
        self.entries.iter().filter_map(|(&key, writers)| {
            let frame = writers.frame.as_ref()?;
            Some((key, frame.flow()?, &frame.ticket))
        })
    }

    pub fn frame_pending(&self, key: K) -> bool {
        self.entries
            .get(&key)
            .is_some_and(|writers| writers.frame.is_some())
    }

    pub fn retire(&mut self, key: K, outcome: V) {
        let writers = self.entries.entry(key).or_default();
        assert!(writers.retirement.is_none());
        if let Some(frame) = writers.frame.as_mut()
            && frame.socket.is_some()
        {
            frame.stop();
        } else {
            // Legacy retirement discards the frame receipt and joins all sockets.
            writers.frame = None;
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

    /// Check submission authority and report dispositions. A scoped frame
    /// without recorded acceptance stops on authority loss or an abandoned
    /// receipt, then waits for its socket release before reporting rejection.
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
                if accepted && let Some(socket) = settled.socket {
                    writers.sockets.push(socket);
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

    #[test]
    fn cutoff_waits_for_its_socket_but_not_an_unrelated_writer() {
        let mut writes = EndpointWrites::default();
        let mut cx = Context::from_waker(Waker::noop());
        let (old_drained, old_socket) = oneshot::channel();
        let (live_drained, live_socket) = oneshot::channel();
        writes.track_socket(1, old_socket);
        writes.track_socket(1, live_socket);
        let (held, receipt) = oneshot::channel();
        writes.track_frame(1, 7, receipt);
        writes.retire(1, "old");
        let (ack, mut cutoff) = oneshot::channel();
        writes.fence(1, ack);
        assert!(held.is_closed());

        let (replacement, receipt) = oneshot::channel();
        writes.track_frame(2, 7, receipt);
        replacement.send(()).unwrap();
        old_drained.send(()).unwrap();
        let mut completions = Vec::new();
        assert!(writes.poll(
            &mut cx,
            |_| false,
            |ticket, submitted| completions.push((ticket, submitted)),
            |_, _| panic!("stale drain completed cutoff"),
        ));
        assert_eq!(completions, [(7, true)]);
        assert_eq!(cutoff.try_recv(), Err(TryRecvError::Empty));
        assert!(!writes.frame_pending(2));

        let (revoked, receipt) = oneshot::channel();
        writes.track_frame(2, 8, receipt);
        drop(live_drained);
        let mut drained = None;
        assert!(writes.poll(
            &mut cx,
            |_| false,
            |ticket, submitted| completions.push((ticket, submitted)),
            |key, entry| {
                assert_eq!(key, 1);
                drained = Some(entry);
            },
        ));
        assert_eq!(completions, [(7, true), (8, false)]);
        assert!(revoked.is_closed());
        assert_eq!(cutoff.try_recv(), Err(TryRecvError::Empty));
        drained.unwrap().finish(|outcome| {
            assert_eq!(outcome, "old");
            assert_eq!(cutoff.try_recv(), Err(TryRecvError::Empty));
        });
        assert_eq!(cutoff.try_recv(), Ok(()));
    }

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
        let (late, receipt) = oneshot::channel();
        writes.track_flow_frame(1, Flow(1), 7, receipt);
        let (complete, receipt) = oneshot::channel();
        writes.track_flow_frame(2, Flow(3), 8, receipt);
        complete.send(()).unwrap();

        // The sibling settles while the affected writer is still held.
        let mut settled = Vec::new();
        assert!(writes.poll(
            &mut cx,
            |_| false,
            |t, ok| settled.push((t, ok)),
            |_, _| unreachable!()
        ));
        assert_eq!(settled, [(8, true)]);
        assert_eq!(cancelled.try_recv(), Ok(()));
        assert_eq!(unrelated_cancelled.try_recv(), Err(TryRecvError::Empty));
        assert_eq!(sibling_cancelled.try_recv(), Err(TryRecvError::Empty));
        assert!(writes.frame_pending(1));

        let (ack, mut first) = oneshot::channel();
        writes.fence_frame(1, &Flow(1), &7, ack);
        let (ack, mut second) = oneshot::channel();
        writes.fence_frame(1, &Flow(1), &7, ack);
        let (ack, mut wrong_flow) = oneshot::channel();
        writes.fence_frame(1, &Flow(2), &7, ack);
        assert_eq!(wrong_flow.try_recv(), Ok(()));
        assert!(!writes.poll(
            &mut cx,
            |_| true,
            |_, _| unreachable!(),
            |_, _| unreachable!()
        ));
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
        let (complete, receipt) = oneshot::channel();
        writes.track_flow_frame(1, Flow(4), 7, receipt);
        let (ack, mut stale) = oneshot::channel();
        writes.fence_frame(1, &Flow(1), &7, ack);
        assert_eq!(stale.try_recv(), Ok(()));
        assert!(late.send(()).is_err());
        unrelated_release.send(()).unwrap();
        assert!(!writes.poll(
            &mut cx,
            |_| true,
            |_, _| unreachable!(),
            |_, _| unreachable!()
        ));
        assert!(writes.frame_pending(1));
        assert_eq!(replacement_cancelled.try_recv(), Err(TryRecvError::Empty));
        complete.send(()).unwrap();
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
        let (complete, receipt) = oneshot::channel();
        writes.track_flow_frame(1, Flow(1), 7, receipt);
        complete.send(()).unwrap();
        let (ack, mut accepted) = oneshot::channel();
        writes.fence_frame(1, &Flow(1), &7, ack);
        assert!(writes.poll(
            &mut cx,
            |_| unreachable!(),
            |t, ok| assert_eq!((t, ok), (7, true)),
            |_, _| unreachable!()
        ));
        assert_eq!(accepted.try_recv(), Ok(()));
        assert_eq!(cancelled.try_recv(), Err(TryRecvError::Empty));

        let (complete, receipt) = oneshot::channel();
        writes.track_flow_frame(1, Flow(1), 8, receipt);
        let (ack, mut stale) = oneshot::channel();
        writes.fence_frame(1, &Flow(1), &7, ack);
        assert_eq!(stale.try_recv(), Ok(()));
        assert_eq!(cancelled.try_recv(), Err(TryRecvError::Empty));
        let (ack, mut rejected) = oneshot::channel();
        writes.fence_frame(1, &Flow(1), &8, ack);
        assert_eq!(cancelled.try_recv(), Ok(()));
        assert!(complete.send(()).is_err());
        assert!(!writes.poll(
            &mut cx,
            |_| unreachable!(),
            |_, _| unreachable!(),
            |_, _| unreachable!()
        ));
        assert_eq!(rejected.try_recv(), Err(TryRecvError::Empty));
        drop(release);
        assert!(writes.poll(
            &mut cx,
            |_| unreachable!(),
            |t, ok| assert_eq!((t, ok), (8, false)),
            |_, _| unreachable!()
        ));
        assert_eq!(rejected.try_recv(), Ok(()));
    }

    #[test]
    fn abandoned_completion_waits_for_and_is_woken_by_socket_release() {
        let mut writes = EndpointWrites::default();
        let (waker, wakes) = futures_test::task::new_count_waker();
        let mut cx = Context::from_waker(&waker);
        let (release, mut cancelled) = socket(&mut writes, 1, Flow(1));
        let (complete, receipt) = oneshot::channel();
        writes.track_flow_frame(1, Flow(1), 7, receipt);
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
        let (complete, receipt) = oneshot::channel();
        writes.track_flow_frame(1, Flow(1), 7, receipt);
        writes.retire(1, "old");
        let (ack, mut endpoint) = oneshot::channel();
        writes.fence(1, ack);
        assert_eq!(cancelled.try_recv(), Ok(()));
        assert_eq!(unrelated_cancelled.try_recv(), Err(TryRecvError::Empty));
        assert!(complete.is_closed());
        assert!(!writes.poll(
            &mut cx,
            |_| unreachable!(),
            |_, _| unreachable!(),
            |_, _| unreachable!()
        ));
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
            |key, entry| entry.finish(|outcome| assert_eq!((key, outcome), (1, "old")))
        ));
        assert_eq!(endpoint.try_recv(), Ok(()));
    }
}
