//! Authenticated peer identities for explicit publisher handoff and encoder selection.
use pulsebeam_core::{
    auth::{ApiPublicKey, ApiSigningKey},
    identity::NodeId,
};
use serde::{Deserialize, Serialize};
const SIGNATURE_BYTES: usize = 64;
pub(in crate::control) mod epoch;
pub(in crate::control::controller) mod standby;

pub(in crate::control) enum Authority {
    Local(Box<dyn PeerTrust>),
    Provisioned(Box<epoch::Trust>),
}

impl Authority {
    pub(in crate::control) fn ready(&self) -> bool {
        match self {
            Self::Local(_) => true,
            Self::Provisioned(trust) => {
                trust.admission_ready(pulsebeam_runtime::time::Instant::now())
            }
        }
    }
}

impl std::ops::Deref for Authority {
    type Target = dyn PeerTrust;

    fn deref(&self) -> &Self::Target {
        match self {
            Self::Local(trust) => trust.as_ref(),
            Self::Provisioned(trust) => trust.as_ref(),
        }
    }
}
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::control) struct Issuer {
    pub trust_domain: [u8; 16],
    pub node: NodeId,
    pub incarnation: std::num::NonZeroU64,
}

/// Implementations use the peer signing key and an authenticated issuer directory.
pub(in crate::control) trait PeerTrust: Send {
    fn issuer(&self) -> Issuer;
    fn sign(&self, message: &[u8]) -> Option<[u8; SIGNATURE_BYTES]>;
    fn eligible_key(&self, issuer: Issuer) -> Option<ApiPublicKey>;
}
pub(in crate::control) struct StandaloneTrust {
    issuer: Issuer,
    key: ApiSigningKey,
}
impl StandaloneTrust {
    pub(in crate::control) fn new(entropy: &mut impl rand::CryptoRng) -> Self {
        let mut trust_domain = [0; 16];
        let mut seed = [0; 32];
        entropy.fill_bytes(&mut trust_domain);
        entropy.fill_bytes(&mut seed);
        Self {
            issuer: Issuer {
                trust_domain,
                node: NodeId::new(),
                incarnation: std::num::NonZeroU64::MIN,
            },
            key: ApiSigningKey::from_seed(seed),
        }
    }
}
impl PeerTrust for StandaloneTrust {
    fn issuer(&self) -> Issuer {
        self.issuer
    }

    fn sign(&self, message: &[u8]) -> Option<[u8; SIGNATURE_BYTES]> {
        Some(self.key.sign_message(message))
    }

    fn eligible_key(&self, issuer: Issuer) -> Option<ApiPublicKey> {
        (self.issuer == issuer).then(|| self.key.public_key())
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::control) enum Error {
    Invalid,
    Scope,
    Expired,
    Unfresh,
    NoAuthority,
}
