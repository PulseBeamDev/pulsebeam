use vstd::prelude::*;

verus! {

pub(crate) struct AckSlot<K> {
    key: K,
    outstanding: bool,
}

pub open spec fn matches_ack<K>(outstanding: bool, issued: K, received: K) -> bool {
    outstanding && issued == received
}

impl<K: Eq> AckSlot<K> {
    pub(crate) closed spec fn key(&self) -> K { self.key }

    pub(crate) closed spec fn outstanding(&self) -> bool { self.outstanding }

    pub(crate) fn issue(key: K) -> (slot: Self)
        ensures slot.key() == key, slot.outstanding(),
    {
        Self { key, outstanding: true }
    }

    pub(crate) fn observe(&mut self, key: &K, applied: bool) -> (result: Option<bool>)
        requires vstd::laws_eq::obeys_concrete_eq::<K>(),
        ensures
            result == if matches_ack(old(self).outstanding(), old(self).key(), *key) {
                Some(applied)
            } else { None },
            final(self).key() == old(self).key(),
            final(self).outstanding() == (old(self).outstanding() && result.is_none()),
    {
        proof { reveal(vstd::laws_eq::obeys_concrete_eq); }
        if self.outstanding && &self.key == key {
            self.outstanding = false;
            Some(applied)
        } else {
            None
        }
    }
}

}
