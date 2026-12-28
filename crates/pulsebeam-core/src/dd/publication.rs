//! Publication-lifetime template assignments (Fabric §11.5). Unlike client output
//! intervals, these rows are never reclaimed on timeout or a binding change.
use super::{DependencyDescriptorWriter, TemplateDependencyStructure, evidence::Qualified};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    Invalid,
    /// No further input may be published under this identity.
    Retire,
}

struct Block {
    first: Option<u64>,
    structure: Box<TemplateDependencyStructure>,
}

#[derive(Default)]
pub struct Structures {
    blocks: Vec<Block>,
    occupied: u64,
}

fn same_definition(a: &TemplateDependencyStructure, b: &TemplateDependencyStructure) -> bool {
    a.decode_target_count == b.decode_target_count
        && a.chain_count == b.chain_count
        && a.decode_target_protected_by == b.decode_target_protected_by
        && a.templates == b.templates
        && a.resolutions == b.resolutions
}

fn mask(s: &TemplateDependencyStructure) -> Option<u64> {
    let count = u32::try_from(s.templates.len()).ok()?;
    if count == 0 || s.template_id_offset >= 64 || !(1..=32).contains(&s.decode_target_count) {
        return None;
    }
    Some((u64::MAX >> 64_u32.checked_sub(count)?).rotate_left(s.template_id_offset.into()))
}

impl Structures {
    pub fn targets(&self) -> Option<u8> {
        self.blocks.first().map(|b| b.structure.decode_target_count)
    }

    pub(super) fn remember(
        &mut self,
        targets: u8,
        structure: &TemplateDependencyStructure,
        sequence: u64,
    ) -> Result<(), Failure> {
        self.accept(targets, structure)?;
        let block = self
            .blocks
            .iter_mut()
            .find(|b| b.structure.template_id_offset == structure.template_id_offset)
            .ok_or(Failure::Invalid)?;
        block.first = Some(block.first.map_or(sequence, |old| old.min(sequence)));
        Ok(())
    }

    pub(super) fn row(&self, id: u8, sequence: u64) -> Option<(u64, &TemplateDependencyStructure)> {
        self.blocks.iter().find_map(|b| {
            let first = b.first?;
            let row = id.wrapping_sub(b.structure.template_id_offset) & 63;
            (first < sequence && usize::from(row) < b.structure.templates.len())
                .then_some((first, b.structure.as_ref()))
        })
    }

    /// Validate the entire announcement before installing any row, even if
    /// only the last row overlaps a structure missed on another path.
    pub fn accept(&mut self, targets: u8, s: &TemplateDependencyStructure) -> Result<(), Failure> {
        let rows = mask(s).ok_or(Failure::Invalid)?;
        if targets != s.decode_target_count || self.targets().is_some_and(|t| t != targets) {
            return Err(Failure::Invalid);
        }
        if self.occupied & rows != 0 {
            return self
                .blocks
                .iter()
                .any(|b| *b.structure == *s)
                .then_some(())
                .ok_or(Failure::Invalid);
        }
        self.blocks.push(Block {
            first: None,
            structure: Box::new(s.clone()),
        });
        self.occupied |= rows;
        Ok(())
    }
}

#[derive(Default)]
pub struct Normalizer {
    assigned: Structures,
    // Only the verified forward input context may use the current mapping.
    current: Option<(u64, u8, usize)>,
}

impl Normalizer {
    /// Called in source order after input qualification and fragment consistency checks.
    /// The source reader keeps its original IDs. The qualified output and wire agree.
    pub fn encode(&mut self, input: &mut Qualified, out: &mut [u8]) -> Result<usize, Failure> {
        let dd = &mut input.descriptor;
        if let Some(source) = dd.attached_structure.as_deref() {
            mask(source).ok_or(Failure::Invalid)?;
            if self
                .assigned
                .targets()
                .is_some_and(|t| t != source.decode_target_count)
            {
                return Err(Failure::Retire);
            }
            let index = match self
                .assigned
                .blocks
                .iter()
                .position(|b| same_definition(&b.structure, source))
            {
                Some(index) => index,
                None => {
                    let start = self
                        .assigned
                        .blocks
                        .first()
                        .map_or(source.template_id_offset, |b| {
                            b.structure.template_id_offset
                        });
                    let used = self.assigned.occupied.count_ones();
                    if source.templates.len() > 64_usize.strict_sub(used as usize) {
                        return Err(Failure::Retire);
                    }
                    let mut normalized = source.clone();
                    normalized.template_id_offset =
                        start.wrapping_add(u8::try_from(used).map_err(|_| Failure::Retire)?) & 63;
                    let index = self.assigned.blocks.len();
                    self.assigned
                        .accept(source.decode_target_count, &normalized)?;
                    index
                }
            };
            self.current = Some((input.structure_sequence, source.template_id_offset, index));
        }
        let (sequence, offset, index) = self.current.ok_or(Failure::Invalid)?;
        if sequence != input.structure_sequence {
            return Err(Failure::Invalid);
        }
        let normalized = &self
            .assigned
            .blocks
            .get(index)
            .ok_or(Failure::Retire)?
            .structure;
        let row = dd.template_id.wrapping_sub(offset) & 63;
        if usize::from(row) >= normalized.templates.len() {
            return Err(Failure::Invalid);
        }
        dd.template_id = normalized.template_id_offset.wrapping_add(row) & 63;
        if let Some(attached) = dd.attached_structure.as_mut() {
            attached.template_id_offset = normalized.template_id_offset;
        } else if dd.active_decode_targets.is_none() {
            dd.fields.set_custom_dtis(true);
        }
        DependencyDescriptorWriter::encode_using(dd, normalized, out).map_err(|_| Failure::Invalid)
    }
}

#[cfg(test)]
mod tests;
