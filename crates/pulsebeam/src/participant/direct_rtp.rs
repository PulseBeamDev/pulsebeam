use std::{
    collections::BTreeMap,
    num::NonZeroU64,
    task::{Context, Waker},
};

use pulsebeam_core::dd::output::Mode;
use pulsebeam_rtc::MediaScope;
use pulsebeam_runtime::time::Instant;

use crate::{
    entity::PublicationKey,
    fabric::{Delivery, InstallReport, InstallState, Match, Sink, Subscriber},
    media::Mid,
    rtp::fabric_egress::{AdmissionError, OutputEvidence},
};

mod selected;
pub(super) use selected::Selector;

pub(super) struct Inbox {
    pub(super) sink: Sink,
    subscriber: Subscriber,
    bindings: BTreeMap<NonZeroU64, Binding>,
    held: Option<Delivery>,
    pictures: BTreeMap<Mid, selected::Picture>,
    wake: Waker,
}

pub(super) struct Binding {
    pub(super) authority: Match,
    pub(super) output: Output,
    pub(super) reported: bool,
}

pub(super) enum Output {
    Media {
        mid: Mid,
        dependency_descriptors: bool,
        selected: Option<Selector>,
    },
    Data(pulsebeam_rtc::RtpDataChannel),
}

impl Output {
    fn encoding(&self) -> Option<crate::route::fabric::RtpSourceEncoding> {
        match self {
            Self::Media { selected, .. } => selected.as_ref().map(|selector| selector.encoding),
            Self::Data(_) => None,
        }
    }
}

impl Inbox {
    pub(super) fn new(sink: Sink, subscriber: Subscriber, wake: Waker) -> Self {
        Self {
            sink,
            subscriber,
            bindings: BTreeMap::new(),
            held: None,
            pictures: BTreeMap::new(),
            wake,
        }
    }

    pub(super) fn grant_match(
        &self,
        grant: &crate::route::fabric::subscriber::Subscriber,
    ) -> Option<Match> {
        self.bindings
            .values()
            .find(|binding| binding.authority.grant().same_grant(grant))
            .map(|binding| binding.authority.clone())
    }

    pub(super) fn binding(
        &self,
        publication: PublicationKey,
        receiver: Option<u64>,
        encoding: Option<crate::route::fabric::RtpSourceEncoding>,
    ) -> Option<&Binding> {
        self.bindings.values().find(|binding| {
            let grant = binding.authority.grant();
            grant.publication() == publication
                && grant.target().receiver == receiver
                && binding.output.encoding() == encoding
        })
    }

    pub(super) fn install(&mut self, binding: Binding) {
        self.bindings.insert(binding.authority.id(), binding);
    }

    pub(super) fn take_install_reports(&mut self) -> impl Iterator<Item = InstallReport> + '_ {
        self.bindings.values_mut().filter_map(|binding| {
            let state = binding.authority.install_state();
            if binding.reported || state == InstallState::Pending {
                return None;
            }
            binding.reported = true;
            Some(InstallReport {
                authority: binding.authority.clone(),
                state,
            })
        })
    }

    pub(super) fn revoke(&mut self, id: NonZeroU64) -> Option<(MediaScope, Output)> {
        let binding = self.bindings.remove(&id)?;
        binding.authority.revoke();
        self.held.take_if(|held| held.authority.id() == id);
        if let Output::Media { mid, .. } = &binding.output
            && self
                .pictures
                .get(mid)
                .is_some_and(|picture| picture.authority == id)
        {
            self.pictures.remove(mid);
        }
        Some((scope(id), binding.output))
    }

    pub(super) fn authority(&self, scope: MediaScope) -> Option<&Match> {
        self.bindings
            .get(&direct_id(scope)?)
            .map(|binding| &binding.authority)
    }

    pub(super) fn drain(
        &mut self,
        now: Instant,
        unix_now: u64,
        owner: &mut super::Connection,
    ) -> Option<Instant> {
        self.pictures.retain(|_, picture| now < picture.expires);
        for _ in 0..8 {
            let Some(delivery) = self.held.take().or_else(|| self.subscriber.try_receive()) else {
                break;
            };
            let Some(binding) = self.bindings.get_mut(&delivery.authority.id()) else {
                continue;
            };
            let Some(expires) = delivery.packet.live_deadline() else {
                continue;
            };
            if now >= expires
                || !delivery.authority.is_live_at(unix_now)
                || !owner.direct_native_rtp_active(&delivery.authority)
            {
                continue;
            }
            // Another worker can publish after this endpoint turn sampled its clock.
            if now < delivery.packet.arrival {
                let arrival = delivery.packet.arrival;
                self.held = Some(delivery);
                return Some(
                    self.picture_deadline()
                        .map_or(arrival, |due| arrival.min(due)),
                );
            }
            let (mid, dependency_descriptors, selected) = match &mut binding.output {
                Output::Media {
                    mid,
                    dependency_descriptors,
                    selected,
                } => (*mid, *dependency_descriptors, selected),
                Output::Data(writer) => {
                    owner.write_direct_rtp_data(*writer, &delivery.packet.image);
                    continue;
                }
            };
            if let Some(selector) = selected {
                selected::deliver(
                    owner,
                    (mid, &binding.authority),
                    selector,
                    &mut self.pictures,
                    delivery,
                    now,
                    unix_now,
                );
                continue;
            }
            let dd = if dependency_descriptors {
                if delivery
                    .dd
                    .as_ref()
                    .is_some_and(|dd| dd.proof.is_contradicted())
                {
                    continue;
                }
                delivery
                    .dd
                    .as_ref()
                    .map(|dd| (dd.frame, dd.qualified.clone()))
            } else {
                None
            };
            let image = delivery.packet.image.as_view();
            let position = delivery.packet.position;
            let output = OutputEvidence {
                mode: Mode::Whole,
                entry: false,
                reset_after: None,
                dd,
                output_position: position,
                marker: image.header().marker,
                ingress: None,
                capture: None,
            };
            if matches!(
                owner.queue_bound_fabric_rtp(
                    mid,
                    scope(delivery.authority.id()),
                    (position, &image, output),
                    None,
                    now,
                ),
                Err(AdmissionError::Rtc(pulsebeam_rtc::WriteError::WouldBlock))
            ) {
                self.held = Some(delivery);
                return Some(
                    self.picture_deadline()
                        .map_or(expires, |deadline| expires.min(deadline)),
                );
            }
        }
        let deadline = self.picture_deadline();
        let mut ready = std::pin::pin!(self.subscriber.readable());
        use std::future::Future;
        if matches!(
            ready.as_mut().poll(&mut Context::from_waker(&self.wake)),
            std::task::Poll::Ready(true)
        ) {
            self.wake.wake_by_ref();
        }
        deadline
    }

    fn picture_deadline(&self) -> Option<Instant> {
        self.pictures.values().map(|picture| picture.expires).min()
    }
}

fn scope(id: NonZeroU64) -> MediaScope {
    MediaScope::new(std::num::NonZeroU128::from(id))
}

fn direct_id(scope: MediaScope) -> Option<NonZeroU64> {
    u64::try_from(scope.owner().get())
        .ok()
        .and_then(NonZeroU64::new)
}
