use pulsebeam_core::{dd::evidence::FrameProof, fabric::wan::OmissionRun};
use pulsebeam_runtime::time::Instant;

use super::local::{LiveWork, MAX_BRANCHES, Offers, Transit};
use super::target_demand::Projection;
use super::{CompiledLiveRelay, LiveAdmissions, LiveNetworkChild, LiveNextHop};
use crate::fabric::{PeerProof, SharedPacket};
use crate::{link::wan_host::WanTx, route::NodeRouteAddress};

/// Branch admission belongs to the downstream key, not to a particular input path.
#[derive(Default)]
pub(crate) struct LiveRelays {
    branches: Vec<Branch>,
}

fn offer_live_network(
    admissions: &mut LiveAdmissions,
    tx: &WanTx,
    work: LiveWork,
    packet: &SharedPacket,
    omitted: Option<OmissionRun>,
    now: Instant,
) -> Option<super::LiveOffer> {
    if !tx.accepts_live(now, packet) {
        return None;
    }
    Some(work.enqueue(now, admissions, || tx.send_live(now, packet, omitted)))
}

#[derive(Default)]
pub(crate) struct BaseProjection {
    through: Option<u64>,
    omitted: std::collections::VecDeque<FrameProof>,
}

impl BaseProjection {
    pub(super) fn observe(&mut self, position: u64, proof: &PeerProof) -> Option<OmissionRun> {
        if self.through.is_some_and(|through| position <= through) {
            return None;
        }
        if self.through.and_then(|through| through.checked_add(1)) != Some(position) {
            self.omitted.clear();
        }
        self.through = Some(position);
        if let PeerProof::Enhancement(frame) = proof {
            if self.omitted.len() == usize::from(OmissionRun::MAX) {
                self.omitted.pop_front();
            }
            self.omitted.push_back(frame.clone());
            return None;
        }
        let run = self
            .omitted
            .iter()
            .rev()
            .take_while(|frame| !frame.is_contradicted())
            .count();
        self.omitted.clear();
        proof
            .is_base()
            .then_some(run)
            .and_then(|len| OmissionRun::new(u8::try_from(len).ok()?))
    }

    pub(crate) fn send(
        &mut self,
        now: Instant,
        tx: &WanTx,
        packet: &SharedPacket,
        proof: &PeerProof,
    ) {
        if !tx.accepts_live(now, packet) {
            return;
        }
        let position = packet.position;
        let omitted = self.observe(position, proof);
        if !proof.is_base() {
            return;
        }
        let image = &packet.image;
        #[cfg(feature = "sim")]
        if image.header().marker {
            crate::sim_metrics::wan_repair::select_protected_base(
                position,
                image.header().timestamp,
            );
        }
        let omitted = omitted.filter(|&run| tx.accommodates_omission(position, image, run));
        tx.send_live(now, packet, omitted);
    }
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
    packet: SharedPacket,
    proof: PeerProof,
}

fn excludes(requested: Option<Projection>, proof: &PeerProof) -> bool {
    matches!((requested,proof),
        (Some(Projection::Targets {context,targets}), PeerProof::Targets(evidence,frame))
            if !frame.is_contradicted() && evidence.excludes(context, targets))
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
        let omitted = self.project(
            now,
            tx,
            requested,
            transit.packet,
            transit.proof,
            |packet, run| {
                let Some(work) = transit.work.for_packet(packet) else {
                    return false;
                };
                let Some(result) = offer_live_network(admissions, tx, work, packet, run, now)
                else {
                    return false;
                };
                report.record(result);
                result == super::LiveOffer::Enqueued
            },
        );
        report.omitted = report.omitted.saturating_add(omitted);
    }

    pub(crate) fn project(
        &mut self,
        now: Instant,
        tx: &WanTx,
        requested: Option<Projection>,
        packet: &SharedPacket,
        proof: &PeerProof,
        mut emit: impl FnMut(&SharedPacket, Option<OmissionRun>) -> bool,
    ) -> usize {
        let position = packet.position;
        if !tx.accepts_live(now, packet) {
            return 0;
        }
        let fresh = self.through.is_none_or(|previous| position > previous);
        if !fresh
            && self
                .pending
                .iter()
                .any(|pending| pending.packet.position == position)
        {
            return 0;
        }
        let continues = fresh
            && self.through.and_then(|last| last.checked_add(1)) == Some(position)
            && self
                .pending
                .iter()
                .all(|pending| pending.packet.live(now) && excludes(requested, &pending.proof));
        if !continues && fresh {
            self.flush(&mut emit);
        }
        if fresh {
            self.through = Some(position);
        }

        // An omission must be proved by a later packet in this same window.
        if fresh
            && excludes(requested, proof)
            && position.checked_add(1).is_some_and(|next| tx.covers(next))
            && self.pending.len() < usize::from(OmissionRun::MAX)
        {
            self.pending.push(PendingExclusion {
                packet: packet.clone(),
                proof: proof.clone(),
            });
            return 0;
        }
        if continues
            && let Some(run) = u8::try_from(self.pending.len())
                .ok()
                .and_then(OmissionRun::new)
            && tx.accommodates_omission(position, &packet.image, run)
            && emit(packet, Some(run))
        {
            let omitted = self.pending.len();
            self.pending.clear();
            return omitted;
        }
        if fresh {
            self.flush(&mut emit);
        }
        emit(packet, None);
        0
    }

    fn flush(&mut self, emit: &mut impl FnMut(&SharedPacket, Option<OmissionRun>) -> bool) {
        for pending in self.pending.drain(..) {
            emit(&pending.packet, None);
        }
    }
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
                frozen.work,
                frozen.packet,
                None,
                now,
            ) {
                report.record(outcome);
            }
        }
    }
}
