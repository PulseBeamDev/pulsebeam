use super::*;
use crate::tests::native::paired::{Path, Wire, route, rtp};
use packet_client::{Ordered, Pictures, Planes};
use pulsebeam_agent_core::TrackSelector;
use pulsebeam_agent_native::{
    assembly::{Discontinuity, Picture},
    bindings::WriteError,
    jitter::Push,
    native::{OpaqueClock, OpaqueForwarding, OpaqueRequirements},
};
use pulsebeam_runtime::{net::shaper, time::timeout_at};
use pulsebeam_udp::simulation::SendWatch;
use std::{cell::RefCell, rc::Rc};

#[test]
fn layered_opaque_matches_vp9() {
    let run = |custom| {
        let (result, mut trace) = tokio::sync::oneshot::channel();
        super::super::run_media_witness(|_| super::super::Scenario::PairedVideo(custom, result));
        trace.try_recv().unwrap()
    };
    compare(run(false), run(true));
}

fn compare(stock: Trace, custom: Trace) {
    assert_eq!(stock.wire.len(), custom.wire.len());
    for (hop, (a, b)) in stock.wire.iter().zip(&custom.wire).enumerate() {
        for (i, (left, right)) in a.writes.iter().zip(&b.writes).enumerate() {
            assert_eq!(left, right, "hop {hop}, protected write {i}");
        }
        assert_eq!(
            a.writes.len(),
            b.writes.len(),
            "hop {hop} tails: {:?} vs {:?}",
            a.writes.last(),
            b.writes.last()
        );
    }
    assert_eq!(stock.arrivals, custom.arrivals);
    assert_eq!(stock.pictures, custom.pictures);
    assert_eq!(stock.expired, custom.expired);
    assert_eq!(stock.gaps, custom.gaps);
    assert_eq!(stock.refresh, custom.refresh);
}

pub(in crate::tests) enum SourceCase {
    Local(bool),
    // First evict a selected original. Then drop that same position with the cache intact.
    Regional(Option<u64>),
}

pub(in crate::tests) fn compare_before_loss(miss: &Trace, hit: &Trace) {
    assert_eq!(miss.dropped_offset, hit.dropped_offset);
    assert_eq!(miss.pictures[..30], hit.pictures[..30]);
    assert_eq!(miss.probe_ticks, hit.probe_ticks);
    let ticks = hit.probe_ticks.expect("original capture position");
    assert!(
        hit.pictures.iter().any(|picture| picture.1 == ticks),
        "repaired picture {ticks} was not decoded"
    );
    assert!(
        !miss.pictures.iter().any(|picture| picture.1 == ticks),
        "incomplete picture {ticks} was decoded"
    );
    let downlink = |trace: &Trace| {
        let offset = ticks.checked_sub(trace.pictures[0].1).unwrap();
        trace.wire[1]
            .writes
            .iter()
            .filter(|write| write.3 == offset)
            .count()
    };
    assert_eq!(downlink(miss), 0, "partial picture reached the client");
    assert!(downlink(hit) > 0);
    assert!(miss.pictures.iter().any(|picture| picture.1 > ticks));
    let cutoff = miss.pictures[29].0;
    assert_eq!(miss.wire.len(), hit.wire.len());
    for (a, b) in miss.wire.iter().zip(&hit.wire) {
        let prefix = |wire: &Wire| wire.writes.partition_point(|w| w.0 <= cutoff);
        assert_eq!(a.writes[..prefix(a)], b.writes[..prefix(b)]);
    }
}

#[derive(Default)]
pub(in crate::tests) struct Trace {
    pub(in crate::tests) dropped_offset: Option<u64>,
    probe_ticks: Option<u32>,
    wire: Vec<Wire>,
    arrivals: Vec<(std::time::Instant, u64)>,
    pictures: Vec<(Instant, u32, u8)>,
    expired: Vec<Instant>,
    gaps: Vec<(Instant, std::ops::Range<u64>)>,
    refresh: Vec<Instant>,
}

