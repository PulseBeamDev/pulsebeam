//! Retained records and the cursors that refer to them.

use std::collections::{BTreeMap, VecDeque};
use std::num::NonZeroU64;
use std::ops::RangeBounds;
use std::sync::atomic::Ordering;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct Id(NonZeroU64);

// Identity spans resolver lifetimes. Only installation allocates an ID.
#[allow(
    clippy::disallowed_types,
    reason = "independent setup-only identity allocator"
)]
static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

impl Id {
    #[allow(
        clippy::expect_used,
        reason = "exhausting u64 identities is fatal; never reuse one"
    )]
    pub(crate) fn allocate() -> Self {
        Self(
            NEXT_ID
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |next| {
                    next.checked_add(1)
                })
                .ok()
                .and_then(NonZeroU64::new)
                .expect("fabric IDs exhausted"),
        )
    }

    pub(crate) fn generation(self) -> NonZeroU64 {
        self.0
    }
}

slotmap::new_key_type! {
    /// The installed source slot, local to one Fabric owner.
    pub struct SourceHandle;
}

/// Reader identity scoped to one allocation namespace and one generation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Subscriber {
    namespace: SubscriberSpace,
    generation: u64,
}

impl Subscriber {
    pub fn allocate() -> Self {
        SubscriberSpace::allocate().bind_generation(0)
    }

    pub fn space(self) -> SubscriberSpace {
        self.namespace
    }
}

/// An in-process bridge for an owner that already allocates generational slots.
/// Its slot coordinate is never a wire receiver token or a transport address.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SubscriberSpace(Id);

impl SubscriberSpace {
    pub fn allocate() -> Self {
        Self(Id::allocate())
    }

    pub fn bind_generation(self, generation: u64) -> Subscriber {
        Subscriber {
            namespace: self,
            generation,
        }
    }

    pub fn generation(self, subscriber: Subscriber) -> Option<u64> {
        (subscriber.namespace == self).then_some(subscriber.generation)
    }
}

/// One installation of a child delivery port, distinct from its wire address.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ChildPort(Id);

impl ChildPort {
    pub fn allocate() -> Self {
        Self(Id::allocate())
    }
}

/// Records for one source lifetime. Moving the live window forward can leave
/// an independently retained reliable original behind until its obligation ends.
pub struct Retained<T> {
    records: BTreeMap<u64, T>,
    retired_before: u64,
}

impl<T> Default for Retained<T> {
    fn default() -> Self {
        Self {
            records: BTreeMap::new(),
            retired_before: 0,
        }
    }
}

impl<T> Retained<T> {
    pub fn retire_before(&mut self, oldest: u64, mut retained: impl FnMut(&T) -> bool) {
        while self.retired_before < oldest {
            let Some((&position, record)) = self.records.range(self.retired_before..oldest).next()
            else {
                break;
            };
            self.retired_before = position.saturating_add(1);
            if !retained(record) {
                self.records.remove(&position);
            }
        }
        self.retired_before = self.retired_before.max(oldest);
    }

    pub fn insert(&mut self, position: u64, record: T) {
        self.records.insert(position, record);
    }

    pub fn get(&self, position: &u64) -> Option<&T> {
        self.records.get(position)
    }

    pub fn get_mut(&mut self, position: &u64) -> Option<&mut T> {
        self.records.get_mut(position)
    }

    pub fn remove(&mut self, position: &u64) {
        self.take(position);
    }

    pub(crate) fn take(&mut self, position: &u64) -> Option<T> {
        self.records.remove(position)
    }

    pub fn range(&self, range: impl RangeBounds<u64>) -> impl Iterator<Item = (&u64, &T)> {
        self.records.range(range)
    }

    pub fn clear(&mut self) {
        self.records.clear();
    }
}

/// A position scoped to one exact binding. A receipt from a different
/// binding must be rejected before attempting settlement on its cursor.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct CursorPosition(u64);

/// A bounded queue of positions and their per-reader evidence, not payloads.
/// Discarding a head or clearing the queue never reuses a position.
pub struct Cursor<T> {
    pending: VecDeque<T>,
    head: u64,
    limit: usize,
}

impl<T> Cursor<T> {
    pub fn new(limit: usize) -> Self {
        Self {
            pending: VecDeque::with_capacity(limit),
            head: 0,
            limit,
        }
    }

    pub(crate) fn into_pending(self) -> VecDeque<T> {
        self.pending
    }

    pub fn len(&self) -> usize {
        self.pending.len()
    }

    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    pub fn is_full(&self) -> bool {
        self.len() >= self.limit
            || u64::try_from(self.len())
                .ok()
                .and_then(|len| self.head.checked_add(len))
                .is_none_or(|tail| tail == u64::MAX)
    }

    pub fn try_push(&mut self, item: T) -> Result<(), T> {
        if self.is_full() {
            return Err(item);
        }
        self.pending.push_back(item);
        Ok(())
    }

    pub fn front(&self) -> Option<&T> {
        self.pending.front()
    }

    pub fn peek(&self) -> Option<(CursorPosition, &T)> {
        Some((CursorPosition(self.head), self.front()?))
    }

    pub fn back(&self) -> Option<&T> {
        self.pending.back()
    }

    pub fn back_mut(&mut self) -> Option<&mut T> {
        self.pending.back_mut()
    }

    pub fn iter(&self) -> std::collections::vec_deque::Iter<'_, T> {
        self.pending.iter()
    }

    pub fn iter_mut(&mut self) -> std::collections::vec_deque::IterMut<'_, T> {
        self.pending.iter_mut()
    }

    pub fn settle(&mut self, position: CursorPosition) -> Option<T> {
        if position.0 != self.head {
            return None;
        }
        self.pop_front()
    }

    pub fn pop_front(&mut self) -> Option<T> {
        let item = self.pending.pop_front()?;
        self.head = self.head.saturating_add(1);
        Some(item)
    }

    pub fn clear(&mut self) {
        self.head = self
            .head
            .saturating_add(u64::try_from(self.len()).unwrap_or(u64::MAX));
        self.pending.clear();
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::{Cursor, SubscriberSpace};

    #[test]
    fn subscriber_generation_is_scoped_to_its_allocation_namespace() {
        let first = SubscriberSpace::allocate();
        let replacement = SubscriberSpace::allocate();
        let prior = first.bind_generation(17);
        assert!(first.bind_generation(18) != prior);
        assert!(replacement.bind_generation(17) != prior);
        assert_eq!(replacement.generation(prior), None);
        assert_eq!(first.generation(prior), Some(17));
    }

    #[test]
    fn clearing_a_cursor_fences_the_same_record_at_a_new_position() {
        let mut cursor = Cursor::new(1);
        assert_eq!(cursor.try_push(42), Ok(()));
        let (stale, item) = cursor.peek().unwrap();
        assert_eq!(*item, 42);
        assert_eq!(cursor.try_push(7), Err(7));
        cursor.clear();
        assert_eq!(cursor.try_push(42), Ok(()));
        assert_eq!(cursor.settle(stale), None);
        let (current, _) = cursor.peek().unwrap();
        assert_eq!(cursor.settle(current), Some(42));
        assert_eq!(cursor.settle(current), None);
    }
}
