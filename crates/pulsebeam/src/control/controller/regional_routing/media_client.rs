//! Poll active selector interests only. Owner replies are not an index: a row
//! survives only while its permit and at least one local interest are current.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    num::NonZeroU64,
    time::{Duration, SystemTime},
};

use pulsebeam_core::identity::NodeId;
use pulsebeam_proto::state::{Track, track::Kind};
use pulsebeam_runtime::time::Instant;

use crate::{
    control::{
        controller::{
            ControllerActor,
            native_service::{InterestOwner, MediaInterest, MediaInterestId},
            peer_ownership::relay::{self, wan_source::WanSourceWindow},
        },
        permissions::grant_kind,
    },
    entity::{EndpointKey, TrackId, TrackKind},
};

use super::{
    Member, ROUTED_READ_TTL, RegionTree,
    forwarding::{Forwarding, Links, Router},
    media_permit,
    media_read::{Get, Reply, Row},
};

const MAX_FLIGHTS: usize = 8;
const MAX_ATTACHMENTS: usize = 32;
const DELAY: Duration = Duration::from_millis(250);
// Reserve time to try another border before the current permit expires.
const FIRST_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(1);

struct Query {
    interests: Vec<MediaInterest>,
    target: usize,
    after: Option<NonZeroU64>,
    retry: Option<u8>,
    empty: bool,
}

impl Query {
    fn advance(&mut self, next: Option<NonZeroU64>) {
        self.after = next;
        self.retry = None;
        if next.is_none() {
            self.target = self.target.saturating_add(1);
        }
    }

    fn observe_page(&mut self, empty_confirmed: bool, next: Option<NonZeroU64>) {
        let valid = next.is_none_or(|cursor| self.after.is_none_or(|after| cursor > after));
        self.empty &= empty_confirmed && valid;
        self.advance(next.filter(|_| valid));
    }

    fn failed(&mut self, attempt: u8) {
        if self.retry.is_none() {
            self.retry = Some(attempt.wrapping_add(1));
        } else {
            self.observe_page(false, None);
        }
    }

    fn withdraw(&mut self, slot: usize) {
        match self.target.cmp(&slot) {
            std::cmp::Ordering::Less => (),
            std::cmp::Ordering::Equal => {
                self.after = None;
                self.retry = None;
            }
            std::cmp::Ordering::Greater => self.empty = false,
        }
    }

    fn refresh(&mut self, actor: &ControllerActor, wall: SystemTime) {
        self.interests
            .retain(|interest| actor.media_interest_current(interest, wall));
    }
}

struct Flight {
    query: Query,
    target: Member,
    attempt: u8,
    expires: Instant,
}

pub(super) struct Demand {
    pub(super) source: WanSourceWindow,
    pub(super) descriptor: Track,
    pub(super) permit: Box<[u8]>,
    pub(super) issued_ms: u64,
    wall_expiry_ms: u64,
    pub(super) expires: Instant,
    pub(super) endpoint: EndpointKey,
    track: TrackId,
    owners: BTreeSet<MediaInterestId>,
}

impl Demand {
    pub(super) fn verify(
        tree: &RegionTree,
        origin: Member,
        interests: &[MediaInterest],
        row: Row,
        now: Instant,
        wall: SystemTime,
    ) -> Option<Self> {
        let first = interests.first()?;
        let descriptor = row.descriptor()?;
        let (endpoint, track) = media_permit::source_name(first.project, &descriptor)?;
        let kind = descriptor_kind(&descriptor)?;
        let owners: BTreeSet<_> = interests
            .iter()
            .filter(|interest| allows(interest, endpoint, kind, track))
            .map(|interest| interest.owner)
            .take(MAX_ATTACHMENTS)
            .collect();
        if owners.is_empty() {
            return None;
        }
        let permit = media_permit::verify(
            tree,
            origin,
            endpoint,
            track,
            &descriptor,
            &row.permit,
            wall,
        )?;
        let ttl = Duration::from_millis(
            permit
                .expires_ms
                .checked_sub(media_permit::unix_millis(wall)?)?,
        );
        Some(Self {
            source: permit.source,
            descriptor,
            permit: row.permit,
            issued_ms: permit.issued_ms,
            wall_expiry_ms: permit.expires_ms,
            expires: now.checked_add(ttl)?,
            endpoint,
            track,
            owners,
        })
    }

