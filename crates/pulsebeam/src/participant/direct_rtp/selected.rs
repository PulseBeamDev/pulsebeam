use pulsebeam_core::dd::{
    DecodeTargetIndication::NotPresent,
    evidence::{Decision, DecodeTarget, Enqueue, FilteredBranch, FrameStatus, ProjectionContext},
    output::Mode,
};
use pulsebeam_rtc::RtcConnection;
use pulsebeam_runtime::time::Instant;

use crate::{
    fabric::RtpSourceEncoding,
    fabric::{Dd, Delivery, final_spatial},
    participant::Connection,
    rtp::fabric_egress::{Compaction, OutputEvidence},
};

use super::{Match, Output, VideoOutput, admit_channel, scope};

pub(in crate::participant) struct Selector {
    // A Link source already identifies one encoding across its SSRC windows.
    pub(in crate::participant) encoding: Option<RtpSourceEncoding>,
    active: Option<Selection>,
    spatial_start: Option<Instant>,
    // Fabric selectors are already scoped to one installation. Only
    // legacy Link inputs also multiplex parent windows within that scope.
    context: Option<(Option<pulsebeam_link::BindingId>, ProjectionContext)>,
}

struct Selection {
    branch: FilteredBranch,
    origin: u64,
    final_spatial: Option<u8>,
    positions: Compaction,
}
impl Selection {
    fn offer(
        &mut self,
        delivery: &Delivery,
        dd: &Dd,
        enqueue: impl FnOnce(Enqueue, u64) -> bool,
    ) -> Option<(Decision, u64)> {
        let position = self.positions.project(delivery.projected)?;
        let decision = self.branch.offer(
            delivery.packet.position,
            FrameStatus::Resolved(dd.frame),
            Some(&dd.qualified),
            |kind| enqueue(kind, position),
        );
        if decision == Decision::Omitted {
            self.positions = self.positions.skip(1)?;
        }
        Some((decision, position))
    }
}

impl Selector {
    pub(in crate::participant) fn new(encoding: Option<RtpSourceEncoding>) -> Self {
        Self {
            encoding,
            active: None,
            spatial_start: None,
            context: None,
        }
    }

    pub(in crate::participant) fn measuring_spatial(&self, now: Instant) -> bool {
        // Leave room for the next allocator pass and its entry picture.
        let window = crate::rtp::monitor::FABRIC_SAMPLE_WINDOW
            .saturating_add(std::time::Duration::from_millis(500));
        self.spatial_start
            .is_some_and(|start| now.saturating_duration_since(start) < window)
    }

    pub(super) fn lose_context(&mut self) {
        if let Some(active) = &mut self.active {
            active.branch.lose_context();
        }
    }

