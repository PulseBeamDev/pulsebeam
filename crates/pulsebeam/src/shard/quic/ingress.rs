//! One logical shard's native QUIC listener. UDP and mailbox ownership stay
//! in the shard worker; protected output stays with its exact association.

use std::{
    collections::{HashMap, VecDeque},
    io,
    net::SocketAddr,
    num::NonZeroU64,
    time::Duration,
};

use pulsebeam_agent_quic::{
    quiche_driver::{Output, ServerConfig, Submission},
    quiche_edge::{Decision, Route, ServerCid, ServerEdge},
    transport::{UDP_PAYLOAD_BYTES, server::ServerAssociation, server_tls::ServerTls},
};
use pulsebeam_runtime::time::Instant;
use pulsebeam_udp::{ReceivedDatagram, SendStop, UdpSocket};

use crate::{
    id::ShardId,
    quic_routes::{AssociationTarget, QuicRoutes, Target},
};

const MTU: usize = UDP_PAYLOAD_BYTES as usize;
const MAX_CONNECTIONS: usize = 256;
const MAX_PRE_ADMISSION: usize = 64;
const MAX_ALIASES: usize = MAX_CONNECTIONS * 8;
const POLL_BUDGET: usize = 32;
const REPLY_LIFETIME: Duration = Duration::from_secs(1);

pub(crate) type ConnectionHandle = NonZeroU64;

pub(crate) struct Ingress {
    config: ServerConfig,
    edge: ServerEdge<ConnectionHandle>,
    routes: QuicRoutes,
    shard: ShardId,
    ingress: u64,
    last_handle: u64,
    peers: HashMap<ConnectionHandle, Peer>,
    ready: VecDeque<ConnectionHandle>,
    scan: usize,
    blocked: Option<ConnectionHandle>,
    reply: Option<Reply>,
    reply_bytes: [u8; MTU],
}

struct Peer {
    port: ServerAssociation,
    aliases: Vec<ServerCid>,
}

struct Reply {
    route: Route,
    len: usize,
    expires: Instant,
}

impl Ingress {
    pub(crate) fn new(
        tls: &ServerTls,
        shard: ShardId,
        routes: QuicRoutes,
        now: Instant,
    ) -> io::Result<Self> {
        Ok(Self {
            config: tls.listener_config()?,
            edge: ServerEdge::new(now.into_std(), MAX_ALIASES).map_err(io::Error::other)?,
            routes,
            shard,
            ingress: u64::try_from(shard.index()).map_err(io::Error::other)?,
            last_handle: 0,
            peers: HashMap::new(),
            ready: VecDeque::new(),
            scan: 0,
            blocked: None,
            reply: None,
            reply_bytes: [0; MTU],
        })
    }

    pub(crate) fn routes(&self) -> &QuicRoutes {
        &self.routes
    }

    pub(super) fn get(&mut self, handle: ConnectionHandle) -> Option<&mut ServerAssociation> {
        self.peers.get_mut(&handle).map(|peer| &mut peer.port)
    }

    pub(super) fn schedule(&mut self) {
        self.scan = self.ready.len();
    }

    pub(super) fn runnable(&self) -> bool {
        self.scan != 0 && !self.wants_write()
    }

    pub(super) fn wants_write(&self) -> bool {
        self.reply.is_some() || self.blocked.is_some()
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        self.peers
            .values()
            .filter_map(|peer| peer.port.next_deadline().map(Instant::from_std))
            .chain(self.reply.as_ref().map(|reply| reply.expires))
            .min()
    }

