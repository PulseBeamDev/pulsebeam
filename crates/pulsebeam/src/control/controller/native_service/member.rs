use super::*;
use crate::{
    cluster::fabric::{edge::Publication, provision::InterestLease},
    control::lifecycle::{SelectorPage, TrackLifecycle},
    entity::{PublicationId, TrackScope},
    track::Track,
};
use pulsebeam_core::fabric::discovery::{Snapshot, View};
use pulsebeam_runtime::sync::watch;
use std::task::Poll;

/// Literal lookups and selectors resolve names, never packet selections.
pub(super) struct Read {
    subscription: pulsebeam_app::owner::Subscription,
    _interest: InterestLease,
    pub(super) delegated: Option<PublicationId>,
    matches: watch::Receiver<Snapshot>,
}

impl Read {
    pub(super) fn open(
        lifecycle: &TrackLifecycle,
        name: SourceLookupKey,
        app: &pulsebeam_app::owner::Owner,
        delegated: Option<Publication>,
    ) -> Option<Self> {
        let (_, selector) = InterestKey::Exact(name).project_selector()?;
        if app.authority().project_id != name.room.project
            || !name.address().permitted(
                &app.authority().grants,
                pulsebeam_core::auth::grants::Action::Subscribe,
            )
        {
            return None;
        }
        Self::subscribe(lifecycle, selector, app, delegated, || {})
    }

    fn subscribe(
        lifecycle: &TrackLifecycle,
        selector: SubscriptionSelector,
        app: &pulsebeam_app::owner::Owner,
        delegated: Option<Publication>,
        wake: impl Fn() + Send + 'static,
    ) -> Option<Self> {
        let project = app.authority().project_id;
        let subscription = app.subscribe(selector, crate::clock::unix_now()).ok()?;
        let guard = subscription.guard();
        let grants = app.authority().grants.clone();
        let (interest, prepared) = lifecycle.member_interest()?;
        let (writer, matches) = watch::channel(Snapshot::Pending);
        let selected = delegated.as_ref().map(|p| p.id);
        prepared
            .submit(move |namespaces| {
                let visible = guard.clone();
                let live = move || visible.current(crate::clock::unix_now());
                let grant = if let Some(publication) = delegated {
                    // The lease authorizes the logical name. A validated owner
                    // selection extends only to this exact encoder publication.
                    let exact = pulsebeam_core::fabric::selector::Selector::new(
                        publication.namespace.clone(),
                        publication.key.clone(),
                        Some(publication.id),
                    )?;
                    crate::cluster::fabric::edge::Grant::observe(exact, move |p| {
                        live() && p == &publication
                    })
                } else {
                    let scope = match selector.room.literal() {
                        Some(room) => TrackScope::Room(ProjectRoomKey { project, room }),
                        None => TrackScope::Project(project, namespaces),
                    };
                    crate::control::permissions::pattern(selector).pending(
                        scope,
                        &grants,
                        move |_, _| live(),
                    )?
                };
                Ok(grant.with_view(move |snapshot| {
                    if !guard.current(crate::clock::unix_now()) {
                        return;
                    }
                    writer.send_replace(snapshot);
                    wake();
                }))
            })
            .ok()?;
        Some(Self {
            subscription,
            _interest: interest,
            delegated: selected,
            matches,
        })
    }

    fn take_change(&mut self) -> bool {
        if matches!(self.matches.has_changed(), Ok(true)) {
            self.matches.mark_unchanged();
            true
        } else {
            false
        }
    }

    fn declared(matches: &View, lifecycle: &TrackLifecycle, source: &Track) -> bool {
        matches
            .get(source.id().publication_id())
            .and_then(|p| lifecycle.declared_source(source.meta().room, p))
            .is_some_and(|candidate| candidate.id() == source.id())
    }

    fn filter_page(
        &self,
        lifecycle: &TrackLifecycle,
        project: ProjectId,
        page: &mut SelectorPage,
    ) -> bool {
        if self.matches.has_changed().is_err() {
            return false;
        }
        let view = self.matches.borrow();
        let Ok(Snapshot::Ready(matches)) = self
            .subscription
            .guard()
            .read(&view, crate::clock::unix_now())
        else {
            return false;
        };
        page.sources.retain(|(name, id)| {
            let room = ProjectRoomKey {
                project,
                room: name.room,
            };
            lifecycle.source_exact(room, *id).is_some_and(|source| {
                !lifecycle.member_import(source) || Self::declared(matches, lifecycle, source)
            })
        });
        true
    }

