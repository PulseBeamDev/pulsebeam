//! Receiver-driven bindings. Only live declaration directions can contribute
//! to a publication's aggregate. Local handoffs never allocate SSRCs.

use super::{
    Declare, Demand, PublicationId,
    declaration::{Declarations, Source},
    interest::Port,
    topology::SessionKey,
};
use pulsebeam_core::fabric::{Profile, canonical::Binding};
use pulsebeam_transport::dtls_srtp::wan::{Direction, Error as MediaError, fabric::Association};
use std::{borrow::BorrowMut, collections::BTreeMap};

pub mod forwarding;
mod permit;

#[cfg(test)]
mod tests;

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    Invalid(Port),
    Missing(SessionKey),
    Media(SessionKey, MediaError),
}

#[derive(Debug, PartialEq, Eq)]
pub enum Change {
    Publisher(PublicationId, u32),
    Handoff {
        remote: u64,
        declaration_id: u64,
        selection: u32,
    },
    Peer(SessionKey, Demand),
}

#[derive(Default, Debug)]
#[must_use = "retire failed sessions and deliver changes in order"]
pub struct Changes {
    pub ordered: Vec<Change>,
    pub failures: Vec<Error>,
}

#[derive(Clone, Copy, Debug)]
pub struct Request {
    installed: u64,
    pub declaration_id: u64,
    pub selection: u32,
    pub binding: Option<Binding>,
}

impl Request {
    fn change(self, id: PublicationId, source: Source) -> Change {
        let Self {
            selection,
            declaration_id,
            binding,
            ..
        } = self;
        match source {
            Source::Registration => Change::Publisher(id, selection),
            Source::Remote(Port::Handoff(remote)) => Change::Handoff {
                remote,
                declaration_id,
                selection,
            },
            Source::Remote(Port::Peer(key)) => Change::Peer(
                key,
                Demand {
                    declaration_id,
                    selection,
                    primary_ssrc: binding.map_or(0, |b| b.primary),
                    rtx_ssrc: binding.and_then(|b| b.repair).unwrap_or_default(),
                },
            ),
        }
    }
}

fn profile(record: &Declare, port: Port) -> Result<Profile, Error> {
    let pt = u8::try_from(record.primary_pt).map_err(|_| Error::Invalid(port))?;
    Profile::from_pt(pt).map_err(|_| Error::Invalid(port))
}

/// Shared by every logical router using one physical member egress.
#[derive(Clone, Default)]
pub(super) struct Admission(std::rc::Rc<std::cell::Cell<usize>>);

#[derive(Default)]
struct Path {
    stopped: Admission,
    restriction: Option<Restriction>,
}
impl Path {
    fn blocked(&self) -> bool {
        self.stopped.0.get() != 0
    }
    fn stop(&mut self, hold: std::time::Duration) {
        let now = pulsebeam_runtime::time::Instant::now();
        if let Some(limit) = &mut self.restriction {
            limit.hold = hold.max(
                limit
                    .hold
                    .saturating_sub(now.saturating_duration_since(limit.since)),
            );
            limit.since = now;
        } else {
            self.stopped.0.set(self.stopped.0.get().saturating_add(1));
            self.restriction = Some(Restriction { since: now, hold });
        }
    }
    fn requalify(&mut self) -> bool {
        if let Some(limit) = &self.restriction {
            if limit.since.elapsed() < limit.hold {
                return false;
            }
            self.restriction = None;
            self.stopped.0.set(self.stopped.0.get().saturating_sub(1));
        }
        true
    }
}

struct Restriction {
    since: pulsebeam_runtime::time::Instant,
    hold: std::time::Duration,
}

/// One order across the logical routers of a physical member. An endpoint
/// samples it before queueing, without reading the routing tables.
#[allow(
    clippy::disallowed_types,
    reason = "one installation sequence shared with endpoint threads per member"
)]
#[derive(Clone, Default)]
pub(super) struct Installations(std::sync::Arc<std::sync::atomic::AtomicU64>);

impl Installations {
    pub(super) fn current(&self) -> u64 {
        self.0.load(std::sync::atomic::Ordering::Acquire)
    }
    pub(super) fn install(&self) -> u64 {
        self.0
            .fetch_add(1, std::sync::atomic::Ordering::Release)
            .strict_add(1)
    }
}

#[must_use]
pub(super) struct Pending {
    desired: BTreeMap<PublicationId, u32>,
    changes: Changes,
}