    pub(in crate::participant) fn demand(
        &self,
        desired: DecodeTarget,
        allowed: Option<u32>,
    ) -> crate::fabric::target_demand::Viewer {
        use crate::fabric::target_demand::{Projection, Viewer};
        let Some((parent, context)) = self.context else {
            return Viewer::WHOLE;
        };
        let incumbent = self
            .active
            .as_ref()
            .filter(|active| !active.branch.awaiting_entry())
            .map(|active| active.branch.selected_target());
        Viewer {
            parent,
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
        if last.packet.image.header().marker || !last.packet.remote() {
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
            match selection.offer(packet, dd, |_, _| true)? {
                (Decision::Entered, position) if index == 0 => projected.push((index, position)),
                (Decision::Admitted, position) if index > 0 => projected.push((index, position)),
                (Decision::Omitted, _) if index > 0 => {}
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
) -> Option<Delivery> {
    let sender = output.key();
    let scope = scope(authority.id());
    let publication = authority.grant().publication();
    let encoding = selector.encoding;
    let desired = owner
        .direct_selected_target(sender, publication, encoding)
        .and_then(DecodeTarget::new);
    let (source_active, limit) = match output {
        Output::Media { mid, sender, .. } => {
            let leg = owner.direct_sender(*mid, *sender)?;
            (
                owner.direct_selected_active(*mid, scope),
                leg.max_wire_bytes,
            )
        }
        Output::Sctp { writer, projection } => (projection.active(scope), writer.packet_budget()),
    };
    let dd = proved_dd(&delivery);
    if let Some(dd) = dd
        && (delivery.packet.remote() || authority.grant().cutoff().demand().is_some())
    {
        let input = delivery
            .packet
            .parent()
            .map(|parent| parent.path.cutoff.id());
        if authority.profile() == pulsebeam_core::fabric::Profile::Av1
            && authority.grant().cutoff().is_import()
            && dd
                .qualified
                .descriptor
                .attached_structure
                .as_ref()
                .is_some_and(|s| s.spatial_layer_count() > 1)
        {
            selector.spatial_start.get_or_insert(now);
        }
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
        let start = Picture::start(delivery, limit)?;
        pictures.insert(sender, start);
    } else if belongs {
        let entry = picture?;
        // A complete entry is waiting for writer capacity, not another fragment.
        if desired.is_some_and(|target| entry.complete(target)) {
            return Some(delivery);
        }
        if desired.is_none() || !entry.push(delivery) {
            pictures.remove(&sender);
            authority.request_loss();
            return None;
        }
    } else {
        if wants_entry {
            authority.request_direct_entry();
        }
        let active = selector.active.as_mut().filter(|_| source_active)?;
        let target = active.branch.selected_target().index();
        if active.branch.awaiting_entry()
            || !owner.direct_selected_allows(sender, publication, encoding, target, true)
        {
            // During a policy pause or refresh, omit only observed,
            // qualified positions. Only a complete entry can resume.
            active.branch.lose_context();
            if dd.is_some()
                && let Some(next) = active.positions.skip(1)
            {
                active.positions = next;
            }
            return None;
        }
        let Some(dd) = dd.filter(|dd| dd.qualified.structure_origin == active.origin) else {
            active.branch.lose_context();
            authority.request_loss();
            return None;
        };
        let image = delivery.packet.image.as_view();
        let marker = active.final_spatial.map_or_else(
            || image.header().marker,
            |spatial| {
                dd.qualified.descriptor.end_of_frame
                    && dd.qualified.descriptor.frame_dependencies.spatial_id == spatial
            },
        );
        active.offer(&delivery, dd, |kind, position| {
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
        });
        return None;
    }

    if let Some(entry) = pictures.get(&sender)
        && !retry_entry(owner, output, selector, entry, now, unix_now)
    {
        pictures.remove(&sender);
    }
    None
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
                        Some((packet.position, &packet.image, evidence))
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

#[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
async fn one_publication_projects_independent_targets_across_wrap() {
    use crate::{
        entity::ConnectionId,
        fabric::Emission,
        fabric::subscriber::Subscriber,
        fabric::{self, Packet},
    };
    use pulsebeam_core::{
        dd::{
            DecodeTargetIndication::{NotPresent, Switch},
            DependencyDescriptor, DependencyDescriptorWriter, FrameDependencyTemplate, MAX_DD_LEN,
            TemplateDependencyStructure,
        },
        fabric::{Extension, ExtensionKind, Header, OwnedPacket, Profile},
        identity::TrackKind,
    };
    for profile in [Profile::H264, Profile::Vp8, Profile::Vp9, Profile::Av1] {
        let spatial = matches!(profile, Profile::Vp9 | Profile::Av1);
        let timestamp = |seq: u32| {
            let picture = if spatial && seq == 102 {
                1
            } else {
                seq.saturating_sub(100)
            };
            9000_u32.saturating_add(picture.saturating_mul(3000))
        };
        let emission = Emission::new(profile, &[ExtensionKind::DependencyDescriptor]).unwrap();
        let publication =
            crate::entity::fixture_publication(ConnectionId::new(), TrackKind::Video, "targets");
        let (control, actor, driver) = fabric::Control::fixture(publication);
        let mut service = pulsebeam_runtime::rt::ManagedService::without_socket(driver);
        let publisher = actor.publisher(emission, None).unwrap();
        let [mut whole, mut low, mut high] = [(); 3].map(|()| {
            let receiver = ConnectionId::new();
            let (sink, sub) = control.subscriber(receiver, None).unwrap();
            control
                .try_install(
                    &publisher.source(),
                    &sink,
                    Subscriber::new(receiver, publication),
                )
                .unwrap();
            sub
        });
        let templates = [[Switch, Switch], [Switch, NotPresent], [NotPresent, Switch]]
            .into_iter()
            .enumerate()
            .map(|(index, dtis)| FrameDependencyTemplate {
                spatial_id: u8::from(spatial && index == 2),
                temporal_id: if spatial {
                    u8::from(index == 1)
                } else {
                    u8::try_from(index).unwrap()
                },
                dtis: dtis.into_iter().collect(),
                ..Default::default()
            })
            .collect::<Vec<_>>();
        let now = Instant::now();
        let mut writer = DependencyDescriptorWriter::new();
        let mut images = Vec::new();
        for (seq, index) in (100_u32..).zip([0, 1, 2, 0]) {
            let dd = DependencyDescriptor {
                start_of_frame: true,
                end_of_frame: true,
                template_id: u8::try_from(index).unwrap(),
                frame_number: (u16::MAX - 1)
                    .wrapping_add(u16::try_from(seq.saturating_sub(100)).unwrap()),
                frame_dependencies: templates[index].clone(),
                attached_structure: (seq == 100).then(|| {
                    Box::new(TemplateDependencyStructure {
                        decode_target_count: 2,
                        templates: templates.iter().cloned().collect(),
                        ..Default::default()
                    })
                }),
                ..Default::default()
            };
            let mut raw = [0; MAX_DD_LEN];
            let len = writer.write(&dd, &mut raw).unwrap();
            let image = OwnedPacket::new(
                Header {
                    profile,
                    marker: !spatial || seq != 101,
                    position: seq.into(),
                    timestamp: timestamp(seq),
                },
                &[Extension {
                    kind: ExtensionKind::DependencyDescriptor,
                    value: &raw[..len],
                }],
                bytes::Bytes::from_static(b"opaque"),
            )
            .unwrap();
            images.push(std::sync::Arc::new(Packet::local(image, seq.into(), now)));
        }
        for index in [0, 2, 2, 1, 3] {
            publisher.publish(images[index].clone());
            fabric::turn(&mut service);
        }
        for image in &images {
            let delivery = whole.try_receive().unwrap();
            assert!(std::sync::Arc::ptr_eq(&delivery.packet, image));
            assert_eq!(delivery.projected, image.position);
        }
        assert!(whole.try_receive().is_none());

        for (sub, target, expected) in [
            (&mut low, 0, [100, 101, 103]),
            (&mut high, 1, [100, 102, 103]),
        ] {
            let start = Picture::start(sub.try_receive().unwrap(), 1200).unwrap();
            let (mut selected, entry) = start
                .project(DecodeTarget::new(target).unwrap(), Compaction::default())
                .unwrap();
            assert_eq!(entry, [(0, 100)]);
            let mut emitted = vec![(100, 100)];
            while let Some(delivery) = sub.try_receive() {
                let dd = proved_dd(&delivery).unwrap();
                let sequence = delivery.packet.position;
                assert_eq!(
                    dd.frame,
                    u64::from(u16::MAX - 1).saturating_add(sequence.saturating_sub(100))
                );
                assert_eq!(
                    dd.qualified.descriptor.frame_dependencies.spatial_id,
                    u8::from(spatial && sequence == 102)
                );
                selected
                    .offer(&delivery, dd, |kind, position| {
                        assert_eq!(kind, Enqueue::Continue);
                        emitted.push((sequence, position));
                        true
                    })
                    .unwrap();
            }
            assert_eq!(emitted, expected.into_iter().zip(100..).collect::<Vec<_>>());
        }
    }
}

#[test]
fn wan_av1_entry_waits_for_the_selected_picture_end() {
    use crate::{
        entity::ConnectionId,
        fabric::Emission,
        fabric::subscriber::Subscriber,
        fabric::{self, Packet, Parent},
    };
    use pulsebeam_core::{
        dd::{
            DecodeTargetIndication::{NotPresent, Switch},
            DependencyDescriptor, DependencyDescriptorWriter, FrameDependencyTemplate,
            TemplateDependencyStructure,
        },
        fabric::{Extension, ExtensionKind, Header, OwnedPacket, Profile, wan::MediaBinding},
        identity::TrackKind,
    };
    use pulsebeam_link::LinkControl;

    let publication =
        crate::entity::fixture_publication(ConnectionId::new(), TrackKind::Video, "layers");
    let mut control = fabric::Control::new();
    let mut spawned = control.capture_publication_actor();
    let kind = ExtensionKind::DependencyDescriptor;
    let import = fabric::Import::new(
        &control,
        publication,
        Emission::new(Profile::Av1, &[kind])
            .unwrap()
            .with_required_av1_dd()
            .unwrap(),
        std::num::NonZeroU64::MIN,
        None,
    )
    .unwrap();
    let publisher = import.publisher();
    let mut service =
        pulsebeam_runtime::rt::ManagedService::without_socket(spawned.try_recv().unwrap());
    let receiver = ConnectionId::new();
    let (sink, mut sub) = control.subscriber(receiver, None).unwrap();
    let _binding = control
        .try_install(
            &publisher.source(),
            &sink,
            Subscriber::new(receiver, publication),
        )
        .unwrap();
    let mut link = LinkControl::new().unwrap();
    let media_binding =
        MediaBinding::new(Profile::Av1, 1, std::num::NonZeroU32::MIN, kind.bit()).unwrap();
    let association = link.reserve_network_id().unwrap();
    let cutoff = link.reserve_wan_binding(association).unwrap();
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
                profile: Profile::Av1,
                marker: index == 1,
                position: sequence.into(),
                timestamp: 9000,
            },
            &[Extension {
                kind,
                value: &raw[..size],
            }],
            bytes::Bytes::from_static(&[1]),
        )
        .unwrap();
        publisher.publish(
            Packet::imported(
                packet,
                sequence.into(),
                now,
                Parent {
                    hop_position: 0,
                    domain: crate::fabric::InputDomain::Full,
                    ingress: pulsebeam_link::FabricIngress {
                        association,
                        key: pulsebeam_link::NodeRouteKey::from_bytes(
                            media_binding.ssrc().get().to_be_bytes(),
                        ),
                    },
                    media_binding,
                    path: crate::link::wan_host::ReceiveGate::fixture(cutoff.clone()),
                    expires: now + crate::fabric::MAX_AGE,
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
