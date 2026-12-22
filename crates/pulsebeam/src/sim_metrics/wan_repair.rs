use std::{cell::RefCell, net::SocketAddr, num::NonZeroU32};

use pulsebeam_core::fabric::{Profile, wan::MediaBinding};
use pulsebeam_link::{NetworkId, wan::Ecn};

use pulsebeam_core::fabric::OwnedPacket;

thread_local! {
    static PROBE: RefCell<Option<Probe>> = const { RefCell::new(None) };
    static PROTECTED: RefCell<Option<ProtectedProbe>> = const { RefCell::new(None) };
}

type Edge = (SocketAddr, SocketAddr);

pub(crate) fn original_position(wire: &[u8]) -> Option<u64> {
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

struct ProtectedProbe {
    edges: [Edge; 2],
    target: Option<ProtectedReport>,
    networks: [Option<NetworkId>; 2],
    blocked: [Option<NonZeroU32>; 2],
    standby: Option<(NonZeroU32, u16)>,
    repaired: Option<OwnedPacket>,
}

#[derive(Clone, Copy, Debug)]
pub struct ProtectedReport {
    pub position: u64,
    pub full_position: u64,
    pub timestamp: u32,
    pub dropped_full: usize,
    pub dropped_protected: [usize; 2],
    pub independent_requested: bool,
    pub independent_offers: usize,
    pub repaired_timestamp: Option<u32>,
}

pub fn arm_protected_h264(primary: Edge, standby: Edge) {
    PROTECTED.with_borrow_mut(|probe| {
        *probe = Some(ProtectedProbe {
            edges: [primary, standby],
            target: None,
            networks: [None; 2],
            blocked: [None; 2],
            standby: None,
            repaired: None,
        });
    });
}

pub fn protected_report() -> Option<ProtectedReport> {
    PROTECTED.with_borrow(|probe| probe.as_ref()?.target)
}

pub(crate) fn protected_edge(peer: SocketAddr, local: SocketAddr) -> bool {
    PROTECTED.with_borrow(|probe| {
        probe
            .as_ref()
            .is_some_and(|probe| probe.edges.contains(&(peer, local)))
    })
}

pub(crate) fn select_protected_base(full_position: u64, position: u64, timestamp: u32) {
    PROTECTED.with_borrow_mut(|probe| {
        if let Some(probe) = probe {
            probe.target.get_or_insert(ProtectedReport {
                position,
                timestamp,
                full_position,
                dropped_full: 0,
                dropped_protected: [0; 2],
                independent_requested: false,
                independent_offers: 0,
                repaired_timestamp: None,
            });
        }
    });
}

pub(crate) fn protected_loss(
    edge: Edge,
    network: NetworkId,
    domain: crate::fabric::InputDomain,
    position: u64,
    timestamp: u32,
    pair: (NonZeroU32, NonZeroU32, u16),
) -> bool {
    use crate::fabric::InputDomain;
    PROTECTED.with_borrow_mut(|probe| {
        let Some(probe) = probe else {
            return false;
        };
        let Some(index) = probe.edges.iter().position(|&candidate| candidate == edge) else {
            return false;
        };
        let Some(target) = probe.target.as_mut().filter(|target| {
            target.timestamp == timestamp
                && position
                    == match domain {
                        InputDomain::Full => target.full_position,
                        InputDomain::Protected => target.position,
                    }
        }) else {
            return false;
        };
        if domain == InputDomain::Full {
            target.dropped_full += 1;
            probe.blocked[0] = Some(pair.1);
            return true;
        }
        probe.networks[index] = Some(network);
        if index == 0 {
            probe.blocked[1] = Some(pair.1);
        } else {
            probe.standby = Some((pair.0, pair.2));
        }
        target.dropped_protected[index] += 1;
        true
    })
}

pub(crate) fn block_protected_rtx(edge: Edge, alias: NonZeroU32, timestamp: u32) -> bool {
    PROTECTED.with_borrow(|probe| {
        probe.as_ref().is_some_and(|probe| {
            edge == probe.edges[0]
                && probe.blocked.contains(&Some(alias))
                && probe
                    .target
                    .is_some_and(|target| target.timestamp == timestamp)
        })
    })
}

pub(crate) fn protected_nack(edge: Edge, primary: NonZeroU32, index: u64) {
    let [.., hi, lo] = index.to_be_bytes();
    PROTECTED.with_borrow_mut(|probe| {
        if let Some(probe) = probe
            && edge == probe.edges[1]
            && probe.standby == Some((primary, u16::from_be_bytes([hi, lo])))
            && let Some(target) = &mut probe.target
        {
            target.independent_requested = true;
        }
    });
}

pub(crate) fn protected_rtx(
    network: NetworkId,
    primary: NonZeroU32,
    position: u64,
    packet: &OwnedPacket,
) {
    PROTECTED.with_borrow_mut(|probe| {
        if let Some(probe) = probe
            && probe.networks[1] == Some(network)
            && probe.standby.is_some_and(|(ssrc, _)| ssrc == primary)
            && let Some(target) = &mut probe.target
            && target.position == position
            && target.independent_requested
        {
            target.repaired_timestamp = Some(packet.header().timestamp);
            probe.repaired = Some(packet.clone());
        }
    });
}

struct Probe {
    from: SocketAddr,
    to: SocketAddr,
    after: Option<u64>,
    profile: Profile,
    lose_first_repair: bool,
    lost: Option<Lost>,
    target: Option<Target>,
}

struct Lost {
    position: u64,
    timestamp: u32,
    rtx: (NonZeroU32, u16),
    attempts: usize,
}

struct Target {
    association: NetworkId,
    alias: NonZeroU32,
    first_rtx: Option<u16>,
    held: Option<(Box<[u8]>, Option<Ecn>)>,
    repaired_packet: Option<OwnedPacket>,
    report: Report,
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
    pub opened_repair: Option<(NonZeroU32, u16)>,
    pub late_original_matches: Option<bool>,
    pub repair_offers: usize,
    pub late_original_offers: Option<usize>,
    pub repair_admitted: bool,
    pub dd_cursor_before_first_offer: Option<u64>,
    pub rtc_enqueues: usize,
}

pub fn arm(from: SocketAddr, to: SocketAddr, after: Option<u64>) {
    arm_probe(from, to, after, Profile::Opus, true);
}

pub fn arm_vp9(from: SocketAddr, to: SocketAddr) {
    arm_probe(from, to, None, Profile::Vp9, false);
}

fn arm_probe(
    from: SocketAddr,
    to: SocketAddr,
    after: Option<u64>,
    profile: Profile,
    lose_first_repair: bool,
) {
    PROBE.with_borrow_mut(|probe| {
        *probe = Some(Probe {
            from,
            to,
            after,
            profile,
            lose_first_repair,
            lost: None,
            target: None,
        });
    });
}

pub fn is_repaired_opus(payload: &[u8]) -> bool {
    PROBE.with_borrow(|probe| {
        probe
            .as_ref()
            .filter(|probe| probe.profile == Profile::Opus)
            .and_then(|probe| probe.target.as_ref())
            .and_then(|target| target.repaired_packet.as_ref())
            .is_some_and(|image| image.payload() == payload)
    })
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

pub(crate) fn active(from: SocketAddr, to: SocketAddr) -> bool {
    PROBE.with_borrow(|probe| {
        probe
            .as_ref()
            .is_some_and(|probe| probe.from == from && probe.to == to)
    })
}

// The Opus fixture advances its timestamp for each primary. Count on the
// sending side so network loss cannot hide a duplicate response.
pub(crate) fn submitted(from: SocketAddr, to: SocketAddr, bytes: &[u8]) {
    PROBE.with_borrow_mut(|probe| {
        let Some(probe) = probe.as_mut().filter(|p| p.from == from && p.to == to) else {
            return;
        };
        let [0x80 | 0x90, _, hi, lo, t0, t1, t2, t3, a, b, c, d, ..] = bytes else {
            return;
        };
        let alias = u32::from_be_bytes([*a, *b, *c, *d]);
        let timestamp = u32::from_be_bytes([*t0, *t1, *t2, *t3]);
        if let Some(lost) = &mut probe.lost
            && lost.rtx.0.get() == alias
            && lost.timestamp == timestamp
        {
            lost.attempts = lost.attempts.saturating_add(1);
        }
        if let Some(target) = &mut probe.target
            && alias == target.alias.get()
            && timestamp == target.report.live_wire_timestamp
        {
            target.report.repair_attempts = target.report.repair_attempts.saturating_add(1);
            target
                .first_rtx
                .get_or_insert_with(|| u16::from_be_bytes([*hi, *lo]));
        }
    });
}

pub(crate) fn drop_first_rtx(
    association: NetworkId,
    alias: NonZeroU32,
    sequence: u16,
    timestamp: u32,
) -> bool {
    PROBE.with_borrow_mut(|probe| {
        let Some(probe) = probe
            .as_mut()
            .filter(|p| p.lose_first_repair && p.lost.is_none())
        else {
            return false;
        };
        let Some(target) = &probe.target else {
            return false;
        };
        if target.association != association
            || target.alias != alias
            || target.report.live_wire_timestamp != timestamp
            || target.first_rtx != Some(sequence)
        {
            return false;
        }
        // A lost response ends this request. Exercise a fresh gap on the same
        // binding rather than expecting another RTX for this primary.
        probe.lost = Some(Lost {
            position: target.report.position,
            timestamp,
            rtx: (alias, sequence),
            attempts: target.report.repair_attempts,
        });
        probe.after = Some(target.report.position);
        probe.target = None;
        true
    })
}

pub(crate) fn filter(
    association: NetworkId,
    bytes: Box<[u8]>,
    ecn: Option<Ecn>,
    media_binding: MediaBinding,
    position: u64,
    wire_timestamp: u32,
    alias: NonZeroU32,
) -> Option<Box<[u8]>> {
    let label = media_binding.ssrc();
    PROBE.with_borrow_mut(|probe| {
        let Some(probe) = probe
            .as_mut()
            .filter(|probe| probe.profile == media_binding.profile())
        else {
            return Some(bytes);
        };
        if probe.target.is_none() && probe.after.is_none_or(|after| position > after) {
            probe.target = Some(Target {
                association,
                alias,
                first_rtx: None,
                held: Some((bytes, ecn)),
                repaired_packet: None,
                report: Report {
                    position,
                    live: label,
                    live_wire_timestamp: wire_timestamp,
                    repaired_timestamp: None,
                    dropped_repair: None,
                    lost_attempts: 0,
                    repair_attempts: 0,
                    opened_repair: None,
                    late_original_matches: None,
                    repair_offers: 0,
                    late_original_offers: None,
                    repair_admitted: false,
                    dd_cursor_before_first_offer: None,
                    rtc_enqueues: 0,
                },
            });
            return None;
        }
        Some(bytes)
    })
}

pub(crate) fn authenticated(
    association: NetworkId,
    media_binding: MediaBinding,
    position: u64,
    packet: &OwnedPacket,
    rtx: Option<&[u8]>,
) {
    PROBE.with_borrow_mut(|probe| {
        let Some(probe) = probe
            .as_mut()
            .filter(|probe| probe.profile == media_binding.profile())
        else {
            return;
        };
        let Some(target) = probe.target.as_mut() else {
            return;
        };
        if target.association != association || target.report.position != position {
            return;
        }
        if media_binding.ssrc() != target.report.live {
            return;
        }
        if let Some([_, _, hi, lo, _, _, _, _, a, b, c, d, ..]) = rtx {
            let Some(alias) = NonZeroU32::new(u32::from_be_bytes([*a, *b, *c, *d])) else {
                return;
            };
            if alias != target.alias {
                return;
            }
            target.report.opened_repair = Some((alias, u16::from_be_bytes([*hi, *lo])));
            target.report.repaired_timestamp = Some(packet.header().timestamp);
            target.repaired_packet = Some(packet.clone());
        } else {
            target.report.late_original_matches = Some(
                target
                    .repaired_packet
                    .as_ref()
                    .is_some_and(|image| image.same_content(packet)),
            );
        }
    });
}

pub(crate) fn release_original(association: NetworkId) -> Option<(Box<[u8]>, Option<Ecn>)> {
    PROBE.with_borrow_mut(|probe| {
        let probe = probe.as_mut()?;
        let target = probe.target.as_mut()?;
        target
            .report
            .opened_repair
            .filter(|_| target.association == association)?;
        target.held.take()
    })
}

pub(crate) fn dd_cursor_before_first_offer(position: u64, cursor: Option<u64>) {
    PROBE.with_borrow_mut(|probe| {
        if let Some(target) = probe
            .as_mut()
            .filter(|probe| probe.profile == Profile::Vp9)
            .and_then(|probe| probe.target.as_mut())
            && target.report.position == position
        {
            target.report.dd_cursor_before_first_offer = cursor;
        }
    });
}

pub(crate) fn rtc_enqueued(packet: &crate::fabric::Packet) {
    if packet.parent().is_none() || packet.image.header().profile != Profile::Vp9 {
        return;
    }
    super::record_routing_counter("fabric_rtp_vp9_wan_enqueued");
    let position = packet.position;
    let timestamp = packet.image.header().timestamp;
    PROBE.with_borrow_mut(|probe| {
        if let Some(target) = probe
            .as_mut()
            .filter(|probe| probe.profile == Profile::Vp9)
            .and_then(|probe| probe.target.as_mut())
            && target.report.position == position
            && target.report.live_wire_timestamp == timestamp
        {
            target.report.rtc_enqueues += 1;
        }
    });
}

pub(crate) fn actor_offer(packet: &crate::fabric::Packet, enqueued: usize) {
    let Some(parent) = packet.parent() else {
        return;
    };
    let ingress = parent.ingress;
    let profile = packet.image.header().profile;
    if parent.domain == crate::fabric::InputDomain::Protected {
        PROTECTED.with_borrow_mut(|probe| {
            if let Some(probe) = probe
                && probe.networks[1] == Some(ingress.association)
                && probe.networks[0] != probe.networks[1]
                && probe
                    .repaired
                    .as_ref()
                    .is_some_and(|image| std::ptr::eq(image.payload(), packet.image.payload()))
                && let Some(target) = &mut probe.target
                && target.position == packet.position
            {
                target.independent_offers += enqueued;
            }
        });
    }
    if profile == Profile::Vp9 && enqueued != 0 {
        super::record_routing_counter("fabric_network_vp9_branch_offer");
    }
    if profile == Profile::Opus && enqueued != 0 {
        super::record_routing_counter("fabric_network_opus_receive");
        if let Some(bytes) = packet.image.wan_received_bytes() {
            super::record_wan_opus_wire_bytes(usize::from(bytes.get()));
        }
    }
    admitted(packet, ingress.association, enqueued);
}

pub(crate) fn admitted(packet: &crate::fabric::Packet, association: NetworkId, enqueued: usize) {
    let profile = packet.image.header().profile;
    let position = packet.position;
    PROBE.with_borrow_mut(|probe| {
        let Some(target) = probe
            .as_mut()
            .filter(|probe| probe.profile == profile)
            .and_then(|probe| probe.target.as_mut())
        else {
            return;
        };
        if target.association != association || target.report.position != position {
            return;
        }
        if target
            .repaired_packet
            .as_ref()
            .is_some_and(|image| std::ptr::eq(image.payload(), packet.image.payload()))
        {
            target.report.repair_admitted = true;
            target.report.repair_offers = target.report.repair_offers.saturating_add(enqueued);
        } else if target.report.late_original_matches.is_some() {
            target.report.late_original_offers = Some(
                target
                    .report
                    .late_original_offers
                    .unwrap_or(0)
                    .saturating_add(enqueued),
            );
        }
    });
}
