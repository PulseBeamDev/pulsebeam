use std::{cell::RefCell, net::SocketAddr, num::NonZeroU32};

use pulsebeam_core::fabric::Profile;

use crate::cluster::fabric::topology::SessionKey;
use pulsebeam_core::fabric::OwnedPacket;

thread_local! {
    static PROBE: RefCell<Option<Fault>> = const { RefCell::new(None) };
}

type Edge = (SocketAddr, SocketAddr);

pub fn original_position(wire: &[u8]) -> Option<u64> {
    let packet = pulsebeam_core::packet::RtpPacket::parse(wire).ok()?;
    let id = packet
        .extensions()
        .ok()?
        .find(|element| element.id() == 1)?;
    let &[a, b, c, d, e, f, _] = id.value() else {
        return None;
    };
    Some(u64::from_be_bytes([0, 0, a, b, c, d, e, f]))
}

struct Lost {
    position: u64,
    rtx: (NonZeroU32, u16),
    attempts: usize,
}

#[derive(Clone, Debug)]
pub struct Report {
    pub position: u64,
    pub live: NonZeroU32,
    pub live_wire_timestamp: u32,
    pub repaired_timestamp: Option<u32>,
    pub dropped_repair: Option<(u64, NonZeroU32, u16)>,
    pub lost_attempts: usize,
    pub repair_attempts: usize,
    pub primary_bytes: usize,
    pub nack_reports: usize,
    pub opened_repair: Option<(NonZeroU32, u16)>,
    pub late_original_matches: Option<bool>,
    pub repair_offers: usize,
    pub late_original_offers: Option<usize>,
    pub dd_cursor_before_first_offer: Option<u64>,
    pub rtc_enqueues: usize,
    pub successor_before_repair: Option<u32>,
}

impl Report {
    fn new(position: u64, label: NonZeroU32, wire_timestamp: u32) -> Self {
        Report {
            position,
            live: label,
            live_wire_timestamp: wire_timestamp,
            repaired_timestamp: None,
            dropped_repair: None,
            lost_attempts: 0,
            repair_attempts: 0,
            primary_bytes: 0,
            nack_reports: 0,
            opened_repair: None,
            late_original_matches: None,
            repair_offers: 0,
            late_original_offers: None,
            dd_cursor_before_first_offer: None,
            rtc_enqueues: 0,
            successor_before_repair: None,
        }
    }
}

struct Fault {
    profile: Profile,
    edge: Edge,
    after: Option<u64>,
    interior: bool,
    previous: Option<(NonZeroU32, u32, u64)>,
    lost: Option<Lost>,
    target: Option<Target>,
}

struct Target {
    receiver: Option<SessionKey>,
    successor: Option<(SessionKey, u64, u32)>,
    held: Option<Vec<u8>>,
    primary_index: u64,
    repaired: Option<OwnedPacket>,
    report: Report,
}

pub fn arm(from: SocketAddr, to: SocketAddr, after: Option<u64>) {
    arm_media((from, to), Profile::Opus, after, false);
}

pub fn arm_h264(edge: Edge) {
    arm_media(edge, Profile::H264, None, false);
}

pub fn arm_av1(edge: Edge) {
    arm_media(edge, Profile::Av1, None, false);
}

pub fn arm_av1_interior(edge: Edge) {
    arm_media(edge, Profile::Av1, None, true);
}

fn arm_media(edge: Edge, profile: Profile, after: Option<u64>, interior: bool) {
    PROBE.with_borrow_mut(|probe| {
        *probe = Some(Fault {
            profile,
            edge,
            after,
            interior,
            previous: None,
            lost: None,
            target: None,
        });
    });
}

pub fn is_repaired_opus(payload: &[u8]) -> bool {
    PROBE
        .with_borrow(|probe| {
            probe
                .as_ref()?
                .target
                .as_ref()?
                .repaired
                .as_ref()
                .map(|image| image.payload() == payload)
        })
        .unwrap_or(false)
}

pub fn report() -> Option<Report> {
    PROBE.with_borrow(|probe| {
        let probe = probe.as_ref()?;
        let mut report = probe.target.as_ref()?.report.clone();
        if let Some(lost) = &probe.lost {
            report.dropped_repair = Some((lost.position, lost.rtx.0, lost.rtx.1));
            report.lost_attempts = lost.attempts;
        }
        Some(report)
    })
}

// Hold only the committed ciphertext. Return it to the same UDP socket
// after the receiver has authenticated the RTX, never to the decoder.
pub(crate) fn delayed_primary(edge: Edge) -> Option<Vec<u8>> {
    PROBE.with_borrow_mut(|probe| {
        let target = probe.as_mut().filter(|p| p.edge == edge)?.target.as_mut()?;
        target.report.opened_repair?;
        target.held.take()
    })
}

