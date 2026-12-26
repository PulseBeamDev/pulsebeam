//! Smooth short producer bursts without reserving an index, key use or send
//! credit. Only path pacing can defer a primary, never source backoff or loss
//! of feedback coverage. Each entry is at most one negotiated packet.
use super::{
    Association, BTreeMap, Datagram, Declarations, Demands, Error, Instant, Permit, Priority,
    SessionKey, Submission,
};
use pulsebeam_core::fabric::OwnedPacket;
use std::{collections::VecDeque, time::Duration};

const SESSION: usize = 64;
const SOURCE: usize = 16;
const AGE: Duration = Duration::from_millis(20);

struct Pending {
    permit: Permit,
    image: OwnedPacket,
    expires: Instant,
}

#[derive(Default)]
pub(in crate::cluster::fabric) struct Queue {
    packets: VecDeque<Pending>,
    resume: Option<Instant>,
}

impl Queue {
    pub(in crate::cluster::fabric) fn deadline(&self) -> Option<Instant> {
        let expires = self.packets.front()?.expires;
        Some(self.resume.map_or(expires, |at| at.min(expires)))
    }

    fn defer(
        &mut self,
        permit: &Permit,
        now: Instant,
        sessions: &BTreeMap<SessionKey, Association>,
    ) -> bool {
        self.resume = sessions
            .get(&permit.key)
            .and_then(|session| session.pacing_resume(permit.primary))
            .map(Instant::from_std)
            .filter(|at| *at > now);
        self.resume.is_some()
    }

    pub(in crate::cluster::fabric) fn offer(
        &mut self,
        now: Instant,
        work: Submission<'_>,
        declarations: &Declarations,
        demands: &Demands,
        sessions: &mut BTreeMap<SessionKey, Association>,
    ) -> Result<Option<Datagram>, Error> {
        let Submission { permit, packet } = work;
        let Some(priority) = permit.priority(packet, declarations, demands) else {
            return Ok(None);
        };
        if self.packets.is_empty() {
            let result = permit.submit(packet, now, sessions)?;
            if result.is_some() || !self.defer(&permit, now, sessions) {
                return Ok(result);
            }
        }
        let Some(expires) = now.checked_add(AGE) else {
            return Ok(None);
        };
        if self.resume.is_some_and(|at| at >= expires) {
            return Ok(None);
        }
        let same = |p: &Pending| p.permit.primary == permit.primary;
        let at_limit = self.packets.iter().filter(|p| same(p)).count() >= SOURCE;
        if at_limit || self.packets.len() >= SESSION {
            // Re-evaluate queued priorities under today's selection. At the
            // source cap a sender may replace only one of its own packets.
            let victim = self.packets.iter().rposition(|p| {
                if at_limit && !same(p) {
                    return false;
                }
                let current = p
                    .image
                    .original()
                    .ok()
                    .and_then(|image| p.permit.priority(image, declarations, demands));
                now >= p.expires
                    || current.is_none()
                    || (current == Some(Priority::ShedFirst) && priority != Priority::ShedFirst)
            });
            let Some(index) = victim else { return Ok(None) };
            self.packets.remove(index);
        }
        let Ok(image) = packet.copy_packet() else {
            return Ok(None);
        };
        self.packets.push_back(Pending {
            permit,
            image,
            expires,
        });
        Ok(None)
    }

    pub(in crate::cluster::fabric) fn poll(
        &mut self,
        now: Instant,
        declarations: &Declarations,
        demands: &Demands,
        sessions: &mut BTreeMap<SessionKey, Association>,
    ) -> Result<Option<Datagram>, Error> {
        while let Some(p) = self.packets.pop_front() {
            if now >= p.expires {
                continue;
            }
            let Ok(packet) = p.image.original() else {
                continue;
            };
            if p.permit.priority(packet, declarations, demands).is_none() {
                continue;
            }
            if let Some(wire) = p.permit.submit(packet, now, sessions)? {
                metrics::histogram!("pulsebeam_fabric_pacing_delay_seconds")
                    .record(AGE.saturating_sub(p.expires.saturating_duration_since(now)));
                self.resume = Some(now);
                return Ok(Some(wire));
            }
            if self.defer(&p.permit, now, sessions) {
                self.packets.push_front(p);
            } else {
                // Let routing apply any circuit break before the next attempt.
                self.resume = Some(now);
            }
            break;
        }
        Ok(None)
    }
}
