//! Logical ticket accounting. Work is stored under its principal, so there is no
//! separate pin counter or owner index to reconcile. Controller payloads do not
//! participate in the accounting.

use std::collections::HashMap;
use std::hash::Hash;
use vstd::prelude::*;

pub(crate) mod retirement;

verus! {

pub const FRESH_PER_PRINCIPAL: usize = 4;

pub struct Work<W> {
    pending: bool,
    waiters: usize,
    pub(crate) data: W,
}

pub(crate) struct Record<K, F, R, W> {
    fresh: [Option<F>; FRESH_PER_PRINCIPAL],
    work: HashMap<K, Work<W>>,
    pending: usize,
    pub(crate) data: R,
}

pub enum Change<K, F, R, W> {
    Issue(F, R),
    ReplaceFresh(usize, F),
    Start { key: K, data: W, keep_fresh: [bool; FRESH_PER_PRINCIPAL] },
    Attach(K, usize),
    Detach(K),
    Commit(K),
    Cancel(K),
    Expire([bool; FRESH_PER_PRINCIPAL]),
    RemoveEmpty,
}

pub enum Outcome<W> {
    Applied,
    Refused,
    Removed(Work<W>),
}

pub(crate) struct Ledger<P, K, F, R, W> {
    records: HashMap<P, Record<K, F, R, W>>,
    fresh: usize,
    in_flight: usize,
}

broadcast use {
    vstd::std_specs::hash::group_hash_axioms,
    vstd::map::group_map_lemmas,
    vstd::set::group_set_lemmas,
    vstd::iset::group_iset_lemmas,
};

pub closed spec fn lawful<K: Eq + Hash>() -> bool {
    vstd::std_specs::hash::obeys_key_model::<K>() && vstd::laws_eq::obeys_concrete_eq::<K>()
}

fn lookup<'a, K: Eq + Hash, V>(map: &'a HashMap<K, V>, key: &K) -> (value: Option<&'a V>)
    requires lawful::<K>(), vstd::std_specs::hash::hash_map_inv(map),
    ensures
        value is Some == map@.contains_key(*key),
        value is Some ==> *value->Some_0 == map@[*key],
{
    let value = map.get(key);
    proof { vstd::std_specs::hash::lemma_hash_map_get_ensures_if_obeys_concrete_eq(map, key, value); }
    value
}

fn remove<K: Eq + Hash, V>(map: &mut HashMap<K, V>, key: &K) -> (value: Option<V>)
    requires lawful::<K>(), vstd::std_specs::hash::hash_map_inv(old(map)),
    ensures
        vstd::std_specs::hash::hash_map_inv(final(map)), final(map)@ == old(map)@.remove(*key),
        value is Some == old(map)@.contains_key(*key),
        value is Some ==> value->Some_0 == old(map)@[*key],
{
    let ghost pre = *map;
    let value = map.remove(key);
    proof { vstd::std_specs::hash::lemma_hash_map_remove_ensures_if_obeys_concrete_eq(&pre, map, key, value); }
    value
}

fn insert<K: Eq + Hash, V>(map: &mut HashMap<K, V>, key: K, value: V)
    requires lawful::<K>(), vstd::std_specs::hash::hash_map_inv(old(map)),
    ensures vstd::std_specs::hash::hash_map_inv(final(map)), final(map)@ == old(map)@.insert(key, value),
{
    let ghost pre = *map;
    let _previous = map.insert(key, value);
    proof { vstd::std_specs::hash::lemma_hash_map_insert_ensures_if_obeys_concrete_eq(&pre, map, key, value, _previous); };
}

closed spec fn sum<K>(keys: Set<K>, weight: spec_fn(K) -> int) -> int {
    keys.fold(0int, |acc: int, k: K| acc + weight(k))
}

proof fn sum_empty<K>(weight: spec_fn(K) -> int)
    ensures sum(Set::<K>::empty(), weight) == 0,
{
    let f = |acc: int, k: K| acc + weight(k);
    assert(Set::<K>::empty().to_iset() =~= vstd::iset::ISet::empty());
    vstd::iset::fold::lemma_fold_empty(0int, f);
}

proof fn sum_insert<K>(keys: Set<K>, key: K, weight: spec_fn(K) -> int)
    requires !keys.contains(key),
    ensures sum(keys.insert(key), weight) == sum(keys, weight) + weight(key),
{
    let f = |acc: int, k: K| acc + weight(k);
    assert(vstd::iset::fold::is_fun_commutative(f));
    vstd::iset::fold::lemma_fold_insert(keys.to_iset(), 0int, f, key);
    assert(keys.insert(key).to_iset() =~= keys.to_iset().insert(key));
}

proof fn sum_frame<K>(keys: Set<K>, a: spec_fn(K) -> int, b: spec_fn(K) -> int)
    requires forall|k: K| #[trigger] keys.contains(k) ==> a(k) == b(k),
    ensures sum(keys, a) == sum(keys, b),
    decreases keys.len(),
{
    if keys.is_empty() {
        assert(keys =~= Set::empty());
        sum_empty(a);
        sum_empty(b);
    } else {
        let key = keys.choose();
        let rest = keys.remove(key);
        assert(rest.insert(key) =~= keys);
        sum_frame(rest, a, b);
        sum_insert(rest, key, a);
        sum_insert(rest, key, b);
    }
}

proof fn sum_nonnegative<K>(keys: Set<K>, weight: spec_fn(K) -> int)
    requires forall|k: K| #[trigger] keys.contains(k) ==> weight(k) >= 0,
    ensures sum(keys, weight) >= 0,
    decreases keys.len(),
{
    if keys.is_empty() {
        assert(keys =~= Set::empty());
        sum_empty(weight);
    } else {
        let key = keys.choose();
        let rest = keys.remove(key);
        assert(rest.insert(key) =~= keys);
        sum_nonnegative(rest, weight);
        sum_insert(rest, key, weight);
    }
}

closed spec fn total<K, V>(image: Map<K, V>, weight: spec_fn(V) -> int) -> int {
    sum(image.dom(), |key: K| weight(image[key]))
}

proof fn total_frame<K, V>(image: Map<K, V>, a: spec_fn(V) -> int, b: spec_fn(V) -> int)
    requires forall|k: K| #[trigger] image.contains_key(k) ==> a(image[k]) == b(image[k]),
    ensures total(image, a) == total(image, b),
{
    sum_frame(image.dom(), |k: K| a(image[k]), |k: K| b(image[k]));
}

proof fn total_empty<K, V>(image: Map<K, V>, weight: spec_fn(V) -> int)
    requires image == Map::<K, V>::empty(),
    ensures total(image, weight) == 0,
{
    assert(image.dom() =~= Set::empty());
    sum_empty(|key: K| weight(image[key]));
}

closed spec fn at<K, V>(image: Map<K, V>, key: K, weight: spec_fn(V) -> int) -> int {
    if image.contains_key(key) { weight(image[key]) } else { 0 }
}

proof fn total_edit<K, V>(before: Map<K, V>, after: Map<K, V>, key: K, weight: spec_fn(V) -> int)
    requires before.remove(key) == after.remove(key),
    ensures total(after, weight) == total(before, weight) - at(before, key, weight) + at(after, key, weight),
{
    let rest = before.dom().remove(key);
    vstd::map::lemma_map_remove_domain(before, key);
    vstd::map::lemma_map_remove_domain(after, key);
    assert(before.remove(key).dom() == after.remove(key).dom());
    assert(after.dom().remove(key) == rest);
    let a = |k: K| weight(before[k]);
    let b = |k: K| weight(after[k]);
    assert forall|k: K| #[trigger] rest.contains(k) implies a(k) == b(k) by {
        assert(k != key);
        assert(before.remove(key)[k] == before[k]);
        assert(after.remove(key)[k] == after[k]);
        assert(before.remove(key)[k] == after.remove(key)[k]);
    }
    sum_frame(rest, a, b);
    if before.contains_key(key) {
        assert(rest.insert(key) =~= before.dom());
        sum_insert(rest, key, a);
    } else {
        assert(rest =~= before.dom());
    }
    if after.contains_key(key) {
        assert(rest.insert(key) =~= after.dom());
        sum_insert(rest, key, b);
    } else {
        assert(rest =~= after.dom());
    }
}

