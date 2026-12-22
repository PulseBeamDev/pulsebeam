//! One ordered control owner per logical router. Recompute in dependency
//! order, never by feeding a record back through its sending session.

use super::{
    Body, Budget, Declare, Interest, PublicationId,
    declaration::{self, Declarations},
    demand::forwarding::{Arrival, Submission},
    demand::{self, Demands},
    edge::{self, Edge, Grant},
    interest::{self, Interests, Port},
    provision::Transit,
    session::Session,
    topology::{self, Region, SessionKey},
};
use pulsebeam_core::fabric::Profile;
use pulsebeam_runtime::{sync::mpsc, time::Instant};
use pulsebeam_transport::dtls_srtp::wan::fabric::{Association, Control, Datagram, Reporting};
use std::{
    cell::RefCell,
    collections::BTreeMap,
    net::SocketAddr,
    num::{NonZeroU64, NonZeroUsize},
};

mod picture;
use pulsebeam_transport::dtls_srtp::wan::fabric::Need;
#[cfg(test)]
mod tests;

pub enum Input<'a> {
    Record(SessionKey, Body),
    Disconnected(SessionKey),
    Costs(&'a [(u64, u16)]),
    Attachments(Vec<u64>),
    Handoff(HandoffKey, Handoff),
    Acquire(NonZeroU64, Grant),
    Release(NonZeroU64),
    Publish {
        id: PublicationId,
        namespace: String,
        key: String,
        profile: Profile,
    },
    Unpublish(PublicationId),
    Select(edge::Match, u32),
    Picture(edge::Target, edge::Match, Need),
    Reauthorize,
}

/// Captured by the paired gateway when enqueueing local work. The same
/// neighbor after a drain has a different activation, even on a live LAN.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HandoffKey {
    local: u64,
    remote: u64,
    incarnation: u64,
    serial: u64,
}

#[derive(Debug)]
pub enum Handoff {
    Interest(Interest),
    Declare(Declare),
    Selection { declaration_id: u64, selection: u32 },
    Picture { declaration_id: u64, need: Need },
}

#[derive(Debug)]
pub enum Output {
    Record(SessionKey, Body),
    Handoff(u64, Handoff),
    Publisher(PublicationId, u32),
    Picture(PublicationId, Need),
    Fence(demand::Error),
    Local(edge::Change),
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
    InvalidSelection,
    UnauthorizedNamespace,
}

#[derive(Clone, Copy)]
pub struct SessionLimits {
    pub reporting: Reporting,
    pub cost: u16,
    pub active_ssrcs: usize,
    pub epoch_ssrcs: usize,
}

// All sessions and local inputs for a region run on the same service.
// Borrow only for a synchronous transition, never through an await.
struct Lease<'a, E: FnMut(Result<Updates, Error>)> {
    owner: &'a RefCell<Routing>,
    key: SessionKey,
    emit: E,
}

impl<E: FnMut(Result<Updates, Error>)> Drop for Lease<'_, E> {
    fn drop(&mut self) {
        let updates = self.owner.borrow_mut().apply(Input::Disconnected(self.key));
        (self.emit)(updates);
    }
}

pub struct Routing {
    region: Region,
    interests: Interests,
    edge: Edge,
    declarations: Declarations,
    demands: Demands,
    pictures: picture::Pictures,
    sessions: BTreeMap<SessionKey, Association>,
    handoffs: BTreeMap<u64, HandoffKey>,
    budget: Budget,
    repair: bool,
    transit: Transit,
}

impl Routing {
    pub(super) fn new(
        region: Region,
        interests: NonZeroUsize,
        declarations: NonZeroUsize,
        budget: Budget,
        repair: bool,
        transit: Transit,
    ) -> Self {
        Self {
            region,
            interests: Interests::new(interests),
            edge: Edge::new(declarations),
            declarations: Declarations::new(declarations),
            demands: Demands::default(),
            pictures: picture::Pictures::default(),
            sessions: BTreeMap::new(),
            handoffs: BTreeMap::new(),
            budget,
            repair,
            transit,
        }
    }
    pub fn edge(&self) -> &Edge {
        &self.edge
    }
    pub fn region(&self) -> &Region {
        &self.region
    }
    pub fn handoff(&self, remote: u64) -> Option<HandoffKey> {
        self.handoffs.get(&remote).copied()
    }
    pub fn declarations(&self) -> &Declarations {
        &self.declarations
    }
    pub fn demands(&self) -> &Demands {
        &self.demands
    }

    pub fn accept_handoff<'a, 'r>(
        &'r self,
        context: &mut demand::forwarding::Context,
        key: HandoffKey,
        declaration_id: u64,
        packet: pulsebeam_core::fabric::canonical::Original<'a>,
    ) -> Option<demand::forwarding::Dispatch<'a, 'r>> {
        if self.handoff(key.remote) != Some(key) {
            return None;
        }
        context.handoff(
            &self.declarations,
            &self.demands,
            key.remote,
            declaration_id,
            packet,
            self.budget,
        )
    }

