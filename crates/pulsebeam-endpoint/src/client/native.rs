use pulsebeam_core::identity::TrackKind;
use pulsebeam_proto::state as wire;

pub mod association;
pub mod handler;
pub mod handoff;
pub mod operation;
pub mod replay;
pub mod rtp;
use pulsebeam_app::{Component, SubscriptionSelector};
pub fn selector(
    spec: &pulsebeam_proto::state::SubscriptionSelectorSpec,
) -> Option<SubscriptionSelector> {
    fn parse<T>(value: Option<&str>) -> Option<Component<T>>
    where
        T: std::str::FromStr,
    {
        match value {
            Some(value) => value.parse().ok().map(Component::Literal),
            None => Some(Component::Any),
        }
    }
    Some(SubscriptionSelector {
        project: parse(spec.project_id.as_deref())?,
        room: parse(spec.room.as_deref())?,
        participant: parse(spec.participant_id.as_deref())?,
        kind: match spec.kind {
            Some(kind) => Component::Literal(track_kind(kind)?),
            None => Component::Any,
        },
        track: parse(spec.track_id.as_deref())?,
    })
}

pub fn track_kind(kind: i32) -> Option<TrackKind> {
    match wire::TrackKind::try_from(kind).ok()? {
        wire::TrackKind::Audio => Some(TrackKind::Audio),
        wire::TrackKind::Video => Some(TrackKind::Video),
        wire::TrackKind::Data => Some(TrackKind::Data),
        wire::TrackKind::Unspecified => None,
    }
}

pub fn failure(code: wire::FailureCode) -> wire::Failure {
    wire::Failure {
        code: code as i32,
        diagnostic: String::new(),
    }
}
use crate::client::policy::{
    PublicationExecution, ReceiverExecution, ReceiverRtpConfiguration, VideoPolicy,
};
use crate::client::track::Track;
use pulsebeam_core::identity::{PublicationKey, TrackId};

use pulsebeam_rtc::{CompiledRtpBinding, MediaKind};

use crate::client::rtp::admission::policy;
mod session;
pub use session::page;

use pulsebeam_app::policy::ResourcePermissions;

pub use session::track_descriptor;
pub use session::{
    ExecutionAction, ExecutionCommand, InputError, NativeSession, OutputError, Preparation,
};

pub struct ReceiverTarget {
    pub source: PublicationKey,
    pub source_room: String,
}

pub enum PreparedResource {
    Publication(Publication, pulsebeam_app::owner::Binding),
    Receiver(ReceiverPreparation),
}

pub enum ResourceExecution {
    Publication(Box<PublicationExecution>),
    Receiver(ReceiverExecution),
}

impl From<crate::client::policy::ExecutionFailureKind> for wire::FailureCode {
    fn from(kind: crate::client::policy::ExecutionFailureKind) -> Self {
        use crate::client::policy::ExecutionFailureKind;
        match kind {
            ExecutionFailureKind::Invalid => Self::InvalidConfiguration,
            ExecutionFailureKind::Unsupported => Self::Unsupported,
            ExecutionFailureKind::Conflict => Self::Incompatible,
            ExecutionFailureKind::Capacity => Self::CapacityExceeded,
            ExecutionFailureKind::Internal => Self::InternalFailure,
            ExecutionFailureKind::Retired => Self::ResourceGone,
        }
    }
}

fn execution_failure(error: crate::client::policy::ExecutionFailure) -> wire::Failure {
    use crate::client::policy::ExecutionFailureContext;
    wire::Failure {
        diagnostic: match error.context {
            None => "",
            Some(ExecutionFailureContext::PrepareReceiver) => {
                "native receiver transport preparation failed"
            }
            Some(ExecutionFailureContext::ReceiverVideoSlot) => {
                "native receiver MID already has a video output"
            }
            Some(ExecutionFailureContext::InstallReceiver) => {
                "native receiver transport installation failed"
            }
        }
        .to_owned(),
        ..failure(error.kind.into())
    }
}

pub struct ExecutionDeferral {
    pub work: Preparation,
    pub retained_sequence: Option<u64>,
}

pub struct ExecutionCompletion {
    pub work: Preparation,
    pub result: Result<ResourceExecution, crate::client::policy::ExecutionFailure>,
    pub released: bool,
    pub unix_now: u64,
}

