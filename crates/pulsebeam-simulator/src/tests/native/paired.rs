use super::*;
use crate::tests::native_media::whole_video::Endpoint;
use packet_client::{Ordered, Samples};
use pulsebeam_agent_native::native::{OpaqueClock, OpaqueRequirements, OpaqueService};
use pulsebeam_runtime::net::shaper;
use pulsebeam_udp::simulation::SendWatch;
use std::{cell::RefCell, net::IpAddr, rc::Rc};

const COUNT: u32 = 37;
const LOST: u32 = 10;
const CADENCE: Duration = Duration::from_millis(20);

fn block_ticks(rate: u32) -> u32 {
    rate / 50
}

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
    origin: Option<u32>,
    streams: Vec<(u32, u16)>,
    pub(in crate::tests) writes: Vec<(Instant, usize, u16, u32, bool, usize)>,
}

impl Wire {
    // A short capture of a single source primary, not a relay's projected sequence.
    pub(in crate::tests) fn source_sample(&self, position: u64) -> Option<(u32, bool)> {
        let [(_, first)] = self.streams.as_slice() else {
            return None;
        };
        let [lo, hi, ..] = position.to_le_bytes();
        let offset = u16::from_le_bytes([lo, hi]).wrapping_sub(*first);
        let &(_, _, sequence, ticks, marker, _) = self.writes.get(usize::from(offset))?;
        (sequence == offset && self.writes.len() <= 65_536)
            .then_some((self.origin?.wrapping_add(ticks), marker))
    }

    pub(in crate::tests) fn record(&mut self, bytes: &[u8]) {
        let sequence = u16::from_be_bytes(bytes[2..4].try_into().unwrap());
        let timestamp = u32::from_be_bytes(bytes[4..8].try_into().unwrap());
        // RTX shares the media clock, but starts its own random sequence.
        let ssrc = u32::from_be_bytes(bytes[8..12].try_into().unwrap());
        let stream = self
            .streams
            .iter()
            .position(|&(id, _)| id == ssrc)
            .unwrap_or_else(|| {
                self.streams.push((ssrc, sequence));
                self.streams.len() - 1
            });
        let seq = self.streams[stream].1;
        let ts = *self.origin.get_or_insert(timestamp);
        self.writes.push((
            Instant::now(),
            bytes.len(),
            sequence.wrapping_sub(seq),
            timestamp.wrapping_sub(ts),
            bytes[1] & 0x80 != 0,
            stream,
        ));
    }
}

pub(in crate::tests) fn rtp(bytes: &[u8]) -> bool {
    bytes.len() >= 12 && bytes[0] >> 6 == 2 && !(64..=95).contains(&(bytes[1] & 127))
}

pub(in crate::tests) fn route(
    [source, viewer]: [Endpoint; 2],
    from: SocketAddr,
    to: SocketAddr,
    bytes: &[u8],
) -> Option<(usize, u32)> {
    if !rtp(bytes) {
        return None;
    }
    let hop = if to == source.edge {
        0
    } else if from.port() == viewer.edge.port()
        && (from.ip().is_unspecified() || from.ip() == viewer.edge.ip())
    {
        1
    } else {
        return None;
    };
    let ssrc = u32::from_be_bytes(bytes[8..12].try_into().unwrap());
    Some((hop, ssrc))
}

type Hop = (SocketAddr, SocketAddr);

pub(in crate::tests) struct Path {
    pub client: IpAddr,
    pub endpoints: [Endpoint; 2],
    pub peers: Vec<Hop>,
}

#[derive(Default)]
struct Observation {
    endpoints: [[Wire; 2]; 2],
    peers: Vec<[Wire; 2]>,
}

impl Path {
    pub(in crate::tests) fn local(address: SocketAddr, edge: SocketAddr) -> Self {
        Self {
            client: address.ip(),
            endpoints: [Endpoint {
                placement: address,
                edge,
            }; 2],
            peers: vec![],
        }
    }

    pub(in crate::tests) fn regional(
        client: IpAddr,
        endpoints: [Endpoint; 2],
        nodes: [IpAddr; 4],
    ) -> Self {
        let peers = nodes
            .windows(2)
            .enumerate()
            .map(|(i, pair)| {
                let port = 7443 + u16::try_from(i).unwrap();
                ((pair[0], port).into(), (pair[1], port).into())
            })
            .collect();
        Self {
            client,
            endpoints,
            peers,
        }
    }

