use pulsebeam_core::dd::evidence::Qualified;
use pulsebeam_fabric::media::dependency::spatial_filtered_marker;

#[test]
fn vp9_picture_marker_follows_the_highest_retained_spatial_frame() {
    use pulsebeam_core::dd::{
        DecodeTargetIndication::{NotPresent, Switch},
        DependencyDescriptor, FrameDependencyTemplate, TemplateDependencyStructure,
    };
    let template = |spatial_id, dtis: [_; 3]| FrameDependencyTemplate {
        spatial_id,
        dtis: dtis.into_iter().collect(),
        ..Default::default()
    };
    let base = template(0, [Switch, Switch, Switch]);
    let middle = template(1, [Switch, Switch, NotPresent]);
    let top = template(2, [NotPresent, Switch, NotPresent]);
    let structure = TemplateDependencyStructure {
        decode_target_count: 3,
        templates: [base.clone(), middle.clone(), top.clone()]
            .into_iter()
            .collect(),
        ..Default::default()
    };
    for (frame, ending_target) in [(base, 2), (middle, 0), (top, 1)] {
        let mut qualified = Qualified {
            descriptor: DependencyDescriptor {
                frame_dependencies: frame,
                ..Default::default()
            },
            active_targets: 0b111,
            structure_sequence: 0,
            structure_origin: 0,
            target_chains: Default::default(),
        };
        for end_of_frame in [false, true] {
            qualified.descriptor.end_of_frame = end_of_frame;
            for target in 0..3 {
                assert_eq!(
                    spatial_filtered_marker(&qualified, &structure, target),
                    Some(end_of_frame && target == ending_target),
                );
            }
        }
    }
}
