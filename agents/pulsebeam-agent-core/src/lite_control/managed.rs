use super::{Error, LiteControl};
use crate::{LiteResource, LiteTarget, TopicMode};
use pulsebeam_proto::{
    native_lite::Direction,
    state::{ControlResult, LiteRtpInstance, control_result::Outcome},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

/// Exact authorization to prepare one client RTP instance on this generation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Preparation {
    generation: u64,
    resource: u64,
    target: LiteResource,
    direction: Direction,
    profile_id: u32,
    receive_mode: Option<TopicMode>,
}

impl Preparation {
    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn resource(&self) -> u64 {
        self.resource
    }

    pub fn target(&self) -> &LiteResource {
        &self.target
    }

    pub fn direction(&self) -> Direction {
        self.direction
    }

    pub fn profile_id(&self) -> u32 {
        self.profile_id
    }

    pub fn receive_mode(&self) -> Option<TopicMode> {
        self.receive_mode
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BindingChange {
    Prepare(Preparation),
    /// Fence the exact local instance, including pending preparation, before
    /// offering further control payloads. The edge cutoff result is separate.
    Retire {
        generation: u64,
        resource: u64,
    },
}

#[derive(Debug)]
pub(super) struct Managed {
    target: LiteTarget,
    binding_id: Option<u64>,
    dirty: bool,
    fenced: bool,
    fence_pending: bool,
}

impl Managed {
    pub(super) fn observe(&mut self, result: &ControlResult) -> bool {
        match &result.outcome {
            Some(Outcome::Live(binding)) => {
                if self.fenced
                    || !self.target.accepts_publication(&binding.publication_id)
                    || self.binding_id.is_some_and(|id| id != binding.binding_id)
                {
                    return false;
                }
                self.binding_id = Some(binding.binding_id);
            }
            outcome
                if matches!(outcome, Some(Outcome::Gone(_)))
                    || self.binding_id.is_none()
                        && matches!(outcome, Some(Outcome::Failure(_))) =>
            {
                self.fence_pending |= !self.fenced;
                self.fenced = true;
            }
            _ => (),
        }
        true
    }
}

impl LiteControl {
    pub(crate) fn owned_target(
        &self,
        generation: u64,
        id: u64,
    ) -> Option<(&LiteResource, crate::TrackOwner)> {
        self.budget_for(generation)?;
        let resource = self.resources.get(&id).filter(|item| !item.retiring)?;
        let target = &resource.managed.as_ref()?.target;
        Some((&target.resource, target.owner()?))
    }

    /// One reconciler for all managed resources. The edge, not this call, grants
    /// readiness. Provision the returned changes on this generation and call
    /// `binding_prepared` only on an actual ready instance. Call again when
    /// intent, catalog, or current resource results change.
    pub(crate) fn reconcile_targets(
        &mut self,
        generation: u64,
        targets: Vec<LiteTarget>,
        now: Duration,
    ) -> Result<Vec<BindingChange>, Error> {
        self.budget_for(generation).ok_or(Error::Generation)?;
        let mut wanted = BTreeMap::new();
        for target in targets {
            if wanted.insert(target.resource.clone(), target).is_some() {
                return Err(Error::DuplicateTarget);
            }
        }
        let mut retire = Vec::new();
        let mut submit = Vec::new();
        let mut fence = Vec::new();
        for (&id, resource) in &mut self.resources {
            let Some(managed) = resource.managed.as_mut().filter(|_| !resource.retiring) else {
                continue;
            };
            let next = wanted.get(&managed.target.resource);
            if !next.is_some_and(|target| {
                *target == managed.target || !managed.fenced && managed.target.keeps_binding(target)
            }) {
                retire.push((id, next_revision(resource.revision)?));
                continue;
            }
            if managed.fence_pending {
                fence.push(id);
            }
            if let Some(target) = wanted.remove(&managed.target.resource)
                && managed.target != target
            {
                managed.target = target;
                managed.dirty = true;
            }
            if let Some(binding) = managed
                .binding_id
                .filter(|_| managed.dirty && !managed.fenced)
            {
                submit.push(managed.target.intent(
                    id,
                    next_revision(resource.revision)?,
                    Some(binding),
                ));
            }
        }
        for intent in submit {
            let id = intent.resource;
            self.submit(generation, intent, None, now)?;
            if let Some(managed) = self.resources.get_mut(&id).and_then(|r| r.managed.as_mut()) {
                managed.dirty = false;
            }
        }
        let mut changes = Vec::new();
        for resource in fence {
            if let Some(managed) = self
                .resources
                .get_mut(&resource)
                .and_then(|r| r.managed.as_mut())
            {
                managed.fence_pending = false;
                changes.push(BindingChange::Retire {
                    generation,
                    resource,
                });
            }
        }
        for (resource, revision) in retire {
            self.retire_resource(resource, revision, now)?;
            changes.push(BindingChange::Retire {
                generation,
                resource,
            });
        }
        // Local retirement does not release the edge's publication label.
        // Keep unrelated targets moving while the exact cutoff is outstanding.
        let retiring_labels: BTreeSet<_> = self
            .resources
            .values()
            .filter(|resource| resource.retiring)
            .filter_map(|resource| resource.managed.as_ref()?.target.publication_label())
            .collect();
        wanted.retain(|_, target| {
            target
                .publication_label()
                .is_none_or(|label| !retiring_labels.contains(&label))
        });
        for (key, target) in wanted {
            if self.resources.len() >= super::MAX_RESOURCES {
                break;
            }
            let id = self.open_resource()?;
            let preparation = Preparation {
                generation,
                resource: id,
                target: key,
                direction: target.direction(),
                profile_id: target.profile_id(),
                receive_mode: target.receive_mode,
            };
            self.resources
                .get_mut(&id)
                .ok_or(Error::UnknownResource)?
                .managed = Some(Managed {
                target,
                binding_id: None,
                dirty: false,
                fenced: false,
                fence_pending: false,
            });
            changes.push(BindingChange::Prepare(preparation));
        }
        Ok(changes)
    }

    /// A completion is accepted only for a still-pending exact preparation.
    /// A rejected completion must never expose its local RTP instance.
    pub fn binding_prepared(
        &mut self,
        preparation: &Preparation,
        instance: LiteRtpInstance,
        now: Duration,
    ) -> Result<(), Error> {
        self.budget_for(preparation.generation)
            .ok_or(Error::Generation)?;
        let resource = self
            .resources
            .get_mut(&preparation.resource)
            .ok_or(Error::UnknownResource)?;
        if resource.retiring || resource.sent.is_some() {
            return Err(Error::Revision);
        }
        let managed = resource.managed.as_ref().ok_or(Error::UnknownResource)?;
        if managed.fenced {
            return Err(Error::Revision);
        }
        let intent = managed.target.intent(preparation.resource, 1, None);
        self.submit(preparation.generation, intent, Some(instance), now)?;
        if let Some(managed) = self
            .resources
            .get_mut(&preparation.resource)
            .and_then(|r| r.managed.as_mut())
        {
            managed.dirty = false;
        }
        Ok(())
    }
}

fn next_revision(revision: u64) -> Result<u64, Error> {
    revision.checked_add(1).ok_or(Error::Revision)
}
