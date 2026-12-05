//! Overlapping selection reasons for prepared source-destination pairs.

mod membership;

pub use membership::{Declaration, InterestId, Membership, SourceFilter};

use std::{
    collections::{HashMap, HashSet},
    hash::Hash,
    mem,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectionPolicy {
    All,
    Allocated,
}

#[derive(Debug)]
struct Reasons<R> {
    automatic: HashSet<R>,
    allocatable: HashSet<R>,
    allocated: bool,
}

impl<R> Default for Reasons<R> {
    fn default() -> Self {
        Self {
            automatic: HashSet::new(),
            allocatable: HashSet::new(),
            allocated: false,
        }
    }
}

impl<R> Reasons<R> {
    fn set(&mut self, policy: SelectionPolicy) -> &mut HashSet<R> {
        match policy {
            SelectionPolicy::All => &mut self.automatic,
            SelectionPolicy::Allocated => &mut self.allocatable,
        }
    }
}

/// A destination appears once per source, however many declarations match it.
/// Each reason must be withdrawn independently. Allocation cannot outlive the
/// last reason that permits allocation.
#[derive(Debug)]
pub struct Interests<S, D, R> {
    by_source: HashMap<S, HashMap<D, Reasons<R>>>,
}

impl<S, D, R> Default for Interests<S, D, R> {
    fn default() -> Self {
        Self {
            by_source: HashMap::new(),
        }
    }
}

impl<S, D, R> Interests<S, D, R>
where
    S: Copy + Eq + Hash,
    D: Copy + Eq + Hash,
    R: Eq + Hash,
{
    pub fn insert(&mut self, source: S, dest: D, id: R, policy: SelectionPolicy) -> bool {
        self.by_source
            .entry(source)
            .or_default()
            .entry(dest)
            .or_default()
            .set(policy)
            .insert(id)
    }

    pub fn remove(&mut self, source: &S, dest: D, id: &R, policy: SelectionPolicy) -> bool {
        let Some(destinations) = self.by_source.get_mut(source) else {
            return false;
        };
        let Some(reasons) = destinations.get_mut(&dest) else {
            return false;
        };
        let removed = reasons.set(policy).remove(id);
        if reasons.allocatable.is_empty() {
            reasons.allocated = false;
        }
        if reasons.automatic.is_empty() && reasons.allocatable.is_empty() {
            destinations.remove(&dest);
        }
        if destinations.is_empty() {
            self.by_source.remove(source);
        }
        removed
    }

    pub fn remove_source(&mut self, source: &S) {
        self.by_source.remove(source);
    }

    pub fn contains(&self, source: &S, dest: D) -> bool {
        self.by_source
            .get(source)
            .is_some_and(|destinations| destinations.contains_key(&dest))
    }

    pub fn candidates(&self, source: S) -> impl Iterator<Item = D> + '_ {
        self.by_source
            .get(&source)
            .into_iter()
            .flat_map(HashMap::keys)
            .copied()
    }

    pub fn selections(&self, source: S) -> impl Iterator<Item = (D, bool)> + '_ {
        self.by_source
            .get(&source)
            .into_iter()
            .flatten()
            .map(|(&destination, reasons)| {
                (
                    destination,
                    !reasons.automatic.is_empty() || reasons.allocated,
                )
            })
    }

    pub fn active(&self, source: S) -> impl Iterator<Item = D> + '_ {
        self.selections(source)
            .filter_map(|(destination, selected)| selected.then_some(destination))
    }

    pub fn activate(&mut self, source: &S, dest: D) -> bool {
        let Some(reasons) = self
            .by_source
            .get_mut(source)
            .and_then(|row| row.get_mut(&dest))
        else {
            return false;
        };
        if reasons.allocatable.is_empty() {
            return false;
        }
        !mem::replace(&mut reasons.allocated, true)
    }

    pub fn deactivate(&mut self, source: &S, dest: D) -> bool {
        self.by_source
            .get_mut(source)
            .and_then(|row| row.get_mut(&dest))
            .is_some_and(|reasons| mem::take(&mut reasons.allocated))
    }
}
