use std::{
    collections::{BTreeMap, BTreeSet},
    num::NonZeroU64,
    time::Duration,
};

use pulsebeam_core::identity::{ConnectionId, ParticipantId};
use pulsebeam_runtime::time::Instant;

use super::{ControllerError, ownership};
use crate::{entity::ConnectionScope, quic_routes::BootstrapId, route::RoutePartition};

const MAX_PER_ENDPOINT: usize = crate::native_quic::bootstrap::MAX_PRE_ADMISSION;
pub(super) const VALID_FOR_MS: u32 = 10_000;

#[derive(Default)]
pub(super) struct Placements {
    leases: BTreeMap<ownership::Proof, Entry>,
    expires: BTreeSet<(Instant, ownership::Proof)>,
    counts: BTreeMap<RoutePartition, usize>,
    last_bootstrap: u64,
    next_endpoint: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Target {
    pub scope: ConnectionScope,
    pub participant: ParticipantId,
}

#[derive(PartialEq, Eq)]
pub(super) struct Lease {
    pub target: Target,
    pub connection: ConnectionId,
    pub successor: Option<Vec<u8>>,
}

struct Entry {
    lease: Lease,
    bootstrap: BootstrapId,
    endpoint: RoutePartition,
    expiry: Instant,
}

impl Placements {
    pub fn deadline(&self) -> Option<Instant> {
        self.expires.first().map(|(deadline, _)| *deadline)
    }

    fn endpoint(&self, endpoints: usize) -> Option<RoutePartition> {
        let start = self.next_endpoint.checked_rem(endpoints)?;
        (start..endpoints)
            .chain(0..start)
            .map(RoutePartition::new)
            .map(|endpoint| (endpoint, self.counts.get(&endpoint).copied().unwrap_or(0)))
            .filter(|&(_, count)| count < MAX_PER_ENDPOINT)
            .min_by_key(|&(_, count)| count)
            .map(|(endpoint, _)| endpoint)
    }

    pub fn has_capacity(&self, endpoints: usize) -> bool {
        self.endpoint(endpoints).is_some()
    }

    pub fn issue(
        &mut self,
        proof: ownership::Proof,
        lease: Lease,
        endpoints: usize,
        now: Instant,
        publish: impl FnOnce(RoutePartition, BootstrapId, Instant) -> bool,
    ) -> Result<(BootstrapId, bool), ControllerError> {
        let expiry = now
            .checked_add(Duration::from_millis(u64::from(VALID_FOR_MS)))
            .ok_or(ControllerError::ServiceUnavailable)?;
        if let Some(entry) = self.leases.get_mut(&proof)
            && entry.expiry > now
            && entry.lease == lease
        {
            if !publish(entry.endpoint, entry.bootstrap, expiry) {
                return Err(ControllerError::ServiceUnavailable);
            }
            self.expires.remove(&(entry.expiry, proof));
            entry.expiry = expiry;
            self.expires.insert((expiry, proof));
            return Ok((entry.bootstrap, false));
        }

        let endpoint = self
            .endpoint(endpoints)
            .ok_or(ControllerError::ServiceUnavailable)?;
        let serial = self
            .last_bootstrap
            .checked_add(1)
            .and_then(NonZeroU64::new)
            .ok_or(ControllerError::ServiceUnavailable)?;
        let bootstrap = BootstrapId::new(serial);
        self.last_bootstrap = serial.get();
        if !publish(endpoint, bootstrap, expiry) {
            return Err(ControllerError::ServiceUnavailable);
        }
        // The new endpoint's slot has been selected before releasing any prior lease.
        self.remove(proof);
        let count = self.counts.entry(endpoint).or_default();
        *count = count.saturating_add(1);
        let next = endpoint.index().saturating_add(1);
        self.next_endpoint = if next == endpoints { 0 } else { next };
        self.expires.insert((expiry, proof));
        self.leases.insert(
            proof,
            Entry {
                lease,
                bootstrap,
                endpoint,
                expiry,
            },
        );
        Ok((bootstrap, true))
    }

