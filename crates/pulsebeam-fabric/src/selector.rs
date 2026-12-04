//! Indexed matching over typed names. The caller supplies the effective
//! namespace and checks authority for the emitted candidates.

mod watches;

pub use watches::{SourceWatch, SourceWatches};

use std::{
    collections::{BTreeMap, HashMap, HashSet, btree_map::Entry},
    hash::Hash,
    num::NonZeroUsize,
    ops::Bound,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Component<T> {
    Literal(T),
    /// Match exactly one component, not an arbitrary suffix.
    Any,
}

impl<T: Copy + Eq> Component<T> {
    pub fn literal(self) -> Option<T> {
        match self {
            Self::Literal(value) => Some(value),
            Self::Any => None,
        }
    }

    pub fn matches(self, actual: T) -> bool {
        self.literal().is_none_or(|expected| expected == actual)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Selector<N, R, P, K, T> {
    pub project: Component<N>,
    pub room: Component<R>,
    pub participant: Component<P>,
    pub kind: Component<K>,
    pub track: Component<T>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Name<R, P, K, T> {
    pub room: R,
    pub participant: P,
    pub kind: K,
    pub track: T,
}

// Absent suffixes are seek bounds only, before concrete names with that prefix.
type Position<R, P, K, T> = (R, Option<P>, Option<(K, T)>);
type Names<R, P, K, T, Id> = BTreeMap<Position<R, P, K, T>, HashSet<Id>>;

impl<R, P, K, T> Name<R, P, K, T> {
    fn position(self) -> Position<R, P, K, T> {
        (
            self.room,
            Some(self.participant),
            Some((self.kind, self.track)),
        )
    }
}

#[derive(Debug)]
pub struct NamedSources<N, R, P, K, T, Id> {
    namespaces: HashMap<N, Names<R, P, K, T, Id>>,
}

impl<N, R, P, K, T, Id> Default for NamedSources<N, R, P, K, T, Id> {
    fn default() -> Self {
        Self {
            namespaces: HashMap::new(),
        }
    }
}

impl<N, R, P, K, T, Id> NamedSources<N, R, P, K, T, Id>
where
    N: Copy + Eq + Hash,
    R: Copy + Ord,
    P: Copy + Ord,
    K: Copy + Ord,
    T: Copy + Ord,
    Id: Copy + Eq + Hash,
{
    pub fn insert(&mut self, namespace: N, name: Name<R, P, K, T>, id: Id) -> bool {
        self.namespaces
            .entry(namespace)
            .or_default()
            .entry(name.position())
            .or_default()
            .insert(id)
    }

    pub fn remove(&mut self, namespace: N, name: Name<R, P, K, T>, id: Id) -> bool {
        let Some(index) = self.namespaces.get_mut(&namespace) else {
            return false;
        };
        let Entry::Occupied(mut entry) = index.entry(name.position()) else {
            return false;
        };
        let removed = entry.get_mut().remove(&id);
        if entry.get().is_empty() {
            entry.remove();
        }
        if index.is_empty() {
            self.namespaces.remove(&namespace);
        }
        removed
    }

    pub fn exact(&self, namespace: N, name: Name<R, P, K, T>) -> impl Iterator<Item = Id> + '_ {
        self.namespaces
            .get(&namespace)
            .and_then(|index| index.get(&name.position()))
            .into_iter()
            .flat_map(|publications| publications.iter().copied())
    }

    /// Budget indexed names, not publications or successful matches. Return
    /// the last inspected name if another step may be needed. A wildcard in
    /// the first component never escapes the supplied namespace.
    pub fn scan(
        &self,
        namespace: N,
        selector: Selector<N, R, P, K, T>,
        after: Option<Name<R, P, K, T>>,
        budget: NonZeroUsize,
        mut visit: impl FnMut(Name<R, P, K, T>),
    ) -> Option<Name<R, P, K, T>> {
        if !selector.project.matches(namespace) {
            return None;
        }
        let index = self.namespaces.get(&namespace)?;
        let room = selector.room.literal();
        let participant = selector.participant.literal();
        let kind = selector.kind.literal();
        let track = selector.track.literal();
        let prefix =
            room.map(|room| (room, participant, participant.and_then(|_| kind.zip(track))));
        let start = match (after.map(Name::position), prefix) {
            (Some(after), Some(prefix)) if after < prefix => Bound::Included(prefix),
            (Some(after), _) => Bound::Excluded(after),
            (None, Some(prefix)) => Bound::Included(prefix),
            (None, None) => Bound::Unbounded,
        };
        let mut entries = index
            .range((start, Bound::Unbounded))
            .take_while(|((r, p, k), _)| {
                prefix.is_none_or(|(room, publisher, track)| {
                    *r == room
                        && publisher.is_none_or(|publisher| *p == Some(publisher))
                        && track.is_none_or(|track| *k == Some(track))
                })
            });
        let mut last = None;
        for (&(room, participant, kind_track), _) in entries.by_ref().take(budget.get()) {
            let (Some(participant), Some((kind, track))) = (participant, kind_track) else {
                return None;
            };
            let name = Name {
                room,
                participant,
                kind,
                track,
            };
            last = Some(name);
            if selector.participant.matches(name.participant)
                && selector.kind.matches(name.kind)
                && selector.track.matches(name.track)
            {
                visit(name);
            }
        }
        entries.next().and(last)
    }
}
