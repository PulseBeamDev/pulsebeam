//! RFC 307 resource control: one directional protobuf message per RTP payload.
//! The caller selects the direction from the control binding and supplies its
//! available RTP payload budget, after accounting for all carrier overhead.
//!
//! This wire profile uses ascending field numbers, minimal varints and no
//! implicit defaults on the wire. Unknown or duplicate fields, including
//! nested ones, are invalid. Extensions require explicit wire negotiation.
//! Connection owners check authority, profile and binding scope, and history.

use alloc::vec::Vec;
use prost::Message;

use crate::catalog::MAX_CATALOG_CURSOR_BYTES;

use super::{
    CloseReason, ControlCatalogRequest, ControlCatalogResult, ControlIntent,
    ControlOwnershipRequest, ControlOwnershipResult, ControlResult, ControlSelectorPageRequest,
    ControlSelectorPageResult, ControlSourceLookupRequest, ControlSourceLookupResult, Failure,
    FailureCode, LiteRtpInstance, ResourceObservation, ResourceRefusal, ResourceRequest,
    ResourceSettings, SelectorMatchStatus, WebRtpInstance, control_catalog_page,
    control_catalog_record, control_catalog_result, control_intent, control_result,
    resource_request, resource_settings,
    validation::{
        self, is_application_name, valid_successor_receipt, validate_participant, validate_track,
    },
};

pub const MAX_CONTROL_BYTES: usize = 1024;

// Until the ordered owner is removed, its references and Web datagram
// resource keys must never alias in the shared execution table.
pub const WEB_RESOURCE_KEY_BIT: u64 = 1 << 63;

pub fn is_web_resource_key(key: u64) -> bool {
    key > WEB_RESOURCE_KEY_BIT
}
pub const MAX_CATALOG_ROWS: usize = 16;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    FrameSize,
    Encoding,
    Structure,
}

#[cfg(test)]
fn encode_intent(intent: &ControlIntent, max_rtp_payload: usize) -> Result<Vec<u8>, Error> {
    encode(intent, max_rtp_payload, valid_intent)
}

#[cfg(test)]
fn decode_intent(payload: &[u8], max_rtp_payload: usize) -> Result<ControlIntent, Error> {
    check_size(payload.len(), max_rtp_payload)?;
    decode_body(payload, valid_intent)
}

#[cfg(test)]
fn encode_result(result: &ControlResult, max_rtp_payload: usize) -> Result<Vec<u8>, Error> {
    encode(result, max_rtp_payload, valid_result)
}

#[cfg(test)]
fn decode_result(payload: &[u8], max_rtp_payload: usize) -> Result<ControlResult, Error> {
    check_size(payload.len(), max_rtp_payload)?;
    decode_body(payload, valid_result)
}

// The first required field selects a single schema. The canonical check
// rejects merges, including a second message with the same leading tag.
fn first_tag(mut payload: &[u8]) -> Option<u32> {
    prost::encoding::decode_key(&mut payload)
        .ok()
        .map(|(tag, _)| tag)
}

const CATALOG_REQUEST: u32 = 10;
const CATALOG_RESULT: u32 = 14;

macro_rules! direction {
    ($name:ident { $($tag:pat => $arm:ident($body:ty), $validate:ident, $encode:ident, $decode:ident;)+ }) => {
        pub enum $name {
            $($arm($body),)+
        }

        impl $name {
            pub fn decode(payload: &[u8], budget: usize) -> Result<Self, Error> {
                check_size(payload.len(), budget)?;
                match first_tag(payload).ok_or(Error::Encoding)? {
                    $($tag => decode_body(payload, $validate).map(Self::$arm),)+
                    _ => Err(Error::Structure),
                }
            }
        }

        $(
            pub fn $encode(value: &$body, budget: usize) -> Result<Vec<u8>, Error> {
                encode(value, budget, $validate)
            }

            pub fn $decode(payload: &[u8], budget: usize) -> Result<$body, Error> {
                match $name::decode(payload, budget)? {
                    $name::$arm(value) => Ok(value),
                    _ => Err(Error::Structure),
                }
            }
        )+
    };
}

direction!(Request {
    CATALOG_REQUEST => Catalog(ControlCatalogRequest), valid_catalog_request,
        encode_catalog_request, decode_catalog_request;
    18 => Ownership(ControlOwnershipRequest), valid_ownership_request,
        encode_ownership_request, decode_ownership_request;
    22 => Resource(ResourceRequest), valid_resource_request,
        encode_resource_request, decode_resource_request;
    34 => SourceLookup(ControlSourceLookupRequest), valid_source_lookup_request,
        encode_source_lookup_request, decode_source_lookup_request;
    42 => Selector(ControlSelectorPageRequest), valid_selector_page_request,
        encode_selector_page_request, decode_selector_page_request;
});

direction!(Response {
    CATALOG_RESULT => Catalog(ControlCatalogResult), valid_catalog_result,
        encode_catalog_result, decode_catalog_result;
    // Terminal observations omit the zero request and start with authorization.
    19 | 32 => Ownership(ControlOwnershipResult), valid_ownership_result,
        encode_ownership_result, decode_ownership_result;
    26 => Observation(ResourceObservation), valid_resource_observation,
        encode_resource_observation, decode_resource_observation;
    28 => Refusal(ResourceRefusal), valid_resource_refusal,
        encode_resource_refusal, decode_resource_refusal;
    37 => SourceLookup(ControlSourceLookupResult), valid_source_lookup_result,
        encode_source_lookup_result, decode_source_lookup_result;
    48 => Selector(ControlSelectorPageResult), valid_selector_page_result,
        encode_selector_page_result, decode_selector_page_result;
});

fn valid_ownership_request(request: &ControlOwnershipRequest) -> bool {
    request.request != 0
}

fn valid_resource_refusal(refusal: &ResourceRefusal) -> bool {
    refusal.generation != 0
        && refusal.resource != 0
        && refusal.revision != 0
        && matches!(
            super::resource_refusal::Reason::try_from(refusal.reason),
            Ok(super::resource_refusal::Reason::Stale
                | super::resource_refusal::Reason::Changed
                | super::resource_refusal::Reason::Capacity)
        )
}

fn valid_resource_observation(observation: &ResourceObservation) -> bool {
    observation.generation != 0 && observation.result.as_ref().is_some_and(valid_result)
}

