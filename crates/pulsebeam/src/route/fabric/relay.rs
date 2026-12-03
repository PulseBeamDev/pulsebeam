#[cfg(test)]
use pulsebeam_core::fabric::wan::OmissionRun;
use pulsebeam_runtime::time::Instant;

use super::CompiledLiveRelay;
#[cfg(test)]
use super::{LiveNetworkChild, LiveNextHop, local::Offers};
use crate::{link::wan_host::WanTx, route::NodeRouteAddress};

pub(crate) use pulsebeam_fabric::wan::relay::{BaseProjection, SendProjection};

pub(crate) type LiveRelays = pulsebeam_fabric::wan::relay::LiveRelays<NodeRouteAddress, WanTx>;

#[derive(Clone, Debug)]
pub(crate) struct RepairLookup<R> {
    pub(crate) route: R,
    pub(crate) branch: std::num::NonZeroU64,
    pub(crate) request: super::local::RepairRequest,
}

pub(crate) type PublisherRepairLookup = RepairLookup<super::CompiledPublisherSend>;

#[derive(Debug)]
pub(crate) enum PeerRepairLookup {
    Publisher(PublisherRepairLookup),
    Media(MediaRepairLookup),
    Refresh(MediaRepairLookup),
}

#[derive(Clone, Debug)]
pub(crate) struct MediaRepairLookup {
    pub(crate) parent: MediaRepairParent,
    pub(crate) position: u64,
}

#[derive(Clone, Debug)]
pub(crate) enum MediaRepairParent {
    Relay(CompiledLiveRelay),
    Publisher(super::CompiledPublisherSend),
}

impl MediaRepairParent {
    pub(crate) fn shard(&self) -> crate::id::ShardId {
        match self {
            Self::Relay(route) => route.input.destination.shard(),
            Self::Publisher(route) => route.shard,
        }
    }
}

impl PeerRepairLookup {
    pub(crate) fn shard(&self) -> crate::id::ShardId {
        match self {
            Self::Publisher(lookup) => lookup.route.shard,
            Self::Media(lookup) | Self::Refresh(lookup) => lookup.parent.shard(),
        }
    }
}

#[derive(Debug)]
pub(crate) struct LocatedRepair {
    pub(crate) lookup: Box<PeerRepairLookup>,
    pub(crate) sequence: u64,
    pub(crate) expires: Instant,
}

#[derive(Debug)]
pub(crate) struct PeerRepairHandoff {
    pub(crate) located: LocatedRepair,
    pub(crate) tx: WanTx,
}

#[cfg(test)]
mod tests {
    use std::num::{NonZeroU32, NonZeroU64, NonZeroUsize};

    use pulsebeam_core::{
        dd::{
            DecodeTargetIndication::{NotPresent, Switch},
            DependencyDescriptor, DependencyDescriptorWriter, FrameDependencyTemplate, MAX_DD_LEN,
            TemplateDependencyStructure,
            evidence::DecodeTarget,
        },
        fabric::{Extension, ExtensionKind, FabricPacket, Header, Profile, wan::Window},
    };
    use pulsebeam_fabric::distribution::Subscriber;
    use pulsebeam_link::{FabricIngress, FabricPurpose, NodeRouteKey};

    use super::*;
    use crate::{
        entity::{ConnectionId, TrackKind},
        id::ShardId,
        link::wan_host::SendFixture,
        route::{
            RouteId,
            fabric::{
                local::{Emission, SourceFanout, ViewerDemand},
                target_demand::{MAX_LEASE, Projection, Update, VersionedUpdate},
            },
        },
    };

