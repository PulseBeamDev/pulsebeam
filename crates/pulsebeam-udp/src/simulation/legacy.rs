use super::*;
use std::{cell::RefCell, rc::Rc};

impl Interfaces {
    pub async fn bind(requested: SocketAddr) -> io::Result<Self> {
        // Turmoil names the one external interface by its wildcard address.
        let external = requested.ip() == turmoil::current_ip() && !requested.ip().is_loopback();
        let interface = if external {
            let ip = match requested.ip() {
                std::net::IpAddr::V4(_) => std::net::Ipv4Addr::UNSPECIFIED.into(),
                std::net::IpAddr::V6(_) => std::net::Ipv6Addr::UNSPECIFIED.into(),
            };
            SocketAddr::new(ip, requested.port())
        } else {
            requested
        };
        let socket = turmoil::net::UdpSocket::bind(interface).await?;
        let mut local_addr = socket.local_addr()?;
        if external {
            local_addr.set_ip(requested.ip());
        }
        Ok(Self {
            socket: Rc::new(socket),
            local_addr,
            readiness: RefCell::new(None),
        })
    }
    pub fn source_for(&self, destination: IpAddr) -> io::Result<SocketAddr> {
        if destination.is_ipv4() != self.local_addr.is_ipv4() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let ip = if destination.is_loopback() {
            destination
        } else if self.local_addr.ip().is_unspecified() {
            turmoil::current_ip()
        } else {
            self.local_addr.ip()
        };
        Ok(SocketAddr::new(ip, self.local_addr.port()))
    }
    pub fn try_recv(&self, payload: &mut [u8]) -> io::Result<Metadata> {
        let (len, source, destination) = self.socket.try_recv_from_with_destination(payload)?;
        Ok(Metadata {
            source,
            destination,
            len,
            stride: len.max(1),
            received_at: ReceiveTime::now(),
            ecn: None,
        })
    }
    pub fn try_send_to(&self, payload: &[u8], destination: SocketAddr) -> io::Result<()> {
        self.socket.try_send_to(payload, destination).map(|_| ())
    }
}

pub struct Interfaces {
    socket: Rc<turmoil::net::UdpSocket>,
    local_addr: SocketAddr,
    readiness: RefCell<Option<Readiness<'static>>>,
}
impl Io for Interfaces {
    fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            max_batch_messages: 1,
            gro: false,
            max_gso_segments: 1,
        }
    }
    fn poll_readable(&self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let mut readiness = self.readiness.borrow_mut();
        let wait = readiness.get_or_insert_with(|| {
            let socket = self.socket.clone();
            Box::pin(async move { socket.readable().await })
        });
        let result = wait.as_mut().poll(cx);
        if result.is_ready() {
            *readiness = None;
        }
        result
    }
    fn writable(&self) -> Readiness<'_> {
        Box::pin(self.socket.writable())
    }
    fn receive(&mut self, payload: &mut [u8]) -> io::Result<Metadata> {
        self.try_recv(payload)
    }
    fn submit(&mut self, entry: &SendDatagram<'_>) -> io::Result<()> {
        self.socket
            .try_send_to(entry.payload, entry.destination)
            .map(|_| ())
    }
}
