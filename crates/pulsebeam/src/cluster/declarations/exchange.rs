//! Declaration framing on a single authenticated Link control lane.

use std::{collections::BTreeSet, num::NonZeroU64 as Revision};

use pulsebeam_core::identity::{ProjectId, RoomId};
use pulsebeam_fabric::declarations::{Exchange as Reducer, Finalized, Frame};
use pulsebeam_link::{CONTROL_FRAME_BYTES, LinkTime, PeerControl};
use pulsebeam_runtime::time::Instant;

use super::{Declaration, Role};

const TAG: &[u8] = &[1, 0x10];

pub(crate) struct Exchange(Reducer);

impl Exchange {
    pub(crate) fn new(local: Role, peer: Role) -> Self {
        Self(Reducer::new(local, peer))
    }

    pub(crate) fn receive(&mut self, bytes: &[u8], now: Instant) -> bool {
        let Some(body) = bytes.strip_prefix(TAG) else {
            return false;
        };
        if bytes.len() <= CONTROL_FRAME_BYTES
            && let Ok(frame) = serde_json::from_slice::<Frame>(body)
        {
            self.0.receive(frame, now);
        }
        true
    }

    pub(crate) fn step(
        &mut self,
        desired: &BTreeSet<Declaration>,
        has_local: impl Fn(Declaration) -> bool,
        lane: &PeerControl,
        expires: LinkTime,
        now: Instant,
    ) {
        self.0.step(desired, has_local, now, |frame| {
            let mut bytes = TAG.to_vec();
            serde_json::to_writer(&mut bytes, &frame).is_ok()
                && lane.try_send(bytes.into_boxed_slice(), expires).is_ok()
        });
    }

    pub(crate) fn published_queryable(
        &self,
        id: Revision,
        project: ProjectId,
        room: RoomId,
        now: Instant,
    ) -> bool {
        self.0.published_queryable(id, project, room, now)
    }

    pub(crate) fn ready(&self, declaration: Declaration, now: Instant) -> Option<Finalized> {
        self.0.ready(declaration, now)
    }
}

