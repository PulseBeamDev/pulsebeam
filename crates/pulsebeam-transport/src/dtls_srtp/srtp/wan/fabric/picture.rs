//! Picture feedback terminates at each hop. A command number belongs to
//! one association and upstream primary, never to the publication.
use super::{Association, Batch, Error};
use pulsebeam_core::rtcp;
use std::{
    collections::{BTreeMap, BTreeSet},
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Need {
    Loss,
    Refresh,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Picture {
    pub primary: u32,
    pub need: Need,
}

struct Command {
    pending: Option<Instant>,
    suppressed_until: Option<Instant>,
    sequence: u8,
}

#[derive(Default)]
pub(super) struct Pictures {
    incoming: BTreeMap<u32, (u32, u8)>,
    commands: BTreeMap<Picture, Command>,
    queue: BTreeSet<(Instant, Picture)>,
    pub(super) rtt: Option<Duration>,
}

impl Pictures {
    pub(super) fn retire(&mut self, primary: u32) {
        self.incoming.remove(&primary);
        for need in [Need::Loss, Need::Refresh] {
            let key = Picture { primary, need };
            if let Some(at) = self.commands.remove(&key).and_then(|c| c.pending) {
                self.queue.remove(&(at, key));
            }
        }
    }
    pub(super) fn next(&self) -> Option<(Instant, Picture)> {
        self.queue.first().copied()
    }
}

impl Association {
    pub(super) fn incoming_pictures(
        &mut self,
        index: u32,
        commands: Vec<(u32, Option<u8>)>,
    ) -> Vec<Picture> {
        let mut out = Vec::new();
        for (primary, sequence) in commands {
            if self.role.owns(primary)
                || !self
                    .bindings
                    .get(&primary)
                    .is_some_and(|b| b.profile.is_video())
            {
                continue;
            }
            let need = if let Some(n) = sequence {
                let previous = self.pictures.incoming.get(&primary).copied();
                if previous.is_some_and(|(last, _)| index <= last) {
                    continue;
                }
                self.pictures.incoming.insert(primary, (index, n));
                if previous.is_some_and(|(_, sequence)| sequence == n) {
                    continue;
                }
                Need::Refresh
            } else {
                Need::Loss
            };
            let request = Picture { primary, need };
            if !out.contains(&request) {
                out.push(request);
            }
        }
        out
    }
    pub fn picture_pending(&self, request: Picture) -> bool {
        self.pictures
            .commands
            .get(&request)
            .is_some_and(|c| c.pending.is_some())
    }
    pub fn cancel_picture(&mut self, request: Picture) {
        if let Some(at) = self
            .pictures
            .commands
            .get_mut(&request)
            .and_then(|c| c.pending.take())
        {
            self.pictures.queue.remove(&(at, request));
        }
    }
    pub fn request_picture(&mut self, now: Instant, request: Picture) -> bool {
        if !self.role.owns(request.primary)
            || !self
                .bindings
                .get(&request.primary)
                .is_some_and(|b| b.profile.is_video())
        {
            return false;
        }
        let command = self.pictures.commands.entry(request).or_insert(Command {
            pending: None,
            suppressed_until: None,
            sequence: 255,
        });
        if command.suppressed_until.is_some_and(|end| now < end) {
            return false;
        }
        if command.pending.is_none() {
            command.pending = Some(now);
            self.pictures.queue.insert((now, request));
        }
        true
    }
    pub(super) fn seal_picture(&mut self, now: Instant, request: Picture) -> Result<Batch, Error> {
        let id = self.reporter();
        let sequence = self
            .pictures
            .commands
            .get(&request)
            .ok_or(Error::Binding)?
            .sequence;
        let mut bytes = self.receiver_compound(id, &[])?;
        match request.need {
            Need::Loss => bytes.extend(rtcp::pli(id, request.primary)),
            Need::Refresh => bytes.extend(rtcp::fir(id, request.primary, sequence)),
        }
        let until = now
            .checked_add(self.pictures.rtt.unwrap_or(Duration::from_secs(1)))
            .ok_or(Error::Exhausted)?;
        let packet = self.seal_rtcp(&bytes)?;
        let command = self
            .pictures
            .commands
            .get_mut(&request)
            .ok_or(Error::Binding)?;
        if let Some(at) = command.pending.take() {
            self.pictures.queue.remove(&(at, request));
        }
        command.suppressed_until = Some(until);
        command.sequence = sequence.wrapping_add(1);
        Ok(Batch {
            packet: Some(packet),
            complete: 0,
            prefix: 0,
        })
    }
}
