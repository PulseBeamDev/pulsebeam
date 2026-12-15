use pulsebeam_runtime::{
    rt::{ExecutionSnapshot, ServiceKind, ServiceSnapshot},
    time::Instant,
};
use std::{
    collections::{HashMap, VecDeque},
    time::Duration,
};

use super::core::{ControllerCore, RoomPartitionPlacement};
use crate::{
    entity::{EndpointKey, ParticipantId, ProjectRoomKey},
    id::ShardId,
};

pub(super) const MAX_OBSERVATION_AGE: Duration = Duration::from_secs(1);
const WINDOW: Duration = Duration::from_secs(2);
const HISTORY_WINDOWS: usize = 5;
const PERSISTENCE: Duration = Duration::from_secs(10);
const SETTLING_HOLD: Duration = Duration::from_secs(30);
// Fractions of one worker. These margins are heuristics, not measured migration-cost bounds.
const MIN_SOURCE: f64 = 0.70;
const MAX_DESTINATION: f64 = 0.70;
const MIN_GAIN: f64 = 0.10;
const RELATIVE_GAIN: f64 = 0.20;
const MOVE_RESERVE: f64 = 0.05;
const ADMISSION_BAND: f64 = 0.05;

pub(crate) fn initial_worker(shard: ShardId, workers: usize) -> Option<usize> {
    shard.index().checked_rem(workers)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct ServiceMove {
    pub id: usize,
    pub source: usize,
    pub destination: usize,
}

#[derive(Clone, Copy)]
struct Bounds {
    lower: f64,
    upper: f64,
}

impl Bounds {
    fn add(self, other: Self) -> Self {
        Self {
            lower: self.lower + other.lower,
            upper: self.upper + other.upper,
        }
    }
}

struct Demand {
    generation: u64,
    busy: Duration,
    at: Instant,
    partial_busy: Duration,
    partial_elapsed: Duration,
    windows: VecDeque<f64>,
    latest: f64,
}

impl Demand {
    fn new(sample: &ServiceSnapshot) -> Self {
        Self {
            generation: sample.generation,
            busy: sample.busy,
            at: sample.at,
            partial_busy: Duration::ZERO,
            partial_elapsed: Duration::ZERO,
            windows: VecDeque::with_capacity(HISTORY_WINDOWS),
            latest: 0.0,
        }
    }

    fn record(&mut self, sample: &ServiceSnapshot) -> bool {
        let Some(elapsed) = sample
            .at
            .checked_duration_since(self.at)
            .filter(|elapsed| !elapsed.is_zero())
        else {
            return false;
        };
        let Some(busy) = sample.busy.checked_sub(self.busy) else {
            return false;
        };
        if elapsed > MAX_OBSERVATION_AGE || busy > elapsed {
            return false;
        }
        self.latest = busy.as_secs_f64() / elapsed.as_secs_f64();
        self.partial_busy = self.partial_busy.saturating_add(busy);
        self.partial_elapsed = self.partial_elapsed.saturating_add(elapsed);
        self.busy = sample.busy;
        self.at = sample.at;
        if self.partial_elapsed >= WINDOW {
            if self.windows.len() == HISTORY_WINDOWS {
                self.windows.pop_front();
            }
            self.windows
                .push_back(self.partial_busy.as_secs_f64() / self.partial_elapsed.as_secs_f64());
            self.partial_busy = Duration::ZERO;
            self.partial_elapsed = Duration::ZERO;
        }
        true
    }

    fn bounds(&self) -> Option<Bounds> {
        if self.windows.len() != HISTORY_WINDOWS {
            return None;
        }
        Some(Bounds {
            lower: self.windows.iter().copied().fold(f64::INFINITY, f64::min),
            upper: self.windows.iter().copied().fold(0.0, f64::max),
        })
    }
}

/// Measurement history and policy timing only. Ownership stays in the registry and runtime.
#[derive(Default)]
pub(super) struct Placement {
    history: HashMap<usize, Demand>,
    last_epoch: u64,
    candidate: Option<(ServiceMove, Instant)>,
    hold_until: Option<Instant>,
}

impl Placement {
    /// Admissions serialize through materialization; there is no separate reservation ledger.
    pub fn admit(
        &self,
        core: &ControllerCore,
        room: &ProjectRoomKey,
        participant: &ParticipantId,
        shards: usize,
        execution: Option<&ExecutionSnapshot>,
        now: Instant,
    ) -> Option<(usize, ShardId)> {
        let (slot, mode) = core.next_room_partition(room, participant);
        if let Some(current) = core.registry.get_endpoint(EndpointKey {
            room: *room,
            participant: *participant,
        }) {
            return Some((slot, current.shard_id));
        }
        if let Some(owner) = core
            .registry
            .get_room_shard(room)
            .and_then(|room| room.partition_owner(slot))
        {
            return Some((slot, owner));
        }
        if mode == RoomPartitionPlacement::RoundRobin {
            return Some((slot, ShardId::new(slot.checked_rem(shards)?)));
        }
        self.admit_without_partition(core, shards, execution, now)
            .map(|shard| (slot, shard))
    }

    pub(super) fn admit_without_partition(
        &self,
        core: &ControllerCore,
        shards: usize,
        execution: Option<&ExecutionSnapshot>,
        now: Instant,
    ) -> Option<ShardId> {
        let mut counts = vec![0usize; shards];
        for connection in core.registry.connections() {
            if let Some(count) = counts.get_mut(connection.shard_id.index()) {
                *count = count.saturating_add(1);
            }
        }
        let execution = execution.filter(|snapshot| observed(now, snapshot, shards).is_some());
        let measured = execution.and_then(|snapshot| self.estimates(now, snapshot));
        let worker_counts: Vec<_> = execution
            .into_iter()
            .flat_map(|snapshot| &snapshot.workers)
            .map(|worker| {
                worker
                    .services
                    .iter()
                    .filter_map(|service| counts.get(service.id))
                    .sum::<usize>()
            })
            .collect();
        let score = |shard: usize, count: usize| {
            let worker = execution.and_then(|snapshot| {
                snapshot
                    .workers
                    .iter()
                    .position(|worker| worker.services.iter().any(|service| service.id == shard))
            });
            let worker_count = worker
                .and_then(|worker| worker_counts.get(worker))
                .copied()
                .unwrap_or(count);
            let worker_load = worker
                .and_then(|worker| measured.as_ref()?.get(worker))
                .map_or(0.0, |load| load.upper);
            let shard_load = measured
                .as_ref()
                .and_then(|_| self.history.get(&shard))
                .and_then(Demand::bounds)
                .map_or(0.0, |load| load.upper);
            (
                (worker_load / ADMISSION_BAND).ceil(),
                worker_count,
                (shard_load / ADMISSION_BAND).ceil(),
                count,
                shard,
            )
        };
        let (owner, _) = counts.iter().enumerate().min_by(|&(a, &ac), &(b, &bc)| {
            let a = score(a, ac);
            let b = score(b, bc);
            a.0.total_cmp(&b.0)
                .then(a.1.cmp(&b.1))
                .then(a.2.total_cmp(&b.2))
                .then(a.3.cmp(&b.3))
                .then(a.4.cmp(&b.4))
        })?;
        Some(ShardId::new(owner))
    }

    pub fn rebalance(
        &mut self,
        now: Instant,
        snapshot: &ExecutionSnapshot,
        shards: usize,
    ) -> Option<ServiceMove> {
        if snapshot.epoch == self.last_epoch {
            return None;
        }
        let Some(live) =
            observed(now, snapshot, shards).filter(|_| snapshot.epoch > self.last_epoch)
        else {
            self.history.clear();
            self.candidate = None;
            return None;
        };
        self.history.retain(|id, _| live.contains_key(id));
        self.last_epoch = snapshot.epoch;
        if let Some(until) = self.hold_until {
            if now < until
                || snapshot
                    .workers
                    .iter()
                    .flat_map(|worker| &worker.services)
                    .any(|sample| sample.at < until)
            {
                self.history.clear();
                self.candidate = None;
                return None;
            }
            self.hold_until = None;
        }
        // Envelope counters restart even when registration fails and the service rolls back.
        if snapshot
            .workers
            .iter()
            .flat_map(|worker| &worker.services)
            .any(|sample| {
                self.history.get(&sample.id).is_some_and(|previous| {
                    previous.generation != sample.generation || sample.busy < previous.busy
                })
            })
        {
            self.attempted(now);
            return None;
        }
        for sample in snapshot.workers.iter().flat_map(|worker| &worker.services) {
            if let Some(demand) = self.history.get_mut(&sample.id) {
                if !demand.record(sample) {
                    self.history.clear();
                    self.candidate = None;
                    return None;
                }
            } else {
                self.history.insert(sample.id, Demand::new(sample));
            }
        }
        let Some(loads) = self.estimates(now, snapshot) else {
            self.candidate = None;
            return None;
        };
        let mut best: Option<(ServiceMove, f64)> = None;
        for source in &snapshot.workers {
            let source_load = loads.get(source.worker)?;
            for sample in &source.services {
                if sample.kind == ServiceKind::Pinned {
                    continue;
                }
                let local =
                    sample
                        .affinity
                        .and_then(|id| live.get(&id))
                        .and_then(|&(worker, kind)| {
                            (sample.kind == ServiceKind::Publication
                                && kind == ServiceKind::Endpoint)
                                .then_some(worker)
                        });
                if source_load.lower < MIN_SOURCE
                    && local.is_none_or(|worker| worker == source.worker)
                {
                    continue;
                }
                let demand = self.history.get(&sample.id)?;
                let load = demand.bounds()?;
                for destination in &snapshot.workers {
                    if source.worker == destination.worker {
                        continue;
                    }
                    let destination_load = loads.get(destination.worker)?;
                    let destination_after =
                        destination_load.upper + load.upper.max(demand.latest) + MOVE_RESERVE;
                    if destination_after > MAX_DESTINATION {
                        continue;
                    }
                    let source_after = (source_load.upper - load.upper).max(0.0);
                    let gain = source_load.lower - source_after.max(destination_after);
                    // Relieving overload has priority. Otherwise prefer the
                    // publishing endpoint, but never spend its reserve.
                    let score = if source_load.lower >= MIN_SOURCE
                        && gain >= MIN_GAIN.max(RELATIVE_GAIN * source_load.lower)
                    {
                        gain
                    } else if local == Some(destination.worker) {
                        0.0
                    } else {
                        continue;
                    };
                    let movement = ServiceMove {
                        id: sample.id,
                        source: source.worker,
                        destination: destination.worker,
                    };
                    if best.is_none_or(|(previous, previous_score)| {
                        score.total_cmp(&previous_score).is_gt()
                            || (score.total_cmp(&previous_score).is_eq() && movement < previous)
                    }) {
                        best = Some((movement, score));
                    }
                }
            }
        }
        let Some((movement, _)) = best else {
            self.candidate = None;
            return None;
        };
        let since = match self.candidate {
            Some((previous, since)) if previous == movement => since,
            _ => now,
        };
        self.candidate = Some((movement, since));
        (now.saturating_duration_since(since) >= PERSISTENCE).then_some(movement)
    }

    pub fn attempted(&mut self, now: Instant) {
        self.hold_until = Some(now.checked_add(SETTLING_HOLD).unwrap_or(now));
        self.history.clear();
        self.candidate = None;
    }

    fn estimates(&self, now: Instant, snapshot: &ExecutionSnapshot) -> Option<Vec<Bounds>> {
        if self.hold_until.is_some_and(|until| now < until) {
            return None;
        }
        snapshot
            .workers
            .iter()
            .map(|worker| {
                worker.services.iter().try_fold(
                    Bounds {
                        lower: 0.0,
                        upper: 0.0,
                    },
                    |total, sample| {
                        let demand = self.history.get(&sample.id)?;
                        if sample.generation != demand.generation
                            || sample.at < demand.at
                            || now.saturating_duration_since(demand.at) > MAX_OBSERVATION_AGE
                        {
                            return None;
                        }
                        let mut bounds = demand.bounds()?;
                        bounds.upper = bounds.upper.max(demand.latest);
                        let busy = sample.busy.checked_sub(demand.busy)?;
                        let elapsed = sample.at.saturating_duration_since(demand.at);
                        if !elapsed.is_zero() {
                            if busy > elapsed {
                                return None;
                            }
                            bounds.upper =
                                bounds.upper.max(busy.as_secs_f64() / elapsed.as_secs_f64());
                        }
                        Some(total.add(bounds))
                    },
                )
            })
            .collect()
    }
}

fn observed(
    now: Instant,
    snapshot: &ExecutionSnapshot,
    sockets: usize,
) -> Option<HashMap<usize, (usize, ServiceKind)>> {
    if snapshot.at > now
        || now.saturating_duration_since(snapshot.at) > MAX_OBSERVATION_AGE
        || snapshot.workers.is_empty()
    {
        return None;
    }
    let mut live = HashMap::with_capacity(sockets);
    for (index, worker) in snapshot.workers.iter().enumerate() {
        if worker.worker != index || worker.epoch != snapshot.epoch {
            return None;
        }
        for sample in &worker.services {
            if sample.at > snapshot.at
                || now.saturating_duration_since(sample.at) > MAX_OBSERVATION_AGE
                || live.insert(sample.id, (index, sample.kind)).is_some()
            {
                return None;
            }
        }
    }
    // Fixed socket owners are the required minimum, not the whole cohort.
    (0..sockets)
        .all(|id| live.contains_key(&id))
        .then_some(live)
}

#[cfg(test)]
mod tests;
