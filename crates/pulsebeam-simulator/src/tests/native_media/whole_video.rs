use std::{
    net::{IpAddr, SocketAddr},
    time::Duration,
};

use crate::tests::native;
use anyhow::{Context, Result, ensure};
use pulsebeam_agent_core::media::units::{
    Access, Cause, Codec, Depacketizer, Dependency, Event, OrderedPacket,
};
use pulsebeam_agent_core::{DesiredState, MediaKind, MediaSlot, NativeResource, PublicationIntent};
use pulsebeam_agent_native::bindings::{Forwarding, RtpPayload};
use pulsebeam_rtc_simulation::{
    Environment, OwnedVideoDecoder, VideoCodecFormat, VideoDecoderFactoryHandle,
};
use pulsebeam_runtime::time::{Instant, timeout, timeout_at};
use pulsebeam_testdata::wire_capture::{Cursor, PacketKind, descriptor_rtp};

use super::{pinned_video, stage_rtp_source};

const TRACK: &str = "whole-camera";
const PICTURES: usize = 20;

#[derive(Clone, Copy)]
pub(in crate::tests) enum Capture {
    H264,
    Vp8,
    Vp9,
    Av1,
}

impl Capture {
    fn format(self) -> (Codec, &'static str, &'static str) {
        match self {
            Self::H264 => (Codec::H264, "video/h264", "H264"),
            Self::Vp8 => (Codec::Vp8, "video/vp8", "VP8"),
            Self::Vp9 => (Codec::Vp9, "video/vp9", "VP9"),
            Self::Av1 => (Codec::Av1, "video/av1", "AV1"),
        }
    }

    fn wire(self) -> (&'static [u8], &'static str) {
        macro_rules! fixture {
            ($path:literal) => {
                (
                    include_bytes!(concat!(
                        "../../../../pulsebeam-testdata/fixtures/",
                        $path,
                        "/wire.bin"
                    )),
                    include_str!(concat!(
                        "../../../../pulsebeam-testdata/fixtures/",
                        $path,
                        "/wire.tsv"
                    )),
                )
            };
        }
        match self {
            Self::H264 => fixture!("h264-v1/L1T1"),
            Self::Vp8 => fixture!("vp8-v1/L1T1"),
            Self::Vp9 => fixture!("vp9-v1/L1T1"),
            Self::Av1 => fixture!("av1-v1/L1T1"),
        }
    }
}

#[derive(Clone, Copy)]
pub(in crate::tests) struct Endpoint {
    pub placement: SocketAddr,
    pub edge: SocketAddr,
}

