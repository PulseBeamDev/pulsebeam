//! Kernel loopback witness for the production native client and shard ingress.

use std::{
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket as RelaySocket},
    num::{NonZeroU16, NonZeroU64},
    time::Duration,
};

use anyhow::{Context, Result, anyhow, ensure};
use pulsebeam_agent_quic::{
    data_bindings::FabricOffer,
    frame::Kind,
    quiche_driver::{OutputId, Submission},
    quiche_edge::dispatch::mint_placement,
    records::{Accepted, Admit, PacketFraming, encode_admit_result},
    transport::{
        NativeDatagram,
        client::{ClientTls, ClientTransport, admission::ClientAdmission},
        control::Write,
        framing::{Receiver, Sender, WHOLE_CAPACITY},
        server::ServerAssociation,
        server_tls::ServerTls,
        socket::{self, Flush},
    },
};
use pulsebeam_runtime::{
    net::{
        DatagramSubmission, OwnedUdpDatagram, TxDatagram, TxPath, UdpListener, UdpTxSlot, UdpWindow,
    },
    time::Instant,
};

use crate::{
    native_quic::bootstrap::{Aliases, Bootstrap, ConnectionHandle, Started},
    quic_routes::{QuicRoutes, Target},
    socket_ingress::SocketInput,
};

const AUTHORITY: &str = "edge.example";
const PAYLOAD_BYTES: usize = WHOLE_CAPACITY + 1;
const BINDING: NonZeroU16 = NonZeroU16::MIN;
const CONNECTION: [u8; 16] = [1; 16];

fn received_packet(
    datagram: NativeDatagram<'_>,
    receiver: &mut Receiver,
    now: Instant,
    expected: &[u8],
) -> bool {
    let NativeDatagram::Packet {
        binding: BINDING,
        wire,
    } = datagram
    else {
        return false;
    };
    receiver
        .receive(now.into_std(), wire)
        .is_ok_and(|complete| complete.is_some_and(|bytes| bytes.as_ref() == expected))
}

fn relay_socket(ip: IpAddr) -> io::Result<RelaySocket> {
    let socket = RelaySocket::bind(SocketAddr::new(ip, 0))?;
    socket.set_nonblocking(true)?;
    Ok(socket)
}

