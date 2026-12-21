use std::{
    collections::{BTreeMap, VecDeque},
    num::{NonZeroU32, NonZeroUsize},
    ops::{Index, IndexMut},
};

pub(in crate::link::wan_host) const PACKETS_PER_FLOW: usize = 32;
const QUANTUM: usize = pulsebeam_link::wan::MAX_DATAGRAM_BYTES;
const CYCLE: [Class; 3] = [Class::Live, Class::Live, Class::Repair];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Class {
    LowDelay,
    Protected,
    Live,
    Repair,
}

impl Class {
    pub(super) const ALL: [Self; 4] = [Self::LowDelay, Self::Protected, Self::Live, Self::Repair];
    pub(super) const PRIORITY: [Self; 2] = [Self::LowDelay, Self::Protected];

    pub(super) const fn precedes(self, other: Self) -> bool {
        match self {
            Self::LowDelay => !matches!(other, Self::LowDelay),
            Self::Protected => matches!(other, Self::Live | Self::Repair),
            _ => false,
        }
    }

    // One entry in the lane's inbox budget belongs to the receiver prefetch.
    pub(super) const fn inbox_ring_size(self) -> NonZeroUsize {
        match self {
            Self::LowDelay => const { NonZeroUsize::new(47).unwrap() },
            Self::Protected | Self::Live => const { NonZeroUsize::new(127).unwrap() },
            Self::Repair => const { NonZeroUsize::new(15).unwrap() },
        }
    }

    const fn capacity(self) -> usize {
        self.inbox_ring_size().get().saturating_add(1)
    }
}

#[derive(Default)]
pub(in crate::link::wan_host) struct Lanes<T>(pub(super) [T; Class::ALL.len()]);

impl<T> Index<Class> for Lanes<T> {
    type Output = T;

    fn index(&self, class: Class) -> &T {
        let [low_delay, protected, live, repair] = &self.0;
        match class {
            Class::LowDelay => low_delay,
            Class::Protected => protected,
            Class::Live => live,
            Class::Repair => repair,
        }
    }
}

impl<T> IndexMut<Class> for Lanes<T> {
    fn index_mut(&mut self, class: Class) -> &mut T {
        let [low_delay, protected, live, repair] = &mut self.0;
        match class {
            Class::LowDelay => low_delay,
            Class::Protected => protected,
            Class::Live => live,
            Class::Repair => repair,
        }
    }
}

pub(super) struct Schedule<T> {
    lanes: Lanes<Lane<T>>,
    turn: usize,
}

impl<T> Default for Schedule<T> {
    fn default() -> Self {
        Self {
            lanes: Lanes::default(),
            turn: 0,
        }
    }
}

struct Lane<T> {
    flows: BTreeMap<NonZeroU32, Flow<T>>,
    active: VecDeque<NonZeroU32>,
    packets: usize,
}

struct Flow<T> {
    queue: VecDeque<(usize, T)>,
    credit: usize,
}

impl<T> Default for Flow<T> {
    fn default() -> Self {
        Self {
            queue: VecDeque::new(),
            credit: 0,
        }
    }
}

impl<T> Default for Lane<T> {
    fn default() -> Self {
        Self {
            flows: BTreeMap::new(),
            active: VecDeque::new(),
            packets: 0,
        }
    }
}

use pulsebeam_core::fabric::canonical::Priority;

impl<T> Schedule<T> {
    #[cfg(test)]
    fn push(&mut self, class: Class, key: NonZeroU32, bytes: usize, item: T) -> bool {
        self.push_ranked(class, key, bytes, item, |_| Some(Priority::Ordinary))
    }

    pub(super) fn push_ranked(
        &mut self,
        class: Class,
        key: NonZeroU32,
        bytes: usize,
        item: T,
        priority: impl Fn(&T) -> Option<Priority>,
    ) -> bool {
        let Some(incoming) = priority(&item) else {
            return false;
        };
        if !(1..=QUANTUM).contains(&bytes) {
            return false;
        }
        let lane = &mut self.lanes[class];
        let full_flow = lane
            .flows
            .get(&key)
            .is_some_and(|flow| flow.queue.len() >= PACKETS_PER_FLOW);
        if full_flow || lane.packets >= class.capacity() {
            // A capped flow can only replace its own work. Re-evaluate every
            // candidate at pressure time, not with its old admission priority.
            let mut lowest = Some(incoming);
            let mut victim = None;
            for (&id, flow) in &lane.flows {
                if full_flow && id != key {
                    continue;
                }
                for (index, (_, queued)) in flow.queue.iter().enumerate() {
                    let rank = priority(queued);
                    if rank < lowest {
                        lowest = rank;
                        victim = Some((id, index));
                    }
                }
            }
            let Some((id, index)) = victim else {
                return false;
            };
            let Some(flow) = lane.flows.get_mut(&id) else {
                return false;
            };
            if flow.queue.remove(index).is_none() {
                return false;
            }
            lane.packets = lane.packets.strict_sub(1);
            if flow.queue.is_empty() {
                lane.flows.remove(&id);
                lane.active.retain(|active| *active != id);
            }
        }
        let flow = lane.flows.entry(key).or_default();
        if flow.queue.is_empty() {
            lane.active.push_back(key);
        }
        flow.queue.push_back((bytes, item));
        lane.packets = lane.packets.saturating_add(1);
        true
    }

    pub(super) fn pick(&mut self, mut ready: impl FnMut(Class, bool) -> bool) -> Option<Class> {
        for class in Class::PRIORITY {
            if ready(class, self.has_packets(class)) {
                return Some(class);
            }
        }
        for offset in 0..CYCLE.len() {
            let index = self.turn.saturating_add(offset).checked_rem(CYCLE.len())?;
            let &class = CYCLE.get(index)?;
            if ready(class, self.has_packets(class)) {
                self.turn = index.saturating_add(1).checked_rem(CYCLE.len())?;
                return Some(class);
            }
        }
        None
    }