#[derive(Default)]
pub struct Demands {
    pub(super) installations: Installations,
    children: BTreeMap<(PublicationId, Port), Request>,
    upstream: BTreeMap<PublicationId, (Source, Request)>,
    incoming: BTreeMap<(SessionKey, u32), PublicationId>,
    outgoing: BTreeMap<(SessionKey, u32), PublicationId>,
    paths: BTreeMap<u64, Path>,
    outputs: BTreeMap<PublicationId, Vec<Port>>,
    local: BTreeMap<PublicationId, u32>,
}

impl Demands {
    pub(super) fn share_path(&mut self, peer: u64, stopped: Admission) {
        self.paths.insert(
            peer,
            Path {
                stopped,
                restriction: None,
            },
        );
    }

    pub(super) fn has_children(&self, id: PublicationId) -> bool {
        self.outputs.contains_key(&id)
    }

    pub fn upstream(&self, id: PublicationId) -> Option<(Source, Request)> {
        self.upstream.get(&id).copied()
    }
    pub fn child(&self, id: PublicationId, port: Port) -> Option<Request> {
        let child = *self.children.get(&(id, port))?;
        if let (Port::Peer(key), Some(binding)) = (port, child.binding)
            && self.paths.get(&key.peer()).is_some_and(Path::blocked)
            && !self.outgoing.contains_key(&(key, binding.primary))
        {
            return None;
        }
        Some(child)
    }

    pub(super) fn restrict(
        &mut self,
        key: SessionKey,
        ssrc: u32,
        hold: std::time::Duration,
    ) -> Option<PublicationId> {
        let port = Port::Peer(key);
        let (id, binding) = self
            .children
            .iter()
            .find_map(|(&(id, destination), child)| {
                let binding = child.binding?;
                (destination == port && (binding.primary == ssrc || binding.repair == Some(ssrc)))
                    .then_some((id, binding))
            })?;
        self.paths.entry(key.peer()).or_default().stop(hold);
        // A stopped repair SSRC does not stop a healthy primary.
        if binding.primary == ssrc {
            self.outgoing.remove(&(key, ssrc));
        }
        Some(id)
    }

    pub(super) fn needs_requalification(&self, peer: u64) -> bool {
        self.paths
            .get(&peer)
            .is_some_and(|path| path.restriction.is_some())
    }

    pub(super) fn requalify(&mut self, peer: u64) -> bool {
        self.paths.get_mut(&peer).is_none_or(Path::requalify)
    }

    /// Drop only the failed receive mapping. The next aggregate installs a
    /// fresh pair before emitting one replacement Demand, with no zero gap.
    pub(super) fn desynchronize(
        &mut self,
        key: SessionKey,
        ssrc: u32,
        session: &mut Association,
    ) -> bool {
        let Some(&id) = self.incoming.get(&(key, ssrc)) else {
            return false;
        };
        let Some((Source::Remote(Port::Peer(parent)), request)) = self.upstream(id) else {
            return false;
        };
        let Some(binding) = request.binding else {
            return false;
        };
        if key != parent || (binding.primary != ssrc && binding.repair != Some(ssrc)) {
            return false;
        }
        self.upstream.remove(&id);
        self.incoming.remove(&(key, binding.primary));
        if let Some(repair) = binding.repair {
            self.incoming.remove(&(key, repair));
        }
        session.retire(
            pulsebeam_runtime::time::Instant::now().into_std(),
            binding.primary,
        );
        true
    }

    pub(super) fn outgoing(&self, key: SessionKey, primary: u32) -> Option<PublicationId> {
        self.outgoing.get(&(key, primary)).copied()
    }

    fn live(
        declarations: &Declarations,
        port: Port,
        serial: u64,
    ) -> Result<Option<(PublicationId, &Declare)>, Error> {
        if !permit::issued(serial, declarations.greatest_issued(port)) {
            return Err(Error::Invalid(port));
        }
        Ok(declarations.issued(port, serial))
    }

    pub fn handoff(
        &mut self,
        declarations: &Declarations,
        remote: u64,
        serial: u64,
        selection: u32,
    ) -> Result<(), Error> {
        let port = Port::Handoff(remote);
        let Some((id, _)) = Self::live(declarations, port, serial)? else {
            return Ok(());
        };
        if selection == 0 {
            self.children.remove(&(id, port));
        } else if let Some(old) = self.children.get_mut(&(id, port))
            && old.declaration_id == serial
        {
            old.selection = selection;
        } else {
            self.children.insert(
                (id, port),
                Request {
                    installed: self.installations.install(),
                    declaration_id: serial,
                    selection,
                    binding: None,
                },
            );
        }
        Ok(())
    }