pub fn valid_resource_request(request: &ResourceRequest) -> bool {
    use control_intent::Action;
    use resource_request::Attachment;

    request.generation != 0
        && request.encoded_len() <= MAX_CONTROL_BYTES
        && request.intent.as_ref().is_some_and(|intent| {
            valid_intent(intent)
                && match (&intent.action, &request.attachment) {
                    (_, None) => true,
                    (Some(Action::Retire(_) | Action::Selector(_)), Some(_)) => false,
                    (action, Some(Attachment::Lite(instance))) => {
                        valid_lite_instance(instance)
                            && (!instance.require_descriptor
                                || matches!(action, Some(Action::Publication(value)) if value.opaque.is_none()))
                    }
                    (_, Some(Attachment::Web(instance))) => valid_web_instance(instance),
                    (Some(Action::Publication(value)), Some(Attachment::Sctp(instance))) => {
                        value.binding_id.is_none()
                            && value.opaque.is_some()
                            && instance.valid()
                    }
                    (Some(Action::Subscription(value)), Some(Attachment::Sctp(instance))) => {
                        value.binding_id.is_none()
                            && value.settings.is_some_and(|settings| matches!(settings.receive, None | Some(resource_settings::Receive::Video(_))))
                            && instance.valid()
                    }
                    (_, Some(Attachment::Sctp(_))) => false,
                }
        })
}

impl TryFrom<&super::RtpParameters> for WebRtpInstance {
    type Error = Error;

    fn try_from(parameters: &super::RtpParameters) -> Result<Self, Self::Error> {
        if !(1..=3).contains(&parameters.encodings.len()) {
            return Err(Error::Structure);
        }
        let instance = Self {
            mid: parameters.mid.clone(),
            cname: parameters
                .rtcp
                .as_ref()
                .ok_or(Error::Structure)?
                .cname
                .clone(),
            encodings: parameters
                .encodings
                .iter()
                .map(|encoding| {
                    if encoding.require_descriptor {
                        return Err(Error::Structure);
                    }
                    Ok(super::web_rtp_instance::Encoding {
                        primary: encoding.ssrc.ok_or(Error::Structure)?,
                        repair: encoding.rtx_ssrc,
                        rid: (!encoding.rid.is_empty()).then(|| encoding.rid.clone()),
                        scalability_mode: encoding.scalability_mode.clone(),
                    })
                })
                .collect::<Result<_, Error>>()?,
        };
        valid_web_instance(&instance)
            .then_some(instance)
            .ok_or(Error::Structure)
    }
}

fn valid_web_instance(instance: &WebRtpInstance) -> bool {
    is_application_name(&instance.mid)
        && valid_cname(&instance.cname)
        && (1..=3).contains(&instance.encodings.len())
        && instance
            .encodings
            .iter()
            .enumerate()
            .all(|(index, encoding)| {
                encoding.primary != 0
                    && encoding
                        .repair
                        .is_none_or(|rtx| rtx != 0 && rtx != encoding.primary)
                    && encoding
                        .rid
                        .as_ref()
                        .map_or(instance.encodings.len() == 1, |rid| {
                            rid.len() <= 16 && is_application_name(rid)
                        })
                    && encoding
                        .scalability_mode
                        .as_deref()
                        .is_none_or(|mode| super::RtpScalabilityMode::try_from(mode).is_ok())
                    && instance.encodings.iter().take(index).all(|previous| {
                        encoding.primary != previous.primary
                            && Some(encoding.primary) != previous.repair
                            && encoding.repair != Some(previous.primary)
                            && encoding
                                .repair
                                .is_none_or(|rtx| Some(rtx) != previous.repair)
                            && encoding.rid != previous.rid
                    })
            })
}

fn valid_selector_page_request(request: &ControlSelectorPageRequest) -> bool {
    request.request != 0
        && request.grant_revision != 0
        && is_web_resource_key(request.resource)
        && request.revision != 0
        && (request.cut == 0) == (request.offset == 0)
        && (request.offset as usize) < validation::MAX_SELECTOR_MATCHES
}

fn valid_selector_page_result(result: &ControlSelectorPageResult) -> bool {
    use super::control_selector_page_result::Outcome;
    result.request != 0
        && result.grant_revision != 0
        && match &result.outcome {
            Some(Outcome::Pending(true) | Outcome::Restart(true)) => true,
            Some(Outcome::Refused(code)) => matches!(
                FailureCode::try_from(*code),
                Ok(FailureCode::PermissionDenied | FailureCode::ResourceGone)
            ),
            Some(Outcome::Page(page)) => {
                let total = page.total as usize;
                let offset = page.offset as usize;
                page.cut != 0
                    && total <= validation::MAX_SELECTOR_MATCHES
                    && (page.status == SelectorMatchStatus::Complete as i32
                        || page.status == SelectorMatchStatus::Overflow as i32
                            && total == validation::MAX_SELECTOR_MATCHES)
                    && page.matches.len() <= validation::MAX_SELECTOR_SLICE_MATCHES
                    && offset.saturating_add(page.matches.len()) <= total
                    && (total == 0 || !page.matches.is_empty())
                    && page
                        .matches
                        .iter()
                        .all(|source| crate::catalog::validate_address(source).is_ok())
            }
            _ => false,
        }
}

fn valid_source_lookup_request(request: &ControlSourceLookupRequest) -> bool {
    request.request != 0
        && request.grant_revision != 0
        && request
            .source
            .as_ref()
            .is_some_and(|source| crate::catalog::validate_address(source).is_ok())
}

fn valid_source_lookup_result(result: &ControlSourceLookupResult) -> bool {
    use super::control_source_lookup_result::Outcome;
    result.request != 0
        && result.grant_revision != 0
        && match &result.outcome {
            Some(Outcome::Track(track)) => validate_track(track).is_ok(),
            Some(Outcome::Absent(true)) => true,
            Some(Outcome::Refused(code)) => matches!(
                FailureCode::try_from(*code),
                Ok(FailureCode::PermissionDenied | FailureCode::Incompatible)
            ),
            _ => false,
        }
}

fn valid_ownership_result(result: &ControlOwnershipResult) -> bool {
    let response_shape = match result.closed {
        None => result.request != 0,
        Some(reason) => {
            result.request == 0
                && result.authorization.is_some()
                && result.successor.is_none()
                && CloseReason::try_from(reason)
                    .is_ok_and(|reason| reason != CloseReason::Unspecified)
        }
    };
    response_shape
        && result
            .authorization
            .as_ref()
            .is_none_or(|grant| grant.revision != 0 && grant.expires_at_unix_seconds > 0)
        && result
            .successor
            .as_ref()
            .is_none_or(valid_successor_receipt)
}

fn check_size(len: usize, max_rtp_payload: usize) -> Result<(), Error> {
    if !(1..=max_rtp_payload.min(MAX_CONTROL_BYTES)).contains(&len) {
        return Err(Error::FrameSize);
    }
    Ok(())
}

