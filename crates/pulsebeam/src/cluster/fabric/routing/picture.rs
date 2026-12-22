//! A protected command ends at its receiving router. Keep the contributors
//! only until the upstream scheduler commits a new command for that binding.
use super::super::declaration::Source;
use super::{
    Association, BTreeMap, Demands, Edge, Handoff, Instant, Need, Output, Port, PublicationId,
    Routing, SessionKey, Updates, edge,
};
use pulsebeam_transport::dtls_srtp::wan::fabric::Picture;
use std::{collections::BTreeSet, time::Duration};

#[derive(Clone, Copy, PartialOrd, Ord, PartialEq, Eq)]
enum Contributor {
    Local(edge::Target, edge::Match),
    Child {
        port: Port,
        serial: u64,
        primary: Option<u32>,
    },
}

struct Pending {
    id: PublicationId,
    contributors: BTreeSet<Contributor>,
}

impl Pending {
    fn live(&mut self, edge: &Edge, demands: &Demands) -> bool {
        self.contributors.retain(|&who| match who {
            // Once accepted, a selection-only change on the same binding
            // must not discard the command or reset its suppression window.
            Contributor::Local(target, ticket) => edge.active(target, ticket).is_some(),
            Contributor::Child {
                port,
                serial,
                primary,
            } => demands.child(self.id, port).is_some_and(|child| {
                child.declaration_id == serial && child.binding.map(|b| b.primary) == primary
            }),
        });
        !self.contributors.is_empty()
    }
}

/// A publishing edge can defer client feedback. The router alone owns
/// the live contributors, so even a queued command dies on withdrawal.
#[derive(Debug)]
pub struct PublisherPicture {
    publication: PublicationId,
    need: Need,
    lifetime: std::sync::Weak<()>,
    edge: Option<std::sync::Weak<dyn PublishingEdge + Send + Sync>>,
}

/// The publishing edge must check the exact publication and recheck the
/// command's lifetime if it defers action to the client's worker.
pub trait PublishingEdge {
    fn active(&self) -> bool {
        true
    }
    /// First and last demand across all outputs, independent of mask changes.
    fn publisher_activity(&self, _active: bool) {}
    fn publisher_picture(&self, command: PublisherPicture) -> bool;
}

impl PublisherPicture {
    pub(in crate::cluster::fabric) fn dispatch(mut self) -> bool {
        self.is_live()
            && self
                .edge
                .take()
                .and_then(|edge| edge.upgrade())
                .is_some_and(|edge| edge.publisher_picture(self))
    }

    pub fn publication(&self) -> PublicationId {
        self.publication
    }

    pub fn need(&self) -> Need {
        self.need
    }

    pub fn is_live(&self) -> bool {
        self.lifetime.strong_count() != 0
    }
}

struct PublisherCommand {
    sent: Instant,
    pending: Pending,
    lifetime: edge::OutputLifetime,
}

#[derive(Default)]
pub(super) struct Pictures {
    queued: BTreeMap<SessionKey, BTreeMap<Picture, Pending>>,
    publisher: BTreeMap<(PublicationId, Need), PublisherCommand>,
}
impl Pictures {
    pub(super) fn recheck(
        &mut self,
        key: SessionKey,
        session: &mut Association,
        edge: &Edge,
        demands: &Demands,
    ) {
        if let Some(queue) = self.queued.get_mut(&key) {
            queue.retain(|&request, pending| {
                if !session.picture_pending(request) {
                    return false;
                }
                if pending.live(edge, demands) {
                    return true;
                }
                session.cancel_picture(request);
                false
            });
        }
    }
    pub(super) fn prune(
        &mut self,
        edge: &Edge,
        demands: &Demands,
        sessions: &mut BTreeMap<SessionKey, Association>,
    ) {
        self.publisher.retain(|&(id, _), command| {
            matches!(demands.upstream(id), Some((Source::Registration, _)))
                && command.pending.live(edge, demands)
        });
        self.queued.retain(|key, _| sessions.contains_key(key));
        for (&key, session) in sessions {
            self.recheck(key, session, edge, demands);
        }
    }
}

