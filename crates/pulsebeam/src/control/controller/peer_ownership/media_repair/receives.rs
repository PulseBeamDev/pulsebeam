use std::{collections::VecDeque, num::NonZeroU64, task::Poll};

use pulsebeam_link::{LinkTime, PeerControl};
use pulsebeam_runtime::time::{Duration, Instant};

use crate::{
    control::controller::ControllerActor,
    route::fabric::network_repair::{MediaInterest, MediaRepairChild},
};

use super::{Demand, Ready};

const PENDING_LIMIT: usize = 32;
const ATTEMPT_LIMIT: u8 = 2;
// New gaps may wake the association between transfer ticks. Each service slice
// admits at most four frames on the shared 16-frame control lane.
const SERVICE_INTERVAL: Duration = Duration::from_millis(40);
const PAIRS_PER_SLICE: usize = 2;
// Ready crosses the paced peer loop before the sender can look up the packet,
// install its WAN window, and hand the repair back to the shard for sending.
const RESPONSE_WINDOW: Duration = super::super::transfer::RETRY.saturating_mul(5);

#[derive(Default)]
pub(in super::super) struct RepairReceives {
    pending: VecDeque<Request>,
    last_request: u64,
    service_after: Option<Instant>,
}

struct Request {
    interest: MediaInterest,
    attempts: u8,
    current: Option<Attempt>,
}

struct Attempt {
    child: MediaRepairChild,
    demand: Demand,
    first_ready: Option<Instant>,
    pair: Pair,
}

#[derive(Default)]
struct Pair {
    demand_sent: bool,
    retry_after: Option<Instant>,
}

enum Service {
    Discard,
    Wait,
    Blocked,
    Sent,
}

impl Pair {
    fn send(
        &mut self,
        now: Instant,
        encode: impl FnOnce() -> Option<(Box<[u8]>, Box<[u8]>)>,
        mut send: impl FnMut(Box<[u8]>) -> bool,
    ) -> Service {
        if self.retry_after.is_some_and(|after| now < after) {
            return Service::Wait;
        }
        let Some((demand, ready)) = encode() else {
            return Service::Discard;
        };
        if !self.demand_sent {
            if !send(demand) {
                return Service::Blocked;
            }
            self.demand_sent = true;
        }
        if !send(ready) {
            return Service::Blocked;
        }
        self.demand_sent = false;
        self.retry_after = now.checked_add(super::super::transfer::RETRY);
        Service::Sent
    }
}

fn service_slice<T>(pending: &mut VecDeque<T>, mut serve: impl FnMut(&mut T) -> Service) {
    let mut sent = 0_usize;
    for _ in 0..pending.len() {
        let Some(mut request) = pending.pop_front() else {
            break;
        };
        match serve(&mut request) {
            Service::Discard => continue,
            Service::Blocked => {
                pending.push_front(request);
                break;
            }
            Service::Wait => pending.push_back(request),
            Service::Sent => {
                pending.push_back(request);
                sent = sent.saturating_add(1);
                if sent == PAIRS_PER_SLICE {
                    break;
                }
            }
        }
    }
}

impl RepairReceives {
    pub(in super::super) fn enqueue(&mut self, interest: MediaInterest, now: Instant) -> bool {
        if now >= interest.expires
            || self.pending.len() >= PENDING_LIMIT
            || self.pending.iter().any(|request| {
                request.interest.parent == interest.parent
                    && request.interest.position == interest.position
            })
        {
            return false;
        }
        self.pending.push_back(Request {
            interest,
            attempts: 0,
            current: None,
        });
        true
    }

    pub(in super::super) fn next_service(&self) -> Option<Instant> {
        self.service_after
    }

    pub(in super::super) fn flush(
        &mut self,
        actor: &mut ControllerActor,
        lane: &PeerControl,
        origin: Instant,
        now: Instant,
        frame_deadline: LinkTime,
    ) {
        if self.service_after.is_some_and(|after| now < after) {
            return;
        }
        if let Some(links) = &mut actor.links {
            links.reap();
        }
        self.pending.retain_mut(|request| {
            if now >= request.interest.expires {
                request.retire(actor);
                return false;
            }
            true
        });
        service_slice(&mut self.pending, |request| {
            request.service(
                actor,
                &mut self.last_request,
                origin,
                now,
                |bytes, deadline| lane.try_send(bytes, deadline.min(frame_deadline)).is_ok(),
            )
        });
        self.service_after = (!self.pending.is_empty())
            .then(|| now.checked_add(SERVICE_INTERVAL))
            .flatten();
    }
}

