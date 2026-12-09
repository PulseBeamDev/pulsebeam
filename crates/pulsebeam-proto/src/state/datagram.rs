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

use super::{
    ControlIntent, ControlResult, FailureCode, ResourceSettings, control_intent, control_result,
    resource_settings, validation::is_application_name,
};

pub const MAX_CONTROL_BYTES: usize = 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    FrameSize,
    Encoding,
    Structure,
}

pub fn encode_intent(intent: &ControlIntent, max_rtp_payload: usize) -> Result<Vec<u8>, Error> {
    encode(intent, max_rtp_payload, valid_intent)
}

pub fn decode_intent(payload: &[u8], max_rtp_payload: usize) -> Result<ControlIntent, Error> {
    decode(payload, max_rtp_payload, valid_intent)
}

pub fn encode_result(result: &ControlResult, max_rtp_payload: usize) -> Result<Vec<u8>, Error> {
    encode(result, max_rtp_payload, valid_result)
}

pub fn decode_result(payload: &[u8], max_rtp_payload: usize) -> Result<ControlResult, Error> {
    decode(payload, max_rtp_payload, valid_result)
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

fn decode<T: Message + Default>(
    payload: &[u8],
    max_rtp_payload: usize,
    valid: fn(&T) -> bool,
) -> Result<T, Error> {
    check_size(payload.len(), max_rtp_payload)?;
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
            Some(Action::Retire(_)) => true,
            None => false,
        }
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
            Some(Outcome::Live(live)) => {
                valid_publication_id(&live.publication_id) && live.binding_id != 0
            }
            Some(Outcome::Retired(_)) => true,
            Some(Outcome::Failure(failure)) => {
                failure.code != 0
                    && FailureCode::try_from(failure.code).is_ok()
                    && failure.diagnostic.len() <= 256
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
    use super::*;
    use crate::state::{
        AudioReceiveOptions, ControlLive, ControlPublication, ControlSubscription, Failure,
        VideoReceiveOptions, control_intent::Action, control_result::Outcome,
        resource_settings::Receive,
    };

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
    const RETIRED: &[u8] = &[0x08, 9, 0x10, 4, 0x30, 2, 0x42, 0];
    const FAILED: &[u8] = &[0x08, 9, 0x10, 4, 0x30, 3, 0x4a, 2, 0x08, 2];

    fn settings(enabled: bool, receive: Option<Receive>) -> ResourceSettings {
        ResourceSettings {
            enabled: Some(enabled),
            receive,
        }
    }

    fn publication() -> ControlPublication {
        ControlPublication {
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
        let live = Outcome::Live(ControlLive {
            publication_id: "id".into(),
            binding_id: 11,
        });
        let failed = Outcome::Failure(Failure {
            code: FailureCode::PermissionDenied.into(),
            diagnostic: "".into(),
        });
        for (literal, revision, version, outcome) in [
            (LIVE, 2, 1, live),
            (RETIRED, 4, 2, Outcome::Retired(control_result::Retired {})),
            (FAILED, 4, 3, failed),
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
        for literal in [PUBLISH, SUBSCRIBE, RETIRE, LIVE, RETIRED, FAILED] {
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
                }));
            },
            |r| {
                r.outcome = Some(Outcome::Live(ControlLive {
                    publication_id: "x".repeat(129),
                    binding_id: 11,
                }));
            },
            |r| {
                r.outcome = Some(Outcome::Live(ControlLive {
                    publication_id: "id".into(),
                    binding_id: 0,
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
