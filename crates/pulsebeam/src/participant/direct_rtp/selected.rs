use pulsebeam_core::dd::{
    DecodeTargetIndication::NotPresent,
    TemplateDependencyStructure,
    evidence::{Decision, DecodeTarget, Enqueue, FilteredBranch, FrameStatus},
    output::Mode,
};
use pulsebeam_rtc::RtcConnection;
use pulsebeam_runtime::time::Instant;

use crate::{
    fabric::{Dd, Delivery},
    participant::Connection,
    route::fabric::RtpSourceEncoding,
    rtp::fabric_egress::{OutputEvidence, OutputLeg},
};

use super::{Match, scope};

pub(in crate::participant) struct Selector {
    pub(super) encoding: RtpSourceEncoding,
    active: Option<Selection>,
}

struct Selection {
    branch: FilteredBranch,
    origin: u64,
    final_spatial: Option<u8>,
    omitted: u64,
}

impl Selector {
    pub(in crate::participant) fn new(encoding: RtpSourceEncoding) -> Self {
        Self {
            encoding,
            active: None,
        }
    }
}

pub(super) struct Picture {
    pub(super) authority: std::num::NonZeroU64,
    pub(super) expires: Instant,
    remaining: usize,
    packets: Vec<Delivery>,
}

fn proved_dd(delivery: &Delivery) -> Option<&Dd> {
    delivery
        .dd
        .as_deref()
        .filter(|dd| !dd.proof.is_contradicted())
}

impl Picture {
    fn start(delivery: Delivery, leg: OutputLeg) -> Option<Self> {
        // The staged images are shared. Reserve their canonical byte lengths
        // per output, independently of RTC's final projected batch admission.
        let bytes = leg
            .max_wire_bytes
            .checked_mul(RtcConnection::MAX_RTP_ADMISSION_BATCH)?;
        Some(Self {
            authority: delivery.authority.id(),
            expires: delivery.packet.live_deadline()?,
            remaining: bytes.checked_sub(delivery.packet.image.rtp_plaintext_len())?,
            packets: vec![delivery],
        })
    }

    pub(super) fn live(&self, now: Instant, unix_now: u64) -> bool {
        now < self.expires
            && self
                .packets
                .first()
                .is_some_and(|first| first.authority.is_live_at(unix_now))
    }

    fn push(&mut self, packet: Delivery) -> bool {
        let Some(previous) = self.packets.last() else {
            return false;
        };
        let (Some(prior), Some(next)) = (proved_dd(previous), proved_dd(&packet)) else {
            return false;
        };
        if self.packets.len() == RtcConnection::MAX_RTP_ADMISSION_BATCH
            || packet.packet.position.checked_sub(1) != Some(previous.packet.position)
            || packet.packet.image.header().timestamp != previous.packet.image.header().timestamp
            || prior.qualified.structure_origin != next.qualified.structure_origin
            || if prior.frame == next.frame {
                prior.qualified.descriptor.end_of_frame || next.qualified.descriptor.start_of_frame
            } else {
                !prior.qualified.descriptor.end_of_frame
                    || !next.qualified.descriptor.start_of_frame
            }
        {
            return false;
        }
        let Some(expires) = packet.packet.live_deadline() else {
            return false;
        };
        let Some(remaining) = self
            .remaining
            .checked_sub(packet.packet.image.rtp_plaintext_len())
        else {
            return false;
        };
        self.remaining = remaining;
        self.expires = self.expires.min(expires);
        self.packets.push(packet);
        true
    }

    fn complete(&self) -> bool {
        self.packets.last().is_some_and(|last| {
            last.packet.image.header().marker
                && proved_dd(last).is_some_and(|dd| dd.qualified.descriptor.end_of_frame)
        })
    }

    fn project(
        &self,
        target: DecodeTarget,
        omitted: u64,
    ) -> Option<(Selection, Vec<(usize, u64)>)> {
        let first = proved_dd(self.packets.first()?)?;
        let structure = first.qualified.descriptor.attached_structure.as_deref()?;
        let mut selection = Selection {
            branch: FilteredBranch::new(target, true),
            origin: first.qualified.structure_origin,
            final_spatial: final_spatial(structure, target),
            omitted,
        };
        let mut projected = Vec::with_capacity(self.packets.len());
        for (index, packet) in self.packets.iter().enumerate() {
            let dd = proved_dd(packet)?;
            let position = packet.packet.position;
            match selection.branch.offer(
                position,
                FrameStatus::Resolved(dd.frame),
                Some(&dd.qualified),
                |_| true,
            ) {
                Decision::Entered if index == 0 => {
                    projected.push((index, position.checked_sub(selection.omitted)?));
                }
                Decision::Admitted if index > 0 => {
                    projected.push((index, position.checked_sub(selection.omitted)?));
                }
                Decision::Omitted if index > 0 => {
                    selection.omitted = selection.omitted.checked_add(1)?;
                }
                _ => return None,
            }
        }
        let (last, _) = *projected.last()?;
        let last = proved_dd(self.packets.get(last)?)?;
        if !last.qualified.descriptor.end_of_frame
            || selection.final_spatial.is_some_and(|spatial| {
                last.qualified.descriptor.frame_dependencies.spatial_id != spatial
            })
        {
            return None;
        }
        Some((selection, projected))
    }
}

