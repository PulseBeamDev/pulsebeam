use crate::resource_control::{CatalogProblem, CatalogSnapshot, ResourceControl};
use crate::{
    TrackOwner,
    ffi::{
        CatalogPage, CatalogParticipantInfo, CatalogPublicationInfo, CatalogPublicationKind,
        ErrorCode, ErrorInfo, WatchConfig, WatchState, WatchStatus,
    },
};
use alloc::{collections::BTreeMap, string::String, vec::Vec};
use core::time::Duration;
use pulsebeam_core::{disclosure::CatalogDisclosure, grants::TrackKind};
use pulsebeam_proto::{catalog, state as wire};

const MAX_WATCHES: usize = 8;

struct Watch {
    state: WatchState,
    hidden: Option<WatchState>,
}

#[derive(Default)]
pub(crate) struct Catalogs {
    watches: BTreeMap<TrackOwner, Watch>,
    disclosure: Option<CatalogDisclosure>,
    web_epoch: u64,
}

impl Catalogs {
    pub(crate) fn open(
        &mut self,
        owner: TrackOwner,
        room: String,
        config: WatchConfig,
    ) -> Result<WatchState, ErrorInfo> {
        let limit = catalog::validate_request(&room, config.limit, &config.cursor)
            .map_err(|_| ErrorInfo::new(ErrorCode::InvalidArgument, "invalid catalog scope"))?;
        if room.contains('*') {
            return Err(ErrorInfo::new(
                ErrorCode::InvalidArgument,
                "catalog room must be literal",
            ));
        }
        if self.watches.contains_key(&owner) {
            return Err(ErrorInfo::new(
                ErrorCode::Conflict,
                "watch owner already in use",
            ));
        }
        if self.watches.len() >= MAX_WATCHES {
            return Err(ErrorInfo::new(
                ErrorCode::CapacityExceeded,
                "catalog watch capacity exceeded",
            ));
        }
        let state = WatchState {
            observation_revision: 1,
            room,
            limit,
            cursor: config.cursor,
            status: WatchStatus::Loading,
            page: None,
            error: None,
        };
        self.watches.insert(
            owner,
            Watch {
                state: state.clone(),
                hidden: None,
            },
        );
        Ok(state)
    }

    pub(crate) fn state(&self, owner: TrackOwner) -> Option<WatchState> {
        self.watches.get(&owner).map(|watch| watch.state.clone())
    }

    pub(crate) fn close(&mut self, owner: TrackOwner) -> Option<WatchState> {
        let mut watch = self.watches.remove(&owner)?;
        watch.state.close();
        watch.state.observation_revision = watch.state.observation_revision.saturating_add(1);
        Some(watch.state)
    }

    pub(crate) fn disconnect(&mut self) -> Vec<TrackOwner> {
        self.web_epoch = self.web_epoch.saturating_add(1);
        let mut hidden = Vec::new();
        for (&owner, watch) in &mut self.watches {
            if watch.state.page.is_some() {
                watch.state.observation_revision =
                    watch.state.observation_revision.saturating_add(1);
                watch.state.status = WatchStatus::Stale;
                hidden.push(owner);
                if self.disclosure.is_some() {
                    watch.hidden = Some(watch.state.clone());
                }
            }
            watch.state.page = None;
        }
        hidden
    }

    pub(crate) fn disclose_web(
        &mut self,
        current: Option<CatalogDisclosure>,
    ) -> Vec<(TrackOwner, WatchState)> {
        let retained_scope = self
            .disclosure
            .as_ref()
            .zip(current.as_ref())
            .filter(|(previous, current)| previous.same_partition(current))
            .map(|(_, current)| &current.scope);
        let mut changed = Vec::new();
        for (&owner, watch) in &mut self.watches {
            let cached = watch.hidden.take();
            if matches!(watch.state.status, WatchStatus::Live | WatchStatus::Partial) {
                continue;
            }
            let Some((scope, page)) = retained_scope.zip(cached.and_then(|cached| cached.page))
            else {
                continue;
            };
            let room = &watch.state.room;
            let participants: Vec<_> = page
                .participants
                .iter()
                .filter_map(|participant| {
                    let mut participant = participant.clone();
                    participant.publications.retain(|publication| {
                        let kind = match publication.kind {
                            CatalogPublicationKind::Audio => TrackKind::Audio,
                            CatalogPublicationKind::Video => TrackKind::Video,
                            CatalogPublicationKind::Data { .. } => TrackKind::Data,
                        };
                        scope.allows_track(room, &participant.id, kind, &publication.track_id)
                    });
                    (!participant.publications.is_empty()
                        || scope.allows_presence(room, &participant.id))
                    .then_some(participant)
                })
                .collect();
            if participants.is_empty() {
                continue;
            }
            watch.state.page = Some(
                CatalogPage {
                    revision: page.revision,
                    participants,
                    has_more: false,
                    next_cursor: Vec::new(),
                    cursor_expires_at_unix_seconds: 0,
                }
                .shared(),
            );
            watch.state.status = WatchStatus::Stale;
            watch.state.observation_revision = watch.state.observation_revision.saturating_add(1);
            changed.push((owner, watch.state.clone()));
        }
        self.disclosure = current;
        changed
    }

