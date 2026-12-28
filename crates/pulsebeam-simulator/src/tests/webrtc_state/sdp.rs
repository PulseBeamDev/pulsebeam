use super::*;
use crate::tests::common::media_claims::{self, MediaClaim};
use http::StatusCode;
use pulsebeam_agent_core::client_sdp as client;
use pulsebeam_rtc_simulation::{
    MediaType, RtpHeaderExtensionDirection, RtpTransceiverDirection, RtpTransceiverDirectionValue,
    SrtpPreference, VideoFrame,
};

async fn operation(
    session: &mut WebRtcSession,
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
        // The shared WebRtcHost step owns time and packet pumping.
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}

pub(super) async fn offer(
    session: &mut WebRtcSession,
    peer: SessionPeerId,
    remap: bool,
) -> anyhow::Result<String> {
    let create = session.create_offer(peer)?;
    let mut offer = operation(session, peer, create)
        .await?
        .context("WebRTC offer")?;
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
    session: &mut WebRtcSession,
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
    session: &mut WebRtcSession,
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
        session: &mut WebRtcSession,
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
        session: &mut WebRtcSession,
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
    session: &mut WebRtcSession,
    peer: SessionPeerId,
    mid: &[u8],
) -> anyhow::Result<()> {
    tokio::time::timeout(Duration::from_secs(2), async {
        while !session
            .dtls_status(peer, mid)?
            .context("SDP media transport")?
            .connected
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
pub(in crate::tests) const WHIP_CAMERA: &str = "whip?room=webrtc-state-wire&track=video.whip-h264";
pub(in crate::tests) const CAMERA_OWNER: &str = "whip-camera";
const WHEP_CAMERA: &str = "whep?track=webrtc-state-wire.whip-camera.video.whip-h264";
const SOURCE_UNAVAILABLE: &str = "requested receive source is unavailable";

pub(in crate::tests) fn camera(
    session: &mut WebRtcSession,
    direction: RtpTransceiverDirection,
    formats: &[(&[u8], &[u8])],
) -> anyhow::Result<(SessionPeerId, SessionSourceId, SessionTransceiverId)> {
    let capabilities = session.get_rtp_sender_capabilities(MediaType::Video)?;
    let mut codecs = Vec::new();
    for &(mode, profile_level) in formats {
        codecs.push(
            capabilities
                .iter()
                .find(|codec| {
                    let parameters = codec.parameters();
                    codec.name_bytes().eq_ignore_ascii_case(b"h264")
                        && parameters
                            .iter()
                            .any(|p| p.key == b"packetization-mode" && p.value == mode)
                        && parameters
                            .iter()
                            .any(|p| p.key == b"profile-level-id" && p.value == profile_level)
                })
                .context("stock H.264 packetization capability")?,
        );
    }
    codecs.push(
        capabilities
            .iter()
            .find(|codec| codec.name_bytes() == b"rtx")
            .context("stock RTX capability")?,
    );
    let peer = session.create_peer(PeerConfiguration {
        srtp: SrtpPreference::GcmFirst,
        ..Default::default()
    })?;
    let source = session.create_raw_video_source()?;
    let transceiver = session.publish_video(peer, source, "whip-h264", direction, &[])?;
    session.set_rtp_codec_preferences(transceiver, codecs)?;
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
    session: &mut WebRtcSession,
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
            super::super::common::webrtc::now_us()?,
            frame * 3000,
        )?,
    )?;
    Ok(())
}

pub(in crate::tests) async fn require_camera_sdp(
    session: &mut WebRtcSession,
    peer: SessionPeerId,
    media: SessionTransceiverId,
    resource: &SdpResource,
    direction: RtpTransceiverDirection,
    profiles: &[&str],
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
        section.codecs.len() == profiles.len()
            && section.codecs.iter().zip(profiles).all(|(codec, profile)| {
                codec.parameters.name == "h264"
                    && codec
                        .parameters
                        .fmtp
                        .get("packetization-mode")
                        .is_some_and(|actual| actual == "1")
                    && codec
                        .parameters
                        .fmtp
                        .get("profile-level-id")
                        .is_some_and(|actual| actual == *profile)
            })
            && !resource.answer.contains(pulsebeam_core::dd::URI),
        "expected mode-1 H.264 profiles {profiles:?} without DD: {section:?}",
    );
    wait_sdp_dtls(session, peer, mid.as_bytes()).await
}

async fn join_whip_camera(
    rid: bool,
    session: &mut WebRtcSession,
    peer: SessionPeerId,
    server: IpAddr,
) -> anyhow::Result<SdpResource> {
    let mut request = SdpRequest::gather(
        session,
        peer,
        server,
        WHIP_CAMERA,
        CAMERA_OWNER,
        &["join", "publish"],
        60,
    )
    .await?;
    anyhow::ensure!(request.offer.contains("a=ssrc:") && request.offer.contains(" rtx/90000"));
    if !rid {
        request.offer = request.offer.replace(
            "profile-level-id=42e01f",
            "profile-level-id=42e01f;sprop-parameter-sets=Z0IAHw==,aM4G4g==",
        );
    } else {
        request.offer = request
            .offer
            .split_inclusive('\n')
            .filter(|line| !line.starts_with("a=ssrc:") && !line.starts_with("a=ssrc-group:"))
            .collect();
        let payload = client::inspect(&request.offer)?
            .into_iter()
            .flat_map(|section| section.codecs)
            .find(|codec| {
                codec
                    .parameters
                    .fmtp
                    .get("profile-level-id")
                    .is_some_and(|v| v == "42001f")
                    && codec
                        .parameters
                        .fmtp
                        .get("packetization-mode")
                        .is_some_and(|v| v == "1")
            })
            .context("RID primary")?
            .payload_type;
        request
            .offer
            .push_str(&format!("a=rid:q send pt={payload}\r\n"));
    }
    let response = request.post().await?;
    let answer = String::from_utf8_lossy(response.body());
    anyhow::ensure!(answer.contains("a=rid:q recv pt=") == rid);
    anyhow::ensure!(
        answer.contains(" rtx/90000") != rid,
        "WHIP RTX requires FID"
    );
    request.apply(session, peer, response).await
}