    pub(crate) fn receive(
        &mut self,
        target: Target,
        datagram: ReceivedDatagram<'_>,
        now: Instant,
        service: impl FnOnce(ConnectionHandle, &mut ServerAssociation),
    ) {
        if target.shard() != self.shard
            || self.routes.resolve(datagram.payload, now) != Some(target)
        {
            return;
        }
        let route = Route {
            ingress: self.ingress,
            local: datagram.destination,
            peer: datagram.source,
        };
        let mut scratch = [0; MTU];
        let Some(packet) = scratch.get_mut(..datagram.payload.len()) else {
            return;
        };
        packet.copy_from_slice(datagram.payload);
        let now_std = now.into_std();
        match target {
            Target::Live { cid, owner } => {
                if self.edge.live_target(cid, self.ingress) != Some(owner.incarnation) {
                    return;
                }
                let Some(peer) = self.peers.get_mut(&owner.incarnation) else {
                    return;
                };
                peer.port.receive(now_std, route, packet);
                Self::maintain_cids(peer, &self.routes, &mut self.edge, owner, now);
                if peer.port.is_admitted() && peer.port.application_ready() {
                    service(owner.incarnation, &mut peer.port);
                }
            }
            Target::Placement { .. } => {
                if self.peers.len() >= MAX_CONNECTIONS
                    || self
                        .peers
                        .values()
                        .filter(|peer| !peer.port.is_admitted())
                        .take(MAX_PRE_ADMISSION)
                        .count()
                        >= MAX_PRE_ADMISSION
                {
                    return;
                }
                self.edge.reap(now_std, POLL_BUDGET);
                let reply = if self.reply.is_none() && self.blocked.is_none() {
                    &mut self.reply_bytes[..]
                } else {
                    &mut []
                };
                match self.edge.decide(now_std, route, packet, reply) {
                    Decision::Reply { len } => {
                        if let Some(expires) = now.checked_add(REPLY_LIFETIME) {
                            self.reply = Some(Reply {
                                route,
                                len,
                                expires,
                            });
                        }
                    }
                    Decision::Admit(proof) => {
                        let Some(handle) =
                            self.last_handle.checked_add(1).and_then(NonZeroU64::new)
                        else {
                            return;
                        };
                        self.last_handle = handle.get();
                        if let Ok((cid, port)) = ServerAssociation::admit(
                            &mut self.edge,
                            proof,
                            handle,
                            &mut self.config,
                            now_std,
                        ) {
                            let owner = AssociationTarget {
                                shard: self.shard,
                                incarnation: handle,
                            };
                            if !self.routes.insert_live(cid, owner, now) {
                                self.edge.retire(now_std, &cid.as_quiche(), handle);
                                return;
                            }
                            self.ready.push_back(handle);
                            self.peers.insert(
                                handle,
                                Peer {
                                    port,
                                    aliases: vec![cid],
                                },
                            );
                        }
                    }
                    Decision::Drop | Decision::Forward(_) => (),
                }
            }
        }
        self.schedule();
    }

    pub(crate) fn poll(
        &mut self,
        socket: &mut UdpSocket,
        now: Instant,
        mut service: impl FnMut(ConnectionHandle, &mut ServerAssociation),
    ) -> io::Result<()> {
        if self.deadline().is_some_and(|deadline| deadline <= now) {
            self.schedule();
        }
        self.edge.reap(now.into_std(), POLL_BUDGET);
        if let Some(reply) = self.reply.take()
            && reply.expires > now
            && let Some(payload) = self.reply_bytes.get(..reply.len)
            && submit(socket, reply.route.local, reply.route.peer, payload)? == Write::Blocked
        {
            self.reply = Some(reply);
            return Ok(());
        }
        if let Some(handle) = self.blocked.take()
            && let Some(peer) = self.peers.get_mut(&handle)
        {
            peer.port.tick(now.into_std());
            if Self::flush(&mut peer.port, socket)? == Write::Blocked {
                self.blocked = Some(handle);
                return Ok(());
            }
        }
        let mut generated = false;
        for _ in 0..self.scan.min(POLL_BUDGET) {
            let Some(handle) = self.ready.pop_front() else {
                break;
            };
            self.scan = self.scan.saturating_sub(1);
            let Some(peer) = self.peers.get_mut(&handle) else {
                continue;
            };
            let owner = AssociationTarget {
                shard: self.shard,
                incarnation: handle,
            };
            peer.port.tick(now.into_std());
            service(handle, &mut peer.port);
            Self::maintain_cids(peer, &self.routes, &mut self.edge, owner, now);
            if peer.port.is_closed() {
                self.peers.remove(&handle);
                continue;
            }
            self.ready.push_back(handle);
            // A local close may invalidate the held image. Resolve it before
            // letting quiche seal a replacement in the sole driver slot.
            if let Output::Invalidated(id) = peer.port.output() {
                peer.port
                    .settle_output(id, Submission::Cancelled)
                    .map_err(io::Error::other)?;
            }
            if peer.port.prepare_output().is_err() {
                peer.port.close();
                continue;
            }
            match Self::flush(&mut peer.port, socket)? {
                Write::Blocked => {
                    self.blocked = Some(handle);
                    break;
                }
                Write::Sent => generated = true,
                Write::Idle | Write::PathMtu => (),
            }
        }
        if generated {
            self.schedule();
        }
        Ok(())
    }

