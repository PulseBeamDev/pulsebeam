//! Resource and catalog control shared by Native and WebRTC, independent of RTP and I/O.
//!
//! The host binds a ready, authenticated control carrier, gives it a monotonically
//! increasing generation, and supplies monotonic times on one clock. Offer each
//! polled payload promptly on that generation only. Do not retain a second send
//! queue of SDK control payloads: the current image is retried here if an offer
//! is lost or refused. The host owns use and expiry of any returned HTTPS
//! successor proof.

mod catalog;
mod managed;
mod read;

pub use managed::{BindingChange, Preparation};

use std::{collections::BTreeMap, fmt, num::NonZeroU64, time::Duration};

use catalog::Query;
pub use catalog::{CatalogProblem, CatalogSnapshot, CatalogView};
pub use pulsebeam_core::disclosure::CatalogDisclosure;
use pulsebeam_proto::native::Direction;
use pulsebeam_proto::state::{
    self as wire, ControlIntent, ControlOwnershipRequest, ControlResult, NativeRtpInstance,
    ResourceRefusal, ResourceRequest, SuccessorReceipt, control_intent::Action,
    control_result::Outcome, datagram, resource_request::Attachment,
    validation::is_application_name,
};
use read::Walk;

/// Simultaneously active, reserved, or retiring resource lifetimes.
pub const MAX_RESOURCES: usize = 128;
/// Match the edge's concurrent Native query slots.
pub const MAX_QUERIES: usize = 8;

pub(crate) const FAST_RETRY: [Duration; 3] = [
    Duration::from_millis(150),
    Duration::from_millis(300),
    Duration::from_millis(600),
];
pub(crate) const DISCOVERY_RECHECK: Duration = Duration::from_secs(2);
const SESSION_RECHECK: Duration = Duration::from_secs(30);
const RESOURCE_RECHECK: Duration = Duration::from_secs(5);

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum Error {
    #[error("wrong Native control generation")]
    Generation,
    #[error("multiple wanted values for the same Native resource")]
    DuplicateTarget,
    #[error("no Native control payload budget")]
    Budget,
    #[error("Native control capacity exhausted")]
    Capacity,
    #[error("unknown Native resource lifetime")]
    UnknownResource,
    #[error("stale or changed Native resource revision")]
    Revision,
    #[error("Native resource is retiring")]
    Retiring,
    #[error("a new Native binding needs a cold RTP instance")]
    ColdInstanceRequired,
    #[error("use retire_resource for terminal retirement")]
    Retirement,
    #[error("invalid catalog room")]
    Room,
    #[error("invalid or oversized control payload: {0:?}")]
    Codec(datagram::Error),
}

#[derive(Debug)]
pub struct Transmission {
    pub generation: u64,
    /// One canonical protobuf message. The host supplies RTP framing.
    pub payload: Vec<u8>,
}

#[derive(Debug)]
pub enum Update {
    Resource(ControlResult),
    ResourceRefused(ResourceRefusal),
    /// Inspect `catalog` for the resulting view. A rejected or invalid cut is
    /// not proof of absence; permission denial does clear the visible view.
    Catalog {
        room: String,
        problem: Option<CatalogProblem>,
    },
    /// A literal subscription was resolved or withdrawn. Reconcile Native bindings.
    Source,
    Ownership(Option<SuccessorProof>),
    Session {
        authorization: pulsebeam_proto::state::Authorization,
        closed: Option<i32>,
        successor: Option<SuccessorProof>,
    },
}

#[derive(Clone, PartialEq, Eq)]
pub struct SuccessorProof(SuccessorReceipt);

impl SuccessorProof {
    pub fn expires_at_unix_seconds(&self) -> u64 {
        self.0.expires_at_unix_seconds
    }

    pub(crate) fn into_receipt(self) -> SuccessorReceipt {
        self.0
    }
}

impl fmt::Debug for SuccessorProof {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SuccessorProof([REDACTED])")
    }
}

