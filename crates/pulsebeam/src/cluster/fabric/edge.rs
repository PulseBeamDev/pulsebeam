//! Endpoint intent stays local. The network sees the first/last matching
//! Interest and one union per publication, never a consumer or output ID.

use super::{
    Declare, PublicationId,
    declaration::Declarations,
    demand::{Demands, forwarding::SupplyKey},
    publication_id,
};
use pulsebeam_core::fabric::selector::Selector;
use pulsebeam_core::{
    fabric::{
        Profile,
        canonical::{Original, Priority, Selection},
    },
    identity::ConnectionId,
    rtp_window::Receipts,
};
use pulsebeam_runtime::sync::{Notify, mpsc};
use pulsebeam_transport::dtls_srtp::wan::fabric::Need;
use std::{
    cell::{OnceCell, RefCell},
    collections::{BTreeMap, BTreeSet},
    num::{NonZeroU32, NonZeroU64, NonZeroUsize},
    sync::atomic::Ordering,
};

#[cfg(test)]
mod tests;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Target {
    pub connection: ConnectionId,
    pub receiver: Option<u64>,
}

impl From<ConnectionId> for Target {
    fn from(connection: ConnectionId) -> Self {
        Self {
            connection,
            receiver: None,
        }
    }
}

/// Stable edge metadata. Route changes and declaration IDs do not constitute
/// a new publication and must not be exposed as discovery changes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Publication {
    pub id: PublicationId,
    pub origin: u64,
    pub namespace: String,
    pub key: String,
    pub profile: Profile,
}
impl Publication {
    fn from_record(d: &Declare) -> Option<Self> {
        Some(Self {
            id: publication_id(&d.publication_id)?,
            origin: d.origin,
            namespace: d.namespace_id.clone(),
            key: d.key.clone(),
            profile: Profile::from_pt(u8::try_from(d.primary_pt).ok()?).ok()?,
        })
    }
}

type ProjectView = Box<dyn Fn(Option<u64>, &mut dyn Iterator<Item = &Publication>)>;
type InstallOutput = Box<dyn Fn(&Edge, OutputCutoff) -> bool>;

/// The endpoint authorizes the selector before installation. Its predicate
/// additionally authorizes each present or future match for this operation.
pub struct Grant {
    pub(super) selectors: std::rc::Rc<[Selector]>,
    output: Option<(Target, u32)>,
    permits: Box<dyn Fn(&Publication) -> bool>,
    install: Option<InstallOutput>,
    project: Option<ProjectView>,
    lease: Option<std::sync::Weak<()>>,
}
impl Grant {
    pub(super) fn leased(mut self, lease: std::sync::Weak<()>) -> Self {
        self.lease = Some(lease);
        self
    }

    /// Publish a coalescible, authorized local cut, never a partial enumeration.
    pub(crate) fn with_view(
        mut self,
        project: impl Fn(Option<u64>, &mut dyn Iterator<Item = &Publication>) + 'static,
    ) -> Self {
        self.project = Some(Box::new(project));
        self
    }

    pub(super) fn with_local(
        mut self,
        install: impl FnOnce(OutputCutoff) -> bool + 'static,
    ) -> Self {
        let once = std::cell::Cell::new(Some(install));
        self.install = Some(Box::new(move |_, cutoff| {
            !cutoff.is_import() && once.take().is_some_and(|install| install(cutoff))
        }));
        self
    }

