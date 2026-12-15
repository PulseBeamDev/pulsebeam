use super::*;
use tokio::io::AsyncWriteExt;

#[tokio::test]
async fn partial_io_null_frames_and_wire_order() {
    let (a, b) = tokio::io::duplex(1);
    let mut writer = Writer::new(a, 65535).unwrap();
    let mut reader = Reader::new(b, 65535);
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
                let mut old = Writer::new(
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
                                let Poll::Ready(Err(error)) = send.as_mut().poll(&mut cx) else {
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
                let mut replacement = Writer::new(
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
    let (read, write) = tokio::io::split(framed);
    let mut reader = Reader::new(read, 256);
    let mut writer = Writer::new(write, 256).unwrap();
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
    let mut reader = Reader::new(framed, 32);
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
    assert!(Writer::new(a, 65536).is_err());
    for (wire, kind) in [
        (&[0][..], io::ErrorKind::UnexpectedEof),
        (&[0, 2, 1][..], io::ErrorKind::UnexpectedEof),
        (&[0, 4][..], io::ErrorKind::InvalidData),
    ] {
        let (mut raw, framed) = tokio::io::duplex(32);
        let mut reader = Reader::new(framed, 3);
        raw.write_all(wire).await.unwrap();
        drop(raw);
        assert_eq!(reader.recv().await.unwrap_err().kind(), kind);
        assert!(reader.recv().await.unwrap().is_none());
    }
    let (a, mut b) = tokio::io::duplex(8);
    let mut writer = Writer::new(a, 3).unwrap();
    assert_eq!(
        writer.send(b"long").await.unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );
    writer.send(b"ok").await.unwrap();
    let mut wire = [0; 4];
    b.read_exact(&mut wire).await.unwrap();
    assert_eq!(&wire, b"\0\x02ok");
}