    pub(super) fn receivers(&self) -> impl Iterator<Item = crate::entity::ConnectionId> + '_ {
        self.owners.iter().map(|&(connection, _)| connection)
    }

    pub(super) fn authorized(
        &self,
        actor: &ControllerActor,
        now: Instant,
        wall: SystemTime,
    ) -> bool {
        now < self.expires
            && media_permit::unix_millis(wall).is_some_and(|wall| wall < self.wall_expiry_ms)
            && self.owners.iter().any(|&owner| {
                actor.media_interest_matches(
                    owner,
                    self.endpoint,
                    self.source.publisher.publication.kind(),
                    self.track,
                    wall,
                )
            })
    }

    fn refresh(&mut self, actor: &ControllerActor, now: Instant, wall: SystemTime) -> bool {
        if now >= self.expires
            || media_permit::unix_millis(wall).is_none_or(|now| now >= self.wall_expiry_ms)
        {
            return false;
        }
        let kind = self.source.publisher.publication.kind();
        let current =
            |owner| actor.media_interest_matches(owner, self.endpoint, kind, self.track, wall);
        // An exact receiver can install between signed replies. Its lookup
        // may expire first, but neither the permit nor the grant is renewed here.
        let mut installed = Vec::new();
        self.owners.retain(|&owner| {
            if current(owner) {
                return true;
            }
            if matches!(owner.1, InterestOwner::Read(_))
                && let Some(receiver) = actor.installed_media_interest(
                    owner.0,
                    self.endpoint,
                    kind,
                    self.track,
                    &self.descriptor.publication_id,
                )
                && current(receiver)
            {
                installed.push(receiver);
            }
            false
        });
        self.owners.extend(installed);
        !self.owners.is_empty()
    }
}

fn descriptor_kind(descriptor: &Track) -> Option<TrackKind> {
    Some(match descriptor.kind.as_ref()? {
        Kind::Audio(_) => TrackKind::Audio,
        Kind::Video(_) => TrackKind::Video,
        Kind::Data(_) => TrackKind::Data,
    })
}

fn allows(
    interest: &MediaInterest,
    endpoint: EndpointKey,
    kind: TrackKind,
    track: TrackId,
) -> bool {
    interest.project == endpoint.room.project
        && interest.scope.allows(
            endpoint.room.room.as_str(),
            endpoint.participant.as_str(),
            grant_kind(kind),
            track.as_str(),
        )
}

#[derive(Default)]
pub(super) struct Client {
    targets: Box<[NodeId]>,
    after: Option<MediaInterestId>,
    ready: VecDeque<Query>,
    flights: BTreeMap<NonZeroU64, Flight>,
    demand: BTreeMap<(Member, relay::Key), Demand>,
    serial: u64,
    attempts: BTreeMap<Member, u8>,
    next_sweep: Option<Instant>,
    empty: BTreeMap<MediaInterestId, (MediaInterest, Instant)>,
    changed: BTreeSet<MediaInterestId>,
}

impl Client {
    pub(super) fn new(targets: Box<[NodeId]>) -> Self {
        Self {
            targets,
            ..Self::default()
        }
    }

    pub(super) fn withdraw_member(&mut self, member: Member) {
        let Some(slot) = self.targets.iter().position(|node| *node == member.node) else {
            return;
        };
        for query in &mut self.ready {
            query.withdraw(slot);
        }
        self.flights.retain(|_, flight| {
            if flight.target == member {
                return false;
            }
            flight.query.withdraw(slot);
            true
        });
        self.demand.retain(|(owner, _), _| *owner != member);
        self.attempts.remove(&member);
        self.changed
            .extend(std::mem::take(&mut self.empty).into_keys());
    }

    pub(super) fn take_coverage_changes(&mut self) -> BTreeSet<MediaInterestId> {
        std::mem::take(&mut self.changed)
    }

    pub(super) fn empty_confirmed(
        &self,
        owner: MediaInterestId,
        revision: u64,
        now: Instant,
    ) -> bool {
        self.targets.is_empty()
            || self.empty.get(&owner).is_some_and(|(interest, expires)| {
                revision == interest.authorization && now < *expires
            })
    }

    fn finish(&mut self, actor: &ControllerActor, query: Query, now: Instant) {
        let Some(expires) = now.checked_add(ROUTED_READ_TTL) else {
            return;
        };
        for interest in query.interests {
            let owner = interest.owner;
            if !actor.needs_empty_proof(owner) {
                continue;
            }
            if query.empty {
                if let Some(current) = self.empty.get_mut(&owner) {
                    if current.0.authorization != interest.authorization {
                        self.changed.insert(owner);
                    }
                    *current = (interest, expires);
                } else if self.empty.len() < relay::LIMIT {
                    self.empty.insert(owner, (interest, expires));
                    self.changed.insert(owner);
                }
            } else if self.empty.remove(&owner).is_some() {
                self.changed.insert(owner);
            }
        }
    }

