use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    io,
    net::SocketAddr,
    time::Instant,
};

use pulsebeam_udp::{Ecn, ReceiveTime, ReceivedDatagram, SendStop, UdpSocket};

use crate::{
    quiche_driver::{Output, ServerConfig, Submission},
    quiche_edge::{Decision, Route, ServerCid, ServerEdge, ValidatedInitial},
};

use super::{UDP_PAYLOAD_BYTES, server::ServerAssociation};

const MAX_PRE_ADMISSION: usize = 64;
const MAX_ASSOCIATIONS: usize = 256;
const POLL_BUDGET: usize = 32;
const INPUT_CAPACITY: usize = 32;
const INPUT_BUDGET: usize = 8;

pub type ConnectionHandle = u64;
pub type Association = ServerAssociation;

struct Resident {
    anchor: ServerCid,
    peer: Association,
    input: VecDeque<Input>,
}

struct Initial {
    proof: ValidatedInitial,
    received_at: ReceiveTime,
}

struct Input {
    route: Route,
    received_at: ReceiveTime,
    // quiche's RecvInfo does not yet accept an ECN observation.
    _ecn: Option<Ecn>,
    packet: Box<[u8]>,
}

/// Owns socket-side QUIC dispatch and exact association lifetimes. Socket I/O
/// is supplied by the caller; no UDP loan or output attempt spans a turn.
pub struct Ingress {
    edge: ServerEdge<ConnectionHandle>,
    config: ServerConfig,
    peers: BTreeMap<ConnectionHandle, Resident>,
    initials: BTreeMap<ConnectionHandle, Initial>,
    write_waiters: BTreeSet<ConnectionHandle>,
    next: ConnectionHandle,
    blocked: bool,
    ingress: u64,
    replies: VecDeque<StatelessReply>,
}

struct StatelessReply {
    route: Route,
    payload: Box<[u8]>,
}

#[derive(Default)]
pub struct Turn {
    pub again: bool,
    pub deadline: Option<Instant>,
}

impl Ingress {
    pub fn on_shard(config: ServerConfig, shard: u16, now: Instant) -> io::Result<Self> {
        let edge = ServerEdge::with_prefix(now, 8 * MAX_ASSOCIATIONS, Some(shard))
            .map_err(io::Error::other)?;
        Ok(Self {
            edge,
            config,
            peers: BTreeMap::new(),
            initials: BTreeMap::new(),
            write_waiters: BTreeSet::new(),
            next: 0,
            blocked: false,
            ingress: u64::from(shard),
            replies: VecDeque::new(),
        })
    }

    pub fn wants_write(&self) -> bool {
        self.blocked
    }

    pub fn has_replies(&self) -> bool {
        !self.blocked && !self.replies.is_empty()
    }

    pub fn resume_writes(&mut self) -> impl Iterator<Item = ConnectionHandle> {
        self.blocked = false;
        std::mem::take(&mut self.write_waiters).into_iter()
    }

    pub fn get(&mut self, handle: ConnectionHandle) -> Option<&mut Association> {
        self.peers.get_mut(&handle).map(|r| &mut r.peer)
    }

    pub fn receive(
        &mut self,
        item: ReceivedDatagram<'_>,
        now: Instant,
    ) -> Option<ConnectionHandle> {
        let mut scratch = [0; UDP_PAYLOAD_BYTES as usize];
        let packet = scratch.get_mut(..item.payload.len())?;
        packet.copy_from_slice(item.payload);
        let route = Route {
            ingress: self.ingress,
            local: item.destination,
            peer: item.source,
        };
        self.edge.reap(now, POLL_BUDGET);
        let mut reply = [0; UDP_PAYLOAD_BYTES as usize];
        match self.edge.decide(now, route, packet, &mut reply) {
            Decision::Drop => None,
            Decision::Reply { len } => {
                if self.replies.len() < POLL_BUDGET
                    && let Some(payload) = reply.get(..len)
                {
                    self.replies.push_back(StatelessReply {
                        route,
                        payload: Box::from(payload),
                    });
                }
                None
            }
            Decision::Forward(handle) => {
                let resident = self.peers.get_mut(&handle)?;
                if resident.input.len() >= INPUT_CAPACITY {
                    return None;
                }
                resident.input.push_back(Input {
                    route,
                    received_at: item.received_at,
                    _ecn: item.ecn,
                    packet: Box::from(packet),
                });
                Some(handle)
            }
            Decision::Admit(proof) => {
                let pending = self.initials.len();
                let remaining = MAX_PRE_ADMISSION.saturating_sub(pending);
                if self.peers.len().saturating_add(pending) >= MAX_ASSOCIATIONS
                    || self
                        .peers
                        .values()
                        .filter(|r| !r.peer.is_admitted())
                        .take(remaining)
                        .count()
                        == remaining
                    || self
                        .initials
                        .values()
                        .any(|initial| initial.proof.cid() == proof.cid())
                {
                    return None;
                }
                let handle = self.next.checked_add(1)?;
                self.next = handle;
                self.initials.insert(
                    handle,
                    Initial {
                        proof,
                        received_at: item.received_at,
                    },
                );
                Some(handle)
            }
        }
    }

