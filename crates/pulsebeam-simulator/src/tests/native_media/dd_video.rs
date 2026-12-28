use std::{net::SocketAddr, time::Duration};

use crate::tests::native;
use anyhow::{Context, Result, ensure};
use native_fixture::Client;
use pulsebeam_agent_core::media::{
    jitter::GapReason,
    units::{Access, Cause, Codec, Dependency, Event, Framing},
    vp9::Descriptor,
};
use pulsebeam_agent_core::{DesiredState, MediaKind, MediaSlot, NativeResource, PublicationIntent};
use pulsebeam_agent_native::{
    bindings::{Forwarding, MediaScope, RtpExtension, RtpPayload},
    media::descriptor::WEBRTC_URI,
};
use pulsebeam_core::dd::DependencyDescriptorReader;
use pulsebeam_runtime::time::{Instant, sleep_until, timeout};
use pulsebeam_testdata::wire_capture::{Cursor, PacketKind, descriptor_rtp};

use crate::tests::common::provenance::{SourceEvent, stamp_event};

use super::{pinned_video, stage_rtp_source, whole_video::Endpoint};

pub(in crate::tests) mod paired;

pub(in crate::tests) const TRACK: &str = "spatial-camera";
const CAPTURE_PICTURES: u32 = 36;
const WIRE: &[u8] = include_bytes!("../../../../pulsebeam-testdata/fixtures/vp9-v1/L3T1/wire.bin");
const INDEX: &str = include_str!("../../../../pulsebeam-testdata/fixtures/vp9-v1/L3T1/wire.tsv");
const INDEPENDENT_WIRE: &[u8] =
    include_bytes!("../../../../pulsebeam-testdata/fixtures/vp9-v1/S3T1/wire.bin");
const INDEPENDENT_INDEX: &str =
    include_str!("../../../../pulsebeam-testdata/fixtures/vp9-v1/S3T1/wire.tsv");

#[derive(Clone, Copy)]
pub(in crate::tests) enum Graph {
    InterLayer,
    Independent,
    Temporal,
    TemporalReplacement,
    H264Temporal,
    Vp8Temporal,
    Av1Temporal,
    Av1Spatial,
    Av1KeyPicture,
    Vp9KeyPicture,
}

impl Graph {
    pub(super) fn codec(self) -> Codec {
        match self {
            Self::H264Temporal => Codec::H264,
            Self::Vp8Temporal => Codec::Vp8,
            Self::Av1Temporal | Self::Av1Spatial | Self::Av1KeyPicture => Codec::Av1,
            _ => Codec::Vp9,
        }
    }

    fn capture(self) -> (&'static [u8], &'static str, u16) {
        match self {
            Self::InterLayer => (WIRE, INDEX, 3),
            Self::H264Temporal => (
                include_bytes!("../../../../pulsebeam-testdata/fixtures/h264-v1/L1T3/wire.bin"),
                include_str!("../../../../pulsebeam-testdata/fixtures/h264-v1/L1T3/wire.tsv"),
                1,
            ),
            Self::Vp8Temporal => (
                include_bytes!("../../../../pulsebeam-testdata/fixtures/vp8-v1/L1T3/wire.bin"),
                include_str!("../../../../pulsebeam-testdata/fixtures/vp8-v1/L1T3/wire.tsv"),
                1,
            ),
            Self::Av1Temporal => (
                include_bytes!("../../../../pulsebeam-testdata/fixtures/av1-v1/L1T3/wire.bin"),
                include_str!("../../../../pulsebeam-testdata/fixtures/av1-v1/L1T3/wire.tsv"),
                1,
            ),
            Self::Av1Spatial => (
                include_bytes!("../../../../pulsebeam-testdata/fixtures/av1-v1/L3T1/wire.bin"),
                include_str!("../../../../pulsebeam-testdata/fixtures/av1-v1/L3T1/wire.tsv"),
                3,
            ),
            Self::Av1KeyPicture => (
                include_bytes!("../../../../pulsebeam-testdata/fixtures/av1-v1/L3T1_KEY/wire.bin"),
                include_str!("../../../../pulsebeam-testdata/fixtures/av1-v1/L3T1_KEY/wire.tsv"),
                3,
            ),
            Self::Vp9KeyPicture => (
                include_bytes!("../../../../pulsebeam-testdata/fixtures/vp9-v1/L3T1_KEY/wire.bin"),
                include_str!("../../../../pulsebeam-testdata/fixtures/vp9-v1/L3T1_KEY/wire.tsv"),
                3,
            ),
            Self::Independent => (INDEPENDENT_WIRE, INDEPENDENT_INDEX, 3),
            Self::Temporal | Self::TemporalReplacement => (
                include_bytes!("../../../../pulsebeam-testdata/fixtures/vp9-v1/L1T3/wire.bin"),
                include_str!("../../../../pulsebeam-testdata/fixtures/vp9-v1/L1T3/wire.tsv"),
                1,
            ),
        }
    }
}