impl Routing {
    pub(super) fn local_picture(
        &mut self,
        cutoff: &edge::OutputCutoff,
        need: Need,
        updates: &mut Updates,
    ) {
        if let Some(delivery) = self.edge.installed(cutoff) {
            self.route_picture(
                delivery.selected.publication,
                need,
                Contributor::Local(delivery.target, delivery.selected),
                updates,
            );
        }
    }
    pub(super) fn peer_picture(
        &mut self,
        key: SessionKey,
        request: Picture,
        updates: &mut Updates,
    ) {
        if let Some(id) = self.demands.outgoing(key, request.primary) {
            self.child_picture(id, Port::Peer(key), request.need, updates);
        }
    }
    pub(super) fn handoff_picture(
        &mut self,
        remote: u64,
        serial: u64,
        need: Need,
        updates: &mut Updates,
    ) {
        let port = Port::Handoff(remote);
        if let Some((id, _)) = self.declarations.issued(port, serial) {
            self.child_picture(id, port, need, updates);
        }
    }
    fn child_picture(&mut self, id: PublicationId, port: Port, need: Need, updates: &mut Updates) {
        let Some(child) = self.demands.child(id, port) else {
            return;
        };
        let who = Contributor::Child {
            port,
            serial: child.declaration_id,
            primary: child.binding.map(|b| b.primary),
        };
        self.route_picture(id, need, who, updates);
    }
    fn route_picture(
        &mut self,
        id: PublicationId,
        need: Need,
        who: Contributor,
        updates: &mut Updates,
    ) {
        let Some((source, upstream)) = self.demands.upstream(id) else {
            return;
        };
        if matches!((source,who),(Source::Remote(up),Contributor::Child{port,..}) if up==port) {
            return;
        }
        let Some(supply) = self.declarations.supply(id) else {
            return;
        };
        if !u8::try_from(supply.record.primary_pt)
            .ok()
            .and_then(|pt| super::Profile::from_pt(pt).ok())
            .is_some_and(super::Profile::is_video)
        {
            return;
        }
        let now = Instant::now();
        match source {
            Source::Registration => {
                let commands = &mut self.pictures.publisher;
                if let Some(command) = commands.get_mut(&(id, need))
                    && now.saturating_duration_since(command.sent) < Duration::from_secs(1)
                {
                    command.pending.contributors.insert(who);
                    return;
                }
                let command = PublisherCommand {
                    sent: now,
                    pending: Pending {
                        id,
                        contributors: BTreeSet::from([who]),
                    },
                    lifetime: edge::OutputLifetime::default(),
                };
                updates.0.push(Output::Picture(PublisherPicture {
                    publication: id,
                    need,
                    lifetime: command.lifetime.weak(),
                    edge: self.declarations.feedback(id),
                }));
                commands.insert((id, need), command);
            }
            Source::Remote(Port::Handoff(remote)) => updates.0.push(Output::Handoff(
                remote,
                Handoff::Picture {
                    declaration_id: upstream.declaration_id,
                    need,
                },
            )),
            Source::Remote(Port::Peer(key)) => {
                let Some(binding) = upstream.binding else {
                    return;
                };
                let Some(session) = self.sessions.get_mut(&key) else {
                    return;
                };
                let request = Picture {
                    primary: binding.primary,
                    need,
                };
                let pending = session.picture_pending(request);
                if !session.request_picture(now.into_std(), request) {
                    return;
                }
                if let Some(endpoint) = self.endpoints.get(&key) {
                    endpoint.wake();
                }
                let queue = self.pictures.queued.entry(key).or_default();
                if !pending {
                    queue.remove(&request);
                }
                queue
                    .entry(request)
                    .or_insert_with(|| Pending {
                        id,
                        contributors: BTreeSet::new(),
                    })
                    .contributors
                    .insert(who);
            }
        }
    }
}
