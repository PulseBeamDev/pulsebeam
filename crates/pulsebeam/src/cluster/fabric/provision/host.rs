//! One service owns every logical router of a member. Local crossings use the
//! receiving half's activation and never pass through a network session.
use super::{Adjacency, Credentials, Id, NodeId, Plan, Routing};
use crate::cluster::MemberBoot;
use crate::cluster::fabric::{
    PublicationId,
    declaration::{PublisherCutoff, Source},
    demand::Admission,
    edge::{Change, Delivery},
    routing::{Error, Handoff, Input, Output, Recipient, Updates},
};
use anyhow::{Context, ensure};
use pulsebeam_core::fabric::OwnedPacket;
use pulsebeam_runtime::sync::{CancellationToken, FuturesUnordered, watch};
use std::{
    cell::{Cell, Ref, RefCell},
    collections::{BTreeMap, VecDeque},
    num::{NonZeroU16, NonZeroU64},
};
use tokio_stream::StreamExt;

mod ingress;
pub use ingress::{
    Endpoint, Ingress, InterestLease, LocalSubscription, MAX_AGE, OriginAuthority,
    PreparedInterest, Refusal, Registrar, Registration, Worker,
};
mod operator;
pub use operator::{Operator, PathStatus};
mod rotation;

#[derive(Debug)]
pub enum Event<'a> {
    Control(Output),
    Delivery(Delivery, &'a OwnedPacket),
    Failure(Error),
    InterestRefused {
        handle: NonZeroU64,
        error: Error,
    },
    Stopped {
        remote: u64,
        ticket: Withdrawal,
        error: anyhow::Error,
    },
}

/// An operator verification for an earlier outage cannot clear a later one.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct Withdrawal {
    local: u64,
    remote: u64,
    incarnation: u64,
    serial: u64,
}

struct State {
    authorized: Option<std::rc::Rc<Adjacency>>,
    withdrawal: Option<Withdrawal>,
}

struct Link {
    local: std::net::SocketAddr,
    policy: super::Policy,
    limits: super::SessionLimits,
    egress: NonZeroU64,
    state: watch::Sender<State>,
}
pub struct Host {
    ordered_limit: NonZeroU16,
    ingress: ingress::Queue,
    operations: operator::Queue,
    started: Cell<bool>,
    withdrawal_serial: Cell<u64>,
    authority: RefCell<rotation::Authority>,
    routers: BTreeMap<u64, RefCell<Routing>>,
    links: BTreeMap<(u64, u64), Link>,
    boot: MemberBoot,
}

/// A controller can outlive cancellation of the member driver.
struct EndpointGuard<'a>(&'a Host);
impl Drop for EndpointGuard<'_> {
    fn drop(&mut self) {
        for router in self.0.routers.values() {
            let publishers = router.borrow_mut().retire();
            for edge in publishers.into_iter().filter_map(|weak| weak.upgrade()) {
                edge.publisher_activity(false);
            }
        }
    }
}

#[derive(Default)]
struct Pending {
    handoffs: VecDeque<(u64, u64, Handoff)>,
    events: VecDeque<(u64, Event<'static>)>,
}

fn enqueue(queue: &mut Pending, owner: u64, updates: Updates) {
    for output in updates.0 {
        match output {
            Output::Handoff(remote, record) => queue.handoffs.push_back((owner, remote, record)),
            Output::Refused(handle) => queue.events.push_back((
                owner,
                Event::InterestRefused {
                    handle,
                    error: Error::Interest(crate::cluster::fabric::interest::Error::OutputRefused),
                },
            )),
            other => queue.events.push_back((owner, Event::Control(other))),
        }
    }
}

#[derive(Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemberConfig {
    pub roster: super::Manifest,
    pub credentials: Vec<Credentials>,
}

/// Validated TLS inputs, without an incarnation, sockets or routing authority.
pub struct PreparedMember {
    plan: Plan,
    links: super::credentials::Prepared,
}

