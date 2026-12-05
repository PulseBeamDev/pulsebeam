//! Typed catalog windows served over Fabric's bounded query lanes.

use super::super::{
    CurrentFuture, ParticipantId, WatchKey, owner,
    responders::{ReadScope, ReadStep, RoomRead},
    wire,
};
use pulsebeam_fabric::query::{
    CatalogBody, CatalogDemand, CatalogOrder, CatalogReads, CatalogWindow,
};

pub(in crate::control::controller) type Demand =
    CatalogDemand<CurrentFuture, ParticipantId, owner::Revision>;
pub(in crate::control::controller) type Order =
    CatalogOrder<CurrentFuture, ParticipantId, owner::Revision>;
pub(in crate::control::controller) type Reads = CatalogReads<Body>;
pub(in crate::control::controller) type Window = CatalogWindow<Body>;

pub(in crate::control::controller) struct Body(owner::NeighborWindow);

impl Body {
    fn next(&self, floor: Option<&str>, after: Option<&str>) -> ReadStep {
        if after < floor {
            return ReadStep::Refill;
        }
        match &self.0 {
            owner::NeighborWindow::Exhausted { .. } => ReadStep::Exhausted,
            owner::NeighborWindow::Row { candidate, .. }
                if after < Some(candidate.canonical.as_str()) =>
            {
                ReadStep::Row(candidate.clone())
            }
            _ => ReadStep::Refill,
        }
    }
}

impl CatalogBody for Body {
    type Watch = CurrentFuture;
    type Key = WatchKey;
    type Cursor = ParticipantId;
    type Revision = owner::Revision;
    type Reply = Result<owner::NeighborWindow, wire::FailureCode>;
    type Error = wire::FailureCode;

    fn key(watch: CurrentFuture) -> WatchKey {
        (watch.scope.viewer, watch.watch_id)
    }

    fn revision(&self) -> owner::Revision {
        match self.0 {
            owner::NeighborWindow::Row { revision, .. }
            | owner::NeighborWindow::ScanMore { revision, .. }
            | owner::NeighborWindow::Exhausted { revision } => revision,
        }
    }

    fn refill(
        &self,
        floor: Option<ParticipantId>,
        after: Option<ParticipantId>,
    ) -> Option<Option<ParticipantId>> {
        let start = floor.as_ref().map(ParticipantId::as_str);
        let cursor = after.as_ref().map(ParticipantId::as_str);
        match &self.0 {
            owner::NeighborWindow::ScanMore {
                scanned_through, ..
            } if cursor >= start && cursor < Some(scanned_through.as_str()) => {
                Some(ParticipantId::new(scanned_through).ok())
            }
            owner::NeighborWindow::Exhausted { .. } if cursor >= start => None,
            owner::NeighborWindow::Row { candidate, .. }
                if cursor >= start && cursor < Some(candidate.canonical.as_str()) =>
            {
                None
            }
            _ => Some(after),
        }
    }

    fn validate(
        watch: CurrentFuture,
        after: Option<ParticipantId>,
        revision: Option<owner::Revision>,
        reply: Self::Reply,
    ) -> Result<Self, wire::FailureCode> {
        let result = reply?;
        let lower_bound = after.as_ref().map(ParticipantId::as_str);
        let valid = match &result {
            owner::NeighborWindow::Row { candidate, .. } => candidate
                .entry
                .as_ref()
                .and_then(|row| row.participant.as_ref())
                .is_some_and(|row| {
                    row.room_id == watch.scope.room.room.as_str()
                        && candidate.canonical == row.participant_id
                        && Some(row.participant_id.as_str()) > lower_bound
                }),
            owner::NeighborWindow::ScanMore {
                scanned_through, ..
            } => {
                ParticipantId::new(scanned_through).is_ok()
                    && Some(scanned_through.as_str()) > lower_bound
            }
            owner::NeighborWindow::Exhausted { .. } => true,
        };
        let body = Self(result);
        if !valid || revision.is_some_and(|rev| rev != body.revision()) {
            return Err(wire::FailureCode::ResourceGone);
        }
        Ok(body)
    }
}

impl RoomRead for Window {
    fn scope(&self) -> ReadScope {
        self.watch().scope
    }

    fn revision(&self) -> owner::Revision {
        self.body().revision()
    }

    fn next(&self, after: Option<&str>) -> Result<ReadStep, wire::FailureCode> {
        Ok(self
            .body()
            .next(self.floor().as_ref().map(ParticipantId::as_str), after))
    }
}

#[cfg(test)]
mod tests;
