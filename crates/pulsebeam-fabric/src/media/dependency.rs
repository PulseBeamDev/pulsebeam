//! Source-scoped dependency evidence for qualified media and projected output.

use std::ops::Range;

use pulsebeam_core::{
    dd::{
        DdReadError, TemplateDependencyStructure,
        evidence::{
            FrameStatus, Frames, ProjectionContext, ProjectionEvidence, Qualified, SourceContext,
        },
    },
    fabric::Profile,
};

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
