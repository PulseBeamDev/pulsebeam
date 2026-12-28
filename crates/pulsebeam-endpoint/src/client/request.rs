//! Reconcile exact resource revisions against the installed carrier table.
use super::native::replay::Refusal;
use pulsebeam_proto::{
    native::{AppliedProfiles, ProfileTable, ResourceCarrier},
    state::{self as wire, datagram},
};
use std::num::{NonZeroU64, NonZeroUsize};

#[derive(Debug)]
pub struct InvalidProfiles;
pub struct DatagramResources {
    pub generation: NonZeroU64,
    pub profiles: AppliedProfiles,
}

impl DatagramResources {
    pub fn native(
        generation: NonZeroU64,
        profiles: &ProfileTable,
    ) -> Result<Self, InvalidProfiles> {
        let budget =
            NonZeroUsize::new(pulsebeam_core::fabric::MAX_GCM_RTP_BYTES).ok_or(InvalidProfiles)?;
        let profiles = AppliedProfiles::new(
            ResourceCarrier::Native,
            profiles
                .iter()
                .cloned()
                .map(|profile| (profile, budget))
                .collect(),
        )
        .map_err(|_| InvalidProfiles)?;
        Ok(Self {
            generation,
            profiles,
        })
    }

    pub fn web(
        bootstrap: &pulsebeam_proto::native::WebResourceBootstrap,
    ) -> Result<Self, InvalidProfiles> {
        let profiles = bootstrap.applied_profiles().map_err(|_| InvalidProfiles)?;
        Ok(Self {
            generation: bootstrap.generation,
            profiles,
        })
    }
}

pub(super) fn transport(spec: &wire::ResourceSpec) -> Option<&wire::track_binding::Transport> {
    use wire::{publication_spec::Kind, resource_spec::Declaration};
    let binding = match spec.declaration.as_ref()? {
        Declaration::Publication(publication) => match publication.kind.as_ref()? {
            Kind::Audio(audio) => audio.binding.as_ref()?,
            Kind::Video(video) => video.binding.as_ref()?,
            Kind::Data(data) => data.binding.as_ref()?,
        },
        Declaration::Subscription(subscription) => subscription.binding.as_ref()?,
        _ => return None,
    };
    binding.transport.as_ref()
}

pub fn resolve(
    profiles: &AppliedProfiles,
    request: &wire::ResourceRequest,
    binding: Option<&wire::ResourceSpec>,
) -> Result<wire::ResourceSpec, wire::FailureCode> {
    let carrier = profiles.carrier();
    use wire::{FailureCode::InvalidConfiguration as Invalid, control_intent::Action};
    let intent = request.intent.as_ref().ok_or(Invalid)?;
    if let Some(Action::Selector(selector)) = &intent.action {
        if carrier != ResourceCarrier::Web {
            return Err(Invalid);
        }
        return Ok(wire::ResourceSpec {
            declaration: Some(wire::resource_spec::Declaration::SubscriptionSelector(
                selector.spec.clone().ok_or(Invalid)?,
            )),
            settings: Some(wire::ResourceSettings {
                enabled: selector.enabled,
                receive: None,
            }),
        });
    }
    let named = match intent.action.as_ref() {
        Some(Action::Publication(value)) => value.binding_id,
        Some(Action::Subscription(value)) => value.binding_id,
        _ => None,
    };
    let (profile, budget) = profiles.resolve(request).map_err(|_| Invalid)?;

    let installed = match (named, binding) {
        (None, None) => None,
        (Some(id), Some(spec)) if intent.resource == id && request.attachment.is_none() => {
            Some(transport(spec).ok_or(Invalid)?)
        }
        _ => return Err(Invalid),
    };
    match carrier {
        ResourceCarrier::Native => {
            super::native::rtp::attach(profile, intent, request.attachment.as_ref(), installed)
        }
        ResourceCarrier::Web => super::webrtc::rtp::attach(
            profile,
            budget,
            intent,
            request.attachment.as_ref(),
            installed,
        ),
    }
}

pub fn refusal(
    generation: NonZeroU64,
    resource: u64,
    revision: u64,
    refusal: Refusal,
) -> Option<Vec<u8>> {
    use wire::resource_refusal::Reason;
    let reason = match refusal {
        Refusal::Stale => Reason::Stale,
        Refusal::Changed => Reason::Changed,
        Refusal::Capacity => Reason::Capacity,
        Refusal::Generation | Refusal::Structure | Refusal::Settling => {
            return None;
        }
    };
    let refusal = wire::ResourceRefusal {
        generation: generation.get(),
        resource,
        revision,
        reason: reason.into(),
    };

    datagram::encode_resource_refusal(&refusal, datagram::MAX_CONTROL_BYTES).ok()
}