proof fn total_bounds<K, V>(image: Map<K, V>, key: K, weight: spec_fn(V) -> int)
    requires forall|k: K| #[trigger] image.contains_key(k) ==> weight(image[k]) >= 0,
    ensures 0 <= at(image, key, weight) <= total(image, weight),
{
    let rest = image.remove(key);
    sum_nonnegative(rest.dom(), |k: K| weight(rest[k]));
    assert(rest.remove(key) =~= rest);
    total_edit(image, rest, key, weight);
}

closed spec fn present<F>(slot: Option<F>) -> int {
    if slot is Some { 1 } else { 0 }
}

closed spec fn fresh_count<F>(slots: [Option<F>; FRESH_PER_PRINCIPAL]) -> int {
    present(slots@[0]) + present(slots@[1]) + present(slots@[2]) + present(slots@[3])
}

fn count<F>(slots: &[Option<F>; FRESH_PER_PRINCIPAL]) -> (n: usize)
    ensures n as int == fresh_count(*slots), n <= FRESH_PER_PRINCIPAL,
{
    (if slots[0].is_some() { 1 } else { 0 })
        + (if slots[1].is_some() { 1 } else { 0 })
        + (if slots[2].is_some() { 1 } else { 0 })
        + (if slots[3].is_some() { 1 } else { 0 })
}

