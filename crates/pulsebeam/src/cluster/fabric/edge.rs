//! Endpoint intent stays local. The network sees the first/last matching
//! Interest and one union per publication, never a consumer or output ID.

use super::{
    Declare, PublicationId, declaration::Declarations, interest::Selector, publication_id,
};
use pulsebeam_core::{
    fabric::{
        Profile,
        canonical::{Original, Priority},
    },
    rtp_window::Receipts,
};
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    num::{NonZeroU64, NonZeroUsize},
};

#[cfg(test)]
mod tests;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Target {
    pub consumer: NonZeroU64,
    pub output: NonZeroU64,
}

/// Stable edge metadata. Route changes and declaration IDs do not constitute
/// a new publication and must not be exposed as discovery changes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Publication {
    pub id: PublicationId,
    pub origin: u64,
    pub namespace: String,
    pub key: String,
    pub profile: Profile,
}
impl Publication {
    fn from_record(d: &Declare) -> Option<Self> {
        Some(Self {
            id: publication_id(&d.publication_id)?,
            origin: d.origin,
            namespace: d.namespace_id.clone(),
            key: d.key.clone(),
            profile: Profile::from_pt(u8::try_from(d.primary_pt).ok()?).ok()?,
        })
    }
}

/// The endpoint authorizes the selector before installation. Its predicate
/// additionally authorizes each present or future match for this operation.
pub struct Grant {
    pub(super) selectors: std::rc::Rc<[Selector]>,
    output: Option<(Target, u32)>,
    permits: Box<dyn Fn(&Publication) -> bool>,
}
impl Grant {
    pub(crate) fn scoped(
        selectors: BTreeSet<Selector>,
        output: Option<(Target, u32)>,
        permits: impl Fn(&Publication) -> bool + 'static,
    ) -> Option<Self> {
        (!selectors.is_empty()).then(|| Self {
            selectors: selectors.into_iter().collect(),
            output,
            permits: Box::new(permits),
        })
    }

