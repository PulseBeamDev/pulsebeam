use pulsebeam_core::dd::{
    DecodeTargetIndication::NotPresent,
    evidence::{Decision, DecodeTarget, Enqueue, FilteredBranch, FrameStatus, ProjectionContext},
    output::Mode,
};
use pulsebeam_rtc::RtcConnection;
use pulsebeam_runtime::time::Instant;

use crate::{
    fabric::{Dd, Delivery, final_spatial},
    participant::Connection,
    route::fabric::RtpSourceEncoding,
    rtp::fabric_egress::{Compaction, OutputEvidence},
};

use super::{Match, Output, VideoOutput, admit_channel, scope};

pub(in crate::participant) struct Selector {
    // A Link source already identifies one encoding across its SSRC windows.
    pub(super) encoding: Option<RtpSourceEncoding>,
    active: Option<Selection>,
    context: Option<(pulsebeam_link::BindingId, ProjectionContext)>,
}

struct Selection {
    branch: FilteredBranch,
    origin: u64,
    final_spatial: Option<u8>,
    positions: Compaction,
}

impl Selector {
    pub(in crate::participant) fn new(encoding: Option<RtpSourceEncoding>) -> Self {
        Self {
            encoding,
            active: None,
            context: None,
        }
    }

    pub(in crate::participant) fn demand(
        &self,
        desired: DecodeTarget,
        allowed: Option<u32>,
    ) -> crate::route::fabric::target_demand::Viewer {
        use crate::route::fabric::target_demand::{Projection, Viewer};
        let Some((parent, context)) = self.context else {
            return Viewer::WHOLE;
        };
        let incumbent = self
            .active
            .as_ref()
            .filter(|active| !active.branch.awaiting_entry())
            .map(|active| active.branch.selected_target());
        Viewer {
            parent: Some(parent),
            projection: Projection::viewer(context, desired, incumbent, allowed),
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
    fn start(delivery: Delivery, limit: usize) -> Option<Self> {
        // The staged images are shared. Reserve their canonical byte lengths
        // per output, independently of RTC's final projected batch admission.
        let bytes = limit.checked_mul(RtcConnection::MAX_RTP_ADMISSION_BATCH)?;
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

    fn complete(&self, target: DecodeTarget) -> bool {
        let Some(last) = self.packets.last() else {
            return false;
        };
        let Some(dd) = proved_dd(last) else {
            return false;
        };
        if !dd.qualified.descriptor.end_of_frame {
            return false;
        }
        // Only a projected hop can omit the layer carrying the source marker.
        // Local publishers must finish the entire picture before a switch.
        if last.packet.image.header().marker || last.packet.parent().is_none() {
            return last.packet.image.header().marker;
        }
        self.packets
            .first()
            .and_then(proved_dd)
            .and_then(|first| first.qualified.descriptor.attached_structure.as_deref())
            .and_then(|structure| final_spatial(structure, target.index()))
            == Some(dd.qualified.descriptor.frame_dependencies.spatial_id)
    }

    fn project(
        &self,
        target: DecodeTarget,
        positions: Compaction,
    ) -> Option<(Selection, Vec<(usize, u64)>)> {
        let first = proved_dd(self.packets.first()?)?;
        let structure = first.qualified.descriptor.attached_structure.as_deref()?;
        let mut selection = Selection {
            branch: FilteredBranch::new(target, true),
            origin: first.qualified.structure_origin,
            final_spatial: final_spatial(structure, target.index()),
            positions,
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
                    projected.push((index, selection.positions.project(packet.projected)?));
                }
                Decision::Admitted if index > 0 => {
                    projected.push((index, selection.positions.project(packet.projected)?));
                }
                Decision::Omitted if index > 0 => {
                    selection.positions = selection.positions.skip(1)?;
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
    (output, authority): (&mut Output, &Match),
    selector: &mut Selector,
    pictures: &mut std::collections::BTreeMap<VideoOutput, Picture>,
    delivery: Delivery,
    now: Instant,
    unix_now: u64,
) {
    let sender = output.key();
    let scope = scope(authority.id());
    let publication = authority.grant().publication();
    let encoding = selector.encoding;
    let desired = owner
        .direct_selected_target(sender, publication, encoding)
        .and_then(DecodeTarget::new);
    let (source_active, limit) = match output {
        Output::Media { mid, sender, .. } => {
            let Some(leg) = owner.direct_sender(*mid, *sender) else {
                return;
            };
            (
                owner.direct_selected_active(*mid, scope),
                leg.max_wire_bytes,
            )
        }
        Output::Sctp { writer, projection } => (projection.active(scope), writer.packet_budget()),
    };
    let dd = proved_dd(&delivery);
    if let Some(dd) = dd
        && let Some(parent) = delivery.packet.parent()
    {
        let input = parent.path.cutoff.id();
        let attachment = dd.qualified.structure_sequence;
        let attached = attachment == delivery.packet.position
            || selector.context.is_some_and(|(previous, context)| {
                previous == input && context.attachment == attachment
            });
        selector.context = attached.then_some((
            input,
            ProjectionContext {
                attachment,
                active_targets: dd.qualified.active_targets,
            },
        ));
    }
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
        let Some(start) = Picture::start(delivery, limit) else {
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
        if !owner.direct_selected_allows(sender, publication, encoding, target, true) {
            // A policy pause intentionally omits only observed positions.
            // Never resume a dependent chain across that cut.
            active.branch.lose_context();
            if dd.is_some()
                && let Some(next) = active.positions.skip(1)
            {
                active.positions = next;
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
        let Some(position) = active.positions.project(delivery.projected) else {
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
                    && output
                        .admit(
                            owner,
                            &delivery,
                            evidence(&delivery, dd, target, position, marker, false),
                            now,
                            unix_now,
                        )
                        .is_ok()
            },
        );
        if verdict == Decision::Omitted
            && let Some(next) = active.positions.skip(1)
        {
            active.positions = next;
        }
        return;
    }

    if let Some(entry) = pictures.get(&sender)
        && !retry_entry(owner, output, selector, entry, now, unix_now)
    {
        pictures.remove(&sender);
    }
}

// Keep only the original images while blocked. Recheck the target and rebuild
// the proposal on progress, since the incumbent can advance in the meantime.
pub(super) fn retry_entry(
    owner: &mut Connection,
    output: &mut Output,
    selector: &mut Selector,
    entry: &Picture,
    now: Instant,
    unix_now: u64,
) -> bool {
    let Some(first) = entry.packets.first() else {
        return false;
    };
    let authority = &first.authority;
    let sender = output.key();
    let encoding = selector.encoding;
    let publication = authority.grant().publication();
    let scope = scope(authority.id());
    let Some(target) = owner
        .direct_selected_target(sender, publication, encoding)
        .and_then(DecodeTarget::new)
    else {
        return false;
    };
    if !entry.complete(target) {
        return true;
    }
    let mut blocked = false;
    let positions = selector
        .active
        .as_ref()
        .map(|active| active.positions)
        .unwrap_or_default();
    let admission = (|| {
        // A template can change allocation while this picture is in flight.
        // No packets have been filtered yet. Project the complete entry once.
        let (next, projected) = entry.project(target, positions)?;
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
        let candidates = projected.iter().enumerate().map(|(i, &(index, position))| {
            let delivery = entry.packets.get(index)?;
            let dd = proved_dd(delivery)?;
            Some((
                delivery,
                evidence(delivery, dd, target, position, index == last, i == 0),
            ))
        });
        match output {
            Output::Media { mid, parents, .. } => {
                let views = candidates
                    .map(|candidate| {
                        let (delivery, mut evidence) = candidate?;
                        let packet = &delivery.packet;
                        parents.qualify(packet, &mut evidence)?;
                        Some((packet.position, packet.image.as_view(), evidence))
                    })
                    .collect::<Option<Vec<_>>>()?;
                owner
                    .queue_direct_video_entry(*mid, scope, views.into_iter(), now)
                    .ok()?;
                #[cfg(feature = "sim")]
                for (index, _) in &projected {
                    if let Some(delivery) = entry.packets.get(*index) {
                        crate::sim_metrics::wan_repair::rtc_enqueued(&delivery.packet);
                    }
                }
            }
            Output::Sctp { writer, projection } => {
                let mut staged = projection.clone();
                let mut batch = writer.batch();
                for candidate in candidates {
                    let (delivery, evidence) = candidate?;
                    admit_channel(&mut staged, delivery, evidence, now, unix_now, |packet| {
                        batch.push(packet)
                    })
                    .ok()?;
                }
                let parents = projected
                    .iter()
                    .map_while(|(index, _)| entry.packets.get(*index))
                    .map(|delivery| delivery.packet.as_ref());
                match owner.submit_channel_entry(authority, batch, parents, now) {
                    Ok(()) => *projection = staged,
                    Err((0, pulsebeam_rtc::WriteError::WouldBlock)) => {
                        blocked = true;
                        return None;
                    }
                    Err((0, _)) => return None,
                    Err(_) => {
                        // A committed prefix cannot be recalled. Burn the remaining
                        // positions and require a new independent entry.
                        *projection = staged;
                        selector.active = None;
                        return None;
                    }
                }
            }
        }
        owner.note_direct_video_entry(sender, publication, encoding, target);
        Some(next)
    })();
    if let Some(next) = admission {
        selector.active = Some(next);
    } else if !blocked {
        authority.request_refresh();
    }
    blocked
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

#[test]
fn wan_vp9_entry_waits_for_the_selected_picture_end() {
    use crate::{
        entity::ConnectionId,
        fabric::{self, Packet, Parent},
        route::fabric::{local::Emission, subscriber::Subscriber},
    };
    use pulsebeam_core::{
        dd::{
            DecodeTargetIndication::{NotPresent, Switch},
            DependencyDescriptor, DependencyDescriptorWriter, FrameDependencyTemplate,
            TemplateDependencyStructure,
        },
        fabric::{Extension, ExtensionKind, Header, OwnedPacket, Profile, wan::Window},
        identity::TrackKind,
    };
    use pulsebeam_link::{DeliveryTag, Destination, LinkControl, LinkTime};

    let publication = ConnectionId::new().fixture_publication(TrackKind::Video, "layers");
    let (control, actor, driver) = fabric::Control::fixture(publication);
    let mut service = pulsebeam_runtime::rt::ManagedService::without_socket(driver);
    let kind = ExtensionKind::DependencyDescriptor;
    let publisher = actor
        .publisher(Emission::new(Profile::Vp9, &[kind]).unwrap(), None, None)
        .unwrap();
    let receiver = ConnectionId::new();
    let (sink, mut sub) = control.subscriber(receiver, None).unwrap();
    let _binding = control
        .try_install(
            &publisher.source(),
            &sink,
            Subscriber::new(receiver, publication),
        )
        .unwrap();
    let mut link = LinkControl::<()>::new(|| LinkTime::from_nanos(0)).unwrap();
    let (port, _inbox) = link.create_port().unwrap();
    let (_, tx) = link
        .bind_send(Destination {
            port,
            tag: DeliveryTag::from_raw(1),
        })
        .unwrap();
    let window = Window::new(Profile::Vp9, 0, 1, std::num::NonZeroU32::MIN, kind.bit()).unwrap();
    let association = link.reserve_network_id().unwrap();
    let base = FrameDependencyTemplate {
        dtis: [Switch, Switch].into_iter().collect(),
        ..Default::default()
    };
    let upper = FrameDependencyTemplate {
        spatial_id: 1,
        dtis: [NotPresent, Switch].into_iter().collect(),
        frame_diffs: [1].into_iter().collect(),
        ..Default::default()
    };
    let structure = TemplateDependencyStructure {
        decode_target_count: 2,
        templates: [base.clone(), upper.clone()].into_iter().collect(),
        ..Default::default()
    };
    let now = Instant::now();
    let mut writer = DependencyDescriptorWriter::new();
    let mut receive = |index, frame_dependencies| {
        let sequence = 100 + u32::from(index);
        let mut raw = [0; pulsebeam_core::dd::MAX_DD_LEN];
        let size = writer
            .write(
                &DependencyDescriptor {
                    start_of_frame: true,
                    end_of_frame: true,
                    template_id: index,
                    frame_number: 10 + u16::from(index),
                    attached_structure: (index == 0).then(|| Box::new(structure.clone())),
                    frame_dependencies,
                    ..Default::default()
                },
                &mut raw,
            )
            .unwrap();
        let packet = OwnedPacket::new(
            Header {
                profile: Profile::Vp9,
                marker: index == 1,
                sequence,
                timestamp: 9000,
            },
            &[Extension {
                kind,
                value: &raw[..size],
            }],
            std::sync::Arc::<[u8]>::from([1]),
        )
        .unwrap();
        publisher.publish(
            Packet::imported(
                packet,
                sequence.into(),
                now,
                Parent {
                    domain: crate::fabric::InputDomain::Full,
                    ingress: pulsebeam_link::FabricIngress {
                        association,
                        key: pulsebeam_link::NodeRouteKey::from_bytes(
                            window.ssrc().get().to_be_bytes(),
                        ),
                        purpose: pulsebeam_link::FabricPurpose::Live,
                    },
                    window,
                    path: crate::link::wan_host::ReceiveGate::fixture(tx.cutoff().unwrap()),
                    expires: now + crate::route::fabric::local::MAX_AGE,
                    capture: None,
                },
            )
            .into(),
        );
        fabric::turn(&mut service);
        sub.try_receive().unwrap()
    };
    let low = DecodeTarget::new(0).unwrap();
    let high = DecodeTarget::new(1).unwrap();
    let mut picture = Picture::start(receive(0, base), 1200).unwrap();
    assert!(picture.complete(low));
    assert_eq!(
        picture.project(low, Compaction::default()).unwrap().1,
        [(0, 100)]
    );
    assert!(!picture.complete(high));
    assert!(picture.push(receive(1, upper)));
    assert!(picture.complete(high));
    assert_eq!(
        picture.project(high, Compaction::default()).unwrap().1,
        [(0, 100), (1, 101)]
    );
    assert_eq!(
        picture.project(low, Compaction::default()).unwrap().1,
        [(0, 100)]
    );
}
