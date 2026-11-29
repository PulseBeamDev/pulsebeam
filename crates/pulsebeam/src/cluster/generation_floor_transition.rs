//! Admission decisions and the in-memory half of durable floor replacement.

use std::collections::BTreeMap;
use vstd::prelude::*;

verus! {
#[derive(Clone, Copy)]
pub enum Source {
    Direct { media_leaf: Option<[u8; 32]> },
    Discovery,
}

#[derive(Clone, Copy)]
pub struct Floor {
    pub generation: u64,
    pub source: Source,
}

#[derive(Clone, Copy)]
pub struct Observation {
    pub generation: u64,
    pub media_leaf: Option<[u8; 32]>,
}

pub enum Decision {
    Reject,
    Reuse,
    Write(Floor),
}

pub open spec fn pins_match(pin: [u8; 32], candidate: [u8; 32]) -> bool {
    vstd::std_specs::cmp::PartialEqSpec::eq_spec(&pin, &candidate)
}

pub open spec fn reuse(prior: Option<Floor>, incoming: Observation) -> bool {
    prior is Some && prior->Some_0.generation == incoming.generation && match (prior->Some_0.source, incoming.media_leaf) {
        (Source::Discovery, None) => true,
        (Source::Direct { media_leaf: Some(pin) }, Some(candidate)) => pins_match(pin, candidate),
        _ => false,
    }
}

pub open spec fn advance(prior: Option<Floor>, incoming: Observation) -> bool {
    prior is Some && match (prior->Some_0.source, incoming.media_leaf) {
        (Source::Discovery, None) => prior->Some_0.generation < incoming.generation,
        (Source::Direct { media_leaf: None }, Some(_)) => prior->Some_0.generation <= incoming.generation,
        (Source::Direct { media_leaf: Some(pin) }, Some(candidate)) =>
            prior->Some_0.generation < incoming.generation && !pins_match(pin, candidate),
        _ => false,
    }
}

pub open spec fn next_floor(incoming: Observation) -> Floor {
    Floor {
        generation: incoming.generation,
        source: if incoming.media_leaf is Some {
            Source::Direct { media_leaf: incoming.media_leaf }
        } else {
            Source::Discovery
        },
    }
}

pub fn decide(prior: Option<Floor>, incoming: Observation) -> (decision: Decision)
    ensures
        (decision is Reuse) == reuse(prior, incoming),
        (decision is Write) == advance(prior, incoming),
        decision is Write ==> decision->Write_0 == next_floor(incoming),
{
    let Some(old) = prior else { return Decision::Reject; };
    if incoming.generation < old.generation {
        return Decision::Reject;
    }
    let generation = incoming.generation;
    match (old.source, incoming.media_leaf) {
        (Source::Discovery, None) => {
            if generation == old.generation {
                Decision::Reuse
            } else {
                Decision::Write(Floor { generation, source: Source::Discovery })
            }
        }
        (Source::Direct { media_leaf: prior_pin }, Some(pin)) => {
            if let Some(prior) = prior_pin {
                if generation == old.generation {
                    return if prior == pin { Decision::Reuse } else { Decision::Reject };
                }
                if prior == pin {
                    return Decision::Reject;
                }
            }
            Decision::Write(Floor { generation, source: Source::Direct { media_leaf: Some(pin) } })
        }
        _ => Decision::Reject,
    }
}

// The committed table is unavailable while this token exists and after any
// failed persistence, including failure after rename but before directory sync.
pub struct PendingWrite<K> {
    image: BTreeMap<K, Floor>,
}

pub enum DurableResult {
    Synced,
    Uncertain,
}

impl<K: Ord> PendingWrite<K> {
    pub closed spec fn committed_image(&self) -> Map<K, Floor> {
        self.image@
    }

    pub closed spec fn well_formed(&self) -> bool {
        vstd::std_specs::btree::btree_map_inv(&self.image)
    }

    pub fn image(&self) -> (image: &BTreeMap<K, Floor>)
        ensures image@ == self.committed_image(),
    {
        &self.image
    }

    pub fn complete(self, result: DurableResult) -> (ready: Option<BTreeMap<K, Floor>>)
        requires self.well_formed(),
        ensures
            (ready is Some) == (result is Synced),
            ready is Some ==> ready->Some_0@ == self.committed_image()
                && vstd::std_specs::btree::btree_map_inv(&ready->Some_0),
    {
        match result { DurableResult::Synced => Some(self.image), DurableResult::Uncertain => None }
    }
}

pub enum Begin<K> {
    Uncertain,
    Reject,
    Reuse,
    Persist(PendingWrite<K>),
}

pub open spec fn lookup<K>(table: BTreeMap<K, Floor>, peer: K) -> Option<Floor> {
    if table@.contains_key(peer) { Some(table@[peer]) } else { None }
}

pub fn begin<K: Ord>(
    ready: &mut Option<BTreeMap<K, Floor>>,
    peer: K,
    incoming: Observation,
) -> (action: Begin<K>)
    requires
        vstd::laws_cmp::obeys_cmp::<K>(),
        vstd::laws_cmp::obeys_cmp_concrete_eq::<K>(),
        *old(ready) is Some ==> vstd::std_specs::btree::btree_map_inv(&(*old(ready))->Some_0),
    ensures
        (action is Uncertain) == (*old(ready) is None),
        (action is Persist) ==> *final(ready) is None,
        !(action is Persist) ==> *final(ready) == *old(ready),
        *old(ready) is Some ==> {
            let original = (*old(ready))->Some_0;
            let prior = lookup(original, peer);
            &&& (action is Reuse) == reuse(prior, incoming)
            &&& (action is Persist) == advance(prior, incoming)
            &&& action is Persist ==> {
                &&& action->Persist_0.well_formed()
                &&& action->Persist_0.committed_image() == original@.insert(peer, next_floor(incoming))
            }
        },
{
    let Some(floors) = ready.as_ref() else { return Begin::Uncertain; };
    let slot = floors.get(&peer);
    proof {
        vstd::std_specs::btree::lemma_btree_map_get_ensures_if_obeys_cmp_concrete_eq(floors, &peer, slot);
    }
    let prior = match slot { Some(slot) => Some(*slot), None => None };
    match decide(prior, incoming) {
        Decision::Reject => Begin::Reject,
        Decision::Reuse => Begin::Reuse,
        Decision::Write(entry) => {
            let Some(mut image) = ready.take() else { return Begin::Uncertain; };
            let ghost original = image;
            let previous = image.insert(peer, entry);
            proof {
                vstd::std_specs::btree::lemma_btree_map_insert_ensures_if_obeys_cmp_concrete_eq(
                    &original, &image, peer, entry, previous,
                );
            }
            Begin::Persist(PendingWrite { image })
        }
    }
}
}
