//! Kernel loopback witness for the Native QUIC engine and UDP host.

use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    num::{NonZeroU16, NonZeroU64},
    time::{Duration, SystemTime},
};

use anyhow::{Context, Result, anyhow, ensure};
use pulsebeam_agent_quic::{
    data_bindings::FabricOffer,
    frame::Kind,
    quiche_driver::Submission,
    records::{Admit, PacketFraming, encode_admit_result},
    transport::{
        NativeDatagram, ServerTls,
        client::{ClientTls, ClientTransport, admission::ClientAdmission},
        control::Write,
        framing::{Receiver, Sender, WHOLE_CAPACITY},
        routing,
        socket::bind,
    },
};
use pulsebeam_runtime::{rt::EndpointSchedule, time::Instant};

use crate::shard::quic::{
    SendScope,
    ingress::{Ingress, Phase},
};

const AUTHORITY: &str = "edge.example";
const BINDING: NonZeroU16 = NonZeroU16::MIN;
const PAYLOAD_BYTES: usize = WHOLE_CAPACITY + 1;

fn received(
    data: NativeDatagram<'_>,
    receiver: &mut Receiver,
    now: Instant,
    expected: &[u8],
) -> bool {
    let NativeDatagram::Packet {
        binding: BINDING,
        wire,
    } = data
    else {
        return false;
    };
    receiver
        .receive(now.into_std(), wire)
        .is_ok_and(|value| value.is_some_and(|bytes| bytes.as_ref() == expected))
}