fn encode<T: Message>(
    message: &T,
    max_rtp_payload: usize,
    valid: fn(&T) -> bool,
) -> Result<Vec<u8>, Error> {
    if !valid(message) {
        return Err(Error::Structure);
    }
    check_size(message.encoded_len(), max_rtp_payload)?;
    Ok(message.encode_to_vec())
}

fn decode_body<T: Message + Default>(payload: &[u8], valid: fn(&T) -> bool) -> Result<T, Error> {
    let message = T::decode(payload).map_err(|_| Error::Encoding)?;
    if !valid(&message) {
        return Err(Error::Structure);
    }
    // Prost accepts protobuf merges and skips unknown fields. Compare against
    // the bounded canonical encoding rather than duplicating the wire grammar.
    let mut scratch = [0; MAX_CONTROL_BYTES];
    let mut encoded = scratch.get_mut(..payload.len()).ok_or(Error::FrameSize)?;
    message.encode(&mut encoded).map_err(|_| Error::Encoding)?;
    if !encoded.is_empty() || scratch.get(..payload.len()) != Some(payload) {
        return Err(Error::Encoding);
    }
    Ok(message)
}

fn valid_intent(intent: &ControlIntent) -> bool {
    use control_intent::Action;

    intent.resource != 0
        && intent.revision != 0
        && match &intent.action {
            Some(Action::Publication(publication)) => {
                is_application_name(&publication.name)
                    && publication.profile_id != 0
                    && publication.binding_id != Some(0)
                    && publication.opaque.is_none_or(super::OpaqueOptions::valid)
                    && publication.settings.as_ref().is_some_and(|settings| {
                        settings.enabled.is_some() && settings.receive.is_none()
                    })
            }
            Some(Action::Subscription(subscription)) => {
                is_application_name(&subscription.room)
                    && valid_publication_id(&subscription.publication_id)
                    && subscription.profile_id != 0
                    && subscription.binding_id != Some(0)
                    && subscription
                        .settings
                        .as_ref()
                        .is_some_and(valid_subscription_settings)
            }
            Some(Action::Selector(selector)) => {
                selector.enabled.is_some()
                    && selector
                        .spec
                        .as_ref()
                        .is_some_and(|spec| validation::validate_selector(spec).is_ok())
            }
            Some(Action::Retire(_)) => true,
            None => false,
        }
}

fn valid_lite_instance(instance: &LiteRtpInstance) -> bool {
    is_application_name(&instance.mid)
        && instance.primary != 0
        && instance
            .repair
            .is_none_or(|ssrc| ssrc != 0 && ssrc != instance.primary)
        && valid_cname(&instance.cname)
}

fn valid_cname(cname: &str) -> bool {
    (1..=64).contains(&cname.len()) && !cname.chars().any(|c| c.is_whitespace() || c.is_control())
}

fn valid_subscription_settings(settings: &ResourceSettings) -> bool {
    settings.enabled.is_some()
        && match &settings.receive {
            // The negotiated profile determines which receive variant is applicable.
            None | Some(resource_settings::Receive::Audio(_)) => true,
            Some(resource_settings::Receive::Video(video)) => {
                video.max_height.is_none_or(|v| (1..=16384).contains(&v))
                    && video.min_height.is_none_or(|v| (1..=16384).contains(&v))
                    && video.min_fps.is_none_or(|v| (1..=240).contains(&v))
                    && video.priority.is_none_or(|v| (1..=255).contains(&v))
                    && video.decode_target.is_none_or(|v| v <= 31)
                    && !matches!((video.min_height, video.max_height), (Some(min), Some(max)) if min > max)
            }
        }
}

fn valid_result(result: &ControlResult) -> bool {
    use control_result::Outcome;

    result.resource != 0
        && result.revision != 0
        && result.version != 0
        && match &result.outcome {
            Some(Outcome::Waiting(binding)) if binding.activity.is_some() => false,
            Some(Outcome::Live(live) | Outcome::Waiting(live)) => {
                valid_publication_id(&live.publication_id)
                    && live.binding_id != 0
                    && live.track.as_ref().is_none_or(|track| {
                        track.publication_id == live.publication_id && validate_track(track).is_ok()
                    })
                    && live.activity.is_none_or(|activity| {
                        live.track.is_some()
                            && matches!(
                                super::MediaActivity::try_from(activity),
                                Ok(super::MediaActivity::Active | super::MediaActivity::Idle)
                            )
                    })
            }
            Some(Outcome::Retired(_) | Outcome::Selector(_)) => true,
            Some(Outcome::Failure(failure) | Outcome::Gone(failure)) => valid_failure(failure),
            None => false,
        }
}

fn valid_failure(failure: &Failure) -> bool {
    failure.code != 0
        && FailureCode::try_from(failure.code).is_ok()
        && failure.diagnostic.len() <= 256
}

fn valid_catalog_request(request: &ControlCatalogRequest) -> bool {
    request.query != 0
        && request.request != 0
        && is_application_name(&request.room)
        && request.cursor.len() <= MAX_CATALOG_CURSOR_BYTES
}

fn valid_catalog_result(result: &ControlCatalogResult) -> bool {
    use control_catalog_page::Progress;
    use control_catalog_record::Value;
    use control_catalog_result::Outcome;

    result.query != 0
        && result.request != 0
        && match &result.outcome {
            Some(Outcome::Failure(failure)) => valid_failure(failure),
            Some(Outcome::Page(page)) => {
                page.view_revision != 0
                    && is_application_name(&page.room)
                    && match &page.progress {
                        Some(Progress::Complete(_)) => true,
                        Some(Progress::CoverageUnavailable(_)) => page.records.is_empty(),
                        Some(Progress::NextCursor(cursor)) => {
                            (1..=MAX_CATALOG_CURSOR_BYTES).contains(&cursor.len())
                        }
                        None => false,
                    }
                    && page.records.len() <= MAX_CATALOG_ROWS
                    && page.records.iter().all(|record| match &record.value {
                        Some(Value::Participant(value)) => {
                            value.room_id == page.room && validate_participant(value).is_ok()
                        }
                        Some(Value::Track(value)) => {
                            value.room_id == page.room && validate_track(value).is_ok()
                        }
                        None => false,
                    })
            }
            None => false,
        }
}

fn valid_publication_id(id: &str) -> bool {
    (1..=128).contains(&id.len())
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    reason = "wire fixtures must decode for the test to proceed"
)]
mod tests {
    use alloc::vec;