pub(super) async fn exchange(
    address: SocketAddr,
    edge: SocketAddr,
    publisher_token: &str,
    receiver_token: &str,
    target: u32,
) -> Result<()> {
    let (mut publisher, source) =
        connect_publisher(address, edge.ip(), edge, publisher_token).await?;
    let (mut receiver, binding, _) = subscribe(
        Endpoint {
            placement: address,
            edge,
        },
        edge.ip(),
        receiver_token,
        &source.id,
        "video/vp9",
        Some(target),
        Duration::from_secs(2),
    )
    .await?;
    exchange_packets(&mut publisher, &source, &mut receiver, binding, target).await
}

async fn subscribe(
    endpoint: Endpoint,
    local: std::net::IpAddr,
    token: &str,
    id: &str,
    mime: &str,
    target: Option<u32>,
    budget: Duration,
) -> Result<(Box<Client>, MediaScope, DesiredState)> {
    let mut video = pinned_video(id.to_owned());
    video.decode_target = target;
    let desired = DesiredState {
        revision: 2,
        connected: true,
        video: vec![video],
        rtp_sources: vec![stage_rtp_source(id, mime)],
        ..Default::default()
    };
    let mut receiver = native::join_at(
        endpoint.placement,
        local,
        token,
        mime,
        Forwarding::Whole,
        desired.clone(),
    )
    .await?;
    let (binding, observed, _) =
        native::installed_within(&mut receiver, &NativeResource::VideoSubscription(0), budget)
            .await?;
    ensure!(observed == id && receiver.bootstrap_peer == Some(endpoint.edge));
    Ok((receiver, binding, desired))
}

pub(in crate::tests) async fn prove_projected_video(
    graph: Graph,
    local: std::net::IpAddr,
    [source_edge, viewer_edge]: [super::whole_video::Endpoint; 2],
    publisher_token: &str,
    viewer_token: &str,
) -> Result<()> {
    let (mut publisher, source) = connect_dd_publisher(
        source_edge.placement,
        local,
        source_edge.edge,
        publisher_token,
        graph.codec(),
    )
    .await?;
    let send = async {
        if source_edge.edge == viewer_edge.edge {
            replay(
                &mut publisher,
                &source,
                Replay::Periodic(graph, Instant::now()),
            )
            .await
        } else {
            replay(&mut publisher, &source, Replay::OnDemand(graph)).await
        }
    };
    let receive = prove_dd_cadence(
        viewer_edge,
        local,
        viewer_token,
        &source.id,
        Cadence::Capture(graph),
        (source_edge.edge != viewer_edge.edge).then_some(Duration::from_secs(8)),
    );
    pulsebeam_runtime::select! { result = receive => result, result = send => result }
}

pub(in crate::tests) enum Cadence {
    Capture(Graph),
    StockVideo(Codec),
}

struct SpatialPicture {
    timestamp: u32,
    access: Access,
    next_layer: u8,
    data: Vec<u8>,
    vp9_sizes: Vec<u32>,
}

impl SpatialPicture {
    fn finish(mut self) -> Result<(Access, Vec<u8>)> {
        if self.vp9_sizes.len() > 1 {
            // The libvpx input is one VP9 superframe, with little-endian layer sizes.
            const SIZE_BYTES: u8 = 4;
            let layers = u8::try_from(self.vp9_sizes.len())?;
            ensure!(layers <= 8, "too many VP9 superframe layers");
            let marker = 0xc0 | ((SIZE_BYTES - 1) << 3) | (layers - 1);
            self.data.push(marker);
            for size in self.vp9_sizes {
                self.data.extend_from_slice(&size.to_le_bytes());
            }
            self.data.push(marker);
        }
        Ok((self.access, self.data))
    }
}

