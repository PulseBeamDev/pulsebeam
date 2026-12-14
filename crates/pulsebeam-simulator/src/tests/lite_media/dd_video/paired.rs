use super::*;
use crate::tests::lite::paired::{Wire, route};
use packet_client::{Ordered, Pictures, Planes};
use pulsebeam_agent_core::TrackSelector;
use pulsebeam_agent_lite::{
    assembly::{Discontinuity, Picture},
    bindings::WriteError,
    jitter::Push,
    native_lite::{OpaqueClock, OpaqueForwarding, OpaqueRequirements},
};
use pulsebeam_runtime::{net::shaper, time::timeout_at};
use pulsebeam_udp::simulation::SendWatch;
use std::{cell::RefCell, rc::Rc};

#[test]
fn layered_opaque_matches_vp9() {
    let host = pulsebeam_runtime::testing::test_host_ip("192.168.250.103");
    let run = |custom| {
        let (result, mut trace) = tokio::sync::oneshot::channel();
        super::super::replay_scenario(host, super::super::Scenario::PairedVideo(custom, result));
        trace.try_recv().unwrap()
    };
    let custom = run(true);
    let stock = run(false);
    for (a, b) in stock.wire.iter().zip(&custom.wire) {
        for (i, (left, right)) in a.writes.iter().zip(&b.writes).enumerate() {
            assert_eq!(left, right, "protected write {i}");
        }
        assert_eq!(a.writes.len(), b.writes.len());
    }
    assert_eq!(stock.arrivals, custom.arrivals);
    assert_eq!(stock.pictures, custom.pictures);
    assert_eq!(stock.expired, custom.expired);
    assert_eq!(stock.refresh, custom.refresh);
}

#[derive(Default)]
pub(in crate::tests::lite_media) struct Trace {
    wire: [Wire; 3],
    arrivals: Vec<(std::time::Instant, u64)>,
    pictures: Vec<(Instant, u32, u8)>,
    expired: Option<Instant>,
    refresh: Vec<Instant>,
}

// Generate each source plane independently from its picture coordinates.
fn pixels(timestamp: u32, layer: u8, offset: usize, len: usize) -> impl Iterator<Item = u8> {
    (offset..offset + len).map(move |column| {
        let [x, y, ..] = column.to_le_bytes();
        let [a, ..] = (timestamp / 3000 % CAPTURE_PICTURES).to_le_bytes();
        let b = layer.wrapping_add(77);
        x.wrapping_mul(73).wrapping_add(y) ^ a.wrapping_mul(19) ^ b
    })
}

#[derive(Default)]
pub(in crate::tests) struct Encoder {
    dd: pulsebeam_agent_lite::media::descriptor::Reader,
    codec: Option<Planes>,
    origin: Option<u32>,
    offset: usize,
    refresh: Vec<Instant>,
}

