use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    io,
    net::SocketAddr,
    pin::Pin,
    task::{Context, Poll},
    time::Instant,
};

use pulsebeam_udp::{Ecn, ReceiveTime, ReceivedDatagram, SendStop, UdpSocket};

use pulsebeam_agent_quic::{
    quiche_driver::{Output, ServerConfig, Submission},
    quiche_edge::{Decision, Route, ServerCid, ServerEdge, ValidatedInitial},
    transport::UDP_PAYLOAD_BYTES,
};
use pulsebeam_runtime::{rt::EndpointInbox, sync::oneshot};

use super::{Association, SendScope};

const MAX_PRE_ADMISSION: usize = 64;
const MAX_ASSOCIATIONS: usize = 256;
const POLL_BUDGET: usize = 32;
const INPUT_CAPACITY: usize = 32;
const INPUT_BUDGET: usize = 8;

pub(crate) type ConnectionHandle = u64;

struct Resident {
    anchor: ServerCid,
    peer: Association,
    input: EndpointInbox<Input>,
}

struct Initial {
    proof: ValidatedInitial,
    received_at: ReceiveTime,
    check: InitialCheck,
}

enum InitialCheck {
    Pending(oneshot::Receiver<Option<Instant>>),
    Allowed(Instant),
}

struct Input {
    route: Route,
    received_at: ReceiveTime,
    // quiche's RecvInfo does not yet accept an ECN observation.
    _ecn: Option<Ecn>,
    packet: Box<[u8]>,
}

/// Shard-side QUIC dispatch and association projection. Only the worker
/// drives associations; socket receive can offer input but cannot run quiche.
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

pub(crate) enum Phase {
    Datagram,
    Progress,
}

#[derive(Default)]
pub(crate) struct Turn {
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

    pub(super) fn retire(
        &mut self,
        handle: ConnectionHandle,
        now: Instant,
        socket: Option<&mut UdpSocket>,
    ) {
        self.write_waiters.remove(&handle);
        if let Some(mut resident) = self.peers.remove(&handle) {
            while let Some(cid) = resident.peer.take_retired_source_id() {
                self.edge.retire(now, &cid, handle);
            }
            for cid in resident.peer.source_ids() {
                self.edge.retire(now, cid, handle);
            }
            if let Some(socket) = socket {
                resident.peer.send_close_once(now, |packet| {
                    let _ = submit(socket, packet.from, packet.to, packet.payload);
                });
            }
        }
    }

    pub fn receive(
        &mut self,
        item: ReceivedDatagram<'_>,
        now: Instant,
        check: impl FnOnce(ServerCid) -> Option<oneshot::Receiver<Option<Instant>>>,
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
                resident
                    .input
                    .offer_with(|| Input {
                        route,
                        received_at: item.received_at,
                        _ecn: item.ecn,
                        packet: Box::from(packet),
                    })
                    .then_some(handle)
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
                let check = check(proof.original_cid()?)?;
                self.next = handle;
                self.initials.insert(
                    handle,
                    Initial {
                        proof,
                        received_at: item.received_at,
                        check: InitialCheck::Pending(check),
                    },
                );
                None
            }
        }
    }

    pub fn poll_initials(&mut self, cx: &mut Context<'_>, mut wake: impl FnMut(ConnectionHandle)) {
        self.initials.retain(|&handle, initial| {
            let InitialCheck::Pending(reply) = &mut initial.check else {
                return true;
            };
            match Pin::new(reply).poll(cx) {
                Poll::Pending => true,
                Poll::Ready(Ok(Some(deadline))) => {
                    initial.check = InitialCheck::Allowed(deadline);
                    wake(handle);
                    true
                }
                Poll::Ready(_) => false,
            }
        });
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

    pub fn step(
        &mut self,
        handle: ConnectionHandle,
        now: Instant,
        mut service: impl FnMut(&mut Association, Phase) -> bool,
    ) -> bool {
        if let Some(initial) = self.initials.remove(&handle) {
            if !matches!(initial.check, InitialCheck::Allowed(deadline) if now < deadline) {
                return false;
            }
            let Ok((anchor, peer)) = Association::admit(
                &mut self.edge,
                initial.proof,
                handle,
                &mut self.config,
                now,
                initial.received_at.wall,
            ) else {
                return false;
            };
            self.peers.insert(
                handle,
                Resident {
                    anchor,
                    peer,
                    input: EndpointInbox::new(INPUT_CAPACITY),
                },
            );
        }
        let Some(resident) = self.peers.get_mut(&handle) else {
            return false;
        };
        let peer = &mut resident.peer;
        for _ in 0..INPUT_BUDGET {
            let Some(mut input) = resident.input.pop() else {
                break;
            };
            peer.receive(now, input.received_at.wall, input.route, &mut input.packet);
            // Drain between inputs: the decoded DATAGRAM queue is smaller than the inbox.
            if peer.is_admitted() {
                service(peer, Phase::Datagram);
            }
        }
        peer.tick(now);
        let again = service(peer, Phase::Progress) || !resident.input.is_empty();
        while let Some(cid) = peer.take_retired_source_id() {
            self.edge.retire(now, &cid, handle);
            if resident.anchor.as_quiche() == cid
                && let Some(anchor) = peer.source_ids().find_map(|cid| ServerCid::parse(cid))
            {
                resident.anchor = anchor;
            }
        }
        if peer.is_closed() {
            self.retire(handle, now, None);
            return false;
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
        again
    }

    pub fn write(
        &mut self,
        handle: ConnectionHandle,
        socket: &mut UdpSocket,
        now: Instant,
        mut again: bool,
        mut live: impl FnMut(SendScope) -> bool,
    ) -> io::Result<Turn> {
        let Some(resident) = self.peers.get_mut(&handle) else {
            return Ok(Turn::default());
        };
        let peer = &mut resident.peer;
        peer.fence_output(&mut live);
        if peer.is_closed() {
            // The next turn disposes the session and withdraws its aliases.
            again = true;
        } else if self.blocked {
            self.write_waiters.insert(handle);
        } else if peer.prepare_output(now).is_err() {
            peer.retire_output();
            again = true;
        } else {
            again |= matches!(peer.output(now), Output::Invalidated(_));
            if let Some(result) = peer.submit_output(now, live, |packet| {
                match submit(socket, packet.from, packet.to, packet.payload) {
                    Ok(receipt) => (receipt, Ok(receipt)),
                    Err(error) => (Submission::Failed, Err(error)),
                }
            }) {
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
