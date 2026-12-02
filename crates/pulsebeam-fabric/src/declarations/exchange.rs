use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

use pulsebeam_runtime::time::Instant;
use serde::{Deserialize, Serialize};

use super::{Declaration, Error, Interest, Mode, Receive, Revision, Role};

pub const MAX_INTERESTS: usize = 32;
const ANNOUNCE: Duration = Duration::from_secs(2);
const FRESH: Duration = Duration::from_secs(6);

/// A declaration message carried by an authenticated association.
#[derive(Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Frame {
    Interest {
        id: Revision,
        scope: Interest,
    },
    Withdraw {
        id: Revision,
    },
    Final {
        id: Revision,
        revision: Revision,
        present: bool,
    },
    Delta {
        id: Revision,
        base: Revision,
        revision: Revision,
        present: bool,
    },
}

struct Requested {
    id: Revision,
    view: Receive,
    refresh: Option<Instant>,
    fresh: Option<Instant>,
    changed_at: Revision,
    replace_at: Instant,
}

impl Requested {
    fn observe(&mut self, now: Instant, revision: Revision, unchanged: bool) {
        if !unchanged {
            self.changed_at = revision;
        }
        self.fresh = now.checked_add(FRESH);
        self.replace_at = self.fresh.unwrap_or(now);
    }
}

pub struct Finalized {
    pub interest: Revision,
    pub changed_at: Revision,
    pub present: bool,
    pub fresh_until: Instant,
}

struct Published {
    scope: Interest,
    sent: Option<(Revision, bool)>,
    final_needed: bool,
    expires: Instant,
}

/// Declaration reachability for one authenticated association. Start fresh on reconnect.
pub struct Exchange {
    local: Role,
    peer: Role,
    last_requested: u64,
    last_received: u64,
    requested: BTreeMap<Declaration, Requested>,
    published: BTreeMap<Revision, Published>,
}

impl Exchange {
    pub fn new(local: Role, peer: Role) -> Self {
        Self {
            local,
            peer,
            last_requested: 0,
            last_received: 0,
            requested: BTreeMap::new(),
            published: BTreeMap::new(),
        }
    }

    pub fn receive(&mut self, frame: Frame, now: Instant) {
        match frame {
            Frame::Interest { id, scope } => {
                if scope.room.is_none() || !self.local.adjacent(self.peer) {
                    return;
                }
                let Some(expires) = now.checked_add(FRESH) else {
                    return;
                };
                if let Some(existing) = self.published.get_mut(&id) {
                    if scope == existing.scope {
                        existing.final_needed = true;
                        existing.expires = expires;
                    }
                } else if id.get() > self.last_received && self.published.len() < MAX_INTERESTS {
                    self.last_received = id.get();
                    self.published.insert(
                        id,
                        Published {
                            scope,
                            sent: None,
                            final_needed: true,
                            expires,
                        },
                    );
                }
            }
            Frame::Withdraw { id } => {
                self.published.remove(&id);
            }
            Frame::Final {
                id,
                revision,
                present,
            } => {
                if let Some((&key, entry)) =
                    self.requested.iter_mut().find(|(_, entry)| entry.id == id)
                {
                    let unchanged = entry.fresh.is_some_and(|deadline| now < deadline)
                        && entry.view.ready().is_some_and(|(base, items)| {
                            base.get().checked_add(1) == Some(revision.get())
                                && items.contains(&key) == present
                        });
                    if entry.view.start(revision).is_ok() {
                        if present && entry.view.item(revision, key).is_err() {
                            entry.fresh = None;
                            return;
                        }
                        if entry.view.finish(revision, usize::from(present)).is_ok() {
                            entry.observe(now, revision, unchanged);
                        }
                    }
                }
            }
            Frame::Delta {
                id,
                base,
                revision,
                present,
            } => {
                if let Some((&key, entry)) =
                    self.requested.iter_mut().find(|(_, entry)| entry.id == id)
                {
                    if entry.fresh.is_none_or(|deadline| now >= deadline) {
                        entry.refresh = None;
                        return;
                    }
                    let unchanged = entry
                        .view
                        .ready()
                        .is_some_and(|(_, items)| items.contains(&key) == present);
                    match entry.view.delta(base, revision, key, present) {
                        Ok(()) => entry.observe(now, revision, unchanged),
                        Err(Error::Stale) => {}
                        Err(_) => {
                            entry.fresh = None;
                            entry.refresh = None;
                        }
                    }
                }
            }
        }
    }

