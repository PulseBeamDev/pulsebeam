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
    topology::{self, Region, SessionKey},
};
use pulsebeam_core::fabric::Profile;
use pulsebeam_runtime::time::Instant;
use pulsebeam_transport::dtls_srtp::wan::fabric::{Association, Control, Datagram, Reporting};
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    net::SocketAddr,
    num::{NonZeroU64, NonZeroUsize},
};

mod forwarding;
pub use forwarding::{Media, Recipient};
mod ordered;
mod picture;
pub use picture::{PublisherPicture, PublishingEdge};
mod udp;
pub use pulsebeam_transport::dtls_srtp::wan::fabric::Need;
pub use udp::SubmissionResult;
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
    Unpublish(declaration::PublisherCutoff),
    Select(edge::Match, u32),
    Picture(&'a edge::OutputCutoff, Need),
    /// Recheck individual matches without changing the authorized interest scope.
    Reauthorize,
    /// Cancel all operations of a withdrawn grant before resolving overlaps.
    Revoke(BTreeSet<NonZeroU64>),
}

/// Captured by the paired gateway when enqueueing local work. The same
/// neighbor after a drain has a different activation, even on a live LAN.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HandoffKey {
    local: u64,
    pub(super) remote: u64,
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
    Picture(PublisherPicture),
    Fence(demand::Error),
    Overflow(SessionKey),
    Stopped(
        SessionKey,
        PublicationId,
        u32,
        pulsebeam_transport::dtls_srtp::wan::fabric::Trip,
    ),
    Media(Media),
    Observed(
        SessionKey,
        Vec<pulsebeam_transport::dtls_srtp::wan::fabric::Observation>,
    ),
    Local(edge::Change),
    Refused(NonZeroU64),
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
    InvalidPacket(pulsebeam_core::fabric::WireError),
    UnauthorizedNamespace,
    PublisherDenied,
}

#[derive(Clone)]
pub struct SessionLimits {
    pub egress: pulsebeam_transport::dtls_srtp::wan::fabric::Egress,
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
    live: metrics::Gauge,
    emit: E,
}

impl<E: FnMut(Result<Updates, Error>)> Drop for Lease<'_, E> {
    fn drop(&mut self) {
        self.live.decrement(1.0);
        metrics::counter!("pulsebeam_fabric_sessions_closed_total").increment(1);
        let updates = self
            .owner
            .borrow_mut()
            .submit(Input::Disconnected(self.key));
        (self.emit)(updates);
    }
}

/// Grant expansion can inspect provisioning, never other handles or discovered publications.
pub struct InterestScope<'a> {
    transit: &'a Transit,
    capacity: usize,
}

impl InterestScope<'_> {
    pub fn namespaces(&self) -> impl Iterator<Item = &str> {
        self.transit.namespaces()
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }
}

pub struct Routing {
    picture_requests: Option<pulsebeam_runtime::sync::mpsc::Receiver<edge::PictureRequest>>,
    region: Region,
    interests: Interests,
    edge: Edge,
    declarations: Declarations,
    demands: Demands,
    admission: BTreeMap<PublicationId, demand::forwarding::Context>,
    pictures: picture::Pictures,
    sessions: BTreeMap<SessionKey, Association>,
    pacing: BTreeMap<SessionKey, demand::forwarding::Queue>,
    writers: BTreeMap<SessionKey, ordered::Writer>,
    endpoints: BTreeMap<SessionKey, std::rc::Rc<udp::Endpoint>>,
    handoffs: BTreeMap<u64, HandoffKey>,
    budget: Budget,
    repair: bool,
    transit: Transit,
}

