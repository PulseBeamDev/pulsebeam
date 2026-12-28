use std::num::{NonZeroU64, NonZeroUsize};

use super::*;
use crate::client::native::ExecutionCompletion;
use crate::client::policy::{PublicationExecution, ResourceObservation};
use crate::client::track::TrackMeta;
use pulsebeam_core::identity::{ConnectionId, ParticipantId, RoomId, TrackId, TrackKind};
use wire::{control_intent::Action, control_result::Outcome, resource_request::Attachment};

const NOW: u64 = 100;

pub(super) fn datagrams(capacity: usize) -> NativeSession {
    let mut model = NativeSession::new(
        crate::client::native::fixture::STORAGE,
        NonZeroU64::MIN,
        NonZeroUsize::new(capacity).unwrap(),
        ResourceCarrier::Native,
    );
    model
        .authorization(10_000, 1, crate::client::native::fixture::permissions())
        .unwrap();
    model
}

pub(super) fn resolve(
    model: &mut NativeSession,
    resource: u64,
    revision: u64,
    spec: wire::ResourceSpec,
    now: u64,
) -> Option<wire::ControlResult> {
    use wire::resource_spec::Declaration;
    let action = match spec.declaration.as_ref().unwrap() {
        Declaration::Publication(publication) => {
            let Some(wire::publication_spec::Kind::Data(data)) = &publication.kind else {
                panic!("topic")
            };
            Action::Publication(wire::ControlPublication {
                name: publication.track_id.clone(),
                profile_id: 1,
                settings: spec.settings,
                opaque: data.opaque,
                binding_id: None,
            })
        }
        Declaration::Subscription(sub) => Action::Subscription(wire::ControlSubscription {
            room: sub.source_room.clone(),
            publication_id: sub.publication_id.clone(),
            profile_id: 1,
            settings: spec.settings,
            binding_id: None,
        }),
        _ => panic!("media execution"),
    };
    let (command, result) = model
        .apply_control_intent(
            request(wire::ControlIntent {
                resource,
                revision,
                action: Some(action),
            }),
            now,
            |_, _| Ok(spec),
        )
        .unwrap();
    assert!(command.is_none());
    result
}

pub(super) fn cutoff(model: &mut NativeSession, resource: u64, revision: u64) {
    let (command, result) = reoffer(model, retire(resource, revision));
    assert!(
        matches!(command.unwrap().into_action(),ExecutionAction::Retire(scope) if scope.binding==resource)
    );
    assert!(result.is_none());
}

#[test]
fn web_datagrams_require_a_web_resource_key() {
    let mut model = NativeSession::new(
        crate::client::native::fixture::STORAGE,
        NonZeroU64::MIN,
        NonZeroUsize::MIN,
        ResourceCarrier::Web,
    );
    model
        .authorization(10000, 1, crate::client::native::fixture::permissions())
        .unwrap();
    let reserved = wire::datagram::WEB_RESOURCE_KEY_BIT + 1;
    assert!(matches!(
        model.apply_control_intent(request(present(1, 1, "foreign", true)), NOW, |_, _| {
            panic!("invalid key reached execution");
        }),
        Err(InputError::Resource(Refusal::Structure))
    ));
    assert!(apply(&mut model, present(reserved, 1, "datagram", true)).is_none());
    assert!(model.rows.contains_key(&Key::Owned(reserved)));
}

fn request(intent: wire::ControlIntent) -> wire::ResourceRequest {
    wire::ResourceRequest {
        generation: 1,
        intent: Some(intent),
        attachment: None,
    }
}

fn present(resource: u64, revision: u64, name: &str, enabled: bool) -> wire::ControlIntent {
    wire::ControlIntent {
        resource,
        revision,
        action: Some(Action::Publication(wire::ControlPublication {
            opaque: Some(wire::OpaqueOptions::topic(wire::DataDelivery::Ordered)),
            name: name.into(),
            profile_id: 1,
            settings: publication(name, enabled).settings,
            binding_id: None,
        })),
    }
}

pub(super) fn retire(resource: u64, revision: u64) -> wire::ControlIntent {
    wire::ControlIntent {
        resource,
        revision,
        action: Some(Action::Retire(wire::control_intent::Retire {})),
    }
}

fn apply(model: &mut NativeSession, intent: wire::ControlIntent) -> Option<wire::ControlResult> {
    let (command, result) = model
        .apply_control_intent(request(intent), NOW, |request, attached| {
            let intent = request.intent.as_ref().unwrap();
            let Some(Action::Publication(value)) = &intent.action else {
                panic!("publication fixture");
            };
            if let Some(spec) = attached {
                assert!(matches!(
                    spec.declaration.as_ref(),
                    Some(wire::resource_spec::Declaration::Publication(_))
                ));
            }
            Ok(publication(
                &value.name,
                value.settings.as_ref().unwrap().enabled.unwrap(),
            ))
        })
        .unwrap();
    assert!(command.is_none());
    result
}

