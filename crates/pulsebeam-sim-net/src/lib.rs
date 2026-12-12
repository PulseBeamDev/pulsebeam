//! Socket and address ownership for deterministic, single-threaded simulations.

use std::{
    cell::Cell,
    collections::{BTreeMap, BTreeSet},
    io,
    net::IpAddr,
    rc::Rc,
};

pub use turmoil_net::shim::tokio::net;
use turmoil_net::{EnterGuard, HostId, KernelConfig, Net};

thread_local! {
    static CURRENT_IP: Cell<Option<IpAddr>> = const { Cell::new(None) };
}

pub fn current_ip() -> Option<IpAddr> {
    CURRENT_IP.get()
}

/// Hosts are registered before any socket is opened. Stable address order also
/// fixes the order in which the kernel drains simultaneous transmissions.
pub struct Network {
    guard: EnterGuard,
    hosts: BTreeMap<IpAddr, HostId>,
    names: Rc<BTreeMap<String, IpAddr>>,
}

impl Network {
    pub fn enter(
        interfaces: impl IntoIterator<Item = (IpAddr, Option<String>)>,
    ) -> io::Result<Self> {
        let mut net = Net::with_config(KernelConfig::default());
        let mut names = BTreeMap::new();
        let mut addresses = BTreeSet::new();
        for (ip, name) in interfaces {
            if ip.is_loopback() || ip.is_unspecified() || ip.is_multicast() {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            if !addresses.insert(ip) {
                return Err(io::ErrorKind::AddrInUse.into());
            }
            if let Some(name) = name {
                if name.is_empty() || name.parse::<IpAddr>().is_ok() {
                    return Err(io::ErrorKind::InvalidInput.into());
                }
                if names.insert(name, ip).is_some() {
                    return Err(io::ErrorKind::AlreadyExists.into());
                }
            }
        }
        let names = Rc::new(names);
        let resolver = Rc::clone(&names);
        net.set_resolver(move |name| resolver.get(name).copied());
        let hosts = addresses
            .into_iter()
            .map(|ip| (ip, net.add_host(ip)))
            .collect();
        Ok(Self {
            guard: net.enter(),
            hosts,
            names,
        })
    }

    pub fn lookup(&self, name: &str) -> Option<IpAddr> {
        self.names.get(name).copied()
    }

    pub fn select(&self, ip: IpAddr) -> io::Result<()> {
        let host = self.hosts.get(&ip).ok_or(io::ErrorKind::AddrNotAvailable)?;
        self.guard.set_current(*host);
        CURRENT_IP.set(Some(ip));
        Ok(())
    }
}

impl Drop for Network {
    fn drop(&mut self) {
        CURRENT_IP.set(None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use net::{TcpListener, TcpStream, UdpSocket};
    use std::{
        net::Ipv4Addr,
        pin::pin,
        task::{Context, Poll, Waker},
    };
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test(start_paused = true)]
    async fn registered_hosts_exchange_stream_and_datagram() -> io::Result<()> {
        tokio::time::timeout(std::time::Duration::from_secs(1), exchange()).await?
    }

    async fn exchange() -> io::Result<()> {
        let a = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1));
        let b = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 2));
        let network = Network::enter([(b, Some("server".into())), (a, None)])?;
        assert_eq!(network.lookup("server"), Some(b));
        assert_eq!(network.lookup("missing"), None);
        network.select(b)?;
        let listener = TcpListener::bind((b, 80)).await?;
        let udp = UdpSocket::bind((b, 80)).await?;
        network.select(a)?;
        let client = UdpSocket::bind((a, 80)).await?;
        client.send_to(b"udp", "server:80").await?;
        let mut connect = pin!(TcpStream::connect("server:80"));
        let mut packets = Vec::new();
        let mut stream = None;
        for _ in 0..16 {
            if let Poll::Ready(result) = connect
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
            {
                stream = Some(result?);
                break;
            }
            network.guard.egress_all(&mut packets);
            for packet in packets.drain(..) {
                network.guard.deliver(packet);
            }
        }
        let mut stream = stream.ok_or(io::ErrorKind::TimedOut)?;
        stream.write_all(b"tcp").await?;
        network.guard.egress_all(&mut packets);
        for packet in packets {
            network.guard.deliver(packet);
        }
        drop(stream);
        drop(client);
        network.select(b)?;
        let (mut received, peer) = listener.accept().await?;
        assert_eq!(peer.ip(), a);
        let mut bytes = [0; 3];
        received.read_exact(&mut bytes).await?;
        assert_eq!(&bytes, b"tcp");
        assert_eq!(udp.recv_from(&mut bytes).await?, (3, (a, 80).into()));
        assert_eq!(&bytes, b"udp");
        Ok(())
    }
}
