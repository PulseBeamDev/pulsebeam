use std::{cell::RefCell, collections::BTreeMap, net::SocketAddr};

use futures::future::try_join_all;
use pulsebeam_agent_core::{DataEvent, ffi::DataDelivery};
use pulsebeam_runtime::net::shaper;
use tokio::time::{Instant, sleep_until, timeout_at};

use super::*;

type Hop = (SocketAddr, SocketAddr);

const WINDOW: Duration = Duration::from_millis(350);
const BODY_BYTES: usize = 256;
// One topic fragment: sequence, offset and client RTP header, then
// the Fabric primary header, original position extension and GCM tag.
const TOPIC_BYTES: usize = BODY_BYTES + size_of::<u64>() + size_of::<u16>() + 12;
const UDP_BYTES: usize = TOPIC_BYTES + 12 + 12 + 16;

#[derive(Clone, Copy)]
enum Delivery {
    Required,
    Forbidden,
    MayBeAbsent,
}

pub(super) struct Receiver<'a> {
    name: &'a str,
    feed: &'a DataSubscription,
    publication: &'a str,
    last: Cell<Option<u64>>,
}

impl<'a> Receiver<'a> {
    pub(super) fn new(name: &'a str, feed: &'a DataSubscription, publication: &'a str) -> Self {
        Self {
            name,
            feed,
            publication,
            last: Cell::new(None),
        }
    }

    pub(super) async fn next(&self) -> anyhow::Result<(u64, Vec<u8>)> {
        let event = self
            .feed
            .next()
            .await?
            .context("regional receiver closed")?;
        let DataEvent::Message {
            participant_id,
            track_id,
            publication_id,
            delivery: DataDelivery::Latest,
            sequence,
            data,
            ..
        } = event
        else {
            anyhow::bail!("{} unexpected data event: {event:?}", self.name);
        };
        anyhow::ensure!(
            participant_id == "alice" && track_id == "feed" && publication_id == self.publication,
            "{} wrong source: {participant_id}/{track_id}/{publication_id}, expected alice/feed/{}",
            self.name,
            self.publication
        );
        anyhow::ensure!(
            self.last.get().is_none_or(|last| sequence > last),
            "{} repeated or regressed source sequence: {sequence} after {:?}",
            self.name,
            self.last.get()
        );
        self.last.set(Some(sequence));
        Ok((sequence, data))
    }

    async fn observe(
        &self,
        delivery: Delivery,
        payload: &[u8],
        deadline: Instant,
    ) -> anyhow::Result<Option<(u64, Instant)>> {
        // Only the changing branch may be absent. Before declaring it absent,
        // allow its six WAN hops and both client legs their full 100 ms jitter
        // bound so a late unit cannot be attributed to the following probe.
        let latest = if matches!(delivery, Delivery::MayBeAbsent) {
            deadline - WINDOW + Duration::from_millis(800)
        } else {
            deadline
        };
        let first = timeout_at(latest, self.next()).await;
        if matches!(delivery, Delivery::Forbidden) {
            anyhow::ensure!(
                first.is_err(),
                "{} unexpectedly received {first:?}",
                self.name
            );
            return Ok(None);
        }
        if matches!(delivery, Delivery::MayBeAbsent) && first.is_err() {
            return Ok(None);
        }
        let (sequence, data) = first.with_context(|| format!("{} missing unit", self.name))??;
        let at = Instant::now();
        anyhow::ensure!(data == payload, "{} wrong unit at {sequence}", self.name);
        let extra = timeout_at(deadline.max(at), self.next()).await;
        anyhow::ensure!(extra.is_err(), "{} extra output: {extra:?}", self.name);
        Ok(Some((sequence, at)))
    }
}

pub(super) struct World<'a, const N: usize> {
    source: &'a DataPublication,
    links: [Hop; N],
}

impl<'a, const N: usize> World<'a, N> {
    pub(super) fn new(
        source: &'a DataPublication,
        ips: &[IpAddr],
        edges: [(usize, usize); N],
    ) -> Self {
        Self {
            source,
            links: std::array::from_fn(|i| {
                let (from, to) = edges[i];
                let port = 7443 + u16::try_from(i).unwrap();
                ((ips[from], port).into(), (ips[to], port).into())
            }),
        }
    }

    pub(super) fn delay(&self, indices: [usize; 3], delay: Duration) -> DelayedHops {
        let hops = indices.map(|index| self.links[index]);
        for (from, to) in hops {
            shaper::set_directed_link(
                from,
                to,
                shaper::DirectedLink {
                    capacity: shaper::Capacity::Fixed(100_000_000),
                    max_backlog: Duration::from_millis(200),
                    delay,
                    loss: shaper::Loss::NONE,
                    reorder: shaper::Reorder::NONE,
                },
            );
        }
        DelayedHops(hops)
    }

