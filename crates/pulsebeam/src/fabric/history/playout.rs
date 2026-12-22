//! One endpoint timeline for overlapping full and temporal-base inputs.

use std::collections::VecDeque;

use pulsebeam_core::{dd::evidence::FrameProof, rtp_serial::extend_u16, rtp_window::Receipts};

use super::{Dd, Frontier, InputDomain, Packet};

// A standby may join after the last attachment. An exact unmodified
// template reference can corroborate a full-path repair, but cannot
// bootstrap a switch or qualify DD context on its own.
fn bare_reference(packet: &Packet) -> Option<pulsebeam_core::dd::MandatoryFields> {
    let raw = packet
        .image
        .extensions()
        .find(|ext| ext.kind == super::ExtensionKind::DependencyDescriptor)?
        .value;
    (raw.len() == pulsebeam_core::dd::MANDATORY_LEN).then_some(())?;
    pulsebeam_core::dd::read_mandatory(raw).ok()
}

#[derive(Clone)]
struct Picture {
    number: u16,
    timestamp: u32,
    offset: u64,
    end: bool,
    base: bool,
    template: u8,
    proof: Option<FrameProof>,
}

impl Picture {
    fn qualified(&self) -> bool {
        self.proof
            .as_ref()
            .is_some_and(|proof| !proof.is_contradicted())
    }

    fn same_base(&self, other: &Self) -> bool {
        self.base
            && self.qualified()
            && other.base
            && other.qualified()
            && self.number == other.number
            && self.timestamp == other.timestamp
    }

    fn paired(&self, other: &Self) -> bool {
        self.base
            && self.qualified()
            && !self.end
            && !other.end
            && self.number == other.number
            && self.template == other.template
            && self.timestamp == other.timestamp
            && self.offset == other.offset
            && (other.proof.is_none() || other.base && other.qualified())
    }
}

#[derive(Default)]
struct Head {
    position: Option<u64>,
    next_hop: Option<(pulsebeam_link::BindingId, u64)>,
    picture: Option<Picture>,
}

impl Head {
    fn advance(&mut self, packet: &Packet, dd: Option<&Dd>) {
        self.next_hop = packet.parent().and_then(|parent| {
            Some((parent.path.cutoff.id(), parent.hop_position.checked_add(1)?))
        });
        let previous = self.position.replace(packet.position);
        self.picture = dd
            .map(|dd| dd.qualified.descriptor.mandatory())
            .or_else(|| bare_reference(packet))
            .and_then(|descriptor| {
                let timestamp = packet.image.header().timestamp;
                let offset = if descriptor.start_of_frame {
                    0
                } else {
                    let last = self.picture.as_ref()?;
                    if last.end
                        || last.number != descriptor.frame_number
                        || last.timestamp != timestamp
                        || previous?.checked_add(1)? != packet.position
                    {
                        return None;
                    }
                    last.offset.checked_add(1)?
                };
                Some(Picture {
                    number: descriptor.frame_number,
                    timestamp,
                    offset,
                    end: descriptor.end_of_frame,
                    base: dd.is_some_and(|dd| {
                        let descriptor = &dd.qualified.descriptor;
                        descriptor.spatial_id() == 0 && descriptor.temporal_id() == 0
                    }),
                    template: descriptor.template_id,
                    proof: dd.map(|dd| dd.proof.clone()),
                })
            });
    }
}

pub(super) struct Playout {
    full: Head,
    base: Head,
    active: InputDomain,
    offered: Receipts<64>,
    holes: VecDeque<OutputGap>,
}

struct OutputGap {
    domain: InputDomain,
    missing: std::ops::Range<u64>,
    output: u64,
    frontier: Frontier,
    paired: Option<(u64, Picture)>,
}

