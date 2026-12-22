//! Regional Interest inputs and ordered projections. A match is discovery,
//! not permission to install a media binding.

use super::{
    Declare, Interest, PublicationId,
    topology::{Region, SessionKey},
    valid_name,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    num::{NonZeroU64, NonZeroUsize},
};

#[cfg(test)]
mod tests;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Invalid,
    Denied,
    UnauthorizedOwner,
    Retired,
    Capacity,
    OutputRefused,
    DuplicateHandle,
}

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct Selector {
    namespace: String,
    expression: String,
    publication: Option<PublicationId>,
}

impl Selector {
    pub fn new(
        namespace: String,
        expression: String,
        publication: Option<PublicationId>,
    ) -> Result<Self, Error> {
        if !valid_name(&namespace, &expression, publication.is_none())
            || publication.is_some_and(|id| super::publication_id(id.as_bytes()).is_none())
        {
            return Err(Error::Invalid);
        }
        Ok(Self {
            namespace,
            expression,
            publication,
        })
    }

    pub(super) fn identifies(&self, id: PublicationId, namespace: &str, key: &str) -> bool {
        self.publication == Some(id) && self.namespace == namespace && self.expression == key
    }

    pub(super) fn namespace(&self) -> &str {
        &self.namespace
    }

    pub fn matches(&self, publication: &Declare) -> bool {
        self.namespace == publication.namespace_id
            && self
                .publication
                .is_none_or(|id| id.as_bytes().as_slice() == publication.publication_id)
            && valid_name(&publication.namespace_id, &publication.key, false)
            && matches_segments(self.expression.split('/'), publication.key.split('/'))
    }
}

/// For already validated expressions and concrete segments. Typed endpoint
/// names can use the same matcher without formatting or allocating a key.
pub(crate) fn matches_segments<'a>(
    expression: impl Iterator<Item = &'a str> + Clone,
    key: impl Iterator<Item = &'a str> + Clone,
) -> bool {
    glob(expression, key, "**", |pattern, segment| {
        pattern == "*"
            || pattern == segment
            || (pattern.contains('*') && glob(pattern.chars(), segment.chars(), '*', |a, b| a == b))
    })
}

