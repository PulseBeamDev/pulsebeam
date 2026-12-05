use super::{ConnectionId, ProjectRoomKey, owner, wire};
use pulsebeam_fabric::query::{
    CatalogAnswer, CatalogCoverage, CatalogCut, CatalogSnapshot, CoverageError,
};
use pulsebeam_runtime::time::Instant;
use std::num::NonZeroU64;

pub(in crate::control::controller) use pulsebeam_fabric::query::{
    CatalogDeclaration as DeclarationId, CatalogPeer as Peer,
};

pub(super) type Cut = CatalogCut<owner::Revision>;
pub(super) type ReadyRevision = pulsebeam_fabric::query::CatalogRevision<owner::Revision>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::control::controller) struct ReadScope {
    pub(in crate::control::controller) room: ProjectRoomKey,
    pub(in crate::control::controller) viewer: ConnectionId,
    pub(in crate::control::controller) authorization: u64,
}

pub(in crate::control::controller) enum ReadStep {
    Row(owner::Candidate),
    Exhausted,
    Refill,
}

pub(in crate::control::controller) trait RoomRead {
    fn scope(&self) -> ReadScope;
    fn revision(&self) -> owner::Revision;
    fn next(&self, after: Option<&str>) -> Result<ReadStep, wire::FailureCode>;
}

#[derive(Clone, Copy)]
pub(in crate::control::controller) struct Reply<'a> {
    pub(in crate::control::controller) peer: Peer,
    pub(in crate::control::controller) declaration: DeclarationId,
    pub(in crate::control::controller) fresh_until: Instant,
    pub(in crate::control::controller) view: &'a dyn RoomRead,
}

/// The current state of an authenticated responder's scoped declaration sync.
#[derive(Clone, Copy)]
pub(in crate::control::controller) enum Observation<'a> {
    Ready(Reply<'a>),
    Empty {
        peer: Peer,
        scope: ReadScope,
        stream: NonZeroU64,
        interest: NonZeroU64,
        changed_at: NonZeroU64,
        fresh_until: Instant,
    },
    #[cfg(test)]
    Gap {
        peer: Peer,
        scope: ReadScope,
    },
}

impl Observation<'_> {
    fn peer_and_scope(&self) -> (Peer, ReadScope) {
        match self {
            Self::Ready(reply) => (reply.peer, reply.view.scope()),
            Self::Empty { peer, scope, .. } => (*peer, *scope),
            #[cfg(test)]
            Self::Gap { peer, scope } => (*peer, *scope),
        }
    }
}

pub(super) struct Responders<'a> {
    views: Vec<&'a dyn RoomRead>,
    cut: Cut,
    fresh_until: Option<Instant>,
}

impl<'a> Responders<'a> {
    pub(super) fn at_cut(
        local: &'a dyn RoomRead,
        expected: impl IntoIterator<Item = Peer>,
        observations: impl IntoIterator<Item = Observation<'a>>,
        now: Instant,
    ) -> Result<Self, wire::FailureCode> {
        fn coverage_failure(error: CoverageError) -> wire::FailureCode {
            match error {
                CoverageError::Conflict => wire::FailureCode::ResourceGone,
                CoverageError::Capacity => wire::FailureCode::CapacityExceeded,
            }
        }

        let mut coverage =
            CatalogCoverage::new(local.scope(), expected).map_err(coverage_failure)?;
        for observation in observations {
            let (peer, scope) = observation.peer_and_scope();
            let (declaration, deadline, answer) = match observation {
                #[cfg(test)]
                Observation::Gap { .. } => {
                    if coverage.expects(peer, scope) {
                        return Err(wire::FailureCode::ResourceGone);
                    }
                    continue;
                }
                Observation::Ready(reply) => (
                    reply.declaration,
                    reply.fresh_until,
                    CatalogAnswer::Head {
                        revision: reply.view.revision(),
                        view: reply.view,
                    },
                ),
                Observation::Empty {
                    stream,
                    interest,
                    changed_at,
                    fresh_until,
                    ..
                } => (
                    DeclarationId {
                        stream,
                        interest,
                        changed_at,
                    },
                    fresh_until,
                    CatalogAnswer::DeclaredEmpty,
                ),
            };
            coverage
                .observe(peer, scope, now, deadline, declaration, answer)
                .map_err(coverage_failure)?;
        }
        let CatalogSnapshot {
            cut,
            mut views,
            fresh_until,
        } = coverage.finish(local.revision());
        views.insert(0, local);
        Ok(Self {
            views,
            fresh_until,
            cut,
        })
    }

    pub(super) fn cut(&self) -> &Cut {
        &self.cut
    }

    pub(super) fn fresh_until(&self) -> Option<Instant> {
        self.fresh_until
    }

    pub(super) fn scan_cost(&self) -> usize {
        self.views.len()
    }

    pub(super) fn next(&self, after: Option<&str>) -> Result<ReadStep, wire::FailureCode> {
        let mut first: Option<owner::Candidate> = None;
        let mut conflict = false;
        let mut refill = false;
        for view in &self.views {
            let candidate = match view.next(after)? {
                ReadStep::Row(candidate) => candidate,
                ReadStep::Exhausted => continue,
                ReadStep::Refill => {
                    refill = true;
                    continue;
                }
            };
            if after.is_some_and(|after| candidate.canonical.as_str() <= after) {
                return Err(wire::FailureCode::ResourceGone);
            }
            match first.as_mut() {
                None => first = Some(candidate),
                Some(previous) => match candidate.canonical.cmp(&previous.canonical) {
                    std::cmp::Ordering::Less => {
                        *previous = candidate;
                        conflict = false;
                    }
                    std::cmp::Ordering::Equal => {
                        if previous.entry.is_some() && candidate.entry.is_some() {
                            conflict = true;
                        } else if previous.entry.is_none() {
                            *previous = candidate;
                        }
                    }
                    std::cmp::Ordering::Greater => {}
                },
            }
        }
        if refill {
            return Ok(ReadStep::Refill);
        }
        if conflict {
            return Err(wire::FailureCode::ResourceGone);
        }
        Ok(first.map_or(ReadStep::Exhausted, ReadStep::Row))
    }
}

#[cfg(test)]
mod tests;
