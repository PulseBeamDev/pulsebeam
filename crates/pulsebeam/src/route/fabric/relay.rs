use pulsebeam_core::{dd::evidence::ProjectionEvidence, fabric::wan::OmissionRun};
use pulsebeam_runtime::time::Instant;

use super::local::{BasePacket, LiveWork, MAX_BRANCHES, Offers, OwnedPacket, Transit};
use super::target_demand::Projection;
use super::{CompiledLiveRelay, LiveAdmissions, LiveNetworkChild, LiveNextHop};
use crate::{link::wan_host::WanTx, route::NodeRouteAddress};

/// Branch admission belongs to the downstream key, not to a particular input path.
#[derive(Default)]
pub(crate) struct LiveRelays {
    branches: Vec<Branch>,
}

pub(crate) fn offer_live_network(
    admissions: &mut LiveAdmissions,
    tx: &WanTx,
    expires_at: Instant,
    transit: &Transit<'_>,
    now: Instant,
) -> Option<super::LiveOffer> {
    let sequence = transit.work.sequence();
    let deadline = expires_at.min(transit.work.expires_at());
    if deadline <= now || !tx.covers(sequence) {
        return None;
    }
    Some(transit.work.enqueue(now, admissions, || {
        tx.try_send(now, deadline, sequence, transit.packet.clone().into_owned())
    }))
}

#[derive(Default)]
pub(crate) struct BaseProjection {
    through: Option<u64>,
    omitted: u8,
}

impl BaseProjection {
    fn observe(&mut self, position: u64, packet: BasePacket) -> Option<OmissionRun> {
        if self.through.is_some_and(|through| position <= through) {
            return None;
        }
        if self.through.and_then(|through| through.checked_add(1)) != Some(position) {
            self.omitted = 0;
        }
        self.through = Some(position);
        match packet {
            BasePacket::Base => OmissionRun::new(std::mem::take(&mut self.omitted)),
            BasePacket::Enhancement => {
                self.omitted = self.omitted.saturating_add(1).min(OmissionRun::MAX);
                None
            }
            BasePacket::Unknown => {
                self.omitted = 0;
                None
            }
        }
    }

    pub(crate) fn offer(
        &mut self,
        now: Instant,
        tx: &WanTx,
        admissions: &mut LiveAdmissions,
        transit: &Transit<'_>,
        report: &mut Offers,
    ) {
        let position = transit.work.sequence();
        if !tx.covers(position) {
            return;
        }
        let omitted = self.observe(position, transit.h264_base);
        tracing::trace!(target: "pulsebeam_protection", position, timestamp = transit.packet.header().timestamp, packet = ?transit.h264_base, ?omitted, "protected publisher classification");
        if transit.h264_base != BasePacket::Base {
            return;
        }
        let deadline = tx.expires().min(transit.work.expires_at());
        if now >= deadline {
            return;
        }
        #[cfg(feature = "sim")]
        if transit.packet.header().marker {
            crate::sim_metrics::wan_repair::select_protected_base(
                position,
                transit.packet.header().timestamp,
            );
        }
        let omitted =
            omitted.filter(|&run| tx.accommodates_omission(position, &transit.packet, run));
        report.record(transit.work.enqueue(now, admissions, || {
            tx.try_send_projected(
                now,
                deadline,
                position,
                transit.packet.clone().into_owned(),
                omitted,
            )
        }));
    }
}

#[cfg(test)]
#[test]
fn base_projection_only_proves_consecutive_known_enhancements() {
    use BasePacket::{Base, Enhancement, Unknown};
    let mut projection = BaseProjection::default();
    assert_eq!(projection.observe(10, Base), None);
    assert_eq!(projection.observe(11, Enhancement), None);
    assert_eq!(projection.observe(12, Enhancement), None);
    assert_eq!(projection.observe(13, Base), OmissionRun::new(2));
    assert_eq!(projection.observe(14, Unknown), None);
    assert_eq!(projection.observe(14, Enhancement), None);
    assert_eq!(projection.observe(15, Base), None);
    assert_eq!(projection.observe(16, Enhancement), None);
    assert_eq!(projection.observe(18, Base), None);
    assert_eq!(projection.observe(19, Enhancement), None);
    assert_eq!(projection.observe(20, Unknown), None);
    assert_eq!(projection.observe(21, Enhancement), None);
    assert_eq!(projection.observe(22, Base), OmissionRun::new(1));
}