    use super::*;
    use crate::state::{
        AudioReceiveOptions, ControlLive, ControlPublication, ControlSubscription, Failure,
        VideoReceiveOptions, control_intent::Action, control_result::Outcome,
        resource_settings::Receive,
    };

    #[test]
    fn shared_request_is_bounded_canonical_and_disjoint_from_legacy_messages() {
        use super::super::web_rtp_instance::Encoding;
        use resource_request::Attachment;

        let mut request = ResourceRequest {
            generation: 1,
            intent: Some(decode_intent(RETIRE, MAX_CONTROL_BYTES).unwrap()),
            attachment: None,
        };
        let expected = [0xb0, 1, 1, 0xba, 1, 6, 8, 9, 16, 4, 42, 0];
        assert_eq!(
            encode_resource_request(&request, MAX_CONTROL_BYTES).unwrap(),
            expected
        );
        assert_eq!(
            decode_resource_request(&expected, expected.len()),
            Ok(request.clone())
        );
        assert!(decode_intent(&expected, MAX_CONTROL_BYTES).is_err());
        assert_eq!(
            decode_resource_request(&expected, 11),
            Err(Error::FrameSize)
        );
        assert!(
            decode_resource_request(
                &[expected.as_slice(), &[0xb0, 1, 1]].concat(),
                MAX_CONTROL_BYTES
            )
            .is_err()
        );

        let encoding = |primary, repair, rid: &str| Encoding {
            primary,
            repair: Some(repair),
            rid: Some(rid.into()),
            scalability_mode: Some("L1T1".into()),
        };
        let web = WebRtpInstance {
            mid: "cold".into(),
            cname: "observed".into(),
            encodings: vec![encoding(11, 12, "l"), encoding(21, 22, "h")],
        };
        request.attachment = Some(Attachment::Web(web));
        assert_eq!(
            encode_resource_request(&request, MAX_CONTROL_BYTES),
            Err(Error::Structure)
        );
        request.intent = Some(decode_intent(PUBLISH, MAX_CONTROL_BYTES).unwrap());
        let attached = encode_resource_request(&request, MAX_CONTROL_BYTES).unwrap();
        assert_eq!(
            decode_resource_request(&attached, MAX_CONTROL_BYTES),
            Ok(request.clone())
        );
        let Some(Attachment::Web(web)) = &mut request.attachment else {
            panic!()
        };
        web.encodings.push(encoding(12, 32, "x"));
        assert_eq!(
            encode_resource_request(&request, MAX_CONTROL_BYTES),
            Err(Error::Structure)
        );
    }

    #[test]
    fn sctp_attachment_binds_the_initial_stream_and_rtcp_sender() {
        let mut publication = publication();
        publication.binding_id = None;
        publication.opaque = Some(super::super::OpaqueOptions::topic(
            super::super::DataDelivery::Ordered,
        ));
        let mut request = ResourceRequest {
            generation: 1,
            intent: Some(ControlIntent {
                resource: 9,
                revision: 2,
                action: Some(Action::Publication(publication)),
            }),
            attachment: Some(resource_request::Attachment::Sctp(
                super::super::SctpRtpInstance {
                    stream_id: 7,
                    primary: 42,
                    rtcp_sender: 43,
                },
            )),
        };
        let encoded = encode_resource_request(&request, MAX_CONTROL_BYTES).unwrap();
        assert!(encoded.ends_with(&[0xb2, 3, 12, 8, 7, 21, 42, 0, 0, 0, 29, 43, 0, 0, 0]));
        assert_eq!(
            decode_resource_request(&encoded, MAX_CONTROL_BYTES),
            Ok(request.clone())
        );
        let mut subscription = subscription();
        subscription.settings = Some(settings(true, None));
        request.intent.as_mut().unwrap().action = Some(Action::Subscription(subscription.clone()));
        let encoded = encode_resource_request(&request, MAX_CONTROL_BYTES).unwrap();
        assert!(encoded.ends_with(&[0xb2, 3, 12, 8, 7, 21, 42, 0, 0, 0, 29, 43, 0, 0, 0]));
        assert_eq!(
            decode_resource_request(&encoded, MAX_CONTROL_BYTES),
            Ok(request.clone())
        );

        subscription.binding_id = Some(42);
        request.intent.as_mut().unwrap().action = Some(Action::Subscription(subscription));
        assert_eq!(
            encode_resource_request(&request, MAX_CONTROL_BYTES),
            Err(Error::Structure)
        );

        let mut publication = self::publication();
        publication.binding_id = None;
        publication.opaque = Some(super::super::OpaqueOptions::topic(
            super::super::DataDelivery::Ordered,
        ));
        request.intent.as_mut().unwrap().action = Some(Action::Publication(publication));
        let resource_request::Attachment::Sctp(instance) = request.attachment.as_mut().unwrap()
        else {
            panic!()
        };
        instance.stream_id = u32::from(u16::MAX);
        assert_eq!(
            encode_resource_request(&request, MAX_CONTROL_BYTES),
            Err(Error::Structure)
        );
    }

    const PUBLISH: &[u8] = &[
        0x08, 9, 0x10, 2, 0x1a, 11, 0x0a, 1, b'p', 0x10, 7, 0x1a, 2, 0x08, 0, 0x20, 11,
    ];
    const SUBSCRIBE: &[u8] = &[
        0x08, 9, 0x10, 3, 0x22, 15, 0x0a, 1, b'r', 0x12, 2, b'i', b'd', 0x18, 8, 0x22, 4, 0x08, 1,
        0x12, 0,
    ];
    const RETIRE: &[u8] = &[0x08, 9, 0x10, 4, 0x2a, 0];
    const LIVE: &[u8] = &[
        0x08, 9, 0x10, 2, 0x30, 1, 0x3a, 6, 0x0a, 2, b'i', b'd', 0x10, 11,
    ];
    const WAITING: &[u8] = &[
        0x08, 9, 0x10, 2, 0x30, 2, 0xc2, 0x03, 6, 0x0a, 2, b'i', b'd', 0x10, 11,
    ];
    const RETIRED: &[u8] = &[0x08, 9, 0x10, 4, 0x30, 2, 0x42, 0];
    const FAILED: &[u8] = &[0x08, 9, 0x10, 4, 0x30, 3, 0x4a, 2, 0x08, 2];
    const GONE: &[u8] = &[0x08, 9, 0x10, 4, 0x30, 4, 0xaa, 0x01, 2, 0x08, 2];

    fn settings(enabled: bool, receive: Option<Receive>) -> ResourceSettings {
        ResourceSettings {
            enabled: Some(enabled),
            receive,
        }
    }