    /// On a protocol or protection error the caller must close this session.
    /// A retired ID takes precedence over all mapping checks.
    pub fn receive(
        &mut self,
        declarations: &Declarations,
        key: SessionKey,
        association: &mut Association,
        demand: Demand,
    ) -> Result<(), Error> {
        let port = Port::Peer(key);
        let Demand {
            declaration_id,
            selection,
            primary_ssrc,
            rtx_ssrc,
        } = demand;
        let Some((id, record)) = Self::live(declarations, port, declaration_id)? else {
            return Ok(());
        };
        let previous = self.children.get_mut(&(id, port));
        let current = previous.as_ref().and_then(|request| {
            let binding = request.binding?;
            Some((
                request.declaration_id,
                binding.primary,
                binding.repair.unwrap_or(0),
            ))
        });
        let action = permit::classify(current, declaration_id, selection, primary_ssrc, rtx_ssrc);
        match action {
            permit::Action::Invalid => return Err(Error::Invalid(port)),
            permit::Action::Reselect => {
                previous.ok_or(Error::Invalid(port))?.selection = selection;
                return Ok(());
            }
            permit::Action::Withdraw | permit::Action::Replace => {}
        }
        if let Some(old) = self.children.remove(&(id, port)).and_then(|r| r.binding) {
            association.retire(
                pulsebeam_runtime::time::Instant::now().into_std(),
                old.primary,
            );
        }
        if matches!(action, permit::Action::Replace) {
            let binding = Binding {
                primary: primary_ssrc,
                repair: (rtx_ssrc != 0).then_some(rtx_ssrc),
                profile: profile(record, port)?,
            };
            association
                .install(
                    pulsebeam_runtime::time::Instant::now().into_std(),
                    Direction::Send,
                    binding,
                )
                .map_err(|e| Error::Media(key, e))?;
            self.children.insert(
                (id, port),
                Request {
                    installed: self.installations.install(),
                    declaration_id,
                    selection,
                    binding: Some(binding),
                },
            );
        }
        Ok(())
    }

    #[cfg(test)]
    pub fn reconcile<A: BorrowMut<Association>>(
        &mut self,
        declarations: &Declarations,
        local: impl IntoIterator<Item = (PublicationId, u32)>,
        sessions: &mut BTreeMap<SessionKey, A>,
        repair: bool,
    ) -> Changes {
        let pending = self.prepare(declarations, local, sessions, repair);
        self.commit(pending, declarations, sessions, [])
    }

    fn stop_obsolete<A: BorrowMut<Association>>(
        &mut self,
        desired: &BTreeMap<PublicationId, u32>,
        declarations: &Declarations,
        sessions: &mut BTreeMap<SessionKey, A>,
        changes: &mut Changes,
    ) {
        // Stop every obsolete path first, including when allocation of its
        // replacement will fail. Never revive a mapping on a retired source.
        self.upstream.retain(|&id, (source, request)| {
            if desired.contains_key(&id)
                && declarations.supply(id).is_some_and(|s| {
                    s.source == *source && s.record.declaration_id == request.declaration_id
                })
            {
                return true;
            }
            // A continuing child may keep its SSRC across an ingress change.
            // Its old plaintext must not be repairable under the new supply.
            for &port in self.outputs.get(&id).into_iter().flatten() {
                if let Port::Peer(key) = port
                    && let Some(binding) = self.children.get(&(id, port)).and_then(|r| r.binding)
                    && let Some(session) = sessions.get_mut(&key)
                {
                    session.borrow_mut().discard_repairs(binding.primary);
                }
            }
            if let Source::Remote(Port::Peer(key)) = *source
                && let Some(binding) = request.binding
                && let Some(media) = sessions.get_mut(&key)
            {
                media.borrow_mut().retire(
                    pulsebeam_runtime::time::Instant::now().into_std(),
                    binding.primary,
                );
            }
            if let Source::Remote(Port::Peer(key)) = *source
                && let Some(binding) = request.binding
            {
                self.incoming.remove(&(key, binding.primary));
                if let Some(repair) = binding.repair {
                    self.incoming.remove(&(key, repair));
                }
            }
            if request.selection != 0
                && (*source == Source::Registration
                    || declarations.input_live(id, *source, request.declaration_id))
            {
                changes.ordered.push(
                    Request {
                        selection: 0,
                        binding: None,
                        ..*request
                    }
                    .change(id, *source),
                );
            }
            false
        });
    }

