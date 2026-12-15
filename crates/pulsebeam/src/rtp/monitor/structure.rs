use super::MAX_LADDER_TARGETS;
use pulsebeam_core::dd::{DecodeTargetIndication, TemplateDependencyStructure};

/// Sender declarations from a structure qualified by publication history.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct StreamFacts {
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
    pub(crate) fn from_structure(structure: &TemplateDependencyStructure) -> Self {
        Self {
            decode_targets: Some(structure.decode_target_count),
            decode_target_heights: Some(decode_target_heights(structure)),
            temporal_only: Some(structure.spatial_layer_count() == 1),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_target_output_heights_follow_spatial_templates() {
        use pulsebeam_core::dd::{FrameDependencyTemplate, RenderResolution};
        let mut structure = TemplateDependencyStructure {
            decode_target_count: 3,
            ..TemplateDependencyStructure::default()
        };
        structure.resolutions.push(RenderResolution {
            width: 320,
            height: 180,
        });
        structure.resolutions.push(RenderResolution {
            width: 1280,
            height: 720,
        });
        for (spatial_id, dtis) in [(0, [1, 1, 1]), (1, [0, 0, 1])] {
            let mut template = FrameDependencyTemplate {
                spatial_id,
                ..FrameDependencyTemplate::default()
            };
            for dti in dtis {
                template.dtis.push(if dti == 0 {
                    DecodeTargetIndication::NotPresent
                } else {
                    DecodeTargetIndication::Required
                });
            }
            structure.templates.push(template);
        }
        assert_eq!(decode_target_heights(&structure), [180, 180, 720]);
        structure.resolutions.pop();
        assert_eq!(decode_target_heights(&structure), [180, 180, 0]);
    }
}
