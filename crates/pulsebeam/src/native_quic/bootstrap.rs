//! Stateless QUIC admission and exact connection ID publication.

use std::{io, num::NonZeroU64, time::Duration};

use parking_lot::Mutex;

use pulsebeam_agent_quic::{
    quiche_driver::ServerConfig,
    quiche_edge::{Decision, Route, ServerCid, ServerEdge},
    transport::{UDP_PAYLOAD_BYTES, server::ServerAssociation, server_tls::ServerTls},
};
use pulsebeam_runtime::{
    net::{DatagramSubmission, OwnedUdpDatagram},
    rt::Recipient,
    time::Instant,
};
use pulsebeam_udp::ReceivedDatagram;

use crate::quic_routes::{AssociationBinding, QuicRoutes, Target};

pub(crate) mod lifetimes;
mod service;
pub(crate) use service::{Admission, NativeLifecycle, NativeStart, Residents, SocketService};

const MTU: usize = UDP_PAYLOAD_BYTES as usize;
// Each ServerEdge owns its path table; bootstrap and live recipients are checked before entry.
const PATH_DOMAIN: u64 = 0;
pub(crate) const MAX_CONNECTIONS: usize = 256;
pub(crate) const MAX_PRE_ADMISSION: usize = 64;
const MAX_ALIASES: usize = MAX_CONNECTIONS * 8;
const REAP_BUDGET: usize = 32;
const REPLY_LIFETIME: Duration = Duration::from_secs(1);

pub(crate) type ConnectionHandle = NonZeroU64;

#[expect(
    clippy::disallowed_types,
    reason = "bootstrap and residents share CID lifecycle authority; exact live packet lookup does not touch the directory lock"
)]
type SharedAliases = std::sync::Arc<AliasDirectory>;

pub(crate) struct Bootstrap {
    config: ServerConfig,
    directory: SharedAliases,
    bootstrap: Recipient,
    last_handle: u64,
    reply: Option<Reply>,
    reply_bytes: [u8; MTU],
}

pub(crate) struct Started<A>(
    pub ConnectionHandle,
    pub Aliases,
    pub Box<ServerAssociation<A>>,
);

struct Reply {
    route: Route,
    len: usize,
    expires: Instant,
}

struct AliasDirectory {
    edge: Mutex<ServerEdge<ConnectionHandle>>,
    routes: QuicRoutes,
}

pub(crate) struct Aliases {
    binding: AssociationBinding,
    directory: SharedAliases,
    aliases: Vec<ServerCid>,
}

impl Bootstrap {
    pub(crate) fn new(
        tls: &ServerTls,
        bootstrap: Recipient,
        routes: QuicRoutes,
    ) -> io::Result<Self> {
        Ok(Self {
            config: tls.listener_config()?,
            directory: SharedAliases::new(AliasDirectory {
                edge: Mutex::new(
                    ServerEdge::new(std::time::Instant::now(), MAX_ALIASES)
                        .map_err(io::Error::other)?,
                ),
                routes,
            }),
            bootstrap,
            last_handle: 0,
            reply: None,
            reply_bytes: [0; MTU],
        })
    }

    pub(crate) fn deadline(&self) -> Option<Instant> {
        self.reply.as_ref().map(|reply| reply.expires)
    }

    pub(crate) fn wants_write(&self) -> bool {
        self.reply.is_some()
    }