    pub(super) fn active(&self) -> bool {
        self.subscription.current(crate::clock::unix_now()) && self.matches.has_changed().is_ok()
    }

    pub(super) fn resolve<'a>(
        &self,
        lifecycle: &'a TrackLifecycle,
        track: Option<&'a Track>,
    ) -> Poll<Option<&'a Track>> {
        if !self.active() {
            return Poll::Pending;
        }
        let view = self.matches.borrow();
        let Ok(Snapshot::Ready(matches)) = self
            .subscription
            .guard()
            .read(&view, crate::clock::unix_now())
        else {
            return Poll::Pending;
        };
        match track {
            Some(track) if Self::declared(matches, lifecycle, track) => Poll::Ready(Some(track)),
            // A completed empty view must clear the previous offer even
            // when independent ownership still describes that publication.
            _ if matches.is_empty() => Poll::Ready(None),
            // A declaration alone cannot identify an authorized source.
            _ => Poll::Pending,
        }
    }
}

impl SourceLookupIndex {
    pub(super) fn register_member_selectors(
        &mut self,
        connection: ConnectionId,
        lifecycle: &TrackLifecycle,
        app: &pulsebeam_app::owner::Owner,
        handoff: &crate::control::native::handoff::ControllerHandoff,
    ) {
        for &reference in self.selector_refs.get(&connection).into_iter().flatten() {
            let owner = (connection, InterestOwner::Resource(reference));
            if let std::collections::btree_map::Entry::Vacant(entry) =
                self.member_reads.entry(owner)
                && let Some(&InterestKey::Selector(_, selector)) = self.by_owner.get(&owner)
                && let Some(read) =
                    Read::subscribe(lifecycle, selector, app, None, handoff.selector_wake())
            {
                entry.insert(read);
            }
        }
    }

    pub(super) fn refresh_member_views(
        &mut self,
        connection: ConnectionId,
        session: &mut crate::control::native::NativeSession,
    ) {
        for &reference in self.selector_refs.get(&connection).into_iter().flatten() {
            let owner = (connection, InterestOwner::Resource(reference));
            if self
                .member_reads
                .get_mut(&owner)
                .is_some_and(Read::take_change)
            {
                session.selector_source_changed(reference);
            }
        }
    }

    pub(super) fn filter_member_page(
        &self,
        owner: MediaInterestId,
        project: ProjectId,
        mut selector: SubscriptionSelector,
        lifecycle: &TrackLifecycle,
        page: &mut SelectorPage,
    ) -> bool {
        // A changed declaration can be scanned in the same handler turn,
        // before sync_selectors drops the old registration.
        selector.project = Component::Any;
        self.by_owner.get(&owner) == Some(&InterestKey::Selector(project, selector))
            && self
                .member_reads
                .get(&owner)
                .is_some_and(|read| read.filter_page(lifecycle, project, page))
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
            pulsebeam_app::owner::Owner::bind(
                ConnectionId::new(),
                auth.clone(),
                crate::clock::unix_now(),
            )
            .unwrap()
        };
        assert!(Read::open(&lifecycle, source, &grant("discover"), None).is_none());
        let lease = grant("subscribe");
        assert!(
            Read::open(
                &lifecycle,
                SourceLookupKey {
                    participant: viewer,
                    ..source
                },
                &lease,
                None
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
                .refresh_reads(
                    connection,
                    1,
                    now,
                    vec![(source, None), (source, None)],
                    member,
                )
                .unwrap();
            let owner = index.read_owner(connection, source, 1, now).unwrap();
            assert_eq!(index.member_reads.len(), 1);
            let read = index.member_reads.get_mut(&owner).unwrap();
            assert!(read.resolve(&lifecycle, None).is_pending());
            read.matches.changed().await.unwrap();
            assert!(matches!(read.resolve(&lifecycle, None), Poll::Ready(None)));
            let retry = now + Duration::from_secs(2);
            index.refresh_reads(connection, 1, retry, vec![(source, None)], member);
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
            index.refresh_reads(connection, 1, next, vec![(source, None)], member);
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