    pub fn open(&mut self, key: SessionKey, from: SocketAddr, bytes: &[u8]) -> Option<Arrival> {
        self.demands
            .open(&mut self.sessions, key, from, bytes, self.budget)
    }

    pub fn open_control(
        &mut self,
        key: SessionKey,
        from: SocketAddr,
        bytes: &[u8],
    ) -> Option<(Control, Updates)> {
        let report = self
            .sessions
            .get_mut(&key)?
            .open_rtcp(Instant::now().into_std(), from, bytes)
            .ok()?;
        let mut updates = Updates::default();
        if let Some(ssrc) = report.stalled_source
            && self
                .demands
                .desynchronize(key, ssrc, self.sessions.get_mut(&key)?)
        {
            self.aggregate(&mut updates, None);
        }
        for &request in &report.pictures {
            self.peer_picture(key, request, &mut updates);
        }
        Some((report, updates))
    }

    pub fn control_deadline(&self) -> Option<(Instant, SessionKey)> {
        let now = Instant::now().into_std();
        self.sessions
            .iter()
            .filter_map(|(&key, session)| {
                Some((Instant::from_std(session.control_deadline(now)?), key))
            })
            .min()
    }

    /// A timer for a disconnected epoch must not drive its replacement.
    pub fn poll_control(
        &mut self,
        key: SessionKey,
        ntp: u64,
    ) -> Result<Option<(SocketAddr, Datagram)>, Error> {
        let Some(session) = self.sessions.get_mut(&key) else {
            return Ok(None);
        };
        self.pictures
            .recheck(key, session, &self.edge, &self.demands);
        let batch = session
            .poll_control(Instant::now().into_std(), ntp)
            .map_err(|e| Error::Demand(demand::Error::Media(key, e)))?;
        Ok(batch.packet.map(|packet| (session.peer(), packet)))
    }

    pub fn repair(
        &mut self,
        key: SessionKey,
        primary: u32,
        index: u64,
        permit: impl FnOnce(usize) -> bool,
    ) -> Result<Option<(SocketAddr, Datagram)>, Error> {
        let Some(id) = self.demands.outgoing(key, primary) else {
            return Ok(None);
        };
        let port = Port::Peer(key);
        let Some(child) = self.demands.child(id, port) else {
            return Ok(None);
        };
        if self.demands.upstream(id).is_none()
            || !self
                .declarations
                .exported(port, id)
                .is_some_and(|d| d.declaration_id == child.declaration_id)
            || !child
                .binding
                .is_some_and(|b| b.primary == primary && b.repair.is_some())
        {
            return Ok(None);
        }
        let Some(session) = self.sessions.get_mut(&key) else {
            return Ok(None);
        };
        let packet = session
            .repair(
                Instant::now().into_std(),
                primary,
                index,
                child.selection,
                permit,
            )
            .map_err(|e| Error::Demand(demand::Error::Media(key, e)))?;
        Ok(packet.map(|packet| (session.peer(), packet)))
    }

    pub fn protect(&mut self, work: Submission<'_>) -> Result<Option<Datagram>, Error> {
        work.protect(&self.declarations, &self.demands, &mut self.sessions)
            .map_err(Error::Demand)
    }

    /// Bind the only exporter result to this routing generation. The owner
    /// must enqueue each batch synchronously or fence the refused directions.
    /// Cancellation drops the lease before the TLS adjacency permit.
    pub async fn serve(
        owner: &RefCell<Self>,
        mut session: Session,
        limits: SessionLimits,
        output: mpsc::Receiver<Body>,
        emit: impl FnMut(Result<Updates, Error>),
    ) -> anyhow::Result<()> {
        let policy = session.policy();
        let peer = policy.peer.id.get();
        let association =
            session.association(limits.active_ssrcs, limits.epoch_ssrcs, limits.reporting)?;
        let (key, updates) = {
            let mut router = owner.borrow_mut();
            anyhow::ensure!(
                policy.local.id.get() == router.region.local().owner
                    && policy.ceiling == router.budget,
                "Fabric local policy mismatch"
            );
            router
                .activate(peer, limits.cost, association)
                .map_err(|e| anyhow::anyhow!("Fabric activation: {e:?}"))?
        };
        let mut lease = Lease { owner, key, emit };
        (lease.emit)(Ok(updates));
        session
            .run(output, |body| {
                let updates = owner
                    .borrow_mut()
                    .apply(Input::Record(key, body))
                    .map_err(|e| anyhow::anyhow!("Fabric input: {e:?}"))?;
                (lease.emit)(Ok(updates));
                Ok(())
            })
            .await
    }

