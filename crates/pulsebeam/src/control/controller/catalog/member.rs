use super::*;
use crate::{
    cluster::fabric::{edge::Publication, provision::InterestLease},
    entity::{SourceName, TrackPattern, TrackScope},
};
use pulsebeam_runtime::sync::watch;

#[derive(Default)]
pub(super) struct Observations {
    viewers: BTreeMap<ConnectionId, BTreeMap<ProjectRoomKey, Observation>>,
    expirations: BTreeSet<(Instant, ConnectionId, ProjectRoomKey)>,
}

struct Observation {
    authorization: u64,
    until: Instant,
    _interest: InterestLease,
    reader: watch::Receiver<State>,
}

pub(super) enum State {
    Pending,
    Incomplete,
    Ready(View),
}

pub(super) struct View {
    pub(super) revision: u64,
    publishers: BTreeMap<String, Vec<Publication>>,
}

impl View {
    pub(super) fn records(&self, publisher: &str) -> &[Publication] {
        self.publishers.get(publisher).map_or(&[], Vec::as_slice)
    }

    pub(super) fn next(&self, after: Option<&str>) -> Option<(&str, &[Publication])> {
        self.publishers
            .range::<str, _>((after.map_or(Unbounded, Excluded), Unbounded))
            .next()
            .map(|(key, values)| (key.as_str(), values.as_slice()))
    }
}

impl Observations {
    pub(super) fn remove(&mut self, connection: ConnectionId) {
        if let Some(rooms) = self.viewers.remove(&connection) {
            for (room, observation) in rooms {
                self.expirations
                    .remove(&(observation.until, connection, room));
            }
        }
    }

    pub(super) fn expire(&mut self, now: Instant) {
        for _ in 0..WATCH_WORK {
            let Some(&(until, viewer, room)) = self.expirations.first() else {
                break;
            };
            if until > now {
                break;
            }
            self.expirations.pop_first();
            if let Some(rooms) = self.viewers.get_mut(&viewer) {
                rooms.remove(&room);
                if rooms.is_empty() {
                    self.viewers.remove(&viewer);
                }
            }
        }
    }

    // Native watches renew via paged reads, not an explicit close datagram.
    // Keep the same interest across pages and periodic scans, but not across
    // viewer, authorization or connection lifetimes.
    pub(super) fn observe(
        &mut self,
        controller: &ControllerActor,
        scope: responders::ReadScope,
        lease: &AuthorizationLease,
        now: Instant,
    ) -> Result<watch::Receiver<State>, wire::FailureCode> {
        let capacity = wire::FailureCode::CapacityExceeded;
        let until = now.checked_add(RECONCILE_INTERVAL).ok_or(capacity)?;
        let rooms = self.viewers.entry(scope.viewer).or_default();
        let room = scope.room;
        if rooms.len() >= page::QUERY_SLOTS && !rooms.contains_key(&room) {
            return Err(capacity);
        }
        if let Some(previous) = rooms.get_mut(&room) {
            if previous.authorization != scope.authorization {
                return Err(wire::FailureCode::ResourceGone);
            }
            self.expirations
                .remove(&(previous.until, scope.viewer, room));
            if previous.reader.has_changed().is_err() || previous.until <= now {
                rooms.remove(&room);
                return Err(capacity);
            }
            previous.until = until;
            self.expirations.insert((until, scope.viewer, room));
            return Ok(previous.reader.clone());
        }
        let (interest, prepared) = controller.lifecycle.member_interest().ok_or(capacity)?;
        let grants = lease.authority.grants.clone();
        let expiry = lease.expiry();
        let (writer, reader) = watch::channel(State::Pending);
        prepared
            .submit(move |_| {
                let grant = TrackPattern::default().observe(
                    TrackScope::Room(room),
                    None,
                    &grants,
                    move |_, _| {
                        !expiry.is_expired_at(
                            SystemTime::now()
                                .duration_since(UNIX_EPOCH)
                                .unwrap_or_default()
                                .as_secs(),
                        )
                    },
                )?;
                Ok(grant.with_view(move |revision, publications| {
                    let Some(revision) = revision else {
                        writer.send_replace(State::Incomplete);
                        return;
                    };
                    let mut publishers = BTreeMap::<String, Vec<Publication>>::new();
                    for publication in publications {
                        if let Some(name) = SourceName::resolve(room, publication) {
                            publishers
                                .entry(name.participant.as_str().to_owned())
                                .or_default()
                                .push(publication.clone());
                        }
                    }
                    writer.send_replace(State::Ready(View {
                        revision,
                        publishers,
                    }));
                }))
            })
            .map_err(|_| capacity)?;
        self.expirations.insert((until, scope.viewer, room));
        rooms.insert(
            room,
            Observation {
                authorization: scope.authorization,
                until,
                _interest: interest,
                reader: reader.clone(),
            },
        );
        Ok(reader)
    }
}