pub(in crate::tests) async fn prove_dd_cadence(
    endpoint: Endpoint,
    local: std::net::IpAddr,
    token: &str,
    id: &str,
    cadence: Cadence,
    initial_binding_budget: Option<Duration>,
) -> Result<()> {
    let (codec, dimensions, frame_ticks) = match cadence {
        Cadence::Capture(graph) => (graph.codec(), (1152, 720), 3_000),
        Cadence::StockVideo(Codec::Vp9) => (Codec::Vp9, (640, 360), 3_060),
        Cadence::StockVideo(codec) => (codec, (1280, 720), 3_060),
    };
    let replace_structure = matches!(cadence, Cadence::Capture(Graph::TemporalReplacement));
    let key_picture = matches!(
        cadence,
        Cadence::Capture(Graph::Av1KeyPicture | Graph::Vp9KeyPicture)
    );
    let spatial = key_picture || matches!(cadence, Cadence::Capture(Graph::Av1Spatial));
    let (mime, name) = match codec {
        Codec::H264 => ("video/h264", "H264"),
        Codec::Vp8 => ("video/vp8", "VP8"),
        Codec::Av1 => ("video/av1", "AV1"),
        _ => ("video/vp9", "VP9"),
    };
    let mut decoder = super::whole_video::WebRtcDecoder::new(name)?;
    // The three targets keep every fourth, every second, or every picture.
    let stock = matches!(cadence, Cadence::StockVideo(_));
    let phases: &[_] = if stock {
        &[(0, frame_ticks, Some(0)), (0, frame_ticks, None)]
    } else if replace_structure {
        &[(1, 6_000, Some(2)), (1, 6_000, Some(2))]
    } else if spatial {
        &[
            (0, frame_ticks, None),
            (1, frame_ticks, None),
            (2, frame_ticks, None),
            (0, frame_ticks, None),
        ]
    } else {
        &[
            (0, frame_ticks * 4, None),
            (1, frame_ticks * 2, None),
            (2, frame_ticks, None),
            (0, frame_ticks * 4, None),
        ]
    };
    let initial_target = (!stock || codec == Codec::Vp9).then_some(phases[0].0);
    let (mut receiver, current, mut desired) = subscribe(
        endpoint,
        local,
        token,
        id,
        mime,
        initial_target,
        initial_binding_budget.unwrap_or(Duration::from_secs(2)),
    )
    .await?;
    let mut reader = packet_client::Encoded::new(current, codec);
    let mut last_decoded = None::<u32>;
    let mut original_rows = None;
    let mut since_loss = 0;
    for (index, &(target, ticks, expected_structure)) in phases.iter().enumerate() {
        let initial_phase = index == 0;
        if stock && !initial_phase {
            use pulsebeam_runtime::net::shaper;
            let port = receiver
                .carrier(receiver.active()?)?
                .socket
                .local_addr()
                .port();
            let to = SocketAddr::new(local, port);
            let edge = endpoint.edge;
            let before = shaper::directed_stats(edge, to).dropped_loss;
            native::block_media(edge, to);
            let until = Instant::now() + Duration::from_millis(102);
            while let Ok(event) =
                pulsebeam_runtime::time::timeout_at(until, native::next(&mut receiver)).await
            {
                ensure!(
                    receiver.bindings()?.primary(&event?).is_none(),
                    "{name} escaped the outage"
                );
            }
            shaper::remove_directed_link(edge, to);
            ensure!(
                shaper::directed_stats(edge, to).dropped_loss >= before + 2,
                "missing {name} downlink loss"
            );
        } else if !initial_phase && !replace_structure {
            native::select_video(
                &mut receiver,
                &mut desired,
                target,
                u64::try_from(index)? + 1,
            )
            .await?;
        }
        let dimensions = if spatial {
            [(288, 180), (576, 360), (1152, 720)][target as usize]
        } else {
            dimensions
        };
        // The AV1 spatial capture has one opening key picture per three-second loop.
        let budget = Duration::from_secs(if spatial && codec == Codec::Av1 { 4 } else { 3 });
        timeout(budget, async {
            let mut previous: Option<u32> = None;
            let mut consecutive = 0;
            let mut awaiting_entry = initial_phase || replace_structure || spatial || stock;
            let mut may_reset = !initial_phase && !stock;
            let mut picture: Option<SpatialPicture> = None;
            loop {
                let event = native::encoded(&mut receiver, &mut reader).await?;
                let unit = match event {
                    Event::Unit(unit) => unit,
                    // A policy change retires the forwarding branch and may
                    // discard its queued RTP. Resume at a fresh keyframe.
                    Event::Discontinuity(gap)
                        if may_reset
                            && gap.source == current
                            && matches!(gap.cause, Cause::Gap(GapReason::Deadline)) =>
                    {
                        may_reset = false;
                        awaiting_entry = true;
                        picture = None;
                        previous = None;
                        consecutive = 0;
                        continue;
                    }
                    event => anyhow::bail!("{name} cadence receive at target {target}: {event:?}"),
                };
                ensure!(unit.codec == codec && unit.source == current);
                let Dependency::Parsed(dd) = &unit.dependency else {
                    anyhow::bail!("{name} cadence unit lacks parsed DD: {:?}", unit.dependency);
                };
                let temporal_id = dd.temporal_id();
                if let Framing::Vp9 { descriptor, .. } = &unit.framing {
                    if let Some(layer) = descriptor.layer {
                        ensure!(layer.temporal_id == temporal_id);
                    } else {
                        ensure!(stock && temporal_id == 0, "missing VP9 layer");
                    }
                }
                let [a, b, c, d, ..] = unit
                    .rtp_time
                    .context("missing media RTP time")?
                    .to_le_bytes();
                let timestamp = u32::from_le_bytes([a, b, c, d]);
                let (access, data) = if spatial {
                    let (spatial_id, end_of_picture) = match &unit.framing {
                        Framing::Av1 {
                            layer,
                            end_of_picture,
                            ..
                        } => (layer.spatial_id, *end_of_picture),
                        Framing::Vp9 {
                            descriptor,
                            end_of_picture,
                        } => (
                            descriptor
                                .layer
                                .context("missing VP9 spatial framing")?
                                .spatial_id,
                            *end_of_picture,
                        ),
                        _ => anyhow::bail!("missing {name} spatial framing"),
                    };
                    ensure!(temporal_id == 0 && spatial_id == dd.spatial_id());
                    if picture.is_none() {
                        if awaiting_entry && unit.access != Access::IndependentVideo {
                            continue;
                        }
                        // L3T1_KEY only depends on lower spatial layers in key pictures.
                        let starts_at = if key_picture && unit.access == Access::DependentVideo {
                            u8::try_from(target)?
                        } else {
                            0
                        };
                        ensure!(
                            spatial_id == starts_at,
                            "wrong first layer for {name} target {target}"
                        );
                        picture = Some(SpatialPicture {
                            timestamp,
                            access: unit.access,
                            next_layer: starts_at,
                            data: Vec::new(),
                            vp9_sizes: Vec::new(),
                        });
                    }
                    let current = picture.as_mut().context("spatial picture assembly")?;
                    ensure!(
                        current.timestamp == timestamp && current.next_layer == spatial_id,
                        "{name} spatial units are not contiguous"
                    );
                    if codec == Codec::Vp9 {
                        current.vp9_sizes.push(u32::try_from(unit.data.len())?);
                    }
                    current.data.extend_from_slice(&unit.data);
                    current.next_layer += 1;
                    if !end_of_picture {
                        continue;
                    }
                    let complete = picture.take().context("spatial picture completion")?;
                    if awaiting_entry && u32::from(complete.next_layer) != target + 1 {
                        continue;
                    }
                    ensure!(
                        u32::from(complete.next_layer) == target + 1,
                        "wrong top layer for {name} target {target}"
                    );
                    complete.finish()?
                } else {
                    (unit.access, unit.data)
                };
                if stock && !initial_phase && awaiting_entry {
                    // The stock peer repairs the lost packets via RTX before
                    // the ordering deadline. Do not count them as fresh decode.
                    let before = last_decoded.context("missing pre-loss picture")?;
                    since_loss += 1;
                    ensure!(timestamp.wrapping_sub(before) == since_loss * frame_ticks);
                    if since_loss <= 3 {
                        continue;
                    }
                }
                if awaiting_entry {
                    if replace_structure && let Some(structure) = &dd.attached_structure {
                        ensure!(
                            structure.decode_target_count == 3,
                            "VP9 target count changed"
                        );
                    }
                    let attached_temporal_id =
                        dd.attached_structure.as_ref().and_then(|structure| {
                            structure
                                .templates
                                .iter()
                                .map(|template| template.temporal_id)
                                .max()
                        });
                    if access != Access::IndependentVideo
                        || expected_structure
                            .is_some_and(|expected| attached_temporal_id != Some(expected))
                    {
                        continue;
                    }
                    if replace_structure {
                        let structure = dd
                            .attached_structure
                            .as_ref()
                            .context("missing replacement")?;
                        ensure!(structure.decode_target_count == 3);
                        let rows = structure.templates.len();
                        if let Some(original) = original_rows {
                            if rows == original {
                                continue;
                            }
                            ensure!(rows == original + 1);
                        } else {
                            original_rows = Some(rows);
                        }
                    }
                    awaiting_entry = false;
                }
                ensure!(
                    last_decoded.is_none_or(|last| {
                        let delta = timestamp.wrapping_sub(last);
                        delta != 0 && delta < (1 << 31)
                    }),
                    "{name} decoder clock regressed"
                );
                let decoded = decoder.decode(timestamp, access, &data)?;
                ensure!(
                    decoded == dimensions,
                    "{name}: expected {dimensions:?}, decoded {decoded:?}"
                );
                last_decoded = Some(timestamp);
                consecutive = if u32::from(temporal_id) <= target
                    && previous.is_some_and(|last| timestamp.wrapping_sub(last) == ticks)
                {
                    consecutive + 1
                } else {
                    0
                };
                previous = Some(timestamp);
                if consecutive >= 5 {
                    return Ok(());
                }
            }
        })
        .await
        .with_context(|| {
            format!(
                "no six consecutive decoded pictures at {ticks} ticks for {name} (target {target})"
            )
        })??;
    }
    Ok(())
}

