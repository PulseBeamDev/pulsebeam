//! Freshness of authenticated peer snapshots within the pinned service generation.
use std::{collections::BTreeMap, num::NonZeroU64};

use pulsebeam_core::identity::NodeId;
use pulsebeam_runtime::time::Instant;
use serde::{Deserialize, Serialize};

use super::{ApiPublicKey, ApiSigningKey, Error, Issuer, PeerTrust, SIGNATURE_BYTES};
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(in crate::control) struct Checkpoint {
    issuer: Issuer,
}
struct View {
    revision: NonZeroU64,
    deadline: Instant,
}
pub(in crate::control) struct Validated {
    issuer: Issuer,
    view: View,
}
struct Remote {
    issuer: Issuer,
    key: ApiPublicKey,
    view: Option<View>,
}

pub(in crate::control) struct Trust {
    issuer: Issuer,
    key: ApiSigningKey,
    peers: BTreeMap<NodeId, Remote>,
}
impl Trust {
    pub(in crate::control) fn new(
        issuer: Issuer,
        key: ApiSigningKey,
        remote: Issuer,
        remote_key: ApiPublicKey,
    ) -> Result<Self, Error> {
        let mut trust = Self {
            issuer,
            key,
            peers: BTreeMap::new(),
        };
        trust.pin_peer(remote, remote_key)?;
        Ok(trust)
    }

    pub(in crate::control) fn matches_local(&self, issuer: Issuer, key: ApiPublicKey) -> bool {
        self.issuer == issuer && self.key.public_key() == key
    }

    pub(in crate::control) fn pin_peer(
        &mut self,
        issuer: Issuer,
        key: ApiPublicKey,
    ) -> Result<(), Error> {
        if issuer.trust_domain != self.issuer.trust_domain
            || issuer.node == self.issuer.node
            || key == self.key.public_key()
            || self.peers.contains_key(&issuer.node)
            || self.peers.values().any(|peer| peer.key == key)
        {
            return Err(Error::Invalid);
        }
        if self.peers.len() >= crate::link::PEERS {
            return Err(Error::NoAuthority);
        }
        self.peers.insert(
            issuer.node,
            Remote {
                issuer,
                key,
                view: None,
            },
        );
        Ok(())
    }

    /// Advance an enrolled slot only after authenticated, durable boot admission.
    pub(in crate::control) fn advance_peer(&mut self, issuer: Issuer) -> Result<(), Error> {
        let peer = self.peers.get_mut(&issuer.node).ok_or(Error::Invalid)?;
        if issuer.trust_domain != peer.issuer.trust_domain
            || issuer.incarnation <= peer.issuer.incarnation
        {
            return Err(Error::Invalid);
        }
        peer.view = None;
        peer.issuer = issuer;
        Ok(())
    }

    pub(in crate::control) fn pinned_origins(
        &self,
    ) -> impl Iterator<Item = (NodeId, NonZeroU64)> + '_ {
        self.peers
            .values()
            .map(|peer| (peer.issuer.node, peer.issuer.incarnation))
    }

    pub(in crate::control) fn checkpoint(&self) -> Checkpoint {
        Checkpoint {
            issuer: self.issuer,
        }
    }

    /// The caller binds this image to the current pinned association and the
    /// pull-start deadline before it drives admission or live source changes.
    pub(in crate::control) fn validate_checkpoint(
        &self,
        origin: (NodeId, NonZeroU64),
        revision: NonZeroU64,
        checkpoint: Checkpoint,
        now: Instant,
        deadline: Instant,
    ) -> Result<Validated, Error> {
        if now >= deadline {
            return Err(Error::Unfresh);
        }
        let remote = self.peers.get(&origin.0).ok_or(Error::Invalid)?;
        if remote.issuer.incarnation != origin.1
            || checkpoint.issuer != remote.issuer
            || remote.view.as_ref().is_some_and(|v| v.revision >= revision)
        {
            return Err(Error::Invalid);
        }
        Ok(Validated {
            issuer: remote.issuer,
            view: View { revision, deadline },
        })
    }

    pub(in crate::control) fn install_checkpoint(
        &mut self,
        checkpoint: Validated,
    ) -> Result<(), Error> {
        let peer = self
            .peers
            .get_mut(&checkpoint.issuer.node)
            .ok_or(Error::Invalid)?;
        if peer.issuer != checkpoint.issuer
            || peer
                .view
                .as_ref()
                .is_some_and(|view| view.revision >= checkpoint.view.revision)
        {
            return Err(Error::Invalid);
        }
        peer.view = Some(checkpoint.view);
        #[cfg(feature = "sim")]
        if self.admission_ready(Instant::now()) {
            crate::sim_metrics::admission_ready((self.issuer.node, self.issuer.incarnation));
        }
        Ok(())
    }

    pub(in crate::control) fn admission_ready(&self, now: Instant) -> bool {
        self.require_fresh_views(now).is_ok()
    }

    pub(in crate::control) fn claim_views_ready(
        &self,
        now: Instant,
        mut current: impl FnMut(NodeId, NonZeroU64, NonZeroU64) -> bool,
    ) -> bool {
        self.peers.values().all(|peer| {
            peer.view.as_ref().is_some_and(|view| {
                now < view.deadline
                    && current(peer.issuer.node, peer.issuer.incarnation, view.revision)
            })
        })
    }

    fn require_fresh_views(&self, now: Instant) -> Result<(), Error> {
        if self
            .peers
            .values()
            .any(|peer| peer.view.as_ref().is_none_or(|view| now >= view.deadline))
        {
            return Err(Error::Unfresh);
        }
        Ok(())
    }

    fn remote(&self, issuer: Issuer) -> Option<&Remote> {
        self.peers
            .get(&issuer.node)
            .filter(|peer| peer.issuer == issuer)
    }
}
impl PeerTrust for Trust {
    fn issuer(&self) -> Issuer {
        self.issuer
    }

    fn sign(&self, message: &[u8]) -> Option<[u8; SIGNATURE_BYTES]> {
        Some(self.key.sign_message(message))
    }

    fn eligible_key(&self, issuer: Issuer) -> Option<ApiPublicKey> {
        if issuer == self.issuer {
            Some(self.key.public_key())
        } else {
            self.remote(issuer).map(|peer| peer.key)
        }
    }
}

#[cfg(test)]
mod tests;
