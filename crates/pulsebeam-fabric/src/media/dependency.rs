//! Source-scoped dependency evidence for qualified media and projected output.

use std::ops::Range;

use pulsebeam_core::{
    dd::{
        DdReadError, DecodeTargetIndication, TemplateDependencyStructure,
        evidence::{
            FrameStatus, Frames, ProjectionContext, ProjectionEvidence, Qualified, SourceContext,
        },
    },
    fabric::Profile,
};

use super::emission::Emission;

pub const MAX_LADDER_TARGETS: usize = 3;

/// What normalizing a packet taught us about its stream.
///
/// These are the sender's *declarations*, not our measurements: they are
/// identical on every node that sees the stream, which is exactly why a
/// downstream shard must never re-derive them.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct StreamFacts {
    /// Decode targets the Dependency Descriptor structure advertises, present
    /// only once a scalable keyframe has taught the structure.
    pub decode_targets: Option<u8>,
    /// Output height for each known decode target. Zero means the structure
    /// cannot establish the target's spatial resolution.
    pub decode_target_heights: Option<[u16; MAX_LADDER_TARGETS]>,
    /// All decode targets use one spatial layer; the encoding's measured height
    /// can stand in when the DD structure omits explicit resolutions.
    pub temporal_only: Option<bool>,
}

impl StreamFacts {
    pub fn from_structure(structure: &TemplateDependencyStructure) -> Self {
        Self {
            decode_targets: Some(structure.decode_target_count),
            decode_target_heights: Some(decode_target_heights(structure)),
            temporal_only: Some(
                structure.spatial_layer_count() == 1 && structure.resolutions.is_empty(),
            ),
        }
    }
}

fn decode_target_heights(structure: &TemplateDependencyStructure) -> [u16; MAX_LADDER_TARGETS] {
    let mut heights = [0; MAX_LADDER_TARGETS];
    for (dt, height) in heights.iter_mut().enumerate() {
        if dt >= usize::from(structure.decode_target_count) {
            break;
        }
        let mut known = true;
        for template in &structure.templates {
            if template
                .dtis
                .get(dt)
                .is_some_and(|dti| *dti != DecodeTargetIndication::NotPresent)
            {
                if let Some(resolution) =
                    structure.resolutions.get(usize::from(template.spatial_id))
                {
                    *height = (*height).max(resolution.height);
                } else if structure.spatial_layer_count() == 1 {
                    // Nonzero marks a real target; the allocator uses the
                    // encoding's measured height for a single spatial layer.
                    *height = 1;
                } else {
                    known = false;
                }
            }
        }
        if !known {
            *height = 0;
        }
    }
    heights
}

pub fn dd_structure(
    emission: Emission,
    (qualified, frame): &(Qualified, FrameStatus),
) -> Option<StreamFacts> {
    let descriptor = &qualified.descriptor;
    let structure = descriptor.attached_structure.as_ref()?;
    if !emission.selects_dd_encoding()
        || !matches!(frame, FrameStatus::Resolved(_))
        || !descriptor.start_of_frame
        || !descriptor.frame_dependencies.frame_diffs.is_empty()
        || (matches!(emission.profile(), Profile::H264 | Profile::Vp8)
            && structure.spatial_layer_count() != 1)
    {
        return None;
    }
    let facts = StreamFacts::from_structure(structure);
    if emission.profile() == Profile::Vp9 {
        let count = usize::from(structure.decode_target_count);
        let heights = facts.decode_target_heights?;
        if !(2..=MAX_LADDER_TARGETS).contains(&count)
            || structure.spatial_layer_count() < 2
            || structure
                .templates
                .iter()
                .any(|template| template.temporal_id != 0)
            || heights.get(..count)?.contains(&0)
        {
            return Some(StreamFacts {
                decode_targets: Some(1),
                decode_target_heights: Some([0; MAX_LADDER_TARGETS]),
                temporal_only: Some(false),
            });
        }
    }
    Some(facts)
}

#[derive(Default)]
pub struct DependencyEvidence {
    context: SourceContext,
    frames: Frames,
}

impl DependencyEvidence {
    pub fn observe(
        &mut self,
        sequence: u64,
        descriptor: Option<&[u8]>,
        proves_context_neutral: impl FnOnce(Range<u64>) -> bool,
    ) -> Result<Option<(Qualified, FrameStatus)>, DdReadError> {
        self.context
            .bridge_context_neutral_before(sequence, proves_context_neutral);
        let qualified = match self.context.observe(sequence, descriptor) {
            Ok(qualified) => qualified,
            Err(error) => {
                // A rejected descriptor cannot advance the template or bridge a gap.
                self.missing(sequence);
                return Err(error);
            }
        };
        Ok(qualified.map(|qualified| {
            let frame = self.frames.observe(sequence, &qualified);
            (qualified, frame)
        }))
    }

