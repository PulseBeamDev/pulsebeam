use super::{Adjacency, Event, Host, Id, Plan};
use crate::cluster::fabric::provision::{Loaded, Router};
use anyhow::{Context, Result, ensure};
use blake2::{Blake2s256, Digest};

// Never evict revoked identities within a boot. Exhaustion requires a new
// committed boot with the operator's current roster.
const MAX_RETIRED_LEAVES: usize = 4096;
use rustls::pki_types::CertificateDer;
use std::{
    collections::{BTreeMap, BTreeSet},
    rc::Rc,
};

pub(super) struct Authority {
    roster: BTreeMap<Id, Router>,
    revoked: BTreeSet<Id>,
    retired: BTreeSet<[u8; 32]>,
}

impl Authority {
    pub(super) fn new(plan: &Plan) -> Self {
        Self {
            roster: plan.routers.clone(),
            revoked: BTreeSet::new(),
            retired: BTreeSet::new(),
        }
    }
}

impl Host {
    /// Independent of path withdrawal. An operator restoring UDP service cannot
    /// restore a revoked credential, or vice versa.
    pub fn revoke(&self, id: Id, mut emit: impl FnMut(u64, Event<'_>)) -> Result<()> {
        let mut authority = self.authority.borrow_mut();
        ensure!(
            authority.roster.contains_key(&id),
            "unknown Fabric identity"
        );
        authority.revoked.insert(id);
        drop(authority);
        let mut result = Ok(());
        let mut queue = super::Pending::default();
        for (&(local, remote), link) in &self.links {
            if local == id.0.get() || remote == id.0.get() {
                link.state.send_modify(|s| s.authorized = None);
                // Fence every affected generation even if a withdrawal overflows.
                if let Err(error) = self.disconnect(local, remote, &mut queue) {
                    result = Err(error);
                }
            }
        }
        self.flush(queue, &mut emit)
            .map_err(|e| anyhow::anyhow!("Fabric revocation: {e:?}"))?;
        result
    }

    /// Pin a new leaf to the same logical router and configured name. Prepare
    /// every affected TLS role before making any of them eligible to reconnect.
    pub fn replace_credential(
        &self,
        id: Id,
        leaf: CertificateDer<'static>,
        credentials: &[Loaded],
    ) -> Result<()> {
        let mut authority = self.authority.borrow_mut();
        ensure!(
            authority.revoked.contains(&id),
            "Fabric identity is not revoked"
        );
        ensure!(
            authority.roster.values().all(|r| r.certificate_der != leaf),
            "unchanged or duplicate Fabric leaf"
        );
        let mut replacement = authority
            .roster
            .get(&id)
            .context("unknown Fabric identity")?
            .clone();
        ensure!(
            authority.retired.len() < MAX_RETIRED_LEAVES,
            "Fabric credential history exhausted"
        );
        let fingerprint: [u8; 32] = Blake2s256::digest(leaf.as_ref()).into();
        ensure!(
            !authority.retired.contains(&fingerprint),
            "retired Fabric credential"
        );
        let retired = Blake2s256::digest(replacement.certificate_der.as_ref()).into();
        replacement.certificate_der = leaf;
        replacement.verify_leaf()?;
        let mut files = BTreeMap::new();
        for input in credentials {
            ensure!(
                files.insert(input.router, input).is_none(),
                "duplicate Fabric credentials"
            );
        }
        let mut ready = Vec::new();
        for link in self.links.values() {
            let local = Id(link.policy.local.id);
            let remote = Id(link.policy.peer.id);
            if local != id && remote != id {
                continue;
            }
            let router = |key: Id| {
                if key == id {
                    Ok(&replacement)
                } else {
                    authority.roster.get(&key).context("unknown Fabric router")
                }
            };
            let own = router(local)?;
            let peer = router(remote)?;
            if local != id && authority.revoked.contains(&local) {
                continue;
            }
            let input = files
                .get(&local)
                .context("missing local Fabric credentials")?;
            let neighbor = own.neighbor(peer, link.policy, input.identity(peer))?;
            if remote == id || !authority.revoked.contains(&remote) {
                ready.push((
                    link,
                    Rc::new(Adjacency {
                        local: link.local,
                        neighbor,
                        limits: link.limits.clone(),
                    }),
                ));
            }
        }
        authority.retired.insert(retired);
        authority.roster.insert(id, replacement);
        authority.revoked.remove(&id);
        for (link, adjacency) in ready {
            link.state.send_modify(|s| s.authorized = Some(adjacency));
        }
        Ok(())
    }
}