    pub(super) fn demands(&self) -> impl Iterator<Item = &Demand> {
        self.demand.values()
    }

    pub(super) fn attempt_for(&self, target: Member) -> u8 {
        self.attempts.get(&target).copied().unwrap_or_default()
    }

    pub(super) fn receive(
        &mut self,
        actor: &ControllerActor,
        tree: &RegionTree,
        target: Member,
        reply: Reply,
        now: Instant,
        wall: SystemTime,
    ) {
        let Some(current) = self.flights.get(&reply.id) else {
            return;
        };
        if current.target != target || now >= current.expires {
            return;
        }
        let Some(Flight {
            mut query, attempt, ..
        }) = self.flights.remove(&reply.id)
        else {
            return;
        };
        query.refresh(actor, wall);
        if query.interests.is_empty() {
            return;
        }
        if let Some(page) = reply.page {
            query.observe_page(page.row.as_ref().is_some_and(Row::proves_empty), page.next);
            if let Some(demand) = page
                .row
                .filter(|row| !row.proves_empty())
                .and_then(|row| Demand::verify(tree, target, &query.interests, row, now, wall))
            {
                tracing::debug!(
                    ?target,
                    attempt,
                    issued_ms = demand.issued_ms,
                    valid_ms = demand.expires.saturating_duration_since(now).as_millis(),
                    "regional media permit received"
                );
                self.attempts.insert(target, attempt);
                self.record(target, demand);
            }
        } else {
            // A rejected continuation is not evidence of an empty owner.
            query.observe_page(false, None);
        }
        self.ready.push_back(query);
    }

    fn record(&mut self, origin: Member, mut demand: Demand) {
        let key = (origin, demand.source.scope());
        if let Some(current) = self.demand.get_mut(&key) {
            // A newer permit does not give its page priority over existing viewers.
            let incoming = std::mem::take(&mut demand.owners);
            // An identical signed reply is not a new local lease.
            if demand.issued_ms > current.issued_ms
                || (demand.issued_ms == current.issued_ms
                    && demand.source.sequence_anchor > current.source.sequence_anchor
                    && demand.source.publisher == current.source.publisher)
            {
                demand.owners = std::mem::take(&mut current.owners);
                *current = demand;
            }
            for owner in incoming {
                if current.owners.len() == MAX_ATTACHMENTS {
                    break;
                }
                current.owners.insert(owner);
            }
        } else if self.demand.len() < relay::LIMIT {
            self.demand.insert(key, demand);
        }
    }

    pub(super) fn step(
        &mut self,
        actor: &ControllerActor,
        router: &Router<'_, impl Links>,
        forwarding: &mut Forwarding,
        now: Instant,
        wall: SystemTime,
    ) {
        self.empty.retain(|owner, (interest, expires)| {
            let current = actor.media_interest_current(interest, wall);
            if current && now >= *expires {
                self.changed.insert(*owner);
            }
            current && now < *expires
        });
        self.demand
            .retain(|_, demand| demand.refresh(actor, now, wall));
        if self.targets.is_empty() {
            return;
        }
        self.flights.retain(|_, flight| {
            flight.query.refresh(actor, wall);
            if flight.query.interests.is_empty() {
                return false;
            }
            if now >= flight.expires {
                let mut query = Query {
                    interests: std::mem::take(&mut flight.query.interests),
                    ..flight.query
                };
                if query.retry.is_some() {
                    self.attempts
                        .insert(flight.target, flight.attempt.wrapping_add(1));
                }
                query.failed(flight.attempt);
                self.ready.push_back(query);
                return false;
            }
            true
        });
        if self.ready.is_empty()
            && self.flights.is_empty()
            && self.next_sweep.is_none_or(|next| next <= now)
        {
            let (page, next) = actor.media_interest_page(self.after, wall);
            self.after = next;
            if next.is_none() {
                self.next_sweep = now.checked_add(DELAY);
            }
            for interest in page {
                enqueue(&mut self.ready, interest);
            }
        }
        let count = self
            .ready
            .len()
            .min(MAX_FLIGHTS.saturating_sub(self.flights.len()));
        for _ in 0..count {
            let Some(mut query) = self.ready.pop_front() else {
                break;
            };
            query.refresh(actor, wall);
            let Some(interest) = query.interests.first() else {
                continue;
            };
            let Some(&node) = self.targets.get(query.target) else {
                self.finish(actor, query, now);
                continue;
            };
            let Some(target) = router.tree.current_member(node) else {
                query.observe_page(false, None);
                self.ready.push_back(query);
                continue;
            };
            let Some(id) = self.serial.checked_add(1).and_then(NonZeroU64::new) else {
                break;
            };
            self.serial = id.get();
            let Some(expires_ms) = wall
                .checked_add(ROUTED_READ_TTL)
                .and_then(media_permit::unix_millis)
            else {
                continue;
            };
            let grant_expires_ms = query
                .interests
                .iter()
                .map(|interest| interest.expires_unix.saturating_mul(1_000))
                .max()
                .unwrap_or_default();
            let get = Get {
                id,
                project: interest.project,
                scope: interest.scope.clone(),
                after: query.after,
                expires_ms: expires_ms.min(grant_expires_ms),
                demand_expires_ms: query
                    .interests
                    .iter()
                    .filter(|interest| interest.wants_media)
                    .map(|interest| interest.expires_unix.saturating_mul(1_000).min(expires_ms))
                    .max(),
            };
            let attempt = query.retry.unwrap_or_else(|| self.attempt_for(target));
            let timeout = if query.retry.is_some() {
                ROUTED_READ_TTL
            } else {
                FIRST_ATTEMPT_TIMEOUT
            };
            if let Some(expires) = get.encode().and_then(|payload| {
                forwarding.request(router, target, attempt, &payload, now, timeout)
            }) {
                self.flights.insert(
                    id,
                    Flight {
                        query,
                        target,
                        attempt,
                        expires,
                    },
                );
            } else {
                query.failed(attempt);
                self.ready.push_back(query);
            }
        }
    }
}

