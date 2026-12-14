//! Aggregate subscriber and child-edge demand onto one upstream receive per
//! source. A gateway sends through an installed receive child, not directly
//! from a signed track descriptor or an ACK from downstream.

use std::collections::{BTreeMap, HashSet};

use pulsebeam_core::fabric::wan::Window;
use pulsebeam_link::NetworkId;
use pulsebeam_proto::state::Track;
use pulsebeam_runtime::time::Instant;

use crate::{
    control::{
        controller::{
            ControllerActor,
            ownership::observations::PublicationFact,
            peer_ownership::relay::{self, wan_source::WanSourceWindow, wan_transit},
        },
        link::{
            Links as MediaLinks,
            wan::{ReceivePath, WanLiveReceiveSpec},
        },
    },
    entity::{ConnectionId, EndpointKey, PublicationId, PublicationKey, TrackKind},
};

use super::{
    Connected, Member,
    forwarding::{Links, Router},
    frames::{HOPS, Request},
    media_branch::{self, Announcement, Edge, Lease, Permit, Renewal, Update},
    media_client::Demand,
    media_permit, media_protection,
};

#[derive(Clone, Copy, Ord, PartialOrd, Eq, PartialEq)]
struct Key(EndpointKey, TrackKind, PublicationId);

impl Key {
    fn new(endpoint: EndpointKey, publication: PublicationKey) -> Self {
        Self(endpoint, publication.kind(), publication.publication_id())
    }

    fn publication(self) -> PublicationKey {
        PublicationKey::new(self.1, self.2)
    }
}

struct Group<'a> {
    offer: Permit<'a>,
    local: Option<&'a Demand>,
    children: Vec<&'a Lease>,
    ambiguous: bool,
}

impl<'a> Group<'a> {
    fn add(&mut self, offer: Permit<'a>) {
        if self.offer.source.publisher != offer.source.publisher
            || self.offer.source.origin != offer.source.origin
            || self.offer.descriptor != offer.descriptor
        {
            self.ambiguous = true;
        } else if (self.offer.source.window_start, self.offer.issued_ms)
            < (offer.source.window_start, offer.issued_ms)
        {
            self.offer = offer;
        }
    }
}

pub(super) struct Plan<'a> {
    key: Key,
    offer: Permit<'a>,
    local: Option<&'a Demand>,
    children: Vec<&'a Lease>,
    upstream: Edge,
    pin_ingress: bool,
    journey: Journey,
}

struct Journey {
    border: Option<(Member, Member)>,
    visited: Vec<Member>,
    budget: u8,
    attempt: u8,
}

pub(super) fn plan<'a>(
    router: &Router<'_, Connected<'_>>,
    demands: impl Iterator<Item = &'a Demand>,
    leases: impl Iterator<Item = &'a Lease>,
    attempt_for: impl Fn(Member) -> u8,
    protect: bool,
) -> Vec<Plan<'a>> {
    let mut groups = BTreeMap::new();
    for demand in demands {
        let key = Key::new(demand.endpoint, demand.source.publisher.publication);
        let offer = Permit::from(demand);
        match groups.entry(key) {
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(Group {
                    offer,
                    local: Some(demand),
                    children: Vec::new(),
                    ambiguous: false,
                });
            }
            std::collections::btree_map::Entry::Occupied(mut entry) => entry.get_mut().add(offer),
        }
    }
    for lease in leases.filter(|lease| lease.source.origin != Some(router.local)) {
        let Some((endpoint, _)) =
            media_permit::source_name(lease.source.room.project, &lease.descriptor)
        else {
            continue;
        };
        let key = Key::new(endpoint, lease.source.publisher.publication);
        let offer = Permit::from(lease);
        match groups.entry(key) {
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(Group {
                    offer,
                    local: None,
                    children: vec![lease],
                    ambiguous: false,
                });
            }
            std::collections::btree_map::Entry::Occupied(mut entry) => {
                let group = entry.get_mut();
                group.add(offer);
                group.children.push(lease);
            }
        }
    }
    groups
        .into_iter()
        .filter_map(|(key, group)| {
            let Group {
                offer,
                local,
                mut children,
                ambiguous,
            } = group;
            if ambiguous {
                return None;
            }
            let target = offer.source.origin?;
            children.retain(|lease| offer.source.same_window(lease.source));
            // Permit freshness must not switch a shared route on every child
            // renewal. Prefer the local route, then stable downstream order.
            let cursor = if local.is_some_and(|demand| offer.source.same_window(demand.source)) {
                None
            } else {
                Some(*children.first()?)
            };
            let mut visited = children
                .iter()
                .max_by_key(|lease| lease.visited.len())
                .map_or_else(Vec::new, |lease| lease.visited.clone());
            visited.push(router.local);
            let budget = (HOPS + 1).checked_sub(u8::try_from(visited.len()).ok()?)?;
            let request = Request {
                target,
                border: cursor.and_then(|lease| lease.border),
                budget,
                attempt: cursor.map_or_else(|| attempt_for(target), |lease| lease.attempt),
                payload: &[],
            };
            let pin_ingress = protect
                && local.is_some()
                && children.is_empty()
                && router.tree.region(router.local) == router.tree.region(target)
                && media_branch::supports_protection(offer.source, offer.descriptor);
            let (upstream, border) = router.via(request, |member, request| {
                if visited.contains(&member)
                    || children.iter().any(|lease| lease.visited.contains(&member))
                {
                    return None;
                }
                let upstream = router.links.media_edge(router.links.link(member)?)?;
                Some((upstream, request.border))
            })?;
            let journey = Journey {
                border,
                visited,
                budget,
                attempt: request.attempt,
            };
            Some(Plan {
                key,
                offer,
                local,
                children,
                upstream,
                pin_ingress,
                journey,
            })
        })
        .take(relay::LIMIT)
        .collect()
}

