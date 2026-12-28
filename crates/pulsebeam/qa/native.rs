//! Packet client executor for conformance, browser and simulated network tests.
use std::{collections::BTreeMap, net::IpAddr, time::Duration};

use anyhow::{Context, Result, ensure};
use pulsebeam_agent_core::{
    Agent, AgentCommand, AgentConfig, ConnectionState, Effect, Generation, HostEvent, HttpEffect,
    HttpEvent, HttpHeader, HttpMethod, HttpRequest, HttpResponse, MAX_NATIVE_ANSWER_BYTES,
    NativeEffect, NativeEvent, TimerEffect, TimerEvent,
    resource_control::{BindingChange, ResourceControl, Update},
};
use pulsebeam_agent_native::{
    ClientAttempt, ConnectionEntropy,
    bindings::{Bindings, Forwarding},
    pump::{CloseReason, Event, Output},
    udp,
};
use pulsebeam_proto::{
    native::{
        DirectionCapabilities, DirectionalCapabilities, ExtensionForm, OpaqueCapability,
        OpaqueClock,
    },
    state as wire,
};
use pulsebeam_runtime::{
    rand::RngCore,
    time::{Instant, timeout},
};

pub mod opaque;
pub mod placement;

pub trait Signaling {
    fn exchange(&self, request: &HttpRequest) -> impl Future<Output = Result<HttpResponse>>;
}

impl Signaling for reqwest::Client {
    async fn exchange(&self, request: &HttpRequest) -> Result<HttpResponse> {
        execute(self, request).await
    }
}

pub fn client(certificate: &[u8]) -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .add_root_certificate(reqwest::Certificate::from_der(certificate)?)
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(4))
        .build()?)
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub enum JoinCheck {
    Ordinary,
    ReplayPost,
    RefuseFingerprint,
}

pub struct Client {
    ip: IpAddr,
    offer: DirectionCapabilities,
    media_queue_bytes: usize,
    pub video_forwarding: Forwarding,
    pub agent: Agent,
    pub control: ResourceControl,
    pub carriers: BTreeMap<Generation, Carrier>,
    pub last_physical_delete: Option<HttpRequest>,
    pub clock_origin: Instant,
    pub bootstrap_peer: Option<std::net::SocketAddr>,
}

pub type Carrier = packet_client::Leg<pulsebeam_udp::UdpSocket>;

impl Client {
    // Force backpressure before a second full-size primary can be queued.
    pub const SINGLE_PACKET_QUEUE: usize = 2_000;

    pub async fn join(
        http: &impl Signaling,
        config: AgentConfig,
        room: &str,
        ip: IpAddr,
        check: JoinCheck,
    ) -> Result<Box<Self>> {
        Self::join_with_offer(
            http,
            config,
            room,
            ip,
            check,
            Self::offer(wire::CodecFormat::stock_h264()),
            Self::SINGLE_PACKET_QUEUE,
        )
        .await
    }

    pub async fn join_with_offer(
        http: &impl Signaling,
        config: AgentConfig,
        room: &str,
        ip: IpAddr,
        check: JoinCheck,
        offer: DirectionCapabilities,
        media_queue_bytes: usize,
    ) -> Result<Box<Self>> {
        let mut peer = Box::new(Self {
            ip,
            offer,
            media_queue_bytes,
            video_forwarding: Forwarding::Whole,
            agent: Agent::new_native(config)?,
            control: ResourceControl::default(),
            carriers: BTreeMap::new(),
            last_physical_delete: None,
            clock_origin: Instant::now(),
            bootstrap_peer: None,
        });
        peer.command(AgentCommand::Join(room.into()))?;
        peer.lifecycle(http, check, false).await?;
        let expected = if check == JoinCheck::RefuseFingerprint {
            ConnectionState::Disconnected
        } else {
            ConnectionState::Connected
        };
        ensure!(peer.agent.snapshot().connection == expected);
        Ok(peer)
    }