pub(in crate::tests) struct Source {
    pub id: String,
    pub scope: MediaScope,
}

pub(in crate::tests) async fn connect_publisher(
    address: SocketAddr,
    local: std::net::IpAddr,
    edge: SocketAddr,
    publisher_token: &str,
) -> Result<(Box<Client>, Source)> {
    connect_dd_publisher(address, local, edge, publisher_token, Codec::Vp9).await
}

pub(in crate::tests) async fn connect_dd_publisher(
    address: SocketAddr,
    local: std::net::IpAddr,
    edge: SocketAddr,
    publisher_token: &str,
    codec: Codec,
) -> Result<(Box<Client>, Source)> {
    let mime = match codec {
        Codec::H264 => "video/h264",
        Codec::Vp8 => "video/vp8",
        Codec::Av1 => "video/av1",
        Codec::Vp9 => "video/vp9",
        _ => anyhow::bail!("no descriptor replay publisher for {codec:?}"),
    };
    publish(
        Endpoint {
            placement: address,
            edge,
        },
        local,
        publisher_token,
        TRACK,
        pulsebeam_proto::state::CodecFormat::stock(mime).context("missing stock format")?,
        Forwarding::DescriptorRequired,
    )
    .await
}

pub(super) async fn publish(
    endpoint: Endpoint,
    local: std::net::IpAddr,
    token: &str,
    track: &str,
    format: pulsebeam_proto::state::CodecFormat,
    forwarding: Forwarding,
) -> Result<(Box<Client>, Source)> {
    let intent = DesiredState {
        revision: 2,
        connected: true,
        publications: vec![PublicationIntent {
            slot: track.into(),
            track_id: track.into(),
            kind: MediaKind::Video,
            active: true,
        }],
        ..Default::default()
    };
    let mut publisher = native::join_with_offer(
        endpoint.placement,
        local,
        token,
        Client::offer(format),
        forwarding,
        intent,
    )
    .await?;
    let (scope, id, _) = native::installed_within(
        &mut publisher,
        &NativeResource::MediaPublication(MediaSlot::LocalVideo(track.into())),
        Duration::from_secs(5),
    )
    .await?;
    ensure!(publisher.bootstrap_peer == Some(endpoint.edge));
    Ok((publisher, Source { id, scope }))
}

