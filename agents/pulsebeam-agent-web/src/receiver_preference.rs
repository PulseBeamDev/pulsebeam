#[cfg(any(test, target_arch = "wasm32"))]
use std::collections::BTreeMap;

#[cfg(any(test, target_arch = "wasm32"))]
use agent_core::SlotBinding;

#[derive(Clone, Copy, Debug, PartialEq, PartialOrd)]
pub(crate) struct JitterBufferTarget(f64);

impl JitterBufferTarget {
    #[cfg(any(test, feature = "uniffi"))]
    pub(crate) fn validate(value: Option<f64>) -> Result<Option<Self>, agent_core::ffi::ErrorInfo> {
        match value {
            Some(ms) if (0.0..=4000.0).contains(&ms) => Ok(Some(Self(ms))),
            Some(_) => Err(agent_core::ffi::ErrorInfo::new(
                agent_core::ffi::ErrorCode::InvalidArgument,
                "jitterBufferTarget must be a finite number between 0 and 4000 milliseconds",
            )),
            None => Ok(None),
        }
    }
}

#[cfg(any(test, target_arch = "wasm32"))]
struct Applied<R> {
    binding: SlotBinding,
    receiver: R,
    target: JitterBufferTarget,
    changed: bool,
}

/// Tracks attempts by physical receiver lifetime, not by subscription owner.
#[cfg(any(test, target_arch = "wasm32"))]
pub(crate) struct ReceiverPreferences<R>(BTreeMap<(u64, u32), Applied<R>>);

#[cfg(any(test, target_arch = "wasm32"))]
impl<R> Default for ReceiverPreferences<R> {
    fn default() -> Self {
        Self(BTreeMap::new())
    }
}

#[cfg(any(test, target_arch = "wasm32"))]
impl<R: PartialEq> ReceiverPreferences<R> {
    pub(crate) fn reconcile(
        &mut self,
        intents: impl IntoIterator<Item = (u64, SlotBinding, JitterBufferTarget)>,
        locate: impl Fn(u64, &SlotBinding) -> Option<R>,
        mut write: impl FnMut(&R, Option<f64>) -> bool,
    ) {
        let mut desired = BTreeMap::new();
        for (generation, binding, target) in intents {
            let entry = desired
                .entry((generation, binding.media_index))
                .or_insert((binding, target));
            if target > entry.1 {
                entry.1 = target;
            }
        }
        let mut previous = std::mem::take(&mut self.0);
        for (key, (binding, target)) in desired {
            let Some(receiver) = locate(key.0, &binding) else {
                continue;
            };
            let old = previous.remove(&key).filter(|old| old.receiver == receiver);
            let changed = match old {
                Some(old) if old.target == target => old.changed,
                old => write(&receiver, Some(target.0)) || old.is_some_and(|old| old.changed),
            };
            self.0.insert(
                key,
                Applied {
                    binding,
                    receiver,
                    target,
                    changed,
                },
            );
        }
        for ((generation, _), old) in previous {
            if old.changed && locate(generation, &old.binding).as_ref() == Some(&old.receiver) {
                write(&old.receiver, None);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_core::{MediaDirection, MediaKind, MediaSlot};

    #[test]
    fn validates_explicit_targets() {
        assert!(JitterBufferTarget::validate(None).unwrap().is_none());
        for ms in [0.0, 25.5, 4000.0] {
            assert_eq!(
                JitterBufferTarget::validate(Some(ms)).unwrap(),
                Some(JitterBufferTarget(ms))
            );
        }
        for ms in [-1.0, 4000.1, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(JitterBufferTarget::validate(Some(ms)).is_err());
        }
    }

    #[test]
    fn reconciles_shared_receivers_and_fences_replacement() {
        let first = 1;
        let second = 2;
        let binding = SlotBinding {
            slot: MediaSlot::RemoteVideo(0),
            mid: "video".into(),
            media_index: 2,
            kind: MediaKind::Video,
            direction: MediaDirection::ReceiveOnly,
        };
        let mut preferences = ReceiverPreferences::default();
        let mut step = |targets: &[(u64, f64)], live: &[(u64, u8)]| {
            let mut writes = Vec::new();
            preferences.reconcile(
                targets
                    .iter()
                    .map(|&(generation, ms)| (generation, binding.clone(), JitterBufferTarget(ms))),
                |generation, binding| {
                    live.iter()
                        .find(|&&(key, _)| key == generation && binding.mid == "video")
                        .map(|&(_, receiver)| receiver)
                },
                |&receiver, value| {
                    writes.push((receiver, value));
                    receiver != 9
                },
            );
            writes
        };
        assert!(step(&[(first, 200.0)], &[]).is_empty());
        assert_eq!(
            step(&[(first, 100.0), (first, 200.0)], &[(first, 1)]),
            [(1, Some(200.0))]
        );
        assert!(step(&[(first, 200.0), (first, 0.0)], &[(first, 1)]).is_empty());
        assert_eq!(step(&[(first, 0.0)], &[(first, 1)]), [(1, Some(0.0))]);
        assert_eq!(step(&[], &[(first, 1)]), [(1, None)]);
        assert!(step(&[], &[(first, 1)]).is_empty());
        assert_eq!(step(&[(first, 5.5)], &[(first, 1)]), [(1, Some(5.5))]);
        assert!(
            step(&[], &[(first, 2)]).is_empty(),
            "never clear a stale receiver or an untouched replacement"
        );
        assert_eq!(step(&[(first, 5.5)], &[(first, 2)]), [(2, Some(5.5))]);
        assert_eq!(step(&[(second, 5.5)], &[(second, 3)]), [(3, Some(5.5))]);
        assert_eq!(step(&[(second, 5.5)], &[(second, 9)]), [(9, Some(5.5))]);
        assert!(
            step(&[(second, 5.5)], &[(second, 9)]).is_empty(),
            "an unchanged rejected target is not retried every turn"
        );
        assert!(
            step(&[], &[(second, 9)]).is_empty(),
            "an unsuccessful write does not require reset"
        );
    }
}
