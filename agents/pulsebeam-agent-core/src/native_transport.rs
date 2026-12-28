use core::num::NonZeroU64;

/// Maximum response body collected by the host for Native creation.
pub const MAX_NATIVE_ANSWER_BYTES: usize = 1_048_576;
use pulsebeam_proto::native::{Bootstrap, DirectionalCapabilities, UdpAssociation};

use crate::{ConnectionId, FailureClass, Generation, resource_control::SuccessorProof};

#[derive(Clone, Debug, PartialEq)]
pub enum NativeEffect {
    /// Allocate a new ClientAttempt; do not reuse ICE or DTLS identity across generations.
    Prepare { generation: Generation },
    /// Install the answer on this generation's ClientAttempt using the offered capabilities.
    ApplyBootstrap {
        generation: Generation,
        connection: ConnectionId,
        bootstrap: Box<Bootstrap>,
    },
    /// The grant fence is local to this generation. None invalidates prior scope
    /// while PATCH is in flight; Some permits reconciliation under the confirmed grant.
    Authorization {
        generation: Generation,
        revision: Option<NonZeroU64>,
        disclosure: Option<pulsebeam_core::disclosure::CatalogDisclosure>,
    },
    /// Run the existing Native resource projection at this reconciliation boundary.
    Reconcile { generation: Generation },
    /// Stop exposing resources on this predecessor before replacement.
    Fence { generation: Generation },
    /// Fence callbacks and release prepared or installed resources. Acknowledge
    /// with Closed even if this generation is already gone.
    Close { generation: Generation },
}

#[derive(Clone, Debug, PartialEq)]
pub enum NativeEvent {
    Prepared {
        generation: Generation,
        association: UdpAssociation,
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
