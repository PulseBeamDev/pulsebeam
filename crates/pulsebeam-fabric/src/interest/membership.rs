use std::{
    collections::{HashMap, HashSet, hash_map::Entry},
    hash::Hash,
};

use slotmap::{SlotMap, new_key_type};

use super::{Interests, SelectionPolicy};

new_key_type! {
    pub struct InterestId;
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SourceFilter<S, P, K> {
    pub source: Option<S>,
    pub publisher: Option<P>,
    pub kind: Option<K>,
    pub label: Option<String>,
}

impl<S, P, K> SourceFilter<S, P, K> {
    pub fn exact(source: S) -> Self {
        Self {
            source: Some(source),
            publisher: None,
            kind: None,
            label: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Declaration<S, D, P, K> {
    pub subscriber: D,
    pub selector: SourceFilter<S, P, K>,
    pub selection: SelectionPolicy,
    pub owned_ref: Option<u64>,
}

#[derive(Debug)]
struct SourceName<P, K> {
    publisher: P,
    kind: K,
    label: Option<String>,
}

enum Anchor<'a, S, P, K> {
    Source(S),
    Publisher(P),
    Label(&'a str),
    Kind(K),
    Any,
}

impl<S: Copy + Eq, P: Copy + Eq, K: Copy + Eq> SourceFilter<S, P, K> {
    fn matches(&self, source: S, name: &SourceName<P, K>) -> bool {
        self.source.is_none_or(|v| v == source)
            && self.publisher.is_none_or(|v| v == name.publisher)
            && self.kind.is_none_or(|v| v == name.kind)
            && self
                .label
                .as_deref()
                .is_none_or(|v| name.label.as_deref() == Some(v))
    }

    fn anchor(&self) -> Anchor<'_, S, P, K> {
        if let Some(source) = self.source {
            Anchor::Source(source)
        } else if let Some(publisher) = self.publisher {
            Anchor::Publisher(publisher)
        } else if let Some(label) = self.label.as_deref() {
            Anchor::Label(label)
        } else if let Some(kind) = self.kind {
            Anchor::Kind(kind)
        } else {
            Anchor::Any
        }
    }
}

#[derive(Debug)]
struct Facets<P, K, V> {
    publishers: HashMap<P, HashSet<V>>,
    kinds: HashMap<K, HashSet<V>>,
    labels: HashMap<String, HashSet<V>>,
}

impl<P, K, V> Default for Facets<P, K, V> {
    fn default() -> Self {
        Self {
            publishers: HashMap::new(),
            kinds: HashMap::new(),
            labels: HashMap::new(),
        }
    }
}

#[derive(Debug)]
struct InterestIndex<S, D, P, K> {
    declarations: SlotMap<InterestId, Declaration<S, D, P, K>>,
    exact: HashMap<S, HashSet<InterestId>>,
    facets: Facets<P, K, InterestId>,
    unconstrained: HashSet<InterestId>,
}

impl<S, D, P, K> Default for InterestIndex<S, D, P, K> {
    fn default() -> Self {
        Self {
            declarations: SlotMap::with_key(),
            exact: HashMap::new(),
            facets: Facets::default(),
            unconstrained: HashSet::new(),
        }
    }
}

impl<S, D, P, K> InterestIndex<S, D, P, K>
where
    S: Copy + Eq + Hash,
    P: Copy + Eq + Hash,
    K: Copy + Eq + Hash,
{
    fn insert(&mut self, declaration: Declaration<S, D, P, K>) -> InterestId {
        self.declarations.insert_with_key(|id| {
            match declaration.selector.anchor() {
                Anchor::Source(source) => self.exact.entry(source).or_default().insert(id),
                Anchor::Publisher(publisher) => self
                    .facets
                    .publishers
                    .entry(publisher)
                    .or_default()
                    .insert(id),
                Anchor::Label(label) => self
                    .facets
                    .labels
                    .entry(label.to_owned())
                    .or_default()
                    .insert(id),
                Anchor::Kind(kind) => self.facets.kinds.entry(kind).or_default().insert(id),
                Anchor::Any => self.unconstrained.insert(id),
            };
            declaration
        })
    }

    fn remove(&mut self, id: InterestId) -> Option<Declaration<S, D, P, K>> {
        let declaration = self.declarations.remove(id)?;
        match declaration.selector.anchor() {
            Anchor::Source(source) => remove(&mut self.exact, source, id),
            Anchor::Publisher(publisher) => {
                remove(&mut self.facets.publishers, publisher, id);
            }
            Anchor::Label(label) => {
                remove(&mut self.facets.labels, label.to_owned(), id);
            }
            Anchor::Kind(kind) => remove(&mut self.facets.kinds, kind, id),
            Anchor::Any => {
                self.unconstrained.remove(&id);
            }
        }
        Some(declaration)
    }

    fn matching<'a>(
        &'a self,
        source: S,
        name: &'a SourceName<P, K>,
    ) -> impl Iterator<Item = (InterestId, &'a Declaration<S, D, P, K>)> + 'a {
        [
            self.exact.get(&source),
            self.facets.publishers.get(&name.publisher),
            self.facets.kinds.get(&name.kind),
            name.label
                .as_ref()
                .and_then(|label| self.facets.labels.get(label)),
            Some(&self.unconstrained),
        ]
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(move |&id| {
            let declaration = self.declarations.get(id)?;
            declaration
                .selector
                .matches(source, name)
                .then_some((id, declaration))
        })
    }
}

/// Desired membership for one authorized namespace. Activation here reflects
/// selection policy, not an installed binding or permission to send media.
#[derive(Debug)]
pub struct Membership<S, D, P, K> {
    sources: HashMap<S, SourceName<P, K>>,
    source_facets: Facets<P, K, S>,
    interests: Interests<S, D, InterestId>,
    index: InterestIndex<S, D, P, K>,
    by_subscriber: HashMap<D, HashSet<InterestId>>,
    by_ref: HashMap<(D, u64), InterestId>,
}

impl<S, D, P, K> Default for Membership<S, D, P, K> {
    fn default() -> Self {
        Self {
            sources: HashMap::new(),
            source_facets: Facets::default(),
            interests: Interests::default(),
            index: InterestIndex::default(),
            by_subscriber: HashMap::new(),
            by_ref: HashMap::new(),
        }
    }
}

impl<S, D, P, K> Membership<S, D, P, K>
where
    S: Copy + Eq + Hash,
    D: Copy + Eq + Hash,
    P: Copy + Eq + Hash,
    K: Copy + Eq + Hash,
{
    pub fn publish(&mut self, source: S, publisher: P, kind: K, label: Option<String>) -> bool {
        let Entry::Vacant(entry) = self.sources.entry(source) else {
            return false;
        };
        if let Some(label) = label.as_ref() {
            self.source_facets
                .labels
                .entry(label.clone())
                .or_default()
                .insert(source);
        }
        self.source_facets
            .publishers
            .entry(publisher)
            .or_default()
            .insert(source);
        self.source_facets
            .kinds
            .entry(kind)
            .or_default()
            .insert(source);
        let name = entry.insert(SourceName {
            publisher,
            kind,
            label,
        });
        for (id, declaration) in self.index.matching(source, name) {
            let inserted =
                self.interests
                    .insert(source, declaration.subscriber, id, declaration.selection);
            debug_assert!(inserted);
        }
        true
    }

    pub fn unpublish(&mut self, source: S) {
        let Some(name) = self.sources.remove(&source) else {
            return;
        };
        // An exact owned declaration authorizes this presentation only. It
        // cannot follow a later publication that happens to reuse its key.
        let owned = self
            .index
            .exact
            .get(&source)
            .into_iter()
            .flatten()
            .copied()
            .filter(|&id| {
                self.index
                    .declarations
                    .get(id)
                    .is_some_and(|d| d.owned_ref.is_some())
            })
            .collect::<Vec<_>>();
        for id in owned {
            self.withdraw(id);
        }
        remove(&mut self.source_facets.publishers, name.publisher, source);
        remove(&mut self.source_facets.kinds, name.kind, source);
        if let Some(label) = name.label {
            remove(&mut self.source_facets.labels, label, source);
        }
        self.interests.remove_source(&source);
    }

    pub fn declare(
        &mut self,
        subscriber: D,
        selector: SourceFilter<S, P, K>,
        selection: SelectionPolicy,
    ) -> InterestId {
        self.insert(Declaration {
            subscriber,
            selector,
            selection,
            owned_ref: None,
        })
    }

    pub fn set_exact(
        &mut self,
        subscriber: D,
        reference: u64,
        source: S,
        selection: SelectionPolicy,
    ) -> bool {
        let selector = SourceFilter::exact(source);
        if let Some(&previous) = self.by_ref.get(&(subscriber, reference)) {
            if self
                .index
                .declarations
                .get(previous)
                .is_none_or(|d| d.selector != selector)
            {
                return false;
            }
            self.withdraw(previous);
        }
        let id = self.insert(Declaration {
            subscriber,
            selector,
            selection,
            owned_ref: Some(reference),
        });
        self.by_ref.insert((subscriber, reference), id);
        true
    }

    fn insert(&mut self, declaration: Declaration<S, D, P, K>) -> InterestId {
        let sources = self.matching_sources(&declaration.selector);
        let subscriber = declaration.subscriber;
        let selection = declaration.selection;
        let id = self.index.insert(declaration);
        self.by_subscriber.entry(subscriber).or_default().insert(id);
        for source in sources {
            let inserted = self.interests.insert(source, subscriber, id, selection);
            debug_assert!(inserted);
        }
        id
    }

    pub fn withdraw_exact(
        &mut self,
        subscriber: D,
        reference: u64,
    ) -> Option<Declaration<S, D, P, K>> {
        let id = *self.by_ref.get(&(subscriber, reference))?;
        self.withdraw(id)
    }

    pub fn withdraw_matching(
        &mut self,
        subscriber: D,
        selector: &SourceFilter<S, P, K>,
    ) -> Option<Declaration<S, D, P, K>> {
        let id = self
            .by_subscriber
            .get(&subscriber)?
            .iter()
            .copied()
            .find(|&id| {
                self.index
                    .declarations
                    .get(id)
                    .is_some_and(|d| d.owned_ref.is_none() && d.selector == *selector)
            })?;
        self.withdraw(id)
    }

    pub fn withdraw_subscriber(&mut self, subscriber: D) {
        let ids = self
            .by_subscriber
            .get(&subscriber)
            .into_iter()
            .flatten()
            .copied()
            .collect::<Vec<_>>();
        for id in ids {
            self.withdraw(id);
        }
    }

    fn withdraw(&mut self, id: InterestId) -> Option<Declaration<S, D, P, K>> {
        let declaration = self.index.remove(id)?;
        let subscriber = declaration.subscriber;
        if let Some(reference) = declaration.owned_ref {
            self.by_ref.remove(&(subscriber, reference));
        }
        remove(&mut self.by_subscriber, subscriber, id);
        for source in self.matching_sources(&declaration.selector) {
            self.interests
                .remove(&source, subscriber, &id, declaration.selection);
        }
        Some(declaration)
    }

    pub fn exact_declarations(&self, source: S) -> impl Iterator<Item = &Declaration<S, D, P, K>> {
        self.index
            .exact
            .get(&source)
            .into_iter()
            .flatten()
            .filter_map(|&id| self.index.declarations.get(id))
    }

    pub fn matching(&self, source: S) -> impl Iterator<Item = &Declaration<S, D, P, K>> {
        self.sources.get(&source).into_iter().flat_map(move |name| {
            self.index
                .matching(source, name)
                .map(|(_, declaration)| declaration)
        })
    }

    pub fn matching_sources(&self, selector: &SourceFilter<S, P, K>) -> Vec<S> {
        let ids = match selector.anchor() {
            Anchor::Source(source) => {
                return Some(source)
                    .into_iter()
                    .filter(|&source| {
                        self.sources
                            .get(&source)
                            .is_some_and(|name| selector.matches(source, name))
                    })
                    .collect();
            }
            Anchor::Publisher(publisher) => self.source_facets.publishers.get(&publisher),
            Anchor::Label(label) => self.source_facets.labels.get(label),
            Anchor::Kind(kind) => self.source_facets.kinds.get(&kind),
            Anchor::Any => return self.sources.keys().copied().collect(),
        };
        ids.into_iter()
            .flatten()
            .copied()
            .filter(|&source| {
                self.sources
                    .get(&source)
                    .is_some_and(|name| selector.matches(source, name))
            })
            .collect()
    }

    pub fn published_by(&self, publisher: P) -> impl Iterator<Item = S> + '_ {
        self.source_facets
            .publishers
            .get(&publisher)
            .into_iter()
            .flatten()
            .copied()
    }

    pub fn has_declarations(&self) -> bool {
        !self.index.declarations.is_empty()
    }

    pub fn contains(&self, source: S, subscriber: D) -> bool {
        self.interests.contains(&source, subscriber)
    }

    pub fn candidates(&self, source: S) -> impl Iterator<Item = D> + '_ {
        self.interests.candidates(source)
    }

    pub fn active(&self, source: S) -> impl Iterator<Item = D> + '_ {
        self.interests.active(source)
    }

    pub fn activate(&mut self, source: S, subscriber: D) -> bool {
        self.interests.activate(&source, subscriber)
    }

    pub fn deactivate(&mut self, source: S, subscriber: D) -> bool {
        self.interests.deactivate(&source, subscriber)
    }
}

fn remove<K: Eq + Hash, V: Eq + Hash>(map: &mut HashMap<K, HashSet<V>>, key: K, value: V) {
    let Entry::Occupied(mut entry) = map.entry(key) else {
        debug_assert!(false, "indexed entry must exist");
        return;
    };
    let removed = entry.get_mut().remove(&value);
    debug_assert!(removed);
    if entry.get().is_empty() {
        entry.remove();
    }
}
