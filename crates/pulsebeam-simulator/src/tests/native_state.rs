use std::{net::IpAddr, rc::Rc, time::Duration};

use anyhow::Context;
use pulsebeam_proto::state::{self as wire, codec, validation};
use pulsebeam_rtc_simulation::{
    DataChannel, DataChannelConfiguration, DataChannelEvent, DataChannelMessage,
    DataChannelMessageKind, DataChannelSendResult, DataChannelState, IceGatheringState,
    OperationId, PeerConfiguration, PeerConnection, PeerConnectionEvent, PeerConnectionFactory,
    SessionDescription, SessionDescriptionType,
};

use super::common::{
    DEFAULT_SIM_SHARDS,
    client::create_http_client,
    native::{NativeHost, RuntimeLease},
    reserve_subnet, run_sim_or_timeout, sfu_node_builder, subnet_ip,
};

mod audio;
pub(super) mod av1;
mod bytes;
pub(in crate::tests) mod sdp;
pub(super) mod spatial_vp9;

pub(in crate::tests) struct WirePeer {
    media: Option<pulsebeam_agent_core::client_sdp::Context>,
    peer: PeerConnection,
    control: DataChannel,
    web_audio: Option<audio::control::WebAudio>,
    gathered: bool,
    initial_complete: bool,
    connection: String,
    successor_receipt: Option<Vec<u8>>,
    _factory: PeerConnectionFactory,
    _lease: Rc<RuntimeLease>,
    _host: NativeHost,
}

pub(in crate::tests) const DATA_ROOM: &str = "native-state-wire";

enum MediaBootstrap<'a> {
    AudioResources,
    Ownership,
    External {
        input: &'a pulsebeam_rtc_simulation::EncodedVideoInput,
        remap_payload_types: bool,
    },
    Stock,
    Vp9Receiver,
}

async fn bind_logical_video(
    viewer: &mut WirePeer,
    publication: &str,
    binding: &wire::TrackBinding,
    report_revision: u64,
    previous_source: u64,
) -> anyhow::Result<u64> {
    use wire::logical_subscription_state::Execution;
    let offer = viewer
        .logical_when(1, |state| {
            state.source_revision > previous_source && state.source.is_some()
        })
        .await?;
    anyhow::ensure!(
        offer
            .source
            .as_ref()
            .is_some_and(|source| source.publication_id == publication),
        "logical video intent resolved to a different publication: {offer:?}"
    );
    viewer.report_prepared_receiver(offer.source_revision, report_revision, binding.clone());
    let settled = viewer
        .logical_when(1, |state| {
            state.source_revision >= offer.source_revision && state.execution.is_some()
        })
        .await?;
    anyhow::ensure!(
        settled.source_revision == offer.source_revision
            && settled.execution == Some(Execution::Installed(binding.clone())),
        "logical video receiver did not install: {settled:?}"
    );
    Ok(offer.source_revision)
}

impl WirePeer {
    pub(super) async fn connect_owned(
        host: NativeHost,
        server: IpAddr,
        subject: &str,
        room: &str,
        predecessor: Option<&Self>,
    ) -> anyhow::Result<Self> {
        let receipt = predecessor
            .map(|peer| {
                peer.successor_receipt
                    .as_deref()
                    .context("live successor receipt")
            })
            .transpose()?;
        let (peer, _) = Self::connect_with_peer(
            host,
            (server, 7070).into(),
            subject,
            room,
            (false, receipt),
            Some(MediaBootstrap::Ownership),
            |_, _| Ok(()),
        )
        .await?;
        Ok(peer)
    }

    pub(super) fn connection(&self) -> &str {
        &self.connection
    }

    async fn connect_web_audio(
        host: NativeHost,
        server: IpAddr,
        subject: &str,
        room: &str,
    ) -> anyhow::Result<(Self, String)> {
        Self::connect_with_peer(
            host,
            (server, 7070).into(),
            subject,
            room,
            (true, None),
            Some(MediaBootstrap::AudioResources),
            |_, peer| {
                use pulsebeam_rtc_simulation::{
                    MediaType, RtpTransceiverDirectionValue, RtpTransceiverInit,
                };
                let mut init = RtpTransceiverInit::default();
                init.set_direction(RtpTransceiverDirectionValue::Inactive);
                peer.add_transceiver(MediaType::Audio, &init)?;
                Ok(())
            },
        )
        .await
    }