    pub(crate) fn receive<A: Copy + Eq>(
        &mut self,
        recipient: Recipient,
        target: Target,
        datagram: ReceivedDatagram<'_>,
        now: Instant,
        accept: bool,
    ) -> Option<Started<A>> {
        if !matches!(target, Target::Placement { .. }) || datagram.payload.len() > MTU {
            return None;
        }
        let current = self.directory.routes.resolve(datagram.payload, now)?;
        if current.target != target || current.port.key() != recipient {
            return None;
        }
        let route = Route {
            ingress: PATH_DOMAIN,
            local: datagram.destination,
            peer: datagram.source,
        };
        match target {
            Target::Placement { bootstrap, .. } if accept && recipient == self.bootstrap => {
                let now_std = std::time::Instant::now();
                let mut edge = self.directory.edge.lock();
                edge.reap(now_std, REAP_BUDGET);
                let reply = if self.reply.is_none() {
                    &mut self.reply_bytes[..]
                } else {
                    &mut []
                };
                let mut scratch = [0; MTU];
                let packet = scratch.get_mut(..datagram.payload.len())?;
                packet.copy_from_slice(datagram.payload);
                match edge.decide(now_std, route, packet, reply) {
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
                            &mut edge,
                            proof,
                            handle,
                            &mut self.config,
                            now_std,
                        )
                        .ok()?;
                        let Some(binding) = AssociationBinding::new(handle, bootstrap) else {
                            edge.retire(now_std, &cid.as_quiche(), handle);
                            return None;
                        };
                        Some(Started(
                            handle,
                            Aliases {
                                binding,
                                directory: self.directory.clone(),
                                aliases: vec![cid],
                            },
                            Box::new(port),
                        ))
                    }
                    Decision::Drop | Decision::Forward(_) => None,
                }
            }
            _ => None,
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

impl Aliases {
    pub(crate) fn binding(&self) -> &AssociationBinding {
        &self.binding
    }

    pub(crate) fn publish_initial(&self, now: Instant) -> bool {
        self.binding.ingress().is_installed()
            && self
                .aliases
                .first()
                .is_some_and(|&cid| self.directory.routes.insert_live(cid, &self.binding, now))
    }

    pub(crate) fn receive<A: Copy + Eq>(
        &self,
        port: &mut ServerAssociation<A>,
        target: Target,
        mut datagram: OwnedUdpDatagram,
        now: Instant,
    ) -> bool {
        let Target::Live { owner, .. } = target else {
            return false;
        };
        let received = datagram.as_received();
        if owner != self.binding.target() || received.payload.len() > MTU {
            return false;
        }
        let Some(current) = self.directory.routes.resolve(received.payload, now) else {
            return false;
        };
        if current.target != target || current.port.key() != owner.key {
            return false;
        }
        let route = Route {
            ingress: PATH_DOMAIN,
            local: received.destination,
            peer: received.source,
        };
        port.receive(std::time::Instant::now(), route, datagram.payload_mut());
        true
    }

    fn retire(&self, cid: ServerCid) {
        let target = self.binding.target();
        self.directory.routes.retire(cid, target, Instant::now());
        self.directory.edge.lock().retire(
            std::time::Instant::now(),
            &cid.as_quiche(),
            target.incarnation,
        );
    }

    pub(crate) fn maintain<A: Copy + Eq>(&mut self, port: &mut ServerAssociation<A>, now: Instant) {
        if port.is_closing() {
            // Keep the route for QUIC's terminal exchange. Lifecycle retirement
            // still revokes the binding immediately, independently of QUIC.
            return;
        }
        while let Some(retired) = port.take_retired_source_id() {
            if let Some(cid) = ServerCid::parse(&retired) {
                self.retire(cid);
                self.aliases.retain(|alias| *alias != cid);
            }
        }
        if !port.application_ready() {
            return;
        }
        for _ in 0..port.source_id_capacity() {
            let Some(anchor) = self.aliases.first().copied() else {
                break;
            };
            let handle = self.binding.target().incarnation;
            let cid = port.issue_alias(&mut self.directory.edge.lock(), anchor, handle);
            let Ok(cid) = cid else {
                break;
            };
            if !self.directory.routes.insert_live(cid, &self.binding, now) {
                self.retire(cid);
                port.close();
                self.withdraw();
                break;
            }
            // Publish before the engine can seal the advertisement.
            self.aliases.push(cid);
        }
    }

    pub(crate) fn withdraw(&mut self) {
        self.binding.withdraw();
        while let Some(cid) = self.aliases.pop() {
            self.retire(cid);
        }
    }
}

impl Drop for Aliases {
    fn drop(&mut self) {
        self.withdraw();
    }
}
