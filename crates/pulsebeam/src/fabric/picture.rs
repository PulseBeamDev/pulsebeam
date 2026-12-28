//! Complete local Appendix D originals enter the publication ring together.
//! The actor spends its usual per-packet and per-branch budgets draining them.

use super::{
    Audience, Driver, Emission, Fanout, Frontier, Ingress, IngressSlot, Instant, MAX_AGE,
    MEDIA_RING, OwnedPacket, Packet, Publication, PublicationActor, Publisher, RefreshInbox,
    Source,
};
use pulsebeam_core::{
    fabric::{canonical::Budget, media_source::Limits},
    media::independent::{
        Codec, Rejection,
        ingress::{self, Refused},
    },
    rtp_window::Usage,
};

pub(crate) struct PicturePublisher {
    publisher: Publisher,
    pub(crate) input: ingress::Ingress,
    pub(crate) feedback: RefreshInbox,
}

pub(super) struct Batch {
    pub(super) slot: IngressSlot,
    arrival: Instant,
    packets: std::vec::IntoIter<OwnedPacket>,
}

impl Source {
    /// Local playback correspondence only. Imported RTP and rank-alignment
    /// reports cannot establish a relationship to this host's media clock.
    pub(crate) fn picture_clock_offset(&self) -> Option<u32> {
        self.0.picture_clock_offset.get().copied()
    }
}

impl PicturePublisher {
    pub(crate) fn new(
        actor: &PublicationActor,
        codec: Codec,
        starts: &[Option<u64>],
        limits: Limits,
        budget: Budget,
        wake: std::task::Waker,
    ) -> Option<Self> {
        let emission = Emission::pictures(codec.profile())?;
        let capacity = Usage {
            packets: MEDIA_RING.get(),
            bytes: MEDIA_RING.get().checked_mul(budget.bytes())?,
        };
        let input = ingress::Ingress::new(codec, budget, starts, limits, capacity, MAX_AGE)?;
        let (signal, feedback) = RefreshInbox::channels(
            wake,
            starts.len(),
            pulsebeam_rtc::PictureRequest::Fir,
            false,
            false,
        );
        let publisher = actor.create_publisher(
            emission,
            None,
            None,
            budget
                .bytes()
                .checked_sub(pulsebeam_core::fabric::SRTP_GCM_TAG_BYTES)?,
            Some(signal),
        )?;
        Some(Self {
            publisher,
            input,
            feedback,
        })
    }

    pub(crate) fn source(&self) -> &Source {
        self.publisher.origin()
    }

    pub(crate) fn pause(&mut self) {
        self.feedback.clear_requests();
        for slot in 0..3 {
            self.input.pause(slot);
        }
    }

    pub(crate) fn publish_ready(
        &mut self,
        slot: u8,
        now: Instant,
        canonical_video: impl FnOnce() -> Option<u32>,
    ) -> Result<bool, Refused> {
        let source = self.publisher.origin();
        if !source.is_live() {
            return Err(Refused::Stale);
        }
        let ready = self
            .input
            .poll_reserved(slot, now.into_std(), |count, expires| {
                let arrival = Instant::from_std(expires.checked_sub(MAX_AGE)?);
                Some((IngressSlot::reserve(source, count)?, arrival))
            });
        let (unit, (slot, arrival)) = match ready {
            Ok(Some(ready)) => ready,
            Ok(None) => return Ok(false),
            Err(error) => {
                if error == Refused::Publication(Rejection::Exhausted) {
                    self.publisher.fence();
                }
                return Err(error);
            }
        };
        // Correlate the first committed picture with a usable host clock
        // before releasing it to other workers. Never move that offset.
        if source.picture_clock_offset().is_none()
            && let Some(canonical) = canonical_video()
            && let Some(first) = unit.packets().first()
        {
            source
                .0
                .picture_clock_offset
                .get_or_init(|| first.header().timestamp.wrapping_sub(canonical));
        }
        // Every producer holds at least one credit per ring item. Failure
        // after reservation means this installation cannot continue.
        let batch = Batch {
            slot,
            arrival,
            packets: unit.into_packets().into_iter(),
        };
        if self
            .publisher
            .actor
            .lifecycle
            .ingress
            .try_send(Ingress::Picture(batch))
            .is_err()
        {
            self.publisher.fence();
            return Err(Refused::Stale);
        }
        Ok(true)
    }
}

impl Driver {
    pub(super) fn forward_picture(&mut self, mut batch: Batch, frontier: Frontier) {
        let source = &batch.slot.source;
        if !source.is_live() || Instant::now().saturating_duration_since(batch.arrival) >= MAX_AGE {
            return;
        }
        let Some(image) = batch.packets.next() else {
            return;
        };
        let position = image.header().position.get();
        let packet = Packet::local(image, position, batch.arrival).into();
        self.forward_fixed(source, packet, frontier, None);
        if batch.packets.len() != 0 {
            self.picture = Some((batch, frontier));
        }
    }

    // Local batches and imports already carry fixed rows. Filtering can
    // leave arbitrary N gaps; assembly belongs to each admitted output.
    pub(super) fn forward_fixed(
        &mut self,
        source: &Source,
        packet: super::SharedPacket,
        frontier: Frontier,
        audience: Option<Audience>,
    ) {
        let key = source.0.key;
        let publication = self
            .sources
            .entry(key)
            .or_insert_with(|| Publication::new(source.clone()));
        if publication.admitted.record(packet.position) {
            self.fanout = Some(Fanout {
                source: key,
                audience,
                selection: packet.selection(),
                packet,
                fills_hole: false,
                dd: None,
                frontier,
                through: 0,
                gap: false,
            });
        }
    }
}
