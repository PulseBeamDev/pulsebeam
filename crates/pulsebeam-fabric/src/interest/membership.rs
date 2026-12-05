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
struct Anchors<S, P, K> {
    exact: HashMap<S, HashSet<InterestId>>,
    facets: Facets<P, K, InterestId>,
    unconstrained: HashSet<InterestId>,
}

impl<S, P, K> Default for Anchors<S, P, K> {
    fn default() -> Self {
        Self {
            exact: HashMap::new(),
            facets: Facets::default(),
            unconstrained: HashSet::new(),
        }
    }
}

impl<S, P, K> Anchors<S, P, K>
where
    S: Copy + Eq + Hash,
    P: Copy + Eq + Hash,
    K: Copy + Eq + Hash,
{
    fn insert(&mut self, id: InterestId, selector: &SourceFilter<S, P, K>) {
        let inserted = match selector.anchor() {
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
        debug_assert!(inserted);
    }

    fn remove(&mut self, id: InterestId, selector: &SourceFilter<S, P, K>) {
        match selector.anchor() {
            Anchor::Source(source) => remove(&mut self.exact, source, id),
            Anchor::Publisher(publisher) => remove(&mut self.facets.publishers, publisher, id),
            Anchor::Label(label) => remove(&mut self.facets.labels, label.to_owned(), id),
            Anchor::Kind(kind) => remove(&mut self.facets.kinds, kind, id),
            Anchor::Any => {
                self.unconstrained.remove(&id);
            }
        }
    }

    fn is_empty(&self) -> bool {
        self.exact.is_empty()
            && self.facets.publishers.is_empty()
            && self.facets.kinds.is_empty()
            && self.facets.labels.is_empty()
            && self.unconstrained.is_empty()
    }

    fn candidates(
        &self,
        source: S,
        name: &SourceName<P, K>,
    ) -> impl Iterator<Item = InterestId> + use<'_, S, P, K> {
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
        .copied()
    }
}

type Declarations<N, S, D, P, K> = SlotMap<InterestId, (N, Declaration<S, D, P, K>)>;

/// Desired membership for authorized namespaces. Selection does not install a
/// binding or confer permission to send media.
#[derive(Debug)]
pub struct Membership<N, S, D, P, K> {
    sources: HashMap<S, (N, SourceName<P, K>)>,
    source_facets: HashMap<N, Facets<P, K, S>>,
    interests: Interests<S, D, InterestId>,
    declarations: Declarations<N, S, D, P, K>,
    anchors: HashMap<N, Anchors<S, P, K>>,
    by_subscriber: HashMap<D, HashSet<InterestId>>,
    by_ref: HashMap<(N, D, u64), InterestId>,
}

impl<N, S, D, P, K> Default for Membership<N, S, D, P, K> {
    fn default() -> Self {
        Self {
            sources: HashMap::new(),
            source_facets: HashMap::new(),
            interests: Interests::default(),
            declarations: SlotMap::with_key(),
            anchors: HashMap::new(),
            by_subscriber: HashMap::new(),
            by_ref: HashMap::new(),
        }
    }
}

