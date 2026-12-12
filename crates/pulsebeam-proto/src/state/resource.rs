//! Revision and observation state for one authenticated physical control binding.

use alloc::collections::BTreeMap;
use core::num::{NonZeroU64, NonZeroUsize};
use prost::Message;

use super::{
    ControlLive, ControlResult, Failure, FailureCode, ResourceObservation, ResourceRequest,
    control_intent::Action,
    control_result::{Outcome, Retired},
    datagram,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Refusal {
    Generation,
    Structure,
    Stale,
    Changed,
    Capacity,
    Settling,
}

/// An asynchronous effect may complete only the exact operation that issued it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Operation {
    generation: NonZeroU64,
    resource: u64,
    revision: u64,
    cutoff: bool,
}

impl Operation {
    pub fn resource(self) -> u64 {
        self.resource
    }

    pub fn revision(self) -> u64 {
        self.revision
    }
}

#[derive(Debug, PartialEq)]
pub enum Evaluation<T> {
    /// No execution change. Read the current result through `Reducer::observation`.
    Replay,
    Apply(Operation, T),
    Cutoff(Operation),
}

struct Entry {
    request: ResourceRequest,
    version: u64,
    stage: Stage,
}

enum Stage {
    Applying,
    Evaluated(Outcome),
    Refused(Outcome),
    Cutting(Outcome),
    Terminal(Outcome),
}

/// Entries, including terminal lifetimes, live until the physical binding
/// closes. The fixed cap and wire budget bound retained request memory.
pub struct Reducer {
    generation: NonZeroU64,
    capacity: NonZeroUsize,
    entries: BTreeMap<u64, Entry>,
}

impl Reducer {
    pub fn new(generation: NonZeroU64, capacity: NonZeroUsize) -> Self {
        Self {
            generation,
            capacity,
            entries: BTreeMap::new(),
        }
    }