#[derive(Debug, Default)]
pub struct ResourceControl {
    generation: u64,
    resource_generation: Option<NonZeroU64>,
    budget: Option<usize>,
    last_resource: u64,
    resources: BTreeMap<u64, Resource>,
    catalog_scope: Option<NonZeroU64>,
    catalog_disclosure: Option<pulsebeam_core::disclosure::CatalogDisclosure>,
    read_serial: u64,
    pub(crate) sources: read::Sources,
    queries: BTreeMap<String, Query>,
    ownership_serial: u64,
    ownership: Option<Walk>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum TrackIntent {
    Publish(String),
    Subscribe {
        room: String,
        publication_id: String,
    },
}

impl TrackIntent {
    pub(crate) fn direction(&self) -> Direction {
        match self {
            Self::Publish(_) => Direction::ClientToEdge,
            Self::Subscribe { .. } => Direction::EdgeToClient,
        }
    }

    pub(crate) fn lower(
        self,
        profile_id: u32,
        settings: Option<wire::ResourceSettings>,
        binding_id: Option<u64>,
        opaque: Option<wire::OpaqueOptions>,
    ) -> Action {
        match self {
            Self::Publish(name) => Action::Publication(wire::ControlPublication {
                name,
                profile_id,
                settings,
                binding_id,
                opaque,
            }),
            Self::Subscribe {
                room,
                publication_id,
            } => Action::Subscription(wire::ControlSubscription {
                room,
                publication_id,
                profile_id,
                settings,
                binding_id,
            }),
        }
    }

    fn matches(&self, live: &wire::ControlLive) -> bool {
        match self {
            Self::Publish(name) => live
                .track
                .as_ref()
                .is_none_or(|track| track.track_id == *name),
            Self::Subscribe {
                room,
                publication_id,
            } => {
                live.publication_id == *publication_id
                    && live
                        .track
                        .as_ref()
                        .is_none_or(|track| track.room_id == *room)
            }
        }
    }
}

pub(crate) fn refusal_failure(refusal: &ResourceRefusal) -> wire::Failure {
    wire::Failure {
        code: if refusal.reason() == wire::resource_refusal::Reason::Capacity {
            wire::FailureCode::CapacityExceeded.into()
        } else {
            wire::FailureCode::InvalidConfiguration.into()
        },
        diagnostic: String::new(),
    }
}

#[derive(Debug, Default)]
struct Resource {
    binding_id: Option<u64>,
    revision: u64,
    retiring: bool,
    gone: bool,
    sent: Option<ResourceImage>,
    managed: Option<managed::Managed>,
}

#[derive(Debug)]
struct ResourceImage {
    track: Option<TrackIntent>,
    enabled_receive: bool,
    version: u64,
    observed: bool,
    retry: Retry,
}

impl ResourceControl {
    pub(crate) fn web() -> Self {
        Self {
            last_resource: datagram::WEB_RESOURCE_KEY_BIT,
            ..Self::default()
        }
    }

    /// Attach a fresh physical binding, never a predecessor or a reused
    /// generation. `catalog_scope` attests the exact authorized catalog scope
    /// (including subject and grants). Reuse it only if authorization is known
    /// unchanged; `None` suppresses queries and clears cached views.
    pub fn connect_shared(
        &mut self,
        generation: u64,
        resource_generation: NonZeroU64,
        max_rtp_payload: usize,
        catalog_scope: Option<NonZeroU64>,
        now: Duration,
    ) -> Result<(), Error> {
        if generation <= self.generation {
            return Err(Error::Generation);
        }
        if max_rtp_payload == 0 {
            return Err(Error::Budget);
        }
        self.detach();
        self.resource_generation = Some(resource_generation);
        self.generation = generation;
        self.budget = Some(max_rtp_payload.min(datagram::MAX_CONTROL_BYTES));
        self.read_serial = 0;
        self.ownership_serial = 0;
        self.reset_catalog(catalog_scope, now);
        Ok(())
    }

