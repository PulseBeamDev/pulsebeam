//! Host network simulation, outside the reusable UDP I/O crate.
use super::{ReceiveTime, UdpMode, bound_udp::ReuseportMember, shaper};
use pulsebeam_udp::{
    Capabilities, SendDatagram,
    simulation::{Interfaces, Io, Metadata, Readiness},
};
use std::task::{Context, Poll};
use std::{io, net::SocketAddr, rc::Rc};

type Arrival = (Vec<u8>, SocketAddr, SocketAddr, ReceiveTime);
struct Network {
    socket: Rc<Interfaces>,
    shaper: shaper::Shaper,
    wake: Rc<tokio::sync::Notify>,
}

impl Drop for Network {
    fn drop(&mut self) {
        self.wake.notify_one();
    }
}

pub(super) struct HostIo {
    member: ReuseportMember,
    mode: UdpMode,
    pending: Option<Arrival>,
    network: Rc<Network>,
}

impl HostIo {
    pub(super) fn new(socket: Rc<Interfaces>, member: ReuseportMember, mode: UdpMode) -> Self {
        Self {
            member,
            mode,
            pending: None,
            network: Network::new(socket, None),
        }
    }
}

impl Network {
    fn new(socket: Rc<Interfaces>, directed: Option<SocketAddr>) -> Rc<Self> {
        let network = Rc::new(Self {
            socket,
            shaper: shaper::Shaper::default(),
            wake: Rc::new(tokio::sync::Notify::new()),
        });
        let weak = Rc::downgrade(&network);
        tokio::task::spawn_local(async move {
            loop {
                let (release, wake) = match weak.upgrade() {
                    Some(network) => (network.shaper.next_release(), network.wake.clone()),
                    None => break,
                };
                tokio::select! {
                    () = wake.notified() => {}
                    () = async {
                        match release {
                            Some(at) => tokio::time::sleep_until(at).await,
                            None => std::future::pending().await,
                        }
                    } => {}
                }
                let Some(network) = weak.upgrade() else { break };
                let mut shaper = network.shaper.clone();
                for (destination, payload) in shaper.drain_due(tokio::time::Instant::now()) {
                    if let Some(source) = directed {
                        let _ = send_directed(&network.socket, source, destination, &payload);
                    } else if !shaper.should_drop_packet(destination.ip()) {
                        // Host link duplication is sampled only for pass-through sends.
                        let _ = network.socket.try_send_to(&payload, destination);
                    }
                }
            }
        });
        network
    }
}

pub async fn bind_directed_udp_socket(
    options: pulsebeam_udp::BindOptions,
) -> io::Result<pulsebeam_udp::BoundUdpSocket> {
    if options.local_addr.ip().is_unspecified()
        || options.reuse_port
        || options.mode == pulsebeam_udp::Mode::Batch
    {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let socket = Interfaces::bind(options.local_addr).await?;
    let local_addr = socket.local_addr();
    let direct = DirectedIo {
        network: Network::new(Rc::new(socket), Some(local_addr)),
    };
    pulsebeam_udp::simulation::from_io(options, Box::new(direct))
}

struct DirectedIo {
    network: Rc<Network>,
}

impl Io for DirectedIo {
    fn local_addr(&self) -> SocketAddr {
        self.network.socket.local_addr()
    }

    fn capabilities(&self) -> Capabilities {
        self.network.socket.capabilities()
    }

    fn poll_readable(&self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.network.socket.poll_readable(cx)
    }

    fn writable(&self) -> Readiness<'_> {
        self.network.socket.writable()
    }

    fn receive(&mut self, payload: &mut [u8]) -> io::Result<Metadata> {
        self.network.socket.try_recv(payload)
    }

    fn submit(&mut self, entry: &SendDatagram<'_>) -> io::Result<()> {
        let mut shaper = self.network.shaper.clone();
        match shaper.offer_directed(
            tokio::time::Instant::now(),
            self.local_addr(),
            entry.destination,
            entry.payload,
        ) {
            shaper::Shaped::PassThrough => send_directed(
                &self.network.socket,
                self.local_addr(),
                entry.destination,
                entry.payload,
            ),
            shaper::Shaped::Absorbed => {
                self.network.wake.notify_one();
                Ok(())
            }
        }
    }
}