/// One outbound window's tentative exclusions. Keep originals until the
/// carrier can take the proof, so a gap, update or oversized packet can fall
/// back to ordinary forwarding without turning an omission into false loss.
#[derive(Default)]
pub(crate) struct SendProjection {
    through: Option<u64>,
    pending: Vec<PendingExclusion>,
}

struct PendingExclusion {
    work: LiveWork,
    packet: OwnedPacket,
    proof: ProjectionEvidence,
}

fn excludes(requested: Option<Projection>, proof: ProjectionEvidence) -> bool {
    match requested {
        Some(Projection::Targets { context, targets }) => proof.excludes(context, targets),
        _ => false,
    }
}

impl SendProjection {
    pub(crate) fn offer(
        &mut self,
        now: Instant,
        tx: &WanTx,
        admissions: &mut LiveAdmissions,
        requested: Option<Projection>,
        transit: &Transit<'_>,
        report: &mut Offers,
    ) {
        let position = transit.work.sequence();
        let expires = tx.expires();
        if now >= expires || !tx.is_live() || !tx.covers(position) {
            return;
        }
        let fresh = self.through.is_none_or(|previous| position > previous);
        if !fresh
            && self
                .pending
                .iter()
                .any(|pending| pending.work.sequence() == position)
        {
            return;
        }
        let continues = fresh
            && self.through.and_then(|last| last.checked_add(1)) == Some(position)
            && self.pending.iter().all(|pending| {
                now < pending.work.expires_at() && excludes(requested, pending.proof)
            });
        if !continues && fresh {
            self.flush(now, tx, admissions, report);
        }
        if fresh {
            self.through = Some(position);
        }
        let exclusion = transit
            .projection
            .filter(|&proof| excludes(requested, proof));
        let deadline = expires.min(transit.work.expires_at());
        // An omission must be proved by a later packet in this same window.
        if fresh
            && let Some(proof) = exclusion
            && position.checked_add(1).is_some_and(|next| tx.covers(next))
            && deadline > now
            && self.pending.len() < usize::from(OmissionRun::MAX)
        {
            self.pending.push(PendingExclusion {
                work: transit.work,
                packet: transit.packet.clone().into_owned(),
                proof,
            });
            return;
        }
        if continues
            && let Some(run) = u8::try_from(self.pending.len())
                .ok()
                .and_then(OmissionRun::new)
            && deadline > now
            && tx.accommodates_omission(position, &transit.packet, run)
        {
            let result = transit.work.enqueue(now, admissions, || {
                tx.try_send_projected(
                    now,
                    deadline,
                    position,
                    transit.packet.clone().into_owned(),
                    Some(run),
                )
            });
            if result == super::LiveOffer::Enqueued {
                report.omitted = report.omitted.saturating_add(self.pending.len());
                self.pending.clear();
                report.record(result);
                return;
            }
        }
        if fresh {
            self.flush(now, tx, admissions, report);
        }
        if let Some(result) = offer_live_network(admissions, tx, expires, transit, now) {
            report.record(result);
        }
    }