    pub fn is_connected(&self, generation: u64) -> bool {
        self.generation == generation && self.budget.is_some()
    }

    /// Ignore delayed closure of any predecessor binding.
    pub fn disconnect(&mut self, generation: u64) {
        if self.is_connected(generation) {
            self.catalog_scope = None;
            for query in self.queries.values_mut() {
                query.conceal();
            }
            self.detach();
        }
    }

    fn detach(&mut self) {
        self.budget = None;
        self.resource_generation = None;
        self.sources = read::Sources::default();
        self.ownership = None;
        self.resources.retain(|_, resource| {
            resource.sent = None;
            resource.binding_id = None;
            !resource.retiring && !resource.gone && resource.managed.is_none()
        });
        for query in self.queries.values_mut() {
            query.reset(None, false);
        }
    }

    /// Reserve a client lifetime key. Consumed keys are never recycled, even
    /// after their resource state is collected. The SDK model owns desired values.
    pub fn open_resource(&mut self) -> Result<u64, Error> {
        if self.resources.len() >= MAX_RESOURCES {
            return Err(Error::Capacity);
        }
        let id = next_serial(&mut self.last_resource)?;
        self.resources.insert(id, Resource::default());
        Ok(id)
    }

    pub(crate) fn forget_gone(&mut self, id: u64) {
        if self
            .resources
            .get(&id)
            .is_some_and(|resource| resource.gone)
        {
            self.resources.remove(&id);
        }
    }

    /// Previously submitted live desire needing fresh RTP preparation. The host
    /// looks up its current model value, resolves the new profile and prepares a
    /// cold attachment before resubmitting at this revision or a newer one. Old
    /// profile IDs, binding IDs, encoded images and RTP instances are not replayed.
    pub fn resources_to_rebind(&self) -> impl Iterator<Item = (u64, u64)> + '_ {
        self.resources.iter().filter_map(|(&id, resource)| {
            (resource.revision != 0 && resource.sent.is_none()).then_some((id, resource.revision))
        })
    }

    /// Install the latest complete desired image for this ready binding. Warm
    /// edits name the current binding; the host owns preparation and profile
    /// resolution. An identical submission at the current revision is a no-op
    /// and does not reset retry pacing. A higher revision supersedes immediately.
    pub fn submit(
        &mut self,
        generation: u64,
        intent: ControlIntent,
        instance: Option<NativeRtpInstance>,
        now: Duration,
    ) -> Result<(), Error> {
        if instance.is_none()
            && self.budget_for(generation).is_some()
            && self
                .resources
                .get(&intent.resource)
                .is_some_and(|resource| resource.sent.is_none())
        {
            return Err(Error::ColdInstanceRequired);
        }
        self.submit_shared(generation, intent, instance.map(Attachment::Native), now)
    }

    pub(crate) fn submit_shared(
        &mut self,
        generation: u64,
        intent: ControlIntent,
        attachment: Option<Attachment>,
        now: Duration,
    ) -> Result<(), Error> {
        let budget = self.budget_for(generation).ok_or(Error::Generation)?;
        let epoch = self.resource_generation.ok_or(Error::Generation)?;
        if matches!(intent.action, Some(Action::Retire(_))) {
            return Err(Error::Retirement);
        }
        let resource = self
            .resources
            .get_mut(&intent.resource)
            .ok_or(Error::UnknownResource)?;
        if resource.retiring || resource.gone {
            return Err(Error::Retiring);
        }
        if intent.revision < resource.revision {
            return Err(Error::Revision);
        }
        resource.install(epoch, intent, attachment, budget, now)
    }

