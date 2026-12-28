use std::net::SocketAddr;

use super::*;
use crate::tests::common::media_claims;
use pulsebeam_agent_core::client_sdp as client;
use pulsebeam_rtc_simulation::{
    EncodedVideoAccessUnit, EncodedVideoCodec, EncodedVideoMetadata, MediaType, PeerStatsRecord,
    RtpHeaderExtensionDirection, RtpTransceiverDirection, VideoFrame,
};

const ROOM: &str = "webrtc-state-av1";
const MID: &str = "urn:ietf:params:rtp-hdrext:sdes:mid";
const DD: &str = pulsebeam_core::dd::URI;
const TWCC: &str = "http://www.ietf.org/id/draft-holmer-rmcat-transport-wide-cc-extensions-01";

enum Source {
    Encoded(SessionSourceId),
    Stock(SessionSourceId),
}

async fn connect(
    host: WebRtcHost,
    server: IpAddr,
    subject: &str,
    publish: bool,
    dd: bool,
) -> anyhow::Result<(WirePeer, SessionTransceiverId, Source, wire::RtpParameters)> {
    connect_in_room(
        host,
        (server, 7070).into(),
        subject,
        ROOM,
        publish,
        dd,
        "AV1",
    )
    .await
}

async fn connect_in_room(
    host: WebRtcHost,
    address: SocketAddr,
    subject: &str,
    room: &str,
    publish: bool,
    dd: bool,
    format: &str,
) -> anyhow::Result<(WirePeer, SessionTransceiverId, Source, wire::RtpParameters)> {
    let bootstrap = if dd {
        MediaBootstrap::Stock
    } else {
        MediaBootstrap::EncodedAv1 {
            remap_payload_types: !publish,
        }
    };
    let mut created = None;
    let direction = if publish {
        RtpTransceiverDirection::SendOnly
    } else {
        RtpTransceiverDirection::ReceiveOnly
    };
    let (mut wire, _) = WirePeer::connect_with_peer(
        host,
        address,
        subject,
        room,
        None,
        bootstrap,
        |session, peer| {
            let id = if dd {
                session.create_raw_video_source()?
            } else {
                session.create_video_source()?
            };
            let source = if dd {
                Source::Stock(id)
            } else {
                Source::Encoded(id)
            };
            let transceiver = session.publish_video(peer, id, "av1", direction, &[])?;
            if dd {
                let capabilities = session.get_rtp_sender_capabilities(MediaType::Video)?;
                let codec = |name: &[u8]| {
                    capabilities
                        .iter()
                        .find(|codec| codec.name_bytes() == name)
                        .with_context(|| {
                            format!("stock capability {}", String::from_utf8_lossy(name))
                        })
                };
                session.set_rtp_codec_preferences(
                    transceiver,
                    [codec(format.as_bytes())?, codec(b"rtx")?],
                )?;
            }
            let mut extensions = session.header_extensions_to_negotiate(transceiver)?;
            for extension in &mut extensions {
                match extension.uri() {
                    MID => {}
                    TWCC if format == "VP9" => {}
                    DD if dd => {
                        extension.direction = if publish {
                            RtpHeaderExtensionDirection::SendOnly
                        } else {
                            RtpHeaderExtensionDirection::ReceiveOnly
                        };
                    }
                    _ => extension.direction = RtpHeaderExtensionDirection::Stopped,
                }
            }
            session.set_header_extensions_to_negotiate(transceiver, &extensions)?;
            created = Some((transceiver, source));
            Ok(())
        },
    )
    .await?;
    let (transceiver, source) = created.context("stock video transceiver")?;
    let descriptions = wire.session.descriptions(wire.peer)?;
    let answer = descriptions
        .current_remote
        .context("applied video answer")?;
    let section = client::inspect(&answer.sdp)?
        .into_iter()
        .find(|section| section.kind == client::Kind::Video)
        .context("negotiated video section")?;
    let codec = section.codecs.first().context("negotiated video codec")?;
    anyhow::ensure!(
        codec.parameters.name.eq_ignore_ascii_case(format)
            && codec.parameters.feedback.contains("ack ccfb") == (format == "AV1")
            && codec.parameters.feedback.contains("transport-cc") == (format == "VP9"),
        "unexpected {format} contract: {codec:?}"
    );
    let owner = client::MediaOwner {
        key: client::MediaKey("camera".into()),
        group: None,
    };
    let adopted = wire
        .media
        .as_mut()
        .context("WebRTC media context")?
        .adopt_bootstrap_media(&[client::Preparation {
            mid: section.mid,
            payload_type: codec.payload_type,
            publication: publish.then(|| owner.clone()),
            reception: (!publish).then_some(owner),
        }])?;
    let binding = if publish {
        adopted.publications.first()
    } else {
        adopted.receptions.first()
    }
    .context("adopted stock video")?;
    let [encoding] = binding.encodings.as_slice() else {
        anyhow::bail!("expected one video encoding")
    };
    anyhow::ensure!(
        binding.complete() && encoding.repair.is_some() && encoding.rid.is_none(),
        "incomplete {format} FID: {binding:?}"
    );
    anyhow::ensure!(
        binding
            .extensions
            .iter()
            .all(|ext| ext.uri == MID || dd && ext.uri == DD || format == "VP9" && ext.uri == TWCC)
            && binding.extensions.iter().any(|ext| ext.uri == DD) == dd,
        "{format} fixture negotiated unexpected extensions: {:?}; DD offered={}, answered={}",
        binding.extensions,
        descriptions
            .current_local
            .as_ref()
            .is_some_and(|local| local
                .sdp
                .lines()
                .any(|line| line.starts_with("a=extmap:") && line.contains(DD))),
        answer
            .sdp
            .lines()
            .any(|line| line.starts_with("a=extmap:") && line.contains(DD))
    );
    let parameters = video_parameters(binding)?;
    Ok((wire, transceiver, source, parameters))
}