pub(super) fn reoffer(
    model: &mut NativeSession,
    intent: wire::ControlIntent,
) -> (Option<ExecutionCommand>, Option<wire::ControlResult>) {
    model
        .apply_control_intent(request(intent), NOW, |_, _| {
            panic!("replay, retirement or consumed lifetime")
        })
        .unwrap()
}

fn complete_publication(
    model: &mut NativeSession,
    work: Preparation,
    label: &str,
    enabled: bool,
) -> String {
    let room = RoomId::new("room").unwrap();
    let origin = ParticipantId::new("owner").unwrap();
    let connection = ConnectionId::new();
    let id =
        crate::client::track::test_utils::fixture_publication(connection, TrackKind::Data, label);
    let track = Track::opaque(
        TrackMeta {
            room: crate::client::track::ProjectRoomKey::fixture(room),
            id,
            origin,
            connection_id: connection,
            track_id: Some(TrackId::new(label).unwrap()),
        },
        wire::DataTrack::topic(wire::DataDelivery::Ordered),
        NonZeroU64::new(work.reference),
    );
    model
        .observe_completion(ExecutionCompletion {
            work,
            result: Ok(ResourceExecution::Publication(Box::new(
                PublicationExecution {
                    track,
                    enabled,
                    active: enabled,
                },
            ))),
            released: false,
            unix_now: NOW,
        })
        .unwrap();
    id.as_str()
}

#[test]
fn revisions_are_independent_and_exact_replay_reoffers_the_owned_result() {
    let mut model = datagrams(8);
    let a = present(1, 12, "first", true);
    const SECOND: u64 = u64::MAX;
    let b = present(SECOND, 12, "second", true);
    assert_eq!(apply(&mut model, a.clone()), None);
    let held = model.take_preparation().unwrap().unwrap();
    // Hold the first ready-to-submit command. It must not gate resource 2.
    let command = model.compile_execution(&held, None, |_| None).unwrap();
    assert_eq!(apply(&mut model, b.clone()), None);
    for rejected in [
        present(1, 11, "first", true),
        present(SECOND, 11, "second", true),
        present(1, 12, "first", false),
    ] {
        assert!(matches!(
            model.apply_control_intent(request(rejected), NOW, |_, _| panic!("must not resolve")),
            Err(InputError::Resource(Refusal::Stale | Refusal::Changed))
        ));
    }
    assert!(matches!(
        model.apply_control_intent(
            wire::ResourceRequest {
                attachment: Some(Attachment::Native(wire::NativeRtpInstance {
                    require_descriptor: false,
                    mid: "changed".into(),
                    primary: 17,
                    repair: None,
                    cname: "client".into()
                })),
                ..request(a.clone())
            },
            NOW,
            |_, _| panic!("a replay cannot replace attachment facts"),
        ),
        Err(InputError::Resource(Refusal::Changed))
    ));
    assert!(model.command_current(&command, NOW).unwrap());
    let independent = model.take_preparation().unwrap().unwrap();
    assert_eq!((independent.reference, independent.revision), (SECOND, 12));
    assert!(model.control_result(1, NOW).is_none());
    let b_publication = complete_publication(&mut model, independent, "second", true);
    let b_result = model.control_result(SECOND, NOW).unwrap();
    assert_eq!(b_result.resource, SECOND);
    assert_eq!(
        b_result.outcome,
        Some(Outcome::Live(wire::ControlLive {
            publication_id: b_publication.clone(),
            binding_id: SECOND,
            track: Some(wire::Track {
                publication_id: b_publication,
                kind: Some(wire::track::Kind::Data(wire::DataTrack::topic(
                    wire::DataDelivery::Ordered
                ))),
                ..super::source(SECOND, "second")
            }),
            activity: None,
        }))
    );

    // The handler may have lost that result. The exact replay neither resolves
    // a slot nor enqueues an execution command and returns the same version.
    let row = &model.rows[&Key::Owned(SECOND)];
    assert!(
        matches!(&row.value.value, Some(wire::confirmed_state::Value::Owned(live)) if live.spec.is_none())
    );
    let version = model.version;
    let b_version = b_result.version;
    let retained = model.retained_bytes;
    let (command, replay) = reoffer(&mut model, b.clone());
    assert!(command.is_none());
    assert_eq!(replay, Some(b_result));
    assert_eq!(model.retained_bytes, retained);
    assert_eq!(model.version, version);
    assert!(model.take_preparation().unwrap().is_none());
    assert!(reoffer(&mut model, a).1.is_none());

    // Receiver facts cannot turn a publication into a waiting receive.
    model
        .observe_resource(ResourceObservation::Receiver {
            binding: SECOND,
            execution: crate::client::policy::ReceiverExecution {
                source: crate::client::track::test_utils::fixture_publication(
                    ConnectionId::new(),
                    TrackKind::Data,
                    "second",
                ),
                enabled: true,
                ready: false,
            },
        })
        .unwrap();
    assert_eq!(reoffer(&mut model, b.clone()).1.unwrap().version, b_version);

    // The same retry also reconciles a lost unsolicited end observation,
    // but only after confirmed cutoff.
    assert!(
        model
            .observe_resource(ResourceObservation::Ended { binding: SECOND })
            .unwrap()
            .is_some()
    );
    assert!(reoffer(&mut model, b.clone()).1.is_none());
    model
        .observe_resource(ResourceObservation::Released { binding: SECOND })
        .unwrap();
    let ended = reoffer(&mut model, b).1.unwrap();
    assert_eq!(ended.revision, 12);
    assert!(ended.version > b_version);
    assert!(
        matches!(ended.outcome, Some(Outcome::Gone(error)) if error.code() == wire::FailureCode::ResourceGone)
    );
}