    /// Terminal logical retirement, including while disconnected. Stop local
    /// use immediately. Only a `Retired` result confirms cutoff on a live
    /// binding; a successor HTTPS lifecycle is responsible for predecessor drain.
    pub fn retire_resource(&mut self, id: u64, revision: u64, now: Duration) -> Result<(), Error> {
        let resource = self.resources.get_mut(&id).ok_or(Error::UnknownResource)?;
        if revision < resource.revision || revision == resource.revision && !resource.retiring {
            return Err(Error::Revision);
        }
        let (Some(budget), Some(_)) = (self.budget, &resource.sent) else {
            self.resources.remove(&id);
            return Ok(());
        };
        let intent = ControlIntent {
            resource: id,
            revision,
            action: Some(Action::Retire(
                pulsebeam_proto::state::control_intent::Retire {},
            )),
        };
        let epoch = self.resource_generation.ok_or(Error::Generation)?;
        resource.install(epoch, intent, None, budget, now)?;
        resource.retiring = true;
        Ok(())
    }

    /// Set the current authenticated HTTPS grant on the exact carrier. A numeric
    /// revision enables page requests but never proves a predecessor's cache is visible.
    pub fn authorize_catalog(
        &mut self,
        generation: u64,
        revision: Option<NonZeroU64>,
        disclosure: Option<pulsebeam_core::disclosure::CatalogDisclosure>,
        now: Duration,
    ) -> Result<(), Error> {
        if generation != self.generation || generation == 0 {
            return Err(Error::Generation);
        }
        if self.catalog_scope == revision
            && (revision.is_none() || self.catalog_disclosure == disclosure)
        {
            return Ok(());
        }
        let retain = self
            .catalog_disclosure
            .as_ref()
            .zip(disclosure.as_ref())
            .filter(|(previous, current)| previous.same_partition(current))
            .map(|(_, current)| &current.scope);
        let start = (self.budget.is_some() && revision.is_some()).then_some(now);
        for query in self.queries.values_mut() {
            query.conceal();
            if revision.is_some() {
                query.disclose(start, retain);
            }
        }
        self.catalog_scope = revision;
        if revision.is_some() {
            self.catalog_disclosure = disclosure;
        }
        Ok(())
    }

    pub(crate) fn catalog_scope(&self) -> Option<NonZeroU64> {
        self.catalog_scope
    }

    /// Renew or revoke verified catalog scope, even while disconnected. Results
    /// of earlier authorization callbacks cannot alter a successor's cache.
    pub fn set_catalog_scope(
        &mut self,
        generation: u64,
        scope: Option<NonZeroU64>,
        now: Duration,
    ) -> Result<(), Error> {
        if generation != self.generation || generation == 0 {
            return Err(Error::Generation);
        }
        if scope != self.catalog_scope {
            self.reset_catalog(scope, now);
        }
        Ok(())
    }

    fn reset_catalog(&mut self, scope: Option<NonZeroU64>, now: Duration) {
        let clear = scope != self.catalog_scope || scope.is_none();
        self.catalog_scope = scope;
        let start = (self.budget.is_some() && scope.is_some()).then_some(now);
        for query in self.queries.values_mut() {
            query.reset(start, clear);
        }
    }

    pub fn open_catalog(&mut self, room: &str, now: Duration) -> Result<(), Error> {
        if !is_application_name(room) {
            return Err(Error::Room);
        }
        if self.queries.contains_key(room) {
            return Ok(());
        }
        if self.queries.len() >= MAX_QUERIES {
            return Err(Error::Capacity);
        }
        let start = (self.budget.is_some() && self.catalog_scope.is_some()).then_some(now);
        self.queries.insert(room.to_owned(), Query::new(start));
        Ok(())
    }

    pub(crate) fn retain_catalog(&mut self, retain: impl Fn(&str) -> bool) {
        self.queries.retain(|room, _| retain(room));
    }

    pub fn close_catalog(&mut self, room: &str) {
        self.queries.remove(room);
    }

