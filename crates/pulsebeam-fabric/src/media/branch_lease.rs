use std::{collections::BTreeMap, num::NonZeroU32};

use pulsebeam_runtime::time::Instant;

pub trait Attachment: Eq {
    type Association: Eq;

    fn association(&self) -> Self::Association;
}

pub trait Receipt: Eq {
    fn ssrc(&self) -> NonZeroU32;
}

#[derive(Clone, Copy)]
pub struct Lifetime {
    pub issued_ms: u64,
    pub wall_expiry_ms: u64,
    pub permit_deadline: Instant,
    pub expires: Instant,
}

impl Lifetime {
    fn renew(&mut self, current: Self) -> bool {
        if self.issued_ms < current.issued_ms {
            return false;
        }
        if self.issued_ms == current.issued_ms && self.wall_expiry_ms == current.wall_expiry_ms {
            self.permit_deadline = self.permit_deadline.min(current.permit_deadline);
        }
        self.expires = self.expires.min(self.permit_deadline);
        true
    }

    fn live(self, now: Instant, wall_ms: Option<u64>) -> bool {
        now < self.expires && wall_ms.is_some_and(|wall| wall < self.wall_expiry_ms)
    }
}

/// A branch request whose path and signed publication permit were verified by the caller.
#[derive(Clone)]
pub struct Authorized<B, A, P, V> {
    pub downstream: B,
    pub ack: A,
    pub protection: Option<P>,
    pub lifetime: Lifetime,
    pub value: V,
}

/// Ordinary demand aggregates by scope. A protected leg also names its exact SSRC.
pub struct Leases<K, V> {
    branches: BTreeMap<(K, Option<NonZeroU32>), V>,
    limit: usize,
}

impl<K, B, A, P, V> Leases<K, Authorized<B, A, P, V>>
where
    K: Ord + Copy,
    B: Attachment,
    A: Receipt,
    P: Eq,
{
    pub fn new(limit: usize) -> Self {
        Self {
            branches: BTreeMap::new(),
            limit,
        }
    }

    pub fn install(
        &mut self,
        scope: K,
        mut candidate: Authorized<B, A, P, V>,
    ) -> Option<&Authorized<B, A, P, V>> {
        let ssrc = candidate.ack.ssrc();
        let key = (scope, candidate.protection.is_some().then_some(ssrc));
        let association = candidate.downstream.association();
        if self.branches.iter().any(|(other, current)| {
            &key != other
                && (key.1.is_some() || other.1.is_some())
                && current.downstream.association() == association
                && current.ack.ssrc() == ssrc
        }) {
            return None;
        }
        if let Some(current) = self.branches.get(&key) {
            if candidate.protection != current.protection
                || (candidate.protection.is_some()
                    && (candidate.ack != current.ack || candidate.downstream != current.downstream))
                || !candidate.lifetime.renew(current.lifetime)
            {
                return None;
            }
        } else if self.branches.len() >= self.limit {
            return None;
        }
        self.branches.insert(key, candidate);
        self.branches.get(&key)
    }

    pub fn withdraw(&mut self, scope: K, downstream: &B, ack: &A) {
        for leg in [None, Some(ack.ssrc())] {
            let key = (scope, leg);
            if self
                .branches
                .get(&key)
                .is_some_and(|entry| &entry.downstream == downstream && &entry.ack == ack)
            {
                self.branches.remove(&key);
            }
        }
    }

    pub fn retain(&mut self, mut keep: impl FnMut(&Authorized<B, A, P, V>) -> bool) {
        self.branches.retain(|_, entry| keep(entry));
    }

    pub fn expire(&mut self, now: Instant, wall_ms: Option<u64>) {
        self.retain(|entry| entry.lifetime.live(now, wall_ms));
    }

    pub fn ordinary(&self) -> impl Iterator<Item = &Authorized<B, A, P, V>> {
        self.branches
            .values()
            .filter(|entry| entry.protection.is_none())
    }

    pub fn protected(&self) -> impl Iterator<Item = &Authorized<B, A, P, V>> {
        self.branches
            .values()
            .filter(|entry| entry.protection.is_some())
    }
}