impl Request {
    fn service(
        &mut self,
        actor: &mut ControllerActor,
        last_request: &mut u64,
        origin: Instant,
        now: Instant,
        mut send: impl FnMut(Box<[u8]>, LinkTime) -> bool,
    ) -> Service {
        if self.current.is_none() && !self.allocate(actor, last_request, now) {
            return Service::Discard;
        }
        let Some(attempt) = &mut self.current else {
            return Service::Discard;
        };
        let acknowledged = match actor
            .links
            .as_ref()
            .map(|links| links.wan_media_repair_receive_state(attempt.child, now))
        {
            Some(Poll::Pending) => return Service::Wait,
            Some(Poll::Ready(Some(window))) if window == attempt.child.window => window,
            _ => {
                self.retire(actor);
                return Service::Discard;
            }
        };
        if attempt
            .first_ready
            .and_then(|sent| sent.checked_add(RESPONSE_WINDOW))
            .is_some_and(|deadline| now >= deadline)
        {
            self.retire(actor);
            return if self.attempts < ATTEMPT_LIMIT && self.allocate(actor, last_request, now) {
                Service::Wait
            } else {
                Service::Discard
            };
        }
        let Some(parent) = attempt.child.parent.window else {
            self.retire(actor);
            return Service::Discard;
        };
        let Some(link_deadline) = attempt
            .child
            .expires
            .checked_duration_since(origin)
            .and_then(|elapsed| u64::try_from(elapsed.as_nanos()).ok())
            .map(LinkTime)
        else {
            self.retire(actor);
            return Service::Discard;
        };
        let ready = Ready {
            demand: attempt.demand,
            window: acknowledged,
        };
        // Repeat the exact pair after the retry interval. Only the first
        // accepted Ready starts the attempt timeout.
        let service = attempt.pair.send(
            now,
            || Some((ready.demand.encode()?, ready.encode(parent)?)),
            |bytes| send(bytes, link_deadline),
        );
        match service {
            Service::Sent => {
                attempt.first_ready.get_or_insert(now);
            }
            Service::Discard => self.retire(actor),
            _ => {}
        }
        service
    }
    fn allocate(
        &mut self,
        actor: &mut ControllerActor,
        last_request: &mut u64,
        now: Instant,
    ) -> bool {
        let Some(request) = last_request.checked_add(1).and_then(NonZeroU64::new) else {
            return false;
        };
        let interest = self.interest;
        let Some(live) = interest.parent.window else {
            return false;
        };
        let demand = Demand {
            live: live.ssrc(),
            source: interest.parent.incarnation,
            branch: interest.branch,
            request,
            position: interest.position,
        };
        if !demand.matches_parent(live) {
            return false;
        }
        let Some(child) = actor.stage_wan_media_repair_receive(
            now,
            interest.parent,
            interest.position,
            interest.expires,
        ) else {
            return false;
        };
        *last_request = request.get();
        self.attempts = self.attempts.saturating_add(1);
        self.current = Some(Attempt {
            child,
            demand,
            first_ready: None,
            pair: Pair::default(),
        });
        true
    }

    fn retire(&mut self, actor: &mut ControllerActor) {
        if let Some(attempt) = self.current.take()
            && let Some(links) = &mut actor.links
        {
            links.cancel_wan_media_repair(attempt.child);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{future::Future, pin::pin, task::Context, task::Waker};

    use pulsebeam_link::{CONTROL_FRAME_BYTES, SendErrorKind, StreamControl};

    use super::*;

    #[test]
    fn saturated_lane_retries_unsent_ready_and_rotates_paced_pairs() {
        let now = Instant::now();
        let (lane, mut stream) =
            StreamControl::new_authenticated(CONTROL_FRAME_BYTES.try_into().unwrap());
        let deadline = LinkTime(1);
        let mut requests: VecDeque<_> = (1..=5).map(|id| (id, Pair::default())).collect();
        let (out, _) = stream.directions();
        let mut drain = || {
            let mut bytes = Vec::new();
            while let Poll::Ready(Some((frame, _))) =
                pin!(out.recv()).poll(&mut Context::from_waker(Waker::noop()))
            {
                bytes.extend_from_slice(&frame);
            }
            bytes
        };
        let serve = |at, (id, pair): &mut (u8, Pair)| {
            pair.send(
                at,
                || Some((Box::from([*id]), Box::from([10 + *id]))),
                |frame| match lane.try_send(frame, deadline) {
                    Ok(()) => true,
                    Err(SendErrorKind::Full) => false,
                    Err(error) => panic!("{error:?}"),
                },
            )
        };

        for _ in 0..15 {
            lane.try_send(Box::from([0]), deadline).unwrap();
        }
        service_slice(&mut requests, |request| serve(now, request));
        assert_eq!(drain(), [[0; 15].as_slice(), &[1]].concat());
        assert_eq!(requests[0].0, 1);

        // Only the unsent Ready is retried, and the slice leaves the next
        // unserved request at the front even when new gaps arrive.
        let next = now + SERVICE_INTERVAL;
        service_slice(&mut requests, |request| serve(next, request));
        assert_eq!(drain(), [11, 2, 12]);
        requests.push_back((6, Pair::default()));
        service_slice(&mut requests, |request| {
            serve(next + SERVICE_INTERVAL, request)
        });
        assert_eq!(drain(), [3, 13, 4, 14]);
        service_slice(&mut requests, |request| {
            serve(next + SERVICE_INTERVAL * 2, request)
        });
        assert_eq!(drain(), [5, 15, 6, 16]);
        service_slice(&mut requests, |request| {
            serve(next + SERVICE_INTERVAL * 3, request)
        });
        assert!(drain().is_empty());
        service_slice(&mut requests, |request| {
            serve(next + SERVICE_INTERVAL * 4, request)
        });
        assert_eq!(drain(), [1, 11, 2, 12]);
    }
}