    pub fn catalog(&self, room: &str) -> Option<CatalogSnapshot<'_>> {
        self.queries.get(room).map(Query::snapshot)
    }

    /// Keep the installed association's ownership proof current. Repeated
    /// requests coalesce without changing the outstanding serial or retry.
    pub fn request_ownership(&mut self, generation: u64, now: Duration) -> Result<(), Error> {
        if !self.is_connected(generation) {
            return Err(Error::Generation);
        }
        if !matches!(self.ownership, Some(Walk::Pending { .. })) {
            self.reset_ownership(Some(now));
        }
        Ok(())
    }

    /// Fence the previous query even if a rejected PATCH restores its grant.
    pub fn authorize_session(
        &mut self,
        generation: u64,
        grant: Option<NonZeroU64>,
        disclosure: Option<pulsebeam_core::disclosure::CatalogDisclosure>,
        now: Duration,
    ) -> Result<(), Error> {
        if !self.is_connected(generation) {
            return Err(Error::Generation);
        }
        self.authorize_catalog(generation, grant, disclosure, now)?;
        if let Some(grant) = grant {
            self.sources.authorize(grant.get(), now);
        } else {
            self.sources.pause();
        }
        self.reset_ownership(grant.map(|_| now));
        Ok(())
    }

    pub(crate) fn reset_ownership(&mut self, due: Option<Duration>) {
        self.ownership = due.map(|at| Walk::Due(Some(at)));
    }

    /// Current earliest deadline, not a timer identity. Re-read after every
    /// mutation or poll; unrelated outstanding resource work does not gate it.
    pub fn next_deadline(&self) -> Option<Duration> {
        self.next().map(|(at, _)| at)
    }

    /// Offer at most one current payload due at `now`. Hosts may poll a bounded
    /// number of times per turn, then consult the latest deadline again.
    pub fn poll(&mut self, now: Duration) -> Result<Option<Transmission>, Error> {
        let Some(((at, target), budget)) = self.next().zip(self.budget) else {
            return Ok(None);
        };
        if at > now {
            return Ok(None);
        }
        let payload = match target {
            Target::Resource(id) => {
                let Some(image) = self.resources.get_mut(&id).and_then(|r| r.sent.as_mut()) else {
                    return Ok(None);
                };
                image.retry.offer(now, RESOURCE_RECHECK)
            }
            Target::Catalog(room) => {
                let room = room.to_owned();
                let Some(query) = self.queries.get_mut(&room) else {
                    return Ok(None);
                };
                query.poll(&room, now, budget, &mut self.read_serial)?
            }
            Target::Source(id) => self.sources.poll(id, now, budget, &mut self.read_serial)?,
            Target::Ownership => {
                if matches!(self.ownership, Some(Walk::Due(_))) {
                    self.ownership =
                        Some(Walk::prepare(&mut self.ownership_serial, now, |request| {
                            datagram::encode_ownership_request(
                                &ControlOwnershipRequest { request },
                                budget,
                            )
                        })?);
                }
                let Some(Walk::Pending { retry, .. }) = &mut self.ownership else {
                    return Ok(None);
                };
                retry.offer(now, RESOURCE_RECHECK)
            }
        };
        Ok(Some(Transmission {
            generation: self.generation,
            payload,
        }))
    }

    /// Feed one payload only from the exact authenticated control binding.
    /// `None` includes duplicates, old generations, and other message families.
    /// Invalid payloads do not mutate state.
    pub fn receive(&mut self, generation: u64, payload: &[u8], now: Duration) -> Option<Update> {
        let budget = self.budget_for(generation)?;
        let response = datagram::Response::decode(payload, budget).ok()?;
        self.receive_response(response, now, budget, false)
    }

    pub(crate) fn receive_web(
        &mut self,
        generation: u64,
        response: datagram::Response,
        now: Duration,
    ) -> Option<Update> {
        self.receive_response(response, now, self.budget_for(generation)?, true)
    }

    fn receive_response(
        &mut self,
        response: datagram::Response,
        now: Duration,
        budget: usize,
        web: bool,
    ) -> Option<Update> {
        use datagram::Response;
        let epoch = self.resource_generation?;
        match response {
            Response::Ownership(result) => {
                if result.authorization.is_some() != web {
                    return None;
                }
                if result.closed.is_none() {
                    if !self.ownership.as_ref()?.expects(result.request) {
                        return None;
                    }
                    self.reset_ownership(now.checked_add(SESSION_RECHECK));
                } else {
                    self.reset_ownership(None);
                }
                Some(match result.authorization {
                    None => Update::Ownership(result.successor.map(SuccessorProof)),
                    Some(authorization) => Update::Session {
                        authorization,
                        closed: result.closed,
                        successor: result.successor.map(SuccessorProof),
                    },
                })
            }
            Response::Refusal(refusal) => {
                let resource = self.resources.get_mut(&refusal.resource)?;
                let image = resource.sent.as_mut()?;
                if refusal.generation != epoch.get()
                    || refusal.revision != resource.revision
                    || image.retry.attempts == 0
                    || image.observed
                {
                    return None;
                }
                if resource.binding_id.is_none() {
                    managed::fence(&mut resource.managed);
                }
                image.retry.deadline = None;
                image.observed = true;
                Some(Update::ResourceRefused(refusal))
            }
            Response::Observation(message) => {
                if message.generation != epoch.get() {
                    return None;
                }
                let result = message.result?;
                let resource = self.resources.get_mut(&result.resource)?;
                let image = resource.sent.as_mut()?;
                if result.revision != resource.revision
                    || result.version <= image.version
                    || image.retry.attempts == 0
                    || resource.gone && !resource.retiring
                {
                    return None;
                }
                match result.outcome.as_ref()? {
                    Outcome::Waiting(_) if !image.enabled_receive => return None,
                    Outcome::Live(live) | Outcome::Waiting(live) => {
                        if resource.retiring
                            || !image.track.as_ref()?.matches(live)
                            || web && (live.binding_id != result.resource || live.track.is_none())
                            || resource.binding_id.is_some_and(|id| id != live.binding_id)
                            || resource.managed.as_ref().is_some_and(|m| !m.accepts(live))
                        {
                            return None;
                        }
                        resource.binding_id = Some(live.binding_id);
                    }
                    Outcome::Selector(_) if resource.retiring || image.track.is_some() => {
                        return None;
                    }
                    Outcome::Retired(_) if !resource.retiring => return None,
                    Outcome::Gone(_) if resource.retiring => return None,
                    Outcome::Gone(_) => managed::fence(&mut resource.managed),
                    Outcome::Failure(_) if resource.binding_id.is_none() => {
                        managed::fence(&mut resource.managed);
                    }
                    _ => {}
                }
                image.version = result.version;
                image.observed = true;
                resource.gone |= matches!(result.outcome, Some(Outcome::Gone(_)));
                match &result.outcome {
                    Some(Outcome::Retired(_) | Outcome::Gone(_)) => image.retry.deadline = None,
                    // The route may settle in the same turn and lose its Live update
                    // to another datagram. Only a new version restarts fast retries.
                    outcome => {
                        image.retry.attempts = if matches!(outcome, Some(Outcome::Waiting(_))) {
                            0
                        } else {
                            FAST_RETRY.len()
                        };
                        image.retry.schedule(now, RESOURCE_RECHECK);
                    }
                }
                if let Some(Outcome::Live(live) | Outcome::Waiting(live)) = &result.outcome
                    && let Some(track) = &live.track
                    && let Some(query) = self.queries.get_mut(&track.room_id)
                {
                    query.hint(now);
                }
                if matches!(result.outcome, Some(Outcome::Retired(_))) {
                    self.resources.remove(&result.resource);
                }
                Some(Update::Resource(result))
            }
            Response::Catalog(result) => {
                let (room, query) = self
                    .queries
                    .iter_mut()
                    .find(|(room, query)| query.expects(room, &result))?;
                let problem = query.apply(room, result, now, budget, &mut self.read_serial);
                Some(Update::Catalog {
                    room: room.clone(),
                    problem,
                })
            }
            Response::SourceLookup(result) if !web => self.sources.observe(result, now),
            Response::SourceLookup(_) | Response::Selector(_) => None,
        }
    }

    fn budget_for(&self, generation: u64) -> Option<usize> {
        self.budget.filter(|_| generation == self.generation)
    }

    fn next(&self) -> Option<(Duration, Target<'_>)> {
        self.resources
            .iter()
            .filter_map(|(&id, resource)| {
                Some((
                    resource.sent.as_ref()?.retry.deadline?,
                    Target::Resource(id),
                ))
            })
            .chain(
                self.queries
                    .iter()
                    .filter_map(|(room, query)| Some((query.deadline()?, Target::Catalog(room)))),
            )
            .chain(self.sources.next().map(|(at, id)| (at, Target::Source(id))))
            .chain(
                self.ownership
                    .as_ref()
                    .and_then(|query| Some((query.deadline()?, Target::Ownership))),
            )
            .min_by_key(|(at, _)| *at)
    }
}