    /// Called only after the TLS and Hello exchange, with the resulting
    /// association. Session keys are local capabilities, never wire fields.
    fn activate(
        &mut self,
        peer: u64,
        cost: u16,
        association: Association,
    ) -> Result<(SessionKey, Updates), Error> {
        if (self.region.local().owner < peer) != (association.reporter() == 1) {
            return Err(Error::UnexpectedRecord);
        }
        let (key, change) = self.region.activate(peer, cost).map_err(Error::Topology)?;
        self.sessions.insert(key, association);
        let mut updates = Updates::default();
        updates.flood(change);
        self.project(&mut updates)?;
        self.aggregate(&mut updates, None);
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
    fn aggregate(&mut self, updates: &mut Updates, retired: Option<PublicationId>) {
        self.edge.refresh(&self.declarations, retired, |change| {
            updates.0.push(Output::Local(change));
        });
        let local = self.edge.selections();
        let changes =
            self.demands
                .reconcile(&self.declarations, local, &mut self.sessions, self.repair);
        self.pictures
            .prune(&self.edge, &self.demands, &mut self.sessions);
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

    pub fn apply(&mut self, input: Input<'_>) -> Result<Updates, Error> {
        let mut retired = None;
        let mut updates = Updates::default();
        if let Input::Record(key, _) | Input::Disconnected(key) = &input
            && !self.sessions.contains_key(key)
        {
            return Ok(updates);
        }
        if let Input::Handoff(key, _) = &input
            && self.handoff(key.remote) != Some(*key)
        {
            return Ok(updates);
        }
        let namespace = match &input {
            Input::Publish { namespace, .. } => Some(namespace.as_str()),
            Input::Acquire(_, grant) => Some(grant.selector.namespace()),
            Input::Record(_, Body::Interest(record))
            | Input::Handoff(_, Handoff::Interest(record)) => Some(record.namespace_id.as_str()),
            Input::Record(_, Body::Declare(record))
            | Input::Handoff(_, Handoff::Declare(record)) => Some(record.namespace_id.as_str()),
            _ => None,
        };
        if namespace.is_some_and(|name| !self.transit.permits(name)) {
            return Err(Error::UnauthorizedNamespace);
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
                let local = self.region.local();
                self.handoffs
                    .retain(|id, _| local.attachment.binary_search(id).is_ok());
                for &remote in &local.attachment {
                    self.handoffs.entry(remote).or_insert(HandoffKey {
                        local: local.owner,
                        remote,
                        incarnation: local.incarnation,
                        serial: local.serial,
                    });
                }
                self.project(&mut updates)?;
            }
            Input::Acquire(handle, grant) => {
                updates.interests(
                    self.interests
                        .acquire(&mut self.region, handle, grant.selector.clone())
                        .map_err(Error::Interest)?,
                );
                self.edge.acquire(handle, grant);
                self.declare(&mut updates)?;
            }
            Input::Release(handle) => {
                self.edge.release(handle);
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
            Input::Handoff(HandoffKey { remote, .. }, Handoff::Interest(i)) => {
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
            Input::Unpublish(id) => {
                if self
                    .declarations
                    .input_live(id, declaration::Source::Registration, 0)
                {
                    retired = Some(id);
                }
                updates.declarations(
                    self.declarations
                        .unpublish(&mut self.region, &self.interests, id)
                        .map_err(Error::Declaration)?,
                );
            }
            Input::Record(key, Body::Declare(record)) => updates.declarations(
                self.declarations
                    .receive(&mut self.region, &self.interests, Port::Peer(key), record)
                    .map_err(Error::Declaration)?,
            ),
            Input::Handoff(HandoffKey { remote, .. }, Handoff::Declare(record)) => updates
                .declarations(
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
                HandoffKey { remote, .. },
                Handoff::Selection {
                    declaration_id,
                    selection,
                },
            ) => self
                .demands
                .handoff(&self.declarations, remote, declaration_id, selection)
                .map_err(Error::Demand)?,
            Input::Select(ticket, mask) => {
                if !self.edge.select(ticket, mask) {
                    return Err(Error::InvalidSelection);
                }
            }
            Input::Picture(target, ticket, need) => {
                self.local_picture(target, ticket, need, &mut updates);
                return Ok(updates);
            }
            Input::Handoff(
                key,
                Handoff::Picture {
                    declaration_id,
                    need,
                },
            ) => {
                self.handoff_picture(key.remote, declaration_id, need, &mut updates);
                return Ok(updates);
            }
            Input::Reauthorize => {}
            Input::Record(_, Body::Hello(_) | Body::Alive(_)) => {
                return Err(Error::UnexpectedRecord);
            }
        }
        self.aggregate(&mut updates, retired);
        Ok(updates)
    }
}
