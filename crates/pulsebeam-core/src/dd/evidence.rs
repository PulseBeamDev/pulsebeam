//! Source-sequence evidence for dynamic Dependency Descriptors.

use std::collections::VecDeque;

use super::{DdReadError, DependencyDescriptor, DependencyDescriptorReader, MAX_DECODE_TARGETS};

mod ancestry;
mod frames;
mod projection;
mod selection;
pub use ancestry::dependencies_satisfied;
pub use frames::{FRAME_HISTORY, FrameProof, FrameStatus, Frames};
pub use projection::{ProjectionContext, ProjectionEvidence, TargetSet};
pub use selection::{Decision, DecodeTarget, Enqueue, FilteredBranch};

const SEQUENCE_HISTORY: u64 = 4096;
pub const CONTEXT_HISTORY: usize = 16;

/// With no proven context, a reference to an unattached structure is unresolved,
/// not malformed. A self-contained descriptor must still pass the full parser.
pub fn parse_independent(raw: &[u8]) -> Result<Option<DependencyDescriptor>, DdReadError> {
    parse(&DependencyDescriptorReader::new(), raw)
}

fn parse(
    reader: &DependencyDescriptorReader,
    raw: &[u8],
) -> Result<Option<DependencyDescriptor>, DdReadError> {
    match reader.parse(raw) {
        Ok(descriptor) => Ok(Some(descriptor)),
        Err(DdReadError::NoStructure) => Ok(None),
        Err(error) => Err(error),
    }
}

#[derive(Clone, Debug)]
pub struct Qualified {
    pub descriptor: DependencyDescriptor,
    /// None means a gap could have hidden an activity change. Some(0) is explicit suspension.
    pub active_targets: Option<u32>,
    /// Exact source position that installed the applicable template structure.
    pub structure_sequence: u64,
    /// First attachment in this contiguous run of identical template structures.
    pub structure_origin: u64,
    pub target_chains: arrayvec::ArrayVec<u8, MAX_DECODE_TARGETS>,
}

#[derive(Clone, Copy)]
struct StructureVersion {
    activity_known: bool,
    attachment: u64,
    origin: u64,
}

struct Interval {
    first: u64,
    last: u64,
    structure: StructureVersion,
    reader: DependencyDescriptorReader,
}

/// A conservative forward context for one installed source incarnation. An
/// out-of-order observation never changes the forward template or active mask.
#[derive(Default)]
pub struct SourceContext {
    frontier: Option<u64>,
    reader: DependencyDescriptorReader,
    context_start: Option<u64>,
    structure: Option<StructureVersion>,
    history: VecDeque<Interval>,
}

impl SourceContext {
    /// Advance over a range proven not to change descriptor context, such as
    /// source padding or authenticated hop omissions. Uncovered loss cannot bridge it.
    pub fn bridge_context_neutral_before(
        &mut self,
        sequence: u64,
        covers: impl FnOnce(std::ops::Range<u64>) -> bool,
    ) {
        if let Some(next) = self.frontier.and_then(|frontier| frontier.checked_add(1))
            && next < sequence
            && covers(next..sequence)
        {
            self.frontier = sequence.checked_sub(1);
        }
    }

    /// Requalify an immutable packet for an output reservation without
    /// advancing or restoring the forward context.
    pub fn qualify(
        &self,
        sequence: u64,
        raw: Option<&[u8]>,
    ) -> Result<Option<Qualified>, DdReadError> {
        let newer = self.frontier.is_none_or(|frontier| sequence > frontier);
        let contiguous =
            self.frontier.and_then(|frontier| frontier.checked_add(1)) == Some(sequence);
        if self
            .frontier
            .is_some_and(|high| high.saturating_sub(sequence) >= SEQUENCE_HISTORY)
        {
            return Ok(None);
        }
        let context = if contiguous
            || (!newer && self.context_start.is_some_and(|start| sequence >= start))
        {
            self.structure.map(|structure| (&self.reader, structure))
        } else {
            self.history
                .iter()
                .rev()
                .find(|interval| (interval.first..=interval.last).contains(&sequence))
                .map(|interval| (&interval.reader, interval.structure))
        };
        let parsed = match (context, raw) {
            (Some((reader, _)), Some(raw)) => parse(reader, raw)?,
            (None, Some(raw)) => parse_independent(raw)?,
            (_, None) => None,
        };
        Ok(parsed.and_then(|descriptor| {
            let attached = descriptor.attached_structure.as_deref();
            let structure =
                attached.or_else(|| context.and_then(|(reader, _)| reader.structure()))?;
            let version = if let Some(attached) = attached {
                let origin = context
                    .filter(|(reader, version)| {
                        (contiguous || version.attachment == sequence)
                            && reader.structure() == Some(attached)
                    })
                    .map_or(sequence, |(_, version)| version.origin);
                StructureVersion {
                    activity_known: true,
                    attachment: sequence,
                    origin,
                }
            } else {
                context?.1
            };
            let active_targets = descriptor.active_decode_targets.or_else(|| {
                if attached.is_some() {
                    Some(structure.all_decode_targets_bitmask())
                } else {
                    let (reader, version) = context?;
                    version
                        .activity_known
                        .then(|| reader.active_decode_targets())
                }
            });
            let target_chains = structure.decode_target_protected_by.clone();
            Some(Qualified {
                descriptor,
                active_targets,
                structure_sequence: version.attachment,
                structure_origin: version.origin,
                target_chains,
            })
        }))
    }

