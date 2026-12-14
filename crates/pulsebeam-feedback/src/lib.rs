//! Caller-clocked transport feedback accounting. Wire counters must be unwrapped
//! before entry. Times are monotonic durations from a stable instance origin;
//! receiver-relative times are not synchronized with the sender clock.

#[cfg(test)]
mod allocation;
mod receiver;
mod sender;
pub use receiver::{Observation, Receipt, Receiver, ReceiverConfig, ReportOrder, ReportWindow};
pub use sender::{
    AvailabilityChange, FeedbackMode, FeedbackTiming, HistoryCounters, IndependentReport,
    LossOrigin, PreparedProfile, SendCommit, SendFeedback, SendIdentity, SendReport, SendStatus,
    Sender, SenderConfig, SenderError, SenderInputs, SentObservation, SentPacketId,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct SpaceId(pub u64);

impl SendStatus {
    /// The path owner unwraps the report clock independently of its replay index.
    pub fn from_ccfb(timestamp: i64, status: pulsebeam_core::rtcp::ccfb::Status) -> Self {
        use pulsebeam_core::rtcp::ccfb::{ArrivalOffset, Status};
        let Status::Received {
            ecn,
            arrival_offset,
        } = status
        else {
            return Self {
                received: false,
                arrival: None,
                ecn: None,
                hold: None,
            };
        };
        let (arrival, hold) = match arrival_offset {
            ArrivalOffset::OverRange => (ReceiverTime::OverRange, None),
            ArrivalOffset::Unavailable => (ReceiverTime::Unavailable, None),
            ArrivalOffset::Ticks(offset) => {
                let report_micros = timestamp.saturating_mul(1_000_000) / 65_536;
                let micros = u64::from(offset).saturating_mul(1_000_000) / 1024;
                let arrival =
                    report_micros.saturating_sub(i64::try_from(micros).unwrap_or(i64::MAX));
                (
                    ReceiverTime::Micros(arrival),
                    Some(std::time::Duration::from_micros(micros)),
                )
            }
        };
        let ecn = match ecn {
            1 => Ecn::Ect1,
            2 => Ecn::Ect0,
            3 => Ecn::Ce,
            _ => Ecn::NotEct,
        };
        Self {
            received: true,
            arrival: Some(arrival),
            ecn: Some(ecn),
            hold,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct PacketId(pub u64);

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct Epoch(pub u64);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Ecn {
    NotEct,
    Ect1,
    Ect0,
    Ce,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReceiverTime {
    Micros(i64),
    OverRange,
    Unavailable,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    InvalidConfig,
    InvalidRange,
    WrongEpoch,
    WrongSpace,
    StaleReport,
    Exhausted,
}