    fn publication() -> ControlPublication {
        ControlPublication {
            opaque: None,
            name: "p".into(),
            profile_id: 7,
            settings: Some(settings(false, None)),
            binding_id: Some(11),
        }
    }

    fn subscription() -> ControlSubscription {
        ControlSubscription {
            room: "r".into(),
            publication_id: "id".into(),
            profile_id: 8,
            settings: Some(settings(true, Some(Receive::Audio(AudioReceiveOptions {})))),
            binding_id: None,
        }
    }

    #[test]
    fn literal_directional_intents() {
        for (literal, revision, action) in [
            (PUBLISH, 2, Action::Publication(publication())),
            (SUBSCRIBE, 3, Action::Subscription(subscription())),
            (RETIRE, 4, Action::Retire(control_intent::Retire {})),
        ] {
            let intent = ControlIntent {
                resource: 9,
                revision,
                action: Some(action),
            };
            assert_eq!(encode_intent(&intent, literal.len()).unwrap(), literal);
            assert_eq!(decode_intent(literal, literal.len()), Ok(intent));
            assert!(decode_result(literal, MAX_CONTROL_BYTES).is_err());
        }
    }

    #[test]
    fn literal_directional_results() {
        let live = ControlLive {
            publication_id: "id".into(),
            binding_id: 11,
            ..Default::default()
        };
        let denied = Failure {
            code: FailureCode::PermissionDenied.into(),
            diagnostic: "".into(),
        };
        for (literal, revision, version, outcome) in [
            (LIVE, 2, 1, Outcome::Live(live.clone())),
            (WAITING, 2, 2, Outcome::Waiting(live)),
            (RETIRED, 4, 2, Outcome::Retired(control_result::Retired {})),
            (FAILED, 4, 3, Outcome::Failure(denied.clone())),
            (GONE, 4, 4, Outcome::Gone(denied)),
        ] {
            let result = ControlResult {
                resource: 9,
                revision,
                version,
                outcome: Some(outcome),
            };
            assert_eq!(encode_result(&result, literal.len()).unwrap(), literal);
            assert_eq!(decode_result(literal, literal.len()), Ok(result));
            assert!(decode_intent(literal, MAX_CONTROL_BYTES).is_err());
        }
    }

    #[test]
    fn rejects_prefixes_merges_and_partial_bodies() {
        for literal in [PUBLISH, SUBSCRIBE, RETIRE, LIVE, WAITING, RETIRED, FAILED] {
            for end in 0..literal.len() {
                let prefix = literal.get(..end).unwrap();
                assert!(decode_intent(prefix, MAX_CONTROL_BYTES).is_err());
                assert!(decode_result(prefix, MAX_CONTROL_BYTES).is_err());
            }
            let length_delimiter = [u8::try_from(literal.len()).unwrap()];
            for prefix in [&[0][..], &[0x78, 1], &[0x08, 9], &length_delimiter] {
                let framed = [prefix, literal].concat();
                assert!(decode_intent(&framed, MAX_CONTROL_BYTES).is_err());
                assert!(decode_result(&framed, MAX_CONTROL_BYTES).is_err());
            }
            for suffix in [literal, RETIRE, LIVE, &[0x78, 1]] {
                let joined = [literal, suffix].concat();
                assert!(decode_intent(&joined, MAX_CONTROL_BYTES).is_err());
                assert!(decode_result(&joined, MAX_CONTROL_BYTES).is_err());
            }
        }
        for wire in [
            // Truncated varint; overlong resource varint; reordered fields.
            &[0x08, 0x80][..],
            &[0x08, 0x89, 0, 0x10, 4, 0x2a, 0],
            &[0x10, 4, 0x08, 9, 0x2a, 0],
            // Nonempty retire body, invalid UTF-8, and duplicate nested enabled.
            &[0x08, 9, 0x10, 4, 0x2a, 2, 0x08, 1],
            &[
                0x08, 9, 0x10, 2, 0x1a, 9, 0x0a, 1, 0xff, 0x10, 7, 0x1a, 2, 0x08, 0,
            ],
            &[
                0x08, 9, 0x10, 2, 0x1a, 11, 0x0a, 1, b'p', 0x10, 7, 0x1a, 4, 0x08, 0, 0x08, 1,
            ],
        ] {
            assert_eq!(decode_intent(wire, MAX_CONTROL_BYTES), Err(Error::Encoding));
        }
        // Another oneof member cannot overwrite a valid body.
        assert_eq!(
            decode_intent(&[PUBLISH, &[0x2a, 0]].concat(), MAX_CONTROL_BYTES),
            Err(Error::Encoding)
        );
        assert_eq!(
            decode_result(&[LIVE, &[0x42, 0]].concat(), MAX_CONTROL_BYTES),
            Err(Error::Encoding)
        );
        // Nonempty retired marker and duplicate nested failure code.
        for wire in [
            &[0x08, 9, 0x10, 4, 0x30, 2, 0x42, 2, 0x08, 1][..],
            &[0x08, 9, 0x10, 4, 0x30, 3, 0x4a, 4, 0x08, 1, 0x08, 2],
        ] {
            assert_eq!(decode_result(wire, MAX_CONTROL_BYTES), Err(Error::Encoding));
        }
    }

    #[test]
    fn size_gate_applies_to_both_directions_before_parsing() {
        let intent = decode_intent(PUBLISH, MAX_CONTROL_BYTES).unwrap();
        let result = decode_result(LIVE, MAX_CONTROL_BYTES).unwrap();
        for limit in [0, PUBLISH.len().checked_sub(1).unwrap()] {
            assert_eq!(encode_intent(&intent, limit), Err(Error::FrameSize));
            assert_eq!(decode_intent(PUBLISH, limit), Err(Error::FrameSize));
        }
        for limit in [0, LIVE.len().checked_sub(1).unwrap()] {
            assert_eq!(encode_result(&result, limit), Err(Error::FrameSize));
            assert_eq!(decode_result(LIVE, limit), Err(Error::FrameSize));
        }
        let oversized = [0; MAX_CONTROL_BYTES + 1];
        assert_eq!(decode_intent(&oversized, usize::MAX), Err(Error::FrameSize));
        assert_eq!(decode_result(&oversized, usize::MAX), Err(Error::FrameSize));
        let at_cap = [0; MAX_CONTROL_BYTES];
        assert_eq!(decode_intent(&at_cap, usize::MAX), Err(Error::Encoding));
        assert_eq!(decode_result(&at_cap, usize::MAX), Err(Error::Encoding));
    }

