use std::{
    collections::{BTreeMap, BTreeSet},
    ops::Bound::{Excluded, Unbounded},
};

use super::{Component, Name, Selector};

/// A product source lookup or a regional selector in one authorized namespace.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum SourceWatch<N, R, P, K, T> {
    Exact(N, Name<R, P, K, T>),
    Selector(N, Selector<N, R, P, K, T>),
}

impl<N: Copy, R: Copy, P: Copy, K: Copy, T: Copy> SourceWatch<N, R, P, K, T> {
    pub fn scope(self) -> (N, Selector<N, R, P, K, T>) {
        match self {
            Self::Exact(namespace, name) => (
                namespace,
                Selector {
                    project: Component::Literal(namespace),
                    room: Component::Literal(name.room),
                    participant: Component::Literal(name.participant),
                    kind: Component::Literal(name.kind),
                    track: Component::Literal(name.track),
                },
            ),
            Self::Selector(namespace, selector) => (namespace, selector),
        }
    }

    fn matching(namespace: N, name: Name<R, P, K, T>) -> impl Iterator<Item = Self> {
        use Component::{Any, Literal};
        std::iter::once(Self::Exact(namespace, name)).chain(
            [Any, Literal(name.room)].into_iter().flat_map(move |room| {
                [Any, Literal(name.participant)]
                    .into_iter()
                    .flat_map(move |participant| {
                        [Any, Literal(name.kind)].into_iter().flat_map(move |kind| {
                            [Any, Literal(name.track)].into_iter().map(move |track| {
                                Self::Selector(
                                    namespace,
                                    Selector {
                                        project: Any,
                                        room,
                                        participant,
                                        kind,
                                        track,
                                    },
                                )
                            })
                        })
                    })
            }),
        )
    }
}

type Owner<C> = (C, u64);

struct Wake<C> {
    after: Option<Owner<C>>,
    repeat: bool,
}

struct Watchers<C> {
    owners: BTreeSet<Owner<C>>,
    wake: Option<Wake<C>>,
}

/// The inverted index for source observations. A wake invalidates a lookup;
/// it neither grants media nor promises the source is still present.
pub struct SourceWatches<C, Q> {
    by_owner: BTreeMap<Owner<C>, Q>,
    by_query: BTreeMap<Q, Watchers<C>>,
    ready: BTreeSet<Q>,
    last_query: Option<Q>,
}

impl<C, Q> Default for SourceWatches<C, Q> {
    fn default() -> Self {
        Self {
            by_owner: BTreeMap::new(),
            by_query: BTreeMap::new(),
            ready: BTreeSet::new(),
            last_query: None,
        }
    }
}

impl<C: Copy + Ord, Q: Copy + Ord> SourceWatches<C, Q> {
    pub fn watch(&self, owner: Owner<C>) -> Option<Q> {
        self.by_owner.get(&owner).copied()
    }

    pub fn owners_after(&self, after: Option<Owner<C>>) -> impl Iterator<Item = Owner<C>> + '_ {
        self.by_owner
            .range((after.map_or(Unbounded, Excluded), Unbounded))
            .map(|(&owner, _)| owner)
    }

    fn set(&mut self, owner: Owner<C>, query: Option<Q>) {
        if self.watch(owner) == query {
            return;
        }
        if let Some(previous) = self.by_owner.remove(&owner)
            && let Some(watchers) = self.by_query.get_mut(&previous)
        {
            watchers.owners.remove(&owner);
            if watchers.owners.is_empty() {
                self.by_query.remove(&previous);
                self.ready.remove(&previous);
            }
        }
        if let Some(query) = query {
            self.by_owner.insert(owner, query);
            self.by_query
                .entry(query)
                .or_insert_with(|| Watchers {
                    owners: BTreeSet::new(),
                    wake: None,
                })
                .owners
                .insert(owner);
        }
    }

    pub fn remove_connection(&mut self, connection: C) {
        let owners: Vec<_> = self
            .by_owner
            .range((connection, 0)..=(connection, u64::MAX))
            .map(|(&owner, _)| owner)
            .collect();
        for owner in owners {
            self.set(owner, None);
        }
    }

    fn queue(&mut self, query: Q) {
        if let Some(watchers) = self.by_query.get_mut(&query) {
            match &mut watchers.wake {
                Some(wake) => wake.repeat = true,
                None => {
                    watchers.wake = Some(Wake {
                        after: None,
                        repeat: false,
                    });
                    self.ready.insert(query);
                }
            }
        }
    }

    /// Service one query and at most one owner. Backpressure keeps that owner
    /// pending but does not prevent other queries from advancing.
    pub fn service_next(&mut self, deliver: impl FnOnce(Owner<C>, Q) -> bool) -> bool {
        let query = self
            .ready
            .range((self.last_query.map_or(Unbounded, Excluded), Unbounded))
            .next()
            .or_else(|| self.ready.first())
            .copied();
        let Some(query) = query else {
            return false;
        };
        self.last_query = Some(query);
        let Some(watchers) = self.by_query.get_mut(&query) else {
            self.ready.remove(&query);
            return true;
        };
        let Some(wake) = &mut watchers.wake else {
            self.ready.remove(&query);
            return true;
        };
        let mut owners = watchers
            .owners
            .range((wake.after.map_or(Unbounded, Excluded), Unbounded));
        if let Some(&owner) = owners.next() {
            if !deliver(owner, query) {
                return true;
            }
            if owners.next().is_some() {
                wake.after = Some(owner);
                return true;
            }
        }
        if wake.repeat {
            *wake = Wake {
                after: None,
                repeat: false,
            };
        } else {
            watchers.wake = None;
            self.ready.remove(&query);
        }
        true
    }
}

