//! Receiver-side mode 1 SPS profile and level checks, independent of picture assembly.
use super::{
    FU_END_MASK, FU_START_MASK, FUA_NALU_TYPE, NALU_TYPE_MASK, SPS_NALU_TYPE, STAPA_NALU_TYPE,
    fu_parts, walk_stap,
};
use arrayvec::ArrayVec;

#[derive(Default)]
pub struct ReceiverConfiguration {
    latest: Option<u64>,
    partial: Option<Prefix>,
    stopped: bool,
}

struct Prefix {
    next: u64,
    timestamp: u32,
    indicator: u8,
    bytes: ArrayVec<u8, 3>,
}

impl ReceiverConfiguration {
    pub fn stopped(&self) -> bool {
        self.stopped
    }

    /// Call once per admitted original, before selection. Ordinary packets and
    /// FU starts never wait for an AU. A split SPS needs at most
    /// two bytes of retained evidence and cannot be completed across a gap.
    pub fn permits(
        &mut self,
        position: u64,
        timestamp: u32,
        payload: &[u8],
        profile_level_id: Option<u32>,
    ) -> bool {
        if self.stopped {
            return false;
        }
        let Some((&indicator, body)) = payload.split_first() else {
            return false;
        };
        let accepts = |bytes: &[u8]| compatible(profile_level_id.unwrap_or(0x42e01f), bytes);
        let allowed = self.partial.is_none();
        let fresh = self.latest.is_none_or(|last| position > last);
        let compatible = match indicator & NALU_TYPE_MASK {
            SPS_NALU_TYPE => accepts(body),
            STAPA_NALU_TYPE => {
                let mut found = false;
                let mut valid = true;
                if walk_stap(payload, |header, unit| {
                    if header & NALU_TYPE_MASK == SPS_NALU_TYPE {
                        found = true;
                        valid &= unit.get(1..).is_some_and(accepts);
                    }
                    Ok(())
                })
                .is_err()
                {
                    return false;
                }
                if !found {
                    return allowed;
                }
                valid
            }
            FUA_NALU_TYPE => {
                let Some((header, fragment)) = fu_parts(payload) else {
                    return false;
                };
                if header & NALU_TYPE_MASK != SPS_NALU_TYPE {
                    return allowed;
                }
                if !fresh {
                    return false;
                }
                if header & FU_START_MASK != 0 {
                    self.partial = Some(Prefix {
                        next: position,
                        timestamp,
                        indicator,
                        bytes: ArrayVec::new(),
                    });
                }
                let Some(prefix) = &mut self.partial else {
                    return true;
                };
                if prefix.next != position
                    || prefix.timestamp != timestamp
                    || prefix.indicator != indicator
                {
                    return false;
                }
                prefix.bytes.extend(
                    fragment
                        .iter()
                        .copied()
                        .take(prefix.bytes.remaining_capacity()),
                );
                if !prefix.bytes.is_full() && header & FU_END_MASK == 0 {
                    prefix.next = position.saturating_add(1);
                    self.latest = Some(position);
                    return true;
                }
                accepts(&prefix.bytes)
            }
            _ => return allowed,
        };
        if !fresh {
            return false;
        }
        self.latest = Some(position);
        self.partial = None;
        self.stopped = !compatible;
        compatible
    }
}

pub(crate) fn supports_constrained_baseline(negotiated: u32) -> bool {
    compatible(negotiated, &[66, 0x40, 10])
}

