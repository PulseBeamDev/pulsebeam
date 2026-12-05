use pulsebeam_fabric::media::worker::ReadPort;

use crate::fabric_node::router::FabricLocalBranch;

/// Issued with a receiver branch, never from an output poll. The port does not
/// own a retained image or keep the branch alive after withdrawal.
pub(crate) struct ReaderGrant {
    pub(crate) branch: FabricLocalBranch,
    pub(crate) port: ReadPort,
}