impl<C, N, R, P, K, T> SourceWatches<C, SourceWatch<N, R, P, K, T>>
where
    C: Copy + Ord,
    N: Copy + Ord,
    R: Copy + Ord,
    P: Copy + Ord,
    K: Copy + Ord,
    T: Copy + Ord,
{
    pub fn set_exact(&mut self, owner: Owner<C>, namespace: N, name: Option<Name<R, P, K, T>>) {
        self.set(owner, name.map(|name| SourceWatch::Exact(namespace, name)));
    }

    pub fn sync_selectors(
        &mut self,
        connection: C,
        namespace: N,
        active: impl Iterator<Item = (u64, Selector<N, R, P, K, T>)>,
    ) {
        let previous: Vec<_> = self
            .by_owner
            .range((connection, 0)..=(connection, u64::MAX))
            .filter_map(|(&owner, query)| {
                matches!(query, SourceWatch::Selector(..)).then_some(owner)
            })
            .collect();
        let mut retained = BTreeSet::new();
        for (reference, mut selector) in active {
            if selector.project.matches(namespace) {
                selector.project = Component::Any;
                let owner = (connection, reference);
                self.set(owner, Some(SourceWatch::Selector(namespace, selector)));
                retained.insert(owner);
            }
        }
        for owner in previous {
            if !retained.contains(&owner) {
                self.set(owner, None);
            }
        }
    }

    pub fn matching_owners(
        &self,
        namespace: N,
        name: Name<R, P, K, T>,
        per_pattern: usize,
    ) -> impl Iterator<Item = Owner<C>> + '_ {
        SourceWatch::matching(namespace, name)
            .filter_map(|query| self.by_query.get(&query))
            .flat_map(move |watchers| watchers.owners.iter().take(per_pattern).copied())
    }

    pub fn observe_source(&mut self, namespace: N, name: Name<R, P, K, T>) {
        for query in SourceWatch::matching(namespace, name) {
            self.queue(query);
        }
    }

    pub fn observe_selector_coverage(&mut self, owner: Owner<C>) {
        if let Some(query @ SourceWatch::Selector(..)) = self.watch(owner) {
            self.queue(query);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Component::{Any, Literal};

    type Watches = SourceWatches<u8, SourceWatch<u8, u8, u8, u8, u8>>;
    const NAME: Name<u8, u8, u8, u8> = Name {
        room: 1,
        participant: 2,
        kind: 3,
        track: 4,
    };

    #[test]
    fn source_change_matches_exact_and_selector_watches_only_in_its_namespace() {
        let mut watches = Watches::default();
        let selector = Selector {
            project: Literal(1),
            room: Any,
            participant: Any,
            kind: Literal(3),
            track: Literal(4),
        };
        watches.sync_selectors(1, 1, [(1, selector)].into_iter());
        watches.sync_selectors(2, 2, [(1, selector)].into_iter());
        watches.sync_selectors(
            3,
            2,
            [(
                1,
                Selector {
                    project: Any,
                    ..selector
                },
            )]
            .into_iter(),
        );
        watches.set_exact((4, 1), 1, Some(NAME));
        watches.set_exact((5, 1), 1, Some(Name { room: 2, ..NAME }));

        assert_eq!(
            watches.owners_after(None).collect::<Vec<_>>(),
            [(1, 1), (3, 1), (4, 1), (5, 1)]
        );
        assert_eq!(
            watches.matching_owners(1, NAME, 1).collect::<Vec<_>>(),
            [(4, 1), (1, 1)]
        );
        watches.observe_source(1, Name { kind: 4, ..NAME });
        watches.observe_source(1, Name { track: 3, ..NAME });
        assert!(!watches.service_next(|_, _| panic!("unmatched source woke a selector")));
        watches.observe_source(1, NAME);
        watches.observe_source(1, Name { room: 3, ..NAME });
        let mut owners = Vec::new();
        while watches.service_next(|owner, _| {
            owners.push(owner);
            true
        }) {}
        assert_eq!(owners, [(4, 1), (1, 1), (1, 1)]);
        watches.sync_selectors(1, 1, std::iter::empty());
        assert_eq!(
            watches.matching_owners(1, NAME, 1).collect::<Vec<_>>(),
            [(4, 1)]
        );
    }

    #[test]
    fn retry_does_not_block_other_watches_and_withdrawal_cancels_pending_wake() {
        let mut watches = Watches::default();
        let other = Name { room: 2, ..NAME };
        watches.set_exact((1, 1), 1, Some(NAME));
        watches.set_exact((1, 2), 1, Some(NAME));
        watches.set_exact((2, 1), 1, Some(other));
        watches.observe_source(1, NAME);
        watches.observe_source(1, other);

        assert!(watches.service_next(|owner, _| {
            assert_eq!(owner, (1, 1));
            false
        }));
        assert!(watches.service_next(|owner, _| {
            assert_eq!(owner, (2, 1));
            true
        }));
        assert!(watches.service_next(|owner, _| {
            assert_eq!(owner, (1, 1));
            true
        }));
        watches.remove_connection(1);
        watches.set_exact((3, 1), 1, Some(NAME));
        assert!(!watches.service_next(|_, _| panic!("withdrawn watch retained its pending wake")));
        assert_eq!(
            watches.owners_after(Some((2, 1))).collect::<Vec<_>>(),
            [(3, 1)]
        );
    }
}
