//! Regional link-state flooding and rooted shortest-path trees (Fabric §9).

mod version;
use super::{Body, Links, encode};
use crate::cluster::{MAX_PROVISIONED_PEERS, mesh::search};
use std::{
    collections::{BTreeMap, BTreeSet},
    num::NonZeroU64,
};

#[cfg(test)]
mod tests;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    InvalidRoster,
    Unauthorized,
    DuplicateSession,
    RetiredSession,
    InvalidSnapshot,
    VersionConflict,
    /// The local owner must stop and acquire a fresh durable incarnation.
    RestartRequired,
}

/// A local handoff, not an edge in either regional graph. The boundary
/// identifies all pairs toward the same adjacent region, not just this pair.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Attachment {
    pub local: u64,
    pub remote: u64,
    pub boundary: NonZeroU64,
}

#[derive(Default)]
struct Permissions {
    neighbors: BTreeSet<u64>,
    attachments: BTreeSet<u64>,
}

pub struct Roster {
    members: BTreeMap<u64, Permissions>,
    pairs: BTreeMap<u64, Attachment>,
}

impl Roster {
    pub fn new(members: &[u64], edges: &[(u64, u64)], pairs: &[Attachment]) -> Result<Self, Error> {
        if members.is_empty() || members.len() > search::MAX_MEMBERS {
            return Err(Error::InvalidRoster);
        }
        let mut roster = Self {
            members: BTreeMap::new(),
            pairs: BTreeMap::new(),
        };
        for &id in members {
            if id == 0 || roster.members.insert(id, Permissions::default()).is_some() {
                return Err(Error::InvalidRoster);
            }
        }
        for &(a, b) in edges {
            for (id, peer) in [(a, b), (b, a)] {
                let permissions = roster.members.get_mut(&id).ok_or(Error::InvalidRoster)?;
                if id == peer
                    || !permissions.neighbors.insert(peer)
                    || permissions.neighbors.len() > MAX_PROVISIONED_PEERS
                {
                    return Err(Error::InvalidRoster);
                }
            }
        }
        let mut boundaries = BTreeSet::new();
        for &pair in pairs {
            if pair.remote == 0
                || roster.members.contains_key(&pair.remote)
                || !boundaries.insert((pair.local, pair.boundary))
                || roster.pairs.insert(pair.remote, pair).is_some()
            {
                return Err(Error::InvalidRoster);
            }
            roster
                .members
                .get_mut(&pair.local)
                .ok_or(Error::InvalidRoster)?
                .attachments
                .insert(pair.remote);
        }
        // The full legal snapshot must fit even after both version fields grow.
        for (&owner, permissions) in &roster.members {
            encode(Body::Links(Links {
                owner,
                incarnation: u64::MAX,
                serial: u64::MAX,
                neighbor: permissions.neighbors.iter().copied().collect(),
                cost: vec![u32::from(u16::MAX); permissions.neighbors.len()],
                attachment: permissions.attachments.iter().copied().collect(),
            }))
            .map_err(|_| Error::InvalidRoster)?;
        }
        Ok(roster)
    }

    pub fn representative(&self, owner: u64) -> Option<u64> {
        if self.members.contains_key(&owner) {
            Some(owner)
        } else {
            self.pairs.get(&owner).map(|p| p.local)
        }
    }

    pub fn attachment(&self, remote: u64) -> Option<Attachment> {
        self.pairs.get(&remote).copied()
    }

    fn authorize(&self, links: &Links) -> Result<(), Error> {
        links.validate().map_err(|_| Error::InvalidSnapshot)?;
        let member = self.members.get(&links.owner).ok_or(Error::Unauthorized)?;
        if !links
            .neighbor
            .iter()
            .all(|id| member.neighbors.contains(id))
            || !links
                .attachment
                .iter()
                .all(|id| member.attachments.contains(id))
        {
            return Err(Error::Unauthorized);
        }
        Ok(())
    }
}

/// The local snapshot serial at activation fences delayed events from a
/// previous session, even if the same peer immediately reconnects.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct SessionKey {
    local: u64,
    incarnation: u64,
    peer: u64,
    serial: u64,
}
impl SessionKey {
    pub fn peer(self) -> u64 {
        self.peer
    }
}

#[must_use = "deliver the ordered snapshots or close the affected sessions"]
pub struct Change<'a> {
    pub changed: bool,
    pub deliveries: Vec<(SessionKey, &'a Links)>,
}
impl Change<'_> {
    fn unchanged() -> Self {
        Self {
            changed: false,
            deliveries: Vec::new(),
        }
    }
}

