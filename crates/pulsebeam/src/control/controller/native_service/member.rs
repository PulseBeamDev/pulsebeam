use super::*;
use crate::{
    cluster::fabric::{
        edge::{Grant, Publication},
        provision::InterestLease,
    },
    control::lifecycle::TrackLifecycle,
    track::Track,
};
use pulsebeam_runtime::sync::watch;
use std::task::Poll;

/// A literal Subscribe lookup can precede the first publication. Project its
/// name without a selection. Only the separately installed receiver names P.
pub(super) struct Read {
    _interest: InterestLease,
    matches: watch::Receiver<Option<Vec<Publication>>>,
}

impl Read {
    pub(super) fn open(
        lifecycle: &TrackLifecycle,
        name: SourceLookupKey,
        lease: &AuthorizationLease,
    ) -> Option<Self> {
        let (_, selector) = InterestKey::Exact(name).project_selector()?;
        if lease.authority.project_id != name.room.project
            || !lease
                .permissions()
                .allows_selector_match(name.room.project, selector, name)
        {
            return None;
        }
        let filter = selector.pattern().selector(name.room, None)?;
        let expiry = lease.expiry();
        let (interest, prepared) = lifecycle.member_interest()?;
        let (writer, matches) = watch::channel(None);
        prepared
            .submit(move |_| {
                Ok(Grant::observe(filter, move |publication| {
                    !expiry.is_expired_at(
                        SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_secs(),
                    ) && SourceLookupKey::resolve(name.room, publication) == Some(name)
                })
                .with_view(move |revision, records| {
                    writer.send_replace(revision.map(|_| records.cloned().collect()));
                }))
            })
            .ok()?;
        Some(Self {
            _interest: interest,
            matches,
        })
    }

    pub(super) fn active(&self) -> bool {
        self.matches.has_changed().is_ok()
    }

    pub(super) fn resolve<'a>(
        &self,
        lifecycle: &'a TrackLifecycle,
        name: SourceLookupKey,
        track: Option<&'a Track>,
    ) -> Poll<Option<&'a Track>> {
        if !self.active() {
            return Poll::Pending;
        }
        let view = self.matches.borrow();
        let Some(matches) = &*view else {
            return Poll::Pending;
        };
        match track {
            Some(track)
                if matches.iter().any(|publication| {
                    lifecycle
                        .declared_source(name.room, publication)
                        .is_some_and(|candidate| candidate.id() == track.id())
                }) =>
            {
                Poll::Ready(Some(track))
            }
            None if matches.is_empty() => Poll::Ready(None),
            // The ownership image and the declaration arrive independently.
            _ => Poll::Pending,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{cluster::fabric::provision::tests::isolated, entity::RoomId};
    use pulsebeam_runtime::sync::CancellationToken;

    #[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
    async fn pending_name_requires_subscribe_and_retries_share_only_a_live_lease() {
        let room = ProjectRoomKey::fixture(RoomId::new("stage").unwrap());
        let directory = tempfile::tempdir().unwrap();
        let host = isolated(directory.path(), room.fabric_namespace())
            .await
            .unwrap();
        let lifecycle = TrackLifecycle::with_publishers(Some(host.registrar().unwrap()));
        let source = SourceLookupKey {
            room,
            participant: ParticipantId::new("publisher").unwrap(),
            kind: TrackKind::Data,
            track_id: TrackId::new("topic").unwrap(),
        };
        let viewer = ParticipantId::new("viewer").unwrap();
        let mut auth = *AuthorizationLease::fixture(room.into(), viewer).authority;
        let mut grant = |action: &str| {
            auth.grants = serde_json::from_value(serde_json::json!([{
                "rooms":["stage"], "allow":[action], "participant":"publisher"
            }]))
            .unwrap();
            AuthorizationLease::from_verified(auth.clone(), SystemTime::now(), Instant::now())
                .unwrap()
        };
        assert!(Read::open(&lifecycle, source, &grant("discover")).is_none());
        let lease = grant("subscribe");
        assert!(
            Read::open(
                &lifecycle,
                SourceLookupKey {
                    participant: viewer,
                    ..source
                },
                &lease
            )
            .is_none()
        );
        let member = Some((&lifecycle, &lease));
        let mut index = SourceLookupIndex::default();
        let connection = ConnectionId::new();
        let stop = CancellationToken::new();
        let (result, ()) = pulsebeam_runtime::join!(host.run(stop.clone(), |_, _| {}), async {
            let now = Instant::now();
            let first = index
                .refresh_reads(connection, 1, now, vec![source, source], member)
                .unwrap();
            let owner = index.read_owner(connection, source, 1, now).unwrap();
            assert_eq!(index.member_reads.len(), 1);
            let read = index.member_reads.get_mut(&owner).unwrap();
            assert!(read.resolve(&lifecycle, source, None).is_pending());
            read.matches.changed().await.unwrap();
            assert!(matches!(
                read.resolve(&lifecycle, source, None),
                Poll::Ready(None)
            ));
            let retry = now + Duration::from_secs(2);
            index.refresh_reads(connection, 1, retry, vec![source], member);
            let next = index
                .refresh_reads(connection, 1, first, vec![], member)
                .unwrap();
            assert_eq!(index.read_owner(connection, source, 1, first), Some(owner));
            assert!(
                index
                    .refresh_reads(connection, 1, next, vec![], member)
                    .is_none()
            );
            assert!(index.member_reads.is_empty());
            index.refresh_reads(connection, 1, next, vec![source], member);
            assert_ne!(
                index.read_owner(connection, source, 1, next).unwrap(),
                owner
            );
            index.revoke_reads(connection);
            assert!(index.member_reads.is_empty());
            assert!(index.by_owner.is_empty());
            stop.cancel();
        });
        result.unwrap();
    }
}
