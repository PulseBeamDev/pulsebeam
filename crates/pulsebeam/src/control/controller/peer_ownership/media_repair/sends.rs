use std::{
    collections::BTreeMap,
    num::{NonZeroU32, NonZeroU64},
};

use crate::{link::wan_host::ParentSend, route::fabric::network_repair::MAX_REPAIR_LIFETIME};
use pulsebeam_link::BindingCutoff;
use pulsebeam_runtime::time::Instant;

use super::{Demand, Ready};

const MAX_PENDING: usize = 32;
const MAX_REQUESTS: usize = 4096;

type RequestKey = (NonZeroU32, NonZeroU64, NonZeroU64);
pub(in crate::control::controller) enum Source {
    Publisher(Box<crate::route::fabric::CompiledPublisherSend>),
    Relay(Box<crate::route::fabric::CompiledLiveRelay>),
    Warm,
}

pub(in crate::control::controller) struct Grant {
    pub(in crate::control::controller) path: Source,
    pub(in crate::control::controller) parent: ParentSend,
    pub(in crate::control::controller) expires: Instant,
}

impl Grant {
    pub(in crate::control::controller) fn expires(&self) -> Instant {
        self.expires
    }

    pub(in crate::control::controller) fn apply_target_demand(
        self,
        actor: &mut crate::control::controller::ControllerActor,
        demand: super::super::target_demand::Demand,
        now: Instant,
    ) {
        use crate::route::fabric::{
            LiveRelayChange, PublisherSendChange, target_demand::VersionedUpdate,
        };
        if self.parent.window.profile() != pulsebeam_core::fabric::Profile::Vp9 {
            return;
        }
        let Some(update) = demand.update(now, self.expires) else {
            return;
        };
        let update = VersionedUpdate {
            generation: demand.generation,
            update,
        };
        match self.path {
            Source::Publisher(route) => {
                let _ = actor.stage_publisher_send(PublisherSendChange::Demand(*route, update));
            }
            Source::Relay(route) => {
                let _ = actor.stage_fabric_relay_change(LiveRelayChange::Demand(*route, update));
            }
            Source::Warm => {}
        }
    }
}

#[derive(Default)]
pub(in super::super) struct RepairRequests {
    pending: Vec<Request>,
    // A request key is burned until its live label is retired. Repair timeout
    // is not permission to reopen the same request with another repair SSRC.
    seen: BTreeMap<RequestKey, BindingCutoff>,
}

struct Request {
    demand: Demand,
    parent: ParentSend,
    expires: Instant,
    ready: Option<Ready>,
}

impl RepairRequests {
    pub(in super::super) fn demand(&mut self, demand: Demand, grant: Grant, now: Instant) {
        let key = (demand.live, demand.branch, demand.request);
        if self.pending.len() >= MAX_PENDING
            || self.seen.len() >= MAX_REQUESTS
            || self.seen.contains_key(&key)
            || !grant.parent.cutoff.is_live()
            || !demand.matches_parent(grant.parent.window)
        {
            return;
        }
        let Some(limit) = now.checked_add(MAX_REPAIR_LIFETIME) else {
            return;
        };
        let expires = limit.min(grant.expires);
        if expires <= now {
            return;
        }
        self.seen.insert(key, grant.parent.cutoff.clone());
        self.pending.push(Request {
            demand,
            parent: grant.parent,
            expires,
            ready: None,
        });
    }

    pub(in super::super) fn ready(&mut self, bytes: &[u8], demand: Demand, now: Instant) {
        let Some(request) = self.pending.iter_mut().find(|request| {
            request.demand == demand && now < request.expires && request.parent.cutoff.is_live()
        }) else {
            return;
        };
        if request.ready.is_none() {
            request.ready = Ready::decode(bytes, request.parent.window);
        }
    }

    pub(in super::super) fn flush(
        &mut self,
        now: Instant,
        mut handoff: impl FnMut(ParentSend, Ready, Instant),
    ) {
        self.seen.retain(|_, cutoff| cutoff.is_live());
        self.pending.retain_mut(|request| {
            if now >= request.expires || !request.parent.cutoff.is_live() {
                return false;
            }
            if let Some(ready) = request.ready {
                handoff(request.parent.clone(), ready, request.expires);
                return false;
            }
            true
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pulsebeam_core::fabric::{Profile, wan::Window};
    use pulsebeam_runtime::time::Duration;

    #[test]
    fn media_ready_requires_a_live_single_use_demand_even_after_timeout() {
        let now = Instant::now();
        let expires = now + Duration::from_secs(5);
        let demand = Demand {
            live: NonZeroU32::MIN,
            source: NonZeroU64::MIN,
            branch: NonZeroU64::MIN,
            request: NonZeroU64::MIN,
            position: 0x18001,
        };
        let live = Window::new(Profile::H264, 0x18000, 0, demand.live, 0).unwrap();
        let (_fixture, _, tx) = crate::link::wan_host::SendFixture::new(live, expires);
        let cutoff = tx.cutoff();
        let repair = live
            .repair_window(demand.position, NonZeroU32::new(2).unwrap())
            .unwrap();
        let grant = || Grant {
            path: Source::Warm,
            parent: ParentSend {
                cutoff: cutoff.clone(),
                window: live,
            },
            expires,
        };
        let mut book = RepairRequests::default();
        let wire = |demand| {
            Ready {
                demand,
                window: repair,
            }
            .encode(live)
            .unwrap()
        };
        let ready = wire(demand);
        book.ready(&ready, demand, now);
        book.demand(demand, grant(), now);
        book.flush(now, |_, _, _| {
            panic!("unsolicited Ready must not be retained")
        });
        let changed = Demand {
            position: demand.position + 1,
            ..demand
        };
        book.demand(changed, grant(), now);
        book.ready(&wire(changed), changed, now);
        book.flush(now, |_, _, _| panic!("changed position cannot send"));
        book.ready(&ready, demand, now);
        let mut sent = 0;
        book.flush(now, |parent, confirmed, deadline| {
            assert_eq!(parent.cutoff.id(), cutoff.id());
            assert_eq!(confirmed.demand, demand);
            assert_eq!(deadline, now + MAX_REPAIR_LIFETIME);
            sent += 1;
        });
        assert_eq!(sent, 1);
        let later = now + MAX_REPAIR_LIFETIME;
        book.ready(&ready, demand, later);
        book.demand(demand, grant(), later);
        book.ready(&ready, demand, later);
        book.flush(later, |_, _, _| panic!("one request cannot send twice"));
        cutoff.fence();
        let fresh = Demand {
            request: NonZeroU64::new(2).unwrap(),
            ..demand
        };
        book.demand(fresh, grant(), later);
        assert!(book.pending.is_empty());
    }
}
