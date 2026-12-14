use std::task::Poll;

use pulsebeam_link::{BindingCutoff, BindingId, NetworkId};
use pulsebeam_runtime::time::Instant;

use crate::{
    control::{controller::ControllerActor, link::wan::RepairSendPermit},
    link::wan_host::{ParentSend, PendingTx},
};

const MAX_FLIGHTS: usize = 32;

#[derive(Default)]
pub(in crate::control::controller::peer_ownership) struct RepairSends {
    flights: Vec<Flight>,
}

struct Flight {
    parent: BindingCutoff,
    cutoff: BindingCutoff,
    expires: Instant,
    staged: Option<Box<PendingTx>>,
}

impl Drop for Flight {
    fn drop(&mut self) {
        self.cutoff.fence();
    }
}

impl RepairSends {
    pub(in crate::control::controller::peer_ownership) fn start(
        &mut self,
        actor: &mut ControllerActor,
        peer: NetworkId,
        parent: ParentSend,
        permit: impl Into<RepairSendPermit>,
        expires: Instant,
        now: Instant,
    ) -> Option<BindingId> {
        if self.flights.len() >= MAX_FLIGHTS {
            return None;
        }
        let (cutoff, pending) = actor
            .links
            .as_mut()?
            .stage_wan_repair_transport(peer, parent.clone(), permit, expires, now)
            .ok()?;
        let binding = cutoff.id();
        self.flights.push(Flight {
            parent: parent.cutoff,
            cutoff,
            expires,
            staged: Some(Box::new(pending)),
        });
        Some(binding)
    }

    pub(in crate::control::controller::peer_ownership) fn step(
        &mut self,
        actor: &mut ControllerActor,
        now: Instant,
    ) {
        self.flights.retain_mut(|flight| {
            if now < flight.expires
                && flight.parent.is_live()
                && flight.cutoff.is_live()
                && flight.advance()
            {
                return true;
            }
            flight.retire(actor);
            false
        });
    }
}

impl Flight {
    fn advance(&mut self) -> bool {
        let Some(pending) = &mut self.staged else {
            return true;
        };
        match pending.poll() {
            Poll::Pending => true,
            Poll::Ready(tx) => {
                self.staged = None;
                tx.is_some()
            }
        }
    }

    fn retire(&self, actor: &mut ControllerActor) {
        self.cutoff.fence();
        if let Some(links) = &mut actor.links {
            links.retire_wan_send(&self.cutoff);
        }
    }
}