struct Installed {
    source: WanSourceWindow,
    descriptor: Track,
    upstream: Edge,
    canonical: NetworkId,
    window: Option<Window>,
    viewer_only: bool,
    base_only: bool,
    drained: Option<Member>,
    renewal: Renewal,
}

#[derive(Default)]
pub(super) struct Receives {
    installed: BTreeMap<Key, Installed>,
}

impl Receives {
    pub(super) fn canonical_ingress(&self, demand: &Demand) -> Option<NetworkId> {
        let installed = self.installed.get(&Key::new(
            demand.endpoint,
            demand.source.publisher.publication,
        ))?;
        (installed.source.same_window(demand.source)
            && installed.source.origin == demand.source.origin)
            .then_some(installed.canonical)
    }

    pub(super) fn drained_relay(&self, demand: &Demand) -> Option<Member> {
        let installed = self.installed.get(&Key::new(
            demand.endpoint,
            demand.source.publisher.publication,
        ))?;
        installed
            .source
            .same_window(demand.source)
            .then_some(installed.drained)
            .flatten()
    }

    pub(super) fn drain_primary(
        &mut self,
        links: &mut MediaLinks,
        endpoint: EndpointKey,
        source: WanSourceWindow,
        upstream: Edge,
        relay: Member,
        now: Instant,
    ) -> Option<Vec<Update>> {
        let installed = self
            .installed
            .get_mut(&Key::new(endpoint, source.publisher.publication))?;
        let window = installed.window?;
        if !installed.viewer_only
            || installed.upstream != upstream
            || !installed.source.same_window(source)
            || installed.source.origin != source.origin
            || installed.drained.is_some()
            || links.routed_input(upstream.network, window, now).is_none()
        {
            return None;
        }
        installed.drained = Some(relay);
        installed.base_only = true;
        installed.window = None;
        links.retire_routed_wan_receive(upstream.network, window);
        let mut updates = Vec::new();
        installed.renewal.withdraw(&mut updates, now);
        Some(updates)
    }