    pub fn missing(&mut self, sequence: u64) {
        let _ = self.context.observe(sequence, None);
    }

    pub fn replay(
        &self,
        sequence: u64,
        descriptor: &[u8],
        frame: u64,
        structure_sequence: u64,
    ) -> Option<Qualified> {
        if !self.frames.is_consistent(frame) {
            return None;
        }
        let qualified = self.context.qualify(sequence, Some(descriptor)).ok()??;
        (qualified.structure_sequence == structure_sequence).then_some(qualified)
    }

    pub fn structure_for<'a>(
        &'a self,
        qualified: &'a Qualified,
    ) -> Option<&'a TemplateDependencyStructure> {
        self.context.structure_for(qualified)
    }

    pub fn projection_demand_context(&self) -> Option<ProjectionContext> {
        self.context.projection_demand_context()
    }

    pub fn spatial_filtered_marker(&self, qualified: &Qualified, target: u8) -> Option<bool> {
        spatial_filtered_marker(qualified, self.structure_for(qualified)?, target)
    }
}

// In LxT1 each picture has one frame at each retained spatial layer. The
// source marker can be on an omitted frame, so terminate at the selected top.
pub fn spatial_filtered_marker(
    qualified: &Qualified,
    structure: &TemplateDependencyStructure,
    target: u8,
) -> Option<bool> {
    use pulsebeam_core::dd::DecodeTargetIndication::NotPresent;
    if structure
        .templates
        .iter()
        .any(|template| template.temporal_id != 0)
    {
        return None;
    }
    let descriptor = &qualified.descriptor;
    if !descriptor.end_of_frame {
        return Some(false);
    }
    let spatial = structure
        .templates
        .iter()
        .filter(|template| {
            template
                .dtis
                .get(usize::from(target))
                .is_some_and(|&dti| dti != NotPresent)
        })
        .map(|template| template.spatial_id)
        .max()?;
    Some(descriptor.frame_dependencies.spatial_id == spatial)
}

pub fn vp9_projection(
    profile: Profile,
    qualified: Option<&(Qualified, FrameStatus)>,
) -> Option<ProjectionEvidence> {
    let (dd, frame) = qualified?;
    if profile != Profile::Vp9 {
        return None;
    }
    ProjectionEvidence::new(dd, *frame)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BasePacket {
    Unknown,
    Base,
    Enhancement,
}

pub fn qualify_h264_base(
    profile: Profile,
    source: Option<&DependencyEvidence>,
    evidence: Option<&(Qualified, FrameStatus)>,
) -> BasePacket {
    if profile != Profile::H264 {
        return BasePacket::Unknown;
    }
    let Some(qualified) = evidence.and_then(measurement_evidence) else {
        return BasePacket::Unknown;
    };
    let descriptor = &qualified.descriptor;
    if descriptor.spatial_id() != 0 {
        return BasePacket::Unknown;
    }
    if descriptor.temporal_id() == 0 {
        return BasePacket::Base;
    }
    if descriptor.attached_structure.is_some() || descriptor.active_decode_targets.is_some() {
        return BasePacket::Unknown;
    }
    let Some(structure) = source.and_then(|source| source.structure_for(qualified)) else {
        return BasePacket::Unknown;
    };
    if structure.spatial_layer_count() != 1 {
        return BasePacket::Unknown;
    }

    use pulsebeam_core::dd::DecodeTargetIndication::NotPresent;
    // Use template membership, not the numeric target index, to identify a base target.
    let excludes_base = (0..usize::from(structure.decode_target_count)).any(|target| {
        qualified.active_targets & (1 << target) != 0
            && descriptor.frame_dependencies.dtis.get(target) == Some(&NotPresent)
            && structure.templates.iter().any(|template| {
                template.temporal_id == 0
                    && template
                        .dtis
                        .get(target)
                        .is_some_and(|dti| *dti != NotPresent)
            })
            && structure.templates.iter().all(|template| {
                template.temporal_id == 0 || template.dtis.get(target) == Some(&NotPresent)
            })
    });
    if excludes_base {
        BasePacket::Enhancement
    } else {
        BasePacket::Unknown
    }
}

pub fn measurement_evidence((dd, frame): &(Qualified, FrameStatus)) -> Option<&Qualified> {
    matches!(frame, FrameStatus::Resolved(_)).then_some(dd)
}