pub(in crate::tests) const PROTECTED_H264_MARKER: &str = "protected-h264-base";

#[derive(Clone, Copy, Debug)]
pub(in crate::tests) struct H264BasePicture {
    pub number: u16,
    pub timestamp: u32,
    pub generated: Duration,
}

pub(in crate::tests) enum Replay<'a> {
    Periodic(Graph, Instant),
    Layered(Instant, &'a mut paired::Encoder),
    Responsive(Graph),
    OnDemand(Graph),
    ExplicitTargets(Graph),
    OnRefresh(Graph),
    /// Record generation independently of delivery. The observer may hold a base picture.
    ObserveH264(&'a mut dyn FnMut(H264BasePicture) -> Duration),
}

pub(in crate::tests) async fn replay(
    publisher: &mut Client,
    source: &Source,
    mode: Replay<'_>,
) -> Result<()> {
    // A capped viewer needs the publisher's structure before it can
    // allocate a target. Responsive replay starts without waiting for PLI.
    let explicit = matches!(
        mode,
        Replay::ExplicitTargets(_) | Replay::Responsive(Graph::Av1Spatial)
    );
    if matches!(
        mode,
        Replay::ExplicitTargets(_) | Replay::OnDemand(_) | Replay::ObserveH264(_)
    ) {
        native::refresh(publisher, source.scope).await?;
    }
    let wait_for_refresh = matches!(mode, Replay::OnRefresh(_));
    let interrupt = explicit || matches!(mode, Replay::OnDemand(_) | Replay::Responsive(_));
    let mut observation = None;
    let mut encoder = None;
    let (graph, start) = match mode {
        Replay::Periodic(graph, at) => (graph, at),
        Replay::Layered(at, observer) => {
            encoder = Some(observer);
            (Graph::InterLayer, at)
        }
        Replay::ExplicitTargets(graph)
        | Replay::Responsive(graph)
        | Replay::OnDemand(graph)
        | Replay::OnRefresh(graph) => (graph, Instant::now()),
        Replay::ObserveH264(observe) => {
            observation = Some((pulsebeam_sim_net::elapsed(), observe));
            (Graph::H264Temporal, Instant::now())
        }
    };
    let mut refresh_pending = false;
    let mut next_packet_at = start;
    let mut next_cycle = start;
    let mut picture_offset = 0_u32;
    'stream: loop {
        let cycle_start = if wait_for_refresh {
            if !std::mem::take(&mut refresh_pending) {
                native::refresh(publisher, source.scope).await?;
            }
            Instant::now()
        } else {
            next_cycle
        };
        let mut captured_next = None;
        let mut last_picture = None;
        let mut pictures_sent = 0;
        let mut capture_dd = DependencyDescriptorReader::new();
        let mut writer = pulsebeam_core::dd::DependencyDescriptorWriter::new();
        let (wire, index, layers) = graph.capture();
        let mut capture =
            Cursor::new(wire, index).map_err(|_| anyhow::anyhow!("VP9 capture index"))?;
        while let Some(record) = capture.next_due(Duration::MAX) {
            if record.kind != PacketKind::Rtp {
                continue;
            }
            // Capture timestamps group stock packet bursts. Pace packets within
            // each burst so the replay respects the packet admission budget.
            let generated = cycle_start + record.send_after;
            let at = generated.max(next_packet_at);
            refresh_pending |= pace_until(publisher, source.scope, at).await?;
            let rtp = descriptor_rtp(record.bytes).context("capture RTP/DD")?;
            let timestamp = rtp
                .timestamp
                .wrapping_add(picture_offset.wrapping_mul(3000));
            let mut base_entry = None;
            if last_picture != Some(rtp.timestamp) {
                // The H264 capture includes a second IDR at 800 ms. Only a
                // new refresh may start another independently decodable run.
                if wait_for_refresh
                    && capture_dd
                        .read(rtp.descriptor)?
                        .frame_dependencies
                        .frame_diffs
                        .is_empty()
                    && pictures_sent != 0
                {
                    picture_offset += pictures_sent;
                    continue 'stream;
                }
                // Finish the current picture before answering a real refresh.
                // Start the next capture at its keyframe without resetting RTP.
                if interrupt && pictures_sent != 0 && std::mem::take(&mut refresh_pending) {
                    picture_offset += pictures_sent;
                    next_cycle = at;
                    continue 'stream;
                }
                last_picture = Some(rtp.timestamp);
                pictures_sent += 1;
                if let Some((origin, observe)) = &mut observation {
                    let dd = capture_dd.read(rtp.descriptor).context("H264 capture DD")?;
                    ensure!(
                        dd.start_of_frame,
                        "missing start of H264 picture {timestamp}"
                    );
                    if dd.temporal_id() == 0 {
                        let hold = observe(H264BasePicture {
                            number: dd.frame_number.wrapping_add(low16(picture_offset)),
                            timestamp,
                            generated: *origin + (generated - start),
                        });
                        refresh_pending |=
                            pace_until(publisher, source.scope, generated + hold).await?;
                        base_entry = Some(dd);
                    }
                }
            }
            ensure!(
                captured_next.is_none_or(|expected| expected == rtp.sequence),
                "capture sequence discontinuity"
            );
            captured_next = Some(rtp.sequence.wrapping_add(1));
            // Captures can use template DTIs. This publisher advertises the
            // actual vector on every fragment so even a cold relay can select.
            let mut dd = if matches!(graph, Graph::TemporalReplacement)
                && picture_offset >= 2 * CAPTURE_PICTURES
            {
                // Keep the three target meanings and coded cadence fixed. Reuse
                // the publisher's offset with an extra row for the top layer.
                let mut descriptor = capture_dd.read(rtp.descriptor).context("capture DD")?;
                if let Some(structure) = descriptor.attached_structure.as_mut() {
                    let last = structure.templates.last().context("empty table")?.clone();
                    structure.templates.push(last);
                }
                let mut bytes = [0; 255];
                let len = writer.write(&descriptor, &mut bytes)?;
                bytes[..len].to_vec()
            } else if explicit || wait_for_refresh && matches!(graph, Graph::Av1Spatial) {
                let mut descriptor = capture_dd.read(rtp.descriptor).context("capture DD")?;
                // Announce on base entries, not on every delta. Normalized
                // IDs survive filtering and the repeated table can make a
                // full-sized delta exceed the negotiated path budget.
                if descriptor.start_of_frame
                    && descriptor.spatial_id() == 0
                    && descriptor.frame_dependencies.frame_diffs.is_empty()
                {
                    descriptor.attached_structure = capture_dd.structure().cloned().map(Box::new);
                }
                descriptor.fields.set_custom_dtis(true);
                let mut bytes = [0; 255];
                let len = writer.write(&descriptor, &mut bytes)?;
                bytes[..len].to_vec()
            } else {
                rtp.descriptor.to_vec()
            };
            let mut payload = rtp.payload.to_vec();
            if picture_offset != 0 {
                let picture_shift = low16(picture_offset);
                let frame = u16::from_be_bytes([dd[1], dd[2]]);
                dd[1..3].copy_from_slice(
                    &frame
                        .wrapping_add(picture_shift.wrapping_mul(layers))
                        .to_be_bytes(),
                );
                if graph.codec() == Codec::Vp9 {
                    shift_picture_id(&mut payload, picture_shift)?;
                }
            }
            if let Some(encoder) = encoder.as_deref_mut() {
                encoder.packet(timestamp, &dd, &mut payload, refresh_pending)?;
                refresh_pending = false;
            }
            if let Some(mut base) = base_entry {
                // The WAN preserves the DD picture number; the native RTP
                // egress has its own timestamp space. Carry the same identity
                // in a non-VCL NAL to join actual receiver callbacks.
                let marker = stamp_event(
                    &[],
                    &SourceEvent {
                        source: PROTECTED_H264_MARKER.into(),
                        capture: u64::from(u16::from_be_bytes([dd[1], dd[2]])),
                        encoding: "L1T3/T0".into(),
                    },
                );
                // The base-only path omits enhancement positions. Reannounce
                // the fixed structure on its first packet, without changing
                // the DD identity or the original last packet's end flag.
                base.frame_number = u16::from_be_bytes([dd[1], dd[2]]);
                base.end_of_frame = false;
                base.attached_structure = capture_dd.structure().cloned().map(Box::new);
                let mut first_dd = vec![0; 255];
                let size = writer.write(&base, &mut first_dd)?;
                first_dd.truncate(size);
                refresh_pending |= send_capture_packet(
                    publisher,
                    source.scope,
                    timestamp,
                    false,
                    first_dd,
                    marker[4..].to_vec(),
                )
                .await?;
                dd[0] &= !0x80;
                refresh_pending |= pace_until(
                    publisher,
                    source.scope,
                    Instant::now() + Duration::from_millis(1),
                )
                .await?;
            }
            refresh_pending |=
                send_capture_packet(publisher, source.scope, timestamp, rtp.marker, dd, payload)
                    .await?;
            next_packet_at = Instant::now() + Duration::from_millis(1);
        }
        ensure!(
            pictures_sent == CAPTURE_PICTURES,
            "unexpected VP9 capture length"
        );
        picture_offset += CAPTURE_PICTURES;
        next_cycle = if let Some((at, peers)) = encoder
            .as_deref_mut()
            .and_then(|encoder| encoder.resume.take())
        {
            refresh_pending |= pace_until(publisher, source.scope, at).await?;
            for (from, to) in peers {
                let (count, ..) = pulsebeam::sim_metrics::wan_live_data(from.ip(), to.ip());
                ensure!(
                    count > 0 && pulsebeam::sim_metrics::wan_feedback(from.ip(), to.ip()).ccfb > 0,
                    "no confirmed regional traffic on {from}->{to}: {count} received"
                );
            }
            at
        } else {
            cycle_start + Duration::from_millis(1200)
        };
    }
}

