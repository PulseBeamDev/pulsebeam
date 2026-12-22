//! One ordered control owner per logical router. Recompute in dependency
//! order, never by feeding a record back through its sending session.

use super::{
    Body, Declare, Interest, PublicationId,
    declaration::{self, Declarations},
    demand::{self, Demands},
    interest::{self, Interests, Port, Selector},
    topology::{self, Region, SessionKey},
};
use pulsebeam_core::fabric::Profile;
use pulsebeam_transport::dtls_srtp::wan::fabric::Association;
use std::{
    collections::BTreeMap,
    num::{NonZeroU64, NonZeroUsize},
};

#[cfg(test)]
mod tests;

pub enum Input<'a> {
    Record(SessionKey, Body),
    Disconnected(SessionKey),
    Costs(&'a [(u64, u16)]),
    Attachments(Vec<u64>),
    Handoff(u64, Handoff),
    Acquire(NonZeroU64, Selector),
    Release(NonZeroU64),
    Publish {
        id: PublicationId,
        namespace: String,
        key: String,
        profile: Profile,
    },
    Unpublish(PublicationId),
    SelectionChanged,
}

#[derive(Debug)]
pub enum Handoff {
    Interest(Interest),
    Declare(Declare),
    Selection { declaration_id: u64, selection: u32 },
}

#[derive(Debug)]
pub enum Output {
    Record(SessionKey, Body),
    Handoff(u64, Handoff),
    Publisher(PublicationId, u32),
    Fence(demand::Error),
}

#[derive(Debug, Default)]
#[must_use = "submit in order, retiring sessions on refusal"]
pub struct Updates(pub Vec<Output>);

impl Updates {
    fn flood(&mut self, change: topology::Change<'_>) {
        self.0.extend(
            change
                .deliveries
                .into_iter()
                .map(|(key, links)| Output::Record(key, Body::Links(links.clone()))),
        );
    }
    fn interests(&mut self, changes: interest::Changes) {
        self.0
            .extend(changes.0.into_iter().map(|(port, i)| match port {
                Port::Peer(key) => Output::Record(key, Body::Interest(i)),
                Port::Handoff(remote) => Output::Handoff(remote, Handoff::Interest(i)),
            }));
    }
    fn declarations(&mut self, changes: declaration::Changes) {
        self.0
            .extend(changes.0.into_iter().map(|(port, d)| match port {
                Port::Peer(key) => Output::Record(key, Body::Declare(d)),
                Port::Handoff(remote) => Output::Handoff(remote, Handoff::Declare(d)),
            }));
    }
}

#[derive(Debug)]
pub enum Error {
    Topology(topology::Error),
    Interest(interest::Error),
    Declaration(declaration::Error),
    Demand(demand::Error),
    UnexpectedRecord,
}

pub struct Routing {
    region: Region,
    interests: Interests,
    declarations: Declarations,
    demands: Demands,
    sessions: BTreeMap<SessionKey, Association>,
    repair: bool,
}

impl Routing {
    pub fn new(
        region: Region,
        interests: NonZeroUsize,
        declarations: NonZeroUsize,
        repair: bool,
    ) -> Self {
        Self {
            region,
            interests: Interests::new(interests),
            declarations: Declarations::new(declarations),
            demands: Demands::default(),
            sessions: BTreeMap::new(),
            repair,
        }
    }
    pub fn region(&self) -> &Region {
        &self.region
    }
    pub fn declarations(&self) -> &Declarations {
        &self.declarations
    }
    pub fn demands(&self) -> &Demands {
        &self.demands
    }

    /// Called only after the TLS and Hello exchange, with the resulting
    /// association. Session keys are local capabilities, never wire fields.
    pub fn activate(
        &mut self,
        peer: u64,
        cost: u16,
        association: Association,
        selection: impl FnMut(&Declare) -> u32,
    ) -> Result<(SessionKey, Updates), Error> {
        if (self.region.local().owner < peer) != (association.reporter() == 1) {
            return Err(Error::UnexpectedRecord);
        }
        let (key, change) = self.region.activate(peer, cost).map_err(Error::Topology)?;
        self.sessions.insert(key, association);
        let mut updates = Updates::default();
        updates.flood(change);
        self.project(&mut updates)?;
        self.aggregate(&mut updates, selection);
        Ok((key, updates))
    }