async fn witness(ip: IpAddr) -> Result<()> {
    let tls = ServerTls::generate()?;
    let pin = ClientTls::from_leaf_pin(tls.leaf_pin()?);
    let mut server = bind(SocketAddr::new(ip, 0)).await?.activate()?;
    let mut socket = bind(SocketAddr::new(ip, 0)).await?.activate()?;
    let mut now = Instant::now();
    let wall = SystemTime::now();
    let mut ingress = Ingress::on_shard(tls.listener_config()?, 0, now.into_std())?;
    let mut schedule = EndpointSchedule::default();
    let initial_destination = routing::mint(0)?;
    let mut client = ClientTransport::connect(
        now.into_std(),
        &pin,
        socket.local_addr(),
        server.local_addr(),
        AUTHORITY,
        initial_destination,
    )
    .map_err(|error| anyhow!("starting QUIC: {error:?}"))?;
    let mut admission = Some(
        ClientAdmission::new(
            &Admit {
                fabric: FabricOffer::CURRENT,
                attempt: NonZeroU64::MIN,
                room: Some("stage"),
                owner: "owner",
                token: "token",
                successor: None,
            },
            (now + Duration::from_secs(5)).into_std(),
        )
        .map_err(|error| anyhow!("admit: {error:?}"))?,
    );
    let framing = PacketFraming::negotiate(1).map_err(|error| anyhow!("framing: {error:?}"))?;
    let mut upload = Sender::new(framing, BINDING);
    let mut echo = Sender::new(framing, BINDING);
    let mut server_receive = Receiver::new(framing, BINDING);
    let mut client_receive = Receiver::new(framing, BINDING);
    let mut association = None;
    let mut redemptions = 0;
    let mut drove_initial = false;
    for (phase, value) in [0x61, 0x62, 0x63].into_iter().enumerate() {
        if phase != 0 {
            let replacement = bind(SocketAddr::new(ip, 0)).await?.activate()?;
            ensure!(socket.local_addr() != replacement.local_addr());
            client.rebind(now.into_std(), replacement.local_addr())?;
            socket = replacement;
        }
        socket.writable().await?;
        let local = socket.local_addr();
        let payload = [value; PAYLOAD_BYTES];
        let (mut upload_started, mut uploaded, mut downloaded) = (false, false, false);
        for _ in 0..1500 {
            pulsebeam_runtime::rt::yield_now().await;
            now += Duration::from_millis(1);
            if let Some(attempt) = admission.as_mut() {
                if attempt
                    .poll(client.connection(), now.into_std())
                    .map_err(|error| anyhow!("poll admission: {error:?}"))?
                    .is_some()
                {
                    admission = None;
                }
            } else if association
                .and_then(|handle| ingress.get(handle))
                .is_some_and(|peer| peer.published_route().peer == local)
            {
                if !upload_started {
                    upload
                        .start(now.into_std(), Box::from(payload))
                        .map_err(|error| anyhow!("upload: {error:?}"))?;
                    upload_started = true;
                }
                if upload.is_pending() {
                    client
                        .offer_packet(&mut upload, now.into_std())
                        .map_err(|error| anyhow!("upload: {error:?}"))?;
                }
            }
            client.service_timer(now.into_std());
            client.prepare_output(now.into_std(), local, |_| true)?;
            if let Some(result) = client.connection().submit_output(
                now.into_std(),
                |_| true,
                |packet| {
                    let report =
                        socket.try_send_one(packet.to, packet.payload, Some(local.ip()), false);
                    let submitted = report.accepted == 1;
                    (
                        if submitted {
                            Submission::Submitted
                        } else {
                            Submission::Failed
                        },
                        submitted,
                    )
                },
            ) {
                ensure!(result, "client loopback submission failed");
            }
            if let Ok(batch) = server.try_recv_batch() {
                for datagram in batch.iter() {
                    if let Some(handle) = ingress.receive(datagram, now.into_std()) {
                        schedule.wake(handle);
                    }
                }
            }
            for handle in ingress.resume_writes() {
                schedule.wake(handle);
            }
            ingress.flush_replies(&mut server)?;
            let mut service = Ok(());
            for _ in 0..schedule.begin(now, 32) {
                let Some((handle, _)) = schedule.pop() else {
                    break;
                };
                let first_turn = !drove_initial;
                if first_turn {
                    ensure!(
                        ingress.get(handle).is_none(),
                        "socket receive drove QUIC Initial"
                    );
                }
                let again = ingress.step(handle, now.into_std(), |peer, phase| {
                    if let Phase::Datagram = phase {
                        return false;
                    }
                    drove_initial = true;
                    if service.is_err() {
                        return false;
                    }
                    service = (|| -> Result<()> {
                        if !peer.is_admitted() {
                            if peer
                                .take_admit(now.into_std())
                                .map_err(|error| anyhow!("server admit: {error:?}"))?
                                .is_some()
                            {
                                ensure!(
                                    peer.initial_destination()
                                        .is_some_and(|cid| *cid.as_bytes() == initial_destination),
                                    "Retry lost the original HTTPS placement routing hint",
                                );
                                redemptions += 1;
                                let reply = encode_admit_result(Ok(
                                    pulsebeam_agent_quic::records::Accepted {
                                        connection: [
                                            0, 0, 0, 0, 0, 0, 0x70, 0, 0x80, 0, 0, 0, 0, 0, 0, 1,
                                        ],
                                        participant: "client",
                                        room: Some("stage"),
                                        capabilities: &[],
                                        fabric: FabricOffer::CURRENT,
                                    },
                                ))
                                .map_err(|error| anyhow!("result: {error:?}"))?;
                                peer.offer_control_authorized(
                                    Kind::AdmitResult,
                                    &reply,
                                    Some(SendScope::Session),
                                )
                                .map_err(|error| anyhow!("offer: {error:?}"))?;
                            }
                            if matches!(
                                peer.write_control(now.into_std())
                                    .map_err(|error| anyhow!("write: {error:?}"))?,
                                Write::Admitted {
                                    kind: Kind::AdmitResult,
                                    ..
                                }
                            ) {
                                ensure!(peer.finish_admission());
                                ensure!(*association.get_or_insert(handle) == handle);
                            }
                            return Ok(());
                        }
                        ensure!(*association.get_or_insert(handle) == handle);
                        if !uploaded
                            && peer.read_native_datagram(|value| {
                                received(value, &mut server_receive, now, &payload)
                            }) == Some(Ok(true))
                        {
                            uploaded = true;
                            echo.start(now.into_std(), Box::from(payload))
                                .map_err(|error| anyhow!("echo: {error:?}"))?;
                        }
                        if echo.is_pending() {
                            peer.offer_packet_authorized(
                                &mut echo,
                                now.into_std(),
                                SendScope::Session,
                            )
                            .map_err(|error| anyhow!("echo: {error:?}"))?;
                        }
                        Ok(())
                    })();
                    false
                });
                let turn = ingress.write(handle, &mut server, now.into_std(), again, |_| true)?;
                if turn.again {
                    schedule.wake(handle);
                }
                if let Some(deadline) = turn.deadline {
                    schedule.arm(handle, Instant::from_std(deadline));
                }
            }
            service?;
            if let Ok(batch) = socket.try_recv_batch() {
                for datagram in batch.iter() {
                    client.receive(
                        now.into_std(),
                        wall,
                        datagram.payload,
                        datagram.source,
                        datagram.destination,
                    );
                }
            }
            downloaded |= client
                .read_native_datagram(|value| received(value, &mut client_receive, now, &payload))
                == Some(Ok(true));
            if downloaded
                && association
                    .and_then(|handle| ingress.get(handle))
                    .is_some_and(|peer| peer.published_route().peer == local)
            {
                break;
            }
        }
        ensure!(
            uploaded && downloaded,
            "missing bounded bidirectional payload for {ip}, phase {phase}: redemptions={redemptions}, accepted={}, started={upload_started}, uploaded={uploaded}, downloaded={downloaded}, client_error={:?}",
            admission.is_none(),
            client.connection().peer_error(),
        );
        let peer = ingress
            .get(association.context("live QUIC association")?)
            .context("retired QUIC association")?;
        ensure!(peer.published_route().peer == local && redemptions == 1);
    }
    ensure!(drove_initial);
    Ok(())
}

#[pulsebeam_runtime::test(crate = "pulsebeam_runtime::__harness")]
async fn native_quic_kernel_v4_v6_preserve_association_on_rebind() -> Result<()> {
    witness(Ipv4Addr::LOCALHOST.into()).await?;
    witness(Ipv6Addr::LOCALHOST.into()).await
}
