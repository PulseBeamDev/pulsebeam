//! The sender and its repairable assemblies belong to one receiving grant.
//! Only the scoped handoff authority changes with a Fabric installation.

use super::{Instant, Mid, RtcDriver};
use crate::fabric::target_demand::{PictureChain, Viewer};
use crate::participant::downstream::PictureSelection;
use pulsebeam_core::{
    fabric::{MAX_CLIENT_RTP_BYTES, OwnedPacket},
    media::independent::assembly::Assembly,
    rtp_window::Usage,
};
use pulsebeam_rtc::{
    CodecProfile, IndependentVideoConfig, IndependentVideoPolicy, IndependentVideoSender,
    MediaScope, RtcConnection, SenderId, WriteError,
};

const ACQUISITION: std::time::Duration = std::time::Duration::from_secs(2);
const CAPACITY: Usage = Usage {
    packets: RtcConnection::MAX_RTP_ADMISSION_BATCH,
    bytes: RtcConnection::MAX_RTP_ADMISSION_BATCH * MAX_CLIENT_RTP_BYTES,
};

fn recovery(at: std::time::Instant) -> std::time::Instant {
    at.checked_add(ACQUISITION).unwrap_or(at)
}

pub(in crate::participant) struct PictureOutput {
    sender: SenderId,
    codec: CodecProfile,
    assembly: Assembly,
    video: IndependentVideoSender,
    selection: Option<PictureSelection>,
    feedback: Option<Feedback>,
}

struct Feedback {
    chain: PictureChain,
    first_sequence: u64,
    latest: pulsebeam_core::fabric::canonical::Position,
}

impl RtcDriver {
    pub(in crate::participant) fn picture_sender(
        &self,
        mid: Mid,
        primary: u32,
    ) -> Option<SenderId> {
        Some(
            self.rtc
                .rtp_egress_progress(mid.as_str(), Some(primary))?
                .sender,
        )
    }
}

impl PictureOutput {
    pub(in crate::participant) fn bind(
        driver: &RtcDriver,
        mid: Mid,
        primary: u32,
        codec: CodecProfile,
        scope: MediaScope,
        seed: crate::entity::ConnectionId,
    ) -> Option<Box<Self>> {
        let [a, b, .., c, d, e, f, g, h] = *seed.as_bytes();
        let config = IndependentVideoConfig {
            owner: scope.owner(),
            width: u16::MAX,
            height: u16::MAX,
            max_units: super::super::direct_rtp::DELIVERY_BATCH,
            capacity: CAPACITY,
            recovery_timeout: ACQUISITION,
            initial_frame: u16::from_be_bytes([a, b]),
            initial_sequence: u16::from_be_bytes([c, d]),
            timestamp_offset: u32::from_be_bytes([e, f, g, h]),
        };
        let format = codec.independent_video(config.width, config.height)?;
        Some(Box::new(Self {
            sender: driver.picture_sender(mid, primary)?,
            codec,
            assembly: Assembly::new(format, [CAPACITY; 3]),
            video: driver
                .rtc
                .bind_independent_video(mid.as_str(), primary, config)?,
            selection: None,
            feedback: None,
        }))
    }

    pub(in crate::participant) fn rebind(
        &mut self,
        driver: &mut RtcDriver,
        sender: SenderId,
        codec: CodecProfile,
        scope: MediaScope,
    ) -> bool {
        self.sender == sender
            && self.codec == codec
            && self
                .video
                .replace_scope(&mut driver.rtc, scope.owner())
                .is_ok()
    }

    pub(in crate::participant) fn viewer(&self) -> Option<Viewer> {
        Viewer::pictures(self.video.demand(), self.feedback.as_ref().map(|f| f.chain))
    }

    pub(in crate::participant) fn wants(&self, image: &OwnedPacket) -> bool {
        image
            .dependencies()
            .ok()
            .and_then(|dd| dd.select(self.video.demand()))
            .is_some_and(|decision| {
                decision.priority != pulsebeam_core::fabric::canonical::Priority::Prune
            })
    }

    pub(in crate::participant) fn receive(
        &mut self,
        now: Instant,
        image: &OwnedPacket,
        expires: Instant,
    ) {
        let now = now.into_std();
        if let Ok(Some(unit)) = self.assembly.push(now, image, expires.into_std()) {
            let _ = self.video.push(now, unit);
        }
    }

