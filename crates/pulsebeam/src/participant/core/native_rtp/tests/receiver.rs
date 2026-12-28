mod video;

use super::*;
use crate::fabric::{
    self,
    subscriber::{Interests, Target},
};
use pulsebeam_core::fabric::Profile;

struct Routes {
    publisher: fabric::Publisher,
    driver: fabric::Driver,
    interests: Interests,
    id: PublicationKey,
}

impl Routes {
    fn new(participant: &mut NativeParticipant, id: PublicationKey, profile: Profile) -> Self {
        let fabric = participant.fabric.get_or_insert_with(fabric::Control::new);
        let mut launched = fabric.capture_publication_actor();
        let actor = fabric.publication_actor(id, None).unwrap();
        Self {
            publisher: actor
                .publisher(fabric::Emission::new(profile, &[]).unwrap(), None)
                .unwrap(),
            driver: launched.try_recv().unwrap(),
            interests: Interests::default(),
            id,
        }
    }

    fn set(&mut self, participant: &mut NativeParticipant, references: &[u64]) {
        let targets = references
            .iter()
            .map(|&index| Target {
                connection: participant.connection_id,
                receiver: Some(resource(index)),
            })
            .collect();
        let change = self.interests.fixture_targets(self.id, &targets);
        for closed in change.closed {
            participant.retire_closed_direct_rtp(&closed);
        }
        let count = change.opened.len();
        for grant in change.opened {
            assert!(participant.install_direct_rtp(
                self.publisher.origin(),
                crate::participant::core::DirectInput::Local(None),
                grant,
            ));
        }
        self.driver.apply_changes();
        let mut settled = participant.settle_direct_installs().count();
        while settled < count {
            let next = participant.settle_direct_installs().count();
            assert!(next > 0);
            settled += next;
        }
        assert_eq!(settled, count);
    }
}

fn receiver_spec(
    track: PublicationKey,
    room: &str,
    mid: &str,
    ssrc: u32,
    enabled: bool,
) -> wire::ResourceSpec {
    let mut source = spec(enabled);
    source.settings.as_mut().unwrap().receive =
        Some(wire::resource_settings::Receive::Audio(Default::default()));
    let Some(resource_spec::Declaration::Publication(publication)) = source.declaration.take()
    else {
        panic!("source fixture")
    };
    let Some(wire::publication_spec::Kind::Audio(audio)) = publication.kind else {
        panic!("audio fixture")
    };
    let Some(wire::track_binding::Transport::Rtp(mut parameters)) =
        audio.binding.unwrap().transport
    else {
        panic!("RTP fixture")
    };
    parameters.mid = mid.into();
    parameters.encodings[0].ssrc = Some(ssrc);
    parameters.rtcp.as_mut().unwrap().cname = "component-receiver-cname".into();
    source.declaration = Some(resource_spec::Declaration::Subscription(
        wire::SubscriptionSpec {
            publication_id: track.as_str(),
            kind: wire::TrackKind::Audio as i32,
            source_room: room.into(),
            binding: Some(wire::TrackBinding {
                transport: Some(wire::track_binding::Transport::Rtp(parameters)),
            }),
        },
    ));
    source
}

fn desire(
    participant: &mut NativeParticipant,
    sink: &mut PipelineSinkRef<'_>,
    reference: u64,
    revision: u64,
    spec: Option<wire::ResourceSpec>,
) {
    participant.change(reference, revision, spec, sink);
    assert!(participant.disconnect_reason.is_none());
}

pub(super) fn check_prebound(source: &Track) {
    let mut participant = participant_with_capabilities(capabilities());
    let mut reports = std::collections::VecDeque::new();
    let mut sink = PipelineSinkRef::new(&mut reports, &participant);
    let id = source.id();
    let old = PublicationLifetime(2);
    let handle = PublicationLifetime(1);
    participant.expose(source.clone());
    assert!(!participant.native_receivers.contains_source(id));
    desire(
        &mut participant,
        &mut sink,
        1,
        1,
        Some(receiver_spec(
            id,
            source.meta().room.room.as_str(),
            "prebound",
            321,
            true,
        )),
    );
    assert!(matches!(
        participant.outcome(1, 1),
        wire::control_result::Outcome::Waiting(_)
    ));
    let mut routes = Routes::new(&mut participant, id, Profile::Opus);
    routes.set(&mut participant, &[1]);
    assert_eq!(participant.live(1, 1).publication_id, id.as_str());
    participant.apply(
        &mut sink,
        crate::participant::effect::ParticipantEffect::NativeSourceRemoved {
            publication_id: id,
            reference: resource(1),
        },
        old,
    );
    participant.pump(&mut sink);
    assert_eq!(participant.local_rtp_receiver(resource(1)), Some(handle));

    let references = (1..=fabric::MAX_BRANCHES as u64).collect::<Vec<_>>();
    for &reference in &references[1..] {
        desire(
            &mut participant,
            &mut sink,
            reference,
            reference,
            Some(receiver_spec(
                id,
                source.meta().room.room.as_str(),
                &format!("rx{reference}"),
                321 + u32::try_from(reference).unwrap(),
                true,
            )),
        );
    }
    routes.set(&mut participant, &references);
    for reference in references {
        assert_eq!(
            participant.live(reference, reference).publication_id,
            id.as_str()
        );
    }
}

