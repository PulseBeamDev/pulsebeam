//! One Appendix D serializer for the immutable ordered primaries of a Native publication.

use super::{
    Connection, InstalledSources, Instant, NativeRtp, PublicationKey, PublicationLifetime,
    RtpIngress, track,
};
use crate::{
    clock::reference::MediaClock,
    fabric::{FabricRefresh, MAX_AGE, PicturePublisher},
    media::Rid,
    rtp::publisher_clock::{PictureReport, picture_report},
};
use pulsebeam_core::{
    fabric::canonical::Budget,
    media::independent::{Rejection, ingress::Refused},
};
use pulsebeam_endpoint::client::ingress::RtpSourceEncoding;
use pulsebeam_endpoint::client::native::PublicationProfile;
use pulsebeam_rtc::{AuthenticatedRtp, IndependentVideoSource, PictureRequest, SenderReport};

struct Rank {
    source: IndependentVideoSource,
    report: Option<PictureReport>,
    paired: bool,
    invalidated_at: Option<std::time::Instant>,
    pli: Option<FabricRefresh>,
}

impl Rank {
    fn live_report(&self, now: Instant) -> Option<PictureReport> {
        self.report
            .filter(|r| self.invalidated_at.is_none() && r.evidence.expires > now.into_std())
    }
}

pub(super) struct Group {
    ranks: arrayvec::ArrayVec<Rank, { track::MAX_SIMULCAST_LAYERS }>,
    publisher: PicturePublisher,
}

impl Connection {
    pub(in crate::participant::core) fn install_picture_ingress(
        &mut self,
        publication: PublicationKey,
        lifetime: PublicationLifetime,
    ) -> Option<(track::TrackMeta, InstalledSources)> {
        let source = self.fabric_publication(publication, lifetime)?;
        let PublicationProfile::Pictures(row) = source.profile else {
            return None;
        };
        let description = source.binding.description();
        if source.pictures.is_some()
            || description.rtcp.cname.is_empty()
            || !(1..=3).contains(&description.encodings.len())
        {
            return None;
        }
        let mut ranks = arrayvec::ArrayVec::new();
        for rank in 0..description.encodings.len() {
            let binding = self.fabric_encoding_binding(source, rank)?;
            // Native declarations constrain the codec profile and level, not
            // the renderer's viewport. Each output checks its own dimensions.
            let input = IndependentVideoSource::new(binding, u16::MAX, u16::MAX)?;
            if input.codec().profile() != row {
                return None;
            }
            let binding = input.binding();
            let pli = if binding.primary_codec.feedback.pli {
                Some(FabricRefresh::new(binding.primary_ssrc.try_into().ok()?))
            } else {
                None
            };
            ranks
                .try_push(Rank {
                    source: input,
                    report: None,
                    paired: false,
                    invalidated_at: None,
                    pli,
                })
                .ok()?;
        }
        let first = &ranks.first()?.source;
        let codec = first.codec();
        let binding = first.binding();
        // The lifecycle key must match a configured layer even when that
        // layer is paused. It is not the timeline origin or a route per rank.
        let encoding = RtpSourceEncoding {
            primary: binding.primary_ssrc.into(),
            rid: binding.rid.map(Rid::new).transpose().ok()?,
            payload_type: binding.primary_codec.payload_type.into(),
        };
        let meta = source.track.meta().clone();
        let port = self.publication_owner(source.authority.guard())?;
        let actor = self
            .fabric
            .as_ref()?
            .publication_actor(publication, Some(port))?;
        let publisher = PicturePublisher::new(
            &actor,
            codec,
            [None; 3].get(..ranks.len())?,
            RtpIngress::local_limits()?,
            Budget::MAX,
            self.wake.clone(),
        )?;
        let mut installed = InstalledSources::new();
        installed
            .try_push((encoding, publisher.source().clone()))
            .ok()?;
        let native = &mut self.native_rtp;
        let reference = native.tracks.get(publication.as_bytes())?;
        let source = native.publications.get_mut(reference)?;
        source.track.stats()?.seed_paused(
            source
                .binding
                .description()
                .encodings
                .iter()
                .filter(|encoding| !encoding.active)
                .map(|encoding| track::SourceEncoding::Ssrc(encoding.primary.into())),
        );
        source.pictures = Some(Box::new(Group { ranks, publisher }));
        Some((meta, installed))
    }
}

impl NativeRtp {
    pub(in crate::participant::core) fn retire_pictures(
        &mut self,
        publication: PublicationKey,
        lifetime: PublicationLifetime,
    ) {
        if let Some(&reference) = self.tracks.get(publication.as_bytes())
            && let Some(source) = self.publications.get(&reference)
            && source.track.id() == publication
            && source.lifetime == Some(lifetime)
            && matches!(source.profile, PublicationProfile::Pictures(_))
        {
            self.detach(reference);
        }
    }

    fn picture_group(&mut self, primary: u32) -> Option<(&mut Group, u8)> {
        let reference = self.ssrcs.get(&primary)?;
        let source = self.publications.get_mut(reference)?;
        let group = source.pictures.as_deref_mut()?;
        if !source.enabled
            || !source.demanded
            || source.retiring
            || !group.publisher.source().is_live()
        {
            return None;
        }
        let slot = group
            .ranks
            .iter()
            .position(|rank| rank.source.binding().primary_ssrc == primary)?;
        Some((group, slot.try_into().ok()?))
    }