    fn invalid_intent(intent: &ControlIntent) {
        assert_eq!(
            encode_intent(intent, MAX_CONTROL_BYTES),
            Err(Error::Structure)
        );
        assert_eq!(
            decode_intent(&intent.encode_to_vec(), MAX_CONTROL_BYTES),
            Err(Error::Structure)
        );
    }

    #[test]
    fn incomplete_or_out_of_bounds_intents() {
        let mut intent = decode_intent(PUBLISH, MAX_CONTROL_BYTES).unwrap();
        intent.resource = 0;
        invalid_intent(&intent);
        intent.resource = 9;
        intent.revision = 0;
        invalid_intent(&intent);
        intent.revision = 2;
        intent.action = None;
        invalid_intent(&intent);
        let invalid_publications: &[fn(&mut ControlPublication)] = &[
            |p| p.name = "p".repeat(37),
            |p| p.profile_id = 0,
            |p| p.binding_id = Some(0),
            |p| p.settings = None,
            |p| p.settings = Some(ResourceSettings::default()),
            |p| p.settings = Some(settings(true, Some(Receive::Audio(AudioReceiveOptions {})))),
        ];
        for invalidate in invalid_publications {
            let mut publication = publication();
            invalidate(&mut publication);
            intent.action = Some(Action::Publication(publication));
            invalid_intent(&intent);
        }
        let invalid_subscriptions: &[fn(&mut ControlSubscription)] = &[
            |s| s.room = "*".into(),
            |s| s.publication_id.clear(),
            |s| s.publication_id = "é".repeat(65),
            |s| s.profile_id = 0,
            |s| s.binding_id = Some(0),
            |s| s.settings = None,
            |s| {
                s.settings = Some(settings(
                    true,
                    Some(Receive::Video(VideoReceiveOptions {
                        decode_target: Some(32),
                        ..VideoReceiveOptions::default()
                    })),
                ));
            },
        ];
        for invalidate in invalid_subscriptions {
            let mut subscription = subscription();
            invalidate(&mut subscription);
            intent.action = Some(Action::Subscription(subscription));
            invalid_intent(&intent);
        }
    }

    #[test]
    fn incomplete_or_out_of_bounds_results() {
        let invalid_results: &[fn(&mut ControlResult)] = &[
            |r| r.resource = 0,
            |r| r.revision = 0,
            |r| r.version = 0,
            |r| r.outcome = None,
            |r| {
                r.outcome = Some(Outcome::Live(ControlLive {
                    publication_id: "".into(),
                    binding_id: 11,
                    ..Default::default()
                }));
            },
            |r| {
                r.outcome = Some(Outcome::Live(ControlLive {
                    publication_id: "x".repeat(129),
                    binding_id: 11,
                    ..Default::default()
                }));
            },
            |r| {
                r.outcome = Some(Outcome::Live(ControlLive {
                    publication_id: "id".into(),
                    binding_id: 0,
                    ..Default::default()
                }));
            },
            |r| {
                r.outcome = Some(Outcome::Failure(Failure {
                    code: 0,
                    diagnostic: "".into(),
                }));
            },
            |r| {
                r.outcome = Some(Outcome::Failure(Failure {
                    code: 99,
                    diagnostic: "".into(),
                }));
            },
            |r| {
                r.outcome = Some(Outcome::Failure(Failure {
                    code: FailureCode::PermissionDenied.into(),
                    diagnostic: "x".repeat(257),
                }));
            },
        ];
        for invalidate in invalid_results {
            let mut invalid = decode_result(LIVE, MAX_CONTROL_BYTES).unwrap();
            invalidate(&mut invalid);
            assert_eq!(
                encode_result(&invalid, MAX_CONTROL_BYTES),
                Err(Error::Structure)
            );
            assert_eq!(
                decode_result(&invalid.encode_to_vec(), MAX_CONTROL_BYTES),
                Err(Error::Structure)
            );
        }
    }

    #[test]
    fn lite_attachment_is_one_cold_intent_and_carries_no_profile_mapping() {
        use resource_request::Attachment;
        let mut cold = ResourceRequest {
            generation: 1,
            intent: Some(decode_intent(PUBLISH, MAX_CONTROL_BYTES).unwrap()),
            attachment: Some(Attachment::Lite(LiteRtpInstance {
                require_descriptor: true,
                mid: "track".into(),
                primary: 42,
                repair: Some(43),
                cname: "endpoint".into(),
            })),
        };
        let encoded = encode_resource_request(&cold, MAX_CONTROL_BYTES).unwrap();
        assert_eq!(
            decode_resource_request(&encoded, encoded.len()).unwrap(),
            cold
        );
        assert_eq!(
            decode_resource_request(&encoded, encoded.len() - 1),
            Err(Error::FrameSize)
        );
        assert!(decode_intent(&encoded, MAX_CONTROL_BYTES).is_err());
        assert!(decode_resource_request(PUBLISH, MAX_CONTROL_BYTES).is_err());
        let Some(Attachment::Lite(instance)) = &mut cold.attachment else {
            panic!()
        };
        instance.repair = Some(42);
        assert_eq!(
            encode_resource_request(&cold, MAX_CONTROL_BYTES),
            Err(Error::Structure)
        );
    }

    #[test]
    fn selector_pages_reject_unscoped_continuations_and_no_progress() {
        use super::super::{ControlSelectorPage, control_selector_page_result::Outcome};
        let mut request = ControlSelectorPageRequest {
            request: 3,
            grant_revision: 2,
            resource: WEB_RESOURCE_KEY_BIT + 1,
            revision: 1,
            cut: 0,
            offset: 0,
        };
        let encoded = encode_selector_page_request(&request, MAX_CONTROL_BYTES).unwrap();
        assert_eq!(
            decode_selector_page_request(&encoded, MAX_CONTROL_BYTES),
            Ok(request)
        );
        assert!(decode_selector_page_result(&encoded, MAX_CONTROL_BYTES).is_err());
        assert!(decode_source_lookup_request(&encoded, MAX_CONTROL_BYTES).is_err());
        request.offset = 1;
        assert_eq!(
            encode_selector_page_request(&request, MAX_CONTROL_BYTES),
            Err(Error::Structure)
        );
        request.cut = 11;
        assert!(encode_selector_page_request(&request, MAX_CONTROL_BYTES).is_ok());
        request.resource = 1;
        assert_eq!(
            encode_selector_page_request(&request, MAX_CONTROL_BYTES),
            Err(Error::Structure)
        );
        let mut page = ControlSelectorPage {
            cut: 4,
            offset: 0,
            total: 0,
            status: SelectorMatchStatus::Complete.into(),
            matches: Vec::new(),
        };
        let result = |page| ControlSelectorPageResult {
            request: 3,
            grant_revision: 2,
            outcome: Some(Outcome::Page(page)),
        };
        let encoded =
            encode_selector_page_result(&result(page.clone()), MAX_CONTROL_BYTES).unwrap();
        assert_eq!(
            decode_selector_page_result(&encoded, MAX_CONTROL_BYTES),
            Ok(result(page.clone()))
        );
        assert!(decode_catalog_result(&encoded, MAX_CONTROL_BYTES).is_err());
        assert!(decode_source_lookup_result(&encoded, MAX_CONTROL_BYTES).is_err());
        page.total = 1;
        assert_eq!(
            encode_selector_page_result(&result(page), MAX_CONTROL_BYTES),
            Err(Error::Structure)
        );
    }

