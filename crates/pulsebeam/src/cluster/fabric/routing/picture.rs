//! A protected command ends at its receiving router. Keep the contributors
//! only until the upstream scheduler commits a new command for that binding.
use super::super::declaration::Source;
use super::{
    Association, BTreeMap, Demands, Edge, Handoff, Instant, Need, Output, Port, PublicationId,
    Routing, SessionKey, Updates, edge,
};
use pulsebeam_transport::dtls_srtp::wan::fabric::Picture;
use std::{collections::BTreeSet, sync::atomic::Ordering, time::Duration};

// Only the router writes the committed union. The publisher may hold the
// command past dispatch, but cannot retain demand after its owner retires.
#[allow(
    clippy::disallowed_types,
    reason = "one shared cutoff per suppressed command, not per packet or viewer"
)]
type CommandSelection = std::sync::Arc<Selection>;

// A direct primary is shared by every target. Separate encodings may act
// only on targets covered by a still-live indication. Each consumer reads
// just one word, never a pair of independently published snapshots.
#[derive(Debug, Default)]
#[allow(
    clippy::disallowed_types,
    reason = "the routing owner publishes feedback cutoffs to the endpoint worker"
)]
struct Selection {
    current: std::sync::atomic::AtomicU32,
    requested: std::sync::atomic::AtomicU32,
}

impl Selection {
    fn publish(&self, current: u32, offered: u32) {
        for (slot, value) in [
            (&self.current, current),
            (&self.requested, current & offered),
        ] {
            if slot.load(Ordering::Relaxed) != value {
                slot.store(value, Ordering::Relaxed);
            }
        }
    }
}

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

impl Contributor {
    fn live(self, id: PublicationId, edge: &Edge, demands: &Demands) -> bool {
        match self {
            // Once accepted, a selection-only change on the same binding
            // must not discard the command or reset its suppression window.
            Contributor::Local(target, ticket) => edge.active(target, ticket).is_some(),
            Contributor::Child {
                port,
                serial,
                primary,
            } => demands.child(id, port).is_some_and(|child| {
                child.declaration_id == serial && child.binding.map(|b| b.primary) == primary
            }),
        }
    }
}

impl Pending {
    fn live(&mut self, edge: &Edge, demands: &Demands) -> bool {
        self.contributors
            .retain(|who| who.live(self.id, edge, demands));
        !self.contributors.is_empty()
    }
}

/// A publishing edge can defer client feedback. The router alone owns
/// the live contributors, so even a queued command dies on withdrawal.
#[derive(Debug)]
pub struct PublisherPicture {
    publication: PublicationId,
    need: Need,
    additional: Option<u32>,
    selection: CommandSelection,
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
        self.selection() != 0
    }

    pub(crate) fn selection(&self) -> u32 {
        match self.additional() {
            None => self.selection.current.load(Ordering::Relaxed),
            Some(_) => self.requested(),
        }
    }

    pub(crate) fn requested(&self) -> u32 {
        self.selection.requested.load(Ordering::Relaxed) & self.additional().unwrap_or(u32::MAX)
    }

    /// A fresh indication in an existing window is only for targets not
    /// offered yet. Only the publisher knows if they have distinct sources.
    pub(crate) fn additional(&self) -> Option<u32> {
        self.additional
    }
}

struct PublisherCommand {
    sent: Instant,
    offered: u32,
    contributors: BTreeMap<Contributor, u32>,
    selection: CommandSelection,
}

impl Drop for PublisherCommand {
    fn drop(&mut self) {
        self.selection.publish(0, 0);
    }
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
            let Some((Source::Registration, request)) = demands.upstream(id) else {
                return false;
            };
            let mut offered = 0;
            command.contributors.retain(|&who, mask| {
                if !who.live(id, edge, demands) {
                    return false;
                }
                offered |= *mask;
                true
            });
            if command.contributors.is_empty() {
                return false;
            }
            command.offered = offered;
            command.selection.publish(request.selection, offered);
            true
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
                let (selection, additional) = if let Some(command) = commands.get_mut(&(id, need))
                    && now.saturating_duration_since(command.sent) < Duration::from_secs(1)
                {
                    // Record the union at each indication, even when coalesced.
                    // Later demand alone cannot keep a retired request alive.
                    *command.contributors.entry(who).or_default() |= upstream.selection;
                    let extra = upstream.selection & !command.offered;
                    if extra == 0 {
                        return;
                    }
                    command.offered |= extra;
                    command
                        .selection
                        .publish(upstream.selection, command.offered);
                    (command.selection.clone(), Some(extra))
                } else {
                    let selection = CommandSelection::default();
                    selection.publish(upstream.selection, upstream.selection);
                    commands.insert(
                        (id, need),
                        PublisherCommand {
                            sent: now,
                            offered: upstream.selection,
                            contributors: BTreeMap::from([(who, upstream.selection)]),
                            selection: selection.clone(),
                        },
                    );
                    (selection, None)
                };
                updates.0.push(Output::Picture(PublisherPicture {
                    publication: id,
                    need,
                    selection,
                    additional,
                    edge: self.declarations.feedback(id),
                }));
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