fn low16(value: u32) -> u16 {
    let [low, high, ..] = value.to_le_bytes();
    u16::from_le_bytes([low, high])
}

async fn pace_until(publisher: &mut Client, scope: MediaScope, at: Instant) -> Result<bool> {
    let mut requested = false;
    while Instant::now() < at {
        pulsebeam_runtime::select! {
            () = sleep_until(at) => break,
            result = native::refresh(publisher,scope) => { result?; requested=true; },
        }
    }
    Ok(requested)
}

async fn send_capture_packet(
    publisher: &mut Client,
    scope: MediaScope,
    timestamp: u32,
    marker: bool,
    dd: Vec<u8>,
    payload: Vec<u8>,
) -> Result<bool> {
    native::submit(
        publisher,
        scope,
        RtpPayload {
            timestamp,
            marker,
            extensions: vec![RtpExtension {
                uri: WEBRTC_URI.into(),
                value: dd.into(),
            }],
            payload: payload.into(),
        },
    )
    .await
}

fn shift_picture_id(payload: &mut [u8], shift: u16) -> Result<()> {
    let [flags, first, rest @ ..] = payload else {
        anyhow::bail!("short VP9 replay payload")
    };
    ensure!(*flags & 0x80 != 0, "VP9 replay requires picture IDs");
    if *first & 0x80 != 0 {
        let second = rest.first_mut().context("short VP9 picture ID")?;
        let [high, low] = (u16::from_be_bytes([*first & 0x7f, *second]).wrapping_add(shift)
            & 0x7fff)
            .to_be_bytes();
        *first = high | 0x80;
        *second = low;
    } else {
        let [low, _] = shift.to_le_bytes();
        *first = first.wrapping_add(low) & 0x7f;
    }
    if *flags & 0x10 == 0 && *flags & 0x20 != 0 {
        let index = if *first & 0x80 != 0 { 2 } else { 1 };
        let tl0 = rest.get_mut(index).context("short VP9 TL0 index")?;
        let [low, _] = shift.to_le_bytes();
        *tl0 = tl0.wrapping_add(low);
    }
    Ok(())
}