pub struct Region {
    roster: Roster,
    local: Links,
    // Operator revisions belong to the router, not to a TLS generation.
    revised_costs: BTreeMap<u64, u16>,
    sessions: BTreeMap<u64, SessionKey>,
    remote: BTreeMap<u64, Links>,
    trees: BTreeMap<u64, Tree>,
}

impl Region {
    /// `incarnation` is the generation committed under the node identity
    /// lock before startup. Each provisioned logical ID owns a separate region.
    pub fn new(roster: Roster, local: u64, incarnation: NonZeroU64) -> Result<Self, Error> {
        if !roster.members.contains_key(&local) {
            return Err(Error::InvalidRoster);
        }
        Ok(Self {
            roster,
            local: Links {
                owner: local,
                incarnation: incarnation.get(),
                serial: 1,
                ..Default::default()
            },
            revised_costs: BTreeMap::new(),
            sessions: BTreeMap::new(),
            remote: BTreeMap::new(),
            trees: BTreeMap::new(),
        })
    }

    pub fn roster(&self) -> &Roster {
        &self.roster
    }
    pub fn local(&self) -> &Links {
        &self.local
    }
    pub fn session(&self, peer: u64) -> Option<SessionKey> {
        self.sessions.get(&peer).copied()
    }
    pub fn snapshot(&self, owner: u64) -> Option<&Links> {
        if owner == self.local.owner {
            Some(&self.local)
        } else {
            self.remote.get(&owner)
        }
    }
    pub fn ready(&mut self, remote: u64) -> bool {
        let Some(pair) = self.roster.attachment(remote) else {
            return false;
        };
        self.snapshot(pair.local)
            .is_some_and(|s| s.attachment.binary_search(&remote).is_ok())
            && self
                .tree(self.local.owner)
                .is_some_and(|tree| tree.distance(pair.local).is_some())
    }

