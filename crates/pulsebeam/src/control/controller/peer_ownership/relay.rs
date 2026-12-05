//! Association-local relay labels advertised from acknowledged shard routes.

use pulsebeam_link::NetworkId;
use pulsebeam_runtime::time::Instant;

use super::PeerNetwork;
use crate::{
    control::{
        link::{TransitIngress, TransitKind},
        peer_io::{PeerIo, SelectedIngress},
    },
    entity::{ProjectRoomKey, PublicationId, PublicationKey, TrackKind},
    route::publication::PublicationSource,
};

pub(in crate::control) mod fabric;
pub(super) mod interest;
pub(in crate::control::controller) mod wan_publisher;
pub(super) mod wan_repair;
pub(in crate::control) mod wan_source;
pub(in crate::control::controller) mod wan_transit;

pub(in crate::control) const LIMIT: usize = 128;

#[derive(Clone, Copy, Eq, PartialEq, Ord, PartialOrd)]
pub(in crate::control) struct Key {
    room: ProjectRoomKey,
    publication: PublicationId,
    kind: TrackKind,
    reverse: bool,
}

impl Key {
    pub(in crate::control) fn new(
        room: ProjectRoomKey,
        publication: PublicationKey,
        reverse: bool,
    ) -> Self {
        Self {
            room,
            publication: publication.publication_id(),
            kind: publication.kind(),
            reverse,
        }
    }
}

pub(super) struct RemoteMediaImage<'a> {
    pub peer: NetworkId,
    pub session: super::Session,
    pub regional_peer: Option<crate::cluster::mesh::Member>,
    pub remote: Option<(Instant, &'a [wan_source::WanSourceWindow])>,
}

pub(super) fn selected_wan_ingress(
    observations: &super::Observations,
    authority: Option<&super::ReceiptAuthority>,
    links: &crate::control::link::Links,
    endpoint: crate::entity::EndpointKey,
    source: wan_source::WanSourceWindow,
    local: Option<&crate::control::lifecycle::TrackLifecycle>,
    now: Instant,
) -> Option<SelectedIngress> {
    if let Some(lifecycle) = local {
        return lifecycle.selected_ingress(source.room, source.publisher.publication);
    }
    let (upstream, fact) = observations.ingress(
        endpoint,
        now,
        |rank| !authority.is_some_and(|authority| authority.is_retired(endpoint, rank)),
        |peer| links.is_wan_peer(peer),
    )?;
    source
        .matches_fact(endpoint, fact)
        .then_some(SelectedIngress {
            source: PublicationSource {
                publication: source.publisher.publication,
                publisher: source.publisher.connection,
            },
            upstream,
            routed: false,
            data_incarnation: Some(source.publisher.incarnation),
        })
}

pub(super) fn reconcile_wan_receives(
    network: &PeerNetwork,
    io: &mut PeerIo,
    image: RemoteMediaImage<'_>,
    now: Instant,
    local: Option<&crate::control::lifecycle::TrackLifecycle>,
) {
    let RemoteMediaImage {
        peer,
        session,
        regional_peer,
        remote,
    } = image;
    let Some(links) = &mut io.links else {
        return;
    };
    links.reap();
    let mut desired = Vec::new();
    let mut expires = now;
    if let Some((deadline, sources)) = remote.filter(|(deadline, _)| now < *deadline)
        && network
            .receipt_trust
            .as_ref()
            .is_some_and(crate::control::controller::ownership::receipt::Authority::ready)
    {
        expires = deadline;
        desired.extend(sources.iter().filter_map(|&source| {
            let selection = if let Some(regional_peer) = regional_peer {
                source.offer_cut?;
                let selected = *network
                    .regional_mesh
                    .as_ref()?
                    .path(source.origin?)?
                    .first()?;
                Some((selected, regional_peer == selected))
            } else {
                None
            };
            let publication = source.publisher.publication;
            let (endpoint, image_fact) = network
                .observations
                .session_facts(session, now)
                .find(|(endpoint, fact)| source.matches_fact(**endpoint, fact))?;
            let selected = selected_wan_ingress(
                &network.observations,
                network.receipt_trust.as_ref(),
                links,
                *endpoint,
                source,
                local,
                now,
            )?;
            let exact = PublicationSource {
                publication,
                publisher: source.publisher.connection,
            };
            if selected.routed
                || selected.source != exact
                || (publication.kind() == TrackKind::Data
                    && selected.data_incarnation != Some(source.publisher.incarnation))
            {
                return None;
            }
            let canonical = selected.upstream;
            if links.has_transit(TransitIngress {
                shard: wan_transit::SHARD,
                room: source.room,
                source: exact,
                peer: canonical,
                reverse: publication.kind() == TrackKind::Video,
                kind: TransitKind::Regional,
            }) {
                return None;
            }
            if canonical != peer
                && (!links.is_wan_peer(canonical)
                    || network.observations.network_fact(canonical, *endpoint, now)
                        != Some(image_fact))
            {
                return None;
            }
            if !links.has_wan_ingress(canonical, source.room, publication) {
                return None;
            }
            let may_stage = selection.is_none_or(|(_, selected)| selected);
            // The held route chooses where to stage, not when to withdraw the
            // incumbent. An install ACK alone does not prove remote sending.
            if let Some((selected, false)) = selection
                && links.regional_incumbent(source, canonical, selected, now) != Some(peer)
            {
                return None;
            }
            Some((source, canonical, may_stage))
        }));
    }
    links.retain_wan_live_receives(peer, now, expires, |ack, canonical, regional| {
        if let Some(index) = desired.iter().position(|(source, selected, _)| {
            *selected == canonical
                && source.matches_ack(ack)
                && regional.is_none_or(|offered| {
                    offered.origin == source.origin && offered.same_window(*source)
                })
        }) {
            let (source, _, _) = desired.swap_remove(index);
            if canonical == peer
                && regional_peer.is_none_or(|member| source.origin == Some(member))
                && let Some(track) = local
                    .and_then(|local| local.source_exact(source.room, source.publisher.publication))
            {
                source.refresh_track_ladder(track, expires, now);
            }
            true
        } else {
            false
        }
    });
    for (source, canonical_ingress, may_stage) in desired {
        if !may_stage {
            continue;
        }
        let Some(ingress) = io.wan_ingress() else {
            return;
        };
        let _ = ingress.live(
            now,
            crate::control::link::wan::WanLiveReceiveSpec {
                live: crate::control::link::LiveReceiveSpec {
                    peer,
                    room: source.room,
                    publication: source.publisher.publication,
                    incarnation: source.publisher.incarnation,
                    sequence_anchor: source.sequence_anchor,
                    emission: source.publisher.emission,
                },
                canonical_ingress,
                start: source.window_start,
                forms: source.forms(),
                offer_cut: source.offer_cut,
                regional: regional_peer.map(|member| (member, source)),
                routed: false,
                protected: false,
                expires,
                timing: source.window_timing(),
            },
        );
    }
}
