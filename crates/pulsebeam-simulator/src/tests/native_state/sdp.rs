use super::*;
use crate::tests::common::media_claims::{self, MediaClaim};
use http::StatusCode;
use pulsebeam_agent_core::client_sdp as client;
use pulsebeam_rtc_simulation::{
    CryptoOptions, MediaType, RtcConfiguration, RtpHeaderExtensionDirection, RtpTransceiver,
    RtpTransceiverDirection, VideoEncoderFactoryHandle, VideoFrame, VideoSource,
};

async fn operation(
    peer: &PeerConnection,
    operation: OperationId,
    gathered: &mut bool,
) -> anyhow::Result<Option<SessionDescription>> {
    loop {
        while let Some(event) = peer.try_next_event() {
            match event {
                PeerConnectionEvent::OperationComplete(completion) => {
                    anyhow::ensure!(
                        completion.operation_id == operation,
                        "unexpected SDP operation"
                    );
                    return Ok(completion.result?);
                }
                PeerConnectionEvent::IceGatheringStateChanged(IceGatheringState::Complete) => {
                    *gathered = true;
                }
                _ => {}
            }
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}

pub(in crate::tests) async fn connect_sdp_peer(
    peer: &PeerConnection,
    server: IpAddr,
    endpoint: &str,
    identity: &str,
    permissions: &[&str],
) -> anyhow::Result<SdpResource> {
    let request = SdpRequest::gather(peer, server, endpoint, identity, permissions, 60).await?;
    let response = request.post().await?;
    request.apply(peer, response).await
}

pub(super) fn require_applied_answer(peer: &PeerConnection) -> anyhow::Result<String> {
    let descriptions = peer.descriptions()?;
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

impl SdpResource {
    fn connection_id(&self) -> anyhow::Result<pulsebeam::entity::ConnectionId> {
        Ok(self
            .location
            .rsplit('/')
            .next()
            .context("SDP resource connection")?
            .parse()?)
    }
}

impl SdpRequest {
    async fn gather(
        peer: &PeerConnection,
        server: IpAddr,
        endpoint: &str,
        identity: &str,
        permissions: &[&str],
        ttl: u64,
    ) -> anyhow::Result<Self> {
        let mut gathered = false;
        let offer = operation(peer, peer.create_offer()?, &mut gathered)
            .await?
            .context("RTP offer")?;
        operation(peer, peer.set_local_description(offer)?, &mut gathered).await?;
        while !gathered {
            while let Some(event) = peer.try_next_event() {
                if matches!(
                    event,
                    PeerConnectionEvent::IceGatheringStateChanged(IceGatheringState::Complete)
                ) {
                    gathered = true;
                }
            }
            if !gathered {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        }
        let offer = peer
            .descriptions()?
            .pending_local
            .context("gathered RTP offer")?
            .sdp;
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
        peer: &PeerConnection,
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
        let mut gathered = true;
        operation(
            peer,
            peer.set_remote_description(SessionDescription {
                kind: SessionDescriptionType::Answer,
                sdp: String::from_utf8(response.into_body())?,
            })?,
            &mut gathered,
        )
        .await?;
        let answer = require_applied_answer(peer)?;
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
    peer: &PeerConnection,
    mid: &[u8],
) -> anyhow::Result<()> {
    let transport = peer
        .dtls_transport_by_mid(mid)
        .context("SDP media transport")?;
    tokio::time::timeout(Duration::from_secs(2), async {
        while transport.information().state()
            != pulsebeam_rtc_simulation::DtlsTransportState::Connected
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .context("SDP DTLS connection deadline")
}

pub(in crate::tests) const WIDTH: u32 = 160;
pub(in crate::tests) const HEIGHT: u32 = 96;
pub(in crate::tests) const WHIP_CAMERA: &str = "whip?room=native-state-wire&track=video.whip-h264";
pub(in crate::tests) const CAMERA_OWNER: &str = "whip-camera";
const WHEP_CAMERA: &str = "whep?track=native-state-wire.whip-camera.video.whip-h264";
const SOURCE_UNAVAILABLE: &str = "requested receive source is unavailable";
const NODE_CAPACITY: &str = "node connection limit reached";

pub(in crate::tests) fn camera(
    factory: &PeerConnectionFactory,
    direction: RtpTransceiverDirection,
    mode: &[u8],
    profile_level: &[u8],
) -> anyhow::Result<(PeerConnection, VideoSource, RtpTransceiver)> {
    let capability = factory
        .get_rtp_sender_capabilities(MediaType::Video)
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
    let peer = factory.create_peer_connection_with_configuration(config)?;
    let source = factory.create_video_source()?;
    let track = factory.create_video_track("whip-h264", &source)?;
    let transceiver = peer.add_video_transceiver(&track, direction)?;
    transceiver.set_rtp_codec_preferences(&[capability])?;
    let mut extensions = transceiver.header_extensions_to_negotiate()?;
    for extension in &mut extensions {
        if extension.uri() == pulsebeam_core::dd::URI {
            extension.direction = RtpHeaderExtensionDirection::Stopped;
        }
    }
    transceiver.set_header_extensions_to_negotiate(&extensions)?;
    Ok((peer, source, transceiver))
}

pub(in crate::tests) fn push_camera(
    source: &VideoSource,
    frame: u32,
    luma: u8,
) -> anyhow::Result<()> {
    let area = usize::try_from(WIDTH * HEIGHT)?;
    let mut pixels = vec![128; area * 3 / 2];
    pixels[..area].fill(luma);
    source.push_frame(&VideoFrame::i420(
        WIDTH,
        HEIGHT,
        pixels,
        super::super::common::native::now_us()?,
        frame * 3000,
    )?)?;
    Ok(())
}

pub(in crate::tests) async fn require_camera_sdp(
    peer: &PeerConnection,
    media: &RtpTransceiver,
    resource: &SdpResource,
    direction: RtpTransceiverDirection,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        media.current_direction() == Some(direction),
        "wrong applied H.264 media direction"
    );
    let mid = media.mid().context("negotiated video MID")?;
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
    wait_sdp_dtls(peer, mid.as_bytes()).await
}

async fn join_whip_camera(peer: &PeerConnection, server: IpAddr) -> anyhow::Result<SdpResource> {
    connect_sdp_peer(
        peer,
        server,
        WHIP_CAMERA,
        CAMERA_OWNER,
        &["join", "publish"],
    )
    .await
}

async fn prove_h264(
    host: &NativeHost,
    server: IpAddr,
    shards: usize,
    execution: Option<&pulsebeam_runtime::rt::MigrationHandle>,
) -> anyhow::Result<()> {
    use RtpTransceiverDirection::{ReceiveOnly, SendOnly};

    let cross_shard = shards > 1;
    let counter = pulsebeam::sim_metrics::routing_counter;
    let before_refresh = counter("rtc_whip_refresh_requested");
    let before_whip = counter("rtc_publisher_registered");
    let mut before_whep_owner = counter("rtc_whep_registered");
    let before_fused_udp = counter("rtc_whep_udp_fused_submitted");
    let mut before_crossed_udp = counter("rtc_whep_udp_writer_submitted");
    let factory = host.raw_peer_factory(Some(VideoEncoderFactoryHandle::builtin()?))?;
    let (mut receiver, _, receive) = camera(&factory, ReceiveOnly, b"1", b"42001f")?;
    let request = SdpRequest::gather(
        &receiver,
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
    anyhow::ensure!(receiver.descriptions()?.current_remote.is_none());
    let (mut publisher, source, sender) = camera(&factory, SendOnly, b"1", b"42001f")?;
    let whip = join_whip_camera(&publisher, server).await?;
    require_camera_sdp(&publisher, &sender, &whip, SendOnly).await?;
    for frame in 1..=8 {
        push_camera(&source, frame, 40)?;
        tokio::time::sleep(Duration::from_millis(34)).await;
    }
    use pulsebeam::sim_metrics::{residence::admitted_resident, rtc};
    let publisher_owner = if let Some(execution) = execution {
        let resident =
            admitted_resident(whip.connection_id()?).context("admitted WHIP resident")?;
        Some(audio::rtc_placement(execution, |id, _| id == resident).await?)
    } else {
        None
    };

    if !cross_shard {
        let (mut incompatible, _, _) = camera(&factory, ReceiveOnly, b"0", b"42001f")?;
        let rejected = SdpRequest::gather(
            &incompatible,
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
        anyhow::ensure!(incompatible.descriptions()?.current_remote.is_none());
        incompatible.close()?;
        let (mut abandoned, _, _) = camera(&factory, ReceiveOnly, b"1", b"42001f")?;
        let abandoned_request = SdpRequest::gather(
            &abandoned,
            server,
            WHEP_CAMERA,
            "whep-abandoned",
            &["subscribe"],
            3,
        )
        .await?;
        require_status(&abandoned_request.post().await?, StatusCode::CREATED, "")?;
        require_status(
            &request.post().await?,
            StatusCode::SERVICE_UNAVAILABLE,
            NODE_CAPACITY,
        )?;
        anyhow::ensure!(abandoned.descriptions()?.current_remote.is_none());
        anyhow::ensure!(
            counter("rtc_whep_registered") - before_whep_owner == 1,
            "the unapplied answer must already own its resident"
        );
        before_whep_owner = counter("rtc_whep_registered");
        abandoned.close()?;
    }

    // The first request could not resolve the source. On the capped path the
    // next retry must also wait for the unapplied session's grant to expire.
    let accepted = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let response = request.post().await?;
            if response.status() == StatusCode::CREATED {
                break Ok::<_, anyhow::Error>(response);
            }
            require_status(&response, StatusCode::SERVICE_UNAVAILABLE, NODE_CAPACITY)?;
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .context("waiting for the available WHEP slot")??;
    let whep = request.apply(&receiver, accepted).await?;
    require_camera_sdp(&receiver, &receive, &whep, ReceiveOnly).await?;
    if !cross_shard {
        require_status(
            &request.post().await?,
            StatusCode::SERVICE_UNAVAILABLE,
            NODE_CAPACITY,
        )?;
    }

    let remote = receive
        .receiver()
        .track()
        .context("WHEP H.264 video track")?;
    let sink = remote.attach_sink()?;
    let udp = host.observe_udp_rtp(server);
    let before_whep = counter("fabric_whep_rtp_enqueued");
    let h264_enqueued = || {
        counter(if cross_shard {
            "fabric_rtp_h264_shard_enqueued"
        } else {
            "fabric_rtp_h264_local_enqueued"
        })
    };
    let before_h264 = h264_enqueued();
    const MIN_DECODED_FRAMES: usize = 3;
    const BEFORE_MOVE: u8 = 140;
    const AFTER_MOVE: u8 = 195;
    let mut decoded = std::collections::BTreeSet::new();
    let viewer_connection = whep.connection_id()?;
    let mut requested_refresh = false;
    let mut receipt_armed = false;
    let mut viewer_owner = None;
    let mut at_move = None;
    let mut luma = BEFORE_MOVE;
    for frame in 9..=72 {
        push_camera(&source, frame, luma)?;
        tokio::time::sleep(Duration::from_millis(34)).await;
        while let Some(picture) = sink.try_next_frame() {
            assert_eq!((picture.width, picture.height), (WIDTH, HEIGHT));
            let observed = picture.buffer.as_bytes()[0];
            if luma == AFTER_MOVE && observed.abs_diff(BEFORE_MOVE) <= 8 {
                continue;
            }
            anyhow::ensure!(
                observed.abs_diff(luma) <= 8,
                "WHEP decoded a frame outside the expected source window"
            );
            decoded.insert(picture.rtp_timestamp);
        }
        if decoded.len() < MIN_DECODED_FRAMES {
            continue;
        }
        if !requested_refresh {
            // Normal admission no longer needs to lose an entry packet to issue a PLI.
            receive.receiver().request_keyframe()?;
            requested_refresh = true;
            continue;
        }
        if counter("rtc_whip_refresh_requested") <= before_refresh {
            continue;
        }
        if let (None, Some(execution), Some((publisher_id, ..))) =
            (viewer_owner, execution, publisher_owner)
        {
            if !receipt_armed {
                rtc::arm_rtc_udp_receipt(viewer_connection);
                receipt_armed = true;
                continue;
            }
            if !rtc::rtc_udp_receipt_held(viewer_connection) {
                continue;
            }
            let id = admitted_resident(viewer_connection).context("admitted WHEP resident")?;
            anyhow::ensure!(id != publisher_id);
            let (_, worker, generation) =
                audio::rtc_placement(execution, |candidate, _| id == candidate).await?;
            let target = (0..shards)
                .find(|&candidate| candidate != worker)
                .context("second H.264 receiver worker")?;
            let rolled_back = execution
                .fail_simulated_attach(id, target)
                .await
                .context("fail WHEP attach at destination")?;
            let restored = audio::rtc_placement(execution, |candidate, _| id == candidate).await?;
            anyhow::ensure!(
                restored == (id, worker, generation),
                "failed attach did not restore the original residence"
            );
            let fixed =
                audio::rtc_placement(execution, |candidate, _| publisher_id == candidate).await?;
            anyhow::ensure!(
                Some(fixed) == publisher_owner && rtc::rtc_udp_receipt_held(viewer_connection)
            );
            execution
                .retry_simulated_attach(rolled_back)
                .await
                .context("retry WHEP move with the prior rejection replayed")?;
            let moved = audio::rtc_placement(execution, |candidate, _| id == candidate).await?;
            anyhow::ensure!(moved == (id, target, generation + 1));
            rtc::release_rtc_udp_receipt(viewer_connection);
            let settlement = tokio::time::timeout(Duration::from_secs(1), async {
                loop {
                    if let Some(settlement) = rtc::take_rtc_udp_settlement(viewer_connection) {
                        break settlement;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .context("original protected WHEP receipt did not settle on the moved resident")?;
            anyhow::ensure!(settlement == (worker, target));
            viewer_owner = Some(id);
            before_crossed_udp = counter("rtc_whep_udp_writer_submitted");
            at_move = Some((frame, udp.peaks(), h264_enqueued() - before_h264));
            luma = AFTER_MOVE;
            decoded.clear();
        } else {
            break;
        }
    }
    anyhow::ensure!(
        execution.is_none() || viewer_owner.is_some(),
        "H.264 WHEP owner never moved"
    );
    anyhow::ensure!(
        counter("rtc_publisher_registered").saturating_sub(before_whip) == 1
            && counter("rtc_whep_registered").saturating_sub(before_whep_owner) == 1
            && counter("rtc_whip_refresh_requested") > before_refresh,
        "H.264 WHIP/WHEP counts (publisher={}, viewer={}, refresh={})",
        counter("rtc_publisher_registered") - before_whip,
        counter("rtc_whep_registered") - before_whep_owner,
        counter("rtc_whip_refresh_requested") - before_refresh,
    );
    if let (Some(execution), Some(publisher)) = (execution, publisher_owner) {
        let actual = audio::rtc_placement(execution, |id, _| id == publisher.0).await?;
        anyhow::ensure!(
            actual == publisher,
            "H.264 WHIP owner moved with the viewer"
        );
    }
    let peaks = udp.peaks();
    anyhow::ensure!(
        counter("rtc_whep_udp_fused_submitted") > before_fused_udp,
        "co-located H.264 did not submit directly at its bound socket"
    );
    if viewer_owner.is_some() {
        anyhow::ensure!(
            counter("rtc_whep_udp_writer_submitted") > before_crossed_udp,
            "moved H.264 owner did not cross back to its original socket's writer"
        );
    } else {
        anyhow::ensure!(
            counter("rtc_whep_udp_writer_submitted") == before_crossed_udp,
            "co-located H.264 unexpectedly consumed a writer lane"
        );
    }
    anyhow::ensure!(
        decoded.len() >= MIN_DECODED_FRAMES
            && counter("fabric_whep_rtp_enqueued") > before_whep
            && h264_enqueued() > before_h264,
        "WHEP did not decode fresh Fabric H.264 (cross_shard={cross_shard}): {decoded:?}, UDP {peaks:?}, WHEP admissions {}, H.264 admissions {}, (frame, UDP, H.264 admissions) at move {at_move:?}",
        counter("fabric_whep_rtp_enqueued") - before_whep,
        h264_enqueued() - before_h264,
    );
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
    if let (Some(execution), Some(viewer), Some((publisher, ..))) =
        (execution, viewer_owner, publisher_owner)
    {
        audio::wait_rtc_retirement(execution, viewer).await?;
        audio::wait_rtc_retirement(execution, publisher).await?;
    }
    receiver.close()?;
    publisher.close()?;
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

#[test]
fn public_rtc_ice_tcp() -> anyhow::Result<()> {
    run_public_rtc(2, PublicRtcCase::TcpOpus)
}

#[derive(Clone, Copy)]
enum PublicRtcCase {
    JoinedInstall,
    Media,
    TcpOpus,
}

fn prove_public_rtc(shards: usize) -> anyhow::Result<()> {
    run_public_rtc(shards, PublicRtcCase::Media)
}

pub(super) fn prove_joined_rtc_install() -> anyhow::Result<()> {
    run_public_rtc(1, PublicRtcCase::JoinedInstall)
}

fn run_public_rtc(shards: usize, case: PublicRtcCase) -> anyhow::Result<()> {
    let seed = super::super::common::sim_seed();
    let _clocks = crate::sim_clock::SimClocksGuard::init();
    crate::sim_rand::set_thread_rng(seed);
    fastrand::seed(seed);
    let subnet = reserve_subnet();
    let (server, client) = (subnet_ip(subnet, 1), subnet_ip(subnet, 2));
    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(15))
        .rng_seed(seed)
        .build();
    let (execution_tx, mut execution_rx) = pulsebeam_runtime::sync::mpsc::channel(1);
    sim.host(server, move || {
        let execution_tx = execution_tx.clone();
        async move {
            let builder =
                sfu_node_builder(server, pulsebeam_runtime::rand::seeded_rng(seed), shards)
                    .max_connections(
                        (shards == 1).then(|| std::num::NonZeroUsize::new(2).unwrap()),
                    );
            let builder = if matches!(case, PublicRtcCase::TcpOpus) {
                builder.tcp_only()
            } else {
                builder
            };
            builder
                .with_runtime_control(execution_tx)
                .run(tokio_util::sync::CancellationToken::new())
                .await
                .map_err(Into::into)
        }
    });
    sim.client(client, async move {
        let host = NativeHost::bind(client)?;
        let (_, _lease) = host.runtime()?;
        match case {
            PublicRtcCase::JoinedInstall => {
                let factory = host.raw_peer_factory(Some(VideoEncoderFactoryHandle::builtin()?))?;
                let (mut publisher, _source, _sender) =
                    camera(&factory, RtpTransceiverDirection::SendOnly, b"1", b"42001f")?;
                join_whip_camera(&publisher, server).await?.delete().await?;
                publisher.close()?;
            }
            PublicRtcCase::Media | PublicRtcCase::TcpOpus => {
                let tcp_only = matches!(case, PublicRtcCase::TcpOpus);
                let execution = if shards > 1 {
                    Some(execution_rx.recv().await.context("node runtime control")?)
                } else {
                    None
                };
                if !tcp_only {
                    prove_h264(&host, server, shards, execution.as_ref())
                        .await
                        .map_err(|error| anyhow::anyhow!("WHIP/WHEP H.264: {error:#}"))?;
                }
                audio::prove_whip_whep_opus(&host, server, shards, execution.as_ref(), tcp_only)
                    .await
                    .map_err(|error| anyhow::anyhow!("WHIP/WHEP Opus: {error:#}"))?;
            }
        }
        Ok(())
    });
    run_sim_or_timeout(&mut sim, Duration::from_secs(20))
        .map_err(|error| anyhow::anyhow!("public RTC ({shards} shards): {error:#}"))
}
