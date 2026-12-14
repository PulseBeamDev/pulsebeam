use super::*;
use packet_client::{Ordered, Samples};
use pulsebeam_agent_lite::native_lite::{OpaqueClock, OpaqueRequirements, OpaqueService};
use pulsebeam_runtime::net::shaper;
use pulsebeam_udp::simulation::SendWatch;
use std::{cell::RefCell, rc::Rc};

const COUNT: u32 = 37;
const LOST: u32 = 10;
const CADENCE: Duration = Duration::from_millis(20);

fn samples(index: u32) -> Samples {
    // The first delta encodes 03 00 (invalid Opus frame count). Offset bytes
    // 8..10 are nonzero even in the first block, not a topic record start.
    Samples(std::array::from_fn(|i| {
        let step = i16::try_from(index + 1).unwrap().wrapping_mul(2039);
        768_i16.wrapping_add(step.wrapping_mul(i16::try_from(i).unwrap()))
    }))
}

fn audio_packet(index: u32, custom: bool) -> RtpPayload {
    let bytes = if custom {
        samples(index).encode()
    } else {
        // RFC 6716 code 3, one padded 20 ms Opus silence frame.
        let mut opus = [0; 32];
        opus[..5].copy_from_slice(&[0xfb, 0x41, 27, 0xff, 0xfe]);
        opus
    };
    RtpPayload {
        timestamp: index * 960,
        marker: index == 0,
        payload: bytes.to_vec().into(),
        extensions: vec![],
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(in crate::tests) struct Wire {
    origin: Option<(u16, u32)>,
    pub(in crate::tests) writes: Vec<(Instant, usize, u16, u32, bool)>,
}

impl Wire {
    pub(in crate::tests) fn record(&mut self, bytes: &[u8]) {
        let sequence = u16::from_be_bytes(bytes[2..4].try_into().unwrap());
        let timestamp = u32::from_be_bytes(bytes[4..8].try_into().unwrap());
        let &mut (seq, ts) = self.origin.get_or_insert((sequence, timestamp));
        self.writes.push((
            Instant::now(),
            bytes.len(),
            sequence.wrapping_sub(seq),
            timestamp.wrapping_sub(ts),
            bytes[1] & 0x80 != 0,
        ));
    }
}

pub(in crate::tests) fn route(
    edge: SocketAddr,
    from: SocketAddr,
    to: SocketAddr,
    bytes: &[u8],
) -> Option<(usize, u32)> {
    if bytes.len() < 12 || bytes[0] >> 6 != 2 || (64..=95).contains(&(bytes[1] & 127)) {
        return None;
    }
    let hop = if to == edge {
        0
    } else if from.port() == edge.port() {
        1
    } else {
        return None;
    };
    let ssrc = u32::from_be_bytes(bytes[8..12].try_into().unwrap());
    Some((hop, ssrc))
}

fn observe(
    edge: SocketAddr,
    ssrcs: [[u32; 2]; 2],
    output: Rc<RefCell<[[Wire; 2]; 2]>>,
) -> Result<SendWatch> {
    Ok(SendWatch::start(move |from, to, bytes| {
        let Some((hop, ssrc)) = route(edge, from, to, bytes) else {
            return;
        };
        if let Some(lane) = ssrcs[hop].iter().position(|&id| id == ssrc) {
            output.borrow_mut()[hop][lane].record(bytes);
        }
    })?)
}

#[derive(Default)]
struct Trace {
    first: Option<(u64, u32)>,
    arrivals: Vec<(Instant, u32)>,
    release: Vec<(Instant, u32, bool)>,
    reports: Vec<(Instant, u64, u32)>,
}

impl Trace {
    fn position(&self, sequence: u64) -> Result<u32> {
        let (first, _) = self.first.context("missing first packet")?;
        Ok(sequence
            .checked_sub(first)
            .context("backwards position")?
            .try_into()?)
    }

    fn release(
        &mut self,
        now: Instant,
        output: packet_client::Released,
        custom: bool,
    ) -> Result<()> {
        match output {
            jitter::Output::Gap { sequence, reason } => {
                ensure!(
                    reason == jitter::GapReason::Deadline
                        && self.position(sequence.start)? == LOST
                        && sequence.end == sequence.start + 1
                );
                self.release.push((now, LOST, false));
            }
            jitter::Output::Packet {
                input, sequence, ..
            } => {
                let index = self.position(sequence)?;
                ensure!(index != LOST && index < COUNT);
                if custom {
                    ensure!(Samples::decode(&input.packet.payload) == Some(samples(index)));
                } else {
                    ensure!(input.packet.payload == audio_packet(index, false).payload);
                }
                self.release.push((now, index, true));
            }
        }
        Ok(())
    }

    fn clock(&self) -> Result<(Instant, Instant, u64, u32)> {
        let [(first, ntp, ts), (last, end, stamp), ..] = self.reports[..] else {
            anyhow::bail!("missing sender reports")
        };
        let elapsed = end.checked_sub(ntp).context("backwards sender clock")?;
        let ticks = (u128::from(elapsed) * 48_000) >> 32;
        let delta = stamp.wrapping_sub(ts);
        ensure!(ticks.abs_diff(48_000) <= 48 && ticks.abs_diff(u128::from(delta)) <= 1);
        Ok((first, last, elapsed, delta))
    }
}

// Index zero is always the stock application. The two lanes share a path,
// not an SSRC, sequence origin, publication, or application payload.
struct Pair {
    scopes: [MediaScope; 2],
    ssrcs: [u32; 2],
    ids: [String; 2],
}

impl Pair {
    async fn install(
        client: &mut Client,
        stock: LiteResource,
        custom: LiteResource,
    ) -> Result<Self> {
        let (left, stock_id, primary) = installed(client, &stock).await?;
        let (right, custom_id, other) = installed(client, &custom).await?;
        ensure!(stock_id != custom_id && primary != other);
        let bindings = client.bindings()?;
        let (_, opus) = bindings.live_target(&stock).context("missing Opus track")?;
        let (_, samples) = bindings
            .live_target(&custom)
            .context("missing sample track")?;
        let a = &opus.rtp.codec.parameters;
        let b = &samples.rtp.codec.parameters;
        ensure!(
            a.clock_rate == 48_000
                && b.clock_rate == a.clock_rate
                && a.feedback == b.feedback
                && opus.instance.repair.is_none()
                && samples.instance.repair.is_none()
        );
        Ok(Self {
            scopes: [left, right],
            ssrcs: [primary, other],
            ids: [stock_id, custom_id],
        })
    }

    fn lane(&self, scope: MediaScope, ssrc: u32) -> Result<usize> {
        let lane = self
            .scopes
            .iter()
            .position(|&s| s == scope)
            .context("unexpected scope")?;
        ensure!(ssrc == self.ssrcs[lane]);
        Ok(lane)
    }
}

pub(in crate::tests) async fn peer_audio(
    local: std::net::IpAddr,
    [source_edge, viewer_edge]: [crate::tests::lite_media::whole_video::Endpoint; 2],
    publisher: &str,
    viewer: &str,
) -> Result<()> {
    let mut publishing = DesiredState {
        revision: 2,
        connected: true,
        ..Default::default()
    };
    let mut reading = publishing.clone();
    let (publication, subscription) = packet_client::packet_track(
        &mut publishing,
        &mut reading,
        TrackSelector {
            room: "stage".into(),
            participant_id: "video-publisher".into(),
            track_id: "delta".into(),
        },
        OpaqueClock::Khz48,
        OpaqueRequirements {
            service: OpaqueService::LowDelay,
            ..Default::default()
        },
    );
    let mut tx = join_at(
        source_edge.placement,
        local,
        publisher,
        "video/h264",
        Forwarding::Whole,
        publishing,
    )
    .await?;
    let (source, id, _) = installed(&mut tx, &publication).await?;
    ensure!(tx.bootstrap_peer == Some(source_edge.edge));
    let send = async {
        let start = Instant::now();
        for index in 0.. {
            if let Ok(result) = timeout_at(start + CADENCE * index, drive(&mut tx)).await {
                result?;
            }
            submit(&mut tx, source, audio_packet(index, true)).await?;
        }
        Ok(())
    };
    let receive = async {
        let mut rx = join_at(
            viewer_edge.placement,
            local,
            viewer,
            "video/h264",
            Forwarding::Whole,
            reading,
        )
        .await?;
        let (sink, selected, _) =
            installed_within(&mut rx, &subscription, Duration::from_secs(6)).await?;
        ensure!(rx.bootstrap_peer == Some(viewer_edge.edge) && selected == id);
        let mut previous: Option<(u32, u64, u32)> = None;
        loop {
            let event = next(&mut rx).await?;
            let Some(primary) = rx.bindings()?.primary(&event) else {
                continue;
            };
            ensure!(primary.scope == sink);
            let packet = primary.packet;
            let block = Samples::decode(&packet.payload).context("invalid sample block")?;
            if let Some((index, position, timestamp)) = previous {
                ensure!(
                    packet.position == position + 1
                        && packet.header.timestamp == timestamp.wrapping_add(960)
                );
                ensure!(block == samples(index + 1));
                return leave(&mut rx).await;
            }
            let index = (0..500)
                .find(|&i| samples(i) == block)
                .context("unsubmitted sample block")?;
            previous = Some((index, packet.position, packet.header.timestamp));
        }
    };
    pulsebeam_runtime::select! {
        result = send => return result,
        result = timeout(Duration::from_secs(8), receive) => result.context("opaque peer audio")??,
    }
    leave(&mut tx).await
}

pub(in crate::tests) async fn audio(
    address: SocketAddr,
    publisher: &str,
    viewer: &str,
    split: bool,
    edge: SocketAddr,
) -> Result<()> {
    let placement = if split {
        "direct_match_split_owners"
    } else {
        "direct_match_same_owner"
    };
    let before = pulsebeam::sim_metrics::routing_counter(placement);
    let mut reading = DesiredState {
        revision: 2,
        connected: true,
        ..Default::default()
    };
    let mut publishing = reading.clone();
    let select = |label: &str| TrackSelector {
        room: "stage".into(),
        participant_id: "alice".into(),
        track_id: label.into(),
    };
    publishing.publications.push(super::audio("voice"));
    reading.audio.selected.push(select("voice"));
    let (opaque, selected) = packet_client::packet_track(
        &mut publishing,
        &mut reading,
        select("delta"),
        OpaqueClock::Khz48,
        OpaqueRequirements {
            service: OpaqueService::LowDelay,
            ..Default::default()
        },
    );
    let mut tx = join(address, publisher, publishing.clone()).await?;
    let stock = LiteResource::MediaPublication(MediaSlot::LocalAudio("voice".into()));
    let sources = Pair::install(&mut tx, stock, opaque).await?;
    let mut rx = join(address, viewer, reading.clone()).await?;
    let audio = LiteResource::AudioSubscription(sources.ids[0].clone());
    let sinks = Pair::install(&mut rx, audio, selected).await?;
    ensure!(sources.ids == sinks.ids);
    let budget = tx
        .bindings_mut()?
        .sender(sources.scopes[0])
        .payload_budget(&[])
        .context("Opus budget")?;
    ensure!(
        tx.bindings_mut()?
            .sender(sources.scopes[1])
            .payload_budget(&[])
            == Some(budget)
    );
    compare_audio(&mut tx, &mut rx, edge, &sources, &sinks).await?;
    ensure!(pulsebeam::sim_metrics::routing_counter(placement) >= before + 2);
    if !split {
        let mut packet = audio_packet(COUNT, false);
        packet.payload = vec![0xf8; budget + 1].into();
        let rejected = tx
            .bindings_mut()?
            .sender(sources.scopes[0])
            .submit(Instant::now().into(), packet.clone())
            .unwrap_err();
        ensure!(rejected.packet == packet);
        packet.payload = vec![0xf8; budget].into();
        tx.bindings_mut()?
            .sender(sources.scopes[0])
            .submit(Instant::now().into(), packet.clone())?;
        let receive = async {
            loop {
                let event = next(&mut rx).await?;
                if let Some(primary) = rx.bindings()?.primary(&event) {
                    ensure!(
                        primary.scope == sinks.scopes[0]
                            && primary.packet.payload == packet.payload
                    );
                    return anyhow::Ok(());
                }
            }
        };
        pulsebeam_runtime::select! {
            result = drive(&mut tx) => return result,
            result = timeout(Duration::from_secs(1), receive) => result??,
        }
        raw_tracks(&mut tx, &mut publishing, &mut rx, &mut reading).await?;
    }
    tx.leave(&Placement).await?;
    rx.leave(&Placement).await
}

async fn compare_audio(
    tx: &mut Client,
    rx: &mut Client,
    edge: SocketAddr,
    sources: &Pair,
    sinks: &Pair,
) -> Result<()> {
    let wire = Rc::new(RefCell::new(Default::default()));
    let watch = observe(edge, [sources.ssrcs, sinks.ssrcs], wire.clone())?;
    let destination = SocketAddr::new(
        edge.ip(),
        rx.carrier(rx.active()?)?.socket.local_addr().port(),
    );
    let start = Instant::now();
    let mut rate = false;
    let mut rr = [Vec::new(), Vec::new()];
    let send = async {
        let mut index = 0;
        loop {
            let event = if index < COUNT {
                timeout_at(start + CADENCE * index, next(tx))
                    .await
                    .ok()
                    .transpose()?
            } else {
                Some(next(tx).await?)
            };
            if let Some(event) = event {
                let feedback = tx.bindings()?.feedback(&event);
                if let Some(Feedback::Budget(estimate)) = &feedback {
                    rate |= estimate.as_bps() > 0;
                }
                if let Some(Feedback::Receiver(scope, report)) = feedback {
                    let lane = sources.lane(scope, report.ssrc)?;
                    rr[lane].push((Instant::now(), report.extended_highest_sequence));
                }
                continue;
            }
            if index == LOST {
                shaper::set_directed_link(
                    edge,
                    destination,
                    shaper::DirectedLink {
                        capacity: shaper::Capacity::Fixed(100_000_000),
                        max_backlog: CADENCE,
                        delay: Duration::ZERO,
                        loss: shaper::Loss::Independent(1.0),
                        reorder: shaper::Reorder::NONE,
                    },
                );
            } else if index == LOST + 1 {
                shaper::remove_directed_link(edge, destination);
            }
            for (scope, custom) in sources.scopes.into_iter().zip([false, true]) {
                tx.bindings_mut()?
                    .sender(scope)
                    .submit(Instant::now().into(), audio_packet(index, custom))?;
            }
            index += 1;
        }
    };
    let mut slow = jitter::Buffer::new(
        sinks.scopes[0],
        jitter::Limits::for_rtp(Duration::from_millis(8), 8, 4, 8192).context("reader limits")?,
    );
    let mut refused = 0;
    let mut traces = [Trace::default(), Trace::default()];
    let receive = async {
        let mut ordered = sinks.scopes.map(Ordered::new);
        while traces.iter().any(|t| t.reports.len() < 2) {
            let event = if let Some(due) = ordered.iter().filter_map(Ordered::deadline).min() {
                timeout_at(due.into(), next(rx)).await.ok().transpose()?
            } else {
                Some(next(rx).await?)
            };
            let now = Instant::now();
            let bindings = rx.bindings()?;
            if let Some(primary) = event.as_ref().and_then(|e| bindings.primary(e)) {
                let packet = primary.packet;
                let lane = sinks.lane(primary.scope, packet.header.ssrc)?;
                let trace = &mut traces[lane];
                let (_, ts) = *trace
                    .first
                    .get_or_insert((packet.position, packet.header.timestamp));
                let index = trace.position(packet.position)?;
                ensure!(
                    packet.header.timestamp == ts.wrapping_add(index * 960)
                        && packet.header.marker == (index == 0)
                );
                trace.arrivals.push((packet.arrival.into(), index));
                ensure!(matches!(
                    ordered[lane].push(now.into(), &primary),
                    jitter::Push::Queued
                ));
                if lane == 0 && index != 1 {
                    match slow.push(now.into(), primary.jitter_input()) {
                        jitter::Push::Rejected {
                            reason: jitter::Rejected::Capacity,
                            ..
                        } => refused += 1,
                        jitter::Push::Queued => (),
                        other => anyhow::bail!("recording admission: {other:?}"),
                    }
                }
            } else if let Some(Feedback::Sender(scope, report)) =
                event.as_ref().and_then(|e| bindings.feedback(e))
            {
                let lane = sinks.lane(scope, report.ssrc)?;
                ensure!(traces[lane].first.is_some());
                traces[lane].reports.push((
                    now,
                    (u64::from(report.ntp_seconds) << 32) | u64::from(report.ntp_fraction),
                    report.rtp_timestamp,
                ));
            }
            for (lane, reader) in ordered.iter_mut().enumerate() {
                while let Some(output) = reader
                    .poll(now.into())
                    .map_err(|_| anyhow::anyhow!("reader clock"))?
                {
                    traces[lane].release(now, output, lane == 1)?;
                }
            }
        }
        anyhow::Ok(())
    };
    let outcome = pulsebeam_runtime::select! {
        result = send => return result,
        result = timeout(Duration::from_secs(3), receive) => result,
    };
    drop(watch);
    outcome.with_context(|| {
        format!(
            "paired audio: writes {:?}, observations {:?}, RR {rr:?}, loss {}",
            wire.borrow()
                .each_ref()
                .map(|hop| hop.each_ref().map(|lane| lane.writes.len())),
            traces
                .each_ref()
                .map(|t| (t.arrivals.len(), t.release.len(), &t.reports)),
            shaper::directed_stats(edge, destination).dropped_loss
        )
    })??;
    ensure!(rate, "missing CCFB rate estimate");
    ensure!(shaper::directed_stats(edge, destination).dropped_loss >= 2);
    for (hop, [stock, custom]) in wire.take().into_iter().enumerate() {
        if hop == 0 {
            for (reports, sent) in rr.iter_mut().zip([&stock, &custom]) {
                let first = sent.origin.context("no submission")?.0;
                for (_, seq) in reports {
                    *seq = seq.wrapping_sub(u32::from(first));
                }
            }
            assert_eq!(rr[0], rr[1]);
            ensure!(
                rr[0].last().is_some_and(|&(_, seq)| seq == COUNT - 1),
                "missing receiver progress: {rr:?}"
            );
        }
        assert_eq!(stock.writes, custom.writes);
        ensure!(stock.writes.len() == COUNT as usize);
    }
    let [stock, custom] = traces;
    assert_eq!(stock.arrivals, custom.arrivals);
    assert_eq!(stock.release, custom.release);
    assert_eq!(stock.clock()?, custom.clock()?);
    ensure!(
        stock
            .release
            .iter()
            .map(|&(_, index, _)| index)
            .eq(0..COUNT)
    );
    ensure!(refused == 31);
    for index in 0..5 {
        let output = slow
            .poll(Instant::now().into())
            .map_err(|_| anyhow::anyhow!("recording clock"))?;
        if index == 1 {
            ensure!(
                matches!(output, Some(jitter::Output::Gap { sequence, reason: jitter::GapReason::Deadline }) if sequence.end == sequence.start + 1)
            );
        } else {
            ensure!(
                matches!(output, Some(jitter::Output::Packet { input, .. }) if input.packet.payload == audio_packet(index, false).payload)
            );
        }
    }
    Ok(())
}
