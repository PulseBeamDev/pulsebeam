//! Admission belongs to a publication in one regional context, not to a
//! session. Route changes and cache eviction must not replace this object.

use super::{
    Association, BTreeMap, BorrowMut, Declarations, Demands, Error, Port, PublicationId,
    SessionKey, Source,
};
use pulsebeam_core::{
    fabric::canonical::{Budget, Original, Priority, RtpAnchor, Transmission},
    packet::RtpPacket,
    rtp_window::Receipts,
};
use pulsebeam_runtime::time::Instant;
use pulsebeam_transport::dtls_srtp::wan::fabric::Datagram;
use std::net::SocketAddr;

mod pacing;
pub(in crate::cluster::fabric) use pacing::Queue;

pub struct Context {
    id: PublicationId,
    admitted: Receipts<64>,
    datagram_clock: Option<RtpAnchor>,
}

/// An authenticated arrival still requires original admission. Retain the
/// link coordinates for feedback even when the original is a duplicate.
pub struct Arrival {
    pub id: PublicationId,
    pub ssrc: u32,
    pub transmission: Transmission,
    key: SessionKey,
    datagram: Datagram,
}

impl std::fmt::Debug for Arrival {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Arrival")
            .field("key", &self.key)
            .field("ssrc", &self.ssrc)
            .field("index", &self.index())
            .finish_non_exhaustive()
    }
}
impl Arrival {
    fn binding(&self, demands: &Demands) -> Option<super::Binding> {
        let (source, request) = demands.upstream(self.id)?;
        if source != Source::Remote(Port::Peer(self.key)) {
            return None;
        }
        request.binding
    }

    pub(in crate::cluster::fabric) fn current(
        &self,
        demands: &Demands,
        budget: Budget,
    ) -> Option<Original<'_>> {
        Some(
            self.binding(demands)?
                .decode(budget, &self.datagram.bytes)
                .ok()?
                .0,
        )
    }

    pub(in crate::cluster::fabric) fn into_image(
        self,
        demands: &Demands,
        budget: Budget,
    ) -> Option<pulsebeam_core::fabric::OwnedPacket> {
        Some(
            self.binding(demands)?
                .decode_owned(budget, self.datagram.bytes.into())
                .ok()?
                .0,
        )
    }

    pub fn index(&self) -> u64 {
        self.datagram.index
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::cluster::fabric) struct SupplyKey {
    source: Source,
    declaration_id: u64,
    installed: u64,
}

impl SupplyKey {
    pub(in crate::cluster::fabric) fn relay(self) -> Option<(u64, u64)> {
        let router = match self.source {
            Source::Registration => return None,
            Source::Remote(Port::Peer(key)) => key.peer(),
            Source::Remote(Port::Handoff(id)) => id,
        };
        Some((router, self.installed))
    }
}

impl Demands {
    pub(in crate::cluster::fabric) fn supply_key(&self, id: PublicationId) -> Option<SupplyKey> {
        let (source, request) = self.upstream(id)?;
        Some(SupplyKey {
            source,
            declaration_id: request.declaration_id,
            installed: request.installed,
        })
    }

    pub fn open<A: BorrowMut<Association>>(
        &self,
        sessions: &mut BTreeMap<SessionKey, A>,
        key: SessionKey,
        from: SocketAddr,
        bytes: &[u8],
        budget: Budget,
    ) -> Option<Arrival> {
        let datagram = sessions
            .get_mut(&key)?
            .borrow_mut()
            .open_rtp(
                pulsebeam_runtime::time::Instant::now().into_std(),
                from,
                bytes,
            )
            .ok()?;
        self.arrival(key, datagram, budget)
    }

    pub(in crate::cluster::fabric) fn arrival(
        &self,
        key: SessionKey,
        datagram: Datagram,
        budget: Budget,
    ) -> Option<Arrival> {
        let ssrc = RtpPacket::parse(&datagram.bytes).ok()?.ssrc();
        let &id = self.incoming.get(&(key, ssrc))?;
        let binding = self.upstream(id)?.1.binding?;
        let (_, transmission) = binding.decode(budget, &datagram.bytes).ok()?;
        Some(Arrival {
            id,
            ssrc,
            transmission,
            key,
            datagram,
        })
    }
}