    pub(crate) fn reconcile_shared(
        &self,
        control: &mut ResourceControl,
        now: Duration,
    ) -> Result<(), crate::SignalingError> {
        control.retain_catalog(|room| self.watches.values().any(|watch| watch.state.room == room));
        for watch in self.watches.values() {
            control
                .open_catalog(&watch.state.room, now)
                .map_err(|_| crate::SignalingError::Encode)?;
        }
        Ok(())
    }

    pub(crate) fn apply_shared(
        &mut self,
        room: &str,
        snapshot: CatalogSnapshot<'_>,
        problem: Option<&CatalogProblem>,
    ) -> Vec<(TrackOwner, WatchState)> {
        let denied = matches!(problem, Some(CatalogProblem::Rejected(failure)) if failure.code() == wire::FailureCode::PermissionDenied);
        let view = snapshot.collecting.or(snapshot.completed);
        let completed = snapshot.completed.filter(|_| !snapshot.stale);
        let completed_rows = completed.map(|view| participants(view.records.iter()));
        let visible = if snapshot.collecting.is_some() || snapshot.stale {
            Some(participants(
                snapshot
                    .completed
                    .into_iter()
                    .chain(snapshot.collecting)
                    .flat_map(|view| &view.records),
            ))
        } else {
            None
        };
        let all_rows = visible
            .as_deref()
            .or(completed_rows.as_deref())
            .unwrap_or_default();
        let epoch = self.web_epoch;
        let mut changed = Vec::new();
        self.watches.retain(|&owner, watch| {
            if watch.state.room != room {
                return true;
            }
            let continuation = !watch.state.cursor.is_empty();
            let offset = if continuation {
                completed
                    .zip(completed_rows.as_ref())
                    .and_then(|(view, rows)| {
                        parse_cursor(&watch.state.cursor, room, epoch, view.view_revision)
                            .filter(|&index| index > 0 && index < rows.len())
                    })
            } else {
                Some(0)
            };
            let status = if denied {
                WatchStatus::Failed
            } else if offset.is_none() {
                WatchStatus::ResetRequired
            } else if continuation {
                WatchStatus::Live
            } else if snapshot.collecting.is_some() {
                WatchStatus::Partial
            } else if snapshot.stale {
                WatchStatus::Stale
            } else if snapshot.completed.is_some() {
                WatchStatus::Live
            } else {
                WatchStatus::Loading
            };
            let error = match status {
                WatchStatus::Failed => Some(ErrorInfo::new(
                    ErrorCode::PermissionDenied,
                    "Catalog watch failed",
                )),
                WatchStatus::ResetRequired => Some(ErrorInfo::new(
                    ErrorCode::Closed,
                    "Catalog cursor is not valid for this query",
                )),
                _ => None,
            };
            let source = if continuation {
                completed_rows.as_deref().unwrap_or_default()
            } else {
                all_rows
            };
            let page =
                view.filter(|_| !status.is_terminal())
                    .zip(offset)
                    .and_then(|(view, start)| {
                        let view = if continuation { completed? } else { view };
                        let end = start
                            .saturating_add(watch.state.limit as usize)
                            .min(source.len());
                        let rows = source.get(start..end)?;
                        let next_cursor = if status == WatchStatus::Live && end < source.len() {
                            make_cursor(room, epoch, view.view_revision, end)?
                        } else {
                            Vec::new()
                        };
                        Some(
                            CatalogPage {
                                revision: view.view_revision,
                                participants: rows.to_vec(),
                                has_more: !next_cursor.is_empty(),
                                next_cursor,
                                cursor_expires_at_unix_seconds: 0,
                            }
                            .shared(),
                        )
                    });
            if status == watch.state.status
                && error == watch.state.error
                && match (&watch.state.page, &page) {
                    (Some(before), Some(after)) => {
                        before.participants == after.participants
                            && before.next_cursor == after.next_cursor
                    }
                    (None, None) => true,
                    _ => false,
                }
            {
                return true;
            }
            watch.state.status = status;
            watch.state.error = error;
            watch.state.page = page;
            watch.state.observation_revision = watch.state.observation_revision.saturating_add(1);
            changed.push((owner, watch.state.clone()));
            !status.is_terminal()
        });
        changed
    }
}