    #[test]
    fn wan_projection_flushes_unproved_or_oversized_runs() {
        use pulsebeam_core::{
            dd::{
                DecodeTargetIndication::NotPresent,
                DependencyDescriptor, FrameDependencyTemplate,
                evidence::{FrameStatus, ProjectionEvidence, Qualified, TargetSet},
            },
            fabric::MAX_WAN_RTP_BYTES,
        };
        use pulsebeam_fabric::{
            media::dependency::BasePacket,
            wan::live::{LiveAdmissions, LiveWork, MAX_AGE, Transit},
        };
        let now = Instant::now();
        let dd = ExtensionKind::DependencyDescriptor;
        let window = Window::new(Profile::Vp9, 0, 1, NonZeroU32::MIN, dd.bit()).unwrap();
        let (mut fixture, _, tx) =
            SendFixture::with_capacity(window, now + MAX_AGE, NonZeroUsize::new(4).unwrap());
        let proof = ProjectionEvidence::new(
            &Qualified {
                descriptor: DependencyDescriptor {
                    frame_dependencies: FrameDependencyTemplate {
                        dtis: [NotPresent].into_iter().collect(),
                        ..Default::default()
                    },
                    ..Default::default()
                },
                active_targets: 1,
                structure_origin: 90,
                structure_sequence: 91,
                target_chains: Default::default(),
            },
            FrameStatus::Resolved(10),
        )
        .unwrap();
        let demand = |attachment| {
            Projection::targets(
                pulsebeam_core::dd::evidence::ProjectionContext {
                    active_targets: 1,
                    attachment,
                },
                TargetSet::new(1).unwrap(),
            )
        };
        let requested = demand(90);
        let mut projection = SendProjection::default();
        let mut admissions = LiveAdmissions::default();
        let mut offer = |position, excluded: bool, length, requested| {
            let packet = FabricPacket::new(
                Header {
                    profile: Profile::Vp9,
                    marker: true,
                    sequence: u32::try_from(position).unwrap(),
                    timestamp: 9000,
                },
                &[Extension {
                    kind: dd,
                    value: &[0xc0, 0, 0],
                }],
                vec![1; length].into_boxed_slice(),
            )
            .unwrap();
            let work = LiveWork::new(position, position, now, packet.remaining_hops()).unwrap();
            let transit = Transit {
                work,
                packet: packet.arrival_view(packet.remaining_hops()).unwrap(),
                projection: excluded.then_some(proof),
                h264_base: BasePacket::Unknown,
                ready_at: None,
                sender_ntp: None,
            };
            let mut report = Offers::default();
            projection.offer(now, &tx, &mut admissions, requested, &transit, &mut report);
            report
        };
        offer(100, false, 100, requested);
        offer(101, true, 100, requested);
        offer(101, true, 100, requested);
        assert_eq!(fixture.take(), Some((100, None)));
        assert_eq!(fixture.take(), None);
        assert_eq!(offer(102, false, 100, requested).omitted, 1);
        assert_eq!(fixture.take(), Some((102, OmissionRun::new(1))));

        offer(103, true, 100, requested);
        assert_eq!(offer(105, false, 100, requested).omitted, 0);
        assert_eq!(fixture.take(), Some((103, None)));
        assert_eq!(fixture.take(), Some((105, None)));

        offer(106, true, 100, requested);
        assert_eq!(
            offer(107, false, MAX_WAN_RTP_BYTES - 20, requested).omitted,
            0
        );
        assert_eq!(fixture.take(), Some((106, None)));
        assert_eq!(fixture.take(), Some((107, None)));

        offer(108, true, 100, requested);
        assert_eq!(offer(109, false, 100, None).omitted, 0);
        assert_eq!(fixture.take(), Some((108, None)));
        assert_eq!(fixture.take(), Some((109, None)));
        assert_eq!(fixture.take(), None);

        for position in 110..114 {
            assert_eq!(offer(position, false, 100, requested).enqueued, 1);
        }
        offer(114, true, 100, requested);
        let saturated = offer(115, false, 100, requested);
        assert_eq!(saturated.omitted, 0);
        assert_eq!(saturated.enqueued, 0);
        for position in 110..114 {
            assert_eq!(fixture.take(), Some((position, None)));
        }
        offer(116, false, 100, requested);
        assert_eq!(fixture.take(), Some((116, None)));

        offer(117, true, 100, requested);
        assert_eq!(offer(118, false, 100, demand(91)).omitted, 1);
        assert_eq!(fixture.take(), Some((118, OmissionRun::new(1))));
        assert_eq!(fixture.take(), None);

        offer(119, true, 100, demand(91));
        assert_eq!(offer(120, false, 100, demand(92)).omitted, 0);
        assert_eq!(fixture.take(), Some((119, None)));
        assert_eq!(fixture.take(), Some((120, None)));
    }

