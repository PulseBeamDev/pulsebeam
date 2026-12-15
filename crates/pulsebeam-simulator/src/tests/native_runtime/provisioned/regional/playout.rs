use std::{collections::BTreeMap, net::SocketAddr, ops::Range};

use pulsebeam::entity::ProjectRoomKey;
use pulsebeam_agent_native::{
    DecodedVideoObserver, EncodedVideoObservation, EncodedVideoObserver, NativeReceiverInfo,
    OutputFrame, ReceiveMode,
};
use pulsebeam_core::fabric::ExtensionKind;
use pulsebeam_core::identity::PublicationKey;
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

// Fixture envelope: L1T3 H264, 2 Mb/s reserved per independent arm, 5 ms
// one-way propagation per hop, no incidental network loss or reordering.
const PLAYOUT: Duration = Duration::from_millis(250);
const WINDOW: Duration = Duration::from_secs(2);
const ROUTE_LOSS_DELAY: Duration = Duration::from_millis(500);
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
    pub room: ProjectRoomKey,
    pub publication: PublicationKey,
    pub primary: (NodeId, NonZeroU64),
    pub relays: [IpAddr; 2],
    pub edge: IpAddr,
    pub inspect: &'a pulsebeam::link::Control,
    pub primary_control: &'a mut ControlBridge,
}

impl Route<'_> {
    async fn admitted(&self) -> anyhow::Result<bool> {
        self.inspect
            .media_protection(self.room, self.publication)
            .await
            .map_err(relay_error)
    }
}

pub(super) struct Viewer<'a> {
    pub client: IpAddr,
    pub token: String,
    pub publisher: &'a str,
    pub track: &'a str,
    pub publication: &'a str,
}

#[derive(Clone, Copy, Debug)]
struct WanMarker {
    timestamp: u32,
    at: Duration,
}

// WAN SRTP leaves the RTP header and its extension block clear. The canonical
// DD is first (ID 2). Join its end-of-picture identity on the exact two sockets.
fn wan_marker(bytes: &[u8]) -> Option<(u16, WanMarker)> {
    let [
        0x90,
        pt,
        _,
        _,
        a,
        b,
        c,
        d,
        _,
        _,
        _,
        _,
        profile_hi,
        profile_lo,
        hi,
        lo,
        ext @ ..,
    ] = bytes
    else {
        return None;
    };
    if pt & 0xe0 != 0xe0 {
        return None;
    }
    let ext = ext.get(..usize::from(u16::from_be_bytes([*hi, *lo])) * 4)?;
    let id = ExtensionKind::DependencyDescriptor as u8;
    let dd = match ([*profile_hi, *profile_lo], ext) {
        ([0xbe, 0xde], [header, rest @ ..]) if header >> 4 == id => {
            rest.get(..usize::from(header & 15) + 1)?
        }
        ([0x10, 0], [kind, len, rest @ ..]) if *kind == id => rest.get(..usize::from(*len))?,
        _ => return None,
    };
    let [flags, high, low, ..] = dd else {
        return None;
    };
    (flags & 0x40 != 0).then(|| {
        (
            u16::from_be_bytes([*high, *low]),
            WanMarker {
                timestamp: u32::from_be_bytes([*a, *b, *c, *d]),
                at: elapsed(),
            },
        )
    })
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

    let arms = Rc::new(RefCell::new(BTreeMap::<u16, [Option<WanMarker>; 2]>::new()));
    let arm_guard = {
        let arms = arms.clone();
        let [primary, standby] = route.relays;
        let edges = [(primary, 7445), (standby, 7446)].map(|(from, port)| {
            (
                SocketAddr::new(from, port),
                SocketAddr::new(route.edge, port),
            )
        });
        observe_directed_udp(move |from, to, bytes| {
            if let Some(arm) = edges.iter().position(|edge| *edge == (from, to))
                && let Some((number, marker)) = wan_marker(bytes)
            {
                arms.borrow_mut().entry(number).or_default()[arm].get_or_insert(marker);
            }
        })
    };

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
    timeout(Duration::from_secs(4), async {
        loop {
            let admitted = route.admitted().await?;
            native.collect(&mut rx)?;
            let now = elapsed();
            let carrying = source.borrow().pictures.iter().rev()
                .take_while(|p| now.saturating_sub(p.generated) <= PLAYOUT)
                .any(|&picture| {
                    let Some([Some(primary), Some(standby)]) = arms.borrow().get(&picture.number).copied() else { return false; };
                    primary.timestamp == standby.timestamp
                        && [primary.at, standby.at].into_iter().all(|at| (picture.generated..now).contains(&at))
                        && native.check(picture).is_ok()
                });
            if admitted && carrying { return anyhow::Ok(()); }
            sleep(Duration::from_millis(5)).await;
        }
    }).await.with_context(|| format!("no on-time decoded source base picture observed on both admitted WAN arms (source={}, marked={}, decoded={}, WAN={})",
        source.borrow().pictures.len(), native.encoded.len(), native.decoded.len(), arms.borrow().len()))??;
    drop(arm_guard);
    anyhow::ensure!(feed.state().source_track_id.as_deref() == Some(viewer.publication));

    let start = elapsed();
    let window = start..start + WINDOW;
    match case {
        Case::LatePicture => source.borrow_mut().hold_from = Some(start),
        Case::PrimaryLoss | Case::PlannedDrain => {
            if matches!(case, Case::PlannedDrain) {
                anyhow::ensure!(
                    route
                        .inspect
                        .drain_media_relay(route.room, route.publication, route.primary)
                        .await
                        .map_err(relay_error)?,
                    "refused a drain with a qualified replacement"
                );
                anyhow::ensure!(!route.admitted().await?, "drained leg was still admitted");
            }
            pulsebeam_sim_net::set_pair(
                route.relays[0],
                route.edge,
                pulsebeam_sim_net::Path::Partitioned,
            )?;
            // Keep the pre-cut ordinary route selected for the initial bridge.
            sleep(ROUTE_LOSS_DELAY).await;
            route.primary_control.disconnect().await;
        }
    }

    // Include the full deadline of the last generated picture, and count any
    // duplicate callbacks during the observation tail, including late copies.
    sleep((window.end + PLAYOUT).saturating_sub(elapsed())).await;
    if !matches!(case, Case::LatePicture) {
        timeout(Duration::from_secs(2), async {
            while route.admitted().await? {
                sleep(Duration::from_millis(25)).await;
            }
            anyhow::Ok(())
        })
        .await
        .context("protection remained admitted after path loss")??;
    }
    native.collect(&mut rx)?;
    anyhow::ensure!(feed.state().source_track_id.as_deref() == Some(viewer.publication));
    let source = source.borrow();
    let due = due_pictures(&source, window)?;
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
            predicate: "source-base-pictures-decoded-on-time",
            source_endpoint: "lite",
            receiver_endpoint: "native-rtc",
            direction: "publish-to-subscribe",
            path: "regional",
            grade: "decoded",
            codec: "h264",
            structure: "l1t3-dd",
            admission: "admitted",
            startup: "warm",
            protection: "protected-base",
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