impl Routing {
    #[cfg(test)]
    pub(crate) fn isolated(namespaces: Vec<String>, handles: usize, publications: usize) -> Self {
        let region = Region::new(
            topology::Roster::new(&[1], &[], &[]).unwrap(),
            1,
            NonZeroU64::MIN,
        )
        .unwrap();
        Self::new(
            region,
            NonZeroUsize::new(handles).unwrap(),
            NonZeroUsize::new(publications).unwrap(),
            Budget::MAX,
            false,
            Transit::new(namespaces).unwrap(),
        )
    }
    pub(super) fn new(
        region: Region,
        interests: NonZeroUsize,
        declarations: NonZeroUsize,
        budget: Budget,
        repair: bool,
        transit: Transit,
    ) -> Self {
        // Reserve room for both command kinds per admitted handle, with a
        // hard cap independent of the wildcard match product.
        let capacity = interests.get().saturating_mul(2).min(65_536);
        let (sender, requests) = pulsebeam_runtime::sync::mpsc::channel(capacity);
        Self {
            picture_requests: Some(requests),
            region,
            interests: Interests::new(interests),
            edge: Edge::new(declarations, sender),
            declarations: Declarations::new(declarations),
            demands: Demands::default(),
            admission: BTreeMap::new(),
            pictures: picture::Pictures::default(),
            sessions: BTreeMap::new(),
            pacing: BTreeMap::new(),
            writers: BTreeMap::new(),
            endpoints: BTreeMap::new(),
            handoffs: BTreeMap::new(),
            budget,
            repair,
            transit,
        }
    }

    // Terminal, after the session drivers have gone. Fence retained output
    // cutoffs without depending on a final successful projection or write.
    pub(super) fn retire(&mut self) -> Vec<std::sync::Weak<dyn PublishingEdge + Send + Sync>> {
        self.edge.retire();
        self.interests.retire();
        self.demands = Demands::default();
        self.admission.clear();
        self.pictures = picture::Pictures::default();
        self.declarations.retire()
    }

    #[cfg(all(test, feature = "transport-conformance"))]
    pub(crate) fn interests(&self) -> &Interests {
        &self.interests
    }