    fn observe(
        &self,
        destination: SocketAddr,
        ssrcs: [[u32; 2]; 2],
        output: Rc<RefCell<Observation>>,
    ) -> Result<SendWatch> {
        use pulsebeam_core::fabric::Profile;
        let endpoints = self.endpoints;
        let viewer = endpoints[1].edge;
        let peers = self.peers.clone();
        Ok(SendWatch::start(move |from, to, bytes| {
            let mut observed = output.borrow_mut();
            let Some((hop, ssrc)) = route(endpoints, from, to, bytes) else {
                if let Some(hop) = peers.iter().position(|&path| path == (from, to))
                    && rtp(bytes)
                {
                    let profile = Profile::from_pt(bytes[1] & 127).expect("unexpected hop PT");
                    assert!(matches!(profile, Profile::Opus | Profile::Opaque));
                    observed.peers[hop][usize::from(profile == Profile::Opaque)].record(bytes);
                }
                return;
            };
            let Some(lane) = ssrcs[hop].iter().position(|&id| id == ssrc) else {
                return;
            };
            let pair = &mut observed.endpoints[hop];
            pair[lane].record(bytes);
            // Arm loss after both preceding writes, not at a guessed transit delay.
            if hop == 1 && pair[0].writes.len() == pair[1].writes.len() {
                let submitted = u32::try_from(pair[0].writes.len()).unwrap();
                if submitted == LOST {
                    shaper::set_directed_link(
                        viewer,
                        destination,
                        shaper::DirectedLink {
                            capacity: shaper::Capacity::Fixed(100_000_000),
                            max_backlog: CADENCE,
                            delay: Duration::ZERO,
                            loss: shaper::Loss::Independent(1.0),
                            reorder: shaper::Reorder::NONE,
                        },
                    );
                } else if submitted == LOST + 1 {
                    shaper::remove_directed_link(viewer, destination);
                }
            }
        })?)
    }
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

    fn clock(&self, rate: u32) -> Result<(Instant, Instant, u64)> {
        let [(first, ntp, ts), (last, end, stamp), ..] = self.reports[..] else {
            anyhow::bail!("missing sender reports")
        };
        let elapsed = end.checked_sub(ntp).context("backwards sender clock")?;
        let rate = u128::from(rate);
        let ticks = (u128::from(elapsed) * rate) >> 32;
        let delta = stamp.wrapping_sub(ts);
        ensure!(ticks.abs_diff(rate) <= rate / 1000 && ticks.abs_diff(u128::from(delta)) <= 1);
        Ok((first, last, elapsed))
    }
}

// Index zero is always the stock application. The two lanes share a path,
// not an SSRC, sequence origin, publication, or application payload.
struct Pair {
    scopes: [MediaScope; 2],
    ssrcs: [u32; 2],
    ids: [String; 2],
    rates: [u32; 2],
}