    pub(super) fn step<'a>(
        &mut self,
        actor: &mut ControllerActor,
        plans: Vec<Plan<'a>>,
        local_member: Member,
        protected: &media_protection::Receivers,
        now: Instant,
    ) -> (Vec<Update>, media_branch::Outputs<'a>) {
        let mut next = BTreeMap::new();
        let mut updates = Vec::new();
        let mut outputs = media_branch::Outputs::new();
        for Plan {
            key,
            offer,
            local,
            children,
            upstream,
            pin_ingress,
            journey,
        } in plans
        {
            let source = offer.source;
            let Some(origin) = source.origin else {
                continue;
            };
            let mut old = self.installed.remove(&key);
            if old.as_ref().is_some_and(|old| {
                old.source.publisher != source.publisher
                    || old.source.origin != source.origin
                    || &old.descriptor != offer.descriptor
            }) && let Some(old) = old.take()
            {
                retire(actor, key, old, &mut updates, now);
            }
            let Some(track) =
                PublicationFact::routed_track(key.0, source.publisher, offer.descriptor)
            else {
                if let Some(old) = old {
                    retire(actor, key, old, &mut updates, now);
                }
                continue;
            };
            let meta = track.meta().clone();
            let receivers = local
                .into_iter()
                .flat_map(Demand::receivers)
                .collect::<HashSet<ConnectionId>>();
            let transit = (!children.is_empty()).then_some(wan_transit::SHARD);
            // The canonical peer scopes the shard route; it need not carry a
            // packet. Keep that scope while the signed publisher is unchanged.
            let canonical = old.as_ref().map_or(upstream.network, |old| old.canonical);
            if let Some(outcome) = actor.lifecycle.reconcile_routed_ingress(
                track,
                canonical,
                receivers,
                transit,
                &actor.core.registry,
                now,
            ) {
                actor.publish_track_lifecycle(outcome);
                actor.notify_scoped_source_changed(&meta);
                // Regional readers need not be members of the source room.
                for connection in local.into_iter().flat_map(Demand::receivers) {
                    actor.wake_exact_receiver(connection, &meta);
                }
            }
            if !actor.lifecycle.has_routed_ingress(
                key.0,
                source.publisher.publication,
                source.publisher.connection,
                canonical,
            ) {
                if let Some(old) = old {
                    retire(actor, key, old, &mut updates, now);
                }
                continue;
            }
            let mut installed = old.unwrap_or_else(|| Installed {
                source,
                descriptor: offer.descriptor.clone(),
                upstream,
                canonical,
                window: None,
                viewer_only: pin_ingress,
                base_only: false,
                drained: None,
                renewal: Renewal::default(),
            });
            // A cold full receive can start mid-frame. Keep the warm base leg
            // carrying playback instead of splicing an arbitrary suffix into it.
            installed.viewer_only = pin_ingress;
            if !installed.source.same_window(source) {
                installed.drained = None;
            }
            installed.base_only = installed.drained.is_some()
                || pin_ingress
                    && (installed.base_only || installed.upstream != upstream)
                    && actor
                        .links
                        .as_ref()
                        .is_some_and(|links| protected.fresh_on(links, source, upstream, now));
            let window = receive(actor, &mut installed, source, upstream, offer.expires, now);
            installed.upstream = upstream;
            installed
                .renewal
                .retain(upstream, window, &mut updates, now);
            if let Some(window) = window
                && let Some(input) = actor
                    .links
                    .as_ref()
                    .and_then(|links| links.routed_input(upstream.network, window, now))
            {
                let ack = input.ack();
                if let Some(track) = actor
                    .lifecycle
                    .source_exact(source.room, source.publisher.publication)
                {
                    source.refresh_track_ladder(track, offer.expires, now);
                }
                let _ = installed.renewal.announce(
                    Announcement {
                        upstream,
                        origin,
                        border: journey.border,
                        budget: journey.budget,
                        attempt: journey.attempt,
                        ack,
                    },
                    offer,
                    &journey.visited,
                    None,
                    now,
                    &mut updates,
                );
                if !children.is_empty()
                    && let Some((input, deadline, lineage)) = input.transit(source)
                    && let Some(lineage) = lineage.extend(local_member.node)
                {
                    for lease in children {
                        let network = lease.downstream.network;
                        if network != upstream.network
                            && lineage.can_send_to(lease.downstream.link.member.node)
                        {
                            outputs.entry(network).or_default().transit(
                                input,
                                lease.ack,
                                Some(lease.downstream.link.stream),
                                None,
                                deadline.min(lease.permit_deadline),
                            );
                        }
                    }
                }
            }
            next.insert(key, installed);
        }
        for (key, old) in std::mem::replace(&mut self.installed, next) {
            retire(actor, key, old, &mut updates, now);
        }
        (updates, outputs)
    }
}

fn receive(
    actor: &mut ControllerActor,
    installed: &mut Installed,
    source: WanSourceWindow,
    upstream: Edge,
    expires: Instant,
    now: Instant,
) -> Option<Window> {
    let ordered = matches!(actor.lifecycle.source_exact(source.room, source.publisher.publication),
        Some(crate::track::Track::Data(data)) if data.facts.topic_delivery == Some(pulsebeam_proto::state::DataDelivery::Ordered as i32));
    let links = actor.links.as_mut()?;
    let addresses = links
        .relay_targets(installed.canonical, relay::LIMIT)
        .and_then(|mut routes| routes.remove(&source.scope()))
        .unwrap_or_default();
    if let Some(window) = installed.window {
        let same_source =
            installed.source.same_window(source) && installed.source.origin == source.origin;
        if same_source
            && !installed.base_only
            && installed.upstream == upstream
            && links.retain_routed_wan_receive(
                upstream.network,
                window,
                &addresses,
                ordered,
                expires,
                now,
            )
        {
            return Some(window);
        }
        tracing::debug!(?window, ?upstream.network, same_source, targets = addresses.len(), "regional media receive replaced");
        links.retire_routed_wan_receive(installed.upstream.network, window);
        installed.window = None;
    }
    installed.source = source;
    installed.upstream = upstream;
    if installed.base_only || addresses.is_empty() {
        return None;
    }
    installed.window = actor.stage_peer_wan_live_receive(
        now,
        WanLiveReceiveSpec {
            peer: upstream.network,
            source,
            addresses,
            canonical_ingress: installed.canonical,
            path: ReceivePath::Routed(upstream.link),
            ordered,
            expires,
        },
    );
    installed.window
}

fn retire(
    actor: &mut ControllerActor,
    key: Key,
    mut installed: Installed,
    updates: &mut Vec<Update>,
    now: Instant,
) {
    installed.renewal.withdraw(updates, now);
    if let Some(window) = installed.window
        && let Some(links) = &mut actor.links
    {
        links.retire_routed_wan_receive(installed.upstream.network, window);
    }
    let endpoint = key.0;
    let publication = key.publication();
    let meta = actor
        .lifecycle
        .source_exact(endpoint.room, publication)
        .map(|track| track.meta().clone());
    if let Some(outcome) =
        actor
            .lifecycle
            .withdraw_routed_ingress(endpoint, publication, &actor.core.registry, now)
    {
        actor.publish_track_lifecycle(outcome);
        if let Some(meta) = meta {
            actor.notify_scoped_source_changed(&meta);
        }
    }
}
