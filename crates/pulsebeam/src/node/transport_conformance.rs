//! Real dual-stack SDK witnesses for UDP, isolated ICE-TCP and WebRTC ICE-TCP with Native UDP.
use super::*;
use crate::SocketBinding;
use anyhow::{anyhow, bail, ensure};
use pulsebeam_runtime::{sync::watch, time::Instant};
use serde_json::{Value, json};
use std::net::{IpAddr, Ipv4Addr};
use std::time::{SystemTime, UNIX_EPOCH};
use webrtc_peer::agent_core::{
    AgentConfig, ConnectionState, DataDelivery, DataEvent, DataUpdate, Generation,
    ffi::PublicationExecution,
};
use webrtc_peer::{
    Agent, AsyncHttpClient, Config, DataPublication, DataReceiver, Host, WebRtcStatistics,
};

#[path = "transport_conformance/member.rs"]
mod member;
#[path = "transport_conformance/native.rs"]
mod native;
use native_fixture::placement;

const CONNECT: Duration = Duration::from_secs(30);
const DELIVERY: Duration = Duration::from_secs(30);
const CLEANUP: Duration = Duration::from_secs(10);
const PROTECTED_UDP_CEILING: u16 = pulsebeam_core::fabric::MAX_UDP_PAYLOAD_BYTES;
const ROOM: &str = "dual-stack-transport";
const TOPIC: &str = "dual-stack-probe";
const A_TO_B: &[u8] = b"application-owned IPv4 to IPv6 probe";
const B_TO_A: &[u8] = b"application-owned IPv6 to IPv4 probe";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Protocol {
    Udp,
    Tcp,
}

impl Protocol {
    fn as_str(self) -> &'static str {
        match self {
            Self::Udp => "udp",
            Self::Tcp => "tcp",
        }
    }
}

#[derive(Clone, Copy)]
enum DataWitness {
    WithNative(Protocol),
    ReliableUdp { split: bool },
    TcpOnly,
}

impl DataWitness {
    fn needs_migration(self) -> bool {
        matches!(self, Self::WithNative(_) | Self::TcpOnly)
    }

    fn checks_fresh_reconnect(self) -> bool {
        matches!(self, Self::ReliableUdp { split: false } | Self::TcpOnly)
    }

    fn split_workers(self) -> bool {
        !matches!(self, Self::ReliableUdp { split: false })
    }

    fn protocol(self) -> Protocol {
        match self {
            Self::WithNative(protocol) => protocol,
            Self::ReliableUdp { .. } => Protocol::Udp,
            Self::TcpOnly => Protocol::Tcp,
        }
    }