pub(crate) fn hold_primary(edge: Edge, bytes: &[u8], index: u64) -> bool {
    PROBE.with_borrow_mut(|probe| {
        let Some(probe) = probe.as_mut().filter(|p| p.edge == edge) else {
            return false;
        };
        let Ok(packet) = pulsebeam_core::packet::RtpPacket::parse(bytes) else {
            return false;
        };
        let Some(ssrc) = NonZeroU32::new(packet.ssrc()) else {
            return false;
        };
        let Some(position) = original_position(bytes) else {
            return false;
        };
        let [primary, rtx] = probe.profile.payload_types().unwrap();
        // A reordered full-ceiling PCM probe can arrive after switching to
        // encoded observation. That primary has no space for the RTX OSN.
        if packet.payload_type() == primary
            && bytes.len().saturating_add(2)
                <= pulsebeam_core::fabric::canonical::Budget::MAX.bytes()
            && probe.target.is_none()
            && probe.after.is_none_or(|after| position > after)
        {
            if probe.interior {
                let previous = probe.previous.replace((ssrc, packet.timestamp(), position));
                if packet.marker()
                    || !previous.is_some_and(|(stream, time, n)| {
                        stream == ssrc
                            && time == packet.timestamp()
                            && n.checked_add(1) == Some(position)
                    })
                {
                    return false;
                }
            }
            probe.target = Some(Target {
                receiver: None,
                successor: None,
                held: Some(bytes.to_vec()),
                primary_index: index,
                repaired: None,
                report: Report {
                    primary_bytes: bytes.len(),
                    ..Report::new(position, ssrc, packet.timestamp())
                },
            });
            return true;
        }
        if packet.payload_type() != rtx {
            return false;
        }
        if let Some(lost) = &mut probe.lost
            && lost.position == position
        {
            lost.attempts += 1;
            return false;
        }
        let Some(target) = probe
            .target
            .as_mut()
            .filter(|t| t.report.position == position)
        else {
            return false;
        };
        target.report.repair_attempts += 1;
        if probe.profile == Profile::Opus && probe.lost.is_none() {
            probe.lost = Some(Lost {
                position,
                rtx: (ssrc, packet.sequence()),
                attempts: 1,
            });
            probe.after = Some(position);
            probe.target = None;
            return true;
        }
        false
    })
}

pub(crate) fn nack(edge: Edge, ssrc: u32, index: u64) {
    PROBE.with_borrow_mut(|probe| {
        if let Some(target) = probe
            .as_mut()
            .filter(|p| p.edge == edge)
            .and_then(|p| p.target.as_mut())
            && target.report.live.get() == ssrc
            && target.primary_index == index
        {
            target.report.nack_reports += 1;
        }
    });
}

pub(crate) fn arrival(
    edge: Edge,
    key: SessionKey,
    ssrc: u32,
    tx: pulsebeam_core::fabric::canonical::Transmission,
    original: pulsebeam_core::fabric::canonical::Original<'_>,
) {
    PROBE.with_borrow_mut(|probe| {
        let Some(target) = probe
            .as_mut()
            .filter(|p| p.edge == edge && p.profile == original.profile)
            .and_then(|p| p.target.as_mut())
        else {
            return;
        };
        let Some(ssrc) = NonZeroU32::new(ssrc) else {
            return;
        };
        let position = original.position.get();
        if target.report.position != position {
            if ssrc == target.report.live
                && position > target.report.position
                && original.timestamp != target.report.live_wire_timestamp
                && target.report.opened_repair.is_none()
            {
                target.successor = Some((key, position, original.timestamp));
            }
            return;
        }
        assert_eq!(*target.receiver.get_or_insert(key), key);
        let [.., hi, lo] = target.primary_index.to_be_bytes();
        let primary_sequence = u16::from_be_bytes([hi, lo]);
        if let Some(osn) = tx.osn {
            assert_eq!(osn, primary_sequence);
            target.report.opened_repair = Some((ssrc, tx.sequence));
            target.report.repaired_timestamp = Some(original.timestamp);
            target.repaired = Some(original.copy_packet().unwrap());
        } else {
            assert_eq!(ssrc, target.report.live);
            assert_eq!(tx.sequence, primary_sequence);
            target.report.late_original_matches = Some(
                target
                    .repaired
                    .as_ref()
                    .is_some_and(|image| image.same_content(&original.copy_packet().unwrap())),
            );
        }
    });
}

pub(crate) fn admission(key: SessionKey, ssrc: u32, position: u64, admitted: bool) {
    PROBE.with_borrow_mut(|probe| {
        let Some(target) = probe.as_mut().and_then(|p| p.target.as_mut()) else {
            return;
        };
        let report = &mut target.report;
        if report.position != position || target.receiver != Some(key) {
            if admitted
                && report.live.get() == ssrc
                && report.opened_repair.is_none()
                && let Some((session, n, timestamp)) = target.successor
                && (session, n) == (key, position)
            {
                report.successor_before_repair.get_or_insert(timestamp);
            }
            return;
        }
        if report
            .opened_repair
            .is_some_and(|(alias, _)| alias.get() == ssrc)
        {
            report.repair_offers += usize::from(admitted);
        } else if report.live.get() == ssrc && report.late_original_matches.is_some() {
            *report.late_original_offers.get_or_insert(0) += usize::from(admitted);
        }
    });
}

pub(crate) fn dd_cursor_before_first_offer(position: u64, cursor: Option<u64>) {
    PROBE.with_borrow_mut(|probe| {
        if let Some(target) = probe
            .as_mut()
            .filter(|probe| probe.profile == Profile::Av1)
            .and_then(|probe| probe.target.as_mut())
            && target.report.position == position
        {
            target.report.dd_cursor_before_first_offer = cursor;
        }
    });
}

pub(crate) fn rtc_enqueued(packet: &crate::fabric::Packet) {
    if !packet.remote() || !matches!(packet.image.header().profile, Profile::Av1 | Profile::H264) {
        return;
    }
    let position = packet.position;
    let timestamp = packet.image.header().timestamp;
    PROBE.with_borrow_mut(|probe| {
        if let Some(target) = probe
            .as_mut()
            .filter(|probe| probe.profile == packet.image.header().profile)
            .and_then(|probe| probe.target.as_mut())
            && target.report.position == position
            && target.report.live_wire_timestamp == timestamp
        {
            target.report.rtc_enqueues += 1;
        }
    });
}