#[cfg(test)]
mod association_tests;

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use pulsebeam_link::StreamControl;

    use super::super::Kind;
    use super::*;

    fn assert_wire(bytes: &[u8], body: &str) {
        assert_eq!(&bytes[..2], &[1, 0x10]);
        assert_eq!(&bytes[2..], body.as_bytes());
    }

    #[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
    async fn missing_delta_resyncs_only_its_scoped_interest() {
        async fn next(stream: &mut StreamControl) -> Box<[u8]> {
            pulsebeam_runtime::time::timeout(Duration::ZERO, stream.directions().0.recv())
                .await
                .expect("expected a queued declaration frame")
                .unwrap()
                .0
        }
        let limit = std::num::NonZeroUsize::new(CONTROL_FRAME_BYTES).unwrap();
        let (lane_a, mut stream_a) = StreamControl::new_authenticated(limit);
        let (lane_b, mut stream_b) = StreamControl::new_authenticated(limit);
        let mut a = Exchange::new(Role::Edge, Role::Router);
        let mut b = Exchange::new(Role::Router, Role::Edge);
        let wanted = Declaration {
            project: ProjectId::new(),
            room: RoomId::new("watch").unwrap(),
            kind: Kind::Queryable,
        };
        let other = Declaration {
            project: ProjectId::new(),
            ..wanted
        };
        let desired = BTreeSet::from([wanted, other]);
        let idle = BTreeSet::new();
        let now = Instant::now();
        let ttl = LinkTime::from_nanos(u64::MAX);
        a.step(&desired, |_| false, &lane_a, ttl, now);
        for _ in &desired {
            assert!(b.receive(&next(&mut stream_a).await, now));
        }
        b.step(&idle, |key| key == other, &lane_b, ttl, now);
        for _ in &desired {
            assert!(a.receive(&next(&mut stream_b).await, now));
        }
        let wanted_id = a
            .ready(wanted, now)
            .filter(|cut| !cut.present)
            .unwrap()
            .interest;
        let other_cut = a.ready(other, now).filter(|cut| cut.present).unwrap();
        assert!(b.published_queryable(other_cut.interest, other.project, other.room, now));
        assert!(!b.published_queryable(other_cut.interest, wanted.project, wanted.room, now));

        // Model losing one accepted delta before delivery. The next legitimate
        // update for that interest reveals the gap without touching the other cut.
        b.step(&idle, |_| true, &lane_b, ttl, now);
        drop(next(&mut stream_b).await);
        b.step(&idle, |key| key == other, &lane_b, ttl, now);
        assert!(a.receive(&next(&mut stream_b).await, now));
        assert!(a.ready(wanted, now).is_none());
        assert_eq!(
            a.ready(other, now).unwrap().fresh_until,
            other_cut.fresh_until
        );

        a.step(&desired, |_| false, &lane_a, ttl, now);
        assert!(b.receive(&next(&mut stream_a).await, now));
        assert!(
            pulsebeam_runtime::time::timeout(Duration::ZERO, stream_a.directions().0.recv())
                .await
                .is_err()
        );
        b.step(&idle, |key| key == other, &lane_b, ttl, now);
        assert!(a.receive(&next(&mut stream_b).await, now));
        let resynced = a.ready(wanted, now).unwrap();
        assert_eq!(resynced.interest, wanted_id);
        assert_eq!(resynced.changed_at, Revision::new(4).unwrap());
        assert!(!resynced.present);
        let unaffected = a.ready(other, now).unwrap();
        assert_eq!(unaffected.interest, other_cut.interest);
        assert_eq!(unaffected.changed_at, other_cut.changed_at);
        assert_eq!(unaffected.fresh_until, other_cut.fresh_until);
    }

    #[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
    async fn scoped_interest_final_delta_and_withdraw_use_one_lane() {
        let limit = std::num::NonZeroUsize::new(pulsebeam_link::CONTROL_FRAME_BYTES).unwrap();
        let (lane_a, mut stream_a) = StreamControl::new_authenticated(limit);
        let (lane_b, mut stream_b) = StreamControl::new_authenticated(limit);
        let mut a = Exchange::new(Role::Edge, Role::Router);
        let mut b = Exchange::new(Role::Router, Role::Edge);
        let wanted = Declaration {
            project: ProjectId::new(),
            room: RoomId::new("watched").unwrap(),
            kind: Kind::Queryable,
        };
        let other = Declaration {
            room: RoomId::new("other").unwrap(),
            ..wanted
        };
        let desired = BTreeSet::from([wanted]);
        let now = Instant::now();
        let ttl = LinkTime::from_nanos(u64::MAX);
        a.step(&desired, |_| false, &lane_a, ttl, now);
        let (request, _) = stream_a.directions().0.recv().await.unwrap();
        assert_wire(
            &request,
            &format!(
                r#"{{"op":"interest","id":1,"scope":{{"project":"{}","room":"watched","kind":"queryable","mode":"current_future"}}}}"#,
                wanted.project
            ),
        );
        let idle = BTreeSet::new();
        let mut wrong_role = Exchange::new(Role::Edge, Role::Edge);
        assert!(wrong_role.receive(&request, now));
        wrong_role.step(
            &idle,
            |_| panic!("polled a nonadjacent peer"),
            &lane_b,
            ttl,
            now,
        );
        assert!(!b.receive(&request[2..], now));
        let mut oversized = request.to_vec();
        oversized.resize(CONTROL_FRAME_BYTES + 1, b' ');
        assert!(b.receive(&oversized, now));
        let mut unknown_field = request.to_vec();
        unknown_field.pop();
        unknown_field.extend_from_slice(br#", "unknown": true}"#);
        assert!(b.receive(&unknown_field, now));
        b.step(
            &idle,
            |_| panic!("polled an invalid interest"),
            &lane_b,
            ttl,
            now,
        );

        assert!(b.receive(&request, now));
        assert!(a.ready(wanted, now).is_none());

        b.step(&idle, |key| key == other, &lane_b, ttl, now);
        let (finalized, _) = stream_b.directions().0.recv().await.unwrap();
        assert_wire(
            &finalized,
            r#"{"op":"final","id":1,"revision":1,"present":false}"#,
        );
        b.step(&idle, |key| key == wanted, &lane_b, ttl, now);
        let (changed, _) = stream_b.directions().0.recv().await.unwrap();
        assert_wire(
            &changed,
            r#"{"op":"delta","id":1,"base":1,"revision":2,"present":true}"#,
        );
        assert!(a.receive(&finalized, now));
        assert_eq!(
            a.ready(wanted, now)
                .map(|cut| (cut.changed_at, cut.present)),
            Some((Revision::MIN, false))
        );
        assert!(a.receive(&changed, now));
        assert_eq!(
            a.ready(wanted, now)
                .map(|cut| (cut.changed_at, cut.present)),
            Some((Revision::new(2).unwrap(), true))
        );
        assert!(a.ready(other, now).is_none());

        let now = now + Duration::from_secs(2);
        a.step(&desired, |_| false, &lane_a, ttl, now);
        let (refresh, _) = stream_a.directions().0.recv().await.unwrap();
        assert!(b.receive(&refresh, now));
        b.step(&idle, |key| key == wanted, &lane_b, ttl, now);
        let (unchanged, _) = stream_b.directions().0.recv().await.unwrap();
        assert!(a.receive(&unchanged, now));
        let cut = a.ready(wanted, now).unwrap();
        assert_eq!(cut.changed_at, Revision::new(2).unwrap());
        assert_eq!(cut.fresh_until, now + Duration::from_secs(6));

        a.step(&idle, |_| false, &lane_a, ttl, now);
        let (withdraw, _) = stream_a.directions().0.recv().await.unwrap();
        assert_wire(&withdraw, r#"{"op":"withdraw","id":1}"#);
        assert!(b.receive(&withdraw, now));
        assert!(b.receive(&request, now));
        b.step(
            &idle,
            |_| panic!("polled a withdrawn interest"),
            &lane_b,
            ttl,
            now,
        );
        assert!(a.ready(wanted, now).is_none());
    }
}