    pub(in crate::participant::core) fn receive_picture(
        &mut self,
        now: Instant,
        packet: &AuthenticatedRtp<'_>,
        clock: Option<&mut MediaClock>,
    ) {
        let Some((group, slot)) = self.picture_group(packet.primary_ssrc) else {
            return;
        };
        if let Some(rank) = group.ranks.get(usize::from(slot))
            && let Some(deadline) = packet.arrival.checked_add(MAX_AGE)
            && let Ok(Some(input)) = rank.source.receive(packet, deadline)
            && group
                .publisher
                .input
                .admit(slot, now.into_std(), input)
                .is_ok()
        {
            group.release(slot, now, clock);
        }
    }

    pub(in crate::participant::core) fn picture_report(
        &mut self,
        now: Instant,
        report: SenderReport,
    ) -> bool {
        let Some((group, slot)) = self.picture_group(report.ssrc) else {
            return false;
        };
        let peer = group.ranks.iter().find_map(|rank| rank.report);
        let Some(rank) = group.ranks.get_mut(usize::from(slot)) else {
            return false;
        };
        if rank.invalidated_at.is_some_and(|cut| report.arrival <= cut) {
            return true;
        }
        match picture_report(now, report, rank.report, peer) {
            Ok(anchor) => {
                rank.report = Some(anchor);
                rank.invalidated_at = None;
                group.align(now);
            }
            Err(pulsebeam_clock::Error::Stale) => {}
            Err(_) => {
                // Retain the last coordinate as a replay and drift check only.
                rank.invalidated_at = Some(report.arrival);
                group.publisher.input.withdraw_alignment(slot);
            }
        }
        true
    }
}

impl Connection {
    pub(in crate::participant::core) fn poll_pictures(&mut self, now: Instant) -> Option<Instant> {
        let transport = &mut self.transport;
        let native = &mut self.native_rtp;
        let mut deadline = None;
        let unix_now = crate::clock::unix_now();
        for reference in &native.active {
            let Some(group) = native
                .publications
                .get_mut(reference)
                .and_then(|source| source.pictures.as_deref_mut())
            else {
                continue;
            };
            if !group.publisher.source().is_live() {
                continue;
            }
            for slot in 0..3 {
                if group.release(slot, now, self.media_clock.as_mut()) {
                    deadline = Some(now);
                }
                // No client RTT estimate is available. Consume suppressed
                // indications now, never replay them when the interval ends.
                let Some(rank) = group.ranks.get_mut(usize::from(slot)) else {
                    continue;
                };
                let feedback = &mut group.publisher.feedback;
                let loss = feedback.take_at(slot, PictureRequest::Pli, unix_now, || false);
                let command = feedback.take_at(slot, PictureRequest::Fir, unix_now, || false);
                let local = group.publisher.input.take_picture_loss(slot);
                if !group.publisher.source().is_live() {
                    break;
                }
                if (local || loss)
                    && let Some(pli) = rank.pli.as_mut()
                    && pli.request_with_interval(
                        now,
                        std::time::Duration::from_secs(1),
                        |primary| transport.request_fabric_refresh(primary),
                    )
                {
                    deadline = Some(now);
                }
                if command && transport.request_full_intra(now, rank.source.binding().primary_ssrc)
                {
                    deadline = Some(now);
                }
            }
            if let Some(at) = group.publisher.input.deadline() {
                let at = Instant::from_std(at);
                deadline = Some(deadline.map_or(at, |d| d.min(at)));
            }
        }
        deadline
    }
}

impl Group {
    pub(super) fn pause(&mut self) {
        self.publisher.pause();
    }

    fn release(&mut self, slot: u8, now: Instant, clock: Option<&mut MediaClock>) -> bool {
        if self.ranks.get(usize::from(slot)).is_none() {
            return false;
        }
        let starting = self.publisher.input.origin_slot().is_none();
        match self
            .publisher
            .publish_ready(slot, now, || clock?.video_rtp(now))
        {
            Ok(true) => {
                if starting {
                    self.align(now);
                }
                true
            }
            Ok(false) | Err(Refused::Publication(Rejection::AwaitAlignment)) => false,
            Err(_) => self.publisher.source().is_live(),
        }
    }

    fn align(&mut self, now: Instant) {
        let Some(origin) = self.publisher.input.origin_slot() else {
            return;
        };
        let Some(reference) = self
            .ranks
            .get(usize::from(origin))
            .and_then(|rank| rank.live_report(now))
        else {
            return;
        };
        for (slot, rank) in (0u8..).zip(&mut self.ranks) {
            if slot == origin {
                continue;
            }
            let Some(candidate) = rank.live_report(now) else {
                continue;
            };
            if !reference.plausible_with(candidate) {
                // Before the first pair neither the candidate's epoch nor
                // its offset is established. Allow a corrected startup SR.
                if !rank.paired {
                    rank.report = None;
                }
                self.publisher.input.withdraw_alignment(slot);
                continue;
            }
            // One millisecond at 90 kHz. Never change a committed offset.
            if self
                .publisher
                .input
                .align(
                    now.into_std(),
                    (origin, reference.evidence),
                    (slot, candidate.evidence),
                    90,
                )
                .is_ok()
            {
                rank.paired = true;
            }
        }
    }
}