    #[test]
    fn exact_source_lookup_is_grant_scoped_and_directional() {
        use super::super::control_source_lookup_result::Outcome;
        let mut request = ControlSourceLookupRequest {
            request: 1,
            grant_revision: 2,
            source: Some(crate::state::LogicalSourceAddress {
                room: "room".into(),
                participant_id: "owner".into(),
                kind: crate::state::TrackKind::Video.into(),
                track_id: "camera".into(),
            }),
        };
        let encoded = encode_source_lookup_request(&request, MAX_CONTROL_BYTES).unwrap();
        assert_eq!(
            decode_source_lookup_request(&encoded, MAX_CONTROL_BYTES),
            Ok(request.clone())
        );
        assert!(decode_source_lookup_result(&encoded, MAX_CONTROL_BYTES).is_err());
        assert!(decode_catalog_request(&encoded, MAX_CONTROL_BYTES).is_err());
        assert!(decode_resource_request(&encoded, MAX_CONTROL_BYTES).is_err());
        request.grant_revision = 0;
        assert_eq!(
            encode_source_lookup_request(&request, MAX_CONTROL_BYTES),
            Err(Error::Structure)
        );
        request.grant_revision = 2;
        request.source.as_mut().unwrap().participant_id.clear();
        assert_eq!(
            encode_source_lookup_request(&request, MAX_CONTROL_BYTES),
            Err(Error::Structure)
        );

        let mut result = ControlSourceLookupResult {
            request: 1,
            grant_revision: 2,
            outcome: Some(Outcome::Absent(true)),
        };
        let encoded = encode_source_lookup_result(&result, MAX_CONTROL_BYTES).unwrap();
        assert_eq!(
            decode_source_lookup_result(&encoded, MAX_CONTROL_BYTES),
            Ok(result.clone())
        );
        assert!(decode_catalog_result(&encoded, MAX_CONTROL_BYTES).is_err());
        assert!(decode_resource_observation(&encoded, MAX_CONTROL_BYTES).is_err());
        result.outcome = Some(Outcome::Absent(false));
        assert_eq!(
            encode_source_lookup_result(&result, MAX_CONTROL_BYTES),
            Err(Error::Structure)
        );
    }

    #[test]
    fn ownership_proof_is_bounded_and_directional() {
        let request = ControlOwnershipRequest { request: 5 };
        let request_wire = encode_ownership_request(&request, MAX_CONTROL_BYTES).unwrap();
        assert_eq!(
            decode_ownership_request(&request_wire, MAX_CONTROL_BYTES),
            Ok(request)
        );
        assert!(decode_intent(&request_wire, MAX_CONTROL_BYTES).is_err());
        assert!(decode_ownership_result(&request_wire, MAX_CONTROL_BYTES).is_err());
        let mut result = ControlOwnershipResult {
            request: 5,
            successor: None,
            authorization: None,
            closed: None,
        };
        let empty = encode_ownership_result(&result, MAX_CONTROL_BYTES).unwrap();
        assert_eq!(
            decode_ownership_result(&empty, MAX_CONTROL_BYTES),
            Ok(result.clone())
        );
        assert!(decode_ownership_request(&empty, MAX_CONTROL_BYTES).is_err());
        result.successor = Some(crate::state::SuccessorReceipt {
            proof: vec![1; crate::state::MAX_SUCCESSOR_RECEIPT_BYTES],
            expires_at_unix_seconds: u64::MAX,
        });
        assert_eq!(
            alloc::format!("{:?}", result.successor.as_ref().unwrap()),
            "SuccessorReceipt([redacted])"
        );
        let proof = encode_ownership_result(&result, MAX_CONTROL_BYTES).unwrap();
        assert_eq!(
            decode_ownership_result(&proof, proof.len()),
            Ok(result.clone())
        );
        assert_eq!(
            decode_ownership_result(&proof, proof.len() - 1),
            Err(Error::FrameSize)
        );
        result.successor.as_mut().unwrap().proof.push(2);
        assert_eq!(
            encode_ownership_result(&result, MAX_CONTROL_BYTES),
            Err(Error::Structure)
        );
    }

    #[test]
    fn unsolicited_session_observation_must_be_terminal_and_cannot_carry_a_proof() {
        let mut result = ControlOwnershipResult {
            request: 0,
            successor: None,
            authorization: Some(crate::state::Authorization {
                revision: 8,
                expires_at_unix_seconds: 100,
            }),
            closed: Some(CloseReason::ParticipantReplaced.into()),
        };
        let bytes = encode_ownership_result(&result, MAX_CONTROL_BYTES).unwrap();
        assert_eq!(
            decode_ownership_result(&bytes, MAX_CONTROL_BYTES),
            Ok(result.clone())
        );
        assert!(decode_resource_request(&bytes, MAX_CONTROL_BYTES).is_err());
        assert!(decode_resource_observation(&bytes, MAX_CONTROL_BYTES).is_err());
        result.request = 1;
        assert_eq!(
            encode_ownership_result(&result, MAX_CONTROL_BYTES),
            Err(Error::Structure)
        );
        result.request = 0;
        result.successor = Some(crate::state::SuccessorReceipt {
            proof: vec![1],
            expires_at_unix_seconds: 100,
        });
        assert_eq!(
            encode_ownership_result(&result, MAX_CONTROL_BYTES),
            Err(Error::Structure)
        );
        result.successor = None;
        result.closed = None;
        assert_eq!(
            encode_ownership_result(&result, MAX_CONTROL_BYTES),
            Err(Error::Structure)
        );
    }