    fn topic_mode(self) -> DataDelivery {
        match self {
            Self::WithNative(_) | Self::TcpOnly => DataDelivery::Latest,
            Self::ReliableUdp { .. } => DataDelivery::Reliable,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Family {
    V4,
    V6,
}
impl Family {
    fn of(ip: IpAddr) -> Self {
        if ip.is_ipv4() { Self::V4 } else { Self::V6 }
    }

    fn address(self, port: u16) -> SocketAddr {
        match self {
            Self::V4 => SocketAddr::from((Ipv4Addr::LOCALHOST, port)),
            Self::V6 => SocketAddr::from((Ipv6Addr::LOCALHOST, port)),
        }
    }
}

// Retain candidate addresses and the allocated route identity, never credentials or SDP.
#[derive(Clone, Debug)]
struct AnswerEvidence {
    candidates: Vec<SocketAddr>,
    route: Option<SocketBinding>,
}

fn constrain_answer(
    answer: &str,
    family: Family,
    port: u16,
    witness: DataWitness,
) -> Result<(String, AnswerEvidence)> {
    let protocol = witness.protocol();
    let mixed = matches!(witness, DataWitness::WithNative(Protocol::Tcp));
    let mut candidates = Vec::new();
    let mut native_udp = Vec::new();
    let mut filtered = Vec::new();
    for line in answer.split("\r\n") {
        if line.starts_with("a=candidate:") {
            let fields: Vec<_> = line.split_ascii_whitespace().collect();
            let transport = fields.get(2).context("candidate transport missing")?;
            let for_native = mixed && transport.eq_ignore_ascii_case("udp");
            ensure!(
                for_native || transport.eq_ignore_ascii_case(protocol.as_str()),
                "server advertised an unexpected transport"
            );
            if !for_native && protocol == Protocol::Tcp {
                ensure!(
                    fields.windows(2).any(|pair| pair == ["tcptype", "passive"]),
                    "server ICE-TCP candidate is not passive"
                );
            }
            let ip: IpAddr = fields
                .get(4)
                .context("candidate address missing")?
                .parse()
                .context("invalid candidate address")?;
            let candidate_port: u16 = fields
                .get(5)
                .context("candidate port missing")?
                .parse()
                .context("invalid candidate port")?;
            let address = SocketAddr::new(ip, candidate_port);
            ensure!(
                ip.is_loopback() && candidate_port == port,
                "unusable or unexpected advertised candidate: {address}"
            );
            // Native requires advertised UDP addresses. Only the WebRTC SDK
            // answer is narrowed to the selected TCP family in a mixed run.
            if for_native {
                native_udp.push(address);
                continue;
            }
            candidates.push(address);
            if Family::of(ip) != family {
                continue;
            }
        }
        filtered.push(line);
    }
    for required in [Family::V4.address(port), Family::V6.address(port)] {
        ensure!(
            candidates.contains(&required),
            "actual server answer lacks required {protocol:?} candidate {required}"
        );
        if mixed {
            ensure!(
                native_udp.contains(&required),
                "missing Native UDP candidate {required}"
            );
        }
    }
    let route = answer
        .lines()
        .filter_map(|line| line.strip_prefix("a=ice-ufrag:"))
        .find_map(|raw| pulsebeam_steer::IceUfrag::decode_ascii(raw.as_bytes()))
        .map(pulsebeam_steer::IceUfrag::binding);
    Ok((filtered.join("\r\n"), AnswerEvidence { candidates, route }))
}

struct FamilyHttp {
    client: reqwest::Client,
    family: Family,
    port: u16,
    witness: DataWitness,
    answer: watch::Sender<Option<AnswerEvidence>>,
}
impl AsyncHttpClient for FamilyHttp {
    fn execute(&self, request: webrtc_peer::HttpRequest) -> webrtc_peer::HttpResult<'_> {
        Box::pin(async move {
            let native_post = request.method() == hyper::Method::POST
                && request.uri().path() == "/api/v1/native/webrtc";
            let response = AsyncHttpClient::execute(&self.client, request).await?;
            if !native_post || !response.status().is_success() {
                return Ok(response);
            }
            if self.answer.borrow().is_some() {
                return Err(
                    anyhow!("replacement HTTP connection cannot reroll qualification").into(),
                );
            }
            let (parts, body) = response.into_parts();
            let mut body: Value = serde_json::from_slice(&body)?;
            let deliveries = body
                .get("data_delivery")
                .and_then(Value::as_array)
                .context("webrtc DATA delivery advertisement missing")?;
            let expected = ["LATEST", "LOSSY", "ORDERED"];
            if deliveries.len() != expected.len()
                || !expected.into_iter().all(|expected| {
                    deliveries
                        .iter()
                        .any(|mode| mode.as_str() == Some(expected))
                })
            {
                return Err("webrtc DATA must advertise all three default delivery modes".into());
            }
            let answer = body
                .get("answer")
                .and_then(Value::as_str)
                .context("webrtc HTTP answer missing")?;
            let (filtered, evidence) =
                constrain_answer(answer, self.family, self.port, self.witness)?;
            *body
                .get_mut("answer")
                .context("webrtc HTTP answer missing")? = Value::String(filtered);
            self.answer.send_replace(Some(evidence));
            let mut response = hyper::Response::from_parts(parts, serde_json::to_vec(&body)?);
            response.headers_mut().remove(hyper::header::CONTENT_LENGTH);
            Ok(response)
        })
    }
}

// Fail answer application after the server has installed the new connection.
// Its exact Location must be retired without disturbing the first publisher.
struct UnusableAnswer {
    client: reqwest::Client,
    created: watch::Sender<Option<String>>,
    deleted: watch::Sender<Option<(String, hyper::StatusCode)>>,
}

impl AsyncHttpClient for UnusableAnswer {
    fn execute(&self, request: webrtc_peer::HttpRequest) -> webrtc_peer::HttpResult<'_> {
        Box::pin(async move {
            let method = request.method().clone();
            let path = request.uri().path().to_owned();
            let response = AsyncHttpClient::execute(&self.client, request).await?;
            if method == hyper::Method::DELETE {
                self.deleted.send_replace(Some((path, response.status())));
            }
            if method != hyper::Method::POST || response.status() != hyper::StatusCode::CREATED {
                return Ok(response);
            }
            let location = response
                .headers()
                .get(hyper::header::LOCATION)
                .context("created WebRTC session had no Location")?
                .to_str()?
                .to_owned();
            self.created.send_replace(Some(location));
            let (mut parts, bytes) = response.into_parts();
            let mut body: Value = serde_json::from_slice(&bytes)?;
            *body.get_mut("answer").context("missing answer")? = Value::String("v=0\r\n".into());
            parts.headers.remove(hyper::header::CONTENT_LENGTH);
            Ok(hyper::Response::from_parts(
                parts,
                serde_json::to_vec(&body)?,
            ))
        })
    }
}

async fn failed_attachment(endpoint: &str, participant: &str) -> Result<()> {
    let (created, location) = watch::channel(None);
    let (deleted, mut cleanup) = watch::channel(None);
    let peer = Agent::spawn(
        config(endpoint, participant)?,
        Host::new(Box::new(UnusableAnswer {
            client: reqwest::Client::new(),
            created,
            deleted,
        }))
        .with_loopback_interfaces(),
    )
    .await?;
    peer.connect().await?;
    peer.join(ROOM.to_owned())?;
    let result = pulsebeam_runtime::time::timeout(CLEANUP, cleanup.changed()).await;
    peer.close().await?;
    result.context("failed WebRTC attachment did not retire its Location")??;
    let expected = location
        .borrow()
        .clone()
        .context("missing WebRTC creation")?;
    ensure!(*cleanup.borrow() == Some((expected, hyper::StatusCode::NO_CONTENT)));
    Ok(())
}

#[derive(Debug)]
struct SelectedPair {
    generation: u64,
    timestamp_us: i64,
    remote: SocketAddr,
}

fn statistics_records(report: &Value) -> Result<Vec<&Value>> {
    match report {
        Value::Array(records) => Ok(records.iter().collect()),
        Value::Object(records) => Ok(records.values().collect()),
        _ => bail!("statistics report is not a collection"),
    }
}

fn transport_progress(agent: &Agent, family: &str) -> Result<()> {
    let statistics = agent.statistics();
    let snapshot = statistics.borrow();
    let stats = snapshot.as_ref().context("missing WebRTC statistics")?;
    let report: Value = serde_json::from_slice(&stats.report_json)?;
    let records = statistics_records(&report)?;
    for row in &records {
        if row["kind"] == "video" && (row["type"] == "inbound-rtp" || row["type"] == "outbound-rtp")
        {
            tracing::info!(
                family, stats.generation, stats.timestamp_us,
                direction = %row["type"], mid = %row["mid"], ssrc = %row["ssrc"],
                sent = %row["packetsSent"], received = %row["packetsReceived"],
                lost = %row["packetsLost"], frames = %row["framesReceived"],
                encoded = %row["framesEncoded"], decoded = %row["framesDecoded"],
                dropped = %row["framesDropped"], pli = %row["pliCount"], nack = %row["nackCount"],
                "WebRTC video progress"
            );
        }
    }
    let channels: Vec<_> = records
        .into_iter()
        .filter(|row| row["type"] == "data-channel")
        .map(|row| {
            serde_json::json!({
                "id": row["dataChannelIdentifier"],
                "state": row["state"],
                "sent": row["messagesSent"],
                "received": row["messagesReceived"],
                "bytesSent": row["bytesSent"],
                "bytesReceived": row["bytesReceived"],
            })
        })
        .collect();
    let channels = Value::Array(channels);
    tracing::info!(family, stats.generation, stats.timestamp_us, %channels, "WebRTC DATA progress");
    Ok(())
}

fn selected_pair(
    stats: &WebRtcStatistics,
    generation: u64,
    remote: SocketAddr,
    protocol: Protocol,
) -> Result<SelectedPair> {
    ensure!(
        stats.generation == generation,
        "statistics generation mismatch"
    );
    let report: Value =
        serde_json::from_slice(&stats.report_json).context("invalid statistics JSON")?;
    let records = statistics_records(&report)?;
    let find = |id: &str| -> Result<&Value> {
        let matches: Vec<_> = records
            .iter()
            .copied()
            .filter(|record| record.get("id").and_then(Value::as_str) == Some(id))
            .collect();
        ensure!(
            matches.len() == 1,
            "selected statistics ID missing or ambiguous"
        );
        matches
            .first()
            .copied()
            .context("selected statistics ID missing")
    };
    let transport = records
        .iter()
        .find(|record| {
            record.get("type").and_then(Value::as_str) == Some("transport")
                && record.get("selectedCandidatePairId").is_some()
        })
        .context("selected transport missing")?;
    let pair = find(
        transport
            .get("selectedCandidatePairId")
            .and_then(Value::as_str)
            .context("selected pair ID missing")?,
    )?;
    ensure!(
        pair.get("type").and_then(Value::as_str) == Some("candidate-pair")
            && pair.get("state").and_then(Value::as_str) == Some("succeeded"),
        "selected pair has not succeeded"
    );
    let candidate = |key: &str, kind: &str| -> Result<SocketAddr> {
        let candidate = find(
            pair.get(key)
                .and_then(Value::as_str)
                .context("candidate ID missing")?,
        )?;
        ensure!(
            candidate.get("type").and_then(Value::as_str) == Some(kind),
            "candidate kind mismatch"
        );
        ensure!(
            candidate.get("protocol").and_then(Value::as_str) == Some(protocol.as_str()),
            "selected candidate protocol mismatch"
        );
        // WebRTC peer-reflexive local candidates can retain "passive" after
        // initiating TCP. Require the advertised server's role, not a local role.
        if protocol == Protocol::Tcp && kind == "remote-candidate" {
            ensure!(
                candidate.get("tcpType").and_then(Value::as_str) == Some("passive"),
                "selected server ICE-TCP candidate is not passive: {candidate}"
            );
        }
        let address: IpAddr = candidate
            .get("address")
            .and_then(Value::as_str)
            .context("candidate address missing")?
            .parse()
            .context("candidate address is not an IP literal")?;
        let port = candidate
            .get("port")
            .and_then(Value::as_u64)
            .and_then(|port| u16::try_from(port).ok())
            .context("candidate port missing or invalid")?;
        Ok(SocketAddr::new(address, port))
    };
    let local = candidate("localCandidateId", "local-candidate")?;
    let selected_remote = candidate("remoteCandidateId", "remote-candidate")?;
    ensure!(
        selected_remote == remote && Family::of(local.ip()) == Family::of(remote.ip()),
        "selected pair family/address does not match constrained server"
    );
    Ok(SelectedPair {
        generation,
        timestamp_us: stats.timestamp_us,
        remote: selected_remote,
    })
}

async fn publisher_ready(sender: &DataPublication) -> Result<()> {
    let updates = sender
        .updates()
        .map_err(|_| anyhow!("DATA publisher observer limit"))?;
    while let Some(state) = updates
        .next()
        .map_err(|_| anyhow!("concurrent DATA publisher observation"))?
        .await
    {
        ensure!(
            state.error.is_none() && state.execution_error.is_none(),
            "DATA publisher was rejected: {state:?}"
        );
        if state.execution == PublicationExecution::Installed {
            return Ok(());
        }
    }
    bail!("DATA publisher closed before installation");
}

async fn publisher_denied(sender: &DataPublication) -> Result<()> {
    pulsebeam_runtime::time::timeout(Duration::from_secs(4), wait_for_denial(sender))
        .await
        .with_context(|| format!("missing publication denial: {:?}", sender.state()))?
}

async fn wait_for_denial(sender: &DataPublication) -> Result<()> {
    use webrtc_peer::agent_core::ffi::{ErrorCode, PublicationAdmissionStatus};

    let updates = sender
        .updates()
        .map_err(|_| anyhow!("DATA publisher observer limit"))?;
    while let Some(state) = updates
        .next()
        .map_err(|_| anyhow!("concurrent DATA publisher observation"))?
        .await
    {
        if let Some(error) = &state.error {
            ensure!(
                error.code == ErrorCode::PermissionDenied
                    && state.admission == PublicationAdmissionStatus::Rejected
                    && state.execution != PublicationExecution::Installed,
                "unexpected publication refusal: {state:?}"
            );
            return Ok(());
        }
    }
    bail!("DATA publisher closed without a refusal")
}

struct DataLeg {
    sender: DataPublication,
    receiver: DataReceiver,
    publication: String,
}

impl DataLeg {
    fn open(agent: &Agent, remote: &str, topic: &str, mode: DataDelivery) -> Result<Self> {
        Ok(Self {
            sender: agent.data(topic.into(), mode)?.publish()?,
            publication: String::new(),
            receiver: agent
                .room(ROOM.into())?
                .participant(remote.into())?
                .data(topic.into())?
                .subscribe()?,
        })
    }

