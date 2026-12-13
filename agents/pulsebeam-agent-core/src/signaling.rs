#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum SignalingError {
    #[error("signaling message is malformed")]
    Malformed,
    #[error("signaling state contains an invalid {0}")]
    Invalid(&'static str),
    #[error("intent exceeds bounded signaling size")]
    Encode,
}