    /// `validate` performs read-only grant, directional profile and attachment
    /// validation. Its output is the only value submitted to the effect owner.
    pub fn evaluate<T>(
        &mut self,
        request: ResourceRequest,
        validate: impl FnOnce(&ResourceRequest) -> Result<T, FailureCode>,
    ) -> Result<Evaluation<T>, Refusal> {
        if request.generation != self.generation.get() {
            return Err(Refusal::Generation);
        }
        if request.encoded_len() > datagram::MAX_CONTROL_BYTES
            || !datagram::valid_resource_request(&request)
        {
            return Err(Refusal::Structure);
        }
        let intent = request.intent.as_ref().ok_or(Refusal::Structure)?;
        let resource = intent.resource;
        let retiring = matches!(intent.action, Some(Action::Retire(_)));
        let previous = self.entries.get(&resource);
        let version = if let Some(entry) = previous {
            let revision = entry.revision();
            if intent.revision < revision {
                return Err(Refusal::Stale);
            }
            if intent.revision == revision {
                if entry.request != request {
                    return Err(Refusal::Changed);
                }
                return Ok(Evaluation::Replay);
            }
            if matches!(entry.stage, Stage::Cutting(_)) {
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
        let (stage, effect) = if retiring {
            let outcome = Outcome::Retired(Retired {});
            if previous.is_some_and(|entry| !matches!(entry.stage, Stage::Terminal(_))) {
                (Stage::Cutting(outcome), Evaluation::Cutoff(operation))
            } else {
                (Stage::Terminal(outcome), Evaluation::Replay)
            }
        } else if let Some(Stage::Terminal(outcome)) = previous.map(|entry| &entry.stage) {
            let gone = match outcome {
                Outcome::Gone(failure) => failure.clone(),
                _ => failure(FailureCode::ResourceGone),
            };
            (Stage::Terminal(Outcome::Gone(gone)), Evaluation::Replay)
        } else {
            match validate(&request) {
                Ok(prepared) => (Stage::Applying, Evaluation::Apply(operation, prepared)),
                Err(code) => (
                    Stage::Refused(Outcome::Failure(failure(code))),
                    Evaluation::Replay,
                ),
            }
        };
        self.entries.insert(
            resource,
            Entry {
                request,
                version,
                stage,
            },
        );
        Ok(effect)
    }

    pub fn revision(&self, resource: u64) -> Option<u64> {
        self.entries.get(&resource).map(Entry::revision)
    }

    pub fn cutoff(&self, resource: u64) -> Option<Operation> {
        let entry = self.entries.get(&resource)?;
        matches!(entry.stage, Stage::Cutting(_)).then_some(Operation {
            generation: self.generation,
            resource,
            revision: entry.revision(),
            cutoff: true,
        })
    }

    /// Record readiness only when the exact carrier, grant and match are ready.
    /// An incomplete check leaves the operation pending.
    pub fn ready(&mut self, operation: Operation, live: ControlLive, readiness: Readiness) -> bool {
        if !readiness.carrier
            || !readiness.grant
            || !readiness.matched
            || live.binding_id == 0
            || !(1..=128).contains(&live.publication_id.len())
        {
            return false;
        }
        self.complete(operation, Outcome::Live(live))
    }

    pub fn refuse(&mut self, operation: Operation, code: FailureCode) -> bool {
        self.complete(operation, Outcome::Failure(failure(code)))
    }

    fn complete(&mut self, operation: Operation, outcome: Outcome) -> bool {
        let Some(entry) = self.exact(operation) else {
            return false;
        };
        if !matches!(entry.stage, Stage::Applying) {
            return false;
        }
        entry.stage = match outcome {
            Outcome::Failure(_) => Stage::Refused(outcome),
            _ => Stage::Evaluated(outcome),
        };
        true
    }

    /// Project an authoritative owner fact after the carrier, grant and match
    /// have been checked. The owner must serialize these facts with cutoff.
    pub fn observe(&mut self, operation: Operation, outcome: Outcome) -> Result<(), Refusal> {
        let Some(entry) = self.exact(operation) else {
            return Ok(());
        };
        if !matches!(
            outcome,
            Outcome::Live(_) | Outcome::Failure(_) | Outcome::Selector(_)
        ) {
            return Err(Refusal::Structure);
        }
        match &entry.stage {
            Stage::Applying => (),
            Stage::Evaluated(previous) if *previous != outcome => {
                entry.version = entry.next_version()?;
            }
            _ => return Ok(()),
        }
        entry.stage = Stage::Evaluated(outcome);
        Ok(())
    }

    /// Fence pending completion before requesting a spontaneous writer cutoff.
    /// No Gone observation is exposed until the exact writer settles.
    pub fn revoke(
        &mut self,
        resource: u64,
        code: FailureCode,
    ) -> Result<Option<Operation>, Refusal> {
        let Some(entry) = self.entries.get_mut(&resource) else {
            return Ok(None);
        };
        if matches!(entry.stage, Stage::Cutting(_) | Stage::Terminal(_)) {
            return Ok(None);
        }
        let version = entry.next_version()?;
        entry.version = version;
        entry.stage = Stage::Cutting(Outcome::Gone(failure(code)));
        Ok(Some(Operation {
            generation: self.generation,
            resource,
            revision: entry.revision(),
            cutoff: true,
        }))
    }

    pub fn settled(&mut self, operation: Operation) -> bool {
        let Some(entry) = self.exact(operation) else {
            return false;
        };
        let Stage::Cutting(outcome) = &entry.stage else {
            return false;
        };
        entry.stage = Stage::Terminal(outcome.clone());
        true
    }

    pub fn observation(&self, resource: u64) -> Option<ResourceObservation> {
        let entry = self.entries.get(&resource)?;
        let outcome = match &entry.stage {
            Stage::Evaluated(outcome) | Stage::Refused(outcome) | Stage::Terminal(outcome) => {
                outcome.clone()
            }
            _ => return None,
        };
        Some(ResourceObservation {
            generation: self.generation.get(),
            result: Some(ControlResult {
                resource,
                revision: entry.revision(),
                version: entry.version,
                outcome: Some(outcome),
            }),
        })
    }

    fn exact(&mut self, operation: Operation) -> Option<&mut Entry> {
        if operation.generation != self.generation {
            return None;
        }
        let entry = self.entries.get_mut(&operation.resource)?;
        // A spontaneous cutoff and its preceding apply share a revision.
        // Observation versions can advance many times within that revision.
        (entry.revision() == operation.revision
            && matches!(entry.stage, Stage::Cutting(_)) == operation.cutoff)
            .then_some(entry)
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Readiness {
    pub carrier: bool,
    pub grant: bool,
    pub matched: bool,
}

impl Entry {
    fn revision(&self) -> u64 {
        self.request
            .intent
            .as_ref()
            .map_or(0, |intent| intent.revision)
    }

    fn next_version(&self) -> Result<u64, Refusal> {
        self.version.checked_add(1).ok_or(Refusal::Capacity)
    }
}

fn failure(code: FailureCode) -> Failure {
    let code = if code == FailureCode::Unspecified {
        FailureCode::InvalidConfiguration
    } else {
        code
    };
    Failure {
        code: code.into(),
        ..Failure::default()
    }
}

#[cfg(test)]
mod tests;
