//! The shard owns stateless edge admission and the UDP descriptor. Live CIDs
//! route to an exact logical owner, not to its current executor worker.

use std::{io, num::NonZeroU64, time::Duration};

use pulsebeam_agent_quic::{
    quiche_driver::{Output, OutputId, ServerConfig, Submission},
    quiche_edge::{Decision, Route, ServerCid, ServerEdge},
    transport::{UDP_PAYLOAD_BYTES, server::ServerAssociation, server_tls::ServerTls},
};
use pulsebeam_runtime::{
    net::{DatagramSubmission, TxDatagram, TxPath, UdpTxSlot, UdpWindow},
    rt::Recipient,
    time::Instant,
};
use pulsebeam_udp::ReceivedDatagram;

use crate::quic_routes::{AssociationBinding, QuicRoutes, Target};

const MTU: usize = UDP_PAYLOAD_BYTES as usize;
// Each ServerEdge owns its path table; bootstrap and live recipients are checked before entry.
const PATH_DOMAIN: u64 = 0;
pub(crate) const MAX_CONNECTIONS: usize = 256;
pub(crate) const MAX_PRE_ADMISSION: usize = 64;
const MAX_ALIASES: usize = MAX_CONNECTIONS * 8;
const REAP_BUDGET: usize = 32;
const REPLY_LIFETIME: Duration = Duration::from_secs(1);

pub(crate) type ConnectionHandle = NonZeroU64;

pub(crate) struct Ingress {
    config: ServerConfig,
    edge: ServerEdge<ConnectionHandle>,
    routes: QuicRoutes,
    bootstrap: Recipient,
    last_handle: u64,
    reply: Option<Reply>,
    reply_bytes: [u8; MTU],
}

pub(crate) enum Input<A> {
    Live(ConnectionHandle, Packet),
    Started(
        ConnectionHandle,
        ServerCid,
        AssociationBinding,
        Box<ServerAssociation<A>>,
    ),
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
    pub(crate) fn new(
        tls: &ServerTls,
        bootstrap: Recipient,
        routes: QuicRoutes,
    ) -> io::Result<Self> {
        Ok(Self {
            config: tls.listener_config()?,
            edge: ServerEdge::new(std::time::Instant::now(), MAX_ALIASES)
                .map_err(io::Error::other)?,
            routes,
            bootstrap,
            last_handle: 0,
            reply: None,
            reply_bytes: [0; MTU],
        })
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        self.reply.as_ref().map(|reply| reply.expires)
    }

    pub(super) fn wants_write(&self) -> bool {
        self.reply.is_some()
    }

    pub(crate) fn receive<A: Copy + Eq>(
        &mut self,
        recipient: Recipient,
        target: Target,
        datagram: ReceivedDatagram<'_>,
        now: Instant,
        accept: bool,
    ) -> Option<Input<A>> {
        if datagram.payload.len() > MTU {
            return None;
        }
        let current = self.routes.resolve(datagram.payload, now)?;
        if current.target != target || current.port.key() != recipient {
            return None;
        }
        let route = Route {
            ingress: PATH_DOMAIN,
            local: datagram.destination,
            peer: datagram.source,
        };
        match target {
            Target::Live { cid, owner } => {
                if self.edge.live_target(cid, PATH_DOMAIN) != Some(owner.incarnation) {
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
            Target::Placement { bootstrap, .. } if accept && recipient == self.bootstrap => {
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
                        let Some(binding) = AssociationBinding::new(handle, bootstrap) else {
                            self.edge.retire(now_std, &cid.as_quiche(), handle);
                            return None;
                        };
                        Some(Input::Started(handle, cid, binding, Box::new(port)))
                    }
                    Decision::Drop | Decision::Forward(_) => None,
                }
            }
            Target::Placement { .. } => None,
        }
    }

    pub(crate) fn publish(
        &self,
        cid: ServerCid,
        binding: &AssociationBinding,
        now: Instant,
    ) -> bool {
        self.routes.insert_live(cid, binding, now)
    }

    pub(crate) fn retire_alias(&mut self, binding: &AssociationBinding, cid: ServerCid) {
        let target = binding.target();
        self.routes.retire(cid, target, Instant::now());
        self.edge.retire(
            std::time::Instant::now(),
            &cid.as_quiche(),
            target.incarnation,
        );
    }

    pub(crate) fn maintain_cids<A: Copy + Eq>(
        &mut self,
        binding: &AssociationBinding,
        port: &mut ServerAssociation<A>,
        aliases: &mut Vec<ServerCid>,
        now: Instant,
    ) {
        let handle = binding.target().incarnation;
        while let Some(retired) = port.take_retired_source_id() {
            if let Some(cid) = ServerCid::parse(&retired) {
                self.retire_alias(binding, cid);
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
                if !self.routes.insert_live(cid, binding, now) {
                    self.retire_alias(binding, cid);
                    port.close();
                    break;
                }
                // Publish before the engine can seal the advertisement.
                aliases.push(cid);
            }
        }
        if port.is_closing() {
            binding.withdraw();
            for cid in aliases.drain(..) {
                self.retire_alias(binding, cid);
            }
        }
    }

    pub(crate) fn flush_reply(
        &mut self,
        now: Instant,
        send: impl FnOnce(
            std::net::SocketAddr,
            std::net::SocketAddr,
            &[u8],
        ) -> io::Result<DatagramSubmission>,
    ) -> io::Result<()> {
        if let Some(reply) = self.reply.take()
            && reply.expires > now
            && let Some(payload) = self.reply_bytes.get(..reply.len)
            && send(reply.route.local, reply.route.peer, payload)? == DatagramSubmission::Blocked
        {
            self.reply = Some(reply);
        }
        Ok(())
    }
}

pub(crate) fn reconcile_output<A: Copy + Eq>(
    port: &ServerAssociation<A>,
    tx: &mut UdpTxSlot<OutputId>,
) {
    tx.retain_output(match port.output() {
        Output::Ready(packet) => Some(packet.id),
        Output::Paced { id, .. } => Some(id),
        Output::Empty | Output::Invalidated(_) => None,
    });
}

pub(crate) fn flush<A: Copy + Eq>(
    port: &mut ServerAssociation<A>,
    tx: &mut UdpTxSlot<OutputId>,
    live: impl FnMut(A) -> bool,
    send: impl FnOnce(
        &mut UdpTxSlot<OutputId>,
        TxDatagram<'_, OutputId>,
    ) -> io::Result<DatagramSubmission>,
) -> io::Result<Option<DatagramSubmission>> {
    let outcome = port.submit_output(live, |packet| {
        tx.retain_output(Some(packet.id));
        let outcome = send(
            tx,
            TxDatagram {
                output: packet.id,
                path: TxPath::from_tuple(packet.from, packet.to),
                window: UdpWindow {
                    send_at: Some(Instant::from_std(packet.at)),
                    deadline: None,
                },
                payload: packet.payload,
            },
        );
        let receipt = match &outcome {
            Ok(DatagramSubmission::Submitted) => Submission::Submitted,
            Ok(DatagramSubmission::Blocked) => Submission::Blocked,
            _ => Submission::Failed,
        };
        (receipt, outcome)
    });
    if matches!(outcome, Some(Err(_) | Ok(DatagramSubmission::PathMtu))) {
        port.close();
    }
    reconcile_output(port, tx);
    outcome.transpose()
}
