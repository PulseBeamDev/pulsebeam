use std::{
    fmt,
    future::Future,
    io,
    num::{NonZeroU64, NonZeroUsize},
    pin::pin,
    task::{Context, Poll},
};

use pulsebeam_runtime::{
    collections::TrySendError,
    rt::{
        ManagedIo, Service, WorkerStartup, current_worker,
        mesh::{MeshInbox, MeshRoute, TryRecvError, WorkerMesh},
    },
    time::Instant,
};

use crate::{
    distribution::{ChildPort, Id},
    media::{
        expectation::DataExpectation,
        reliable::{ExpectationWrite, PortNotice, ReceiverObligation},
        repair::RepairRequest,
    },
    wan::{
        OwnedPacket,
        live::{LiveAdmissions, LiveOffer, Transit},
    },
};

use super::{Residence, WorkerMedia};

const RECEIVE_BUDGET: usize = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Replica {
    incarnation: NonZeroU64,
    group: Id,
    worker: usize,
}

impl Replica {
    pub fn source(self) -> NonZeroU64 {
        self.incarnation
    }

    pub fn worker(self) -> usize {
        self.worker
    }
}

/// Worker routes are resolved when installing the group, not per publication.
#[derive(Clone)]
pub struct MediaMesh(WorkerMesh<Incoming>);

impl MediaMesh {
    pub fn new(workers: NonZeroUsize, capacity: NonZeroUsize) -> (Self, Vec<MediaInbox>) {
        let (mesh, inboxes) = WorkerMesh::new(workers, capacity);
        (
            Self(mesh),
            inboxes
                .into_iter()
                .enumerate()
                .map(|(worker, inbox)| MediaInbox { worker, inbox })
                .collect(),
        )
    }

    pub fn prepare_feedback(&self, worker: usize, source: NonZeroU64) -> Option<PreparedFeedback> {
        Some(PreparedFeedback {
            route: self.0.prepare(worker)?,
            worker,
            source,
            id: FeedbackId(Id::allocate()),
        })
    }

    pub fn prepare_ordered(
        &self,
        origin: usize,
        worker: usize,
        source: NonZeroU64,
        group: Option<&PreparedMediaGroup>,
    ) -> Option<PreparedOrderedPort> {
        let (residence, route) = match group {
            Some(group)
                if origin != worker
                    && group.replica.worker() == worker
                    && group.replica.source() == source =>
            {
                (Residence::Remote(group.replica), Some(group.route.clone()))
            }
            None if origin == worker => (Residence::Local(source), None),
            Some(_) | None => return None,
        };
        let upstream = self.0.prepare(origin)?;
        Some(PreparedOrderedPort {
            residence,
            origin,
            worker,
            id: ChildPort::allocate(),
            route,
            upstream: (origin != worker).then_some(upstream),
        })
    }

    pub fn prepare(&self, worker: usize, source: NonZeroU64) -> Option<PreparedMediaGroup> {
        let route = self.0.prepare(worker)?;
        Some(PreparedMediaGroup {
            replica: Replica {
                incarnation: source,
                group: Id::allocate(),
                worker,
            },
            route,
        })
    }
}

#[derive(Clone)]
pub struct PreparedMediaGroup {
    replica: Replica,
    route: MeshRoute<Incoming>,
}

impl fmt::Debug for PreparedMediaGroup {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PreparedMediaGroup")
            .field("replica", &self.replica)
            .finish_non_exhaustive()
    }
}

impl PreparedMediaGroup {
    pub fn replica(&self) -> Replica {
        self.replica
    }