    pub fn flush_replies(&mut self, socket: &mut UdpSocket) -> io::Result<()> {
        if self.blocked {
            return Ok(());
        }
        for _ in 0..POLL_BUDGET {
            let Some(reply) = self.replies.pop_front() else {
                break;
            };
            if submit(socket, reply.route.local, reply.route.peer, &reply.payload)?
                == Submission::Blocked
            {
                self.blocked = true;
                // Stateless retries are regenerated by a fresh Initial if needed.
                break;
            }
        }
        Ok(())
    }

    /// Consume a bounded FIFO prefix at the host's turn time. Drain application
    /// datagrams between packets so a single burst cannot overfill quiche's
    /// smaller decoded datagram queue before the composition can read it.
    pub fn receive_pending(
        &mut self,
        handle: ConnectionHandle,
        now: Instant,
        mut service: impl FnMut(&mut Association),
    ) -> bool {
        let Some(resident) = self.peers.get_mut(&handle) else {
            return false;
        };
        for _ in 0..INPUT_BUDGET {
            let Some(mut input) = resident.input.pop_front() else {
                break;
            };
            resident
                .peer
                .receive(now, input.received_at.wall, input.route, &mut input.packet);
            if resident.peer.is_admitted() {
                service(&mut resident.peer);
            }
        }
        !resident.input.is_empty()
    }

    pub fn step(
        &mut self,
        handle: ConnectionHandle,
        socket: &mut UdpSocket,
        now: Instant,
        service: impl FnOnce(&mut Association) -> bool,
    ) -> io::Result<Turn> {
        if let Some(initial) = self.initials.remove(&handle) {
            let Ok((anchor, peer)) = Association::admit(
                &mut self.edge,
                initial.proof,
                handle,
                &mut self.config,
                now,
                initial.received_at.wall,
            ) else {
                return Ok(Turn::default());
            };
            self.peers.insert(
                handle,
                Resident {
                    anchor,
                    peer,
                    input: VecDeque::new(),
                },
            );
        }
        let Some(resident) = self.peers.get_mut(&handle) else {
            return Ok(Turn::default());
        };
        let peer = &mut resident.peer;
        peer.tick(now);
        let mut again = service(peer);
        while let Some(cid) = peer.take_retired_source_id() {
            self.edge.retire(now, &cid, handle);
            if resident.anchor.as_quiche() == cid
                && let Some(anchor) = peer.source_ids().find_map(|cid| ServerCid::parse(cid))
            {
                resident.anchor = anchor;
            }
        }
        if peer.is_closed() {
            for cid in peer.source_ids() {
                self.edge.retire(now, cid, handle);
            }
            self.peers.remove(&handle);
            self.write_waiters.remove(&handle);
            return Ok(Turn::default());
        }
        if peer.is_admitted() {
            for _ in 0..peer.source_id_capacity() {
                if peer
                    .issue_alias(&mut self.edge, resident.anchor, handle)
                    .is_err()
                {
                    break;
                }
            }
        }
        if self.blocked {
            self.write_waiters.insert(handle);
        } else if peer.prepare_output(now).is_err() {
            peer.retire_output();
            again = true;
        } else {
            again |= matches!(peer.output(now), Output::Invalidated(_));
            if let Some(result) = peer.submit_output(
                now,
                |_| true,
                |packet| match submit(socket, packet.from, packet.to, packet.payload) {
                    Ok(receipt) => (receipt, Ok(receipt)),
                    Err(error) => (Submission::Failed, Err(error)),
                },
            ) {
                match result? {
                    Submission::Blocked => {
                        self.blocked = true;
                        self.write_waiters.insert(handle);
                    }
                    Submission::Failed => {
                        peer.close();
                        again = true;
                    }
                    _ => again = true,
                }
            }
        }
        Ok(Turn {
            again,
            deadline: peer.next_deadline(now),
        })
    }
}

fn submit(
    socket: &mut UdpSocket,
    from: SocketAddr,
    to: SocketAddr,
    payload: &[u8],
) -> io::Result<Submission> {
    let report = socket.try_send_one(to, payload, Some(from.ip()), false);
    match (report.accepted, report.stop) {
        (1, _) => Ok(Submission::Submitted),
        (0, Some(SendStop::Blocked)) => Ok(Submission::Blocked),
        (0, Some(ref stop)) if stop.is_path_mtu_error() => Ok(Submission::Failed),
        (0, Some(SendStop::Error(error))) => Err(error),
        _ => Err(io::Error::other("UDP did not account for QUIC output")),
    }
}
