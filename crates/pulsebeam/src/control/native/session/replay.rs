//! Revision and observation state for one authenticated physical control binding.

use super::failure;
use core::num::{NonZeroU64, NonZeroUsize};
use std::collections::BTreeMap;

use pulsebeam_proto::state::{
    ControlResult, FailureCode, ResourceRequest,
    control_intent::Action,
    control_result::{Outcome, Retired},
    datagram,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Refusal {
    Generation,
    Structure,
    Stale,
    Changed,
    Capacity,
    Settling,
}

/// An asynchronous effect may complete only the exact operation that issued it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Operation {
    generation: NonZeroU64,
    resource: u64,
    revision: u64,
    cutoff: bool,
}

impl Operation {
    pub(super) fn resource(self) -> u64 {
        self.resource
    }

    pub(super) fn revision(self) -> u64 {
        self.revision
    }
}

#[derive(Debug, PartialEq)]
pub(super) enum Evaluation<T> {
    /// No execution change. Read the current result through `Reducer::result`.
    Replay,
    Apply(Operation, T),
    Cutoff(Operation),
}

struct Entry {
    request: ResourceRequest,
    result: ControlResult,
    stage: Stage,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Stage {
    Active,
    Cutting,
    Terminal,
}

/// Entries, including terminal lifetimes, live until the physical binding
/// closes. The fixed cap and wire budget bound retained request memory.
pub(super) struct Reducer {
    generation: NonZeroU64,
    capacity: NonZeroUsize,
    entries: BTreeMap<u64, Entry>,
}

impl Reducer {
    pub(super) fn new(generation: NonZeroU64, capacity: NonZeroUsize) -> Self {
        Self {
            generation,
            capacity,
            entries: BTreeMap::new(),
        }
    }

    /// `validate` performs read-only grant, directional profile and attachment
    /// validation. Its output is the only value submitted to the effect owner.
    pub(super) fn evaluate<T>(
        &mut self,
        request: ResourceRequest,
        validate: impl FnOnce(&ResourceRequest) -> Result<T, FailureCode>,
    ) -> Result<Evaluation<T>, Refusal> {
        if request.generation != self.generation.get() {
            return Err(Refusal::Generation);
        }
        if !datagram::valid_resource_request(&request) {
            return Err(Refusal::Structure);
        }
        let intent = request.intent.as_ref().ok_or(Refusal::Structure)?;
        let resource = intent.resource;
        let retiring = matches!(intent.action, Some(Action::Retire(_)));
        let previous = self.entries.get(&resource);
        let version = if let Some(entry) = previous {
            let revision = entry.result.revision;
            if intent.revision < revision {
                return Err(Refusal::Stale);
            }
            if intent.revision == revision {
                if entry.request != request {
                    return Err(Refusal::Changed);
                }
                return Ok(Evaluation::Replay);
            }
            if entry.stage == Stage::Cutting {
                return Err(Refusal::Settling);
            }
            entry.next_version()?
        } else {
            if self.entries.len() >= self.capacity.get() {
                return Err(Refusal::Capacity);
            }
            1
        };
        let operation = Operation {
            generation: self.generation,
            resource,
            revision: intent.revision,
            cutoff: retiring,
        };
        let (stage, outcome, effect) = if retiring {
            let outcome = Some(Outcome::Retired(Retired {}));
            if previous.is_some_and(|entry| entry.stage != Stage::Terminal) {
                (Stage::Cutting, outcome, Evaluation::Cutoff(operation))
            } else {
                (Stage::Terminal, outcome, Evaluation::Replay)
            }
        } else if let Some(terminal) = previous.filter(|entry| entry.stage == Stage::Terminal) {
            let gone = match &terminal.result.outcome {
                Some(Outcome::Gone(failure)) => failure.clone(),
                _ => failure(FailureCode::ResourceGone),
            };
            (
                Stage::Terminal,
                Some(Outcome::Gone(gone)),
                Evaluation::Replay,
            )
        } else {
            match validate(&request) {
                Ok(prepared) => (Stage::Active, None, Evaluation::Apply(operation, prepared)),
                Err(code) => (
                    Stage::Active,
                    Some(Outcome::Failure(failure(code))),
                    Evaluation::Replay,
                ),
            }
        };
        let result = ControlResult {
            resource,
            revision: intent.revision,
            version,
            outcome,
        };
        self.entries.insert(
            resource,
            Entry {
                request,
                result,
                stage,
            },
        );
        Ok(effect)
    }

