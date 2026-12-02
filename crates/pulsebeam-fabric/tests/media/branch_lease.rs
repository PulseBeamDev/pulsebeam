use std::{num::NonZeroU32, time::Duration};

use pulsebeam_fabric::media::branch_lease::{Attachment, Authorized, Leases, Lifetime, Receipt};
use pulsebeam_runtime::time::Instant;

#[derive(Clone, Copy, PartialEq, Eq)]
struct Downstream {
    stream: u64,
    association: u64,
}

impl Attachment for Downstream {
    type Association = u64;

    fn association(&self) -> u64 {
        self.association
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Ack {
    incarnation: u64,
    ssrc: NonZeroU32,
}

impl Receipt for Ack {
    fn ssrc(&self) -> NonZeroU32 {
        self.ssrc
    }
}

type Branch = Authorized<Downstream, Ack, u8, ()>;

fn branch(now: Instant, protected: bool) -> Option<Branch> {
    Some(Branch {
        downstream: Downstream {
            stream: 7,
            association: 3,
        },
        ack: Ack {
            incarnation: 1,
            ssrc: NonZeroU32::MIN,
        },
        protection: protected.then_some(1),
        lifetime: Lifetime {
            issued_ms: 1_000,
            wall_expiry_ms: 4_000,
            expires: now.checked_add(Duration::from_secs(1))?,
            permit_deadline: now.checked_add(Duration::from_secs(3))?,
        },
        value: (),
    })
}

#[test]
fn identical_permit_renewal_cannot_extend_its_monotonic_deadline() {
    let now = Instant::now();
    let mut leases = Leases::new(1);
    let first = branch(now, false).unwrap();
    assert!(leases.install(0, first.clone()).is_some());
    assert!(leases.install(1, first.clone()).is_none());
    let later = now + Duration::from_millis(2_500);
    let mut obsolete = branch(later, false).unwrap();
    obsolete.lifetime.issued_ms -= 1;
    assert!(leases.install(0, obsolete).is_none());
    let renewed = leases.install(0, branch(later, false).unwrap()).unwrap();
    assert_eq!(
        renewed.lifetime.permit_deadline,
        first.lifetime.permit_deadline
    );
    assert_eq!(renewed.lifetime.expires, first.lifetime.permit_deadline);
    leases.expire(first.lifetime.permit_deadline, Some(3_999));
    assert_eq!(leases.ordinary().count(), 0);
    leases.install(0, branch(later, false).unwrap()).unwrap();
    leases.expire(later, Some(4_000));
    assert_eq!(leases.ordinary().count(), 0);
}

#[test]
fn protected_leg_conflicts_and_withdrawals_match_exact_authority() {
    let now = Instant::now();
    let mut leases = Leases::new(3);
    let protected = branch(now, true).unwrap();
    assert!(leases.install(0, protected.clone()).is_some());
    assert!(leases.install(1, branch(now, false).unwrap()).is_none());
    let mut changed = protected.clone();
    changed.downstream.stream += 1;
    assert!(leases.install(0, changed.clone()).is_none());
    leases.withdraw(0, &changed.downstream, &protected.ack);
    changed.ack.incarnation += 1;
    leases.withdraw(0, &protected.downstream, &changed.ack);
    assert_eq!(leases.protected().count(), 1);
    assert!(leases.ordinary().next().is_none());
    leases.withdraw(0, &protected.downstream, &protected.ack);
    assert!(leases.protected().next().is_none());
    assert!(leases.install(1, branch(now, false).unwrap()).is_some());
}