impl<W> Work<W> {
    pub(crate) fn pending(&self) -> (pending: bool)
        ensures pending == self.pending,
    {
        self.pending
    }

    #[cfg(test)]
    pub(crate) fn waiters(&self) -> (waiters: usize)
        ensures waiters == self.waiters,
    {
        self.waiters
    }
}

impl<K: Eq + Hash + Copy, F, R, W> Record<K, F, R, W> {
    closed spec fn wf(&self) -> bool {
        &&& vstd::std_specs::hash::hash_map_inv(&self.work)
        &&& self.pending as int == total(self.work@, |w: Work<W>| Self::weight(w))
    }

    fn new(data: R) -> (record: Self)
        ensures
            record.wf(), record.pending == 0, record.work@ == Map::empty(),
            fresh_count(record.fresh) == 0,
    {
        let record = Self { fresh: [None, None, None, None], work: HashMap::new(), pending: 0, data };
        proof {
            assert(vstd::std_specs::hash::hash_map_inv(&record.work));
            total_empty(record.work@, |w: Work<W>| Self::weight(w));
        }
        record
    }

    pub closed spec fn work_image(&self) -> Map<K, Work<W>> { self.work@ }

    pub closed spec fn record_data(&self) -> R { self.data }

    pub(crate) fn pins(&self) -> (pins: usize)
        requires lawful::<K>(),
        ensures pins == self.work_image().len(),
    {
        self.work.len()
    }

    pub(crate) fn fresh_slots(&self) -> (slots: &[Option<F>; FRESH_PER_PRINCIPAL])
        ensures *slots == self.fresh,
    {
        &self.fresh
    }

    pub(crate) fn work(&self, key: &K) -> (work: Option<&Work<W>>)
        requires lawful::<K>(), self.wf(),
        ensures
            work is Some == self.work@.contains_key(*key),
            work is Some ==> *work->Some_0 == self.work@[*key],
    {
        lookup(&self.work, key)
    }