impl Pair {
    async fn install(
        client: &mut Client,
        stock: NativeResource,
        custom: NativeResource,
        custom_rate: u32,
        budget: Duration,
    ) -> Result<Self> {
        let (left, stock_id, primary) = installed_within(client, &stock, budget).await?;
        let (right, custom_id, other) = installed_within(client, &custom, budget).await?;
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
                && b.clock_rate == custom_rate
                && a.feedback == b.feedback
                && opus.instance.repair.is_none()
                && samples.instance.repair.is_none()
        );
        Ok(Self {
            scopes: [left, right],
            ssrcs: [primary, other],
            ids: [stock_id, custom_id],
            rates: [a.clock_rate, b.clock_rate],
        })
    }

    fn submit(&self, tx: &mut Client, index: u32, offset: u32) -> Result<()> {
        for (lane, scope) in self.scopes.into_iter().enumerate() {
            let mut packet = audio_packet(index, lane == 1);
            packet.timestamp = (index + offset) * block_ticks(self.rates[lane]);
            tx.bindings_mut()?
                .sender(scope)
                .submit(Instant::now().into(), packet)?;
        }
        Ok(())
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

pub(in crate::tests) async fn peer_audio(path: Path, publisher: &str, viewer: &str) -> Result<()> {
    exchange(path, publisher, viewer, false).await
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
    let path = Path::local(address, edge);
    let before = pulsebeam::sim_metrics::routing_counter(placement);
    exchange(path, publisher, viewer, !split).await?;
    ensure!(pulsebeam::sim_metrics::routing_counter(placement) >= before + 2);
    Ok(())
}

async fn exchange(path: Path, publisher: &str, viewer: &str, check_raw: bool) -> Result<()> {
    let [source, sink] = path.endpoints;
    let mut reading = DesiredState {
        revision: 2,
        connected: true,
        ..Default::default()
    };
    let mut publishing = reading.clone();
    let select = |label: &str| TrackSelector {
        room: "stage".into(),
        participant_id: if path.peers.is_empty() {
            "alice"
        } else {
            "video-publisher"
        }
        .into(),
        track_id: label.into(),
    };
    publishing.publications.push(super::audio("voice"));
    reading.audio.selected.push(select("voice"));
    // PT 98 has a fixed 90 kHz Fabric clock. The local pair also exercises
    // the 48 kHz endpoint-only format without exporting it to the WAN.
    let regional = !path.peers.is_empty();
    let clock = if regional {
        OpaqueClock::Khz90
    } else {
        OpaqueClock::Khz48
    };
    let custom_rate = u32::from(clock);
    let (opaque, selected) = packet_client::packet_track(
        &mut publishing,
        &mut reading,
        select("delta"),
        clock,
        OpaqueRequirements {
            service: OpaqueService::LowDelay,
            ..Default::default()
        },
    );
    // Match Opus feedback so the induced loss tests both playout deadlines,
    // rather than comparing one unrepaired stream to a repaired stream.
    let mut offer = Client::offer(pulsebeam_proto::state::CodecFormat::stock_h264());
    for capability in offer.opaque.iter_mut().filter(|c| c.clock_rate == clock) {
        capability.rtx_supported = false;
        capability.feedback.retain(|item| item == "ack ccfb");
    }
    let mut tx = join_with_offer(
        source.placement,
        path.client,
        publisher,
        offer.clone(),
        Forwarding::Whole,
        publishing.clone(),
    )
    .await?;
    ensure!(tx.bootstrap_peer == Some(source.edge));
    let stock = NativeResource::MediaPublication(MediaSlot::LocalAudio("voice".into()));
    let sources =
        Pair::install(&mut tx, stock, opaque, custom_rate, Duration::from_secs(2)).await?;
    let mut offset = 0;
    // A live source anchors the regional windows before there is viewer demand.
    let mut rate = false;
    let warm = async {
        if !regional {
            return std::future::pending().await;
        }
        let start = Instant::now();
        loop {
            while let Ok(event) = timeout_at(start + CADENCE * offset, next(&mut tx)).await {
                if let Some(Feedback::Budget(estimate)) = tx.bindings()?.feedback(&event?) {
                    rate |= estimate.as_bps() > 0;
                }
            }
            sources.submit(&mut tx, offset, 0)?;
            offset += 1;
        }
    };
    let receive = async {
        let mut rx = join_with_offer(
            sink.placement,
            path.client,
            viewer,
            offer,
            Forwarding::Whole,
            reading.clone(),
        )
        .await?;
        ensure!(rx.bootstrap_peer == Some(sink.edge));
        let audio = NativeResource::AudioSubscription(sources.ids[0].clone());
        let budget = Duration::from_secs(if regional { 6 } else { 2 });
        let sinks = Pair::install(&mut rx, audio, selected, custom_rate, budget).await?;
        if regional {
            let mut seen = [false; 2];
            while seen.contains(&false) {
                let event = next(&mut rx).await?;
                if let Some(primary) = rx.bindings()?.primary(&event) {
                    seen[sinks.lane(primary.scope, primary.packet.header.ssrc)?] = true;
                }
            }
        }
        anyhow::Ok((rx, sinks))
    };
    let (mut rx, sinks) = pulsebeam_runtime::select! {
        result = warm => return result,
        result = timeout(Duration::from_secs(10), receive) => result.context("paired receiver startup")??,
    };
    if regional {
        // Drain the five 5 ms flights before observing the paired loss trace.
        pulsebeam_runtime::select! {
            result = drive(&mut tx) => return result,
            result = drive(&mut rx) => return result,
            _ = pulsebeam_runtime::time::sleep(CADENCE * 2) => {}
        }
    }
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
    compare_audio(&mut tx, &mut rx, &path, &sources, &sinks, rate, offset).await?;
    if check_raw {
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
    path: &Path,
    sources: &Pair,
    sinks: &Pair,
    mut rate: bool,
    offset: u32,
) -> Result<()> {
    let edge = path.endpoints[1].edge;
    let destination = SocketAddr::new(
        path.client,
        rx.carrier(rx.active()?)?.socket.local_addr().port(),
    );
    let wire = Rc::new(RefCell::new(Observation {
        peers: path.peers.iter().map(|_| Default::default()).collect(),
        ..Default::default()
    }));
    for &(from, to) in &path.peers {
        // With propagation delay both datagrams share a delivery tick
        // without bypassing serialization or queueing.
        shaper::set_directed_link(
            from,
            to,
            shaper::DirectedLink {
                capacity: shaper::Capacity::Fixed(2_000_000),
                max_backlog: CADENCE,
                delay: Duration::from_micros(100),
                loss: shaper::Loss::Independent(0.0),
                reorder: shaper::Reorder::NONE,
            },
        );
    }
    let watch = path.observe(destination, [sources.ssrcs, sinks.ssrcs], wire.clone())?;
    let admitted = || pulsebeam::sim_metrics::routing_counter("fabric_network_opus_receive");
    let before = admitted();
    let prior = path
        .peers
        .iter()
        .map(|(from, to)| pulsebeam::sim_metrics::wan_live_data(from.ip(), to.ip()).0)
        .collect::<Vec<_>>();
    let start = Instant::now();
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
            sources.submit(tx, index, offset)?;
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
                    packet.header.timestamp
                        == ts.wrapping_add(index * block_ticks(sinks.rates[lane]))
                        && packet.header.marker == (index == 0 || sinks.rates[lane] == 90_000),
                    "lane {lane} block {index}: delta {} marker {}",
                    packet.header.timestamp.wrapping_sub(ts),
                    packet.header.marker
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
                .endpoints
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
    let observations = wire.take();
    for (hop, &(from, to)) in path.peers.iter().enumerate() {
        let stats = shaper::directed_stats(from, to);
        ensure!(
            stats.dropped_overflow == 0 && stats.admitted_udp_bytes >= u64::from(COUNT) * 2 * 60,
            "hop {hop}: {stats:?}"
        );
        ensure!(
            pulsebeam::sim_metrics::wan_feedback(from.ip(), to.ip()).ccfb > 0,
            "no protected feedback on {from}->{to}"
        );
        ensure!(
            pulsebeam::sim_metrics::wan_live_data(from.ip(), to.ip()).0 - prior[hop]
                == u64::from(COUNT),
            "wrong DATA admission count on hop {hop}"
        );
        shaper::remove_directed_link(from, to);
    }
    ensure!(
        admitted() - before == u64::from(COUNT) * path.peers.len() as u64,
        "wrong Opus admission count: {}",
        admitted() - before
    );
    for (hop, [stock, custom]) in observations
        .endpoints
        .into_iter()
        .chain(observations.peers)
        .enumerate()
    {
        if hop == 0 {
            for (reports, sent) in rr.iter_mut().zip([&stock, &custom]) {
                let first = sent.streams.first().context("no submission")?.1;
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
        assert_eq!(stock.writes.len(), COUNT as usize, "hop {hop}");
        assert_eq!(custom.writes.len(), COUNT as usize, "hop {hop}");
        for (index, (a, b)) in stock.writes.into_iter().zip(custom.writes).enumerate() {
            let [stock, custom] =
                [a, b].map(|(at, bytes, seq, _, _, stream)| (at, bytes, seq, stream));
            // The WAN datagram contains a complete client RTP message.
            let inner_header = if hop < path.endpoints.len() { 0 } else { 12 };
            assert_eq!(
                (stock.0, stock.1 + inner_header, stock.2, stock.3),
                custom,
                "hop {hop}"
            );
            for ((_, _, seq, ticks, marker, _), rate) in [a, b].into_iter().zip(sources.rates) {
                assert_eq!(usize::from(seq), index, "hop {hop}");
                assert_eq!(ticks, u32::from(seq) * block_ticks(rate), "hop {hop}");
                assert_eq!(
                    marker,
                    seq == 0 || (hop != 0 && rate == 90_000),
                    "hop {hop}"
                );
            }
        }
    }
    let [stock, custom] = traces;
    assert_eq!(stock.arrivals, custom.arrivals);
    assert_eq!(stock.release, custom.release);
    assert_eq!(stock.clock(sinks.rates[0])?, custom.clock(sinks.rates[1])?);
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