// Generate each source plane independently from its picture coordinates.
fn pixels(timestamp: u32, layer: u8, offset: usize, len: usize) -> impl Iterator<Item = u8> {
    (offset..offset + len).map(move |column| {
        let [x, y, ..] = column.to_le_bytes();
        let [a, ..] = (timestamp / 3000).to_le_bytes();
        let b = layer.wrapping_add(77);
        x.wrapping_mul(73).wrapping_add(y) ^ a.wrapping_mul(19) ^ b
    })
}

#[derive(Default)]
pub(in crate::tests) struct Encoder {
    pub(super) resume: Option<(Instant, Vec<(SocketAddr, SocketAddr)>)>,
    dd: pulsebeam_agent_native::media::descriptor::Reader,
    codec: Option<Planes>,
    portable_payload: Option<usize>,
    origin: Option<u32>,
    offset: usize,
    refresh: Vec<Instant>,
}

impl Encoder {
    pub(super) fn packet(
        &mut self,
        timestamp: u32,
        dd: &[u8],
        payload: &mut Vec<u8>,
        refresh: bool,
    ) -> Result<()> {
        if refresh {
            self.refresh.push(Instant::now());
        }
        if let Some(codec) = &mut self.codec {
            let frame = self.dd.read(dd).context("input descriptor")?;
            if frame.start_of_frame {
                self.offset = 0;
            }
            let ticks = timestamp.wrapping_sub(*self.origin.get_or_insert(timestamp));
            // Choose plane size before encoding. Never trim an encoded payload.
            if let Some(limit) = self.portable_payload {
                payload.truncate(limit);
            }
            // The SCTP receiver joins a periodic capture at any GOP. The
            // relay loss probe instead distinguishes repeated source pictures.
            let sample = if self.portable_payload.is_some() {
                ticks % (CAPTURE_PICTURES * 3000)
            } else {
                ticks
            };
            let colors = pixels(sample, frame.spatial_id(), self.offset, payload.len());
            for (byte, pixel) in payload.iter_mut().zip(colors) {
                *byte = pixel;
            }
            self.offset += payload.len();
            codec
                .encode(&frame, payload)
                .context("missing reference at encoder")?;
        }
        Ok(())
    }
}

enum Decoder {
    Vp9(super::super::whole_video::WebRtcDecoder),
    Custom(Planes),
}

impl Decoder {
    fn decode(&mut self, ticks: u32, picture: Picture<impl AsRef<[u8]>>) -> Result<u8> {
        let count = u8::try_from(picture.frames.len())?;
        ensure!((1..=2).contains(&count));
        let mut vp9 = SpatialPicture {
            timestamp: picture.timestamp,
            access: Access::DependentVideo,
            next_layer: 0,
            data: vec![],
            vp9_sizes: vec![],
        };
        for (spatial, frame) in picture.frames.iter().enumerate() {
            let dd = &frame.start;
            ensure!(usize::from(dd.spatial_id()) == spatial);
            if spatial > 0 {
                ensure!(dd.frame_dependencies.frame_diffs.contains(&1));
            }
            match self {
                Self::Custom(decoder) => {
                    let output = decoder
                        .decode(frame)
                        .context("missing dependency at decoder")?;
                    ensure!(
                        !output.is_empty()
                            && output.iter().copied().eq(pixels(
                                ticks,
                                dd.spatial_id(),
                                0,
                                output.len()
                            )),
                        "wrong pixels at frame {} layer {spatial}",
                        dd.frame_number
                    );
                }
                Self::Vp9(_) => {
                    let before = vp9.data.len();
                    for fragment in &frame.fragments {
                        let (header, data) =
                            Descriptor::parse(fragment.as_ref()).context("missing VP9 payload")?;
                        if spatial == 0 && !header.predicted {
                            vp9.access = Access::IndependentVideo;
                        }
                        vp9.data.extend_from_slice(data);
                    }
                    vp9.vp9_sizes.push((vp9.data.len() - before).try_into()?);
                }
            }
        }
        if let Self::Vp9(decoder) = self {
            let (access, data) = vp9.finish()?;
            let (_, height) = decoder.decode(picture.timestamp, access, &data)?;
            ensure!(
                height == 180 * i32::from(count),
                "unexpected VP9 height {height}, layers {count}"
            );
        }
        Ok(count - 1)
    }
}

