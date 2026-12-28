use std::collections::BTreeMap;

use pulsebeam_core::{
    fabric::{ExtensionKind, MAX_GCM_RTP_BYTES},
    media::av1::{Aggregation, Configuration, Reconstruction},
    rtp_window::{Receipts, Repeated},
};
use pulsebeam_rtc::RtcConnection;
use pulsebeam_runtime::time::Instant;

use super::super::{UnitActivity, references_present};
use super::{
    Connection, Delivery, Output, Picture, Submission, VideoOutput, proved_dd, verify_av1_frames,
};

/// A whole PT 97 stream can omit DD. Without it only an unbroken run from a
/// verified sequence start proves that the client has the decoder state.
#[derive(Default)]
pub(in crate::participant) struct WholeAv1 {
    next_source: Option<u64>,
    next_output: u64,
    discarded: bool,
    activity: UnitActivity,
    frames: Receipts<64>,
}

struct CheckedPicture {
    entry: bool,
    frames: Vec<u64>,
    linked: bool,
}

impl WholeAv1 {
    pub(in crate::participant::direct_rtp) fn abandon(&mut self) {
        self.discarded = true;
        self.lose_context();
    }

    fn lose_context(&mut self) {
        self.next_source = None;
        self.activity = UnitActivity::default();
        self.frames = Default::default();
    }

    pub(in crate::participant::direct_rtp) fn deliver(
        pictures: &mut BTreeMap<VideoOutput, Picture>,
        key: VideoOutput,
        delivery: Delivery,
        retry: impl FnOnce(&Picture) -> bool,
    ) -> Option<Delivery> {
        let pending = pictures.get(&key);
        let image = &delivery.packet.image;
        let header = Aggregation::parse(image.payload()).ok()?;
        // A marker closes the range, not necessarily the hole inside it.
        // A new coded sequence can supersede a damaged picture, but cannot
        // overtake a complete one that is waiting for writer capacity.
        if !delivery.fills_hole
            && pending.is_some_and(|p| p.has_end() && (!header.new_sequence || p.contiguous()))
        {
            return Some(delivery);
        }
        let starts = header.new_sequence
            || pending.and_then(|p| p.packets.first()).is_none_or(|first| {
                first.packet.image.header().timestamp != image.header().timestamp
            });
        if starts && !delivery.fills_hole {
            pictures.insert(key, Picture::start(delivery, MAX_GCM_RTP_BYTES)?);
        } else if !pictures.get_mut(&key)?.push(delivery) {
            return None;
        }
        if !retry(pictures.get(&key)?) {
            pictures.remove(&key);
        }
        None
    }

    pub(in crate::participant::direct_rtp) fn retry(
        &mut self,
        owner: &mut Connection,
        output: &mut Output,
        picture: &Picture,
        descriptors: bool,
        now: Instant,
        unix_now: u64,
    ) -> bool {
        if !picture.has_end() || !picture.contiguous() {
            return true;
        }
        let Some((entry, frames)) = output
            .av1_limits()
            .and_then(|limits| self.verify(picture, limits))
        else {
            return false;
        };
        let Some(last) = picture.packets.last() else {
            return false;
        };
        let mut next = self.next_output;
        let mut projected = Vec::with_capacity(picture.packets.len());
        for index in 0..picture.packets.len() {
            projected.push((index, next));
            let Some(value) = next.checked_add(1) else {
                return false;
            };
            next = value;
        }
        let mut activity = self.activity;
        match picture.submit(
            owner,
            output,
            &projected,
            now,
            unix_now,
            |delivery, position, first, _| {
                let mut evidence = activity.project(delivery, descriptors)?;
                evidence.entry = self.discarded && first;
                evidence.output_position = position;
                Some(evidence)
            },
        ) {
            Some(Submission::Accepted) => {
                self.activity = activity;
                self.commit(last.packet.position, next, entry, frames);
                if entry {
                    let publication = last.authority.grant().publication();
                    if let Some(target) =
                        owner.direct_selected_target(output.key(), publication, None)
                    {
                        owner.note_direct_video_entry(output.key(), &last.authority, None, target);
                    }
                }
                #[cfg(feature = "sim")]
                picture.note_whole_admission(owner);
                false
            }
            Some(Submission::Blocked) => true,
            _ => {
                self.lose_context();
                false
            }
        }
    }

    pub(super) fn commit(&mut self, last: u64, next: u64, entry: bool, frames: Vec<u64>) {
        self.discarded = false;
        self.next_output = next;
        self.next_source = last.checked_add(1);
        if entry {
            self.frames = Default::default();
        }
        for frame in frames {
            self.frames.record(frame);
        }
    }

    pub(super) fn verify(
        &mut self,
        picture: &Picture,
        limits: Configuration,
    ) -> Option<(bool, Vec<u64>)> {
        match self.inspect(picture, limits) {
            Some(checked) if checked.linked => Some((checked.entry, checked.frames)),
            // An uncommitted continuation cannot invalidate an older reference.
            // A malformed picture or failed sequence change still fences it.
            Some(checked) if !checked.entry => None,
            _ => {
                self.lose_context();
                None
            }
        }
    }

    fn inspect(&self, picture: &Picture, limits: Configuration) -> Option<CheckedPicture> {
        let first = picture.packets.first()?;
        let entry = Aggregation::parse(first.packet.image.payload())
            .ok()?
            .new_sequence;
        // Across a gap require an explicit link to the acquired sequence,
        // not just a known template or a Switch indication.
        let committed = |frame| self.frames.check(frame) == Err(Repeated::Duplicate);
        let mut linked = entry
            || self.next_source == Some(first.packet.position)
            || proved_dd(first).is_some_and(|dd| {
                let diffs = &dd.qualified.descriptor.frame_dependencies.frame_diffs;
                !diffs.is_empty()
                    && diffs
                        .iter()
                        .all(|&diff| dd.frame.checked_sub(u64::from(diff)).is_some_and(committed))
            });
        let mut frames = Vec::new();
        if first.dd.is_some() {
            let packets = picture.packets.iter().map(|delivery| {
                let dd = proved_dd(delivery)?;
                let descriptor = &dd.qualified.descriptor;
                if descriptor.start_of_frame {
                    let previous = frames.last().copied().or_else(|| self.frames.highest());
                    if previous.is_some_and(|high| dd.frame <= high) {
                        return None;
                    }
                    linked &= references_present(dd, |frame| {
                        frames.binary_search(&frame).is_ok() || !entry && committed(frame)
                    });
                    frames.push(dd.frame);
                }
                Some((delivery.packet.image.payload(), descriptor))
            });
            verify_av1_frames(packets, entry, limits)?;
        } else {
            let mut unit = Reconstruction::new(
                RtcConnection::MAX_RTP_ADMISSION_BATCH.checked_mul(MAX_GCM_RTP_BYTES)?,
            );
            for (index, delivery) in picture.packets.iter().enumerate() {
                let image = &delivery.packet.image;
                if image
                    .extensions()
                    .any(|ext| ext.kind == ExtensionKind::DependencyDescriptor)
                {
                    return None;
                }
                let header = Aggregation::parse(image.payload()).ok()?;
                if index != 0 && header.new_sequence {
                    return None;
                }
                unit.append_packet(header).ok()?;
            }
            unit.finish()
                .ok()?
                .compatible(limits, entry)
                .then_some(())?;
        }
        Some(CheckedPicture {
            entry,
            frames,
            linked,
        })
    }
}