    /// Bind an already authorized, exact subscription to a prepared endpoint.
    /// The member runs this for the first supply and for every replacement.
    pub fn with_import<T: 'static>(
        mut self,
        expected: Publication,
        create: impl Fn(NonZeroU64) -> Option<T> + 'static,
        install: impl Fn(&T, OutputCutoff) -> bool + 'static,
    ) -> Result<Self, super::interest::Error> {
        if self.install.is_some()
            || self.output.is_none()
            || !matches!(&*self.selectors, [selector] if selector.identifies(expected.id, &expected.namespace, &expected.key))
        {
            return Err(super::interest::Error::Invalid);
        }
        if !self.permits(&expected) {
            return Err(super::interest::Error::Denied);
        }
        let permits = self.permits;
        let profile = expected.profile;
        self.permits = Box::new(move |p| p == &expected && permits(p));
        self.install = Some(Box::new(move |edge, cutoff| {
            edge.install_import(&cutoff, profile, &create, |actor| {
                install(actor, cutoff.clone()).then_some(())
            })
            .is_some()
        }));
        Ok(self)
    }

    fn abandoned(&self) -> bool {
        self.lease
            .as_ref()
            .is_some_and(|lease| lease.strong_count() == 0)
    }

    fn permits(&self, p: &Publication) -> bool {
        !self.abandoned() && (self.permits)(p)
    }

    pub(crate) fn scoped(
        selectors: BTreeSet<Selector>,
        output: Option<(Target, u32)>,
        permits: impl Fn(&Publication) -> bool + 'static,
    ) -> Option<Self> {
        (!selectors.is_empty()).then(|| Self {
            selectors: selectors.into_iter().collect(),
            output,
            project: None,
            permits: Box::new(permits),
            install: None,
            lease: None,
        })
    }

    pub fn observe(selector: Selector, visible: impl Fn(&Publication) -> bool + 'static) -> Self {
        Self {
            selectors: [selector].into(),
            output: None,
            project: None,
            permits: Box::new(visible),
            install: None,
            lease: None,
        }
    }
    pub fn subscribe(
        selector: Selector,
        target: Target,
        selection: u32,
        deliver: impl Fn(&Publication) -> bool + 'static,
    ) -> Self {
        Self {
            selectors: [selector].into(),
            output: Some((target, selection)),
            project: None,
            permits: Box::new(deliver),
            install: None,
            lease: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Match {
    pub handle: NonZeroU64,
    pub publication: PublicationId,
    generation: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Change {
    Available(Match),
    Install(Delivery),
    Uninstall(Delivery),
    Unavailable(Match),
    Retired(Match),
    Revoked(Match),
    LocalComplete(NonZeroU64),
    Incomplete(NonZeroU64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Delivery {
    pub target: Target,
    pub selected: Match,
    pub selection: u32,
    revision: u64,
}

/// Exact installations selected for one admitted original. Queuing a fanout
/// must neither keep them live nor let a replacement inherit their packet.
pub struct Audience(BTreeMap<Target, std::sync::Weak<()>>);

impl Audience {
    pub(super) fn capture(edge: &Edge, deliveries: impl Iterator<Item = Delivery>) -> Option<Self> {
        let mut selected = BTreeMap::new();
        for delivery in deliveries {
            let Some(choice) = edge.choice(delivery.target, delivery.selected.publication) else {
                continue;
            };
            if choice.delivery == delivery
                && let Some(lifetime) = choice.lifetime.get()
            {
                selected.insert(delivery.target, lifetime.weak());
            }
        }
        (!selected.is_empty()).then_some(Self(selected))
    }
    pub fn includes(&self, cutoff: &OutputCutoff) -> bool {
        self.0
            .get(&cutoff.target)
            .is_some_and(|lifetime| lifetime.ptr_eq(&cutoff.lifetime))
    }
}

// One publication actor serves the entire local fanout for a remote supply.
// An obsolete grant must not claim its successor's destination.
#[allow(
    clippy::disallowed_types,
    reason = "shared only by the routing owner and its output installation callbacks"
)]
type SharedImport = std::sync::Arc<Import>;

struct ImportSlot {
    route: SharedImport,
    // The member owns the application actor, not the workers retaining
    // weak cutoffs. Only installation needs its concrete type.
    actor: OnceCell<Box<dyn std::any::Any>>,
}

struct Import {
    supply: SupplyKey,
    // Anchor to the first member-wide installation, even if that viewer leaves.
    incarnation: NonZeroU64,
    endpoint: std::sync::OnceLock<Box<dyn super::provision::Endpoint + Send + Sync>>,
}

#[allow(
    clippy::disallowed_types,
    reason = "share one projection slot per installed worker and one coalesced wake per router"
)]
type Shared<T> = std::sync::Arc<T>;

/// Only the receiver writes requested, only the routing owner commits.
/// Neither word carries ownership: replacement gets a new slot.
#[derive(Debug)]
#[allow(
    clippy::disallowed_types,
    reason = "coalesce allocator snapshots without queuing changes or taking locks on submission"
)]
struct Projection {
    requested: std::sync::atomic::AtomicU32,
    committed: std::sync::atomic::AtomicU32,
    changed: Shared<Notify>,
}