async fn publish(
    path: &Path,
    publisher: &str,
    custom: bool,
    portable_bytes: Option<std::num::NonZeroU16>,
) -> Result<(Box<Client>, Source, u32, DesiredState, NativeResource)> {
    let ingress = path.endpoints[0];
    let regional = !path.peers.is_empty();
    let mut reading = DesiredState {
        revision: 2,
        connected: true,
        ..Default::default()
    };
    let mut publishing = reading.clone();
    let selector = TrackSelector {
        room: "stage".into(),
        participant_id: if regional { "video-publisher" } else { "alice" }.into(),
        track_id: if custom { "planes" } else { TRACK }.into(),
    };
    let (publication, subscription) = if custom {
        let pair = packet_client::packet_track(
            &mut publishing,
            &mut reading,
            selector,
            OpaqueClock::Khz90,
            OpaqueRequirements {
                forwarding: OpaqueForwarding::Described,
                refreshable: true,
                portable_bytes,
                ..Default::default()
            },
        );
        reading.opaque_subscriptions[0].decode_target = Some(0);
        pair
    } else {
        publishing.publications.push(PublicationIntent {
            slot: TRACK.into(),
            track_id: TRACK.into(),
            kind: MediaKind::Video,
            active: true,
        });
        reading.video.push(pulsebeam_agent_core::VideoSubscription {
            selector: Some(selector),
            decode_target: Some(0),
            ..pinned_video(String::new())
        });
        (
            NativeResource::MediaPublication(MediaSlot::LocalVideo(TRACK.into())),
            NativeResource::VideoSubscription(0),
        )
    };
    let mut tx = native::join_at(
        ingress.placement,
        path.client,
        publisher,
        "video/vp9",
        Forwarding::DescriptorRequired,
        publishing,
    )
    .await?;
    let (scope, id, primary) = native::installed(&mut tx, &publication).await?;
    ensure!(tx.bootstrap_peer == Some(ingress.edge));
    Ok((tx, Source { id, scope }, primary, reading, subscription))
}

pub(in crate::tests) async fn receive_sctp(
    path: Path,
    publisher: &str,
    subscription: &webrtc_peer::observations::PacketSubscription,
) -> Result<()> {
    use pulsebeam_agent_core::PacketEvent;
    use pulsebeam_agent_native::{
        assembly::Assembler,
        jitter::{Input, Usage},
    };
    use pulsebeam_proto::data_endpoint::SCTP_RTP_PLAINTEXT_BYTES as LIMIT;
    let (mut tx, source, ..) =
        publish(&path, publisher, true, std::num::NonZeroU16::new(LIMIT)).await?;
    let mut encoder = Encoder {
        codec: Some(Planes::default()),
        portable_payload: Some(
            pulsebeam_core::rtp_wire::channel::projected_payload_budget(LIMIT, true, None)
                .context("channel budget")?,
        ),
        ..Default::default()
    };
    let mut send = Box::pin(replay(
        &mut tx,
        &source,
        Replay::Layered(Instant::now() + Duration::from_secs(2), &mut encoder),
    ));
    let receive = async {
        let ready = subscription
            .next()
            .await?
            .context("subscription ended before installation")?;
        let PacketEvent::Ready {
            publication_id,
            clock_rate: 90_000,
            packet_bytes: LIMIT,
            require_descriptor: true,
            refreshable: true,
            ..
        } = ready
        else {
            anyhow::bail!("wrong installation: {ready:?}");
        };
        ensure!(publication_id == source.id);
        let mut assembler = Assembler::new(
            (),
            Usage {
                packets: 64,
                bytes: 80_000,
            },
            Duration::from_millis(250),
        );
        let mut decoder = Decoder::Custom(Planes::default());
        let mut first = None;
        let mut count = 0;
        while let Some(event) = subscription.next().await? {
            let PacketEvent::Primary {
                position,
                arrival_micros,
                packet,
            } = event
            else {
                ensure!(
                    matches!(event, PacketEvent::SenderReport { .. }),
                    "unexpected {event:?}"
                );
                continue;
            };
            let at = Duration::from_micros(arrival_micros);
            let dd = packet.descriptor.context("missing DD")?;
            let fragment = Input {
                retained_bytes: std::num::NonZeroUsize::new(packet.payload.capacity())
                    .context("empty plane")?,
                packet: packet.payload,
                source: (),
                sequence: position,
                timestamp: packet.timestamp,
                arrived_at: at,
            };
            if let Some(picture) = assembler
                .push(at, fragment, packet.marker, &dd)
                .map_err(|reason| anyhow::anyhow!("SCTP picture: {reason:?}"))?
            {
                let ticks = picture
                    .timestamp
                    .wrapping_sub(*first.get_or_insert(picture.timestamp));
                // The second spatial layer enters at the independent
                // picture 24. Check every picture through the end of this GOP.
                ensure!(ticks == count * 3000);
                ensure!(decoder.decode(ticks + 24 * 3000, picture)? == 1);
                count += 1;
                if count == 12 {
                    return anyhow::Ok(());
                }
            }
        }
        anyhow::bail!("subscription ended after {count} pictures")
    };
    tokio::select! {
        result = &mut send => {
            result?;
            anyhow::bail!("publisher stopped before decode")
        },
        result = timeout(Duration::from_secs(10), receive) => result.with_context(||format!("SCTP decode timeout, per-hop DATA: {:?}",path.peers.iter().map(|(from,to)|pulsebeam::sim_metrics::wan_live_data(from.ip(),to.ip())).collect::<Vec<_>>()))??,
    }
    subscription.close().await?;
    Ok(())
}

