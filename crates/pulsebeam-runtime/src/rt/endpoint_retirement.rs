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
pub struct EndpointWrites<K, T, V> {
    entries: HashMap<K, Writers<T, V>>,
}

struct Writers<T, V> {
    frame: Option<(T, oneshot::Receiver<()>)>,
    sockets: Vec<oneshot::Receiver<()>>,
    retirement: Option<Retirement<V>>,
}

struct Retirement<V> {
    outcome: V,
    cutoffs: Vec<oneshot::Sender<()>>,
}

impl<K, T, V> Default for EndpointWrites<K, T, V> {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
        }
    }
}

impl<T, V> Default for Writers<T, V> {
    fn default() -> Self {
        Self {
            frame: None,
            sockets: Vec::new(),
            retirement: None,
        }
    }
}

impl<K: Copy + Eq + Hash, T, V> EndpointWrites<K, T, V> {
    pub fn track_socket(&mut self, key: K, drained: oneshot::Receiver<()>) {
        use oneshot::error::TryRecvError;
        let writers = self.entries.entry(key).or_default();
        assert!(writers.retirement.is_none());
        writers
            .sockets
            .retain_mut(|receipt| matches!(receipt.try_recv(), Err(TryRecvError::Empty)));
        writers.sockets.push(drained);
    }

    /// The engine offers at most one frame until it receives its disposition.
    pub fn track_frame(&mut self, key: K, ticket: T, completed: oneshot::Receiver<()>) {
        let writers = self.entries.entry(key).or_default();
        assert!(writers.retirement.is_none() && writers.frame.is_none());
        writers.frame = Some((ticket, completed));
    }

    pub fn frame_pending(&self, key: K) -> bool {
        self.entries
            .get(&key)
            .is_some_and(|writers| writers.frame.is_some())
    }

    pub fn retire(&mut self, key: K, outcome: V) {
        let writers = self.entries.entry(key).or_default();
        assert!(writers.retirement.is_none());
        // Dropping a pending frame receipt revokes it at the writer. Socket
        // settlement is still required, including after a partial frame.
        writers.frame = None;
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

    pub fn poll(
        &mut self,
        cx: &mut Context<'_>,
        mut live: impl FnMut(&T) -> bool,
        mut frame: impl FnMut(T, bool),
        mut retired: impl FnMut(K, V),
    ) -> bool {
        let mut progressed = false;
        let mut finished_frame = false;
        for (key, writers) in self.entries.extract_if(|_, writers| {
            if let Some((ticket, receipt)) = writers.frame.as_mut() {
                let accepted = match Pin::new(receipt).poll(cx) {
                    // A completed frame crossed the socket boundary before this poll.
                    Poll::Ready(result) => Some(result.is_ok()),
                    Poll::Pending => (!live(ticket)).then_some(false),
                };
                if let Some(accepted) = accepted
                    && let Some((ticket, _)) = writers.frame.take()
                {
                    frame(ticket, accepted);
                    finished_frame = true;
                }
            }
            // Socket closure is terminal even if the task dropped its sender.
            writers
                .sockets
                .retain_mut(|receipt| Pin::new(receipt).poll(cx).is_pending());
            writers.frame.is_none() && writers.sockets.is_empty()
        }) {
            if let Some(entry) = writers.retirement {
                retired(key, entry.outcome);
                for cutoff in entry.cutoffs {
                    let _ = cutoff.send(());
                }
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
        assert!(writes.poll(
            &mut cx,
            |_| false,
            |ticket, submitted| completions.push((ticket, submitted)),
            |key, outcome| assert_eq!((key, outcome), (1, "old")),
        ));
        assert_eq!(completions, [(7, true), (8, false)]);
        assert!(revoked.is_closed());
        assert_eq!(cutoff.try_recv(), Ok(()));
    }
}
