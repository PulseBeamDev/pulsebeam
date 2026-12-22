//! TCP listeners, HTTP serving and RFC 4571 media framing.

use std::{
    future::{Future, poll_fn},
    io,
    net::{SocketAddr, SocketAddrV6},
    pin::Pin,
    task::{Context, Poll},
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite};

#[cfg(feature = "sim")]
use pulsebeam_sim_net::net as simulated;
#[cfg(feature = "sim")]
pub use simulated::{
    TcpStream,
    tcp::{OwnedReadHalf, OwnedWriteHalf},
};
#[cfg(not(feature = "sim"))]
pub use tokio::net::{
    TcpListener, TcpStream,
    tcp::{OwnedReadHalf, OwnedWriteHalf},
};

#[cfg(feature = "sim")]
pub struct TcpListener(simulated::TcpListener);

#[cfg(feature = "sim")]
impl TcpListener {
    pub async fn bind(addr: SocketAddr) -> io::Result<Self> {
        simulated::TcpListener::bind(addr).await.map(Self)
    }

    pub async fn accept(&self) -> io::Result<(TcpStream, SocketAddr)> {
        self.0.accept().await
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.0.local_addr()
    }
}

#[cfg(feature = "sim")]
impl axum::serve::Listener for TcpListener {
    type Io = TcpStream;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            match self.0.accept().await {
                Ok(connection) => return connection,
                Err(_) => tokio::task::yield_now().await,
            }
        }
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        self.0.local_addr()
    }
}

/// Connect from a particular interface without fixing the ephemeral port.
pub async fn connect_from(local: std::net::IpAddr, remote: SocketAddr) -> io::Result<TcpStream> {
    #[cfg(feature = "sim")]
    {
        if pulsebeam_sim_net::current_ip() != Some(local) {
            return Err(io::ErrorKind::AddrNotAvailable.into());
        }
        TcpStream::connect(remote).await
    }
    #[cfg(not(feature = "sim"))]
    {
        let socket = if local.is_ipv4() {
            tokio::net::TcpSocket::new_v4()?
        } else {
            tokio::net::TcpSocket::new_v6()?
        };
        socket.bind(SocketAddr::new(local, 0))?;
        socket.connect(remote).await
    }
}

/// Bind a reusable listener, preferring dual-stack IPv6 on native hosts.
pub async fn bind(addr: SocketAddr) -> io::Result<TcpListener> {
    #[cfg(feature = "sim")]
    return TcpListener::bind(addr).await;
    #[cfg(not(feature = "sim"))]
    bind_native(addr, false)
}

/// Bind an IPv6-only listener, including when listening on the wildcard address.
pub async fn bind_ipv6(addr: SocketAddrV6) -> io::Result<TcpListener> {
    if addr.ip().to_ipv4_mapped().is_some() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "IPv4-mapped addresses are not valid IPv6 listeners",
        ));
    }
    #[cfg(feature = "sim")]
    return TcpListener::bind(addr.into()).await;
    #[cfg(not(feature = "sim"))]
    bind_native(addr.into(), true)
}

#[cfg(not(feature = "sim"))]
fn bind_native(addr: SocketAddr, ipv6_only: bool) -> io::Result<TcpListener> {
    let socket = socket2::Socket::new(
        socket2::Domain::for_address(addr),
        socket2::Type::STREAM,
        Some(socket2::Protocol::TCP),
    )?;
    if addr.is_ipv6() {
        socket.set_only_v6(ipv6_only)?;
    }
    socket.set_nonblocking(true)?;
    socket.set_reuse_address(true)?;
    socket.bind(&addr.into())?;
    socket.listen(1024)?;
    TcpListener::from_std(socket.into())
}

/// A cancellation-safe, bounded RFC 4571 frame reader.
pub struct Reader<R> {
    io: R,
    max: usize,
    header: [u8; 2],
    header_read: usize,
    payload: Vec<u8>,
    payload_read: usize,
    ended: bool,
}

/// An RFC 4571 frame writer. Retire the stream if a send is cancelled or fails.
pub struct Writer<W> {
    io: W,
    max: usize,
}

/// Split a TCP flow into independent RFC 4571 halves with the same frame limit.
pub fn split(
    stream: TcpStream,
    max_frame_bytes: usize,
) -> io::Result<(Reader<OwnedReadHalf>, Writer<OwnedWriteHalf>)> {
    let (read, write) = stream.into_split();
    let writer = Writer::new(write, max_frame_bytes)?;
    Ok((Reader::new(read, max_frame_bytes), writer))
}

impl<R: AsyncRead + Unpin> Reader<R> {
    fn new(io: R, max: usize) -> Self {
        Self {
            io,
            max,
            header: [0; 2],
            header_read: 0,
            payload: Vec::new(),
            payload_read: 0,
            ended: false,
        }
    }

    /// Whether an incomplete frame has consumed any stream bytes.
    /// Callers can use this to distinguish an idle peer from a stalled frame.
    pub fn is_partial(&self) -> bool {
        self.header_read != 0
    }

    /// Receive a complete frame. `None` is clean EOF; an empty frame is legal.
    ///
    /// Partial headers/payloads at EOF are errors. Invalid lengths are rejected
    /// before allocation. After an error the reader is terminal.
    pub async fn recv(&mut self) -> io::Result<Option<Vec<u8>>> {
        if self.ended {
            return Ok(None);
        }
        let result = self.recv_inner().await;
        if result.is_err() || matches!(result, Ok(None)) {
            self.ended = true;
        }
        result
    }

    async fn recv_inner(&mut self) -> io::Result<Option<Vec<u8>>> {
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
        Ok(Some(std::mem::take(&mut self.payload)))
    }
}

impl<W: AsyncWrite + Unpin> Writer<W> {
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
mod framing_tests;

/// Serve an SFU-owned router until the supplied shutdown future resolves.
pub async fn serve_http(
    listener: TcpListener,
    router: axum::Router,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> io::Result<()> {
    axum::serve(listener, router)
        .with_graceful_shutdown(shutdown)
        .await
}

#[cfg(all(test, not(feature = "sim")))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn ipv6_only_listener_does_not_enable_ipv4_mapped_connections() {
        let listener = bind_ipv6("[::]:0".parse().unwrap()).await.unwrap();
        assert!(socket2::SockRef::from(&listener).only_v6().unwrap());
        let mapped = bind_ipv6("[::ffff:127.0.0.1]:0".parse().unwrap()).await;
        assert_eq!(mapped.unwrap_err().kind(), io::ErrorKind::InvalidInput);
    }
}