impl MemberConfig {
    /// Validate before allocating a fixed generation. A bad key must not
    /// consume the only generation that the other endpoint accepts.
    pub async fn prepare(self, member: NodeId) -> anyhow::Result<PreparedMember> {
        pulsebeam_runtime::task::spawn_blocking(move || self.preflight(member))
            .await
            .context("Fabric provisioning worker failed")?
    }

    pub(crate) fn preflight(self, member: NodeId) -> anyhow::Result<PreparedMember> {
        let plan = self.roster.validate()?;
        let links = plan.prepare(member, &self.credentials)?;
        Ok(PreparedMember { plan, links })
    }

    pub async fn start(self, boot: MemberBoot) -> anyhow::Result<Host> {
        self.prepare(boot.node_id()).await?.activate(boot)
    }
}

impl PreparedMember {
    pub(in crate::cluster) fn check_gossip(
        &self,
        listen: std::net::SocketAddr,
    ) -> anyhow::Result<()> {
        for prepared in self.links.values().flat_map(|neighbors| neighbors.values()) {
            let end = prepared.link.ends[0];
            let udp = std::net::SocketAddr::new(end.tcp.ip(), end.udp_port.get());
            ensure!(
                !crate::cluster::config::listeners_overlap(listen, udp),
                "membership and Fabric UDP listeners overlap"
            );
        }
        Ok(())
    }

    pub fn activate(self, boot: MemberBoot) -> anyhow::Result<Host> {
        let member = boot.node_id();
        let incarnation =
            NonZeroU64::new(boot.generation()).context("empty committed Fabric incarnation")?;
        let ingress = ingress::Queue::new(&self.plan, member, incarnation);
        let mut routers = BTreeMap::new();
        let mut links = BTreeMap::new();
        let mut paths = BTreeMap::<NonZeroU64, Admission>::new();
        let mut pacers = BTreeMap::new();
        for (local, neighbors) in self.links {
            let owner = local.0.get();
            let mut router = self.plan.start(local, member, incarnation)?;
            router.share_installations(ingress.installations.clone());
            for (remote, prepared) in neighbors {
                let egress = prepared.link.ends[0].egress;
                let adjacency = prepared.activate(&mut pacers)?;
                router.share_path(remote.0.get(), paths.entry(egress).or_default().clone());
                links.insert(
                    (owner, remote.0.get()),
                    Link {
                        local: adjacency.local,
                        policy: adjacency.neighbor.policy(),
                        limits: adjacency.limits.clone(),
                        egress,
                        state: watch::channel(State {
                            authorized: Some(std::rc::Rc::new(adjacency)),
                            withdrawal: None,
                        })
                        .0,
                    },
                );
            }
            routers.insert(owner, RefCell::new(router));
        }
        // No local registrations or network sessions exist during activation.
        for router in routers.values_mut() {
            let peers = router.get_mut().region().provisioned_attachments();
            let updates = router
                .get_mut()
                .submit(Input::Attachments(peers))
                .map_err(|e| anyhow::anyhow!("Fabric startup: {e:?}"))?;
            ensure!(updates.0.is_empty(), "unexpected Fabric startup output");
        }
        Ok(Host {
            ordered_limit: self.plan.ordered_limit,
            ingress,
            operations: operator::Queue::new(links.len()),
            routers,
            links,
            started: Cell::new(false),
            withdrawal_serial: Cell::new(0),
            authority: RefCell::new(rotation::Authority::new(&self.plan)),
            boot,
        })
    }
}

impl Host {
    fn owner(&self, id: u64) -> Result<&RefCell<Routing>, Error> {
        self.routers.get(&id).ok_or(Error::UnexpectedRecord)
    }
    pub fn boot(&self) -> &MemberBoot {
        &self.boot
    }