#[test]
fn supersession_and_retirement_fence_delayed_execution_facts() {
    let mut model = datagrams(8);
    apply(&mut model, present(7, 12, "camera", true));
    let old = model.take_preparation().unwrap().unwrap();
    let command = model.compile_execution(&old, None, |_| None).unwrap();
    assert!(model.command_current(&command, NOW).unwrap());
    assert_eq!(apply(&mut model, present(7, 13, "camera", false)), None);
    assert!(model.preparation_spec(&old).is_none());
    // The old command had already been admitted. Its success cannot confirm the
    // replacement, and still releases the preparation lane for that resource.
    complete_publication(&mut model, old, "camera", true);
    assert!(model.control_result(7, NOW).is_none());
    let newer = model.take_preparation().unwrap().unwrap();
    assert_eq!((newer.reference, newer.revision), (7, 13));
    assert!(model.preparation_spec(&newer).is_some());

    let retirement = retire(7, 14);
    let (command, pending) = reoffer(&mut model, retirement.clone());
    assert!(
        matches!(command.unwrap().into_action(), ExecutionAction::Retire(scope)
        if scope.binding == 7 && scope.sequence > newer.scope().sequence)
    );
    assert!(pending.is_none());
    let sequence = model.execution_sequence;
    assert!(matches!(reoffer(&mut model, retirement), (None, None)));
    let latest = retire(7, 15);
    assert!(matches!(
        model.apply_control_intent(request(latest.clone()), NOW, |_, _| panic!(
            "cutoff pending"
        )),
        Err(InputError::Resource(Refusal::Settling))
    ));
    assert_eq!(model.execution_sequence, sequence);
    complete_publication(&mut model, newer, "camera", false);
    assert!(model.control_result(7, NOW).is_none());
    assert!(model.take_preparation().unwrap().is_none());
    model
        .observe_resource(ResourceObservation::Released { binding: 7 })
        .unwrap();
    assert!(!model.rows.contains_key(&Key::Owned(7)));
    let (command, result) = reoffer(&mut model, latest);
    assert!(command.is_none());
    let result = result.unwrap();
    assert_eq!(result.revision, 15);
    assert!(matches!(result.outcome, Some(Outcome::Retired(_))));
    assert!(
        matches!(reoffer(&mut model, present(7, 16, "camera", true)), (None, Some(result))
        if matches!(result.outcome.as_ref(), Some(Outcome::Gone(error)) if error.code() == wire::FailureCode::ResourceGone))
    );
    assert!(model.take_preparation().unwrap().is_none());
    assert_eq!(model.execution_sequence, sequence);
}

