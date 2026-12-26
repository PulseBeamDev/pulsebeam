use std::{collections::BTreeMap, net::SocketAddr, ops::Range};

use pulsebeam_agent_native::{
    DecodedVideoObserver, EncodedVideoObservation, EncodedVideoObserver, NativeReceiverInfo,
    OutputFrame, ReceiveMode,
};
use pulsebeam_core::packet::RtpPacket;
use pulsebeam_runtime::{
    net::shaper::observe_directed_udp,
    time::{sleep, timeout},
};
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

use super::*;
use crate::tests::{
    common::{
        media_claims::{self, MediaClaim},
        native::callback_clock,
        provenance::inspect_event,
    },
    lite_media::dd_video::{H264BasePicture, PROTECTED_H264_MARKER},
};

// Fixture envelope: L1T3 H264, a single supply over a diamond, 5 ms
// one-way propagation per hop, no incidental network loss or reordering.
const PLAYOUT: Duration = Duration::from_millis(250);
const WINDOW: Duration = Duration::from_secs(2);
const MIN_BASE_PICTURES: usize = 14;

#[derive(Clone, Copy, Debug)]
pub(super) enum Case {
    PrimaryLoss,
    PlannedDrain,
    LatePicture,
}

#[derive(Default)]
pub(super) struct SourcePictures {
    pictures: Vec<H264BasePicture>,
    hold_from: Option<Duration>,
    held: Option<u16>,
}

impl SourcePictures {
    pub(super) fn record(&mut self, picture: H264BasePicture) -> Duration {
        self.pictures.push(picture);
        if self
            .hold_from
            .is_some_and(|start| picture.generated >= start)
            && self.held.is_none()
        {
            self.held = Some(picture.number);
            PLAYOUT + Duration::from_millis(1)
        } else {
            Duration::ZERO
        }
    }
}

pub(super) struct Route<'a> {
    pub primary: &'a Operator,
    pub edge: IpAddr,
    pub operator: &'a Operator,
    pub arms: &'a Arms,
}

pub(super) struct Arms {
    counts: Rc<RefCell<[usize; 2]>>,
    _guard: pulsebeam_runtime::net::shaper::DirectedUdpObservation,
    relays: [IpAddr; 2],
}

impl Arms {
    pub(super) fn observe(relays: [IpAddr; 2], edge: IpAddr) -> Self {
        let counts = Rc::new(RefCell::new([0; 2]));
        let seen = counts.clone();
        let [primary, standby] = relays;
        let edges = [(primary, 7445), (standby, 7446)]
            .map(|(from, port)| (SocketAddr::new(from, port), SocketAddr::new(edge, port)));

        let guard = observe_directed_udp(move |from, to, bytes| {
            if let Some(i) = edges.iter().position(|edge| *edge == (from, to))
                && RtpPacket::parse(bytes).is_ok_and(|p| matches!(p.payload_type(), 102 | 103))
            {
                seen.borrow_mut()[i] += 1;
            }
        });
        Self {
            counts,
            _guard: guard,
            relays,
        }
    }
    pub(super) fn counts(&self) -> [usize; 2] {
        *self.counts.borrow()
    }
    pub(super) fn require_primary(&self) -> anyhow::Result<()> {
        let [live, idle] = self.counts();
        anyhow::ensure!(
            live > 0 && idle == 0,
            "unexpected H264 deliveries on the two paths: {live}, {idle}"
        );
        Ok(())
    }
}

pub(super) struct Viewer<'a> {
    pub client: IpAddr,
    pub token: String,
    pub publisher: &'a str,
    pub track: &'a str,
    pub publication: &'a str,
}

fn elapsed() -> Duration {
    pulsebeam_sim_net::elapsed()
}

enum CallbackKind {
    EncodedBase(u16),
    Decoded(Duration),
}

struct Callback {
    receiver: NativeReceiverInfo,
    timestamp: u32,
    kind: CallbackKind,
}

#[derive(Default)]
struct NativePictures {
    receiver: Option<NativeReceiverInfo>,
    encoded: BTreeMap<u32, u16>,
    decoded: BTreeMap<u32, Vec<Duration>>,
}

impl NativePictures {
    fn collect(
        &mut self,
        rx: &mut UnboundedReceiver<anyhow::Result<Callback>>,
    ) -> anyhow::Result<()> {
        use tokio::sync::mpsc::error::TryRecvError;
        loop {
            let callback = match rx.try_recv() {
                Ok(callback) => callback?,
                Err(TryRecvError::Empty) => return Ok(()),
                Err(TryRecvError::Disconnected) => anyhow::bail!("H264 callback collector closed"),
            };
            anyhow::ensure!(
                self.receiver
                    .get_or_insert_with(|| callback.receiver.clone())
                    == &callback.receiver,
                "H264 receiver silently rebound"
            );
            match callback.kind {
                CallbackKind::EncodedBase(number) => {
                    anyhow::ensure!(
                        self.encoded
                            .insert(callback.timestamp, number)
                            .is_none_or(|old| old == number),
                        "native RTP timestamp {} aliases different source pictures",
                        callback.timestamp
                    );
                }
                CallbackKind::Decoded(at) => {
                    self.decoded.entry(callback.timestamp).or_default().push(at);
                }
            }
        }
    }

