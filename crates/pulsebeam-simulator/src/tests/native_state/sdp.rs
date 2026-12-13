use super::*;
use crate::tests::common::media_claims::{self, MediaClaim};
use http::StatusCode;
use pulsebeam_agent_core::client_sdp as client;
use pulsebeam_rtc_simulation::{
    CryptoOptions, MediaType, RtcConfiguration, RtpHeaderExtensionDirection,
    RtpTransceiverDirection, RtpTransceiverDirectionValue, VideoFrame,
};

async fn operation(
    session: &mut Native,
    peer: SessionPeerId,
    operation: OperationId,
) -> anyhow::Result<Option<SessionDescription>> {
    loop {
        while let Some(event) = session.try_peer_event(peer)? {
            if let SessionEvent::OperationComplete(completion) = event {
                anyhow::ensure!(
                    completion.operation_id == operation,
                    "unexpected SDP operation"
                );
                return Ok(completion.result?);
            }
        }
        // The shared NativeHost step owns time and packet pumping.
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}

pub(super) async fn offer(
    session: &mut Native,
    peer: SessionPeerId,
    remap: bool,
) -> anyhow::Result<String> {
    let create = session.create_offer(peer)?;
    let mut offer = operation(session, peer, create)
        .await?
        .context("native offer")?;
    if remap {
        av1::remap_offer_payload_types(&mut offer.sdp)?;
    }
    let set = session.set_local_description(peer, offer)?;
    operation(session, peer, set).await?;
    while session.peer_ice_gathering_state(peer)? != IceGatheringState::Complete {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    Ok(session
        .descriptions(peer)?
        .pending_local
        .context("gathered local offer")?
        .sdp)
}

pub(in crate::tests) async fn connect_sdp_peer(
    session: &mut Native,
    peer: SessionPeerId,
    server: IpAddr,
    endpoint: &str,
    identity: &str,
    permissions: &[&str],
) -> anyhow::Result<SdpResource> {
    let request =
        SdpRequest::gather(session, peer, server, endpoint, identity, permissions, 60).await?;
    let response = request.post().await?;
    request.apply(session, peer, response).await
}

pub(super) async fn apply_answer(
    session: &mut Native,
    peer: SessionPeerId,
    sdp: String,
) -> anyhow::Result<String> {
    let set = session.set_remote_description(
        peer,
        SessionDescription {
            kind: SessionDescriptionType::Answer,
            sdp,
        },
    )?;
    operation(session, peer, set).await?;
    let descriptions = session.descriptions(peer)?;
    anyhow::ensure!(
        descriptions.pending_local.is_none()
            && descriptions.pending_remote.is_none()
            && descriptions
                .current_local
                .is_some_and(|sdp| sdp.kind == SessionDescriptionType::Offer),
        "offer/answer did not become current"
    );
    let answer = descriptions
        .current_remote
        .context("current remote answer")?;
    anyhow::ensure!(answer.kind == SessionDescriptionType::Answer);
    Ok(answer.sdp)
}

struct SdpRequest {
    endpoint: String,
    token: String,
    offer: String,
}

type HttpResponse = http::Response<Vec<u8>>;

pub(in crate::tests) struct SdpResource {
    location: String,
    token: String,
    pub(super) answer: String,
}

impl SdpRequest {
    async fn gather(
        session: &mut Native,
        peer: SessionPeerId,
        server: IpAddr,
        endpoint: &str,
        identity: &str,
        permissions: &[&str],
        ttl: u64,
    ) -> anyhow::Result<Self> {
        let offer = offer(session, peer, false).await?;
        let expiry = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_secs()
            + ttl;
        let token = pulsebeam_server::sign_participant_token(
            &pulsebeam_server::insecure_dev_api_key()?,
            &serde_json::from_value(
                serde_json::json!([{"rooms":[DATA_ROOM],"allow":permissions}]),
            )?,
            identity,
            expiry,
        )?
        .token;
        Ok(Self {
            endpoint: format!("http://{server}:7070/api/v1/{endpoint}"),
            token,
            offer,
        })
    }

    async fn post(&self) -> anyhow::Result<HttpResponse> {
        let request = http::Request::builder()
            .method("POST")
            .uri(self.endpoint.as_str())
            .header("Authorization", format!("Bearer {}", self.token))
            .header("Content-Type", "application/sdp")
            .body(self.offer.as_bytes().to_vec())?;
        create_http_client()
            .execute(request)
            .await
            .map_err(|error| anyhow::anyhow!(error.to_string()))
    }

    async fn apply(
        &self,
        session: &mut Native,
        peer: SessionPeerId,
        response: HttpResponse,
    ) -> anyhow::Result<SdpResource> {
        require_status(&response, StatusCode::CREATED, "")?;
        anyhow::ensure!(
            response
                .headers()
                .get(http::header::CONTENT_TYPE)
                .is_some_and(|value| value == "application/sdp")
        );
        let location = response
            .headers()
            .get(http::header::LOCATION)
            .context("SDP resource Location")?
            .to_str()?
            .to_owned();
        let endpoint: http::Uri = self.endpoint.parse()?;
        let resource: http::Uri = location.parse()?;
        anyhow::ensure!(
            resource.scheme() == endpoint.scheme() && resource.authority() == endpoint.authority(),
            "SDP Location left the admitting origin"
        );
        let answer = apply_answer(session, peer, String::from_utf8(response.into_body())?).await?;
        Ok(SdpResource {
            location,
            token: self.token.clone(),
            answer,
        })
    }
}

fn require_status(response: &HttpResponse, status: StatusCode, detail: &str) -> anyhow::Result<()> {
    let body = String::from_utf8_lossy(response.body());
    anyhow::ensure!(
        response.status() == status && body.contains(detail),
        "expected {status} ({detail}), got {} {body}",
        response.status()
    );
    if !status.is_success() {
        anyhow::ensure!(
            !response.headers().contains_key(http::header::LOCATION),
            "rejected creation returned a resource"
        );
    }
    Ok(())
}

impl SdpResource {
    pub(in crate::tests) async fn delete(&self) -> anyhow::Result<()> {
        let request = http::Request::builder()
            .method("DELETE")
            .uri(self.location.as_str())
            .header("Authorization", format!("Bearer {}", self.token))
            .body(Vec::new())?;
        let response = create_http_client()
            .execute(request)
            .await
            .map_err(|error| anyhow::anyhow!(error.to_string()))?;
        require_status(&response, StatusCode::NO_CONTENT, "")
    }
}

pub(in crate::tests) async fn wait_sdp_dtls(
    session: &mut Native,
    peer: SessionPeerId,
    mid: &[u8],
) -> anyhow::Result<()> {
    let transport = session
        .peer_dtls_transport_by_mid(peer, mid)?
        .context("SDP media transport")?;
    tokio::time::timeout(Duration::from_secs(2), async {
        while session.dtls_information(transport)?.state()
            != pulsebeam_rtc_simulation::DtlsTransportState::Connected
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Ok(())
    })
    .await
    .context("SDP DTLS connection deadline")?
}

pub(in crate::tests) const WIDTH: u32 = 160;
pub(in crate::tests) const HEIGHT: u32 = 96;
pub(in crate::tests) const WHIP_CAMERA: &str = "whip?room=native-state-wire&track=video.whip-h264";
pub(in crate::tests) const CAMERA_OWNER: &str = "whip-camera";
const WHEP_CAMERA: &str = "whep?track=native-state-wire.whip-camera.video.whip-h264";
const SOURCE_UNAVAILABLE: &str = "requested receive source is unavailable";

pub(in crate::tests) fn camera(
    session: &mut Native,
    direction: RtpTransceiverDirection,
    mode: &[u8],
    profile_level: &[u8],
) -> anyhow::Result<(SessionPeerId, SessionSourceId, SessionTransceiverId)> {
    let capability = session
        .get_rtp_sender_capabilities(MediaType::Video)?
        .codecs()
        .into_iter()
        .find(|codec| {
            let base = codec.base_codec();
            let parameters = base.parameters();
            base.name_bytes().eq_ignore_ascii_case(b"h264")
                && parameters
                    .iter()
                    .any(|p| p.key == b"packetization-mode" && p.value == mode)
                && parameters
                    .iter()
                    .any(|p| p.key == b"profile-level-id" && p.value == profile_level)
        })
        .context("stock H.264 packetization capability")?;
    let mut config: RtcConfiguration = PeerConfiguration::default().into();
    config.options.crypto_options = CryptoOptions::prefer_gcm();
    let peer = session.create_peer_with_configuration(config)?;
    let source = session.create_raw_video_source()?;
    let transceiver = session.publish_video(peer, source, "whip-h264", direction, &[])?;
    session.set_rtp_codec_preferences(transceiver, &[capability])?;
    let mut extensions = session.header_extensions_to_negotiate(transceiver)?;
    for extension in &mut extensions {
        if extension.uri() == pulsebeam_core::dd::URI {
            extension.direction = RtpHeaderExtensionDirection::Stopped;
        }
    }
    session.set_header_extensions_to_negotiate(transceiver, &extensions)?;
    Ok((peer, source, transceiver))
}

pub(in crate::tests) fn push_camera(
    session: &mut Native,
    source: SessionSourceId,
    frame: u32,
    luma: u8,
) -> anyhow::Result<()> {
    let area = usize::try_from(WIDTH * HEIGHT)?;
    let mut pixels = vec![128; area * 3 / 2];
    pixels[..area].fill(luma);
    session.push_raw_video(
        source,
        &VideoFrame::i420(
            WIDTH,
            HEIGHT,
            pixels,
            super::super::common::native::now_us()?,
            frame * 3000,
        )?,
    )?;
    Ok(())
}

pub(in crate::tests) async fn require_camera_sdp(
    session: &mut Native,
    peer: SessionPeerId,
    media: SessionTransceiverId,
    resource: &SdpResource,
    direction: RtpTransceiverDirection,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        session.current_direction_value(media)?
            == Some(match direction {
                RtpTransceiverDirection::SendOnly => RtpTransceiverDirectionValue::SendOnly,
                RtpTransceiverDirection::ReceiveOnly => RtpTransceiverDirectionValue::ReceiveOnly,
                _ => anyhow::bail!("camera must be unidirectional"),
            }),
        "wrong applied H.264 media direction"
    );
    let mid = session
        .transceiver_mid(media)?
        .context("negotiated video MID")?;
    let section = client::inspect(&resource.answer)?
        .into_iter()
        .find(|section| section.mid == mid && section.kind == client::Kind::Video)
        .context("applied H.264 media section")?;
    anyhow::ensure!(
        matches!(section.codecs.as_slice(), [codec] if codec.parameters.name == "h264"
            && codec.parameters.fmtp.get("packetization-mode").is_some_and(|mode| mode == "1"))
            && !resource.answer.contains(pulsebeam_core::dd::URI),
        "WHIP/WHEP must negotiate one ordinary H.264 codec without DD: {section:?}",
    );
    wait_sdp_dtls(session, peer, mid.as_bytes()).await
}

async fn join_whip_camera(
    session: &mut Native,
    peer: SessionPeerId,
    server: IpAddr,
) -> anyhow::Result<SdpResource> {
    connect_sdp_peer(
        session,
        peer,
        server,
        WHIP_CAMERA,
        CAMERA_OWNER,
        &["join", "publish"],
    )
    .await
}

async fn prove_h264(host: &NativeHost, server: IpAddr, cross_shard: bool) -> anyhow::Result<()> {
    use RtpTransceiverDirection::{ReceiveOnly, SendOnly};

    let (_lease, mut session) = host.media_session(None)?;
    let (receiver, _, receive) = camera(&mut session, ReceiveOnly, b"1", b"42001f")?;
    let request = SdpRequest::gather(
        &mut session,
        receiver,
        server,
        WHEP_CAMERA,
        "whep-camera-viewer",
        &["subscribe"],
        60,
    )
    .await?;
    require_status(
        &request.post().await?,
        StatusCode::SERVICE_UNAVAILABLE,
        SOURCE_UNAVAILABLE,
    )?;
    anyhow::ensure!(session.descriptions(receiver)?.current_remote.is_none());
    let (publisher, source, sender) = camera(&mut session, SendOnly, b"1", b"42001f")?;
    let whip = join_whip_camera(&mut session, publisher, server).await?;
    require_camera_sdp(&mut session, publisher, sender, &whip, SendOnly).await?;
    for frame in 1..=8 {
        push_camera(&mut session, source, frame, 40)?;
        tokio::time::sleep(Duration::from_millis(34)).await;
    }

    if !cross_shard {
        let (incompatible, _, _) = camera(&mut session, ReceiveOnly, b"0", b"42001f")?;
        let rejected = SdpRequest::gather(
            &mut session,
            incompatible,
            server,
            WHEP_CAMERA,
            "whep-mode-zero-viewer",
            &["subscribe"],
            60,
        )
        .await?;
        require_status(
            &rejected.post().await?,
            StatusCode::NOT_ACCEPTABLE,
            "requested receive source is incompatible with the offer",
        )?;
        anyhow::ensure!(session.descriptions(incompatible)?.current_remote.is_none());
        session.close_peer(incompatible)?;
    }

    let before = media_claims::direct_matches(cross_shard);
    let whep = request
        .apply(&mut session, receiver, request.post().await?)
        .await?;
    require_camera_sdp(&mut session, receiver, receive, &whep, ReceiveOnly).await?;

    let sink = session.receiver(receive)?;
    session.attach_raw_video(sink)?;
    let udp = host.observe_udp_rtp(server);
    const MIN_DECODED_FRAMES: usize = 3;
    let mut decoded = std::collections::BTreeSet::new();
    for frame in 9..=48 {
        push_camera(&mut session, source, frame, 140)?;
        tokio::time::sleep(Duration::from_millis(34)).await;
        while let Some(picture) = session.try_raw_video_frame(sink)? {
            assert_eq!((picture.width, picture.height), (WIDTH, HEIGHT));
            anyhow::ensure!(
                picture.buffer.as_bytes()[0].abs_diff(140) <= 8,
                "WHEP output was not from the post-answer source window"
            );
            decoded.insert(picture.rtp_timestamp);
        }
        if decoded.len() >= MIN_DECODED_FRAMES {
            break;
        }
    }
    let peaks = udp.peaks();
    anyhow::ensure!(
        decoded.len() >= MIN_DECODED_FRAMES,
        "WHEP did not decode fresh Fabric H.264 (cross_shard={cross_shard}): {decoded:?}, UDP {peaks:?}"
    );
    media_claims::assert_direct_delivery(cross_shard, before);
    anyhow::ensure!(
        peaks.sent_count > 0 && peaks.received_count > 0 && peaks.received <= 1_216,
        "H.264 protected WHEP datagrams exceeded the route budget: {peaks:?}",
    );
    media_claims::emit(MediaClaim {
        predicate: "source-frames-decoded",
        source_endpoint: "whip",
        receiver_endpoint: "whep",
        direction: "publish-to-subscribe",
        path: media_claims::local_path(cross_shard),
        grade: "decoded",
        codec: "h264",
        structure: "l1t1",
        admission: "admitted",
        startup: "warm",
        protection: "none",
        fault: "none",
        sample_min_frames: MIN_DECODED_FRAMES,
    })?;
    whep.delete().await?;
    if !cross_shard {
        whep.delete().await?;
    }
    whip.delete().await?;
    session.close_peer(receiver)?;
    session.close_peer(publisher)?;
    require_status(
        &request.post().await?,
        StatusCode::SERVICE_UNAVAILABLE,
        SOURCE_UNAVAILABLE,
    )?;
    Ok(())
}

#[test]
fn public_rtc_same_shard() -> anyhow::Result<()> {
    prove_public_rtc(1)
}

#[test]
fn public_rtc_cross_shard() -> anyhow::Result<()> {
    prove_public_rtc(2)
}

enum PublicRtcCase {
    JoinedInstall,
    Media,
}

fn prove_public_rtc(shards: usize) -> anyhow::Result<()> {
    run_public_rtc(shards, PublicRtcCase::Media)
}

pub(super) fn prove_joined_rtc_install() -> anyhow::Result<()> {
    run_public_rtc(1, PublicRtcCase::JoinedInstall)
}

fn run_public_rtc(shards: usize, case: PublicRtcCase) -> anyhow::Result<()> {
    let seed = super::super::common::sim_seed();
    crate::sim_rand::set_thread_rng(seed);
    fastrand::seed(seed);
    let subnet = reserve_subnet();
    let (server, client) = (subnet_ip(subnet, 1), subnet_ip(subnet, 2));
    let mut sim =
        crate::tests::common::network(seed, Duration::from_secs(15)).hosts([server, client])?;
    sim.serve(server, move || async move {
        sfu_node_builder(server, pulsebeam_runtime::rand::seeded_rng(seed), shards)
            .run(tokio_util::sync::CancellationToken::new())
            .await
            .map_err(Into::into)
    })?;
    sim.start(client, async move {
        let host = NativeHost::bind(client)?;
        match case {
            PublicRtcCase::JoinedInstall => {
                let (_lease, mut session) = host.media_session(None)?;
                let (publisher, _source, _sender) = camera(
                    &mut session,
                    RtpTransceiverDirection::SendOnly,
                    b"1",
                    b"42001f",
                )?;
                join_whip_camera(&mut session, publisher, server)
                    .await?
                    .delete()
                    .await?;
                session.close_peer(publisher)?;
            }
            PublicRtcCase::Media => {
                prove_h264(&host, server, shards > 1)
                    .await
                    .context("WHIP/WHEP H.264")?;
                audio::prove_whip_whep_opus(&host, server, shards > 1)
                    .await
                    .context("WHIP/WHEP Opus")?;
            }
        }
        Ok(())
    })?;
    run_sim_or_timeout(&mut sim, Duration::from_secs(20))
        .map_err(|error| anyhow::anyhow!("public RTC ({shards} shards): {error:?}"))
}