    pub(super) fn has_packets(&self, class: Class) -> bool {
        self.lanes[class].packets != 0
    }

    pub(super) fn pop(&mut self, class: Class) -> Option<T> {
        let lane = &mut self.lanes[class];
        let key = lane.active.pop_front()?;
        let flow = lane.flows.get_mut(&key)?;
        let (cost, item) = flow.queue.pop_front()?;
        if flow.credit < cost {
            flow.credit = flow.credit.saturating_add(QUANTUM);
        }
        flow.credit = flow.credit.saturating_sub(cost);
        lane.packets = lane.packets.saturating_sub(1);
        if let Some((next, _)) = flow.queue.front() {
            if flow.credit >= *next {
                lane.active.push_front(key);
            } else {
                lane.active.push_back(key);
            }
        } else {
            lane.flows.remove(&key);
        }
        Some(item)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn next<T>(schedule: &mut Schedule<T>) -> Option<T> {
        let class = schedule.pick(|_, has_packets| has_packets)?;
        schedule.pop(class)
    }

    #[test]
    fn pressure_rechecks_expiration_and_current_selection_before_eviction() {
        use pulsebeam_core::fabric::canonical::Dependencies;
        let mut queue = Schedule::default();
        let key = NonZeroU32::MIN;
        let dd = Dependencies::new(2, &[0xc0, 0, 0, 0x23, 0]).unwrap();
        let rank = |mask, expired| {
            move |&n: &usize| {
                if n == expired {
                    None
                } else if n == 0 {
                    dd.select(mask).map(|d| d.priority)
                } else {
                    Some(Priority::Ordinary)
                }
            }
        };
        for n in 0..PACKETS_PER_FLOW {
            assert!(queue.push_ranked(Class::Live, key, 100, n, rank(2, usize::MAX)));
        }
        assert!(!queue.push_ranked(Class::Live, key, 100, 98, rank(2, usize::MAX)));
        assert!(queue.push_ranked(Class::Live, key, 100, 99, rank(1, 1)));
        assert!(queue.push_ranked(Class::Live, key, 100, 100, rank(1, usize::MAX)));
        let sent: Vec<_> = std::iter::from_fn(|| next(&mut queue)).collect();
        assert_eq!(sent.len(), PACKETS_PER_FLOW);
        assert_eq!(sent.first(), Some(&2));
        assert!(sent.ends_with(&[99, 100]));
    }

    #[test]
    fn blocked_live_lane_does_not_stop_low_delay() {
        use super::super::media_class;
        use pulsebeam_core::fabric::{PacketService, Profile};
        let mut schedule = Schedule::default();
        let live = media_class(PacketService::Normal, false);
        for profile in [Profile::H264, Profile::Vp9, Profile::Opaque] {
            assert_eq!(media_class(profile.default_service(), false), live);
        }
        let urgent = media_class(PacketService::LowDelay, false);
        assert_eq!(media_class(Profile::Opus.default_service(), false), urgent);
        assert!(schedule.push(live, NonZeroU32::MIN, QUANTUM, 0));
        assert!(schedule.push(urgent, NonZeroU32::MIN, 160, 1));
        assert_eq!(
            schedule.pick(|class, queued| queued && class != Class::Live),
            Some(Class::LowDelay)
        );
        assert_eq!(schedule.pop(Class::LowDelay), Some(1));
        assert_eq!(
            schedule.pick(|class, queued| queued && class != Class::Live),
            None
        );
        assert_eq!(next(&mut schedule), Some(0));
    }

    #[test]
    fn serves_equal_wire_bytes_not_equal_packet_counts() {
        let large = NonZeroU32::MIN;
        let small = large.saturating_add(1);
        let mut schedule = Schedule::default();
        for index in 0..8 {
            assert!(schedule.push(Class::Live, large, QUANTUM, (large, index)));
            assert!(schedule.push(Class::Live, small, QUANTUM / 4, (small, index)));
        }
        for turn in 0..2 {
            assert_eq!(next(&mut schedule), Some((large, turn)));
            for index in 4 * turn..4 * turn + 4 {
                assert_eq!(next(&mut schedule), Some((small, index)));
            }
        }
    }

    #[test]
    fn hot_live_flow_cannot_occupy_priority_or_repair_reserves() {
        let flow = |label| NonZeroU32::new(label).unwrap();
        let mut schedule = Schedule::default();
        for index in 0..PACKETS_PER_FLOW {
            assert!(schedule.push(Class::Live, flow(1), QUANTUM, index));
        }
        assert!(!schedule.push(Class::Live, flow(1), QUANTUM, 99));
        assert!(schedule.push(Class::Live, flow(2), QUANTUM, 100));
        assert!(schedule.push(Class::LowDelay, flow(3), QUANTUM, 101));
        assert!(schedule.push(Class::Repair, flow(4), QUANTUM, 102));
        assert!(schedule.push(Class::Protected, flow(5), QUANTUM, 103));
        assert_eq!(next(&mut schedule), Some(101));
        assert_eq!(next(&mut schedule), Some(103));
        assert_eq!(next(&mut schedule), Some(0));
        assert_eq!(next(&mut schedule), Some(100));
        assert_eq!(next(&mut schedule), Some(102));
        for index in 1..PACKETS_PER_FLOW {
            assert_eq!(next(&mut schedule), Some(index));
        }
        assert_eq!(next(&mut schedule), None);
    }
}