impl Projection {
    fn new(mask: u32, changed: Shared<Notify>) -> Self {
        Self {
            requested: mask.into(),
            committed: mask.into(),
            changed,
        }
    }

    fn request(&self, targets: NonZeroU32) {
        let mask = targets.get();
        if self.requested.load(Ordering::Relaxed) != mask {
            self.requested.store(mask, Ordering::Release);
            self.changed.notify_one();
        }
    }
}

/// A worker may retain this cutoff with its installed output. It does not
/// replace endpoint authorization or keep the output alive.
#[derive(Clone, Debug)]
pub struct OutputCutoff {
    publication: PublicationId,
    target: Target,
    lifetime: std::sync::Weak<()>,
    lease: Option<std::sync::Weak<()>>,
    import: Option<(std::sync::Weak<Import>, Profile)>,
    projection: Option<Shared<Projection>>,
    route: Option<(u32, mpsc::WeakSender<PictureRequest>)>,
}

/// Queue only the request and its authority, never a selected upstream or SSRC.
pub(crate) struct PictureRequest {
    cutoff: OutputCutoff,
    need: Need,
    authorized: Box<dyn FnOnce() -> bool + Send>,
}

impl PictureRequest {
    pub(crate) fn current(self) -> Option<(OutputCutoff, Need)> {
        (self.cutoff.is_live() && (self.authorized)()).then_some((self.cutoff, self.need))
    }
}

impl OutputCutoff {
    pub(crate) fn is_import(&self) -> bool {
        self.import.is_some()
    }

    pub(super) fn relay(&self) -> Option<(u64, u64)> {
        let (slot, _) = self.import.as_ref()?;
        slot.upgrade()?.supply.relay()
    }

    pub(crate) fn attach_import(
        &self,
        profile: Profile,
        endpoint: impl super::provision::Endpoint + Send + Sync + 'static,
    ) -> bool {
        let Some((slot, expected)) = &self.import else {
            return false;
        };
        let Some(slot) = slot.upgrade() else {
            return false;
        };
        if profile != *expected || !self.is_live() {
            return false;
        }
        if let Some(installed) = slot.endpoint.get() {
            return std::ptr::eq(endpoint.worker(), installed.worker());
        }
        match slot.endpoint.set(Box::new(endpoint)) {
            Ok(()) => true,
            Err(candidate) => slot
                .endpoint
                .get()
                .is_some_and(|installed| std::ptr::eq(candidate.worker(), installed.worker())),
        }
    }
    pub fn target(&self) -> Target {
        self.target
    }

    pub fn publication(&self) -> PublicationId {
        self.publication
    }

    pub fn is_live(&self) -> bool {
        self.lifetime.strong_count() != 0
            && self
                .lease
                .as_ref()
                .is_none_or(|lease| lease.strong_count() != 0)
    }

    /// Direct endpoint installations have no routed Demand. A whole-stream
    /// Demand is still a routed output, not a direct encoder attachment.
    pub fn demand(&self) -> Option<u32> {
        self.route.as_ref().map(|(mask, _)| {
            self.projection
                .as_ref()
                .map_or(*mask, |p| p.committed.load(Ordering::Acquire))
        })
    }

    pub(crate) fn project(&self, targets: NonZeroU32) {
        if let Some(slot) = &self.projection
            && self.is_live()
        {
            slot.request(targets);
        }
    }