    pub fn interest_scope(&self) -> InterestScope<'_> {
        InterestScope {
            transit: &self.transit,
            capacity: self.interests.capacity(),
        }
    }

    pub(crate) fn take_picture_requests(
        &mut self,
    ) -> Option<pulsebeam_runtime::sync::mpsc::Receiver<edge::PictureRequest>> {
        self.picture_requests.take()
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

    #[cfg(test)]
    fn open(&mut self, key: SessionKey, from: SocketAddr, bytes: &[u8]) -> Option<Arrival> {
        self.demands
            .open(&mut self.sessions, key, from, bytes, self.budget)
    }

    pub(super) fn share_installations(&mut self, installations: demand::Installations) {
        self.demands.installations = installations;
    }
    pub(super) fn share_path(&mut self, peer: u64, path: demand::Admission) {
        self.demands.share_path(peer, path);
    }

    pub(super) fn resume_admissions(&mut self) -> Result<Updates, Error> {
        let mut updates = Updates::default();
        self.aggregate(&mut updates, None);
        self.dispatch(updates)
    }

    pub(super) fn requalify(&mut self, peer: u64) -> bool {
        self.region.session(peer).is_none() && self.demands.requalify(peer)
    }

    fn collect_stops(&mut self, key: SessionKey, updates: &mut Updates) {
        let Some(session) = self.sessions.get_mut(&key) else {
            return;
        };
        let stops = session.take_stops();
        if stops.is_empty() {
            return;
        }
        for (ssrc, (reason, hold)) in stops {
            if let Some(id) = self.demands.restrict(key, ssrc, hold) {
                updates.0.push(Output::Stopped(key, id, ssrc, reason));
            }
        }
        self.aggregate(updates, None);
    }

    fn open_control(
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
        self.collect_stops(key, &mut updates);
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
    fn poll_control(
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

    pub(super) fn repair(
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

    #[cfg(all(test, not(feature = "sim")))]
    pub(super) fn protect(&mut self, work: Submission<'_>) -> Result<Option<Datagram>, Error> {
        work.protect(&self.declarations, &self.demands, &mut self.sessions)
            .map_err(Error::Demand)
    }

    /// Called only after the TLS and Hello exchange, with the resulting
    /// association. Session keys are local capabilities, never wire fields.
    fn attach(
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
        Ok((key, updates))
    }

    fn replay(&mut self, mut updates: Updates) -> Result<Updates, Error> {
        self.project(&mut updates)?;
        self.aggregate(&mut updates, None);
        Ok(updates)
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
        let start = updates.0.len();
        self.edge.refresh(&self.declarations, retired, |change| {
            updates.0.push(Output::Local(change));
        });
        let local = self.edge.selections();
        let pending =
            self.demands
                .prepare(&self.declarations, local, &mut self.sessions, self.repair);
        self.edge.bind(&self.demands, |change| {
            updates.0.push(Output::Local(change));
        });
        let mut refused = BTreeSet::new();
        for event in updates.0.iter_mut().skip(start) {
            match event {
                Output::Local(edge::Change::Install(delivery)) if !self.edge.admit(*delivery) => {
                    refused.insert(delivery.selected.publication);
                    *event = Output::Refused(delivery.selected.handle);
                }
                Output::Local(edge::Change::Uninstall(delivery)) => {
                    if let Some(endpoint) =
                        self.edge.imported_endpoint(delivery.selected.publication)
                    {
                        endpoint.recheck_outputs();
                    }
                }
                _ => {}
            }
        }
        let corrections = refused.into_iter().map(|id| (id, self.edge.selection(id)));
        let changes =
            self.demands
                .commit(pending, &self.declarations, &mut self.sessions, corrections);
        // A publisher outlives its last child, including while a failed
        // session has no replacement. Do not admit an old original again.
        self.admission.retain(|&id, _| {
            self.demands.has_children(id)
                || self.edge.retains(id)
                || self
                    .declarations
                    .input_live(id, declaration::Source::Registration, 0)
        });
        self.pictures
            .prune(&self.edge, &self.demands, &mut self.sessions);
        for change in &changes.ordered {
            if let demand::Change::Peer(key, _) = change
                && let Some(endpoint) = self.endpoints.get(key)
            {
                endpoint.wake();
            }
        }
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

    pub(super) fn apply(&mut self, input: Input<'_>) -> Result<Updates, Error> {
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
            Input::Acquire(_, grant) => {
                if grant
                    .selectors
                    .iter()
                    .any(|s| !self.transit.permits(s.namespace()))
                {
                    return Err(Error::UnauthorizedNamespace);
                }
                None
            }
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
                self.endpoints.remove(&key);
                self.pacing.remove(&key);
                let writer = self.writers.remove(&key);
                if self.sessions.remove(&key).is_some_and(|s| s.exhausted())
                    && let Some(writer) = writer
                {
                    writer.replace();
                }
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
                        .acquire_all(&mut self.region, handle, grant.selectors.clone())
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
            Input::Unpublish(publisher) => {
                let Some(changes) = self
                    .declarations
                    .unpublish(&mut self.region, &self.interests, &publisher)
                    .map_err(Error::Declaration)?
                else {
                    return Ok(updates);
                };
                retired = Some(publisher.publication());
                updates.declarations(changes);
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
                if let Some(endpoint) = self.endpoints.get(&key) {
                    endpoint.wake();
                }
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
            Input::Picture(cutoff, need) => {
                self.local_picture(cutoff, need, &mut updates);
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
            Input::Revoke(handles) => {
                self.edge
                    .revoke(&handles, |change| updates.0.push(Output::Local(change)));
                updates.interests(self.interests.revoke(&mut self.region, &handles));
                self.declare(&mut updates)?;
            }
            Input::Record(_, Body::Hello(_) | Body::Alive(_)) => {
                return Err(Error::UnexpectedRecord);
            }
        }
        self.aggregate(&mut updates, retired);
        Ok(updates)
    }
}