    fn current_feedback(&self, sequence: u64) -> Option<&Feedback> {
        // An admitted successor may already have replaced the damaged entry.
        self.feedback
            .as_ref()
            .filter(|f| sequence >= f.first_sequence)
    }

    pub(in crate::participant) fn chain_for(&self, sequence: u64) -> Option<PictureChain> {
        Some(self.current_feedback(sequence)?.chain)
    }

    pub(in crate::participant) fn feedback(
        &mut self,
        now: Instant,
        kind: pulsebeam_rtc::PictureRequest,
        last_primary: u64,
    ) -> Option<PictureChain> {
        let &Feedback { chain, latest, .. } = self.current_feedback(last_primary)?;
        if kind == pulsebeam_rtc::PictureRequest::Pli {
            self.video
                .lose_continuity(now.into_std(), latest, recovery(now.into_std()));
        }
        Some(chain)
    }

    pub(in crate::participant) fn select(
        &mut self,
        driver: &mut RtcDriver,
        now: Instant,
        mut selection: Option<PictureSelection>,
    ) -> Result<Option<u8>, WriteError> {
        driver.advance_clock(now);
        let at = driver.clock().into_std();
        self.video.expire_assembly(at, &mut self.assembly);
        let deadline = recovery(at);
        let unavailable = self.video.expire(&mut driver.rtc, at, deadline)?;
        if let Some(slot) = unavailable {
            // Only an unchanged upgrade can retain the incumbent. If policy
            // cancelled back to an expiring recovery, the remaining demand
            // belongs to the cancelled target instead.
            if let Some(PictureSelection::Request { rank, overlap }) = selection
                && rank == slot
            {
                selection = (overlap && self.selection == selection)
                    .then_some(PictureSelection::AwaitAllocation);
            }
            self.assembly.set_demand(self.video.demand());
            tracing::debug!(slot, "picture acquisition timed out");
            metrics::counter!("participant_picture_acquisition_timeout").increment(1);
        }
        if selection != self.selection {
            match selection {
                Some(PictureSelection::Request { rank, overlap }) => {
                    self.video
                        .request(&mut driver.rtc, at, Some(rank), overlap, deadline)?;
                }
                Some(PictureSelection::AwaitAllocation) => {}
                None => self.video.suspend(&mut driver.rtc)?,
            }
            self.selection = selection;
        }
        self.assembly.set_demand(self.video.demand());
        if self
            .feedback
            .as_ref()
            .is_some_and(|f| self.video.demand() & (1 << f.chain.rank) == 0)
        {
            self.feedback = None;
        }
        driver.cancel_stale_handoff();
        Ok(unavailable)
    }

    pub(in crate::participant) fn admit(
        &mut self,
        driver: &mut RtcDriver,
        scope: MediaScope,
        canonical_offset: Option<u32>,
    ) -> Result<Option<u8>, WriteError> {
        if self.video.demand() == 0 {
            return Ok(None);
        }
        let at = driver.clock().into_std();
        let policy = IndependentVideoPolicy {
            max_wire_bytes: MAX_CLIENT_RTP_BYTES,
            max_primary_wire_bytes: None,
            canonical_offset,
            scope,
        };
        match driver
            .rtc
            .admit_independent_video(at, &mut self.video, policy, recovery(at))
        {
            Ok(Some(batch)) => {
                self.assembly.set_demand(self.video.demand());
                driver.state.wake();
                let unit = batch.unit;
                self.assembly.committed(unit);
                if unit.picture.distance.is_none() {
                    let rank = unit.picture.slot;
                    self.feedback = Some(Feedback {
                        chain: PictureChain {
                            rank,
                            entry: unit.first,
                        },
                        first_sequence: batch.first_sequence,
                        latest: unit.first,
                    });
                    Ok(Some(rank))
                } else {
                    if let Some(feedback) = &mut self.feedback {
                        feedback.latest = unit.first;
                    }
                    Ok(None)
                }
            }
            Ok(None) | Err(WriteError::WouldBlock) => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub(in crate::participant) fn deadline(&self) -> Option<Instant> {
        self.video
            .deadline()
            .into_iter()
            .chain(self.assembly.deadline())
            .min()
            .map(Instant::from_std)
    }
}