    /// Resolve the exact template structure used to qualify this packet.
    pub fn structure_for<'a>(
        &'a self,
        packet: &'a Qualified,
    ) -> Option<&'a super::TemplateDependencyStructure> {
        let attachment = packet.structure_sequence;
        packet.descriptor.attached_structure.as_deref().or_else(|| {
            if self
                .structure
                .is_some_and(|version| version.attachment == attachment)
            {
                return self.reader.structure();
            }
            self.history
                .iter()
                .rev()
                .find(|interval| interval.structure.attachment == attachment)
                .and_then(|interval| interval.reader.structure())
        })
    }

    /// Observe a source position after its identity and metadata are frozen.
    /// Missing DD breaks continuity; late observations never change context.
    pub fn observe(
        &mut self,
        sequence: u64,
        raw: Option<&[u8]>,
    ) -> Result<Option<Qualified>, DdReadError> {
        self.observe_input(sequence, raw, None)
    }

    /// A normalized publication cannot reuse a template ID for another row.
    /// An identical reannouncement names the same structure even after pruning.
    /// The missing interval itself still has no qualified context.
    pub fn observe_normalized(
        &mut self,
        sequence: u64,
        raw: Option<&[u8]>,
        targets: u8,
        assignments: &mut super::publication::Structures,
    ) -> Result<Option<Qualified>, DdReadError> {
        self.observe_input(sequence, raw, Some((targets, assignments)))
    }

    fn observe_input(
        &mut self,
        sequence: u64,
        raw: Option<&[u8]>,
        publication: Option<(u8, &mut super::publication::Structures)>,
    ) -> Result<Option<Qualified>, DdReadError> {
        let mut qualified = self.qualify(sequence, raw)?;
        let mut retained = None;
        let normalized = publication.is_some();
        if let Some((targets, assignments)) = publication {
            // A missing N may hide activity, but normalized template IDs
            // cannot be reassigned. Never apply this rule to client input.
            if qualified.is_none()
                && let Some(raw) = raw
                && self
                    .frontier
                    .is_none_or(|high| high.saturating_sub(sequence) < SEQUENCE_HISTORY)
                && let Some((origin, structure)) =
                    assignments.row(super::read_mandatory(raw)?.template_id, sequence)
            {
                let reader = DependencyDescriptorReader::retained(structure);
                let descriptor = reader.parse(raw)?;
                // Update carriers may use template DTIs. Only ordinary
                // selective packets must repeat the resolved indications.
                if descriptor.active_decode_targets.is_some() || descriptor.fields.custom_dtis() {
                    // A client may have joined on a later identical announcement.
                    // Keep its verified attachment, but not its inherited mask.
                    let prior = self.structure.filter(|version| {
                        version.attachment < sequence && self.reader.structure() == Some(structure)
                    });
                    qualified = Some(Qualified {
                        active_targets: descriptor.active_decode_targets,
                        descriptor,
                        structure_sequence: prior.map_or(origin, |v| v.attachment),
                        structure_origin: prior.map_or(origin, |v| v.origin),
                        target_chains: structure.decode_target_protected_by.clone(),
                    });
                    retained = Some(reader);
                }
            }
            match &qualified {
                Some(q) => {
                    if q.descriptor.frame_dependencies.dtis.len() != usize::from(targets) {
                        return Err(DdReadError::ConflictingStructure);
                    }
                    if let Some(s) = q.descriptor.attached_structure.as_deref() {
                        assignments
                            .remember(targets, s, sequence)
                            .map_err(|_| DdReadError::ConflictingStructure)?;
                    }
                }
                None if raw.is_some() => return Err(DdReadError::NoStructure),
                None if targets != 0 => return Err(DdReadError::ConflictingStructure),
                None => (),
            }
        }
        let contiguous =
            self.frontier.and_then(|frontier| frontier.checked_add(1)) == Some(sequence);
        if self.frontier.is_none_or(|frontier| sequence > frontier) {
            if normalized
                && !contiguous
                && let (Some(previous), Some(current)) = (self.structure, &mut qualified)
                && let Some(attached) = current.descriptor.attached_structure.as_deref()
                && self.reader.structure() == Some(attached)
            {
                current.structure_origin = previous.origin;
            }
            let reset = !contiguous || qualified.is_none();
            let replaced = qualified
                .as_ref()
                .is_some_and(|q| q.descriptor.attached_structure.is_some());
            let mask_changed = qualified.as_ref().is_some_and(|q| {
                let known = self.structure.is_some_and(|version| version.activity_known);
                q.active_targets != known.then(|| self.reader.active_decode_targets())
            });
            if reset || replaced || mask_changed {
                if let (Some(first), Some(last), Some(structure)) =
                    (self.context_start.take(), self.frontier, self.structure)
                {
                    let reader = if reset || replaced {
                        std::mem::take(&mut self.reader)
                    } else {
                        self.reader.clone()
                    };
                    if self.history.len() == CONTEXT_HISTORY {
                        self.history.pop_front();
                    }
                    self.history.push_back(Interval {
                        first,
                        last,
                        structure,
                        reader,
                    });
                }
                if reset {
                    self.reader.reset();
                    self.structure = None;
                }
            }
            self.frontier = Some(sequence);
            while self
                .history
                .front()
                .is_some_and(|interval| sequence.saturating_sub(interval.last) >= SEQUENCE_HISTORY)
            {
                self.history.pop_front();
            }
            if let Some(qualified) = &qualified {
                self.context_start.get_or_insert(sequence);
                self.structure = Some(StructureVersion {
                    activity_known: qualified.active_targets.is_some(),
                    attachment: qualified.structure_sequence,
                    origin: qualified.structure_origin,
                });
                if reset || replaced || mask_changed {
                    if let Some(reader) = retained {
                        self.reader = reader;
                    }
                    self.reader.commit(&qualified.descriptor);
                }
            }
        }
        Ok(qualified)
    }
}

#[cfg(test)]
mod tests;