    fn check(&self, picture: H264BasePicture) -> Result<(), Violation> {
        let mut matches = self
            .encoded
            .iter()
            .filter(|(_, number)| **number == picture.number)
            .filter_map(|(timestamp, _)| self.decoded.get(timestamp))
            .flatten();
        let Some(&first) = matches.next() else {
            return Err(Violation::Missing);
        };
        let count = 1 + matches.count();
        if count != 1 {
            Err(Violation::Duplicate(count))
        } else if first < picture.generated {
            Err(Violation::BeforeSource(first))
        } else if first > picture.generated + PLAYOUT {
            Err(Violation::Late(first))
        } else {
            Ok(())
        }
    }

    fn check_window(
        &self,
        pictures: &[H264BasePicture],
    ) -> Result<(), (H264BasePicture, Violation)> {
        pictures.iter().try_for_each(|&picture| {
            self.check(picture)
                .map_err(|violation| (picture, violation))
        })
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Violation {
    Missing,
    Duplicate(usize),
    BeforeSource(Duration),
    Late(Duration),
}

pub(super) async fn prove(
    case: Case,
    source: &RefCell<SourcePictures>,
    route: Route<'_>,
    viewer: Viewer<'_>,
) -> anyhow::Result<()> {
    let host = NativeHost::bind(viewer.client)?;
    let clock = callback_clock()?;
    let (tx, mut rx) = unbounded_channel();
    let (agent, runtime) = start_regional_agent_with_config(
        host,
        route.edge,
        viewer.token,
        create_http_client(),
        |config| {
            let decoded = tx.clone();
            config.decoded_video_observer = Some(DecodedVideoObserver::new(move |observation| {
                let fact = (|| {
                    let frame = observation.frame.map_err(anyhow::Error::msg)?;
                    anyhow::ensure!(
                        matches!(frame.frame, OutputFrame::I420 { frame } if frame.height == 720),
                        "decoder did not output 720p I420"
                    );
                    Ok(Callback {
                        timestamp: frame
                            .metadata
                            .rtp_timestamp
                            .context("decoded H264 RTP identity")?,
                        kind: CallbackKind::Decoded(
                            clock.elapsed_at(observation.native_observed_at_us)?,
                        ),
                        receiver: observation.track,
                    })
                })();
                let _ = decoded.send(fact);
            }));
            config.encoded_video_observer = Some(EncodedVideoObserver::new(move |observation| {
                let fact = (|| {
                    let EncodedVideoObservation::Frame { frame } = observation else {
                        anyhow::bail!("encoded H264 callback observation lost");
                    };
                    let OutputFrame::H264 { payload, .. } = frame.frame else {
                        anyhow::bail!("unexpected encoded callback codec");
                    };
                    let (Some(event), _) = inspect_event(&payload)
                        .map_err(|()| anyhow::anyhow!("invalid H264 source marker"))?
                    else {
                        return Ok(None);
                    };
                    anyhow::ensure!(
                        event.source == PROTECTED_H264_MARKER && event.encoding == "L1T3/T0"
                    );
                    Ok(Some(Callback {
                        timestamp: frame
                            .metadata
                            .rtp_timestamp
                            .context("encoded H264 RTP identity")?,
                        kind: CallbackKind::EncodedBase(u16::try_from(event.capture)?),
                        receiver: frame.track,
                    }))
                })();
                if let Some(fact) = fact.transpose() {
                    let _ = tx.send(fact);
                }
            }));
        },
    )?;

    let feed = agent
        .room("stage".into())?
        .participant(viewer.publisher.into())?
        .video(viewer.track.into())?
        .subscribe(None)?;
    runtime.connect().await?;
    wait_mixed_video_installed(&feed).await?;
    let _receiver = timeout(
        Duration::from_secs(3),
        feed.observe(ReceiveMode::EncodedAndDecoded),
    )
    .await
    .context("H264 native callback subscription")??;
    let mut native = NativePictures::default();
    let mut wait_live = async |since: Duration| {
        timeout(Duration::from_secs(5), async {
            loop {
                native.collect(&mut rx)?;
                if source
                    .borrow()
                    .pictures
                    .iter()
                    .rev()
                    .take_while(|p| p.generated >= since)
                    .any(|&p| native.check(p).is_ok())
                {
                    return anyhow::Ok(());
                }
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .with_context(|| {
            format!(
                "no fresh on-time decode since {since:?}: {:?}",
                route.arms.counts()
            )
        })?
    };
    wait_live(Duration::ZERO).await?;
    route.arms.require_primary()?;
    let cut = elapsed();
    match case {
        Case::LatePicture => source.borrow_mut().hold_from = Some(cut),
        Case::PrimaryLoss | Case::PlannedDrain => {
            if matches!(case, Case::PrimaryLoss) {
                pulsebeam_sim_net::set_pair(
                    route.arms.relays[0],
                    route.edge,
                    pulsebeam_sim_net::Path::Partitioned,
                )?;
            } else {
                route.primary.disable(2, 4).await?;
            }
            let (detected, forwarded) = timeout(Duration::from_secs(6), async {
                let mut detected = None;
                let mut forwarded = None;
                loop {
                    if !route.operator.status(4, 2).await?.connected {
                        detected.get_or_insert_with(|| elapsed() - cut);
                    }
                    if route.arms.counts()[1] > 0 {
                        forwarded.get_or_insert_with(|| elapsed() - cut);
                    }
                    if let (Some(d), Some(f)) = (detected, forwarded) {
                        break anyhow::Ok((d, f));
                    }
                    sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .context("replacement did not carry H264")??;
            wait_live(elapsed()).await?;
            println!(
                "H264 {case:?} since cut (5 ms samples): detected={detected:?} replacement RTP={forwarded:?} fresh base decode={:?}",
                elapsed() - cut
            );
        }
    }
    let start = elapsed();
    let window = start..start + WINDOW;
    let before = route.arms.counts();
    // Include the full deadline of the last generated picture, and count any
    // duplicate callbacks during the observation tail, including late copies.
    sleep((window.end + PLAYOUT).saturating_sub(elapsed())).await;
    if !matches!(case, Case::LatePicture) {
        let after = route.arms.counts();
        anyhow::ensure!(
            after[0] == before[0] && after[1] > before[1],
            "supply did not settle: {before:?} -> {after:?}"
        );
    }
    native.collect(&mut rx)?;
    anyhow::ensure!(feed.state().source_track_id.as_deref() == Some(viewer.publication));
    let source = source.borrow();
    let due = due_pictures(&source, window)?;
    anyhow::ensure!(
        native.decoded.values().all(|times| times.len() == 1),
        "duplicate H264 decode during replacement"
    );
    let result = native.check_window(due);
    if matches!(case, Case::LatePicture) {
        let held = source
            .held
            .context("negative control did not hold a due picture")?;
        let (picture, reason) = result.expect_err("playout accepted the injected late picture");
        anyhow::ensure!(
            picture.number == held && matches!(reason, Violation::Late(_)),
            "playout did not reject the held picture for lateness: held={held}, got={picture:?} {reason:?}"
        );
        anyhow::ensure!(
            due.iter()
                .any(|&later| later.generated > picture.generated && native.check(later).is_ok()),
            "negative control did not resume on-time base decode after the held picture"
        );
    } else {
        result.map_err(|(picture, violation)| anyhow::anyhow!(
            "base DD picture {} (source RTP {}) generated at {:?} (deadline {:?}): {violation:?}",
            picture.number, picture.timestamp, picture.generated, picture.generated + PLAYOUT,
        ))?;
        media_claims::emit(MediaClaim {
            predicate: "recovered-source-base-pictures-decoded-on-time",
            source_endpoint: "lite",
            receiver_endpoint: "native-rtc",
            direction: "publish-to-subscribe",
            path: "regional",
            grade: "decoded",
            codec: "h264",
            structure: "l1t3-dd",
            admission: "admitted",
            startup: "warm",
            protection: "none",
            fault: match case {
                Case::PrimaryLoss => "abrupt-primary-loss",
                Case::PlannedDrain => "planned-primary-drain",
                Case::LatePicture => unreachable!("negative control does not qualify playback"),
            },
            sample_min_frames: MIN_BASE_PICTURES,
        })?;
    }
    Ok(())
}

fn due_pictures(
    source: &SourcePictures,
    window: Range<Duration>,
) -> anyhow::Result<&[H264BasePicture]> {
    let start = source
        .pictures
        .partition_point(|p| p.generated < window.start);
    let end = source
        .pictures
        .partition_point(|p| p.generated < window.end);
    let due = &source.pictures[start..end];
    anyhow::ensure!(
        due.len() >= MIN_BASE_PICTURES,
        "incomplete L1T3 base source window: {} pictures",
        due.len()
    );
    Ok(due)
}