pub(super) fn video_parameters(binding: &client::Binding) -> anyhow::Result<wire::RtpParameters> {
    let [encoding] = binding.encodings.as_slice() else {
        anyhow::bail!("expected one video encoding")
    };
    Ok(wire::RtpParameters {
        mid: binding.mid.clone(),
        extmap_allow_mixed: Some(binding.extmap_allow_mixed),
        codec: Some(wire::RtpCodecParameters {
            payload_type: Some(u32::from(binding.codec.payload_type)),
            rtx_payload_type: binding
                .codec
                .repair
                .as_ref()
                .map(|repair| u32::from(repair.payload_type)),
            feedback: binding.codec.parameters.feedback.iter().cloned().collect(),
            format: Some(
                wire::CodecFormat {
                    mime_type: format!("video/{}", binding.codec.parameters.name),
                    clock_rate: binding.codec.parameters.clock_rate,
                    channels: None,
                    parameters: binding
                        .codec
                        .parameters
                        .fmtp
                        .iter()
                        .map(|(name, value)| wire::CodecParameter {
                            name: name.clone(),
                            value: value.clone(),
                        })
                        .collect(),
                }
                .into(),
            ),
        }),
        header_extensions: binding
            .extensions
            .iter()
            .map(|extension| wire::RtpHeaderExtensionParameters {
                id: u32::from(extension.id),
                uri: extension.uri.clone(),
            })
            .collect(),
        encodings: vec![wire::RtpEncodingParameters {
            require_descriptor: false,
            ssrc: encoding.primary,
            rtx_ssrc: encoding.repair,
            rid: String::new(),
            scalability_mode: None,
        }],
        rtcp: Some(wire::RtcpParameters {
            cname: binding.rtcp.cname.clone().context("video CNAME")?,
            reduced_size: binding.rtcp.reduced_size,
        }),
    })
}