fn send_directed(
    socket: &Interfaces,
    source: SocketAddr,
    destination: SocketAddr,
    payload: &[u8],
) -> io::Result<()> {
    socket.try_send_to(payload, destination)?;
    shaper::record_directed_udp(source, destination, payload);
    Ok(())
}

fn offer(
    socket: &Interfaces,
    shaper: &mut shaper::Shaper,
    source: SocketAddr,
    destination: SocketAddr,
    payload: &[u8],
) {
    let now = tokio::time::Instant::now();
    if let shaper::Shaped::PassThrough = shaper.offer_directed(now, source, destination, payload)
        && let shaper::Shaped::PassThrough = shaper.offer(now, destination, payload)
    {
        deliver(socket, shaper, destination, payload);
    }
}

fn deliver(
    socket: &Interfaces,
    shaper: &mut shaper::Shaper,
    destination: SocketAddr,
    payload: &[u8],
) {
    // These are post-admission network effects. They must not change the I/O
    // report for an entry already admitted to the bounded simulated device.
    if shaper.should_drop_packet(destination.ip()) {
        return;
    }
    if shaper.should_duplicate_packet(destination.ip()) {
        let _ = socket.try_send_to(payload, destination);
    }
    let _ = socket.try_send_to(payload, destination);
}

impl Io for HostIo {
    fn local_addr(&self) -> SocketAddr {
        self.network.socket.local_addr()
    }
    fn capabilities(&self) -> Capabilities {
        let batch = self.mode == UdpMode::Batch;
        Capabilities {
            max_batch_messages: if batch { pulsebeam_udp::BATCH_SIZE } else { 1 },
            gro: batch,
            max_gso_segments: if batch {
                pulsebeam_udp::MAX_GSO_SEGMENTS
            } else {
                1
            },
        }
    }
    fn poll_readable(&self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.pending.is_some() {
            Poll::Ready(Ok(()))
        } else {
            self.member.poll_readable(cx)
        }
    }
    fn writable(&self) -> Readiness<'_> {
        Box::pin(std::future::ready(Ok(())))
    }
    fn receive(&mut self, payload: &mut [u8]) -> io::Result<Metadata> {
        let (bytes, source, destination, received_at) = self
            .pending
            .take()
            .map_or_else(|| self.member.try_recv(), Ok)?;
        let stride = bytes.len().max(1);
        let mut len = bytes.len();
        if let Some(target) = payload.get_mut(..len) {
            target.copy_from_slice(&bytes);
        }
        if self.capabilities().gro
            && shaper::gro_enabled(destination.ip())
            && !bytes.is_empty()
            && len <= payload.len()
        {
            for _ in 1..pulsebeam_udp::MAX_GSO_SEGMENTS {
                let next = match self.member.try_recv() {
                    Ok(next) => next,
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                    Err(error) => return Err(error),
                };
                if next.1 != source
                    || next.2 != destination
                    || next.3 != received_at
                    || next.0.is_empty()
                    || next.0.len() > stride
                    || len.saturating_add(next.0.len()) > payload.len()
                {
                    self.pending = Some(next);
                    break;
                }
                let end = len.saturating_add(next.0.len());
                if let Some(target) = payload.get_mut(len..end) {
                    target.copy_from_slice(&next.0);
                }
                len = end;
                if next.0.len() < stride {
                    break;
                }
            }
            let count = len.div_ceil(stride);
            if count > 1 {
                shaper::record_gro_batch(destination.ip(), count);
            }
        }
        Ok(Metadata {
            source,
            destination,
            len,
            stride,
            received_at,
            ecn: None,
        })
    }
    fn submit_from(
        &mut self,
        entry: &SendDatagram<'_>,
        source: std::net::IpAddr,
    ) -> io::Result<()> {
        if self.network.socket.source_for(entry.destination.ip())?.ip() != source {
            return Err(io::ErrorKind::Unsupported.into());
        }
        self.submit(entry)
    }

    fn submit(&mut self, entry: &SendDatagram<'_>) -> io::Result<()> {
        let source = self.network.socket.source_for(entry.destination.ip())?;
        let stride = entry.gso_segment_size.map_or_else(
            || entry.payload.len().max(1),
            |size| usize::from(size.get()),
        );
        let segments = entry.payload.len().max(1).div_ceil(stride);
        if segments > 1 {
            shaper::record_gso_batch(entry.destination.ip(), segments);
        }
        let mut shaper = self.network.shaper.clone();
        if entry.payload.is_empty() {
            offer(
                &self.network.socket,
                &mut shaper,
                source,
                entry.destination,
                &[],
            );
        }
        for payload in entry.payload.chunks(stride) {
            offer(
                &self.network.socket,
                &mut shaper,
                source,
                entry.destination,
                payload,
            );
        }
        if !shaper.is_empty() {
            self.network.wake.notify_one();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pulsebeam_sim_net::{Config, Driver};
    use pulsebeam_udp::{SendDatagram, SendStop};
    use std::{
        cell::RefCell,
        net::{IpAddr, Ipv4Addr},
    };

    const V4: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1));
    fn run(
        ip: IpAddr,
        task: impl Future<Output = pulsebeam_sim_net::Result> + 'static,
    ) -> pulsebeam_sim_net::Result {
        let mut sim = Driver::new(Config::default(), [(ip, None)])?;
        sim.start(ip, task)?;
        sim.run()
    }

    #[test]
    fn wildcard_destination_metadata_is_independent_of_advertisement() {
        for host_ip in [V4, "2001:db8::1".parse().unwrap()] {
            run(host_ip, async move {
                let (wildcard, loopback): (SocketAddr, std::net::IpAddr) = if host_ip.is_ipv4() {
                    ("0.0.0.0:0".parse().unwrap(), "127.0.0.1".parse().unwrap())
                } else {
                    ("[::]:0".parse().unwrap(), "::1".parse().unwrap())
                };
                let advertised = "198.51.100.19:9999".parse().unwrap();
                let mut receiver =
                    super::super::bind_udp_socket(wildcard, UdpMode::Batch, Some(advertised), 0)
                        .await?
                        .activate()?;
                assert!(receiver.local_addr().ip().is_unspecified());
                let bind = receiver.local_addr();
                let member = || super::super::bind_udp_socket(bind, UdpMode::Batch, None, 1);
                let mut sibling = member().await?.activate()?;
                let sender = Interfaces::bind(wildcard).await?;
                for (index, ip, size) in [(0, host_ip, 7), (1, loopback, 2048)] {
                    let destination = SocketAddr::new(ip, receiver.local_addr().port());
                    let payload = vec![7; size];
                    let source = sender.source_for(ip)?;
                    assert!(super::super::install_steering_flow(
                        source,
                        destination,
                        index
                    ));
                    sender.try_send_to(&payload, destination)?;
                    let selected = if index == 0 {
                        &mut receiver
                    } else {
                        &mut sibling
                    };
                    selected.readable().await?;
                    let batch = selected.try_recv_batch()?;
                    let datagram = batch.iter().next().unwrap();
                    assert_eq!(datagram.payload, payload.as_slice());
                    assert_eq!(datagram.source.ip(), ip);
                    assert_eq!(datagram.destination, destination);
                    assert_ne!(datagram.destination, advertised);
                }
                drop(sibling);
                let destination = SocketAddr::new(host_ip, bind.port());
                assert!(!super::super::install_steering_flow(
                    sender.source_for(host_ip)?,
                    destination,
                    1
                ));
                drop(member().await?);
                drop(receiver);
                // No task poll between cancellation and rebinding both interfaces.
                drop(Interfaces::bind(bind).await?);
                Ok(())
            })
            .unwrap();
        }
    }

    #[test]
    fn empty_datagrams_apply_network_loss_after_device_admission() {
        let destination: SocketAddr = "198.18.0.42:9000".parse().unwrap();
        shaper::set_loss(destination.ip(), shaper::Loss::Independent(1.0));
        let dropped = shaper::stats(destination.ip()).dropped_loss;
        run(V4, async move {
            let mut socket = super::super::bind_udp_socket(
                "0.0.0.0:0".parse().unwrap(),
                UdpMode::Batch,
                None,
                0,
            )
            .await?
            .activate()?;
            let entries = [SendDatagram {
                destination,
                payload: &[],
                gso_segment_size: None,
            }; pulsebeam_udp::BATCH_SIZE];
            let report = socket.try_send_batch(&entries);
            assert_eq!(report.accepted, entries.len());
            assert!(report.stop.is_none());
            socket.writable().await?;
            assert_eq!(
                shaper::stats(destination.ip()).dropped_loss,
                dropped + entries.len() as u64
            );
            assert_eq!(socket.counters().submitted_bytes, 0);
            Ok(())
        })
        .unwrap();
        shaper::set_loss(destination.ip(), shaper::Loss::Independent(0.0));
    }

    #[test]
    fn directed_bottleneck_charges_only_the_configured_tuple() {
        use std::time::Duration;
        run(V4, async {
            let bind = || {
                bind_directed_udp_socket(pulsebeam_udp::BindOptions::new(
                    "127.0.0.1:0".parse().unwrap(),
                ))
            };
            let mut from = bind().await?.activate()?;
            let mut to = bind().await?.activate()?;
            let mut other = bind().await?.activate()?;
            let (source, destination, sibling) =
                (from.local_addr(), to.local_addr(), other.local_addr());
            let observed = Rc::new(RefCell::new(Vec::new()));
            let capture = observed.clone();
            let _observation = shaper::observe_directed_udp(move |from, to, payload| {
                capture.borrow_mut().push((from, to, payload.len()));
            });
            let before = shaper::directed_stats(source, destination);
            shaper::set_directed_capacity(
                source,
                destination,
                shaper::Capacity::Fixed(8_000),
                Duration::ZERO,
            );
            let packet = |destination| SendDatagram {
                destination,
                payload: b"1234567890",
                gso_segment_size: None,
            };
            assert_eq!(
                from.try_send_batch(&[packet(destination), packet(destination), packet(sibling)])
                    .accepted,
                3
            );
            assert_eq!(
                to.try_send_batch(&[packet(source), packet(source)])
                    .accepted,
                2
            );
            let stats = shaper::directed_stats(source, destination);
            assert_eq!(stats.admitted_udp_bytes - before.admitted_udp_bytes, 10);
            assert_eq!(stats.dropped_overflow - before.dropped_overflow, 1);
            assert_eq!(
                shaper::directed_stats(destination, source).admitted_udp_bytes,
                0
            );
            assert_eq!(
                shaper::directed_stats(source, sibling).admitted_udp_bytes,
                0
            );
            for (socket, expected) in [
                (&mut from, destination),
                (&mut to, source),
                (&mut other, source),
            ] {
                tokio::time::timeout(Duration::from_secs(1), socket.readable()).await??;
                let batch = socket.try_recv_batch()?;
                let packet = batch.iter().next().expect("path delivered a packet");
                assert_eq!(packet.source, expected);
                assert_eq!(packet.payload, b"1234567890");
            }
            let mut sends = observed.take();
            sends.sort_unstable();
            let mut expected = [
                (source, destination, 10),
                (source, sibling, 10),
                (destination, source, 10),
                (destination, source, 10),
            ];
            expected.sort_unstable();
            assert_eq!(sends, expected);
            shaper::remove_directed_link(source, destination);
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn unsupported_family_is_rejected_before_device_admission() {
        for host_ip in [V4, "2001:db8::1".parse().unwrap()] {
            run(host_ip, async move {
                let local: SocketAddr = if host_ip.is_ipv4() {
                    "0.0.0.0:0"
                } else {
                    "[::]:0"
                }
                .parse()
                .unwrap();
                let mut socket = super::super::bind_udp_socket(local, UdpMode::Batch, None, 0)
                    .await?
                    .activate()?;
                let wrong_family = if local.is_ipv4() {
                    "[::1]:1234"
                } else {
                    "127.0.0.1:1234"
                };
                let invalid = SendDatagram {
                    destination: wrong_family.parse().unwrap(),
                    payload: b"invalid",
                    gso_segment_size: None,
                };
                let report = socket.try_send_batch(&[invalid]);
                assert_eq!(report.accepted, 0);
                assert!(
                    matches!(report.stop, Some(SendStop::Error(ref error)) if error.kind() == io::ErrorKind::InvalidInput)
                );
                assert_eq!(socket.counters().submitted_datagrams, 0);
                let valid = SendDatagram {
                    destination: SocketAddr::new(host_ip, socket.local_addr().port()),
                    payload: b"valid",
                    gso_segment_size: None,
                };
                let report = socket.try_send_batch(&[valid, invalid]);
                assert_eq!(report.accepted, 1);
                assert!(matches!(report.stop, Some(SendStop::Error(_))));
                assert_eq!(socket.counters().submitted_datagrams, 1);
                Ok(())
            }).unwrap();
        }
    }
}