pub(super) fn deliver(
    owner: &mut Connection,
    (leg, sender, authority): (OutputLeg, pulsebeam_rtc::SenderId, &Match),
    selector: &mut Selector,
    pictures: &mut std::collections::BTreeMap<pulsebeam_rtc::SenderId, Picture>,
    delivery: Delivery,
    now: Instant,
    unix_now: u64,
) {
    let mid = leg.mid;
    let scope = scope(authority.id());
    let publication = authority.grant().publication();
    let encoding = selector.encoding;
    let desired = owner
        .direct_selected_target(mid, publication, encoding)
        .and_then(DecodeTarget::new);
    let source_active = owner.direct_selected_active(mid, scope);
    let dd = proved_dd(&delivery);
    let starts = dd.zip(desired).is_some_and(|(dd, target)| {
        let descriptor = &dd.qualified.descriptor;
        descriptor.start_of_frame
            && descriptor.attached_structure.is_some()
            && descriptor.frame_dependencies.frame_diffs.is_empty()
            && descriptor
                .frame_dependencies
                .dtis
                .get(usize::from(target.index()))
                .is_some_and(|dti| *dti != NotPresent)
    });
    let wants_entry = desired.is_some_and(|target| {
        !source_active
            || selector.active.as_ref().is_none_or(|active| {
                active.branch.selected_target() != target
                    || active.branch.awaiting_entry()
                    || dd.is_some_and(|dd| dd.qualified.structure_origin != active.origin)
            })
    });
    let picture = pictures.get_mut(&sender);
    let belongs = picture
        .as_ref()
        .is_some_and(|entry| entry.authority == authority.id());
    if wants_entry && starts && (picture.is_none() || belongs) {
        let Some(start) = Picture::start(delivery, leg) else {
            return;
        };
        pictures.insert(sender, start);
    } else if belongs {
        let Some(entry) = picture else {
            return;
        };
        if desired.is_none() || !entry.push(delivery) {
            pictures.remove(&sender);
            authority.request_refresh();
            return;
        }
    } else {
        if wants_entry {
            authority.request_refresh();
        }
        let Some(active) = selector.active.as_mut().filter(|_| source_active) else {
            return;
        };
        let target = active.branch.selected_target().index();
        if !owner.direct_selected_allows(mid, publication, encoding, target, true) {
            // A policy pause intentionally omits only observed positions.
            // Never resume a dependent chain across that cut.
            active.branch.lose_context();
            if dd.is_some() {
                active.omitted = active.omitted.saturating_add(1);
            }
            return;
        }
        let Some(dd) = dd.filter(|dd| dd.qualified.structure_origin == active.origin) else {
            active.branch.lose_context();
            authority.request_refresh();
            return;
        };
        let packet = &delivery.packet;
        let image = packet.image.as_view();
        let Some(position) = packet.position.checked_sub(active.omitted) else {
            return;
        };
        let marker = active.final_spatial.map_or_else(
            || image.header().marker,
            |spatial| {
                dd.qualified.descriptor.end_of_frame
                    && dd.qualified.descriptor.frame_dependencies.spatial_id == spatial
            },
        );
        let verdict = active.branch.offer(
            packet.position,
            FrameStatus::Resolved(dd.frame),
            Some(&dd.qualified),
            |kind| {
                kind == Enqueue::Continue
                    && owner
                        .queue_bound_fabric_rtp(
                            mid,
                            scope,
                            (
                                packet.position,
                                &image,
                                evidence(&delivery, dd, target, position, marker, false),
                            ),
                            None,
                            now,
                        )
                        .is_ok()
            },
        );
        if verdict == Decision::Omitted {
            active.omitted = active.omitted.saturating_add(1);
        }
        return;
    }

    if !pictures.get(&sender).is_some_and(Picture::complete) {
        return;
    }
    let Some(entry) = pictures.remove(&sender) else {
        return;
    };
    let omitted = selector.active.as_ref().map_or(0, |active| active.omitted);
    let admission = (|| {
        // A template can change allocation while this picture is in flight.
        // No packets have been filtered yet. Project the complete entry once.
        let target = desired?;
        let (next, projected) = entry.project(target, omitted)?;
        let target = target.index();
        if !entry.live(now, unix_now)
            || entry
                .packets
                .iter()
                .any(|delivery| !delivery.packet.live(now))
        {
            return None;
        }
        let last = projected.last()?.0;
        let views: Vec<_> = projected
            .iter()
            .enumerate()
            .map(|(i, &(index, position))| {
                let delivery = entry.packets.get(index)?;
                let packet = &delivery.packet;
                let dd = proved_dd(delivery)?;
                let image = packet.image.as_view();
                Some((
                    packet.position,
                    image,
                    evidence(delivery, dd, target, position, index == last, i == 0),
                ))
            })
            .collect::<Option<_>>()?;
        owner
            .queue_direct_video_entry(mid, scope, views.into_iter(), now)
            .ok()?;
        owner.note_direct_video_entry(mid, publication, encoding, target);
        Some(next)
    })();
    if let Some(next) = admission {
        selector.active = Some(next);
    } else {
        authority.request_refresh();
    }
}

fn evidence(
    delivery: &Delivery,
    dd: &Dd,
    target: u8,
    position: u64,
    marker: bool,
    entry: bool,
) -> OutputEvidence {
    OutputEvidence {
        mode: Mode::Filtered(target),
        entry,
        reset_after: entry.then_some(delivery.packet.position),
        dd: Some((dd.frame, dd.qualified.clone())),
        output_position: position,
        marker,
        ingress: None,
        capture: None,
    }
}

fn final_spatial(structure: &TemplateDependencyStructure, target: DecodeTarget) -> Option<u8> {
    if structure
        .templates
        .iter()
        .any(|template| template.temporal_id != 0)
    {
        return None;
    }
    structure
        .templates
        .iter()
        .filter(|template| {
            template
                .dtis
                .get(usize::from(target.index()))
                .is_some_and(|&dti| dti != NotPresent)
        })
        .map(|template| template.spatial_id)
        .max()
}