pub(super) fn remap_offer_payload_types(offer: &mut String) -> anyhow::Result<()> {
    let sections = client::inspect(offer)?;
    let section = sections
        .iter()
        .find(|section| section.kind == client::Kind::Video)
        .context("AV1 offer section")?;
    let codec = section
        .codecs
        .iter()
        .find(|codec| codec.parameters.name == "av1")
        .context("AV1 offer codec")?;
    let repair = codec.repair.as_ref().context("AV1 offer RTX")?;
    let mut available = (96_u8..=127).rev().filter(|pt| {
        !sections
            .iter()
            .flat_map(|section| &section.codecs)
            .any(|codec| {
                codec.payload_type == *pt
                    || codec
                        .repair
                        .as_ref()
                        .is_some_and(|repair| repair.payload_type == *pt)
            })
    });
    let primary = available.next().context("unused AV1 payload type")?;
    let rtx = available.next().context("unused AV1 RTX payload type")?;
    let remap = |pt: &str| match pt.parse::<u8>() {
        Ok(pt) if pt == codec.payload_type => primary.to_string(),
        Ok(pt) if pt == repair.payload_type => rtx.to_string(),
        _ => pt.to_owned(),
    };
    let mut output = Vec::new();
    let mut video = false;
    for line in offer.lines() {
        if line.starts_with("m=") {
            video = line.starts_with("m=video ");
            if video {
                let mut fields = line.split_ascii_whitespace();
                let mut media = fields
                    .by_ref()
                    .take(3)
                    .map(str::to_owned)
                    .collect::<Vec<_>>();
                media.extend(fields.map(remap));
                output.push(media.join(" "));
                continue;
            }
        }
        if video
            && let Some((attribute, value)) = line.split_once(':')
            && matches!(attribute, "a=rtpmap" | "a=fmtp" | "a=rtcp-fb")
            && let Some((pt, details)) = value.split_once(' ')
        {
            let details = if attribute == "a=fmtp" && pt.parse::<u8>() == Ok(repair.payload_type) {
                let apt = details.strip_prefix("apt=").context("AV1 offer RTX apt")?;
                anyhow::ensure!(apt.parse::<u8>() == Ok(codec.payload_type));
                format!("apt={primary}")
            } else {
                details.to_owned()
            };
            output.push(format!("{attribute}:{} {details}", remap(pt)));
        } else {
            output.push(line.to_owned());
        }
    }
    *offer = output.join("\r\n") + "\r\n";
    Ok(())
}

async fn install(
    peer: &mut WirePeer,
    reference: u64,
    declaration: wire::resource_spec::Declaration,
) -> anyhow::Result<wire::Track> {
    let receive = matches!(
        &declaration,
        wire::resource_spec::Declaration::Subscription(_)
    )
    .then(|| wire::resource_settings::Receive::Video(Default::default()));
    let spec = wire::ResourceSpec {
        settings: Some(wire::ResourceSettings {
            enabled: Some(true),
            receive,
        }),
        declaration: Some(declaration),
    };
    validation::validate_spec(&spec)
        .map_err(|error| anyhow::anyhow!("AV1 binding spec: {error:?}"))?;
    peer.install(reference, reference, &spec).await
}