    fn apply(&mut self, change: Change<K, F, R, W>) -> (outcome: Outcome<W>)
        requires lawful::<K>(), old(self).wf(),
        ensures
            final(self).wf(),
            final(self).pending as int <= old(self).pending as int + if change is Start { 1int } else { 0int },
            fresh_count(final(self).fresh) <= fresh_count(old(self).fresh) + if change is Issue { 1int } else { 0int },
            outcome is Refused ==> *final(self) == *old(self),
            change is Cancel && old(self).work_image().contains_key(change->Cancel_0) ==> {
                &&& outcome == Outcome::Removed(old(self).work_image()[change->Cancel_0])
                &&& final(self).work_image() == old(self).work_image().remove(change->Cancel_0)
                &&& final(self).fresh == old(self).fresh && final(self).data == old(self).data
                &&& final(self).pending as int == old(self).pending as int
                    - Self::weight(old(self).work_image()[change->Cancel_0])
            },
    {
        match change {
            Change::Issue(fresh, _) => {
                if self.fresh[0].is_none() {
                    self.fresh[0] = Some(fresh);
                } else if self.fresh[1].is_none() {
                    self.fresh[1] = Some(fresh);
                } else if self.fresh[2].is_none() {
                    self.fresh[2] = Some(fresh);
                } else if self.fresh[3].is_none() {
                    self.fresh[3] = Some(fresh);
                } else {
                    return Outcome::Refused;
                }
                Outcome::Applied
            },
            Change::ReplaceFresh(index, fresh) => {
                match index {
                    0 if self.fresh[0].is_some() => self.fresh[0] = Some(fresh),
                    1 if self.fresh[1].is_some() => self.fresh[1] = Some(fresh),
                    2 if self.fresh[2].is_some() => self.fresh[2] = Some(fresh),
                    3 if self.fresh[3].is_some() => self.fresh[3] = Some(fresh),
                    _ => return Outcome::Refused,
                }
                Outcome::Applied
            },
            Change::Start { key, data, keep_fresh } => {
                if self.work(&key).is_some() || self.pending == usize::MAX {
                    return Outcome::Refused;
                }
                self.retain_fresh(keep_fresh);
                self.insert_work(key, Work { pending: true, waiters: 1, data });
                Outcome::Applied
            },
            Change::Expire(keep) => {
                self.retain_fresh(keep);
                Outcome::Applied
            },
            Change::RemoveEmpty => Outcome::Refused,
            change => {
                let (Change::Commit(key) | Change::Cancel(key) | Change::Attach(key, _) | Change::Detach(key)) = change else {
                    return Outcome::Refused;
                };
                let Some(prior) = self.work(&key) else { return Outcome::Refused; };
                match change {
                    Change::Attach(_, limit) if !prior.pending || prior.waiters >= limit => return Outcome::Refused,
                    Change::Commit(_) if !prior.pending => return Outcome::Refused,
                    _ => {}
                }
                self.update_work(key, change)
            },
        }
    }

    fn retain_fresh(&mut self, keep: [bool; FRESH_PER_PRINCIPAL])
        ensures
            final(self).work == old(self).work,
            final(self).pending == old(self).pending,
            final(self).data == old(self).data,
            fresh_count(final(self).fresh) <= fresh_count(old(self).fresh),
    {
        if !keep[0] { self.fresh[0] = None; }
        if !keep[1] { self.fresh[1] = None; }
        if !keep[2] { self.fresh[2] = None; }
        if !keep[3] { self.fresh[3] = None; }
    }

    closed spec fn weight(work: Work<W>) -> int { if work.pending { 1int } else { 0int } }