pub(in crate::tests) async fn exchange(
    path: Path,
    publisher: &str,
    viewer: &str,
    case: SourceCase,
) -> Result<Trace> {
    let (custom, repair_offset) = match case {
        SourceCase::Local(custom) => (custom, None),
        SourceCase::Regional(position) => (true, position),
    };
    // Installation starts the refresh debounce, so match discovery as well as media.
    let [_, egress] = path.endpoints;
    let edge = egress.edge;
    let regional = !path.peers.is_empty();
    let publish_at = Instant::now() + Duration::from_millis(if regional { 2250 } else { 650 });
    // Advertise one 1.2 s capture, then start from a common independent
    // picture once the receiving allocator has measured the ladder.
    let resume = regional.then(|| publish_at + Duration::from_secs(3));
    let start = resume.map_or(publish_at, |at| at + Duration::from_millis(2400));
    let (mut tx, source, primary, mut reading, subscription) =
        publish(&path, publisher, custom, None).await?;
    let scope = source.scope;
    let missing = RtpPayload {
        timestamp: 0,
        marker: true,
        extensions: vec![],
        payload: vec![0; 32].into(),
    };
    if custom {
        let rejected = tx
            .bindings_mut()?
            .sender(scope)
            .submit(Instant::now().into(), missing.clone())
            .unwrap_err();
        ensure!(rejected.reason == WriteError::InvalidRtp && rejected.packet == missing);
    }
    let mut encoder = Encoder {
        resume: resume.map(|at| (at, path.peers.clone())),
        codec: custom.then(Planes::default),
        ..Default::default()
    };
    let mut send = Box::pin(replay(
        &mut tx,
        &source,
        Replay::Layered(publish_at, &mut encoder),
    ));
    let subscribe = async {
        let mut rx = native::join_at(
            egress.placement,
            path.client,
            viewer,
            "video/vp9",
            Forwarding::Whole,
            reading.clone(),
        )
        .await?;
        ensure!(rx.bootstrap_peer == Some(edge));
        let (sink, selected, out) = native::installed_within(
            &mut rx,
            &subscription,
            Duration::from_secs(if regional { 6 } else { 2 }),
        )
        .await?;
        ensure!(selected == source.id && Instant::now() < resume.unwrap_or(start));
        let (_, leg) = rx
            .bindings()?
            .live_target(&subscription)
            .context("subscriber")?;
        let repair = leg.instance.repair.context("no RTX")?;
        anyhow::Ok((rx, sink, out, repair))
    };
    let (mut rx, sink, out, repair) = pulsebeam_runtime::select! {
        result = &mut send => {
            result?;
            anyhow::bail!("publisher stopped before subscription")
        },
        result = subscribe => result?,
    };
    let peers = path.peers.clone();
    let eviction = peers.last_chunk::<2>().copied();
    let wire = Rc::new(RefCell::new(
        (0..3 + peers.len())
            .map(|_| Wire::default())
            .collect::<Vec<_>>(),
    ));
    let capture = wire.clone();
    let destination = SocketAddr::new(
        path.client,
        rx.carrier(rx.active()?)?.socket.local_addr().port(),
    );
    // The outer datagram uses admission time, not the inner picture
    // timestamp. Its original N and timestamp survive every hop and RTX.
    let mut datagrams = std::collections::BTreeMap::new();
    let guard = SendWatch::start(move |from, to, bytes| {
        let Some((hop, ssrc)) = route(path.endpoints, from, to, bytes) else {
            if let Some(i) = peers.iter().position(|&hop| hop == (from, to))
                && rtp(bytes)
            {
                let mut wires = capture.borrow_mut();
                let position = pulsebeam::sim_metrics::wan_repair::original_position(bytes)
                    .expect("missing original position");
                wires[0].source_sample(position).expect("unknown original");
                let timestamp = u32::from_be_bytes(bytes[4..8].try_into().unwrap());
                assert_eq!(
                    *datagrams.entry(position).or_insert(timestamp),
                    timestamp,
                    "N={position}"
                );
                assert_ne!(bytes[1] & 0x80, 0, "N={position}");
                wires[3 + i].record(bytes);
            }
            return;
        };
        if bytes[0] & 0x20 != 0 {
            return;
        }
        let lane = if hop == 0 && ssrc == primary {
            0
        } else if hop == 1 && ssrc == out {
            1
        } else if hop == 1 && ssrc == repair {
            2
        } else {
            return;
        };
        let mut wire = capture.borrow_mut();
        wire[lane].record(bytes);
        if lane == 1 {
            match wire[1].writes.len() {
                24 => shaper::set_directed_link(
                    edge,
                    destination,
                    shaper::DirectedLink {
                        capacity: shaper::Capacity::Fixed(100_000_000),
                        max_backlog: Duration::ZERO,
                        delay: Duration::ZERO,
                        loss: shaper::Loss::Independent(1.0),
                        reorder: shaper::Reorder::NONE,
                    },
                ),
                25 => shaper::remove_directed_link(edge, destination),
                _ => (),
            }
        }
    })?;
    let mut decoder = if custom {
        Decoder::Custom(Planes::default())
    } else {
        Decoder::Vp9(super::super::whole_video::WebRtcDecoder::new("VP9")?)
    };
    let mut trace = Trace::default();
    let mut anchor = None;
    let mut ordered = Ordered::new(sink);
    let mut assembler = Pictures::new(sink);
    let receive = async {
        let mut origin = None;
        let mut first = None;
        let mut needs_entry = true;
        // Let the allocator measure the opening GOP, then exercise each
        // target across the next independent picture of the 1.2 s capture.
        for (phase, (target, until)) in [(0, 2100), (1, 3300), (0, 4300)].into_iter().enumerate() {
            let mut pending = None;
            if phase > 0 {
                let (resource, previous) =
                    native::change_target(&mut rx, &mut reading, target).await?;
                ensure!(previous == sink);
                pending = Some((resource, u64::try_from(phase)? + 1));
            }
            if phase == 2 {
                shaper::set_directed_capacity(
                    edge,
                    destination,
                    shaper::Capacity::Fixed(1_500_000),
                    Duration::from_millis(100),
                );
            }
            // Remote upgrades need an upstream demand update and another
            // complete independent entry after the viewer budget changes.
            let extra = if regional && phase > 0 { 1200 } else { 0 };
            let deadline = start + Duration::from_millis(until + extra);
            let mut decoded = 0;
            while Instant::now() < deadline {
                let wake = [ordered.deadline(), assembler.deadline()]
                    .into_iter()
                    .flatten()
                    .map(Instant::from)
                    .fold(deadline, Instant::min);
                if let Ok(event) = timeout_at(wake, native::step(&mut rx)).await {
                    let (event, applied) = event?;
                    if applied.is_some() && applied == pending {
                        pending = None;
                        ensure!(rx.bindings()?.authorizes(sink));
                    }
                    if let Some(input) = rx.bindings()?.primary(&event) {
                        let position = input.packet.position;
                        let offset = position
                            .checked_sub(*first.get_or_insert(position))
                            .context("late pre-entry packet")?;
                        trace.arrivals.push((input.packet.arrival, offset));
                        ensure!(
                            input.scope == sink
                                && matches!(
                                    ordered.push(Instant::now().into(), &input),
                                    Push::Queued
                                )
                        );
                    }
                }
                let now = Instant::now();
                if let Err(reason) = assembler.assemble(now.into(), None) {
                    ensure!(
                        (regional || phase == 2 && trace.expired.is_empty())
                            && reason == Discontinuity::Expired,
                        "unexpected {reason:?} in phase {phase}"
                    );
                    // The downshift cut a dependent picture. Nothing can be
                    // decoded until an independent descriptor restores context.
                    trace.expired.push(now);
                    needs_entry = true;
                    rx.bindings_mut()?.request_refresh(sink)?;
                }
                while let Some(item) = ordered
                    .poll(now.into())
                    .map_err(|_| anyhow::anyhow!("clock"))?
                {
                    if regional && let packet_client::Released::Gap { sequence, .. } = &item {
                        let base = first.context("gap before first packet")?;
                        trace
                            .gaps
                            .push((now, sequence.start - base..sequence.end - base));
                        ensure!(
                            assembler.assemble(now.into(), Some(item)).err()
                                == Some(Discontinuity::Gap)
                        );
                        needs_entry = true;
                        rx.bindings_mut()?.request_refresh(sink)?;
                        continue;
                    }
                    if let Some(picture) =
                        assembler.assemble(now.into(), Some(item)).map_err(|err| {
                            anyhow::anyhow!(
                                "layered discontinuity {err:?} after {} pictures, gaps {:?}",
                                trace.pictures.len(),
                                trace.gaps
                            )
                        })?
                    {
                        let timestamp = picture
                            .timestamp
                            .wrapping_sub(*origin.get_or_insert(picture.timestamp));
                        if needs_entry {
                            let base = &picture.frames[0].start;
                            ensure!(
                                base.attached_structure.is_some()
                                    && base.frame_dependencies.frame_diffs.is_empty()
                            );
                            needs_entry = false;
                        }
                        // The regional viewer receives the opening picture.
                        // The local allocator first enters at picture 24.
                        let first = if regional { 0 } else { 24 };
                        let ticks = timestamp + first * 3000;
                        let highest = decoder.decode(ticks, picture)?;
                        trace.pictures.push((now, ticks, highest));
                        if u32::from(highest) == target {
                            decoded += 1;
                        }
                        if trace.pictures.len() == 30
                            && let Some([(from, relay), (_, to)]) = eviction
                        {
                            // Each fresh publication starts in its own original position space.
                            let (count, high, _) =
                                pulsebeam::sim_metrics::wan_live_data(relay.ip(), to.ip());
                            ensure!(count > 0);
                            anchor = Some(high);
                            if let Some(offset) = repair_offset {
                                let position =
                                    high.checked_add(offset).context("probe overflow")?;
                                pulsebeam::sim_metrics::arm_wan_loss(relay.ip(), to.ip(), position);
                            } else {
                                pulsebeam::sim_metrics::arm_wan_eviction(
                                    from.ip(),
                                    relay.ip(),
                                    to.ip(),
                                    None,
                                );
                            }
                        }
                        if trace.pictures.len() == 14 {
                            rx.bindings_mut()?.request_refresh(sink)?;
                        }
                    }
                }
            }
            ensure!(
                decoded >= 6 && pending.is_none(),
                "decoded {decoded} at target {target}, pending {pending:?}, gaps {:?}, writes {:?}",
                trace.gaps,
                wire.borrow()
                    .iter()
                    .map(|h| h.writes.len())
                    .collect::<Vec<_>>()
            );
        }
        anyhow::Ok(())
    };
    // A packet due exactly at the comparison cutoff belongs to the next interval.
    pulsebeam_runtime::select! {
        biased;
        result = receive => result?,
        result = &mut send => result?,
    }
    drop(send);
    drop(guard);
    shaper::remove_directed_link(edge, destination);
    if regional {
        let loss = pulsebeam::sim_metrics::take_wan_loss().context("missing relay eviction")?;
        let dropped = loss
            .dropped
            .with_context(|| format!("missing relay loss: {loss:?} anchor={anchor:?}"))?;
        trace.dropped_offset = dropped.checked_sub(anchor.context("missing loss anchor")?);
        ensure!(loss.parent_position == Some(dropped));
        // Observation starts at subscriber installation, possibly mid-capture.
        let first = encoder.origin.context("missing source clock")?;
        trace.probe_ticks = wire.borrow()[0]
            .source_sample(dropped)
            .map(|(timestamp, _)| timestamp.wrapping_sub(first));
        if let Some(offset) = repair_offset {
            ensure!(
                trace.dropped_offset == Some(offset)
                    && loss.repaired.len() == 1
                    && loss.repaired.contains(&dropped),
                "missing exact hop-local repair: {loss:?}"
            );
        } else {
            ensure!(
                loss.repaired.is_empty()
                    && loss.eviction.as_ref().is_some_and(|e| e.evicted
                        && e.downstream_nacks > 0
                        && e.downstream_rtx == 0
                        && e.parent_nacks == 0
                        && !e.premature_parent_nack),
                "cache miss escaped the relay: {loss:?}"
            );
        }
    }
    trace.wire = wire.take();
    trace.refresh = encoder.refresh;
    let [uplink, downlink, rtx, relays @ ..] = trace.wire.as_slice() else {
        unreachable!()
    };
    for (index, relay) in relays.iter().enumerate() {
        ensure!(!relay.writes.is_empty());
        let expected = usize::from(repair_offset.is_some() && index + 1 == relays.len());
        ensure!(
            relay.writes.iter().filter(|w| w.5 != 0).count() == expected,
            "unexpected repair count at hop {index}"
        );
        ensure!(
            relay.writes.iter().all(|w| w.4),
            "incomplete DATA at hop {index}"
        );
        let (from, to) = path.peers[index];
        let accepted = pulsebeam::sim_metrics::wan_feedback(from.ip(), to.ip());
        ensure!(accepted.ccfb > 0, "missing CCFB on hop {index}");
        // Fabric PT 98 permits dependency selection but not PLI or FIR.
        ensure!(
            accepted.pictures == 0,
            "DATA picture feedback on hop {index}"
        );
    }
    ensure!(
        uplink.writes.len() > downlink.writes.len()
            && !rtx.writes.is_empty()
            && downlink.writes.get(24).is_some_and(|lost| {
                trace
                    .arrivals
                    .iter()
                    .any(|&(_, offset)| offset == u64::from(lost.2))
            })
            && trace.refresh.is_empty() == regional
            && if regional {
                // An incomplete picture consumes no client sequence numbers.
                trace.pictures.len() > 30 && trace.gaps.is_empty() && trace.expired.is_empty()
            } else {
                rtx.writes.len() == 1 && trace.expired.len() == 1
            },
        "primary {}/{}, RTX {}, feedback {}, expiry {:?}, gaps {:?}, probe {:?}, entry {:?}, client loss {:?}",
        uplink.writes.len(),
        downlink.writes.len(),
        rtx.writes.len(),
        trace.refresh.len(),
        trace.expired,
        trace.gaps,
        repair_offset,
        trace.pictures.get(29),
        downlink.writes.get(24).map(|lost| (
            lost,
            trace.arrivals.iter().any(|a| a.1 == u64::from(lost.2))
        ))
    );
    let stats = shaper::directed_stats(edge, destination);
    ensure!(stats.admitted_udp_bytes > 0 && stats.dropped_loss > 0);
    let mut publishing = DesiredState {
        revision: 2,
        connected: true,
        ..Default::default()
    };
    native::replace(&mut tx, &mut publishing).await?;
    ensure!(!tx.bindings()?.authorizes(scope));
    let rejected = tx
        .bindings_mut()?
        .sender(scope)
        .submit(Instant::now().into(), missing.clone())
        .unwrap_err();
    ensure!(rejected.reason == WriteError::InvalidState && rejected.packet == missing);
    native::leave(&mut tx).await?;
    native::leave(&mut rx).await?;
    Ok(trace)
}