    async fn exchange_maximum(
        &self,
        other: &Self,
        sender_a: &str,
        sender_b: &str,
        protocol: Protocol,
    ) -> Result<()> {
        use webrtc_peer::agent_core::message::MAX_BYTES;
        let mode = self.sender.state().delivery;
        ensure!(other.sender.state().delivery == mode);
        // Distinguish topics, directions and fragment offsets, even at the record limit.
        let base = match mode {
            DataDelivery::Latest => 0x1000_0000_u32,
            DataDelivery::Reliable => 0x2000_0000,
            DataDelivery::Unreliable => 0x3000_0000,
        };
        let bytes = |start: u32| {
            (start..)
                .flat_map(u32::to_be_bytes)
                .take(MAX_BYTES)
                .collect::<Vec<_>>()
        };
        let from_a = bytes(base);
        let from_b = bytes(base | 0x8000_0000);
        let started = Instant::now();
        let elapsed = || Instant::now().saturating_duration_since(started);
        tracing::info!(?protocol, ?mode, to_ipv4 = %self.publication, to_ipv6 = %other.publication, "starting maximum DATA exchange");
        let send = async |leg: &Self, family, bytes: &[u8]| {
            leg.sender.send(bytes.to_vec()).await?;
            tracing::info!(?protocol, ?mode, family, elapsed = ?elapsed(), "maximum DATA send accepted");
            anyhow::Ok(())
        };
        let receive = async |leg: &Self, family, sender: &str, bytes: &[u8]| {
            leg.received(sender, bytes).await.with_context(|| {
                format!(
                    "{protocol:?} {mode:?} DATA at {family} after {:?}",
                    elapsed()
                )
            })?;
            tracing::info!(?protocol, ?mode, family, elapsed = ?elapsed(), "maximum DATA delivered");
            anyhow::Ok(())
        };
        pulsebeam_runtime::try_join!(send(self, "IPv4", &from_a), send(other, "IPv6", &from_b))
            .with_context(|| format!("send maximum {mode:?} DATA"))?;
        pulsebeam_runtime::try_join!(
            receive(other, "IPv6", sender_a, &from_a),
            receive(self, "IPv4", sender_b, &from_b),
        )
        .with_context(|| format!("receive maximum {mode:?} DATA"))?;
        tracing::info!(
            ?protocol,
            ?mode,
            bytes = MAX_BYTES,
            "EXERCISED maximum DATA in both directions"
        );
        Ok(())
    }

    async fn received(&self, sender: &str, expected: &[u8]) -> Result<()> {
        received(&self.receiver, sender, &self.publication, expected).await
    }