async fn publisher_pli_count(peer: &mut WirePeer, ssrc: u32) -> anyhow::Result<u32> {
    let request = peer.session.request_stats(peer.peer)?;
    tokio::time::timeout(Duration::from_millis(250), async {
        loop {
            while let Some(event) = peer.session.try_peer_event(peer.peer)? {
                if let SessionEvent::Stats(snapshot) = event
                    && snapshot.operation_id == request
                {
                    return snapshot
                        .records()
                        .into_iter()
                        .find_map(|entry| match entry {
                            PeerStatsRecord::OutboundRtp(value)
                                if value.ssrc == Some(u64::from(ssrc)) =>
                            {
                                Some(value.pli_count.unwrap_or(0))
                            }
                            _ => None,
                        })
                        .context("AV1 publisher RTP stats");
                }
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .context("AV1 publisher stats request timed out")?
}

fn publication(parameters: wire::RtpParameters) -> wire::resource_spec::Declaration {
    wire::resource_spec::Declaration::Publication(wire::PublicationSpec {
        track_id: "camera".into(),
        kind: Some(wire::publication_spec::Kind::Video(
            wire::VideoPublication {
                binding: Some(wire::TrackBinding {
                    transport: Some(wire::track_binding::Transport::Rtp(parameters)),
                }),
            },
        )),
    })
}

fn subscription(
    track: &wire::Track,
    parameters: wire::RtpParameters,
) -> wire::resource_spec::Declaration {
    wire::resource_spec::Declaration::Subscription(wire::SubscriptionSpec {
        publication_id: track.publication_id.clone(),
        kind: wire::TrackKind::Video as i32,
        source_room: ROOM.into(),
        binding: Some(wire::TrackBinding {
            transport: Some(wire::track_binding::Transport::Rtp(parameters)),
        }),
    })
}

fn push_stock(
    session: &mut WebRtcSession,
    source: SessionSourceId,
    frame: u32,
    stamp: bool,
) -> anyhow::Result<()> {
    const WIDTH: usize = 1280;
    const HEIGHT: usize = 720;
    let mut pixels = vec![128; WIDTH * HEIGHT * 3 / 2];
    let (rows, _) = pixels[..WIDTH * HEIGHT].as_chunks_mut::<WIDTH>();
    for (y, row) in rows.iter_mut().enumerate() {
        for (x, pixel) in row.iter_mut().enumerate() {
            *pixel = if (x / 64 + y / 48 + frame as usize / 4).is_multiple_of(2) {
                52
            } else {
                172
            };
        }
    }
    if stamp {
        // A flat checkerboard can fit in one packet. Add a detailed tile for
        // fragmentation and a bright corner unique to this one input frame.
        for (y, row) in rows.iter_mut().take(72).enumerate() {
            row[..48].fill(230);
            for (x, pixel) in row[64..136].iter_mut().enumerate() {
                *pixel = u8::try_from((x * 29 + y * 149 + x * y * 13) % 220 + 16)?;
            }
        }
    }
    session.push_raw_video(
        source,
        &VideoFrame::i420(
            1280,
            720,
            pixels,
            super::super::common::webrtc::now_us()?,
            frame.wrapping_mul(3000),
        )?,
    )?;
    Ok(())
}

pub(in crate::tests) async fn prove_stock_video_to_native(
    host: WebRtcHost,
    address: SocketAddr,
    edge: SocketAddr,
    token: &str,
    codec: pulsebeam_agent_core::media::units::Codec,
) -> anyhow::Result<()> {
    use crate::tests::native_media::dd_video::{Cadence, prove_dd_cadence};

    use pulsebeam_agent_core::media::units::Codec;
    let format = match codec {
        Codec::Vp9 => "VP9",
        Codec::Av1 => "AV1",
        _ => anyhow::bail!("not a stock video fixture"),
    };
    let (mut publisher, transceiver, source, mut parameters) =
        connect_in_room(host, address, "video-source", "stage", true, true, format).await?;
    let Source::Stock(source) = source else {
        anyhow::bail!("expected stock video encoder");
    };
    let sender = publisher.session.sender(transceiver)?;
    let [encoding] = parameters.encodings.as_mut_slice() else {
        anyhow::bail!("expected one adopted stock encoding");
    };
    let mode = if codec == Codec::Vp9 { "L2T1" } else { "L1T1" };
    let mut applied = publisher.session.get_sender_parameters(sender)?;
    let mut encodings = applied.encodings();
    let [stream] = encodings.as_mut_slice() else {
        anyhow::bail!("expected one sender encoding");
    };
    stream.set_scalability_mode(Some(mode.as_bytes()));
    applied.set_encodings(&encodings);
    publisher.session.set_sender_parameters(sender, &applied)?;
    let applied = publisher.session.get_sender_parameters(sender)?;
    anyhow::ensure!(
        applied.encodings()[0].scalability_mode_bytes().as_deref() == Some(mode.as_bytes())
    );
    encoding.scalability_mode = Some(mode.into());
    let track = install(&mut publisher, 1, publication(parameters)).await?;
    let send = async {
        let mut at = tokio::time::Instant::now();
        for frame in 0.. {
            tokio::time::sleep_until(at).await;
            if frame % 32 == 0 {
                publisher.session.generate_sender_keyframe(sender, &[])?;
            }
            push_stock(&mut publisher.session, source, frame, false)?;
            at += Duration::from_millis(34);
        }
        Ok(())
    };
    let receive = prove_dd_cadence(
        crate::tests::native_media::whole_video::Endpoint {
            placement: address,
            edge,
        },
        edge.ip(),
        token,
        &track.publication_id,
        Cadence::StockVideo(codec),
        None,
    );
    pulsebeam_runtime::select! { result = send => result, result = receive => result }
}

async fn session(
    host: WebRtcHost,
    server: IpAddr,
    cross_worker: bool,
    dd: bool,
) -> anyhow::Result<()> {
    let (mut publisher, _, source, parameters) =
        connect(host.clone(), server, "av1-source", true, dd).await?;
    let publisher_ssrc = parameters.encodings[0].ssrc.context("AV1 publisher SSRC")?;
    let publisher_codec = parameters.codec.clone().context("AV1 publisher codec")?;
    let track = install(&mut publisher, 1, publication(parameters)).await?;
    let (mut viewer, receiver, _, parameters) =
        connect(host.clone(), server, "av1-viewer", false, dd).await?;
    let receiver_fid = [
        parameters.encodings[0].ssrc.context("AV1 receiver SSRC")?,
        parameters.encodings[0]
            .rtx_ssrc
            .context("AV1 receiver RTX SSRC")?,
    ];
    let receiver_codec = parameters.codec.as_ref().context("AV1 receiver codec")?;
    let payload_types = [
        publisher_codec.payload_type.context("AV1 publisher PT")?,
        receiver_codec.payload_type.context("AV1 receiver PT")?,
        receiver_codec
            .rtx_payload_type
            .context("AV1 receiver RTX PT")?,
    ]
    .map(u8::try_from);
    let [ingress_pt, egress_pt, repair_pt] = payload_types;
    let (ingress_pt, egress_pt, repair_pt) = (ingress_pt?, egress_pt?, repair_pt?);
    if !dd {
        assert_eq!(publisher_codec.format, receiver_codec.format);
        assert_ne!(ingress_pt, egress_pt, "applied primary PTs did not differ");
        assert_ne!(
            publisher_codec.rtx_payload_type, receiver_codec.rtx_payload_type,
            "applied repair PTs did not differ"
        );
    }
    let sink = viewer.session.receiver(receiver)?;
    viewer.session.attach_raw_video(sink)?;
    let before = media_claims::direct_matches(cross_worker);
    assert_eq!(
        install(&mut viewer, 1, subscription(&track, parameters)).await?,
        track
    );
    let counter = pulsebeam::sim_metrics::routing_counter;
    let source = match source {
        Source::Encoded(source) => source,
        Source::Stock(source) => {
            let carried_dd = counter("fabric_rtp_av1_dd_enqueued");
            let mut decoded = 0;
            let mut last_timestamp = None;
            // The first delta can outrun the DD template on the jittered
            // downlink. Keep the startup bound, then drive the stock encoder
            // through one refresh interval without forcing a keyframe.
            for frame in 0..24_u32 {
                push_stock(&mut publisher.session, source, frame, false)?;
                tokio::time::sleep(Duration::from_millis(34)).await;
                while let Some(picture) = viewer.session.try_raw_video_frame(sink)? {
                    assert_eq!((picture.width, picture.height), (1280, 720));
                    assert_ne!(last_timestamp, Some(picture.rtp_timestamp));
                    last_timestamp = Some(picture.rtp_timestamp);
                    decoded += 1;
                }
                if frame == 11 {
                    anyhow::ensure!(decoded > 0, "no initial stock AV1 decode");
                }
                if decoded >= 3 {
                    break;
                }
            }
            anyhow::ensure!(
                decoded >= 3,
                "stock AV1 with negotiated DD did not sustain decode: {decoded}"
            );
            assert!(
                counter("fabric_rtp_av1_dd_enqueued") > carried_dd,
                "no AV1 DD was admitted to the bounded RTP writer"
            );
            media_claims::assert_direct_delivery(cross_worker, before);
            return Ok(());
        }
    };
    let keyframe = host.av1_keyframe()?;
    let push = |session: &mut WebRtcSession| -> anyhow::Result<()> {
        session.push_video(
            source,
            EncodedVideoAccessUnit {
                data: keyframe.clone(),
                width: 1280,
                height: 720,
                timestamp_us: super::super::common::webrtc::now_us()?,
                key_frame: true,
                qp: None,
                metadata: EncodedVideoMetadata {
                    codec: EncodedVideoCodec::Av1,
                    simulcast_index: None,
                    temporal_index: None,
                },
            },
        )?;
        Ok(())
    };
    // Send only one warmup frame so a delayed capture cannot satisfy the
    // next phase or interleave with its single-frame packet witness.
    tokio::time::sleep(Duration::from_millis(100)).await;
    push(&mut publisher.session)?;
    let warmup = tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            if let Some(frame) = viewer.session.try_raw_video_frame(sink)? {
                return Ok::<_, anyhow::Error>(frame);
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .context("no decoded WebRTC AV1 after State FID adoption")??;
    assert_eq!((warmup.width, warmup.height), (1280, 720));
    let before_refresh = warmup.rtp_timestamp;
    media_claims::assert_direct_delivery(cross_worker, before);

    tokio::time::sleep(Duration::from_millis(600)).await;
    let mut last = before_refresh;
    while let Some(frame) = viewer.session.try_raw_video_frame(sink)? {
        last = frame.rtp_timestamp;
    }
    let before = publisher_pli_count(&mut publisher, publisher_ssrc).await?;
    viewer.session.request_keyframe(sink)?;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let after = publisher_pli_count(&mut publisher, publisher_ssrc).await?;
    anyhow::ensure!(
        after > before,
        "WebRTC AV1 publisher PLI count did not increase: {before} -> {after}"
    );
    let udp = host.observe_udp_rtp(server);
    udp.drop_second_primary(publisher_ssrc, receiver_fid);
    push(&mut publisher.session)?;
    let refreshed = tokio::time::timeout(Duration::from_secs(1), async {
        let mut decoded = None;
        loop {
            if let Some(timestamp) = udp.repaired_timestamp() {
                while let Some(frame) = viewer.session.try_raw_video_frame(sink)? {
                    if frame.rtp_timestamp == timestamp {
                        decoded = Some(frame);
                    }
                }
            }
            // A receiver-local repair can overtake an original datagram on
            // this reordered path. Decode and primary arrival are separate.
            if udp.saw_all_primary_fragments()
                && let Some(frame) = decoded.take()
            {
                return Ok::<_, anyhow::Error>(frame);
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    let proof = udp
        .finish_repair()
        .context("protected AV1 repair witness")?;
    let refreshed = refreshed.with_context(|| {
        format!(
            "WebRTC AV1 did not complete repaired decode and primary packet witness: {proof:?}, UDP peaks={:?}",
            udp.peaks()
        )
    })??;
    assert_ne!(refreshed.rtp_timestamp, last);
    assert_eq!((refreshed.width, refreshed.height), (1280, 720));
    assert!(
        proof
            .input
            .iter()
            .all(|packet| packet.payload_type == ingress_pt)
    );
    assert!(
        proof
            .output
            .iter()
            .all(|packet| packet.payload_type == egress_pt)
    );
    assert!(
        proof
            .repairs
            .iter()
            .all(|packet| packet.payload_type == repair_pt)
    );
    let dropped = proof.dropped.with_context(|| {
        format!(
            "lost interior AV1 primary: {proof:?}, UDP peaks={:?}",
            udp.peaks()
        )
    })?;
    assert!(proof.output.len() >= 3);
    assert_eq!(proof.input.len(), proof.output.len(), "{proof:?}");
    for leg in [&proof.input, &proof.output] {
        // Network delivery can reorder fragments. The marker still terminates
        // one complete contiguous primary sequence on each leg.
        let mut markers = leg.iter().filter(|packet| packet.marker);
        let end = markers.next().context("AV1 frame marker")?;
        assert!(markers.next().is_none());
        let mut offsets = leg
            .iter()
            .map(|packet| {
                assert_eq!(packet.timestamp, end.timestamp);
                end.sequence.wrapping_sub(packet.sequence)
            })
            .collect::<Vec<_>>();
        offsets.sort_unstable();
        assert!(offsets.iter().copied().eq(0..u16::try_from(leg.len())?));
    }
    const UDP_PAYLOAD_CAP: usize = pulsebeam_core::fabric::MAX_CLIENT_RTP_BYTES;
    assert!(
        proof
            .output
            .iter()
            .all(|packet| packet.bytes <= UDP_PAYLOAD_CAP)
    );
    // Repeated WebRTC NACKs may cause several copies before decode completes.
    assert!(!proof.repairs.is_empty());
    assert!(
        proof
            .repairs
            .iter()
            .all(|packet| packet.bytes == dropped + 2)
    );
    assert!(
        proof
            .repairs
            .iter()
            .all(|packet| packet.bytes <= UDP_PAYLOAD_CAP)
    );
    Ok(())
}

pub(in crate::tests) async fn prove_warm_wan_av1(
    host: WebRtcHost,
    ingress: IpAddr,
    egress: IpAddr,
    dd: bool,
) -> anyhow::Result<()> {
    let (mut publisher, transceiver, source, parameters) =
        connect(host.clone(), ingress, "av1-source", true, dd).await?;
    let sender = publisher.session.sender(transceiver)?;
    let track = install(&mut publisher, 1, publication(parameters)).await?;
    // RTC media ingress is demand-gated. This case qualifies a live source,
    // not a remote-only cold start before a publisher window exists.
    let (mut local, _, _, parameters) =
        connect(host.clone(), ingress, "av1-local-viewer", false, false).await?;
    install(&mut local, 1, subscription(&track, parameters)).await?;
    let keyframe = (!dd).then(|| host.av1_keyframe()).transpose()?;
    let counter = pulsebeam::sim_metrics::routing_counter;
    let wan_before = counter("fabric_rtp_av1_wan_enqueued");
    let dd_before = counter("fabric_rtp_av1_dd_enqueued");
    let stamp = std::cell::Cell::new(false);
    let replay = async {
        for frame in 0.. {
            match &source {
                Source::Stock(source) => {
                    // Periodic entry frames exercise late join without assuming
                    // the WAN path already relays picture-loss feedback.
                    if frame % 30 == 0 {
                        publisher.session.generate_sender_keyframe(sender, &[])?;
                    }
                    push_stock(&mut publisher.session, *source, frame, stamp.take())?;
                }
                Source::Encoded(source) => publisher.session.push_video(
                    *source,
                    EncodedVideoAccessUnit {
                        data: keyframe
                            .as_ref()
                            .context("missing encoded AV1 fixture")?
                            .clone(),
                        width: 1280,
                        height: 720,
                        timestamp_us: super::super::common::webrtc::now_us()?,
                        key_frame: true,
                        qp: None,
                        metadata: EncodedVideoMetadata {
                            codec: EncodedVideoCodec::Av1,
                            simulcast_index: None,
                            temporal_index: None,
                        },
                    },
                )?,
            }
            tokio::time::sleep(Duration::from_millis(if dd { 34 } else { 100 })).await;
        }
        Ok::<_, anyhow::Error>(())
    };
    let view = async {
        let (mut viewer, receiver, _, parameters) =
            connect(host, egress, "av1-viewer", false, dd).await?;
        let sink = viewer.session.receiver(receiver)?;
        viewer.session.attach_raw_video(sink)?;
        viewer
            .lookup_video(ROOM, "av1-source", "camera", &track.publication_id)
            .await?;
        install(&mut viewer, 1, subscription(&track, parameters)).await?;
        let mut previous = None;
        for _ in 0..3 {
            let picture = loop {
                if let Some(picture) = viewer.session.try_raw_video_frame(sink)? {
                    break picture;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            };
            anyhow::ensure!(
                (picture.width, picture.height) == (1280, 720),
                "wrong remote AV1 dimensions"
            );
            anyhow::ensure!(
                previous != Some(picture.rtp_timestamp),
                "stale remote AV1 frame"
            );
            previous = Some(picture.rtp_timestamp);
        }
        if dd {
            use pulsebeam::sim_metrics::wan_repair;
            // The stock sender paces the stamped frame. Following pictures
            // can reach fanout while its interior fragment is still missing.
            wan_repair::arm_av1_interior(((ingress, 7443).into(), (egress, 7443).into()));
            stamp.set(true);
            let mut repaired = None;
            let delta = tokio::time::timeout(Duration::from_secs(1), async {
                loop {
                    while let Some(picture) = viewer.session.try_raw_video_frame(sink)? {
                        let bright = picture.buffer.as_bytes()[0] > 205;
                        if let Some(timestamp) = repaired {
                            anyhow::ensure!(!bright, "duplicate AV1 stamp");
                            return Ok::<_, anyhow::Error>(
                                picture.rtp_timestamp.wrapping_sub(timestamp),
                            );
                        }
                        if bright {
                            repaired = Some(picture.rtp_timestamp);
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .with_context(|| {
                format!(
                    "missing decoded repair or successor: {repaired:?} {:?}",
                    wan_repair::report()
                )
            })??;
            // The delayed original follows the authenticated RTX on the
            // wire. Its observation need not precede the decoded successor.
            let report = tokio::time::timeout(Duration::from_secs(1), async {
                loop {
                    if let Some(report) = wan_repair::report()
                        && report.late_original_offers.is_some()
                    {
                        return report;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .with_context(|| format!("missing delayed AV1 original: {:?}", wan_repair::report()))?;
            anyhow::ensure!(
                report.successor_before_repair
                    == Some(report.live_wire_timestamp.wrapping_add(delta))
                    && delta != 0
                    && report.late_original_matches == Some(true)
                    && report.late_original_offers == Some(0)
                    && report.repair_offers == 1
                    && report.rtc_enqueues == 1,
                "whole AV1 repair did not precede the queued successor: {report:?}, decoded delta={delta}"
            );
        }
        anyhow::ensure!(
            counter("fabric_rtp_av1_wan_enqueued") > wan_before,
            "AV1 bypassed the WAN receive branch"
        );
        anyhow::ensure!(
            (counter("fabric_rtp_av1_dd_enqueued") > dd_before) == dd,
            "AV1 DD forwarding disagrees with negotiated mode"
        );
        Ok::<_, anyhow::Error>(())
    };
    tokio::time::timeout(Duration::from_secs(12), async {
        pulsebeam_runtime::select! {
            result = replay => result,
            result = view => result,
        }
    })
    .await
    .with_context(|| {
        format!(
            "WAN AV1 did not sustain WebRTC decode; WAN packets enqueued={}, AV1 DD packets enqueued={}",
            counter("fabric_rtp_av1_wan_enqueued") - wan_before,
            counter("fabric_rtp_av1_dd_enqueued") - dd_before,
        )
    })?
}

#[test]
fn webrtc_state_av1_decodes_with_adopted_fid() {
    prove_webrtc_state_av1(1, false);
}

#[test]
fn webrtc_state_av1_decodes_with_adopted_fid_across_workers() {
    prove_webrtc_state_av1(2, false);
}

#[test]
fn webrtc_state_av1_carries_dd_without_selection() {
    prove_webrtc_state_av1(1, true);
}

#[test]
fn webrtc_state_av1_carries_dd_without_selection_across_workers() {
    prove_webrtc_state_av1(2, true);
}

fn prove_webrtc_state_av1(workers: usize, dd: bool) {
    let seed = crate::seed::selected(1);
    crate::sim_rand::set_thread_rng(seed);
    fastrand::seed(seed);
    pulsebeam_runtime::net::shaper::seed_impairments(seed);
    let subnet = reserve_subnet();
    let server = subnet_ip(subnet, 1);
    let client = subnet_ip(subnet, 2);
    let mut sim = crate::tests::common::network(seed, Duration::from_secs(8))
        .hosts([server, client])
        .expect("valid simulation topology");
    // Isolate downstream reordering and RTX. The first upstream sequence has
    // no predecessor from which to infer an earlier missing fragment.
    let uplink = Duration::from_millis(5);
    sim.latency(client, server, uplink..=uplink).unwrap();
    sim.serve(server, move || async move {
        sfu_node_builder(server, pulsebeam_runtime::rand::seeded_rng(seed), workers)
            .run(tokio_util::sync::CancellationToken::new())
            .await
            .map_err(Into::into)
    })
    .expect("register simulation host");
    sim.start(client, async move {
        session(WebRtcHost::bind(client)?, server, workers > 1, dd).await?;
        Ok(())
    })
    .expect("register simulation host");
    run_sim_or_timeout(&mut sim, Duration::from_secs(30)).expect("controlled WebRTC AV1 replay");
}
