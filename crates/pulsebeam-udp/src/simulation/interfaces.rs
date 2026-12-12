use super::*;
use pulsebeam_sim_net::{current_ip, net::UdpSocket};
use std::{
    cell::Cell,
    net::{Ipv4Addr, Ipv6Addr},
};

thread_local! {
    static WATCH: Cell<Option<(SocketAddr, SocketAddr, usize)>> = const { Cell::new(None) };
}

/// Count successful socket reads on one directed tuple on the simulation thread.
pub struct ReadWatch(std::marker::PhantomData<std::rc::Rc<()>>);

impl ReadWatch {
    pub fn start(source: SocketAddr, destination: SocketAddr) -> io::Result<Self> {
        if WATCH.get().is_some() {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        WATCH.set(Some((source, destination, 0)));
        Ok(Self(std::marker::PhantomData))
    }

    pub fn count(&self) -> usize {
        WATCH.get().map_or(0, |(_, _, count)| count)
    }
}

impl Drop for ReadWatch {
    fn drop(&mut self) {
        WATCH.set(None);
    }
}

/// One logical socket. Each physical bind identifies an actual destination.
pub struct Interfaces {
    local: SocketAddr,
    primary: UdpSocket,
    loopback: Option<UdpSocket>,
    prefer_loopback: Cell<bool>,
}

impl Interfaces {
    pub async fn bind(mut local: SocketAddr) -> io::Result<Self> {
        let wildcard = local.ip().is_unspecified();
        let ip = if wildcard {
            current_ip()
                .filter(|ip| ip.is_ipv4() == local.is_ipv4())
                .ok_or(io::ErrorKind::AddrNotAvailable)?
        } else {
            local.ip()
        };
        let primary = UdpSocket::bind(SocketAddr::new(ip, local.port())).await?;
        local.set_port(primary.local_addr()?.port());
        let loopback = if wildcard {
            let ip = if local.is_ipv4() {
                IpAddr::V4(Ipv4Addr::LOCALHOST)
            } else {
                IpAddr::V6(Ipv6Addr::LOCALHOST)
            };
            Some(UdpSocket::bind(SocketAddr::new(ip, local.port())).await?)
        } else {
            None
        };
        Ok(Self {
            local,
            primary,
            loopback,
            prefer_loopback: Cell::new(false),
        })
    }

    fn route(&self, destination: IpAddr) -> io::Result<&UdpSocket> {
        if destination.is_ipv4() != self.local.is_ipv4() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        if destination.is_loopback()
            && let Some(socket) = &self.loopback
        {
            return Ok(socket);
        }
        Ok(&self.primary)
    }

    pub fn source_for(&self, destination: IpAddr) -> io::Result<SocketAddr> {
        self.route(destination)?.local_addr()
    }

    pub fn try_send_to(&self, payload: &[u8], destination: SocketAddr) -> io::Result<()> {
        let len = self
            .route(destination.ip())?
            .try_send_to(payload, destination)?;
        if len != payload.len() {
            return Err(io::ErrorKind::WriteZero.into());
        }
        Ok(())
    }

    fn sockets(&self) -> impl Iterator<Item = (bool, &UdpSocket)> {
        let first = self.prefer_loopback.get();
        [first, !first].into_iter().filter_map(|loopback| {
            let socket = if loopback {
                self.loopback.as_ref()?
            } else {
                &self.primary
            };
            Some((loopback, socket))
        })
    }

    pub fn try_recv(&self, payload: &mut [u8]) -> io::Result<Metadata> {
        for (loopback, socket) in self.sockets() {
            match socket.try_recv_from(payload) {
                Ok((len, source)) => {
                    self.prefer_loopback.set(!loopback);
                    let destination = socket.local_addr()?;
                    if let Some((from, to, count)) = WATCH.get()
                        && (source, destination) == (from, to)
                    {
                        WATCH.set(Some((from, to, count.saturating_add(1))));
                    }
                    return Ok(Metadata {
                        source,
                        destination,
                        len,
                        stride: len.max(1),
                        received_at: ReceiveTime::now(),
                        ecn: None,
                    });
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {}
                Err(err) => return Err(err),
            }
        }
        Err(io::ErrorKind::WouldBlock.into())
    }
}

impl Io for Interfaces {
    fn local_addr(&self) -> SocketAddr {
        self.local
    }
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            max_batch_messages: 1,
            gro: false,
            max_gso_segments: 1,
        }
    }
    fn poll_readable(&self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        for (_, socket) in self.sockets() {
            if let Poll::Ready(result) = socket.poll_recv_ready(cx) {
                return Poll::Ready(result);
            }
        }
        Poll::Pending
    }
    fn writable(&self) -> Readiness<'_> {
        Box::pin(self.primary.writable())
    }
    fn receive(&mut self, payload: &mut [u8]) -> io::Result<Metadata> {
        self.try_recv(payload)
    }
    fn submit_from(&mut self, entry: &SendDatagram<'_>, source: IpAddr) -> io::Result<()> {
        if self.source_for(entry.destination.ip())?.ip() != source {
            return Err(io::ErrorKind::Unsupported.into());
        }
        self.submit(entry)
    }
    fn submit(&mut self, entry: &SendDatagram<'_>) -> io::Result<()> {
        self.try_send_to(entry.payload, entry.destination)
    }
}