    // Remove/reinsert the selected entry so no mutable reference to its
    // accounting fields can escape.
    fn update_work(&mut self, key: K, change: Change<K, F, R, W>) -> (outcome: Outcome<W>)
        requires
            lawful::<K>(), old(self).wf(), old(self).work@.contains_key(key),
            change is Attach ==> old(self).work@[key].waiters < usize::MAX,
        ensures
            final(self).wf(), final(self).fresh == old(self).fresh,
            final(self).pending <= old(self).pending,
            !(outcome is Refused),
            final(self).data == old(self).data,
            change is Cancel ==> {
                &&& outcome == Outcome::Removed(old(self).work_image()[key])
                &&& final(self).work_image() == old(self).work_image().remove(key)
                &&& final(self).pending as int == old(self).pending as int - Self::weight(old(self).work_image()[key])
            },
    {
        let ghost before = self.work@;
        proof { total_bounds(before, key, |w: Work<W>| Self::weight(w)); }
        let Some(mut work) = remove(&mut self.work, &key) else { return Outcome::Refused; };
        let was_pending = work.pending;
        let outcome = match change {
            Change::Cancel(_) => {
                if was_pending { self.pending -= 1; }
                Outcome::Removed(work)
            },
            _ => {
                match change {
                    Change::Attach(_, _) => work.waiters += 1,
                    Change::Detach(_) => work.waiters = work.waiters.saturating_sub(1),
                    Change::Commit(_) => {
                        if was_pending { self.pending -= 1; }
                        work.pending = false;
                    },
                    _ => {},
                }
                insert(&mut self.work, key, work);
                Outcome::Applied
            },
        };
        proof {
            assert(self.work@.remove(key) =~= before.remove(key));
            total_edit(before, self.work@, key, |w: Work<W>| Self::weight(w));
        }
        outcome
    }

    fn insert_work(&mut self, key: K, work: Work<W>)
        requires
            lawful::<K>(), old(self).wf(), !old(self).work@.contains_key(key),
            old(self).pending < usize::MAX,
        ensures final(self).wf(), final(self).fresh == old(self).fresh,
            final(self).pending as int <= old(self).pending as int + 1,
    {
        let ghost before = self.work@;
        if work.pending { self.pending += 1; }
        insert(&mut self.work, key, work);
        proof {
            assert(self.work@.remove(key) =~= before.remove(key));
            total_edit(before, self.work@, key, |w: Work<W>| Self::weight(w));
        };
    }

    pub(crate) fn works(&self) -> (works: &HashMap<K, Work<W>>)
        ensures *works == self.work,
    {
        &self.work
    }
}

impl<P: Eq + Hash, K: Eq + Hash + Copy, F, R, W> Ledger<P, K, F, R, W> {
    pub closed spec fn valid(&self) -> bool {
        &&& vstd::std_specs::hash::hash_map_inv(&self.records)
        &&& forall|p: P| #[trigger] self.records@.contains_key(p) ==> self.records@[p].wf()
        &&& self.fresh as int == total(self.records@, |r: Record<K, F, R, W>| fresh_count(r.fresh))
        &&& self.in_flight as int == total(self.records@, |r: Record<K, F, R, W>| r.pending as int)
    }

    pub closed spec fn image(&self) -> Map<P, Record<K, F, R, W>> { self.records@ }

    pub closed spec fn fresh_total(&self) -> int {
        total(self.image(), |r: Record<K, F, R, W>| fresh_count(r.fresh))
    }

    pub closed spec fn pending_total(&self) -> int {
        total(self.image(), |r: Record<K, F, R, W>|
            total(r.work_image(), |w: Work<W>| Record::<K, F, R, W>::weight(w)))
    }

    pub closed spec fn fresh_credit(&self) -> usize { self.fresh }

    pub closed spec fn pending_credit(&self) -> usize { self.in_flight }

