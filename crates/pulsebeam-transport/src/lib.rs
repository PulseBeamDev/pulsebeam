#![forbid(unsafe_code)]
//! Caller-driven DTLS-SRTP for RTC endpoints and managed peer paths.

mod demux;
pub mod dtls_srtp;

pub use demux::{PacketKind, classify};

/// Both timestamps use the sender history's monotonic origin. The caller
/// selects eligible reports and ECN evidence for its path.
pub fn feedback_sample(
    item: &pulsebeam_feedback::SentObservation,
    fallback: std::time::Duration,
) -> pulsebeam_cc::FeedbackSample {
    use pulsebeam_cc::{EcnMark, FeedbackSample};
    use pulsebeam_feedback::{Ecn, ReceiverTime};

    FeedbackSample {
        sent_at: item.committed_at,
        received_at: item.observed_at.unwrap_or(fallback),
        transport_bytes: item.transport_bytes,
        received: item.received,
        newly_acked: item.newly_acked,
        lost: item.reported_lost_for_the_first_time,
        recovered: item.recovered,
        receiver_arrival_micros: match item.receiver_arrival {
            Some(ReceiverTime::Micros(value)) => Some(value),
            _ => None,
        },
        ecn: item.ecn.map(|mark| match mark {
            Ecn::NotEct => EcnMark::NotEct,
            Ecn::Ect1 => EcnMark::Ect1,
            Ecn::Ect0 => EcnMark::Ect0,
            Ecn::Ce => EcnMark::Ce,
        }),
    }
}