pub enum Destination<'a> {
    Local,
    Handoff { remote: u64, declaration_id: u64 },
    Peer(Submission<'a>),
}

/// Non-cloneable permission for one primary. The input and output leases
/// are checked again before committing a protection attempt.
pub struct Submission<'a> {
    permit: Permit,
    packet: Original<'a>,
}

struct Permit {
    id: PublicationId,
    input: SupplyKey,
    key: SessionKey,
    primary: u32,
}

impl Submission<'_> {
    pub fn key(&self) -> SessionKey {
        self.permit.key
    }

    pub fn protect<A: BorrowMut<Association>>(
        self,
        declarations: &Declarations,
        demands: &Demands,
        sessions: &mut BTreeMap<SessionKey, A>,
    ) -> Result<Option<Datagram>, Error> {
        if self
            .permit
            .priority(self.packet, declarations, demands)
            .is_none()
        {
            return Ok(None);
        }
        self.permit.submit(self.packet, Instant::now(), sessions)
    }
}

impl Permit {
    fn priority(
        &self,
        packet: Original<'_>,
        declarations: &Declarations,
        demands: &Demands,
    ) -> Option<Priority> {
        let port = Port::Peer(self.key);
        let output = demands.child(self.id, port)?;
        let supply = declarations.supply(self.id)?;
        if Some(self.input) != demands.supply_key(self.id)
            || supply.source != self.input.source
            || supply.record.declaration_id != self.input.declaration_id
            || declarations.exported(port, self.id)?.declaration_id != output.declaration_id
            || output.binding?.primary != self.primary
            || (self.input.source == Source::Registration
                && declarations
                    .feedback(self.id)
                    .is_some_and(|edge| edge.upgrade().is_none_or(|edge| !edge.active())))
        {
            return None;
        }
        let priority = packet.dd.select(output.selection)?.priority;
        (priority != Priority::Prune).then_some(priority)
    }

    fn submit<A: BorrowMut<Association>>(
        &self,
        packet: Original<'_>,
        now: Instant,
        sessions: &mut BTreeMap<SessionKey, A>,
    ) -> Result<Option<Datagram>, Error> {
        sessions
            .get_mut(&self.key)
            .ok_or(Error::Missing(self.key))?
            .borrow_mut()
            .submit_primary(now.into_std(), self.primary, packet)
            .map_err(|e| Error::Media(self.key, e))
    }
}

/// A dispatch borrows the current authorization snapshot. It cannot survive
/// a control transition. Consume it once to visit the eligible outputs.
pub struct Dispatch<'a, 'r> {
    id: PublicationId,
    packet: Original<'a>,
    declarations: &'r Declarations,
    demands: &'r Demands,
}

impl Context {
    pub fn new(id: PublicationId) -> Self {
        Self {
            id,
            admitted: Receipts::default(),
            datagram_clock: None,
        }
    }

    pub fn network<'a, 'r>(
        &mut self,
        declarations: &'r Declarations,
        demands: &'r Demands,
        arrival: &'a Arrival,
        budget: Budget,
    ) -> Option<Dispatch<'a, 'r>> {
        if self.id != arrival.id {
            return None;
        }
        let packet = arrival.current(demands, budget)?;
        let dispatch = self.admit(
            declarations,
            demands,
            Source::Remote(Port::Peer(arrival.key)),
            packet,
            budget,
        );
        #[cfg(feature = "sim")]
        if matches!(
            packet.profile,
            super::Profile::Opus | super::Profile::Av1 | super::Profile::H264
        ) {
            crate::sim_metrics::wan_repair::admission(
                arrival.key,
                arrival.ssrc,
                packet.position.get(),
                dispatch.is_some(),
            );
        }
        dispatch
    }

    pub fn local<'a, 'r>(
        &mut self,
        declarations: &'r Declarations,
        demands: &'r Demands,
        packet: Original<'a>,
        budget: Budget,
    ) -> Option<Dispatch<'a, 'r>> {
        let mut dispatch =
            self.admit(declarations, demands, Source::Registration, packet, budget)?;
        if packet.profile == super::Profile::Opaque {
            use pulsebeam_runtime::rand::{RngCore, os_rng};
            let now = pulsebeam_runtime::time::Instant::now().into_std();
            let clock = self.datagram_clock.get_or_insert_with(|| {
                RtpAnchor::new(now, os_rng().next_u32(), packet.profile.clock_rate())
            });
            dispatch.packet.timestamp = clock.timestamp(now);
        }
        Some(dispatch)
    }

