#![allow(
    clippy::arithmetic_side_effects,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unreachable,
    clippy::string_slice,
    clippy::indexing_slicing
)] // test / simulation support
//! Internal diagnostics and fault controls for deterministic simulation.
//!
//! Adaptation and forwarding samples are diagnostic, not correctness oracles. Application-facing
//! tests use public SDK observations and native decoded output. Fault-consumption evidence
//! qualifies injected input, independently of SUT correctness.
//!
//! Thread-local storage isolates parallel simulations driven on separate threads.
//! Compiled only under the `sim` feature.

pub mod regional_permit;
pub mod wan_repair;

use pulsebeam_core::fabric::wan::MediaBinding;
use pulsebeam_link::{NetworkId, wan::Staged};
use pulsebeam_runtime::{sync::oneshot, time::Instant};
use std::cell::RefCell;
use std::collections::HashMap;
use std::net::IpAddr;
use std::time::Duration;

use crate::entity::ParticipantId;

#[derive(Debug, Clone)]
struct DirectWindow {
    publication: crate::entity::PublicationId,
    receiver: ParticipantId,
    admissions: HashMap<(u64, usize, usize), usize>,
}

pub fn watch_direct(publication: &str, receiver: &str) {
    SAMPLES.with_borrow_mut(|s| {
        assert!(s.direct.is_none());
        s.direct = Some(DirectWindow {
            publication: publication.parse().unwrap(),
            receiver: ParticipantId::new(receiver).unwrap(),
            admissions: HashMap::new(),
        });
    });
}

pub(crate) fn direct_admission(
    delivery: &crate::fabric::Delivery,
    participant: ParticipantId,
    receiver_worker: usize,
) {
    SAMPLES.with_borrow_mut(|s| {
        if let Some(window) = &mut s.direct
            && window.receiver == participant
            && let Some(worker) = delivery.publication_worker
            && delivery.authority.grant().publication().publication_id() == window.publication
        {
            let key = (delivery.authority.id().get(), worker, receiver_worker);
            *window.admissions.entry(key).or_default() += 1;
        }
    });
}

pub fn finish_direct(split: bool, minimum: usize) {
    SAMPLES.with_borrow_mut(|s| {
        let window = s.direct.take().unwrap();
        assert_eq!(
            window.admissions.len(),
            1,
            "expected one direct lifetime: {window:?}"
        );
        let (&(_, publisher, receiver), &count) = window.admissions.iter().next().unwrap();
        assert_eq!(publisher != receiver, split, "wrong placement: {window:?}");
        assert!(
            count >= minimum,
            "insufficient direct admissions: {window:?}"
        );
    });
}

/// Downstream bandwidth estimate observations, since the last [`reset`].
#[derive(Debug, Default, Clone)]
struct Samples {
    /// Last forwarding rank per publisher, aggregated across subscribers for diagnostics.
    /// Zero is paused; other ranks use [`pulsebeam_core::simulcast::LayerQuality`].
    forwarded_height: HashMap<ParticipantId, u32>,
    /// How many times each origin's forwarded layer changed since the last reset.
    ///
    /// Switching layer is not free: the receiver needs a keyframe and the picture stutters. A
    /// stream that changes several times a second never settles into a decodable run at all, so
    /// the viewer sees nothing rather than something imperfect - which is how this presents in
    /// production, and why counting the changes catches it where checking the final layer does
    /// not. A settled stream changes a handful of times over a minute.
    quality_changes: HashMap<ParticipantId, u64>,
    /// How many times each origin's forwarded layer *reversed direction* since the last reset.
    ///
    /// Climbing q -> h -> f as bandwidth is discovered is correct behaviour, so counting raw
    /// transitions cannot tell a healthy ramp from a stream oscillating between two layers. A
    /// reversal identifies oscillation when budget and intent are stable. Budget-driven
    /// suspension and resumption can legitimately reverse an optional stream's direction.
    quality_reversals: HashMap<ParticipantId, u64>,
    routing_counters: HashMap<String, u64>,
    direct: Option<DirectWindow>,
    fabric_udp_submission_peak: usize,
    fabric_control: (u64, u64),
    wan_opus_wire_peak: usize,
    active_publishers: std::collections::HashSet<String>,
    wan_live_data: HashMap<(IpAddr, IpAddr), (u64, u64, u32)>,
    wan_loss: Option<WanLoss>,
    wan_feedback: HashMap<(IpAddr, IpAddr), WanFeedback>,
    /// Direction of each origin's last forwarded-layer change: `true` for an upgrade.
    last_quality_direction: HashMap<ParticipantId, bool>,
    /// Every downstream estimate as `(elapsed, estimate_bps, desired_bps)`, keyed by the
    /// *subscriber's* participant id.
    ///
    /// Min/max/last collapse a trace into three numbers, which cannot distinguish an estimate
    /// that settled at capacity from one that touched it once and fell away, nor an estimate
    /// that ramped in two seconds from one that took thirty. Both distinctions are the
    /// difference between working and broken congestion control, so the whole series is kept.
    ///
    /// Keyed per subscriber because capacity is configured per link: an assertion comparing an
    /// estimate against its link's capacity is meaningless if two subscribers' traces are mixed.
    ///
    /// Demand is kept alongside the estimate because most interesting claims are relative to it.
    /// An estimate far below link capacity is correct when the application is only asking for a
    /// fraction of it - a delay-based estimator cannot measure bandwidth it is not using - so
    /// "tracks capacity" is only a fair test under saturation. "Reached the lesser of what was
    /// wanted and what the link had" is the claim that holds in both regimes.
    bwe_series: HashMap<ParticipantId, Vec<(Duration, u64, u64)>>,
    /// Reference point for series timestamps, set on the first sample after a reset.
    series_origin: Option<Instant>,
}

