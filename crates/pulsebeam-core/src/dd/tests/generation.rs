use super::*;

#[derive(Clone, Debug, Default, bolero::TypeGenerator)]
struct TemplateInput {
    dtis: [u8; 4],
    diffs: [u8; 2],
    #[generator(0usize..=2)]
    diff_count: usize,
    chains: [u8; 4],
}

#[derive(Clone, Debug, Default, bolero::TypeGenerator)]
struct DeltaInput {
    template: usize,
    frame: u16,
    start: bool,
    end: bool,
    active: Option<u8>,
    dtis: [u8; 4],
    diffs: Option<([u16; MAX_FRAME_DIFFS], u8)>,
    chains: Option<[u8; 4]>,
}

#[derive(Clone, Debug, bolero::TypeGenerator)]
struct Group {
    #[generator(1usize..=3)]
    spatial: usize,
    #[generator(1usize..=3)]
    temporal: usize,
    #[generator(1u8..=4)]
    target_count: u8,
    #[generator(0u8..=4)]
    chains: u8,
    #[generator(0u8..64)]
    offset: u8,
    templates: [TemplateInput; 9],
    protected_by: [u8; 4],
    dimensions: Option<[(u16, u16); 3]>,
    #[generator(0usize..=5)]
    delta_count: usize,
    deltas: [DeltaInput; 5],
}

fn indication(raw: u8) -> DecodeTargetIndication {
    DecodeTargetIndication::from_bits(u32::from(raw & 3))
}

impl Group {
    fn sequence(&self) -> impl Iterator<Item = DependencyDescriptor> + '_ {
        let structure = self.structure();
        std::iter::once(keyframe(&structure)).chain(
            self.deltas[..self.delta_count]
                .iter()
                .map(move |input| input.descriptor(&structure)),
        )
    }

    fn structure(&self) -> TemplateDependencyStructure {
        // Rebuild dependent widths and IDs for every shrink of the group shape.
        let targets = usize::from(self.target_count);
        let chain_count = self.chains.min(self.target_count);
        let chains = usize::from(chain_count);
        let mut templates = ArrayVec::new();
        for (index, input) in self.templates[..self.spatial * self.temporal]
            .iter()
            .enumerate()
        {
            templates.push(FrameDependencyTemplate {
                spatial_id: u8::try_from(index / self.temporal).unwrap(),
                temporal_id: u8::try_from(index % self.temporal).unwrap(),
                dtis: input.dtis[..targets]
                    .iter()
                    .copied()
                    .map(indication)
                    .collect(),
                frame_diffs: input.diffs[..input.diff_count]
                    .iter()
                    .map(|diff| u16::from(diff & 15).saturating_add(1))
                    .collect(),
                chain_diffs: input.chains[..chains]
                    .iter()
                    .map(|diff| diff & 15)
                    .collect(),
            });
        }
        TemplateDependencyStructure {
            template_id_offset: self.offset,
            decode_target_count: self.target_count,
            chain_count,
            decode_target_protected_by: if chain_count == 0 {
                ArrayVec::new()
            } else {
                self.protected_by[..targets]
                    .iter()
                    .map(|id| id % chain_count)
                    .collect()
            },
            templates,
            resolutions: self.dimensions.map_or_else(ArrayVec::new, |dimensions| {
                dimensions[..self.spatial]
                    .iter()
                    .map(|&(width, height)| RenderResolution {
                        width: width.max(1),
                        height: height.max(1),
                    })
                    .collect()
            }),
        }
    }
}

