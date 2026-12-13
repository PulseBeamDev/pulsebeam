use std::{net::IpAddr, rc::Rc, time::Duration};

use anyhow::Context;
use pulsebeam_proto::state::{self as wire, validation};
use pulsebeam_rtc_simulation::{
    DataChannelConfiguration, DataChannelEvent, DataChannelMessage, DataChannelMessageKind,
    DataChannelSendResult, DataChannelState, IceGatheringState, ManagedRuntime, OperationId,
    PeerConfiguration, Session, SessionChannelId, SessionDescription, SessionDescriptionType,
    SessionEvent, SessionPeerId, SessionReceiverId, SessionSourceId, SessionTransceiverId,
    VideoCodecFormat,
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
mod control;
pub(in crate::tests) mod sdp;
pub(super) mod spatial_vp9;

type Native = Session<ManagedRuntime>;

pub(in crate::tests) struct WirePeer {
    media: Option<pulsebeam_agent_core::client_sdp::Context>,
    session: Native,
    peer: SessionPeerId,
    control: SessionChannelId,
    resources: Option<control::Resources>,
    sequence: u16,
    connection: String,
    successor_receipt: Option<Vec<u8>>,
    _lease: Rc<RuntimeLease>,
    _host: NativeHost,
}

pub(in crate::tests) const DATA_ROOM: &str = "native-state-wire";

enum MediaBootstrap {
    AudioResources,
    Ownership,
    EncodedAv1 { remap_payload_types: bool },
    Stock,
    Vp9Receiver,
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
            receipt,
            MediaBootstrap::Ownership,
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
            None,
            MediaBootstrap::AudioResources,
            |session, peer| {
                use pulsebeam_rtc_simulation::{
                    MediaType, RtpTransceiverDirectionValue, RtpTransceiverInit,
                };
                let mut init = RtpTransceiverInit::default();
                init.set_direction(RtpTransceiverDirectionValue::Inactive);
                session.add_transceiver(peer, MediaType::Audio, &init)?;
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
        successor: Option<&[u8]>,
        bootstrap: MediaBootstrap,
        prepare: impl FnOnce(&mut Native, SessionPeerId) -> anyhow::Result<()>,
    ) -> anyhow::Result<(Self, String)> {
        let media = !matches!(bootstrap, MediaBootstrap::Ownership);
        let format = matches!(bootstrap, MediaBootstrap::EncodedAv1 { .. })
            .then(|| VideoCodecFormat::new("AV1"));
        let (lease, mut session) = host.media_session(format)?;
        let mut configuration: pulsebeam_rtc_simulation::RtcConfiguration = PeerConfiguration {
            always_negotiate_data_channels: true,
            ..Default::default()
        }
        .into();
        if media {
            configuration.options.crypto_options =
                pulsebeam_rtc_simulation::CryptoOptions::prefer_gcm();
        }
        let trials = match bootstrap {
            MediaBootstrap::AudioResources | MediaBootstrap::Ownership => "",
            MediaBootstrap::Vp9Receiver => "WebRTC-DependencyDescriptorAdvertised/Enabled/",
            MediaBootstrap::EncodedAv1 { .. } => {
                "WebRTC-RFC8888CongestionControlFeedback/Enabled,offer:true/"
            }
            MediaBootstrap::Stock => concat!(
                "WebRTC-RFC8888CongestionControlFeedback/Enabled,offer:true/",
                "WebRTC-DependencyDescriptorAdvertised/Enabled/",
            ),
        };
        let dependencies = pulsebeam_rtc_simulation::PeerConnectionDependencies::default()
            .field_trials(pulsebeam_rtc_simulation::FieldTrials::parse(trials)?);
        let peer = session.create_peer_with_dependencies(configuration, dependencies)?;
        use pulsebeam_core::rtp_wire::resource::{SCTP_RESOURCE_CHANNEL, SCTP_RESOURCE_LABEL};
        let control = session.create_channel(
            peer,
            SCTP_RESOURCE_LABEL,
            DataChannelConfiguration {
                negotiated: true,
                id: Some(i32::from(SCTP_RESOURCE_CHANNEL)),
                ordered: false,
                max_retransmits: Some(0),
                ..Default::default()
            },
        )?;
        let mut result = Self {
            media: None,
            session,
            peer,
            control,
            resources: None,
            sequence: 0,
            connection: String::new(),
            successor_receipt: None,
            _lease: lease,
            _host: host,
        };
        prepare(&mut result.session, peer)?;
        let remap = matches!(
            bootstrap,
            MediaBootstrap::EncodedAv1 {
                remap_payload_types: true
            }
        );
        let offer = sdp::offer(&mut result.session, peer, remap).await?;
        let expiry = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_secs()
            + 120;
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
        sdp::apply_answer(&mut result.session, peer, answer)
            .await
            .context("public native bootstrap")?;
        while result.session.channel_state(control)? != DataChannelState::Open {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        if media {
            result.resources = Some(control::Resources::new(serde_json::from_value(
                body["resources"].clone(),
            )?));
        }
        let ownership = result
            .current_ownership(!media && successor.is_none())
            .await?;
        anyhow::ensure!(
            ownership.authorization
                == Some(wire::Authorization {
                    expires_at_unix_seconds: i64::try_from(expiry)?,
                    revision: 1,
                }),
            "initial ownership grant"
        );
        result.successor_receipt = ownership.successor.map(|receipt| receipt.proof);
        Ok((result, participant))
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
    super::common::publish_install_witness(|| {
        sdp::prove_joined_rtc_install()?;
        Ok(serde_json::json!({ "carrier": "rtc" }))
    })
}

fn prove_native_opus_resource_lifetime(shards: usize) {
    let seed = std::env::var("PULSEBEAM_SIM_SEED")
        .map(|seed| seed.parse().unwrap())
        .unwrap_or(1);
    crate::sim_rand::set_thread_rng(seed);
    fastrand::seed(seed);
    pulsebeam_runtime::net::shaper::seed_impairments(seed);
    let subnet = reserve_subnet();
    let server = subnet_ip(subnet, 1);
    let publisher = subnet_ip(subnet, 2);
    let mut sim = crate::tests::common::network(seed, Duration::from_secs(20))
        .hosts([server, publisher])
        .expect("valid simulation topology");
    sim.serve(server, move || async move {
        sfu_node_builder(server, pulsebeam_runtime::rand::seeded_rng(seed), shards)
            .run(tokio_util::sync::CancellationToken::new())
            .await
            .map_err(Into::into)
    })
    .expect("register simulation host");
    sim.start(publisher, async move {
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
            anyhow::ensure!(peer.session.channel_state(peer.control)? == DataChannelState::Open);
            peer.session.close_peer(peer.peer)?;
            anyhow::Ok(())
        })
        .await
        .context("Web Opus resource lifetime deadline")??;
        Ok(())
    })
    .expect("register simulation host");
    run_sim_or_timeout(&mut sim, Duration::from_secs(30))
        .expect("Web Opus resource lifetime proof");
}
