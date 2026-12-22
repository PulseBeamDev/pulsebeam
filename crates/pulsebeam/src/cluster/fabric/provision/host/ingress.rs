//! Only the member driver mutates routing. An endpoint can offer immutable
//! originals, never choose a router or registration on a per-packet basis.
use super::{Error, Event, Host, Id, Input, OwnedPacket, PublicationId, PublisherCutoff};
use crate::cluster::fabric::{
    Budget,
    demand::Installations,
    routing::{PublisherPicture, PublishingEdge},
};
use pulsebeam_core::fabric::Profile;
use pulsebeam_runtime::{sync::mpsc, time::Instant};
use std::cell::Cell;

#[allow(
    clippy::disallowed_types,
    reason = "one shared immutable grant per publisher, not per packet"
)]
type SharedOrigin = std::sync::Arc<Origin>;

pub const MAX_AGE: std::time::Duration = std::time::Duration::from_millis(120);

pub trait OriginAuthority: PublishingEdge + Send + Sync + 'static {
    fn can_publish(&self, publication: PublicationId, profile: Profile) -> bool;
    fn accepts_image(&self, _: &OwnedPacket) -> bool {
        true
    }
}

struct Origin {
    local: u64,
    publisher: PublisherCutoff,
    profile: Profile,
    authority: Box<dyn OriginAuthority>,
}

impl PublishingEdge for Origin {
    fn publisher_picture(&self, command: PublisherPicture) -> bool {
        command.is_live()
            && self.publisher.is_live()
            && self.publisher.publication() == command.publication()
            && self
                .authority
                .can_publish(command.publication(), self.profile)
            && self.authority.publisher_picture(command)
    }
}

struct Pending {
    frontier: u64,
    origin: SharedOrigin,
    image: OwnedPacket,
    arrival: Instant,
}

impl Pending {
    fn current(&self) -> bool {
        let now = Instant::now();
        now >= self.arrival
            && now.duration_since(self.arrival) < MAX_AGE
            && self.origin.publisher.is_live()
            && self.image.header().profile == self.origin.profile
            && self
                .origin
                .authority
                .can_publish(self.origin.publisher.publication(), self.origin.profile)
            && self.origin.authority.accepts_image(&self.image)
    }
}

pub struct Ingress {
    installations: Installations,
    origin: SharedOrigin,
    budget: Budget,
    sender: mpsc::Sender<Pending>,
}

#[derive(Debug, Eq, PartialEq)]
pub enum Refusal {
    Inactive,
    Invalid(pulsebeam_core::fabric::WireError),
    Full,
}

impl Ingress {
    pub fn registration(&self) -> &PublisherCutoff {
        &self.origin.publisher
    }

    /// A complete application datagram, not an inner RTP fragment.
    /// The routing owner stamps its own clock after admission.
    pub fn offer_datagram(
        &self,
        position: pulsebeam_core::fabric::canonical::Position,
        payload: &[u8],
        arrival: Instant,
    ) -> Result<(), Refusal> {
        use pulsebeam_core::fabric::{
            Profile,
            canonical::{Dependencies, Original},
        };
        let packet = Original {
            position,
            profile: Profile::Opaque,
            marker: true,
            timestamp: 0,
            dd: Dependencies::NONE,
            payload,
        };
        self.budget
            .packet_len(packet, false)
            .map_err(Refusal::Invalid)?;
        self.offer(packet.copy_packet().map_err(Refusal::Invalid)?, arrival)
    }

    pub fn offer(&self, image: OwnedPacket, arrival: Instant) -> Result<(), Refusal> {
        let pending = Pending {
            frontier: self.installations.current(),
            origin: self.origin.clone(),
            image,
            arrival,
        };
        if !pending.current() {
            return Err(Refusal::Inactive);
        }
        let original = pending.image.original().map_err(Refusal::Invalid)?;
        self.budget
            .packet_len(original, false)
            .map_err(Refusal::Invalid)?;
        self.sender.try_send(pending).map_err(|err| match err {
            mpsc::error::TrySendError::Full(_) => Refusal::Full,
            mpsc::error::TrySendError::Closed(_) => Refusal::Inactive,
        })
    }
}

pub(super) struct Queue {
    pub(super) installations: Installations,
    budget: Budget,
    sender: mpsc::Sender<Pending>,
    receiver: Cell<Option<mpsc::Receiver<Pending>>>,
}

impl Queue {
    pub(super) fn new(budget: Budget, declarations: usize) -> Self {
        let (sender, receiver) = mpsc::channel(declarations.saturating_mul(8).min(4096));
        Self {
            installations: Installations::default(),
            budget,
            sender,
            receiver: Cell::new(Some(receiver)),
        }
    }
}

impl Host {
    /// Capture the exact installation before dispatching callbacks. A nested
    /// withdrawal or republication must not transfer this worker to a new owner.
    pub fn publish(
        &self,
        local: Id,
        input: Input<'_>,
        authority: impl OriginAuthority,
        mut emit: impl FnMut(u64, Event<'_>),
    ) -> Result<Ingress, Error> {
        let Input::Publish { id, profile, .. } = input else {
            return Err(Error::UnexpectedRecord);
        };
        if self.ingress.sender.is_closed() || !authority.can_publish(id, profile) {
            return Err(Error::PublisherDenied);
        }
        let local = local.0.get();
        let (updates, origin) = {
            let mut router = self.owner(local)?.borrow_mut();
            let updates = router.submit(input)?;
            let declarations = router.declarations();
            let publisher = declarations.publisher(id).ok_or(Error::PublisherDenied)?;
            let origin = SharedOrigin::new(Origin {
                local,
                publisher,
                profile,
                authority: Box::new(authority),
            });
            declarations
                .attach_feedback(id, SharedOrigin::downgrade(&origin))
                .ok_or(Error::PublisherDenied)?;
            (updates, origin)
        };
        self.drain(local, updates, &mut emit)?;
        Ok(Ingress {
            installations: self.ingress.installations.clone(),
            origin,
            budget: self.ingress.budget,
            sender: self.ingress.sender.clone(),
        })
    }

    pub(super) fn drive_ingress(
        &self,
        mut emit: impl FnMut(u64, Event<'_>),
    ) -> anyhow::Result<impl Future<Output = anyhow::Result<()>>> {
        let mut receiver = self
            .ingress
            .receiver
            .take()
            .ok_or_else(|| anyhow::anyhow!("Fabric ingress already started"))?;
        Ok(async move {
            while let Some(pending) = receiver.recv().await {
                if pending.current() {
                    let origin = &pending.origin;
                    if let Err(error) = self.originate_at(
                        pending.frontier,
                        origin.local,
                        &origin.publisher,
                        &pending.image,
                        &mut emit,
                    ) {
                        emit(origin.local, Event::Failure(error));
                    }
                }
            }
            anyhow::bail!("Fabric ingress stopped")
        })
    }
}