// RFC 6184 §8.1 Table 5. Different profile_idc values can signal the
// same sub-profile. Baseline includes Constrained Baseline, not vice versa.
fn compatible(negotiated: u32, sps: &[u8]) -> bool {
    fn profile(id: u8, flags: u8) -> Option<(u8, u8)> {
        match (id, flags & 0x0f) {
            (66, 0) if flags & 0x40 != 0 => Some((66, 0x40)),
            (77, 0) if flags & 0x80 != 0 => Some((66, 0x40)),
            (88, 0) if flags & 0xc0 == 0xc0 => Some((66, 0x40)),
            (66, 0) => Some((66, 0)),
            (88, 0) if flags & 0xc0 == 0x80 => Some((66, 0)),
            (77, 0) if flags & 0x20 == 0 => Some((77, 0)),
            (88, 0) if flags & 0xc0 == 0 => Some((88, 0)),
            (66 | 77 | 88, _) => None,
            (_, _) if flags & 3 == 0 => Some((id, flags)),
            _ => None,
        }
    }
    // Level 1b sits between 1 and 1.1. Its spelling depends on the profile.
    fn level(id: u8, flags: u8, value: u8) -> Option<(u8, bool)> {
        match value {
            9 if !matches!(id, 66 | 77 | 88) => Some((10, true)),
            11 if matches!(id, 66 | 77 | 88) && flags & 16 != 0 => Some((10, true)),
            10..=13 | 20..=22 | 30..=32 | 40..=42 | 50..=52 | 60..=62 => Some((value, false)),
            _ => None,
        }
    }
    let [0, id, flags, ceiling] = negotiated.to_be_bytes() else {
        return false;
    };
    let &[source, constraints, actual, ..] = sps else {
        return false;
    };
    let Some(sender) = level(source, constraints, actual) else {
        return false;
    };
    if level(id, flags, ceiling).is_none_or(|receiver| sender > receiver) {
        return false;
    }
    match (profile(id, flags), profile(source, constraints)) {
        (Some((66, 0)), Some((66, 0x40))) => true,
        (Some(receiver), Some(sender)) => receiver == sender,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_aliases_directional_support_and_all_aggregated_parameter_sets() {
        for prefix in [[66, 0xc0, 31], [77, 0x80, 31], [88, 0xe0, 30]] {
            assert!(compatible(0x42e01f, &prefix));
        }
        for prefix in [[66, 0, 31], [66, 0xc1, 30], [100, 0, 31]] {
            assert!(!compatible(0x42e01f, &prefix));
        }
        assert!(compatible(0x42001f, &[66, 0xc0, 12]));

        let mut client = ReceiverConfiguration::default();
        assert!(client.permits(5, 1, &[0x67, 66, 0xc0, 31], None));
        assert!(!client.permits(4, 0, &[0x67, 100, 0, 31], None));
        assert!(client.permits(6, 1, &[0x61, 1], None));
        let stap = [0x78, 0, 4, 0x67, 66, 0, 31, 0, 4, 0x67, 66, 0xc0, 31];
        assert!(!client.permits(7, 2, &stap, None));
        assert!(client.stopped());
        assert!(!client.permits(8, 2, &[0x65, 0x80], None));
        let mut sibling = ReceiverConfiguration::default();
        assert!(sibling.permits(7, 2, &stap, Some(0x42001f)));
        assert!(sibling.permits(8, 2, &[0x65, 0x80], Some(0x42001f)));
    }

    #[test]
    fn level_changes_only_stop_outputs_below_the_new_level() {
        let mut low = ReceiverConfiguration::default();
        let mut high = ReceiverConfiguration::default();
        for (output, ceiling) in [(&mut low, 0x42e01f), (&mut high, 0x42e028)] {
            assert!(output.permits(0, 0, &[0x67, 66, 0xc0, 31], Some(ceiling)));
            assert!(output.permits(1, 90, &[0x7c, 0x87, 66, 0xc0], Some(ceiling)));
            assert_eq!(
                output.permits(2, 90, &[0x7c, 0x47, 40], Some(ceiling)),
                ceiling == 0x42e028
            );
            assert_eq!(
                output.permits(3, 90, &[0x65, 0x80], Some(ceiling)),
                ceiling == 0x42e028
            );
        }
        assert!(low.stopped());
        assert!(!high.stopped());
        assert!(!compatible(0x42e01f, &[66, 0xc0, 32]));
        assert!(!compatible(0x42e01f, &[66, 0xc0]));
        assert!(!compatible(0x42e01f, &[66, 0xc0, 0]));
        assert!(compatible(0x42f00b, &[66, 0xc0, 10]));
        assert!(!compatible(0x42f00b, &[66, 0xc0, 11]));
        assert!(!compatible(0x42e00a, &[66, 0xd0, 11]));
        assert!(compatible(0x42e00b, &[66, 0xd0, 11]));
        assert!(!compatible(0x42e00b, &[66, 0xc0, 9]));
        assert!(compatible(0x64000b, &[100, 0, 9]));
        let stap = [0x78, 0, 4, 0x67, 66, 0xc0, 31, 0, 4, 0x67, 66, 0xc0, 41];
        assert!(!high.permits(4, 180, &stap, Some(0x42e028)));
        assert!(high.stopped());
    }

    #[test]
    fn a_short_sps_prefix_needs_the_matching_contiguous_fragments() {
        let mut client = ReceiverConfiguration::default();
        assert!(client.permits(8, 1, &[0x7c, 0x87, 66], None));
        assert!(!client.permits(10, 1, &[0x7c, 0x47, 31], None));
        assert!(!client.permits(9, 2, &[0x7c, 0x07, 0xc0], None));
        assert!(!client.permits(9, 1, &[0x5c, 0x07, 0xc0], None));
        assert!(client.permits(9, 1, &[0x7c, 0x07, 0xc0], None));
        assert!(client.permits(10, 1, &[0x7c, 0x47, 31], None));
        assert!(client.permits(11, 2, &[0x7c, 0x87, 66], None));
        assert!(!client.permits(12, 2, &[0x7c, 0x47, 0, 31], None));
        assert!(client.stopped());
    }
}