    fn flush(
        &mut self,
        now: Instant,
        tx: &WanTx,
        admissions: &mut LiveAdmissions,
        report: &mut Offers,
    ) {
        for PendingExclusion { work, packet, .. } in self.pending.drain(..) {
            let deadline = tx.expires().min(work.expires_at());
            if now < deadline {
                report.record(work.enqueue(now, admissions, || {
                    tx.try_send(now, deadline, work.sequence(), packet)
                }));
            }
        }
    }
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

#[derive(Debug)]
pub(crate) struct LocatedRepair {
    pub(crate) lookup: Box<MediaRepairLookup>,
    pub(crate) sequence: u64,
    pub(crate) expires: Instant,
}

#[derive(Debug)]
pub(crate) struct PeerRepairHandoff {
    pub(crate) located: LocatedRepair,
    pub(crate) tx: WanTx,
}

struct Branch {
    next: LiveNextHop,
    paths: Vec<CompiledLiveRelay>,
    admissions: LiveAdmissions,
    projection: Option<RelayProjection>,
}

struct RelayProjection {
    input: LiveNetworkChild,
    tx: WanTx,
    demand: super::target_demand::Demand,
    buffer: SendProjection,
}

impl RelayProjection {
    fn matches(&self, path: &CompiledLiveRelay) -> bool {
        self.input == path.input && self.tx == path.tx
    }
}

impl LiveRelays {
    pub(crate) fn install(&mut self, now: Instant, relay: CompiledLiveRelay) -> bool {
        if relay.tx.expires() <= now || !relay.tx.is_live() {
            return false;
        }
        let existing = self
            .branches
            .iter()
            .position(|branch| branch.next == relay.next);
        for branch in &mut self.branches {
            branch.paths.retain(|path| path.tx.expires() > now);
            if branch
                .projection
                .as_ref()
                .is_some_and(|projection| now >= projection.tx.expires())
            {
                branch.projection = None;
            }
        }
        if let Some(index) = existing
            && let Some(branch) = self.branches.get_mut(index)
            && let Some(path) = branch
                .paths
                .iter_mut()
                .find(|path| path.input == relay.input)
        {
            if path.tx != relay.tx
                && branch
                    .projection
                    .as_ref()
                    .is_some_and(|projection| projection.matches(path))
            {
                branch.projection = None;
            }
            *path = relay;
            return true;
        }
        let paths = self.branches.iter().fold(0_usize, |sum, branch| {
            sum.saturating_add(branch.paths.len())
        });
        if paths >= MAX_BRANCHES {
            return false;
        }
        if let Some(index) = existing {
            let Some(branch) = self.branches.get_mut(index) else {
                return false;
            };
            branch.paths.push(relay);
        } else {
            if self.branches.len() >= MAX_BRANCHES {
                return false;
            }
            self.branches.push(Branch {
                next: relay.next,
                paths: vec![relay],
                admissions: LiveAdmissions::default(),
                projection: None,
            });
        }
        true
    }

    pub(crate) fn retire(&mut self, relay: &CompiledLiveRelay) {
        if let Some(branch) = self
            .branches
            .iter_mut()
            .find(|branch| branch.next == relay.next)
        {
            branch
                .paths
                .retain(|path| path.input != relay.input || path.tx != relay.tx);
            if branch
                .projection
                .as_ref()
                .is_some_and(|projection| projection.matches(relay))
            {
                branch.projection = None;
            }
        }
    }

    pub(crate) fn retire_input(&mut self, address: NodeRouteAddress) {
        for branch in &mut self.branches {
            branch
                .paths
                .retain(|path| path.input.destination != address);
            if branch
                .projection
                .as_ref()
                .is_some_and(|projection| projection.input.destination == address)
            {
                branch.projection = None;
            }
        }
    }

    pub(crate) fn admits_refresh(
        &self,
        input: LiveNetworkChild,
        request: &crate::link::wan_host::RefreshRequest,
        now: Instant,
    ) -> bool {
        self.branches
            .iter()
            .flat_map(|branch| &branch.paths)
            .any(|path| path.input == input && path.tx.matches_refresh(request, now))
    }

    pub(crate) fn rtx_writer(
        &self,
        input: LiveNetworkChild,
        request: &crate::link::wan_host::RepairRequest,
        now: Instant,
    ) -> Option<&WanTx> {
        self.branches
            .iter()
            .flat_map(|branch| &branch.paths)
            .find_map(|path| {
                (path.input == input && path.tx.matches_repair(request, now)).then_some(&path.tx)
            })
    }