    pub proof fn conservation(&self)
        requires self.valid(),
        ensures
            self.fresh_credit() as int == self.fresh_total(),
            self.pending_credit() as int == self.pending_total(),
    {
        let m = self.image();
        let cached = |r: Record<K, F, R, W>| r.pending as int;
        let actual = |r: Record<K, F, R, W>| total(r.work_image(), |w: Work<W>| Record::<K, F, R, W>::weight(w));
        assert forall|p: P| #[trigger] m.contains_key(p) implies cached(m[p]) == actual(m[p]) by {
            assert(m[p].wf());
        }
        total_frame(m, cached, actual);
    }

    pub(crate) fn new() -> (ledger: Self)
        ensures ledger.valid(), ledger.fresh == 0, ledger.in_flight == 0,
    {
        let ledger = Self { records: HashMap::new(), fresh: 0, in_flight: 0 };
        proof {
            assert(vstd::std_specs::hash::hash_map_inv(&ledger.records));
            total_empty(ledger.records@, |r: Record<K, F, R, W>| fresh_count(r.fresh));
            total_empty(ledger.records@, |r: Record<K, F, R, W>| r.pending as int);
        }
        ledger
    }

    pub(crate) fn fresh(&self) -> (n: usize)
        ensures n == self.fresh_credit(),
    {
        self.fresh
    }

    pub(crate) fn in_flight(&self) -> (n: usize)
        ensures n == self.pending_credit(),
    {
        self.in_flight
    }

    pub(crate) fn records(&self) -> (records: &HashMap<P, Record<K, F, R, W>>)
        ensures *records == self.records,
    {
        &self.records
    }

    pub(crate) fn record(&self, principal: &P) -> (record: Option<&Record<K, F, R, W>>)
        requires lawful::<P>(), self.valid(),
        ensures
            record is Some == self.records@.contains_key(*principal),
            record is Some ==> *record->Some_0 == self.records@[*principal] && record->Some_0.wf(),
    {
        lookup(&self.records, principal)
    }

    // These three adapters expose payload-only borrows or reserve table
    // capacity. Neither can change membership or accounting fields.
    #[verifier::external]
    pub(crate) fn record_data_mut(&mut self, principal: &P) -> Option<&mut R> {
        self.records.get_mut(principal).map(|record| &mut record.data)
    }

    #[verifier::external]
    pub(crate) fn work_data_mut(&mut self, principal: &P, key: &K) -> Option<&mut W> {
        self.records.get_mut(principal)?.work.get_mut(key).map(|work| &mut work.data)
    }

    #[verifier::external]
    pub(crate) fn reserve_work(&mut self, principal: &P) -> bool {
        self.records.get_mut(principal).is_some_and(|record| record.work.try_reserve(1).is_ok())
    }

    pub(crate) fn apply(&mut self, principal: P, change: Change<K, F, R, W>) -> (outcome: Outcome<W>)
        requires lawful::<P>(), lawful::<K>(), old(self).valid(),
        ensures
            final(self).valid(),
            final(self).image().remove(principal) == old(self).image().remove(principal),
            outcome is Refused ==> final(self).image() == old(self).image()
                && final(self).fresh_credit() == old(self).fresh_credit()
                && final(self).pending_credit() == old(self).pending_credit(),
            change is Cancel && old(self).image().contains_key(principal)
                && old(self).image()[principal].work_image().contains_key(change->Cancel_0) ==> {
                let before = old(self).image()[principal];
                let after = final(self).image()[principal];
                let key = change->Cancel_0;
                &&& outcome == Outcome::Removed(before.work_image()[key])
                &&& final(self).image().contains_key(principal)
                &&& after.work_image() == before.work_image().remove(key)
                &&& after.record_data() == before.record_data()
                &&& after.work_image().len() + 1 == before.work_image().len()
                &&& final(self).fresh_credit() == old(self).fresh_credit()
                &&& final(self).pending_credit() as int == old(self).pending_credit() as int
                    - Record::<K, F, R, W>::weight(before.work_image()[key])
            },
    {
        let at_capacity = match &change {
            Change::Issue(..) => self.fresh == usize::MAX,
            Change::Start { .. } => self.in_flight == usize::MAX,
            _ => false,
        };
        if at_capacity {
            return Outcome::Refused;
        }
        let ghost pre = *self;
        // Verus erases this snapshot to a zero-sized, non-invoked fallback closure.
        #[allow(clippy::unreachable)]
        let snapshot = Ghost(pre);
        proof {
            total_bounds(pre.records@, principal, |r: Record<K, F, R, W>| fresh_count(r.fresh));
            total_bounds(pre.records@, principal, |r: Record<K, F, R, W>| r.pending as int);
        }
        if let Some(mut record) = remove(&mut self.records, &principal) {
            let before = Some((count(&record.fresh), record.pending));
            let outcome = if let Change::RemoveEmpty = &change {
                if record.pins() == 0 && count(&record.fresh) == 0 {
                    self.replace(principal, before, None, snapshot);
                    return Outcome::Applied;
                }
                Outcome::Refused
            } else {
                record.apply(change)
            };
            self.replace(principal, before, Some(record), snapshot);
            proof {
                if outcome is Refused { assert(self.records@ =~= pre.records@); }
                if change is Cancel && pre.records@[principal].work_image().contains_key(change->Cancel_0) {
                    let before = pre.records@[principal].work_image();
                    let key = change->Cancel_0;
                    vstd::map::lemma_map_remove_domain(before, key);
                    assert(before.dom().remove(key).insert(key) =~= before.dom());
                }
            }
            outcome
        } else if let Change::Issue(fresh, data) = change {
            let mut record = Record::new(data);
            record.fresh[0] = Some(fresh);
            self.replace(principal, None, Some(record), snapshot);
            Outcome::Applied
        } else {
            assert(self.records@ =~= pre.records@);
            Outcome::Refused
        }
    }

    // Call after preparing a valid replacement. The two subtractions account
    // for the old record and the additions for the new record.
    fn replace(&mut self, principal: P, before: Option<(usize, usize)>, after: Option<Record<K, F, R, W>>,
        Ghost(pre): Ghost<Self>)
        requires
            lawful::<P>(),
            pre.valid(),
            vstd::std_specs::hash::hash_map_inv(&old(self).records),
            old(self).records@ == pre.records@.remove(principal),
            old(self).fresh == pre.fresh, old(self).in_flight == pre.in_flight,
            before is Some == pre.records@.contains_key(principal),
            before is Some ==> before->Some_0.0 as int == fresh_count(pre.records@[principal].fresh)
                && before->Some_0.1 == pre.records@[principal].pending,
            after is Some ==> after->Some_0.wf(),
            at(pre.records@, principal, |r: Record<K, F, R, W>| fresh_count(r.fresh)) <= pre.fresh,
            at(pre.records@, principal, |r: Record<K, F, R, W>| r.pending as int) <= pre.in_flight,
            pre.fresh as int - at(pre.records@, principal, |r: Record<K, F, R, W>| fresh_count(r.fresh))
                + (if after is Some { fresh_count(after->Some_0.fresh) } else { 0 }) <= usize::MAX,
            pre.in_flight as int - at(pre.records@, principal, |r: Record<K, F, R, W>| r.pending as int)
                + (if after is Some { after->Some_0.pending as int } else { 0 }) <= usize::MAX,
        ensures
            final(self).valid(),
            final(self).records@ == match after {
                Some(r) => pre.records@.insert(principal, r),
                None => pre.records@.remove(principal),
            },
            final(self).fresh as int == pre.fresh as int
                - at(pre.records@, principal, |r: Record<K, F, R, W>| fresh_count(r.fresh))
                + (if after is Some { fresh_count(after->Some_0.fresh) } else { 0 }),
            final(self).in_flight as int == pre.in_flight as int
                - at(pre.records@, principal, |r: Record<K, F, R, W>| r.pending as int)
                + (if after is Some { after->Some_0.pending as int } else { 0 }),
    {
        if let Some((fresh, pending)) = before {
            self.fresh -= fresh;
            self.in_flight -= pending;
        }
        if let Some(record) = after {
            self.fresh += count(&record.fresh);
            self.in_flight += record.pending;
            insert(&mut self.records, principal, record);
        }
        proof {
            assert(self.records@.remove(principal) =~= pre.records@.remove(principal));
            total_edit(pre.records@, self.records@, principal, |r: Record<K, F, R, W>| fresh_count(r.fresh));
            total_edit(pre.records@, self.records@, principal, |r: Record<K, F, R, W>| r.pending as int);
        };
    }
}

}