// A wildcard absorbs one more item on mismatch. Only the most recent star
// needs a restart point, so adjacent whole-segment stars cannot branch.
fn glob<T: PartialEq + Copy>(
    mut pattern: impl Iterator<Item = T> + Clone,
    mut input: impl Iterator<Item = T> + Clone,
    star: T,
    matches: impl Fn(T, T) -> bool,
) -> bool {
    let mut restart = None;
    loop {
        let next = pattern.next();
        if next.as_ref() == Some(&star) {
            restart = Some((pattern.clone(), input.clone()));
            continue;
        }
        match (next, input.next()) {
            (None, None) => return true,
            (Some(a), Some(b)) if matches(a, b) => continue,
            _ => {}
        }
        let Some((suffix, remaining)) = &mut restart else {
            return false;
        };
        if remaining.next().is_none() {
            return false;
        }
        pattern = suffix.clone();
        input = remaining.clone();
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum Port {
    Peer(SessionKey),
    /// The foreign logical router on a local gateway handoff.
    Handoff(u64),
}

impl Port {
    pub(super) fn live(self, region: &Region) -> bool {
        match self {
            Self::Peer(key) => region.session(key.peer()) == Some(key),
            Self::Handoff(remote) => region.local().attachment.binary_search(&remote).is_ok(),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
struct Claim {
    owner: u64,
    selector: Selector,
}

impl Claim {
    fn record(&self, present: bool) -> Interest {
        Interest {
            owner: self.owner,
            namespace_id: self.selector.namespace.clone(),
            expression: self.selector.expression.clone(),
            publication_id: self
                .selector
                .publication
                .map_or_else(Vec::new, |id| id.as_bytes().to_vec()),
            present,
        }
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
#[must_use = "submit in order or retire the affected port"]
pub struct Changes(pub Vec<(Port, Interest)>);

/// The input limit counts each selector per handle and retained peer entries,
/// even if currently ineligible. Each can project at most once per live port.
pub struct Interests {
    capacity: NonZeroUsize,
    local: BTreeMap<NonZeroU64, std::rc::Rc<[Selector]>>,
    inputs: BTreeSet<(Port, Claim)>,
    effective: BTreeSet<Claim>,
    outputs: BTreeSet<(Port, Claim)>,
}

impl Interests {
    pub fn new(capacity: NonZeroUsize) -> Self {
        Self {
            capacity,
            local: BTreeMap::new(),
            inputs: BTreeSet::new(),
            effective: BTreeSet::new(),
            outputs: BTreeSet::new(),
        }
    }

    pub(super) fn retire(&mut self) {
        *self = Self::new(self.capacity);
    }

    pub(super) fn capacity(&self) -> usize {
        self.capacity.get()
    }

    fn reserve(&self, additional: usize) -> Result<(), Error> {
        let used = self.local.values().fold(self.inputs.len(), |total, group| {
            total.saturating_add(group.len())
        });
        if additional > self.capacity.get().saturating_sub(used) {
            return Err(Error::Capacity);
        }
        Ok(())
    }

    /// Called after edge authorization. Observation and subscription handles
    /// with the same selector share one regional contribution, not ownership.
    pub fn acquire(
        &mut self,
        region: &mut Region,
        handle: NonZeroU64,
        selector: Selector,
    ) -> Result<Changes, Error> {
        self.acquire_all(region, handle, [selector].into())
    }

    pub(super) fn acquire_all(
        &mut self,
        region: &mut Region,
        handle: NonZeroU64,
        selectors: std::rc::Rc<[Selector]>,
    ) -> Result<Changes, Error> {
        if self.local.contains_key(&handle) {
            return Err(Error::DuplicateHandle);
        }
        self.reserve(selectors.len())?;
        self.local.insert(handle, selectors);
        Ok(self.reconcile(region))
    }
    pub(super) fn revoke(
        &mut self,
        region: &mut Region,
        handles: &BTreeSet<NonZeroU64>,
    ) -> Changes {
        self.local.retain(|id, _| !handles.contains(id));
        self.reconcile(region)
    }

    pub fn release(&mut self, region: &mut Region, handle: NonZeroU64) -> Changes {
        self.local.remove(&handle);
        self.reconcile(region)
    }

    pub fn receive(
        &mut self,
        region: &mut Region,
        source: Port,
        record: Interest,
    ) -> Result<Changes, Error> {
        if !source.live(region) {
            return Err(Error::Retired);
        }
        let owner = record.owner;
        if region.roster().representative(owner).is_none()
            || matches!(source,Port::Handoff(remote) if owner!=remote)
        {
            return Err(Error::UnauthorizedOwner);
        }
        let publication = if record.publication_id.is_empty() {
            None
        } else {
            Some(super::publication_id(&record.publication_id).ok_or(Error::Invalid)?)
        };
        let selector = Selector::new(record.namespace_id, record.expression, publication)?;
        if matches!(source, Port::Peer(_))
            && region.roster().representative(owner) == Some(region.local().owner)
        {
            return Ok(Changes::default());
        }
        let key = (source, Claim { owner, selector });
        if record.present {
            if !self.inputs.contains(&key) {
                self.reserve(1)?;
                self.inputs.insert(key);
            }
        } else {
            self.inputs.remove(&key);
        }
        Ok(self.reconcile(region))
    }

    /// Run after every topology transition, including attachment and session
    /// loss. Inactive input survives a parent change, never a withdrawal.
    pub fn reconcile(&mut self, region: &mut Region) -> Changes {
        let local = region.local().owner;
        self.inputs.retain(|(port, _)| port.live(region));
        self.outputs.retain(|(port, _)| port.live(region));
        self.effective.clear();
        self.effective.extend(
            self.local
                .values()
                .flat_map(|group| group.iter())
                .map(|selector| Claim {
                    owner: local,
                    selector: selector.clone(),
                }),
        );
        for (source, claim) in &self.inputs {
            let Some(root) = region.roster().representative(claim.owner) else {
                continue;
            };
            if root != claim.owner && !region.ready(claim.owner) {
                continue;
            }
            if let Port::Peer(peer) = source
                && region.tree(root).and_then(|tree| tree.parent(local)) != Some(peer.peer())
            {
                continue;
            }
            self.effective.insert(claim.clone());
        }
        let mut desired = BTreeSet::new();
        for claim in &self.effective {
            let Some(root) = region.roster().representative(claim.owner) else {
                continue;
            };
            let Some(tree) = region.tree(root) else {
                continue;
            };
            let children: Vec<_> = tree.children(local).collect();
            for child in children {
                if let Some(peer) = region.session(child) {
                    desired.insert((Port::Peer(peer), claim.clone()));
                }
            }
            let supplied_by = region.roster().attachment(claim.owner).map(|p| p.boundary);
            for &remote in &region.local().attachment {
                // Exclude every projection from that region, including ones
                // rooted at another gateway on the same boundary.
                if region.roster().attachment(remote).map(|p| p.boundary) != supplied_by {
                    desired.insert((
                        Port::Handoff(remote),
                        Claim {
                            owner: local,
                            selector: claim.selector.clone(),
                        },
                    ));
                }
            }
        }
        let mut changes = Changes::default();
        for (port, claim) in self.outputs.difference(&desired) {
            changes.0.push((*port, claim.record(false)));
        }
        for (port, claim) in desired.difference(&self.outputs) {
            changes.0.push((*port, claim.record(true)));
        }
        self.outputs = desired;
        changes
    }

    pub fn matching_owners(&self, publication: &Declare) -> BTreeSet<u64> {
        self.effective
            .iter()
            .filter_map(|claim| claim.selector.matches(publication).then_some(claim.owner))
            .collect()
    }
}
