use std::time::Duration;

use super::*;

const LEASE: Duration = Duration::from_secs(10);

impl Trust {
    fn apply(
        &mut self,
        rev: NonZeroU64,
        checkpoint: Checkpoint,
        now: Instant,
        deadline: Instant,
    ) -> Result<(), Error> {
        let origin = (checkpoint.issuer.node, checkpoint.issuer.incarnation);
        let checkpoint = self.validate_checkpoint(origin, rev, checkpoint, now, deadline)?;
        self.install_checkpoint(checkpoint)
    }
}

fn pair() -> (Trust, Trust) {
    let a = Issuer {
        trust_domain: [23; 16],
        node: NodeId::new(),
        incarnation: NonZeroU64::MIN,
    };
    let b = Issuer {
        node: NodeId::new(),
        ..a
    };
    let a_key = ApiSigningKey::from_seed([31; 32]);
    let b_key = ApiSigningKey::from_seed([32; 32]);
    let a_pub = a_key.public_key();
    let b_pub = b_key.public_key();
    (
        Trust::new(a, a_key, b, b_pub).unwrap(),
        Trust::new(b, b_key, a, a_pub).unwrap(),
    )
}

fn rev(value: u64) -> NonZeroU64 {
    NonZeroU64::new(value).unwrap()
}

#[test]
fn pinned_peers_have_independent_revisions_and_cannot_install_each_others_checkpoints() {
    let (mut a, b) = pair();
    let c_key = ApiSigningKey::from_seed([33; 32]);
    let c_id = Issuer {
        node: NodeId::new(),
        ..a.issuer()
    };
    a.pin_peer(c_id, c_key.public_key()).unwrap();
    let c = Trust::new(c_id, c_key, a.issuer(), a.key.public_key()).unwrap();
    let now = Instant::now();
    let deadline = now + LEASE;
    let wrong_origin = (b.issuer().node, b.issuer().incarnation);
    assert!(matches!(
        a.validate_checkpoint(wrong_origin, rev(2), c.checkpoint(), now, deadline),
        Err(Error::Invalid)
    ));
    assert!(matches!(
        a.validate_checkpoint((c_id.node, rev(2)), rev(1), c.checkpoint(), now, deadline),
        Err(Error::Invalid)
    ));

    a.apply(rev(7), b.checkpoint(), now, deadline).unwrap();
    assert!(!a.admission_ready(now));
    a.apply(rev(1), c.checkpoint(), now, deadline).unwrap();
    assert!(a.admission_ready(now));
    assert!(!a.admission_ready(deadline));
    assert_eq!(
        a.apply(rev(7), b.checkpoint(), now, deadline),
        Err(Error::Invalid)
    );
    assert_eq!(
        a.apply(rev(8), b.checkpoint(), deadline, deadline),
        Err(Error::Unfresh)
    );
}

#[test]
fn new_boot_fences_old_signatures_and_delayed_snapshots() {
    let (mut verifier, old) = pair();
    let now = Instant::now();
    let deadline = now + LEASE;
    verifier
        .apply(rev(7), old.checkpoint(), now, deadline)
        .unwrap();
    let delayed = verifier
        .validate_checkpoint(
            (old.issuer().node, old.issuer().incarnation),
            rev(8),
            old.checkpoint(),
            now,
            deadline,
        )
        .unwrap();
    assert!(verifier.admission_ready(now));
    let current = Issuer {
        incarnation: rev(6),
        ..old.issuer()
    };
    verifier.advance_peer(current).unwrap();
    assert!(!verifier.admission_ready(now));
    assert!(verifier.eligible_key(old.issuer()).is_none());
    assert!(matches!(
        verifier.install_checkpoint(delayed),
        Err(Error::Invalid)
    ));
    assert!(verifier.advance_peer(old.issuer()).is_err());

    let replacement = Trust::new(
        current,
        old.key,
        verifier.issuer(),
        verifier.key.public_key(),
    )
    .unwrap();
    verifier
        .apply(rev(1), replacement.checkpoint(), now, deadline)
        .unwrap();
    assert!(verifier.admission_ready(now));
}