#[derive(Clone, Copy)]
enum Target<'a> {
    Resource(u64),
    Catalog(&'a str),
    Source(u64),
    Ownership,
}

impl Resource {
    fn install(
        &mut self,
        epoch: NonZeroU64,
        intent: ControlIntent,
        attachment: Option<Attachment>,
        budget: usize,
        now: Duration,
    ) -> Result<(), Error> {
        let revision = intent.revision;
        let request = ResourceRequest {
            generation: epoch.get(),
            intent: Some(intent),
            attachment,
        };
        let bytes = datagram::encode_resource_request(&request, budget).map_err(Error::Codec)?;
        if let Some(current) = &self.sent
            && revision == self.revision
        {
            return if bytes == current.retry.bytes {
                Ok(())
            } else {
                Err(Error::Revision)
            };
        }
        let action = request.intent.and_then(|intent| intent.action);
        let enabled_receive = matches!(&action, Some(Action::Subscription(s)) if s.settings.and_then(|settings| settings.enabled) == Some(true));
        let track = match action {
            Some(Action::Publication(p)) => Some(TrackIntent::Publish(p.name)),
            Some(Action::Subscription(s)) => Some(TrackIntent::Subscribe {
                room: s.room,
                publication_id: s.publication_id,
            }),
            Some(Action::Selector(_) | Action::Retire(_)) => None,
            _ => return Err(Error::Codec(datagram::Error::Structure)),
        };
        let version = self.sent.as_ref().map_or(0, |current| current.version);
        self.revision = revision;
        self.sent = Some(ResourceImage {
            track,
            enabled_receive,
            version,
            observed: false,
            retry: Retry::new(bytes, now),
        });
        Ok(())
    }
}

#[derive(Debug)]
struct Retry {
    bytes: Vec<u8>,
    deadline: Option<Duration>,
    attempts: usize,
}

impl Retry {
    fn new(bytes: Vec<u8>, now: Duration) -> Self {
        Self {
            bytes,
            deadline: Some(now),
            attempts: 0,
        }
    }

    fn offer(&mut self, now: Duration, recheck: Duration) -> Vec<u8> {
        self.schedule(now, recheck);
        self.bytes.clone()
    }

    fn schedule(&mut self, now: Duration, recheck: Duration) {
        let delay = FAST_RETRY.get(self.attempts).copied().unwrap_or(recheck);
        self.attempts = self
            .attempts
            .saturating_add(1)
            .min(FAST_RETRY.len().saturating_add(1));
        self.deadline = now.checked_add(delay);
    }

    fn fast_exhausted(&self) -> bool {
        self.attempts > FAST_RETRY.len()
    }
}

fn next_serial(serial: &mut u64) -> Result<u64, Error> {
    let next = serial.checked_add(1).ok_or(Error::Capacity)?;
    *serial = next;
    Ok(next)
}

#[cfg(test)]
mod tests;