    pub(super) async fn warm(
        &self,
        phase: &str,
        receivers: &[&Receiver<'_>],
    ) -> anyhow::Result<()> {
        let payload = phase.as_bytes();
        let settle = async {
            try_join_all(receivers.iter().map(|receiver| async {
                let (_, data) = receiver.next().await?;
                anyhow::ensure!(
                    data == payload,
                    "{} received a stale warmup unit",
                    receiver.name
                );
                Ok::<_, anyhow::Error>(())
            }))
            .await
        };
        let pump = async {
            let mut tick = tokio::time::interval(Duration::from_millis(75));
            loop {
                tick.tick().await;
                self.source.send(payload.to_vec()).await?;
            }
        };
        tokio::time::timeout(Duration::from_secs(9), async {
            tokio::select! {
                result = settle => result.map(|_| ()),
                result = pump => result,
            }
        })
        .await
        .with_context(|| format!("{phase}: routed receivers did not warm"))??;

        // Discard only this warmup's repeated content before opening the exact window.
        let deadline = Instant::now() + WINDOW;
        try_join_all(receivers.iter().map(|receiver| async {
            while let Ok(message) = timeout_at(deadline, receiver.next()).await {
                let (_, data) = message?;
                anyhow::ensure!(
                    data == payload,
                    "{} received unexpected warmup content",
                    receiver.name
                );
            }
            Ok::<_, anyhow::Error>(())
        }))
        .await?;
        Ok(())
    }

    pub(super) async fn capture(
        &self,
        phase: &str,
        receivers: &[(&Receiver<'_>, bool)],
    ) -> anyhow::Result<Observation> {
        self.capture_delivery(
            phase,
            receivers.iter().map(|&(receiver, wanted)| {
                (
                    receiver,
                    if wanted {
                        Delivery::Required
                    } else {
                        Delivery::Forbidden
                    },
                )
            }),
        )
        .await
    }

    pub(super) async fn changing_supply(
        &self,
        receiver: &Receiver<'_>,
        direct: [usize; N],
        relayed: [usize; N],
    ) -> anyhow::Result<()> {
        let observation = self
            .capture_delivery("changing-supply", [(receiver, Delivery::MayBeAbsent)])
            .await?;
        if observation.arrival(0).is_ok() {
            if observation.require(&self.links, direct).is_err() {
                observation.require(&self.links, relayed)?;
            }
        } else {
            observation.require(&self.links, [0; N])?;
        }
        Ok(())
    }

    pub(super) async fn capture_during_handoff(
        &self,
        phase: &str,
        unaffected: &Receiver<'_>,
        affected: &Receiver<'_>,
    ) -> anyhow::Result<Observation> {
        self.capture_delivery(
            phase,
            [
                (unaffected, Delivery::Required),
                (affected, Delivery::MayBeAbsent),
            ],
        )
        .await
    }

    async fn capture_delivery<'receiver>(
        &self,
        phase: &str,
        receivers: impl IntoIterator<Item = (&'receiver Receiver<'receiver>, Delivery)>,
    ) -> anyhow::Result<Observation> {
        let mut payload = vec![0xa5; BODY_BYTES];
        payload
            .get_mut(..phase.len())
            .context("probe name exceeds payload")?
            .copy_from_slice(phase.as_bytes());

        let wire = Rc::new(RefCell::new(Vec::new()));
        let capture = wire.clone();
        let guard = shaper::observe_directed_udp(move |from, to, bytes| {
            // SRTP leaves the RTP header clear; ignore RTCP and the other
            // datagrams on the same sockets, but do not filter by expected hop.
            if let [first, pt, _, _, c, d, e, f, _, _, _, _, extensions @ ..] = bytes
                && first >> 6 == 2
                && !(64..=95).contains(&(pt & 127))
            {
                // Compare authenticated N, never the independently allocated hop sequence.
                let position = match extensions {
                    [0xbe, 0xde, 0, 2, 0x16, a, b, c, d, e, f, 0, ..] => {
                        Some([*a, *b, *c, *d, *e, *f])
                    }
                    _ => None,
                };
                capture.borrow_mut().push(Datagram {
                    hop: (from, to),
                    bytes: bytes.len(),
                    position,
                    timestamp: u32::from_be_bytes([*c, *d, *e, *f]),
                    single_record: *first == 0x90 && *pt == (0x80 | 98) && position.is_some(),
                    at: Instant::now(),
                });
            }
        });
        let start = Instant::now();
        let deadline = start + WINDOW;
        self.source.send(payload.clone()).await?;
        let received = try_join_all(
            receivers
                .into_iter()
                .map(|(receiver, delivery)| receiver.observe(delivery, &payload, deadline)),
        )
        .await
        .with_context(|| format!("{phase}: exact receiver content"))?;
        sleep_until(deadline).await;
        drop(guard);
        let mut units = received.iter().flatten().map(|(sequence, _)| *sequence);
        if let Some(first) = units.next() {
            anyhow::ensure!(
                units.all(|sequence| sequence == first),
                "{phase}: wrong source sequence across receivers"
            );
        }
        Ok(Observation {
            datagrams: wire.take(),
            received: received
                .into_iter()
                .map(|unit| unit.map(|(_, at)| at))
                .collect(),
            start,
        })
    }

    pub(super) fn require(
        &self,
        phase: &str,
        observation: &Observation,
        expected: [usize; N],
    ) -> anyhow::Result<()> {
        observation
            .require(&self.links, expected)
            .map_err(|error| anyhow::anyhow!("{phase}: {error:#}"))
    }

    pub(super) async fn probe(
        &self,
        phase: &str,
        receivers: &[(&Receiver<'_>, bool)],
        expected: [usize; N],
    ) -> anyhow::Result<Observation> {
        let observation = self.capture(phase, receivers).await?;
        self.require(phase, &observation, expected)?;
        Ok(observation)
    }

    pub(super) fn calibrate(
        &self,
        valid: &Observation,
        expected: [usize; N],
        wrong_hop: usize,
    ) -> anyhow::Result<()> {
        let unit = *valid
            .datagrams
            .first()
            .context("no valid datagram to calibrate")?;
        let mut altered = valid.clone();
        altered.datagrams.push(unit);
        anyhow::ensure!(
            altered.require(&self.links, expected).is_err(),
            "oracle accepted a duplicate"
        );
        let mut altered = valid.clone();
        altered.datagrams[0].hop = self.links[wrong_hop];
        anyhow::ensure!(
            altered.require(&self.links, expected).is_err(),
            "oracle accepted a wrong hop"
        );
        altered.datagrams[0] = Datagram {
            bytes: unit.bytes + 1,
            ..unit
        };
        anyhow::ensure!(
            altered.require(&self.links, expected).is_err(),
            "oracle accepted a wrong byte count"
        );
        Ok(())
    }
}

pub(super) struct DelayedHops([Hop; 3]);

impl Drop for DelayedHops {
    fn drop(&mut self) {
        for (from, to) in self.0 {
            shaper::remove_directed_link(from, to);
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct Datagram {
    hop: Hop,
    bytes: usize,
    position: Option<[u8; 6]>,
    timestamp: u32,
    single_record: bool,
    at: Instant,
}

#[derive(Clone)]
pub(super) struct Observation {
    datagrams: Vec<Datagram>,
    received: Vec<Option<Instant>>,
    start: Instant,
}

impl Observation {
    fn require<const N: usize>(
        &self,
        links: &[Hop; N],
        expected: [usize; N],
    ) -> anyhow::Result<()> {
        let expected: BTreeMap<_, _> = links
            .iter()
            .copied()
            .zip(expected)
            .filter(|(_, count)| *count != 0)
            .map(|(hop, count)| (hop, (count, count * UDP_BYTES)))
            .collect();
        let mut actual = BTreeMap::<_, (usize, usize)>::new();
        for datagram in &self.datagrams {
            let (copies, bytes) = actual.entry(datagram.hop).or_default();
            *copies += 1;
            *bytes += datagram.bytes;
        }
        anyhow::ensure!(
            actual == expected,
            "directed UDP copies and bytes: expected {expected:?}, observed {actual:?}"
        );
        if let Some(first) = self.datagrams.first() {
            anyhow::ensure!(
                self.datagrams.iter().all(|unit| {
                    unit.single_record
                        && unit.bytes == UDP_BYTES
                        && unit.position == first.position
                        && unit.timestamp == first.timestamp
                }),
                "hops did not carry the same single-record source image: {:?}",
                self.datagrams
            );
        }
        Ok(())
    }

    pub(super) fn traffic(&self) -> (usize, usize) {
        (
            self.datagrams.len(),
            self.datagrams.iter().map(|unit| unit.bytes).sum(),
        )
    }

    pub(super) fn arrival(&self, receiver: usize) -> anyhow::Result<Instant> {
        self.received
            .get(receiver)
            .copied()
            .flatten()
            .context("missing receiver time")
    }

    pub(super) fn timing(&self) -> anyhow::Result<(Duration, Duration)> {
        let first = self
            .datagrams
            .first()
            .context("missing first wire departure")?;
        let last = self
            .datagrams
            .last()
            .context("missing last wire departure")?;
        Ok((
            last.at.duration_since(first.at),
            self.arrival(0)?.duration_since(self.start),
        ))
    }
}
