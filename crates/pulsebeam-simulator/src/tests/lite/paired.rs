use super::*;
use crate::tests::lite_media::whole_video::Endpoint;
use packet_client::{Ordered, Samples};
use pulsebeam_agent_lite::native_lite::{OpaqueClock, OpaqueRequirements, OpaqueService};
use pulsebeam_runtime::net::shaper;
use pulsebeam_udp::simulation::SendWatch;
use std::{cell::RefCell, net::IpAddr, rc::Rc};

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
    origin: Option<u32>,
    streams: Vec<(u32, u16)>,
    pub(in crate::tests) writes: Vec<(Instant, usize, u16, u32, bool, usize)>,
}

impl Wire {
    // A short capture of a single source primary, not a relay's projected sequence.
    pub(in crate::tests) fn source_ticks(&self, position: u64) -> Option<u32> {
        let [(_, first)] = self.streams.as_slice() else {
            return None;
        };
        let [lo, hi, ..] = position.to_le_bytes();
        let offset = u16::from_le_bytes([lo, hi]).wrapping_sub(*first);
        let mut matches = self.writes.iter().filter(|write| write.2 == offset);
        let ticks = matches.next()?.3;
        matches.next().is_none().then_some(ticks)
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
    ccfb: Vec<usize>,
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
            if let Some(hop) = peers.iter().position(|&path| path == (to, from))
                && matches!(bytes, [first, 205, ..] if first & 31 == 11)
            {
                observed.ccfb[hop] += 1;
            }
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

    fn submit(&self, tx: &mut Client, index: u32, offset: u32) -> Result<()> {
        for (scope, custom) in self.scopes.into_iter().zip([false, true]) {
            let mut packet = audio_packet(index, custom);
            packet.timestamp += offset * 960;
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
    let mut tx = join_at(
        source.placement,
        path.client,
        publisher,
        "video/h264",
        Forwarding::Whole,
        publishing.clone(),
    )
    .await?;
    ensure!(tx.bootstrap_peer == Some(source.edge));
    let stock = LiteResource::MediaPublication(MediaSlot::LocalAudio("voice".into()));
    let sources = Pair::install(&mut tx, stock, opaque, Duration::from_secs(2)).await?;
    let regional = !path.peers.is_empty();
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
        let mut rx = join_at(
            sink.placement,
            path.client,
            viewer,
            "video/h264",
            Forwarding::Whole,
            reading.clone(),
        )
        .await?;
        ensure!(rx.bootstrap_peer == Some(sink.edge));
        let audio = LiteResource::AudioSubscription(sources.ids[0].clone());
        let budget = Duration::from_secs(if regional { 6 } else { 2 });
        let sinks = Pair::install(&mut rx, audio, selected, budget).await?;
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
        ccfb: vec![0; path.peers.len()],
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
    let low_delay = || {
        ["fabric_wan_opus_intake", "fabric_wan_opus_sent"]
            .map(pulsebeam::sim_metrics::routing_counter)
    };
    let before = low_delay();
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
            observations.ccfb[hop] > 0,
            "no protected feedback on {from}->{to}"
        );
        shaper::remove_directed_link(from, to);
    }
    for (n, initial) in low_delay().into_iter().zip(before) {
        ensure!(
            n - initial == u64::from(COUNT) * 2 * path.peers.len() as u64,
            "wrong low-delay admission or submission count: {}",
            n - initial
        );
    }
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
        if hop < path.endpoints.len() {
            assert_eq!(stock.writes, custom.writes, "client hop {hop}");
        } else {
            // Both carry 32 bytes of samples. The canonical primary costs
            // 40 protected bytes; DATA also carries the 12-byte client header.
            // Its marker ends a datagram and its admission clock is 90 kHz.
            assert_eq!(stock.writes.len(), custom.writes.len());
            for (index, (&opus, &data)) in stock.writes.iter().zip(&custom.writes).enumerate() {
                let n = u16::try_from(index)?;
                let i = u32::from(n);
                assert_eq!(opus, (opus.0, 72, n, i * 960, i == 0, 0), "hop {hop}");
                assert_eq!(data, (opus.0, 84, n, i * 1800, true, 0), "hop {hop}");
            }
        }
        ensure!(
            stock.writes.len() == COUNT as usize,
            "hop {hop}: {} writes",
            stock.writes.len()
        );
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
