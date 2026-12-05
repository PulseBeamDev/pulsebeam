use std::collections::HashSet;

use crate::entity::ConnectionId;

use crate::route::publication::PublicationSource;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReceiverChange {
    Install(ConnectionId),
    Withdraw(ConnectionId),
}

impl ReceiverChange {
    fn connection(self) -> ConnectionId {
        match self {
            Self::Install(connection) | Self::Withdraw(connection) => connection,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReceiverUpdate {
    pub source: PublicationSource,
    pub receiver_changes: Vec<ReceiverChange>,
    // Commit both changes before notifying the publisher so a receiver handoff
    // cannot temporarily deactivate native RTP.
    pub remote_demand_change: Option<bool>,
}

impl ReceiverUpdate {
    #[cfg(test)]
    pub(crate) fn install(
        source: PublicationSource,
        receivers: impl IntoIterator<Item = ConnectionId>,
    ) -> Self {
        Self {
            source,
            receiver_changes: receivers.into_iter().map(ReceiverChange::Install).collect(),
            remote_demand_change: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn withdraw(
        source: PublicationSource,
        receivers: impl IntoIterator<Item = ConnectionId>,
    ) -> Self {
        Self {
            source,
            receiver_changes: receivers
                .into_iter()
                .map(ReceiverChange::Withdraw)
                .collect(),
            remote_demand_change: None,
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.receiver_changes.is_empty() && self.remote_demand_change.is_none()
    }

    pub(crate) fn is_valid(&self) -> bool {
        let mut seen = HashSet::with_capacity(self.receiver_changes.len());
        self.receiver_changes
            .iter()
            .all(|change| seen.insert(change.connection()))
    }
}