    pub async fn lifecycle(
        &mut self,
        http: &impl Signaling,
        check: JoinCheck,
        replacing: bool,
    ) -> Result<()> {
        let previous = self
            .last_physical_delete
            .as_ref()
            .map(|req| req.uri.clone());
        let mut prepared = None;
        let mut refused_fingerprint = false;
        while let Some(effect) = self.agent.next_effect() {
            match effect {
                Effect::Native(NativeEffect::Prepare { generation }) => {
                    let (socket, attempt, association) = self.prepare(generation).await?;
                    let capabilities = Box::new(attempt.capabilities().clone());
                    prepared = Some((socket, attempt));
                    self.event(HostEvent::Native(NativeEvent::Prepared {
                        generation,
                        capabilities,
                        association,
                    }))?;
                }
                Effect::Http(HttpEffect::Request {
                    operation, request, ..
                }) => {
                    if replacing && request.method == HttpMethod::Delete {
                        ensure!(
                            previous.as_ref() == Some(&request.uri),
                            "deleted the wrong connection"
                        );
                    }
                    let response = http.exchange(&request).await?;
                    if request.method != HttpMethod::Post {
                        ensure!(
                            response.status == 204
                                || (replacing
                                    && request.method == HttpMethod::Delete
                                    && response.status == 410),
                            "unexpected Native HTTP status {}",
                            response.status
                        );
                    } else if response.status == 201 {
                        let location = response
                            .headers
                            .iter()
                            .find(|header| header.name == "location")
                            .context("Native bootstrap lacks a Location")?;
                        let uri = reqwest::Url::parse(&request.uri)?.join(&location.value)?;
                        let auth = request
                            .headers
                            .iter()
                            .find(|header| header.name.eq_ignore_ascii_case("authorization"))
                            .context("Native bootstrap lacks Authorization")?;
                        self.last_physical_delete = Some(HttpRequest {
                            method: HttpMethod::Delete,
                            uri: uri.into(),
                            headers: vec![auth.clone()],
                            body: Vec::new(),
                        });
                    }
                    if check == JoinCheck::ReplayPost
                        && request.method == HttpMethod::Post
                        && response.status == 201
                    {
                        let repeated = http.exchange(&request).await?;
                        ensure!(
                            repeated.status == response.status
                                && repeated.body == response.body
                                && repeated
                                    .headers
                                    .iter()
                                    .find(|header| header.name == "location")
                                    == response
                                        .headers
                                        .iter()
                                        .find(|header| header.name == "location"),
                            "idempotent Native replay changed the image"
                        );
                    }
                    self.event(HostEvent::Http(HttpEvent::Response {
                        operation,
                        response,
                    }))?;
                }
                Effect::Native(NativeEffect::ApplyBootstrap {
                    generation,
                    connection,
                    bootstrap,
                }) => {
                    let (mut socket, attempt) = prepared
                        .take()
                        .context("bootstrap without prepared Native carrier")?;
                    let now = Instant::now();
                    let mut answer = *bootstrap;
                    if check == JoinCheck::RefuseFingerprint {
                        use pulsebeam_proto::native::{AssociationRole, UdpAssociation};
                        let (ufrag, password, mut fingerprint, candidates) =
                            answer.association.into_parameters();
                        let [first, ..] = &mut fingerprint;
                        *first ^= 1;
                        answer.association = UdpAssociation::new(
                            AssociationRole::Edge,
                            ufrag,
                            password,
                            fingerprint,
                            candidates,
                        )?;
                    }
                    let mut session =
                        Box::new(attempt.establish(generation.get(), answer, now.into())?);
                    let rejected = timeout(Duration::from_secs(4), async {
                        loop {
                            let at =
                                udp::receive(&mut socket, &mut session, Instant::now().into())?;
                            match session.poll_output(at)? {
                                Output::Send(write) => {
                                    let peer = write.datagram()?.remote;
                                    if !udp::submit(&mut socket, write)? {
                                        socket.writable().await?;
                                        continue;
                                    }
                                    self.bootstrap_peer = Some(peer);
                                }
                                Output::Event(event) if event.connected() => {
                                    ensure!(
                                        check != JoinCheck::RefuseFingerprint,
                                        "wrong fingerprint established protected Native control"
                                    );
                                    return Ok::<_, anyhow::Error>(false);
                                }
                                Output::Event(_) => (),
                                Output::Closed(CloseReason::TransportFailure)
                                    if check == JoinCheck::RefuseFingerprint =>
                                {
                                    return Ok(true);
                                }
                                Output::Closed(reason) => {
                                    anyhow::bail!("Native RTC closed before ready: {reason:?}")
                                }
                                Output::Idle(Some(deadline)) => {
                                    let wait =
                                        deadline.saturating_duration_since(Instant::now().into());
                                    if let Ok(result) = timeout(wait, socket.readable()).await {
                                        result?;
                                    }
                                }
                                Output::Idle(None) => socket.readable().await?,
                                Output::Discarded => {
                                    anyhow::bail!("media offered before Native readiness")
                                }
                            }
                        }
                    })
                    .await
                    .context("Native secure path did not settle")??;
                    if rejected {
                        refused_fingerprint = true;
                        self.command(AgentCommand::Disconnect)?;
                        continue;
                    }
                    let (carrier, ready) = Carrier::ready(socket, session, generation, connection)?;
                    ensure!(self.carriers.insert(generation, carrier).is_none());
                    self.event(HostEvent::Native(ready))?;
                }
                Effect::Native(NativeEffect::Authorization {
                    generation,
                    revision,
                    disclosure,
                }) => {
                    let elapsed = self.control_time(Instant::now());
                    let carrier = self
                        .carriers
                        .get_mut(&generation)
                        .context("authorization without carrier")?;
                    carrier.authorize(&mut self.control, revision, disclosure, elapsed)?;
                }
                Effect::Native(NativeEffect::Fence { generation }) => {
                    self.carriers
                        .get_mut(&generation)
                        .context("fence without predecessor")?
                        .fence(&mut self.control)?;
                }
                Effect::Native(NativeEffect::Close { generation }) => {
                    if let Some(mut carrier) = self.carriers.remove(&generation) {
                        carrier.fence(&mut self.control)?;
                    }
                    self.event(HostEvent::Native(NativeEvent::Closed { generation }))?;
                }
                Effect::Native(NativeEffect::Reconcile { generation }) => {
                    self.install(generation)?;
                }
                Effect::Timer(TimerEffect::Schedule { timer, after })
                    if after.is_zero() || prepared.is_some() =>
                {
                    if !after.is_zero() {
                        pulsebeam_runtime::time::sleep(after).await;
                    }
                    self.event(HostEvent::Timer(TimerEvent::Fired { timer }))?;
                }
                Effect::Http(HttpEffect::Cancel { .. })
                | Effect::Timer(TimerEffect::Cancel { .. }) => (),
                other => anyhow::bail!("unexpected effect in live Native lifecycle: {other:?}"),
            }
        }
        ensure!(check != JoinCheck::RefuseFingerprint || refused_fingerprint);
        Ok(())
    }

