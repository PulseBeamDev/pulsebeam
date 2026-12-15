//! RFC 4571 framed I/O over any Tokio byte stream.
//!
//! This crate has no runtime, task, routing, authentication or queue policy.

#[allow(
    clippy::disallowed_types,
    reason = "standalone framing API transfers owned frames; it has no shard or shared-payload policy"
)]
use bytes::Bytes;
use std::{
    future::poll_fn,
    io,
    pin::Pin,
    task::{Context, Poll},
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, ReadHalf, WriteHalf};

/// A cancellation-safe, bounded RFC 4571 frame reader.
pub struct FrameReader<R> {
    io: R,
    max: usize,
    header: [u8; 2],
    header_read: usize,
    payload: Vec<u8>,
    payload_read: usize,
    ended: bool,
}

/// An RFC 4571 frame writer. Retire the stream if a send is cancelled or fails.
pub struct FrameWriter<W> {
    io: W,
    max: usize,
}

/// Split a stream into independent framed halves.
///
/// Rejects limits exceeding the unsigned 16-bit wire length.
#[allow(
    clippy::type_complexity,
    reason = "the return value exposes the independent standard Tokio read/write halves directly"
)]
pub fn split<T: AsyncRead + AsyncWrite + Unpin>(
    stream: T,
    max_frame_bytes: usize,
) -> io::Result<(FrameReader<ReadHalf<T>>, FrameWriter<WriteHalf<T>>)> {
    framed(tokio::io::split(stream), max_frame_bytes)
}

/// Frame already split halves, including socket-owned halves.
pub fn framed<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
    (read, write): (R, W),
    max_frame_bytes: usize,
) -> io::Result<(FrameReader<R>, FrameWriter<W>)> {
    let writer = FrameWriter::new(write, max_frame_bytes)?;
    Ok((
        FrameReader {
            io: read,
            max: max_frame_bytes,
            header: [0; 2],
            header_read: 0,
            payload: Vec::new(),
            payload_read: 0,
            ended: false,
        },
        writer,
    ))
}

#[allow(
    clippy::disallowed_types,
    reason = "each Bytes allocation is transferred to the caller, never cloned or shared here"
)]
impl<R: AsyncRead + Unpin> FrameReader<R> {
    /// Whether an incomplete frame has consumed any stream bytes.
    /// Callers can use this to distinguish an idle peer from a stalled frame.
    pub fn is_partial(&self) -> bool {
        self.header_read != 0
    }

    /// Receive a complete frame. `None` is clean EOF; an empty frame is legal.
    ///
    /// Partial headers/payloads at EOF are errors. Invalid lengths are rejected
    /// before allocation. After an error the reader is terminal.
    pub async fn recv(&mut self) -> io::Result<Option<Bytes>> {
        if self.ended {
            return Ok(None);
        }
        let result = self.recv_inner().await;
        if result.is_err() || matches!(result, Ok(None)) {
            self.ended = true;
        }
        result
    }

    async fn recv_inner(&mut self) -> io::Result<Option<Bytes>> {
        while self.header_read < 2 {
            let remaining = self
                .header
                .get_mut(self.header_read..)
                .ok_or(io::ErrorKind::InvalidData)?;
            let n = self.io.read(remaining).await?;
            if n == 0 {
                return if self.header_read == 0 {
                    Ok(None)
                } else {
                    Err(io::ErrorKind::UnexpectedEof.into())
                };
            }
            self.header_read = self
                .header_read
                .checked_add(n)
                .ok_or(io::ErrorKind::InvalidData)?;
            if self.header_read == 2 {
                let len = usize::from(u16::from_be_bytes(self.header));
                if len > self.max {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "RFC 4571 frame exceeds limit",
                    ));
                }
                self.payload.resize(len, 0);
            }
        }
        while self.payload_read < self.payload.len() {
            let remaining = self
                .payload
                .get_mut(self.payload_read..)
                .ok_or(io::ErrorKind::InvalidData)?;
            let n = self.io.read(remaining).await?;
            if n == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            self.payload_read = self
                .payload_read
                .checked_add(n)
                .ok_or(io::ErrorKind::InvalidData)?;
        }
        self.header_read = 0;
        self.payload_read = 0;
        Ok(Some(Bytes::from(std::mem::take(&mut self.payload))))
    }
}

