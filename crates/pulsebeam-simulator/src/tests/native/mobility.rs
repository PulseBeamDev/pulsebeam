use super::*;
use pulsebeam_agent_core::{FailureClass, HostEvent, HttpMethod, NativeEvent};
use pulsebeam_proto::native::{AssociationRole, Bootstrap, Create, UdpAssociation};
use pulsebeam_sim_net::net::UdpSocket;
use pulsebeam_udp::{
    BindOptions, Capabilities, SendDatagram,
    simulation::{Io, Metadata, Readiness},
};
use std::{
    cell::{Cell, RefCell},
    io,
    rc::Rc,
    task::{Context as TaskContext, Poll},
};

// A full local device queue has accepted no bytes. The host resumes on its
// actual socket and the relay below verifies the exact protected datagram.
struct FullQueue {
    local: SocketAddr,
    refused: Rc<RefCell<Option<Vec<u8>>>>,
}

impl Io for FullQueue {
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
    fn poll_readable(&self, _: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        Poll::Pending
    }
    fn writable(&self) -> Readiness<'_> {
        Box::pin(async {
            pulsebeam_runtime::time::sleep(Duration::from_millis(1)).await;
            Ok(())
        })
    }
    fn receive(&mut self, _: &mut [u8]) -> io::Result<Metadata> {
        Err(io::ErrorKind::WouldBlock.into())
    }
    fn submit(&mut self, entry: &SendDatagram<'_>) -> io::Result<()> {
        assert!(
            self.refused
                .borrow_mut()
                .replace(entry.payload.to_vec())
                .is_none()
        );
        Err(io::ErrorKind::WouldBlock.into())
    }
    fn submit_from(&mut self, entry: &SendDatagram<'_>, _: std::net::IpAddr) -> io::Result<()> {
        self.submit(entry)
    }
}

async fn retry_one(client: &mut Client) -> Result<Vec<u8>> {
    use pulsebeam_agent_native::udp;
    let active = client.active()?;
    let carrier = client.carriers.get_mut(&active).context("active writer")?;
    let local = carrier.socket.local_addr();
    let refused = Rc::new(RefCell::new(None));
    let mut full = pulsebeam_udp::simulation::from_io(
        BindOptions::new(local),
        Box::new(FullQueue {
            local,
            refused: refused.clone(),
        }),
    )?
    .activate()?;
    let mut turn = |socket: &mut pulsebeam_udp::UdpSocket| {
        udp::drive(
            socket,
            &mut carrier.bindings,
            &mut client.control,
            Instant::now().into(),
            client.clock_origin.into(),
            std::num::NonZeroUsize::MIN,
            |_, _, _, update| update,
        )
    };
    loop {
        match turn(&mut full)? {
            Turn::Idle(Some(due)) => pulsebeam_runtime::time::sleep_until(due.into()).await,
            Turn::Yield => pulsebeam_runtime::task::yield_now().await,
            Turn::Blocked => break,
            _ => anyhow::bail!("unexpected progress before full queue"),
        }
    }
    full.writable().await?;
    ensure!(matches!(turn(&mut carrier.socket)?, Turn::Yield));
    refused.take().context("writer was not called")
}

struct Routes {
    first: SocketAddr,
    accepted: Cell<u8>,
}

impl Signaling for Routes {
    async fn exchange(&self, request: &HttpRequest) -> Result<HttpResponse> {
        let mut response = Placement.exchange(request).await?;
        if request.method == HttpMethod::Post && response.status == 201 {
            let create: Create = serde_json::from_slice(&request.body)?;
            let attempt = self.accepted.get();
            ensure!(attempt < 2 && create.successor_receipt.is_some() == (attempt == 1));
            self.accepted.set(attempt + 1);
            let mut answer: Bootstrap = serde_json::from_slice(&response.body)?;
            tracing::info!(
                target: "pulsebeam::admission_refinement",
                event = "publisher_bootstrap",
                candidate = %answer.connection_id,
                successor = create.successor_receipt.is_some(),
            );
            if attempt == 0 {
                let (ufrag, password, fingerprint, _) = answer.association.into_parameters();
                answer.association = UdpAssociation::new(
                    AssociationRole::Edge,
                    ufrag,
                    password,
                    fingerprint,
                    vec![self.first],
                )?;
                response.body = serde_json::to_vec(&answer)?;
            }
        }
        Ok(response)
    }
}

async fn prove_audio(
    publisher: &mut Client,
    viewer: &mut Client,
    source: MediaScope,
    publication: &str,
    payload: &[u8],
) -> Result<MediaScope> {
    let subscription = NativeResource::AudioSubscription(publication.into());
    let (sink, id, _) = tokio::select! {
        result = installed(viewer, &subscription) => result?,
        result = drive(publisher) => anyhow::bail!("publisher stopped before subscription: {result:?}"),
    };
    ensure!(id == publication);
    publisher.bindings_mut()?.sender(source).submit(
        Instant::now().into(),
        RtpPayload {
            timestamp: 0,
            marker: true,
            payload: payload.to_vec().into(),
            extensions: vec![],
        },
    )?;
    let receive = async {
        loop {
            let event = next(viewer).await?;
            if let Some(input) = viewer.bindings()?.primary(&event) {
                ensure!(
                    input.scope == sink && input.packet.payload.as_ref() == payload,
                    "wrong source or stale audio on the active path"
                );
                return anyhow::Ok(sink);
            }
        }
    };
    tokio::select! {
        result = timeout(Duration::from_secs(2), receive) => result.context("no fresh audio on installed path")?,
        result = drive(publisher) => anyhow::bail!("publisher stopped during delivery: {result:?}"),
    }
}