    fn project(&mut self, updates: &mut Updates) -> Result<(), Error> {
        updates.interests(self.interests.reconcile(&mut self.region));
        self.declare(updates)
    }
    fn declare(&mut self, updates: &mut Updates) -> Result<(), Error> {
        updates.declarations(
            self.declarations
                .reconcile(&mut self.region, &self.interests)
                .map_err(Error::Declaration)?,
        );
        Ok(())
    }
    fn aggregate(&mut self, updates: &mut Updates, mut selection: impl FnMut(&Declare) -> u32) {
        let local = self.declarations.available().filter_map(|record| {
            Some((
                super::publication_id(&record.publication_id)?,
                selection(record),
            ))
        });
        let changes =
            self.demands
                .reconcile(&self.declarations, local, &mut self.sessions, self.repair);
        updates
            .0
            .extend(changes.failures.into_iter().map(Output::Fence));
        updates
            .0
            .extend(changes.ordered.into_iter().map(|change| match change {
                demand::Change::Publisher(id, mask) => Output::Publisher(id, mask),
                demand::Change::Peer(key, record) => Output::Record(key, Body::Demand(record)),
                demand::Change::Handoff {
                    remote,
                    declaration_id,
                    selection,
                } => Output::Handoff(
                    remote,
                    Handoff::Selection {
                        declaration_id,
                        selection,
                    },
                ),
            }));
    }

    /// `selection` resolves current authorized local outputs, including
    /// subscriptions whose first matching declaration arrived in this step.
    pub fn apply(
        &mut self,
        input: Input<'_>,
        selection: impl FnMut(&Declare) -> u32,
    ) -> Result<Updates, Error> {
        let mut updates = Updates::default();
        if let Input::Record(key, _) | Input::Disconnected(key) = &input
            && !self.sessions.contains_key(key)
        {
            return Ok(updates);
        }
        match input {
            Input::Record(key, Body::Links(links)) => {
                let change = self.region.receive(key, links).map_err(Error::Topology)?;
                if !change.changed {
                    return Ok(updates);
                }
                updates.flood(change);
                self.project(&mut updates)?;
            }
            Input::Disconnected(key) => {
                self.sessions.remove(&key);
                updates.flood(self.region.disconnect(key).map_err(Error::Topology)?);
                self.project(&mut updates)?;
            }
            Input::Costs(costs) => {
                updates.flood(self.region.costs(costs).map_err(Error::Topology)?);
                self.project(&mut updates)?;
            }
            Input::Attachments(remotes) => {
                updates.flood(self.region.attachments(remotes).map_err(Error::Topology)?);
                self.project(&mut updates)?;
            }
            Input::Acquire(handle, selector) => {
                updates.interests(
                    self.interests
                        .acquire(&mut self.region, handle, selector)
                        .map_err(Error::Interest)?,
                );
                self.declare(&mut updates)?;
            }
            Input::Release(handle) => {
                updates.interests(self.interests.release(&mut self.region, handle));
                self.declare(&mut updates)?;
            }
            Input::Record(key, Body::Interest(i)) => {
                updates.interests(
                    self.interests
                        .receive(&mut self.region, Port::Peer(key), i)
                        .map_err(Error::Interest)?,
                );
                self.declare(&mut updates)?;
            }
            Input::Handoff(remote, Handoff::Interest(i)) => {
                updates.interests(
                    self.interests
                        .receive(&mut self.region, Port::Handoff(remote), i)
                        .map_err(Error::Interest)?,
                );
                self.declare(&mut updates)?;
            }
            Input::Publish {
                id,
                namespace,
                key,
                profile,
            } => updates.declarations(
                self.declarations
                    .publish(
                        &mut self.region,
                        &self.interests,
                        id,
                        namespace,
                        key,
                        profile,
                    )
                    .map_err(Error::Declaration)?,
            ),
            Input::Unpublish(id) => updates.declarations(
                self.declarations
                    .unpublish(&mut self.region, &self.interests, id)
                    .map_err(Error::Declaration)?,
            ),
            Input::Record(key, Body::Declare(record)) => updates.declarations(
                self.declarations
                    .receive(&mut self.region, &self.interests, Port::Peer(key), record)
                    .map_err(Error::Declaration)?,
            ),
            Input::Handoff(remote, Handoff::Declare(record)) => updates.declarations(
                self.declarations
                    .receive(
                        &mut self.region,
                        &self.interests,
                        Port::Handoff(remote),
                        record,
                    )
                    .map_err(Error::Declaration)?,
            ),
            Input::Record(key, Body::Demand(record)) => {
                let association = self.sessions.get_mut(&key).ok_or(Error::UnexpectedRecord)?;
                self.demands
                    .receive(&self.declarations, key, association, record)
                    .map_err(Error::Demand)?;
            }
            Input::Handoff(
                remote,
                Handoff::Selection {
                    declaration_id,
                    selection,
                },
            ) => self
                .demands
                .handoff(&self.declarations, remote, declaration_id, selection)
                .map_err(Error::Demand)?,
            Input::SelectionChanged => {}
            Input::Record(_, Body::Hello(_) | Body::Alive(_)) => {
                return Err(Error::UnexpectedRecord);
            }
        }
        self.aggregate(&mut updates, selection);
        Ok(updates)
    }
}