// Fault requests cross hosts; their deadline uses the process-wide shimmed clock.
struct ControllerStall {
    until: std::time::Instant,
    begun: oneshot::Sender<()>,
}

type Boot = (pulsebeam_core::identity::NodeId, std::num::NonZeroU64);

thread_local! {
    static BOOTSTRAP: RefCell<HashMap<Boot, oneshot::Sender<()>>> = RefCell::new(HashMap::new());
    static SAMPLES: RefCell<Samples> = RefCell::new(Samples::default());
    static CONTROLLER_STALL: RefCell<Option<ControllerStall>> = const { RefCell::new(None) };
    static CONTROLLER_STALLED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static STALLED_NATIVE_INPUTS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static EXHAUST_ENDPOINT_WORKER: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub fn watch_bootstrap(boot: Boot) -> oneshot::Receiver<()> {
    let (tx, rx) = oneshot::channel();
    BOOTSTRAP.with_borrow_mut(|waiters| assert!(waiters.insert(boot, tx).is_none()));
    rx
}

pub(crate) fn admission_ready(boot: Boot) {
    if let Some(tx) = BOOTSTRAP.with_borrow_mut(|waiters| waiters.remove(&boot)) {
        let _ = tx.send(());
    }
}

pub fn exhaust_next_endpoint_worker() {
    EXHAUST_ENDPOINT_WORKER.with(|fail| fail.set(true));
}

pub(crate) fn take_worker_pressure() -> bool {
    EXHAUST_ENDPOINT_WORKER.with(std::cell::Cell::take)
}

pub fn request_controller_stall(duration: Duration) -> (std::time::Instant, oneshot::Receiver<()>) {
    STALLED_NATIVE_INPUTS.with(|count| count.set(0));
    let until = std::time::Instant::now()
        .checked_add(duration)
        .unwrap_or_else(std::time::Instant::now);
    let (begun, receipt) = oneshot::channel();
    CONTROLLER_STALL.with_borrow_mut(|pending| {
        assert!(pending.replace(ControllerStall { until, begun }).is_none());
    });
    (until, receipt)
}

pub async fn wait_controller_stall() {
    let request = CONTROLLER_STALL.with_borrow_mut(Option::take);
    if let Some(ControllerStall { until, begun }) = request {
        CONTROLLER_STALLED.with(|stalled| stalled.set(true));
        let _ = begun.send(());
        pulsebeam_runtime::time::sleep(until.saturating_duration_since(std::time::Instant::now()))
            .await;
        CONTROLLER_STALLED.with(|stalled| stalled.set(false));
    }
}

pub(crate) fn record_stalled_native_input() {
    if CONTROLLER_STALLED.with(std::cell::Cell::get) {
        STALLED_NATIVE_INPUTS.with(|count| count.set(count.get().saturating_add(1)));
    }
}

pub fn stalled_native_inputs() -> u64 {
    STALLED_NATIVE_INPUTS.with(std::cell::Cell::get)
}

/// Record one downstream allocation pass. Called from the allocator's reporting path.
///
/// `subscriber` is the participant whose downstream link this estimate describes.
pub fn record_downstream_bwe_for(subscriber: ParticipantId, bwe_bps: u64, desired_bps: u64) {
    let now = Instant::now();
    SAMPLES.with_borrow_mut(|s| {
        let origin = *s.series_origin.get_or_insert(now);
        s.bwe_series.entry(subscriber).or_default().push((
            now.saturating_duration_since(origin),
            bwe_bps,
            desired_bps,
        ));
    });
}

#[derive(Clone, Debug, Default)]
pub struct WanLossReport {
    pub parent_position: Option<u64>,
    pub dropped: Option<u64>,
    pub target_nacks: usize,
    pub target_rtx: usize,
    pub target_received: usize,
    pub live_bounds_before_repair: Option<(u64, u64)>,
    pub repaired: std::collections::BTreeSet<u64>,
    pub eviction: Option<WanEvictionReport>,
}

#[derive(Clone, Debug, Default)]
pub struct WanEvictionReport {
    pub downstream_nacks: usize,
    pub downstream_rtx: usize,
    pub evicted: bool,
    pub coalesced_misses: usize,
    pub parent_nacks: usize,
    pub premature_parent_nack: bool,
}

type WanPrimary = (NetworkId, Staged);

#[derive(Clone, Debug)]
struct WanLoss {
    edge: (IpAddr, IpAddr),
    output: Option<u64>,
    parent_index: Option<u64>,
    downstream_index: Option<u64>,
    downstream: Option<(IpAddr, IpAddr)>,
    primary: Option<WanPrimary>,
    fabric_parent: Option<(u32, u64)>,
    fabric_dropped: Option<(u32, u64)>,
    report: WanLossReport,
}

pub(crate) fn publisher_activity(publication: crate::entity::PublicationId, active: bool) {
    SAMPLES.with_borrow_mut(|samples| {
        if active {
            samples.active_publishers.insert(publication.to_string());
        } else {
            samples.active_publishers.remove(&publication.to_string());
        }
    });
}

pub fn publisher_requested(publication: &str) -> bool {
    SAMPLES.with_borrow(|samples| samples.active_publishers.contains(publication))
}

#[derive(Default, Debug, Clone, Copy)]
pub struct WanFeedback {
    pub ccfb: usize,
    pub pictures: usize,
}

pub(crate) fn record_feedback(
    from: IpAddr,
    to: IpAddr,
    report: &pulsebeam_transport::dtls_srtp::wan::fabric::Control,
) {
    use pulsebeam_transport::dtls_srtp::wan::fabric::Feedback;
    SAMPLES.with_borrow_mut(|samples| {
        let counts = samples.wan_feedback.entry((from, to)).or_default();
        counts.ccfb += usize::from(
            report
                .feedback
                .iter()
                .any(|f| matches!(f, Feedback::Metric { .. })),
        );
        counts.pictures += report.pictures.len();
    });
}

/// Accepted feedback on the reverse path of this media hop.
pub fn wan_feedback(from: IpAddr, to: IpAddr) -> WanFeedback {
    SAMPLES.with_borrow(|samples| {
        samples
            .wan_feedback
            .get(&(from, to))
            .copied()
            .unwrap_or_default()
    })
}

pub fn arm_wan_loss(from: IpAddr, to: IpAddr, position: u64) {
    arm_wan_probe((from, to), Some(position), None);
}

pub fn arm_wan_eviction(from: IpAddr, relay: IpAddr, viewer: IpAddr, position: Option<u64>) {
    arm_wan_probe((from, relay), position, Some((relay, viewer)));
}

fn arm_wan_probe(
    edge: (IpAddr, IpAddr),
    position: Option<u64>,
    downstream: Option<(IpAddr, IpAddr)>,
) {
    SAMPLES.with_borrow_mut(|samples| {
        samples.wan_loss = Some(WanLoss {
            edge,
            output: position,
            parent_index: None,
            downstream_index: None,
            downstream,
            primary: None,
            fabric_parent: None,
            fabric_dropped: None,
            report: WanLossReport {
                parent_position: position,
                eviction: downstream.map(|_| WanEvictionReport::default()),
                ..WanLossReport::default()
            },
        });
    });
}

pub fn wan_primary_dropped() -> bool {
    SAMPLES.with_borrow(|samples| {
        samples
            .wan_loss
            .as_ref()
            .is_some_and(|loss| loss.fabric_dropped.is_some())
    })
}

pub fn take_wan_loss() -> Option<WanLossReport> {
    SAMPLES.with_borrow_mut(|samples| samples.wan_loss.take().map(|loss| loss.report))
}

// Suppress only a committed protected primary. Read the clear RTP extension
// from the sender's image, never from an unverified receiver datagram.
pub(crate) fn fabric_loss(edge: (IpAddr, IpAddr), bytes: &[u8], index: u64) -> bool {
    SAMPLES.with_borrow_mut(|samples| {
        let Some(loss) = samples.wan_loss.as_mut() else {
            return false;
        };
        if edge != loss.edge && Some(edge) != loss.downstream {
            return false;
        }
        let Ok(packet) = pulsebeam_core::packet::RtpPacket::parse(bytes) else {
            return false;
        };
        let Some(position) = wan_repair::original_position(bytes) else {
            return false;
        };
        let [primary, rtx] = pulsebeam_core::fabric::Profile::Opaque
            .payload_types()
            .unwrap();
        // With no fixed N, choose a repairable parent transmission after
        // selection. Both hops must subsequently refer to that same N.
        if loss.output.is_none()
            && edge == loss.edge
            && loss.downstream.is_some()
            && packet.payload_type() == primary
            && bytes.len().saturating_add(2)
                <= pulsebeam_core::fabric::canonical::Budget::MAX.bytes()
        {
            loss.output = Some(position);
            loss.report.parent_position = Some(position);
        }
        if loss.output != Some(position) {
            return false;
        }
        if packet.payload_type() == rtx {
            if loss.downstream.unwrap_or(loss.edge) == edge {
                loss.report.target_rtx += 1;
            }
            return false;
        }
        if packet.payload_type() != primary {
            return false;
        }
        let sent = (packet.ssrc(), index);
        if edge == loss.edge && loss.downstream.is_some() {
            loss.fabric_parent = Some(sent);
            return false;
        }
        loss.fabric_dropped = Some(sent);
        loss.report.dropped = Some(position);
        true
    })
}

// Apply cache pressure after observing the exact authenticated request but
// before the normal repair lookup. Leave transmission correlation intact.
pub(crate) fn fabric_nack(edge: (IpAddr, IpAddr), ssrc: u32, index: u64) -> bool {
    SAMPLES.with_borrow_mut(|samples| {
        let Some(loss) = samples.wan_loss.as_mut() else {
            return false;
        };
        if loss.downstream.unwrap_or(loss.edge) == edge
            && loss.fabric_dropped == Some((ssrc, index))
        {
            loss.report.target_nacks += 1;
        }
        let Some(eviction) = &mut loss.report.eviction else {
            return false;
        };
        if loss.edge == edge && loss.fabric_parent == Some((ssrc, index)) {
            eviction.parent_nacks += 1;
            eviction.premature_parent_nack |= eviction.downstream_nacks == 0;
        }
        if loss.downstream == Some(edge)
            && loss.fabric_parent.is_some()
            && loss.fabric_dropped == Some((ssrc, index))
        {
            eviction.downstream_nacks += 1;
            eviction.evicted = true;
            return true;
        }
        false
    })
}

pub(crate) fn fabric_rtx(edge: (IpAddr, IpAddr), position: u64) {
    SAMPLES.with_borrow_mut(|samples| {
        if let Some(loss) = samples.wan_loss.as_mut() {
            if loss.downstream.unwrap_or(loss.edge) == edge && loss.output == Some(position) {
                loss.report.target_received += 1;
            }
            if loss.edge == edge {
                loss.report.repaired.insert(position);
            } else if loss.downstream == Some(edge)
                && loss.output == Some(position)
                && let Some(eviction) = &mut loss.report.eviction
            {
                eviction.downstream_rtx += 1;
            }
        }
    });
}

pub(crate) fn wan_loss_armed(edge: (IpAddr, IpAddr)) -> bool {
    SAMPLES.with_borrow(|samples| {
        samples
            .wan_loss
            .as_ref()
            .is_some_and(|loss| loss.downstream.unwrap_or(loss.edge) == edge)
    })
}

pub(crate) fn drop_wan_primary(edge: (IpAddr, IpAddr), position: u64) -> bool {
    SAMPLES.with_borrow_mut(|samples| {
        let Some(loss) = samples.wan_loss.as_mut().filter(|loss| {
            loss.downstream.unwrap_or(loss.edge) == edge && loss.output == Some(position)
        }) else {
            return false;
        };
        loss.report.dropped = Some(position);
        true
    })
}

pub(crate) fn observe_wan_parent(
    edge: (IpAddr, IpAddr),
    primary: WanPrimary,
    position: u64,
    index: u64,
) {
    SAMPLES.with_borrow_mut(|samples| {
        if let Some(loss) = samples.wan_loss.as_mut()
            && loss.edge == edge
            && loss
                .report
                .parent_position
                .is_none_or(|parent| parent == position)
            && loss.downstream.is_some()
        {
            loss.primary = Some(primary);
            loss.parent_index = Some(index);
        }
    });
}

pub(crate) fn evict_wan_payload(edge: (IpAddr, IpAddr), index: u64, parent: u64) -> bool {
    SAMPLES.with_borrow_mut(|samples| {
        if let Some(loss) = samples.wan_loss.as_mut()
            && loss.downstream == Some(edge)
            && loss.output.is_none_or(|selected| selected == parent)
            && loss.primary.is_some()
            && let Some(report) = &mut loss.report.eviction
        {
            // Select at actual writer submission, after any DD omissions.
            loss.output = Some(parent);
            loss.downstream_index = Some(index);
            loss.report.parent_position = Some(parent);
            report.evicted = true;
            return true;
        }
        false
    })
}

pub(crate) fn record_wan_miss(primary: WanPrimary, position: u64) {
    SAMPLES.with_borrow_mut(|samples| {
        if let Some(loss) = samples.wan_loss.as_mut()
            && loss.primary == Some(primary)
            && loss.report.parent_position == Some(position)
            && let Some(eviction) = &mut loss.report.eviction
        {
            eviction.coalesced_misses += 1;
        }
    });
}

pub(crate) fn record_wan_nack(edge: (IpAddr, IpAddr), window: MediaBinding, position: u64) {
    SAMPLES.with_borrow_mut(|samples| {
        if let Some(loss) = samples.wan_loss.as_mut()
            && let Some(eviction) = &mut loss.report.eviction
        {
            if loss.downstream == Some(edge) && loss.downstream_index == Some(position) {
                eviction.downstream_nacks += 1;
            } else if loss.edge == edge
                && loss.parent_index == Some(position)
                && loss
                    .primary
                    .is_some_and(|(_, primary)| primary.descriptor() == window)
            {
                eviction.parent_nacks += 1;
                eviction.premature_parent_nack |=
                    eviction.downstream_nacks == 0 || eviction.coalesced_misses == 0;
            }
        }
    });
}

pub(crate) fn record_wan_rtx(edge: (IpAddr, IpAddr), primary: WanPrimary, position: u64) {
    SAMPLES.with_borrow_mut(|samples| {
        if let Some(loss) = samples.wan_loss.as_mut().filter(|loss| {
            loss.edge == edge && (loss.downstream.is_none() || loss.primary == Some(primary))
        }) {
            loss.report.repaired.insert(position);
        } else if let Some(loss) = samples.wan_loss.as_mut()
            && loss.downstream == Some(edge)
            && loss.output == Some(position)
            && let Some(report) = &mut loss.report.eviction
        {
            report.downstream_rtx += 1;
        }
    });
}

pub(crate) fn record_wan_live_data(from: IpAddr, to: IpAddr, position: u64, timestamp: u32) {
    SAMPLES.with_borrow_mut(|samples| {
        let entry = samples.wan_live_data.entry((from, to)).or_default();
        *entry = (entry.0.saturating_add(1), position, timestamp);
        if let Some(loss) = samples
            .wan_loss
            .as_mut()
            .filter(|loss| loss.downstream.unwrap_or(loss.edge) == (from, to))
        {
            let report = &mut loss.report;
            // Arrival can reorder the packets on either side of the suppressed position.
            if report.repaired.is_empty() {
                let (low, high) = report
                    .live_bounds_before_repair
                    .get_or_insert((position, position));
                *low = (*low).min(position);
                *high = (*high).max(position);
            }
        }
    });
}

/// Count, newest observed position and its timestamp on one authenticated WAN ingress.
pub fn wan_live_data(from: IpAddr, to: IpAddr) -> (u64, u64, u32) {
    SAMPLES.with_borrow(|samples| {
        samples
            .wan_live_data
            .get(&(from, to))
            .copied()
            .unwrap_or_default()
    })
}

pub(crate) fn record_fabric_udp_submission(protected_bytes: usize) {
    SAMPLES.with_borrow_mut(|samples| {
        samples.fabric_udp_submission_peak =
            samples.fabric_udp_submission_peak.max(protected_bytes);
    });
}

pub fn fabric_udp_submission_peak() -> usize {
    SAMPLES.with_borrow(|samples| samples.fabric_udp_submission_peak)
}

pub(crate) fn record_wan_opus_wire_bytes(protected_bytes: usize) {
    SAMPLES.with_borrow_mut(|samples| {
        samples.wan_opus_wire_peak = samples.wan_opus_wire_peak.max(protected_bytes);
    });
}

pub fn wan_opus_wire_peak() -> usize {
    SAMPLES.with_borrow(|samples| samples.wan_opus_wire_peak)
}

pub(crate) fn record_fabric_control(bytes: usize) {
    SAMPLES.with_borrow_mut(|samples| {
        samples.fabric_control.0 += 1;
        samples.fabric_control.1 += bytes as u64;
    });
}

/// Complete outgoing Fabric records and framed bytes before TLS overhead.
pub fn fabric_control() -> (u64, u64) {
    SAMPLES.with_borrow(|samples| samples.fabric_control)
}

pub fn record_routing_counter(name: &'static str) {
    SAMPLES.with_borrow_mut(|s| {
        *s.routing_counters.entry(name.to_owned()).or_default() += 1;
    });
}

pub fn record_routing_work(name: &'static str, amount: usize) {
    SAMPLES.with_borrow_mut(|s| {
        *s.routing_counters.entry(name.to_owned()).or_default() += amount as u64;
    });
}

pub fn routing_counter(name: &'static str) -> u64 {
    SAMPLES.with_borrow(|s| s.routing_counters.get(name).copied().unwrap_or(0))
}

/// Start a new diagnostic measurement window.
pub fn reset() {
    SAMPLES.with_borrow_mut(|s| *s = Samples::default());
}

/// Record the selected encoding's measured height in pixels for `origin`'s track.
/// `None` means the slot is paused. Called on every allocation pass so the last
/// value reflects the current steady state.
pub fn record_forwarded_height_for(origin: ParticipantId, height: Option<u32>) {
    let height = height.unwrap_or(0);
    SAMPLES.with_borrow_mut(|s| {
        // Count transitions, not passes: this is called every pass, changed or not.
        if let Some(previous) = s.forwarded_height.get(&origin).copied()
            && previous != height
        {
            tracing::debug!(%origin, previous, height, "forwarded quality transition");
            *s.quality_changes.entry(origin).or_default() += 1;

            let up = height > previous;
            if let Some(was_up) = s.last_quality_direction.insert(origin, up)
                && was_up != up
            {
                *s.quality_reversals.entry(origin).or_default() += 1;
            }
        }
        s.forwarded_height.insert(origin, height);
    });
}

/// Last-seen selected encoding height for `origin` since [`reset`]. `None` if nothing was ever
/// recorded for that origin; `Some(0)` means paused or no measured height.
pub fn forwarded_height(origin: &str) -> Option<u32> {
    let origin = origin.parse().ok()?;
    forwarded_height_for(origin)
}

pub fn forwarded_height_for(origin: ParticipantId) -> Option<u32> {
    SAMPLES.with_borrow(|s| s.forwarded_height.get(&origin).copied())
}

/// How many times `origin`'s forwarded layer changed since [`reset`].
pub fn quality_changes(origin: &str) -> u64 {
    let Ok(origin) = origin.parse() else {
        return 0;
    };
    quality_changes_for(origin)
}

pub fn quality_changes_for(origin: ParticipantId) -> u64 {
    SAMPLES.with_borrow(|s| s.quality_changes.get(&origin).copied().unwrap_or(0))
}

/// How many times `origin`'s forwarded layer reversed direction since [`reset`].
///
/// A monotonic ramp reports zero however many layers it climbs through.
pub fn quality_reversals(origin: &str) -> u64 {
    let Ok(origin) = origin.parse() else {
        return 0;
    };
    quality_reversals_for(origin)
}

pub fn quality_reversals_for(origin: ParticipantId) -> u64 {
    SAMPLES.with_borrow(|s| s.quality_reversals.get(&origin).copied().unwrap_or(0))
}

/// Diagnostic estimate trace since [`reset`], as `(elapsed, estimate, desired)`.
/// Empty when no allocation pass recorded this subscriber in the window.
pub fn bwe_series(subscriber: &str) -> Vec<(Duration, u64, u64)> {
    let Ok(subscriber) = subscriber.parse() else {
        return Vec::new();
    };
    bwe_series_for(subscriber)
}

pub fn bwe_series_for(subscriber: ParticipantId) -> Vec<(Duration, u64, u64)> {
    SAMPLES.with_borrow(|s| s.bwe_series.get(&subscriber).cloned().unwrap_or_default())
}