    // A receiver needs its mapping to install the output. Keep the last
    // advertised mask until admission, including zero for a fresh mapping.
    pub(super) fn prepare<A: BorrowMut<Association>>(
        &mut self,
        declarations: &Declarations,
        local: impl IntoIterator<Item = (PublicationId, u32)>,
        sessions: &mut BTreeMap<SessionKey, A>,
        repair: bool,
    ) -> Pending {
        let mut changes = Changes::default();
        let mut desired = BTreeMap::<PublicationId, u32>::new();
        for (id, selection) in local {
            if selection != 0 && declarations.supply(id).is_some_and(|s| s.local_match) {
                *desired.entry(id).or_default() |= selection;
            }
        }
        self.local.clone_from(&desired);
        self.outputs.clear();
        // Only bindings effective in the preceding projection may continue
        // on a stopped path. New SSRCs and TLS generations cannot bypass it.
        let mut outgoing = BTreeMap::new();
        self.children.retain(|&(id, port), request| {
            if declarations
                .exported(port, id)
                .is_some_and(|d| d.declaration_id == request.declaration_id)
            {
                if let Port::Peer(key) = port
                    && let Some(binding) = request.binding
                {
                    if !self.outgoing.contains_key(&(key, binding.primary))
                        && self.paths.get(&key.peer()).is_some_and(Path::blocked)
                    {
                        return true;
                    }
                    outgoing.insert((key, binding.primary), id);
                }
                self.outputs.entry(id).or_default().push(port);
                *desired.entry(id).or_default() |= request.selection;
                return true;
            }
            if let Port::Peer(key) = port
                && let Some(binding) = request.binding
                && let Some(media) = sessions.get_mut(&key)
            {
                media.borrow_mut().retire(
                    pulsebeam_runtime::time::Instant::now().into_std(),
                    binding.primary,
                );
            }
            false
        });
        self.outgoing = outgoing;
        self.stop_obsolete(&desired, declarations, sessions, &mut changes);
        for &id in desired.keys() {
            let Some(supply) = declarations.supply(id) else {
                continue;
            };
            let source = supply.source;
            if self.upstream.contains_key(&id) {
                continue;
            }
            let binding = if let Source::Remote(Port::Peer(key)) = source {
                let installed = profile(&supply.record, Port::Peer(key)).and_then(|profile| {
                    sessions
                        .get_mut(&key)
                        .ok_or(Error::Missing(key))?
                        .borrow_mut()
                        .allocate(
                            pulsebeam_runtime::time::Instant::now().into_std(),
                            profile,
                            repair,
                        )
                        .map_err(|e| Error::Media(key, e))
                });
                match installed {
                    Ok(binding) => {
                        self.incoming.insert((key, binding.primary), id);
                        if let Some(repair) = binding.repair {
                            self.incoming.insert((key, repair), id);
                        }
                        Some(binding)
                    }
                    Err(error) => {
                        changes.failures.push(error);
                        continue;
                    }
                }
            } else {
                None
            };
            let request = Request {
                installed: self.installations.install(),
                declaration_id: supply.record.declaration_id,
                selection: 0,
                binding,
            };
            self.upstream.insert(id, (source, request));
        }
        Pending { desired, changes }
    }

    pub(super) fn commit<A: BorrowMut<Association>>(
        &mut self,
        mut pending: Pending,
        declarations: &Declarations,
        sessions: &mut BTreeMap<SessionKey, A>,
        corrections: impl IntoIterator<Item = (PublicationId, u32)>,
    ) -> Changes {
        let mut retired = false;
        for (id, mask) in corrections {
            if mask == 0 {
                self.local.remove(&id);
            } else {
                self.local.insert(id, mask);
            }
            let selection = self
                .outputs
                .get(&id)
                .into_iter()
                .flatten()
                .filter_map(|&port| self.children.get(&(id, port)))
                .fold(mask, |total, child| total | child.selection);
            if selection == 0 {
                pending.desired.remove(&id);
                retired = true;
            } else {
                pending.desired.insert(id, selection);
            }
        }
        if retired {
            self.stop_obsolete(
                &pending.desired,
                declarations,
                sessions,
                &mut pending.changes,
            );
        }
        for (id, selection) in pending.desired {
            if let Some((source, request)) = self.upstream.get_mut(&id)
                && request.selection != selection
            {
                request.selection = selection;
                pending.changes.ordered.push(request.change(id, *source));
            }
        }
        pending.changes
    }
}
