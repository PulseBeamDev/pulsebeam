#![allow(
    clippy::arithmetic_side_effects,
    clippy::cast_possible_wrap,
    reason = "finite wire counter and receiver-time conversion is checked at the RTC boundary"
)]

use crate::{
    PacketFeedbackKind,
    connection::TransmitCommitContext,
    rtcp::{FeedbackBatch, FeedbackReport, TwccStatus},
    transport::{DatagramKind, PathEpoch, RtpService},
};
use pulsebeam_feedback::{
    Epoch, FeedbackMode, HistoryCounters, PacketId, ReceiverTime, Sender, SenderConfig,
    SenderError, SenderInputs, SpaceId,
};
use std::time::{Duration, Instant};

pub(crate) const SENT_HISTORY_CAPACITY: usize = 32_768;
pub(crate) const MAX_EXPIRATIONS_PER_POLL: usize = 256;
fn config() -> SenderConfig {
    SenderConfig {
        capacity: SENT_HISTORY_CAPACITY,
        retention: Duration::from_secs(5),
        max_expirations_per_poll: MAX_EXPIRATIONS_PER_POLL,
        max_ack_reordering: 4_096,
        max_feedback_statuses: 8_192,
        initial_reordering_window: Duration::from_millis(30),
        max_reordering_window: Duration::from_millis(500),
    }
}
fn mode(profile: PacketFeedbackKind) -> FeedbackMode {
    match profile {
        PacketFeedbackKind::TransportWide => FeedbackMode::Continuous,
        PacketFeedbackKind::Rfc8888 => FeedbackMode::Independent,
    }
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum HistoryError {
    Exhausted,
    InvalidCommit,
}
impl From<SenderError> for HistoryError {
    fn from(error: SenderError) -> Self {
        match error {
            SenderError::Exhausted => Self::Exhausted,
            SenderError::InvalidCommit => Self::InvalidCommit,
        }
    }
}

pub(crate) struct SentHistory {
    sender: Sender,
    origin: Instant,
}
pub(crate) struct PreparedFeedbackProfile<'a>(pulsebeam_feedback::PreparedProfile<'a>);
impl PreparedFeedbackProfile<'_> {
    pub(crate) fn commit(self) {
        self.0.commit();
    }
}
impl SentHistory {
    #[cfg(test)]
    pub(crate) fn new(profile: impl Into<Option<PacketFeedbackKind>>, origin: Instant) -> Self {
        Self::with_limit(
            profile,
            crate::ConnectionLimits::DEFAULT_MAX_SENT_HISTORY_BYTES,
            origin,
        )
        .expect("default sent-history backing allowance")
    }
    pub(crate) fn with_limit(
        profile: impl Into<Option<PacketFeedbackKind>>,
        limit: usize,
        origin: Instant,
    ) -> Result<Self, HistoryError> {
        Ok(Self {
            sender: Sender::new(config(), profile.into().map(mode), limit)?,
            origin,
        })
    }
    pub(crate) fn prepare_feedback_profile(
        &mut self,
        profile: PacketFeedbackKind,
    ) -> Result<PreparedFeedbackProfile<'_>, HistoryError> {
        Ok(PreparedFeedbackProfile(
            self.sender.prepare_feedback_profile(mode(profile))?,
        ))
    }
    fn normalize_commit(
        &self,
        context: TransmitCommitContext,
    ) -> Result<Option<pulsebeam_feedback::SendCommit>, HistoryError> {
        if context.kind != DatagramKind::Rtp {
            return Ok(None);
        }
        let (Some(epoch), Some(identity)) = (context.path_epoch, context.rtp) else {
            return Err(HistoryError::InvalidCommit);
        };
        let feedback_sequence = match identity.twcc_sequence {
            None => None,
            Some(sequence) => {
                let index = match self.sender.newest_feedback_packet() {
                    None => u64::from(sequence),
                    Some(newest) => {
                        unwrap_forward(sequence, newest.0).ok_or(HistoryError::InvalidCommit)?
                    }
                };
                Some(PacketId(index))
            }
        };
        Ok(Some(pulsebeam_feedback::SendCommit {
            at: context.at.saturating_duration_since(self.origin),
            wire_len: context.wire_len,
            path_epoch: Epoch(epoch.value()),
            identity: pulsebeam_feedback::SendIdentity {
                space: SpaceId(u64::from(identity.ssrc)),
                packet: PacketId(identity.index),
                feedback_sequence,
                tag: match identity.service {
                    RtpService::Original => 0,
                    RtpService::Repair => 1,
                    RtpService::Padding => 2,
                },
            },
        }))
    }
    pub(crate) fn prepare_commit(
        &mut self,
        context: TransmitCommitContext,
    ) -> Result<(), HistoryError> {
        if let Some(context) = self.normalize_commit(context)? {
            self.sender.prepare_commit(context)?;
        }
        Ok(())
    }
    pub(crate) fn preflight_commit(
        &self,
        context: TransmitCommitContext,
    ) -> Result<(), HistoryError> {
        if let Some(context) = self.normalize_commit(context)? {
            self.sender.preflight_commit(context)?;
        }
        Ok(())
    }
    pub(crate) fn commit_preflighted(
        &mut self,
        context: TransmitCommitContext,
    ) -> Result<(), HistoryError> {
        if let Some(context) = self.normalize_commit(context)? {
            self.sender.commit_preflighted(context)?;
        }
        Ok(())
    }
    #[cfg(test)]
    fn commit(&mut self, context: TransmitCommitContext) -> Result<(), HistoryError> {
        self.prepare_commit(context)?;
        self.commit_preflighted(context)
    }
    pub(crate) fn path_changed(&mut self, epoch: PathEpoch, available: bool) {
        self.sender
            .set_availability(Epoch(epoch.value()), available);
    }
    pub(crate) fn retire_source(&mut self, ssrc: u32) {
        self.sender.retire_source(SpaceId(u64::from(ssrc)));
    }
    pub(crate) fn expire(&mut self, now: Instant, limit: usize) -> usize {
        self.sender
            .expire(now.saturating_duration_since(self.origin), limit)
    }
    pub(crate) fn next_deadline(&self, now: Instant) -> Option<Instant> {
        self.origin.checked_add(
            self.sender
                .next_deadline(now.saturating_duration_since(self.origin))?,
        )
    }
    pub(crate) fn set_application_limited(&mut self, value: bool) {
        self.sender.set_application_limited(value);
    }
    pub(crate) fn clear_controller_inputs(&mut self) {
        self.sender.clear_observations();
    }
    pub(crate) fn counters(&self) -> HistoryCounters {
        self.sender.counters()
    }
    #[cfg(test)]
    pub(crate) fn test_active_epoch(&self) -> Option<PathEpoch> {
        self.sender
            .active_epoch()
            .map(|epoch| PathEpoch::from_value(epoch.0))
    }
    #[cfg(test)]
    pub(crate) fn assert_storage(&self) -> usize {
        self.sender.storage_bytes().expect("bounded sender backing")
    }
    pub(crate) fn controller_samples(
        &self,
        at: Instant,
    ) -> impl Iterator<Item = pulsebeam_cc::FeedbackSample> + '_ {
        let inputs = self.sender.observations();
        let received_at = inputs.timing.map_or_else(
            || at.saturating_duration_since(self.origin),
            |timing| timing.received_at,
        );
        inputs
            .feedback
            .iter()
            .chain(&inputs.synthetic)
            .map(move |item| pulsebeam_transport::feedback_sample(item, received_at))
    }

    pub(crate) fn controller_inputs(&self) -> &SenderInputs {
        self.sender.observations()
    }
}

fn unwrap_forward(value: u16, previous: u64) -> Option<u64> {
    let candidate = (previous & !0xffff) | u64::from(value);
    if candidate <= previous {
        candidate.checked_add(1 << 16)
    } else {
        Some(candidate)
    }
}

#[cfg(test)]
use crate::rtcp::{ArrivalOffset, Rfc8888Status};
mod feedback;
#[cfg(test)]
mod tests;