    fn maintain_cids(
        peer: &mut Peer,
        routes: &QuicRoutes,
        edge: &mut ServerEdge<ConnectionHandle>,
        owner: AssociationTarget,
        now: Instant,
    ) {
        while let Some(retired) = peer.port.take_retired_source_id() {
            if let Some(cid) = ServerCid::parse(&retired) {
                routes.retire(cid, owner);
                edge.retire(now.into_std(), &retired, owner.incarnation);
                peer.aliases.retain(|alias| *alias != cid);
            }
        }
        if peer.port.application_ready() {
            for _ in 0..peer.port.source_id_capacity() {
                let Some(anchor) = peer.aliases.first().copied() else {
                    break;
                };
                let Ok(cid) = peer.port.issue_alias(edge, anchor, owner.incarnation) else {
                    break;
                };
                if !routes.insert_live(cid, owner, now) {
                    edge.retire(now.into_std(), &cid.as_quiche(), owner.incarnation);
                    peer.port.close();
                    break;
                }
                // The node mapping is published before the driver seals or
                // transmits any advertisement for this alias.
                peer.aliases.push(cid);
            }
        }
        if peer.port.is_closing() {
            for cid in peer.aliases.drain(..) {
                routes.retire(cid, owner);
                edge.retire(now.into_std(), &cid.as_quiche(), owner.incarnation);
            }
        }
    }

    fn flush(port: &mut ServerAssociation, socket: &mut UdpSocket) -> io::Result<Write> {
        let (id, outcome) = match port.output() {
            Output::Ready(packet) => (
                packet.id,
                submit(socket, packet.from, packet.to, packet.payload),
            ),
            Output::Invalidated(id) => {
                port.settle_output(id, Submission::Cancelled)
                    .map_err(io::Error::other)?;
                return Ok(Write::Idle);
            }
            Output::Paced { .. } | Output::Empty => return Ok(Write::Idle),
        };
        let receipt = match &outcome {
            Ok(Write::Sent) => Submission::Submitted,
            Ok(Write::Blocked) => Submission::Blocked,
            _ => Submission::Failed,
        };
        port.settle_output(id, receipt).map_err(io::Error::other)?;
        if receipt == Submission::Failed {
            port.close();
        }
        outcome
    }
}

#[derive(PartialEq, Eq)]
enum Write {
    Idle,
    Sent,
    Blocked,
    PathMtu,
}

fn submit(
    socket: &mut UdpSocket,
    from: SocketAddr,
    to: SocketAddr,
    payload: &[u8],
) -> io::Result<Write> {
    let bound = socket.local_addr();
    if from.port() != bound.port()
        || (!bound.ip().is_unspecified() && from.ip().to_canonical() != bound.ip().to_canonical())
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "QUIC protected output source does not match the bound socket",
        ));
    }
    let report = socket.try_send_one(to, payload, Some(from.ip()), false);
    match (report.accepted, report.stop) {
        (1, _) => Ok(Write::Sent),
        (0, Some(SendStop::Blocked)) => Ok(Write::Blocked),
        (0, Some(ref stop)) if stop.is_path_mtu_error() => Ok(Write::PathMtu),
        (0, Some(SendStop::Error(error))) => Err(error),
        _ => Err(io::Error::other(
            "UDP backend did not account for QUIC protected output",
        )),
    }
}