    async fn prepare(
        &mut self,
        generation: Generation,
    ) -> Result<(
        pulsebeam_udp::UdpSocket,
        ClientAttempt,
        pulsebeam_proto::native::UdpAssociation,
    )> {
        let ip = self.ip;
        #[cfg(target_os = "linux")]
        let (socket, candidates) = udp::bind_candidates(vec![ip]).await?;
        #[cfg(not(target_os = "linux"))]
        let (socket, candidates) = {
            let socket = pulsebeam_udp::bind(pulsebeam_udp::BindOptions::new((ip, 0).into()))
                .await?
                .activate()?;
            let candidates = vec![socket.local_addr()];
            (socket, candidates)
        };
        let (attempt, association) = Self::prepare_with_offer(
            generation.get(),
            candidates,
            self.offer.clone(),
            self.media_queue_bytes,
        )?;
        Ok((socket, attempt, association))
    }

    pub fn prepare_attempt(
        generation: u64,
        candidates: Vec<std::net::SocketAddr>,
        video: wire::CodecFormat,
    ) -> Result<(ClientAttempt, pulsebeam_proto::native::UdpAssociation)> {
        Self::prepare_with_offer(
            generation,
            candidates,
            Self::offer(video),
            Self::SINGLE_PACKET_QUEUE,
        )
    }

    pub fn video_capability(video: wire::CodecFormat) -> wire::RtpCodecCapability {
        wire::RtpCodecCapability {
            format: Some(video),
            feedback: vec!["ack ccfb".into(), "nack".into(), "nack pli".into()],
            rtx_supported: true,
            ..Default::default()
        }
    }

