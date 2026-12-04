use std::{
    fmt,
    future::Future,
    io,
    num::{NonZeroU64, NonZeroUsize},
    pin::pin,
    task::{Context, Poll},
};

use pulsebeam_runtime::{
    rt::{
        ManagedIo, Service, WorkerStartup, current_worker,
        mesh::{MeshInbox, MeshRoute, TryRecvError, WorkerMesh},
    },
    time::Instant,
};

use crate::{
    distribution::Id,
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
    Refresh { source: NonZeroU64, id: FeedbackId },
}

struct Media {
    replica: Replica,
    arrival: Instant,
    ready_at: Option<std::time::Instant>,
    sequence: u64,
    sender_ntp: Option<u64>,
    packet: OwnedPacket,
}

/// The sole receive owner for a worker's prepared media groups.
pub struct MediaIngress {
    inbox: MeshInbox<Incoming>,
    media: WorkerMedia,
}

impl MediaIngress {
    pub fn attach(startup: &mut WorkerStartup<'_>, input: MediaInbox) -> io::Result<Self> {
        if current_worker() != Some(input.worker) {
            return Err(io::Error::other("media inbox attached to the wrong worker"));
        }
        Ok(Self {
            inbox: input.inbox,
            media: WorkerMedia::attach(startup)?,
        })
    }

    fn receive(&self, now: Instant, input: Incoming) {
        let input = match input {
            Incoming::Media(input) => input,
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
        for _ in 0..RECEIVE_BUDGET {
            match self.inbox.try_recv() {
                Ok(input) => self.receive(Instant::now(), input),
                Err(TryRecvError::Closed) => return Poll::Ready(Ok(())),
                Err(TryRecvError::Empty) => {
                    return match pin!(self.inbox.readable()).poll(cx) {
                        Poll::Ready(true) => {
                            io.yield_after_tick(cx);
                            Poll::Pending
                        }
                        Poll::Ready(false) => Poll::Ready(Ok(())),
                        Poll::Pending => Poll::Pending,
                    };
                }
            }
        }
        io.yield_after_tick(cx);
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
    fn one_crossing_shares_retention_and_fences_replaced_groups() {
        let (mesh, mut inboxes) = MediaMesh::new(NonZeroUsize::new(2).unwrap(), NonZeroUsize::MIN);
        let mut remote = MediaIngress {
            inbox: inboxes.pop().unwrap().inbox,
            media: WorkerMedia::default(),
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