    pub fn router(&self, id: Id) -> Option<Ref<'_, Routing>> {
        self.routers.get(&id.0.get()).map(RefCell::borrow)
    }
    pub fn neighbors(&self) -> impl Iterator<Item = (u64, u64)> + '_ {
        self.links.keys().copied()
    }

    /// Fence delivery synchronously. The supervisor also cancels a provisional
    /// handshake, blocked TLS write, listener or retry sleep on its next poll.
    pub fn disable(
        &self,
        local: u64,
        remote: u64,
        mut emit: impl FnMut(u64, Event<'_>),
    ) -> anyhow::Result<Withdrawal> {
        let link = self
            .links
            .get(&(local, remote))
            .context("unknown Fabric neighbor")?;
        let router = self.routers.get(&local).context("unknown local router")?;
        let serial = self
            .withdrawal_serial
            .get()
            .checked_add(1)
            .context("Fabric withdrawal serial exhausted")?;
        self.withdrawal_serial.set(serial);
        let ticket = Withdrawal {
            local,
            remote,
            incarnation: router.borrow().region().local().incarnation,
            serial,
        };
        link.state.send_modify(|s| s.withdrawal = Some(ticket));
        let mut queue = Pending::default();
        self.disconnect(local, remote, &mut queue)?;
        self.flush(queue, &mut emit)
            .map_err(|e| anyhow::anyhow!("Fabric withdrawal: {e:?}"))?;
        Ok(ticket)
    }

    fn disconnect(&self, local: u64, remote: u64, queue: &mut Pending) -> anyhow::Result<()> {
        let router = self.routers.get(&local).context("unknown local router")?;
        let session = router.borrow().region().session(remote);
        if let Some(key) = session {
            let changes = router.borrow_mut().submit(Input::Disconnected(key));
            enqueue(
                queue,
                local,
                changes.map_err(|e| anyhow::anyhow!("Fabric withdrawal: {e:?}"))?,
            );
        }
        Ok(())
    }

    /// Called by operator authority with verified UDP payload ceilings,
    /// not by control liveness or receipt of an unsolicited datagram.
    pub fn restore(
        &self,
        ticket: Withdrawal,
        outbound: u16,
        inbound: u16,
        mut emit: impl FnMut(u64, Event<'_>),
    ) -> anyhow::Result<()> {
        let link = self
            .links
            .get(&(ticket.local, ticket.remote))
            .context("unknown Fabric neighbor")?;
        ensure!(
            link.state.borrow().withdrawal == Some(ticket),
            "obsolete Fabric withdrawal"
        );
        let ceiling = link.policy.ceiling.bytes();
        ensure!(
            usize::from(outbound.min(inbound)) >= ceiling,
            "both Fabric directions must support the protected ceiling"
        );
        ensure!(
            self.routers
                .get(&ticket.local)
                .context("unknown local router")?
                .borrow_mut()
                .requalify(ticket.remote),
            "Fabric circuit breaker hold interval has not elapsed"
        );
        link.state.send_modify(|s| s.withdrawal = None);
        // A live sibling can already have a pending Demand. It will not
        // send another copy merely because this path recovered.
        let mut previous = None;
        for (&(local, _), other) in &self.links {
            if other.egress == link.egress && previous != Some(local) {
                previous = Some(local);
                let updates = self
                    .owner(local)
                    .and_then(|router| router.borrow_mut().resume_admissions());
                if let Err(error) =
                    updates.and_then(|updates| self.drain(local, updates, &mut emit))
                {
                    emit(local, Event::Failure(error));
                }
            }
        }
        Ok(())
    }

    /// One pinned driver per committed member. Dropping it drops every TLS
    /// and UDP driver and its routing lease before the boot can be released.
    pub async fn run(
        &self,
        shutdown: CancellationToken,
        emit: impl FnMut(u64, Event<'_>),
    ) -> anyhow::Result<()> {
        ensure!(!self.started.replace(true), "Fabric member already started");
        let _endpoints = EndpointGuard(self);
        let sink = RefCell::new(emit);
        let ingress = self.drive_ingress(|owner, event| (sink.borrow_mut())(owner, event))?;
        let operations = self.drive_operator(|owner, event| (sink.borrow_mut())(owner, event))?;
        let mut feedback = FuturesUnordered::new();
        for (&local, router) in &self.routers {
            let mut requests = router
                .borrow_mut()
                .take_picture_requests()
                .context("picture driver already started")?;
            let projections = router.borrow().edge().projection_changes();
            let sink = &sink;
            feedback.push(async move {
                loop {
                    let picture = pulsebeam_runtime::select! {
                        () = projections.notified() => None,
                        request = requests.recv() => {
                            let Some(current) = request.context("Fabric picture driver stopped")?.current() else {
                                continue;
                            };
                            Some(current)
                        }
                    };
                    let input = match &picture {
                        Some((cutoff, need)) => Input::Picture(cutoff, *need),
                        None => Input::Reauthorize,
                    };
                    if let Err(error) = self.submit(local, input, |owner, event| {
                        (sink.borrow_mut())(owner, event);
                    }) {
                        (sink.borrow_mut())(local, Event::Failure(error));
                    }
                }
            });
        }
        let mut sessions = FuturesUnordered::new();
        for (local, remote) in self.neighbors() {
            sessions.push(self.maintain(local, remote, |owner, event| {
                (sink.borrow_mut())(owner, event);
            }));
        }
        pulsebeam_runtime::select! {
            biased;
            ()=shutdown.cancelled()=>Ok(()),
            Some(result)=sessions.next(),if !sessions.is_empty()=>result,
            Some(result)=feedback.next(),if !feedback.is_empty()=>result,
            result=operations=>result,
            result=ingress=>result,
        }
    }

    async fn maintain(
        &self,
        local: u64,
        remote: u64,
        mut emit: impl FnMut(u64, Event<'_>),
    ) -> anyhow::Result<()> {
        let router = self.routers.get(&local).context("unknown local router")?;
        let link = self
            .links
            .get(&(local, remote))
            .context("unknown Fabric neighbor")?;
        let mut state = link.state.subscribe();
        loop {
            let current = {
                let snapshot = state.borrow_and_update();
                snapshot
                    .authorized
                    .clone()
                    .filter(|_| snapshot.withdrawal.is_none())
            };
            let Some(adjacency) = current else {
                state.changed().await?;
                continue;
            };
            let run = Routing::maintain(router, &adjacency, self.ordered_limit, |result| {
                if let Err(error) = result.and_then(|updates| self.drain(local, updates, &mut emit))
                {
                    emit(local, Event::Failure(error));
                }
            });
            // Even a disable/restore between two polls must replace the old
            // generation before the control or UDP driver can run again.
            pulsebeam_runtime::select! {
                biased;
                changed=state.changed()=>changed?,
                result=run=>{
                    // Transport retries are owned by Neighbor. A terminal failure
                    // stays isolated until an operator changes this link's state.
                    let error=result.err().unwrap_or_else(||anyhow::anyhow!("Fabric session driver stopped"));
                    // Credential rotation alone cannot clear a terminal path failure.
                    let ticket = self.disable(local, remote, &mut emit)?;
                    emit(local,Event::Stopped{remote,ticket,error});
                },
            }
        }
    }

    pub fn submit(
        &self,
        local: u64,
        input: Input<'_>,
        mut emit: impl FnMut(u64, Event<'_>),
    ) -> Result<(), Error> {
        if self.ingress.closed()
            || matches!(
                input,
                Input::Publish { .. }
                    | Input::Handoff(..)
                    | Input::Attachments(_)
                    | Input::Record(..)
                    | Input::Disconnected(_)
            )
        {
            return Err(Error::UnexpectedRecord);
        }
        let owner = self.owner(local)?;
        let retiring = if let Input::Unpublish(publisher) = &input {
            let router = owner.borrow();
            let declarations = router.declarations();
            if declarations.owns(publisher) {
                declarations.feedback(publisher.publication())
            } else {
                None
            }
        } else {
            None
        };
        let updates = owner.borrow_mut().submit(input)?;
        if let Some(edge) = retiring.and_then(|weak| weak.upgrade()) {
            edge.publisher_activity(false);
        }
        self.drain(local, updates, &mut emit)
    }

    pub fn attachment(
        &self,
        a: u64,
        b: u64,
        enabled: bool,
        mut emit: impl FnMut(u64, Event<'_>),
    ) -> Result<(), Error> {
        let mut queue = Pending::default();
        self.set_pair(a, b, enabled, &mut queue)?;
        self.flush(queue, &mut emit)
    }

    fn set_pair(&self, a: u64, b: u64, enabled: bool, queue: &mut Pending) -> Result<(), Error> {
        for (local, remote) in [(a, b), (b, a)] {
            let router = self.owner(local)?.borrow();
            if !router
                .region()
                .roster()
                .attachment(remote)
                .is_some_and(|p| p.local == local)
            {
                return Err(Error::UnexpectedRecord);
            }
        }
        for (local, remote) in [(a, b), (b, a)] {
            let mut router = self.owner(local)?.borrow_mut();
            let mut next = router.region().local().attachment.clone();
            match (next.binary_search(&remote), enabled) {
                (Err(index), true) => next.insert(index, remote),
                (Ok(index), false) => {
                    next.remove(index);
                }
                _ => continue,
            }
            enqueue(queue, local, router.submit(Input::Attachments(next))?);
        }
        Ok(())
    }

    fn drain(
        &self,
        local: u64,
        updates: Updates,
        emit: &mut impl FnMut(u64, Event<'_>),
    ) -> Result<(), Error> {
        let mut queue = Pending::default();
        enqueue(&mut queue, local, updates);
        self.flush(queue, emit)
    }
    fn flush(
        &self,
        mut queue: Pending,
        emit: &mut impl FnMut(u64, Event<'_>),
    ) -> Result<(), Error> {
        // A callback can synchronously submit another transition. Settle the
        // ordered gateway records first so a nested withdrawal cannot overtake
        // the declaration or Demand that caused the callback.
        loop {
            while let Some((local, remote, record)) = queue.handoffs.pop_front() {
                let target = self.owner(remote)?;
                let Some(key) = target.borrow().handoff(local) else {
                    continue;
                };
                let result = target.borrow_mut().submit(Input::Handoff(key, record));
                match result {
                    Ok(updates) => enqueue(&mut queue, remote, updates),
                    Err(error) => {
                        self.set_pair(local, remote, false, &mut queue)?;
                        queue.events.push_back((remote, Event::Failure(error)));
                    }
                }
            }
            let Some((local, event)) = queue.events.pop_front() else {
                return Ok(());
            };
            match event {
                Event::Control(Output::Media(media)) => {
                    let id = media.publication();
                    let current = media.into_current(&self.owner(local)?.borrow());
                    if let Some((image, recipients)) = current {
                        self.forward(
                            (u64::MAX, pulsebeam_runtime::time::Instant::now()),
                            (local, id),
                            &image,
                            recipients,
                            &mut queue,
                            emit,
                        )?;
                    }
                }
                Event::Control(Output::Picture(command)) => {
                    command.dispatch();
                }
                Event::Control(Output::Publisher(id, selection)) => {
                    let current = self
                        .owner(local)?
                        .borrow()
                        .demands()
                        .upstream(id)
                        .filter(|(source, _)| *source == Source::Registration)
                        .map_or(0, |(_, request)| request.selection);
                    if selection == current {
                        let edge = self.owner(local)?.borrow().declarations().feedback(id);
                        if let Some(edge) = edge.and_then(|weak| weak.upgrade()) {
                            edge.publisher_activity(selection != 0 && !self.ingress.closed());
                        }
                        emit(local, event);
                    }
                }
                Event::Control(Output::Local(Change::Install(delivery)))
                    if !self.owner(local)?.borrow().edge().current(delivery) => {}
                Event::Control(Output::Local(Change::Available(ticket)))
                    if self.owner(local)?.borrow().edge().resolve(ticket).is_none() => {}
                other => emit(local, other),
            }
        }
    }

    pub(super) fn originate_at(
        &self,
        frontier: u64,
        local: u64,
        publisher: &PublisherCutoff,
        image: &OwnedPacket,
        endpoint: Option<(
            &dyn Endpoint,
            pulsebeam_runtime::time::Instant,
            Option<ingress::Completion>,
        )>,
        mut emit: impl FnMut(u64, Event<'_>),
    ) -> Result<(), Error> {
        let mut packet = image.original().map_err(Error::InvalidPacket)?;
        let mut recipients = Vec::new();
        let updates = self.owner(local)?.borrow_mut().originate_at(
            frontier,
            publisher,
            packet,
            |recipient, admitted| {
                packet.timestamp = admitted.timestamp;
                recipients.push(recipient);
            },
        )?;
        let mut queue = Pending::default();
        enqueue(&mut queue, local, updates);
        if !recipients.is_empty() {
            let image = image
                .canonical_image(packet.timestamp)
                .map_err(Error::InvalidPacket)?;
            let arrival = endpoint
                .as_ref()
                .map_or_else(pulsebeam_runtime::time::Instant::now, |(_, arrival, _)| {
                    *arrival
                });
            if let Some((endpoint, _, complete)) = endpoint {
                let audience = crate::cluster::fabric::edge::Audience::capture(
                    self.owner(local)?.borrow().edge(),
                    recipients.iter().filter_map(|recipient| match recipient {
                        Recipient::Local(delivery) => Some(*delivery),
                        Recipient::Handoff { .. } => None,
                    }),
                );
                recipients.retain(|r| !matches!(r, Recipient::Local(_)));
                if let Some(audience) = audience {
                    if let Some(complete) = complete {
                        complete(image.clone(), audience);
                    } else {
                        endpoint.deliver(image.clone(), arrival, audience);
                    }
                }
            }
            if !recipients.is_empty() {
                self.forward(
                    (frontier, arrival),
                    (local, publisher.publication()),
                    &image,
                    recipients,
                    &mut queue,
                    &mut emit,
                )?;
            }
        }
        self.flush(queue, &mut emit)
    }

    // Each handoff advances along the provisioned region tree. Walk it
    // iteratively so the number of boundaries does not set the stack depth.
    fn forward(
        &self,
        (frontier, arrival): (u64, pulsebeam_runtime::time::Instant),
        (local, id): (u64, PublicationId),
        image: &OwnedPacket,
        recipients: Vec<Recipient>,
        queue: &mut Pending,
        emit: &mut impl FnMut(u64, Event<'_>),
    ) -> Result<(), Error> {
        let packet = image.original().map_err(Error::InvalidPacket)?;
        // Finish admission across gateways before any callback can add
        // recipients. A callback can still revoke a later delivery.
        let mut pending: Vec<_> = recipients.into_iter().map(|r| (local, r)).collect();
        let mut next = 0;
        while let Some(&(from, recipient)) = pending.get(next) {
            next = next.strict_add(1);
            let Recipient::Handoff {
                key,
                declaration_id,
            } = recipient
            else {
                continue;
            };
            if !recipient.current(&self.owner(from)?.borrow(), id, packet.dd) {
                continue;
            }
            let to = key.remote;
            let mut target = self.owner(to)?.borrow_mut();
            let Some(incoming) = target.handoff(from) else {
                continue;
            };
            let updates =
                target.import_at(frontier, id, incoming, declaration_id, packet, |r, _| {
                    pending.push((to, r));
                })?;
            enqueue(queue, to, updates);
        }
        // A region tree visits each router once. Its recipients are contiguous
        // even when more gateway work was appended during the walk.
        for group in pending.chunk_by(|a, b| a.0 == b.0) {
            let Some(&(from, _)) = group.first() else {
                continue;
            };
            let owner = self.owner(from)?;
            let router = owner.borrow();
            if let Some(endpoint) = router.edge().imported_endpoint(id) {
                let deliveries = group.iter().filter_map(|(_, recipient)| match recipient {
                    Recipient::Local(d) => Some(*d),
                    Recipient::Handoff { .. } => None,
                });
                if let Some(audience) =
                    crate::cluster::fabric::edge::Audience::capture(router.edge(), deliveries)
                {
                    endpoint.deliver(image.clone(), arrival, audience);
                }
                continue;
            }
            drop(router);
            for &(_, recipient) in group {
                if let Recipient::Local(delivery) = recipient
                    && recipient.current(&owner.borrow(), id, packet.dd)
                {
                    emit(from, Event::Delivery(delivery, image));
                }
            }
        }
        Ok(())
    }
}
