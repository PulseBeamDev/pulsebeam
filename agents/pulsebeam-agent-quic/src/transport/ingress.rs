use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    io,
    net::SocketAddr,
    time::Instant,
};

use pulsebeam_udp::{ReceivedDatagram, SendStop, UdpSocket};

use crate::{
    quiche_driver::{Output, ServerConfig, Submission},
    quiche_edge::{Decision, Route, ServerCid, ServerEdge},
};

use super::{UDP_PAYLOAD_BYTES, server::ServerAssociation};

const MAX_PRE_ADMISSION: usize = 64;
const MAX_ASSOCIATIONS: usize = 256;
const POLL_BUDGET: usize = 32;

pub type ConnectionHandle = u64;
pub type Association = ServerAssociation;

struct Resident {
    anchor: ServerCid,
    peer: Association,
    queued: bool,
    deadline: Option<Instant>,
}

/// Owns socket-side QUIC dispatch and exact association lifetimes. Socket I/O
/// is supplied by the caller; no UDP loan or output attempt spans a turn.
pub struct Ingress {
    edge: ServerEdge<ConnectionHandle>,
    config: ServerConfig,
    peers: BTreeMap<ConnectionHandle, Resident>,
    ready: VecDeque<ConnectionHandle>,
    deadlines: BTreeSet<(Instant, ConnectionHandle)>,
    next: ConnectionHandle,
    blocked: bool,
    ingress: u64,
    replies: VecDeque<StatelessReply>,
}

struct StatelessReply {
    route: Route,
    payload: Box<[u8]>,
}

impl Ingress {
    pub fn on_shard(config: ServerConfig, shard: u16, now: Instant) -> io::Result<Self> {
        let edge = ServerEdge::with_prefix(now, 8 * MAX_ASSOCIATIONS, Some(shard))
            .map_err(io::Error::other)?;
        Ok(Self {
            edge,
            config,
            peers: BTreeMap::new(),
            ready: VecDeque::new(),
            deadlines: BTreeSet::new(),
            next: 0,
            blocked: false,
            ingress: u64::from(shard),
            replies: VecDeque::new(),
        })
    }

    pub fn deadline(&self) -> Option<Instant> {
        self.deadlines.first().map(|&(at, _)| at)
    }

    pub fn wants_write(&self) -> bool {
        self.blocked
    }

    pub fn runnable(&self) -> bool {
        !self.blocked && (!self.ready.is_empty() || !self.replies.is_empty())
    }

    fn enqueue(
        ready: &mut VecDeque<ConnectionHandle>,
        handle: ConnectionHandle,
        peer: &mut Resident,
    ) {
        if !peer.queued {
            peer.queued = true;
            ready.push_back(handle);
        }
    }

    pub fn schedule(&mut self, handle: ConnectionHandle) {
        if let Some(peer) = self.peers.get_mut(&handle) {
            Self::enqueue(&mut self.ready, handle, peer);
        }
    }

    pub fn schedule_all(&mut self) {
        for (&handle, peer) in &mut self.peers {
            Self::enqueue(&mut self.ready, handle, peer);
        }
    }

    fn arm(
        deadlines: &mut BTreeSet<(Instant, ConnectionHandle)>,
        handle: ConnectionHandle,
        resident: &mut Resident,
        deadline: Option<Instant>,
    ) {
        if resident.deadline == deadline {
            return;
        }
        if let Some(previous) = resident.deadline {
            deadlines.remove(&(previous, handle));
        }
        if let Some(at) = deadline {
            deadlines.insert((at, handle));
        }
        resident.deadline = deadline;
    }

    pub fn get(&mut self, handle: ConnectionHandle) -> Option<&mut Association> {
        self.peers.get_mut(&handle).map(|r| &mut r.peer)
    }

    pub fn receive(
        &mut self,
        item: ReceivedDatagram<'_>,
        now: Instant,
        service: impl FnOnce(ConnectionHandle, &mut Association),
    ) {
        let mut scratch = [0; UDP_PAYLOAD_BYTES as usize];
        let Some(packet) = scratch.get_mut(..item.payload.len()) else {
            return;
        };
        packet.copy_from_slice(item.payload);
        let route = Route {
            ingress: self.ingress,
            local: item.destination,
            peer: item.source,
        };
        self.edge.reap(now, POLL_BUDGET);
        let mut reply = [0; UDP_PAYLOAD_BYTES as usize];
        match self.edge.decide(now, route, packet, &mut reply) {
            Decision::Drop => {}
            Decision::Reply { len } => {
                if self.replies.len() < POLL_BUDGET
                    && let Some(payload) = reply.get(..len)
                {
                    self.replies.push_back(StatelessReply {
                        route,
                        payload: Box::from(payload),
                    });
                }
            }
            Decision::Forward(handle) => {
                let Some(peer) = self.get(handle) else { return };
                peer.receive(now, item.received_at.wall, route, packet);
                if peer.is_admitted() {
                    service(handle, peer);
                }
                self.schedule(handle);
            }
            Decision::Admit(proof) => {
                if self.peers.len() >= MAX_ASSOCIATIONS
                    || self
                        .peers
                        .values()
                        .filter(|r| !r.peer.is_admitted())
                        .take(MAX_PRE_ADMISSION)
                        .count()
                        >= MAX_PRE_ADMISSION
                {
                    return;
                }
                let Some(handle) = self.next.checked_add(1) else {
                    return;
                };
                let Ok((anchor, peer)) = Association::admit(
                    &mut self.edge,
                    proof,
                    handle,
                    &mut self.config,
                    now,
                    item.received_at.wall,
                ) else {
                    return;
                };
                self.next = handle;
                self.peers.insert(
                    handle,
                    Resident {
                        anchor,
                        peer,
                        queued: false,
                        deadline: None,
                    },
                );
                self.schedule(handle);
            }
        }
    }

    pub fn poll(
        &mut self,
        socket: &mut UdpSocket,
        now: Instant,
        mut service: impl FnMut(ConnectionHandle, &mut Association) -> bool,
    ) -> io::Result<()> {
        for _ in 0..POLL_BUDGET {
            let Some((at, handle)) = self.deadlines.first().copied() else {
                break;
            };
            if at > now {
                break;
            }
            self.deadlines.pop_first();
            if let Some(resident) = self.peers.get_mut(&handle) {
                resident.deadline = None;
                Self::enqueue(&mut self.ready, handle, resident);
            }
        }
        self.blocked = false;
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
        let budget = POLL_BUDGET.min(self.ready.len());
        for _ in 0..budget {
            let Some(handle) = self.ready.pop_front() else {
                break;
            };
            let Some(resident) = self.peers.get_mut(&handle) else {
                continue;
            };
            resident.queued = false;
            let peer = &mut resident.peer;
            peer.tick(now);
            let mut again = service(handle, peer);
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
                Self::arm(&mut self.deadlines, handle, resident, None);
                self.peers.remove(&handle);
                continue;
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
                again = true;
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
                    again = true;
                    match result? {
                        Submission::Blocked => self.blocked = true,
                        Submission::Failed => peer.close(),
                        _ => (),
                    }
                }
            }
            let deadline = peer.next_deadline(now);
            Self::arm(&mut self.deadlines, handle, resident, deadline);
            if again {
                Self::enqueue(&mut self.ready, handle, resident);
            }
        }
        Ok(())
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