impl<N, S, D, P, K> Membership<N, S, D, P, K>
where
    N: Copy + Eq + Hash,
    S: Copy + Eq + Hash,
    D: Copy + Eq + Hash,
    P: Copy + Eq + Hash,
    K: Copy + Eq + Hash,
{
    pub fn publish(
        &mut self,
        namespace: N,
        source: S,
        publisher: P,
        kind: K,
        label: Option<String>,
    ) -> bool {
        let Entry::Vacant(entry) = self.sources.entry(source) else {
            return false;
        };
        let facets = self.source_facets.entry(namespace).or_default();
        if let Some(label) = label.as_ref() {
            facets
                .labels
                .entry(label.clone())
                .or_default()
                .insert(source);
        }
        facets
            .publishers
            .entry(publisher)
            .or_default()
            .insert(source);
        facets.kinds.entry(kind).or_default().insert(source);
        let (_, name) = entry.insert((
            namespace,
            SourceName {
                publisher,
                kind,
                label,
            },
        ));
        for (id, declaration) in matching(
            self.anchors.get(&namespace),
            &self.declarations,
            source,
            name,
        ) {
            let inserted =
                self.interests
                    .insert(source, declaration.subscriber, id, declaration.selection);
            debug_assert!(inserted);
        }
        true
    }

    pub fn unpublish(&mut self, source: S) {
        let Some((namespace, name)) = self.sources.remove(&source) else {
            return;
        };
        // Owned exact declarations do not follow a replacement publication.
        let owned = self
            .exact_ids(namespace, source)
            .filter(|&id| {
                self.declarations
                    .get(id)
                    .is_some_and(|(_, d)| d.owned_ref.is_some())
            })
            .collect::<Vec<_>>();
        for id in owned {
            self.withdraw(id, |_, _| {});
        }
        if let Entry::Occupied(mut entry) = self.source_facets.entry(namespace) {
            let facets = entry.get_mut();
            remove(&mut facets.publishers, name.publisher, source);
            remove(&mut facets.kinds, name.kind, source);
            if let Some(label) = name.label {
                remove(&mut facets.labels, label, source);
            }
            if facets.publishers.is_empty() {
                entry.remove();
            }
        }
        self.interests.remove_source(&source);
    }

    pub fn declare(
        &mut self,
        namespace: N,
        subscriber: D,
        selector: SourceFilter<S, P, K>,
        selection: SelectionPolicy,
    ) -> InterestId {
        self.insert(
            namespace,
            Declaration {
                subscriber,
                selector,
                selection,
                owned_ref: None,
            },
        )
    }

    pub fn set_exact(
        &mut self,
        namespace: N,
        subscriber: D,
        reference: u64,
        source: S,
        selection: SelectionPolicy,
    ) -> bool {
        let selector = SourceFilter::exact(source);
        let key = (namespace, subscriber, reference);
        if let Some(&previous) = self.by_ref.get(&key) {
            if self
                .declarations
                .get(previous)
                .is_none_or(|(_, d)| d.selector != selector)
            {
                return false;
            }
            self.withdraw(previous, |_, _| {});
        }
        let id = self.insert(
            namespace,
            Declaration {
                subscriber,
                selector,
                selection,
                owned_ref: Some(reference),
            },
        );
        self.by_ref.insert(key, id);
        true
    }

    fn insert(&mut self, namespace: N, declaration: Declaration<S, D, P, K>) -> InterestId {
        let sources = self.matching_sources(namespace, &declaration.selector);
        let subscriber = declaration.subscriber;
        let selection = declaration.selection;
        let id = self.declarations.insert_with_key(|id| {
            self.anchors
                .entry(namespace)
                .or_default()
                .insert(id, &declaration.selector);
            (namespace, declaration)
        });
        self.by_subscriber.entry(subscriber).or_default().insert(id);
        for source in sources {
            let inserted = self.interests.insert(source, subscriber, id, selection);
            debug_assert!(inserted);
        }
        id
    }

    pub fn exact_declaration(
        &self,
        namespace: N,
        subscriber: D,
        reference: u64,
    ) -> Option<&Declaration<S, D, P, K>> {
        let id = *self.by_ref.get(&(namespace, subscriber, reference))?;
        self.declarations
            .get(id)
            .map(|(_, declaration)| declaration)
    }

    pub fn withdraw_exact(
        &mut self,
        namespace: N,
        subscriber: D,
        reference: u64,
    ) -> Option<Declaration<S, D, P, K>> {
        let id = *self.by_ref.get(&(namespace, subscriber, reference))?;
        self.withdraw(id, |_, _| {})
    }

    pub fn withdraw_matching(
        &mut self,
        namespace: N,
        subscriber: D,
        selector: &SourceFilter<S, P, K>,
    ) -> Option<Declaration<S, D, P, K>> {
        let id = self
            .by_subscriber
            .get(&subscriber)?
            .iter()
            .copied()
            .find(|&id| {
                self.declarations.get(id).is_some_and(|(scope, d)| {
                    *scope == namespace && d.owned_ref.is_none() && d.selector == *selector
                })
            })?;
        self.withdraw(id, |_, _| {})
    }

    pub fn withdraw_subscriber(&mut self, subscriber: D, mut affected: impl FnMut(N, S)) {
        let ids = self
            .by_subscriber
            .get(&subscriber)
            .into_iter()
            .flatten()
            .copied()
            .collect::<Vec<_>>();
        for id in ids {
            self.withdraw(id, &mut affected);
        }
    }

    fn withdraw(
        &mut self,
        id: InterestId,
        mut affected: impl FnMut(N, S),
    ) -> Option<Declaration<S, D, P, K>> {
        let (namespace, declaration) = self.declarations.remove(id)?;
        let subscriber = declaration.subscriber;
        if let Some(reference) = declaration.owned_ref {
            self.by_ref.remove(&(namespace, subscriber, reference));
        }
        remove(&mut self.by_subscriber, subscriber, id);
        if let Entry::Occupied(mut entry) = self.anchors.entry(namespace) {
            entry.get_mut().remove(id, &declaration.selector);
            if entry.get().is_empty() {
                entry.remove();
            }
        }
        for source in self.matching_sources(namespace, &declaration.selector) {
            let removed = self
                .interests
                .remove(&source, subscriber, &id, declaration.selection);
            debug_assert!(removed);
            if removed && !self.interests.contains(&source, subscriber) {
                affected(namespace, source);
            }
        }
        Some(declaration)
    }

    fn exact_ids(&self, namespace: N, source: S) -> impl Iterator<Item = InterestId> + '_ {
        self.anchors
            .get(&namespace)
            .and_then(|index| index.exact.get(&source))
            .into_iter()
            .flatten()
            .copied()
    }

    pub fn exact_declarations(
        &self,
        namespace: N,
        source: S,
    ) -> impl Iterator<Item = &Declaration<S, D, P, K>> {
        self.exact_ids(namespace, source)
            .filter_map(|id| self.declarations.get(id).map(|(_, d)| d))
    }

    pub fn matching(&self, source: S) -> impl Iterator<Item = &Declaration<S, D, P, K>> {
        self.sources
            .get(&source)
            .into_iter()
            .flat_map(move |(namespace, name)| {
                matching(
                    self.anchors.get(namespace),
                    &self.declarations,
                    source,
                    name,
                )
                .map(|(_, d)| d)
            })
    }

    pub fn matching_sources(&self, namespace: N, selector: &SourceFilter<S, P, K>) -> Vec<S> {
        let eligible = |&source: &S| {
            self.sources
                .get(&source)
                .is_some_and(|(scope, name)| *scope == namespace && selector.matches(source, name))
        };
        if let Some(source) = selector.source {
            return Some(source).into_iter().filter(eligible).collect();
        }
        let Some(facets) = self.source_facets.get(&namespace) else {
            return Vec::new();
        };
        let ids = match selector.anchor() {
            Anchor::Source(_) => return Vec::new(),
            Anchor::Publisher(publisher) => facets.publishers.get(&publisher),
            Anchor::Label(label) => facets.labels.get(label),
            Anchor::Kind(kind) => facets.kinds.get(&kind),
            Anchor::Any => return facets.publishers.values().flatten().copied().collect(),
        };
        ids.into_iter()
            .flatten()
            .copied()
            .filter(eligible)
            .collect()
    }

    pub fn published_by(&self, namespace: N, publisher: P) -> impl Iterator<Item = S> + '_ {
        self.source_facets
            .get(&namespace)
            .and_then(|facets| facets.publishers.get(&publisher))
            .into_iter()
            .flatten()
            .copied()
    }

    pub fn has_declarations(&self, namespace: N) -> bool {
        self.anchors.contains_key(&namespace)
    }

    pub fn candidates(&self, source: S) -> impl Iterator<Item = D> + '_ {
        self.interests.candidates(source)
    }

    pub fn selections(&self, source: S) -> impl Iterator<Item = (D, bool)> + '_ {
        self.interests.selections(source)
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

fn matching<'a, N, S, D, P, K>(
    anchors: Option<&'a Anchors<S, P, K>>,
    declarations: &'a Declarations<N, S, D, P, K>,
    source: S,
    name: &'a SourceName<P, K>,
) -> impl Iterator<Item = (InterestId, &'a Declaration<S, D, P, K>)> + 'a
where
    S: Copy + Eq + Hash + 'a,
    P: Copy + Eq + Hash,
    K: Copy + Eq + Hash,
{
    anchors
        .into_iter()
        .flat_map(move |index| index.candidates(source, name))
        .filter_map(move |id| {
            let (_, declaration) = declarations.get(id)?;
            declaration
                .selector
                .matches(source, name)
                .then_some((id, declaration))
        })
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