    pub fn offer(video: wire::CodecFormat) -> DirectionCapabilities {
        let rtp = wire::RtpCapabilities {
            codecs: vec![
                wire::RtpCodecCapability {
                    format: Some(wire::CodecFormat::stock_opus()),
                    feedback: vec!["ack ccfb".into()],
                    ..Default::default()
                },
                Self::video_capability(video),
            ],
            header_extensions: vec![
                wire::RtpHeaderExtensionType::RtpHeaderExtensionMid
                    .as_str()
                    .into(),
                pulsebeam_agent_native::media::descriptor::WEBRTC_URI.into(),
                wire::RtpHeaderExtensionType::RtpHeaderExtensionAbsoluteCaptureTime.into(),
            ],
            rtcp_modes: vec![
                wire::RtcpMode::Compound.as_str().into(),
                wire::RtcpMode::ReducedSize.as_str().into(),
            ],
        };
        DirectionCapabilities {
            rtp,
            extension_forms: vec![ExtensionForm::Mixed, ExtensionForm::OneByte],
            opaque: vec![
                OpaqueCapability {
                    clock_rate: OpaqueClock::Khz90,
                    rtx_supported: true,
                    feedback: vec!["ack ccfb".into(), "nack".into(), "nack pli".into()],
                },
                OpaqueCapability {
                    clock_rate: OpaqueClock::Khz48,
                    rtx_supported: false,
                    feedback: vec!["ack ccfb".into()],
                },
            ],
        }
    }

    fn prepare_with_offer(
        generation: u64,
        candidates: Vec<std::net::SocketAddr>,
        directional: DirectionCapabilities,
        media_queue_bytes: usize,
    ) -> Result<(ClientAttempt, pulsebeam_proto::native::UdpAssociation)> {
        let mut seed = [0; 32];
        pulsebeam_runtime::rand::os_rng().fill_bytes(&mut seed);
        let capabilities = DirectionalCapabilities {
            client_to_edge: directional.clone(),
            edge_to_client: directional,
        };
        Ok(ClientAttempt::prepare(
            generation,
            capabilities,
            candidates,
            pulsebeam_agent_native::ConnectionLimits {
                max_queued_media_bytes: media_queue_bytes,
                ..Default::default()
            },
            ConnectionEntropy::new(seed),
        )?)
    }

    pub fn command(&mut self, command: AgentCommand) -> Result<()> {
        Ok(self
            .agent
            .command_at(command, self.control_time(Instant::now()))?)
    }

    pub fn event(&mut self, event: HostEvent) -> Result<()> {
        Ok(self
            .agent
            .handle_at(event, self.control_time(Instant::now()))?)
    }

    pub fn active(&self) -> Result<Generation> {
        self.agent
            .snapshot()
            .generation
            .context("missing active Native generation")
    }

    pub fn generation(&self) -> Result<u64> {
        self.active().map(Generation::get)
    }

    pub fn carrier(&self, generation: Generation) -> Result<&Carrier> {
        self.carriers
            .get(&generation)
            .context("missing active Native carrier")
    }

    pub fn bindings(&self) -> Result<&Bindings> {
        Ok(&self.carrier(self.active()?)?.bindings)
    }

    pub fn bindings_mut(&mut self) -> Result<&mut Bindings> {
        let active = self.active()?;
        Ok(&mut self
            .carriers
            .get_mut(&active)
            .context("missing active Native carrier")?
            .bindings)
    }

    pub fn control_time(&self, now: Instant) -> Duration {
        now.saturating_duration_since(self.clock_origin)
    }

    pub async fn leave(&mut self, http: &impl Signaling) -> Result<()> {
        self.command(AgentCommand::Disconnect)?;
        self.lifecycle(http, JoinCheck::Ordinary, false).await?;
        ensure!(
            self.agent.snapshot().connection == ConnectionState::Disconnected
                && self.carriers.is_empty()
        );
        Ok(())
    }

    pub fn reconcile(&mut self, generation: Generation) -> Result<Vec<BindingChange>> {
        let elapsed = self.control_time(Instant::now());
        let carrier = self
            .carriers
            .get(&generation)
            .context("missing active Native carrier")?;
        Ok(carrier
            .bindings
            .reconcile(&mut self.agent, &mut self.control, generation, elapsed)?)
    }

    fn install(&mut self, generation: Generation) -> Result<()> {
        for change in self.reconcile(generation)? {
            match change {
                BindingChange::Prepare(_) => {
                    self.prepare_change(change)?;
                }
                BindingChange::Retire { .. } | BindingChange::Unsupported(_) => {
                    self.bindings_mut()?.apply(change)?;
                }
            }
        }
        Ok(())
    }