    pub fn request_picture(
        &self,
        need: Need,
        authorized: impl FnOnce() -> bool + Send + 'static,
    ) -> bool {
        let Some((_, sender)) = &self.route else {
            return false;
        };
        self.is_live()
            && sender.upgrade().is_some_and(|sender| {
                let Ok(slot) = sender.try_reserve() else {
                    return false;
                };
                slot.send(PictureRequest {
                    cutoff: self.clone(),
                    need,
                    authorized: Box::new(authorized),
                });
                true
            })
    }

    pub(crate) fn allows(&self, facts: Option<Selection>) -> bool {
        self.demand()
            .is_none_or(|mask| facts.is_some_and(|s| selected(s, mask)))
    }
}

fn selected(facts: Selection, mask: u32) -> bool {
    facts
        .select(mask)
        .is_some_and(|d| d.priority != Priority::Prune)
}

/// Only the installing owner holds the strong reference. Dropping the
/// installation fences every worker, even on teardown without a release.
#[derive(Default)]
#[allow(
    clippy::disallowed_types,
    reason = "sole strong owner of an output lifetime; workers hold only weak cutoffs"
)]
pub(crate) struct OutputLifetime(std::sync::Arc<()>);

impl OutputLifetime {
    #[allow(
        clippy::disallowed_types,
        reason = "issue a weak cutoff at installation, not on packet delivery"
    )]
    pub(super) fn weak(&self) -> std::sync::Weak<()> {
        std::sync::Arc::downgrade(&self.0)
    }

    #[allow(
        clippy::disallowed_types,
        reason = "compare the two live allocation identities without refcount traffic per packet"
    )]
    pub(super) fn owns(&self, cutoff: &std::sync::Weak<()>) -> bool {
        std::sync::Arc::as_ptr(&self.0) == cutoff.as_ptr()
    }

    pub(crate) fn cutoff(
        &self,
        publication: PublicationId,
        target: Target,
        route: Option<(u32, mpsc::WeakSender<PictureRequest>)>,
    ) -> OutputCutoff {
        OutputCutoff {
            publication,
            target,
            lifetime: self.weak(),
            lease: None,
            import: None,
            projection: None,
            route,
        }
    }
}

struct Choice {
    // The grant bounds projections across receive-binding replacements.
    authorized: u32,
    delivery: Delivery,
    refreshed: bool,
    installed: Option<NonZeroU64>,
    lifetime: OnceCell<OutputLifetime>,
    projection: OnceCell<Shared<Projection>>,
}

impl Choice {
    fn new(delivery: Delivery) -> Self {
        Self {
            authorized: delivery.selection,
            delivery,
            refreshed: true,
            installed: None,
            lifetime: OnceCell::new(),
            projection: OnceCell::new(),
        }
    }

    fn refresh(&mut self, delivery: Delivery, emit: &mut impl FnMut(Change)) {
        if self.refreshed {
            return;
        }
        if self.delivery.selected != delivery.selected || self.authorized != delivery.selection {
            // An explicit grant change fences the worker and its pending snapshot.
            self.uninstall(emit);
            *self = Self::new(delivery);
        } else if let Some(slot) = self.projection.get() {
            // The allocator may narrow its grant, never suspend or enlarge it.
            let selection = slot.requested.load(Ordering::Acquire) & self.authorized;
            if selection != 0 && selection != self.delivery.selection {
                // Advance the delivery revision but retain the prepared writer.
                self.delivery = Delivery {
                    selection,
                    ..delivery
                };
                slot.committed.store(selection, Ordering::Release);
            }
        }
        self.refreshed = true;
    }

    fn uninstall(&mut self, emit: &mut impl FnMut(Change)) {
        self.lifetime.take();
        self.projection.take();
        if self.installed.take().is_some() {
            emit(Change::Uninstall(self.delivery));
        }
    }