    async fn ready(&mut self) -> Result<()> {
        pulsebeam_runtime::try_join!(
            publisher_ready(&self.sender),
            receiver_ready(&self.receiver)
        )?;
        self.publication = self
            .receiver
            .state()
            .source_track_id
            .context("installed DATA source missing")?;
        Ok(())
    }
}

async fn receiver_ready(receiver: &DataReceiver) -> Result<()> {
    let updates = receiver
        .updates()
        .map_err(|_| anyhow!("DATA receiver observer limit"))?;
    while let Some(state) = updates
        .next()
        .map_err(|_| anyhow!("concurrent DATA receiver observation"))?
        .await
    {
        ensure!(
            state.error.is_none()
                && state.execution_error.is_none()
                && state.terminal_error.is_none(),
            "DATA receiver was rejected: {state:?}"
        );
        if state.execution == PublicationExecution::Installed {
            return Ok(());
        }
    }
    bail!("DATA receiver closed before installation");
}

async fn ready(
    agent: &Agent,
    remote: SocketAddr,
    prior: Option<&SelectedPair>,
    protocol: Protocol,
) -> Result<SelectedPair> {
    let mut snapshots = agent.snapshots();
    let mut statistics = agent.statistics();
    loop {
        let snapshot = snapshots.borrow().clone();
        ensure!(
            !matches!(
                snapshot.connection,
                ConnectionState::TerminalFailure | ConnectionState::Reconnecting
            ),
            "SDK failed or replaced the qualification connection"
        );
        if let Some(prior) = prior {
            ensure!(
                snapshot.generation.map(Generation::get) == Some(prior.generation),
                "SDK generation changed during delivery"
            );
        }
        if snapshot.connection == ConnectionState::Connected
            && let (Some(generation), Some(stats)) =
                (snapshot.generation, statistics.borrow().as_ref())
            && let Ok(pair) = selected_pair(stats, generation.get(), remote, protocol)
            && prior.is_none_or(|prior| pair.timestamp_us > prior.timestamp_us)
        {
            return Ok(pair);
        }
        pulsebeam_runtime::select! {
            result = snapshots.changed() => { result.context("SDK snapshots closed before readiness")?; }
            result = statistics.changed() => { result.context("SDK statistics closed before selected-pair evidence")?; }
        }
    }
}

fn recipient_payload(
    event: &DataEvent,
    sender: &str,
    publication: &str,
    expected: &[u8],
) -> Result<()> {
    let DataEvent::Message {
        participant_id,
        publication_id,
        data,
        ..
    } = event
    else {
        bail!("expected a complete DATA unit, received {event:?}");
    };
    ensure!(
        participant_id == sender
            && !publication.is_empty()
            && publication_id == publication
            && data == expected,
        "recipient application sender/publication/payload mismatch"
    );
    Ok(())
}

fn live_generation(
    connection: &ConnectionState,
    generation: Option<u64>,
    expected: u64,
) -> Result<()> {
    ensure!(
        *connection == ConnectionState::Connected && generation == Some(expected),
        "both original SDK generations must be concurrently connected"
    );
    Ok(())
}

async fn close_agents(agents: &[Agent]) -> Result<()> {
    for pair in agents.chunks(2) {
        let (a, b) = futures_lite::future::zip(
            async {
                if let Some(a) = pair.first() {
                    a.close().await?;
                }
                anyhow::Ok(())
            },
            async {
                if let Some(b) = pair.get(1) {
                    b.close().await?;
                }
                anyhow::Ok(())
            },
        )
        .await;
        a?;
        b?;
        for agent in pair {
            retired(
                &agent.snapshot().connection,
                agent.statistics().borrow().is_some(),
            )?;
        }
    }
    Ok(())
}

fn retired(connection: &ConnectionState, has_statistics: bool) -> Result<()> {
    ensure!(
        *connection == ConnectionState::Disconnected && !has_statistics,
        "webrtc graph not retired"
    );
    Ok(())
}

async fn received(
    receiver: &DataReceiver,
    sender: &str,
    publication: &str,
    expected: &[u8],
) -> Result<()> {
    let DataUpdate::Event { event } = receiver.next().await? else {
        bail!("DATA receiver closed before delivery");
    };
    recipient_payload(&event, sender, publication, expected)?;
    tracing::info!(
        bytes = expected.len(),
        "EXERCISED recipient application DATA unit"
    );
    Ok(())
}

fn config(endpoint: &str, participant: &str) -> Result<Config> {
    let expiry = SystemTime::now()
        .duration_since(UNIX_EPOCH)?
        .as_secs()
        .saturating_add(120);
    let mut session = AgentConfig {
        endpoint: endpoint.into(),
        token: pulsebeam_server::sign_participant_token(
            &pulsebeam_server::insecure_dev_api_key()?,
            &serde_json::from_value(
                serde_json::json!([{"rooms":["dual-stack-transport"],"allow":["publish","discover","subscribe"]}]),
            )?,
            participant,
            expiry,
        )?.token,
        retry: Default::default(),
        log_level: Default::default(),
    };
    session.retry.maximum_attempts = 1;
    Ok(Config::new(session))
}

struct DualStackData {
    pair_a: SelectedPair,
    pair_b: SelectedPair,
    sender_a: String,
    sender_b: String,
    data_a: DataLeg,
    data_b: DataLeg,
}

impl DualStackData {
    async fn restrict_publisher(&self, agent: &Agent) -> Result<()> {
        use pulsebeam_core::auth::grants::{Action, Grant, GrantSet};

        let grants = GrantSet::new(vec![Grant::new(
            vec![ROOM.into()],
            vec![Action::Subscribe],
            None,
            None,
            None,
        )?])?;
        let expiry = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() + 120;
        let token = pulsebeam_server::sign_participant_token(
            &pulsebeam_server::insecure_dev_api_key()?,
            &grants,
            &self.sender_a,
            expiry,
        )?;
        let mut snapshots = agent.snapshots();
        agent.renew(token.token)?;
        while snapshots.borrow().accepted_credential_revision != Some(1) {
            snapshots.changed().await?;
        }
        publisher_denied(&self.data_a.sender).await?;
        let denied = agent
            .data("denied".into(), DataDelivery::Unreliable)?
            .publish()?;
        publisher_denied(&denied).await?;

        let retained = b"retained subscription after grant cutoff";
        self.data_b.sender.send(retained.to_vec()).await?;
        self.data_a.received(&self.sender_b, retained).await
    }