impl DeltaInput {
    fn descriptor(&self, structure: &TemplateDependencyStructure) -> DependencyDescriptor {
        let targets = usize::from(structure.decode_target_count);
        let mut descriptor = delta(
            structure,
            self.template % structure.templates.len(),
            self.frame,
        );
        descriptor.start_of_frame = self.start;
        descriptor.end_of_frame = self.end;
        let mask = (1u32 << targets).saturating_sub(1);
        descriptor.active_decode_targets = self.active.map(|active| u32::from(active) & mask);
        let dtis: ArrayVec<_, MAX_DECODE_TARGETS> = self.dtis[..targets]
            .iter()
            .copied()
            .map(indication)
            .collect();
        if dtis != descriptor.frame_dependencies.dtis {
            descriptor.fields.set_custom_dtis(true);
            descriptor.frame_dependencies.dtis = dtis;
        }
        if let Some((diffs, count)) = self.diffs {
            descriptor.fields.set_custom_fdiffs(true);
            let count = usize::from(count) % MAX_FRAME_DIFFS;
            descriptor.frame_dependencies.frame_diffs = diffs[..count]
                .iter()
                .map(|diff| (diff & 4095).saturating_add(1))
                .collect();
        }
        if let Some(chains) = self.chains {
            descriptor.fields.set_custom_chains(true);
            descriptor.frame_dependencies.chain_diffs = chains
                [..usize::from(structure.chain_count)]
                .iter()
                .copied()
                .collect();
        }
        descriptor
    }
}

fn check_sequence(sequence: impl IntoIterator<Item = DependencyDescriptor>, bit: usize) {
    let mut writer = DependencyDescriptorWriter::new();
    let mut reader = DependencyDescriptorReader::new();
    let mut reencoder = DependencyDescriptorWriter::new();
    let mut bytes = [0; MAX_DD_LEN];
    let mut again = [0; MAX_DD_LEN];
    for sent in sequence {
        let len = writer.write(&sent, &mut bytes).unwrap();
        for cut in 0..len {
            let mut probe = reader.clone();
            if probe.read(&bytes[..cut]).is_err() {
                assert_eq!(probe.structure(), reader.structure());
                assert_eq!(
                    probe.active_decode_targets(),
                    reader.active_decode_targets()
                );
            }
        }
        let got = reader.read(&bytes[..len]).unwrap();
        assert_eq!(got, sent);
        assert_eq!(reader.structure(), writer.structure());
        let second_len = reencoder.write(&got, &mut again).unwrap();
        assert_eq!(&again[..second_len], &bytes[..len]);

        let byte = (bit / 8) % len;
        bytes[byte] ^= 1 << (bit % 8);
        let _ = DependencyDescriptorReader::new().read(&bytes[..len]);
    }
}

#[test]
fn generated_template_histories_preserve_values_and_wire_images() {
    bolero::check!()
        .with_iterations(512)
        .with_type::<(Group, Option<Group>, u16)>()
        .for_each(|(first, replacement, bit)| {
            check_sequence(
                first
                    .sequence()
                    .chain(replacement.iter().flat_map(Group::sequence)),
                usize::from(*bit),
            );
        });
}

#[test]
fn dependent_fields_and_replacement_are_reached_without_sampling() {
    let first = Group {
        spatial: 2,
        temporal: 2,
        target_count: 4,
        chains: 4,
        offset: 63,
        templates: std::array::from_fn(|_| TemplateInput::default()),
        protected_by: [0, 1, 2, 3],
        dimensions: Some([(1, u16::MAX), (u16::MAX, 1), (1, 1)]),
        delta_count: 1,
        deltas: std::array::from_fn(|_| DeltaInput {
            template: 3,
            frame: u16::MAX,
            start: true,
            end: true,
            active: Some(0),
            dtis: [3; 4],
            diffs: Some(([4095; MAX_FRAME_DIFFS], 7)),
            chains: Some([u8::MAX; 4]),
        }),
    };
    let replacement = Group {
        spatial: 1,
        temporal: 1,
        target_count: 1,
        chains: 0,
        offset: 1,
        dimensions: None,
        ..first.clone()
    };
    check_sequence(first.sequence().chain(replacement.sequence()), 0);
}

#[test]
fn short_input_is_handled_with_and_without_installed_templates() {
    bolero::check!()
        .with_iterations(256)
        .with_max_len(300)
        .for_each(|bytes| {
            let mut reader = DependencyDescriptorReader::new();
            let _ = reader.read(bytes);
            for structure in all_structures() {
                reader.reset();
                let mut writer = DependencyDescriptorWriter::new();
                let mut encoded = [0; MAX_DD_LEN];
                let len = writer.write(&keyframe(&structure), &mut encoded).unwrap();
                reader.read(&encoded[..len]).unwrap();
                let _ = reader.read(bytes);
            }
        });
}