impl<W: AsyncWrite + Unpin> FrameWriter<W> {
    pub fn new(io: W, max: usize) -> io::Result<Self> {
        if max > usize::from(u16::MAX) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "RFC 4571 limit exceeds u16",
            ));
        }
        Ok(Self { io, max })
    }

    /// Write one complete frame, preserving FIFO order across completed sends.
    ///
    /// Cancellation or an I/O error can leave a partial frame on the wire. The
    /// caller must retire the stream, never retry or send another frame on it.
    pub async fn send(&mut self, packet: &[u8]) -> io::Result<()> {
        self.send_checked(packet, |_| true).await.map(|_| ())
    }

    /// Check permission before each underlying write. `Ok(false)` means no bytes
    /// were written and the next frame may proceed. Any error requires retirement.
    pub async fn send_checked(
        &mut self,
        packet: &[u8],
        mut allowed: impl FnMut(&mut Context<'_>) -> bool,
    ) -> io::Result<bool> {
        let len = u16::try_from(packet.len())
            .ok()
            .filter(|_| packet.len() <= self.max)
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "RFC 4571 frame exceeds limit")
            })?;
        let mut started = false;
        for mut remaining in [len.to_be_bytes().as_slice(), packet] {
            while !remaining.is_empty() {
                let Some(written) = poll_fn(|cx| {
                    if !allowed(cx) {
                        return Poll::Ready(Ok(None));
                    }
                    Pin::new(&mut self.io)
                        .poll_write(cx, remaining)
                        .map_ok(Some)
                })
                .await?
                else {
                    return if started {
                        Err(io::ErrorKind::PermissionDenied.into())
                    } else {
                        Ok(false)
                    };
                };
                started = true;
                if written == 0 {
                    return Err(io::ErrorKind::WriteZero.into());
                }
                remaining = remaining.get(written..).ok_or(io::ErrorKind::InvalidData)?;
            }
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    #[tokio::test]
    async fn partial_io_null_frames_and_wire_order() {
        let (a, b) = tokio::io::duplex(1);
        let (_, mut writer) = split(a, 65535).unwrap();
        let (mut reader, _) = split(b, 65535).unwrap();
        let payload = vec![42; 65535];
        let send = async {
            writer.send(&[]).await.unwrap();
            writer.send(b"abc").await.unwrap();
            writer.send(&payload).await.unwrap();
            drop(writer);
        };
        let recv = async {
            assert!(reader.recv().await.unwrap().unwrap().is_empty());
            assert_eq!(&reader.recv().await.unwrap().unwrap()[..], b"abc");
            assert_eq!(reader.recv().await.unwrap().unwrap(), payload);
            assert!(reader.recv().await.unwrap().is_none());
        };
        tokio::join!(send, recv);
    }

    #[test]
    fn every_small_write_split_preserves_or_discards_the_original_suffix() {
        use std::{
            cell::{Cell, RefCell},
            future::Future,
            pin::{Pin, pin},
            task::{Context, Poll, Waker},
        };
        use tokio::io::ReadBuf;

        #[derive(Clone, Copy, Debug)]
        enum WriteDisposition {
            Prefix(usize),
            Resume,
            Fail,
        }

        struct LocalStream<'a> {
            wire: &'a RefCell<Vec<u8>>,
            disposition: &'a Cell<WriteDisposition>,
            closed: &'a Cell<bool>,
        }

        impl Drop for LocalStream<'_> {
            fn drop(&mut self) {
                self.closed.set(true);
            }
        }

        impl AsyncRead for LocalStream<'_> {
            fn poll_read(
                self: Pin<&mut Self>,
                _: &mut Context<'_>,
                _: &mut ReadBuf<'_>,
            ) -> Poll<io::Result<()>> {
                Poll::Pending
            }
        }

        impl AsyncWrite for LocalStream<'_> {
            fn poll_write(
                self: Pin<&mut Self>,
                _: &mut Context<'_>,
                buf: &[u8],
            ) -> Poll<io::Result<usize>> {
                let n = match self.disposition.get() {
                    WriteDisposition::Prefix(0) => return Poll::Pending,
                    WriteDisposition::Prefix(left) => {
                        let n = left.min(buf.len());
                        self.disposition.set(WriteDisposition::Prefix(left - n));
                        n
                    }
                    WriteDisposition::Resume => buf.len(),
                    WriteDisposition::Fail => {
                        return Poll::Ready(Err(io::ErrorKind::BrokenPipe.into()));
                    }
                };
                self.wire.borrow_mut().extend_from_slice(&buf[..n]);
                Poll::Ready(Ok(n))
            }

            fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
                Poll::Ready(Ok(()))
            }

            fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
                Poll::Ready(Ok(()))
            }
        }

        #[derive(Clone, Copy, Debug)]
        enum Ending {
            Resume,
            Close,
            Revoke,
            Fail,
        }

        let mut cx = Context::from_waker(Waker::noop());
        // Raw RFC 4571 fixtures, deliberately not encoded or decoded by the test.
        for (packet, wire) in [
            (b"".as_slice(), b"\0\0".as_slice()),
            (b"abcde", b"\0\x05abcde"),
        ] {
            for cut in 0..=wire.len() {
                for ending in [Ending::Resume, Ending::Close, Ending::Revoke, Ending::Fail] {
                    if cut == wire.len() && matches!(ending, Ending::Revoke | Ending::Fail) {
                        continue; // A complete frame has no pending write to fail.
                    }
                    let old_wire = RefCell::new(Vec::new());
                    let old_closed = Cell::new(false);
                    let disposition = Cell::new(WriteDisposition::Prefix(cut));
                    let (_, mut old) = split(
                        LocalStream {
                            wire: &old_wire,
                            disposition: &disposition,
                            closed: &old_closed,
                        },
                        32,
                    )
                    .unwrap();
                    {
                        let mut send = pin!(old.send_checked(packet, |_| {
                            !matches!(ending, Ending::Revoke) || old_wire.borrow().len() != cut
                        }));
                        let first = send.as_mut().poll(&mut cx);
                        if matches!(ending, Ending::Revoke) && cut == 0 {
                            assert!(matches!(first, Poll::Ready(Ok(false))));
                        } else if matches!(ending, Ending::Revoke) {
                            let Poll::Ready(Err(error)) = first else {
                                panic!("authorization was not checked at byte {cut}");
                            };
                            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
                        } else if cut == wire.len() {
                            assert!(matches!(first, Poll::Ready(Ok(true))));
                        } else {
                            assert!(first.is_pending());
                        }
                        assert_eq!(*old_wire.borrow(), &wire[..cut]);
                        if cut < wire.len() {
                            match ending {
                                Ending::Resume => {
                                    disposition.set(WriteDisposition::Resume);
                                    assert!(matches!(
                                        send.as_mut().poll(&mut cx),
                                        Poll::Ready(Ok(true))
                                    ));
                                }
                                Ending::Close | Ending::Revoke => {} // Retire the writer below.
                                Ending::Fail => {
                                    disposition.set(WriteDisposition::Fail);
                                    let Poll::Ready(Err(error)) = send.as_mut().poll(&mut cx)
                                    else {
                                        panic!("expected local write failure at {cut}");
                                    };
                                    assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
                                }
                            }
                        }
                    }
                    drop(old);
                    assert!(old_closed.get());

                    let new_wire = RefCell::new(Vec::new());
                    let new_closed = Cell::new(false);
                    let new_disposition = Cell::new(WriteDisposition::Resume);
                    let (_, mut replacement) = split(
                        LocalStream {
                            wire: &new_wire,
                            disposition: &new_disposition,
                            closed: &new_closed,
                        },
                        32,
                    )
                    .unwrap();
                    assert!(matches!(
                        pin!(replacement.send(b"new")).poll(&mut cx),
                        Poll::Ready(Ok(()))
                    ));
                    assert_eq!(*new_wire.borrow(), b"\0\x03new");
                    let expected = if matches!(ending, Ending::Resume) {
                        wire
                    } else {
                        &wire[..cut]
                    };
                    assert_eq!(*old_wire.borrow(), expected, "{ending:?} at {cut}");
                }
            }
        }
    }

    #[tokio::test]
    async fn big_endian_and_coalesced_frames() {
        let (mut raw, framed) = tokio::io::duplex(1024);
        let (mut reader, mut writer) = split(framed, 256).unwrap();
        raw.write_all(&[0, 0, 0, 3, 1, 2, 3]).await.unwrap();
        assert!(reader.recv().await.unwrap().unwrap().is_empty());
        assert_eq!(&reader.recv().await.unwrap().unwrap()[..], &[1, 2, 3]);
        writer.send(&[7; 256]).await.unwrap();
        let mut wire = vec![0; 258];
        raw.read_exact(&mut wire).await.unwrap();
        assert_eq!(&wire[..2], &[1, 0]);
        assert_eq!(&wire[2..], &[7; 256]);
    }

    #[tokio::test]
    async fn cancelled_receive_preserves_partial_header_and_payload() {
        let (mut raw, framed) = tokio::io::duplex(32);
        let (mut reader, _) = split(framed, 32).unwrap();
        for part in [&[0][..], &[3, 1][..]] {
            raw.write_all(part).await.unwrap();
            tokio::select! {
                biased;
                result = reader.recv() => panic!("incomplete frame: {result:?}"),
                _ = std::future::ready(()) => {}
            }
        }
        assert!(reader.is_partial());
        raw.write_all(&[2, 3]).await.unwrap();
        assert_eq!(&reader.recv().await.unwrap().unwrap()[..], &[1, 2, 3]);
        assert!(!reader.is_partial());
    }

    #[tokio::test]
    async fn limits_and_truncated_eof_are_terminal() {
        let (a, _) = tokio::io::duplex(1);
        assert!(split(a, 65536).is_err());
        for (wire, kind) in [
            (&[0][..], io::ErrorKind::UnexpectedEof),
            (&[0, 2, 1][..], io::ErrorKind::UnexpectedEof),
            (&[0, 4][..], io::ErrorKind::InvalidData),
        ] {
            let (mut raw, framed) = tokio::io::duplex(32);
            let (mut reader, _) = split(framed, 3).unwrap();
            raw.write_all(wire).await.unwrap();
            drop(raw);
            assert_eq!(reader.recv().await.unwrap_err().kind(), kind);
            assert!(reader.recv().await.unwrap().is_none());
        }
        let (a, mut b) = tokio::io::duplex(8);
        let (_, mut writer) = split(a, 3).unwrap();
        assert_eq!(
            writer.send(b"long").await.unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        writer.send(b"ok").await.unwrap();
        let mut wire = [0; 4];
        b.read_exact(&mut wire).await.unwrap();
        assert_eq!(&wire, b"\0\x02ok");
    }
}