    pub(super) fn revision(&self, resource: u64) -> Option<u64> {
        self.entries
            .get(&resource)
            .map(|entry| entry.result.revision)
    }

    pub(super) fn cutoff(&self, resource: u64) -> Option<Operation> {
        let entry = self.entries.get(&resource)?;
        (entry.stage == Stage::Cutting).then_some(Operation {
            generation: self.generation,
            resource,
            revision: entry.result.revision,
            cutoff: true,
        })
    }

    /// Project an authoritative owner fact after the carrier, grant and match
    /// have been checked. The owner must serialize these facts with cutoff.
    pub(super) fn observe(
        &mut self,
        operation: Operation,
        outcome: Outcome,
    ) -> Result<(), Refusal> {
        let Some(entry) = self.exact(operation) else {
            return Ok(());
        };
        if !matches!(
            outcome,
            Outcome::Live(_) | Outcome::Waiting(_) | Outcome::Failure(_) | Outcome::Selector(_)
        ) {
            return Err(Refusal::Structure);
        }
        if entry.stage != Stage::Active || entry.result.outcome.as_ref() == Some(&outcome) {
            return Ok(());
        }
        if entry.result.outcome.is_some() {
            entry.result.version = entry.next_version()?;
        }
        entry.result.outcome = Some(outcome);
        Ok(())
    }

    /// Fence pending completion before requesting a spontaneous writer cutoff.
    /// No Gone observation is exposed until the exact writer settles.
    pub(super) fn revoke(
        &mut self,
        resource: u64,
        code: FailureCode,
    ) -> Result<Option<Operation>, Refusal> {
        let Some(entry) = self.entries.get_mut(&resource) else {
            return Ok(None);
        };
        if entry.stage != Stage::Active {
            return Ok(None);
        }
        entry.result.version = entry.next_version()?;
        entry.result.outcome = Some(Outcome::Gone(failure(code)));
        entry.stage = Stage::Cutting;
        Ok(Some(Operation {
            generation: self.generation,
            resource,
            revision: entry.result.revision,
            cutoff: true,
        }))
    }

    pub(super) fn settled(&mut self, operation: Operation) -> bool {
        let Some(entry) = self.exact(operation) else {
            return false;
        };
        if entry.stage != Stage::Cutting {
            return false;
        }
        entry.stage = Stage::Terminal;
        true
    }

    pub(in crate::control::native) fn generation(&self) -> NonZeroU64 {
        self.generation
    }

    pub(super) fn result(&self, resource: u64) -> Option<&ControlResult> {
        let entry = self.entries.get(&resource)?;
        (entry.stage != Stage::Cutting && entry.result.outcome.is_some()).then_some(&entry.result)
    }

    fn exact(&mut self, operation: Operation) -> Option<&mut Entry> {
        if operation.generation != self.generation {
            return None;
        }
        let entry = self.entries.get_mut(&operation.resource)?;
        // A spontaneous cutoff and its preceding apply share a revision.
        // Observation versions can advance many times within that revision.
        (entry.result.revision == operation.revision
            && (entry.stage == Stage::Cutting) == operation.cutoff)
            .then_some(entry)
    }
}

impl Entry {
    fn next_version(&self) -> Result<u64, Refusal> {
        self.result.version.checked_add(1).ok_or(Refusal::Capacity)
    }
}

#[cfg(test)]
mod tests;