impl OutputGap {
    fn resolve(&self, packet: &Packet) -> Option<u64> {
        let input = if packet.domain() == self.domain {
            packet.position
        } else {
            // Only the remainder of the very same base picture can bridge
            // inputs. The next picture can be at an unrelated position.
            let (first, picture) = self.paired.as_ref()?;
            let dd = bare_reference(packet)?;
            if !picture.qualified()
                || picture.number != dd.frame_number
                || picture.template != dd.template_id
                || dd.start_of_frame
                || packet.position != *first
                || picture.timestamp != packet.image.header().timestamp
            {
                return None;
            }
            self.missing.start
        };
        self.missing.contains(&input).then_some(())?;
        self.output
            .checked_add(input.checked_sub(self.missing.start)?)
    }
}

impl Default for Playout {
    fn default() -> Self {
        Self {
            full: Head::default(),
            base: Head::default(),
            active: InputDomain::Full,
            offered: Receipts::default(),
            holes: VecDeque::new(),
        }
    }
}

impl Playout {
    // The protected arm deliberately omits enhancement pictures. Do not
    // reserve receiver holes between complete base pictures sent back to
    // back on that arm. A missing hop or changed binding is not continuity.
    pub(super) fn consecutive_base(&self, packet: &Packet) -> bool {
        packet.domain() == InputDomain::Protected
            && packet.parent().is_some_and(|parent| {
                self.base.next_hop == Some((parent.path.cutoff.id(), parent.hop_position))
            })
            && self
                .base
                .picture
                .as_ref()
                .is_some_and(|picture| picture.end)
            && packet
                .image
                .dependencies()
                .is_ok_and(|dd| dd.bytes().first().is_some_and(|byte| byte & 0x80 != 0))
    }

    pub(super) fn admit(
        &mut self,
        packet: &Packet,
        dd: Option<&Dd>,
        frontier: &mut Frontier,
        late: bool,
    ) -> Option<u64> {
        if late {
            let (gap, position) = self
                .holes
                .iter()
                .rev()
                .find_map(|gap| Some((gap, gap.resolve(packet)?)))?;
            *frontier = (*frontier).min(gap.frontier);
            return self.offered.record(position).then_some(position);
        }
        let consecutive = self.consecutive_base(packet);
        let domain = packet.domain();
        let (head, other) = match domain {
            InputDomain::Full => (&mut self.full, &self.base),
            InputDomain::Protected => (&mut self.base, &self.full),
        };
        let previous = head.position;
        let prior = head.picture.clone();
        head.advance(packet, dd);
        let Some(last) = self.offered.highest() else {
            self.active = domain;
            self.offered.record(packet.position);
            return Some(packet.position);
        };
        let next = last.checked_add(1)?;
        let mut output = next;
        if domain != self.active {
            let incoming = head.picture.as_ref()?;
            let current = other.picture.as_ref()?;
            if !incoming.qualified() || !current.qualified() {
                return None;
            }
            if incoming.same_base(current) {
                if current.end || incoming.offset != current.offset.checked_add(1)? {
                    return None;
                }
            } else if !current.end
                || incoming.offset != 0
                || extend_u16(incoming.number, current.number.into()).ok()?
                    <= u64::from(current.number)
                || (!incoming.base
                    && !prior
                        .as_ref()
                        .is_some_and(|old| old.same_base(current) && old.end))
            {
                return None;
            }
        } else {
            let start = previous?.checked_add(1)?;
            let end = packet.position;
            if start < end && !consecutive {
                output = next.checked_add(end.checked_sub(start)?)?;
                let paired = prior.and_then(|old| {
                    let alternate = other.picture.as_ref()?;
                    old.paired(alternate).then_some(())?;
                    Some((other.position?.checked_add(1)?, old))
                });
                if self.holes.len() == super::super::REORDER_PACKETS {
                    self.holes.pop_front();
                }
                self.holes.push_back(OutputGap {
                    domain,
                    missing: start..end,
                    output: next,
                    frontier: *frontier,
                    paired,
                });
            }
        }
        self.active = domain;
        self.offered.record(output).then_some(output)
    }
}