    async fn connect_with_peer(
        host: NativeHost,
        server: std::net::SocketAddr,
        subject: &str,
        room: &str,
        (media, successor): (bool, Option<&[u8]>),
        bootstrap: Option<MediaBootstrap<'_>>,
        prepare: impl FnOnce(&PeerConnectionFactory, &PeerConnection) -> anyhow::Result<()>,
    ) -> anyhow::Result<(Self, String)> {
        let (_runtime, lease) = host.runtime()?;
        let factory = host.raw_peer_factory(match &bootstrap {
            Some(MediaBootstrap::External { input, .. }) => Some(input.encoder_factory()),
            Some(MediaBootstrap::Stock | MediaBootstrap::Vp9Receiver) => {
                Some(pulsebeam_rtc_simulation::VideoEncoderFactoryHandle::builtin()?)
            }
            Some(MediaBootstrap::AudioResources | MediaBootstrap::Ownership) | None => None,
        })?;
        let mut configuration: pulsebeam_rtc_simulation::RtcConfiguration = PeerConfiguration {
            always_negotiate_data_channels: true,
            ..Default::default()
        }
        .into();
        if media {
            configuration.options.crypto_options =
                pulsebeam_rtc_simulation::CryptoOptions::prefer_gcm();
        }
        let mut dependencies = pulsebeam_rtc_simulation::PeerConnectionDependencies::default();
        if let Some(bootstrap) = &bootstrap {
            let trials = match bootstrap {
                MediaBootstrap::AudioResources | MediaBootstrap::Ownership => "",
                MediaBootstrap::Vp9Receiver => "WebRTC-DependencyDescriptorAdvertised/Enabled/",
                MediaBootstrap::External { .. } => {
                    "WebRTC-RFC8888CongestionControlFeedback/Enabled,offer:true/"
                }
                MediaBootstrap::Stock => concat!(
                    "WebRTC-RFC8888CongestionControlFeedback/Enabled,offer:true/",
                    "WebRTC-DependencyDescriptorAdvertised/Enabled/",
                ),
            };
            dependencies =
                dependencies.field_trials(pulsebeam_rtc_simulation::FieldTrials::parse(trials)?);
        }
        let peer = factory.create_peer_connection_with_dependencies(configuration, dependencies)?;
        let resource_control = matches!(
            bootstrap,
            Some(MediaBootstrap::AudioResources | MediaBootstrap::Ownership)
        );
        let control = if resource_control {
            use pulsebeam_core::rtp_wire::resource::{SCTP_RESOURCE_CHANNEL, SCTP_RESOURCE_LABEL};
            peer.create_data_channel(
                SCTP_RESOURCE_LABEL,
                DataChannelConfiguration {
                    negotiated: true,
                    id: Some(i32::from(SCTP_RESOURCE_CHANNEL)),
                    ordered: false,
                    max_retransmits: Some(0),
                    ..Default::default()
                },
            )?
        } else {
            peer.create_data_channel(
                "v1/sys/signaling",
                DataChannelConfiguration {
                    negotiated: true,
                    id: Some(0),
                    ..Default::default()
                },
            )?
        };
        let mut result = Self {
            media: None,
            peer,
            control,
            web_audio: None,
            gathered: false,
            initial_complete: false,
            connection: String::new(),
            successor_receipt: None,
            _factory: factory,
            _lease: lease,
            _host: host,
        };
        prepare(&result._factory, &result.peer)?;
        let mut offer = result
            .operation(result.peer.create_offer()?)
            .await?
            .context("native offer")?;
        if matches!(
            bootstrap,
            Some(MediaBootstrap::External {
                remap_payload_types: true,
                ..
            })
        ) {
            av1::remap_offer_payload_types(&mut offer.sdp)?;
        }
        result
            .operation(result.peer.set_local_description(offer)?)
            .await?;
        while !result.gathered {
            while let Some(event) = result.peer.try_next_event() {
                result.observe(event);
            }
            if !result.gathered {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        }
        let offer = result
            .peer
            .descriptions()?
            .pending_local
            .context("gathered local offer")?
            .sdp;
        let expiry = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_secs()
            + 60;
        let rooms = if room == DATA_ROOM {
            vec![DATA_ROOM]
        } else {
            vec![DATA_ROOM, room]
        };
        let token = pulsebeam_server::sign_participant_token(
            &pulsebeam_server::insecure_dev_api_key()?,
            &serde_json::from_value(
                serde_json::json!([{"rooms":rooms,"allow":["join","publish","subscribe"]}]),
            )
            .unwrap(),
            subject,
            expiry,
        )?
        .token;
        let body = serde_json::json!({
            "profile": wire::PROFILE, "offer": offer, "room": room, "successor_receipt": successor,
        });
        let request = http::Request::builder()
            .method("POST")
            .uri(format!("http://{server}/api/v1/native/webrtc"))
            .header("Authorization", format!("Bearer {token}"))
            .header("Content-Type", "application/json")
            .header(
                "Idempotency-Key",
                format!(
                    "00000000-0000-4000-8000-{:012}",
                    1 + usize::from(successor.is_some())
                ),
            )
            .body(serde_json::to_vec(&body)?)?;
        let http = create_http_client();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let response = loop {
            let response = http
                .execute(request.clone())
                .await
                .map_err(|error| anyhow::anyhow!(error.to_string()))?;
            if !matches!(
                response.status(),
                http::StatusCode::ACCEPTED | http::StatusCode::SERVICE_UNAVAILABLE
            ) || tokio::time::Instant::now() >= deadline
            {
                break response;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        };
        anyhow::ensure!(
            response.status() == http::StatusCode::CREATED,
            "native bootstrap: {} {}; offered RTP: {:?}",
            response.status(),
            String::from_utf8_lossy(response.body()),
            offer
                .lines()
                .filter(
                    |line| ["m=", "a=rtpmap:", "a=fmtp:", "a=rtcp-fb:", "a=extmap:"]
                        .iter()
                        .any(|prefix| line.starts_with(prefix))
                )
                .collect::<Vec<_>>(),
        );
        result.connection = response.headers()[http::header::LOCATION]
            .to_str()?
            .rsplit('/')
            .next()
            .context("session resource")?
            .to_owned();
        let body: serde_json::Value = serde_json::from_slice(response.body())?;
        let participant = body["participant_id"]
            .as_str()
            .context("canonical participant")?
            .to_owned();
        let answer = body["answer"].as_str().context("native answer")?.to_owned();
        if media {
            result.media = Some(pulsebeam_agent_core::client_sdp::Context::new(
                &offer,
                &answer,
                pulsebeam_agent_core::client_sdp::Capabilities::from_wire(
                    &serde_json::from_value(body["rtp_capabilities"].clone())?,
                )?,
                u32::MAX,
                Default::default(),
            )?);
        }
        result
            .operation(result.peer.set_remote_description(SessionDescription {
                kind: SessionDescriptionType::Answer,
                sdp: answer,
            })?)
            .await?;
        sdp::require_applied_answer(&result.peer).context("public native bootstrap")?;
        while result.control.state() != DataChannelState::Open {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        match bootstrap {
            Some(MediaBootstrap::AudioResources) => {
                result.web_audio = Some(audio::control::WebAudio::new(serde_json::from_value(
                    body["resources"].clone(),
                )?));
                return Ok((result, participant));
            }
            Some(MediaBootstrap::Ownership) => {
                let ownership = result.current_ownership(successor.is_none()).await?;
                anyhow::ensure!(
                    ownership.authorization
                        == Some(wire::Authorization {
                            expires_at_unix_seconds: i64::try_from(expiry)?,
                            revision: 1,
                        }),
                    "initial ownership grant"
                );
                result.successor_receipt = ownership.successor.map(|receipt| receipt.proof);
                return Ok((result, participant));
            }
            _ => {}
        }
        let mut grant = None;
        while !result.initial_complete {
            if let Some(batch) = result.batch()? {
                for record in batch.records {
                    if let Some(value) = record.confirmed
                        && let Some(wire::confirmed_state::Value::Session(session)) = value.value
                    {
                        anyhow::ensure!(session.closed.is_none(), "terminal initial Session");
                        grant = session.authorization;
                        result.successor_receipt =
                            session.successor_receipt.map(|receipt| receipt.proof);
                    }
                }
            }
            if !result.initial_complete {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        }
        anyhow::ensure!(
            grant
                == Some(wire::Authorization {
                    expires_at_unix_seconds: i64::try_from(expiry)?,
                    revision: 1
                }),
            "initial Session grant"
        );
        Ok((result, participant))
    }

    async fn current_ownership(
        &self,
        require_successor: bool,
    ) -> anyhow::Result<wire::ControlOwnershipResult> {
        use pulsebeam_core::rtp_wire::resource::{ResourceSender, SctpResourceRtp};
        use wire::datagram::{self, MAX_CONTROL_BYTES};

        let request = datagram::encode_ownership_request(
            &wire::ControlOwnershipRequest { request: 1 },
            MAX_CONTROL_BYTES,
        )
        .map_err(|err| anyhow::anyhow!("ownership request: {err:?}"))?;
        let client = SctpResourceRtp::new(ResourceSender::Client, MAX_CONTROL_BYTES).unwrap();
        let edge = SctpResourceRtp::new(ResourceSender::Edge, MAX_CONTROL_BYTES).unwrap();
        for sequence in 0..10 {
            let packet = client
                .packet(sequence, 0, &request)
                .context("ownership RTP packet")?;
            anyhow::ensure!(
                self.control.send(DataChannelMessage::binary(packet))
                    == DataChannelSendResult::Sent
            );
            let deadline = tokio::time::Instant::now() + Duration::from_millis(100);
            while tokio::time::Instant::now() < deadline {
                while let Some(event) = self.control.try_next_event() {
                    let DataChannelEvent::Message(message) = event else {
                        continue;
                    };
                    anyhow::ensure!(message.kind == DataChannelMessageKind::Binary);
                    let payload = edge
                        .payload(&message.bytes)
                        .context("ownership result RTP")?;
                    if let Ok(result) =
                        datagram::decode_ownership_result(payload, MAX_CONTROL_BYTES)
                    {
                        anyhow::ensure!(result.closed.is_none(), "terminal ownership result");
                        if result.request == 1
                            && result.authorization.is_some()
                            && (!require_successor || result.successor.is_some())
                        {
                            return Ok(result);
                        }
                    }
                }
                anyhow::ensure!(self.control.state() == DataChannelState::Open);
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        }
        anyhow::bail!("ownership result deadline")
    }

    async fn logical_when(
        &mut self,
        revision: u64,
        accepts: impl Fn(&wire::LogicalSubscriptionState) -> bool,
    ) -> anyhow::Result<wire::LogicalSubscriptionState> {
        loop {
            let value = self.confirmed(1, revision).await?;
            anyhow::ensure!(
                value.rejection.is_none(),
                "logical receiver rejected: {value:?}"
            );
            let Some(wire::confirmed_state::Value::LogicalSubscription(state)) = value.value else {
                anyhow::bail!("logical receiver absent");
            };
            if accepts(&state) {
                return Ok(*state);
            }
        }
    }

    fn report_prepared_receiver(
        &self,
        source_revision: u64,
        revision: u64,
        binding: wire::TrackBinding,
    ) {
        self.send_state(wire::ClientStateRecord {
            owned: 1,
            desired: None,
            execution: Some(wire::ExecutionReport {
                revision,
                outcome: Some(wire::execution_report::Outcome::LogicalReceiver(
                    wire::LogicalReceiverReport {
                        source_revision,
                        outcome: Some(wire::logical_receiver_report::Outcome::Prepared(binding)),
                    },
                )),
            }),
        });
    }

    fn observe(&mut self, event: PeerConnectionEvent) {
        if matches!(
            event,
            PeerConnectionEvent::IceGatheringStateChanged(IceGatheringState::Complete)
        ) {
            self.gathered = true;
        }
    }

    async fn operation(
        &mut self,
        operation: OperationId,
    ) -> anyhow::Result<Option<SessionDescription>> {
        loop {
            while let Some(event) = self.peer.try_next_event() {
                if let PeerConnectionEvent::OperationComplete(completion) = event {
                    anyhow::ensure!(
                        completion.operation_id == operation,
                        "unexpected native operation"
                    );
                    return Ok(completion.result?);
                }
                self.observe(event);
            }
            // The common NativeHost step owns native time and packet pumping.
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }

    fn batch(&mut self) -> anyhow::Result<Option<wire::ServerStateBatch>> {
        while let Some(event) = self.control.try_next_event() {
            if let DataChannelEvent::Message(message) = event {
                anyhow::ensure!(
                    message.kind == DataChannelMessageKind::Binary,
                    "non-binary native control"
                );
                let batch = codec::decode_server(&message.bytes)
                    .map_err(|error| anyhow::anyhow!("StateBatch: {error:?}"))?;
                self.initial_complete |= batch.initial_complete;
                return Ok(Some(batch));
            }
        }
        anyhow::ensure!(
            self.control.state() != DataChannelState::Closed,
            "control channel closed"
        );
        Ok(None)
    }

    fn subscribe_video(&self, room: &str, publisher: &str, track: &str) {
        self.desire(
            1,
            1,
            Some(wire::ResourceSpec {
                declaration: Some(wire::resource_spec::Declaration::LogicalSubscription(
                    wire::LogicalSubscriptionSpec {
                        source: Some(wire::LogicalSourceAddress {
                            room: room.into(),
                            participant_id: publisher.into(),
                            kind: wire::TrackKind::Video as i32,
                            track_id: track.into(),
                        }),
                    },
                )),
                settings: Some(wire::ResourceSettings {
                    enabled: Some(true),
                    receive: Some(wire::resource_settings::Receive::Video(Default::default())),
                }),
            }),
        );
    }

    pub(in crate::tests) async fn remove_owned(
        &mut self,
        reference: u64,
        revision: u64,
    ) -> anyhow::Result<()> {
        self.desire(reference, revision, None);
        let removed = self.confirmed(reference, revision).await?;
        anyhow::ensure!(
            removed.rejection.is_none()
                && matches!(removed.value, Some(wire::confirmed_state::Value::Absent(absent))
                    if absent.reason == wire::AbsenceReason::Removed as i32),
            "resource removal was not confirmed"
        );
        Ok(())
    }

    fn desire(&self, reference: u64, revision: u64, spec: Option<wire::ResourceSpec>) {
        self.send_state(wire::ClientStateRecord {
            owned: reference,
            execution: None,
            desired: Some(wire::DesiredState {
                revision,
                value: Some(match spec {
                    Some(spec) => wire::desired_state::Value::Present(Box::new(spec)),
                    None => wire::desired_state::Value::Absent(true),
                }),
            }),
        });
    }

    fn send_state(&self, record: wire::ClientStateRecord) {
        let bytes = codec::encode_client(&wire::ClientStateBatch {
            records: vec![record],
            ..Default::default()
        })
        .unwrap();
        assert_eq!(
            self.control.send(DataChannelMessage::binary(bytes)),
            DataChannelSendResult::Sent
        );
    }

    async fn confirmed(
        &mut self,
        reference: u64,
        revision: u64,
    ) -> anyhow::Result<wire::ConfirmedState> {
        loop {
            while let Some(batch) = self.batch()? {
                for record in batch.records {
                    if record.key.and_then(|key| key.key)
                        == Some(wire::resource_key::Key::Owned(reference))
                        && let Some(value) = record.confirmed
                        && value.evaluated_revision >= revision
                    {
                        anyhow::ensure!(
                            value.evaluated_revision == revision,
                            "unexpected later evaluation"
                        );
                        return Ok(value);
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }
}

#[test]
fn native_opus_resource_lifetime() {
    prove_native_opus_resource_lifetime(DEFAULT_SIM_SHARDS);
}

#[test]
fn native_opus_resource_lifetime_same_shard() {
    prove_native_opus_resource_lifetime(1);
}

#[test]
#[ignore = "collected by the admission refinement gate"]
fn plain_rtc_install_witness() -> anyhow::Result<()> {
    super::common::publish_install_witness("rtc", || {
        sdp::prove_joined_rtc_install().expect("room-joined WHIP installation");
    })
}

fn prove_native_opus_resource_lifetime(shards: usize) {
    let seed = std::env::var("PULSEBEAM_SIM_SEED")
        .map(|seed| seed.parse().unwrap())
        .unwrap_or(1);
    let _clocks = crate::sim_clock::SimClocksGuard::init();
    crate::sim_rand::set_thread_rng(seed);
    fastrand::seed(seed);
    pulsebeam_runtime::net::shaper::seed_impairments(seed);
    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(20))
        .rng_seed(seed)
        .build();
    let subnet = reserve_subnet();
    let server = subnet_ip(subnet, 1);
    sim.host(server, move || async move {
        sfu_node_builder(server, pulsebeam_runtime::rand::seeded_rng(seed), shards)
            .run(tokio_util::sync::CancellationToken::new())
            .await
            .map_err(Into::into)
    });
    let publisher = subnet_ip(subnet, 2);
    sim.client(publisher, async move {
        tokio::time::timeout(Duration::from_secs(10), async {
            let (mut peer, participant) = WirePeer::connect_web_audio(
                NativeHost::bind(publisher)?,
                server,
                "publisher",
                DATA_ROOM,
            )
            .await?;
            peer.prove_audio_publication(server, &participant, shards > 1)
                .await?;
            anyhow::ensure!(peer.control.state() == DataChannelState::Open);
            peer.peer.close()?;
            anyhow::Ok(())
        })
        .await
        .context("Web Opus resource lifetime deadline")??;
        Ok(())
    });
    run_sim_or_timeout(&mut sim, Duration::from_secs(30))
        .expect("Web Opus resource lifetime proof");
}
