use std::task::Poll;

use pulsebeam_link::{BindingCutoff, BindingId, NetworkId};
use pulsebeam_queue::TrySendError;
use pulsebeam_runtime::time::Instant;

use crate::{
    control::{controller::ControllerActor, link::wan::RepairSendPermit},
    link::wan_host::{ParentSend, PendingTx},
    route::fabric::relay::PeerRepairHandoff,
};

use super::super::media_repair::Packet;

#[derive(Default)]
pub(in crate::control::controller::peer_ownership) struct RepairSends {
    flights: Vec<Flight>,
}

struct Flight {
    parent: BindingCutoff,
    cutoff: BindingCutoff,
    expires: Instant,
    work: Option<SendWork>,
}

enum SendWork {
    Pending(Box<StagedRepair>),
    Ready(Box<PeerRepairHandoff>),
}

struct StagedRepair {
    pending: PendingTx,
    packet: Packet,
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
        packet: impl Into<Packet>,
        now: Instant,
    ) -> Option<BindingId> {
        if self.flights.len() >= super::super::provisioned::REPAIR_LOOKUP_BUDGET {
            return None;
        }
        let packet = packet.into();
        let expires = packet.expires();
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
            work: Some(SendWork::Pending(Box::new(StagedRepair {
                pending,
                packet,
            }))),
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
                && flight.advance(actor, now)
            {
                return true;
            }
            flight.retire(actor);
            false
        });
    }

    pub(in crate::control::controller::peer_ownership) fn cancel(
        &mut self,
        actor: &mut ControllerActor,
        binding: BindingId,
    ) {
        if let Some(index) = self
            .flights
            .iter()
            .position(|flight| flight.cutoff.id() == binding)
        {
            self.flights.swap_remove(index).retire(actor);
        }
    }
}

impl Flight {
    fn advance(&mut self, actor: &mut ControllerActor, now: Instant) -> bool {
        let handoff = match self.work.take() {
            None => return true,
            Some(SendWork::Ready(handoff)) => handoff,
            Some(SendWork::Pending(mut staged)) => match staged.pending.poll() {
                Poll::Pending => {
                    self.work = Some(SendWork::Pending(staged));
                    return true;
                }
                Poll::Ready(None) => return false,
                Poll::Ready(Some(tx)) => match staged.packet {
                    Packet::Shard(located) => Box::new(PeerRepairHandoff { located, tx }),
                    Packet::Warm(packet) => {
                        return packet.is_live(now)
                            && tx.try_send(now, packet.expires, packet.position, packet.packet);
                    }
                },
            },
        };
        match actor.try_handoff_peer_repair(handoff) {
            Ok(()) => true,
            Err(TrySendError::Full(handoff)) => {
                self.work = Some(SendWork::Ready(handoff));
                true
            }
            Err(TrySendError::Closed(_)) => false,
        }
    }

    fn retire(&self, actor: &mut ControllerActor) {
        self.cutoff.fence();
        if let Some(links) = &mut actor.links {
            links.retire_wan_send(&self.cutoff);
        }
    }
}