pub(in crate::tests) async fn prove_whole_video(
    case: Capture,
    local: IpAddr,
    [source_edge, viewer_edge]: [Endpoint; 2],
    publisher_token: &str,
    viewer_token: &str,
) -> Result<()> {
    let (codec, mime, name) = case.format();
    let intent = DesiredState {
        revision: 2,
        connected: true,
        publications: vec![PublicationIntent {
            slot: TRACK.into(),
            track_id: TRACK.into(),
            kind: MediaKind::Video,
            active: true,
        }],
        ..Default::default()
    };
    let mut publisher = native::join_at(
        source_edge.placement,
        local,
        publisher_token,
        mime,
        Forwarding::Whole,
        intent,
    )
    .await?;
    let target = NativeResource::MediaPublication(MediaSlot::LocalVideo(TRACK.into()));
    let (source, id, _) = native::installed(&mut publisher, &target).await?;
    ensure!(publisher.bootstrap_peer == Some(source_edge.edge));

    let (wire, index) = case.wire();
    let mut capture =
        Cursor::new(wire, index).map_err(|_| anyhow::anyhow!("{name} capture index"))?;
    let mut assembler = Depacketizer::new((), codec).with_av1_whole_source();
    let mut packets = Vec::new();
    let mut expected = Vec::new();
    let captured_at = Instant::now().into_std();
    while let Some(record) = capture.next_due(Duration::MAX) {
        if record.kind != PacketKind::Rtp {
            continue;
        }
        let rtp = descriptor_rtp(record.bytes).with_context(|| format!("{name} captured RTP"))?;
        match assembler
            .push(
                (),
                OrderedPacket {
                    sequence: packets.len() as u64,
                    timestamp: rtp.timestamp,
                    rtp_time: None,
                    arrived_at: captured_at,
                    marker: rtp.marker,
                    payload: rtp.payload,
                    descriptor: None,
                },
            )
            .map_err(|e| anyhow::anyhow!("{name} capture assembly: {e:?}"))?
        {
            Some(Event::Unit(unit)) => expected.push((unit.access, unit.data)),
            None => {}
            event => anyhow::bail!("{name} capture discontinuity: {event:?}"),
        }
        packets.push((record.send_after, rtp));
    }
    ensure!(
        expected.len() >= PICTURES && expected[0].0 == Access::IndependentVideo,
        "incomplete {name} capture"
    );
    let send = async {
        let mut start = Instant::now();
        let mut next = start;
        let mut rtp_offset = 0_u32;
        let cycle_ticks = u32::try_from(expected.len())? * 3000;
        let cycle = Duration::from_micros(u64::from(cycle_ticks) * 1000 / 90);
        loop {
            for (elapsed, packet) in &packets {
                let send_at = (start + *elapsed).max(next);
                if let Ok(result) = timeout_at(send_at, native::drive(&mut publisher)).await {
                    result?;
                }
                native::submit(
                    &mut publisher,
                    source,
                    RtpPayload {
                        timestamp: packet.timestamp.wrapping_add(rtp_offset),
                        marker: packet.marker,
                        extensions: vec![],
                        payload: packet.payload.to_vec().into(),
                    },
                )
                .await?;
                let admitted = Instant::now();
                if admitted > send_at {
                    start += admitted - send_at;
                }
                next = admitted + Duration::from_millis(1);
            }
            start += cycle;
            rtp_offset = rtp_offset.wrapping_add(cycle_ticks);
        }
    };
    let receive = async {
        let intent = DesiredState {
            revision: 2,
            connected: true,
            video: vec![pinned_video(id.clone())],
            rtp_sources: vec![stage_rtp_source(&id, mime)],
            ..Default::default()
        };
        let mut receiver = native::join_at(
            viewer_edge.placement,
            local,
            viewer_token,
            mime,
            Forwarding::Whole,
            intent,
        )
        .await?;
        let (binding, observed, _) = native::installed_within(
            &mut receiver,
            &NativeResource::VideoSubscription(0),
            Duration::from_secs(5),
        )
        .await?;
        ensure!(observed == id && receiver.bootstrap_peer == Some(viewer_edge.edge));
        let mut reader = packet_client::Encoded::whole(binding, codec);
        let mut decoder = WebRtcDecoder::new(name)?;
        let mut index = 0;
        let mut previous = None;
        while index < PICTURES {
            let unit = match native::encoded(&mut receiver, &mut reader).await? {
                Event::Unit(unit) => unit,
                // A cold WAN branch can start in the middle of a picture.
                Event::Discontinuity(gap)
                    if index == 0 && matches!(gap.cause, Cause::MissingBoundary) =>
                {
                    continue;
                }
                event => anyhow::bail!("{name} unit {index} missing: {event:?}"),
            };
            ensure!(
                unit.source == binding && unit.codec == codec,
                "incorrect {name} binding or codec"
            );
            ensure!(
                matches!(unit.dependency, Dependency::Absent),
                "unexpected DD on {name} whole stream"
            );
            // The subscription can attach between capture epochs. Begin with
            // the next complete first picture and require consecutive units.
            if index == 0 && unit.data != expected[0].1 {
                continue;
            }
            ensure!(
                (unit.access, &unit.data) == (expected[index].0, &expected[index].1),
                "{name} unit {index} changed in transit"
            );
            let [a, b, c, d, ..] = unit
                .rtp_time
                .with_context(|| format!("{name} unit missing RTP time"))?
                .to_le_bytes();
            let timestamp = u32::from_le_bytes([a, b, c, d]);
            ensure!(
                previous.is_none_or(|last| timestamp.wrapping_sub(last) == 3000),
                "{name} unit {index} has a nonconsecutive RTP timestamp"
            );
            previous = Some(timestamp);
            ensure!(
                decoder
                    .decode(timestamp, unit.access, &unit.data)
                    .with_context(|| format!("{name} decode failed at unit {index}"))?
                    == (1152, 720)
            );
            index += 1;
        }
        Ok(())
    };
    timeout(Duration::from_secs(18), async {
        pulsebeam_runtime::select! { result = send => result, result = receive => result }
    })
    .await
    .with_context(|| format!("remote {name} encoded receive timed out"))?
}

pub(super) fn screen_format() -> pulsebeam_proto::state::CodecFormat {
    use pulsebeam_proto::state::{CodecFormat, H264Parameters, codec_format};

    // screen_f_vbr.h264 carries a Constrained Baseline level 4.0 SPS (42c028).
    CodecFormat::from(codec_format::Codec::H264(H264Parameters {
        profile_level_id: Some(0x42e028),
        level_asymmetry_allowed: Some(true),
    }))
}

