//! One service owns every logical router of a member. Local crossings use the
//! receiving half's activation and never pass through a network session.
use super::{Adjacency, Credentials, Id, NodeId, Plan, Routing};
use crate::cluster::fabric::{
    PublicationId,
    edge::Delivery,
    routing::{Error, Input, Output, Recipient, Updates},
};
use anyhow::{Context, ensure};
use pulsebeam_core::fabric::canonical::Original;
use std::{
    cell::{Ref, RefCell},
    collections::{BTreeMap, VecDeque},
    num::{NonZeroU16, NonZeroU64},
};

#[derive(Debug)]
pub enum Event<'a> {
    Control(Output),
    Delivery(Delivery, Original<'a>),
    Failure(Error),
}

pub struct Host {
    routers: BTreeMap<u64, RefCell<Routing>>,
    links: BTreeMap<(u64, u64), Adjacency>,
}

type Pending = VecDeque<(u64, Output)>;
fn enqueue(queue: &mut Pending, owner: u64, updates: Updates) {
    queue.extend(updates.0.into_iter().map(|output| (owner, output)));
}

impl Plan {
    pub fn start_member(
        &self,
        member: NodeId,
        incarnation: NonZeroU64,
        credentials: &[Credentials],
    ) -> anyhow::Result<Host> {
        let mut routers = BTreeMap::new();
        let mut links = BTreeMap::new();
        for (local, neighbors) in self.prepare(member, credentials)? {
            let owner = local.0.get();
            let router = self.start(local, member, incarnation)?;
            routers.insert(owner, RefCell::new(router));
            for (remote, adjacency) in neighbors {
                links.insert((owner, remote.0.get()), adjacency);
            }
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
        Ok(Host { routers, links })
    }
}

impl Host {
    fn owner(&self, id: u64) -> Result<&RefCell<Routing>, Error> {
        self.routers.get(&id).ok_or(Error::UnexpectedRecord)
    }
    pub fn router(&self, id: Id) -> Option<Ref<'_, Routing>> {
        self.routers.get(&id.0.get()).map(RefCell::borrow)
    }
    pub fn neighbors(&self) -> impl Iterator<Item = (u64, u64)> + '_ {
        self.links.keys().copied()
    }

    pub async fn maintain(
        &self,
        local: u64,
        remote: u64,
        limit: NonZeroU16,
        mut emit: impl FnMut(u64, Event<'_>),
    ) -> anyhow::Result<()> {
        let router = self.routers.get(&local).context("unknown local router")?;
        let adjacency = self
            .links
            .get(&(local, remote))
            .context("unknown Fabric neighbor")?;
        Routing::maintain(router, adjacency, limit, |result| {
            if let Err(error) = result.and_then(|updates| self.drain(local, updates, &mut emit)) {
                emit(local, Event::Failure(error));
            }
        })
        .await
    }

    pub fn submit(
        &self,
        local: u64,
        input: Input<'_>,
        mut emit: impl FnMut(u64, Event<'_>),
    ) -> Result<(), Error> {
        if matches!(
            input,
            Input::Handoff(..) | Input::Attachments(_) | Input::Record(..) | Input::Disconnected(_)
        ) {
            return Err(Error::UnexpectedRecord);
        }
        let updates = self.owner(local)?.borrow_mut().submit(input)?;
        self.drain(local, updates, &mut emit)
    }

    pub fn attachment(
        &self,
        a: u64,
        b: u64,
        enabled: bool,
        mut emit: impl FnMut(u64, Event<'_>),
    ) -> Result<(), Error> {
        let mut queue = Pending::new();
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
        let mut queue = Pending::new();
        enqueue(&mut queue, local, updates);
        self.flush(queue, emit)
    }
    fn flush(
        &self,
        mut queue: Pending,
        emit: &mut impl FnMut(u64, Event<'_>),
    ) -> Result<(), Error> {
        while let Some((local, output)) = queue.pop_front() {
            match output {
                Output::Handoff(remote, record) => {
                    let target = self.owner(remote)?;
                    let Some(key) = target.borrow().handoff(local) else {
                        continue;
                    };
                    let result = target.borrow_mut().submit(Input::Handoff(key, record));
                    match result {
                        Ok(updates) => enqueue(&mut queue, remote, updates),
                        Err(error) => {
                            self.set_pair(local, remote, false, &mut queue)?;
                            emit(remote, Event::Failure(error));
                        }
                    }
                }
                Output::Media(mut media) => {
                    let id = media.publication();
                    let current = media.take_current(&self.owner(local)?.borrow());
                    if let Some((packet, recipients)) = current {
                        self.forward((local, id), packet, recipients, &mut queue, emit)?;
                    }
                }
                other => emit(local, Event::Control(other)),
            }
        }
        Ok(())
    }

    pub fn originate(
        &self,
        local: u64,
        id: PublicationId,
        packet: Original<'_>,
        mut emit: impl FnMut(u64, Event<'_>),
    ) -> Result<(), Error> {
        let mut recipients = Vec::new();
        let updates = self
            .owner(local)?
            .borrow_mut()
            .originate(id, packet, |recipient, _| recipients.push(recipient))?;
        let mut queue = Pending::new();
        enqueue(&mut queue, local, updates);
        self.forward((local, id), packet, recipients, &mut queue, &mut emit)?;
        self.flush(queue, &mut emit)
    }

    // Each handoff advances along the provisioned region tree. Walk it
    // iteratively so the number of boundaries does not set the stack depth.
    fn forward(
        &self,
        (local, id): (u64, PublicationId),
        packet: Original<'_>,
        recipients: Vec<Recipient>,
        queue: &mut Pending,
        emit: &mut impl FnMut(u64, Event<'_>),
    ) -> Result<(), Error> {
        let mut pending: VecDeque<_> = recipients.into_iter().map(|r| (local, r)).collect();
        while let Some((from, recipient)) = pending.pop_front() {
            match recipient {
                Recipient::Local(delivery) => emit(from, Event::Delivery(delivery, packet)),
                Recipient::Handoff {
                    key,
                    declaration_id,
                } => {
                    let to = key.remote;
                    if self.owner(from)?.borrow().handoff(to) != Some(key) {
                        continue;
                    }
                    let mut target = self.owner(to)?.borrow_mut();
                    let Some(incoming) = target.handoff(from) else {
                        continue;
                    };
                    let updates = target.import(id, incoming, declaration_id, packet, |r, _| {
                        pending.push_back((to, r));
                    })?;
                    enqueue(queue, to, updates);
                }
            }
        }
        Ok(())
    }
}