    /// `send` returns whether the transport admitted the frame for this association.
    pub fn step(
        &mut self,
        desired: &BTreeSet<Declaration>,
        has_local: impl Fn(Declaration) -> bool,
        now: Instant,
        mut send: impl FnMut(Frame) -> bool,
    ) {
        self.published.retain(|_, entry| now < entry.expires);
        self.requested.retain(|key, entry| {
            (desired.contains(key) && now < entry.replace_at)
                || !send(Frame::Withdraw { id: entry.id })
        });
        for &key in desired.iter().take(MAX_INTERESTS) {
            let scope = Interest {
                project: key.project,
                room: Some(key.room),
                kind: key.kind,
                mode: Mode::CurrentFuture,
            };
            if let Some(entry) = self.requested.get_mut(&key) {
                if entry.refresh.is_some_and(|next| now < next) {
                    continue;
                }
                if !send(Frame::Interest {
                    id: entry.id,
                    scope,
                }) {
                    break;
                }
                entry.refresh = now.checked_add(ANNOUNCE);
            } else {
                let Some(id) = self.last_requested.checked_add(1).and_then(Revision::new) else {
                    break;
                };
                if self.requested.len() >= MAX_INTERESTS {
                    break;
                }
                let Ok(view) = Receive::new(self.local, self.peer, scope) else {
                    break;
                };
                if !send(Frame::Interest { id, scope }) {
                    break;
                }
                self.last_requested = id.get();
                self.requested.insert(
                    key,
                    Requested {
                        id,
                        view,
                        refresh: now.checked_add(ANNOUNCE),
                        fresh: None,
                        changed_at: Revision::MIN,
                        replace_at: now.checked_add(FRESH).unwrap_or(now),
                    },
                );
            }
        }
        for (&id, entry) in &mut self.published {
            let Some(room) = entry.scope.room else {
                continue;
            };
            let present = has_local(Declaration {
                project: entry.scope.project,
                room,
                kind: entry.scope.kind,
            });
            let previous = entry.sent;
            let Some(revision) = previous.map_or(Some(Revision::MIN), |(rev, _)| {
                rev.get().checked_add(1).and_then(Revision::new)
            }) else {
                continue;
            };
            let frame = match previous {
                _ if entry.final_needed => Frame::Final {
                    id,
                    revision,
                    present,
                },
                Some((base, before))
                    if present != before && entry.scope.mode == Mode::CurrentFuture =>
                {
                    Frame::Delta {
                        id,
                        base,
                        revision,
                        present,
                    }
                }
                _ => continue,
            };
            if !send(frame) {
                break;
            }
            entry.sent = Some((revision, present));
            entry.final_needed = false;
        }
    }

    /// Reports fresh advertised reachability for a matching interest, not authorization.
    pub fn published_queryable(
        &self,
        id: Revision,
        project: super::ProjectId,
        room: super::RoomId,
        now: Instant,
    ) -> bool {
        self.local.adjacent(self.peer)
            && self.published.get(&id).is_some_and(|entry| {
                now < entry.expires
                    && entry.scope.project == project
                    && entry.scope.room == Some(room)
                    && entry.scope.kind == super::Kind::Queryable
                    && entry.sent.is_some_and(|(_, present)| present)
            })
    }

    pub fn ready(&self, declaration: Declaration, now: Instant) -> Option<Finalized> {
        let entry = self.requested.get(&declaration)?;
        let fresh_until = entry.fresh.filter(|&deadline| now < deadline)?;
        let (_, items) = entry.view.ready()?;
        Some(Finalized {
            interest: entry.id,
            changed_at: entry.changed_at,
            present: items.contains(&declaration),
            fresh_until,
        })
    }
}

#[cfg(test)]
mod tests;