pub(in crate::tests) async fn exchange(
    address: SocketAddr,
    edge: SocketAddr,
    token: &str,
    subscriber_token: &str,
) -> Result<()> {
    let relay = UdpSocket::bind(SocketAddr::new(edge.ip(), 0)).await?;
    let routes = Routes {
        first: relay.local_addr()?,
        accepted: Cell::new(0),
    };
    let reduced = Cell::new(false);
    let forward = async {
        let mut peer = None;
        let mut buffer = [0; 2048];
        loop {
            let (len, from) = relay.recv_from(&mut buffer).await?;
            let bytes = buffer.get(..len).context("invalid UDP length")?;
            let destination = if from == edge {
                peer.context("edge sent before ICE check")?
            } else {
                if reduced.get() && len > 1000 {
                    break anyhow::Ok(bytes.to_vec());
                }
                peer = Some(from);
                edge
            };
            relay.send_to(bytes, destination).await?;
        }
    };
    let voice = NativeResource::MediaPublication(MediaSlot::LocalAudio("voice".into()));
    let publish = async {
        let mut client = Client::join(
            &routes,
            AgentConfig {
                endpoint: format!("https://{address}"),
                token: token.into(),
                retry: Default::default(),
                log_level: Default::default(),
            },
            "stage",
            edge.ip(),
            JoinCheck::Ordinary,
        )
        .await?;
        let mut intent = DesiredState {
            revision: 1,
            connected: true,
            publications: vec![audio("voice")],
            ..Default::default()
        };
        replace(&mut client, &mut intent).await?;
        let (scope, id, _) = installed(&mut client, &voice).await?;
        let mut reading = DesiredState {
            revision: 2,
            connected: true,
            ..Default::default()
        };
        reading.audio.selected.push(TrackSelector {
            room: "stage".into(),
            participant_id: "alice".into(),
            track_id: "voice".into(),
        });
        let mut viewer = join(address, subscriber_token, reading).await?;
        let sink = prove_audio(&mut client, &mut viewer, scope, &id, &[0xf8, 0xff, 0xfe]).await?;
        reduced.set(true);
        client.bindings_mut()?.sender(scope).submit(
            Instant::now().into(),
            RtpPayload {
                timestamp: 960,
                marker: true,
                payload: vec![0xf8; 1024].into(),
                extensions: vec![],
            },
        )?;
        let refused = retry_one(&mut client).await?;
        anyhow::Ok((client, id, scope, viewer, sink, refused))
    };
    tokio::pin!(forward);
    let (mut client, original, old_scope, mut viewer, old_sink, refused) = tokio::select! {
        result = publish => result?,
        result = &mut forward => anyhow::bail!("initial path stopped: {:?}", result.err()),
    };
    let generation = client.active()?;
    let held = tokio::select! {
        result = timeout(Duration::from_secs(2), &mut forward) => result.context("old path did not hold media")??,
        result = drive(&mut client) => anyhow::bail!("old path closed before media: {result:?}"),
    };
    ensure!(
        held == refused,
        "refused write changed before socket acceptance"
    );
    let recover = async {
        // Stop forwarding both directions. Only the real RTC failure can trigger replacement.
        loop {
            match client.turn(Instant::now(), |_, _, _, update| update)? {
                Turn::Observed(update) => client.observe(update)?,
                Turn::Closed(reason) => {
                    use pulsebeam_agent_native::pump::CloseReason;
                    ensure!(matches!(
                        reason,
                        CloseReason::Timeout | CloseReason::TransportFailure
                    ));
                    break;
                }
                Turn::Blocked => client.carrier(client.active()?)?.socket.writable().await?,
                Turn::Yield => pulsebeam_runtime::task::yield_now().await,
                Turn::Idle(deadline) => {
                    pulsebeam_runtime::time::sleep_until(
                        deadline.context("lost ICE timer")?.into(),
                    )
                    .await;
                }
            }
        }
        ensure!(!client.bindings()?.authorizes(old_scope));
        client.event(HostEvent::Native(NativeEvent::Lost {
            generation,
            class: FailureClass::Transient,
        }))?;
        client.lifecycle(&routes, JoinCheck::Ordinary, true).await?;
        ensure!(client.active()? != generation && routes.accepted.get() == 2);
        let (scope, replacement, _) = installed(&mut client, &voice).await?;
        ensure!(original != replacement);
        relay.send_to(&held, edge).await?;
        ensure!(
            timeout(Duration::from_millis(20), drive(&mut client))
                .await
                .is_err(),
            "replacement closed on a stale packet"
        );
        ensure!(client.bindings()?.authorizes(scope));
        anyhow::Ok((scope, replacement))
    };
    let monitor = async {
        loop {
            let event = next(&mut viewer).await?;
            if viewer.bindings()?.primary(&event).is_some() {
                anyhow::bail!("held primary escaped the failed route");
            }
        }
    };
    let (scope, replacement) = tokio::select! {
        result = recover => result?,
        result = monitor => return result,
    };
    let sink = prove_audio(
        &mut client,
        &mut viewer,
        scope,
        &replacement,
        &[0xfb, 0x41, 1, 0xff, 0xfe, 0],
    )
    .await?;
    ensure!(sink != old_sink && !viewer.bindings()?.authorizes(old_sink));
    leave(&mut viewer).await?;
    leave(&mut client).await
}
