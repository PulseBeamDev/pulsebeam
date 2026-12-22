//! One supply per publication. Declaration branches precede Demand and are
//! independent of subscriber counts, arrival order and media traffic.

use super::{
    Declare, PublicationId,
    edge::OutputLifetime,
    interest::{Interests, Port},
    routing::PublishingEdge,
    topology::Region,
};
use blake2::{Blake2s, Digest, digest::consts::U8};
use pulsebeam_core::fabric::Profile;
use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet},
    num::NonZeroUsize,
};

#[cfg(test)]
mod tests;

fn score(id: PublicationId, representative: u64) -> u64 {
    let bytes = Blake2s::<U8>::new()
        .chain_update(id.as_bytes())
        .chain_update(representative.to_be_bytes())
        .finalize();
    u64::from_be_bytes(bytes.into())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum Source {
    Registration,
    Remote(Port),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Supply {
    pub source: Source,
    pub record: Declare,
    pub local_match: bool,
}

struct Plan {
    supply: Supply,
    outputs: BTreeSet<Port>,
}

fn plan(
    region: &mut Region,
    interests: &Interests,
    source: Source,
    id: PublicationId,
    record: &Declare,
) -> Option<Plan> {
    if Profile::from_pt(u8::try_from(record.primary_pt).ok()?).is_err() {
        return None;
    }
    let local = region.local().owner;
    let import = region.roster().attachment(record.ingress);
    if import.is_some() && !region.ready(record.ingress) {
        return None;
    }
    let root = import.map_or(record.origin, |pair| pair.local);
    let tree = region.tree(root)?;
    let expected = if local == root {
        import.map_or(Source::Registration, |pair| {
            Source::Remote(Port::Handoff(pair.remote))
        })
    } else {
        let parent = tree.parent(local)?;
        Source::Remote(Port::Peer(region.session(parent)?))
    };
    if source != expected {
        return None;
    }
    let mut destinations = BTreeSet::new();
    let mut crossings = BTreeMap::new();
    for owner in interests.matching_owners(record) {
        let Some(pair) = region.roster().attachment(owner) else {
            destinations.insert(owner);
            continue;
        };
        if import.is_some_and(|incoming| incoming.boundary == pair.boundary) || !region.ready(owner)
        {
            continue;
        }
        let Some(distance) = region.tree(root)?.distance(pair.local) else {
            continue;
        };
        let rank = (
            distance,
            Reverse(score(id, pair.local)),
            pair.local,
            pair.remote,
        );
        let best = crossings.entry(pair.boundary).or_insert(rank);
        *best = (*best).min(rank);
    }
    let mut outputs = BTreeSet::new();
    for (_, _, representative, remote) in crossings.into_values() {
        if representative == local {
            outputs.insert(Port::Handoff(remote));
        } else {
            destinations.insert(representative);
        }
    }
    let local_match = destinations.remove(&local);
    for destination in destinations {
        if let Some(child) = region.tree(root)?.branch(local, destination) {
            outputs.insert(Port::Peer(region.session(child)?));
        }
    }
    if !local_match && outputs.is_empty() {
        return None;
    }
    Some(Plan {
        supply: Supply {
            source,
            record: record.clone(),
            local_match,
        },
        outputs,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Retired,
    Invalid,
    Conflict,
    Capacity,
    Exhausted(Port),
}

#[must_use = "submit withdrawals before installations, or retire the affected session"]
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Changes(pub Vec<(Port, Declare)>);

/// Captured at installation, never looked up by a worker submitting delayed work.
#[derive(Clone, Debug)]
pub struct PublisherCutoff {
    id: PublicationId,
    lifetime: std::sync::Weak<()>,
}

impl PublisherCutoff {
    pub fn publication(&self) -> PublicationId {
        self.id
    }

    pub fn is_live(&self) -> bool {
        self.lifetime.strong_count() != 0
    }
}

#[derive(Default)]
struct Registration {
    lifetime: OutputLifetime,
    feedback: std::cell::OnceCell<std::sync::Weak<dyn PublishingEdge + Send + Sync>>,
}

struct Entry {
    record: Declare,
    publisher: Option<Box<Registration>>,
}

pub struct Declarations {
    capacity: NonZeroUsize,
    inputs: BTreeMap<(PublicationId, Source), Entry>,
    received: BTreeMap<Port, u64>,
    selected: BTreeMap<PublicationId, Supply>,
    outputs: BTreeMap<(Port, PublicationId), Declare>,
    issued: BTreeMap<Port, u64>,
    live_ids: BTreeMap<(Port, u64), PublicationId>,
}

impl Declarations {
    pub fn new(capacity: NonZeroUsize) -> Self {
        Self {
            capacity,
            inputs: BTreeMap::new(),
            received: BTreeMap::new(),
            selected: BTreeMap::new(),
            outputs: BTreeMap::new(),
            issued: BTreeMap::new(),
            live_ids: BTreeMap::new(),
        }
    }

    pub(super) fn registration(&self, id: PublicationId) -> Option<&Declare> {
        Some(&self.inputs.get(&(id, Source::Registration))?.record)
    }

    pub fn publisher(&self, id: PublicationId) -> Option<PublisherCutoff> {
        let entry = self.inputs.get(&(id, Source::Registration))?;
        Some(PublisherCutoff {
            id,
            lifetime: entry.publisher.as_ref()?.lifetime.weak(),
        })
    }

    pub(super) fn attach_feedback(
        &self,
        id: PublicationId,
        edge: std::sync::Weak<dyn PublishingEdge + Send + Sync>,
    ) -> Option<()> {
        self.inputs
            .get(&(id, Source::Registration))?
            .publisher
            .as_ref()?
            .feedback
            .set(edge)
            .ok()
    }

    pub(super) fn feedback(
        &self,
        id: PublicationId,
    ) -> Option<std::sync::Weak<dyn PublishingEdge + Send + Sync>> {
        self.inputs
            .get(&(id, Source::Registration))?
            .publisher
            .as_ref()?
            .feedback
            .get()
            .cloned()
    }

    // Release the routing borrow before calling endpoint code during shutdown.
    pub(super) fn retire(&mut self) -> Vec<std::sync::Weak<dyn PublishingEdge + Send + Sync>> {
        let previous = std::mem::replace(self, Self::new(self.capacity));
        previous
            .inputs
            .into_values()
            .filter_map(|entry| entry.publisher?.feedback.into_inner())
            .collect()
    }

    pub(super) fn abandoned(&self) -> impl Iterator<Item = PublisherCutoff> + '_ {
        self.inputs.iter().filter_map(|(&(id, _), entry)| {
            let owner = entry.publisher.as_ref()?;
            owner
                .feedback
                .get()?
                .upgrade()
                .is_none_or(|edge| !edge.active())
                .then(|| PublisherCutoff {
                    id,
                    lifetime: owner.lifetime.weak(),
                })
        })
    }

    pub(super) fn owns(&self, publisher: &PublisherCutoff) -> bool {
        self.inputs
            .get(&(publisher.id, Source::Registration))
            .and_then(|entry| entry.publisher.as_ref())
            .is_some_and(|owner| owner.lifetime.owns(&publisher.lifetime))
    }

    pub fn supply(&self, id: PublicationId) -> Option<&Supply> {
        self.selected.get(&id)
    }
    pub fn available(&self) -> impl Iterator<Item = &Declare> {
        self.selected
            .values()
            .filter(|s| s.local_match)
            .map(|s| &s.record)
    }
    pub fn exported(&self, port: Port, id: PublicationId) -> Option<&Declare> {
        self.outputs.get(&(port, id))
    }
    pub(super) fn input_live(&self, id: PublicationId, source: Source, serial: u64) -> bool {
        self.inputs
            .get(&(id, source))
            .is_some_and(|entry| entry.record.declaration_id == serial)
    }

    pub(super) fn issued(&self, port: Port, serial: u64) -> Option<(PublicationId, &Declare)> {
        let &id = self.live_ids.get(&(port, serial))?;
        Some((id, self.exported(port, id)?))
    }

    pub fn greatest_issued(&self, port: Port) -> u64 {
        self.issued.get(&port).copied().unwrap_or_default()
    }

    pub fn publish(
        &mut self,
        region: &mut Region,
        interests: &Interests,
        id: PublicationId,
        namespace_id: String,
        key: String,
        profile: Profile,
    ) -> Result<Changes, Error> {
        let [pt, _] = profile.payload_types().map_err(|_| Error::Invalid)?;
        // Registrations have no peer declaration ID. Only outbound records
        // receive one, separately for each live direction.
        if !super::valid_name(&namespace_id, &key, false)
            || super::publication_id(id.as_bytes()).is_none()
        {
            return Err(Error::Invalid);
        }
        let record = Declare {
            declaration_id: 0,
            origin: region.local().owner,
            publication_id: id.as_bytes().to_vec(),
            namespace_id,
            key,
            primary_pt: pt.into(),
            present: true,
            ingress: 0,
        };
        self.install(id, Source::Registration, record)?;
        self.reconcile(region, interests)
    }

    pub fn unpublish(
        &mut self,
        region: &mut Region,
        interests: &Interests,
        publisher: &PublisherCutoff,
    ) -> Result<Option<Changes>, Error> {
        if !self.owns(publisher) {
            return Ok(None);
        }
        self.inputs.remove(&(publisher.id, Source::Registration));
        self.reconcile(region, interests).map(Some)
    }

    fn install(&mut self, id: PublicationId, source: Source, record: Declare) -> Result<(), Error> {
        if self.inputs.len() >= self.capacity.get() {
            return Err(Error::Capacity);
        }
        if self.inputs.contains_key(&(id, source))
            || self.inputs.iter().any(|((other, _), entry)| {
                let prior = &entry.record;
                *other == id
                    && (prior.origin != record.origin
                        || prior.namespace_id != record.namespace_id
                        || prior.key != record.key
                        || prior.primary_pt != record.primary_pt)
            })
        {
            return Err(Error::Conflict);
        }
        let publisher = (source == Source::Registration).then(Box::default);
        self.inputs
            .insert((id, source), Entry { record, publisher });
        Ok(())
    }

    pub fn receive(
        &mut self,
        region: &mut Region,
        interests: &Interests,
        port: Port,
        mut record: Declare,
    ) -> Result<Changes, Error> {
        if !port.live(region) {
            return Err(Error::Retired);
        }
        let id = record.validate().map_err(|_| Error::Invalid)?;
        if record.ingress == 0 {
            if region.roster().representative(record.origin) != Some(record.origin) {
                return Err(Error::Invalid);
            }
        } else if region.roster().attachment(record.ingress).is_none() {
            return Err(Error::Invalid);
        }
        if let Port::Handoff(remote) = port
            && record.ingress != remote
        {
            return Err(Error::Invalid);
        }
        let source = Source::Remote(port);
        if record.present {
            let sequence = record.declaration_id;
            if self
                .received
                .get(&port)
                .is_some_and(|&last| sequence <= last)
            {
                return Err(Error::Invalid);
            }
            self.install(id, source, record)?;
            self.received.insert(port, sequence);
        } else {
            record.present = true;
            if self.inputs.get(&(id, source)).map(|entry| &entry.record) != Some(&record) {
                return Err(Error::Invalid);
            }
            self.inputs.remove(&(id, source));
        }
        self.reconcile(region, interests)
    }

    /// Call after reconciling Interest. A disconnected input cannot be
    /// reactivated by a new session with the same neighbor ID.
    pub fn reconcile(
        &mut self,
        region: &mut Region,
        interests: &Interests,
    ) -> Result<Changes, Error> {
        self.inputs.retain(|(_, source), _| match source {
            Source::Registration => true,
            Source::Remote(port) => port.live(region),
        });
        self.outputs.retain(|(port, _), _| port.live(region));
        self.received.retain(|port, _| port.live(region));
        self.issued.retain(|port, _| port.live(region));
        let mut plans = BTreeMap::<PublicationId, Plan>::new();
        for (&(id, source), entry) in &self.inputs {
            let record = &entry.record;
            if plans
                .get(&id)
                .is_some_and(|prior| prior.supply.record.ingress <= record.ingress)
            {
                continue;
            }
            if let Some(candidate) = plan(region, interests, source, id, record) {
                plans.insert(id, candidate);
            }
        }
        let mut changes = Changes::default();
        let mut desired = BTreeMap::new();
        let mut selected = BTreeMap::new();
        for (id, plan) in plans {
            for port in plan.outputs {
                let mut next = plan.supply.record.clone();
                next.declaration_id = 0;
                if matches!(port, Port::Handoff(_)) {
                    next.ingress = region.local().owner;
                }
                desired.insert((port, id), next);
            }
            selected.insert(id, plan.supply);
        }
        for (&(port, id), old) in &self.outputs {
            if let Some(next) = desired.get_mut(&(port, id))
                && self.selected.get(&id).map(|s| s.record.ingress)
                    == selected.get(&id).map(|s| s.record.ingress)
            {
                next.declaration_id = old.declaration_id;
            } else {
                changes.0.push((
                    port,
                    Declare {
                        present: false,
                        ..old.clone()
                    },
                ));
            }
        }
        let mut issued = self.issued.clone();
        for (&(port, _), record) in &mut desired {
            if record.declaration_id != 0 {
                continue;
            }
            let serial = issued.entry(port).or_default();
            *serial = serial.checked_add(1).ok_or(Error::Exhausted(port))?;
            record.declaration_id = *serial;
            changes.0.push((port, record.clone()));
        }
        self.issued = issued;
        self.live_ids = desired
            .iter()
            .map(|(&(port, id), record)| ((port, record.declaration_id), id))
            .collect();
        self.outputs = desired;
        self.selected = selected;
        Ok(changes)
    }
}