async fn exchange_packets(
    publisher: &mut Client,
    source: &Source,
    receiver: &mut Client,
    binding: MediaScope,
    target: u32,
) -> Result<()> {
    let start = Instant::now();
    let send = replay(publisher, source, Replay::Responsive(Graph::InterLayer));
    let receive = async {
        let mut dd = DependencyDescriptorReader::new();
        let mut frames = [0_u32; 3];
        let mut ordered = packet_client::Ordered::new(binding);
        // The allocator first measures a live ladder, then admits an independent
        // picture at the requested target. Measure one second of selected output.
        let mut deadline = start + Duration::from_secs(3);
        loop {
            while let Some(released) = ordered
                .poll(Instant::now().into())
                .map_err(|_| anyhow::anyhow!("clock regressed"))?
            {
                let packet_client::Released::Packet { input, .. } = released else {
                    anyhow::bail!("VP9 delivery gap")
                };
                let packet = input.packet;
                let extension = packet
                    .extensions
                    .iter()
                    .find(|ext| ext.uri.as_ref() == WEBRTC_URI)
                    .context("missing forwarded DD")?;
                let facts = dd
                    .read(&extension.value)
                    .map_err(|e| anyhow::anyhow!("VP9 forwarded DD: {e:?}"))?;
                let (vp9, _) =
                    Descriptor::parse(&packet.payload).context("forwarded VP9 payload")?;
                let spatial = vp9.layer.context("VP9 spatial layer")?.spatial_id;
                ensure!(
                    u32::from(spatial) <= target,
                    "VP9 layer {spatial} leaked above target {target}"
                );
                if facts.end_of_frame && vp9.frame_end {
                    if u32::from(spatial) == target && frames[usize::from(spatial)] == 0 {
                        deadline = Instant::now() + Duration::from_secs(1);
                    }
                    *frames
                        .get_mut(usize::from(spatial))
                        .context("unexpected VP9 layer")? += 1;
                }
            }
            let wake = ordered
                .deadline()
                .map_or(deadline, |at| deadline.min(at.into()));
            if Instant::now() >= deadline {
                break;
            }
            if let Ok(result) =
                pulsebeam_runtime::time::timeout_at(wake, native::next(receiver)).await
            {
                let event = result?;
                if let Some(primary) = receiver.bindings()?.primary(&event) {
                    ensure!(primary.scope == binding);
                    ensure!(matches!(
                        ordered.push(Instant::now().into(), &primary),
                        pulsebeam_agent_native::jitter::Push::Queued
                    ));
                }
            }
        }
        ensure!(
            frames
                .iter()
                .take(target as usize + 1)
                .all(|&count| count >= 20),
            "target {target} did not carry the captured spatial chain: {frames:?}"
        );
        anyhow::Ok(())
    };
    pulsebeam_runtime::select! { result = receive => result, result = send => result }
}