async fn prove_h264(host: &WebRtcHost, server: IpAddr, cross_worker: bool) -> anyhow::Result<()> {
    use RtpTransceiverDirection::{ReceiveOnly, SendOnly};

    let (_lease, mut session) = host.media_session(None)?;
    let (receiver, _, receive) = camera(
        &mut session,
        ReceiveOnly,
        &[(b"1", b"42e01f"), (b"1", b"42001f")],
    )?;
    let mut request = SdpRequest::gather(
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
    let (publisher, source, sender) = camera(
        &mut session,
        SendOnly,
        if cross_worker {
            &[(b"1", b"42e01f"), (b"1", b"42001f")]
        } else {
            &[(b"0", b"42001f"), (b"1", b"42e01f"), (b"1", b"42001f")]
        },
    )?;
    let whip = join_whip_camera(cross_worker, &mut session, publisher, server).await?;
    require_camera_sdp(
        &mut session,
        publisher,
        sender,
        &whip,
        SendOnly,
        &["42001f"],
    )
    .await?;
    for frame in 1..=8 {
        push_camera(&mut session, source, frame, 40)?;
        tokio::time::sleep(Duration::from_millis(34)).await;
    }

    if !cross_worker {
        let (incompatible, _, _) = camera(&mut session, ReceiveOnly, &[(b"0", b"42001f")])?;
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

    if cross_worker {
        request
            .offer
            .push_str("a=rid:low recv\r\na=rid:high recv\r\na=simulcast:recv low;high\r\n");
    }
    let before = media_claims::direct_matches(cross_worker);
    let whep = request
        .apply(&mut session, receiver, request.post().await?)
        .await?;
    require_camera_sdp(
        &mut session,
        receiver,
        receive,
        &whep,
        ReceiveOnly,
        &["42001f"],
    )
    .await?;

    anyhow::ensure!(whep.answer.contains(" rtx/90000"));
    anyhow::ensure!(!whep.answer.contains("a=rid:") && !whep.answer.contains("a=simulcast:"));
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
        "WHEP did not decode fresh Fabric H.264 (cross_worker={cross_worker}): {decoded:?}, UDP {peaks:?}"
    );
    media_claims::assert_direct_delivery(cross_worker, before);
    anyhow::ensure!(
        peaks.sent_count > 0 && peaks.received_count > 0 && peaks.received <= 1_216,
        "H.264 protected WHEP datagrams exceeded the route budget: {peaks:?}",
    );
    media_claims::emit(MediaClaim {
        predicate: "source-frames-decoded",
        source_endpoint: "whip",
        receiver_endpoint: "whep",
        direction: "publish-to-subscribe",
        path: media_claims::local_path(cross_worker),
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
    if !cross_worker {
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
fn public_rtc_same_worker() -> anyhow::Result<()> {
    prove_public_rtc(1)
}

#[test]
fn public_rtc_cross_worker() -> anyhow::Result<()> {
    prove_public_rtc(2)
}

enum PublicRtcCase {
    JoinedInstall,
    Media,
}

fn prove_public_rtc(workers: usize) -> anyhow::Result<()> {
    run_public_rtc(workers, PublicRtcCase::Media)
}

pub(super) fn prove_joined_rtc_install() -> anyhow::Result<()> {
    run_public_rtc(1, PublicRtcCase::JoinedInstall)
}

fn run_public_rtc(workers: usize, case: PublicRtcCase) -> anyhow::Result<()> {
    let seed = super::super::common::sim_seed();
    crate::sim_rand::set_thread_rng(seed);
    fastrand::seed(seed);
    let subnet = reserve_subnet();
    let (server, client) = (subnet_ip(subnet, 1), subnet_ip(subnet, 2));
    let mut sim =
        crate::tests::common::network(seed, Duration::from_secs(15)).hosts([server, client])?;
    sim.serve(server, move || async move {
        sfu_node_builder(server, pulsebeam_runtime::rand::seeded_rng(seed), workers)
            .run(tokio_util::sync::CancellationToken::new())
            .await
            .map_err(Into::into)
    })?;
    sim.start(client, async move {
        let host = WebRtcHost::bind(client)?;
        match case {
            PublicRtcCase::JoinedInstall => {
                let (_lease, mut session) = host.media_session(None)?;
                let (publisher, _source, _sender) = camera(
                    &mut session,
                    RtpTransceiverDirection::SendOnly,
                    &[(b"1", b"42001f")],
                )?;
                join_whip_camera(false, &mut session, publisher, server)
                    .await?
                    .delete()
                    .await?;
                session.close_peer(publisher)?;
            }
            PublicRtcCase::Media => {
                prove_h264(&host, server, workers > 1)
                    .await
                    .context("WHIP/WHEP H.264")?;
                audio::prove_whip_whep_opus(&host, server, workers > 1)
                    .await
                    .context("WHIP/WHEP Opus")?;
            }
        }
        Ok(())
    })?;
    run_sim_or_timeout(&mut sim, Duration::from_secs(20))
        .map_err(|error| anyhow::anyhow!("public RTC ({workers} workers): {error:?}"))
}