pub(super) async fn level_four_screen(
    address: SocketAddr,
    edge: SocketAddr,
    publisher_token: &str,
    viewer_token: &str,
) -> Result<()> {
    use super::SCREEN_TRACK;
    use native_fixture::Client;
    let format = screen_format();
    let offer = Client::offer(format.clone());
    let (mut sender, super::dd_video::Source { id, scope: source }) = super::dd_video::publish(
        Endpoint {
            placement: address,
            edge,
        },
        edge.ip(),
        publisher_token,
        SCREEN_TRACK,
        format.clone(),
        Forwarding::Whole,
    )
    .await?;
    let track = NativeResource::MediaPublication(MediaSlot::LocalVideo(SCREEN_TRACK.into()));
    let mut receiver = native::join_with_offer(
        address,
        edge.ip(),
        viewer_token,
        offer,
        Forwarding::Whole,
        DesiredState {
            revision: 2,
            connected: true,
            video: vec![pinned_video(id.clone())],
            rtp_sources: vec![pulsebeam_agent_core::RtpSource::new(
                id.clone(),
                "stage".into(),
                format,
            )],
            ..Default::default()
        },
    )
    .await?;
    let output = NativeResource::VideoSubscription(0);
    let (binding, observed, _) = native::installed(&mut receiver, &output).await?;
    ensure!(observed == id);
    for (client, target) in [(&sender, &track), (&receiver, &output)] {
        let (_, live) = client
            .bindings()?
            .live_target(target)
            .context("missing screen binding")?;
        let codec = &live.rtp.codec;
        ensure!(
            codec
                .parameters
                .fmtp
                .get("profile-level-id")
                .map(String::as_str)
                == Some("42e028")
                && codec.repair_payload_type.is_some(),
            "unexpected screen envelope: {codec:?}"
        );
    }
    timeout(Duration::from_secs(2), native::refresh(&mut sender, source))
        .await
        .context("missing initial screen demand")??;
    let receive = async {
        let mut reader = packet_client::Encoded::whole(binding, Codec::H264);
        let mut decoder = WebRtcDecoder::for_format(
            VideoCodecFormat::new("H264")
                .with_parameter("packetization-mode", "1")
                .with_parameter("profile-level-id", "42e028")
                .with_parameter("level-asymmetry-allowed", "1"),
        )?;
        // The recording starts with one SEI before the first in-band SPS.
        // A cold receiver cannot establish the AU boundary from the SEI.
        ensure!(matches!(
            native::encoded(&mut receiver, &mut reader).await?,
            Event::Discontinuity(gap) if gap.cause == Cause::MissingBoundary
                && gap.sequence.end == gap.sequence.start + 1
        ));
        let mut previous = None;
        for _ in 0..3 {
            let event = native::encoded(&mut receiver, &mut reader).await?;
            let Event::Unit(unit) = event else {
                anyhow::bail!("incomplete screen access unit after {previous:?}: {event:?}");
            };
            ensure!(previous.is_some() || unit.access == Access::IndependentVideo);
            let stamp = unit.rtp_time.context("screen timestamp")?;
            if let Some(last) = previous {
                ensure!(
                    stamp.checked_sub(last) == Some(180_000),
                    "screen cadence: {last} → {stamp}"
                );
            }
            previous = Some(stamp);
            ensure!(
                decoder.decode(
                    u32::try_from(stamp & u64::from(u32::MAX))?,
                    unit.access,
                    &unit.data
                )? == (1878, 1056)
            );
        }
        ensure!(pulsebeam::sim_metrics::routing_counter("direct_match_split_owners") > 0);
        Ok(())
    };
    timeout(Duration::from_secs(10), async {
        pulsebeam_runtime::select! {
            result = super::replay_screen(&mut sender, source, Instant::now()) => result,
            result = receive => result,
        }
    })
    .await
    .context("level 4.0 screen decode timed out")?
}

pub(super) struct WebRtcDecoder {
    decoder: OwnedVideoDecoder,
}

impl WebRtcDecoder {
    pub(super) fn new(name: &str) -> Result<Self> {
        Self::for_format(VideoCodecFormat::new(name))
    }

    fn for_format(format: VideoCodecFormat) -> Result<Self> {
        let factory = VideoDecoderFactoryHandle::builtin()?;
        let environment = Environment::builder().build()?;
        let decoder = factory.create_decoder(&environment, &format)?;
        Ok(Self { decoder })
    }

    pub(super) fn decode(
        &mut self,
        timestamp: u32,
        access: Access,
        data: &[u8],
    ) -> Result<(i32, i32)> {
        let (frame, status) =
            self.decoder
                .decode(data, timestamp, access == Access::IndependentVideo)?;
        ensure!(status == 0, "native decode failed");
        ensure!(
            frame.rtp_timestamp == timestamp,
            "decoder did not return the supplied picture"
        );
        Ok((frame.width.try_into()?, frame.height.try_into()?))
    }
}
