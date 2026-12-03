//! The shard owns stateless edge admission and the UDP descriptor. Live CIDs
//! route to an exact logical owner, not to its current executor worker.

use std::{io, net::SocketAddr, num::NonZeroU64, time::Duration};

use pulsebeam_agent_quic::{
    quiche_driver::{ServerConfig, Submission},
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
pub(crate) const MAX_CONNECTIONS: usize = 256;
pub(super) const MAX_PRE_ADMISSION: usize = 64;
const MAX_ALIASES: usize = MAX_CONNECTIONS * 8;
const REAP_BUDGET: usize = 32;
const REPLY_LIFETIME: Duration = Duration::from_secs(1);

pub(crate) type ConnectionHandle = NonZeroU64;

pub(crate) struct Ingress {
    config: ServerConfig,
    edge: ServerEdge<ConnectionHandle>,
    routes: QuicRoutes,
    shard: ShardId,
    ingress: u64,
    last_handle: u64,
    reply: Option<Reply>,
    reply_bytes: [u8; MTU],
}

pub(crate) enum Input<A> {
    Live(ConnectionHandle, Packet),
    Started(ConnectionHandle, ServerCid, Box<ServerAssociation<A>>),
}

pub(crate) struct Packet {
    route: Route,
    bytes: Box<[u8]>,
}

impl Packet {
    pub(crate) fn receive<A: Copy + Eq>(
        mut self,
        port: &mut ServerAssociation<A>,
        now: std::time::Instant,
    ) {
        port.receive(now, self.route, &mut self.bytes);
    }
}

struct Reply {
    route: Route,
    len: usize,
    expires: Instant,
}

impl Ingress {
    pub(crate) fn new(tls: &ServerTls, shard: ShardId, routes: QuicRoutes) -> io::Result<Self> {
        Ok(Self {
            config: tls.listener_config()?,
            edge: ServerEdge::new(std::time::Instant::now(), MAX_ALIASES)
                .map_err(io::Error::other)?,
            routes,
            shard,
            ingress: u64::try_from(shard.index()).map_err(io::Error::other)?,
            last_handle: 0,
            reply: None,
            reply_bytes: [0; MTU],
        })
    }

    pub(crate) fn routes(&self) -> &QuicRoutes {
        &self.routes
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        self.reply.as_ref().map(|reply| reply.expires)
    }

    pub(super) fn wants_write(&self) -> bool {
        self.reply.is_some()
    }

    pub(crate) fn receive<A: Copy + Eq>(
        &mut self,
        target: Target,
        datagram: ReceivedDatagram<'_>,
        now: Instant,
        accept: bool,
    ) -> Option<Input<A>> {
        if target.shard() != self.shard
            || self.routes.resolve(datagram.payload, now) != Some(target)
            || datagram.payload.len() > MTU
        {
            return None;
        }
        let route = Route {
            ingress: self.ingress,
            local: datagram.destination,
            peer: datagram.source,
        };
        match target {
            Target::Live { cid, owner } => {
                if self.edge.live_target(cid, self.ingress) != Some(owner.incarnation) {
                    return None;
                }
                Some(Input::Live(
                    owner.incarnation,
                    Packet {
                        route,
                        bytes: datagram.payload.into(),
                    },
                ))
            }
            Target::Placement { .. } if accept => {
                let now_std = std::time::Instant::now();
                self.edge.reap(now_std, REAP_BUDGET);
                let reply = if self.reply.is_none() {
                    &mut self.reply_bytes[..]
                } else {
                    &mut []
                };
                let mut scratch = [0; MTU];
                let packet = scratch.get_mut(..datagram.payload.len())?;
                packet.copy_from_slice(datagram.payload);
                match self.edge.decide(now_std, route, packet, reply) {
                    Decision::Reply { len } => {
                        let expires = now.checked_add(REPLY_LIFETIME)?;
                        self.reply = Some(Reply {
                            route,
                            len,
                            expires,
                        });
                        None
                    }
                    Decision::Admit(proof) => {
                        let handle = self.last_handle.checked_add(1).and_then(NonZeroU64::new)?;
                        self.last_handle = handle.get();
                        let (cid, port) = ServerAssociation::admit(
                            &mut self.edge,
                            proof,
                            handle,
                            &mut self.config,
                            now_std,
                        )
                        .ok()?;
                        if !self.routes.insert_live(cid, self.target(handle), now) {
                            self.edge.retire(now_std, &cid.as_quiche(), handle);
                            return None;
                        }
                        Some(Input::Started(handle, cid, Box::new(port)))
                    }
                    Decision::Drop | Decision::Forward(_) => None,
                }
            }
            Target::Placement { .. } => None,
        }
    }

    fn target(&self, incarnation: ConnectionHandle) -> AssociationTarget {
        AssociationTarget {
            shard: self.shard,
            incarnation,
        }
    }

    pub(crate) fn retire_alias(&mut self, handle: ConnectionHandle, cid: ServerCid) {
        self.routes.retire(cid, self.target(handle));
        self.edge
            .retire(std::time::Instant::now(), &cid.as_quiche(), handle);
    }

    pub(crate) fn maintain_cids<A: Copy + Eq>(
        &mut self,
        handle: ConnectionHandle,
        port: &mut ServerAssociation<A>,
        aliases: &mut Vec<ServerCid>,
        now: Instant,
    ) {
        while let Some(retired) = port.take_retired_source_id() {
            if let Some(cid) = ServerCid::parse(&retired) {
                self.retire_alias(handle, cid);
                aliases.retain(|alias| *alias != cid);
            }
        }
        if port.application_ready() {
            for _ in 0..port.source_id_capacity() {
                let Some(anchor) = aliases.first().copied() else {
                    break;
                };
                let Ok(cid) = port.issue_alias(&mut self.edge, anchor, handle) else {
                    break;
                };
                if !self.routes.insert_live(cid, self.target(handle), now) {
                    self.retire_alias(handle, cid);
                    port.close();
                    break;
                }
                // Publish before the engine can seal the advertisement.
                aliases.push(cid);
            }
        }
        if port.is_closing() {
            for cid in aliases.drain(..) {
                self.retire_alias(handle, cid);
            }
        }
    }

    pub(crate) fn flush_reply(&mut self, socket: &mut UdpSocket, now: Instant) -> io::Result<()> {
        if let Some(reply) = self.reply.take()
            && reply.expires > now
            && let Some(payload) = self.reply_bytes.get(..reply.len)
            && submit(socket, reply.route.local, reply.route.peer, payload)? == Write::Blocked
        {
            self.reply = Some(reply);
        }
        Ok(())
    }
}

pub(crate) fn flush<A: Copy + Eq>(
    port: &mut ServerAssociation<A>,
    socket: &mut UdpSocket,
    live: impl FnMut(A) -> bool,
) -> io::Result<Write> {
    let outcome = port.submit_output(live, |packet| {
        let outcome = submit(socket, packet.from, packet.to, packet.payload);
        let receipt = match &outcome {
            Ok(Write::Sent) => Submission::Submitted,
            Ok(Write::Blocked) => Submission::Blocked,
            _ => Submission::Failed,
        };
        (receipt, outcome)
    });
    if matches!(outcome, Some(Err(_) | Ok(Write::PathMtu))) {
        port.close();
    }
    outcome.unwrap_or(Ok(Write::Idle))
}

#[derive(PartialEq, Eq)]
pub(crate) enum Write {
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