    pub(in crate::cluster::fabric) fn handoff<'a, 'r>(
        &mut self,
        declarations: &'r Declarations,
        demands: &'r Demands,
        remote: u64,
        serial: u64,
        packet: Original<'a>,
        budget: Budget,
    ) -> Option<Dispatch<'a, 'r>> {
        if demands.upstream(self.id)?.1.declaration_id != serial {
            return None;
        }
        self.admit(
            declarations,
            demands,
            Source::Remote(Port::Handoff(remote)),
            packet,
            budget,
        )
    }

    fn admit<'a, 'r>(
        &mut self,
        declarations: &'r Declarations,
        demands: &'r Demands,
        source: Source,
        packet: Original<'a>,
        budget: Budget,
    ) -> Option<Dispatch<'a, 'r>> {
        let upstream = demands.upstream(self.id);
        let record = match upstream {
            Some((selected, request)) => {
                let supply = declarations.supply(self.id)?;
                if source != selected
                    || source != supply.source
                    || supply.record.declaration_id != request.declaration_id
                {
                    return None;
                }
                &supply.record
            }
            None if source == Source::Registration => declarations.registration(self.id)?,
            None => return None,
        };
        if record.primary_pt != u32::from(packet.profile.payload_types().ok()?[0]) {
            return None;
        }
        budget.packet_len(packet, false).ok()?;
        // A live publisher may produce without viewers. Consume N before
        // checking for outputs so a delayed duplicate cannot serve a new join.
        if !self.admitted.record(packet.position.get()) || upstream.is_none() {
            return None;
        }
        Some(Dispatch {
            id: self.id,
            packet,
            declarations,
            demands,
        })
    }
}

impl<'a> Dispatch<'a, '_> {
    pub fn visit(self, submit: impl FnMut(Destination<'a>, Original<'a>, Priority)) {
        self.visit_at(u64::MAX, submit);
    }
    pub(in crate::cluster::fabric) fn visit_at(
        self,
        frontier: u64,
        mut submit: impl FnMut(Destination<'a>, Original<'a>, Priority),
    ) {
        let Some(input) = self.demands.supply_key(self.id) else {
            return;
        };
        let mut send = |destination, mask| {
            let Some(decision) = self.packet.dd.select(mask) else {
                return;
            };
            #[cfg(feature = "sim")]
            if mask == 1 && matches!(destination, Destination::Peer(_)) {
                match (input.relay(), decision.priority) {
                    (None, Priority::Prune) => {
                        crate::sim_metrics::record_routing_counter("fabric_origin_base_pruned");
                    }
                    (Some(_), priority) if priority != Priority::Prune => {
                        crate::sim_metrics::record_routing_counter("fabric_relay_base_forwarded");
                    }
                    _ => {}
                }
            }
            if decision.priority != Priority::Prune {
                submit(destination, self.packet, decision.priority);
            }
        };
        if let Some(&mask) = self.demands.local.get(&self.id)
            && self
                .declarations
                .supply(self.id)
                .is_some_and(|s| s.local_match)
        {
            send(Destination::Local, mask);
        }
        for &port in self.demands.outputs.get(&self.id).into_iter().flatten() {
            let Some(request) = self.demands.child(self.id, port) else {
                continue;
            };
            if request.installed > frontier
                || !self
                    .declarations
                    .exported(port, self.id)
                    .is_some_and(|d| d.declaration_id == request.declaration_id)
            {
                continue;
            }
            let destination = match port {
                Port::Handoff(remote) => Destination::Handoff {
                    remote,
                    declaration_id: request.declaration_id,
                },
                Port::Peer(key) => {
                    let Some(binding) = request.binding else {
                        continue;
                    };
                    Destination::Peer(Submission {
                        permit: Permit {
                            id: self.id,
                            input,
                            key,
                            primary: binding.primary,
                        },
                        packet: self.packet,
                    })
                }
            };
            send(destination, request.selection);
        }
    }
}
