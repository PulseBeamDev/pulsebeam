#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "bindings", derive(uniffi::Enum))]
pub enum PipeStatus {
    Pending,
    Available,
    Unavailable,
    Closed,
}

/// Input availability is independent of publication admission and receiver demand.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "bindings", derive(uniffi::Record))]
pub struct PipeState {
    pub observation_revision: u64,
    pub status: PipeStatus,
}