fn forward(from: &RelaySocket, via: &RelaySocket, to: SocketAddr) -> Result<()> {
    let mut bytes = [0; 2048];
    for _ in 0..16 {
        match from.recv_from(&mut bytes) {
            Ok((len, _)) => {
                let packet = bytes.get(..len).context("relay receive length")?;
                ensure!(via.send_to(packet, to)? == len);
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

fn stage_admission(peer: &mut ServerAssociation, now: Instant) -> Result<()> {
    if let Some(bytes) = peer
        .take_admit(now.into_std())
        .map_err(|e| anyhow!("{e:?}"))?
    {
        let admit = Admit::decode(&bytes).map_err(|e| anyhow!("{e:?}"))?;
        ensure!(admit.owner == "fixture-placement" && admit.token == "fixture-grant");
        let response = encode_admit_result(Ok(Accepted {
            connection: CONNECTION,
            fabric: admit.fabric,
            participant: "fixture",
            room: admit.room,
            capabilities: &[],
        }))
        .map_err(|e| anyhow!("{e:?}"))?;
        peer.offer_control(Kind::AdmitResult, &response)
            .map_err(|e| anyhow!("{e:?}"))?;
    }
    if matches!(
        peer.write_control(now.into_std())
            .map_err(|e| anyhow!("{e:?}"))?,
        Write::Admitted {
            kind: Kind::AdmitResult,
            ..
        }
    ) {
        ensure!(peer.finish_admission());
    }
    Ok(())
}

struct Echo {
    association: Option<ConnectionHandle>,
    receive: Receiver,
    send: Sender,
}

impl Echo {
    fn service(
        &mut self,
        handle: ConnectionHandle,
        peer: &mut ServerAssociation,
        now: Instant,
        payload: &[u8],
        received: &mut bool,
    ) -> Result<()> {
        ensure!(*self.association.get_or_insert(handle) == handle);
        if !peer.is_admitted() {
            stage_admission(peer, now)?;
        }
        if !peer.is_admitted() || !peer.application_ready() {
            return Ok(());
        }
        if !*received
            && peer
                .read_native_datagram(|data| received_packet(data, &mut self.receive, now, payload))
                == Some(Ok(true))
        {
            *received = true;
            self.send
                .start(now.into_std(), Box::from(payload))
                .map_err(|e| anyhow!("server start echo: {e:?}"))?;
        }
        if self.send.is_pending() {
            peer.offer_packet(&mut self.send, now.into_std())
                .map_err(|e| anyhow!("server packet admission: {e:?}"))?;
        }
        Ok(())
    }
}

async fn witness(ip: IpAddr) -> Result<()> {
    let identity = rcgen::generate_simple_self_signed(vec![AUTHORITY.into()])?;
    let roots = ClientTls::from_der([identity.cert.der()])?;
    let tls = ServerTls::from_der([identity.cert.der()], &identity.signing_key.serialize_der())?;
    let mut server = UdpListener::new(socket::bind(SocketAddr::new(ip, 0)).await?.activate()?);
    let mut socket = socket::bind(SocketAddr::new(ip, 0)).await?.activate()?;
    let relay = relay_socket(ip)?;
    let mut upstream = relay_socket(ip)?;
    let routes = QuicRoutes::new();
    let bootstrap = crate::socket_ingress::SocketAddress::prepare(std::num::NonZeroUsize::MIN)?;
    let now = Instant::now();
    let expires = now + Duration::from_secs(5);
    let cid = mint_placement()?;
    ensure!(routes.insert_placement(
        cid,
        bootstrap.clone(),
        crate::quic_routes::BootstrapId::new(std::num::NonZeroU64::MIN),
        expires,
        now
    ));
    let mut ingress = Bootstrap::new(&tls, bootstrap.key(), routes.clone())?;
    let mut association: Option<(
        ConnectionHandle,
        ServerAssociation<()>,
        Aliases,
        pulsebeam_runtime::rt::IngressInbox<SocketInput>,
    )> = None;
    let mut native_tx = UdpTxSlot::<OutputId>::default();
    let mut client = ClientTransport::connect(
        &roots,
        socket.local_addr(),
        relay.local_addr()?,
        AUTHORITY,
        cid,
    )
    .map_err(|e| anyhow!("client start: {e:?}"))?;
    let mut admission = Some(
        ClientAdmission::new(
            &Admit {
                attempt: NonZeroU64::MIN,
                fabric: FabricOffer::CURRENT,
                room: None,
                owner: "fixture-placement",
                token: "fixture-grant",
                successor: None,
            },
            expires.into_std(),
        )
        .map_err(|e| anyhow!("client admission: {e:?}"))?,
    );
    let framing = PacketFraming::negotiate(1).map_err(|e| anyhow!("packet framing: {e:?}"))?;
    let mut upload = Sender::new(framing, BINDING);
    let mut client_receive = Receiver::new(framing, BINDING);
    let mut echo = Echo {
        association: None,
        receive: Receiver::new(framing, BINDING),
        send: Sender::new(framing, BINDING),
    };

    // First change only the port seen by the server, then migrate the client socket too.
    for (phase, value) in [0x61, 0x62, 0x63].into_iter().enumerate() {
        if phase > 0 {
            upstream = relay_socket(ip)?;
        }
        if phase == 2 {
            let replacement = socket::bind(SocketAddr::new(ip, 0)).await?.activate()?;
            ensure!(replacement.local_addr() != socket.local_addr());
            client.rebind(replacement.local_addr())?;
            socket = replacement;
        }
        let local = socket.local_addr();
        let forwarded = upstream.local_addr()?;
        let payload = [value; PAYLOAD_BYTES];
        let (mut started, mut received, mut downloaded, mut selected) =
            (false, false, false, false);
        for _ in 0..1200 {
            let now = Instant::now();
            client.service_timer();
            if let Some(admitting) = &mut admission
                && let Some((accepted, _)) = admitting
                    .poll(client.connection(), now.into_std())
                    .map_err(|e| anyhow!("client admission: {e:?}"))?
            {
                ensure!(accepted.connection == CONNECTION);
                admission = None;
            }
            if admission.is_none() && !started {
                upload
                    .start(now.into_std(), Box::from(payload.as_slice()))
                    .map_err(|e| anyhow!("starting client packet: {e:?}"))?;
                started = true;
            }
            if upload.is_pending() {
                client
                    .offer_packet(&mut upload, now.into_std())
                    .map_err(|e| anyhow!("client packet admission: {e:?}"))?;
            }
            ensure!(client.flush(&mut socket)? != Flush::PathMtu);
            forward(&relay, &upstream, server.local_addr())?;
            match server.try_receive() {
                Ok(batch) => {
                    for datagram in batch.datagrams() {
                        let Some(target) = routes.resolve(datagram.payload, now) else {
                            continue;
                        };
                        match target.target {
                            Target::Live { .. } => {
                                if let Some((_, peer, aliases, _)) = &mut association {
                                    aliases.receive(
                                        peer,
                                        target.target,
                                        OwnedUdpDatagram::new(datagram),
                                        now,
                                    );
                                }
                            }
                            Target::Placement { .. } => {
                                if let Some(Started(handle, aliases, peer)) = ingress.receive(
                                    target.port.key(),
                                    target.target,
                                    datagram,
                                    now,
                                    association.is_none(),
                                ) {
                                    let inbox = aliases.binding().ingress().install_inbox()?;
                                    ensure!(aliases.publish_initial(now));
                                    association = Some((handle, *peer, aliases, inbox));
                                }
                            }
                        }
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => (),
                Err(error) => return Err(error.into()),
            }
            let mut writer = server.writer();
            ingress.flush_reply(now, |source, peer, payload| {
                writer.submit_from(source, peer, payload)
            })?;
            if let Some((handle, peer, aliases, _)) = &mut association {
                peer.tick(now.into_std());
                echo.service(*handle, peer, now, &payload, &mut received)?;
                selected = peer.published_route().peer == forwarded;
                aliases.maintain(peer, now);
                peer.prepare_output()?;
                let outcome = peer.submit_output(
                    |()| true,
                    |packet| {
                        native_tx.retain_output(Some(packet.id));
                        let outcome = native_tx.submit(
                            &mut writer,
                            now,
                            TxDatagram {
                                output: packet.id,
                                path: TxPath::from_tuple(packet.from, packet.to),
                                window: UdpWindow {
                                    send_at: Some(Instant::from_std(packet.at)),
                                    deadline: None,
                                },
                                payload: packet.payload,
                            },
                        );
                        let receipt = match &outcome {
                            Ok(DatagramSubmission::Submitted) => Submission::Submitted,
                            Ok(DatagramSubmission::Blocked) => Submission::Blocked,
                            _ => Submission::Failed,
                        };
                        (receipt, outcome)
                    },
                );
                ensure!(outcome.transpose()? != Some(DatagramSubmission::PathMtu));
            }
            forward(&upstream, &relay, local)?;
            match socket.try_recv_batch() {
                Ok(batch) => {
                    for datagram in batch.iter() {
                        client.receive(datagram);
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => (),
                Err(error) => return Err(error.into()),
            }
            downloaded |= client.read_native_datagram(|datagram| {
                received_packet(datagram, &mut client_receive, now, &payload)
            }) == Some(Ok(true));
            if downloaded && selected {
                break;
            }
            pulsebeam_runtime::time::sleep(Duration::from_millis(1)).await;
        }
        ensure!(
            received && downloaded && selected,
            "incomplete QUIC echo or path validation for {ip}, phase {phase}: received={received}, downloaded={downloaded}, selected={selected}"
        );
    }
    Ok(())
}

#[pulsebeam_runtime::test(crate = "pulsebeam_runtime::__harness")]
async fn native_quic_kernel_v4_v6_preserve_association_on_rebind() -> Result<()> {
    witness(Ipv4Addr::LOCALHOST.into()).await?;
    witness(Ipv6Addr::LOCALHOST.into()).await
}
