use std::{cell::RefCell, net::SocketAddr, num::NonZeroU32};

use pulsebeam_core::fabric::{Profile, wan::MediaBinding};
use pulsebeam_link::{NetworkId, wan::Ecn};

use crate::cluster::fabric::topology::SessionKey;
use pulsebeam_core::fabric::OwnedPacket;

thread_local! {
    static AUDIO: RefCell<Option<AudioFault>> = const { RefCell::new(None) };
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
    profile: Profile,
    target: Option<Target>,
}

struct Lost {
    position: u64,
    rtx: (NonZeroU32, u16),
    attempts: usize,
}

struct Target {
    association: NetworkId,
    alias: NonZeroU32,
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
    pub primary_bytes: usize,
    pub nack_reports: usize,
    pub opened_repair: Option<(NonZeroU32, u16)>,
    pub late_original_matches: Option<bool>,
    pub repair_offers: usize,
    pub late_original_offers: Option<usize>,
    pub repair_admitted: bool,
    pub dd_cursor_before_first_offer: Option<u64>,
    pub rtc_enqueues: usize,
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
            repair_admitted: false,
            dd_cursor_before_first_offer: None,
            rtc_enqueues: 0,
        }
    }
}

struct AudioFault {
    edge: Edge,
    after: Option<u64>,
    lost: Option<Lost>,
    target: Option<AudioTarget>,
}

struct AudioTarget {
    receiver: Option<SessionKey>,
    held: Option<Vec<u8>>,
    primary_index: u64,
    repaired: Option<OwnedPacket>,
    report: Report,
}

pub fn arm(from: SocketAddr, to: SocketAddr, after: Option<u64>) {
    AUDIO.with_borrow_mut(|probe| {
        *probe = Some(AudioFault {
            edge: (from, to),
            after,
            lost: None,
            target: None,
        });
    });
}

pub fn is_repaired_opus(payload: &[u8]) -> bool {
    AUDIO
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

pub fn opus_report() -> Option<Report> {
    AUDIO.with_borrow(|probe| {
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
pub(crate) fn delayed_opus(edge: Edge) -> Option<Vec<u8>> {
    AUDIO.with_borrow_mut(|probe| {
        let target = probe.as_mut().filter(|p| p.edge == edge)?.target.as_mut()?;
        target.report.opened_repair?;
        target.held.take()
    })
}

pub(crate) fn hold_opus(edge: Edge, bytes: &[u8], index: u64) -> bool {
    AUDIO.with_borrow_mut(|probe| {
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
        let [primary, rtx] = Profile::Opus.payload_types().unwrap();
        // A reordered full-ceiling PCM probe can arrive after switching to
        // encoded observation. That primary has no space for the RTX OSN.
        if packet.payload_type() == primary
            && bytes.len().saturating_add(2)
                <= pulsebeam_core::fabric::canonical::Budget::MAX.bytes()
            && probe.target.is_none()
            && probe.after.is_none_or(|after| position > after)
        {
            probe.target = Some(AudioTarget {
                receiver: None,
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
        if probe.lost.is_none() {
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

pub(crate) fn opus_nack(edge: Edge, ssrc: u32, index: u64) {
    AUDIO.with_borrow_mut(|probe| {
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

pub(crate) fn opus_arrival(
    edge: Edge,
    key: SessionKey,
    ssrc: u32,
    tx: pulsebeam_core::fabric::canonical::Transmission,
    original: pulsebeam_core::fabric::canonical::Original<'_>,
) {
    AUDIO.with_borrow_mut(|probe| {
        let Some(target) = probe
            .as_mut()
            .filter(|p| p.edge == edge)
            .and_then(|p| p.target.as_mut())
            .filter(|t| t.report.position == original.position.get())
        else {
            return;
        };
        let Some(ssrc) = NonZeroU32::new(ssrc) else {
            return;
        };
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

pub(crate) fn opus_admission(key: SessionKey, ssrc: u32, position: u64, admitted: bool) {
    AUDIO.with_borrow_mut(|probe| {
        let Some(target) = probe
            .as_mut()
            .and_then(|p| p.target.as_mut())
            .filter(|t| t.receiver == Some(key) && t.report.position == position)
        else {
            return;
        };
        let report = &mut target.report;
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

pub fn arm_vp9(from: SocketAddr, to: SocketAddr) {
    PROBE.with_borrow_mut(|probe| {
        *probe = Some(Probe {
            from,
            to,
            profile: Profile::Vp9,
            target: None,
        });
    });
}

pub fn report() -> Option<Report> {
    PROBE.with_borrow(|probe| Some(probe.as_ref()?.target.as_ref()?.report.clone()))
}

pub(crate) fn active(from: SocketAddr, to: SocketAddr) -> bool {
    PROBE.with_borrow(|probe| {
        probe
            .as_ref()
            .is_some_and(|probe| probe.from == from && probe.to == to)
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
        if probe.target.is_none() {
            probe.target = Some(Target {
                association,
                alias,
                held: Some((bytes, ecn)),
                repaired_packet: None,
                report: Report::new(position, label, wire_timestamp),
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