    pub fn offer(
        &self,
        now: Instant,
        admissions: &mut LiveAdmissions,
        frozen: &Transit<'_>,
    ) -> LiveOffer {
        frozen.work.enqueue(now, admissions, || {
            self.route
                .try_send(Incoming::Media(Media {
                    replica: self.replica,
                    arrival: frozen.work.arrival(),
                    ready_at: frozen.ready_at,
                    sequence: frozen.work.sequence(),
                    sender_ntp: frozen.sender_ntp,
                    packet: frozen.packet.clone().into_owned(),
                }))
                .is_ok()
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OrderedFeedback {
    Receipt {
        unit: DataExpectation,
        branch: NonZeroU64,
    },
    Repair {
        receiver: ReceiverObligation,
        request: RepairRequest,
    },
}

#[derive(Clone, Debug)]
pub struct OrderedRepairImage {
    pub receiver: ReceiverObligation,
    pub request: RepairRequest,
    pub sequence: u64,
    pub packet: OwnedPacket,
    pub expires: Instant,
}

/// Exact attachment for a frozen Ordered projection, distinct from its media group.
#[derive(Clone)]
pub struct PreparedOrderedPort {
    pub(super) residence: Residence,
    pub(super) origin: usize,
    pub(super) worker: usize,
    id: ChildPort,
    route: Option<MeshRoute<Incoming>>,
    upstream: Option<MeshRoute<Incoming>>,
}

impl fmt::Debug for PreparedOrderedPort {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PreparedOrderedPort")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

impl PreparedOrderedPort {
    pub fn id(&self) -> ChildPort {
        self.id
    }

    pub fn source(&self) -> NonZeroU64 {
        match self.residence {
            Residence::Local(source) => source,
            Residence::Remote(replica) => replica.source(),
        }
    }

    pub fn replica(&self) -> Option<Replica> {
        match self.residence {
            Residence::Local(_) => None,
            Residence::Remote(replica) => Some(replica),
        }
    }

    pub fn project(
        &self,
        local: &WorkerMedia,
        now: Instant,
        notice: PortNotice,
    ) -> ExpectationWrite {
        if notice.port != self.id
            || now >= notice.expires
            || notice.receivers.is_empty()
            || notice.receivers.len() > crate::wan::live::MAX_BRANCHES
        {
            return ExpectationWrite::Revoked;
        }
        match &self.route {
            Some(route) => match route.try_send(Incoming::Ordered(OrderedUnit {
                residence: self.residence,
                port: self.id,
                unit: notice.unit,
                expires: notice.expires,
                receivers: notice.receivers,
            })) {
                Ok(()) => ExpectationWrite::Queued,
                Err(TrySendError::Full(_)) => ExpectationWrite::Backpressured,
                Err(TrySendError::Closed(_)) => ExpectationWrite::Revoked,
            },
            None if current_worker().is_none_or(|worker| worker == self.worker) => local
                .project_ordered(
                    self.residence,
                    self.id,
                    now,
                    notice.expires,
                    notice.unit,
                    &notice.receivers,
                ),
            None => ExpectationWrite::Revoked,
        }
    }
    pub(super) fn repair(&self, local: &WorkerMedia, now: Instant, image: OrderedRepairImage) {
        if now >= image.expires {
            return;
        }
        let residence = self.residence;
        let port = self.id;
        match &self.route {
            Some(route) => {
                let _ = route.try_send(Incoming::OrderedRepair {
                    residence,
                    port,
                    image,
                });
            }
            None if current_worker().is_none_or(|worker| worker == self.worker) => {
                local.receive_ordered_repair(residence, port, now, image);
            }
            None => {}
        }
    }

    pub(super) fn feedback(&self, local: &WorkerMedia, event: OrderedFeedback) -> ExpectationWrite {
        let source = self.source();
        let port = self.id;
        match &self.upstream {
            Some(route) => match route.try_send(Incoming::OrderedFeedback {
                source,
                port,
                event,
            }) {
                Ok(()) => ExpectationWrite::Queued,
                Err(TrySendError::Full(_)) => ExpectationWrite::Backpressured,
                Err(TrySendError::Closed(_)) => ExpectationWrite::Revoked,
            },
            None => local.queue_ordered_feedback(source, port, event),
        }
    }
}

struct OrderedUnit {
    residence: Residence,
    port: ChildPort,
    unit: DataExpectation,
    expires: Instant,
    receivers: Box<[ReceiverObligation]>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct FeedbackId(Id);

#[derive(Clone)]
pub struct PreparedFeedback {
    route: MeshRoute<Incoming>,
    worker: usize,
    source: NonZeroU64,
    id: FeedbackId,
}

impl fmt::Debug for PreparedFeedback {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PreparedFeedback")
            .field("id", &self.id)
            .field("source", &self.source)
            .finish_non_exhaustive()
    }
}

impl PreparedFeedback {
    pub fn id(&self) -> FeedbackId {
        self.id
    }

    pub fn source(&self) -> NonZeroU64 {
        self.source
    }

    pub fn request_refresh(&self, local: &WorkerMedia) -> bool {
        if current_worker() == Some(self.worker) {
            local.request_refresh(self.source, self.id)
        } else {
            self.route
                .try_send(Incoming::Refresh {
                    source: self.source,
                    id: self.id,
                })
                .is_ok()
        }
    }
}

pub struct MediaInbox {
    worker: usize,
    inbox: MeshInbox<Incoming>,
}

impl MediaInbox {
    pub fn worker(&self) -> usize {
        self.worker
    }
}

enum Incoming {
    Media(Media),
    Ordered(OrderedUnit),
    OrderedRepair {
        residence: Residence,
        port: ChildPort,
        image: OrderedRepairImage,
    },
    OrderedFeedback {
        source: NonZeroU64,
        port: ChildPort,
        event: OrderedFeedback,
    },
    Refresh {
        source: NonZeroU64,
        id: FeedbackId,
    },
}

struct Media {
    replica: Replica,
    arrival: Instant,
    ready_at: Option<std::time::Instant>,
    sequence: u64,
    sender_ntp: Option<u64>,
    packet: OwnedPacket,
}

/// Bounded worker-local routing driven by the Fabric ingress turn.
pub trait RoutingProjection {
    /// Drive one ready routing turn, or register its readiness with `cx`.
    fn drive(&mut self, io: &mut ManagedIo, cx: &mut Context<'_>) -> io::Result<bool>;
}

/// The sole receive owner for a worker's prepared media groups.
pub struct MediaIngress {
    inbox: MeshInbox<Incoming>,
    media: WorkerMedia,
    routing: Option<Box<dyn RoutingProjection>>,
}

impl MediaIngress {
    pub fn attach(startup: &mut WorkerStartup<'_>, input: MediaInbox) -> io::Result<Self> {
        if current_worker() != Some(input.worker) {
            return Err(io::Error::other("media inbox attached to the wrong worker"));
        }
        Ok(Self {
            inbox: input.inbox,
            media: WorkerMedia::attach(startup)?,
            routing: None,
        })
    }

    pub fn with_routing<P: RoutingProjection + 'static>(
        mut self,
        attach: impl FnOnce(WorkerMedia) -> P,
    ) -> Self {
        self.routing = Some(Box::new(attach(self.media.clone())));
        self
    }

    fn receive(&self, now: Instant, input: Incoming) {
        let input = match input {
            Incoming::Media(input) => input,
            Incoming::Ordered(input) => {
                self.media.project_ordered(
                    input.residence,
                    input.port,
                    now,
                    input.expires,
                    input.unit,
                    &input.receivers,
                );
                return;
            }
            Incoming::OrderedRepair {
                residence,
                port,
                image,
            } => {
                self.media
                    .receive_ordered_repair(residence, port, now, image);
                return;
            }
            Incoming::OrderedFeedback {
                source,
                port,
                event,
            } => {
                self.media.queue_ordered_feedback(source, port, event);
                return;
            }
            Incoming::Refresh { source, id } => {
                self.media.request_refresh(source, id);
                return;
            }
        };
        let sources = self.media.0.borrow();
        let Some(installed) = sources.get(&Residence::Remote(input.replica)) else {
            return;
        };
        let mut source = installed.state.borrow_mut();
        if source
            .publish(
                now,
                input.arrival,
                input.sequence,
                input.packet,
                input.ready_at,
            )
            .is_ok()
            && let Some(ntp) = input.sender_ntp
        {
            source.attach_sender_ntp(input.sequence, input.arrival, ntp);
        }
    }
}

impl Service for MediaIngress {
    fn poll_service(&mut self, io: &mut ManagedIo, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let mut progressed = false;
        for _ in 0..RECEIVE_BUDGET {
            match self.inbox.try_recv() {
                Ok(input) => {
                    self.receive(Instant::now(), input);
                    progressed = true;
                }
                Err(TryRecvError::Closed) => return Poll::Ready(Ok(())),
                Err(TryRecvError::Empty) => {
                    match pin!(self.inbox.readable()).poll(cx) {
                        Poll::Ready(true) => progressed = true,
                        Poll::Ready(false) => return Poll::Ready(Ok(())),
                        Poll::Pending => {}
                    }
                    break;
                }
            }
        }
        if let Some(routing) = &mut self.routing {
            progressed |= routing.drive(io, cx)?;
        }
        if progressed {
            io.yield_after_tick(cx);
        }
        Poll::Pending
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "test fixtures and asserted handoffs")]

    use pulsebeam_core::fabric::{FabricPacket, Header, Profile};

    use super::*;
    use crate::{
        distribution::Subscriber,
        media::fanout::{Emission, SourceFanout},
    };

    #[test]
    fn refresh_reaches_only_the_registered_source_and_does_not_survive_withdrawal() {
        use crate::distribution::SourceHandle;
        use crate::media::worker::ReadyPort;
        let (mesh, mut inboxes) = MediaMesh::new(NonZeroUsize::new(2).unwrap(), NonZeroUsize::MIN);
        let mut other = inboxes.pop().unwrap().inbox;
        let mut origin = MediaIngress {
            inbox: inboxes.pop().unwrap().inbox,
            media: WorkerMedia::default(),
            routing: None,
        };
        let emission = Emission::new(Profile::H264, &[]).unwrap();
        let first = origin.media.insert(SourceFanout::new(emission));
        let second = origin.media.insert(SourceFanout::new(emission));
        let mut sources = slotmap::SlotMap::<SourceHandle, ()>::with_key();
        let first_alias = sources.insert(());
        let second_alias = sources.insert(());
        let ready = ReadyPort::default();
        let first_feedback = mesh.prepare_feedback(0, first.incarnation()).unwrap();
        let second_feedback = mesh.prepare_feedback(0, second.incarnation()).unwrap();
        assert!(
            second
                .register_feedback(&first_feedback, &ready, second_alias)
                .is_none()
        );
        let first_registration = first
            .register_feedback(&first_feedback, &ready, first_alias)
            .unwrap();
        let _second_registration = second
            .register_feedback(&second_feedback, &ready, second_alias)
            .unwrap();
        let now = Instant::now();
        assert!(first_feedback.request_refresh(&origin.media));
        assert!(!second_feedback.request_refresh(&origin.media));
        assert!(matches!(other.try_recv(), Err(TryRecvError::Empty)));
        let first_input = origin.inbox.try_recv().unwrap();
        origin.receive(now, first_input);
        assert_eq!(ready.take(now), Some(first_alias));
        assert_eq!(first.take_refresh(), Some(first_feedback.id()));
        assert_eq!(second.take_refresh(), None);

        assert!(first_feedback.request_refresh(&origin.media));
        let queued = origin.inbox.try_recv().unwrap();
        origin.receive(now, queued);
        assert!(first_feedback.request_refresh(&origin.media));
        drop(first_registration);
        let stale = origin.inbox.try_recv().unwrap();
        origin.receive(now, stale);
        assert_eq!(ready.take(now), None);
        assert_eq!(first.take_refresh(), None);
        assert!(second_feedback.request_refresh(&origin.media));
        let second_input = origin.inbox.try_recv().unwrap();
        origin.receive(now, second_input);
        assert_eq!(ready.take(now), Some(second_alias));
        assert_eq!(second.take_refresh(), Some(second_feedback.id()));
    }

    #[test]
    fn ordered_projection_routes_to_the_exact_lease_or_stays_local() {
        use crate::distribution::SourceHandle;
        use crate::media::{
            reliable::{ChildCohort, WireReceiverToken},
            worker::ReadyPort,
        };
        use pulsebeam_runtime::time::Duration;

        let (mesh, mut inboxes) = MediaMesh::new(NonZeroUsize::new(2).unwrap(), NonZeroUsize::MIN);
        let mut remote = MediaIngress {
            inbox: inboxes.pop().unwrap().inbox,
            media: WorkerMedia::default(),
            routing: None,
        };
        let mut origin = MediaIngress {
            inbox: inboxes.pop().unwrap().inbox,
            media: WorkerMedia::default(),
            routing: None,
        };
        let media = origin.media.clone();
        let publisher = media.insert(SourceFanout::new(Emission::DATA));
        let group = mesh.prepare(1, publisher.incarnation()).unwrap();
        let prepare = |group: Option<&PreparedMediaGroup>| {
            mesh.prepare_ordered(
                0,
                usize::from(group.is_some()),
                publisher.incarnation(),
                group,
            )
            .unwrap()
        };
        let local_port = prepare(None);
        let remote_port = prepare(Some(&group));
        let local = Subscriber::allocate();
        let other = Subscriber::allocate();
        let shared = media
            .install_replica(publisher.incarnation(), Emission::DATA, local.space())
            .unwrap();
        let replica = remote
            .media
            .bind_remote(group.replica(), Emission::DATA, other.space())
            .unwrap();
        assert!(!replica.register_ordered(&local_port));
        assert!(!publisher.register_ordered(&local_port));
        let member = ReceiverObligation {
            receiver: WireReceiverToken([1; 16]),
            generation: NonZeroU64::MIN,
        };
        for (resident, port, subscriber) in [
            (&shared, &local_port, local),
            (&replica, &remote_port, other),
        ] {
            assert!(resident.register_ordered(port));
            let mut state = resident.write();
            let branch = state.install_branch(subscriber, Emission::DATA).unwrap();
            assert!(state.register_ordered_receiver(branch, subscriber, member));
        }
        let now = Instant::now();
        let expires = now + Duration::from_millis(120);
        let child = local_port.id();
        let distant = remote_port.id();
        let notice = |port, unit_seq| PortNotice {
            port,
            unit: DataExpectation {
                unit_seq,
                fragment_count: 1,
            },
            expires,
            receivers: Box::new([member]),
        };
        assert_eq!(
            remote_port.project(&media, now, notice(distant, 1)),
            ExpectationWrite::Queued
        );
        assert_eq!(
            remote_port.project(&media, now, notice(distant, 2)),
            ExpectationWrite::Backpressured
        );
        let unit = notice(child, 1).unit;
        publisher
            .write()
            .accept_data_cohort(
                now,
                Some(expires),
                unit,
                |_, _| None,
                || {
                    vec![ChildCohort {
                        port: child,
                        receivers: Box::new([member]),
                    }]
                },
                |_| {},
            )
            .unwrap();
        publisher.send_initial_child_notices(now, unit, |notice| {
            local_port.project(&media, now, notice)
        });
        assert!(publisher.read().permits_child_data(now, unit, child));
        assert_eq!(
            shared.read().data_propagation_deadline(local.space()),
            Some(now)
        );
        assert!(matches!(origin.inbox.try_recv(), Err(TryRecvError::Empty)));
        assert_eq!(
            replica.read().data_propagation_deadline(other.space()),
            None
        );
        let input = remote.inbox.try_recv().unwrap();
        remote.receive(now, input);
        assert_eq!(
            replica.read().data_propagation_deadline(other.space()),
            Some(now)
        );

        assert_eq!(
            remote_port.project(&media, now, notice(distant, 2)),
            ExpectationWrite::Queued
        );
        let ready = ReadyPort::default();
        let mut aliases = slotmap::SlotMap::<SourceHandle, ()>::with_key();
        let alias = aliases.insert(());
        let _local = publisher
            .register_ordered_source(&local_port, &ready, alias)
            .unwrap();
        let distant_registration = publisher
            .register_ordered_source(&remote_port, &ready, alias)
            .unwrap();
        let receipt = OrderedFeedback::Receipt {
            unit,
            branch: member.generation,
        };
        assert_eq!(
            replica.send_ordered_feedback(&remote_port, receipt),
            ExpectationWrite::Queued
        );
        assert_eq!(
            shared.send_ordered_feedback(&local_port, receipt),
            ExpectationWrite::Queued
        );
        assert_eq!(ready.take(now), Some(alias));
        assert_eq!(publisher.take_ordered_feedback(), Some((child, receipt)));
        let input = origin.inbox.try_recv().unwrap();
        origin.receive(now, input);
        assert_eq!(publisher.take_ordered_feedback(), Some((distant, receipt)));
        assert_eq!(
            replica.send_ordered_feedback(&remote_port, receipt),
            ExpectationWrite::Queued
        );
        drop(distant_registration);
        let stale = origin.inbox.try_recv().unwrap();
        origin.receive(now, stale);
        assert_eq!(publisher.take_ordered_feedback(), None);

        drop(replica);
        let successor = remote
            .media
            .bind_remote(group.replica(), Emission::DATA, other.space())
            .unwrap();
        assert!(successor.register_ordered(&prepare(Some(&group))));
        let branch = successor
            .write()
            .install_branch(other, Emission::DATA)
            .unwrap();
        assert!(
            successor
                .write()
                .register_ordered_receiver(branch, other, member)
        );
        let stale = remote.inbox.try_recv().unwrap();
        remote.receive(now, stale);
        assert_eq!(
            successor.read().data_propagation_deadline(other.space()),
            None
        );
        assert_eq!(
            local_port.project(&media, expires, notice(child, 2)),
            ExpectationWrite::Revoked
        );
    }

    #[test]
    fn one_crossing_shares_retention_and_fences_replaced_groups() {
        let (mesh, mut inboxes) = MediaMesh::new(NonZeroUsize::new(2).unwrap(), NonZeroUsize::MIN);
        let mut remote = MediaIngress {
            inbox: inboxes.pop().unwrap().inbox,
            media: WorkerMedia::default(),
            routing: None,
        };
        let mut unrelated = inboxes.pop().unwrap().inbox;
        let emission = Emission::new(Profile::H264, &[]).unwrap();
        let publisher = WorkerMedia::default().insert(SourceFanout::new(emission));
        let group = mesh.prepare(1, publisher.incarnation()).unwrap();
        let left = Subscriber::allocate();
        let right = Subscriber::allocate();
        let first = remote
            .media
            .bind_remote(group.replica(), emission, left.space())
            .unwrap();
        let second = remote
            .media
            .bind_remote(group.replica(), emission, right.space())
            .unwrap();
        let left_branch = first.write().install_branch(left, emission).unwrap();
        let right_branch = second.write().install_branch(right, emission).unwrap();
        let now = Instant::now();
        let publish = |admissions: &mut LiveAdmissions, sequence: u32| {
            let packet = FabricPacket::new(
                Header {
                    profile: Profile::H264,
                    marker: true,
                    sequence,
                    timestamp: 91,
                },
                &[],
                Box::from(b"encoded".as_slice()),
            )
            .unwrap();
            let sequence = u64::from(sequence);
            publisher
                .write()
                .publish(now, now, sequence, packet, None)
                .unwrap();
            let state = publisher.read();
            let frozen = state.transit(sequence, 0).unwrap();
            assert_eq!(group.offer(now, admissions, &frozen), LiveOffer::Enqueued);
        };
        let mut admissions = LiveAdmissions::default();
        publish(&mut admissions, 1);
        assert!(matches!(unrelated.try_recv(), Err(TryRecvError::Empty)));
        assert!(first.write().take(now, left_branch, left).is_none());
        let input = remote.inbox.try_recv().unwrap();
        remote.receive(now, input);
        assert!(matches!(remote.inbox.try_recv(), Err(TryRecvError::Empty)));
        let left_image = first
            .write()
            .take(now, left_branch, left)
            .unwrap()
            .payload()
            .as_ptr();
        let right_image = second
            .write()
            .take(now, right_branch, right)
            .unwrap()
            .payload()
            .as_ptr();
        assert_eq!(left_image, right_image);

        publish(&mut admissions, 2);
        let replacement = mesh.prepare(1, publisher.incarnation()).unwrap();
        let resident = remote
            .media
            .bind_remote(replacement.replica(), emission, right.space())
            .unwrap();
        let branch = resident.write().install_branch(right, emission).unwrap();
        drop(first);
        assert!(!second.read().authorizes(left_branch, left));
        assert!(second.read().authorizes(right_branch, right));
        let old = remote.inbox.try_recv().unwrap();
        remote.receive(now, old);
        assert!(resident.write().take(now, branch, right).is_none());
        assert!(second.write().take(now, right_branch, right).is_some());

        publish(&mut admissions, 3);
        drop(second);
        let stale = remote.inbox.try_recv().unwrap();
        remote.receive(now, stale);
        assert!(resident.write().take(now, branch, right).is_none());
    }
}