    pub fn observe(&mut self, update: Update) -> Result<()> {
        let generation = self.active()?;
        match update {
            Update::Source | Update::Catalog { .. } => self.install(generation)?,
            Update::Resource(result) => {
                let ready = self.bindings()?.live(result.resource).is_some();
                self.agent
                    .observe_native_resource(&self.control, generation, result, ready);
            }
            Update::ResourceRefused(refusal) => anyhow::bail!("Native refusal: {refusal:?}"),
            Update::Session { .. } => anyhow::bail!("unexpected session update during exchange"),
        }
        Ok(())
    }

    pub fn prepare_change(
        &mut self,
        change: BindingChange,
    ) -> Result<(u64, u32, wire::NativeRtpInstance)> {
        let BindingChange::Prepare(preparation) = &change else {
            anyhow::bail!("expected cold preparation: {change:?}");
        };
        let preparation = preparation.clone();
        let resource = preparation.resource();
        let profile = preparation.profile_id();
        let cname = self.carrier(self.active()?)?.connection.as_str().to_owned();
        self.bindings_mut()?.apply(change)?;
        let at = Instant::now();
        let mut rng = pulsebeam_runtime::rand::os_rng();
        let forwarding = match preparation.target() {
            pulsebeam_agent_core::NativeResource::MediaPublication(
                pulsebeam_agent_core::MediaSlot::LocalVideo(_),
            ) => self.video_forwarding,
            _ => Forwarding::Whole,
        };
        let prepared =
            self.bindings_mut()?
                .prepare_allocated(&preparation, &cname, forwarding, || Some(rng.next_u32()))?;
        ensure!(self.bindings()?.live(resource).is_none());
        let (target, instance) = prepared.into_parts();
        self.control
            .binding_prepared(&target, instance.clone(), self.control_time(at))?;
        Ok((resource, profile, instance))
    }

    pub fn drive<T>(
        &mut self,
        now: Instant,
        observe: impl FnMut(&mut Bindings, std::time::Instant, Event, Option<Update>) -> Option<T>,
    ) -> Result<Option<T>> {
        match self.turn(now, observe)? {
            udp::Turn::Observed(result) => Ok(Some(result)),
            udp::Turn::Yield | udp::Turn::Blocked | udp::Turn::Idle(_) => Ok(None),
            udp::Turn::Closed(reason) => anyhow::bail!("Native RTC closed: {reason:?}"),
        }
    }

    pub fn turn<T>(
        &mut self,
        now: Instant,
        observe: impl FnMut(&mut Bindings, std::time::Instant, Event, Option<Update>) -> Option<T>,
    ) -> Result<udp::Turn<T>> {
        let active = self.active()?;
        let carrier = self
            .carriers
            .get_mut(&active)
            .context("missing active Native carrier")?;
        Ok(udp::drive(
            &mut carrier.socket,
            &mut carrier.bindings,
            &mut self.control,
            now.into(),
            self.clock_origin.into(),
            const { std::num::NonZeroUsize::new(32).unwrap() },
            observe,
        )?)
    }
}

pub async fn execute(client: &reqwest::Client, request: &HttpRequest) -> Result<HttpResponse> {
    let method = match request.method {
        HttpMethod::Post => reqwest::Method::POST,
        HttpMethod::Patch => reqwest::Method::PATCH,
        HttpMethod::Delete => reqwest::Method::DELETE,
    };
    let mut builder = client.request(method, &request.uri);
    for header in &request.headers {
        builder = builder.header(&header.name, &header.value);
    }
    let mut response = builder.body(request.body.clone()).send().await?;
    let mut reply = HttpResponse {
        effective_uri: Some(response.url().to_string()),
        status: response.status().as_u16(),
        headers: response
            .headers()
            .iter()
            .filter_map(|(name, value)| {
                Some(HttpHeader {
                    name: name.to_string(),
                    value: value.to_str().ok()?.into(),
                })
            })
            .collect(),
        body: Vec::new(),
    };
    while let Some(chunk) = response.chunk().await? {
        ensure!(reply.body.len().saturating_add(chunk.len()) <= MAX_NATIVE_ANSWER_BYTES);
        reply.body.extend_from_slice(&chunk);
    }
    Ok(reply)
}
