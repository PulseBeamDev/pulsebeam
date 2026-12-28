//! Whole H.264 outputs can receive a protected temporal base without the
//! enhancement pictures. Only client sequence numbers may hide these gaps.
use crate::fabric::Delivery;
use pulsebeam_core::dd::DependencyDescriptor;
use pulsebeam_endpoint::client::egress::Compaction;

#[derive(Clone, Copy, Default)]
pub(in crate::participant) struct BaseTimeline {
    positions: Compaction,
    last: Option<u64>,
    floor: u64,
    open: Option<u64>,
    ended: bool,
    base: Option<u64>,
}

impl BaseTimeline {
    pub(super) fn project(&mut self, delivery: &Delivery) -> Option<u64> {
        let dd = delivery
            .dd
            .as_ref()
            .filter(|dd| !dd.proof.is_contradicted());
        self.advance(
            delivery.packet.position,
            delivery.packet.image.header().marker,
            dd.map(|dd| (dd.frame, &dd.qualified.descriptor)),
        )
    }

    fn advance(
        &mut self,
        position: u64,
        marker: bool,
        evidence: Option<(u64, &DependencyDescriptor)>,
    ) -> Option<u64> {
        if position < self.floor {
            return None;
        }
        if self.last.is_some_and(|last| position <= last) {
            return self.positions.project(position);
        }
        let previous = self.last.replace(position);
        let Some((frame, dd)) = evidence else {
            self.open = None;
            self.ended = false;
            return self.positions.project(position);
        };
        let base = dd.temporal_id() == 0 && dd.spatial_id() == 0;
        let next = previous.and_then(|last| last.checked_add(1));
        if dd.start_of_frame {
            if base
                && self.ended
                && let Some(next) = next
                && position > next
                && dd.frame_dependencies.frame_diffs.iter().all(|&diff| {
                    frame
                        .checked_sub(u64::from(diff))
                        .is_some_and(|reference| self.base == Some(reference))
                })
            {
                self.positions = self
                    .positions
                    .skip(usize::try_from(position.checked_sub(next)?).ok()?)?;
                // A later repair cannot reuse numbers committed after the splice.
                self.floor = position;
            }
            self.open = Some(frame);
        } else if next != Some(position) || self.open != Some(frame) {
            self.open = None;
        }
        self.ended = dd.end_of_frame && marker && self.open == Some(frame);
        if dd.end_of_frame || marker {
            self.open = None;
        }
        if self.ended && base {
            self.base = Some(frame);
        }
        self.positions.project(position)
    }
}

#[test]
fn only_a_complete_base_can_bridge_a_filtered_interval() {
    let mut timeline = BaseTimeline::default();
    let mut dd = DependencyDescriptor {
        start_of_frame: true,
        end_of_frame: true,
        ..Default::default()
    };
    assert_eq!(timeline.advance(100, true, Some((7, &dd))), Some(100));
    dd.frame_dependencies.frame_diffs.push(2);
    let mut proposal = timeline;
    assert_eq!(proposal.advance(104, true, Some((9, &dd))), Some(101));
    assert_eq!(proposal.advance(102, true, None), None);

    // An uncommitted proposal leaves the gap open. A missing middle
    // fragment cannot be hidden or establish a subsequent base reference.
    dd.end_of_frame = false;
    assert_eq!(timeline.advance(102, false, Some((9, &dd))), Some(101));
    dd.start_of_frame = false;
    dd.end_of_frame = true;
    assert_eq!(timeline.advance(104, true, Some((9, &dd))), Some(103));
    assert_eq!(timeline.advance(103, false, None), Some(102));
    dd.start_of_frame = true;
    assert_eq!(timeline.advance(107, true, Some((11, &dd))), Some(106));
}
