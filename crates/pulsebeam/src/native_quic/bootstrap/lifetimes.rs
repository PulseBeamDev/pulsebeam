use std::{collections::BTreeMap, future::Future, io, num::NonZeroUsize, pin::pin, task::Context};

use pulsebeam_queue as mailbox;
use pulsebeam_runtime::rt::{RunnableJoin, RunnableJoins, RunnableRetirement, UdpDrainObserver};

use crate::native_quic::output::OutputFrontier;

use super::{ConnectionHandle, MAX_CONNECTIONS};

const EXIT_CAPACITY: NonZeroUsize = NonZeroUsize::new(MAX_CONNECTIONS).unwrap();
const EXIT_BUDGET: usize = 32;

pub(crate) struct RetiredAssociation(ConnectionHandle);

impl RetiredAssociation {
    pub(crate) fn handle(self) -> ConnectionHandle {
        self.0
    }
}

pub(crate) struct Associations {
    joins: RunnableJoins<ConnectionHandle>,
    active: BTreeMap<ConnectionHandle, OutputFrontier>,
    draining: BTreeMap<ConnectionHandle, UdpDrainObserver>,
    retired: mailbox::Sender<RetiredAssociation>,
}

impl Associations {
    pub(crate) fn new() -> (Self, mailbox::Receiver<RetiredAssociation>) {
        let (retired, exits) = mailbox::bounded(EXIT_CAPACITY);
        (
            Self {
                joins: RunnableJoins::default(),
                active: BTreeMap::new(),
                draining: BTreeMap::new(),
                retired,
            },
            exits,
        )
    }

    pub(crate) fn track(
        &mut self,
        handle: ConnectionHandle,
        join: RunnableJoin,
        output: OutputFrontier,
    ) {
        let previous = self.active.insert(handle, output);
        debug_assert!(previous.is_none());
        self.joins.track(handle, join);
    }

    pub(crate) fn poll(&mut self, cx: &mut Context<'_>) -> io::Result<bool> {
        for _ in 0..EXIT_BUDGET {
            let Some((handle, retirement)) = self.joins.try_recv() else {
                break;
            };
            match retirement {
                RunnableRetirement::Joined(Ok(())) => {}
                RunnableRetirement::Joined(Err(error)) => {
                    tracing::warn!(%error, "QUIC owner execution ended");
                }
                RunnableRetirement::Lost => {
                    return Err(io::Error::other("QUIC owner lost its retirement receipt"));
                }
            }
            let output = self
                .active
                .remove(&handle)
                .ok_or_else(|| io::Error::other("QUIC join has no matching association"))?;
            if let Some(observer) = output.fence() {
                self.draining.insert(handle, observer);
            } else {
                self.report(handle)?;
            }
        }
        let join_ready = pin!(self.joins.readable()).poll(cx).is_ready();
        let mut drained = arrayvec::ArrayVec::<_, EXIT_BUDGET>::new();
        for (&handle, observer) in &self.draining {
            if observer.is_lost() {
                return Err(io::Error::other(
                    "retiring QUIC writer lost its disposition",
                ));
            }
            if observer.poll_disposition(cx).is_ready() {
                if observer.is_lost() {
                    return Err(io::Error::other(
                        "retiring QUIC writer lost its disposition",
                    ));
                }
                drained.push(handle);
                if drained.is_full() {
                    break;
                }
            }
        }
        let drain_ready = drained.is_full();
        for handle in drained {
            self.draining.remove(&handle);
            self.report(handle)?;
        }
        Ok(join_ready || drain_ready)
    }

    fn report(&self, handle: ConnectionHandle) -> io::Result<()> {
        // Each queued exit still owns a listener credit in the Fabric adapter.
        // The native residence limit therefore also bounds unconsumed exits.
        match self.retired.try_send(RetiredAssociation(handle)) {
            Ok(()) | Err(mailbox::TrySendError::Closed(_)) => Ok(()),
            Err(mailbox::TrySendError::Full(_)) => {
                Err(io::Error::other("QUIC exit exceeded its residence credit"))
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn awaiting_output(&self, handle: ConnectionHandle) -> bool {
        self.draining.contains_key(&handle)
    }
}