fn enqueue(ready: &mut VecDeque<Query>, interest: MediaInterest) {
    if let Some(query) = ready.iter_mut().find(|query| {
        query
            .interests
            .first()
            .is_some_and(|other: &MediaInterest| {
                other.project == interest.project && other.scope == interest.scope
            })
    }) {
        query.interests.push(interest);
    } else {
        ready.push_back(Query {
            interests: vec![interest],
            target: 0,
            after: None,
            retry: None,
            empty: true,
        });
    }
}

#[cfg(test)]
pub(super) fn check_attachment_limit(
    origin: Member,
    interest: impl Fn() -> MediaInterest,
    page: impl Fn(&[MediaInterest], u64) -> Demand,
) {
    let full: Vec<_> = (0..MAX_ATTACHMENTS).map(|_| interest()).collect();
    let overflow = [interest()];
    let admitted: BTreeSet<_> = full.iter().map(|i| i.owner.0).collect();
    let mut client = Client::default();
    for (offset, owners) in [
        (0, full.as_slice()),
        (1, &overflow[..]),
        (2, &full),
        (3, &overflow),
    ] {
        let demand = page(owners, offset);
        let issued = demand.issued_ms;
        client.record(origin, demand);
        let current = client.demands().next().unwrap();
        assert_eq!(current.issued_ms, issued);
        assert_eq!(current.receivers().collect::<BTreeSet<_>>(), admitted);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_coverage_requires_every_page_and_target_to_confirm_absence() {
        let query = || Query {
            interests: Vec::new(),
            target: 0,
            after: None,
            retry: None,
            empty: true,
        };
        let after = NonZeroU64::new(1);
        let mut complete = query();
        complete.observe_page(true, after);
        assert_eq!(complete.target, 0);
        complete.observe_page(true, None);
        complete.failed(4);
        assert_eq!(complete.retry, Some(5));
        assert_eq!(complete.target, 1);
        complete.observe_page(true, None);
        assert_eq!(complete.target, 2);
        assert!(complete.empty);

        complete.withdraw(0);
        assert!(
            !complete.empty,
            "a previous boot cannot certify an empty slot"
        );
        let mut paging = query();
        paging.observe_page(true, after);
        paging.withdraw(1);
        assert_eq!(paging.after, after);
        paging.withdraw(0);
        assert_eq!(paging.after, None, "continuations are boot-scoped");

        let mut stalled = query();
        stalled.observe_page(true, after);
        stalled.observe_page(true, after);
        assert!(!stalled.empty);
        assert_eq!(stalled.target, 1);

        let mut unresolved = query();
        unresolved.observe_page(false, after);
        unresolved.observe_page(true, None);
        assert!(!unresolved.empty);

        let mut unreachable = query();
        unreachable.failed(4);
        unreachable.failed(5);
        assert_eq!(unreachable.retry, None);
        unreachable.observe_page(true, None);
        assert!(!unreachable.empty);
    }
}