    fn commit(&mut self, mut next: Links) -> Result<(), Error> {
        self.roster.authorize(&next)?;
        next.serial = version::advance(self.local.serial).ok_or(Error::RestartRequired)?;
        self.local = next;
        self.trees.clear();
        Ok(())
    }
    fn announce(&self) -> Change<'_> {
        Change {
            changed: true,
            deliveries: self
                .sessions
                .values()
                .map(|&key| (key, &self.local))
                .collect(),
        }
    }

    pub fn activate(&mut self, peer: u64, cost: u16) -> Result<(SessionKey, Change<'_>), Error> {
        let mut next = self.local.clone();
        let Err(index) = next.neighbor.binary_search(&peer) else {
            return Err(Error::DuplicateSession);
        };
        next.neighbor.insert(index, peer);
        let offer = self.revised_costs.get(&peer).copied().unwrap_or(cost);
        next.cost.insert(index, u32::from(offer));
        self.commit(next)?;
        let key = SessionKey {
            local: self.local.owner,
            incarnation: self.local.incarnation,
            peer,
            serial: self.local.serial,
        };
        self.sessions.insert(peer, key);
        let mut change = self.announce();
        change
            .deliveries
            .extend(self.remote.values().map(|links| (key, links)));
        Ok((key, change))
    }

    fn require_live(&self, key: SessionKey) -> Result<usize, Error> {
        if self.session(key.peer) != Some(key) {
            return Err(Error::RetiredSession);
        }
        self.local
            .neighbor
            .binary_search(&key.peer)
            .map_err(|_| Error::RetiredSession)
    }

    pub fn disconnect(&mut self, key: SessionKey) -> Result<Change<'_>, Error> {
        let index = self.require_live(key)?;
        let mut next = self.local.clone();
        next.neighbor.remove(index);
        next.cost.remove(index);
        self.commit(next)?;
        self.sessions.remove(&key.peer);
        Ok(self.announce())
    }

    /// Advertise live changes together. An offline offer first appears
    /// when the configured neighbor becomes active.
    pub fn costs(&mut self, offers: &[(u64, u16)]) -> Result<Change<'_>, Error> {
        let mut next = self.local.clone();
        let local = self
            .roster
            .members
            .get(&next.owner)
            .ok_or(Error::Unauthorized)?;
        let mut revision = BTreeMap::new();
        for &(peer, cost) in offers {
            if !local.neighbors.contains(&peer) {
                return Err(Error::Unauthorized);
            }
            if revision.insert(peer, cost).is_some() {
                return Err(Error::InvalidSnapshot);
            }
            if let Ok(index) = next.neighbor.binary_search(&peer) {
                *next.cost.get_mut(index).ok_or(Error::InvalidSnapshot)? = u32::from(cost);
            }
        }
        let changed = self.local != next;
        if changed {
            self.commit(next)?;
        }
        self.revised_costs.extend(revision);
        Ok(if changed {
            self.announce()
        } else {
            Change::unchanged()
        })
    }

    pub(super) fn provisioned_attachments(&self) -> Vec<u64> {
        self.roster
            .members
            .get(&self.local.owner)
            .into_iter()
            .flat_map(|p| p.attachments.iter().copied())
            .collect()
    }

    pub fn attachments(&mut self, enabled: Vec<u64>) -> Result<Change<'_>, Error> {
        if enabled == self.local.attachment {
            return Ok(Change::unchanged());
        }
        self.commit(Links {
            attachment: enabled,
            ..self.local.clone()
        })?;
        Ok(self.announce())
    }

    pub fn receive(&mut self, from: SessionKey, links: Links) -> Result<Change<'_>, Error> {
        self.require_live(from)?;
        self.roster.authorize(&links)?;
        let owner = links.owner;
        if let Some(previous) = self.snapshot(owner) {
            match version::classify(
                (previous.incarnation, previous.serial),
                (links.incarnation, links.serial),
                owner == self.local.owner,
                previous == &links,
            ) {
                version::Update::Ignore => return Ok(Change::unchanged()),
                version::Update::Conflict => return Err(Error::VersionConflict),
                version::Update::Install => {}
            }
        }
        self.trees.clear();
        let current = self.remote.entry(owner).insert_entry(links).into_mut();
        let deliveries = self
            .sessions
            .values()
            .filter(|&&key| key != from)
            .map(|&key| (key, &*current))
            .collect();
        Ok(Change {
            changed: true,
            deliveries,
        })
    }

    fn weight(&self, a: u64, b: u64) -> u16 {
        let offer = |from, to| {
            let links = self.snapshot(from)?;
            let index = links.neighbor.binary_search(&to).ok()?;
            u16::try_from(links.cost.get(index).copied().unwrap_or_default()).ok()
        };
        let (outbound, inbound) = (offer(a, b), offer(b, a));
        search::bilateral_weight(
            outbound.is_some() && inbound.is_some(),
            outbound.unwrap_or_default(),
            inbound.unwrap_or_default(),
        )
    }

    /// Return only trees in this router's connected component. A remote
    /// snapshot survives isolation for flooding, never as forwarding authority.
    pub fn tree(&mut self, root: u64) -> Option<&Tree> {
        if !self.trees.contains_key(&root) {
            let ids: Vec<_> = self.roster.members.keys().copied().collect();
            let source = ids.binary_search(&root).ok()?;
            let graph = search::Network {
                routers: vec![true; ids.len()],
                weights: ids
                    .iter()
                    .map(|&a| ids.iter().map(|&b| self.weight(a, b)).collect())
                    .collect(),
            };
            let labels = search::shortest_paths(&graph, source);
            let mut tree = Tree::default();
            // The shared search proves minimum distances. Its full-path tie
            // break differs from v0, which compares only immediate parents.
            for ((&id, label), row) in ids.iter().zip(&labels).zip(&graph.weights) {
                let Some(label) = label else { continue };
                tree.distances.insert(id, label.distance);
                if id != root {
                    let parent = ids.iter().zip(&labels).zip(row).find_map(
                        |((&candidate, via), &weight)| {
                            let distance = via.as_ref()?.distance.checked_add(u32::from(weight))?;
                            (weight != 0 && distance == label.distance).then_some(candidate)
                        },
                    )?;
                    tree.parents.insert(id, parent);
                }
            }
            tree.distance(self.local.owner)?;
            self.trees.insert(root, tree);
        }
        self.trees.get(&root)
    }
}

#[derive(Default)]
pub struct Tree {
    distances: BTreeMap<u64, u32>,
    parents: BTreeMap<u64, u64>,
}
impl Tree {
    pub fn distance(&self, id: u64) -> Option<u32> {
        self.distances.get(&id).copied()
    }
    pub fn parent(&self, id: u64) -> Option<u64> {
        self.parents.get(&id).copied()
    }
    pub fn children(&self, id: u64) -> impl Iterator<Item = u64> + '_ {
        self.parents
            .iter()
            .filter_map(move |(&child, &parent)| (id == parent).then_some(child))
    }
    pub fn branch(&self, from: u64, mut destination: u64) -> Option<u64> {
        while let Some(parent) = self.parent(destination) {
            if parent == from {
                return Some(destination);
            }
            destination = parent;
        }
        None
    }
}