    async fn exchange(&self) -> Result<()> {
        pulsebeam_runtime::try_join!(
            self.data_a.sender.send(A_TO_B.to_vec()),
            self.data_b.sender.send(B_TO_A.to_vec()),
        )?;
        pulsebeam_runtime::try_join!(
            self.data_b.received(&self.sender_a, A_TO_B),
            self.data_a.received(&self.sender_b, B_TO_A),
        )?;
        Ok(())
    }
}

async fn connect_data(
    a: &Agent,
    b: &Agent,
    port: u16,
    candidate: DataWitness,
) -> Result<DualStackData> {
    let protocol = candidate.protocol();
    let mode = candidate.topic_mode();
    let started = Instant::now();
    let (pair_a, pair_b, sender_a, sender_b) = pulsebeam_runtime::time::timeout(CONNECT, async {
        pulsebeam_runtime::try_join!(a.connect(), b.connect())?;
        a.join(ROOM.to_owned())?;
        b.join(ROOM.to_owned())?;
        let (pair_a, pair_b) = pulsebeam_runtime::try_join!(
            ready(a, Family::V4.address(port), None, protocol),
            ready(b, Family::V6.address(port), None, protocol),
        )?;
        let sender_a = a
            .snapshot()
            .participant_id
            .context("IPv4 participant ID missing")?;
        let sender_b = b
            .snapshot()
            .participant_id
            .context("IPv6 participant ID missing")?;
        anyhow::Ok((pair_a, pair_b, sender_a, sender_b))
    })
    .await
    .context("dual-stack connection or selected-pair deadline")??;
    let mut data_a = DataLeg::open(a, &sender_b, TOPIC, mode)?;
    let mut data_b = DataLeg::open(b, &sender_a, TOPIC, mode)?;
    let remaining = CONNECT.saturating_sub(Instant::now().saturating_duration_since(started));
    pulsebeam_runtime::time::timeout(remaining, async {
        pulsebeam_runtime::try_join!(data_a.ready(), data_b.ready())
    }).await.with_context(|| {
        let pub_a = data_a.sender.state();
        let pub_b = data_b.sender.state();
        let sub_a = data_a.receiver.state();
        let sub_b = data_b.receiver.state();
        format!(
            "{mode:?} DATA installation deadline: IPv4 publisher={:?}/{:?} subscriber={:?}/{:?}/{:?}; IPv6 publisher={:?}/{:?} subscriber={:?}/{:?}/{:?}",
            pub_a.admission, pub_a.execution, sub_a.source_status, sub_a.admission, sub_a.execution,
            pub_b.admission, pub_b.execution, sub_b.source_status, sub_b.admission, sub_b.execution,
        )
    })??;
    tracing::info!(
        ?protocol,
        ?mode,
        "EXERCISED both selected families and owned DATA readiness"
    );
    Ok(DualStackData {
        pair_a,
        pair_b,
        sender_a,
        sender_b,
        data_a,
        data_b,
    })
}

async fn move_and_rollback(
    control: &pulsebeam_runtime::rt::MigrationHandle,
    (id, source): (usize, usize),
) -> Result<()> {
    let destination = 1 - source;
    let observed = |snapshot: &pulsebeam_runtime::rt::ExecutionSnapshot| {
        snapshot.workers.iter().find_map(|worker| {
            worker
                .services
                .iter()
                .find(|s| s.id == id)
                .map(|s| (worker.worker, s.generation))
        })
    };
    let expired = control
        .move_service(id, destination, Instant::now())
        .await
        .err()
        .context("expired placement was adopted")?;
    ensure!(
        expired.kind() == std::io::ErrorKind::TimedOut,
        "service {id} on worker {source} did not roll back: {expired}"
    );
    ensure!(control.wait_for_snapshot(observed).await? == (source, 1));
    control
        .move_service(id, destination, Instant::now() + DELIVERY)
        .await?;
    ensure!(control.wait_for_snapshot(observed).await? == (destination, 2));
    tracing::info!(
        id,
        source,
        destination,
        "rolled back then adopted the same live service"
    );
    Ok(())
}

async fn witness(
    a: &Agent,
    b: &Agent,
    port: u16,
    candidate: DataWitness,
    migration: Option<&pulsebeam_runtime::rt::MigrationHandle>,
    native_endpoint: Option<(&str, rustls::pki_types::CertificateDer<'static>)>,
    endpoint: &str,
) -> Result<()> {
    let protocol = candidate.protocol();
    let data = connect_data(a, b, port, candidate).await?;
    let DualStackData {
        pair_a,
        pair_b,
        sender_a,
        sender_b,
        data_a,
        data_b,
    } = &data;
    pulsebeam_runtime::time::timeout(DELIVERY, async {
        data.exchange().await?;
        tracing::info!("EXERCISED both recipient application payloads");
        let active = match migration {
            Some(handle) => Some((handle, handle.wait_for_snapshot(|snapshot| {
                use pulsebeam_runtime::rt::ServiceKind;
                let mut endpoints = Vec::new();
                let mut publications = Vec::new();
                for worker in &snapshot.workers {
                    for service in &worker.services {
                        match service.kind {
                            ServiceKind::Endpoint => endpoints.push((service.id, worker.worker)),
                            ServiceKind::Publication => {
                                let publisher = service.affinity?;
                                if !worker.services.iter().any(|s| s.id == publisher && s.kind == ServiceKind::Endpoint) {
                                    return None;
                                }
                                publications.push((service.id, worker.worker));
                            }
                            ServiceKind::Pinned => (),
                        }
                    }
                }
                (publications.len() >= 2 && endpoints.len() == 2).then_some((endpoints, publications))
            }).await?)),
            None => None,
        };
        if let Some((endpoint, certificate)) = native_endpoint {
            let rtc_probe = async {
                const PROBE: &[u8] = b"RTC DATA alongside Native video";
                data_a.sender.send(PROBE.to_vec()).await?;
                data_b.received(sender_a, PROBE).await
            };
            let (handle, (rtc, _)) = active.as_ref().context("missing live endpoint observations")?;
            let select_publisher = async {
                let native = handle.wait_for_snapshot(|snapshot| {
                    snapshot.workers.iter().flat_map(|worker| {
                        worker.services.iter().map(move |service| (worker.worker, service))
                    }).find(|(_, service)| service.kind == pulsebeam_runtime::rt::ServiceKind::Endpoint
                        && !rtc.iter().any(|(id, _)| *id == service.id))
                    .map(|(worker, service)| (service.id, worker))
                }).await?;
                anyhow::Ok(move_and_rollback(handle, native))
            };
            Box::pin(native::witness(endpoint, certificate.as_ref(), a, b, rtc_probe, select_publisher)).await?;
        }
        let mut siblings = Vec::new();
        for (topic, delivery) in [
            ("dual-stack-lossy", DataDelivery::Unreliable),
            ("dual-stack-ordered", DataDelivery::Reliable),
        ] {
            if !candidate.needs_migration()
                || (delivery == DataDelivery::Reliable && !matches!(candidate, DataWitness::TcpOnly))
            {
                continue;
            }
            let mut leg_a = DataLeg::open(a, sender_b, topic, delivery)?;
            let mut leg_b = DataLeg::open(b, sender_a, topic, delivery)?;
            pulsebeam_runtime::try_join!(leg_a.ready(), leg_b.ready())
                .with_context(|| format!("{delivery:?} DATA routes before migration"))?;
            siblings.push((leg_a, leg_b));
        }
        if let Some((migration, (endpoints, publications))) = active {
            let during_a = b"IPv4 application delivery during endpoint handoff";
            let during_b = b"IPv6 application delivery during endpoint handoff";
            pulsebeam_runtime::try_join!(
                async {
                    // Move publications independently, with both subscriber
                    // endpoints still resident on their original workers.
                    for service in publications.into_iter().chain(endpoints) {
                        move_and_rollback(migration, service).await?;
                    }
                    anyhow::Ok(())
                },
                async {
                    data_a.sender.send(during_a.to_vec()).await?;
                    data_b.received(sender_a, during_a).await?;
                    tracing::info!(?protocol, "EXERCISED IPv4-to-IPv6 delivery during handoff");
                    anyhow::Ok(())
                },
                async {
                    data_b.sender.send(during_b.to_vec()).await?;
                    data_a.received(sender_b, during_b).await?;
                    tracing::info!(?protocol, "EXERCISED IPv6-to-IPv4 delivery during handoff");
                    anyhow::Ok(())
                },
            )?;
        }
        data_a.exchange_maximum(data_b, sender_a, sender_b, protocol).await?;
        for (leg_a, leg_b) in &siblings {
            leg_a.exchange_maximum(leg_b, sender_a, sender_b, protocol).await?;
        }
        if migration.is_some() {
            tracing::info!(
                "EXERCISED independent publication and endpoint moves and fresh delivery on both families"
            );
        }
        if matches!(candidate, DataWitness::TcpOnly) {
            native::verify_tcp_playback(b, a).await.context("ICE-TCP WebRTC playback")?;
            tracing::info!("EXERCISED WebRTC Opus and H.264 over IPv6 to IPv4 ICE-TCP");
        }
        pulsebeam_runtime::try_join!(
            ready(a, pair_a.remote, Some(pair_a), protocol),
            ready(b, pair_b.remote, Some(pair_b), protocol)
        )?;
        if matches!(candidate, DataWitness::WithNative(_)) {
            failed_attachment(endpoint, sender_a).await?;
            data.restrict_publisher(a).await.context("WebRTC grant cutoff")?;
        }
        for (agent, pair) in [(a, pair_a), (b, pair_b)] {
            let snapshot = agent.snapshot();
            live_generation(
                &snapshot.connection,
                snapshot.generation.map(Generation::get),
                pair.generation,
            )?;
        }
        anyhow::Ok(())
    })
    .await
    .context("FAILED: 30s bidirectional application payload/live-family deadline")
    .and_then(|result| result)
    .inspect_err(|_| {
        // A successful send means local admission, not fragment delivery.
        // Use the last sampled counters without waiting past the deadline.
        for (agent, family) in [(a, "IPv4"), (b, "IPv6")] {
            if let Err(error) = transport_progress(agent, family) {
                tracing::warn!(family, %error, "WebRTC transport statistics unavailable");
            }
        }
    })?;
    tracing::info!(
        protocol = ?protocol, "EXERCISED concurrent real IPv4/IPv6 selected pairs, DTLS/SCTP, bidirectional recipient application probes"
    );
    Ok(())
}

async fn spawn_peers(
    endpoint: &str,
    port: u16,
    witness: DataWitness,
    agents: &mut Vec<Agent>,
    answers: &mut Vec<watch::Receiver<Option<AnswerEvidence>>>,
) -> Result<()> {
    for (family, name) in [(Family::V4, "v4"), (Family::V6, "v6")] {
        let (answer, evidence) = watch::channel(None);
        let mut settings = config(endpoint, name)?;
        if matches!(
            (witness, family),
            (
                DataWitness::WithNative(_) | DataWitness::TcpOnly,
                Family::V6
            )
        ) {
            settings.media.audio_input = webrtc_peer::AudioInput::EncodedOpus { channels: 1 };
            settings.media.video_input = webrtc_peer::VideoInput::EncodedH264;
        }
        let agent = Agent::spawn(
            settings,
            Host::new(Box::new(FamilyHttp {
                client: reqwest::Client::new(),
                family,
                port,
                witness,
                answer,
            }))
            .with_loopback_interfaces(),
        )
        .await?;
        agents.push(agent);
        answers.push(evidence);
    }
    Ok(())
}

fn answer_routes(
    answers: &[watch::Receiver<Option<AnswerEvidence>>],
    port: u16,
) -> Result<[SocketBinding; 2]> {
    let [a, b] = answers else {
        bail!("expected both actual WebRTC HTTP answers");
    };
    let route = |answer: &watch::Receiver<Option<AnswerEvidence>>| {
        let evidence = answer.borrow();
        let evidence = evidence
            .as_ref()
            .context("actual HTTP advertisement evidence missing")?;
        ensure!(
            evidence.candidates.contains(&Family::V4.address(port))
                && evidence.candidates.contains(&Family::V6.address(port)),
            "both actual answers must advertise both IP families"
        );
        evidence
            .route
            .context("answer missing the allocated transport route")
    };
    Ok([route(a)?, route(b)?])
}

async fn run(candidate: DataWitness) -> Result<()> {
    use pulsebeam_core::auth::{
        DEVELOPMENT_API_KEY_ID, DEVELOPMENT_API_PUBLIC_KEY, DEVELOPMENT_PROJECT_ID,
        KeyRegistryEntry,
    };
    let protocol = candidate.protocol();
    let bind = |addr| {
        let mut options = pulsebeam_udp::BindOptions::new(addr);
        options.reuse_port = true;
        options.max_datagram_bytes = pulsebeam_udp::MAX_DATAGRAM_BYTES;
        if !matches!(candidate, DataWitness::TcpOnly) {
            options.nonfragmenting_max_datagram_bytes =
                std::num::NonZeroU16::new(PROTECTED_UDP_CEILING);
        }
        pulsebeam_udp::bind(options)
    };
    let first = bind(SocketAddr::new(Ipv6Addr::UNSPECIFIED.into(), 0))
        .await
        .context("bind dual-stack UDP conformance listener with the required socket policy")?;
    let port = first.local_addr().port();
    let mut sockets = vec![first];
    if candidate.split_workers() {
        sockets.push(
            bind(SocketAddr::new(Ipv6Addr::UNSPECIFIED.into(), port))
                .await
                .context("bind second conformance listener with the same socket policy")?,
        );
    }
    let http = TcpListener::bind("127.0.0.1:0").await?;
    let http_addr = http.local_addr()?;
    let endpoint = format!("http://{http_addr}");
    let (control, runtime_control) = pulsebeam_runtime::sync::oneshot::channel();
    let mut builder = NodeBuilder::new()
        .workers(sockets.len())
        .local_addr(SocketAddr::new(Ipv6Addr::UNSPECIFIED.into(), port))
        .external_addrs(vec![Family::V4.address(port), Family::V6.address(port)])
        .rng(pulsebeam_runtime::rand::os_rng())
        .with_http_api_listener(http)
        .with_key_registry(KeyRegistry::new(
            *DEVELOPMENT_PROJECT_ID,
            vec![KeyRegistryEntry {
                key_id: *DEVELOPMENT_API_KEY_ID,
                public_key: *DEVELOPMENT_API_PUBLIC_KEY,
            }],
        )?);
    let runtime_control = if candidate.needs_migration() {
        builder = builder.with_runtime_control(control);
        Some(runtime_control)
    } else {
        None
    };
    let builder = match candidate {
        DataWitness::WithNative(Protocol::Tcp) => builder,
        DataWitness::TcpOnly => builder.tcp_only(),
        DataWitness::WithNative(Protocol::Udp) | DataWitness::ReliableUdp { .. } => {
            builder.udp_only()
        }
    };
    let shutdown = CancellationToken::new();
    let placement = if matches!(candidate, DataWitness::WithNative(_)) {
        let tls = placement::tls()?;
        let https = TcpListener::bind("127.0.0.1:0").await?;
        let origin = format!("https://{}", https.local_addr()?);
        let placement = placement::placement_https(https, tls.https, http_addr, shutdown.clone());
        Some((origin, tls.certificate, placement))
    } else {
        None
    };
    let advertised = builder.advertised_udp_addrs()?;
    #[cfg(target_os = "linux")]
    let host = pulsebeam_runtime::testing::thread_scheduling();
    let mut node = pulsebeam_runtime::task::spawn_local(builder.run_bound(
        ClientUdp {
            sockets,
            advertised,
        },
        shutdown.clone(),
        Authority::standalone(),
    ));
    let mut node_observed = false;
    let mut agents = Vec::new();
    let mut answers = Vec::new();
    let result = async {
        let migration = pulsebeam_runtime::time::timeout(CONNECT, async {
            spawn_peers(&endpoint, port, candidate, &mut agents, &mut answers).await?;
            let migration = match runtime_control {
                Some(control) => Some(control.await.context("missing migration handle")?),
                None => None,
            };
            anyhow::Ok(migration)
        })
        .await
        .context("FAILED: 30s owned SDK/node startup deadline")??;
        let a = agents.first().context("IPv4 agent missing")?;
        let b = agents.get(1).context("IPv6 agent missing")?;
        let clients = async {
            match placement {
                Some((origin, certificate, proxy)) => pulsebeam_runtime::select! {
                    result = witness(a, b, port, candidate, migration.as_ref(), Some((&origin, certificate)), &endpoint) => result,
                    result = proxy => result.and_then(|()| Err(anyhow::anyhow!("placement proxy stopped before the witness"))),
                },
                None => witness(a, b, port, candidate, migration.as_ref(), None, &endpoint).await,
            }
        };
        pulsebeam_runtime::select! {
            result = clients => result?,
            result = &mut node => {
                node_observed = true;
                bail!("production node exited before qualification: {result:?}");
            }
        }
        // Only traffic proves the node has finished starting on this shared executor.
        #[cfg(target_os = "linux")]
        {
            let current = pulsebeam_runtime::testing::thread_scheduling();
            ensure!(
                current == host,
                "node changed host scheduling: {host:?} -> {current:?}"
            );
        }
        let original = answer_routes(&answers, port)?;
let [a,b]=original.map(|address|address.socket);
ensure!((a!=b)==candidate.split_workers(),"unexpected socket assignment: {a:?}, {b:?}");
        if candidate.checks_fresh_reconnect() {
            pulsebeam_runtime::time::timeout(CLEANUP, close_agents(&agents))
                .await
                .context("retire original SDK sessions before reconnect")??;
            agents.clear();
            answers.clear();
            let fresh = async {
                pulsebeam_runtime::time::timeout(
                    CONNECT,
                    spawn_peers(&endpoint, port, candidate, &mut agents, &mut answers),
                )
                .await
                .context("spawn fresh SDK sessions")??;
                let [a, b] = agents.as_slice() else {
                    bail!("expected two fresh SDK sessions");
                };
                let data = connect_data(a, b, port, candidate).await?;
                let reconnected = answer_routes(&answers, port)?;
                ensure!(
                    reconnected.into_iter().all(|route| !original.contains(&route)),
                    "fresh reconnect reused an original transport identity"
                );
                pulsebeam_runtime::time::timeout(DELIVERY, data.exchange())
                    .await
                    .context("fresh dual-stack application delivery")??;
                for (agent, pair) in [(a, data.pair_a), (b, data.pair_b)] {
                    let snapshot = agent.snapshot();
                    live_generation(
                        &snapshot.connection,
                        snapshot.generation.map(Generation::get),
                        pair.generation,
                    )?;
                }
                tracing::info!(?protocol, "EXERCISED fresh IPv4/IPv6 sessions and selected-pair delivery");
                anyhow::Ok(())
            };
            pulsebeam_runtime::select! {
                result = fresh => result?,
                result = &mut node => {
                    node_observed = true;
                    bail!("production node exited before fresh reconnect: {result:?}");
                }
            }
        }
        anyhow::Ok(())
    }
    .await;
    let cleanup = pulsebeam_runtime::time::timeout(CLEANUP, async {
        let closed = close_agents(&agents).await;
        shutdown.cancel();
        closed?;
        if !node_observed {
            (&mut node).await.context("joining owned node")??;
        }
        anyhow::Ok(())
    })
    .await
    .context("FAILED: 10s owned SDK/node cleanup deadline");
    if !matches!(&cleanup, Ok(Ok(()))) {
        shutdown.cancel();
        node.abort();
        let _ = pulsebeam_runtime::time::timeout(CLEANUP, async {
            for agent in &agents {
                let _ = agent.abort().await;
            }
        })
        .await;
    }
    cleanup??;
    result?;
    tracing::info!("EXERCISED once-bound listener advertisement and owned SDK/node cleanup");
    Ok(())
}

#[pulsebeam_runtime::test(crate = "pulsebeam_runtime::__harness")]
async fn concurrent_dual_stack_sdk_payloads() -> Result<()> {
    let protocol = match std::env::var("PULSEBEAM_NATIVE_ICE_PROTOCOL").as_deref() {
        Err(std::env::VarError::NotPresent) | Ok("udp") => Protocol::Udp,
        Ok("tcp") => Protocol::Tcp,
        _ => bail!("PULSEBEAM_NATIVE_ICE_PROTOCOL must be udp or tcp"),
    };
    pulsebeam_runtime::task::LocalSet::new()
        .run_until(run(DataWitness::WithNative(protocol)))
        .await
}

#[pulsebeam_runtime::test(crate = "pulsebeam_runtime::__harness")]
async fn single_worker_dual_stack_ordered_sdk_payloads() -> Result<()> {
    pulsebeam_runtime::task::LocalSet::new()
        .run_until(run(DataWitness::ReliableUdp { split: false }))
        .await
}

#[pulsebeam_runtime::test(crate = "pulsebeam_runtime::__harness")]
async fn split_worker_dual_stack_ordered_sdk_payloads() -> Result<()> {
    pulsebeam_runtime::task::LocalSet::new()
        .run_until(run(DataWitness::ReliableUdp { split: true }))
        .await
}

#[pulsebeam_runtime::test(crate = "pulsebeam_runtime::__harness")]
async fn concurrent_dual_stack_tcp_sdk_payloads() -> Result<()> {
    pulsebeam_runtime::task::LocalSet::new()
        .run_until(run(DataWitness::TcpOnly))
        .await
}

#[test]
fn answer_evidence_rejects_missing_family_and_preserves_non_candidates() -> Result<()> {
    let answer = "v=0\r\na=ice-ufrag:redacted\r\na=candidate:1 1 udp 1 127.0.0.1 9000 typ host\r\na=candidate:2 1 udp 1 ::1 9000 typ host\r\n";
    let udp = DataWitness::WithNative(Protocol::Udp);
    let (filtered, _) = constrain_answer(answer, Family::V6, 9000, udp)?;
    ensure!(
        filtered == "v=0\r\na=ice-ufrag:redacted\r\na=candidate:2 1 udp 1 ::1 9000 typ host\r\n",
        "non-candidate SDP changed"
    );
    for invalid in [
        answer.replace("::1", "::"),
        answer.replace("9000", "9001"),
        answer.replace("udp", "tcp"),
        filtered,
    ] {
        ensure!(
            constrain_answer(&invalid, Family::V6, 9000, udp).is_err(),
            "invalid advertisement accepted"
        );
    }
    Ok(())
}

#[test]
fn mixed_answer_requires_both_families_per_transport_but_only_passes_native_tcp() -> Result<()> {
    let udp = "a=candidate:1 1 udp 1 127.0.0.1 9000 typ host\r\na=candidate:2 1 udp 1 ::1 9000 typ host\r\n";
    let tcp = udp
        .replace("udp", "tcp")
        .replace("host", "host tcptype passive");
    let answer = format!("{udp}{tcp}");
    let mixed = DataWitness::WithNative(Protocol::Tcp);
    let (filtered, _) = constrain_answer(&answer, Family::V6, 9000, mixed)?;
    assert_eq!(
        filtered,
        "a=candidate:2 1 tcp 1 ::1 9000 typ host tcptype passive\r\n"
    );
    for line in answer.lines() {
        let missing = answer.replace(line, "");
        assert!(constrain_answer(&missing, Family::V6, 9000, mixed).is_err());
    }
    let active = answer.replace("passive", "active");
    assert!(constrain_answer(&active, Family::V6, 9000, mixed).is_err());
    assert!(constrain_answer(&answer, Family::V6, 9000, DataWitness::TcpOnly).is_err());
    Ok(())
}

#[test]
fn qualification_rejects_missing_payload_sequential_peers_and_unretired_graphs() -> Result<()> {
    let gap = DataEvent::Gap {
        participant_id: "v4".into(),
        publication_id: "publication".into(),
        from: 0,
        to: 1,
    };
    ensure!(
        recipient_payload(&gap, "v4", "publication", A_TO_B).is_err(),
        "gap without a complete DATA unit qualified"
    );
    let message = DataEvent::Message {
        track_id: TOPIC.into(),
        publication_id: "publication".into(),
        delivery: DataDelivery::Latest,
        sequence: 0,
        participant_id: "v4".into(),
        data: A_TO_B.to_vec(),
    };
    recipient_payload(&message, "v4", "publication", A_TO_B)?;
    ensure!(
        recipient_payload(&message, "v4", "replacement", A_TO_B).is_err(),
        "different publication from the same sender qualified"
    );
    ensure!(
        recipient_payload(&message, "v6", "publication", A_TO_B).is_err(),
        "wrong sender qualified"
    );
    ensure!(
        recipient_payload(&message, "v4", "publication", B_TO_A).is_err(),
        "wrong payload qualified"
    );
    live_generation(&ConnectionState::Connected, Some(1), 1)?;
    ensure!(
        live_generation(&ConnectionState::Disconnected, Some(1), 1).is_err(),
        "sequential-only peer qualified"
    );
    ensure!(
        live_generation(&ConnectionState::Connected, Some(2), 1).is_err(),
        "replacement peer qualified"
    );
    retired(&ConnectionState::Disconnected, false)?;
    ensure!(
        retired(&ConnectionState::Connected, false).is_err(),
        "live graph qualified as cleanup"
    );
    ensure!(
        retired(&ConnectionState::Disconnected, true).is_err(),
        "unretired statistics qualified as cleanup"
    );
    Ok(())
}

#[test]
fn selected_pair_rejects_unqualified_reports() -> Result<()> {
    let generation = 1;
    let report = json!([
        {"id":"t", "type":"transport", "selectedCandidatePairId":"p"},
        {"id":"p", "type":"candidate-pair", "state":"succeeded", "localCandidateId":"l", "remoteCandidateId":"r"},
        {"id":"l", "type":"local-candidate", "protocol":"udp", "address":"::1", "port":8000},
        {"id":"r", "type":"remote-candidate", "protocol":"udp", "address":"::1", "port":9000}
    ]);
    let stats = |report: &Value| -> Result<WebRtcStatistics> {
        Ok(WebRtcStatistics {
            generation: 1,
            timestamp_us: 1,
            report_json: serde_json::to_vec(report)?,
        })
    };
    selected_pair(
        &stats(&report)?,
        generation,
        Family::V6.address(9000),
        Protocol::Udp,
    )?;
    let mut tcp = report.clone();
    for (index, kind) in [(2, "prflx"), (3, "host")] {
        let candidate = tcp
            .get_mut(index)
            .and_then(Value::as_object_mut)
            .context("test TCP candidate")?;
        candidate.insert("protocol".into(), json!("tcp"));
        candidate.insert("candidateType".into(), json!(kind));
        candidate.insert("tcpType".into(), json!("passive"));
    }
    selected_pair(
        &stats(&tcp)?,
        generation,
        Family::V6.address(9000),
        Protocol::Tcp,
    )?;
    tcp.get_mut(3)
        .and_then(Value::as_object_mut)
        .context("test server TCP candidate")?
        .insert("tcpType".into(), json!("active"));
    ensure!(
        selected_pair(
            &stats(&tcp)?,
            generation,
            Family::V6.address(9000),
            Protocol::Tcp
        )
        .is_err(),
        "non-passive server candidate accepted"
    );
    for (index, key, value) in [
        (0, "selectedCandidatePairId", Value::Null),
        (0, "selectedCandidatePairId", json!("missing")),
        (1, "state", json!("in-progress")),
        (1, "remoteCandidateId", json!("missing")),
        (2, "address", json!("127.0.0.1")),
        (3, "address", Value::Null),
        (3, "address", json!("127.0.0.1")),
        (3, "protocol", json!("tcp")),
        (3, "port", json!(9001)),
    ] {
        let mut invalid = report.clone();
        *invalid
            .get_mut(index)
            .context("test report record")?
            .get_mut(key)
            .context("test report field")? = value;
        ensure!(
            selected_pair(
                &stats(&invalid)?,
                generation,
                Family::V6.address(9000),
                Protocol::Udp
            )
            .is_err(),
            "invalid selected-pair evidence accepted"
        );
    }
    let mut stale = stats(&report)?;
    stale.generation = 2;
    ensure!(
        selected_pair(&stale, generation, Family::V6.address(9000), Protocol::Udp).is_err(),
        "stale generation accepted"
    );
    Ok(())
}