    pub fn observe(selector: Selector, visible: impl Fn(&Publication) -> bool + 'static) -> Self {
        Self {
            selectors: [selector].into(),
            output: None,
            permits: Box::new(visible),
        }
    }
    pub fn subscribe(
        selector: Selector,
        target: Target,
        selection: u32,
        deliver: impl Fn(&Publication) -> bool + 'static,
    ) -> Self {
        Self {
            selectors: [selector].into(),
            output: Some((target, selection)),
            permits: Box::new(deliver),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Match {
    pub handle: NonZeroU64,
    pub publication: PublicationId,
    generation: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Change {
    Available(Match),
    Unavailable(Match),
    Retired(Match),
    Revoked(Match),
    LocalComplete(NonZeroU64),
    Incomplete(NonZeroU64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Delivery {
    pub target: Target,
    pub selected: Match,
    pub selection: u32,
}

struct Known {
    publication: Publication,
    ticket: Match,
    available: bool,
    selection: u32,
}
struct Handle {
    grant: Grant,
    known: BTreeMap<PublicationId, Known>,
    incomplete: bool,
    initial: bool,
}

#[derive(Default)]
struct Consumer {
    admitted: RefCell<Receipts<64>>,
    choices: BTreeMap<NonZeroU64, Delivery>,
}

pub struct Edge {
    // One retained match per declaration slot per handle. Disappearance
    // cannot free a continuing subscription's duplicate history.
    limit: NonZeroUsize,
    generation: u64,
    handles: BTreeMap<NonZeroU64, Handle>,
    acquisition_order: Vec<NonZeroU64>,
    consumers: BTreeMap<PublicationId, BTreeMap<NonZeroU64, Consumer>>,
}

impl Edge {
    pub(super) fn new(limit: NonZeroUsize) -> Self {
        Self {
            limit,
            generation: 0,
            handles: BTreeMap::new(),
            acquisition_order: Vec::new(),
            consumers: BTreeMap::new(),
        }
    }
    pub(super) fn acquire(&mut self, handle: NonZeroU64, grant: Grant) {
        self.acquisition_order.push(handle);
        self.handles.insert(
            handle,
            Handle {
                grant,
                known: BTreeMap::new(),
                incomplete: false,
                initial: true,
            },
        );
    }
    pub(super) fn release(&mut self, handle: NonZeroU64) {
        self.handles.remove(&handle);
        self.acquisition_order.retain(|&id| id != handle);
    }
    pub(super) fn revoke(&mut self, handles: &BTreeSet<NonZeroU64>, mut emit: impl FnMut(Change)) {
        self.acquisition_order.retain(|id| {
            if !handles.contains(id) {
                return true;
            }
            if let Some(handle) = self.handles.remove(id) {
                for known in handle.known.into_values() {
                    emit(Change::Revoked(known.ticket));
                }
            }
            false
        });
    }
    pub fn resolve(&self, ticket: Match) -> Option<&Publication> {
        let handle = self.handles.get(&ticket.handle)?;
        let known = handle.known.get(&ticket.publication)?;
        (known.available && known.ticket == ticket && (handle.grant.permits)(&known.publication))
            .then_some(&known.publication)
    }
    pub(super) fn select(&mut self, ticket: Match, selection: u32) -> bool {
        let Some(handle) = self.handles.get_mut(&ticket.handle) else {
            return false;
        };
        let Some(known) = handle.known.get_mut(&ticket.publication) else {
            return false;
        };
        if handle.grant.output.is_none()
            || known.ticket != ticket
            || !(handle.grant.permits)(&known.publication)
        {
            return false;
        }
        known.selection = selection;
        true
    }

    pub(super) fn refresh(
        &mut self,
        declarations: &Declarations,
        retired: Option<PublicationId>,
        mut emit: impl FnMut(Change),
    ) {
        let mut retained = BTreeSet::new();
        for consumers in self.consumers.values_mut() {
            for consumer in consumers.values_mut() {
                consumer.choices.clear();
            }
        }
        for &id in &self.acquisition_order {
            let Some(handle) = self.handles.get_mut(&id) else {
                continue;
            };
            let grant = &handle.grant;
            handle.known.retain(|&p, known| {
                if retired == Some(p) {
                    emit(Change::Retired(known.ticket));
                    return false;
                }
                if !(grant.permits)(&known.publication) {
                    emit(Change::Revoked(known.ticket));
                    return false;
                }
                if known.available && !declarations.supply(p).is_some_and(|s| s.local_match) {
                    known.available = false;
                    emit(Change::Unavailable(known.ticket));
                }
                known.available || grant.output.is_some()
            });
            let mut incomplete = false;
            for record in declarations
                .available()
                .filter(|d| grant.selectors.iter().any(|selector| selector.matches(d)))
            {
                let Some(p) = publication_id(&record.publication_id) else {
                    continue;
                };
                if handle.known.get(&p).is_some_and(|known| known.available) {
                    continue;
                }
                let Some(publication) = Publication::from_record(record) else {
                    continue;
                };
                if !(grant.permits)(&publication) {
                    continue;
                }
                if let Some(known) = handle.known.get(&p) {
                    if known.publication != publication {
                        incomplete = true;
                        continue;
                    }
                } else if handle.known.len() >= self.limit.get() {
                    incomplete = true;
                    continue;
                }
                let Some(generation) = self.generation.checked_add(1) else {
                    incomplete = true;
                    continue;
                };
                self.generation = generation;
                let ticket = Match {
                    handle: id,
                    publication: p,
                    generation,
                };
                let known = handle.known.entry(p).or_insert_with(|| Known {
                    publication,
                    ticket,
                    available: true,
                    selection: grant.output.map_or(0, |(_, mask)| mask),
                });
                known.ticket = ticket;
                known.available = true;
                emit(Change::Available(ticket));
            }
            if handle.initial || incomplete != handle.incomplete {
                emit(if incomplete {
                    Change::Incomplete(id)
                } else {
                    Change::LocalComplete(id)
                });
                handle.incomplete = incomplete;
                handle.initial = false;
            }
            let Some((target, _)) = grant.output else {
                continue;
            };
            for (&p, known) in &handle.known {
                retained.insert((p, target.consumer));
                let consumer = self
                    .consumers
                    .entry(p)
                    .or_default()
                    .entry(target.consumer)
                    .or_default();
                if !known.available {
                    continue;
                }
                let delivery = Delivery {
                    target,
                    selected: known.ticket,
                    selection: known.selection,
                };
                // Earliest authorized handle wins, including on reappearance.
                consumer.choices.entry(target.output).or_insert(delivery);
            }
        }
        self.consumers.retain(|&p, consumers| {
            consumers.retain(|&consumer, _| retained.contains(&(p, consumer)));
            !consumers.is_empty()
        });
    }

    pub(super) fn retains(&self, id: PublicationId) -> bool {
        self.consumers.contains_key(&id)
    }

    pub(super) fn selections(&self) -> impl Iterator<Item = (PublicationId, u32)> + '_ {
        self.consumers.iter().map(|(&id, consumers)| {
            let mask = consumers
                .values()
                .flat_map(|consumer| consumer.choices.values())
                .fold(0, |mask, d| mask | d.selection);
            (id, mask)
        })
    }

    /// Recheck a held delivery immediately before endpoint submission.
    pub(super) fn active(&self, target: Target, ticket: Match) -> Option<Delivery> {
        let delivery = self
            .consumers
            .get(&ticket.publication)?
            .get(&target.consumer)?
            .choices
            .get(&target.output)?;
        (delivery.selected == ticket && self.resolve(ticket).is_some()).then_some(*delivery)
    }
    pub fn current(&self, delivery: Delivery) -> bool {
        let target = delivery.target;
        self.active(target, delivery.selected) == Some(delivery)
    }

    /// Called only for an admitted local branch. Record once per consumer
    /// before visiting any of its independently selected outputs.
    pub fn deliver(
        &self,
        id: PublicationId,
        packet: Original<'_>,
        mut submit: impl FnMut(Delivery),
    ) {
        let Some(consumers) = self.consumers.get(&id) else {
            return;
        };
        for consumer in consumers.values() {
            if consumer.choices.is_empty()
                || !consumer.admitted.borrow_mut().record(packet.position.get())
            {
                continue;
            }
            for &delivery in consumer.choices.values() {
                if packet
                    .dd
                    .select(delivery.selection)
                    .is_some_and(|d| d.priority != Priority::Prune)
                    && self.current(delivery)
                {
                    submit(delivery);
                }
            }
        }
    }
}