pub(super) fn check(source: &Track) {
    let mut participant = participant_with_capabilities(capabilities());
    let mut reports = std::collections::VecDeque::new();
    let mut sink = PipelineSinkRef::new(&mut reports, &participant);
    let id = source.id();
    let handle = PublicationLifetime(1);
    participant.expose(source.clone());
    let first = receiver_spec(id, source.meta().room.room.as_str(), "listen", 321, true);
    pulsebeam_proto::state::validation::validate_spec(&first).expect("valid receiving fixture");
    desire(&mut participant, &mut sink, 1, 1, Some(first.clone()));
    assert!(
        matches!(participant.outcome(1, 1), wire::control_result::Outcome::Waiting(binding)
        if binding.publication_id == id.as_str() && binding.binding_id == resource(1))
    );
    let mid = Mid::new("listen").unwrap();
    assert_eq!(participant.transport.stream_tx_ssrc(mid), Some(321.into()));
    assert_eq!(participant.transport.sender_binding(mid), Some((321, 111)));
    assert_eq!(participant.local_rtp_receiver(resource(1)), None);
    let mut routes = Routes::new(&mut participant, id, Profile::Opus);
    routes.set(&mut participant, &[1]);
    assert_eq!(participant.live(1, 1).track, track_descriptor(source));
    desire(
        &mut participant,
        &mut sink,
        1,
        2,
        Some(receiver_spec(
            id,
            source.meta().room.room.as_str(),
            "changed",
            399,
            true,
        )),
    );
    participant.rejected(1, 2, wire::FailureCode::InvalidConfiguration);
    assert!(
        participant
            .transport
            .stream_tx_ssrc(Mid::new("changed").unwrap())
            .is_none()
    );
    assert_eq!(participant.transport.stream_tx_ssrc(mid), Some(321.into()));
    let second = receiver_spec(id, source.meta().room.room.as_str(), "second", 322, true);
    desire(&mut participant, &mut sink, 3, 3, Some(second));
    assert!(matches!(
        participant.outcome(3, 3),
        wire::control_result::Outcome::Waiting(_)
    ));
    routes.set(&mut participant, &[1, 3]);
    assert_eq!(participant.live(3, 3).publication_id, id.as_str());
    for reference in [1, 3] {
        assert_eq!(
            participant.local_rtp_receiver(resource(reference)),
            Some(handle)
        );
    }
    desire(
        &mut participant,
        &mut sink,
        4,
        4,
        Some(receiver_spec(
            id,
            source.meta().room.room.as_str(),
            "collision",
            322,
            true,
        )),
    );
    participant.gone(4, wire::FailureCode::Incompatible);
    assert!(
        participant
            .transport
            .stream_tx_ssrc(Mid::new("collision").unwrap())
            .is_none()
    );
    assert_eq!(
        participant
            .transport
            .stream_tx_ssrc(Mid::new("second").unwrap()),
        Some(322.into())
    );
    video::check(&mut participant, &mut sink, source);
    desire(
        &mut participant,
        &mut sink,
        1,
        13,
        Some(receiver_spec(
            id,
            source.meta().room.room.as_str(),
            "listen",
            321,
            false,
        )),
    );
    participant.live(1, 13);
    routes.set(&mut participant, &[3]);
    assert_eq!(participant.local_rtp_receiver(resource(1)), None);
    assert_eq!(participant.local_rtp_receiver(resource(3)), Some(handle));
    desire(&mut participant, &mut sink, 1, 14, Some(first));
    assert!(matches!(
        participant.outcome(1, 14),
        wire::control_result::Outcome::Waiting(_)
    ));
    routes.set(&mut participant, &[1, 3]);
    participant.live(1, 14);
    assert_eq!(participant.local_rtp_receiver(resource(1)), Some(handle));
    desire(&mut participant, &mut sink, 1, 15, None);
    assert!(participant.transport.stream_tx_ssrc(mid).is_none());
    assert!(
        participant
            .transport
            .stream_tx_ssrc(Mid::new("second").unwrap())
            .is_some()
    );
    assert_eq!(sink.owned_unsubscribes(), [5, 7, 1].map(resource));
    participant.complete_native_resource_cutoff(resource(1), true);
    assert!(matches!(
        participant.outcome(1, 15),
        wire::control_result::Outcome::Retired(_)
    ));
    routes.set(&mut participant, &[3]);
    assert_eq!(participant.local_rtp_receiver(resource(1)), None);
    assert_eq!(participant.local_rtp_receiver(resource(3)), Some(handle));
    participant.native_source_removed(resource(3), id, handle);
    participant.pump(&mut sink);
    assert!(
        participant
            .transport
            .stream_tx_ssrc(Mid::new("second").unwrap())
            .is_none()
    );
    assert_eq!(sink.owned_unsubscribes(), [5, 7, 1, 3].map(resource));
    assert!(participant.disconnect_reason.is_none());
}