    #[test]
    fn sibling_demand_changes_one_shared_egress_and_cannot_cross_attachment_replacement() {
        let _rng = pulsebeam_runtime::rand::seeded_rng(1);
        let now = Instant::now();
        let dd = ExtensionKind::DependencyDescriptor;
        let emission = Emission::new(Profile::Vp9, &[dd]).unwrap();
        let window = Window::new(Profile::Vp9, 0, 1, NonZeroU32::MIN, dd.bit()).unwrap();
        let (mut wire, peer, tx) =
            SendFixture::with_capacity(window, now + MAX_LEASE * 2, NonZeroUsize::new(4).unwrap());
        let address = NodeRouteAddress::new(RouteId::new(ShardId::new(0), 1), 1);
        let original = CompiledLiveRelay {
            input: LiveNetworkChild {
                ingress: FabricIngress {
                    association: peer,
                    key: NodeRouteKey::from_bytes([0, 0, 0, 2]),
                    purpose: FabricPurpose::Live,
                },
                destination: address,
                publication: ConnectionId::from_bytes([7; 16])
                    .fixture_publication(TrackKind::Video, "camera"),
                incarnation: NonZeroU64::MIN,
                major: pulsebeam_core::fabric::MAJOR,
                revision: 0,
                sequence_anchor: 100,
                emission,
                window: Some(window),
            },
            next: LiveNextHop {
                peer,
                key: NodeRouteKey::from_bytes(window.ssrc().get().to_be_bytes()),
            },
            tx,
        };
        let mut alternate = original.clone();
        alternate.input.ingress.key = NodeRouteKey::from_bytes([0, 0, 0, 3]);
        let mut relays = LiveRelays::default();
        assert!(relays.install(now, original.clone()));
        assert!(relays.install(now, alternate.clone()));

        let mut fanout = SourceFanout::new(emission);
        let mut branch = |target| {
            fanout
                .install_filtered_branch(
                    Subscriber::allocate(),
                    emission,
                    DecodeTarget::new(target).unwrap(),
                )
                .unwrap()
        };
        let low = branch(0);
        let high = branch(1);
        let mut writer = DependencyDescriptorWriter::new();
        let base = FrameDependencyTemplate {
            dtis: [Switch, Switch].into_iter().collect(),
            ..Default::default()
        };
        let enhancement = FrameDependencyTemplate {
            temporal_id: 1,
            dtis: [NotPresent, Switch].into_iter().collect(),
            ..Default::default()
        };
        let mut ingest =
            |fanout: &mut SourceFanout, position: u16, offset, attach: bool, upper: bool| {
                let descriptor = DependencyDescriptor {
                    start_of_frame: true,
                    end_of_frame: true,
                    template_id: offset + u8::from(upper),
                    frame_number: position,
                    attached_structure: attach.then(|| {
                        Box::new(TemplateDependencyStructure {
                            template_id_offset: offset,
                            decode_target_count: 2,
                            templates: [base.clone(), enhancement.clone()].into_iter().collect(),
                            ..Default::default()
                        })
                    }),
                    frame_dependencies: if upper {
                        enhancement.clone()
                    } else {
                        base.clone()
                    },
                    ..Default::default()
                };
                let mut raw = [0; MAX_DD_LEN];
                let len = writer.write(&descriptor, &mut raw).unwrap();
                let packet = FabricPacket::new(
                    Header {
                        profile: Profile::Vp9,
                        marker: true,
                        sequence: position.into(),
                        timestamp: u32::from(position) * 3000,
                    },
                    &[Extension {
                        kind: dd,
                        value: &raw[..len],
                    }],
                    Box::from(&b"opaque"[..]),
                )
                .unwrap();
                fanout
                    .publish(now, now, position.into(), packet, None)
                    .unwrap();
            };
        let offer = |relays: &mut LiveRelays, input, fanout: &SourceFanout, position| {
            let mut report = Offers::default();
            relays.offer(
                now,
                input,
                fanout.transit(position, 2).unwrap(),
                &mut report,
                || {},
            );
            report
        };
        let requested =
            |fanout: &SourceFanout| fanout.viewer_projection(|_, _| ViewerDemand::Include);
        let lease = |generation, projection| VersionedUpdate {
            generation: NonZeroU64::new(generation).unwrap(),
            update: Update::Lease {
                projection,
                expires: now + MAX_LEASE,
            },
        };

        ingest(&mut fanout, 100, 5, true, false);
        let Some(Projection::Targets { context, targets }) = requested(&fanout) else {
            panic!("two installed siblings must request targets");
        };
        assert_eq!((context.attachment, targets.mask()), (100, 0b11));
        assert_eq!(offer(&mut relays, original.input, &fanout, 100).enqueued, 1);
        assert_eq!(
            offer(&mut relays, alternate.input, &fanout, 100).duplicates,
            1
        );
        assert_eq!(wire.take(), Some((100, None)));
        assert_eq!(
            wire.take(),
            None,
            "converging paths must not add a second copy"
        );
        relays.retire(&alternate);
        assert!(relays.apply_demand(now, &original, lease(1, requested(&fanout).unwrap())));
        ingest(&mut fanout, 101, 5, false, true);
        assert_eq!(offer(&mut relays, original.input, &fanout, 101).enqueued, 1);
        assert_eq!(
            wire.take(),
            Some((101, None)),
            "the upper sibling still needs this frame"
        );

        assert!(fanout.retire_branch(high));
        let base_request = requested(&fanout).unwrap();
        let Projection::Targets { targets, .. } = base_request else {
            panic!("expected base demand")
        };
        assert_eq!(targets.mask(), 0b01);
        assert!(relays.apply_demand(now, &original, lease(2, base_request)));
        assert!(!relays.apply_demand(now, &original, lease(1, Projection::Whole)));
        ingest(&mut fanout, 102, 5, false, true);
        assert_eq!(offer(&mut relays, original.input, &fanout, 102).enqueued, 0);
        ingest(&mut fanout, 103, 5, false, false);
        let carrier = offer(&mut relays, original.input, &fanout, 103);
        assert_eq!((carrier.enqueued, carrier.omitted), (1, 1));
        assert_eq!(wire.take(), Some((103, OmissionRun::new(1))));
        assert_eq!(wire.take(), None);

        // A different DD attachment cannot use a lease for the previous structure.
        ingest(&mut fanout, 104, 8, true, false);
        assert_eq!(offer(&mut relays, original.input, &fanout, 104).enqueued, 1);
        ingest(&mut fanout, 105, 8, false, true);
        assert_eq!(offer(&mut relays, original.input, &fanout, 105).enqueued, 1);
        assert_eq!(wire.take(), Some((104, None)));
        assert_eq!(wire.take(), Some((105, None)));
        let replacement_request = requested(&fanout).unwrap();
        let Projection::Targets { context, .. } = replacement_request else {
            panic!("expected replacement demand")
        };
        assert_eq!(context.attachment, 104);
        assert!(relays.apply_demand(now, &original, lease(3, replacement_request)));

        let mut replacement = original.clone();
        replacement.tx = wire.replacement(peer, &original.tx);
        assert!(relays.install(now, replacement.clone()));
        assert!(!relays.apply_demand(now, &original, lease(4, replacement_request)));
        relays.retire(&original);
        assert!(relays.has_live_path(&replacement, now));
        ingest(&mut fanout, 106, 8, false, true);
        assert_eq!(
            offer(&mut relays, replacement.input, &fanout, 106).enqueued,
            1
        );
        assert_eq!(
            wire.take(),
            Some((106, None)),
            "replacement starts without old demand"
        );
        assert!(relays.apply_demand(now, &replacement, lease(1, replacement_request)));
        assert!(fanout.retire_branch(low));
        assert_eq!(requested(&fanout), None);
        assert!(relays.apply_demand(
            now,
            &replacement,
            VersionedUpdate {
                generation: NonZeroU64::new(2).unwrap(),
                update: Update::Withdraw,
            }
        ));
        assert!(!relays.apply_demand(now, &replacement, lease(1, replacement_request)));
        ingest(&mut fanout, 107, 8, false, true);
        assert_eq!(
            offer(&mut relays, replacement.input, &fanout, 107).enqueued,
            1
        );
        assert_eq!(wire.take(), Some((107, None)));
        assert_eq!(wire.take(), None);
    }
}