    fn cutoff(&self, sender: &mpsc::Sender<PictureRequest>) -> OutputCutoff {
        self.lifetime.get_or_init(OutputLifetime::default).cutoff(
            self.delivery.selected.publication,
            self.delivery.target,
            Some((self.delivery.selection, sender.downgrade())),
        )
    }
}

struct Known {
    publication: Publication,
    ticket: Match,
    available: bool,
    selection: u32,
}
struct Handle {
    grant: Grant,
    known: BTreeMap<PublicationId, Known>,
    incomplete: bool,
    initial: bool,
}

#[derive(Default)]
struct Consumer {
    admitted: RefCell<Receipts<64>>,
    choices: BTreeMap<Option<u64>, Choice>,
    supply: Option<SupplyKey>,
}

pub struct Edge {
    imports: BTreeMap<PublicationId, ImportSlot>,
    pictures: mpsc::Sender<PictureRequest>,
    projections: Shared<Notify>,
    // One retained match per declaration slot per handle. Disappearance
    // cannot free a continuing subscription's duplicate history.
    limit: NonZeroUsize,
    generation: u64,
    handles: BTreeMap<NonZeroU64, Handle>,
    acquisition_order: Vec<NonZeroU64>,
    consumers: BTreeMap<PublicationId, BTreeMap<ConnectionId, Consumer>>,
}

impl Edge {
    pub(super) fn new(limit: NonZeroUsize, pictures: mpsc::Sender<PictureRequest>) -> Self {
        Self {
            imports: BTreeMap::new(),
            pictures,
            projections: Shared::default(),
            limit,
            generation: 0,
            handles: BTreeMap::new(),
            acquisition_order: Vec::new(),
            consumers: BTreeMap::new(),
        }
    }
    pub(super) fn projection_changes(&self) -> Shared<Notify> {
        self.projections.clone()
    }

    pub(super) fn retire(&mut self) {
        self.consumers.clear();
        self.imports.clear();
        self.handles.clear();
        self.acquisition_order.clear();
    }

    pub(super) fn acquire(&mut self, handle: NonZeroU64, grant: Grant) {
        self.acquisition_order.push(handle);
        self.handles.insert(
            handle,
            Handle {
                grant,
                known: BTreeMap::new(),
                incomplete: false,
                initial: true,
            },
        );
    }
    pub(super) fn abandoned(&self) -> BTreeSet<NonZeroU64> {
        self.handles
            .iter()
            .filter_map(|(&id, h)| h.grant.abandoned().then_some(id))
            .collect()
    }

    pub(super) fn release(&mut self, handle: NonZeroU64) {
        self.handles.remove(&handle);
        self.acquisition_order.retain(|&id| id != handle);
    }
    pub(super) fn revoke(&mut self, handles: &BTreeSet<NonZeroU64>, mut emit: impl FnMut(Change)) {
        self.acquisition_order.retain(|id| {
            if !handles.contains(id) {
                return true;
            }
            if let Some(handle) = self.handles.remove(id) {
                for known in handle.known.into_values() {
                    emit(Change::Revoked(known.ticket));
                }
            }
            false
        });
    }
    pub fn resolve(&self, ticket: Match) -> Option<&Publication> {
        let handle = self.handles.get(&ticket.handle)?;
        let known = handle.known.get(&ticket.publication)?;
        (known.available && known.ticket == ticket && handle.grant.permits(&known.publication))
            .then_some(&known.publication)
    }
    pub(super) fn owns_lease(&self, handle: NonZeroU64, lease: &std::sync::Weak<()>) -> bool {
        self.handles
            .get(&handle)
            .and_then(|handle| handle.grant.lease.as_ref())
            .is_some_and(|active| active.ptr_eq(lease))
    }

    pub(super) fn owns_selection(&self, ticket: Match, lease: &std::sync::Weak<()>) -> bool {
        self.owns_lease(ticket.handle, lease)
            && self.handles.get(&ticket.handle).is_some_and(|handle| {
                handle.grant.output.is_some()
                    && handle
                        .known
                        .get(&ticket.publication)
                        .is_some_and(|known| known.ticket == ticket)
            })
    }