    pub fn get(
        &self,
        proof: ownership::Proof,
        target: Target,
        bootstrap: BootstrapId,
        now: Instant,
    ) -> Option<&Lease> {
        let entry = self.leases.get(&proof)?;
        (entry.expiry > now && entry.lease.target == target && entry.bootstrap == bootstrap)
            .then_some(&entry.lease)
    }

    pub fn take(&mut self, proof: ownership::Proof, bootstrap: BootstrapId) -> Option<Lease> {
        (self.leases.get(&proof)?.bootstrap == bootstrap)
            .then(|| self.remove(proof))
            .flatten()
    }

    pub fn remove(&mut self, proof: ownership::Proof) -> Option<Lease> {
        let Entry {
            lease,
            expiry,
            endpoint,
            ..
        } = self.leases.remove(&proof)?;
        self.expires.remove(&(expiry, proof));
        let Some(count) = self.counts.get_mut(&endpoint) else {
            pulsebeam_runtime::fatal!("bootstrap lease has no endpoint charge");
        };
        *count = count.checked_sub(1).unwrap_or_else(|| {
            pulsebeam_runtime::fatal!("bootstrap lease has no positive endpoint charge")
        });
        if *count == 0 {
            self.counts.remove(&endpoint);
        }
        Some(lease)
    }

    pub fn expire(&mut self, now: Instant, budget: usize) {
        for _ in 0..budget {
            let Some(&(expiry, proof)) = self.expires.first() else {
                break;
            };
            if expiry > now {
                break;
            }
            self.remove(proof);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entity::{ProjectRoomKey, RoomId, fixture_participant_id};

    #[test]
    fn bootstrap_refresh_transfer_and_expiry_charge_exact_leases() {
        let mut placements = Placements::default();
        let now = Instant::now();
        let later = now + Duration::from_millis(1);
        let target = Target {
            scope: ProjectRoomKey::fixture(RoomId::new("stage").unwrap()).into(),
            participant: fixture_participant_id(),
        };
        let connection = ConnectionId::new();
        let lease = || Lease {
            target,
            connection,
            successor: None,
        };
        let proof = |n| {
            ownership::Proof::parse(&base32::encode(base32::Alphabet::Crockford, &[n; 32])).unwrap()
        };
        let allow = |_, _, _| true;
        let (first, true) = placements.issue(proof(0), lease(), 1, now, allow).unwrap() else {
            panic!("first placement must reserve capacity");
        };
        for n in 1..MAX_PER_ENDPOINT {
            placements
                .issue(proof(u8::try_from(n).unwrap()), lease(), 1, now, allow)
                .unwrap();
        }
        assert!(!placements.has_capacity(1));
        assert!(
            placements
                .issue(proof(100), lease(), 1, now, allow)
                .is_err()
        );
        assert_eq!(
            placements
                .issue(proof(0), lease(), 1, later, allow)
                .unwrap(),
            (first, false)
        );
        let changed = || Lease {
            successor: Some(vec![7]),
            ..lease()
        };
        assert!(
            placements
                .issue(proof(0), changed(), 1, later, allow)
                .is_err()
        );
        assert!(placements.get(proof(0), target, first, later).is_some());

        let expiry = placements.deadline().unwrap();
        placements.expire(expiry, 1);
        assert!(
            placements
                .issue(proof(0), changed(), 1, expiry, |_, _, _| false)
                .is_err()
        );
        assert!(placements.get(proof(0), target, first, expiry).is_some());
        let (next, true) = placements
            .issue(proof(0), changed(), 1, expiry, allow)
            .unwrap()
        else {
            panic!("a different successor must reserve a distinct bootstrap");
        };
        assert_ne!(first, next);
        assert!(placements.take(proof(0), first).is_none());
        assert!(placements.take(proof(0), next).is_some());
        assert!(placements.take(proof(0), next).is_none());
        placements.expire(expiry, MAX_PER_ENDPOINT);
        assert!(placements.deadline().is_none());
        assert!(placements.counts.is_empty());
    }
}