    #[test]
    fn catalog_wire_is_directional_and_distinct_from_resource_control() {
        const REQUEST: &[u8] = &[0x50, 1, 0x58, 2, 0x62, 1, b'r'];
        const COMPLETE: &[u8] = &[
            0x70, 1, 0x78, 2, 0x82, 1, 7, 0x0a, 1, b'r', 0x10, 3, 0x2a, 0,
        ];
        let request = decode_catalog_request(REQUEST, REQUEST.len()).unwrap();
        assert_eq!(
            (request.query, request.request, request.room.as_str()),
            (1, 2, "r")
        );
        assert_eq!(
            encode_catalog_request(&request, REQUEST.len()).unwrap(),
            REQUEST
        );
        let complete = decode_catalog_result(COMPLETE, COMPLETE.len()).unwrap();
        let Some(control_catalog_result::Outcome::Page(page)) = &complete.outcome else {
            panic!("expected page");
        };
        assert_eq!(page.view_revision, 3);
        assert!(matches!(
            page.progress,
            Some(control_catalog_page::Progress::Complete(_))
        ));
        assert_eq!(
            encode_catalog_result(&complete, COMPLETE.len()).unwrap(),
            COMPLETE
        );
        assert!(decode_intent(REQUEST, MAX_CONTROL_BYTES).is_err());
        assert!(decode_result(COMPLETE, MAX_CONTROL_BYTES).is_err());
        assert!(decode_catalog_request(PUBLISH, MAX_CONTROL_BYTES).is_err());
        assert!(decode_catalog_result(LIVE, MAX_CONTROL_BYTES).is_err());
        assert!(decode_catalog_result(REQUEST, MAX_CONTROL_BYTES).is_err());
        assert!(decode_catalog_request(COMPLETE, MAX_CONTROL_BYTES).is_err());
        assert!(decode_catalog_result(&[REQUEST, COMPLETE].concat(), MAX_CONTROL_BYTES).is_err());
    }

    #[test]
    fn catalog_page_carries_whole_scoped_rows_and_fits_one_rtp_payload() {
        use crate::state::{
            ControlCatalogPage, ControlCatalogRecord, DataDelivery, DataTrack, Track,
            control_catalog_page::Progress, control_catalog_record::Value,
            control_catalog_result::Outcome, track,
        };

        let page = ControlCatalogPage {
            room: "r".into(),
            view_revision: u64::MAX,
            records: vec![ControlCatalogRecord {
                value: Some(Value::Track(Track {
                    room_id: "r".into(),
                    publication_id: "pub_1".into(),
                    participant_id: "alice".into(),
                    track_id: "updates".into(),
                    kind: Some(track::Kind::Data(DataTrack::topic(DataDelivery::Ordered))),
                })),
            }],
            progress: Some(Progress::NextCursor(vec![1; MAX_CATALOG_CURSOR_BYTES])),
        };
        let mut result = ControlCatalogResult {
            query: u64::MAX,
            request: 7,
            outcome: Some(Outcome::Page(page.clone())),
        };
        let len = result.encoded_len();
        let encoded = encode_catalog_result(&result, len).unwrap();
        assert_eq!(decode_catalog_result(&encoded, len).unwrap(), result);
        assert_eq!(
            encode_catalog_result(&result, len - 1),
            Err(Error::FrameSize)
        );
        assert_eq!(
            decode_catalog_result(&encoded, len - 1),
            Err(Error::FrameSize)
        );
        let mut full = page.clone();
        full.records
            .resize(MAX_CATALOG_ROWS, page.records[0].clone());
        for (index, row) in full.records.iter_mut().enumerate() {
            let Some(Value::Track(track)) = row.value.as_mut() else {
                panic!()
            };
            track.publication_id = alloc::format!("pub_{index:014}");
        }
        result.outcome = Some(Outcome::Page(full));
        let excess = result.encoded_len() - MAX_CONTROL_BYTES;
        let Some(Outcome::Page(full)) = result.outcome.as_mut() else {
            panic!()
        };
        full.progress = Some(Progress::NextCursor(vec![
            1;
            MAX_CATALOG_CURSOR_BYTES - excess
        ]));
        // Shrinking the cursor can also shorten its Protobuf length varint.
        let remaining = MAX_CONTROL_BYTES - result.encoded_len();
        if let Some(Outcome::Page(ControlCatalogPage {
            progress: Some(Progress::NextCursor(cursor)),
            ..
        })) = result.outcome.as_mut()
        {
            cursor.resize(cursor.len() + remaining, 1);
        }
        let exact = encode_catalog_result(&result, usize::MAX).unwrap();
        assert_eq!(exact.len(), MAX_CONTROL_BYTES);
        assert_eq!(decode_catalog_result(&exact, usize::MAX).unwrap(), result);
        result.request = 128;
        assert_eq!(
            encode_catalog_result(&result, usize::MAX),
            Err(Error::FrameSize)
        );
        assert_eq!(
            decode_catalog_result(&result.encode_to_vec(), usize::MAX),
            Err(Error::FrameSize)
        );

        let invalid_pages: &[fn(&mut ControlCatalogPage)] = &[
            |p| p.room = "outside".into(),
            |p| p.view_revision = 0,
            |p| p.progress = None,
            |p| p.progress = Some(Progress::CoverageUnavailable(Default::default())),
            |p| p.progress = Some(Progress::NextCursor(vec![])),
            |p| p.progress = Some(Progress::NextCursor(vec![1; MAX_CATALOG_CURSOR_BYTES + 1])),
            |p| p.records.resize(MAX_CATALOG_ROWS + 1, p.records[0].clone()),
            |p| p.records[0].value = None,
        ];
        for invalidate in invalid_pages {
            let mut invalid = page.clone();
            invalidate(&mut invalid);
            result.outcome = Some(Outcome::Page(invalid));
            assert_eq!(encode_catalog_result(&result, len), Err(Error::Structure));
        }
    }

    #[test]
    fn resource_revision_and_result_version_are_independent_exact_u64s() {
        let mut intent = decode_intent(RETIRE, MAX_CONTROL_BYTES).unwrap();
        let mut result = decode_result(RETIRED, MAX_CONTROL_BYTES).unwrap();
        for (resource, revision, version) in
            [(u64::MAX, 1, 1), (1, u64::MAX, 2), (1, u64::MAX, u64::MAX)]
        {
            intent.resource = resource;
            intent.revision = revision;
            result.resource = resource;
            result.revision = revision;
            result.version = version;
            let encoded = encode_intent(&intent, MAX_CONTROL_BYTES).unwrap();
            assert_eq!(decode_intent(&encoded, MAX_CONTROL_BYTES).unwrap(), intent);
            let encoded = encode_result(&result, MAX_CONTROL_BYTES).unwrap();
            assert_eq!(decode_result(&encoded, MAX_CONTROL_BYTES).unwrap(), result);
        }
    }
}