    pub(super) fn select(&mut self, ticket: Match, selection: u32) -> bool {
        let Some(handle) = self.handles.get_mut(&ticket.handle) else {
            return false;
        };
        let Some(known) = handle.known.get_mut(&ticket.publication) else {
            return false;
        };
        if handle.grant.output.is_none()
            || known.ticket != ticket
            || !handle.grant.permits(&known.publication)
        {
            return false;
        }
        known.selection = selection;
        true
    }

    pub(super) fn refresh(
        &mut self,
        declarations: &Declarations,
        retired: Option<PublicationId>,
        mut emit: impl FnMut(Change),
    ) {
        let mut retained = BTreeSet::new();
        // Reserve a distinct revision for output changes in this projection,
        // including a binding replacement after Demand reconciliation.
        let revision = self.generation.checked_add(1);
        if let Some(next) = revision {
            self.generation = next;
        }
        for &id in &self.acquisition_order {
            let Some(handle) = self.handles.get_mut(&id) else {
                continue;
            };
            let grant = &handle.grant;
            let previous = handle.known.len();
            handle.known.retain(|&p, known| {
                if retired == Some(p) {
                    emit(Change::Retired(known.ticket));
                    return false;
                }
                if !grant.permits(&known.publication) {
                    emit(Change::Revoked(known.ticket));
                    return false;
                }
                if known.available && !declarations.supply(p).is_some_and(|s| s.local_match) {
                    known.available = false;
                    emit(Change::Unavailable(known.ticket));
                }
                known.available || grant.output.is_some()
            });
            let mut changed = handle.known.len() != previous;
            let mut incomplete =
                revision.is_none() && (grant.output.is_some() || grant.project.is_some());
            for record in declarations
                .available()
                .filter(|d| grant.selectors.iter().any(|selector| d.matches(selector)))
            {
                let Some(p) = publication_id(&record.publication_id) else {
                    continue;
                };
                if handle.known.get(&p).is_some_and(|known| known.available) {
                    continue;
                }
                let Some(publication) = Publication::from_record(record) else {
                    continue;
                };
                if !grant.permits(&publication) {
                    continue;
                }
                if let Some(known) = handle.known.get(&p) {
                    if known.publication != publication {
                        incomplete = true;
                        continue;
                    }
                } else if handle.known.len() >= self.limit.get() {
                    incomplete = true;
                    continue;
                }
                let Some(generation) = self.generation.checked_add(1) else {
                    incomplete = true;
                    continue;
                };
                self.generation = generation;
                let ticket = Match {
                    handle: id,
                    publication: p,
                    generation,
                };
                let known = handle.known.entry(p).or_insert_with(|| Known {
                    publication,
                    ticket,
                    available: true,
                    selection: grant.output.map_or(0, |(_, mask)| mask),
                });
                known.ticket = ticket;
                known.available = true;
                changed = true;
                emit(Change::Available(ticket));
            }
            if (changed || handle.initial || incomplete != handle.incomplete)
                && let Some(project) = &grant.project
            {
                project(
                    (!incomplete).then_some(self.generation),
                    &mut handle
                        .known
                        .values()
                        .filter(|known| !incomplete && known.available)
                        .map(|known| &known.publication),
                );
            }
            if handle.initial || incomplete != handle.incomplete {
                emit(if incomplete {
                    Change::Incomplete(id)
                } else {
                    Change::LocalComplete(id)
                });
                handle.incomplete = incomplete;
                handle.initial = false;
            }
            let (Some((target, _)), Some(revision)) = (grant.output, revision) else {
                continue;
            };
            for (&p, known) in &handle.known {
                retained.insert((p, target.connection));
                let consumer = self
                    .consumers
                    .entry(p)
                    .or_default()
                    .entry(target.connection)
                    .or_default();
                if !known.available {
                    continue;
                }
                let delivery = Delivery {
                    target,
                    selected: known.ticket,
                    selection: known.selection,
                    revision,
                };
                // Earliest authorized handle wins, including on reappearance.
                let choice = consumer
                    .choices
                    .entry(target.receiver)
                    .or_insert_with(|| Choice::new(delivery));
                choice.refresh(delivery, &mut emit);
            }
        }
        self.consumers.retain(|&p, consumers| {
            consumers.retain(|&id, consumer| {
                consumer.choices.retain(|_, choice| {
                    if std::mem::take(&mut choice.refreshed) {
                        return true;
                    }
                    choice.uninstall(&mut emit);
                    false
                });
                retained.contains(&(p, id))
            });
            !consumers.is_empty()
        });
    }

