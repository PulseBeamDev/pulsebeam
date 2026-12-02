use std::{future::Future, io, time::Duration};

use crate::{
    sync::{CancellationToken, mpsc},
    time,
};

/// One owned payload for the current framed stream, not a replacement stream.
#[derive(Debug)]
pub struct WriteFrame<T> {
    payload: Vec<u8>,
    ticket: Option<T>,
}

impl<T> WriteFrame<T> {
    pub fn new(payload: Vec<u8>, ticket: Option<T>) -> Self {
        Self { payload, ticket }
    }

    pub fn payload(&self) -> &[u8] {
        &self.payload
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WriteOutcome {
    /// The complete header and payload were accepted by the local writer.
    Written,
    /// The frame was still queued when the stream retired.
    Cancelled,
    /// A started write did not finish. It may have emitted a prefix.
    Uncertain,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WriteCompletion<T> {
    pub ticket: T,
    pub outcome: WriteOutcome,
}

pub struct WriterExit<T> {
    pub result: io::Result<()>,
    /// Outcomes not published through the live completion path. The socket
    /// halves are already dropped when these and the close fence are returned.
    pub completions: Vec<WriteCompletion<T>>,
}

/// Drive one immutable stream incarnation. Cancellation, timeout, a failed
/// write, or completion backpressure retire the stream; a prefix is never
/// replayed. A live completion is reported before taking another frame.
pub async fn drive_writer<W, T: Copy>(
    mut writer: W,
    mut outgoing: mpsc::Receiver<WriteFrame<T>>,
    read: impl Future<Output = io::Result<()>>,
    cancel: &CancellationToken,
    stalled_io_timeout: Duration,
    mut send: impl AsyncFnMut(&mut W, &[u8]) -> io::Result<()>,
    mut report: impl FnMut(WriteCompletion<T>) -> bool,
) -> WriterExit<T> {
    let mut active = None;
    let result = {
        let write = async {
            while let Some(frame) = outgoing.recv().await {
                let stopped = cancel.is_cancelled();
                active = frame.ticket.map(|ticket| WriteCompletion {
                    ticket,
                    outcome: if stopped {
                        WriteOutcome::Cancelled
                    } else {
                        WriteOutcome::Uncertain
                    },
                });
                if stopped {
                    break;
                }
                match time::timeout(stalled_io_timeout, send(&mut writer, &frame.payload)).await {
                    Ok(result) => result?,
                    Err(error) => return Err(io::Error::new(io::ErrorKind::TimedOut, error)),
                }
                if let Some(completion) = active.as_mut() {
                    completion.outcome = WriteOutcome::Written;
                    if !report(*completion) {
                        return Err(io::Error::other(
                            "TCP write completion inbox full or closed",
                        ));
                    }
                }
                active = None;
            }
            Ok(())
        };
        tokio::select! {
            biased;
            () = cancel.cancelled() => Ok(()),
            result = read => result,
            result = write => result,
        }
    };
    drop(writer);
    outgoing.close();
    let mut completions = Vec::new();
    completions.extend(active);
    while let Ok(frame) = outgoing.try_recv() {
        if let Some(ticket) = frame.ticket {
            completions.push(WriteCompletion {
                ticket,
                outcome: WriteOutcome::Cancelled,
            });
        }
    }
    WriterExit {
        result,
        completions,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        cell::Cell,
        future::{pending, poll_fn},
        pin::pin,
        task::Poll,
    };

    struct SocketHalf<'a>(&'a Cell<bool>);

    impl Drop for SocketHalf<'_> {
        fn drop(&mut self) {
            self.0.set(true);
        }
    }

    #[tokio::test]
    async fn completion_backpressure_closes_without_losing_a_known_write() {
        let (tx, rx) = mpsc::channel(2);
        for ticket in [1, 2] {
            assert!(
                tx.try_send(WriteFrame::new(vec![ticket], Some(ticket)))
                    .is_ok()
            );
        }
        let closed = Cell::new(false);
        let attempts = Cell::new(0);
        let exit = drive_writer(
            SocketHalf(&closed),
            rx,
            pending(),
            &CancellationToken::new(),
            Duration::from_secs(1),
            async |_: &mut SocketHalf<'_>, packet| {
                assert_eq!(packet, [1]);
                attempts.set(1);
                Ok(())
            },
            |completion| {
                assert_eq!(
                    completion,
                    WriteCompletion {
                        ticket: 1,
                        outcome: WriteOutcome::Written
                    }
                );
                false
            },
        )
        .await;
        assert!(exit.result.is_err());
        assert!(closed.get());
        assert!(tx.is_closed());
        assert_eq!(attempts.get(), 1);
        assert_eq!(
            exit.completions,
            [
                WriteCompletion {
                    ticket: 1,
                    outcome: WriteOutcome::Written
                },
                WriteCompletion {
                    ticket: 2,
                    outcome: WriteOutcome::Cancelled
                },
            ]
        );
    }

    #[tokio::test]
    async fn cancelled_in_flight_frame_is_uncertain_not_replayed() {
        let (tx, rx) = mpsc::channel(2);
        for ticket in [1, 2] {
            assert!(
                tx.try_send(WriteFrame::new(vec![ticket], Some(ticket)))
                    .is_ok()
            );
        }
        let cancel = CancellationToken::new();
        let written = Cell::new(None);
        let write_closed = Cell::new(false);
        let read_closed = Cell::new(false);
        let read = SocketHalf(&read_closed);
        let mut driver = pin!(drive_writer(
            SocketHalf(&write_closed),
            rx,
            async move {
                let _read = read;
                pending().await
            },
            &cancel,
            Duration::from_secs(1),
            async |_: &mut SocketHalf<'_>, packet| {
                written.set(packet.first().copied());
                pending().await
            },
            |_| false,
        ));
        assert!(poll_fn(|cx| Poll::Ready(driver.as_mut().poll(cx).is_pending())).await);
        assert_eq!(written.get(), Some(1));
        cancel.cancel();
        let exit = driver.await;
        assert!(exit.result.is_ok());
        assert!(write_closed.get() && read_closed.get());
        assert!(tx.is_closed());
        assert_eq!(
            exit.completions,
            [
                WriteCompletion {
                    ticket: 1,
                    outcome: WriteOutcome::Uncertain
                },
                WriteCompletion {
                    ticket: 2,
                    outcome: WriteOutcome::Cancelled
                },
            ]
        );
    }
}