#[test]
fn retirement_before_install_remembers_the_lifetime_without_an_execution_row() {
    let mut model = datagrams(8);
    let retire = retire(u64::MAX, 2);
    let (command, result) = reoffer(&mut model, retire.clone());
    assert!(command.is_none());
    assert!(matches!(
        result.as_ref().unwrap().outcome,
        Some(Outcome::Retired(_))
    ));
    assert!(!model.rows.contains_key(&Key::Owned(u64::MAX)));
    assert_eq!(reoffer(&mut model, retire).1, result);
    assert!(matches!(
        model.apply_control_intent(
            request(present(u64::MAX, 1, "late", true)),
            NOW,
            |_, _| panic!("stale")
        ),
        Err(InputError::Resource(Refusal::Stale))
    ));
    assert!(
        matches!(reoffer(&mut model, present(u64::MAX, 3, "late", true)), (None, Some(result))
        if matches!(result.outcome.as_ref(), Some(Outcome::Gone(error)) if error.code() == wire::FailureCode::ResourceGone))
    );
    assert!(model.take_preparation().unwrap().is_none());
    assert!(model.publications.is_empty());
    assert_eq!(model.execution_sequence, 0);
}

#[test]
fn typed_resolution_failure_fences_superseded_preparation_without_touching_the_binding() {
    let mut model = datagrams(8);
    apply(&mut model, present(4, 1, "camera", true));
    let old = model.take_preparation().unwrap().unwrap();
    let command = model.compile_execution(&old, None, |_| None).unwrap();
    let bad = present(4, 2, "camera", false);
    let (cutoff, result) = model
        .apply_control_intent(request(bad.clone()), NOW, |_, binding| {
            assert!(binding.is_some());
            Err(wire::FailureCode::Incompatible)
        })
        .unwrap();
    assert!(cutoff.is_none());
    assert!(
        matches!(result.as_ref().unwrap().outcome, Some(Outcome::Failure(ref error))
        if error.code() == wire::FailureCode::Incompatible)
    );
    assert!(!model.command_current(&command, NOW).unwrap());
    assert!(model.take_preparation().unwrap().is_none());
    assert_eq!(reoffer(&mut model, bad).1, result);
    assert!(apply(&mut model, present(4, 3, "camera", true)).is_none());
    let corrected = model.take_preparation().unwrap().unwrap();
    assert_eq!(corrected.revision, 3);
    complete_publication(&mut model, corrected, "camera", true);
    let ready = model.control_result(4, NOW).unwrap();
    assert!(matches!(ready.outcome, Some(Outcome::Live(live)) if live.binding_id == 4));
}

#[test]
fn revocation_supersedes_a_refused_edit_only_after_cutoff() {
    use super::permissions::{permissions, settle_sweep};
    use pulsebeam_core::auth::grants::Action as GrantAction;

    let mut model = datagrams(8);
    assert!(settle_sweep(&mut model).is_empty());
    apply(&mut model, present(4, 1, "camera", true));
    let work = model.take_preparation().unwrap().unwrap();
    complete_publication(&mut model, work, "camera", true);
    let edit = present(4, 2, "camera", false);
    let (_, refused) = model
        .apply_control_intent(request(edit.clone()), NOW, |_, _| {
            Err(wire::FailureCode::Incompatible)
        })
        .unwrap();
    let refused = refused.unwrap();
    assert!(matches!(refused.outcome, Some(Outcome::Failure(_))));
    assert_eq!(reoffer(&mut model, edit.clone()).1, Some(refused.clone()));

    model
        .authorization(
            10_000,
            2,
            permissions(GrantAction::Publish, None, Some("other")),
        )
        .unwrap();
    let mut commands = settle_sweep(&mut model);
    assert_eq!(commands.len(), 1);
    assert!(
        matches!(commands.pop().unwrap().into_action(), ExecutionAction::Retire(scope) if scope.binding == 4)
    );
    assert!(reoffer(&mut model, edit.clone()).1.is_none());
    model
        .observe_resource(ResourceObservation::Released { binding: 4 })
        .unwrap();
    assert!(!model.rows.contains_key(&Key::Owned(4)));
    let gone = reoffer(&mut model, edit).1.unwrap();
    assert_eq!(gone.revision, refused.revision);
    assert!(gone.version > refused.version);
    assert!(
        matches!(gone.outcome, Some(Outcome::Gone(cause)) if cause.code() == wire::FailureCode::PermissionDenied)
    );
}

#[test]
fn full_history_rejects_unseen_lifetimes_without_forgetting_retirements() {
    let mut model = datagrams(1);
    let known = retire(7, 9);
    let ready = reoffer(&mut model, known.clone()).1;
    assert!(matches!(
        model.apply_control_intent(request(retire(8, 1)), NOW, |_, _| panic!("retirement")),
        Err(InputError::Resource(Refusal::Capacity))
    ));
    assert_eq!(reoffer(&mut model, known).1, ready);
    assert!(model.control_revision(8).is_none());
    assert!(model.publications.is_empty());
    assert_eq!(model.execution_sequence, 0);
}