    pub(super) fn bind(&mut self, demands: &Demands, mut emit: impl FnMut(Change)) {
        self.imports.retain(|id, slot| {
            self.consumers.contains_key(id) && Some(slot.route.supply) == demands.supply_key(*id)
        });
        for (&id, consumers) in &mut self.consumers {
            let supply = demands.supply_key(id);
            let mut first = None;
            for consumer in consumers.values_mut() {
                let changed = consumer.supply != supply;
                consumer.supply = supply;
                for choice in consumer.choices.values_mut() {
                    if changed {
                        choice.uninstall(&mut emit);
                        choice.delivery.revision = self.generation;
                    }
                    if choice.installed.is_none()
                        && supply.is_some()
                        && choice.delivery.selection != 0
                    {
                        choice.installed = NonZeroU64::new(demands.installations.install());
                        emit(Change::Install(choice.delivery));
                    }
                    first = first.or(choice.installed);
                }
            }
            let Some(incarnation) = first else {
                self.imports.remove(&id);
                continue;
            };
            if let Some(supply) = supply
                && matches!(
                    demands.upstream(id),
                    Some((super::declaration::Source::Remote(_), _))
                )
            {
                self.imports.entry(id).or_insert_with(|| ImportSlot {
                    route: SharedImport::new(Import {
                        supply,
                        incarnation,
                        endpoint: Default::default(),
                    }),
                    actor: OnceCell::new(),
                });
            }
        }
    }

    pub(super) fn retains(&self, id: PublicationId) -> bool {
        self.consumers.contains_key(&id)
    }