enum ExecutionDisposition {
    Accepted,
    Rejected,
    Deferred,
}

pub enum ReceiverPreparation {
    Waiting(PublicationKey),
    Ready(Box<Receiver>),
    Policy(ReceiverPolicy),
}

pub struct Receiver {
    pub lifetime: crate::client::track::PublicationLifetime,
    pub source_room: crate::client::track::ProjectRoomKey,
    pub source: Track,
    pub source_id: String,
    pub transport: ReceiveTransport,
    pub policy: ReceiverPolicy,
}

pub enum ReceiveTransport {
    FabricData(Box<FabricDataReceiver>),
    Rtp(Box<ReceiverRtpConfiguration>),
}

pub struct FabricDataReceiver {
    pub parameters: pulsebeam_proto::data_endpoint::SctpRtpScope,
    pub incarnation: Option<std::num::NonZeroU64>,
}

pub struct ReceiverPolicy {
    pub enabled: bool,
    pub video: Option<VideoPolicy>,
}

impl ReceiverPolicy {
    pub fn decode_target(&self) -> Option<pulsebeam_core::dd::evidence::DecodeTarget> {
        self.video?.exact_target
    }
}

pub fn receiver_target(spec: &wire::ResourceSpec) -> Result<ReceiverTarget, wire::FailureCode> {
    let Some(wire::resource_spec::Declaration::Subscription(subscription)) = &spec.declaration
    else {
        return Err(wire::FailureCode::Unsupported);
    };
    let kind = track_kind(subscription.kind).ok_or(wire::FailureCode::Unsupported)?;
    let id = subscription
        .publication_id
        .parse()
        .map_err(|_| wire::FailureCode::InvalidConfiguration)?;
    let source = PublicationKey::new(kind, id);
    if kind == TrackKind::Data
        && !wire::validation::is_opaque_rtp(subscription.binding.as_ref())
        && !matches!(
            subscription
                .binding
                .as_ref()
                .and_then(|binding| binding.transport.as_ref()),
            Some(wire::track_binding::Transport::Sctp(_))
        )
    {
        return Err(wire::FailureCode::Unsupported);
    }
    Ok(ReceiverTarget {
        source,
        source_room: subscription.source_room.clone(),
    })
}

fn receiver(
    spec: &wire::ResourceSpec,
    source: &Track,
    track: &wire::Track,
    rtp: Option<crate::client::rtp::admission::Admission<'_>>,
    web: bool,
) -> Result<(ReceiveTransport, ReceiverPolicy), wire::FailureCode> {
    let Some(wire::resource_spec::Declaration::Subscription(subscription)) = &spec.declaration
    else {
        return Err(wire::FailureCode::InvalidConfiguration);
    };
    let transport = match (
        &track.kind,
        subscription
            .binding
            .as_ref()
            .and_then(|binding| binding.transport.as_ref()),
    ) {
        (
            Some(wire::track::Kind::Data(data)),
            Some(wire::track_binding::Transport::Sctp(parameters)),
        ) if subscription.kind == wire::TrackKind::Data as i32 => {
            if parameters.clock_rate != data.clock_rate {
                return Err(wire::FailureCode::Incompatible);
            }
            let parameters = parameters
                .rtp_scope()
                .ok_or(wire::FailureCode::InvalidConfiguration)?;
            if data
                .portable_bytes
                .is_none_or(|limit| limit > u32::from(parameters.plaintext_bytes))
            {
                return Err(wire::FailureCode::Incompatible);
            }
            let incarnation = match source.fabric_data_source() {
                Some(source) if web => Some(source),
                None => None,
                _ => return Err(wire::FailureCode::Incompatible),
            };
            Ok(ReceiveTransport::FabricData(Box::new(FabricDataReceiver {
                parameters,
                incarnation,
            })))
        }
        (
            Some(
                wire::track::Kind::Audio(_)
                | wire::track::Kind::Video(_)
                | wire::track::Kind::Data(_),
            ),
            Some(wire::track_binding::Transport::Rtp(_)),
        ) => {
            let rtp = rtp.ok_or(wire::FailureCode::Unsupported)?;
            Ok(ReceiveTransport::Rtp(Box::new(policy::receiver(
                spec, source, rtp,
            )?)))
        }
        _ => Err(wire::FailureCode::Incompatible),
    }?;
    let video = match &transport {
        ReceiveTransport::Rtp(rtp) => rtp.video,
        ReceiveTransport::FabricData(_) => {
            policy::receiver_settings(MediaKind::Data, spec, source.described())?
        }
    };
    Ok((
        transport,
        ReceiverPolicy {
            enabled: enabled(spec),
            video,
        },
    ))
}

