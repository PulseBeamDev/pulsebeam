use alloc::{string::String, vec::Vec};
use core::{fmt, net::SocketAddr, num::NonZeroU64};
use pulsebeam_proto::native_lite::{
    AssociationRole, Bootstrap, ControlBinding, DirectionalCapabilities, InvalidAssociationFacts,
    ProfileTable, UdpAssociation,
};

use crate::{ConnectionId, FailureClass, Generation, lite_control::SuccessorProof};

/// Typed association facts exchanged with the UDP executor. Debug never prints ICE credentials.
#[derive(Clone, PartialEq, Eq)]
pub struct LiteAssociation {
    role: AssociationRole,
    ufrag: String,
    password: String,
    fingerprint: [u8; 32],
    candidates: Vec<SocketAddr>,
}

impl fmt::Debug for LiteAssociation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("LiteAssociation([REDACTED])")
    }
}

impl From<UdpAssociation> for LiteAssociation {
    fn from(association: UdpAssociation) -> Self {
        let role = association.role();
        let (ufrag, password, fingerprint, candidates) = association.into_parameters();
        Self {
            role,
            ufrag,
            password,
            fingerprint,
            candidates,
        }
    }
}

impl TryFrom<LiteAssociation> for UdpAssociation {
    type Error = InvalidAssociationFacts;

    fn try_from(facts: LiteAssociation) -> Result<Self, Self::Error> {
        Self::new(
            facts.role,
            facts.ufrag,
            facts.password,
            facts.fingerprint,
            facts.candidates,
        )
    }
}

/// Authenticated HTTPS answer, not proof of carrier readiness.
#[derive(Clone, Debug, PartialEq)]
pub struct LiteBootstrap {
    pub room_id: String,
    pub participant_id: String,
    pub connection_id: ConnectionId,
    pub association: LiteAssociation,
    pub control: ControlBinding,
    pub profiles: ProfileTable,
}

impl LiteBootstrap {
    pub(crate) fn from_created(answer: Bootstrap, connection_id: ConnectionId) -> Self {
        Self {
            room_id: answer.room_id,
            participant_id: answer.participant_id,
            connection_id,
            association: answer.association.into(),
            control: answer.control,
            profiles: answer.profiles,
        }
    }
}

impl TryFrom<LiteBootstrap> for Bootstrap {
    type Error = InvalidAssociationFacts;

    fn try_from(answer: LiteBootstrap) -> Result<Self, Self::Error> {
        Ok(Self {
            room_id: answer.room_id,
            participant_id: answer.participant_id,
            connection_id: answer.connection_id.as_str().into(),
            association: answer.association.try_into()?,
            control: answer.control,
            profiles: answer.profiles,
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum LiteEffect {
    /// Allocate a new ClientAttempt; do not reuse ICE or DTLS identity across generations.
    Prepare { generation: Generation },
    /// Install the answer on this generation's ClientAttempt using the offered capabilities.
    ApplyBootstrap {
        generation: Generation,
        bootstrap: Box<LiteBootstrap>,
    },
    /// The grant fence is local to this generation. None invalidates prior scope
    /// while PATCH is in flight; Some permits reconciliation under the confirmed grant.
    Authorization {
        generation: Generation,
        revision: Option<NonZeroU64>,
        disclosure: Option<pulsebeam_core::disclosure::CatalogDisclosure>,
    },
    /// Run the existing Lite resource projection at this reconciliation boundary.
    Reconcile { generation: Generation },
    /// Stop exposing resources on this predecessor before replacement.
    Fence { generation: Generation },
    /// Fence callbacks and release prepared or installed resources. Acknowledge
    /// with Closed even if this generation is already gone.
    Close { generation: Generation },
}

#[derive(Clone, Debug, PartialEq)]
pub enum LiteEvent {
    Prepared {
        generation: Generation,
        association: LiteAssociation,
        capabilities: Box<DirectionalCapabilities>,
        /// Wall time for successor proof expiry, separate from the lifecycle's monotonic clock.
        unix_now: u64,
    },
    /// Report only after nominated ICE, verified DTLS, and a usable protected
    /// control binding, for the exact connection identified by the answer.
    Ready {
        generation: Generation,
        connection: ConnectionId,
    },
    /// Deliver only proofs correlated on this exact installed control binding,
    /// with the confirmed grant revision captured when the query was issued.
    Successor {
        generation: Generation,
        connection: ConnectionId,
        grant_revision: NonZeroU64,
        proof: Option<SuccessorProof>,
    },
    /// Unsolicited failure of a prepared or installed association.
    Lost {
        generation: Generation,
        class: FailureClass,
    },
    /// Completion of a Close effect, not a transport failure indication.
    Closed { generation: Generation },
}