    pub(super) fn selections(&self) -> impl Iterator<Item = (PublicationId, u32)> + '_ {
        self.consumers
            .iter()
            .map(|(&id, consumers)| (id, Self::mask(consumers)))
    }

    fn mask(consumers: &BTreeMap<ConnectionId, Consumer>) -> u32 {
        consumers
            .values()
            .flat_map(|consumer| consumer.choices.values())
            .fold(0, |mask, choice| mask | choice.delivery.selection)
    }

    pub(super) fn selection(&self, id: PublicationId) -> u32 {
        self.consumers.get(&id).map_or(0, Self::mask)
    }

    fn choice(&self, target: Target, publication: PublicationId) -> Option<&Choice> {
        let consumer = self.consumers.get(&publication)?.get(&target.connection)?;
        let choice = consumer.choices.get(&target.receiver)?;
        (choice.installed.is_some() && self.resolve(choice.delivery.selected).is_some())
            .then_some(choice)
    }

    /// A discovery ticket survives receive-binding replacement. Feedback
    /// deferred by a worker must still belong to the actual installation.
    pub(super) fn installed(&self, cutoff: &OutputCutoff) -> Option<Delivery> {
        let choice = self.choice(cutoff.target, cutoff.publication)?;
        choice
            .lifetime
            .get()?
            .owns(&cutoff.lifetime)
            .then_some(choice.delivery)
    }

    /// Resolve an authorized output for installation before the first packet.
    pub fn active(&self, target: Target, ticket: Match) -> Option<Delivery> {
        let delivery = self.choice(target, ticket.publication)?.delivery;
        (delivery.selected == ticket).then_some(delivery)
    }

    pub fn cutoff(&self, delivery: Delivery) -> Option<OutputCutoff> {
        let choice = self.choice(delivery.target, delivery.selected.publication)?;
        if choice.delivery != delivery {
            return None;
        }
        let mut cutoff = choice.cutoff(&self.pictures);
        let grant = &self.handles.get(&delivery.selected.handle)?.grant;
        cutoff.lease.clone_from(&grant.lease);
        if grant.install.is_some() {
            cutoff.projection = Some(
                choice
                    .projection
                    .get_or_init(|| {
                        Shared::new(Projection::new(
                            delivery.selection,
                            self.projections.clone(),
                        ))
                    })
                    .clone(),
            );
        }
        if let Some(slot) = self.imports.get(&delivery.selected.publication) {
            cutoff.import = Some((
                SharedImport::downgrade(&slot.route),
                self.resolve(delivery.selected)?.profile,
            ));
        }
        Some(cutoff)
    }

    pub(super) fn admit(&mut self, delivery: Delivery) -> bool {
        let Some(install) = self
            .handles
            .get(&delivery.selected.handle)
            .and_then(|h| h.grant.install.as_ref())
        else {
            return true;
        };
        if self
            .cutoff(delivery)
            .is_some_and(|cutoff| install(self, cutoff))
        {
            return true;
        }
        // Only exact grants install a worker. Remove its contribution before
        // the ordered Interest withdrawal can trigger another projection.
        let id = delivery.selected.publication;
        self.release(delivery.selected.handle);
        if let Some(consumer) = self
            .consumers
            .get_mut(&id)
            .and_then(|c| c.get_mut(&delivery.target.connection))
        {
            consumer.choices.remove(&delivery.target.receiver);
        }
        false
    }

    /// A supply can outlive its first subscriber. Commit its actor only
    /// after the first accepted output, then reuse it until the supply ends.
    pub(super) fn install_import<T: 'static, R>(
        &self,
        cutoff: &OutputCutoff,
        profile: Profile,
        create: impl FnOnce(NonZeroU64) -> Option<T>,
        install: impl FnOnce(&T) -> Option<R>,
    ) -> Option<R> {
        let (route, expected) = cutoff.import.as_ref()?;
        let slot = self.imports.get(&cutoff.publication)?;
        if profile != *expected
            || !cutoff.is_live()
            || !route.ptr_eq(&SharedImport::downgrade(&slot.route))
            || self.installed(cutoff).is_none()
        {
            return None;
        }
        if let Some(actor) = slot.actor.get() {
            return install(actor.downcast_ref()?);
        }
        let actor = create(slot.route.incarnation)?;
        let result = install(&actor)?;
        slot.actor.set(Box::new(actor)).ok()?;
        Some(result)
    }

    pub(super) fn imported_endpoint(
        &self,
        id: PublicationId,
    ) -> Option<&dyn super::provision::Endpoint> {
        Some(self.imports.get(&id)?.route.endpoint.get()?.as_ref())
    }
    pub fn current(&self, delivery: Delivery) -> bool {
        let target = delivery.target;
        self.active(target, delivery.selected) == Some(delivery)
    }

    /// Called only for an admitted local branch. Record once per consumer
    /// before visiting any of its independently selected outputs.
    pub fn deliver(&self, id: PublicationId, packet: Original<'_>, submit: impl FnMut(Delivery)) {
        self.deliver_at(u64::MAX, id, packet, submit);
    }
    pub(super) fn deliver_at(
        &self,
        frontier: u64,
        id: PublicationId,
        packet: Original<'_>,
        mut submit: impl FnMut(Delivery),
    ) {
        let Some(consumers) = self.consumers.get(&id) else {
            return;
        };
        for consumer in consumers.values() {
            if consumer.choices.is_empty()
                || !consumer.admitted.borrow_mut().record(packet.position.get())
            {
                continue;
            }
            for choice in consumer.choices.values() {
                let delivery = choice.delivery;
                if choice
                    .installed
                    .is_some_and(|start| start.get() <= frontier)
                    && selected(packet.dd.selection(), delivery.selection)
                    && self.current(delivery)
                {
                    submit(delivery);
                }
            }
        }
    }
}