fn enabled(spec: &wire::ResourceSpec) -> bool {
    spec.settings
        .as_ref()
        .is_some_and(|settings| settings.enabled == Some(true))
}

pub fn receiver_policy(
    spec: &wire::ResourceSpec,
    rtp: Option<MediaKind>,
    described: bool,
) -> Result<ReceiverPolicy, wire::FailureCode> {
    let video = policy::receiver_settings(rtp.unwrap_or(MediaKind::Data), spec, described)?;
    Ok(ReceiverPolicy {
        enabled: enabled(spec),
        video,
    })
}

pub struct DataPublication {
    pub track_id: TrackId,
    pub facts: wire::DataTrack,
    pub parameters: pulsebeam_proto::data_endpoint::SctpRtpScope,
    pub enabled: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PublicationProfile {
    Packets(pulsebeam_core::fabric::Profile),
    Pictures(pulsebeam_core::fabric::Profile),
}

pub struct RtpPublication {
    pub profile: PublicationProfile,
    pub track_id: TrackId,
    pub kind: TrackKind,
    pub binding: CompiledRtpBinding,
    pub format: Option<wire::CodecFormat>,
    pub opaque: Option<wire::DataTrack>,
    pub described: bool,
    pub enabled: bool,
}

pub enum Publication {
    Data(Box<DataPublication>),
    Rtp(Box<RtpPublication>),
}

impl Publication {
    fn execution_bytes(&self, costs: &ExecutionStorage, spec_bytes: usize) -> usize {
        match self {
            Self::Data(data) => (costs.data)(data.track_id.as_str(), data.facts.require_descriptor),
            Self::Rtp(rtp) => (costs.rtp)(spec_bytes, rtp.binding.description().encodings.len()),
        }
    }
}

fn publication(
    spec: &wire::ResourceSpec,
    rtp: Option<crate::client::rtp::admission::Admission<'_>>,
) -> Result<Option<Publication>, wire::FailureCode> {
    let Some(wire::resource_spec::Declaration::Publication(declaration)) = &spec.declaration else {
        return Ok(None);
    };
    let enabled = enabled(spec);
    let plan = match &declaration.kind {
        Some(wire::publication_spec::Kind::Data(data))
            if !wire::validation::is_opaque_rtp(data.binding.as_ref()) =>
        {
            let options = data.opaque.ok_or(wire::FailureCode::InvalidConfiguration)?;
            let Some(wire::track_binding::Transport::Sctp(parameters)) = data
                .binding
                .as_ref()
                .and_then(|binding| binding.transport.as_ref())
            else {
                return Err(wire::FailureCode::Unsupported);
            };
            let facts = options
                .admit_channel(parameters)
                .map_err(|_| wire::FailureCode::Unsupported)
                .and_then(policy::check_projection)?;
            let parameters = parameters
                .rtp_scope()
                .ok_or(wire::FailureCode::InvalidConfiguration)?;
            Publication::Data(Box::new(DataPublication {
                track_id: TrackId::new(&declaration.track_id)
                    .map_err(|_| wire::FailureCode::InvalidConfiguration)?,
                facts,
                parameters,
                enabled,
            }))
        }
        _ => {
            let rtp = rtp.ok_or(wire::FailureCode::Unsupported)?;
            Publication::Rtp(Box::new(policy::publication(spec, rtp, enabled)?))
        }
    };
    Ok(Some(plan))
}
pub struct SelectorPage {
    pub sources: Vec<(pulsebeam_app::Address, PublicationKey)>,
    pub next: Option<pulsebeam_app::Address>,
    pub empty_confirmed: bool,
}
/// The hosting worker charges its own concrete execution objects to the session budget.
pub struct ExecutionStorage {
    pub metadata: usize,
    pub data: fn(&str, bool) -> usize,
    pub rtp: fn(usize, usize) -> usize,
    pub receiver: fn(&str, &str, bool) -> usize,
}
#[cfg(any(test, feature = "test-utils"))]
pub mod fixture;
