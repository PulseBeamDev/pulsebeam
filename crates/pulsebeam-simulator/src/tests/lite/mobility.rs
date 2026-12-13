use super::*;
use pulsebeam_agent_core::{FailureClass, HostEvent, HttpMethod, LiteEvent};
use pulsebeam_proto::native_lite::{AssociationRole, Bootstrap, Create, UdpAssociation};
use pulsebeam_sim_net::net::UdpSocket;
use std::cell::Cell;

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
            if attempt == 0 {
                let mut answer: Bootstrap = serde_json::from_slice(&response.body)?;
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

pub(in crate::tests) async fn exchange(
    address: SocketAddr,
    edge: SocketAddr,
    token: &str,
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
    let voice = LiteResource::MediaPublication(MediaSlot::LocalAudio("voice".into()));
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
        anyhow::Ok((client, id, scope))
    };
    tokio::pin!(forward);
    let (mut client, original, old_scope) = tokio::select! {
        result = publish => result?,
        result = &mut forward => anyhow::bail!("initial path stopped: {:?}", result.err()),
    };
    let generation = client.active()?;
    let held = tokio::select! {
        result = timeout(Duration::from_secs(2), &mut forward) => result.context("old path did not hold media")??,
        result = drive(&mut client) => anyhow::bail!("old path closed before media: {result:?}"),
    };
    // Stop forwarding both directions. Only the real RTC failure can trigger replacement.
    loop {
        match client.turn(Instant::now(), |_, _, _, update| update)? {
            Turn::Observed(update) => client.observe(update)?,
            Turn::Closed(reason) => {
                use pulsebeam_agent_lite::pump::CloseReason;
                ensure!(matches!(
                    reason,
                    CloseReason::Timeout | CloseReason::TransportFailure
                ));
                break;
            }
            Turn::Yield => pulsebeam_runtime::task::yield_now().await,
            Turn::Idle(deadline) => {
                pulsebeam_runtime::time::sleep_until(deadline.context("lost ICE timer")?.into())
                    .await;
            }
        }
    }
    ensure!(!client.bindings()?.authorizes(old_scope));
    client.event(HostEvent::Lite(LiteEvent::Lost {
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
    leave(&mut client).await
}