impl Encoder {
    pub(super) fn packet(
        &mut self,
        timestamp: u32,
        dd: &[u8],
        payload: &mut [u8],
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
            let colors = pixels(ticks, frame.spatial_id(), self.offset, payload.len());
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
    Vp9(super::super::whole_video::NativeDecoder),
    Custom(Planes),
}

impl Decoder {
    fn decode(&mut self, ticks: u32, picture: Picture<packet_client::Fragment>) -> Result<u8> {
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

pub(in crate::tests::lite_media) async fn exchange(
    address: SocketAddr,
    edge: SocketAddr,
    publisher: &str,
    viewer: &str,
    custom: bool,
) -> Result<Trace> {
    // Installation starts the refresh debounce, so match discovery as well as media.
    let start = Instant::now() + Duration::from_millis(650);
    let mut reading = DesiredState {
        revision: 2,
        connected: true,
        ..Default::default()
    };
    let mut publishing = reading.clone();
    let selector = TrackSelector {
        room: "stage".into(),
        participant_id: "alice".into(),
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
            LiteResource::MediaPublication(MediaSlot::LocalVideo(TRACK.into())),
            LiteResource::VideoSubscription(0),
        )
    };
    let mut tx = lite::join_at(
        address,
        edge.ip(),
        publisher,
        "video/vp9",
        Forwarding::DescriptorRequired,
        publishing.clone(),
    )
    .await?;
    let (scope, id, primary) = lite::installed(&mut tx, &publication).await?;
    let mut rx = lite::join_at(
        address,
        edge.ip(),
        viewer,
        "video/vp9",
        Forwarding::Whole,
        reading.clone(),
    )
    .await?;
    let (sink, selected, out) = lite::installed(&mut rx, &subscription).await?;
    ensure!(selected == id && Instant::now() < start);
    let (_, leg) = rx
        .bindings()?
        .live_target(&subscription)
        .context("subscriber")?;
    let repair = leg.instance.repair.context("no RTX")?;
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
    let wire = Rc::new(RefCell::new([
        Wire::default(),
        Wire::default(),
        Wire::default(),
    ]));
    let capture = wire.clone();
    let destination = SocketAddr::new(
        edge.ip(),
        rx.carrier(rx.active()?)?.socket.local_addr().port(),
    );
    let guard = SendWatch::start(move |from, to, bytes| {
        let Some((hop, ssrc)) = route(edge, from, to, bytes) else {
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
    let mut encoder = Encoder {
        codec: custom.then(Planes::default),
        ..Default::default()
    };
    let mut decoder = if custom {
        Decoder::Custom(Planes::default())
    } else {
        Decoder::Vp9(super::super::whole_video::NativeDecoder::new("VP9")?)
    };
    let mut trace = Trace::default();
    let source = Source { id, scope };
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
                    lite::change_target(&mut rx, &mut reading, target).await?;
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
            let deadline = start + Duration::from_millis(until);
            let mut decoded = 0;
            while Instant::now() < deadline {
                let wake = [ordered.deadline(), assembler.deadline()]
                    .into_iter()
                    .flatten()
                    .map(Instant::from)
                    .fold(deadline, Instant::min);
                if let Ok(event) = timeout_at(wake, lite::step(&mut rx)).await {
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
                        phase == 2 && reason == Discontinuity::Expired && trace.expired.is_none(),
                        "unexpected {reason:?}"
                    );
                    // The downshift cut a dependent picture. Nothing can be
                    // decoded until an independent descriptor restores context.
                    trace.expired = Some(now);
                    needs_entry = true;
                    rx.bindings_mut()?.request_refresh(sink)?;
                }
                while let Some(item) = ordered
                    .poll(now.into())
                    .map_err(|_| anyhow::anyhow!("clock"))?
                {
                    if let Some(picture) =
                        assembler.assemble(now.into(), Some(item)).map_err(|err| {
                            anyhow::anyhow!(
                                "layered discontinuity {err:?} after {} pictures",
                                trace.pictures.len()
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
                        // The first admitted key picture is picture 24 of this
                        // capture. Egress rebases the RTP timestamp, not pixels.
                        let highest = decoder.decode(timestamp + 24 * 3000, picture)?;
                        trace.pictures.push((now, timestamp, highest));
                        if u32::from(highest) == target {
                            decoded += 1;
                        }
                        if trace.pictures.len() == 14 {
                            rx.bindings_mut()?.request_refresh(sink)?;
                        }
                    }
                }
            }
            ensure!(
                decoded >= 6 && pending.is_none(),
                "decoded {decoded} at target {target}, pending {pending:?}"
            );
        }
        anyhow::Ok(())
    };
    pulsebeam_runtime::select! {
        result = replay(&mut tx,&source,Replay::Layered(start,&mut encoder))=>result?,
        result = receive=>result?,
    }
    drop(guard);
    shaper::remove_directed_link(edge, destination);
    trace.wire = wire.take();
    trace.refresh = encoder.refresh;
    let [uplink, downlink, rtx] = &trace.wire;
    ensure!(
        uplink.writes.len() > downlink.writes.len()
            && rtx.writes.len() == 1
            && trace.arrivals.iter().any(|&(_, offset)| offset == 23)
            && !trace.refresh.is_empty()
            && trace.expired.is_some()
    );
    let stats = shaper::directed_stats(edge, destination);
    ensure!(stats.admitted_udp_bytes > 0 && stats.dropped_loss > 0);
    publishing.publications.clear();
    publishing.opaque_publications.clear();
    lite::replace(&mut tx, &mut publishing).await?;
    ensure!(!tx.bindings()?.authorizes(scope));
    let rejected = tx
        .bindings_mut()?
        .sender(scope)
        .submit(Instant::now().into(), missing.clone())
        .unwrap_err();
    ensure!(rejected.reason == WriteError::InvalidState && rejected.packet == missing);
    lite::leave(&mut tx).await?;
    lite::leave(&mut rx).await?;
    Ok(trace)
}