    fn exact_path(branches: &[Branch], route: &CompiledLiveRelay, now: Instant) -> bool {
        route.tx.is_live()
            && branches.iter().any(|branch| {
                branch.next == route.next
                    && branch.paths.iter().any(|path| {
                        path.input == route.input && path.tx == route.tx && now < path.tx.expires()
                    })
            })
    }

    pub(crate) fn apply_demand(
        &mut self,
        now: Instant,
        route: &CompiledLiveRelay,
        update: super::target_demand::VersionedUpdate,
    ) -> bool {
        if !self.has_live_path(route, now) {
            return false;
        }
        self.branches
            .iter_mut()
            .find(|branch| branch.next == route.next)
            .is_some_and(|branch| {
                if branch.paths.len() != 1 {
                    return false;
                }
                if branch
                    .projection
                    .as_ref()
                    .is_some_and(|projection| !projection.matches(route))
                {
                    branch.projection = None;
                }
                let projection = branch.projection.get_or_insert_with(|| RelayProjection {
                    input: route.input,
                    tx: route.tx.clone(),
                    demand: super::target_demand::Demand::default(),
                    buffer: SendProjection::default(),
                });
                projection
                    .demand
                    .apply(now, route.tx.expires(), update.generation, update.update)
            })
    }

    pub(crate) fn has_live_path(&self, route: &CompiledLiveRelay, now: Instant) -> bool {
        Self::exact_path(&self.branches, route, now)
    }

    pub(crate) fn offer(
        &mut self,
        now: Instant,
        input: LiveNetworkChild,
        frozen: Transit<'_>,
        report: &mut Offers,
    ) {
        for branch in &mut self.branches {
            let Some(path) = branch.paths.iter().find(|path| path.input == input) else {
                continue;
            };
            if let Some(projection) = branch
                .projection
                .as_mut()
                .filter(|projection| projection.matches(path))
            {
                let requested = (branch.paths.len() == 1)
                    .then(|| projection.demand.live(now))
                    .flatten();
                #[cfg(feature = "sim")]
                let omitted = report.omitted;
                projection.buffer.offer(
                    now,
                    &path.tx,
                    &mut branch.admissions,
                    requested,
                    &frozen,
                    report,
                );
                #[cfg(feature = "sim")]
                if report.omitted != omitted {
                    crate::sim_metrics::record_routing_counter("fabric_wan_relay_projected_runs");
                }
            } else if let Some(outcome) = offer_live_network(
                &mut branch.admissions,
                &path.tx,
                path.tx.expires(),
                &frozen,
                now,
            ) {
                report.record(outcome);
            }
        }
    }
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
    use pulsebeam_link::{FabricIngress, FabricPurpose, NodeRouteKey};
    use slotmap::SlotMap;

    use super::*;
    use crate::{
        entity::{ConnectionId, TrackKind},
        id::ShardId,
        link::wan_host::SendFixture,
        route::{
            RouteId,
            fabric::{
                local::{Emission, SourceFanout},
                target_demand::{MAX_LEASE, Update, VersionedUpdate},
            },
        },
    };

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
        let mut destinations = SlotMap::with_key();
        let mut branch = |target| {
            fanout
                .install_filtered_branch(
                    destinations.insert(()),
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
                    std::sync::Arc::from(&b"opaque"[..]),
                )
                .unwrap();
                fanout.offer(now, now, position.into(), packet).unwrap();
            };
        let offer = |relays: &mut LiveRelays, input, fanout: &SourceFanout, position| {
            let mut report = Offers::default();
            relays.offer(now, input, fanout.transit(position).unwrap(), &mut report);
            report
        };
        let requested = |fanout: &SourceFanout| {
            fanout
                .destinations()
                .filter_map(|(branch, _)| {
                    Some(Projection::viewer(
                        fanout.projection_context(),
                        fanout.branch_target(branch)?,
                        None,
                        None,
                    ))
                })
                .reduce(Projection::union)
        };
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
