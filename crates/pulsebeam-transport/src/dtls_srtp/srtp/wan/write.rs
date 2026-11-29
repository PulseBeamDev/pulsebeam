#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SocketOutcome {
    Accepted {
        bytes: usize,
    },
    /// Exact submission with the ECT(0) codepoint requested at the socket.
    AcceptedEct0 {
        bytes: usize,
    },
    /// Definite zero submission and a retryable local condition, such as EAGAIN.
    WouldBlock,
    /// Definite path MTU failure, with no fragment transmitted.
    Mtu,
    /// Terminal failure with no submission.
    Failed,
    /// The host cannot prove whether the datagram was submitted.
    Unknown,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Dropped {
    Stale,
    Failed,
    Uncertain,
    Mtu,
}

/// Evidence of an exact successful handoff, consumed by send accounting.
pub(super) struct ExactWrite {
    bytes: usize,
    ect0: bool,
}

impl ExactWrite {
    pub(super) const fn bytes(&self) -> usize {
        self.bytes
    }

    pub(super) const fn ect0(&self) -> bool {
        self.ect0
    }
}

pub(super) enum Handoff<T> {
    Accepted(ExactWrite),
    Retry(T),
    Dropped(Dropped),
}

pub(super) fn finish<T>(prepared: T, wire_len: usize, outcome: SocketOutcome) -> Handoff<T> {
    match outcome {
        SocketOutcome::Accepted { bytes } | SocketOutcome::AcceptedEct0 { bytes }
            if bytes == wire_len =>
        {
            Handoff::Accepted(ExactWrite {
                bytes,
                ect0: matches!(outcome, SocketOutcome::AcceptedEct0 { .. }),
            })
        }
        SocketOutcome::WouldBlock => Handoff::Retry(prepared),
        SocketOutcome::Mtu => Handoff::Dropped(Dropped::Mtu),
        SocketOutcome::Failed => Handoff::Dropped(Dropped::Failed),
        SocketOutcome::Unknown
        | SocketOutcome::Accepted { .. }
        | SocketOutcome::AcceptedEct0 { .. } => Handoff::Dropped(Dropped::Uncertain),
    }
}