fn make_cursor(room: &str, epoch: u64, revision: u64, offset: usize) -> Option<Vec<u8>> {
    if epoch == u64::MAX {
        return None;
    }
    let mut cursor = Vec::new();
    cursor.extend_from_slice(&epoch.to_be_bytes());
    cursor.extend_from_slice(&revision.to_be_bytes());
    cursor.extend_from_slice(&u32::try_from(offset).ok()?.to_be_bytes());
    cursor.extend_from_slice(room.as_bytes());
    Some(cursor)
}

fn parse_cursor(cursor: &[u8], room: &str, epoch: u64, revision: u64) -> Option<usize> {
    let (bound_epoch, rest) = cursor.split_first_chunk::<8>()?;
    let (bound_revision, rest) = rest.split_first_chunk::<8>()?;
    let (offset, bound_room) = rest.split_first_chunk::<4>()?;
    (epoch != u64::MAX
        && u64::from_be_bytes(*bound_epoch) == epoch
        && u64::from_be_bytes(*bound_revision) == revision
        && bound_room == room.as_bytes())
    .then(|| usize::try_from(u32::from_be_bytes(*offset)).ok())
    .flatten()
}

fn participants<'a>(
    records: impl Iterator<Item = &'a wire::ControlCatalogRecord>,
) -> Vec<CatalogParticipantInfo> {
    use wire::control_catalog_record::Value;
    let mut participants = BTreeMap::new();
    // A page refresh can update rows, but omission means removal only after completion.
    for record in records {
        match &record.value {
            Some(Value::Participant(row)) => {
                participants
                    .entry(row.participant_id.clone())
                    .or_insert_with(BTreeMap::new);
            }
            Some(Value::Track(track)) => {
                if let Ok(publication) = publication(track.clone()) {
                    participants
                        .entry(track.participant_id.clone())
                        .or_insert_with(BTreeMap::new)
                        .insert(publication.id.clone(), publication);
                }
            }
            None => {}
        }
    }
    participants
        .into_iter()
        .map(|(id, publications)| CatalogParticipantInfo {
            id,
            publications: publications.into_values().collect(),
        })
        .collect()
}

fn publication(track: wire::Track) -> Result<CatalogPublicationInfo, ErrorInfo> {
    let invalid = || ErrorInfo::new(ErrorCode::Internal, "invalid catalog publication");
    let effective_format = crate::ffi::EffectiveMediaFormat::from_track(&track);
    let kind = match track.kind.ok_or_else(invalid)? {
        wire::track::Kind::Audio(_) => CatalogPublicationKind::Audio,
        wire::track::Kind::Video(_) => CatalogPublicationKind::Video,
        wire::track::Kind::Data(data) => CatalogPublicationKind::Data {
            delivery: match wire::DataDelivery::try_from(data.delivery).map_err(|_| invalid())? {
                wire::DataDelivery::Latest => crate::ffi::TopicMode::Latest,
                wire::DataDelivery::Lossy => crate::ffi::TopicMode::Lossy,
                wire::DataDelivery::Ordered => crate::ffi::TopicMode::Ordered,
                _ => return Err(invalid()),
            },
        },
    };
    Ok(CatalogPublicationInfo {
        id: track.publication_id,
        track_id: track.track_id,
        kind,
        effective_format,
    })
}

#[cfg(test)]
mod tests;
